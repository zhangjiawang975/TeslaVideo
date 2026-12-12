// Per-frame vehicle data that Tesla firmware 2025.44.25+ embeds in each video frame
// as an H.264 SEI message (protobuf, spec: github.com/teslamotors/dashcam dashcam.proto).
const { readMoov, samples, withFile } = require('./mp4')

// The SEI NAL sits at the start of each sample (after SPS/PPS on keyframes).
const HEAD_BYTES = 512
// Older firmware does not embed SEI; bail out if the first N samples have none.
const PROBE_FRAMES = 20

function unescapeRbsp(b) {
  const out = []
  for (let i = 0, zeros = 0; i < b.length; i++) {
    if (zeros >= 2 && b[i] === 3) { zeros = 0; continue }
    out.push(b[i])
    zeros = b[i] === 0 ? zeros + 1 : 0
  }
  return Buffer.from(out)
}

// Decode the fields we display and export (see teslamotors/dashcam dashcam.proto).
function decodeMeta(b) {
  const m = {
    speed: 0, gear: 0, pedal: 0, steer: 0,
    blinkL: false, blinkR: false, brake: false,
    ap: 0, lat: 0, lon: 0, heading: 0,
  }
  let i = 0
  const varint = () => {
    let r = 0
    let s = 0
    while (i < b.length) {
      const c = b[i++]
      r += (c & 0x7f) * 2 ** s
      s += 7
      if (c < 0x80) break
    }
    return r
  }
  while (i < b.length) {
    const key = varint()
    const field = Math.floor(key / 8)
    const wire = key & 7
    let v
    if (wire === 0) v = varint()
    else if (wire === 1) { if (i + 8 > b.length) return null; v = b.readDoubleLE(i); i += 8 }
    else if (wire === 2) { const len = varint(); if (len < 0 || i + len > b.length) return null; i += len; continue }
    else if (wire === 5) { if (i + 4 > b.length) return null; v = b.readFloatLE(i); i += 4 }
    else return null
    if (field === 2) m.gear = v
    else if (field === 4) m.speed = v
    else if (field === 5) m.pedal = v
    else if (field === 6) m.steer = v
    else if (field === 7) m.blinkL = !!v
    else if (field === 8) m.blinkR = !!v
    else if (field === 9) m.brake = !!v
    else if (field === 10) m.ap = v
    else if (field === 11) m.lat = v
    else if (field === 12) m.lon = v
    else if (field === 13) m.heading = v
  }
  return m
}

// SEI user_data_unregistered NAL: 0x06 0x05 <size> 0x42.. 0x69 <protobuf> 0x80
function seiPayload(nal) {
  if (nal.length < 6 || (nal[0] & 0x1f) !== 6 || nal[1] !== 5) return null
  let i = 2
  while (nal[i] === 0xff) i++
  i++
  const magic = i
  while (nal[i] === 0x42) i++
  if (i === magic || nal[i] !== 0x69) return null
  return unescapeRbsp(nal.subarray(i + 1, nal.length - 1))
}

// Main-process LRU cache for full-segment telemetry so exports reuse preview data without re-reading USB.
const CACHE_LIMIT = 16
const cache = new Map() // file -> { sig, data }

function cacheGet(file, sig) {
  const entry = cache.get(file)
  if (!entry || entry.sig !== sig) return undefined
  cache.delete(file)
  cache.set(file, entry)
  return entry.data
}

function cacheSet(file, sig, data) {
  cache.delete(file)
  cache.set(file, { sig, data })
  if (cache.size > CACHE_LIMIT) cache.delete(cache.keys().next().value)
}

function readTelemetry(file, range = null) {
  return withFile(file, async (fh) => {
    const st = await fh.stat()
    const sig = `${st.size}:${st.mtimeMs}`
    const cached = cacheGet(file, sig)
    if (cached !== undefined) return cached

    const moov = await readMoov(fh)
    if (!moov) return null
    const all = samples(moov)
    let lo = 0
    let hi = all.length
    if (range) {
      const from = Math.max(0, range.start - 0.5)
      const to = range.end + 0.5
      while (lo < all.length && all[lo].time < from) lo++
      if (lo > 0) lo--
      hi = lo
      while (hi < all.length && all[hi].time <= to) hi++
    }
    const t = []
    const frames = []
    const head = Buffer.alloc(HEAD_BYTES)
    for (let idx = lo; idx < hi; idx++) {
      if (idx - lo === PROBE_FRAMES && !frames.length) {
        if (!range) cacheSet(file, sig, null)
        return null
      }
      const s = all[idx]
      const n = Math.min(HEAD_BYTES, s.size)
      const { bytesRead } = await fh.read(head, 0, n, s.offset)
      // Samples are length-prefixed NAL units (4-byte lengths); SEI precedes the slice.
      for (let p = 0; p + 4 < bytesRead;) {
        const len = head.readUInt32BE(p)
        if (p + 4 + len > bytesRead) break
        const payload = seiPayload(head.subarray(p + 4, p + 4 + len))
        p += 4 + len
        const meta = payload && decodeMeta(payload)
        if (meta) {
          t.push(s.time)
          frames.push(meta)
          break
        }
      }
    }
    const result = frames.length ? { t, frames } : null
    if (!range) cacheSet(file, sig, result)
    return result
  }).catch(() => null)
}

module.exports = { readTelemetry }
