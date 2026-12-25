use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const REPO: &str = "zhangjiawang975/TeslaVideo";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub version: String,
    pub notes: String,
    pub size: u64,
}

struct LatestRelease {
    version: String,
    url: String,
    size: u64,
}

#[cfg(target_os = "windows")]
static LATEST: Lazy<Mutex<Option<LatestRelease>>> = Lazy::new(|| Mutex::new(None));
#[cfg(target_os = "windows")]
static UPDATING: AtomicBool = AtomicBool::new(false);

fn newer(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Vec<u32> {
        s.split('.').map(|p| p.parse().unwrap_or(0)).collect()
    };
    let pa = parse(a);
    let pb = parse(b);
    for i in 0..3 {
        let va = *pa.get(i).unwrap_or(&0);
        let vb = *pb.get(i).unwrap_or(&0);
        if va != vb {
            return va > vb;
        }
    }
    false
}

fn asset_suffix() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "-win-x64.zip"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "-macos-arm64.zip"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "-macos-x64.zip"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "-linux-x64.zip"
    }
}

pub fn check_for_update(current_version: &str) -> Option<UpdateInfo> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", REPO);
    let res = ureq::get(&url)
        .set("User-Agent", "TeslaVideo")
        .set("Accept", "application/vnd.github+json")
        .call()
        .ok()?;
    let rel: serde_json::Value = res.into_json().ok()?;
    let tag = rel.get("tag_name")?.as_str()?.trim_start_matches(['v', 'V']);
    let valid_ver = tag.split('.').count() == 3 && tag.split('.').all(|p| p.parse::<u32>().is_ok());
    if !valid_ver || !newer(tag, current_version) {
        return None;
    }
    let suffix = asset_suffix();
    let asset = rel.get("assets")?.as_array()?.iter().find(|a| {
        a.get("name")
            .and_then(|n| n.as_str())
            .map(|n| n.to_ascii_lowercase().ends_with(suffix))
            .unwrap_or(false)
    })?;
    let dl_url = asset.get("browser_download_url")?.as_str()?.to_string();
    let size = asset.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
    let notes = rel
        .get("body")
        .and_then(|b| b.as_str())
        .unwrap_or("")
        .to_string();

    #[cfg(target_os = "windows")]
    if let Ok(mut g) = LATEST.lock() {
        *g = Some(LatestRelease {
            version: tag.to_string(),
            url: dl_url,
            size,
        });
    }
    #[cfg(not(target_os = "windows"))]
    let _ = dl_url;
    Some(UpdateInfo {
        version: tag.to_string(),
        notes,
        size,
    })
}

#[cfg(target_os = "windows")]
fn find_app_dir(dir: &Path, exe_name: &str) -> Result<PathBuf, String> {
    if dir.join(exe_name).exists() {
        return Ok(dir.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.join(exe_name).exists() {
                return Ok(p);
            }
        }
    }
    Err("更新包中没有找到程序文件".to_string())
}

#[cfg(target_os = "windows")]
const UPDATE_SCRIPT: &str = r#"param($ProcId, $Src, $Dst, $Exe, $Tmp)
Wait-Process -Id $ProcId -Timeout 60 -ErrorAction SilentlyContinue
for ($i = 0; $i -lt 30; $i++) {
  if (-not (Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $Exe })) { break }
  Start-Sleep -Seconds 1
}
robocopy $Src $Dst /E /R:10 /W:1 /NFL /NDL /NJH /NJS /NP | Out-Null
if ($LASTEXITCODE -ge 8) {
  Add-Type -AssemblyName PresentationFramework
  [System.Windows.MessageBox]::Show("Update failed (robocopy $LASTEXITCODE). Please download the latest zip from GitHub.", 'TeslaVideo') | Out-Null
}
Start-Process -FilePath $Exe
Remove-Item -LiteralPath $Tmp -Recurse -Force -ErrorAction SilentlyContinue
"#;

pub fn install_update(app: &AppHandle, info: Option<UpdateInfo>) -> Result<(), String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, info);
        let url = format!("https://github.com/{}/releases/latest", REPO);
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("open").arg(&url).spawn();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = Command::new("xdg-open").arg(&url).spawn();
        }
        return Err("已在浏览器打开最新版本下载页，请下载后覆盖安装".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        install_update_windows(app, info)
    }
}

#[cfg(target_os = "windows")]
fn install_update_windows(app: &AppHandle, info: Option<UpdateInfo>) -> Result<(), String> {
    if UPDATING.swap(true, Ordering::SeqCst) {
        return Err("正在下载更新，请稍候".to_string());
    }
    let rel = {
        let g = LATEST.lock().map_err(|_| "内部状态错误".to_string())?;
        let r = g.as_ref().ok_or("未找到有效的更新信息，请重新启动后再试")?;
        if let Some(ref inf) = info {
            if inf.version != r.version {
                UPDATING.store(false, Ordering::SeqCst);
                return Err("更新版本不匹配，请重试".to_string());
            }
        }
        (r.url.clone(), r.size)
    };

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let install_dir = exe
        .parent()
        .ok_or("无法确定安装目录")?
        .to_path_buf();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("teslavideo-update-{}", stamp));

    let res = (|| -> Result<(), String> {
        fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let zip_path = tmp.join("update.zip");
        let resp = ureq::get(&rel.0)
            .set("User-Agent", "TeslaVideo")
            .call()
            .map_err(|e| format!("下载失败：{}", e))?;
        let total = resp
            .header("content-length")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(rel.1);
        let mut reader = resp.into_reader();
        let mut out = File::create(&zip_path).map_err(|e| e.to_string())?;
        let mut buf = [0u8; 64 * 1024];
        let mut got = 0u64;
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("下载中断：{}", e))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            got += n as u64;
            if total > 0 {
                let p = (got as f64 / total as f64).min(1.0);
                let _ = app.emit("update-progress", p);
            }
        }
        drop(out);

        let unpacked = tmp.join("unpacked");
        fs::create_dir_all(&unpacked).map_err(|e| e.to_string())?;
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let tar = PathBuf::from(sys_root).join("System32").join("tar.exe");
        let mut tar_cmd = Command::new(tar);
        tar_cmd
            .arg("-xf")
            .arg(&zip_path)
            .arg("-C")
            .arg(&unpacked);
        #[cfg(target_os = "windows")]
        tar_cmd.creation_flags(CREATE_NO_WINDOW);
        let st = tar_cmd.status().map_err(|e| format!("解压失败：{}", e))?;
        if !st.success() {
            return Err("解压失败".to_string());
        }

        let exe_name = exe
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("TeslaVideo.exe");
        let src = find_app_dir(&unpacked, exe_name)?;
        let script = tmp.join("update.ps1");
        fs::write(&script, UPDATE_SCRIPT).map_err(|e| e.to_string())?;

        let quote = |s: &str| {
            if s.contains(' ') || s.contains('"') {
                format!("\"{}\"", s)
            } else {
                s.to_string()
            }
        };
        let cmdline = [
            "powershell.exe".to_string(),
            "-NoProfile".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-WindowStyle".to_string(),
            "Hidden".to_string(),
            "-File".to_string(),
            quote(&script.to_string_lossy()),
            "-ProcId".to_string(),
            std::process::id().to_string(),
            "-Src".to_string(),
            quote(&src.to_string_lossy()),
            "-Dst".to_string(),
            quote(&install_dir.to_string_lossy()),
            "-Exe".to_string(),
            quote(&exe.to_string_lossy()),
            "-Tmp".to_string(),
            quote(&tmp.to_string_lossy()),
        ]
        .join(" ");

        let ps = format!(
            "$si = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{{ ShowWindow = [uint16]0 }}; $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{ CommandLine = '{}'; ProcessStartupInformation = $si }}; exit $r.ReturnValue",
            cmdline.replace('\'', "''")
        );
        let utf16: Vec<u8> = ps.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let encoded = B64.encode(utf16);
        let mut launch = Command::new("powershell.exe");
        launch.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
        #[cfg(target_os = "windows")]
        launch.creation_flags(CREATE_NO_WINDOW);
        let status = launch
            .status()
            .map_err(|e| format!("无法启动更新程序：{}", e))?;
        if !status.success() {
            return Err("无法启动更新程序".to_string());
        }
        Ok(())
    })();

    if let Err(e) = res {
        UPDATING.store(false, Ordering::SeqCst);
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_newer_version() {
        assert!(newer("2.0.1", "2.0.0"));
        assert!(newer("2.1.0", "2.0.9"));
        assert!(newer("2.10.0", "2.2.0"));
        assert!(newer("3.0.0", "2.9.9"));
        assert!(newer("2.1", "2.0.9"));

        assert!(!newer("2.0.0", "2.0.0"));
        assert!(!newer("1.9.9", "2.0.0"));
        assert!(!newer("2.0.0", "2.0.1"));
    }
}
