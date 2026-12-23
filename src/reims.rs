use crate::webdav::SharedFolder;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct ReimsEnv {
    pub ctl_exe: PathBuf,
    pub install_root: PathBuf,
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl ReimsEnv {
    pub fn discover() -> Self {
        let home = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let default_base = home.join(".reims-vgpu");

        let data_dir = std::env::var_os("REIMS_CTL_DATA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_base.join("data"));

        let config_dir = std::env::var_os("REIMS_CTL_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_base.join("config"));

        let cache_dir = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_base.join("cache"));

        let prefs = GuiPrefs::load(&config_dir.join("reims-gui.toml"));
        let install_root = if !prefs.reims_install_root.trim().is_empty() {
            PathBuf::from(prefs.reims_install_root.trim())
        } else {
            default_install_root_path()
        };

        let ctl_exe = if !prefs.active_reims_dir.trim().is_empty() {
            let cand = PathBuf::from(prefs.active_reims_dir.trim())
                .join("bin")
                .join("reims-ctl.exe");
            if cand.is_file() {
                cand
            } else {
                find_reims_ctl_in(&install_root)
                    .or_else(find_reims_ctl)
                    .unwrap_or(cand)
            }
        } else {
            find_reims_ctl_in(&install_root)
                .or_else(find_reims_ctl)
                .unwrap_or_else(|| {
                    install_root
                        .join("reims-vgpu-2026-12-22.6f5b0c8-windows-x86_64")
                        .join("bin")
                        .join("reims-ctl.exe")
                })
        };

        Self {
            ctl_exe,
            install_root,
            data_dir,
            config_dir,
            cache_dir,
        }
    }

    pub fn is_ctl_available(&self) -> bool {
        self.ctl_exe.is_file()
    }

    pub fn prefs_path(&self) -> PathBuf {
        self.config_dir.join("reims-gui.toml")
    }

    pub fn ssh_key_path(&self) -> PathBuf {
        self.config_dir.join("reims-gui-id_ed25519")
    }

    pub fn qemu_exe_path(&self) -> PathBuf {
        self.ctl_exe
            .parent()
            .map(|p| p.join("qemu-system-x86_64.exe"))
            .unwrap_or_else(|| PathBuf::from("qemu-system-x86_64.exe"))
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(&self.ctl_exe);
        c.env("REIMS_CTL_DATA_DIR", &self.data_dir)
            .env("REIMS_CTL_CONFIG_DIR", &self.config_dir)
            .env("XDG_CACHE_HOME", &self.cache_dir);
        #[cfg(windows)]
        c.creation_flags(CREATE_NO_WINDOW);
        c
    }

    pub fn run(&self, args: &[&str]) -> Result<String, String> {
        let output = self
            .cmd()
            .args(args)
            .output()
            .map_err(|e| format!("无法执行 {}: {e}", self.ctl_exe.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim_end().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim_end().to_string();
        if output.status.success() {
            if stdout.is_empty() && !stderr.is_empty() {
                Ok(stderr)
            } else if !stderr.is_empty() {
                Ok(format!("{stdout}\n{stderr}"))
            } else {
                Ok(stdout)
            }
        } else {
            let msg = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("命令退出码: {:?}", output.status.code())
            };
            Err(msg)
        }
    }

    pub fn list_vms(&self) -> Result<Vec<VmSummary>, String> {
        let out = self.run(&["list"])?;
        let mut vms = Vec::new();
        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("NAME ")
                || trimmed.starts_with("No VMs yet")
            {
                continue;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() >= 6 {
                let name = parts[0].to_string();
                let state = parts[1].to_string();
                let cpus = parts[2].parse::<u32>().unwrap_or(0);
                let memory = parts[3].to_string();
                let graphics = parts[4].to_string();
                let dir = PathBuf::from(parts[5..].join(" "));
                vms.push(VmSummary {
                    name,
                    state,
                    cpus,
                    memory,
                    graphics,
                    dir,
                });
            }
        }
        Ok(vms)
    }

    pub fn inspect_vm(&self, name: &str) -> Result<VmDetail, String> {
        let raw = self.run(&["show", name])?;
        let mut detail = VmDetail {
            name: name.to_string(),
            raw_show: raw.clone(),
            ..Default::default()
        };

        for line in raw.lines() {
            let trimmed = line.trim();
            if let Some((k, v)) = split_kv(trimmed) {
                match k {
                    "state" => {
                        detail.state_line = v.to_string();
                        detail.running = v.starts_with("running");
                        detail.headless = v.contains("headless");
                        if let Some(pid) = parse_pid(v) {
                            detail.pid = Some(pid);
                        }
                    }
                    "kind" => detail.kind = v.to_string(),
                    "directory" => detail.dir = PathBuf::from(v),
                    "cpus" => detail.cpus = v.parse().unwrap_or(detail.cpus),
                    "memory" => detail.memory = v.to_string(),
                    "disk" => detail.disk = v.to_string(),
                    "graphics" => detail.graphics = v.to_string(),
                    "display" => detail.display = v.to_string(),
                    "gpu" => detail.gpu = v.to_string(),
                    "installer" => detail.installer = v.to_string(),
                    "cpu model" => detail.cpu_model = v.to_string(),
                    "audio" => detail.audio_text = v.to_string(),
                    "network" => detail.network_text = v.to_string(),
                    "logs" => detail.logs_text = v.to_string(),
                    _ => {}
                }
            }
        }

        // Read vm.toml for exact editable fields
        let toml_path = detail.dir.join("vm.toml");
        if let Ok(text) = std::fs::read_to_string(&toml_path)
            && let Ok(cfg) = toml::from_str::<VmToml>(&text)
        {
            detail.toml = Some(cfg);
        }

        // Disk file actual size on host
        if let Some(cfg) = &detail.toml {
            let disk_path = detail.dir.join(&cfg.disk);
            if let Ok(meta) = std::fs::metadata(&disk_path) {
                detail.disk_bytes = Some(meta.len());
            }
        }

        // Live memory usage of QEMU process if running
        if let Some(pid) = detail.pid {
            detail.process_mem_mb = query_pid_mem_mb(pid);
        }

        // Probe local forwarded ports quickly
        if let Some(cfg) = &detail.toml {
            for fwd in &cfg.network.forwards {
                let ok = probe_local_port(fwd.host_port);
                detail.forward_probes.push((fwd.host_port, fwd.guest_port, ok));
                if fwd.guest_port == 22 && ok {
                    detail.ssh_reachable = true;
                }
            }
            let ssh = cfg.network.ssh_port.unwrap_or(0);
            if ssh > 0 {
                detail.ssh_reachable = probe_local_port(ssh);
            }
        }

        Ok(detail)
    }

    pub fn list_gpus(&self) -> Vec<GpuOption> {
        let mut out = vec![GpuOption {
            value: "auto".to_string(),
            label: "自动选择（优先独立显卡）".to_string(),
        }];
        if let Ok(text) = self.run(&["gpus"]) {
            for line in text.lines() {
                let t = line.trim();
                if let Some((num_part, rest)) = t.split_once('.')
                    && let Ok(num) = num_part.trim().parse::<u32>()
                {
                    let name = rest
                        .split("  ")
                        .next()
                        .unwrap_or(rest)
                        .trim()
                        .to_string();
                    out.push(GpuOption {
                        value: num.to_string(),
                        label: format!("#{num} {name}"),
                    });
                }
            }
        }
        out
    }

    pub fn list_snapshots(&self, vm: &str) -> Result<Vec<SnapshotEntry>, String> {
        let out = self.run(&["snapshot", "list", vm])?;
        let mut list = Vec::new();
        for line in out.lines() {
            let t = line.trim();
            if t.is_empty()
                || t.starts_with("NAME ")
                || t.starts_with("No snapshots")
                || t.contains("has no snapshots")
            {
                continue;
            }
            let parts: Vec<&str> = t.split_whitespace().collect();
            if !parts.is_empty() {
                let name = parts[0].to_string();
                let info = if parts.len() > 1 {
                    parts[1..].join("  ")
                } else {
                    String::new()
                };
                list.push(SnapshotEntry { name, info });
            }
        }
        Ok(list)
    }

    pub fn read_log_tail(&self, vm_dir: &Path, filename: &str, max_lines: usize) -> String {
        let p = vm_dir.join("logs").join(filename);
        match std::fs::read_to_string(&p) {
            Ok(content) => {
                let lines: Vec<&str> = content.lines().collect();
                let start = lines.len().saturating_sub(max_lines);
                lines[start..].join("\n")
            }
            Err(_) => format!("（尚未生成日志文件：{}）", p.display()),
        }
    }

    pub fn apply_settings(&self, vm: &str, form: &SettingsForm) -> Result<String, String> {
        let mut args: Vec<String> = vec!["set".into(), vm.into()];
        args.push("--cpus".into());
        args.push(form.cpus.to_string());
        args.push("--memory".into());
        args.push(format!("{}G", form.memory_gb));
        if !form.resolution.trim().is_empty() {
            args.push("--resolution".into());
            args.push(form.resolution.trim().to_string());
        }
        args.push("--borderless".into());
        args.push(if form.borderless { "true" } else { "false" }.into());
        args.push("--audio".into());
        args.push(if form.audio { "true" } else { "false" }.into());
        args.push("--logs".into());
        args.push(if form.logs { "true" } else { "false" }.into());
        args.push("--network".into());
        args.push(if form.network { "true" } else { "false" }.into());
        args.push("--gpu".into());
        args.push(form.gpu.clone());

        let ssh_port: u16 = form.ssh_port.trim().parse().unwrap_or(0);
        args.push("--ssh-port".into());
        args.push(ssh_port.to_string());

        let forwards: Vec<String> = form
            .forwards_text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToString::to_string)
            .collect();
        if forwards.is_empty() {
            args.push("--forward".into());
            args.push("none".into());
        } else {
            for f in forwards {
                args.push("--forward".into());
                args.push(f);
            }
        }

        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run(&refs)
    }

    pub fn set_network(&self, vm: &str, enabled: bool) -> Result<String, String> {
        self.run(&["set", vm, "--network", if enabled { "true" } else { "false" }])
    }

    /// Toggles LAN exposure (0.0.0.0 vs 127.0.0.1) for SSH (guest 22) and LocalSend (guest 53317)
    /// forwards on the selected VM. Changes apply after VM restart.
    pub fn set_lan_access(
        &self,
        vm: &str,
        detail: &VmDetail,
        allow_lan: bool,
    ) -> Result<String, String> {
        let bind = if allow_lan { "0.0.0.0" } else { "127.0.0.1" };
        let mut forwards: Vec<String> = Vec::new();
        let mut has_ssh = false;
        let mut has_ls = false;

        if let Some(cfg) = &detail.toml {
            for f in &cfg.network.forwards {
                let proto = if f.protocol.is_empty() {
                    "tcp"
                } else {
                    f.protocol.as_str()
                };
                if f.guest_port == 22 {
                    has_ssh = true;
                    forwards.push(format!("{proto}:{bind}:{}-:22", f.host_port));
                } else if f.guest_port == 53317 {
                    has_ls = true;
                    forwards.push(format!("{proto}:{bind}:{}-:53317", f.host_port));
                } else {
                    forwards.push(f.to_cli_spec());
                }
            }
            if !has_ssh {
                let p = cfg.network.ssh_port.filter(|&p| p > 0).unwrap_or(22);
                forwards.push(format!("tcp:{bind}:{p}-:22"));
            }
            if !has_ls {
                forwards.push(format!("tcp:{bind}:53318-:53317"));
            }
        } else {
            forwards.push(format!("tcp:{bind}:22-:22"));
            forwards.push("tcp:127.0.0.1:5900-:5900".into());
            forwards.push("tcp:127.0.0.1:1445-:445".into());
            forwards.push(format!("tcp:{bind}:53318-:53317"));
        }

        let mut args: Vec<String> = vec![
            "set".into(),
            vm.into(),
            "--ssh-port".into(),
            "0".into(),
        ];
        for f in forwards {
            args.push("--forward".into());
            args.push(f);
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run(&refs)
    }

    pub fn set_host_drop_env(&self, vm: &str, url: Option<&str>) -> Result<String, String> {
        let kv = match url {
            Some(u) => format!("REIMS_VGPU_WINDOW_HOST_DROP_URL={u}"),
            None => "REIMS_VGPU_WINDOW_HOST_DROP_URL=".to_string(),
        };
        self.run(&["set", vm, "--env", &kv])
    }

    pub fn eject_installer(&self, vm: &str) -> Result<String, String> {
        self.run(&["eject", vm])
    }

    pub fn delete_vm(
        &self,
        vm: &str,
        keep_files: bool,
        stop_first: bool,
    ) -> Result<String, String> {
        let mut log = String::new();
        if stop_first {
            let _ = self.run(&["stop", vm, "--force"]);
            log.push_str("已先强制停止正在运行的虚拟机。\n");
        }
        let mut args: Vec<&str> = vec!["delete", vm, "--yes"];
        if keep_files {
            args.push("--keep-files");
        }
        let out = self.run(&args)?;
        log.push_str(&out);
        Ok(log)
    }

    pub fn create_vm(&self, form: &CreateVmForm) -> Result<String, String> {
        let name = form.name.trim();
        if name.is_empty() {
            return Err("请输入虚拟机名称（例如 macos-26-dev）".into());
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err("虚拟机名称仅支持英文字母、数字、短横线(-)、下划线(_)和点(.)".into());
        }

        let img = form.image_path.trim();
        if img.is_empty() {
            return Err("请先选择由您提供的 macOS 安装镜像或虚拟磁盘文件".into());
        }
        if !Path::new(img).is_file() {
            return Err(format!("指定的镜像文件不存在：{img}"));
        }

        let mut args: Vec<String> = vec!["create".into(), name.into()];

        if !form.custom_dir.trim().is_empty() {
            args.push("--dir".into());
            args.push(form.custom_dir.trim().to_string());
        }

        match form.source_mode {
            CreateSourceMode::Installer => {
                args.push("--installer".into());
                args.push(img.to_string());
                args.push("--disk-size".into());
                args.push(format!("{}G", form.disk_size_gb.clamp(32, 2048)));
                if !form.prev_lang.trim().is_empty() {
                    args.push("--prev-lang".into());
                    args.push(form.prev_lang.trim().to_string());
                }
            }
            CreateSourceMode::ExistingDisk => {
                args.push("--disk".into());
                args.push(img.to_string());
                args.push("--disk-mode".into());
                args.push(if form.disk_in_place {
                    "in-place".into()
                } else {
                    "copy".into()
                });
                if !form.opencore_path.trim().is_empty() {
                    let oc = form.opencore_path.trim();
                    if !Path::new(oc).is_file() {
                        return Err(format!("指定的 OpenCore 镜像不存在：{oc}"));
                    }
                    args.push("--opencore".into());
                    args.push(oc.to_string());
                }
            }
        }

        args.push("--cpus".into());
        args.push(form.cpus.clamp(2, 32).to_string());
        args.push("--memory".into());
        args.push(format!("{}G", form.memory_gb.clamp(4, 64)));
        if !form.resolution.trim().is_empty() {
            args.push("--resolution".into());
            args.push(form.resolution.trim().to_string());
        }
        if !form.gpu.trim().is_empty() {
            args.push("--gpu".into());
            args.push(form.gpu.trim().to_string());
        }
        args.push("--audio".into());
        args.push(if form.audio { "true" } else { "false" }.into());
        args.push("--logs".into());
        args.push(if form.logs { "true" } else { "false" }.into());
        args.push("--network".into());
        args.push(if form.network { "true" } else { "false" }.into());

        if form.setup_recommended_forwards {
            let bind = if form.allow_lan { "0.0.0.0" } else { "127.0.0.1" };
            let ssh_p: u16 = form.ssh_port.trim().parse().unwrap_or(2222);
            args.push("--ssh-port".into());
            args.push("0".into());
            if ssh_p > 0 {
                args.push("--forward".into());
                args.push(format!("tcp:{bind}:{ssh_p}-:22"));
            }
            if form.add_vnc_smb_localsend {
                let ls_p: u16 = form.localsend_port.trim().parse().unwrap_or(53319);
                let vnc_p: u16 = form.vnc_port.trim().parse().unwrap_or(5901);
                let smb_p: u16 = form.smb_port.trim().parse().unwrap_or(1446);
                if vnc_p > 0 {
                    args.push("--forward".into());
                    args.push(format!("tcp:127.0.0.1:{vnc_p}-:5900"));
                }
                if smb_p > 0 {
                    args.push("--forward".into());
                    args.push(format!("tcp:127.0.0.1:{smb_p}-:445"));
                }
                if ls_p > 0 {
                    args.push("--forward".into());
                    args.push(format!("tcp:{bind}:{ls_p}-:53317"));
                }
            }
        }

        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut output = self.run(&refs)?;

        if form.enable_host_drop {
            let url = format!(
                "http://127.0.0.1:{}{}",
                crate::host_drop::DEFAULT_DROP_PORT,
                crate::host_drop::DROP_PATH
            );
            if let Ok(env_out) = self.set_host_drop_env(name, Some(&url)) {
                output.push('\n');
                output.push_str(&env_out);
            }
        }

        if form.start_after_create {
            let start_out = self.run(&["start", name])?;
            output.push('\n');
            output.push_str(&start_out);
        }

        Ok(output)
    }

    pub fn open_ssh_terminal(
        &self,
        user: &str,
        host: &str,
        port: u16,
        key_path: Option<&Path>,
    ) -> Result<(), String> {
        let host = if host.trim().is_empty() {
            "127.0.0.2"
        } else {
            host.trim()
        };
        let mut args = Vec::new();
        if port != 22 {
            args.push(format!("-p {port}"));
        }
        if let Some(kp) = key_path.filter(|p| p.is_file()) {
            let escaped = kp.to_string_lossy().replace('\'', "''");
            args.push(format!("-i '{escaped}'"));
        }
        let target = format!("{user}@{host}").replace('\'', "''");
        let ps_script = format!("& ssh.exe {} '{target}'", args.join(" "));
        crate::host_drop::launch_terminal_script(&format!("macOS SSH ({host}:{port})"), &ps_script)
    }

    pub fn open_folder(&self, path: &Path) -> Result<(), String> {
        Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("无法打开目录 {}: {e}", path.display()))
    }
}

fn find_reims_ctl() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let direct = dir.join("bin").join("reims-ctl.exe");
        if direct.is_file() {
            return Some(direct);
        }
        if let Some(found) = find_reims_ctl_in(dir) {
            return Some(found);
        }
    }
    find_reims_ctl_in(&default_install_root_path())
}

pub fn find_reims_ctl_in(root: &Path) -> Option<PathBuf> {
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("bin").join("reims-ctl.exe"))
            .filter(|p| p.is_file())
            .collect();
        found.sort();
        if let Some(last) = found.pop() {
            return Some(last);
        }
    }
    None
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    // reims-ctl show aligns values after >=2 spaces
    let idx = line.find("  ")?;
    let k = line[..idx].trim();
    let v = line[idx..].trim();
    if k.is_empty() || v.is_empty() {
        None
    } else {
        Some((k, v))
    }
}

fn parse_pid(state_val: &str) -> Option<u32> {
    let idx = state_val.find("pid ")?;
    let rest = &state_val[idx + 4..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn probe_local_port(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

fn query_pid_mem_mb(pid: u32) -> Option<u64> {
    let mut c = Command::new("tasklist");
    c.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    let out = c.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?;
    // Last quoted column is memory usage like "5,432,100 K"
    let last_col = line.rsplit(',').next()?.trim().trim_matches('"');
    let kb: u64 = last_col
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()?;
    Some(kb / 1024)
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct VmSummary {
    pub name: String,
    pub state: String,
    pub cpus: u32,
    pub memory: String,
    pub graphics: String,
    pub dir: PathBuf,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct VmDetail {
    pub name: String,
    pub running: bool,
    pub headless: bool,
    pub pid: Option<u32>,
    pub process_mem_mb: Option<u64>,
    pub state_line: String,
    pub kind: String,
    pub dir: PathBuf,
    pub cpus: u32,
    pub memory: String,
    pub disk: String,
    pub disk_bytes: Option<u64>,
    pub graphics: String,
    pub display: String,
    pub gpu: String,
    pub installer: String,
    pub cpu_model: String,
    pub audio_text: String,
    pub network_text: String,
    pub logs_text: String,
    pub ssh_reachable: bool,
    pub forward_probes: Vec<(u16, u16, bool)>,
    pub toml: Option<VmToml>,
    pub raw_show: String,
}

impl VmDetail {
    /// Returns `(host_port, is_lan_all_interfaces)` for SSH (guest port 22), supporting both
    /// dedicated `network.ssh_port` and explicit `forwards` targeting guest port 22.
    pub fn effective_ssh(&self) -> Option<(u16, bool)> {
        let cfg = self.toml.as_ref()?;
        if let Some(p) = cfg.network.ssh_port
            && p > 0
        {
            return Some((p, false));
        }
        cfg.network
            .forwards
            .iter()
            .find(|f| f.guest_port == 22 && f.host_port > 0)
            .map(|f| (f.host_port, f.bind == "all" || f.bind == "0.0.0.0"))
    }

    pub fn effective_localsend(&self) -> Option<(u16, bool)> {
        let cfg = self.toml.as_ref()?;
        cfg.network
            .forwards
            .iter()
            .find(|f| f.guest_port == 53317 && f.host_port > 0)
            .map(|f| (f.host_port, f.bind == "all" || f.bind == "0.0.0.0"))
    }

    pub fn host_drop_url(&self) -> Option<&str> {
        self.toml
            .as_ref()?
            .extra_env
            .get("REIMS_VGPU_WINDOW_HOST_DROP_URL")
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct VmToml {
    #[serde(default)]
    pub cpus: u32,
    #[serde(default)]
    pub memory_mib: u64,
    #[serde(default)]
    pub disk: String,
    #[serde(default)]
    pub display: DisplayToml,
    #[serde(default)]
    pub gpu: GpuToml,
    #[serde(default)]
    pub audio: AudioToml,
    #[serde(default)]
    pub network: NetworkToml,
    #[serde(default)]
    pub logs: LogsToml,
    #[serde(default)]
    pub extra_env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct DisplayToml {
    #[serde(default)]
    pub resolution: String,
    #[serde(default)]
    pub borderless: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GpuToml {
    #[serde(default)]
    pub choice: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AudioToml {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NetworkToml {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub forwards: Vec<ForwardToml>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ForwardToml {
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub bind: String,
    #[serde(default)]
    pub host_port: u16,
    #[serde(default)]
    pub guest_port: u16,
}

impl ForwardToml {
    pub fn to_cli_spec(&self) -> String {
        let proto = if self.protocol.is_empty() {
            "tcp"
        } else {
            &self.protocol
        };
        let ip = match self.bind.as_str() {
            "all" | "0.0.0.0" => "0.0.0.0",
            "" | "loopback" | "127.0.0.1" => "127.0.0.1",
            other => other,
        };
        format!("{proto}:{ip}:{}-:{}", self.host_port, self.guest_port)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct LogsToml {
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct GpuOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct SnapshotEntry {
    pub name: String,
    pub info: String,
}

#[derive(Clone, Debug)]
pub struct SettingsForm {
    pub cpus: u32,
    pub memory_gb: u32,
    pub resolution: String,
    pub borderless: bool,
    pub audio: bool,
    pub logs: bool,
    pub network: bool,
    pub gpu: String,
    pub ssh_port: String,
    pub forwards_text: String,
    pub dirty: bool,
}

impl Default for SettingsForm {
    fn default() -> Self {
        Self {
            cpus: 16,
            memory_gb: 12,
            resolution: "1920x1080".into(),
            borderless: false,
            audio: true,
            logs: true,
            network: true,
            gpu: "auto".into(),
            ssh_port: "2222".into(),
            forwards_text: "tcp:127.0.0.1:5900-:5900\ntcp:127.0.0.1:1445-:445".into(),
            dirty: false,
        }
    }
}

impl SettingsForm {
    pub fn from_detail(detail: &VmDetail) -> Self {
        if let Some(t) = &detail.toml {
            let forwards_text = t
                .network
                .forwards
                .iter()
                .map(ForwardToml::to_cli_spec)
                .collect::<Vec<_>>()
                .join("\n");
            let gpu = t
                .gpu
                .choice
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "auto".into());
            Self {
                cpus: t.cpus.clamp(1, 32),
                memory_gb: ((t.memory_mib / 1024) as u32).clamp(2, 28),
                resolution: if t.display.resolution.is_empty() {
                    "1920x1080".into()
                } else {
                    t.display.resolution.clone()
                },
                borderless: t.display.borderless,
                audio: t.audio.enabled,
                logs: t.logs.enabled,
                network: t.network.enabled,
                gpu,
                ssh_port: t.network.ssh_port.unwrap_or(0).to_string(),
                forwards_text,
                dirty: false,
            }
        } else {
            Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateSourceMode {
    Installer,
    ExistingDisk,
}

#[derive(Clone, Debug)]
pub struct CreateVmForm {
    pub name: String,
    pub source_mode: CreateSourceMode,
    pub image_path: String,
    pub disk_size_gb: u32,
    pub disk_in_place: bool,
    pub opencore_path: String,
    pub prev_lang: String,
    pub custom_dir: String,
    pub cpus: u32,
    pub memory_gb: u32,
    pub resolution: String,
    pub gpu: String,
    pub audio: bool,
    pub logs: bool,
    pub network: bool,
    pub setup_recommended_forwards: bool,
    pub add_vnc_smb_localsend: bool,
    pub allow_lan: bool,
    pub ssh_port: String,
    pub vnc_port: String,
    pub smb_port: String,
    pub localsend_port: String,
    pub enable_host_drop: bool,
    pub start_after_create: bool,
}

impl Default for CreateVmForm {
    fn default() -> Self {
        Self {
            name: String::new(),
            source_mode: CreateSourceMode::Installer,
            image_path: String::new(),
            disk_size_gb: 128,
            disk_in_place: false,
            opencore_path: String::new(),
            prev_lang: "zh-Hans:252".into(),
            custom_dir: String::new(),
            cpus: 12,
            memory_gb: 12,
            resolution: "1920x1080".into(),
            gpu: "auto".into(),
            audio: true,
            logs: true,
            network: true,
            setup_recommended_forwards: true,
            add_vnc_smb_localsend: true,
            allow_lan: false,
            ssh_port: "2222".into(),
            vnc_port: "5901".into(),
            smb_port: "1446".into(),
            localsend_port: "53319".into(),
            enable_host_drop: true,
            start_after_create: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuiPrefs {
    pub ssh_user: String,
    #[serde(default = "default_ssh_host")]
    pub ssh_host: String,
    pub selected_vm: String,
    pub appearance: String,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    #[serde(default = "default_true")]
    pub webdav_enabled: bool,
    #[serde(default)]
    pub webdav_allow_lan: bool,
    #[serde(default = "default_webdav_port")]
    pub webdav_port: u16,
    #[serde(default = "default_shared_folders")]
    pub shared_folders: Vec<SharedFolder>,
    #[serde(default = "default_true")]
    pub host_drop_enabled: bool,
    #[serde(default = "default_drop_remote_dir")]
    pub host_drop_remote_dir: String,
    #[serde(default = "default_install_root")]
    pub reims_install_root: String,
    #[serde(default)]
    pub active_reims_dir: String,
    #[serde(default)]
    pub github_mirror: String,
}

fn default_true() -> bool {
    true
}

fn default_ssh_host() -> String {
    "127.0.0.2".into()
}

fn default_webdav_port() -> u16 {
    18080
}

fn default_drop_remote_dir() -> String {
    "~/Desktop/".into()
}

fn default_install_root_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        // When running from cargo target/release or target/debug, fall back to exe grandparent or user dir
        let is_target_bin = dir
            .file_name()
            .is_some_and(|n| n == "release" || n == "debug" || n == "deps");
        if !is_target_bin {
            return dir.to_path_buf();
        }
        // Walk up to find a sibling reims-vgpu-* directory if running cargo test/run
        for anc in dir.ancestors().skip(1).take(4) {
            if find_reims_ctl_in(anc).is_some() {
                return anc.to_path_buf();
            }
        }
    }
    std::env::var_os("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("reims-vgpu"))
        .unwrap_or_else(|| PathBuf::from("reims-vgpu"))
}

fn default_install_root() -> String {
    default_install_root_path().to_string_lossy().to_string()
}

fn default_shared_folders() -> Vec<SharedFolder> {
    Vec::new()
}

fn default_ssh_user() -> String {
    std::env::var("USERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "macos".into())
}

impl Default for GuiPrefs {
    fn default() -> Self {
        Self {
            ssh_user: default_ssh_user(),
            ssh_host: default_ssh_host(),
            selected_vm: "macos-26".into(),
            appearance: "system".into(),
            close_to_tray: true,
            webdav_enabled: true,
            webdav_allow_lan: false,
            webdav_port: default_webdav_port(),
            shared_folders: default_shared_folders(),
            host_drop_enabled: true,
            host_drop_remote_dir: default_drop_remote_dir(),
            reims_install_root: default_install_root(),
            active_reims_dir: String::new(),
            github_mirror: String::new(),
        }
    }
}

impl GuiPrefs {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        if let Ok(s) = toml::to_string_pretty(self) {
            let _ = std::fs::write(path, s);
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GB", bytes as f64 / GIB)
    } else {
        format!("{:.1} MB", bytes as f64 / MIB)
    }
}
