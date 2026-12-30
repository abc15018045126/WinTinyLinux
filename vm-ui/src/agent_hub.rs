//! Windows-side Rust 2024 Control Hub (`agent_hub`) for WinTinyLinux.
//!
//! Pure-Rust reimplementation of Microsoft WSL's `wslhost` + `wslrelay` + `DnsTunneling` + `interop`:
//! - `127.0.0.1:18788`: Guest `wtl-agent` control, reverse tunnel, DNS tunnel, and `.exe` interop
//! - `127.0.0.1:18789`: Direct streaming bridge for `wsl.exe` (real-time stdout/stderr, PTY, signals)
//! - Automatically binds both `127.0.0.1:<port>` and `[::1]:<port>` for Linux listening TCP ports
//! - Pushes Windows fixed drives & IANA timezone to Linux guest on connect

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

pub const AGENT_HUB_ADDR: &str = "127.0.0.1:18788";
pub const STREAM_BRIDGE_ADDR: &str = "127.0.0.1:18789";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// Wire protocol constants (shared with wtl-agent & wsl.exe)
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

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Debug)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

struct PendingExec {
    done: Mutex<Option<ExecResult>>,
    cv: Condvar,
}

struct ForwardHandle {
    stop: Arc<AtomicBool>,
}

struct PendingFs {
    done: Mutex<Option<Vec<u8>>>,
    cv: Condvar,
}

struct UdpPeerEntry {
    sock: UdpSocket,
    peer: SocketAddr,
}

struct HubInner {
    agents: Mutex<HashMap<String, Arc<Mutex<TcpStream>>>>,
    pending_execs: Mutex<HashMap<u64, Arc<PendingExec>>>,
    pending_fs: Mutex<HashMap<u64, Arc<PendingFs>>>,
    stream_clients: Mutex<HashMap<u64, Arc<Mutex<TcpStream>>>>,
    pending_tunnels: Mutex<HashMap<u64, TcpStream>>,
    forwards: Mutex<HashMap<u16, ForwardHandle>>,
    udp_forwards: Mutex<HashMap<u16, ForwardHandle>>,
    udp_peers: Mutex<HashMap<u64, UdpPeerEntry>>,
    next_id: AtomicU64,
}

#[derive(Clone)]
pub struct AgentHub {
    inner: Arc<HubInner>,
}

impl Default for AgentHub {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentHub {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(HubInner {
                agents: Mutex::new(HashMap::new()),
                pending_execs: Mutex::new(HashMap::new()),
                pending_fs: Mutex::new(HashMap::new()),
                stream_clients: Mutex::new(HashMap::new()),
                pending_tunnels: Mutex::new(HashMap::new()),
                forwards: Mutex::new(HashMap::new()),
                udp_forwards: Mutex::new(HashMap::new()),
                udp_peers: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    pub fn spawn_listener(&self) {
        // 1. Guest agent hub (127.0.0.1:18788)
        let hub = self.clone();
        thread::spawn(move || {
            let Ok(listener) = TcpListener::bind(AGENT_HUB_ADDR) else {
                return;
            };
            for stream in listener.incoming().flatten() {
                let _ = stream.set_nodelay(true);
                let h = hub.clone();
                thread::spawn(move || h.handle_guest_conn(stream));
            }
        });

        // 2. Direct streaming bridge for wsl.exe (127.0.0.1:18789)
        let hub2 = self.clone();
        thread::spawn(move || {
            let Ok(listener) = TcpListener::bind(STREAM_BRIDGE_ADDR) else {
                return;
            };
            for stream in listener.incoming().flatten() {
                let _ = stream.set_nodelay(true);
                let h = hub2.clone();
                thread::spawn(move || h.handle_stream_client(stream));
            }
        });
    }

    pub fn is_connected(&self, vm_id: &str) -> bool {
        lock_unpoison(&self.inner.agents).contains_key(vm_id)
    }

    pub fn connected_vms(&self) -> Vec<String> {
        let mut vms: Vec<String> = lock_unpoison(&self.inner.agents).keys().cloned().collect();
        vms.sort();
        vms
    }

    pub fn active_forwards(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = lock_unpoison(&self.inner.forwards).keys().copied().collect();
        ports.sort_unstable();
        ports
    }

    pub fn active_udp_forwards(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = lock_unpoison(&self.inner.udp_forwards)
            .keys()
            .copied()
            .collect();
        ports.sort_unstable();
        ports
    }

    pub fn fs_call(&self, vm_id: &str, op_body: &[u8]) -> Option<Vec<u8>> {
        let writer = lock_unpoison(&self.inner.agents).get(vm_id)?.clone();
        let req_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let pending = Arc::new(PendingFs {
            done: Mutex::new(None),
            cv: Condvar::new(),
        });
        lock_unpoison(&self.inner.pending_fs).insert(req_id, Arc::clone(&pending));

        let mut payload = Vec::with_capacity(8 + op_body.len());
        payload.extend_from_slice(&req_id.to_le_bytes());
        payload.extend_from_slice(op_body);
        if write_frame(&mut lock_unpoison(&writer), MSG_FS_REQ, &payload).is_err() {
            lock_unpoison(&self.inner.pending_fs).remove(&req_id);
            return None;
        }

        let mut guard = lock_unpoison(&pending.done);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while guard.is_none() {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                lock_unpoison(&self.inner.pending_fs).remove(&req_id);
                return None;
            }
            guard = pending
                .cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        guard.take()
    }

    pub fn exec(
        &self,
        vm_id: &str,
        cwd: &str,
        cmd: &str,
        stdin_bytes: &[u8],
        timeout_secs: u64,
    ) -> Result<ExecResult, String> {
        let writer = lock_unpoison(&self.inner.agents)
            .get(vm_id)
            .cloned()
            .ok_or_else(|| "wtl-agent 未连接".to_string())?;

        let req_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let pending = Arc::new(PendingExec {
            done: Mutex::new(None),
            cv: Condvar::new(),
        });
        lock_unpoison(&self.inner.pending_execs).insert(req_id, Arc::clone(&pending));

        let mut payload = Vec::with_capacity(24 + cwd.len() + cmd.len() + stdin_bytes.len());
        payload.extend_from_slice(&req_id.to_le_bytes());
        push_bytes(&mut payload, cwd.as_bytes());
        push_bytes(&mut payload, cmd.as_bytes());
        push_bytes(&mut payload, stdin_bytes);

        let send_res = {
            let mut w = lock_unpoison(&writer);
            write_frame(&mut w, MSG_EXEC_REQ, &payload)
        };
        if let Err(e) = send_res {
            lock_unpoison(&self.inner.pending_execs).remove(&req_id);
            lock_unpoison(&self.inner.agents).remove(vm_id);
            return Err(format!("发送命令到 wtl-agent 失败: {e}"));
        }

        let mut guard = lock_unpoison(&pending.done);
        let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs);
        while guard.is_none() {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                lock_unpoison(&self.inner.pending_execs).remove(&req_id);
                return Err(format!("命令执行超时 ({timeout_secs}s)"));
            }
            guard = pending
                .cv
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        Ok(guard.take().unwrap_or(ExecResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
        }))
    }

    /// Handle a direct streaming client (`wsl.exe`) on `127.0.0.1:18789`.
    /// First frame from client: `MSG_STREAM_START` with `[vm_id][is_pty:u8][cols:u16][rows:u16][cwd][cmd][env_count]([k][v])*`
    fn handle_stream_client(&self, mut client: TcpStream) {
        let Ok((MSG_STREAM_START, data)) = read_frame(&mut client) else {
            return;
        };
        let mut r = BufReader::new(&data);
        let Some(vm_id) = r.string() else { return };
        let Some(is_pty) = r.u8() else { return };
        let Some(cols) = r.u16() else { return };
        let Some(rows) = r.u16() else { return };
        let Some(cwd) = r.string() else { return };
        let Some(cmd) = r.string() else { return };
        let rest_env = &data[r.pos..];

        let Some(agent_writer) = lock_unpoison(&self.inner.agents).get(&vm_id).cloned() else {
            let mut err_p = Vec::new();
            err_p.extend_from_slice(&0u64.to_le_bytes());
            err_p.extend_from_slice(&(-1i32).to_le_bytes());
            let _ = write_frame(&mut client, MSG_STREAM_EXIT, &err_p);
            return;
        };

        let req_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let Ok(client_write) = client.try_clone() else {
            return;
        };
        lock_unpoison(&self.inner.stream_clients)
            .insert(req_id, Arc::new(Mutex::new(client_write)));

        let mut payload = Vec::with_capacity(24 + cwd.len() + cmd.len() + rest_env.len());
        payload.extend_from_slice(&req_id.to_le_bytes());
        payload.push(is_pty);
        payload.extend_from_slice(&cols.to_le_bytes());
        payload.extend_from_slice(&rows.to_le_bytes());
        push_bytes(&mut payload, cwd.as_bytes());
        push_bytes(&mut payload, cmd.as_bytes());
        payload.extend_from_slice(rest_env);

        if write_frame(&mut lock_unpoison(&agent_writer), MSG_STREAM_START, &payload).is_err() {
            lock_unpoison(&self.inner.stream_clients).remove(&req_id);
            return;
        }

        // Forward stdin / resize / signal frames from wsl.exe -> wtl-agent
        while let Ok((msg_type, body)) = read_frame(&mut client) {
            let mut fwd = Vec::with_capacity(8 + body.len());
            fwd.extend_from_slice(&req_id.to_le_bytes());
            fwd.extend_from_slice(&body);
            match msg_type {
                MSG_STREAM_STDIN | MSG_STREAM_RESIZE | MSG_STREAM_SIGNAL
                    if write_frame(&mut lock_unpoison(&agent_writer), msg_type, &fwd).is_err() =>
                {
                    break;
                }
                _ => {}
            }
        }

        // Client disconnected: send EOF/SIGHUP if still active
        if lock_unpoison(&self.inner.stream_clients)
            .remove(&req_id)
            .is_some()
        {
            let mut eof = Vec::with_capacity(12);
            eof.extend_from_slice(&req_id.to_le_bytes());
            eof.extend_from_slice(&0u32.to_le_bytes());
            let _ = write_frame(&mut lock_unpoison(&agent_writer), MSG_STREAM_STDIN, &eof);
        }
    }

    fn handle_guest_conn(&self, mut stream: TcpStream) {
        let Ok((msg_type, data)) = read_frame(&mut stream) else {
            return;
        };
        match msg_type {
            MSG_HELLO => {
                let mut r = BufReader::new(&data);
                let vm_id = r.string().unwrap_or_else(|| "ubuntu-24-template".to_string());
                self.run_agent_session(vm_id, stream);
            }
            MSG_TUNNEL_JOIN => {
                let mut r = BufReader::new(&data);
                if let Some(conn_id) = r.u64()
                    && let Some(mut win_stream) =
                        lock_unpoison(&self.inner.pending_tunnels).remove(&conn_id)
                {
                    let Ok(mut a_read) = stream.try_clone() else {
                        return;
                    };
                    let Ok(mut w_write) = win_stream.try_clone() else {
                        return;
                    };
                    let t1 = thread::spawn(move || {
                        let _ = io::copy(&mut a_read, &mut w_write);
                        let _ = w_write.shutdown(Shutdown::Write);
                    });
                    let _ = io::copy(&mut win_stream, &mut stream);
                    let _ = stream.shutdown(Shutdown::Write);
                    let _ = t1.join();
                }
            }
            MSG_INTEROP_REQ => self.handle_interop(stream, &data),
            MSG_DNS_QUERY => self.handle_dns_query(stream, &data),
            _ => {}
        }
    }

    fn run_agent_session(&self, vm_id: String, mut stream: TcpStream) {
        let Ok(write_half) = stream.try_clone() else {
            return;
        };
        let writer = Arc::new(Mutex::new(write_half));
        lock_unpoison(&self.inner.agents).insert(vm_id.clone(), Arc::clone(&writer));

        // Send Windows fixed drives + IANA timezone to guest immediately
        let drives = detect_fixed_drives();
        let iana_tz = detect_host_iana_timezone();
        let mut info = Vec::new();
        push_bytes(&mut info, drives.as_bytes());
        push_bytes(&mut info, iana_tz.as_bytes());
        let _ = write_frame(&mut lock_unpoison(&writer), MSG_HOST_INFO, &info);

        while let Ok((msg_type, data)) = read_frame(&mut stream) {
            match msg_type {
                MSG_EXEC_RES => {
                    let mut r = BufReader::new(&data);
                    if let (Some(req_id), Some(exit_code), Some(out_b), Some(err_b)) =
                        (r.u64(), r.i32(), r.bytes(), r.bytes())
                        && let Some(pending) =
                            lock_unpoison(&self.inner.pending_execs).remove(&req_id)
                    {
                        let res = ExecResult {
                            exit_code,
                            stdout: String::from_utf8_lossy(out_b).to_string(),
                            stderr: String::from_utf8_lossy(err_b).to_string(),
                        };
                        *lock_unpoison(&pending.done) = Some(res);
                        pending.cv.notify_all();
                    }
                }
                MSG_STREAM_STDOUT | MSG_STREAM_STDERR => {
                    let mut r = BufReader::new(&data);
                    if let Some(req_id) = r.u64()
                        && let Some(client) =
                            lock_unpoison(&self.inner.stream_clients).get(&req_id).cloned()
                    {
                        let _ = write_frame(&mut lock_unpoison(&client), msg_type, &data);
                    }
                }
                MSG_STREAM_EXIT => {
                    let mut r = BufReader::new(&data);
                    if let Some(req_id) = r.u64()
                        && let Some(client) =
                            lock_unpoison(&self.inner.stream_clients).remove(&req_id)
                    {
                        let mut c = lock_unpoison(&client);
                        let _ = write_frame(&mut c, MSG_STREAM_EXIT, &data);
                        let _ = c.shutdown(Shutdown::Both);
                    }
                }
                MSG_PORTS_UPDATE => {
                    let mut r = BufReader::new(&data);
                    if let Some(count) = r.u16() {
                        let mut ports = HashSet::new();
                        for _ in 0..count {
                            if let Some(p) = r.u16() {
                                ports.insert(p);
                            }
                        }
                        self.sync_port_forwards(&ports, &writer);
                    }
                }
                MSG_UDP_PORTS_UPDATE => {
                    let mut r = BufReader::new(&data);
                    if let Some(count) = r.u16() {
                        let mut ports = HashSet::new();
                        for _ in 0..count {
                            if let Some(p) = r.u16() {
                                ports.insert(p);
                            }
                        }
                        self.sync_udp_forwards(&ports, &writer);
                    }
                }
                MSG_UDP_REPLY => {
                    let mut r = BufReader::new(&data);
                    if let (Some(peer_id), Some(bytes)) = (r.u64(), r.bytes())
                        && let Some(entry) =
                            lock_unpoison(&self.inner.udp_peers).remove(&peer_id)
                    {
                        let _ = entry.sock.send_to(bytes, entry.peer);
                    }
                }
                MSG_FS_RES => {
                    let mut r = BufReader::new(&data);
                    if let Some(req_id) = r.u64()
                        && let Some(pending) =
                            lock_unpoison(&self.inner.pending_fs).remove(&req_id)
                    {
                        *lock_unpoison(&pending.done) = Some(data[8..].to_vec());
                        pending.cv.notify_all();
                    }
                }
                MSG_PING => {
                    let _ = write_frame(&mut lock_unpoison(&writer), MSG_PONG, &[]);
                }
                _ => {}
            }
        }

        {
            let mut map = lock_unpoison(&self.inner.agents);
            if let Some(cur) = map.get(&vm_id)
                && Arc::ptr_eq(cur, &writer)
            {
                map.remove(&vm_id);
            }
        }
        self.clear_all_forwards();
    }

    fn sync_port_forwards(&self, desired: &HashSet<u16>, writer: &Arc<Mutex<TcpStream>>) {
        let mut map = lock_unpoison(&self.inner.forwards);
        let to_remove: Vec<u16> = map
            .keys()
            .copied()
            .filter(|p| !desired.contains(p))
            .collect();
        for p in to_remove {
            if let Some(h) = map.remove(&p) {
                h.stop.store(true, Ordering::Relaxed);
                let _ = TcpStream::connect(("127.0.0.1", p));
                let _ = TcpStream::connect(("::1", p));
            }
        }
        for &port in desired {
            if map.contains_key(&port) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let mut bound_any = false;
            for bind_addr in [("127.0.0.1", port), ("::1", port)] {
                let Ok(listener) = TcpListener::bind(bind_addr) else {
                    continue;
                };
                bound_any = true;
                let stop_c = Arc::clone(&stop);
                let inner = Arc::clone(&self.inner);
                let w_c = Arc::clone(writer);
                thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        if stop_c.load(Ordering::Relaxed) {
                            break;
                        }
                        let _ = stream.set_nodelay(true);
                        let conn_id = inner.next_id.fetch_add(1, Ordering::Relaxed);
                        lock_unpoison(&inner.pending_tunnels).insert(conn_id, stream);
                        let mut payload = Vec::with_capacity(10);
                        payload.extend_from_slice(&conn_id.to_le_bytes());
                        payload.extend_from_slice(&port.to_le_bytes());
                        if write_frame(&mut lock_unpoison(&w_c), MSG_TUNNEL_REQ, &payload).is_err()
                        {
                            lock_unpoison(&inner.pending_tunnels).remove(&conn_id);
                            break;
                        }
                    }
                });
            }
            if bound_any {
                map.insert(port, ForwardHandle { stop });
            }
        }
    }

    fn sync_udp_forwards(&self, desired: &HashSet<u16>, writer: &Arc<Mutex<TcpStream>>) {
        let mut map = lock_unpoison(&self.inner.udp_forwards);
        let to_remove: Vec<u16> = map
            .keys()
            .copied()
            .filter(|p| !desired.contains(p))
            .collect();
        for p in to_remove {
            if let Some(h) = map.remove(&p) {
                h.stop.store(true, Ordering::Relaxed);
            }
        }
        for &port in desired {
            if map.contains_key(&port) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let mut bound_any = false;
            for bind_addr in [("127.0.0.1", port), ("::1", port)] {
                let Ok(sock) = UdpSocket::bind(bind_addr) else {
                    continue;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_millis(400)));
                bound_any = true;
                let stop_c = Arc::clone(&stop);
                let inner = Arc::clone(&self.inner);
                let w_c = Arc::clone(writer);
                thread::spawn(move || {
                    let mut buf = [0u8; 65507];
                    while !stop_c.load(Ordering::Relaxed) {
                        match sock.recv_from(&mut buf) {
                            Ok((n, peer)) => {
                                let Ok(reply_sock) = sock.try_clone() else {
                                    continue;
                                };
                                let peer_id = inner.next_id.fetch_add(1, Ordering::Relaxed);
                                lock_unpoison(&inner.udp_peers).insert(
                                    peer_id,
                                    UdpPeerEntry {
                                        sock: reply_sock,
                                        peer,
                                    },
                                );
                                let mut payload = Vec::with_capacity(14 + n);
                                payload.extend_from_slice(&peer_id.to_le_bytes());
                                payload.extend_from_slice(&port.to_le_bytes());
                                push_bytes(&mut payload, &buf[..n]);
                                if write_frame(
                                    &mut lock_unpoison(&w_c),
                                    MSG_UDP_DATAGRAM,
                                    &payload,
                                )
                                .is_err()
                                {
                                    lock_unpoison(&inner.udp_peers).remove(&peer_id);
                                    break;
                                }
                            }
                            Err(ref e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::TimedOut => {}
                            Err(_) => break,
                        }
                    }
                });
            }
            if bound_any {
                map.insert(port, ForwardHandle { stop });
            }
        }
    }

    fn clear_all_forwards(&self) {
        let mut map = lock_unpoison(&self.inner.forwards);
        for (port, h) in map.drain() {
            h.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", port));
            let _ = TcpStream::connect(("::1", port));
        }
        let mut umap = lock_unpoison(&self.inner.udp_forwards);
        for (_, h) in umap.drain() {
            h.stop.store(true, Ordering::Relaxed);
        }
        lock_unpoison(&self.inner.udp_peers).clear();
    }

    fn handle_interop(&self, mut stream: TcpStream, data: &[u8]) {
        let mut r = BufReader::new(data);
        let Some(linux_cwd) = r.string() else { return };
        let Some(linux_exe) = r.string() else { return };
        let argc = r.u16().unwrap_or(0);
        let mut args = Vec::with_capacity(argc as usize);
        for _ in 0..argc {
            if let Some(a) = r.string() {
                args.push(a);
            }
        }
        let envc = r.u16().unwrap_or(0);
        let mut envs = Vec::with_capacity(envc as usize);
        for _ in 0..envc {
            if let (Some(k), Some(v)) = (r.string(), r.string()) {
                envs.push((k, v));
            }
        }

        let win_exe = linux_path_to_win(&linux_exe);
        let win_cwd = linux_path_to_win(&linux_cwd);

        let mut cmd = Command::new(&win_exe);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        if Path::new(&win_cwd).is_dir() {
            cmd.current_dir(&win_cwd);
        }

        let Ok(write_half) = stream.try_clone() else {
            return;
        };
        let writer = Arc::new(Mutex::new(write_half));

        let Ok(mut child) = cmd.spawn() else {
            let mut err_p = Vec::new();
            push_bytes(
                &mut err_p,
                format!("wtl-interop: failed to spawn {win_exe}\n").as_bytes(),
            );
            let _ = write_frame(&mut lock_unpoison(&writer), MSG_INTEROP_STDERR, &err_p);
            let _ = write_frame(
                &mut lock_unpoison(&writer),
                MSG_INTEROP_EXIT,
                &127i32.to_le_bytes(),
            );
            return;
        };

        let child_stdin = child.stdin.take();
        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();

        // Stream Windows stdout -> Linux wtl-interop
        let w_out = Arc::clone(&writer);
        let t_out = thread::spawn(move || {
            if let Some(mut out) = child_stdout {
                let mut buf = [0u8; 4096];
                while let Ok(n) = out.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut p = Vec::with_capacity(4 + n);
                    push_bytes(&mut p, &buf[..n]);
                    if write_frame(&mut lock_unpoison(&w_out), MSG_INTEROP_STDOUT, &p).is_err() {
                        break;
                    }
                }
            }
        });

        // Stream Windows stderr -> Linux wtl-interop
        let w_err = Arc::clone(&writer);
        let t_err = thread::spawn(move || {
            if let Some(mut err) = child_stderr {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut p = Vec::with_capacity(4 + n);
                    push_bytes(&mut p, &buf[..n]);
                    if write_frame(&mut lock_unpoison(&w_err), MSG_INTEROP_STDERR, &p).is_err() {
                        break;
                    }
                }
            }
        });

        // Stream Linux stdin -> Windows `.exe` stdin
        thread::spawn(move || {
            let mut sin_opt = child_stdin;
            while let Ok((MSG_INTEROP_STDIN, body)) = read_frame(&mut stream) {
                let mut br = BufReader::new(&body);
                if let Some(bytes) = br.bytes() {
                    if bytes.is_empty() {
                        drop(sin_opt.take());
                        break;
                    }
                    if let Some(ref mut sin) = sin_opt {
                        let _ = sin.write_all(bytes);
                        let _ = sin.flush();
                    }
                }
            }
        });

        let exit_code = child
            .wait()
            .ok()
            .and_then(|s| s.code())
            .unwrap_or(1);
        let _ = t_out.join();
        let _ = t_err.join();
        let _ = write_frame(
            &mut lock_unpoison(&writer),
            MSG_INTEROP_EXIT,
            &exit_code.to_le_bytes(),
        );
    }

    /// Resolve a DNS UDP query packet using the Windows host's native resolver (VPN/hosts aware).
    fn handle_dns_query(&self, mut stream: TcpStream, data: &[u8]) {
        let mut r = BufReader::new(data);
        let Some(query) = r.bytes() else { return };
        let reply = resolve_dns_packet_via_host(query);
        let mut payload = Vec::with_capacity(4 + reply.len());
        push_bytes(&mut payload, &reply);
        let _ = write_frame(&mut stream, MSG_DNS_RESP, &payload);
    }
}

fn resolve_dns_packet_via_host(query: &[u8]) -> Vec<u8> {
    if query.len() < 12 {
        return Vec::new();
    }
    let tx_id = &query[0..2];
    let rd = query[2] & 0x01;
    let mut pos = 12usize;
    let mut labels = Vec::new();
    while pos < query.len() {
        let len = query[pos] as usize;
        pos += 1;
        if len == 0 {
            break;
        }
        if pos + len > query.len() {
            return Vec::new();
        }
        labels.push(String::from_utf8_lossy(&query[pos..pos + len]).to_string());
        pos += len;
    }
    if pos + 4 > query.len() || labels.is_empty() {
        return Vec::new();
    }
    let qtype = u16::from_be_bytes([query[pos], query[pos + 1]]);
    let qclass = u16::from_be_bytes([query[pos + 2], query[pos + 3]]);
    let question_end = pos + 4;
    let hostname = labels.join(".");

    let mut answers: Vec<IpAddr> = Vec::new();
    if qclass == 1
        && (qtype == 1 || qtype == 28)
        && let Ok(addrs) = (hostname.as_str(), 0u16).to_socket_addrs()
    {
        for sa in addrs {
            let ip = sa.ip();
            if (qtype == 1 && ip.is_ipv4()) || (qtype == 28 && ip.is_ipv6()) {
                if !answers.contains(&ip) {
                    answers.push(ip);
                }
                if answers.len() >= 8 {
                    break;
                }
            }
        }
    }

    let rcode = if answers.is_empty() { 3u8 } else { 0u8 };
    let mut resp = Vec::with_capacity(question_end + answers.len() * 28);
    resp.extend_from_slice(tx_id);
    resp.push(0x80 | rd); // QR=1, RD preserved
    resp.push(0x80 | rcode); // RA=1, RCODE
    resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    resp.extend_from_slice(&(answers.len() as u16).to_be_bytes()); // ANCOUNT
    resp.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    resp.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    resp.extend_from_slice(&query[12..question_end]);

    for ip in answers {
        resp.extend_from_slice(&[0xC0, 0x0C]); // Name pointer to offset 12
        match ip {
            IpAddr::V4(v4) => {
                resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
                resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
                resp.extend_from_slice(&60u32.to_be_bytes()); // TTL 60s
                resp.extend_from_slice(&4u16.to_be_bytes());
                resp.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                resp.extend_from_slice(&28u16.to_be_bytes()); // TYPE AAAA
                resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
                resp.extend_from_slice(&60u32.to_be_bytes()); // TTL 60s
                resp.extend_from_slice(&16u16.to_be_bytes());
                resp.extend_from_slice(&v6.octets());
            }
        }
    }
    resp
}

fn detect_fixed_drives() -> String {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let mut letters: Vec<char> = Vec::new();
    for disk in &disks {
        if disk.is_removable() {
            continue;
        }
        let mp = disk.mount_point().to_string_lossy();
        if let Some(ch) = mp.chars().next()
            && ch.is_ascii_alphabetic()
        {
            let up = ch.to_ascii_uppercase();
            if !letters.contains(&up) {
                letters.push(up);
            }
        }
    }
    letters.sort_unstable();
    if letters.is_empty() {
        "C".to_string()
    } else {
        letters.into_iter().collect()
    }
}

fn detect_host_iana_timezone() -> String {
    if let Ok(out) = Command::new("tzutil")
        .arg("/g")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return match name.as_str() {
            "China Standard Time" => "Asia/Shanghai".to_string(),
            "Tokyo Standard Time" => "Asia/Tokyo".to_string(),
            "Korea Standard Time" => "Asia/Seoul".to_string(),
            "Singapore Standard Time" => "Asia/Singapore".to_string(),
            "Taipei Standard Time" => "Asia/Taipei".to_string(),
            "Eastern Standard Time" => "America/New_York".to_string(),
            "Central Standard Time" => "America/Chicago".to_string(),
            "Mountain Standard Time" => "America/Denver".to_string(),
            "Pacific Standard Time" => "America/Los_Angeles".to_string(),
            "GMT Standard Time" => "Europe/London".to_string(),
            "W. Europe Standard Time" | "Central European Standard Time" => {
                "Europe/Berlin".to_string()
            }
            _ => "UTC".to_string(),
        };
    }
    "UTC".to_string()
}

fn linux_path_to_win(p: &str) -> String {
    if let Some(after_mnt) = p.strip_prefix("/mnt/") {
        match after_mnt.as_bytes() {
            [drive] if drive.is_ascii_alphabetic() => {
                return format!(r"{}:\", (*drive as char).to_ascii_uppercase());
            }
            [drive, b'/', rest @ ..] if drive.is_ascii_alphabetic() => {
                let d = (*drive as char).to_ascii_uppercase();
                let tail = String::from_utf8_lossy(rest).replace('/', r"\");
                return format!(r"{d}:\{tail}");
            }
            _ => {}
        }
    }
    p.to_string()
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
