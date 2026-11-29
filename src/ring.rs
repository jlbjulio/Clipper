//! The replay buffer: every encoded packet goes into one circular file in %TEMP%\Clipper, and a
//! small index in memory says where each one is. Writing wraps around and overwrites the oldest
//! packets, so disk use stays fixed however long Clipper records, and memory holds only the
//! index (about 40 bytes a packet).

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::FileExt;
use std::path::Path;

use crate::mp4::Codec;

/// Track number of the video; audio tracks are 1 and up.
pub const VIDEO: u8 = 0;

/// Where one packet is and what it holds. Times are QPC ticks (100 ns).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub track: u8,
    /// The encoder session that made it; its codec description is kept with the ring.
    pub session: u32,
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
    /// The pass over the file it was written in, and its place in the file.
    pub lap: u64,
    pub off: u64,
    pub len: u32,
}

/// One track's packets for a clip, all with the same codec description.
#[derive(Debug)]
pub struct Part {
    pub codec: Codec,
    pub entries: Vec<Entry>,
}

/// What a clip is made of: the video from the keyframe it decodes from, the audio tracks, and
/// the stretch of time it shows.
#[derive(Debug)]
pub struct Window {
    pub start: i64,
    pub end: i64,
    pub video: Part,
    pub audio: Vec<Part>,
}

pub struct Ring {
    file: File,
    capacity: u64,
    lap: u64,
    /// Where the next packet goes in the file.
    cursor: u64,
    index: VecDeque<Entry>,
    codecs: HashMap<u32, Codec>,
    next_session: u32,
    /// How much history the index keeps, in ticks.
    keep: i64,
}

impl Ring {
    /// Creates the file at `path`, sized for `capacity` bytes, keeping `keep` ticks of history.
    pub fn create(path: &Path, capacity: u64, keep: i64) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        let mut ring = Self {
            file,
            capacity: 0,
            lap: 0,
            cursor: 0,
            index: VecDeque::new(),
            codecs: HashMap::new(),
            next_session: 1,
            keep,
        };
        ring.reserve(capacity)?;
        Ok(ring)
    }

    pub fn set_keep(&mut self, keep: i64) {
        self.keep = keep;
    }

    /// Resizes the file to `capacity` bytes. Growing keeps every packet. Shrinking loses those
    /// that no longer fit, and the next write starts over at the beginning if the cursor is
    /// past the new end. A disk too full for the size asked keeps the current one.
    pub fn reserve(&mut self, capacity: u64) -> io::Result<()> {
        if capacity == self.capacity {
            return Ok(());
        }
        // Allocated up front, so a filling disk fails here rather than while recording.
        // NTFS does not zero the new space: writing it in order costs nothing extra.
        self.file.set_len(capacity)?;
        if capacity < self.capacity && self.cursor > capacity {
            self.lap += 1;
            self.cursor = 0;
        }
        self.capacity = capacity;
        let (lap, cursor, cap) = (self.lap, self.cursor, self.capacity);
        self.index.retain(|e| intact(e, lap, cursor, cap));
        Ok(())
    }

    /// A new encoder session producing packets described by `codec`.
    pub fn session(&mut self, codec: Codec) -> u32 {
        let id = self.next_session;
        self.next_session += 1;
        self.codecs.insert(id, codec);
        id
    }

    /// Stores a packet. The bytes are written before the packet is indexed, so a reader never
    /// sees an entry whose bytes are not in the file yet.
    pub fn append(
        &mut self,
        track: u8,
        session: u32,
        pts: i64,
        duration: i64,
        key: bool,
        data: &[u8],
    ) -> io::Result<()> {
        let len = data.len() as u64;
        if len == 0 || len > self.capacity / 4 {
            return Err(io::Error::other(
                "packet larger than the replay buffer allows",
            ));
        }
        if self.cursor + len > self.capacity {
            self.lap += 1;
            self.cursor = 0;
        }
        let (lap, end) = (self.lap, self.cursor + len);
        // The oldest packets are the ones about to be overwritten.
        while let Some(f) = self.index.front() {
            if f.lap + 1 < lap || (f.lap + 1 == lap && f.off < end) {
                self.index.pop_front();
            } else {
                break;
            }
        }
        let mut done = 0;
        while done < data.len() {
            let n = self
                .file
                .seek_write(&data[done..], self.cursor + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            done += n;
        }
        self.index.push_back(Entry {
            track,
            session,
            pts,
            duration,
            key,
            lap,
            off: self.cursor,
            len: len as u32,
        });
        self.cursor = end;
        if track == VIDEO && key {
            self.trim(pts);
        }
        Ok(())
    }

    /// Forgets packets older than the last video keyframe at or before `now - keep`: a clip
    /// never starts earlier, and that keyframe is what it decodes from.
    fn trim(&mut self, now: i64) {
        let horizon = now - self.keep;
        let Some(key) = self
            .index
            .iter()
            .take_while(|e| e.pts <= horizon)
            .filter(|e| e.track == VIDEO && e.key)
            .map(|e| e.pts)
            .last()
        else {
            return;
        };
        while self.index.front().is_some_and(|e| e.pts < key) {
            self.index.pop_front();
        }
        if self.codecs.len() > 16 {
            let live: Vec<u32> = self.index.iter().map(|e| e.session).collect();
            self.codecs.retain(|s, _| live.contains(s));
        }
    }

    /// True while the bytes of `e` have not been overwritten.
    pub fn intact(&self, e: &Entry) -> bool {
        intact(e, self.lap, self.cursor, self.capacity)
    }

    /// A second handle on the file, so a save can read while recording goes on.
    pub fn reader(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    /// The packets for a clip of `[from, end)`. The video starts on the last keyframe at or
    /// before `from` (or the first one after it, when recording started later). When the window
    /// spans encoder sessions with different codec descriptions (a fallback to another encoder,
    /// another GPU), only the newest run of matching ones is kept: one track never carries two
    /// sample descriptions. `None` when no video keyframe is in range.
    pub fn window(&self, from: i64, end: i64) -> Option<Window> {
        let mut video: Vec<Entry> = self
            .index
            .iter()
            .filter(|e| e.track == VIDEO && e.pts < end)
            .copied()
            .collect();
        video.sort_by_key(|e| e.pts);
        let first = video
            .iter()
            .rposition(|e| e.key && e.pts <= from)
            .or_else(|| video.iter().position(|e| e.key))?;
        let (codec, video) = self.newest_run(&video[first..]);
        let first = video.iter().position(|e| e.key)?;
        let video = video[first..].to_vec();
        let start = from.max(video[0].pts);

        let mut tracks: Vec<u8> = self
            .index
            .iter()
            .map(|e| e.track)
            .filter(|&t| t != VIDEO)
            .collect();
        tracks.sort_unstable();
        tracks.dedup();
        let audio = tracks
            .into_iter()
            .filter_map(|t| {
                let mut entries: Vec<Entry> = self
                    .index
                    .iter()
                    .filter(|e| e.track == t && e.pts + e.duration > start && e.pts < end)
                    .copied()
                    .collect();
                entries.sort_by_key(|e| e.pts);
                (!entries.is_empty()).then(|| {
                    let (codec, entries) = self.newest_run(&entries);
                    Part {
                        codec,
                        entries: entries.to_vec(),
                    }
                })
            })
            .collect();
        Some(Window {
            start,
            end,
            video: Part {
                codec,
                entries: video,
            },
            audio,
        })
    }

    /// The last stretch of `entries` whose sessions all share one codec description.
    fn newest_run<'a>(&self, entries: &'a [Entry]) -> (Codec, &'a [Entry]) {
        let codec = |e: &Entry| &self.codecs[&e.session];
        let last = codec(entries.last().unwrap());
        let from = entries
            .iter()
            .rposition(|e| codec(e) != last)
            .map_or(0, |i| i + 1);
        (last.clone(), &entries[from..])
    }
}

fn intact(e: &Entry, lap: u64, cursor: u64, capacity: u64) -> bool {
    e.off + e.len as u64 <= capacity && (e.lap == lap || (e.lap + 1 == lap && cursor <= e.off))
}

/// Reads the bytes of `e` through `file` (from `Ring::reader`).
pub fn read(file: &File, e: &Entry, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.resize(e.len as usize, 0);
    let mut done = 0;
    while done < buf.len() {
        let n = file.seek_read(&mut buf[done..], e.off + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::tests::{aac, h264};

    const T: i64 = 10_000_000;

    fn ring(name: &str, capacity: u64, keep: i64) -> (Ring, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("clipper-ring-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        (
            Ring::create(&dir.join("ring"), capacity, keep).unwrap(),
            dir,
        )
    }

    fn bytes(tag: u32, len: usize) -> Vec<u8> {
        let mut b = vec![tag as u8; len];
        b[..4].copy_from_slice(&tag.to_le_bytes());
        b
    }

    fn content(r: &Ring, e: &Entry) -> Vec<u8> {
        let mut buf = Vec::new();
        read(&r.reader().unwrap(), e, &mut buf).unwrap();
        buf
    }

    #[test]
    fn wraps_and_keeps_the_newest_packets_readable() {
        let (mut r, dir) = ring("wrap", 1000, 1000 * T);
        let s = r.session(h264());
        for i in 0..50u32 {
            r.append(
                VIDEO,
                s,
                i as i64 * T,
                T,
                i % 5 == 0,
                &bytes(i, 60 + i as usize % 7),
            )
            .unwrap();
        }
        // About 15 packets fit; every indexed one is intact and holds what was written.
        assert!(
            r.index.len() >= 10 && r.index.len() <= 16,
            "{}",
            r.index.len()
        );
        for e in &r.index {
            assert!(r.intact(e));
            let tag = u32::from_le_bytes(content(&r, e)[..4].try_into().unwrap());
            assert_eq!(tag as i64 * T, e.pts);
        }
        assert_eq!(r.index.back().unwrap().pts, 49 * T);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_overwritten_packet_is_detected() {
        let (mut r, dir) = ring("overrun", 1000, 1000 * T);
        let s = r.session(h264());
        r.append(VIDEO, s, 0, T, true, &bytes(0, 200)).unwrap();
        let snapshot = r.window(0, T).unwrap();
        let old = snapshot.video.entries[0];
        assert!(r.intact(&old));
        for i in 1..6 {
            r.append(VIDEO, s, i * T, T, false, &bytes(i as u32, 200))
                .unwrap();
        }
        assert!(!r.intact(&old), "a save must not mux overwritten bytes");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn keeps_the_keyframe_before_the_window_and_trims_older_history() {
        // A keyframe every 10 s, 30 s kept: the index holds from the keyframe at or before
        // now - 30 s, even on a screen that sent nothing in between.
        let (mut r, dir) = ring("keep", 1 << 20, 30 * T);
        let s = r.session(h264());
        for i in 0..=100 {
            r.append(VIDEO, s, i * T, T, i % 10 == 0, &bytes(i as u32, 10))
                .unwrap();
        }
        assert_eq!(r.index.front().unwrap().pts, 70 * T);
        let w = r.window(75 * T, 100 * T).unwrap();
        assert_eq!(w.video.entries[0].pts, 70 * T);
        assert!(w.video.entries[0].key);
        assert_eq!(w.start, 75 * T);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_window_joins_sessions_with_the_same_codec_and_keeps_the_newest_otherwise() {
        let (mut r, dir) = ring("sessions", 1 << 20, 1000 * T);
        let other = Codec::H264 {
            width: 1280,
            height: 720,
            sps: vec![0x67, 100, 0, 31],
            pps: vec![0x68, 1],
        };
        let a = r.session(h264());
        let b = r.session(h264()); // the same encoder restarted after a pause
        let c = r.session(other.clone()); // a fallback to another encoder
        let audio = r.session(aac());
        for i in 0..10 {
            r.append(VIDEO, a, i * T, T, true, &[1]).unwrap();
        }
        for i in 10..20 {
            r.append(VIDEO, b, i * T, T, i == 10, &[1]).unwrap();
        }
        for i in 0..20 {
            r.append(1, audio, i * T, T, true, &[2]).unwrap();
        }
        let w = r.window(5 * T, 20 * T).unwrap();
        assert_eq!((w.start, w.video.entries.len()), (5 * T, 15));
        assert_eq!(w.audio[0].entries.len(), 15);

        for i in 20..25 {
            r.append(VIDEO, c, i * T, T, i == 20, &[1]).unwrap();
            r.append(1, audio, i * T, T, true, &[2]).unwrap();
        }
        let w = r.window(5 * T, 25 * T).unwrap();
        assert_eq!(w.video.codec, other);
        assert_eq!(
            w.start,
            20 * T,
            "the clip starts where the newer encoder did"
        );
        assert_eq!(w.video.entries.len(), 5);
        assert_eq!(w.audio[0].entries.len(), 5);
        assert!(w.audio[0].entries.iter().all(|e| e.pts >= 20 * T));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_first_keyframe_starts_a_clip_longer_than_the_recording() {
        let (mut r, dir) = ring("short", 1 << 20, 1000 * T);
        let s = r.session(h264());
        r.append(VIDEO, s, 50 * T, T, false, &[1]).unwrap();
        r.append(VIDEO, s, 51 * T, T, true, &[1]).unwrap();
        let w = r.window(0, 60 * T).unwrap();
        assert_eq!(w.start, 51 * T);
        assert!(r.window(0, 51 * T).is_none(), "no keyframe before the end");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn resizing_keeps_what_still_fits() {
        let (mut r, dir) = ring("resize", 1000, 1000 * T);
        let s = r.session(h264());
        for i in 0..8 {
            r.append(VIDEO, s, i * T, T, true, &bytes(i as u32, 100))
                .unwrap();
        }
        r.reserve(4000).unwrap();
        assert_eq!(r.index.len(), 8, "growing loses nothing");
        for i in 8..20 {
            r.append(VIDEO, s, i * T, T, true, &bytes(i as u32, 100))
                .unwrap();
        }
        r.reserve(500).unwrap();
        assert!(
            r.index
                .iter()
                .all(|e| r.intact(e) && e.off + e.len as u64 <= 500)
        );
        for e in &r.index {
            let tag = u32::from_le_bytes(content(&r, e)[..4].try_into().unwrap());
            assert_eq!(tag as i64 * T, e.pts);
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
