// Downloads a static Windows ffmpeg essentials build (GPL: libx264 + freetype/drawtext + overlay + xstack) into bin/ffmpeg.exe.
const fs = require('node:fs')
const path = require('node:path')
const { execFileSync } = require('node:child_process')

const URL = 'https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip'
const binDir = path.join(__dirname, '..', 'bin')
const target = path.join(binDir, 'ffmpeg.exe')

async function main() {
  if (fs.existsSync(target)) return console.log('bin/ffmpeg.exe 已存在，跳过下载')
  fs.mkdirSync(binDir, { recursive: true })
  const tmp = fs.mkdtempSync(path.join(require('node:os').tmpdir(), 'ffmpeg-'))
  try {
    const zip = path.join(tmp, 'ffmpeg.zip')
    console.log(`下载 ${URL}`)
    const res = await fetch(URL)
    if (!res.ok) throw new Error(`下载失败: HTTP ${res.status}`)
    fs.writeFileSync(zip, Buffer.from(await res.arrayBuffer()))
    // System bsdtar (Git's GNU tar can't extract zip).
    const tar = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe')
    execFileSync(tar, ['-xf', zip, '-C', tmp])
    const dir = fs.readdirSync(tmp).find(d => d.startsWith('ffmpeg-'))
    if (!dir) throw new Error('解压后的目录中未找到 ffmpeg')
    fs.copyFileSync(path.join(tmp, dir, 'bin', 'ffmpeg.exe'), target)
    console.log('已保存到 bin/ffmpeg.exe')
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
}

main().catch((e) => { console.error(e); process.exit(1) })
