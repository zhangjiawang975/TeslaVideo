const { app, BrowserWindow, ipcMain, dialog, shell, screen } = require('electron')
const path = require('node:path')
const os = require('node:os')
const fs = require('node:fs')
const fsp = require('node:fs/promises')
const { spawn } = require('node:child_process')
const { pathToFileURL } = require('node:url')
const { readTelemetry } = require('./telemetry')
const { probeDuration, probeKeyframes } = require('./mp4')
const { checkForUpdate, installUpdate } = require('./updater')

const CLIP_RE = /^(\d{4})-(\d{2})-(\d{2})_(\d{2})-(\d{2})-(\d{2})-([a-z_]+)\.mp4$/i
const CAMERA_ORDER = ['front', 'back', 'left_repeater', 'right_repeater', 'left_pillar', 'right_pillar']

let win
let currentJob = null

function send(channel, data) {
  if (win && !win.isDestroyed()) win.webContents.send(channel, data)
}

function ffmpegPath() {
  const p = app.isPackaged
    ? path.join(process.resourcesPath, 'ffmpeg.exe')
    : path.join(__dirname, '..', 'bin', 'ffmpeg.exe')
  return fs.existsSync(p) ? p : 'ffmpeg'
}

// Font for the watermark; ffmpeg needs an explicit file on Windows.
const WIN_FONTS = path.join(process.env.SystemRoot || 'C:\\Windows', 'Fonts').replace(/\\/g, '/')
const FONT = ['consola.ttf', 'arial.ttf'].map(f => `${WIN_FONTS}/${f}`).find(f => fs.existsSync(f))

// Segments closer than this (start to start) belong to the same continuous recording.
const MAX_SEGMENT_GAP = 90

async function readEvent(dir) {
  try {
    return JSON.parse(await fsp.readFile(path.join(dir, 'event.json'), 'utf8'))
  } catch {
    return null
  }
}

function rank(cam) {
  const i = CAMERA_ORDER.indexOf(cam)
  return i < 0 ? 99 : i
}

// Collect segment files per directory: Map<dir, Map<startEpoch, { cam: file }>>.
async function collect(root, depth = 0, dirs = new Map()) {
  let entries
  try {
    entries = await fsp.readdir(root, { withFileTypes: true })
  } catch {
    return dirs
  }
  for (const e of entries) {
    const full = path.join(root, e.name)
    if (e.isDirectory()) {
      if (depth < 4 && e.name !== 'System Volume Information') await collect(full, depth + 1, dirs)
      continue
    }
    const m = e.name.match(CLIP_RE)
    if (!m) continue
    const [, y, mo, d, h, mi, s, camera] = m
    // Wall-clock time of the first frame, encoded as a UTC epoch so it is
    // independent of the machine's timezone (formatted with UTC getters / gmtime).
    const epoch = Date.UTC(+y, +mo - 1, +d, +h, +mi, +s) / 1000
    if (!dirs.has(root)) dirs.set(root, new Map())
    const segs = dirs.get(root)
    if (!segs.has(epoch)) segs.set(epoch, {})
    segs.get(epoch)[camera.toLowerCase()] = { path: full, url: pathToFileURL(full).href }
  }
  return dirs
}

function kindOf(dir, event) {
  const parts = dir.split(/[\\/]/)
  if (parts.includes('SentryClips')) return 'sentry'
  if (parts.includes('SavedClips')) return 'saved'
  if (parts.includes('RecentClips')) return 'recent'
  if (event) return String(event.reason).startsWith('sentry') ? 'sentry' : 'saved'
  return 'recent'
}

async function exists(p) {
  try {
    await fsp.access(p)
    return true
  } catch {
    return false
  }
}

async function makeEvent(dir, kind, event, segs) {
  const cameras = [...new Set(segs.flatMap(s => Object.keys(s.files)))].sort((a, b) => rank(a) - rank(b))
  const thumb = path.join(dir, 'thumb.png')
  const rawTs = typeof event?.timestamp === 'string' ? event.timestamp.trim() : ''
  const isoTs = rawTs && !/[zZ]|[+-]\d{2}:?\d{2}$/.test(rawTs) ? `${rawTs}Z` : rawTs
  const evTime = isoTs ? Date.parse(isoTs) / 1000 : NaN
  return {
    id: `${dir}|${segs[0].startEpoch}`,
    kind,
    dir,
    event,
    eventEpoch: Number.isFinite(evTime) ? evTime : null,
    thumb: kind !== 'recent' && await exists(thumb) ? pathToFileURL(thumb).href : null,
    startEpoch: segs[0].startEpoch,
    segments: segs,
    cameras,
  }
}

// An event directory (Saved/Sentry) is one recording; loose segments (RecentClips or
// copied folders without event.json) are split into continuous drives.
async function scanEvents(root) {
  // A dropped file opens its containing folder.
  try {
    if ((await fsp.stat(root)).isFile()) root = path.dirname(root)
  } catch {
    return []
  }
  const events = []
  for (const [dir, map] of await collect(root)) {
    const segs = [...map].sort((a, b) => a[0] - b[0]).map(([startEpoch, files]) => ({ startEpoch, files }))
    const event = await readEvent(dir)
    const kind = kindOf(dir, event)
    if (kind !== 'recent') {
      events.push(await makeEvent(dir, kind, event, segs))
      continue
    }
    let run = [segs[0]]
    for (const seg of segs.slice(1)) {
      if (seg.startEpoch - run[run.length - 1].startEpoch > MAX_SEGMENT_GAP) {
        events.push(await makeEvent(dir, kind, event, run))
        run = []
      }
      run.push(seg)
    }
    events.push(await makeEvent(dir, kind, event, run))
  }
  return events.sort((a, b) => b.startEpoch - a.startEpoch)
}

// First drive letter that has a TeslaCam folder (the car's USB drive).
async function detectTeslaCam() {
  for (const letter of 'DEFGHIJKLMNOPQRSTUVWXYZ') {
    const p = `${letter}:\\TeslaCam`
    if (await exists(p)) return p
  }
  return null
}

async function mapLimit(items, limit, fn) {
  const out = new Array(items.length)
  let next = 0
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (next < items.length) {
      const i = next++
      out[i] = await fn(items[i], i)
    }
  }))
  return out
}

function uniquePath(dir, base) {
  let p = path.join(dir, `${base}.mp4`)
  for (let i = 1; fs.existsSync(p); i++) p = path.join(dir, `${base} (${i}).mp4`)
  return p
}

function escapeFilterPath(p) {
  return p.replace(/\\/g, '/').replace(/([:'[\],;])/g, '\\$1')
}

function drawtext(offset) {
  return [
    'drawtext=',
    FONT ? `fontfile='${escapeFilterPath(FONT)}':` : '',
    'fontsize=h/24:fontcolor=white:box=1:boxcolor=black@0.45:boxborderw=10:x=h/48:y=h/48:',
    `text='%{pts\\:gmtime\\:${offset}}'`,
  ].join('')
}

const pad = n => String(n).padStart(2, '0')

// Wall-clock epoch (UTC-encoded) -> "YYYY-MM-DD_HH-MM-SS".
function fileClock(epoch) {
  const d = new Date(Math.floor(epoch) * 1000)
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}_${pad(d.getUTCHours())}-${pad(d.getUTCMinutes())}-${pad(d.getUTCSeconds())}`
}

// Stream copy can only start on a keyframe: move each piece's start back to the
// nearest keyframe at or before it (Tesla writes one every ~0.5 s).
async function snapToKeyframes(pieces) {
  return Promise.all(pieces.map(async (p) => {
    const keys = await probeKeyframes(p.file)
    const k = keys.filter(t => t <= p.start + 1e-6).pop() ?? 0
    return { ...p, start: k }
  }))
}

const GEAR_TEXT = { 0: 'P', 1: 'D', 2: 'R', 3: 'N' }
const AP_TEXT = { 1: 'FSD', 2: 'AP', 3: 'TACC' }

function fmtAssTime(sec) {
  const cs = Math.max(0, Math.round(sec * 100))
  const h = Math.floor(cs / 360000)
  const m = Math.floor((cs % 360000) / 6000)
  const s = Math.floor((cs % 6000) / 100)
  return `${h}:${pad(m)}:${pad(s)}.${pad(cs % 100)}`
}

function fmtHudLine(f) {
  const parts = []
  const speed = `${f.blinkL ? '{\\c&H6BDC3D&}◀{\\c&HFFFFFF&} ' : ''}${Math.round(f.speed * 3.6)} km/h${f.blinkR ? ' {\\c&H6BDC3D&}▶{\\c&HFFFFFF&}' : ''}`
  parts.push(speed)
  parts.push(GEAR_TEXT[f.gear] ?? '-')
  if (AP_TEXT[f.ap]) parts.push(`{\\c&HEE825A&}${AP_TEXT[f.ap]}{\\c&HFFFFFF&}`)
  parts.push(`电门 ${Math.min(100, Math.max(0, Math.floor(f.pedal)))}%`)
  if (f.brake) parts.push('{\\c&H4B4BFF&}● 刹车{\\c&HFFFFFF&}')
  if (Math.abs(f.steer) >= 1) parts.push(`${f.steer < 0 ? '左' : '右'}${Math.round(Math.abs(f.steer))}°`)
  return parts.join('  {\\c&H888888&}|{\\c&HFFFFFF&}  ')
}

// Build an ASS subtitle overlay synced to the concatenated output timeline.
async function buildTelemetryAss(pieces, assFile) {
  const tels = await mapLimit(pieces, 4, p => readTelemetry(p.file, { start: p.start, end: p.end }))
  const events = []
  let acc = 0
  for (let idx = 0; idx < pieces.length; idx++) {
    const p = pieces[idx]
    const dur = Math.max(0, p.end - p.start)
    const tel = tels[idx]
    if (tel && tel.t.length) {
      let lo = 0
      while (lo + 1 < tel.t.length && tel.t[lo + 1] <= p.start + 1e-4) lo++
      let curText = fmtHudLine(tel.frames[lo])
      let curStart = acc
      for (let j = lo + 1; j < tel.t.length; j++) {
        if (tel.t[j] >= p.end) break
        const outT = acc + Math.max(0, tel.t[j] - p.start)
        const text = fmtHudLine(tel.frames[j])
        if (text !== curText && outT - curStart >= 0.05) {
          events.push([curStart, outT, curText])
          curStart = outT
          curText = text
        }
      }
      if (acc + dur - curStart >= 0.02) events.push([curStart, acc + dur, curText])
    }
    acc += dur
  }
  if (!events.length) return false
  const lines = [
    '[Script Info]',
    'ScriptType: v4.00+',
    'PlayResX: 1280',
    'PlayResY: 960',
    'ScaledBorderAndShadow: yes',
    '',
    '[V4+ Styles]',
    'Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding',
    'Style: HUD,Microsoft YaHei,28,&H00FFFFFF,&H00FFFFFF,&H8C000000,&H8C000000,0,0,0,0,100,100,0,0,3,10,0,9,20,20,20,1',
    '',
    '[Events]',
    'Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text',
    ...events.map(([a, b, text]) => `Dialogue: 0,${fmtAssTime(a)},${fmtAssTime(b)},HUD,,0,0,0,,${text}`),
  ]
  fs.writeFileSync(assFile, `\uFEFF${lines.join('\n')}\n`, 'utf8')
  return true
}

// Watermark / HUD mode: each piece is trimmed by input seeking (pts reset via setpts), stamped
// with its own offset, concatenated and re-encoded at high quality.
function encodeArgs(pieces, outPath, assFile = null) {
  const inputs = pieces.flatMap(p => ['-ss', p.start.toFixed(4), '-t', (p.end - p.start).toFixed(4), '-i', p.file])
  const chains = pieces.map((p, i) => `[${i}:v:0]setpts=PTS-STARTPTS,${drawtext((p.epoch + p.start).toFixed(4))}[v${i}]`)
  const assFilter = assFile ? `ass=filename='${escapeFilterPath(assFile)}'` : ''
  let graph
  if (pieces.length > 1) {
    const concat = `${chains.join(';')};${pieces.map((_, i) => `[v${i}]`).join('')}concat=n=${pieces.length}:v=1:a=0`
    graph = assFilter ? `${concat}[vcat];[vcat]${assFilter}[out]` : `${concat}[out]`
  } else {
    graph = assFilter ? `${chains[0]};[v0]${assFilter}[out]` : chains[0].replace('[v0]', '[out]')
  }
  return [
    ...inputs,
    '-filter_complex', graph, '-map', '[out]',
    '-c:v', 'libx264', '-preset', 'medium', '-crf', '16', '-pix_fmt', 'yuv420p',
    // Keep the original variable-rate frame timestamps untouched.
    '-fps_mode', 'passthrough', '-enc_time_base:v', 'demux',
    '-movflags', '+faststart',
    outPath,
  ]
}

// Original mode: the camera's H.264 packets are copied untouched (bit-identical frames).
function copyArgs(pieces, outPath, listFile) {
  const quote = f => `'${f.replace(/\\/g, '/').replace(/'/g, "'\\''")}'`
  const list = ['ffconcat version 1.0', ...pieces.flatMap(p => [
    `file ${quote(p.file)}`, `inpoint ${p.start.toFixed(6)}`, `outpoint ${p.end.toFixed(6)}`,
  ])]
  fs.writeFileSync(listFile, `${list.join('\n')}\n`)
  // auto_convert off: otherwise parameter sets get injected into the first keyframe.
  return ['-f', 'concat', '-safe', '0', '-auto_convert', '0', '-i', listFile, '-map', '0:v:0', '-c', 'copy', '-movflags', '+faststart', outPath]
}

// pieces: [{ file, start, end, epoch }] — one per segment file, in order; `epoch` is the
// wall-clock time of that file's first frame. mode: 'watermark' | 'hud' | 'copy'.
async function exportClip({ pieces, outDir, camera, mode }) {
  if (currentJob) return { ok: false, error: '已有导出任务正在进行' }
  if (!pieces?.length) return { ok: false, error: '没有可导出的片段' }
  try {
    fs.mkdirSync(outDir, { recursive: true })
  } catch {
    return { ok: false, error: `导出目录不可用：${outDir}` }
  }
  const job = { proc: null, outPath: null, cancelled: false }
  currentJob = job
  const stamp = `${process.pid}-${Date.now()}`
  const listFile = path.join(os.tmpdir(), `teslavideo-${stamp}.txt`)
  const assFile = path.join(os.tmpdir(), `teslavideo-${stamp}.ass`)
  const cleanupTemp = () => {
    fs.rm(listFile, { force: true }, () => {})
    fs.rm(assFile, { force: true }, () => {})
  }
  let hasTelemetry = false
  let duration = 0
  let startEpoch = 0
  let outPath = ''
  let args = null
  try {
    if (mode === 'copy') pieces = await snapToKeyframes(pieces)
    if (job.cancelled) { currentJob = null; cleanupTemp(); return { ok: false, cancelled: true } }
    hasTelemetry = mode === 'hud' ? await buildTelemetryAss(pieces, assFile) : false
    if (job.cancelled) { currentJob = null; cleanupTemp(); return { ok: false, cancelled: true } }
    duration = pieces.reduce((sum, p) => sum + p.end - p.start, 0)
    startEpoch = pieces[0].epoch + pieces[0].start
    const suffix = mode === 'copy' ? '_原画' : (hasTelemetry ? '_数据' : '')
    outPath = uniquePath(outDir, `${fileClock(startEpoch)}_${camera}${suffix}`)
    job.outPath = outPath
    args = [
      '-y', '-hide_banner', '-nostats', '-progress', 'pipe:1',
      ...(mode === 'copy' ? copyArgs(pieces, outPath, listFile) : encodeArgs(pieces, outPath, hasTelemetry ? assFile : null)),
    ]
  } catch (err) {
    currentJob = null
    cleanupTemp()
    return { ok: false, error: err.message }
  }
  return new Promise((resolve) => {
    const proc = spawn(ffmpegPath(), args, { windowsHide: true })
    job.proc = proc
    let stderr = ''
    let stdoutBuf = ''
    let settled = false
    proc.stdout.on('data', (buf) => {
      stdoutBuf += String(buf)
      const lines = stdoutBuf.split(/\r?\n/)
      stdoutBuf = lines.pop()
      if (duration <= 0) return
      let lastUs = null
      for (const line of lines) {
        const m = line.match(/^out_time_us=(\d+)$/)
        if (m) lastUs = +m[1]
      }
      if (lastUs != null) send('export-progress', Math.min(1, lastUs / 1e6 / duration))
    })
    proc.stderr.on('data', (buf) => { stderr = (stderr + buf).slice(-4000) })
    const finish = (result) => {
      if (settled) return
      settled = true
      currentJob = null
      cleanupTemp()
      if (!result.ok) fs.rm(outPath, { force: true }, () => {})
      resolve(result)
    }
    proc.on('error', err => finish({ ok: false, error: `无法启动 ffmpeg：${err.message}` }))
    proc.on('close', (code) => {
      if (job.cancelled) finish({ ok: false, cancelled: true })
      else if (code === 0) finish({ ok: true, outPath, startEpoch, noTelemetry: mode === 'hud' && !hasTelemetry })
      else finish({ ok: false, error: stderr.trim().split('\n').slice(-5).join('\n') })
    })
  })
}

ipcMain.handle('pick-folder', async () => {
  const r = await dialog.showOpenDialog(win, { title: '选择特斯拉视频目录', properties: ['openDirectory'] })
  return r.canceled ? null : r.filePaths[0]
})
ipcMain.handle('pick-out-dir', async () => {
  const r = await dialog.showOpenDialog(win, { title: '选择导出目录', properties: ['openDirectory', 'createDirectory'] })
  return r.canceled ? null : r.filePaths[0]
})
ipcMain.handle('scan', (_, root) => scanEvents(root))
ipcMain.handle('detect', () => detectTeslaCam())
ipcMain.handle('probe', (_, files) => mapLimit(files, 6, probeDuration))
ipcMain.handle('export', (_, opts) => exportClip(opts))
ipcMain.handle('telemetry', (_, file) => readTelemetry(file))
ipcMain.handle('cancel-export', () => {
  if (currentJob) {
    currentJob.cancelled = true
    currentJob.proc?.kill()
  }
})
ipcMain.handle('show-item', (_, p) => shell.showItemInFolder(p))
ipcMain.handle('open-map', (_, url) => { if (url.startsWith('https://uri.amap.com/')) shell.openExternal(url) })
// Update errors are returned rather than thrown so the renderer can show them.
ipcMain.handle('check-update', async () => {
  if (!app.isPackaged) return null
  try {
    return await checkForUpdate()
  } catch {
    return null // offline or rate-limited: try again next launch
  }
})
ipcMain.handle('install-update', async (_, info) => {
  if (currentJob) return { ok: false, error: '正在导出，请完成后再更新' }
  try {
    await installUpdate(info, p => send('update-progress', p))
    return { ok: true }
  } catch (e) {
    return { ok: false, error: e.message }
  }
})

app.whenReady().then(() => {
  const { width: sw, height: sh } = screen.getPrimaryDisplay().workAreaSize
  win = new BrowserWindow({
    width: Math.min(1360, Math.max(820, Math.round(sw * 0.92))),
    height: Math.min(880, Math.max(560, Math.round(sh * 0.92))),
    minWidth: 820,
    minHeight: 560,
    backgroundColor: '#0f1012',
    autoHideMenuBar: true,
    title: `TeslaVideo v${app.getVersion()}`,
    webPreferences: { preload: path.join(__dirname, 'preload.js') },
  })
  win.on('closed', () => { win = null })
  // Keep the version in the title instead of the page's <title>.
  win.on('page-title-updated', e => e.preventDefault())
  win.loadFile(path.join(__dirname, 'index.html'))
})

app.on('window-all-closed', () => {
  currentJob?.proc?.kill()
  app.quit()
})
