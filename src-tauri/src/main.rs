#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod exporter;
mod hud_render;
mod mp4;
mod protocol;
mod telemetry;
mod updater;

use arboard::{Clipboard, ImageData};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chrono::{DateTime, NaiveDateTime};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WindowEvent};

const CAMERA_ORDER: &[&str] = &[
    "front",
    "back",
    "left_repeater",
    "right_repeater",
    "left_pillar",
    "right_pillar",
];
const MAX_SEGMENT_GAP: f64 = 90.0;

#[derive(Debug, Clone, Serialize)]
struct ClipFile {
    path: String,
    url: String,
}

#[derive(Debug, Clone, Serialize)]
struct Segment {
    #[serde(rename = "startEpoch")]
    start_epoch: f64,
    files: HashMap<String, ClipFile>,
}

#[derive(Debug, Clone, Serialize)]
struct EventItem {
    id: String,
    kind: String,
    dir: String,
    event: Option<serde_json::Value>,
    #[serde(rename = "eventEpoch")]
    event_epoch: Option<f64>,
    thumb: Option<String>,
    #[serde(rename = "startEpoch")]
    start_epoch: f64,
    segments: Vec<Segment>,
    cameras: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SnapshotResult {
    ok: bool,
    #[serde(rename = "outPath")]
    out_path: Option<String>,
    copied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WinState {
    x: Option<i32>,
    y: Option<i32>,
    width: u32,
    height: u32,
    maximized: bool,
}

fn parse_clip_name(name: &str) -> Option<(f64, String)> {
    // Expected: YYYY-MM-DD_HH-MM-SS-<camera>.mp4
    let stem = name
        .strip_suffix(".mp4")
        .or_else(|| name.strip_suffix(".MP4"))?;
    if stem.len() < 21 || stem.as_bytes()[19] != b'-' {
        return None;
    }
    let dt_str = &stem[..19];
    let cam = stem[20..].to_ascii_lowercase();
    if cam.is_empty() || !cam.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
        return None;
    }
    let naive = NaiveDateTime::parse_from_str(dt_str, "%Y-%m-%d_%H-%M-%S").ok()?;
    let epoch = naive.and_utc().timestamp() as f64;
    Some((epoch, cam))
}

fn cam_rank(cam: &str) -> usize {
    CAMERA_ORDER
        .iter()
        .position(|&c| c == cam)
        .unwrap_or(99)
}

fn collect_clips(
    root: &Path,
    depth: u32,
    dirs: &mut BTreeMap<PathBuf, BTreeMap<i64, HashMap<String, ClipFile>>>,
) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let full = entry.path();
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if full.is_dir() {
            if depth < 4 && name_s != "System Volume Information" {
                collect_clips(&full, depth + 1, dirs);
            }
            continue;
        }
        if let Some((epoch, cam)) = parse_clip_name(&name_s) {
            let entry_map = dirs
                .entry(root.to_path_buf())
                .or_default()
                .entry(epoch as i64)
                .or_default();
            entry_map.insert(
                cam,
                ClipFile {
                    path: full.to_string_lossy().to_string(),
                    url: protocol::media_url(&full),
                },
            );
        }
    }
}

fn read_event_json(dir: &Path) -> Option<serde_json::Value> {
    let txt = fs::read_to_string(dir.join("event.json")).ok()?;
    serde_json::from_str(&txt).ok()
}

fn kind_of(dir: &Path, event: &Option<serde_json::Value>) -> &'static str {
    let comps: Vec<String> = dir
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    if comps.iter().any(|c| c == "SentryClips") {
        return "sentry";
    }
    if comps.iter().any(|c| c == "SavedClips") {
        return "saved";
    }
    if comps.iter().any(|c| c == "RecentClips") {
        return "recent";
    }
    if let Some(ev) = event {
        let reason = ev.get("reason").and_then(|r| r.as_str()).unwrap_or("");
        return if reason.starts_with("sentry") {
            "sentry"
        } else {
            "saved"
        };
    }
    "recent"
}

fn parse_event_epoch(event: &Option<serde_json::Value>) -> Option<f64> {
    let raw = event.as_ref()?.get("timestamp")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.timestamp() as f64);
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Some(naive.and_utc().timestamp() as f64);
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(naive.and_utc().timestamp() as f64);
    }
    None
}

fn make_event(
    dir: &Path,
    kind: &str,
    event: Option<serde_json::Value>,
    segs: Vec<Segment>,
) -> EventItem {
    let mut cam_set = HashSet::new();
    for s in &segs {
        for k in s.files.keys() {
            cam_set.insert(k.clone());
        }
    }
    let mut cameras: Vec<String> = cam_set.into_iter().collect();
    cameras.sort_by_key(|c| cam_rank(c));

    let thumb_path = dir.join("thumb.png");
    let thumb = if kind != "recent" && thumb_path.exists() {
        Some(protocol::media_url(&thumb_path))
    } else {
        None
    };

    let event_epoch = parse_event_epoch(&event);
    let start_epoch = segs[0].start_epoch;
    let dir_s = dir.to_string_lossy().to_string();
    EventItem {
        id: format!("{}|{}", dir_s, start_epoch as i64),
        kind: kind.to_string(),
        dir: dir_s,
        event,
        event_epoch,
        thumb,
        start_epoch,
        segments: segs,
        cameras,
    }
}

fn scan_dir(root: &str) -> Vec<EventItem> {
    let mut root_path = PathBuf::from(root);
    if !root_path.exists() {
        return Vec::new();
    }
    if root_path.is_file() {
        if let Some(parent) = root_path.parent() {
            root_path = parent.to_path_buf();
        }
    }
    let mut dirs = BTreeMap::new();
    collect_clips(&root_path, 0, &mut dirs);

    let mut events = Vec::new();
    for (dir, seg_map) in dirs {
        let segs: Vec<Segment> = seg_map
            .into_iter()
            .map(|(ep, files)| Segment {
                start_epoch: ep as f64,
                files,
            })
            .collect();
        if segs.is_empty() {
            continue;
        }
        let event = read_event_json(&dir);
        let kind = kind_of(&dir, &event);
        if kind != "recent" {
            events.push(make_event(&dir, kind, event, segs));
            continue;
        }
        let mut run = vec![segs[0].clone()];
        for seg in segs.into_iter().skip(1) {
            if seg.start_epoch - run.last().unwrap().start_epoch > MAX_SEGMENT_GAP {
                events.push(make_event(&dir, kind, event.clone(), run));
                run = Vec::new();
            }
            run.push(seg);
        }
        events.push(make_event(&dir, kind, event, run));
    }
    events.sort_by(|a, b| b.start_epoch.total_cmp(&a.start_epoch));
    events
}

#[tauri::command]
async fn scan(root: String) -> Vec<EventItem> {
    tauri::async_runtime::spawn_blocking(move || scan_dir(&root))
        .await
        .unwrap_or_default()
}

fn detect_teslacam() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        for letter in 'D'..='Z' {
            let p = format!("{}:\\TeslaCam", letter);
            if Path::new(&p).exists() {
                return Some(p);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(entries) = fs::read_dir("/Volumes") else {
            return None;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == "Macintosh HD" {
                continue;
            }
            let p = entry.path().join("TeslaCam");
            if p.exists() {
                return Some(p.to_string_lossy().to_string());
            }
        }
        None
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        None
    }
}

#[tauri::command]
async fn detect() -> Option<String> {
    tauri::async_runtime::spawn_blocking(detect_teslacam)
        .await
        .ok()
        .flatten()
}

#[tauri::command]
async fn pick_folder() -> Option<String> {
    let handle = rfd::AsyncFileDialog::new()
        .set_title("选择特斯拉视频目录")
        .pick_folder()
        .await?;
    Some(handle.path().to_string_lossy().to_string())
}

#[tauri::command]
async fn pick_out_dir() -> Option<String> {
    let handle = rfd::AsyncFileDialog::new()
        .set_title("选择导出目录")
        .pick_folder()
        .await?;
    Some(handle.path().to_string_lossy().to_string())
}

#[tauri::command]
async fn probe(files: Vec<String>) -> Vec<mp4::ProbeMeta> {
    tauri::async_runtime::spawn_blocking(move || {
        files
            .into_iter()
            .map(|f| mp4::probe_meta(Path::new(&f)))
            .collect()
    })
    .await
    .unwrap_or_default()
}

#[tauri::command]
async fn read_telemetry_cmd(file: String) -> Option<telemetry::TelemetryData> {
    tauri::async_runtime::spawn_blocking(move || {
        telemetry::read_telemetry(Path::new(&file), None)
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
async fn export_clip_cmd(
    app: AppHandle,
    opts: exporter::ExportOptions,
) -> exporter::ExportResult {
    tauri::async_runtime::spawn_blocking(move || exporter::export_clip(&app, opts))
        .await
        .unwrap_or_else(|e| exporter::ExportResult {
            ok: false,
            out_path: None,
            start_epoch: None,
            no_telemetry: None,
            cancelled: None,
            error: Some(e.to_string()),
        })
}

#[tauri::command]
fn cancel_export_cmd() {
    exporter::cancel_export();
}

async fn copy_image_to_clipboard(app: &AppHandle, w: usize, h: usize, raw: Vec<u8>) -> bool {
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let scheduled = app.run_on_main_thread(move || {
            let ok = Clipboard::new()
                .and_then(|mut cb| {
                    cb.set_image(ImageData {
                        width: w,
                        height: h,
                        bytes: Cow::Owned(raw),
                    })
                })
                .is_ok();
            let _ = tx.send(ok);
        });
        if scheduled.is_err() {
            return false;
        }
        tauri::async_runtime::spawn_blocking(move || rx.recv().unwrap_or(false))
            .await
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        tauri::async_runtime::spawn_blocking(move || {
            Clipboard::new()
                .and_then(|mut cb| {
                    cb.set_image(ImageData {
                        width: w,
                        height: h,
                        bytes: Cow::Owned(raw),
                    })
                })
                .is_ok()
        })
        .await
        .unwrap_or(false)
    }
}

#[tauri::command]
async fn save_snapshot(
    app: AppHandle,
    data_url: String,
    out_dir: Option<String>,
    filename: Option<String>,
) -> SnapshotResult {
    let decoded = tauri::async_runtime::spawn_blocking(move || {
        let b64 = data_url
            .split_once(',')
            .map(|(_, d)| d)
            .unwrap_or(&data_url);
        let bytes = B64
            .decode(b64)
            .map_err(|_| "截图数据解码失败".to_string())?;
        let img = image::load_from_memory(&bytes)
            .map_err(|_| "截图格式无效".to_string())?;
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        Ok::<_, String>((bytes, w as usize, h as usize, rgba.into_raw()))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));

    let (bytes, w, h, raw) = match decoded {
        Ok(v) => v,
        Err(msg) => {
            return SnapshotResult {
                ok: false,
                out_path: None,
                copied: false,
                error: Some(msg),
            };
        }
    };

    let copied = copy_image_to_clipboard(&app, w, h, raw).await;

    if let Some(dir_s) = out_dir.filter(|s| !s.trim().is_empty()) {
        let written = tauri::async_runtime::spawn_blocking(move || {
            let dir = PathBuf::from(&dir_s);
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let base = filename.unwrap_or_else(|| "snapshot".to_string());
            let out_path = exporter::unique_path(&dir, &base, ".png");
            fs::write(&out_path, &bytes).map_err(|e| e.to_string())?;
            Ok::<_, String>(out_path.to_string_lossy().to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));

        return match written {
            Ok(out_path) => SnapshotResult {
                ok: true,
                out_path: Some(out_path),
                copied,
                error: None,
            },
            Err(e) => SnapshotResult {
                ok: false,
                out_path: None,
                copied,
                error: Some(e),
            },
        };
    }

    SnapshotResult {
        ok: true,
        out_path: None,
        copied,
        error: None,
    }
}

fn open_external(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

#[tauri::command]
fn show_item(path: String) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("explorer.exe")
            .arg(format!("/select,{}", path))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").args(["-R", &path]).spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(parent) = Path::new(&path).parent() {
            let _ = Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

#[tauri::command]
fn get_app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn open_url(url: String) {
    if url.starts_with("https://github.com/zhangjiawang975/TeslaVideo")
        || url.starts_with("https://uri.amap.com/")
    {
        open_external(&url);
    }
}

#[tauri::command]
fn open_map(url: String) {
    if url.starts_with("https://uri.amap.com/") {
        open_external(&url);
    }
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Option<updater::UpdateInfo> {
    let ver = app.package_info().version.to_string();
    tauri::async_runtime::spawn_blocking(move || updater::check_for_update(&ver))
        .await
        .ok()
        .flatten()
}

#[tauri::command]
async fn install_update(
    app: AppHandle,
    info: Option<updater::UpdateInfo>,
) -> serde_json::Value {
    if exporter::is_exporting() {
        return serde_json::json!({ "ok": false, "error": "正在导出，请完成后再更新" });
    }
    let res = tauri::async_runtime::spawn_blocking(move || updater::install_update(&app, info))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => serde_json::json!({ "ok": true }),
        Err(e) => serde_json::json!({ "ok": false, "error": e }),
    }
}

#[tauri::command]
fn get_startup_folder() -> Option<String> {
    std::env::var("TESLAVIDEO_AUTO_OPEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn win_state_path(app: &AppHandle) -> Option<PathBuf> {
    let dir = app.path().app_data_dir().ok()?;
    let _ = fs::create_dir_all(&dir);
    Some(dir.join("window-state.json"))
}

fn load_win_state(app: &AppHandle) -> Option<WinState> {
    let p = win_state_path(app)?;
    let txt = fs::read_to_string(p).ok()?;
    serde_json::from_str(&txt).ok()
}

fn save_win_state(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    if win.is_minimized().unwrap_or(false) {
        return;
    }
    let maximized = win.is_maximized().unwrap_or(false);
    let size = win.outer_size().ok();
    let pos = win.outer_position().ok();
    let Some(p) = win_state_path(app) else {
        return;
    };
    if let (Some(s), Some(po)) = (size, pos) {
        let state = WinState {
            x: if maximized { None } else { Some(po.x) },
            y: if maximized { None } else { Some(po.y) },
            width: s.width.max(820),
            height: s.height.max(560),
            maximized,
        };
        if let Ok(json) = serde_json::to_string(&state) {
            let _ = fs::write(p, json);
        }
    }
}

fn main() {
    tauri::Builder::default()
        .register_uri_scheme_protocol("teslacam", |_ctx, req| protocol::handle_request(req))
        .invoke_handler(tauri::generate_handler![
            scan,
            detect,
            pick_folder,
            pick_out_dir,
            probe,
            read_telemetry_cmd,
            export_clip_cmd,
            cancel_export_cmd,
            save_snapshot,
            show_item,
            open_map,
            open_url,
            get_app_version,
            check_update,
            install_update,
            get_startup_folder
        ])
        .setup(|app| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.set_title(&format!("TeslaVideo v{}", app.package_info().version));
                let monitors = win.available_monitors().unwrap_or_default();
                let current = win.current_monitor().ok().flatten();
                if let Some(st) = load_win_state(app.handle()) {
                    let mut target_w = st.width.max(820);
                    let mut target_h = st.height.max(560);
                    let mut place_pos = None;
                    if let (Some(x), Some(y)) = (st.x, st.y) {
                        let visible_mon = monitors.iter().find(|m| {
                            let wa = m.work_area();
                            let ax = wa.position.x;
                            let ay = wa.position.y;
                            let aw = wa.size.width as i32;
                            let ah = wa.size.height as i32;
                            x < ax + aw - 80
                                && x + target_w as i32 > ax + 80
                                && y < ay + ah - 60
                                && y + target_h as i32 > ay + 40
                        });
                        if let Some(m) = visible_mon {
                            let wa = m.work_area();
                            target_w = target_w.min(wa.size.width).max(820);
                            target_h = target_h.min(wa.size.height).max(560);
                            let cx = x.clamp(
                                wa.position.x,
                                (wa.position.x + wa.size.width as i32 - target_w as i32)
                                    .max(wa.position.x),
                            );
                            let cy = y.clamp(
                                wa.position.y,
                                (wa.position.y + wa.size.height as i32 - target_h as i32)
                                    .max(wa.position.y),
                            );
                            place_pos = Some((cx, cy));
                        }
                    } else if let Some(ref m) = current {
                        let wa = m.work_area();
                        target_w = target_w.min(wa.size.width).max(820);
                        target_h = target_h.min(wa.size.height).max(560);
                    }
                    let _ = win.set_size(PhysicalSize::new(target_w, target_h));
                    if let Some((x, y)) = place_pos {
                        let _ = win.set_position(PhysicalPosition::new(x, y));
                    } else {
                        let _ = win.center();
                    }
                    if st.maximized {
                        let _ = win.maximize();
                    }
                } else if let Some(m) = current {
                    let wa = m.work_area();
                    let scale = m.scale_factor();
                    let max_w = (1360.0 * scale) as u32;
                    let max_h = (860.0 * scale) as u32;
                    let min_w = (820.0 * scale) as u32;
                    let min_h = (560.0 * scale) as u32;
                    let w = ((wa.size.width as f64 * 0.92) as u32)
                        .clamp(min_w.min(wa.size.width), max_w.min(wa.size.width));
                    let h = ((wa.size.height as f64 * 0.92) as u32)
                        .clamp(min_h.min(wa.size.height), max_h.min(wa.size.height));
                    let _ = win.set_size(PhysicalSize::new(w, h));
                    let _ = win.center();
                }
            }
            Ok(())
        })
        .on_window_event(|win, event| match event {
            WindowEvent::CloseRequested { .. } => {
                save_win_state(win.app_handle());
                exporter::cancel_export();
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_clip_name() {
        let (ep, cam) = parse_clip_name("2026-05-01_14-30-00-front.mp4").unwrap();
        assert_eq!(cam, "front");
        assert_eq!(ep, 1777645800.0);

        let (ep2, cam2) = parse_clip_name("2026-05-01_14-30-00-LEFT_REPEATER.MP4").unwrap();
        assert_eq!(cam2, "left_repeater");
        assert_eq!(ep2, ep);

        assert!(parse_clip_name("2026-05-01_14-30-00-front.mov").is_none());
        assert!(parse_clip_name("2026-05-01_14-30-00_front.mp4").is_none());
        assert!(parse_clip_name("2026-99-01_14-30-00-front.mp4").is_none());
        assert!(parse_clip_name("2026-05-01_14-30-00-cam1.mp4").is_none());
        assert!(parse_clip_name("thumb.png").is_none());
    }

    #[test]
    fn test_parse_event_epoch() {
        let rfc = Some(serde_json::json!({ "timestamp": "2026-05-01T14:30:00Z" }));
        assert_eq!(parse_event_epoch(&rfc), Some(1777645800.0));

        let naive = Some(serde_json::json!({ "timestamp": "2026-05-01T14:30:00" }));
        assert_eq!(parse_event_epoch(&naive), Some(1777645800.0));

        let frac = Some(serde_json::json!({ "timestamp": "2026-05-01T14:30:00.500" }));
        assert_eq!(parse_event_epoch(&frac), Some(1777645800.0));

        let empty = Some(serde_json::json!({ "timestamp": "  " }));
        assert_eq!(parse_event_epoch(&empty), None);
        assert_eq!(parse_event_epoch(&None), None);
    }
}
