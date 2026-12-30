//! Pure-Rust 2024 WebDAV (RFC 4918) server exposing Ubuntu's `/` root filesystem to Windows.
//!
//! Access directly from Windows Explorer or CLI (zero third-party drivers needed):
//!   - Explorer address bar: `\\127.0.0.1@18790\DavWWWRoot`
//!   - Map network drive:    `net use W: http://127.0.0.1:18790/`
//!   - HTTP/curl access:     `http://127.0.0.1:18790/etc/hostname`

use crate::agent_hub::AgentHub;
use crate::vm_model::AppStore;
use crate::vm_runner::VmManager;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

pub const LINUX_DAV_ADDR: &str = "127.0.0.1:18790";
const DEFAULT_VM: &str = "ubuntu-24-template";
const DEFAULT_DISTRO_NAME: &str = "Ubuntu-24.04";

static BOOT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub fn ensure_default_vm_connected(
    hub: &AgentHub,
    store: &Arc<Mutex<AppStore>>,
    manager: &VmManager,
) -> bool {
    let vm_id = store
        .lock()
        .ok()
        .and_then(|s| s.default_vm.clone())
        .unwrap_or_else(|| DEFAULT_VM.to_string());
    ensure_vm_connected(&vm_id, hub, store, manager)
}

fn ensure_vm_connected(
    vm_id: &str,
    hub: &AgentHub,
    store: &Arc<Mutex<AppStore>>,
    manager: &VmManager,
) -> bool {
    if hub.is_connected(vm_id) {
        return true;
    }
    let _guard = BOOT_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if hub.is_connected(vm_id) {
        return true;
    }
    if !manager.state(vm_id).is_running() {
        let info = store.lock().ok().and_then(|s| {
            let cfg = s.vms.iter().find(|v| v.id == vm_id)?.clone();
            Some((s.crosvm_path.clone(), cfg))
        });
        if let Some((crosvm_exe, cfg)) = info {
            let _ = manager.start_vm(&crosvm_exe, &cfg);
        }
    }
    for _ in 0..170 {
        if hub.is_connected(vm_id) {
            return true;
        }
        thread::sleep(Duration::from_millis(150));
    }
    hub.is_connected(vm_id)
}

fn distro_folder_name(vm_id: &str) -> String {
    if vm_id == DEFAULT_VM {
        DEFAULT_DISTRO_NAME.to_string()
    } else {
        vm_id.to_string()
    }
}

fn distro_to_vm_id(folder: &str) -> String {
    if folder.eq_ignore_ascii_case(DEFAULT_DISTRO_NAME) || folder.eq_ignore_ascii_case("Ubuntu") {
        DEFAULT_VM.to_string()
    } else {
        folder.to_string()
    }
}

fn list_distro_folders(hub: &AgentHub) -> Vec<String> {
    let mut folders: Vec<String> = hub
        .connected_vms()
        .into_iter()
        .map(|id| distro_folder_name(&id))
        .collect();
    if !folders.iter().any(|f| f == DEFAULT_DISTRO_NAME) {
        folders.insert(0, DEFAULT_DISTRO_NAME.to_string());
    }
    folders
}

/// Splits a WebDAV request path like `/Ubuntu-24.04/etc/hostname` into
/// `Some(("Ubuntu-24.04", "ubuntu-24-template", "/etc/hostname"))`,
/// or `None` for the virtual distro root `/`.
fn split_distro_path(dav_path: &str) -> Option<(String, String, String)> {
    let trimmed = dav_path.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let (distro, rest) = match trimmed.split_once('/') {
        Some((d, r)) => (d, r),
        None => (trimmed, ""),
    };
    let vm_id = distro_to_vm_id(distro);
    let linux_path = if rest.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", rest.trim_matches('/'))
    };
    Some((distro.to_string(), vm_id, linux_path))
}

pub fn spawn_linux_dav_server(
    hub: AgentHub,
    store: Arc<Mutex<AppStore>>,
    manager: VmManager,
) {
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(LINUX_DAV_ADDR) else {
            return;
        };
        for stream in listener.incoming().flatten() {
            let h = hub.clone();
            let s = Arc::clone(&store);
            let m = manager.clone();
            thread::spawn(move || handle_dav(stream, &h, &s, &m));
        }
    });
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn url_encode_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn fs_stat(hub: &AgentHub, vm_id: &str, path: &str) -> Option<(bool, u64, u64)> {
    let mut req = vec![1u8];
    push_str(&mut req, path);
    let resp = hub.fs_call(vm_id, &req)?;
    if resp.first().copied() != Some(1) || resp.len() < 18 {
        return None;
    }
    let is_dir = resp[1] != 0;
    let size = u64::from_le_bytes(resp[2..10].try_into().ok()?);
    let mtime = u64::from_le_bytes(resp[10..18].try_into().ok()?);
    Some((is_dir, size, mtime))
}

fn fs_list(hub: &AgentHub, vm_id: &str, path: &str) -> Option<Vec<(String, bool, u64, u64)>> {
    let mut req = vec![2u8];
    push_str(&mut req, path);
    let resp = hub.fs_call(vm_id, &req)?;
    if resp.first().copied() != Some(1) || resp.len() < 5 {
        return None;
    }
    let count = u32::from_le_bytes(resp[1..5].try_into().ok()?) as usize;
    let mut pos = 5;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let nlen = u32::from_le_bytes(resp.get(pos..pos + 4)?.try_into().ok()?) as usize;
        pos += 4;
        let name = String::from_utf8_lossy(resp.get(pos..pos + nlen)?).to_string();
        pos += nlen;
        let is_dir = *resp.get(pos)? != 0;
        pos += 1;
        let size = u64::from_le_bytes(resp.get(pos..pos + 8)?.try_into().ok()?);
        pos += 8;
        let mtime = u64::from_le_bytes(resp.get(pos..pos + 8)?.try_into().ok()?);
        pos += 8;
        items.push((name, is_dir, size, mtime));
    }
    Some(items)
}

fn fs_read(hub: &AgentHub, vm_id: &str, path: &str) -> Option<Vec<u8>> {
    let mut req = vec![3u8];
    push_str(&mut req, path);
    let resp = hub.fs_call(vm_id, &req)?;
    if resp.first().copied() != Some(1) || resp.len() < 5 {
        return None;
    }
    let len = u32::from_le_bytes(resp[1..5].try_into().ok()?) as usize;
    resp.get(5..5 + len).map(|s| s.to_vec())
}

fn fs_write(hub: &AgentHub, vm_id: &str, path: &str, data: &[u8]) -> bool {
    let mut req = Vec::with_capacity(10 + path.len() + data.len());
    req.push(4);
    push_str(&mut req, path);
    req.extend_from_slice(&(data.len() as u32).to_le_bytes());
    req.extend_from_slice(data);
    hub.fs_call(vm_id, &req).and_then(|r| r.first().copied()) == Some(1)
}

fn fs_simple(hub: &AgentHub, vm_id: &str, op: u8, path: &str) -> bool {
    let mut req = vec![op];
    push_str(&mut req, path);
    hub.fs_call(vm_id, &req).and_then(|r| r.first().copied()) == Some(1)
}

fn fs_rename(hub: &AgentHub, vm_id: &str, old_p: &str, new_p: &str) -> bool {
    let mut req = vec![7u8];
    push_str(&mut req, old_p);
    push_str(&mut req, new_p);
    hub.fs_call(vm_id, &req).and_then(|r| r.first().copied()) == Some(1)
}

fn write_http(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: &str,
    content_type: &str,
    body: &[u8],
) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nDAV: 1, 2\r\nMS-Author-Via: DAV\r\nAllow: OPTIONS, PROPFIND, GET, HEAD, PUT, DELETE, MKCOL, MOVE\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn format_http_date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let dow = ((days + 4).rem_euclid(7)) as usize;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as usize;
    let year = if month <= 2 { y + 1 } else { y };
    const DOWS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        DOWS[dow],
        day,
        MONS[month.saturating_sub(1).min(11)],
        year,
        hour,
        min,
        sec
    )
}

const DISTRO_DESKTOP_INI: &[u8] =
    b"[.ShellClassInfo]\r\nIconResource=C:\\WINDOWS\\system32\\imageres.dll,-143\r\n";

fn dav_response_xml(
    href: &str,
    is_dir: bool,
    size: u64,
    mtime: u64,
    win32_attrs: Option<u32>,
) -> String {
    let res_type = if is_dir {
        "<D:resourcetype><D:collection/></D:resourcetype>"
    } else {
        "<D:resourcetype/>"
    };
    let len_tag = if is_dir {
        String::new()
    } else {
        format!("<D:getcontentlength>{size}</D:getcontentlength>")
    };
    let mod_tag = if mtime > 0 {
        format!(
            "<D:getlastmodified>{}</D:getlastmodified>",
            format_http_date(mtime)
        )
    } else {
        String::new()
    };
    let attr_tag = match win32_attrs {
        Some(a) => format!("<Z:Win32FileAttributes>{a:08x}</Z:Win32FileAttributes>"),
        None => String::new(),
    };
    format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop>{res_type}{len_tag}{mod_tag}{attr_tag}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        xml_escape(&url_encode_path(href))
    )
}

fn handle_dav(
    mut stream: TcpStream,
    hub: &AgentHub,
    store: &Arc<Mutex<AppStore>>,
    manager: &VmManager,
) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 65536 {
            return;
        }
    }

    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_target = parts.next().unwrap_or("/");
    let clean_target = raw_target.split('?').next().unwrap_or("/");
    let decoded = url_decode(clean_target);
    let dav_path = if decoded.is_empty() || decoded == "/" {
        "/".to_string()
    } else {
        format!("/{}", decoded.trim_matches('/'))
    };

    let mut content_len = 0usize;
    let mut depth = "1".to_string();
    let mut destination: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("depth") {
                depth = v.trim().to_string();
            } else if k.eq_ignore_ascii_case("destination") {
                destination = Some(v.trim().to_string());
            }
        }
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let Ok(n) = stream.read(&mut chunk) else {
            break;
        };
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);

    if method == "OPTIONS" {
        write_http(&mut stream, "200 OK", "", "text/plain", &[]);
        return;
    }

    // Virtual root `/` lists each Linux distro as a separate top-level folder (like \\wsl.localhost\)
    let Some((distro_name, vm_id, linux_path)) = split_distro_path(&dav_path) else {
        match method {
            "PROPFIND" => {
                let mut xml = String::from(
                    r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">"#,
                );
                xml.push_str(&dav_response_xml("/", true, 0, 0, Some(0x10)));
                if depth != "0" {
                    for folder in list_distro_folders(hub) {
                        let href = format!("/{folder}/");
                        // 0x11 = DIRECTORY | READONLY (signals Explorer to read virtual desktop.ini for share icon)
                        xml.push_str(&dav_response_xml(&href, true, 0, 0, Some(0x11)));
                    }
                }
                xml.push_str("</D:multistatus>");
                write_http(
                    &mut stream,
                    "207 Multi-Status",
                    "",
                    "application/xml; charset=utf-8",
                    xml.as_bytes(),
                );
            }
            "HEAD" => write_http(&mut stream, "200 OK", "", "text/html; charset=utf-8", &[]),
            "GET" => {
                let mut html = String::from("<html><body><h3>WinTiny Linux Distributions</h3><ul>");
                for folder in list_distro_folders(hub) {
                    html.push_str(&format!(
                        "<li><a href=\"/{}/\">{}/</a></li>",
                        url_encode_path(&folder),
                        xml_escape(&folder)
                    ));
                }
                html.push_str("</ul></body></html>");
                write_http(
                    &mut stream,
                    "200 OK",
                    "",
                    "text/html; charset=utf-8",
                    html.as_bytes(),
                );
            }
            _ => write_http(&mut stream, "403 Forbidden", "", "text/plain", &[]),
        }
        return;
    };

    // Virtual hidden desktop.ini at distro root so Explorer shows the native network-share folder icon
    if linux_path.eq_ignore_ascii_case("/desktop.ini") {
        let href = format!("/{distro_name}/desktop.ini");
        match method {
            "PROPFIND" => {
                let xml = format!(
                    r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">{}</D:multistatus>"#,
                    dav_response_xml(
                        &href,
                        false,
                        DISTRO_DESKTOP_INI.len() as u64,
                        0,
                        Some(0x06),
                    )
                );
                write_http(
                    &mut stream,
                    "207 Multi-Status",
                    "",
                    "application/xml; charset=utf-8",
                    xml.as_bytes(),
                );
            }
            "HEAD" => write_http(
                &mut stream,
                "200 OK",
                &format!("X-File-Size: {}\r\n", DISTRO_DESKTOP_INI.len()),
                "text/plain",
                &[],
            ),
            "GET" => write_http(&mut stream, "200 OK", "", "text/plain", DISTRO_DESKTOP_INI),
            _ => write_http(&mut stream, "403 Forbidden", "", "text/plain", &[]),
        }
        return;
    }

    if !hub.is_connected(&vm_id) {
        // Explorer hovering/rendering the parent list only sends Depth: 0 on `/Ubuntu-24.04/`
        if method == "PROPFIND" && linux_path == "/" && depth == "0" {
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">{}</D:multistatus>"#,
                dav_response_xml(&format!("/{distro_name}/"), true, 0, 0, Some(0x11))
            );
            write_http(
                &mut stream,
                "207 Multi-Status",
                "",
                "application/xml; charset=utf-8",
                xml.as_bytes(),
            );
            return;
        }
        // User actually opened the distro folder (Depth: 1 or subpath): auto-wake the VM seamlessly!
        if !ensure_vm_connected(&vm_id, hub, store, manager) {
            write_http(
                &mut stream,
                "503 Service Unavailable",
                "",
                "text/plain; charset=utf-8",
                b"Linux VM failed to start",
            );
            return;
        }
    }

    let dav_prefix = format!("/{distro_name}");
    match method {
        "PROPFIND" => {
            let Some((is_dir, size, mtime)) = fs_stat(hub, &vm_id, &linux_path) else {
                write_http(&mut stream, "404 Not Found", "", "text/plain", &[]);
                return;
            };
            let mut xml = String::from(
                r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">"#,
            );
            let self_href = if linux_path == "/" {
                format!("{dav_prefix}/")
            } else if is_dir {
                format!("{dav_prefix}{linux_path}/")
            } else {
                format!("{dav_prefix}{linux_path}")
            };
            let self_attrs = if linux_path == "/" {
                Some(0x11)
            } else if is_dir {
                Some(0x10)
            } else {
                None
            };
            xml.push_str(&dav_response_xml(&self_href, is_dir, size, mtime, self_attrs));
            if is_dir
                && depth != "0"
                && let Some(entries) = fs_list(hub, &vm_id, &linux_path)
            {
                let base = if linux_path == "/" {
                    dav_prefix.clone()
                } else {
                    format!("{dav_prefix}{}", linux_path.trim_end_matches('/'))
                };
                for (name, c_dir, c_size, c_mtime) in entries {
                    let href = if c_dir {
                        format!("{base}/{name}/")
                    } else {
                        format!("{base}/{name}")
                    };
                    xml.push_str(&dav_response_xml(&href, c_dir, c_size, c_mtime, None));
                }
            }
            xml.push_str("</D:multistatus>");
            write_http(
                &mut stream,
                "207 Multi-Status",
                "",
                "application/xml; charset=utf-8",
                xml.as_bytes(),
            );
        }
        "HEAD" => {
            if let Some((is_dir, size, _)) = fs_stat(hub, &vm_id, &linux_path) {
                let extra = if is_dir {
                    String::new()
                } else {
                    format!("X-File-Size: {size}\r\n")
                };
                write_http(&mut stream, "200 OK", &extra, "application/octet-stream", &[]);
            } else {
                write_http(&mut stream, "404 Not Found", "", "text/plain", &[]);
            }
        }
        "GET" => {
            if let Some((true, _, _)) = fs_stat(hub, &vm_id, &linux_path) {
                let mut html = format!(
                    "<html><body><h3>Index of {}/{}</h3><ul>",
                    xml_escape(&distro_name),
                    xml_escape(linux_path.trim_start_matches('/'))
                );
                if let Some(entries) = fs_list(hub, &vm_id, &linux_path) {
                    let base = if linux_path == "/" {
                        dav_prefix.clone()
                    } else {
                        format!("{dav_prefix}{}", linux_path.trim_end_matches('/'))
                    };
                    for (name, is_dir, size, _) in entries {
                        let slash = if is_dir { "/" } else { "" };
                        html.push_str(&format!(
                            "<li><a href=\"{base}/{}{slash}\">{}{slash}</a> ({size} B)</li>",
                            url_encode_path(&name),
                            xml_escape(&name)
                        ));
                    }
                }
                html.push_str("</ul></body></html>");
                write_http(
                    &mut stream,
                    "200 OK",
                    "",
                    "text/html; charset=utf-8",
                    html.as_bytes(),
                );
            } else if let Some(bytes) = fs_read(hub, &vm_id, &linux_path) {
                write_http(
                    &mut stream,
                    "200 OK",
                    "",
                    "application/octet-stream",
                    &bytes,
                );
            } else {
                write_http(&mut stream, "404 Not Found", "", "text/plain", &[]);
            }
        }
        "PUT" => {
            if fs_write(hub, &vm_id, &linux_path, &body) {
                write_http(&mut stream, "201 Created", "", "text/plain", &[]);
            } else {
                write_http(&mut stream, "500 Internal Server Error", "", "text/plain", &[]);
            }
        }
        "MKCOL" => {
            if fs_simple(hub, &vm_id, 5, &linux_path) {
                write_http(&mut stream, "201 Created", "", "text/plain", &[]);
            } else {
                write_http(&mut stream, "409 Conflict", "", "text/plain", &[]);
            }
        }
        "DELETE" => {
            if fs_simple(hub, &vm_id, 6, &linux_path) {
                write_http(&mut stream, "204 No Content", "", "text/plain", &[]);
            } else {
                write_http(&mut stream, "404 Not Found", "", "text/plain", &[]);
            }
        }
        "MOVE" => {
            if let Some(dest) = destination {
                let path_part = dest
                    .strip_prefix("http://")
                    .or_else(|| dest.strip_prefix("https://"))
                    .and_then(|s| s.find('/').map(|idx| &s[idx..]))
                    .unwrap_or(&dest);
                let decoded_dest = url_decode(path_part);
                if let Some((_, dest_vm, new_p)) = split_distro_path(&decoded_dest)
                    && dest_vm == vm_id
                {
                    if fs_rename(hub, &vm_id, &linux_path, &new_p) {
                        write_http(&mut stream, "201 Created", "", "text/plain", &[]);
                    } else {
                        write_http(&mut stream, "500 Internal Server Error", "", "text/plain", &[]);
                    }
                } else {
                    write_http(&mut stream, "403 Forbidden", "", "text/plain", &[]);
                }
            } else {
                write_http(&mut stream, "400 Bad Request", "", "text/plain", &[]);
            }
        }
        _ => write_http(&mut stream, "405 Method Not Allowed", "", "text/plain", &[]),
    }
}
