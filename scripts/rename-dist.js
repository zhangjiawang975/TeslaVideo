// Packages the compiled Tauri (Rust) release binary + ffmpeg into dist/TeslaVideo/ and a release zip.
const fs = require('node:fs')
const { execFileSync } = require('node:child_process')
const path = require('node:path')
const { version } = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'src-tauri', 'tauri.conf.json'), 'utf8'))

const root = path.join(__dirname, '..')
const dist = path.join(root, 'dist')
const target = path.join(dist, 'TeslaVideo')
const exeSrc = path.join(root, 'src-tauri', 'target', 'release', 'TeslaVideo.exe')
const ffmpegSrc = path.join(root, 'bin', 'ffmpeg.exe')

if (!fs.existsSync(exeSrc)) {
  console.error(`未找到编译产物: ${exeSrc}`)
  process.exit(1)
}

fs.rmSync(target, { recursive: true, force: true })
fs.mkdirSync(path.join(target, 'resources'), { recursive: true })
fs.copyFileSync(exeSrc, path.join(target, 'TeslaVideo.exe'))
if (fs.existsSync(ffmpegSrc)) {
  fs.copyFileSync(ffmpegSrc, path.join(target, 'resources', 'ffmpeg.exe'))
}
console.log(`已输出 dist/TeslaVideo/TeslaVideo.exe`)

// Release asset; the in-app updater looks for "*-win-x64.zip" containing this folder.
const zip = path.join(dist, `TeslaVideo-${version}-win-x64.zip`)
fs.rmSync(zip, { force: true })
const tar = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe')
execFileSync(tar, ['-a', '-cf', zip, '-C', dist, 'TeslaVideo'])
const mb = (fs.statSync(zip).size / 1024 / 1024).toFixed(2)
console.log(`已打包 dist/${path.basename(zip)} (${mb} MB)`)
