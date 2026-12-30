//! WinTinyLinux Rust 2024 Guest Agent (`wtl-agent`, `wtl-interop`, `wslpath`, `wslinfo`).
//!
//! Pure-Rust reimplementation of Microsoft WSL's Linux-side components:
//! - Concurrent streaming command execution + native Linux PTY (`openpty` / `TIOCSWINSZ` / signals)
//! - Automatic localhost port tracker + reverse TCP tunnel (`localhost.cpp` / `GnsPortTracker`)
//! - DNS tunneling proxy on `127.0.0.53:53` forwarding queries to Windows host resolver
//! - `binfmt_misc` Windows `.exe` interop with `WSLENV` environment forwarding
//! - Multi-drive auto-mount (`/mnt/c`, `/mnt/d`, ...) + Windows host timezone sync
//! - Native Rust `wslpath` and `wslinfo` multi-call utilities

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::ffi::{CStr, c_char, c_int, c_ulong, c_ushort};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::symlink;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn hub_addr() -> String {
    env::var("WTL_HUB_ADDR").unwrap_or_else(|_| "10.0.2.2:18788".to_string())
}

fn vm_id() -> String {
    env::var("WTL_VM_ID").unwrap_or_else(|_| "ubuntu-24-template".to_string())
}

// Wire protocol message types
const MSG_HELLO: u8 = 1;
const MSG_HOST_INFO: u8 = 2;
const MSG_EXEC_REQ: u8 = 10;
const MSG_EXEC_RES: u8 = 11;
const MSG_STREAM_START: u8 = 12;
const MSG_STREAM_STDOUT: u8 = 13;
const MSG_STREAM_STDERR: u8 = 14;
const MSG_STREAM_STDIN: u8 = 15;
const MSG_STREAM_RESIZE: u8 = 16;
const MSG_STREAM_SIGNAL: u8 = 17;
const MSG_STREAM_EXIT: u8 = 18;
const MSG_PORTS_UPDATE: u8 = 20;
const MSG_TUNNEL_REQ: u8 = 21;
const MSG_TUNNEL_JOIN: u8 = 22;
const MSG_UDP_PORTS_UPDATE: u8 = 23;
const MSG_UDP_DATAGRAM: u8 = 24;
const MSG_UDP_REPLY: u8 = 25;
const MSG_INTEROP_REQ: u8 = 30;
const MSG_INTEROP_EXIT: u8 = 31;
const MSG_INTEROP_STDIN: u8 = 32;
const MSG_INTEROP_STDOUT: u8 = 33;
const MSG_INTEROP_STDERR: u8 = 34;
const MSG_DNS_QUERY: u8 = 35;
const MSG_DNS_RESP: u8 = 36;
const MSG_PING: u8 = 40;
const MSG_PONG: u8 = 41;
const MSG_FS_REQ: u8 = 50;
const MSG_FS_RES: u8 = 51;

// Linux x86_64 ioctl / open / signal constants
const O_RDWR: c_int = 2;
const O_NOCTTY: c_int = 0o400;
const TIOCSCTTY: c_ulong = 0x540E;
const TIOCSWINSZ: c_ulong = 0x5414;

#[repr(C)]
struct WinSize {
    ws_row: c_ushort,
    ws_col: c_ushort,
    ws_xpixel: c_ushort,
    ws_ypixel: c_ushort,
}

unsafe extern "C" {
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname(fd: c_int) -> *const c_char;
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn setsid() -> c_int;
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
}

fn write_frame(stream: &mut TcpStream, msg_type: u8, payload: &[u8]) -> io::Result<()> {
    let total_len = (1 + payload.len()) as u32;
    let mut hdr = [0u8; 5];
    hdr[0..4].copy_from_slice(&total_len.to_le_bytes());
    hdr[4] = msg_type;
    stream.write_all(&hdr)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    stream.flush()
}

fn read_frame(stream: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let total_len = u32::from_le_bytes(len_buf) as usize;
    if total_len == 0 || total_len > 64 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid frame length",
        ));
    }
    let mut buf = vec![0u8; total_len];
    stream.read_exact(&mut buf)?;
    let msg_type = buf[0];
    Ok((msg_type, buf[1..].to_vec()))
}

struct BufReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BufReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn u8(&mut self) -> Option<u8> {
        let v = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }
    fn u16(&mut self) -> Option<u16> {
        let b: [u8; 2] = self.data.get(self.pos..self.pos + 2)?.try_into().ok()?;
        self.pos += 2;
        Some(u16::from_le_bytes(b))
    }
    fn u32(&mut self) -> Option<u32> {
        let b: [u8; 4] = self.data.get(self.pos..self.pos + 4)?.try_into().ok()?;
        self.pos += 4;
        Some(u32::from_le_bytes(b))
    }
    fn i32(&mut self) -> Option<i32> {
        let b: [u8; 4] = self.data.get(self.pos..self.pos + 4)?.try_into().ok()?;
        self.pos += 4;
        Some(i32::from_le_bytes(b))
    }
    fn u64(&mut self) -> Option<u64> {
        let b: [u8; 8] = self.data.get(self.pos..self.pos + 8)?.try_into().ok()?;
        self.pos += 8;
        Some(u64::from_le_bytes(b))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        let s = self.data.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(s)
    }
    fn string(&mut self) -> Option<String> {
        Some(String::from_utf8_lossy(self.bytes()?).to_string())
    }
}

fn push_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

struct WslConf {
    interop_enabled: bool,
    automount_enabled: bool,
}

fn load_wsl_conf() -> WslConf {
    let mut cfg = WslConf {
        interop_enabled: true,
        automount_enabled: true,
    };
    let Ok(text) = fs::read_to_string("/etc/wsl.conf") else {
        return cfg;
    };
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_ascii_lowercase();
            let bval = matches!(val.as_str(), "true" | "1" | "yes");
            if section == "interop" && key == "enabled" {
                cfg.interop_enabled = bval;
            } else if section == "automount" && key == "enabled" {
                cfg.automount_enabled = bval;
            }
        }
    }
    cfg
}

fn register_binfmt_interop() {
    let binfmt_dir = Path::new("/proc/sys/fs/binfmt_misc");
    if !binfmt_dir.join("register").exists() {
        let _ = Command::new("modprobe").arg("binfmt_misc").status();
        let _ = Command::new("mount")
            .args([
                "-t",
                "binfmt_misc",
                "binfmt_misc",
                "/proc/sys/fs/binfmt_misc",
            ])
            .status();
    }
    let entry = binfmt_dir.join("WSLInterop");
    if !entry.exists() {
        let _ = fs::write(
            binfmt_dir.join("register"),
            ":WSLInterop:M::MZ::/usr/local/bin/wtl-interop:",
        );
    }
}

fn mount_drive(drive_upper: char) {
    let d_lower = drive_upper.to_ascii_lowercase();
    let target = format!("/mnt/{d_lower}");
    let _ = fs::create_dir_all(&target);
    let check = format!(" {target} 9p ");
    let mounted = fs::read_to_string("/proc/mounts")
        .map(|s| s.contains(&check))
        .unwrap_or(false);
    if !mounted {
        let opts = format!(
            "trans=tcp,port=5640,version=9p2000.L,aname={drive_upper},msize=65536"
        );
        let _ = Command::new("mount")
            .args(["-t", "9p", "-o", &opts, "10.0.2.2", &target])
            .status();
    }
}

fn sync_timezone(iana_tz: &str) {
    if iana_tz.is_empty() || iana_tz.contains("..") {
        return;
    }
    let zone_file = format!("/usr/share/zoneinfo/{iana_tz}");
    if Path::new(&zone_file).is_file() {
        let _ = fs::remove_file("/etc/localtime");
        let _ = symlink(&zone_file, "/etc/localtime");
        let _ = fs::write("/etc/timezone", format!("{iana_tz}\n"));
    }
}

/// Start lightweight local UDP DNS forwarder on `127.0.0.53:53` tunneling queries to Windows host.
fn spawn_dns_tunnel() {
    thread::spawn(|| {
        let Ok(sock) = UdpSocket::bind("127.0.0.53:53") else {
            return;
        };
        let _ = fs::write(
            "/etc/resolv.conf",
            "nameserver 127.0.0.53\nnameserver 223.5.5.5\nnameserver 8.8.8.8\n",
        );
        let mut buf = [0u8; 2048];
        while let Ok((n, peer)) = sock.recv_from(&mut buf) {
            let query = buf[..n].to_vec();
            let Ok(reply_sock) = sock.try_clone() else {
                continue;
            };
            thread::spawn(move || {
                let Ok(mut stream) = TcpStream::connect(hub_addr()) else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
                let _ = stream.set_nodelay(true);
                let mut payload = Vec::with_capacity(4 + query.len());
                push_bytes(&mut payload, &query);
                if write_frame(&mut stream, MSG_DNS_QUERY, &payload).is_ok()
                    && let Ok((MSG_DNS_RESP, resp_data)) = read_frame(&mut stream)
                {
                    let mut r = BufReader::new(&resp_data);
                    if let Some(dns_reply) = r.bytes()
                        && !dns_reply.is_empty()
                    {
                        let _ = reply_sock.send_to(dns_reply, peer);
                    }
                }
            });
        }
    });
}

fn scan_listening_ports() -> Vec<u16> {
    let mut ports = BTreeSet::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 4 || cols[3] != "0A" {
                    continue;
                }
                if let Some((_, port_hex)) = cols[1].split_once(':')
                    && let Ok(port) = u16::from_str_radix(port_hex, 16)
                    && port > 0
                    && !matches!(port, 53 | 5640 | 18787 | 18788 | 18789)
                {
                    ports.insert(port);
                }
            }
        }
    }
    ports.into_iter().collect()
}

fn scan_udp_ports() -> Vec<u16> {
    let mut ports = BTreeSet::new();
    for path in ["/proc/net/udp", "/proc/net/udp6"] {
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 4 || cols[3] != "07" {
                    continue;
                }
                if let Some((_, port_hex)) = cols[1].split_once(':')
                    && let Ok(port) = u16::from_str_radix(port_hex, 16)
                    && port > 0
                    && !matches!(port, 53 | 68 | 5353 | 5640 | 18787 | 18788 | 18789 | 18790)
                {
                    ports.insert(port);
                }
            }
        }
    }
    ports.into_iter().collect()
}

fn handle_udp_datagram(peer_id: u64, port: u16, data: Vec<u8>, writer: Arc<Mutex<TcpStream>>) {
    let Ok(sock) = UdpSocket::bind("127.0.0.1:0") else {
        return;
    };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    if sock.send_to(&data, ("127.0.0.1", port)).is_err() {
        return;
    }
    let mut buf = [0u8; 65507];
    if let Ok((n, _)) = sock.recv_from(&mut buf) {
        let mut payload = Vec::with_capacity(12 + n);
        payload.extend_from_slice(&peer_id.to_le_bytes());
        push_bytes(&mut payload, &buf[..n]);
        if let Ok(mut w) = writer.lock() {
            let _ = write_frame(&mut w, MSG_UDP_REPLY, &payload);
        }
    }
}

fn mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn handle_fs_req(req_id: u64, data: &[u8], writer: Arc<Mutex<TcpStream>>) {
    let mut r = BufReader::new(data);
    let op = r.u8().unwrap_or(0);
    let mut out = Vec::new();
    out.extend_from_slice(&req_id.to_le_bytes());

    match op {
        1 => {
            // STAT(path)
            if let Some(path) = r.string()
                && let Ok(meta) = fs::metadata(&path)
            {
                out.push(1);
                out.push(u8::from(meta.is_dir()));
                out.extend_from_slice(&meta.len().to_le_bytes());
                out.extend_from_slice(&mtime_secs(&meta).to_le_bytes());
            } else {
                out.push(0);
            }
        }
        2 => {
            // LIST(path)
            if let Some(path) = r.string()
                && let Ok(rd) = fs::read_dir(&path)
            {
                let mut items = Vec::new();
                for dent in rd.flatten() {
                    let name = dent.file_name().to_string_lossy().to_string();
                    let (is_dir, size, mt) = dent
                        .metadata()
                        .map(|m| (m.is_dir(), m.len(), mtime_secs(&m)))
                        .unwrap_or((false, 0, 0));
                    items.push((name, is_dir, size, mt));
                }
                out.push(1);
                out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for (name, is_dir, size, mt) in items {
                    push_bytes(&mut out, name.as_bytes());
                    out.push(u8::from(is_dir));
                    out.extend_from_slice(&size.to_le_bytes());
                    out.extend_from_slice(&mt.to_le_bytes());
                }
            } else {
                out.push(0);
            }
        }
        3 => {
            // READ(path)
            if let Some(path) = r.string()
                && let Ok(bytes) = fs::read(&path)
            {
                out.push(1);
                push_bytes(&mut out, &bytes);
            } else {
                out.push(0);
            }
        }
        4 => {
            // WRITE(path, bytes)
            if let (Some(path), Some(bytes)) = (r.string(), r.bytes())
                && fs::write(&path, bytes).is_ok()
            {
                out.push(1);
            } else {
                out.push(0);
            }
        }
        5 => {
            // MKDIR(path)
            if let Some(path) = r.string()
                && fs::create_dir_all(&path).is_ok()
            {
                out.push(1);
            } else {
                out.push(0);
            }
        }
        6 => {
            // REMOVE(path)
            if let Some(path) = r.string() {
                let p = Path::new(&path);
                let ok = if p.is_dir() {
                    fs::remove_dir_all(p).is_ok()
                } else {
                    fs::remove_file(p).is_ok()
                };
                out.push(u8::from(ok));
            } else {
                out.push(0);
            }
        }
        7 => {
            // RENAME(old, new)
            if let (Some(old_p), Some(new_p)) = (r.string(), r.string())
                && fs::rename(&old_p, &new_p).is_ok()
            {
                out.push(1);
            } else {
                out.push(0);
            }
        }
        _ => out.push(0),
    }

    if let Ok(mut w) = writer.lock() {
        let _ = write_frame(&mut w, MSG_FS_RES, &out);
    }
}

struct ActiveStream {
    pid: c_int,
    pty_master: Option<c_int>,
    stdin_writer: Option<Arc<Mutex<File>>>,
}

type StreamMap = Arc<Mutex<HashMap<u64, ActiveStream>>>;

fn send_stream_chunk(writer: &Arc<Mutex<TcpStream>>, msg_type: u8, req_id: u64, data: &[u8]) {
    let mut payload = Vec::with_capacity(12 + data.len());
    payload.extend_from_slice(&req_id.to_le_bytes());
    push_bytes(&mut payload, data);
    if let Ok(mut w) = writer.lock() {
        let _ = write_frame(&mut w, msg_type, &payload);
    }
}

fn send_stream_exit(writer: &Arc<Mutex<TcpStream>>, req_id: u64, exit_code: i32) {
    let mut payload = Vec::with_capacity(12);
    payload.extend_from_slice(&req_id.to_le_bytes());
    payload.extend_from_slice(&exit_code.to_le_bytes());
    if let Ok(mut w) = writer.lock() {
        let _ = write_frame(&mut w, MSG_STREAM_EXIT, &payload);
    }
}

fn open_pty_pair(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    // SAFETY: standard POSIX PTY creation sequence on Linux.
    unsafe {
        let master = posix_openpt(O_RDWR | O_NOCTTY);
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        if grantpt(master) != 0 || unlockpt(master) != 0 {
            close(master);
            return Err(io::Error::last_os_error());
        }
        let name_ptr = ptsname(master);
        if name_ptr.is_null() {
            close(master);
            return Err(io::Error::last_os_error());
        }
        let slave = open(name_ptr, O_RDWR | O_NOCTTY);
        if slave < 0 {
            close(master);
            return Err(io::Error::last_os_error());
        }
        let ws = WinSize {
            ws_row: if rows == 0 { 24 } else { rows },
            ws_col: if cols == 0 { 80 } else { cols },
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let _ = ioctl(master, TIOCSWINSZ, &ws);
        let _ = CStr::from_ptr(name_ptr);
        Ok((OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)))
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_stream_exec(
    req_id: u64,
    is_pty: bool,
    cols: u16,
    rows: u16,
    cwd: String,
    cmd: String,
    envs: Vec<(String, String)>,
    writer: Arc<Mutex<TcpStream>>,
    streams: StreamMap,
) {
    let mut command = Command::new("/bin/bash");
    if cmd.is_empty() {
        command.arg("-l");
    } else {
        command.arg("-c").arg(&cmd);
    }
    if !cwd.is_empty() && Path::new(&cwd).is_dir() {
        command.current_dir(&cwd);
    }
    command.env(
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/mnt/c/Windows/System32:/mnt/c/Windows",
    );
    command.env("TERM", "xterm-256color");
    for (k, v) in envs {
        command.env(k, v);
    }

    if is_pty && let Ok((master_fd, slave_fd)) = open_pty_pair(cols, rows) {
        let master_raw = master_fd.as_raw_fd();
        let slave_raw = slave_fd.as_raw_fd();
        // SAFETY: pre_exec runs in child process before execve; only async-signal-safe syscalls are invoked.
        unsafe {
            command.pre_exec(move || {
                if setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                let _ = ioctl(slave_raw, TIOCSCTTY, 0 as c_int);
                dup2(slave_raw, 0);
                dup2(slave_raw, 1);
                dup2(slave_raw, 2);
                if slave_raw > 2 {
                    close(slave_raw);
                }
                if master_raw > 2 {
                    close(master_raw);
                }
                Ok(())
            });
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match command.spawn() {
            Ok(mut child) => {
                drop(slave_fd);
                let pid = child.id() as c_int;
                let master_file = File::from(master_fd);
                let stdin_arc = master_file
                    .try_clone()
                    .ok()
                    .map(|f| Arc::new(Mutex::new(f)));
                if let Ok(mut map) = streams.lock() {
                    map.insert(
                        req_id,
                        ActiveStream {
                            pid,
                            pty_master: Some(master_raw),
                            stdin_writer: stdin_arc,
                        },
                    );
                }

                let w_out = Arc::clone(&writer);
                let mut reader_file = master_file;
                let reader_thread = thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = reader_file.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        send_stream_chunk(&w_out, MSG_STREAM_STDOUT, req_id, &buf[..n]);
                    }
                });

                let exit_code = match child.wait() {
                    Ok(st) => st
                        .code()
                        .unwrap_or_else(|| 128 + st.signal().unwrap_or(1)),
                    Err(_) => 1,
                };
                if let Ok(mut map) = streams.lock() {
                    map.remove(&req_id);
                }
                let _ = reader_thread.join();
                send_stream_exit(&writer, req_id, exit_code);
                return;
            }
            Err(e) => {
                send_stream_chunk(
                    &writer,
                    MSG_STREAM_STDERR,
                    req_id,
                    format!("pty spawn failed: {e}\n").as_bytes(),
                );
                send_stream_exit(&writer, req_id, 127);
                return;
            }
        }
    }

    // Non-PTY streaming mode: separate real-time stdout & stderr pipes + stdin
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    match command.spawn() {
        Ok(mut child) => {
            let pid = child.id() as c_int;
            let stdin_file = child.stdin.take().map(|s| {
                let fd = s.as_raw_fd();
                // SAFETY: transferring ownership of ChildStdin's raw fd into File via OwnedFd.
                let owned = OwnedFd::from(s);
                let _ = fd;
                Arc::new(Mutex::new(File::from(owned)))
            });
            if let Ok(mut map) = streams.lock() {
                map.insert(
                    req_id,
                    ActiveStream {
                        pid,
                        pty_master: None,
                        stdin_writer: stdin_file,
                    },
                );
            }

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let w_out = Arc::clone(&writer);
            let t_out = thread::spawn(move || {
                if let Some(mut out) = stdout {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = out.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        send_stream_chunk(&w_out, MSG_STREAM_STDOUT, req_id, &buf[..n]);
                    }
                }
            });

            let w_err = Arc::clone(&writer);
            let t_err = thread::spawn(move || {
                if let Some(mut err) = stderr {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = err.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        send_stream_chunk(&w_err, MSG_STREAM_STDERR, req_id, &buf[..n]);
                    }
                }
            });

            let exit_code = match child.wait() {
                Ok(st) => st
                    .code()
                    .unwrap_or_else(|| 128 + st.signal().unwrap_or(1)),
                Err(_) => 1,
            };
            if let Ok(mut map) = streams.lock() {
                map.remove(&req_id);
            }
            let _ = t_out.join();
            let _ = t_err.join();
            send_stream_exit(&writer, req_id, exit_code);
        }
        Err(e) => {
            send_stream_chunk(
                &writer,
                MSG_STREAM_STDERR,
                req_id,
                format!("spawn failed: {e}\n").as_bytes(),
            );
            send_stream_exit(&writer, req_id, 127);
        }
    }
}

fn handle_exec_legacy(
    req_id: u64,
    cwd: String,
    cmd: String,
    stdin_bytes: Vec<u8>,
    writer: Arc<Mutex<TcpStream>>,
) {
    let mut command = Command::new("/bin/bash");
    command.arg("-c").arg(&cmd);
    if !cwd.is_empty() && Path::new(&cwd).is_dir() {
        command.current_dir(&cwd);
    }
    command.env(
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/mnt/c/Windows/System32:/mnt/c/Windows",
    );
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if !stdin_bytes.is_empty() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }

    let (exit_code, stdout, stderr) = match command.spawn() {
        Ok(mut child) => {
            if !stdin_bytes.is_empty()
                && let Some(mut sin) = child.stdin.take()
            {
                let _ = sin.write_all(&stdin_bytes);
            }
            match child.wait_with_output() {
                Ok(out) => {
                    let code = out
                        .status
                        .code()
                        .unwrap_or_else(|| 128 + out.status.signal().unwrap_or(1));
                    (code, out.stdout, out.stderr)
                }
                Err(e) => (1, Vec::new(), format!("wait failed: {e}\n").into_bytes()),
            }
        }
        Err(e) => (127, Vec::new(), format!("spawn failed: {e}\n").into_bytes()),
    };

    let mut payload = Vec::with_capacity(20 + stdout.len() + stderr.len());
    payload.extend_from_slice(&req_id.to_le_bytes());
    payload.extend_from_slice(&exit_code.to_le_bytes());
    push_bytes(&mut payload, &stdout);
    push_bytes(&mut payload, &stderr);

    if let Ok(mut w) = writer.lock() {
        let _ = write_frame(&mut w, MSG_EXEC_RES, &payload);
    }
}

fn handle_tunnel(conn_id: u64, port: u16) {
    let Ok(mut host_stream) = TcpStream::connect(hub_addr()) else {
        return;
    };
    let _ = host_stream.set_nodelay(true);
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&conn_id.to_le_bytes());
    if write_frame(&mut host_stream, MSG_TUNNEL_JOIN, &payload).is_err() {
        return;
    }

    let local_stream = TcpStream::connect(("127.0.0.1", port))
        .or_else(|_| TcpStream::connect(("::1", port)));
    let Ok(mut local_stream) = local_stream else {
        let _ = host_stream.shutdown(Shutdown::Both);
        return;
    };
    let _ = local_stream.set_nodelay(true);

    let Ok(mut h_read) = host_stream.try_clone() else {
        return;
    };
    let Ok(mut l_write) = local_stream.try_clone() else {
        return;
    };
    let t1 = thread::spawn(move || {
        let _ = io::copy(&mut h_read, &mut l_write);
        let _ = l_write.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut local_stream, &mut host_stream);
    let _ = host_stream.shutdown(Shutdown::Write);
    let _ = t1.join();
}

/// Convert `/mnt/c/foo/bar` -> `C:\foo\bar` (or `C:/foo/bar` if mixed).
fn linux_to_win_path(p: &str, mixed: bool) -> String {
    if let Some(after_mnt) = p.strip_prefix("/mnt/") {
        match after_mnt.as_bytes() {
            [drive] if drive.is_ascii_alphabetic() => {
                let d = (*drive as char).to_ascii_uppercase();
                return if mixed {
                    format!("{d}:/")
                } else {
                    format!(r"{d}:\")
                };
            }
            [drive, b'/', rest @ ..] if drive.is_ascii_alphabetic() => {
                let d = (*drive as char).to_ascii_uppercase();
                let tail = String::from_utf8_lossy(rest);
                return if mixed {
                    format!("{d}:/{tail}")
                } else {
                    format!(r"{d}:\{}", tail.replace('/', r"\"))
                };
            }
            _ => {}
        }
    }
    if mixed {
        p.to_string()
    } else {
        p.replace('/', r"\")
    }
}

/// Collect Linux env vars requested by `WSLENV` for forwarding to Windows `.exe`.
fn collect_wslenv_for_windows() -> Vec<(String, String)> {
    let Ok(wslenv) = env::var("WSLENV") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for spec in wslenv.split(':') {
        if spec.is_empty() {
            continue;
        }
        let mut parts = spec.split('/');
        let Some(name) = parts.next() else { continue };
        let flags: String = parts.collect();
        // `/u` means Win->Linux only; skip when going Linux->Win
        if flags.contains('u') && !flags.contains('w') {
            continue;
        }
        let Ok(val) = env::var(name) else { continue };
        let translated = if flags.contains('l') {
            val.split(':')
                .map(|item| linux_to_win_path(item, false))
                .collect::<Vec<_>>()
                .join(";")
        } else if flags.contains('p') {
            linux_to_win_path(&val, false)
        } else {
            val
        };
        out.push((name.to_string(), translated));
    }
    out
}

fn run_interop_client(args: &[String]) -> i32 {
    if args.is_empty() {
        return 1;
    }
    let exe = &args[0];
    let exe_args = &args[1..];
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "/root".to_string());
    let envs = collect_wslenv_for_windows();

    let addr = hub_addr();
    let Ok(mut stream) = TcpStream::connect(&addr) else {
        eprintln!("wtl-interop: cannot connect to Windows host ({addr})");
        return 1;
    };
    let _ = stream.set_nodelay(true);

    let mut payload = Vec::new();
    push_bytes(&mut payload, cwd.as_bytes());
    push_bytes(&mut payload, exe.as_bytes());
    payload.extend_from_slice(&(exe_args.len() as u16).to_le_bytes());
    for a in exe_args {
        push_bytes(&mut payload, a.as_bytes());
    }
    payload.extend_from_slice(&(envs.len() as u16).to_le_bytes());
    for (k, v) in &envs {
        push_bytes(&mut payload, k.as_bytes());
        push_bytes(&mut payload, v.as_bytes());
    }

    if write_frame(&mut stream, MSG_INTEROP_REQ, &payload).is_err() {
        eprintln!("wtl-interop: failed to send request");
        return 1;
    }

    // Stream Linux stdin -> Windows `.exe` stdin in background
    let done = Arc::new(AtomicBool::new(false));
    if let Ok(mut write_half) = stream.try_clone() {
        let done_c = Arc::clone(&done);
        thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            while !done_c.load(Ordering::Relaxed) {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        let mut p = Vec::with_capacity(4);
                        push_bytes(&mut p, &[]);
                        let _ = write_frame(&mut write_half, MSG_INTEROP_STDIN, &p);
                        break;
                    }
                    Ok(n) => {
                        let mut p = Vec::with_capacity(4 + n);
                        push_bytes(&mut p, &buf[..n]);
                        if write_frame(&mut write_half, MSG_INTEROP_STDIN, &p).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    let mut exit_code = 1;
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    while let Ok((msg_type, data)) = read_frame(&mut stream) {
        match msg_type {
            MSG_INTEROP_STDOUT => {
                let mut r = BufReader::new(&data);
                if let Some(chunk) = r.bytes() {
                    let _ = stdout.write_all(chunk);
                    let _ = stdout.flush();
                }
            }
            MSG_INTEROP_STDERR => {
                let mut r = BufReader::new(&data);
                if let Some(chunk) = r.bytes() {
                    let _ = stderr.write_all(chunk);
                    let _ = stderr.flush();
                }
            }
            MSG_INTEROP_EXIT => {
                let mut r = BufReader::new(&data);
                exit_code = r.i32().unwrap_or(1);
                break;
            }
            _ => {}
        }
    }
    done.store(true, Ordering::Relaxed);
    exit_code
}

/// Native Rust `wslpath` implementation (`-u`, `-w`, `-m`, `-a`).
fn run_wslpath(args: &[String]) -> i32 {
    let mut mode = 'u';
    let mut abs_flag = false;
    let mut target: Option<&str> = None;

    for a in args {
        if let Some(flags) = a.strip_prefix('-')
            && !flags.is_empty()
            && target.is_none()
        {
            for ch in flags.chars() {
                match ch {
                    'u' | 'w' | 'm' => mode = ch,
                    'a' => abs_flag = true,
                    _ => {}
                }
            }
        } else {
            target = Some(a.as_str());
        }
    }

    let Some(p) = target else {
        eprintln!("wslpath: missing path argument");
        return 1;
    };

    if mode == 'u' {
        let s = p.replace('\\', "/");
        if let [drive, b':', ..] = s.as_bytes()
            && drive.is_ascii_alphabetic()
        {
            let d = (*drive as char).to_ascii_lowercase();
            let rest = s[2..].trim_start_matches('/');
            if rest.is_empty() {
                println!("/mnt/{d}");
            } else {
                println!("/mnt/{d}/{rest}");
            }
        } else if abs_flag && !s.starts_with('/') {
            let cwd = env::current_dir()
                .map(|c| c.to_string_lossy().to_string())
                .unwrap_or_else(|_| "/".to_string());
            println!("{}/{}", cwd.trim_end_matches('/'), s);
        } else {
            println!("{s}");
        }
    } else {
        let resolved = if abs_flag && !p.starts_with('/') {
            let cwd = env::current_dir()
                .map(|c| c.to_string_lossy().to_string())
                .unwrap_or_else(|_| "/".to_string());
            format!("{}/{}", cwd.trim_end_matches('/'), p)
        } else {
            p.to_string()
        };
        println!("{}", linux_to_win_path(&resolved, mode == 'm'));
    }
    0
}

/// Native Rust `wslinfo` implementation.
fn run_wslinfo(args: &[String]) -> i32 {
    let no_newline = args.iter().any(|a| a == "-n");
    let out = if args.iter().any(|a| a == "--wsl-version") {
        "2.0.0-wintinyvm"
    } else if args.iter().any(|a| a == "--networking-mode") {
        "nat"
    } else if args.iter().any(|a| a == "--msal-proxy-path") {
        ""
    } else {
        "2.0.0-wintinyvm"
    };
    if no_newline {
        print!("{out}");
    } else {
        println!("{out}");
    }
    0
}

fn ensure_nat_network() {
    let _ = Command::new("/bin/sh")
        .args([
            "-c",
            "ip link set lo up 2>/dev/null; IF=$(ls /sys/class/net 2>/dev/null | grep -v lo | head -n1); if [ -n \"$IF\" ] && ! ip -4 addr show $IF 2>/dev/null | grep -q 'inet '; then ip link set $IF up 2>/dev/null; ip addr add 10.0.2.15/24 dev $IF 2>/dev/null; ip route add default via 10.0.2.2 2>/dev/null; fi",
        ])
        .status();
}

fn run_daemon() {
    ensure_nat_network();
    let conf = load_wsl_conf();
    if conf.interop_enabled {
        register_binfmt_interop();
    }
    if conf.automount_enabled {
        mount_drive('C');
    }
    spawn_dns_tunnel();

    let addr = hub_addr();
    let id = vm_id();
    let streams: StreamMap = Arc::new(Mutex::new(HashMap::new()));

    loop {
        let Ok(mut stream) = TcpStream::connect(&addr) else {
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        let _ = stream.set_nodelay(true);
        let mut hello = Vec::new();
        push_bytes(&mut hello, id.as_bytes());
        if write_frame(&mut stream, MSG_HELLO, &hello).is_err() {
            thread::sleep(Duration::from_millis(500));
            continue;
        }

        let Ok(write_half) = stream.try_clone() else {
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        let writer = Arc::new(Mutex::new(write_half));
        let alive = Arc::new(AtomicBool::new(true));

        let w_ports = Arc::clone(&writer);
        let alive_ports = Arc::clone(&alive);
        thread::spawn(move || {
            let mut last_tcp: Vec<u16> = Vec::new();
            let mut last_udp: Vec<u16> = Vec::new();
            while alive_ports.load(Ordering::Relaxed) {
                let tcp_ports = scan_listening_ports();
                if tcp_ports != last_tcp {
                    let mut payload = Vec::with_capacity(2 + tcp_ports.len() * 2);
                    payload.extend_from_slice(&(tcp_ports.len() as u16).to_le_bytes());
                    for p in &tcp_ports {
                        payload.extend_from_slice(&p.to_le_bytes());
                    }
                    if let Ok(mut w) = w_ports.lock()
                        && write_frame(&mut w, MSG_PORTS_UPDATE, &payload).is_err()
                    {
                        break;
                    }
                    last_tcp = tcp_ports;
                }
                let udp_ports = scan_udp_ports();
                if udp_ports != last_udp {
                    let mut payload = Vec::with_capacity(2 + udp_ports.len() * 2);
                    payload.extend_from_slice(&(udp_ports.len() as u16).to_le_bytes());
                    for p in &udp_ports {
                        payload.extend_from_slice(&p.to_le_bytes());
                    }
                    if let Ok(mut w) = w_ports.lock()
                        && write_frame(&mut w, MSG_UDP_PORTS_UPDATE, &payload).is_err()
                    {
                        break;
                    }
                    last_udp = udp_ports;
                }
                thread::sleep(Duration::from_millis(500));
            }
        });

        while let Ok((msg_type, data)) = read_frame(&mut stream) {
            match msg_type {
                MSG_HOST_INFO => {
                    let mut r = BufReader::new(&data);
                    if let (Some(drives), Some(iana_tz)) = (r.string(), r.string()) {
                        let automount = conf.automount_enabled;
                        thread::spawn(move || {
                            if automount {
                                for ch in drives.chars() {
                                    if ch.is_ascii_alphabetic() {
                                        mount_drive(ch.to_ascii_uppercase());
                                    }
                                }
                            }
                            sync_timezone(&iana_tz);
                        });
                    }
                }
                MSG_EXEC_REQ => {
                    let mut r = BufReader::new(&data);
                    if let (Some(req_id), Some(cwd), Some(cmd), Some(stdin_b)) =
                        (r.u64(), r.string(), r.string(), r.bytes())
                    {
                        let stdin_vec = stdin_b.to_vec();
                        let w = Arc::clone(&writer);
                        thread::spawn(move || handle_exec_legacy(req_id, cwd, cmd, stdin_vec, w));
                    }
                }
                MSG_STREAM_START => {
                    let mut r = BufReader::new(&data);
                    if let (
                        Some(req_id),
                        Some(is_pty_b),
                        Some(cols),
                        Some(rows),
                        Some(cwd),
                        Some(cmd),
                    ) = (
                        r.u64(),
                        r.u8(),
                        r.u16(),
                        r.u16(),
                        r.string(),
                        r.string(),
                    ) {
                        let env_count = r.u16().unwrap_or(0);
                        let mut envs = Vec::with_capacity(env_count as usize);
                        for _ in 0..env_count {
                            if let (Some(k), Some(v)) = (r.string(), r.string()) {
                                envs.push((k, v));
                            }
                        }
                        let w = Arc::clone(&writer);
                        let s = Arc::clone(&streams);
                        thread::spawn(move || {
                            handle_stream_exec(
                                req_id,
                                is_pty_b != 0,
                                cols,
                                rows,
                                cwd,
                                cmd,
                                envs,
                                w,
                                s,
                            );
                        });
                    }
                }
                MSG_STREAM_STDIN => {
                    let mut r = BufReader::new(&data);
                    if let (Some(req_id), Some(bytes)) = (r.u64(), r.bytes()) {
                        let mut remove_stdin = false;
                        if let Ok(mut map) = streams.lock()
                            && let Some(active) = map.get_mut(&req_id)
                        {
                            if bytes.is_empty() {
                                remove_stdin = true;
                            } else if let Some(ref sin) = active.stdin_writer
                                && let Ok(mut f) = sin.lock()
                            {
                                let _ = f.write_all(bytes);
                                let _ = f.flush();
                            }
                            if remove_stdin {
                                active.stdin_writer = None;
                            }
                        }
                    }
                }
                MSG_STREAM_RESIZE => {
                    let mut r = BufReader::new(&data);
                    if let (Some(req_id), Some(cols), Some(rows)) = (r.u64(), r.u16(), r.u16())
                        && let Ok(map) = streams.lock()
                        && let Some(active) = map.get(&req_id)
                        && let Some(master_fd) = active.pty_master
                    {
                        let ws = WinSize {
                            ws_row: rows,
                            ws_col: cols,
                            ws_xpixel: 0,
                            ws_ypixel: 0,
                        };
                        // SAFETY: master_fd is owned by ActiveStream while in map.
                        unsafe {
                            let _ = ioctl(master_fd, TIOCSWINSZ, &ws);
                        }
                    }
                }
                MSG_STREAM_SIGNAL => {
                    let mut r = BufReader::new(&data);
                    if let (Some(req_id), Some(sig)) = (r.u64(), r.i32())
                        && let Ok(map) = streams.lock()
                        && let Some(active) = map.get(&req_id)
                    {
                        // SAFETY: sending POSIX signal to child process group / pid.
                        unsafe {
                            let _ = kill(-active.pid, sig);
                            let _ = kill(active.pid, sig);
                        }
                    }
                }
                MSG_TUNNEL_REQ => {
                    let mut r = BufReader::new(&data);
                    if let (Some(conn_id), Some(port)) = (r.u64(), r.u16()) {
                        thread::spawn(move || handle_tunnel(conn_id, port));
                    }
                }
                MSG_UDP_DATAGRAM => {
                    let mut r = BufReader::new(&data);
                    if let (Some(peer_id), Some(port), Some(bytes)) =
                        (r.u64(), r.u16(), r.bytes())
                    {
                        let vec = bytes.to_vec();
                        let w = Arc::clone(&writer);
                        thread::spawn(move || handle_udp_datagram(peer_id, port, vec, w));
                    }
                }
                MSG_FS_REQ => {
                    let mut r = BufReader::new(&data);
                    if let Some(req_id) = r.u64() {
                        let body = data[8..].to_vec();
                        let w = Arc::clone(&writer);
                        thread::spawn(move || handle_fs_req(req_id, &body, w));
                    }
                }
                MSG_PING => {
                    if let Ok(mut w) = writer.lock() {
                        let _ = write_frame(&mut w, MSG_PONG, &[]);
                    }
                }
                _ => {}
            }
        }

        alive.store(false, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(500));
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let argv0 = args.first().map(|s| s.as_str()).unwrap_or("");
    let prog = Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(argv0);

    let code = match prog {
        "wtl-interop" => run_interop_client(&args[1..]),
        "wslpath" => run_wslpath(&args[1..]),
        "wslinfo" => run_wslinfo(&args[1..]),
        _ => match args.get(1).map(|s| s.as_str()) {
            Some("--interop") => run_interop_client(&args[2..]),
            Some("--wslpath") => run_wslpath(&args[2..]),
            Some("--wslinfo") => run_wslinfo(&args[2..]),
            _ => {
                run_daemon();
                0
            }
        },
    };
    std::process::exit(code);
}
