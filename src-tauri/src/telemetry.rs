use once_cell::sync::Lazy;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use crate::mp4::{read_moov, samples};

const HEAD_BYTES: usize = 512;
const PROBE_FRAMES: usize = 20;
const CACHE_LIMIT: usize = 16;

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryFrame {
    pub speed: f64,
    pub gear: u32,
    pub pedal: f64,
    pub steer: f64,
    #[serde(rename = "blinkL")]
    pub blink_l: bool,
    #[serde(rename = "blinkR")]
    pub blink_r: bool,
    pub brake: bool,
    pub ap: u32,
    pub lat: f64,
    pub lon: f64,
    pub heading: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryData {
    pub t: Vec<f64>,
    pub frames: Vec<TelemetryFrame>,
}

struct CacheEntry {
    file: String,
    sig: String,
    data: Option<TelemetryData>,
}

static CACHE: Lazy<Mutex<VecDeque<CacheEntry>>> = Lazy::new(|| Mutex::new(VecDeque::new()));

fn cache_get(file: &str, sig: &str) -> Option<Option<TelemetryData>> {
    let mut cache = CACHE.lock().ok()?;
    let pos = cache.iter().position(|e| e.file == file && e.sig == sig)?;
    let entry = cache.remove(pos)?;
    let out = entry.data.clone();
    cache.push_back(entry);
    Some(out)
}

fn cache_set(file: &str, sig: &str, data: Option<TelemetryData>) {
    let Ok(mut cache) = CACHE.lock() else {
        return;
    };
    cache.retain(|e| e.file != file);
    cache.push_back(CacheEntry {
        file: file.to_string(),
        sig: sig.to_string(),
        data,
    });
    while cache.len() > CACHE_LIMIT {
        cache.pop_front();
    }
}

fn unescape_rbsp(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &byte in b {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn decode_meta(b: &[u8]) -> Option<TelemetryFrame> {
    let mut m = TelemetryFrame {
        speed: 0.0,
        gear: 0,
        pedal: 0.0,
        steer: 0.0,
        blink_l: false,
        blink_r: false,
        brake: false,
        ap: 0,
        lat: 0.0,
        lon: 0.0,
        heading: 0.0,
    };
    let mut i = 0;
    let read_varint = |idx: &mut usize| -> u64 {
        let mut r: u64 = 0;
        let mut s = 0u32;
        while *idx < b.len() {
            let c = b[*idx];
            *idx += 1;
            if s < 64 {
                r |= ((c & 0x7f) as u64) << s;
            }
            s += 7;
            if c < 0x80 {
                break;
            }
        }
        r
    };

    while i < b.len() {
        let key = read_varint(&mut i);
        let field = key / 8;
        let wire = key & 7;
        match wire {
            0 => {
                let v = read_varint(&mut i);
                match field {
                    2 => m.gear = v as u32,
                    7 => m.blink_l = v != 0,
                    8 => m.blink_r = v != 0,
                    9 => m.brake = v != 0,
                    10 => m.ap = v as u32,
                    _ => {}
                }
            }
            1 => {
                if i + 8 > b.len() {
                    return None;
                }
                let v = f64::from_le_bytes([
                    b[i], b[i + 1], b[i + 2], b[i + 3], b[i + 4], b[i + 5], b[i + 6], b[i + 7],
                ]);
                i += 8;
                match field {
                    4 => m.speed = v,
                    5 => m.pedal = v,
                    6 => m.steer = v,
                    11 => m.lat = v,
                    12 => m.lon = v,
                    13 => m.heading = v,
                    _ => {}
                }
            }
            2 => {
                let len = read_varint(&mut i) as usize;
                if i.saturating_add(len) > b.len() {
                    return None;
                }
                i += len;
            }
            5 => {
                if i + 4 > b.len() {
                    return None;
                }
                let v = f32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as f64;
                i += 4;
                match field {
                    4 => m.speed = v,
                    5 => m.pedal = v,
                    6 => m.steer = v,
                    11 => m.lat = v,
                    12 => m.lon = v,
                    13 => m.heading = v,
                    _ => {}
                }
            }
            _ => return None,
        }
    }
    Some(m)
}

fn sei_payload(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.len() < 6 || (nal[0] & 0x1f) != 6 || nal[1] != 5 {
        return None;
    }
    let mut i = 2;
    while i < nal.len() && nal[i] == 0xff {
        i += 1;
    }
    i += 1;
    let magic = i;
    while i < nal.len() && nal[i] == 0x42 {
        i += 1;
    }
    if i == magic || i >= nal.len() || nal[i] != 0x69 {
        return None;
    }
    if i + 1 >= nal.len() - 1 {
        return None;
    }
    Some(unescape_rbsp(&nal[i + 1..nal.len() - 1]))
}

pub fn read_telemetry(path: &Path, range: Option<(f64, f64)>) -> Option<TelemetryData> {
    let key = path.to_string_lossy().to_string();
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let sig = format!("{}:{}", meta.len(), mtime);

    if let Some(cached) = cache_get(&key, &sig) {
        return cached;
    }

    let moov = read_moov(&mut file)?;
    let all = samples(&moov);
    let mut lo = 0usize;
    let mut hi = all.len();
    if let Some((start, end)) = range {
        let from = (start - 0.5).max(0.0);
        let to = end + 0.5;
        while lo < all.len() && all[lo].time < from {
            lo += 1;
        }
        if lo > 0 {
            lo -= 1;
        }
        hi = lo;
        while hi < all.len() && all[hi].time <= to {
            hi += 1;
        }
    }

    let mut t = Vec::new();
    let mut frames = Vec::new();
    let mut head = [0u8; HEAD_BYTES];

    for (offset_idx, s) in all[lo..hi].iter().enumerate() {
        if offset_idx == PROBE_FRAMES && frames.is_empty() {
            if range.is_none() {
                cache_set(&key, &sig, None);
            }
            return None;
        }
        let n = HEAD_BYTES.min(s.size as usize);
        if file.seek(SeekFrom::Start(s.offset)).is_err() {
            continue;
        }
        if file.read_exact(&mut head[..n]).is_err() {
            continue;
        }
        let mut p = 0usize;
        while p + 4 < n {
            let len = u32::from_be_bytes([head[p], head[p + 1], head[p + 2], head[p + 3]]) as usize;
            if p + 4 + len > n {
                break;
            }
            let nal = &head[p + 4..p + 4 + len];
            p += 4 + len;
            if let Some(payload) = sei_payload(nal) {
                if let Some(frame) = decode_meta(&payload) {
                    t.push(s.time);
                    frames.push(frame);
                    break;
                }
            }
        }
    }

    let result = if frames.is_empty() {
        None
    } else {
        Some(TelemetryData { t, frames })
    };
    if range.is_none() {
        cache_set(&key, &sig, result.clone());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unescape_rbsp() {
        assert_eq!(unescape_rbsp(&[0x00, 0x00, 0x03, 0x01]), vec![0x00, 0x00, 0x01]);
        assert_eq!(
            unescape_rbsp(&[0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x02]),
            vec![0x00, 0x00, 0x00, 0x00, 0x02]
        );
        assert_eq!(unescape_rbsp(&[0x00, 0x03, 0x01]), vec![0x00, 0x03, 0x01]);
    }

    #[test]
    fn test_decode_meta() {
        let mut buf = Vec::new();
        // field 2 (gear, varint): key = (2 << 3) | 0 = 16, val = 1 (Drive)
        buf.extend_from_slice(&[16, 1]);
        // field 4 (speed, f64): key = (4 << 3) | 1 = 33
        buf.push(33);
        buf.extend_from_slice(&25.5_f64.to_le_bytes());
        // field 5 (pedal, f32): key = (5 << 3) | 5 = 45
        buf.push(45);
        buf.extend_from_slice(&42.5_f32.to_le_bytes());
        // field 6 (steer, f64): key = (6 << 3) | 1 = 49
        buf.push(49);
        buf.extend_from_slice(&(-12.25_f64).to_le_bytes());
        // field 7 (blink_l), 8 (blink_r), 9 (brake), 10 (ap)
        buf.extend_from_slice(&[(7 << 3), 1, (8 << 3), 0, (9 << 3), 1, (10 << 3), 2]);
        // field 11 (lat, f64), 12 (lon, f64), 13 (heading, f64)
        buf.push((11 << 3) | 1);
        buf.extend_from_slice(&31.23_f64.to_le_bytes());
        buf.push((12 << 3) | 1);
        buf.extend_from_slice(&121.47_f64.to_le_bytes());
        buf.push((13 << 3) | 1);
        buf.extend_from_slice(&180.0_f64.to_le_bytes());
        // unknown length-delimited field 15 (wire 2): skipped cleanly
        buf.extend_from_slice(&[(15 << 3) | 2, 3, b'a', b'b', b'c']);

        let m = decode_meta(&buf).expect("valid protobuf telemetry should decode");
        assert_eq!(m.gear, 1);
        assert!((m.speed - 25.5).abs() < 1e-9);
        assert!((m.pedal - 42.5).abs() < 1e-5);
        assert!((m.steer - (-12.25)).abs() < 1e-9);
        assert!(m.blink_l);
        assert!(!m.blink_r);
        assert!(m.brake);
        assert_eq!(m.ap, 2);
        assert!((m.lat - 31.23).abs() < 1e-9);
        assert!((m.lon - 121.47).abs() < 1e-9);
        assert!((m.heading - 180.0).abs() < 1e-9);

        // Truncated f64 field and invalid wire type (3) should fail cleanly.
        assert!(decode_meta(&[33, 0, 1, 2]).is_none());
        assert!(decode_meta(&[(1 << 3) | 3]).is_none());
    }

    #[test]
    fn test_read_sample_telemetry() {
        let p = Path::new("../video/TeslaCam/SavedClips/2026-05-01_14-30-00/2026-05-01_14-30-00-front.mp4");
        if !p.exists() {
            return;
        }
        let tel = read_telemetry(p, None).expect("telemetry should exist");
        assert_eq!(tel.t.len(), 240);
        assert_eq!(tel.frames.len(), 240);
    }
}
