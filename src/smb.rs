use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct WindowsSmbShare {
    pub name: String,
    pub path: String,
}

/// Lists non-system Windows SMB shares (excludes C$, D$, E$, ADMIN$, IPC$).
pub fn list_smb_shares() -> Vec<WindowsSmbShare> {
    let mut c = Command::new("powershell.exe");
    c.args([
        "-NoProfile",
        "-Command",
        "Get-SmbShare | Where-Object { $_.Special -eq $false -and $_.Path -ne '' } | ForEach-Object { \"$($_.Name)|$($_.Path)\" }",
    ]);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    let Ok(out) = c.output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut list = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some((name, path)) = t.split_once('|')
            && !name.is_empty()
            && !path.is_empty()
        {
            list.push(WindowsSmbShare {
                name: name.to_string(),
                path: path.to_string(),
            });
        }
    }
    list
}

/// Creates a Windows SMB share using PowerShell UAC elevation (`RunAs`), granting access to the
/// current Windows user (`$env:USERNAME`).
pub fn create_smb_share_elevated(name: &str, path: &str, read_only: bool) -> Result<String, String> {
    let clean_name = name.trim();
    let clean_path = path.trim();
    if clean_name.is_empty() || clean_path.is_empty() {
        return Err("共享名和目录路径不能为空".into());
    }
    if clean_name.contains('\'') || clean_name.contains('"') || clean_name.contains('\\') || clean_name.contains('/') {
        return Err("共享名不能包含引号或斜杠".into());
    }
    if !std::path::Path::new(clean_path).is_dir() {
        return Err(format!("目录不存在：{clean_path}"));
    }

    let perm_flag = if read_only { "ReadAccess" } else { "FullAccess" };
    let safe_path = clean_path.replace('\'', "''");
    let safe_name = clean_name.replace('\'', "''");
    let inner = format!(
        "New-SmbShare -Name '{safe_name}' -Path '{safe_path}' -{perm_flag} $env:USERNAME -ErrorAction Stop"
    );
    run_elevated_ps(&inner)?;
    Ok(format!("已创建 Windows SMB 共享「{clean_name}」→ {clean_path}"))
}

/// Removes a Windows SMB share using PowerShell UAC elevation (`RunAs`).
pub fn remove_smb_share_elevated(name: &str) -> Result<String, String> {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return Err("共享名不能为空".into());
    }
    let safe_name = clean_name.replace('\'', "''");
    let inner = format!("Remove-SmbShare -Name '{safe_name}' -Force -ErrorAction Stop");
    run_elevated_ps(&inner)?;
    Ok(format!("已移除 Windows SMB 共享「{clean_name}」"))
}

/// Opens Windows Firewall TCP inbound rules for QEMU LAN SSH/LocalSend and WebDAV via UAC elevation.
pub fn allow_lan_firewall_elevated(qemu_exe: &std::path::Path, webdav_port: u16) -> Result<String, String> {
    let qemu_str = qemu_exe.to_string_lossy().replace('\'', "''");
    let inner = format!(
        "New-NetFirewallRule -DisplayName 'Reims vGPU QEMU (SSH/LocalSend LAN)' -Direction Inbound -Action Allow -Program '{qemu_str}' -Protocol TCP -ErrorAction SilentlyContinue; \
         New-NetFirewallRule -DisplayName 'Reims vGPU SSH Port 22' -Direction Inbound -Action Allow -Protocol TCP -LocalPort 22 -ErrorAction SilentlyContinue; \
         New-NetFirewallRule -DisplayName 'Reims vGPU LocalSend 53318' -Direction Inbound -Action Allow -Protocol TCP -LocalPort 53318 -ErrorAction SilentlyContinue; \
         New-NetFirewallRule -DisplayName 'Reims GUI WebDAV {webdav_port}' -Direction Inbound -Action Allow -Protocol TCP -LocalPort {webdav_port} -ErrorAction SilentlyContinue"
    );
    run_elevated_ps(&inner)?;
    Ok(format!(
        "已放行 Windows 防火墙入站规则（QEMU、SSH 22、LocalSend 53318、WebDAV {webdav_port}）"
    ))
}

fn run_elevated_ps(script: &str) -> Result<(), String> {
    let encoded = base64_utf16le(script);
    let wrapper = format!(
        "$p = Start-Process powershell.exe -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile','-EncodedCommand','{encoded}'; exit $p.ExitCode"
    );
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-Command", &wrapper]);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    let out = c
        .output()
        .map_err(|e| format!("触发管理员提权失败: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.is_empty() {
            Err("操作未完成（可能取消了管理员 UAC 授权或目标已存在）".into())
        } else {
            Err(err)
        }
    }
}

pub fn base64_utf16le(s: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Detects the Windows host's primary non-loopback LAN IPv4 address (e.g. 192.168.x.x).
pub fn detect_lan_ipv4() -> Option<String> {
    let mut c = Command::new("powershell.exe");
    c.args([
        "-NoProfile",
        "-Command",
        "Get-NetIPAddress -AddressFamily IPv4 | Where-Object { $_.InterfaceAlias -notmatch 'Loopback|vEthernet|Mihomo' -and $_.IPAddress -notmatch '^169\\.254|^198\\.18|^127\\.' } | Select-Object -First 1 -ExpandProperty IPAddress",
    ]);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    let out = c.output().ok()?;
    let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if ip.is_empty() { None } else { Some(ip) }
}
