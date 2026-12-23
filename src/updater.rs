use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const RELEASES_API: &str = "https://api.github.com/repos/steelbrain/reims-vgpu/releases?per_page=15";

#[derive(Clone, Debug)]
pub struct InstalledReims {
    pub dir: PathBuf,
    pub ctl_exe: PathBuf,
    pub folder_name: String,
    pub version_text: String,
    pub is_active: bool,
}

#[derive(Clone, Debug)]
pub struct ReleaseAssetInfo {
    pub tag_name: String,
    pub published_at: String,
    pub is_nightly: bool,
    pub html_url: String,
    pub asset_name: String,
    pub asset_size: u64,
    pub download_url: String,
}

#[derive(Clone, Debug)]
pub struct DownloadProgress {
    pub tag: String,
    pub phase: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: f64,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    #[serde(default)]
    size: u64,
    browser_download_url: String,
}

/// Queries `reims-ctl.exe --version`.
pub fn query_ctl_version(ctl_exe: &Path) -> String {
    if !ctl_exe.is_file() {
        return "未安装".into();
    }
    let mut c = Command::new(ctl_exe);
    c.arg("--version");
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    match c.output() {
        Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                "未知版本".into()
            } else {
                s
            }
        }
        _ => "无法读取版本".into(),
    }
}

/// Scans `install_root` for extracted `reims-vgpu-*` folders containing `bin\reims-ctl.exe`.
pub fn scan_installed_versions(install_root: &Path, active_ctl: &Path) -> Vec<InstalledReims> {
    let mut list = Vec::new();
    let active_canon = fs::canonicalize(active_ctl).ok();

    if let Ok(entries) = fs::read_dir(install_root) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let ctl_exe = dir.join("bin").join("reims-ctl.exe");
            if !ctl_exe.is_file() {
                continue;
            }
            let is_active = match (&active_canon, fs::canonicalize(&ctl_exe).ok()) {
                (Some(a), Some(b)) => a == &b,
                _ => ctl_exe == active_ctl,
            };
            let folder_name = dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let version_text = query_ctl_version(&ctl_exe);
            list.push(InstalledReims {
                dir,
                ctl_exe,
                folder_name,
                version_text,
                is_active,
            });
        }
    }

    // If active_ctl lives outside install_root, still include it at the top
    if active_ctl.is_file() && !list.iter().any(|i| i.is_active)
        && let Some(dir) = active_ctl.parent().and_then(|p| p.parent())
    {
        let folder_name = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| dir.display().to_string());
        list.push(InstalledReims {
            dir: dir.to_path_buf(),
            ctl_exe: active_ctl.to_path_buf(),
            folder_name,
            version_text: query_ctl_version(active_ctl),
            is_active: true,
        });
    }

    // Sort newest folder name first
    list.sort_by(|a, b| b.folder_name.cmp(&a.folder_name));
    list
}

/// Fetches recent `steelbrain/reims-vgpu` GitHub Releases with Windows x86_64 zip assets.
pub fn fetch_github_releases() -> Result<Vec<ReleaseAssetInfo>, String> {
    let mut cmd = Command::new("curl.exe");
    cmd.args([
        "-fsSL",
        "--connect-timeout",
        "15",
        "--max-time",
        "30",
        "-H",
        "User-Agent: reims-gui/0.1",
        "-H",
        "Accept: application/vnd.github+json",
        RELEASES_API,
    ]);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd
        .output()
        .map_err(|e| format!("无法调用 curl.exe 检查更新: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("访问 GitHub Releases 失败：{err}"));
    }

    let raw: Vec<GhRelease> = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("解析 GitHub Releases JSON 失败: {e}"))?;

    let mut releases = Vec::new();
    for r in raw {
        let win_asset = r.assets.into_iter().find(|a| {
            let low = a.name.to_ascii_lowercase();
            low.contains("windows") && low.contains("x86_64") && low.ends_with(".zip")
        });
        if let Some(asset) = win_asset {
            let is_nightly = r.prerelease || r.tag_name.to_ascii_lowercase().starts_with("nightly");
            let published = r
                .published_at
                .unwrap_or_default()
                .replace('T', " ")
                .trim_end_matches('Z')
                .to_string();
            releases.push(ReleaseAssetInfo {
                tag_name: r.tag_name,
                published_at: published,
                is_nightly,
                html_url: r.html_url,
                asset_name: asset.name,
                asset_size: asset.size,
                download_url: asset.browser_download_url,
            });
        }
    }

    if releases.is_empty() {
        return Err("未在 GitHub Releases 中找到 Windows x86_64 预编译包".into());
    }
    Ok(releases)
}

/// Downloads a Windows x86_64 release zip with live progress & resume support, extracts it into
/// `install_root`, cleans up the zip file, and returns the installed `bin\reims-ctl.exe` path.
pub fn download_and_install_release(
    release: &ReleaseAssetInfo,
    install_root: &Path,
    mirror_prefix: &str,
    cancel: Arc<AtomicBool>,
    on_progress: impl Fn(DownloadProgress),
) -> Result<PathBuf, String> {
    fs::create_dir_all(install_root)
        .map_err(|e| format!("无法创建安装目录 {}: {e}", install_root.display()))?;

    let dl_dir = install_root.join(".downloads");
    fs::create_dir_all(&dl_dir)
        .map_err(|e| format!("无法创建下载缓存目录 {}: {e}", dl_dir.display()))?;

    let zip_path = dl_dir.join(&release.asset_name);
    let url = apply_mirror(&release.download_url, mirror_prefix);

    on_progress(DownloadProgress {
        tag: release.tag_name.clone(),
        phase: "正在连接下载服务器…".into(),
        downloaded_bytes: 0,
        total_bytes: release.asset_size,
        speed_bps: 0.0,
    });

    let mut child = Command::new("curl.exe")
        .args([
            "-fSL",
            "-C",
            "-",
            "--retry",
            "2",
            "--connect-timeout",
            "20",
            "-o",
            &zip_path.to_string_lossy(),
            &url,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动 curl.exe 下载失败: {e}"))?;

    let mut last_bytes = fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0);
    let mut last_tick = Instant::now();
    let mut smoothed_speed = 0.0f64;

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("已取消下载（保留断点文件，下次可继续断点续传）".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let mut err = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut se, &mut err);
                    }
                    return Err(format!(
                        "下载失败（退出码 {:?}）：{}",
                        status.code(),
                        err.trim()
                    ));
                }
                break;
            }
            Ok(None) => {
                thread::sleep(Duration::from_millis(250));
                let cur_bytes = fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0);
                let dt = last_tick.elapsed().as_secs_f64().max(0.05);
                let inst_speed = cur_bytes.saturating_sub(last_bytes) as f64 / dt;
                smoothed_speed = if smoothed_speed <= 1.0 {
                    inst_speed
                } else {
                    smoothed_speed * 0.65 + inst_speed * 0.35
                };
                last_bytes = cur_bytes;
                last_tick = Instant::now();

                on_progress(DownloadProgress {
                    tag: release.tag_name.clone(),
                    phase: "正在下载压缩包…".into(),
                    downloaded_bytes: cur_bytes,
                    total_bytes: release.asset_size.max(cur_bytes),
                    speed_bps: smoothed_speed,
                });
            }
            Err(e) => return Err(format!("监控下载进程失败: {e}")),
        }
    }

    on_progress(DownloadProgress {
        tag: release.tag_name.clone(),
        phase: "下载完成，正在解压到 E 盘…".into(),
        downloaded_bytes: release.asset_size,
        total_bytes: release.asset_size,
        speed_bps: 0.0,
    });

    let folder_stem = release
        .asset_name
        .strip_suffix(".zip")
        .unwrap_or(&release.tag_name);
    let target_dir = install_root.join(folder_stem);
    let staging_dir = dl_dir.join(format!("extract-{}", folder_stem));
    let _ = fs::remove_dir_all(&staging_dir);
    fs::create_dir_all(&staging_dir)
        .map_err(|e| format!("无法创建解压临时目录: {e}"))?;

    // Extract via built-in Windows tar.exe (fast), fallback to PowerShell Expand-Archive
    let tar_ok = Command::new("tar.exe")
        .args([
            "-xf",
            &zip_path.to_string_lossy(),
            "-C",
            &staging_dir.to_string_lossy(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|s| s.success());

    if !tar_ok {
        let ps_zip = zip_path.to_string_lossy().replace('\'', "''");
        let ps_dst = staging_dir.to_string_lossy().replace('\'', "''");
        let status = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                &format!("Expand-Archive -LiteralPath '{ps_zip}' -DestinationPath '{ps_dst}' -Force"),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("解压压缩包失败: {e}"))?;
        if !status.success() {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err("解压 zip 文件失败，压缩包可能不完整，请重试下载".into());
        }
    }

    // Locate bin/reims-ctl.exe inside staging_dir (either directly or inside one nested subfolder)
    let source_root = find_extracted_root(&staging_dir).ok_or_else(|| {
        let _ = fs::remove_dir_all(&staging_dir);
        "解压后未找到 bin\\reims-ctl.exe，请检查发布包内容".to_string()
    })?;

    if target_dir.exists() {
        fs::remove_dir_all(&target_dir).map_err(|e| {
            format!(
                "无法覆盖已存在的旧目录 {}（请先关闭正在运行的虚拟机）: {e}",
                target_dir.display()
            )
        })?;
    }

    fs::rename(&source_root, &target_dir).map_err(|e| {
        format!(
            "移动解压目录到 {} 失败: {e}",
            target_dir.display()
        )
    })?;
    let _ = fs::remove_dir_all(&staging_dir);
    let _ = fs::remove_file(&zip_path);

    let ctl_exe = target_dir.join("bin").join("reims-ctl.exe");
    if !ctl_exe.is_file() {
        return Err(format!("安装后未找到 {}", ctl_exe.display()));
    }

    Ok(ctl_exe)
}

fn find_extracted_root(staging_dir: &Path) -> Option<PathBuf> {
    if staging_dir.join("bin").join("reims-ctl.exe").is_file() {
        return Some(staging_dir.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(staging_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.join("bin").join("reims-ctl.exe").is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn apply_mirror(download_url: &str, mirror_prefix: &str) -> String {
    let prefix = mirror_prefix.trim();
    if prefix.is_empty() {
        return download_url.to_string();
    }
    if prefix.ends_with('/') {
        format!("{prefix}{download_url}")
    } else {
        format!("{prefix}/{download_url}")
    }
}

/// Keeps `<install_root>\reims-ctl.cmd` synchronized with the active `reims-ctl.exe`.
pub fn sync_cmd_wrapper(
    install_root: &Path,
    ctl_exe: &Path,
    data_dir: &Path,
    config_dir: &Path,
    cache_dir: &Path,
) {
    let wrapper = install_root.join("reims-ctl.cmd");
    let content = format!(
        "@echo off\r\nsetlocal\r\n\
         set \"REIMS_CTL_DATA_DIR={}\"\r\n\
         set \"REIMS_CTL_CONFIG_DIR={}\"\r\n\
         set \"XDG_CACHE_HOME={}\"\r\n\
         \"{}\" %*\r\n",
        data_dir.display(),
        config_dir.display(),
        cache_dir.display(),
        ctl_exe.display()
    );
    let _ = fs::write(wrapper, content);
}

/// Safely removes an inactive installed `reims-vgpu` directory.
pub fn remove_installed_version(dir: &Path, active_ctl: &Path) -> Result<String, String> {
    let ctl = dir.join("bin").join("reims-ctl.exe");
    if !ctl.is_file() {
        return Err(format!("安全校验失败：{} 不是有效的 reims-vgpu 目录", dir.display()));
    }
    if let (Ok(a), Ok(b)) = (fs::canonicalize(&ctl), fs::canonicalize(active_ctl))
        && a == b
    {
        return Err("无法删除当前正在使用的 reims-vgpu 版本，请先切换到其他版本".into());
    }
    fs::remove_dir_all(dir)
        .map_err(|e| format!("删除目录 {} 失败（请确认没有正在运行的虚拟机占用）: {e}", dir.display()))?;
    Ok(format!("已移除旧版本 {}", dir.display()))
}

/// Opens a URL in the user's default browser.
pub fn open_url(url: &str) {
    let _ = Command::new("cmd.exe")
        .args(["/C", "start", "", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

pub fn format_speed(bps: f64) -> String {
    if bps <= 1.0 {
        return String::new();
    }
    if bps >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bps / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB/s", bps / 1024.0)
    }
}
