use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedFolder {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Clone, Debug)]
pub struct WebDavHandle {
    pub port: u16,
    pub allow_lan: bool,
    shares: Arc<RwLock<Vec<SharedFolder>>>,
    running: Arc<AtomicBool>,
}

impl WebDavHandle {
    pub fn start(port: u16, allow_lan: bool, initial: Vec<SharedFolder>) -> Result<Self, String> {
        let ip = if allow_lan { [0, 0, 0, 0] } else { [127, 0, 0, 1] };
        let bind_addr = SocketAddr::from((ip, port));
        let listener = TcpListener::bind(bind_addr)
            .map_err(|e| format!("无法在端口 {port} 启动内置 WebDAV 服务: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置 WebDAV 监听器失败: {e}"))?;

        let shares = Arc::new(RwLock::new(initial));
        let running = Arc::new(AtomicBool::new(true));

        let shares_bg = shares.clone();
        let running_bg = running.clone();
        thread::spawn(move || {
            while running_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let s = shares_bg.clone();
                        thread::spawn(move || {
                            let _ = handle_connection(stream, &s);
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
            port,
            allow_lan,
            shares,
            running,
        })
    }

    pub fn update_shares(&self, next: Vec<SharedFolder>) {
        if let Ok(mut g) = self.shares.write() {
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

impl Drop for WebDavHandle {
    fn drop(&mut self) {
        // Keep running if another clone holds it? Only stop via explicit stop().
    }
}

struct HttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn handle_connection(mut stream: TcpStream, shares_lock: &RwLock<Vec<SharedFolder>>) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.trim_end().split_whitespace().collect();
    if parts.len() < 2 {
        write_simple(&mut stream, "400 Bad Request", "Bad Request")?;
        return Ok(());
    }
    let method = parts[0].to_uppercase();
    let target = parts[1].to_string();

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let req = HttpRequest {
        method,
        target,
        headers,
    };

    // Consume request body if Content-Length is present (except PUT which streams directly)
    let content_len: u64 = req
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let shares = shares_lock
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();

    let raw_path = req.target.split('?').next().unwrap_or("/");
    let decoded_path = percent_decode(raw_path);

    match req.method.as_str() {
        "OPTIONS" => {
            let resp = "HTTP/1.1 200 OK\r\n\
                DAV: 1, 2\r\n\
                Allow: OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK\r\n\
                MS-Author-Via: DAV\r\n\
                Content-Length: 0\r\n\
                Connection: close\r\n\r\n";
            stream.write_all(resp.as_bytes())?;
        }
        "PROPFIND" => {
            discard_body(&mut reader, content_len)?;
            let depth = req.header("Depth").unwrap_or("1").trim();
            handle_propfind(&mut stream, &decoded_path, depth, &shares)?;
        }
        "PROPPATCH" => {
            discard_body(&mut reader, content_len)?;
            let href = encode_href(&decoded_path, false);
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
                <D:multistatus xmlns:D=\"DAV:\"><D:response>\
                <D:href>{href}</D:href>\
                <D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
                </D:response></D:multistatus>"
            );
            write_xml(&mut stream, "207 Multi-Status", &body)?;
        }
        "LOCK" => {
            discard_body(&mut reader, content_len)?;
            let token = format!("opaquelocktoken:reims-{}", unix_secs());
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
                <D:prop xmlns:D=\"DAV:\"><D:lockdiscovery><D:activelock>\
                <D:locktype><D:write/></D:locktype>\
                <D:lockscope><D:exclusive/></D:lockscope>\
                <D:depth>0</D:depth>\
                <D:timeout>Second-3600</D:timeout>\
                <D:locktoken><D:href>{token}</D:href></D:locktoken>\
                </D:activelock></D:lockdiscovery></D:prop>"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\n\
                Lock-Token: <{token}>\r\n\
                Content-Type: application/xml; charset=utf-8\r\n\
                Content-Length: {}\r\n\
                Connection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes())?;
            stream.write_all(body.as_bytes())?;
        }
        "UNLOCK" => {
            discard_body(&mut reader, content_len)?;
            write_empty(&mut stream, "204 No Content")?;
        }
        "GET" | "HEAD" => {
            discard_body(&mut reader, content_len)?;
            handle_get(&mut stream, &decoded_path, req.method == "HEAD", &shares)?;
        }
        "PUT" => {
            handle_put(&mut stream, &mut reader, content_len, &req, &decoded_path, &shares)?;
        }
        "MKCOL" => {
            discard_body(&mut reader, content_len)?;
            match resolve_path(&decoded_path, &shares) {
                Resolved::Entry { full, read_only, .. } => {
                    if read_only {
                        write_simple(&mut stream, "403 Forbidden", "Read-only share")?;
                    } else if full.exists() {
                        write_simple(&mut stream, "405 Method Not Allowed", "Already exists")?;
                    } else if fs::create_dir(&full).is_ok() {
                        write_empty(&mut stream, "201 Created")?;
                    } else {
                        write_simple(&mut stream, "409 Conflict", "Cannot create directory")?;
                    }
                }
                _ => write_simple(&mut stream, "403 Forbidden", "Cannot create at root")?,
            }
        }
        "DELETE" => {
            discard_body(&mut reader, content_len)?;
            match resolve_path(&decoded_path, &shares) {
                Resolved::Entry { full, read_only, rel_empty } => {
                    if read_only || rel_empty {
                        write_simple(&mut stream, "403 Forbidden", "Forbidden")?;
                    } else if !full.exists() {
                        write_simple(&mut stream, "404 Not Found", "Not Found")?;
                    } else {
                        let res = if full.is_dir() {
                            fs::remove_dir_all(&full)
                        } else {
                            fs::remove_file(&full)
                        };
                        if res.is_ok() {
                            write_empty(&mut stream, "204 No Content")?;
                        } else {
                            write_simple(&mut stream, "500 Internal Server Error", "Delete failed")?;
                        }
                    }
                }
                _ => write_simple(&mut stream, "403 Forbidden", "Forbidden")?,
            }
        }
        "MOVE" | "COPY" => {
            discard_body(&mut reader, content_len)?;
            let Some(dest_hdr) = req.header("Destination") else {
                write_simple(&mut stream, "400 Bad Request", "Missing Destination")?;
                return Ok(());
            };
            let dest_path = extract_destination_path(dest_hdr);
            let is_move = req.method == "MOVE";
            match (
                resolve_path(&decoded_path, &shares),
                resolve_path(&dest_path, &shares),
            ) {
                (
                    Resolved::Entry {
                        full: src,
                        read_only: src_ro,
                        rel_empty: src_root,
                    },
                    Resolved::Entry {
                        full: dst,
                        read_only: dst_ro,
                        rel_empty: dst_root,
                    },
                ) => {
                    if dst_ro || dst_root || (is_move && (src_ro || src_root)) {
                        write_simple(&mut stream, "403 Forbidden", "Forbidden")?;
                    } else if !src.exists() {
                        write_simple(&mut stream, "404 Not Found", "Not Found")?;
                    } else {
                        let existed = dst.exists();
                        if existed {
                            let _ = if dst.is_dir() {
                                fs::remove_dir_all(&dst)
                            } else {
                                fs::remove_file(&dst)
                            };
                        }
                        let ok = if is_move {
                            fs::rename(&src, &dst)
                                .or_else(|_| copy_recursive(&src, &dst).and_then(|_| {
                                    if src.is_dir() {
                                        fs::remove_dir_all(&src)
                                    } else {
                                        fs::remove_file(&src)
                                    }
                                }))
                                .is_ok()
                        } else {
                            copy_recursive(&src, &dst).is_ok()
                        };
                        if ok {
                            write_empty(
                                &mut stream,
                                if existed { "204 No Content" } else { "201 Created" },
                            )?;
                        } else {
                            write_simple(&mut stream, "500 Internal Server Error", "Operation failed")?;
                        }
                    }
                }
                _ => write_simple(&mut stream, "403 Forbidden", "Invalid path")?,
            }
        }
        _ => {
            discard_body(&mut reader, content_len)?;
            write_simple(&mut stream, "405 Method Not Allowed", "Method Not Allowed")?;
        }
    }

    Ok(())
}

enum Resolved {
    Root,
    Entry {
        full: PathBuf,
        read_only: bool,
        rel_empty: bool,
    },
    NotFound,
}

fn resolve_path(decoded_path: &str, shares: &[SharedFolder]) -> Resolved {
    let trimmed = decoded_path.trim_matches('/');
    if trimmed.is_empty() {
        return Resolved::Root;
    }
    let mut segs = trimmed.split('/');
    let Some(share_name) = segs.next() else {
        return Resolved::Root;
    };
    let Some(share) = shares
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(share_name))
    else {
        return Resolved::NotFound;
    };

    let mut full = PathBuf::from(&share.path);
    let mut rel_empty = true;
    for seg in segs {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\\') || seg.contains(':') {
            return Resolved::NotFound;
        }
        // Guard against traversal components
        let p = Path::new(seg);
        if p.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Resolved::NotFound;
        }
        full.push(seg);
        rel_empty = false;
    }

    Resolved::Entry {
        full,
        read_only: share.read_only,
        rel_empty,
    }
}

fn handle_propfind(
    stream: &mut TcpStream,
    decoded_path: &str,
    depth: &str,
    shares: &[SharedFolder],
) -> std::io::Result<()> {
    let mut responses = String::new();

    match resolve_path(decoded_path, shares) {
        Resolved::Root => {
            responses.push_str(&prop_response("/", true, 0, SystemTime::now()));
            if depth != "0" {
                for s in shares {
                    let root = Path::new(&s.path);
                    let mtime = fs::metadata(root)
                        .and_then(|m| m.modified())
                        .unwrap_or_else(|_| SystemTime::now());
                    let href = format!("/{}/", s.name);
                    responses.push_str(&prop_response(&href, true, 0, mtime));
                }
            }
        }
        Resolved::Entry { full, .. } => {
            let Ok(meta) = fs::metadata(&full) else {
                write_simple(stream, "404 Not Found", "Not Found")?;
                return Ok(());
            };
            let is_dir = meta.is_dir();
            let mtime = meta.modified().unwrap_or_else(|_| SystemTime::now());
            let clean_base = decoded_path.trim_end_matches('/');
            let base_href = if is_dir {
                format!("{clean_base}/")
            } else {
                clean_base.to_string()
            };
            responses.push_str(&prop_response(&base_href, is_dir, meta.len(), mtime));

            if is_dir && depth != "0" && let Ok(entries) = fs::read_dir(&full) {
                for entry in entries.flatten() {
                    let fname = entry.file_name().to_string_lossy().to_string();
                    let Ok(em) = entry.metadata() else {
                        continue;
                    };
                    let em_dir = em.is_dir();
                    let em_time = em.modified().unwrap_or_else(|_| SystemTime::now());
                    let child_href = if em_dir {
                        format!("{clean_base}/{fname}/")
                    } else {
                        format!("{clean_base}/{fname}")
                    };
                    responses.push_str(&prop_response(&child_href, em_dir, em.len(), em_time));
                }
            }
        }
        Resolved::NotFound => {
            write_simple(stream, "404 Not Found", "Not Found")?;
            return Ok(());
        }
    }

    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <D:multistatus xmlns:D=\"DAV:\">{responses}</D:multistatus>"
    );
    write_xml(stream, "207 Multi-Status", &xml)
}

fn handle_get(
    stream: &mut TcpStream,
    decoded_path: &str,
    head_only: bool,
    shares: &[SharedFolder],
) -> std::io::Result<()> {
    match resolve_path(decoded_path, shares) {
        Resolved::Root => {
            let mut html = String::from(
                "<!doctype html><html><head><meta charset='utf-8'><title>Reims 共享文件夹</title></head><body><h2>Reims 共享文件夹 (WebDAV)</h2><ul>",
            );
            for s in shares {
                let href = encode_href(&format!("/{}/", s.name), true);
                let ro = if s.read_only { " (只读)" } else { " (读写)" };
                html.push_str(&format!(
                    "<li><a href=\"{href}\">{}</a> — {}{}</li>",
                    xml_escape(&s.name),
                    xml_escape(&s.path),
                    ro
                ));
            }
            html.push_str("</ul></body></html>");
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                html.len()
            );
            stream.write_all(hdr.as_bytes())?;
            if !head_only {
                stream.write_all(html.as_bytes())?;
            }
        }
        Resolved::Entry { full, .. } => {
            let Ok(meta) = fs::metadata(&full) else {
                write_simple(stream, "404 Not Found", "Not Found")?;
                return Ok(());
            };
            if meta.is_dir() {
                let clean = decoded_path.trim_end_matches('/');
                let mut html = format!(
                    "<!doctype html><html><head><meta charset='utf-8'><title>{}</title></head><body><h3>{}</h3><ul><li><a href=\"../\">..</a></li>",
                    xml_escape(clean),
                    xml_escape(clean)
                );
                if let Ok(entries) = fs::read_dir(&full) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        let is_dir = entry.metadata().map(|m| m.is_dir()).unwrap_or(false);
                        let raw = if is_dir {
                            format!("{clean}/{name}/")
                        } else {
                            format!("{clean}/{name}")
                        };
                        html.push_str(&format!(
                            "<li><a href=\"{}\">{}{}</a></li>",
                            encode_href(&raw, is_dir),
                            xml_escape(&name),
                            if is_dir { "/" } else { "" }
                        ));
                    }
                }
                html.push_str("</ul></body></html>");
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    html.len()
                );
                stream.write_all(hdr.as_bytes())?;
                if !head_only {
                    stream.write_all(html.as_bytes())?;
                }
            } else {
                let Ok(mut f) = File::open(&full) else {
                    write_simple(stream, "403 Forbidden", "Cannot open file")?;
                    return Ok(());
                };
                let len = meta.len();
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(hdr.as_bytes())?;
                if !head_only {
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        let n = f.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        stream.write_all(&buf[..n])?;
                    }
                }
            }
        }
        Resolved::NotFound => {
            write_simple(stream, "404 Not Found", "Not Found")?;
        }
    }
    Ok(())
}

fn handle_put(
    stream: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    content_len: u64,
    req: &HttpRequest,
    decoded_path: &str,
    shares: &[SharedFolder],
) -> std::io::Result<()> {
    let chunked = req
        .header("Transfer-Encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    match resolve_path(decoded_path, shares) {
        Resolved::Entry {
            full,
            read_only,
            rel_empty,
        } => {
            if read_only || rel_empty {
                if !chunked {
                    let _ = discard_body(reader, content_len);
                }
                write_simple(stream, "403 Forbidden", "Read-only share")?;
                return Ok(());
            }
            let existed = full.exists();
            if let Some(parent) = full.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let Ok(mut f) = File::create(&full) else {
                write_simple(stream, "500 Internal Server Error", "Cannot create file")?;
                return Ok(());
            };
            if chunked {
                read_chunked_to_writer(reader, &mut f)?;
            } else {
                let mut remaining = content_len;
                let mut buf = vec![0u8; 64 * 1024];
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let n = reader.read(&mut buf[..want])?;
                    if n == 0 {
                        break;
                    }
                    f.write_all(&buf[..n])?;
                    remaining -= n as u64;
                }
            }
            f.flush()?;
            write_empty(
                stream,
                if existed { "204 No Content" } else { "201 Created" },
            )?;
        }
        _ => {
            if !chunked {
                let _ = discard_body(reader, content_len);
            }
            write_simple(stream, "403 Forbidden", "Forbidden")?;
        }
    }
    Ok(())
}

fn read_chunked_to_writer(
    reader: &mut BufReader<TcpStream>,
    writer: &mut File,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line)? == 0 {
            break;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("0");
        let Ok(mut chunk_len) = u64::from_str_radix(hex, 16) else {
            break;
        };
        if chunk_len == 0 {
            // Read trailing CRLF
            let mut tail = String::new();
            let _ = reader.read_line(&mut tail);
            break;
        }
        while chunk_len > 0 {
            let want = chunk_len.min(buf.len() as u64) as usize;
            let n = reader.read(&mut buf[..want])?;
            if n == 0 {
                return Ok(());
            }
            writer.write_all(&buf[..n])?;
            chunk_len -= n as u64;
        }
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Ok(())
}

fn discard_body(reader: &mut BufReader<TcpStream>, mut len: u64) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    while len > 0 {
        let want = len.min(buf.len() as u64) as usize;
        let n = reader.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        len -= n as u64;
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        fs::copy(src, dst)?;
    }
    Ok(())
}

fn prop_response(raw_href: &str, is_dir: bool, size: u64, mtime: SystemTime) -> String {
    let href = encode_href(raw_href, is_dir);
    let last_mod = http_date(mtime);
    let rtype = if is_dir { "<D:collection/>" } else { "" };
    let len_tag = if is_dir {
        String::new()
    } else {
        format!("<D:getcontentlength>{size}</D:getcontentlength>")
    };
    format!(
        "<D:response>\
        <D:href>{href}</D:href>\
        <D:propstat>\
        <D:prop>\
        <D:resourcetype>{rtype}</D:resourcetype>\
        {len_tag}\
        <D:getlastmodified>{last_mod}</D:getlastmodified>\
        </D:prop>\
        <D:status>HTTP/1.1 200 OK</D:status>\
        </D:propstat>\
        </D:response>"
    )
}

fn write_xml(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body.as_bytes())
}

fn write_empty(stream: &mut TcpStream, status: &str) -> std::io::Result<()> {
    let hdr = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(hdr.as_bytes())
}

fn write_simple(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body.as_bytes())
}

fn extract_destination_path(dest: &str) -> String {
    let trimmed = dest.trim();
    if let Some(after_scheme) = trimmed.split_once("://").map(|(_, r)| r) {
        if let Some(slash) = after_scheme.find('/') {
            return percent_decode(&after_scheme[slash..]);
        }
        return "/".into();
    }
    percent_decode(trimmed)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_href(path: &str, trailing_slash: bool) -> String {
    let mut out = String::new();
    for seg in path.split('/') {
        if seg.is_empty() {
            continue;
        }
        out.push('/');
        for &b in seg.as_bytes() {
            let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
            if safe {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    if out.is_empty() {
        return "/".into();
    }
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn http_date(t: SystemTime) -> String {
    // Simple RFC 1123 GMT date from Unix timestamp (no external chrono crate needed)
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let wday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let (year, month, day) = civil_from_days(days);
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(month - 1) as usize];
    format!("{wday}, {day:02} {mon} {year:04} {hour:02}:{min:02}:{sec:02} GMT")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}
