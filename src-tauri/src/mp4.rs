use serde::Serialize;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

// Sanity cap for a moov box so a corrupted size field cannot OOM the process.
const MAX_MOOV_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct ProbeMeta {
    pub dur: Option<f64>,
    pub fps: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    pub time: f64,
}

#[derive(Debug, Clone, Copy)]
struct BoxSpan<'a> {
    kind: &'a [u8],
    start: usize,
    end: usize,
}

fn read_u32_be(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_be(buf: &[u8], off: usize) -> Option<u64> {
    buf.get(off..off + 8)
        .map(|s| u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

fn iter_boxes(buf: &[u8], mut start: usize, end: usize) -> Vec<BoxSpan<'_>> {
    let mut out = Vec::new();
    while start + 8 <= end && end <= buf.len() {
        let Some(sz32) = read_u32_be(buf, start) else {
            break;
        };
        let kind = &buf[start + 4..start + 8];
        let (size, header) = if sz32 == 1 {
            let Some(sz64) = read_u64_be(buf, start + 8) else {
                break;
            };
            (sz64 as usize, 16)
        } else if sz32 == 0 {
            (end - start, 8)
        } else {
            (sz32 as usize, 8)
        };
        if size < header || start.saturating_add(size) > end {
            break;
        }
        out.push(BoxSpan {
            kind,
            start: start + header,
            end: start + size,
        });
        start += size;
    }
    out
}

fn child<'a>(buf: &'a [u8], mut span: BoxSpan<'a>, path: &[&[u8]]) -> Option<BoxSpan<'a>> {
    for target in path {
        span = iter_boxes(buf, span.start, span.end)
            .into_iter()
            .find(|b| b.kind == *target)?;
    }
    Some(span)
}

pub fn read_moov(file: &mut File) -> Option<Vec<u8>> {
    let file_size = file.metadata().ok()?.len();
    let mut head = [0u8; 16];
    let mut pos: u64 = 0;
    while pos + 8 <= file_size {
        let to_read = (file_size - pos).min(16) as usize;
        file.seek(SeekFrom::Start(pos)).ok()?;
        file.read_exact(&mut head[..to_read]).ok()?;
        let sz32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let kind = &head[4..8];
        let box_size = if sz32 == 1 {
            if to_read < 16 {
                break;
            }
            u64::from_be_bytes([
                head[8], head[9], head[10], head[11], head[12], head[13], head[14], head[15],
            ])
        } else if sz32 == 0 {
            file_size - pos
        } else {
            sz32 as u64
        };
        if box_size < 8 || pos.saturating_add(box_size) > file_size {
            break;
        }
        if kind == b"moov" {
            if box_size > MAX_MOOV_SIZE {
                return None;
            }
            let mut buf = vec![0u8; box_size as usize];
            file.seek(SeekFrom::Start(pos)).ok()?;
            file.read_exact(&mut buf).ok()?;
            return Some(buf);
        }
        pos += box_size;
    }
    None
}

fn video_track(moov: &[u8]) -> Option<BoxSpan<'_>> {
    let root = child(
        moov,
        BoxSpan {
            kind: b"root",
            start: 0,
            end: moov.len(),
        },
        &[b"moov"],
    )?;
    for trak in iter_boxes(moov, root.start, root.end) {
        if trak.kind != b"trak" {
            continue;
        }
        if let Some(hdlr) = child(moov, trak, &[b"mdia", b"hdlr"]) {
            if hdlr.start + 12 <= hdlr.end && &moov[hdlr.start + 8..hdlr.start + 12] == b"vide" {
                return Some(trak);
            }
        }
    }
    None
}

fn media_header(moov: &[u8], trak: BoxSpan<'_>) -> Option<(u32, Option<f64>)> {
    let mdhd = child(moov, trak, &[b"mdia", b"mdhd"])?;
    if mdhd.end - mdhd.start < 20 {
        return None;
    }
    let v1 = moov[mdhd.start] == 1;
    if v1 && mdhd.end - mdhd.start < 32 {
        return None;
    }
    let timescale = read_u32_be(moov, mdhd.start + if v1 { 20 } else { 12 })?;
    if timescale == 0 {
        return None;
    }
    let duration = if v1 {
        read_u64_be(moov, mdhd.start + 24)? as f64
    } else {
        read_u32_be(moov, mdhd.start + 16)? as f64
    };
    let sec = duration / timescale as f64;
    Some((
        timescale,
        if sec.is_finite() && sec > 0.0 {
            Some(sec)
        } else {
            None
        },
    ))
}

pub fn samples(moov: &[u8]) -> Vec<Sample> {
    let Some(trak) = video_track(moov) else {
        return Vec::new();
    };
    let Some((timescale, _)) = media_header(moov, trak) else {
        return Vec::new();
    };
    let Some(stbl) = child(moov, trak, &[b"mdia", b"minf", b"stbl"]) else {
        return Vec::new();
    };
    let (Some(stts), Some(stsz), Some(stsc)) = (
        child(moov, stbl, &[b"stts"]),
        child(moov, stbl, &[b"stsz"]),
        child(moov, stbl, &[b"stsc"]),
    ) else {
        return Vec::new();
    };
    let stco = child(moov, stbl, &[b"stco"]);
    let co64 = child(moov, stbl, &[b"co64"]);
    if stco.is_none() && co64.is_none() {
        return Vec::new();
    }

    let Some(fixed_size) = read_u32_be(moov, stsz.start + 4) else {
        return Vec::new();
    };
    let Some(count) = read_u32_be(moov, stsz.start + 8) else {
        return Vec::new();
    };
    let count = count as usize;
    let mut sizes = Vec::with_capacity(count);
    for i in 0..count {
        let s = if fixed_size != 0 {
            fixed_size
        } else {
            let Some(v) = read_u32_be(moov, stsz.start + 12 + i * 4) else {
                return Vec::new();
            };
            v
        };
        sizes.push(s);
    }

    let mut times = Vec::with_capacity(count);
    let mut dts: u64 = 0;
    let n_stts = read_u32_be(moov, stts.start + 4).unwrap_or(0) as usize;
    for e in 0..n_stts {
        let p = stts.start + 8 + e * 8;
        let (Some(cnt), Some(delta)) = (read_u32_be(moov, p), read_u32_be(moov, p + 4)) else {
            break;
        };
        for _ in 0..cnt {
            if times.len() >= count {
                break;
            }
            times.push(dts as f64 / timescale as f64);
            dts += delta as u64;
        }
    }

    let mut chunk_offsets = Vec::new();
    if let Some(stco_box) = stco {
        let n = read_u32_be(moov, stco_box.start + 4).unwrap_or(0) as usize;
        chunk_offsets.reserve(n);
        for i in 0..n {
            let Some(off) = read_u32_be(moov, stco_box.start + 8 + i * 4) else {
                break;
            };
            chunk_offsets.push(off as u64);
        }
    } else if let Some(co64_box) = co64 {
        let n = read_u32_be(moov, co64_box.start + 4).unwrap_or(0) as usize;
        chunk_offsets.reserve(n);
        for i in 0..n {
            let Some(off) = read_u64_be(moov, co64_box.start + 8 + i * 8) else {
                break;
            };
            chunk_offsets.push(off);
        }
    }

    let n_stsc = read_u32_be(moov, stsc.start + 4).unwrap_or(0) as usize;
    let mut stsc_entries = Vec::with_capacity(n_stsc);
    for i in 0..n_stsc {
        let p = stsc.start + 8 + i * 12;
        if let (Some(first), Some(per_chunk)) = (read_u32_be(moov, p), read_u32_be(moov, p + 4)) {
            stsc_entries.push((first as usize, per_chunk as usize));
        }
    }
    if stsc_entries.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(count);
    let mut e = 0;
    for (c, chunk_off) in chunk_offsets.iter().enumerate() {
        if out.len() >= count {
            break;
        }
        while e + 1 < stsc_entries.len() && stsc_entries[e + 1].0 <= c + 1 {
            e += 1;
        }
        let mut offset = *chunk_off;
        for _ in 0..stsc_entries[e].1 {
            if out.len() >= count {
                break;
            }
            let i = out.len();
            let size = sizes[i];
            let time = *times.get(i).unwrap_or(&0.0);
            out.push(Sample { offset, size, time });
            offset = offset.saturating_add(size as u64);
        }
    }
    out
}

pub fn probe_meta(path: &Path) -> ProbeMeta {
    let Ok(mut file) = File::open(path) else {
        return ProbeMeta {
            dur: None,
            fps: None,
        };
    };
    let Some(moov) = read_moov(&mut file) else {
        return ProbeMeta {
            dur: None,
            fps: None,
        };
    };
    let Some(trak) = video_track(&moov) else {
        return ProbeMeta {
            dur: None,
            fps: None,
        };
    };
    let dur = media_header(&moov, trak).and_then(|(_, d)| d);
    let count = child(&moov, trak, &[b"mdia", b"minf", b"stbl", b"stsz"])
        .and_then(|stsz| {
            if stsz.end - stsz.start >= 12 {
                read_u32_be(&moov, stsz.start + 8)
            } else {
                None
            }
        })
        .unwrap_or(0);
    let fps = match dur {
        Some(d) if d > 0.0 && count > 0 => {
            let f = count as f64 / d;
            if f.is_finite() && f > 0.0 && f <= 240.0 {
                Some(f)
            } else {
                None
            }
        }
        _ => None,
    };
    ProbeMeta { dur, fps }
}

pub fn probe_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let moov = read_moov(&mut file)?;
    let trak = video_track(&moov)?;
    let tkhd = child(&moov, trak, &[b"tkhd"])?;
    if tkhd.end - tkhd.start < 84 {
        return None;
    }
    let v1 = moov[tkhd.start] == 1;
    let w_off = if v1 { 88 } else { 76 };
    if tkhd.end - tkhd.start < w_off + 8 {
        return None;
    }
    let w = read_u32_be(&moov, tkhd.start + w_off)? >> 16;
    let h = read_u32_be(&moov, tkhd.start + w_off + 4)? >> 16;
    if w > 0 && h > 0 {
        Some((w, h))
    } else {
        None
    }
}

pub fn probe_keyframes(path: &Path) -> Vec<f64> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Some(moov) = read_moov(&mut file) else {
        return Vec::new();
    };
    let Some(trak) = video_track(&moov) else {
        return Vec::new();
    };
    let all = samples(&moov);
    let Some(stss) = child(&moov, trak, &[b"mdia", b"minf", b"stbl", b"stss"]) else {
        return all.iter().map(|s| s.time).collect();
    };
    let n = read_u32_be(&moov, stss.start + 4).unwrap_or(0) as usize;
    let mut keys = Vec::with_capacity(n);
    for i in 0..n {
        let Some(idx) = read_u32_be(&moov, stss.start + 8 + i * 4) else {
            break;
        };
        if idx > 0 {
            if let Some(s) = all.get((idx - 1) as usize) {
                keys.push(s.time);
            }
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_probe_sample_video() {
        let p = Path::new("../video/TeslaCam/SavedClips/2026-05-01_14-30-00/2026-05-01_14-30-00-front.mp4");
        if !p.exists() {
            return;
        }
        let meta = probe_meta(p);
        assert_eq!(meta.dur, Some(10.0));
        assert_eq!(meta.fps, Some(24.0));
        assert_eq!(probe_dimensions(p), Some((960, 720)));
        let keys = probe_keyframes(p);
        assert_eq!(keys.len(), 20);
        assert_eq!(keys[0], 0.0);
    }
}
