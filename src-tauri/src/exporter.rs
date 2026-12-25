use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

use crate::hud_render;
use crate::mp4::{probe_dimensions, probe_keyframes};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Deserialize)]
pub struct ExportPiece {
    pub file: String,
    pub start: f64,
    pub end: f64,
    pub epoch: f64,
    #[serde(rename = "telFile", default)]
    pub tel_file: Option<String>,
    #[serde(default)]
    pub fallback_files: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GridPiece {
    pub start: f64,
    pub end: f64,
    pub epoch: f64,
    pub files: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExportOptions {
    #[serde(default)]
    pub pieces: Vec<ExportPiece>,
    #[serde(rename = "outDir")]
    pub out_dir: String,
    #[serde(default)]
    pub camera: String,
    pub mode: String,
    #[serde(default)]
    pub grid: bool,
    #[serde(rename = "gridCameras", default)]
    pub grid_cameras: Vec<String>,
    #[serde(rename = "gridPieces", default)]
    pub grid_pieces: Vec<GridPiece>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportResult {
    pub ok: bool,
    #[serde(rename = "outPath", skip_serializing_if = "Option::is_none")]
    pub out_path: Option<String>,
    #[serde(rename = "startEpoch", skip_serializing_if = "Option::is_none")]
    pub start_epoch: Option<f64>,
    #[serde(rename = "noTelemetry", skip_serializing_if = "Option::is_none")]
    pub no_telemetry: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct ActiveJob {
    child: Mutex<Option<Child>>,
    cancelled: AtomicBool,
}

static CURRENT_JOB: Lazy<Mutex<Option<Arc<ActiveJob>>>> = Lazy::new(|| Mutex::new(None));

pub fn is_exporting() -> bool {
    CURRENT_JOB.lock().map(|g| g.is_some()).unwrap_or(false)
}

pub fn cancel_export() {
    let job = CURRENT_JOB.lock().ok().and_then(|g| g.clone());
    if let Some(job) = job {
        job.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = job.child.lock() {
            if let Some(mut ch) = guard.take() {
                let _ = ch.kill();
            }
        }
    }
}

pub fn ffmpeg_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(target_os = "windows")]
            let candidates = [
                dir.join("resources").join("ffmpeg.exe"),
                dir.join("ffmpeg.exe"),
                dir.join("..").join("..").join("..").join("bin").join("ffmpeg.exe"),
            ];
            #[cfg(target_os = "macos")]
            let candidates = [
                dir.join("..").join("Resources").join("ffmpeg"),
                dir.join("resources").join("ffmpeg"),
                dir.join("..").join("..").join("..").join("bin").join("ffmpeg"),
                PathBuf::from("/opt/homebrew/bin/ffmpeg"),
                PathBuf::from("/usr/local/bin/ffmpeg"),
            ];
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            let candidates = [
                dir.join("resources").join("ffmpeg"),
                dir.join("ffmpeg"),
                PathBuf::from("/usr/bin/ffmpeg"),
            ];
            for c in candidates {
                if c.exists() {
                    return c;
                }
            }
        }
    }
    PathBuf::from("ffmpeg")
}

fn find_font() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let fonts_dir = PathBuf::from(root).join("Fonts");
        for name in ["consola.ttf", "arial.ttf"] {
            let p = fonts_dir.join(name);
            if p.exists() {
                return Some(p.to_string_lossy().replace('\\', "/"));
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        for p in [
            "/System/Library/Fonts/Menlo.ttc",
            "/System/Library/Fonts/Supplemental/Courier New.ttf",
            "/System/Library/Fonts/SFNSMono.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ] {
            if Path::new(p).exists() {
                return Some(p.to_string());
            }
        }
        None
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        for p in [
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
        ] {
            if Path::new(p).exists() {
                return Some(p.to_string());
            }
        }
        None
    }
}

fn escape_filter_path(p: &str) -> String {
    let s = p.replace('\\', "/");
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if matches!(ch, ':' | '\'' | '[' | ']' | ',' | ';') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn drawtext(offset: f64) -> String {
    let font_part = find_font()
        .map(|f| format!("fontfile='{}':", escape_filter_path(&f)))
        .unwrap_or_default();
    format!(
        "drawtext={}fontsize=h/24:fontcolor=white:box=1:boxcolor=black@0.45:boxborderw=10:x=h/48:y=h/48:text='%{{pts\\:gmtime\\:{:.4}}}'",
        font_part, offset
    )
}

pub fn unique_path(dir: &Path, base: &str, ext: &str) -> PathBuf {
    let mut p = dir.join(format!("{}{}", base, ext));
    let mut i = 1;
    while p.exists() {
        p = dir.join(format!("{} ({}){}", base, i, ext));
        i += 1;
    }
    p
}

fn file_clock(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let dt = DateTime::<Utc>::from_timestamp(secs, 0).unwrap_or_else(Utc::now);
    dt.format("%Y-%m-%d_%H-%M-%S").to_string()
}

fn snap_to_keyframes(pieces: Vec<ExportPiece>) -> Vec<ExportPiece> {
    pieces
        .into_iter()
        .map(|mut p| {
            let keys = probe_keyframes(Path::new(&p.file));
            let k = keys
                .into_iter()
                .filter(|&t| t <= p.start + 1e-6)
                .last()
                .unwrap_or(0.0);
            p.start = k;
            p
        })
        .collect()
}

fn encode_args(
    pieces: &[ExportPiece],
    out_path: &Path,
    hud_file: Option<&Path>,
    mode: &str,
) -> Vec<String> {
    let compact = mode == "compact";
    let mut args = Vec::new();
    for p in pieces {
        args.push("-ss".to_string());
        args.push(format!("{:.4}", p.start));
        args.push("-t".to_string());
        args.push(format!("{:.4}", p.end - p.start));
        args.push("-i".to_string());
        args.push(p.file.clone());
    }
    let hud_idx = if let Some(hf) = hud_file {
        args.extend([
            "-f".to_string(),
            "image2pipe".to_string(),
            "-vcodec".to_string(),
            "png".to_string(),
            "-r".to_string(),
            hud_render::HUD_FPS.to_string(),
            "-i".to_string(),
            hf.to_string_lossy().to_string(),
        ]);
        Some(pieces.len())
    } else {
        None
    };
    let scale = if compact {
        "scale='min(1280,iw)':-2,"
    } else {
        ""
    };
    let chains: Vec<String> = pieces
        .iter()
        .enumerate()
        .map(|(i, p)| {
            format!(
                "[{}:v:0]setpts=PTS-STARTPTS,{}{}[v{}]",
                i,
                scale,
                drawtext(p.epoch + p.start),
                i
            )
        })
        .collect();
    let overlay_expr = |src: &str, hi: usize| {
        format!(
            "[{}][{}:v]overlay=(W-w)/2:H-h-max(14\\,H/36):eof_action=repeat:shortest=1[out]",
            src, hi
        )
    };
    let graph = if pieces.len() > 1 {
        let refs: String = (0..pieces.len()).map(|i| format!("[v{}]", i)).collect();
        let concat = format!("{};{}concat=n={}:v=1:a=0", chains.join(";"), refs, pieces.len());
        if let Some(hi) = hud_idx {
            format!("{}[vcat];{}", concat, overlay_expr("vcat", hi))
        } else {
            format!("{}[out]", concat)
        }
    } else if let Some(hi) = hud_idx {
        format!("{};{}", chains[0], overlay_expr("v0", hi))
    } else {
        chains[0].replace("[v0]", "[out]")
    };

    args.extend([
        "-filter_complex".to_string(),
        graph,
        "-map".to_string(),
        "[out]".to_string(),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-preset".to_string(),
        if compact { "fast" } else { "medium" }.to_string(),
        "-crf".to_string(),
        if compact { "23" } else { "16" }.to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-fps_mode".to_string(),
        "passthrough".to_string(),
        "-enc_time_base:v".to_string(),
        "demux".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        out_path.to_string_lossy().to_string(),
    ]);
    args
}

fn encode_grid_args(
    grid_pieces: &[GridPiece],
    grid_cameras: &[String],
    out_path: &Path,
    hud_file: Option<&Path>,
    mode: &str,
) -> Vec<String> {
    let compact = mode == "compact";
    let (tw, th) = if compact { (480, 360) } else { (640, 480) };
    let cols = if grid_cameras.len() > 4 { 3 } else { 2 };
    let count = cols * 2;
    let layout = if cols == 3 {
        "0_0|w0_0|w0+w1_0|0_h0|w0_h0|w0+w1_h0"
    } else {
        "0_0|w0_0|0_h0|w0_h0"
    };

    let mut args = Vec::new();
    let mut filters = Vec::new();
    let mut in_idx = 0usize;

    for (s, p) in grid_pieces.iter().enumerate() {
        let dur = (p.end - p.start).max(0.05);
        let mut slot_labels = Vec::with_capacity(count);
        for c in 0..count {
            let lbl = format!("s{}c{}", s, c);
            slot_labels.push(format!("[{}]", lbl));
            if let Some(cam) = grid_cameras.get(c) {
                if let Some(file) = p.files.get(cam) {
                    args.push("-ss".to_string());
                    args.push(format!("{:.4}", p.start));
                    args.push("-t".to_string());
                    args.push(format!("{:.4}", dur));
                    args.push("-i".to_string());
                    args.push(file.clone());
                    filters.push(format!(
                        "[{}:v:0]fps=30,scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:black,setsar=1,setpts=PTS-STARTPTS[{}]",
                        in_idx, tw, th, tw, th, lbl
                    ));
                    in_idx += 1;
                    continue;
                }
            }
            filters.push(format!(
                "color=c=black:s={}x{}:r=30:d={:.4},setsar=1[{}]",
                tw, th, dur, lbl
            ));
        }
        filters.push(format!(
            "{}xstack=inputs={}:layout={}:shortest=1,{}[v{}]",
            slot_labels.join(""),
            count,
            layout,
            drawtext(p.epoch + p.start),
            s
        ));
    }

    let hud_idx = if let Some(hf) = hud_file {
        args.extend([
            "-f".to_string(),
            "image2pipe".to_string(),
            "-vcodec".to_string(),
            "png".to_string(),
            "-r".to_string(),
            hud_render::HUD_FPS.to_string(),
            "-i".to_string(),
            hf.to_string_lossy().to_string(),
        ]);
        Some(in_idx)
    } else {
        None
    };

    let overlay_expr = |src: &str, hi: usize| {
        format!(
            "[{}][{}:v]overlay=(W-w)/2:H-h-max(14\\,H/36):eof_action=repeat:shortest=1[out]",
            src, hi
        )
    };
    let graph = if grid_pieces.len() > 1 {
        let refs: String = (0..grid_pieces.len()).map(|i| format!("[v{}]", i)).collect();
        let concat = format!(
            "{};{}concat=n={}:v=1:a=0",
            filters.join(";"),
            refs,
            grid_pieces.len()
        );
        if let Some(hi) = hud_idx {
            format!("{}[vcat];{}", concat, overlay_expr("vcat", hi))
        } else {
            format!("{}[out]", concat)
        }
    } else if let Some(hi) = hud_idx {
        format!("{};{}", filters.join(";"), overlay_expr("v0", hi))
    } else {
        let mut joined = filters.join(";");
        if let Some(pos) = joined.rfind("[v0]") {
            joined.replace_range(pos..pos + 4, "[out]");
        }
        joined
    };

    args.extend([
        "-filter_complex".to_string(),
        graph,
        "-map".to_string(),
        "[out]".to_string(),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-preset".to_string(),
        if compact { "fast" } else { "medium" }.to_string(),
        "-crf".to_string(),
        if compact { "23" } else { "16" }.to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        out_path.to_string_lossy().to_string(),
    ]);
    args
}

fn copy_args(pieces: &[ExportPiece], out_path: &Path, list_file: &Path) -> Result<Vec<String>, String> {
    let quote = |f: &str| format!("'{}'", f.replace('\\', "/").replace('\'', "'\\''"));
    let mut list = vec!["ffconcat version 1.0".to_string()];
    for p in pieces {
        list.push(format!("file {}", quote(&p.file)));
        list.push(format!("inpoint {:.6}", p.start));
        list.push(format!("outpoint {:.6}", p.end));
    }
    fs::write(list_file, format!("{}\n", list.join("\n"))).map_err(|e| e.to_string())?;
    Ok(vec![
        "-f".to_string(),
        "concat".to_string(),
        "-safe".to_string(),
        "0".to_string(),
        "-auto_convert".to_string(),
        "0".to_string(),
        "-i".to_string(),
        list_file.to_string_lossy().to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-c".to_string(),
        "copy".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        out_path.to_string_lossy().to_string(),
    ])
}

pub fn export_clip(app: &AppHandle, mut opts: ExportOptions) -> ExportResult {
    let fail = |msg: String| ExportResult {
        ok: false,
        out_path: None,
        start_epoch: None,
        no_telemetry: None,
        cancelled: None,
        error: Some(msg),
    };

    if is_exporting() {
        return fail("已有导出任务正在进行".to_string());
    }
    if opts.grid {
        if opts.mode == "copy" {
            return fail("拼屏导出不支持原画无损".to_string());
        }
        if opts.grid_pieces.is_empty() || opts.grid_cameras.is_empty() {
            return fail("没有可导出的拼屏片段".to_string());
        }
    } else if opts.pieces.is_empty() {
        return fail("没有可导出的片段".to_string());
    }

    let out_dir = PathBuf::from(&opts.out_dir);
    if fs::create_dir_all(&out_dir).is_err() {
        return fail(format!("导出目录不可用：{}", opts.out_dir));
    }

    let job = Arc::new(ActiveJob {
        child: Mutex::new(None),
        cancelled: AtomicBool::new(false),
    });
    if let Ok(mut g) = CURRENT_JOB.lock() {
        *g = Some(job.clone());
    }

    let stamp = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let tmp_dir = std::env::temp_dir();
    let list_file = tmp_dir.join(format!("teslavideo-{}.txt", stamp));
    let hud_file = tmp_dir.join(format!("teslavideo-{}.pngs", stamp));

    let cleanup = || {
        let _ = fs::remove_file(&list_file);
        let _ = fs::remove_file(&hud_file);
        if let Ok(mut g) = CURRENT_JOB.lock() {
            *g = None;
        }
    };

    if !opts.grid && opts.mode == "copy" {
        opts.pieces = snap_to_keyframes(opts.pieces);
    }
    if job.cancelled.load(Ordering::SeqCst) {
        cleanup();
        return ExportResult {
            ok: false,
            out_path: None,
            start_epoch: None,
            no_telemetry: None,
            cancelled: Some(true),
            error: None,
        };
    }

    let tel_pieces: Vec<ExportPiece> = if opts.grid {
        opts.grid_pieces
            .iter()
            .filter_map(|p| {
                let mut candidates: Vec<String> = Vec::new();
                if let Some(f) = p.files.get("front") {
                    candidates.push(f.clone());
                }
                for (cam, f) in &p.files {
                    if cam != "front" {
                        candidates.push(f.clone());
                    }
                }
                if candidates.is_empty() {
                    return None;
                }
                let file = candidates.remove(0);
                Some(ExportPiece {
                    file,
                    start: p.start,
                    end: p.end,
                    epoch: p.epoch,
                    tel_file: None,
                    fallback_files: candidates,
                })
            })
            .collect()
    } else {
        opts.pieces.clone()
    };

    let target_video_w = if opts.grid {
        let tw = if opts.mode == "compact" { 480 } else { 640 };
        let cols = if opts.grid_cameras.len() > 4 { 3 } else { 2 };
        cols * tw
    } else {
        let raw_w = opts
            .pieces
            .first()
            .and_then(|p| probe_dimensions(Path::new(&p.file)))
            .map(|(w, _)| w)
            .unwrap_or(1280);
        if opts.mode == "compact" {
            raw_w.min(1280)
        } else {
            raw_w
        }
    };

    let has_telemetry = if opts.mode == "hud" {
        hud_render::build_hud_stream(&tel_pieces, &hud_file, target_video_w)
    } else {
        false
    };
    if job.cancelled.load(Ordering::SeqCst) {
        cleanup();
        return ExportResult {
            ok: false,
            out_path: None,
            start_epoch: None,
            no_telemetry: None,
            cancelled: Some(true),
            error: None,
        };
    }

    let (duration, start_epoch) = if opts.grid {
        let d: f64 = opts.grid_pieces.iter().map(|p| p.end - p.start).sum();
        let e = opts.grid_pieces[0].epoch + opts.grid_pieces[0].start;
        (d, e)
    } else {
        let d: f64 = opts.pieces.iter().map(|p| p.end - p.start).sum();
        let e = opts.pieces[0].epoch + opts.pieces[0].start;
        (d, e)
    };

    let cam_label = if opts.grid {
        format!("grid{}", if opts.grid_cameras.len() > 4 { 6 } else { 4 })
    } else {
        opts.camera.clone()
    };
    let suffix = match opts.mode.as_str() {
        "copy" => "_原画",
        "compact" => "_压缩",
        _ if has_telemetry => "_数据",
        _ => "",
    };
    let base = format!("{}_{}{}", file_clock(start_epoch), cam_label, suffix);
    let out_path = unique_path(&out_dir, &base, ".mp4");

    let hud_opt = if has_telemetry {
        Some(hud_file.as_path())
    } else {
        None
    };

    let body_args = if opts.grid {
        Ok(encode_grid_args(
            &opts.grid_pieces,
            &opts.grid_cameras,
            &out_path,
            hud_opt,
            &opts.mode,
        ))
    } else if opts.mode == "copy" {
        copy_args(&opts.pieces, &out_path, &list_file)
    } else {
        Ok(encode_args(&opts.pieces, &out_path, hud_opt, &opts.mode))
    };

    let body_args = match body_args {
        Ok(a) => a,
        Err(e) => {
            cleanup();
            return fail(e);
        }
    };

    let mut cmd = Command::new(ffmpeg_path());
    cmd.args(["-y", "-hide_banner", "-nostats", "-progress", "pipe:1"])
        .args(body_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            cleanup();
            return fail(format!("无法启动 ffmpeg：{}", e));
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    if let Ok(mut g) = job.child.lock() {
        *g = Some(child);
    }

    let stderr_handle = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut err) = stderr {
            let _ = err.read_to_string(&mut s);
        }
        s
    });

    if let Some(out) = stdout {
        let reader = BufReader::new(out);
        for line in reader.lines().flatten() {
            if duration > 0.0 {
                if let Some(val) = line.strip_prefix("out_time_us=") {
                    if let Ok(us) = val.trim().parse::<f64>() {
                        let ratio = (us / 1_000_000.0 / duration).clamp(0.0, 1.0);
                        let _ = app.emit("export-progress", ratio);
                    }
                }
            }
        }
    }

    let status = job
        .child
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .and_then(|mut c| c.wait().ok());
    let stderr_text = stderr_handle.join().unwrap_or_default();
    let cancelled = job.cancelled.load(Ordering::SeqCst);
    cleanup();

    if cancelled {
        let _ = fs::remove_file(&out_path);
        return ExportResult {
            ok: false,
            out_path: None,
            start_epoch: None,
            no_telemetry: None,
            cancelled: Some(true),
            error: None,
        };
    }

    match status {
        Some(st) if st.success() => ExportResult {
            ok: true,
            out_path: Some(out_path.to_string_lossy().to_string()),
            start_epoch: Some(start_epoch),
            no_telemetry: Some(opts.mode == "hud" && !has_telemetry),
            cancelled: None,
            error: None,
        },
        _ => {
            let _ = fs::remove_file(&out_path);
            let tail: Vec<&str> = stderr_text.trim().lines().rev().take(5).collect();
            let err_msg = tail.into_iter().rev().collect::<Vec<&str>>().join("\n");
            fail(if err_msg.is_empty() {
                "ffmpeg 导出异常退出".to_string()
            } else {
                err_msg
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_filter_path_and_file_clock() {
        assert_eq!(
            escape_filter_path(r"C:\Windows\Fonts\consola.ttf"),
            "C\\:/Windows/Fonts/consola.ttf"
        );
        assert_eq!(
            escape_filter_path("a'b[c],d;e"),
            "a\\'b\\[c\\]\\,d\\;e"
        );
        assert_eq!(file_clock(1777645800.9), "2026-05-01_14-30-00");
    }

    struct TempFileGuard(PathBuf);

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn test_hud_fallback_to_front_telemetry() {
        let dir = Path::new("../video/TeslaCam/SavedClips/2026-05-02_09-20-00");
        let pillar = dir.join("2026-05-02_09-20-00-right_pillar.mp4");
        let front = dir.join("2026-05-02_09-20-00-front.mp4");
        if !pillar.exists() || !front.exists() {
            return;
        }
        let hud_guard = TempFileGuard(std::env::temp_dir().join("teslavideo-test-fallback.pngs"));
        let out_guard = TempFileGuard(std::env::temp_dir().join("teslavideo-test-fallback-hud.mp4"));
        let piece = ExportPiece {
            file: pillar.to_string_lossy().to_string(),
            start: 7.0,
            end: 10.0,
            epoch: 1777713600.0,
            tel_file: Some(front.to_string_lossy().to_string()),
            fallback_files: Vec::new(),
        };
        let ok = hud_render::build_hud_stream(&[piece.clone()], &hud_guard.0, 960);
        assert!(ok, "should render graphical HUD stream using front camera SEI");
        assert!(fs::metadata(&hud_guard.0).unwrap().len() > 1000);

        // Also run a real ffmpeg encode into a temporary file and verify the output.
        let args = encode_args(&[piece], &out_guard.0, Some(&hud_guard.0), "hud");
        let ff = if Path::new("../bin/ffmpeg.exe").exists() {
            PathBuf::from("../bin/ffmpeg.exe")
        } else {
            ffmpeg_path()
        };
        let mut cmd = Command::new(ff);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error"]).args(args);
        let status = cmd.status().expect("ffmpeg should run");
        assert!(status.success(), "ffmpeg graphical hud export should succeed");
        assert!(
            fs::metadata(&out_guard.0).map(|m| m.len() > 0).unwrap_or(false),
            "encoded hud mp4 should exist and be non-empty"
        );
    }
}
