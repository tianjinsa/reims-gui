use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const DEFAULT_DROP_PORT: u16 = 17311;
pub const DROP_PATH: &str = "/host-drop";

#[derive(Clone, Debug)]
pub struct DropTargetConfig {
    pub enabled: bool,
    pub ssh_host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    pub remote_dir: String,
    pub key_path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct DropResultEvent {
    pub count: usize,
    pub ok: bool,
    pub summary: String,
}

#[derive(Deserialize)]
struct DropPayload {
    #[serde(default)]
    paths: Vec<String>,
}

pub struct HostDropHandle {
    config: Arc<RwLock<DropTargetConfig>>,
    running: Arc<AtomicBool>,
}

impl HostDropHandle {
    pub fn start(
        port: u16,
        initial: DropTargetConfig,
        on_event: impl Fn(DropResultEvent) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
            .map_err(|e| format!("无法在 127.0.0.1:{port} 启动拖放接收服务: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置拖放监听器失败: {e}"))?;

        let config = Arc::new(RwLock::new(initial));
        let running = Arc::new(AtomicBool::new(true));
        let callback: Arc<dyn Fn(DropResultEvent) + Send + Sync> = Arc::new(on_event);

        let cfg_bg = config.clone();
        let run_bg = running.clone();
        thread::spawn(move || {
            while run_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let cfg = cfg_bg.clone();
                        let cb = callback.clone();
                        thread::spawn(move || {
                            let _ = handle_drop_request(stream, &cfg, &cb);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(40));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });

        Ok(Self {
            config,
            running,
        })
    }

    pub fn update_config(&self, next: DropTargetConfig) {
        if let Ok(mut g) = self.config.write() {
            *g = next;
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

fn handle_drop_request(
    mut stream: TcpStream,
    cfg_lock: &RwLock<DropTargetConfig>,
    cb: &Arc<dyn Fn(DropResultEvent) + Send + Sync>,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut first_line = String::new();
    if reader.read_line(&mut first_line)? == 0 {
        return Ok(());
    }
    let mut content_len: usize = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let t = line.trim_end_matches(&['\r', '\n'][..]);
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':')
            && k.trim().eq_ignore_ascii_case("Content-Length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }

    let max_body = 4 * 1024 * 1024;
    if content_len > max_body {
        let _ = stream.write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return Ok(());
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body)?;

    // Acknowledge immediately so reims-vgpu's 5s deadline never times out during large SCP transfers
    let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.flush();

    let payload: DropPayload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            cb(DropResultEvent {
                count: 0,
                ok: false,
                summary: format!("解析拖放数据失败: {e}"),
            });
            return Ok(());
        }
    };
    if payload.paths.is_empty() {
        return Ok(());
    }

    let cfg = match cfg_lock.read() {
        Ok(g) => g.clone(),
        Err(_) => return Ok(()),
    };
    if !cfg.enabled {
        return Ok(());
    }

    let paths = payload.paths;
    let count = paths.len();
    let cb2 = cb.clone();
    thread::spawn(move || {
        match upload_via_scp(&cfg, &paths) {
            Ok(summary) => cb2(DropResultEvent {
                count,
                ok: true,
                summary,
            }),
            Err(err) => cb2(DropResultEvent {
                count,
                ok: false,
                summary: err,
            }),
        }
    });

    Ok(())
}

pub fn upload_via_scp(cfg: &DropTargetConfig, paths: &[String]) -> Result<String, String> {
    if !cfg.key_path.is_file() {
        return Err(
            "尚未配置免密 SSH 密钥：请先在「文件传输 → 窗口拖放」中点击「一键生成并部署免密密钥」"
                .into(),
        );
    }
    let mut cmd = Command::new("scp.exe");
    cmd.args([
        "-r",
        "-P",
        &cfg.ssh_port.to_string(),
        "-i",
        &cfg.key_path.to_string_lossy(),
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "ConnectTimeout=6",
    ]);
    for p in paths {
        cmd.arg(p);
    }
    let remote_dir = if cfg.remote_dir.trim().is_empty() {
        "~/Desktop/"
    } else {
        cfg.remote_dir.trim()
    };
    let dest = format!("{}@{}:{}", cfg.ssh_user, cfg.ssh_host, remote_dir);
    cmd.arg(&dest);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd
        .output()
        .map_err(|e| format!("无法执行 scp.exe: {e}"))?;
    if out.status.success() {
        let names: Vec<String> = paths
            .iter()
            .filter_map(|p| std::path::Path::new(p).file_name())
            .map(|n| n.to_string_lossy().to_string())
            .collect();
        Ok(format!(
            "已传送 {} 项至 macOS ({remote_dir})：{}",
            paths.len(),
            names.join(", ")
        ))
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.contains("Permission denied") {
            Err("SSH 免密认证被拒绝：请先点击「一键生成并部署免密密钥」（输入一次 macOS 密码即可永久免密）".into())
        } else if err.is_empty() {
            Err(format!("SCP 传送失败，退出码 {:?}", out.status.code()))
        } else {
            Err(format!("SCP 传送失败：{err}"))
        }
    }
}

/// Ensures an ED25519 key exists at `key_path` (no passphrase) and returns the public key line.
pub fn ensure_ssh_key(key_path: &std::path::Path) -> Result<String, String> {
    let pub_path = PathBuf::from(format!("{}.pub", key_path.display()));
    if !key_path.is_file() || !pub_path.is_file() {
        if let Some(parent) = key_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut cmd = Command::new("ssh-keygen.exe");
        cmd.args([
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "reims-gui-host-drop",
            "-f",
            &key_path.to_string_lossy(),
        ]);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd
            .output()
            .map_err(|e| format!("无法运行 ssh-keygen.exe: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "生成 SSH 密钥失败: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    std::fs::read_to_string(&pub_path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("读取公钥失败: {e}"))
}

/// Launches an interactive terminal running a PowerShell script via `-EncodedCommand` so
/// Windows Terminal (`wt.exe`) never misparses `;` or quotes as subcommands.
pub fn launch_terminal_script(title: &str, ps_script: &str) -> Result<(), String> {
    let encoded = crate::smb::base64_utf16le(ps_script);
    // Prefer powershell.exe (always present on Windows) unless pwsh.exe is explicitly installed
    let shell = if Command::new("pwsh.exe")
        .arg("-Version")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok()
    {
        "pwsh.exe"
    } else {
        "powershell.exe"
    };

    if Command::new("wt.exe")
        .args([
            "new-tab",
            "--title",
            title,
            "--",
            shell,
            "-NoExit",
            "-NoProfile",
            "-EncodedCommand",
            &encoded,
        ])
        .spawn()
        .is_ok()
    {
        return Ok(());
    }

    Command::new(shell)
        .args(["-NoExit", "-NoProfile", "-EncodedCommand", &encoded])
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法打开终端 ({shell}): {e}"))
}

/// Opens a visible terminal that appends the generated public key to macOS `~/.ssh/authorized_keys`
/// (user enters their macOS password once, then drag-and-drop & SSH become passwordless forever).
pub fn launch_deploy_key_terminal(
    key_path: &std::path::Path,
    ssh_host: &str,
    ssh_port: u16,
    ssh_user: &str,
) -> Result<(), String> {
    let pub_key = ensure_ssh_key(key_path)?;
    let host = if ssh_host.trim().is_empty() {
        "127.0.0.1"
    } else {
        ssh_host.trim()
    };
    let ps_pub = pub_key.replace('\'', "''");
    let remote_cmd = format!(
        "mkdir -p ~/.ssh && chmod 700 ~/.ssh && (grep -qxF '{pub_key}' ~/.ssh/authorized_keys 2>/dev/null || echo '{pub_key}' >> ~/.ssh/authorized_keys) && chmod 600 ~/.ssh/authorized_keys && echo '=== 免密密钥部署成功，现在可以直接拖文件到 macOS 窗口 ==='"
    );
    let ps_remote = remote_cmd.replace('\'', "''");
    let ps_script = format!(
        "$ErrorActionPreference = 'Continue'\n\
         Write-Host '正在将 reims-gui 公钥部署到 {ssh_user}@{host}:{ssh_port} ...' -ForegroundColor Cyan\n\
         Write-Host '公钥: {ps_pub}' -ForegroundColor DarkGray\n\
         Write-Host '请在下方输入一次 macOS 登录密码（输入时不显示字符，输完按回车）：' -ForegroundColor Yellow\n\
         & ssh.exe -p {ssh_port} -o StrictHostKeyChecking=accept-new '{ssh_user}@{host}' '{ps_remote}'\n\
         if ($LASTEXITCODE -eq 0) {{\n\
           Write-Host '部署完成！之后拖放文件和打开 SSH 将自动免密。' -ForegroundColor Green\n\
         }} else {{\n\
           Write-Host \"SSH 返回错误码 $LASTEXITCODE，请确认 macOS 已启动且用户名/密码正确。\" -ForegroundColor Red\n\
         }}"
    );
    launch_terminal_script("部署 macOS 免密密钥", &ps_script)
}
