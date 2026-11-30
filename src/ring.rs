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
    /// Each encoder session's codec description and the continuous recording run it belongs to.
    codecs: HashMap<u32, (Codec, u64)>,
    next_session: u32,
    /// Continuous recording run; incremented across pause, suspend and stall gaps.
    run: u64,
    /// When recording stopped (pause / suspend / idle), if currently stopped.
    stopped_at: Option<i64>,
    /// `(stop_time, next_run)` markers: a clip ending after `stop_time` starts in `next_run` or
    /// later so it never bridges a pause or suspend gap.
    cuts: Vec<(i64, u64)>,
    /// Timestamps of unannounced stall gaps: a clip ending after `at` excludes packets at or
    /// before `at`.
    gaps: Vec<i64>,
    /// How much history the index keeps, in ticks.
    keep: i64,
    /// Position of the newest video keyframe in `index`, so audio appends check it in O(1).
    newest_key: Option<usize>,
    /// Oldest pending save's `from`; `trim` never drops history needed by a queued clip.
    pin: Option<i64>,
    /// Timestamp of the last trim, so audio appends trim periodically instead of every packet.
    last_trim: i64,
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
            run: 1,
            stopped_at: None,
            cuts: Vec::new(),
            gaps: Vec::new(),
            keep,
            newest_key: None,
            pin: None,
            last_trim: i64::MIN,
        };
        ring.reserve(capacity)?;
        Ok(ring)
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn keep(&self) -> i64 {
        self.keep
    }

    pub fn set_keep(&mut self, keep: i64) {
        if keep < self.keep {
            self.last_trim = i64::MIN;
        }
        self.keep = keep;
    }

    /// Pins the trim horizon so queued saves keep the keyframe before their `from`.
    pub fn set_pin(&mut self, pin: Option<i64>) {
        if pin != self.pin {
            self.pin = pin;
            self.last_trim = i64::MIN;
        }
    }

    pub fn current_run(&self) -> u64 {
        self.run
    }

    /// Marks recording as stopped at `at` so saves never stretch video past the pause/suspend.
    pub fn stop(&mut self, at: i64) {
        if self.stopped_at.is_none() {
            self.stopped_at = Some(at);
        }
    }

    /// Starts a fresh recording run if recording was stopped, sealing the gap against later saves.
    pub fn resume(&mut self) {
        if let Some(at) = self.stopped_at.take() {
            self.run += 1;
            self.cuts.push((at, self.run));
        }
    }

    /// Marks an unannounced gap (sleep or stall detected by the audio pump) starting at `at`.
    pub fn gap(&mut self, at: i64) {
        self.stopped_at = None;
        self.gaps.push(at);
    }

    /// Resizes the file to `capacity` bytes. Growing keeps every packet. Shrinking compacts the
    /// newest packets that still fit into `[0, capacity)` before truncating. A disk too full for
    /// a larger size keeps the current one.
    pub fn reserve(&mut self, capacity: u64) -> io::Result<()> {
        if capacity == self.capacity {
            return Ok(());
        }
        // Growing (or shrinking before the first wrap when everything already sits within
        // `capacity`) needs no data movement. NTFS does not zero newly allocated space.
        if capacity > self.capacity || (self.lap == 0 && self.cursor <= capacity) {
            self.file.set_len(capacity)?;
            self.capacity = capacity;
            return Ok(());
        }
        let mut bytes = 0u64;
        let mut keep_from = self.index.len();
        for (i, e) in self.index.iter().enumerate().rev() {
            if bytes + e.len as u64 > capacity {
                break;
            }
            bytes += e.len as u64;
            keep_from = i;
        }
        let mut kept: VecDeque<Entry> = self.index.iter().skip(keep_from).copied().collect();
        let new_lap = self.lap + 2;
        let mut new_cursor = 0u64;
        if let Some(newest_lap) = kept.back().map(|e| e.lap) {
            let split = kept.partition_point(|e| e.lap < newest_lap);
            let mut buf = Vec::new();
            // Compact the newest lap to [0..H) first, then the older lap to [H..H+T). Every
            // entry moves to an offset <= its old one (H <= cursor <= tail_start), so forward
            // copies never overwrite unread packets and preserve FIFO wrap eviction.
            let res: io::Result<()> = (|| {
                let mut off = 0u64;
                for e in kept.iter_mut().skip(split) {
                    if e.off != off {
                        read(&self.file, e, &mut buf)?;
                        write_all_at(&self.file, off, &buf)?;
                    }
                    e.lap = new_lap;
                    e.off = off;
                    off += e.len as u64;
                }
                new_cursor = off;
                for e in kept.iter_mut().take(split) {
                    if e.off != off {
                        read(&self.file, e, &mut buf)?;
                        write_all_at(&self.file, off, &buf)?;
                    }
                    e.lap = new_lap - 1;
                    e.off = off;
                    off += e.len as u64;
                }
                Ok(())
            })();
            if let Err(e) = res {
                self.lap = new_lap;
                self.cursor = 0;
                self.index.clear();
                self.newest_key = None;
                return Err(e);
            }
        }
        self.lap = new_lap;
        self.cursor = new_cursor;
        self.index = kept;
        self.recompute_newest_key();
        self.file.set_len(capacity)?;
        self.capacity = capacity;
        Ok(())
    }

    fn recompute_newest_key(&mut self) {
        self.newest_key = self.index.iter().rposition(|e| e.track == VIDEO && e.key);
    }

    /// A new encoder session producing packets described by `codec` in the current recording run.
    pub fn session(&mut self, codec: Codec) -> u32 {
        self.session_in_run(codec, self.run)
    }

    /// A new encoder session tagged with a specific recording `run`.
    pub fn session_in_run(&mut self, codec: Codec, run: u64) -> u32 {
        let id = self.next_session;
        self.next_session += 1;
        self.codecs.insert(id, (codec, run));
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
        let entry = Entry {
            track,
            session,
            pts,
            duration,
            key,
            lap: 0,
            off: 0,
            len: data.len() as u32,
        };
        self.append_with(entry, data, write_all_at)
    }

    fn append_with(
        &mut self,
        entry: Entry,
        data: &[u8],
        mut write: impl FnMut(&File, u64, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        if !self.codecs.contains_key(&entry.session) {
            return Err(io::Error::other("unknown codec session"));
        }
        let len = data.len() as u64;
        if len == 0 || len > self.capacity / 4 {
            return Err(io::Error::other(
                "packet larger than the replay buffer allows",
            ));
        }
        // On a still screen, audio keeps writing until the ring wraps. Rescue the newest video
        // GOP before audio would overwrite its keyframe so the screen stays saveable.
        if entry.track != VIDEO {
            self.rescue_newest_gop(len, &mut write)?;
        }
        self.write_entry(entry, data, &mut write)?;
        if entry.track == VIDEO && entry.key {
            self.trim(entry.pts);
            self.last_trim = entry.pts;
        } else if entry.track != VIDEO {
            let step = (self.keep / 4).clamp(1, 10_000_000);
            if entry.pts.saturating_sub(self.last_trim) >= step {
                self.trim(entry.pts);
                self.last_trim = entry.pts;
            }
        }
        Ok(())
    }

    fn write_entry(
        &mut self,
        mut entry: Entry,
        data: &[u8],
        write: &mut impl FnMut(&File, u64, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let len = data.len() as u64;
        if self.cursor + len > self.capacity {
            self.lap += 1;
            self.cursor = 0;
        }
        let (lap, start, end) = (self.lap, self.cursor, self.cursor + len);
        // The oldest packets are the ones about to be overwritten.
        while let Some(f) = self.index.front() {
            if evicted(f, lap, end) {
                self.index.pop_front();
                self.newest_key = self.newest_key.and_then(|k| k.checked_sub(1));
            } else {
                break;
            }
        }
        // Advance the cursor before writing so even a partial or failed write invalidates any
        // overlapping packet a concurrent save might have read.
        self.cursor = end;
        write(&self.file, start, data)?;
        entry.lap = lap;
        entry.off = start;
        entry.len = len as u32;
        self.index.push_back(entry);
        if entry.track == VIDEO && entry.key {
            self.newest_key = Some(self.index.len() - 1);
        }
        Ok(())
    }

    /// Copies the newest video GOP forward when an incoming audio packet of `incoming` bytes
    /// would overwrite its keyframe.
    fn rescue_newest_gop(
        &mut self,
        incoming: u64,
        write: &mut impl FnMut(&File, u64, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let (next_lap, next_end) = if self.cursor + incoming > self.capacity {
            (self.lap + 1, incoming)
        } else {
            (self.lap, self.cursor + incoming)
        };
        let Some(k) = self.newest_key else {
            return Ok(());
        };
        if !evicted(&self.index[k], next_lap, next_end) {
            return Ok(());
        }
        let gop: Vec<Entry> = self
            .index
            .iter()
            .skip(k)
            .filter(|e| e.track == VIDEO)
            .copied()
            .collect();
        let gop_bytes: u64 = gop.iter().map(|e| e.len as u64).sum();
        if gop_bytes + incoming > self.capacity / 2 {
            return Ok(());
        }
        // Read every packet in the GOP before any write can touch their old offsets.
        let mut rescued = Vec::with_capacity(gop.len());
        for e in gop {
            let mut buf = Vec::with_capacity(e.len as usize);
            read(&self.file, &e, &mut buf)?;
            rescued.push((e, buf));
        }
        self.index.retain(|e| {
            !rescued
                .iter()
                .any(|(r, _)| r.lap == e.lap && r.off == e.off)
        });
        self.recompute_newest_key();
        for (e, buf) in rescued {
            self.write_entry(e, &buf, write)?;
        }
        Ok(())
    }

    /// Forgets packets older than the trim horizon: video keeps from the last keyframe at or
    /// before `horizon` (keeping the newest GOP on a still screen), and audio keeps packets
    /// overlapping `[horizon, ..)`.
    fn trim(&mut self, now: i64) {
        let mut horizon = now - self.keep;
        if let Some(pin) = self.pin {
            horizon = horizon.min(pin);
        }
        let video_key = self
            .index
            .iter()
            .filter(|e| e.track == VIDEO && e.key && e.pts <= horizon)
            .map(|e| e.pts)
            .max();
        let before = self.index.len();
        self.index.retain(|e| {
            if e.track == VIDEO {
                video_key.is_none_or(|key| e.pts >= key)
            } else {
                e.pts + e.duration > horizon
            }
        });
        if self.index.len() == before {
            return;
        }
        self.recompute_newest_key();
        if self.codecs.len() > 16 {
            let live: Vec<u32> = self.index.iter().map(|e| e.session).collect();
            // Keep the newest sessions even before their first packet arrives so an active track
            // never loses its description while waiting to emit.
            self.codecs
                .retain(|&s, _| live.contains(&s) || s + 16 >= self.next_session);
        }
        let (index, codecs) = (&self.index, &self.codecs);
        self.cuts.retain(|&(_, run)| {
            index
                .iter()
                .any(|e| codecs.get(&e.session).map_or(0, |&(_, r)| r) < run)
        });
        self.gaps.retain(|&at| index.iter().any(|e| e.pts <= at));
    }

    fn session_run(&self, session: u32) -> u64 {
        self.codecs.get(&session).map_or(0, |&(_, run)| run)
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
    /// another GPU) or a pause/suspend gap, only the newest continuous run is kept: one track
    /// never carries two sample descriptions or bridges unrecorded time. `None` when no video
    /// keyframe is in range.
    pub fn window(&self, from: i64, end: i64) -> Option<Window> {
        // While stopped, do not extend the clip into the unrecorded pause/suspend time.
        let end = match self.stopped_at {
            Some(at) if end > at => at,
            _ => end,
        };
        if end <= from {
            return None;
        }
        let min_run = self
            .cuts
            .iter()
            .filter(|&&(at, _)| at < end)
            .map(|&(_, run)| run)
            .max()
            .unwrap_or(1);
        let min_pts = self
            .gaps
            .iter()
            .copied()
            .filter(|&at| at < end)
            .max()
            .map_or(i64::MIN, |at| at.saturating_add(1));

        let mut video: Vec<Entry> = self
            .index
            .iter()
            .filter(|e| {
                e.track == VIDEO
                    && e.pts >= min_pts
                    && e.pts < end
                    && self.session_run(e.session) >= min_run
            })
            .copied()
            .collect();
        video.sort_by_key(|e| e.pts);
        let first = video
            .iter()
            .rposition(|e| e.key && e.pts <= from)
            .or_else(|| video.iter().position(|e| e.key))?;
        let (codec, video_run, video) = self.newest_run(&video[first..])?;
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
                    .filter(|e| {
                        e.track == t
                            && e.pts >= min_pts
                            && self.session_run(e.session) == video_run
                            && e.pts + e.duration > start
                            && e.pts < end
                    })
                    .copied()
                    .collect();
                entries.sort_by_key(|e| e.pts);
                let (codec, _, entries) = self.newest_run(&entries)?;
                Some(Part {
                    codec,
                    entries: entries.to_vec(),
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

    /// The last stretch of `entries` whose sessions all share one codec description and run.
    fn newest_run<'a>(&self, entries: &'a [Entry]) -> Option<(Codec, u64, &'a [Entry])> {
        let last = self.codecs.get(&entries.last()?.session)?;
        let from = entries
            .iter()
            .rposition(|e| self.codecs.get(&e.session) != Some(last))
            .map_or(0, |i| i + 1);
        Some((last.0.clone(), last.1, &entries[from..]))
    }
}

fn evicted(e: &Entry, lap: u64, end: u64) -> bool {
    e.lap + 1 < lap || (e.lap + 1 == lap && e.off < end)
}

fn write_all_at(file: &File, off: u64, data: &[u8]) -> io::Result<()> {
    let mut done = 0;
    while done < data.len() {
        let n = file.seek_write(&data[done..], off + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        done += n;
    }
    Ok(())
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

    #[test]
    fn trim_keeps_fresh_session_and_missing_codec_never_panics() {
        let (mut r, dir) = ring("b1-codec", 1 << 20, 5 * T);
        let mut video = 0;
        for i in 0..20 {
            video = r.session(h264());
            r.append(VIDEO, video, i * T, T, true, &[1]).unwrap();
        }
        // Brand-new audio session that has not emitted its first packet yet.
        let fresh_audio = r.session(aac());
        // A keyframe triggers trim while `fresh_audio` still has zero indexed packets.
        r.append(VIDEO, video, 20 * T, T, true, &[1]).unwrap();
        r.append(1, fresh_audio, 20 * T, T, true, &[2]).unwrap();
        let w = r.window(15 * T, 21 * T).unwrap();
        assert_eq!(w.audio.len(), 1);

        // Even if a codec entry is missing, append rejects it and window never panics.
        assert!(r.append(1, 9999, 21 * T, T, true, &[3]).is_err());
        r.codecs.remove(&fresh_audio);
        let w = r.window(15 * T, 21 * T).unwrap();
        assert!(w.audio.is_empty());
        r.codecs.remove(&video);
        let w = r.window(15 * T, 21 * T).unwrap();
        assert!(w.video.entries.iter().all(|e| e.session != video));
        r.codecs.clear();
        assert!(r.window(15 * T, 21 * T).is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn partial_write_invalidates_overlapped_packet() {
        let (mut r, dir) = ring("b2-partial", 1000, 1000 * T);
        let s = r.session(h264());
        r.append(VIDEO, s, 0, T, true, &bytes(0, 200)).unwrap();
        let old = r.window(0, T).unwrap().video.entries[0];
        assert!(r.intact(&old));
        for i in 1..5 {
            r.append(VIDEO, s, i * T, T, false, &bytes(i as u32, 200))
                .unwrap();
        }
        // Next write wraps to offset 0, partially overwrites `old`, then fails.
        let entry = Entry {
            track: VIDEO,
            session: s,
            pts: 5 * T,
            duration: T,
            key: false,
            lap: 0,
            off: 0,
            len: 200,
        };
        let res = r.append_with(entry, &bytes(5, 200), |file, off, d| {
            file.seek_write(&d[..50], off)?;
            Err(io::Error::other("disk full"))
        });
        assert!(res.is_err());
        assert!(
            !r.intact(&old),
            "a partial write must invalidate the overwritten packet"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn still_screen_keeps_newest_video_gop_when_audio_wraps() {
        let (mut r, dir) = ring("b3-still", 1000, 1000 * T);
        let v = r.session(h264());
        let a1 = r.session(aac());
        let a2 = r.session(aac());
        let a3 = r.session(aac());
        let key_data = bytes(100, 80);
        let delta_data = bytes(101, 40);
        r.append(VIDEO, v, 0, T, true, &key_data).unwrap();
        r.append(VIDEO, v, T, T, false, &delta_data).unwrap();
        // Flood all three audio tracks across several full laps of the ring.
        for i in 0..80i64 {
            for (track, sess) in [(1, a1), (2, a2), (3, a3)] {
                r.append(track, sess, i * T, T, true, &bytes(i as u32, 30))
                    .unwrap();
            }
        }
        let w = r.window(50 * T, 80 * T).unwrap();
        assert_eq!(w.video.entries.len(), 2);
        assert!(w.video.entries[0].key);
        assert_eq!(content(&r, &w.video.entries[0]), key_data);
        assert_eq!(content(&r, &w.video.entries[1]), delta_data);
        assert_eq!(w.audio.len(), 3);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn pause_and_resume_gaps_are_never_bridged() {
        let (mut r, dir) = ring("b5-gap", 1 << 20, 1000 * T);
        let v1 = r.session(h264());
        let a1 = r.session(aac());
        for i in 0..10 {
            r.append(VIDEO, v1, i * T, T, i % 2 == 0, &[1]).unwrap();
            r.append(1, a1, i * T, T, true, &[2]).unwrap();
        }
        // Pause at 10 s.
        r.stop(10 * T);
        // Immediate save at 10 s still gets the 10 s recorded before the pause.
        let w = r.window(0, 10 * T).unwrap();
        assert_eq!((w.start, w.end), (0, 10 * T));
        // Saving 25 s later while still paused must not fabricate video into the pause.
        assert!(r.window(25 * T, 35 * T).is_none());
        let w = r.window(5 * T, 35 * T).unwrap();
        assert_eq!((w.start, w.end), (5 * T, 10 * T));

        // Resume at 35 s: before a new keyframe arrives, saving must not reuse pre-pause video.
        r.resume();
        assert!(r.window(6 * T, 36 * T).is_none());

        // New video and audio after resume (36..39 s): a 30 s save starts at 36 s, length 3 s.
        let v2 = r.session(h264());
        let a2 = r.session(aac());
        for i in 36..39 {
            r.append(VIDEO, v2, i * T, T, i == 36, &[3]).unwrap();
            r.append(1, a2, i * T, T, true, &[4]).unwrap();
        }
        let w = r.window(9 * T, 39 * T).unwrap();
        assert_eq!((w.start, w.end), (36 * T, 39 * T));
        assert_eq!(w.video.entries.len(), 3);
        assert_eq!(w.audio[0].entries.len(), 3);
        assert!(w.audio[0].entries.iter().all(|e| e.pts >= 36 * T));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn still_screen_trims_old_audio_while_keeping_newest_video_gop() {
        // Large file so audio never wraps; keep is 10 s.
        let (mut r, dir) = ring("c1-still-trim", 1 << 20, 10 * T);
        let v = r.session(h264());
        let a = r.session(aac());
        let key_data = bytes(1, 64);
        let delta_data = bytes(2, 32);
        r.append(VIDEO, v, 0, T, true, &key_data).unwrap();
        r.append(VIDEO, v, T, T, false, &delta_data).unwrap();
        // 100 s of audio at 10 packets/s on a still screen.
        for i in 0..1000i64 {
            r.append(1, a, i * (T / 10), T / 10, true, &bytes(i as u32, 20))
                .unwrap();
        }
        assert!(
            r.index.len() < 150,
            "index grew unbounded on still screen: {}",
            r.index.len()
        );
        assert_eq!(
            r.newest_key,
            r.index.iter().rposition(|e| e.track == VIDEO && e.key)
        );
        let w = r.window(90 * T, 100 * T).unwrap();
        assert_eq!(w.video.entries.len(), 2);
        assert_eq!(content(&r, &w.video.entries[0]), key_data);
        assert_eq!(content(&r, &w.video.entries[1]), delta_data);
        assert_eq!(w.audio[0].entries.len(), 100);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn pin_protects_keyframe_before_queued_save_from_trim() {
        let (mut r, dir) = ring("c2-pin", 1 << 20, 10 * T);
        let v = r.session(h264());
        let a = r.session(aac());
        for i in 0..=20i64 {
            r.append(VIDEO, v, i * T, T, i % 5 == 0, &bytes(i as u32, 20))
                .unwrap();
            r.append(1, a, i * T, T, true, &bytes(i as u32, 10))
                .unwrap();
        }
        // Pin a queued save starting at 12 s (needs the keyframe at 10 s), then advance to 30 s.
        r.set_pin(Some(12 * T));
        for i in 21..=30i64 {
            r.append(VIDEO, v, i * T, T, i % 5 == 0, &bytes(i as u32, 20))
                .unwrap();
            r.append(1, a, i * T, T, true, &bytes(i as u32, 10))
                .unwrap();
        }
        let w = r.window(12 * T, 22 * T).unwrap();
        assert_eq!(w.start, 12 * T);
        assert_eq!(w.video.entries[0].pts, 10 * T);
        assert_eq!(w.audio[0].entries.len(), 10);

        // Once unpinned, trimming drops the old history.
        r.set_pin(None);
        r.append(VIDEO, v, 35 * T, T, true, &bytes(35, 20)).unwrap();
        assert_eq!(r.index.front().unwrap().pts, 25 * T);
        assert_eq!(
            r.newest_key,
            r.index.iter().rposition(|e| e.track == VIDEO && e.key)
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn shrinking_keeps_the_newest_packets_single_and_wrapped() {
        // Single lap: 20 packets of 100 B in a 2000 B ring, then shrink to 500 B.
        let (mut r, dir) = ring("x2-shrink-single", 2000, 1000 * T);
        let s = r.session(h264());
        for i in 0..20u32 {
            r.append(VIDEO, s, i as i64 * T, T, true, &bytes(i, 100))
                .unwrap();
        }
        r.reserve(500).unwrap();
        let pts: Vec<i64> = r.index.iter().map(|e| e.pts / T).collect();
        assert_eq!(pts, vec![15, 16, 17, 18, 19]);
        for e in &r.index {
            assert!(r.intact(e));
            let tag = u32::from_le_bytes(content(&r, e)[..4].try_into().unwrap());
            assert_eq!(tag as i64 * T, e.pts);
        }
        std::fs::remove_dir_all(dir).ok();

        // Wrapped across two laps: 1000 B ring with 12 packets of 100 B (2..10 in lap 0,
        // 10..12 in lap 1), then shrink to 500 B -> keeps 7, 8, 9, 10, 11.
        let (mut r, dir) = ring("x2-shrink-wrap", 1000, 1000 * T);
        let s = r.session(h264());
        for i in 0..12u32 {
            r.append(VIDEO, s, i as i64 * T, T, true, &bytes(i, 100))
                .unwrap();
        }
        r.reserve(500).unwrap();
        let pts: Vec<i64> = r.index.iter().map(|e| e.pts / T).collect();
        assert_eq!(pts, vec![7, 8, 9, 10, 11]);
        for e in &r.index {
            assert!(r.intact(e));
            let tag = u32::from_le_bytes(content(&r, e)[..4].try_into().unwrap());
            assert_eq!(tag as i64 * T, e.pts);
        }
        // Further writes must evict the oldest kept packets (7, 8) first, keeping 9, 10, 11.
        for i in 12..14u32 {
            r.append(VIDEO, s, i as i64 * T, T, true, &bytes(i, 100))
                .unwrap();
        }
        let pts: Vec<i64> = r.index.iter().map(|e| e.pts / T).collect();
        assert_eq!(pts, vec![9, 10, 11, 12, 13]);
        for e in &r.index {
            assert!(r.intact(e));
            let tag = u32::from_le_bytes(content(&r, e)[..4].try_into().unwrap());
            assert_eq!(tag as i64 * T, e.pts);
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
