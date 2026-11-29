//! Just enough MP4 to turn a window of the replay buffer into a clip without re-encoding: one
//! video track and any number of audio tracks, laid on one timeline and written fast-start
//! (index first, so Discord and browsers play it immediately).

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use crate::ring::{Entry, Window};

/// 100 ns units, the clock every packet is stamped with.
const TICKS: i64 = 10_000_000;
const VIDEO_TIMESCALE: u32 = 90_000;
const MOVIE_TIMESCALE: u32 = 1000;
/// How far apart the hidden frames before a clip's first second are placed (see `video_times`).
const HIDDEN_STEP: i64 = TICKS / 100;
/// The longest hidden lead-in kept at its real timing.
const MAX_LEAD: i64 = 10 * TICKS;

/// What a track's packets are, as the sample description needs it. New codecs (HEVC, AV1)
/// add a variant and its sample entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    H264 {
        width: u16,
        height: u16,
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    /// AAC with its AudioSpecificConfig.
    Aac {
        config: Vec<u8>,
        channels: u16,
        rate: u32,
    },
}

impl Codec {
    fn timescale(&self) -> u32 {
        match self {
            Codec::H264 { .. } => VIDEO_TIMESCALE,
            Codec::Aac { rate, .. } => *rate,
        }
    }

    fn is_video(&self) -> bool {
        matches!(self, Codec::H264 { .. })
    }

    /// The sample entry box (avc1 / mp4a) for the track's stsd.
    fn sample_entry(&self) -> Vec<u8> {
        let mut b = Vec::new();
        match self {
            Codec::H264 {
                width,
                height,
                sps,
                pps,
            } => put_box(&mut b, b"avc1", |b| {
                b.extend_from_slice(&[0; 6]);
                b.extend_from_slice(&1u16.to_be_bytes()); // data reference index
                b.extend_from_slice(&[0; 16]);
                b.extend_from_slice(&width.to_be_bytes());
                b.extend_from_slice(&height.to_be_bytes());
                u32s(b, &[0x48_0000, 0x48_0000, 0]); // 72 dpi, reserved
                b.extend_from_slice(&1u16.to_be_bytes()); // frame count
                b.extend_from_slice(&[0; 32]); // compressor name
                b.extend_from_slice(&[0x00, 0x18, 0xFF, 0xFF]); // depth 24, pre-defined -1
                put_box(b, b"avcC", |b| {
                    b.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xFF, 0xE1]);
                    b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
                    b.extend_from_slice(sps);
                    b.push(1);
                    b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
                    b.extend_from_slice(pps);
                    if matches!(sps[1], 100 | 110 | 122 | 144) {
                        // 4:2:0, 8-bit, no SPS extensions.
                        b.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0]);
                    }
                });
                // BT.709 limited range, the same as the stream says, for players that only
                // read the container.
                put_box(b, b"colr", |b| {
                    b.extend_from_slice(b"nclx");
                    b.extend_from_slice(&[0, 1, 0, 1, 0, 1, 0]);
                });
            }),
            Codec::Aac {
                config,
                channels,
                rate,
            } => put_box(&mut b, b"mp4a", |b| {
                b.extend_from_slice(&[0; 6]);
                b.extend_from_slice(&1u16.to_be_bytes());
                b.extend_from_slice(&[0; 8]);
                b.extend_from_slice(&channels.to_be_bytes());
                b.extend_from_slice(&16u16.to_be_bytes());
                b.extend_from_slice(&[0; 4]);
                u32s(b, &[rate << 16]);
                put_box(b, b"esds", |b| {
                    u32s(b, &[0]);
                    let specific = descriptor(5, config);
                    let mut decoder = vec![0x40, 0x15, 0, 0, 0];
                    u32s(&mut decoder, &[0, 0]); // max and average bitrate: unknown
                    decoder.extend_from_slice(&specific);
                    let mut es = vec![0, 0, 0];
                    es.extend_from_slice(&descriptor(4, &decoder));
                    es.extend_from_slice(&descriptor(6, &[2]));
                    b.extend_from_slice(&descriptor(3, &es));
                });
            }),
        }
        b
    }
}

/// An MPEG-4 descriptor with a one-byte length (every one here is under 128 bytes).
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut d = vec![tag, body.len() as u8];
    d.extend_from_slice(body);
    d
}

/// The NAL units of an Annex B buffer, without start codes or trailing zero bytes.
pub fn nal_units(annexb: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= annexb.len() {
        if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(annexb.len(), |&next| next - 3);
        let mut unit = &annexb[s..end];
        while let [rest @ .., 0] = unit {
            unit = rest;
        }
        if !unit.is_empty() {
            units.push(unit);
        }
    }
    units
}

/// An H.264 SPS and PPS.
pub type ParameterSets = (Vec<u8>, Vec<u8>);

/// An encoder's Annex B access unit as an MP4 sample (4-byte lengths), with the SPS and PPS
/// it carried. Parameter sets and delimiters stay out of the sample: they live in the sample
/// description.
pub fn h264_sample(annexb: &[u8]) -> (Vec<u8>, Option<ParameterSets>) {
    let (mut sample, mut sps, mut pps) = (Vec::with_capacity(annexb.len()), None, None);
    for unit in nal_units(annexb) {
        match unit[0] & 0x1F {
            7 => sps = Some(unit.to_vec()),
            8 => pps = Some(unit.to_vec()),
            9 => {}
            _ => {
                sample.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                sample.extend_from_slice(unit);
            }
        }
    }
    (sample, sps.zip(pps))
}

fn put_box(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(kind);
    body(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn u32s(out: &mut Vec<u8>, values: &[u32]) {
    values
        .iter()
        .for_each(|v| out.extend_from_slice(&v.to_be_bytes()));
}

fn scale(ticks: i64, timescale: u32) -> i64 {
    let n = ticks as i128 * timescale as i128;
    // Rounded to nearest, so steps of 1024 audio frames stay exactly 1024.
    ((n + n.signum() * TICKS as i128 / 2) / TICKS as i128) as i64
}

/// One track ready to write: samples in decode order with durations in `timescale` units.
struct Out<'a> {
    codec: &'a Codec,
    timescale: u32,
    entries: &'a [Entry],
    dts: Vec<u64>,
    durations: Vec<u32>,
    /// Where the first sample lands on the clip timeline: positive delays the track (an empty
    /// edit), negative hides its start (decoded, not shown).
    start: i64,
}

impl Out<'_> {
    fn length(&self) -> u64 {
        self.dts
            .last()
            .map_or(0, |d| d + *self.durations.last().unwrap() as u64)
    }
}

/// Decode times for the video samples, from the keyframe the clip decodes from. Frames before
/// `origin` are decoded but hidden. When that lead-in is long (a still screen whose keyframe
/// is from long ago) they are packed just before `origin`, so it neither overflows the edit
/// list nor makes players wait through it. The last frame before `origin` is still the picture
/// shown at `origin`.
fn video_times(entries: &[Entry], origin: i64) -> Vec<i64> {
    if origin - entries[0].pts <= MAX_LEAD {
        return entries.iter().map(|e| e.pts).collect();
    }
    let hidden = entries.iter().filter(|e| e.pts < origin).count() as i64;
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            if (i as i64) < hidden {
                e.pts.max(origin - (hidden - i as i64) * HIDDEN_STEP)
            } else {
                e.pts
            }
        })
        .collect()
}

fn layout<'a>(codec: &'a Codec, entries: &'a [Entry], origin: i64, end: i64) -> Out<'a> {
    let ts = codec.timescale();
    let times: Vec<i64> = if codec.is_video() {
        video_times(entries, origin)
    } else {
        entries.iter().map(|e| e.pts).collect()
    };
    let base = times[0];
    let mut dts: Vec<u64> = Vec::with_capacity(times.len());
    for (i, &t) in times.iter().enumerate() {
        let mut d = scale(t - base, ts) as u64;
        if let Some(&prev) = dts.last() {
            // Sound packets are back to back: 1024 frames stay exactly 1024 although their
            // 100 ns stamps drift by a fraction each.
            let next = prev + scale(entries[i - 1].duration, ts) as u64;
            if !codec.is_video() && d.abs_diff(next) <= 2 {
                d = next;
            }
            // Rounding must never move time backwards.
            d = d.max(prev + 1);
        }
        dts.push(d);
    }
    let mut durations: Vec<u32> = dts.windows(2).map(|w| (w[1] - w[0]) as u32).collect();
    let last = if codec.is_video() {
        // A still screen sends no frames: the last one is held until the clip ends.
        (scale(end - base, ts) as u64).saturating_sub(*dts.last().unwrap())
    } else {
        scale(entries.last().unwrap().duration, ts) as u64
    };
    durations.push(last.max(1) as u32);
    Out {
        codec,
        timescale: ts,
        entries,
        dts,
        durations,
        start: scale(base - origin, ts),
    }
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

/// Writes `window` as an MP4 at `out`, through a `.part` file, reading each packet's bytes with
/// `read`. Returns the clip's length in 100 ns units.
pub fn write_clip(
    window: &Window,
    mut read: impl FnMut(&Entry, &mut Vec<u8>) -> io::Result<()>,
    out: &Path,
) -> io::Result<i64> {
    let length = window.end - window.start;
    let mut tracks = vec![layout(
        &window.video.codec,
        &window.video.entries,
        window.start,
        window.end,
    )];
    for a in window.audio.iter().filter(|a| !a.entries.is_empty()) {
        tracks.push(layout(&a.codec, &a.entries, window.start, window.end));
    }
    let movie_length = scale(length, MOVIE_TIMESCALE) as u32;

    // Interleave tracks by time so players read the file front to back.
    let mut order: Vec<(usize, usize)> = tracks
        .iter()
        .enumerate()
        .flat_map(|(t, tr)| (0..tr.entries.len()).map(move |i| (t, i)))
        .collect();
    order.sort_by_key(|&(t, i)| {
        let tr = &tracks[t];
        (tr.dts[i] as i128 + tr.start as i128) * 1_000_000 / tr.timescale as i128
    });
    let payload: u64 = order
        .iter()
        .map(|&(t, i)| tracks[t].entries[i].len as u64)
        .sum();
    let wide = payload > u32::MAX as u64 / 2;
    let header = if payload + 8 > u32::MAX as u64 { 16 } else { 8 };
    let place = |base: u64| {
        let mut offsets: Vec<Vec<u64>> = tracks.iter().map(|t| vec![0; t.entries.len()]).collect();
        let mut at = base;
        for &(t, i) in &order {
            offsets[t][i] = at;
            at += tracks[t].entries[i].len as u64;
        }
        offsets
    };
    // The moov size does not depend on the offset values, so lay it out once to learn its size.
    let moov_len = moov(&tracks, &place(0), wide, movie_length).len() as u64;
    let base = FTYP.len() as u64 + moov_len + header;
    let moov = moov(&tracks, &place(base), wide, movie_length);
    crate::write_through_part(out, |part| -> io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(part)?);
        w.write_all(FTYP)?;
        w.write_all(&moov)?;
        if header == 16 {
            w.write_all(&1u32.to_be_bytes())?;
            w.write_all(b"mdat")?;
            w.write_all(&(payload + 16).to_be_bytes())?;
        } else {
            w.write_all(&(payload as u32 + 8).to_be_bytes())?;
            w.write_all(b"mdat")?;
        }
        let mut buf = Vec::new();
        for &(t, i) in &order {
            let e = &tracks[t].entries[i];
            read(e, &mut buf)?;
            if buf.len() != e.len as usize {
                return Err(io::Error::other("replay buffer packet has the wrong size"));
            }
            w.write_all(&buf)?;
        }
        w.flush()?;
        // On disk before it takes the clip's name, so a power cut cannot leave an empty clip.
        w.get_ref().sync_all()
    })?;
    Ok(length)
}

fn moov(tracks: &[Out], offsets: &[Vec<u64>], wide: bool, movie_length: u32) -> Vec<u8> {
    let mut b = Vec::new();
    put_box(&mut b, b"moov", |b| {
        put_box(b, b"mvhd", |b| {
            u32s(b, &[0, 0, 0, MOVIE_TIMESCALE, movie_length, 0x10000]);
            b.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // volume 1.0 + reserved
            u32s(b, &MATRIX);
            u32s(b, &[0; 6]);
            u32s(b, &[tracks.len() as u32 + 1]);
        });
        let mut audio_seen = false;
        for (id, t) in tracks.iter().enumerate() {
            let video = t.codec.is_video();
            let (w, h) = match t.codec {
                Codec::H264 { width, height, .. } => (*width as u32, *height as u32),
                _ => (0, 0),
            };
            // Audio tracks form one alternate group; the first plays by default.
            let enabled = video || !audio_seen;
            audio_seen |= !video;
            put_box(b, b"trak", |b| {
                put_box(b, b"tkhd", |b| {
                    let flags = if enabled { 3 } else { 2 };
                    u32s(b, &[flags, 0, 0, id as u32 + 1, 0, movie_length, 0, 0]);
                    let group = if video { 0 } else { 1 };
                    let volume = if video { 0 } else { 0x0100 };
                    u32s(b, &[group, volume << 16]);
                    u32s(b, &MATRIX);
                    u32s(b, &[w << 16, h << 16]);
                });
                put_box(b, b"edts", |b| edit_list(b, t, movie_length));
                put_box(b, b"mdia", |b| {
                    put_box(b, b"mdhd", |b| {
                        u32s(b, &[0, 0, 0, t.timescale, t.length() as u32]);
                        b.extend_from_slice(&[0x55, 0xC4, 0, 0]); // language "und"
                    });
                    put_box(b, b"hdlr", |b| {
                        u32s(b, &[0, 0]);
                        b.extend_from_slice(if video { b"vide" } else { b"soun" });
                        u32s(b, &[0, 0, 0]);
                        // Editors list the tracks by this name.
                        let name: &[u8] = match t.entries[0].track {
                            _ if video => b"Video\0",
                            crate::audio::GAME => b"Game\0",
                            crate::audio::MIC => b"Microphone\0",
                            _ => b"Mix\0",
                        };
                        b.extend_from_slice(name);
                    });
                    put_box(b, b"minf", |b| {
                        if video {
                            put_box(b, b"vmhd", |b| u32s(b, &[1, 0, 0]));
                        } else {
                            put_box(b, b"smhd", |b| u32s(b, &[0, 0]));
                        }
                        put_box(b, b"dinf", |b| {
                            put_box(b, b"dref", |b| {
                                u32s(b, &[0, 1]);
                                put_box(b, b"url ", |b| u32s(b, &[1]));
                            });
                        });
                        put_box(b, b"stbl", |b| stbl(b, t, &offsets[id], wide));
                    });
                });
            });
        }
    });
    b
}

/// The part of the media shown: an empty edit delays a late track, a media offset skips the
/// decoded-but-hidden lead-in, and nothing plays past the clip's end. MP4 sample tables always
/// start at zero, so without the edit list a track would play early.
fn edit_list(b: &mut Vec<u8>, t: &Out, movie_length: u32) {
    let delay = scale(t.start.max(0) * TICKS / t.timescale as i64, MOVIE_TIMESCALE) as u32;
    let skip = (-t.start).max(0) as u64;
    let media = scale(
        (t.length().saturating_sub(skip) as i128 * TICKS as i128 / t.timescale as i128) as i64,
        MOVIE_TIMESCALE,
    ) as u32;
    let shown = media.min(movie_length.saturating_sub(delay));
    put_box(b, b"elst", |b| {
        let delayed = delay > 0;
        u32s(b, &[0, 1 + delayed as u32]);
        if delayed {
            u32s(b, &[delay, u32::MAX, 0x10000]); // empty edit
        }
        u32s(b, &[shown, skip as u32, 0x10000]);
    });
}

fn stbl(b: &mut Vec<u8>, t: &Out, offsets: &[u64], wide: bool) {
    put_box(b, b"stsd", |b| {
        u32s(b, &[0, 1]);
        b.extend_from_slice(&t.codec.sample_entry());
    });
    let mut stts: Vec<(u32, u32)> = Vec::new();
    for &d in &t.durations {
        match stts.last_mut() {
            Some((n, last)) if *last == d => *n += 1,
            _ => stts.push((1, d)),
        }
    }
    put_box(b, b"stts", |b| {
        u32s(b, &[0, stts.len() as u32]);
        stts.iter().for_each(|&(n, d)| u32s(b, &[n, d]));
    });
    if t.entries.iter().any(|e| !e.key) {
        let keys: Vec<u32> = t
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.key)
            .map(|(i, _)| i as u32 + 1)
            .collect();
        put_box(b, b"stss", |b| {
            u32s(b, &[0, keys.len() as u32]);
            u32s(b, &keys);
        });
    }
    // One sample per chunk, all with the one sample description.
    put_box(b, b"stsc", |b| u32s(b, &[0, 1, 1, 1, 1]));
    put_box(b, b"stsz", |b| {
        u32s(b, &[0, 0, t.entries.len() as u32]);
        t.entries.iter().for_each(|e| u32s(b, &[e.len]));
    });
    if wide {
        put_box(b, b"co64", |b| {
            u32s(b, &[0, offsets.len() as u32]);
            offsets
                .iter()
                .for_each(|o| b.extend_from_slice(&o.to_be_bytes()));
        });
    } else {
        put_box(b, b"stco", |b| {
            u32s(b, &[0, offsets.len() as u32]);
            offsets.iter().for_each(|&o| u32s(b, &[o as u32]));
        });
    }
}

const FTYP: &[u8] = &[
    0, 0, 0, 28, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0, 0, 2, 0, b'i', b's', b'o',
    b'm', b'i', b's', b'o', b'2', b'a', b'v', b'c', b'1',
];

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::ring::Part;

    /// Child boxes of `b` as (type, payload).
    pub fn boxes(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + 8 <= b.len() {
            let size = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
            assert!(size >= 8 && at + size <= b.len(), "bad box size");
            out.push((b[at + 4..at + 8].try_into().unwrap(), &b[at + 8..at + size]));
            at += size;
        }
        out
    }

    pub fn find<'a>(b: &'a [u8], path: &[&[u8; 4]]) -> Vec<&'a [u8]> {
        let mut level = vec![b];
        for kind in path {
            level = level
                .into_iter()
                .flat_map(|b| {
                    boxes(b)
                        .into_iter()
                        .filter(|(k, _)| k == *kind)
                        .map(|(_, p)| p)
                })
                .collect();
        }
        level
    }

    pub fn be32(b: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// A parsed track: timescale, sample count, stts runs, edit list (duration, media time)
    /// pairs, stsd payload.
    pub struct Parsed {
        pub timescale: u32,
        pub durations: Vec<u32>,
        pub edits: Vec<(u32, i32)>,
        pub keys: Option<Vec<u32>>,
        pub stsd: Vec<u8>,
        pub tkhd_duration: u32,
    }

    pub fn tracks(file: &[u8]) -> Vec<Parsed> {
        find(file, &[b"moov", b"trak"])
            .into_iter()
            .map(|trak| {
                let mdhd = find(trak, &[b"mdia", b"mdhd"])[0];
                let stbl = find(trak, &[b"mdia", b"minf", b"stbl"])[0];
                let stts = find(stbl, &[b"stts"])[0];
                let mut durations = Vec::new();
                for i in 0..be32(stts, 4) as usize {
                    let (n, d) = (be32(stts, 8 + i * 8), be32(stts, 12 + i * 8));
                    durations.extend(std::iter::repeat_n(d, n as usize));
                }
                let elst = find(trak, &[b"edts", b"elst"])[0];
                let edits = (0..be32(elst, 4) as usize)
                    .map(|i| (be32(elst, 8 + i * 12), be32(elst, 12 + i * 12) as i32))
                    .collect();
                let keys = find(stbl, &[b"stss"]).first().map(|s| {
                    (0..be32(s, 4) as usize)
                        .map(|i| be32(s, 8 + i * 4))
                        .collect()
                });
                Parsed {
                    timescale: be32(mdhd, 12),
                    durations,
                    edits,
                    keys,
                    stsd: find(stbl, &[b"stsd"])[0].to_vec(),
                    tkhd_duration: be32(find(trak, &[b"tkhd"])[0], 20),
                }
            })
            .collect()
    }

    pub fn h264() -> Codec {
        Codec::H264 {
            width: 1920,
            height: 1080,
            sps: vec![0x67, 100, 0, 40, 0xAC],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        }
    }

    pub fn aac() -> Codec {
        Codec::Aac {
            config: vec![0x11, 0x90],
            channels: 2,
            rate: 48_000,
        }
    }

    fn entry(track: u8, pts: i64, duration: i64, key: bool, len: u32) -> Entry {
        Entry {
            track,
            session: 1,
            pts,
            duration,
            key,
            lap: 0,
            off: 0,
            len,
        }
    }

    const FRAME: i64 = TICKS / 60;
    const AAC: i64 = 1024 * TICKS / 48_000;

    fn write(window: &Window, name: &str) -> (Vec<u8>, i64) {
        let dir = std::env::temp_dir().join(format!("clipper-mp4-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("clip.mp4");
        let length = write_clip(
            window,
            |e, buf| {
                buf.clear();
                buf.resize(e.len as usize, e.track);
                Ok(())
            },
            &out,
        )
        .unwrap();
        let bytes = std::fs::read(&out).unwrap();
        std::fs::remove_dir_all(dir).ok();
        (bytes, length)
    }

    #[test]
    fn annex_b_becomes_length_prefixed_and_yields_the_parameter_sets() {
        let au = [
            0, 0, 0, 1, 9, 0xF0, // AUD
            0, 0, 0, 1, 0x67, 100, 0, 40, // SPS
            0, 0, 1, 0x68, 0xEE, // PPS
            0, 0, 1, 0x65, 1, 2, 3, 0, 0, // IDR slice with trailing zeros
        ];
        let (sample, sets) = h264_sample(&au);
        assert_eq!(sample, [0, 0, 0, 4, 0x65, 1, 2, 3]);
        assert_eq!(sets, Some((vec![0x67, 100, 0, 40], vec![0x68, 0xEE])));
        let (p, sets) = h264_sample(&[0, 0, 1, 0x41, 9, 9]);
        assert_eq!((p, sets), (vec![0, 0, 0, 3, 0x41, 9, 9], None));
    }

    #[test]
    fn clip_has_one_video_and_every_audio_track_with_exact_timing() {
        // 12 s of 60 fps video with a keyframe every second; two audio tracks; the clip is the
        // last 10 s, so it decodes from the 2 s keyframe and hides 0.5 s... of the 2.5 s start.
        let t0 = 1_000 * TICKS;
        let video: Vec<Entry> = (0..600)
            .map(|i| entry(0, t0 + 2 * TICKS + i * TICKS / 60, FRAME, i % 60 == 0, 100))
            .collect();
        let audio = |track: u8| -> Vec<Entry> {
            (0..)
                .map(|i| entry(track, t0 + 2 * TICKS + TICKS / 2 + i * AAC, AAC, true, 10))
                .take_while(|e| e.pts < t0 + 12 * TICKS)
                .collect()
        };
        let window = Window {
            start: t0 + 2 * TICKS + TICKS / 2,
            end: t0 + 12 * TICKS,
            video: Part {
                codec: h264(),
                entries: video,
            },
            audio: vec![
                Part {
                    codec: aac(),
                    entries: audio(1),
                },
                Part {
                    codec: aac(),
                    entries: audio(2),
                },
            ],
        };
        let (file, length) = write(&window, "multi");
        assert_eq!(length, 95 * TICKS / 10);
        let t = tracks(&file);
        assert_eq!(t.len(), 3);
        let (v, a) = (&t[0], &t[1]);
        assert_eq!(v.timescale, 90_000);
        assert_eq!(v.durations.len(), 600);
        assert!(v.durations.iter().all(|&d| d == 1500), "60 fps in 90 kHz");
        assert_eq!(v.keys.as_ref().unwrap()[..2], [1, 61]);
        // Decoding starts on the 2 s keyframe; half a second is hidden.
        assert_eq!(v.edits, vec![(9500, 45_000)]);
        assert_eq!(v.tkhd_duration, 9500);
        assert_eq!(a.timescale, 48_000);
        assert!(
            a.durations.iter().all(|&d| d == 1024),
            "AAC frames in 48 kHz"
        );
        // Audio starts exactly at the clip start and never plays past its end.
        assert_eq!(a.edits.len(), 1);
        assert_eq!(a.edits[0].1, 0);
        assert!(a.edits[0].0 <= 9500);
        assert_eq!(t[1].stsd, t[2].stsd);
        assert_eq!(&t[0].stsd[12..16], b"avc1");
        assert!(find(&t[0].stsd[8..], &[b"avc1"]).len() == 1);
    }

    #[test]
    fn the_mix_plays_by_default_and_separate_tracks_are_named_alternates() {
        let t0 = 10 * TICKS;
        let audio = |track: u8| Part {
            codec: aac(),
            entries: (0..40)
                .map(|i| entry(track, t0 + i * AAC, AAC, true, 10))
                .collect(),
        };
        let window = Window {
            start: t0,
            end: t0 + TICKS / 2,
            video: Part {
                codec: h264(),
                entries: (0..30)
                    .map(|i| entry(0, t0 + i * FRAME, FRAME, i == 0, 10))
                    .collect(),
            },
            audio: vec![audio(1), audio(2), audio(3)],
        };
        let (file, _) = write(&window, "named");
        let traks = find(&file, &[b"moov", b"trak"]);
        let facts: Vec<(u32, u32, &[u8])> = traks
            .iter()
            .map(|trak| {
                let tkhd = find(trak, &[b"tkhd"])[0];
                let hdlr = find(trak, &[b"mdia", b"hdlr"])[0];
                (be32(tkhd, 0) & 0xFF_FFFF, be32(tkhd, 32), &hdlr[24..])
            })
            .collect();
        // Flags: 3 = enabled and in the movie, 2 = in the movie only; audio is alternate group 1.
        assert_eq!(
            facts,
            [
                (3, 0, &b"Video\0"[..]),
                (3, 1, &b"Mix\0"[..]),
                (2, 1, &b"Game\0"[..]),
                (2, 1, &b"Microphone\0"[..]),
            ]
        );
    }

    #[test]
    fn a_still_screen_holds_the_last_frame_to_the_end() {
        // One keyframe at 0 s and one frame at 0.1 s, then nothing until the save at 100 s:
        // a 30 s clip shows the held picture for all 30 s.
        let t0 = 5_000 * TICKS;
        let window = Window {
            start: t0 + 70 * TICKS,
            end: t0 + 100 * TICKS,
            video: Part {
                codec: h264(),
                entries: vec![
                    entry(0, t0, FRAME, true, 50),
                    entry(0, t0 + TICKS / 10, FRAME, false, 50),
                ],
            },
            audio: vec![],
        };
        let (file, length) = write(&window, "still");
        assert_eq!(length, 30 * TICKS);
        let v = &tracks(&file)[0];
        // The hidden frames are packed just before the clip start, not 70 s before it.
        assert_eq!(v.durations[0], 900);
        assert_eq!(v.edits, vec![(30_000, 900 * 2)]);
        let total: u32 = v.durations.iter().sum();
        assert_eq!(
            total,
            900 * 2 + 30 * 90_000,
            "the last frame lasts to the end"
        );
    }

    #[test]
    fn a_late_audio_track_is_delayed_with_an_empty_edit() {
        let t0 = 100 * TICKS;
        let window = Window {
            start: t0,
            end: t0 + 2 * TICKS,
            video: Part {
                codec: h264(),
                entries: (0..120)
                    .map(|i| entry(0, t0 + i * FRAME, FRAME, i == 0, 10))
                    .collect(),
            },
            audio: vec![Part {
                codec: aac(),
                entries: (0..40)
                    .map(|i| entry(1, t0 + TICKS / 4 + i * AAC, AAC, true, 10))
                    .collect(),
            }],
        };
        let (file, _) = write(&window, "late");
        let a = &tracks(&file)[1];
        assert_eq!(a.edits[0], (250, -1));
        assert!(a.edits[1].0 <= 1750);
    }
}
