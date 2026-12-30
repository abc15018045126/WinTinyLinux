use std::env;
use std::ffi::c_void;
use std::io::{self, IsTerminal, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HOST: &str = "127.0.0.1:18787";
const STREAM_HOST: &str = "127.0.0.1:18789";
const DEFAULT_VM: &str = "ubuntu-24-template";

// Stream bridge protocol (matches agent_hub.rs & wtl-agent)
const MSG_STREAM_START: u8 = 12;
const MSG_STREAM_STDOUT: u8 = 13;
const MSG_STREAM_STDERR: u8 = 14;
const MSG_STREAM_STDIN: u8 = 15;
const MSG_STREAM_SIGNAL: u8 = 17;
const MSG_STREAM_EXIT: u8 = 18;

static CTRL_C_PRESSED: AtomicBool = AtomicBool::new(false);

fn ensure_server_running() -> Result<(), String> {
    if TcpStream::connect(HOST).is_ok() {
        return Ok(());
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let ui_exe = dir.join("wintinyvm-ui.exe");
        if ui_exe.is_file() {
            let compile_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .map(PathBuf::from)
                .filter(|p| p.join("assets").is_dir());
            let work_dir = dir
                .parent()
                .filter(|p| p.join("assets").is_dir())
                .map(PathBuf::from)
                .or(compile_root)
                .unwrap_or_else(|| dir.to_path_buf());
            let _ = Command::new(&ui_exe)
                .arg("--daemon")
                .current_dir(work_dir)
                .creation_flags(0x0800_0000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            for _ in 0..50 {
                thread::sleep(Duration::from_millis(150));
                if TcpStream::connect(HOST).is_ok() {
                    return Ok(());
                }
            }
        }
    }
    Err(format!(
        "无法连接 WinTinyVM 服务 ({HOST})，请先启动 wintinyvm-ui.exe"
    ))
}

fn http_req(method: &str, path: &str, body: &str) -> Result<String, String> {
    ensure_server_running()?;
    let mut stream = TcpStream::connect(HOST)
        .map_err(|_| format!("无法连接 WinTinyVM 服务 ({HOST})"))?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送请求失败: {e}"))?;
    let mut resp = Vec::new();
    stream
        .read_to_end(&mut resp)
        .map_err(|e| format!("读取响应失败: {e}"))?;
    let text = String::from_utf8_lossy(&resp).to_string();
    let (_, resp_body) = text.split_once("\r\n\r\n").unwrap_or(("", &text));
    Ok(resp_body.to_string())
}

fn resolve_vm_id(name_or_id: &str) -> String {
    let lower = name_or_id.to_lowercase();
    if lower == "ubuntu" || lower == "ubuntu-24.04" || lower == "ubuntu24" {
        return DEFAULT_VM.to_string();
    }
    if let Ok(text) = http_req("GET", "/api/vms", "")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(arr) = v["vms"].as_array()
    {
        for item in arr {
            let id = item["id"].as_str().unwrap_or("");
            let name = item["name"].as_str().unwrap_or("");
            if id.eq_ignore_ascii_case(&lower) || name.to_lowercase().contains(&lower) {
                return id.to_string();
            }
        }
    }
    name_or_id.to_string()
}

fn win_path_to_linux(p: &str) -> Option<String> {
    let s = p.trim();
    if s == "~" {
        return Some("/root".to_string());
    }
    if s.starts_with('/') {
        return Some(s.to_string());
    }
    let clean = s.strip_prefix(r"\\?\").unwrap_or(s);
    let [drive, b':', ..] = clean.as_bytes() else {
        return None;
    };
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    let d = (*drive as char).to_ascii_lowercase();
    let rest = clean[2..].replace('\\', "/");
    let rest = rest.trim_start_matches('/');
    if rest.is_empty() {
        Some(format!("/mnt/{d}"))
    } else {
        Some(format!("/mnt/{d}/{rest}"))
    }
}

fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'+' | b'@' | b','
                )
        })
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn build_shell_command(cmd_parts: &[String], exec_mode: bool) -> String {
    if cmd_parts.is_empty() {
        return String::new();
    }
    if !exec_mode && cmd_parts.len() == 1 {
        cmd_parts[0].clone()
    } else {
        cmd_parts
            .iter()
            .map(|a| sh_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Collect Windows env vars requested by `WSLENV` for forwarding into Linux.
fn collect_wslenv_for_linux() -> Vec<(String, String)> {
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
        // `/w` means Linux->Win only; skip when going Win->Linux
        if flags.contains('w') && !flags.contains('u') {
            continue;
        }
        let Ok(val) = env::var(name) else { continue };
        let translated = if flags.contains('l') {
            val.split(';')
                .map(|item| win_path_to_linux(item).unwrap_or_else(|| item.to_string()))
                .collect::<Vec<_>>()
                .join(":")
        } else if flags.contains('p') {
            win_path_to_linux(&val).unwrap_or(val)
        } else {
            val
        };
        out.push((name.to_string(), translated));
    }
    out
}

fn ensure_agent_ready(vm_id: &str) -> bool {
    let _ = ensure_server_running();
    let check_connected = || -> bool {
        if let Ok(text) = http_req("GET", "/api/agent", "")
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        {
            return vm_id == DEFAULT_VM && v["ubuntu_connected"].as_bool() == Some(true);
        }
        false
    };
    if check_connected() {
        return true;
    }
    if vm_id != DEFAULT_VM {
        return false;
    }
    let _ = http_req("POST", &format!("/api/vms/{vm_id}/start"), "");
    let deadline = Instant::now() + Duration::from_secs(14);
    while Instant::now() < deadline {
        if check_connected() {
            return true;
        }
        thread::sleep(Duration::from_millis(120));
    }
    false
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

fn push_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

#[cfg(windows)]
fn get_console_size() -> (u16, u16) {
    #[repr(C)]
    struct Coord {
        x: i16,
        y: i16,
    }
    #[repr(C)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }
    #[repr(C)]
    struct ConsoleScreenBufferInfo {
        size: Coord,
        cursor_pos: Coord,
        attrs: u16,
        window: SmallRect,
        max_window_size: Coord,
    }
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn GetConsoleScreenBufferInfo(
            h: *mut c_void,
            info: *mut ConsoleScreenBufferInfo,
        ) -> i32;
    }
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut info = std::mem::zeroed::<ConsoleScreenBufferInfo>();
        if GetConsoleScreenBufferInfo(h, &mut info) != 0 {
            let cols = (info.window.right - info.window.left + 1).max(20) as u16;
            let rows = (info.window.bottom - info.window.top + 1).max(10) as u16;
            return (cols, rows);
        }
    }
    (120, 30)
}

#[cfg(not(windows))]
fn get_console_size() -> (u16, u16) {
    (120, 30)
}

#[cfg(windows)]
struct RawConsoleGuard {
    in_handle: *mut c_void,
    out_handle: *mut c_void,
    orig_in: u32,
    orig_out: u32,
    active: bool,
}

#[cfg(windows)]
impl RawConsoleGuard {
    fn enter() -> Self {
        const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
        const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
        const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
        const ENABLE_LINE_INPUT: u32 = 0x0002;
        const ENABLE_ECHO_INPUT: u32 = 0x0004;
        const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
        const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
            fn GetConsoleMode(h: *mut c_void, mode: *mut u32) -> i32;
            fn SetConsoleMode(h: *mut c_void, mode: u32) -> i32;
        }
        unsafe {
            let in_h = GetStdHandle(STD_INPUT_HANDLE);
            let out_h = GetStdHandle(STD_OUTPUT_HANDLE);
            let (mut in_m, mut out_m) = (0u32, 0u32);
            if GetConsoleMode(in_h, &mut in_m) != 0 && GetConsoleMode(out_h, &mut out_m) != 0 {
                let raw_in = (in_m
                    & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                    | ENABLE_VIRTUAL_TERMINAL_INPUT;
                let _ = SetConsoleMode(in_h, raw_in);
                let _ = SetConsoleMode(out_h, out_m | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
                return Self {
                    in_handle: in_h,
                    out_handle: out_h,
                    orig_in: in_m,
                    orig_out: out_m,
                    active: true,
                };
            }
            Self {
                in_handle: std::ptr::null_mut(),
                out_handle: std::ptr::null_mut(),
                orig_in: 0,
                orig_out: 0,
                active: false,
            }
        }
    }
}

#[cfg(windows)]
impl Drop for RawConsoleGuard {
    fn drop(&mut self) {
        if self.active {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetConsoleMode(h: *mut c_void, mode: u32) -> i32;
            }
            unsafe {
                let _ = SetConsoleMode(self.in_handle, self.orig_in);
                let _ = SetConsoleMode(self.out_handle, self.orig_out);
            }
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn ctrl_handler(ctrl_type: u32) -> i32 {
    if ctrl_type == 0 || ctrl_type == 1 {
        CTRL_C_PRESSED.store(true, Ordering::SeqCst);
        1
    } else {
        0
    }
}

#[cfg(windows)]
fn install_ctrl_c_handler() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }
}

/// Real-time streaming execution via `agent_hub` (`127.0.0.1:18789`), supporting true PTY + signals + live stdin.
fn try_stream_exec(
    vm_id: &str,
    cwd: &str,
    cmd: &str,
    is_pty: bool,
    pipe_stdin: bool,
) -> Option<i32> {
    if !ensure_agent_ready(vm_id) {
        return None;
    }
    let mut stream = TcpStream::connect(STREAM_HOST).ok()?;
    let _ = stream.set_nodelay(true);

    let (cols, rows) = if is_pty { get_console_size() } else { (0, 0) };
    let envs = collect_wslenv_for_linux();

    let mut start_payload = Vec::with_capacity(64 + cwd.len() + cmd.len());
    push_bytes(&mut start_payload, vm_id.as_bytes());
    start_payload.push(u8::from(is_pty));
    start_payload.extend_from_slice(&cols.to_le_bytes());
    start_payload.extend_from_slice(&rows.to_le_bytes());
    push_bytes(&mut start_payload, cwd.as_bytes());
    push_bytes(&mut start_payload, cmd.as_bytes());
    start_payload.extend_from_slice(&(envs.len() as u16).to_le_bytes());
    for (k, v) in &envs {
        push_bytes(&mut start_payload, k.as_bytes());
        push_bytes(&mut start_payload, v.as_bytes());
    }
    write_frame(&mut stream, MSG_STREAM_START, &start_payload).ok()?;

    #[cfg(windows)]
    let _raw_guard = if is_pty {
        Some(RawConsoleGuard::enter())
    } else {
        install_ctrl_c_handler();
        None
    };

    let write_half = Arc::new(Mutex::new(stream.try_clone().ok()?));
    let done = Arc::new(AtomicBool::new(false));

    // Ctrl+C watcher thread (for non-PTY mode)
    if !is_pty {
        let w_sig = Arc::clone(&write_half);
        let d_sig = Arc::clone(&done);
        thread::spawn(move || {
            while !d_sig.load(Ordering::Relaxed) {
                if CTRL_C_PRESSED.swap(false, Ordering::SeqCst) {
                    let sig: i32 = 2; // SIGINT
                    if let Ok(mut w) = w_sig.lock() {
                        let _ = write_frame(&mut w, MSG_STREAM_SIGNAL, &sig.to_le_bytes());
                    }
                }
                thread::sleep(Duration::from_millis(30));
            }
        });
    }

    // Stdin forwarding thread (interactive PTY keys or piped stdin)
    if is_pty || pipe_stdin {
        let w_in = Arc::clone(&write_half);
        let d_in = Arc::clone(&done);
        thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            while !d_in.load(Ordering::Relaxed) {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        if !is_pty {
                            let mut p = Vec::with_capacity(4);
                            push_bytes(&mut p, &[]);
                            if let Ok(mut w) = w_in.lock() {
                                let _ = write_frame(&mut w, MSG_STREAM_STDIN, &p);
                            }
                        }
                        break;
                    }
                    Ok(n) => {
                        let mut p = Vec::with_capacity(4 + n);
                        push_bytes(&mut p, &buf[..n]);
                        if let Ok(mut w) = w_in.lock()
                            && write_frame(&mut w, MSG_STREAM_STDIN, &p).is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    } else {
        // Immediately signal EOF on stdin when non-interactive & no piped input
        let mut p = Vec::with_capacity(4);
        push_bytes(&mut p, &[]);
        if let Ok(mut w) = write_half.lock() {
            let _ = write_frame(&mut w, MSG_STREAM_STDIN, &p);
        }
    }

    let mut exit_code = 0i32;
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    while let Ok((msg_type, data)) = read_frame(&mut stream) {
        match msg_type {
            MSG_STREAM_STDOUT => {
                if data.len() >= 12 {
                    let n = u32::from_le_bytes(data[8..12].try_into().unwrap_or([0; 4])) as usize;
                    if let Some(chunk) = data.get(12..12 + n) {
                        let _ = stdout.write_all(chunk);
                        let _ = stdout.flush();
                    }
                }
            }
            MSG_STREAM_STDERR => {
                if data.len() >= 12 {
                    let n = u32::from_le_bytes(data[8..12].try_into().unwrap_or([0; 4])) as usize;
                    if let Some(chunk) = data.get(12..12 + n) {
                        let _ = stderr.write_all(chunk);
                        let _ = stderr.flush();
                    }
                }
            }
            MSG_STREAM_EXIT => {
                if data.len() >= 12 {
                    exit_code = i32::from_le_bytes(data[8..12].try_into().unwrap_or([1, 0, 0, 0]));
                }
                break;
            }
            _ => {}
        }
    }

    done.store(true, Ordering::Relaxed);
    if let Ok(w) = write_half.lock() {
        let _ = w.shutdown(Shutdown::Both);
    }
    if exit_code == -1 {
        return None;
    }
    Some(exit_code)
}

fn run_http_fallback(target: &str, command: &str) -> ! {
    match http_req("POST", &format!("/api/vms/{target}/run"), command) {
        Ok(resp) => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&resp) {
                if v["ok"].as_bool() == Some(true) {
                    if let Some(out) = v["output"].as_str()
                        && !out.is_empty()
                    {
                        if out.ends_with('\n') {
                            print!("{out}");
                        } else {
                            println!("{out}");
                        }
                    }
                    if let Some(err) = v["stderr"].as_str()
                        && !err.is_empty()
                    {
                        if err.ends_with('\n') {
                            eprint!("{err}");
                        } else {
                            eprintln!("{err}");
                        }
                    }
                    let code = v["exit_code"].as_i64().unwrap_or(0) as i32;
                    process::exit(code);
                } else {
                    eprintln!("Error: {}", v["error"].as_str().unwrap_or(&resp));
                    process::exit(1);
                }
            } else {
                eprintln!("Invalid response: {resp}");
                process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            process::exit(1);
        }
    }
}

fn handle_export(distro: &str, out_file: &str) -> i32 {
    let target = resolve_vm_id(distro);
    let abs_out = if Path::new(out_file).is_absolute() {
        PathBuf::from(out_file)
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(out_file)
    };
    if let Some(parent) = abs_out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Some(linux_out) = win_path_to_linux(&abs_out.to_string_lossy()) else {
        eprintln!("无法将导出路径映射为 Linux 路径: {}", abs_out.display());
        return 1;
    };
    let q_out = sh_quote(&linux_out);
    let cmd = format!(
        "tar --one-file-system --exclude=/proc --exclude=/sys --exclude=/dev --exclude=/run --exclude=/tmp --exclude=/mnt --exclude=/swapfile -cf {q_out} / 2>/dev/null || [ -s {q_out} ]"
    );
    println!("正在导出 {distro} 到 {} ...", abs_out.display());
    if let Some(code) = try_stream_exec(&target, "/", &cmd, false, false) {
        if code == 0 {
            println!("导出完成: {}", abs_out.display());
        }
        code
    } else {
        match exec_checked(&target, &cmd) {
            Ok(_) => {
                println!("导出完成: {}", abs_out.display());
                0
            }
            Err(e) => {
                eprintln!("导出失败: {e}");
                1
            }
        }
    }
}

fn handle_import(distro: &str, install_dir: &str, tar_file: &str) -> i32 {
    let abs_dir = if Path::new(install_dir).is_absolute() {
        PathBuf::from(install_dir)
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(install_dir)
    };
    let abs_tar = if Path::new(tar_file).is_absolute() {
        PathBuf::from(tar_file)
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(tar_file)
    };
    if !abs_tar.is_file() {
        eprintln!("找不到导入 tar 文件: {}", abs_tar.display());
        return 1;
    }
    if let Err(e) = std::fs::create_dir_all(&abs_dir) {
        eprintln!("创建安装目录失败: {e}");
        return 1;
    }
    let disk_path = abs_dir.join(format!("{distro}.raw"));
    let Ok(f) = std::fs::File::create(&disk_path) else {
        eprintln!("创建磁盘镜像失败: {}", disk_path.display());
        return 1;
    };
    if f.set_len(20 * 1024 * 1024 * 1024).is_err() {
        eprintln!("设置稀疏磁盘大小失败");
        return 1;
    }
    drop(f);
    let _ = Command::new("fsutil")
        .args(["sparse", "setflag", &disk_path.to_string_lossy()])
        .output();

    let (Some(linux_disk), Some(linux_tar)) = (
        win_path_to_linux(&disk_path.to_string_lossy()),
        win_path_to_linux(&abs_tar.to_string_lossy()),
    ) else {
        eprintln!("无法映射导入路径到 /mnt/<drive>");
        return 1;
    };
    let q_disk = sh_quote(&linux_disk);
    let q_tar = sh_quote(&linux_tar);
    let cmd = format!(
        "set -e; mkfs.ext4 -F -L cloudimg-rootfs {q_disk} >/dev/null; TMPM=$(mktemp -d); mount -o loop {q_disk} \"$TMPM\"; tar -xf {q_tar} -C \"$TMPM\"; umount \"$TMPM\"; rmdir \"$TMPM\""
    );
    println!("正在导入 {distro} 到 {} ...", disk_path.display());
    if let Some(code) = try_stream_exec(DEFAULT_VM, "/", &cmd, false, false) {
        if code != 0 {
            eprintln!("导入解压失败 (exit {code})");
            return code;
        }
    } else if let Err(e) = exec_checked(DEFAULT_VM, &cmd) {
        eprintln!("导入解压失败: {e}");
        return 1;
    }

    // Register imported VM in WinTinyVM via /api/vms/save
    let id = distro
        .to_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    if let Ok(text) = http_req("GET", "/api/state", "")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(vms) = v["vms"].as_array()
        && let Some(base) = vms.iter().find(|x| x["id"] == DEFAULT_VM)
    {
        let mut new_vm = base.clone();
        new_vm["id"] = serde_json::json!(id);
        new_vm["name"] = serde_json::json!(distro);
        new_vm["disk_path"] = serde_json::json!(disk_path.to_string_lossy());
        new_vm["description"] = serde_json::json!(format!("通过 wsl --import 导入的 {distro}"));
        let save_body = serde_json::json!({ "vm": new_vm }).to_string();
        let _ = http_req("POST", "/api/vms/save", &save_body);
    }
    println!("导入完成！可使用 `wsl -d {distro}` 启动。");
    0
}

fn get_default_vm() -> String {
    if let Ok(text) = http_req("GET", "/api/vms", "")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(def) = v["default_vm"].as_str()
        && !def.is_empty()
    {
        return def.to_string();
    }
    DEFAULT_VM.to_string()
}

fn get_vm_entry(vm_id: &str) -> Option<serde_json::Value> {
    let text = http_req("GET", "/api/state", "").ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v["vms"]
        .as_array()?
        .iter()
        .find(|x| x["id"].as_str() == Some(vm_id))
        .cloned()
}

fn parse_size_bytes(spec: &str) -> Option<u64> {
    let s = spec.trim().to_ascii_uppercase();
    let (num_str, mult): (&str, u64) = if let Some(n) = s.strip_suffix("TB").or_else(|| s.strip_suffix('T')) {
        (n, 1024 * 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("GB").or_else(|| s.strip_suffix('G')) {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("MB").or_else(|| s.strip_suffix('M')) {
        (n, 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("KB").or_else(|| s.strip_suffix('K')) {
        (n, 1024)
    } else {
        (s.trim_end_matches('B'), 1)
    };
    num_str.trim().parse::<u64>().ok().map(|v| v * mult)
}

fn handle_import_in_place(distro: &str, disk_file: &str) -> i32 {
    let p = Path::new(disk_file);
    if !p.is_file() {
        eprintln!("磁盘镜像不存在: {disk_file}");
        return 1;
    }
    let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let abs_str = abs
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let id = distro
        .to_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    if let Some(mut new_vm) = get_vm_entry(DEFAULT_VM) {
        new_vm["id"] = serde_json::json!(id);
        new_vm["name"] = serde_json::json!(distro);
        new_vm["disk_path"] = serde_json::json!(abs_str);
        new_vm["description"] = serde_json::json!(format!("通过 wsl --import-in-place 注册的 {distro}"));
        let save_body = serde_json::json!({ "vm": new_vm }).to_string();
        if let Err(e) = http_req("POST", "/api/vms/save", &save_body) {
            eprintln!("注册失败: {e}");
            return 1;
        }
        println!("原地导入成功！可使用 `wsl -d {distro}` 启动。");
        0
    } else {
        eprintln!("无法读取基础模板配置。");
        1
    }
}

fn handle_manage(distro: &str, opts: &[String]) -> i32 {
    let id = resolve_vm_id(distro);
    let Some(mut vm) = get_vm_entry(&id) else {
        eprintln!("未找到分发: {distro}");
        return 1;
    };
    let mut i = 0;
    while i < opts.len() {
        match opts[i].as_str() {
            "--set-default-user" if i + 1 < opts.len() => {
                let user = &opts[i + 1];
                vm["default_user"] = serde_json::json!(user);
                let body = serde_json::json!({ "vm": vm }).to_string();
                match http_req("POST", "/api/vms/save", &body) {
                    Ok(_) => println!("已将 {distro} 默认用户设置为: {user}"),
                    Err(e) => {
                        eprintln!("保存失败: {e}");
                        return 1;
                    }
                }
                i += 2;
            }
            "--compact" => {
                println!("正在对 {distro} 执行 fstrim 空间回收...");
                match exec_checked(&id, "fstrim -v / 2>&1 || true") {
                    Ok(out) => println!("{}", out.trim()),
                    Err(e) => {
                        eprintln!("compact 失败: {e}");
                        return 1;
                    }
                }
                i += 1;
            }
            "--set-sparse" if i + 1 < opts.len() => {
                let flag = if opts[i + 1].eq_ignore_ascii_case("true") || opts[i + 1] == "1" {
                    "1"
                } else {
                    "0"
                };
                let disk = vm["disk_path"].as_str().unwrap_or("");
                if disk.is_empty() {
                    eprintln!("该分发没有磁盘镜像。");
                    return 1;
                }
                let _ = http_req("POST", &format!("/api/vms/{id}/stop"), "");
                thread::sleep(Duration::from_millis(600));
                let st = Command::new("fsutil")
                    .args(["sparse", "setflag", disk, flag])
                    .status();
                match st {
                    Ok(s) if s.success() => println!("已设置稀疏磁盘标志 ({flag}): {disk}"),
                    _ => {
                        eprintln!("fsutil 设置稀疏标志失败");
                        return 1;
                    }
                }
                i += 2;
            }
            "--resize" if i + 1 < opts.len() => {
                let size_str = &opts[i + 1];
                let Some(new_bytes) = parse_size_bytes(size_str) else {
                    eprintln!("无效大小格式: {size_str}（示例: 30GB）");
                    return 1;
                };
                let disk = vm["disk_path"].as_str().unwrap_or("").to_string();
                if disk.is_empty() || !Path::new(&disk).is_file() {
                    eprintln!("磁盘镜像不存在: {disk}");
                    return 1;
                }
                let _ = http_req("POST", &format!("/api/vms/{id}/stop"), "");
                thread::sleep(Duration::from_millis(600));
                match std::fs::OpenOptions::new().write(true).open(&disk) {
                    Ok(f) => {
                        if let Err(e) = f.set_len(new_bytes) {
                            eprintln!("扩容磁盘文件失败: {e}");
                            return 1;
                        }
                    }
                    Err(e) => {
                        eprintln!("打开磁盘文件失败: {e}");
                        return 1;
                    }
                }
                println!("磁盘文件已调整为 {size_str}，正在在线扩展 Linux 文件系统...");
                let _ = exec_checked(
                    &id,
                    "parted -s /dev/vda resizepart 1 100% 2>/dev/null || true; resize2fs /dev/vda1 2>&1 || resize2fs /dev/vda 2>&1 || true",
                );
                println!("扩容完成！");
                i += 2;
            }
            "-m" | "--move" if i + 1 < opts.len() => {
                let new_dir = Path::new(&opts[i + 1]);
                let old_disk = vm["disk_path"].as_str().unwrap_or("").to_string();
                if old_disk.is_empty() || !Path::new(&old_disk).is_file() {
                    eprintln!("磁盘镜像不存在: {old_disk}");
                    return 1;
                }
                let _ = http_req("POST", &format!("/api/vms/{id}/stop"), "");
                thread::sleep(Duration::from_millis(600));
                let _ = std::fs::create_dir_all(new_dir);
                let fname = Path::new(&old_disk)
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("disk.raw"));
                let dest = new_dir.join(fname);
                if let Err(e) = std::fs::rename(&old_disk, &dest) {
                    if let Err(e2) = std::fs::copy(&old_disk, &dest) {
                        eprintln!("移动磁盘失败: {e} / {e2}");
                        return 1;
                    }
                    let _ = std::fs::remove_file(&old_disk);
                }
                vm["disk_path"] = serde_json::json!(dest.to_string_lossy());
                let body = serde_json::json!({ "vm": vm }).to_string();
                let _ = http_req("POST", "/api/vms/save", &body);
                println!("已移动磁盘到: {}", dest.display());
                i += 2;
            }
            "--allow-unsafe" => {
                i += 1;
            }
            other => {
                eprintln!("不支持的 --manage 选项: {other}");
                return 1;
            }
        }
    }
    0
}

fn handle_mount(args: &[String]) -> i32 {
    let mut disk_arg = String::new();
    let mut fs_type = String::new();
    let mut mount_opts = String::new();
    let mut mount_name = String::new();
    let mut bare = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vhd" => i += 1,
            "-b" | "--bare" => {
                bare = true;
                i += 1;
            }
            "-t" | "--type" if i + 1 < args.len() => {
                fs_type = args[i + 1].clone();
                i += 2;
            }
            "-o" | "--options" if i + 1 < args.len() => {
                mount_opts = args[i + 1].clone();
                i += 2;
            }
            "-n" | "--name" if i + 1 < args.len() => {
                mount_name = args[i + 1].clone();
                i += 2;
            }
            "-p" | "--partition" if i + 1 < args.len() => {
                i += 2;
            }
            val if disk_arg.is_empty() && !val.starts_with('-') => {
                disk_arg = val.to_string();
                i += 1;
            }
            _ => i += 1,
        }
    }
    if disk_arg.is_empty() {
        eprintln!("用法: wsl --mount <磁盘镜像路径> [--bare] [--type <fs>] [--name <名称>]");
        return 1;
    }
    let Some(linux_img) = win_path_to_linux(&disk_arg) else {
        eprintln!("无法映射 Windows 路径: {disk_arg}");
        return 1;
    };
    let name = if mount_name.is_empty() {
        Path::new(&disk_arg)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "disk".to_string())
    } else {
        mount_name
    };
    let target = get_default_vm();
    let q_img = sh_quote(&linux_img);
    let q_name = sh_quote(&name);
    let cmd = if bare {
        format!("losetup --find --show {q_img}")
    } else {
        let t_flag = if fs_type.is_empty() {
            String::new()
        } else {
            format!("-t {}", sh_quote(&fs_type))
        };
        let o_flag = if mount_opts.is_empty() {
            "-o loop".to_string()
        } else {
            format!("-o loop,{}", sh_quote(&mount_opts))
        };
        format!("mkdir -p /mnt/wsl/{q_name} && mount {t_flag} {o_flag} {q_img} /mnt/wsl/{q_name} && echo /mnt/wsl/{q_name}")
    };
    match exec_checked(&target, &cmd) {
        Ok(out) => {
            println!("挂载成功: {}", out.trim());
            0
        }
        Err(e) => {
            eprintln!("挂载失败: {e}");
            1
        }
    }
}

fn handle_unmount(name_opt: Option<&str>) -> i32 {
    let target = get_default_vm();
    let cmd = match name_opt {
        Some(n) => {
            let name = Path::new(n)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| n.to_string());
            let q = sh_quote(&name);
            format!("umount /mnt/wsl/{q} 2>&1 && rmdir /mnt/wsl/{q} 2>/dev/null || true")
        }
        None => "umount /mnt/wsl/* 2>/dev/null || true; losetup -D 2>/dev/null || true".to_string(),
    };
    match exec_checked(&target, &cmd) {
        Ok(_) => {
            println!("已卸载。");
            0
        }
        Err(e) => {
            eprintln!("卸载失败: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.first().map(|s| s.as_str()) == Some("-h")
        || args.first().map(|s| s.as_str()) == Some("--help")
    {
        println!("Linux 子系统 CLI (crosvm --release + WHPX + Rust 2024)");
        println!("\n运行 Linux 命令:");
        println!("  wsl                                         进入原生 PTY 交互式 Linux Shell");
        println!("  wsl [-d <Distro>] [-u <User>] [--cd <Dir>] [--shell-type <standard|login|none>] [--] <Cmd>");
        println!("  wsl -e, --exec <Cmd> [Args...]              直接执行指定 Linux 命令（不经过登录 Shell）");
        println!("  wsl --system | --debug-shell                进入默认分发 root Shell");
        println!("\n分发与生命周期管理 (完整兼容官方 WSL CLI):");
        println!("  wsl -l, --list [-v] [-q] [--running] [--all] [-o|--online]");
        println!("  wsl -s, --set-default <Distro>              设置默认分发");
        println!("  wsl -t, --terminate <Distro>                终止指定分发");
        println!("  wsl --shutdown                              关闭所有运行中的虚拟机");
        println!("  wsl --unregister <Distro>                   注销并移除分发");
        println!("  wsl --export <Distro> <File.tar[.gz]>       导出分发为 tar/tar.gz 备份");
        println!("  wsl --import <Distro> <Dir> <File.tar>      从 tar 导入新分发");
        println!("  wsl --import-in-place <Distro> <Disk.raw>   原地注册已有磁盘镜像");
        println!("  wsl --manage <Distro> [--resize <Size> | --set-default-user <User> | --move <Dir> | --compact | --set-sparse <true|false>]");
        println!("  wsl --mount <Image> [--bare] [-t <fs>] [-o <opts>] [-n <name>]");
        println!("  wsl --unmount [Name]                        卸载 /mnt/wsl 下的挂载点");
        println!("  wsl --status | -v, --version                查看系统状态与版本信息");
        println!("\n超越原版 WSL 的内置增强命令:");
        println!("  wsl --push <Win路径> <Linux路径>            高速复制 Windows 文件到 Linux");
        println!("  wsl --pull <Linux路径> <Win路径>            高速复制 Linux 文件到 Windows");
        println!("  wsl --ports                                 查看自动转发到 localhost 的 TCP/UDP 端口");
        println!("  wsl --open [Distro]                         在文件资源管理器中直接打开 Linux 目录");
        println!("  wsl --gui                                   打开桌面图形管理界面");
        return;
    }

    let first = args.first().map(|s| s.as_str());

    if (first == Some("-v") || first == Some("--version"))
        && !args.iter().any(|a| a == "--" || a == "-e" || a == "--exec")
    {
        println!("WSL 版本: 2.4.0 (Rust 2024 + crosvm --release + WHPX)");
        println!("内核版本: 6.8.0-155-generic (Ubuntu 24.04.5 LTS)");
        println!("共享文件: Rust 9P2000.L (/mnt/c) + WebDAV (资源管理器 Linux 入口)");
        println!("网络互通: IPv4/IPv6 TCP+UDP 自动端口转发 + DNS 隧道 + Windows .exe 互操作");
        return;
    }

    if first == Some("--status") {
        let def_id = get_default_vm();
        let def_name = get_vm_entry(&def_id)
            .and_then(|v| v["name"].as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| def_id.clone());
        println!("默认分发: {def_name} ({def_id})");
        println!("默认版本: 2 (WHPX + crosvm --release)");
        println!("共享挂载: /mnt/c -> C:\\ (Rust 9P2000.L)");
        println!("文件入口: 资源管理器 -> Linux -> Ubuntu-24.04");
        if let Ok(text) = http_req("GET", "/api/agent", "")
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        {
            let tcp = v["forwarded_ports"].as_array().map(|a| a.len()).unwrap_or(0);
            let udp = v["udp_forwarded_ports"].as_array().map(|a| a.len()).unwrap_or(0);
            println!("端口转发: TCP {tcp} 个 / UDP {udp} 个 (127.0.0.1 + [::1])");
        }
        return;
    }

    if first == Some("--ports") {
        match http_req("GET", "/api/agent", "") {
            Ok(text) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    let tcp: Vec<String> = v["forwarded_ports"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_u64().map(|p| p.to_string())).collect())
                        .unwrap_or_default();
                    let udp: Vec<String> = v["udp_forwarded_ports"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_u64().map(|p| p.to_string())).collect())
                        .unwrap_or_default();
                    println!("自动转发 TCP 端口 (127.0.0.1 / [::1]): {}", if tcp.is_empty() { "无".to_string() } else { tcp.join(", ") });
                    println!("自动转发 UDP 端口 (127.0.0.1):         {}", if udp.is_empty() { "无".to_string() } else { udp.join(", ") });
                }
            }
            Err(e) => {
                eprintln!("{e}");
                process::exit(1);
            }
        }
        return;
    }

    if first == Some("--open") {
        let target_arg = if let Some(d) = args.get(1) {
            format!(r"\\127.0.0.1@18790\DavWWWRoot\{d}")
        } else {
            "shell:::{7A6B2C3D-4E5F-4610-9123-456789ABCDEF}".to_string()
        };
        let _ = Command::new("explorer.exe").arg(target_arg).spawn();
        return;
    }

    if first == Some("--gui") {
        if let Ok(exe) = env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let ui_exe = dir.join("wintinyvm-ui.exe");
            let _ = Command::new(&ui_exe).spawn();
        }
        return;
    }

    if first == Some("-s") || first == Some("--set-default") || first == Some("--setdefault") {
        if let Some(d) = args.get(1) {
            let id = resolve_vm_id(d);
            match http_req("POST", "/api/vms/default", &id) {
                Ok(resp) if resp.contains("true") => println!("已将默认分发设置为: {d} ({id})"),
                Ok(resp) => {
                    eprintln!("设置默认分发失败: {resp}");
                    process::exit(1);
                }
                Err(e) => {
                    eprintln!("{e}");
                    process::exit(1);
                }
            }
        } else {
            eprintln!("用法: wsl --set-default <Distro>");
            process::exit(1);
        }
        return;
    }

    if first == Some("--set-default-version") || first == Some("--set-version") {
        println!("当前引擎统一基于 WHPX 硬件虚拟化（等效 WSL 2），无需切换版本。");
        return;
    }

    if first == Some("--update") {
        println!("当前已运行最新本地编译的 Rust 2024 + crosvm --release 引擎。");
        return;
    }

    if first == Some("--unregister") {
        if let Some(d) = args.get(1) {
            let id = resolve_vm_id(d);
            match http_req("POST", &format!("/api/vms/{id}/delete"), "") {
                Ok(_) => println!("已注销分发: {d} ({id})"),
                Err(e) => {
                    eprintln!("注销失败: {e}");
                    process::exit(1);
                }
            }
        } else {
            eprintln!("用法: wsl --unregister <Distro>");
            process::exit(1);
        }
        return;
    }

    if first == Some("--export") && args.len() >= 3 {
        process::exit(handle_export(&args[1], &args[2]));
    }

    if first == Some("--import") && args.len() >= 4 {
        process::exit(handle_import(&args[1], &args[2], &args[3]));
    }

    if first == Some("--import-in-place") && args.len() >= 3 {
        process::exit(handle_import_in_place(&args[1], &args[2]));
    }

    if first == Some("--manage") && args.len() >= 3 {
        process::exit(handle_manage(&args[1], &args[2..]));
    }

    if first == Some("--mount") {
        process::exit(handle_mount(&args[1..]));
    }

    if first == Some("--unmount") {
        process::exit(handle_unmount(args.get(1).map(|s| s.as_str())));
    }

    if first == Some("-l") || first == Some("--list") {
        if args.iter().any(|a| a == "-o" || a == "--online") {
            println!("以下是可导入/安装的常见 Linux 发行版（支持 --import / --import-in-place）:");
            println!("  {:<22} FRIENDLY NAME", "NAME");
            println!("  {:<22} Ubuntu 24.04.5 LTS (已预装就绪)", "Ubuntu-24.04");
            println!("  {:<22} Alpine Linux 6.12 (内置极简镜像)", "Alpine");
            println!("  {:<22} Debian GNU/Linux (支持云镜像导入)", "Debian");
            println!("  {:<22} Arch Linux (支持 rootfs tar 导入)", "Arch");
            return;
        }
        let verbose = args.iter().any(|a| a == "-v" || a == "--verbose");
        let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");
        let only_running = args.iter().any(|a| a == "--running");
        match http_req("GET", "/api/vms", "") {
            Ok(text) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    let def_vm = v["default_vm"].as_str().unwrap_or(DEFAULT_VM);
                    if verbose {
                        println!("  {:<26} {:<12} {:<8}", "NAME", "STATE", "VERSION");
                    } else if !quiet {
                        println!("适用于 Linux 的 Windows 子系统分发:");
                    }
                    if let Some(arr) = v["vms"].as_array() {
                        for item in arr {
                            let id = item["id"].as_str().unwrap_or("");
                            let name = item["name"].as_str().unwrap_or("");
                            let running = item["running"].as_bool().unwrap_or(false);
                            if only_running && !running {
                                continue;
                            }
                            let is_default = id == def_vm;
                            if quiet {
                                println!("{name}");
                            } else if verbose {
                                let mark = if is_default { "*" } else { " " };
                                let st = if running { "Running" } else { "Stopped" };
                                println!("{mark} {:<26} {:<12} 2", name, st);
                            } else if is_default {
                                println!("{name} (默认)");
                            } else {
                                println!("{name}");
                            }
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("{e}");
                process::exit(1);
            }
        }
        return;
    }

    if first == Some("--shutdown") {
        if let Ok(text) = http_req("GET", "/api/vms", "")
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(arr) = v["vms"].as_array()
        {
            for item in arr {
                if let Some(id) = item["id"].as_str() {
                    let _ = http_req("POST", &format!("/api/vms/{id}/stop"), "");
                }
            }
        }
        return;
    }

    let mut target = get_default_vm();
    let mut cd_dir: Option<String> = None;
    let mut user_opt: Option<String> = None;
    let mut shell_type = String::from("standard");
    let mut exec_mode = false;
    let mut cmd_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-t" | "--terminate" if i + 1 < args.len() => {
                let id = resolve_vm_id(&args[i + 1]);
                let _ = http_req("POST", &format!("/api/vms/{id}/stop"), "");
                return;
            }
            "-d" | "--distribution" | "--distribution-id" if i + 1 < args.len() => {
                target = resolve_vm_id(&args[i + 1]);
                i += 2;
            }
            "-u" | "--user" if i + 1 < args.len() => {
                user_opt = Some(args[i + 1].clone());
                i += 2;
            }
            "--shell-type" if i + 1 < args.len() => {
                shell_type = args[i + 1].to_ascii_lowercase();
                if shell_type == "none" {
                    exec_mode = true;
                }
                i += 2;
            }
            "--system" | "--debug-shell" => {
                user_opt = Some("root".to_string());
                i += 1;
            }
            "--cd" if i + 1 < args.len() => {
                cd_dir = Some(args[i + 1].clone());
                i += 2;
            }
            "--push" if i + 2 < args.len() => {
                let src = &args[i + 1];
                let dst = &args[i + 2];
                match std::fs::read(src) {
                    Ok(bytes) => {
                        let b64 = b64_encode(&bytes);
                        let qdst = dst.replace('\'', "'\\''");
                        let init_cmd =
                            format!("mkdir -p \"$(dirname '{qdst}')\" && : > '{qdst}.b64'");
                        if let Err(e) = exec_checked(&target, &init_cmd) {
                            eprintln!("push 初始化失败: {e}");
                            process::exit(1);
                        }
                        for chunk in b64.as_bytes().chunks(24000) {
                            let s = std::str::from_utf8(chunk).unwrap_or("");
                            let cmd = format!("printf '%s' '{s}' >> '{qdst}.b64'");
                            if let Err(e) = exec_checked(&target, &cmd) {
                                eprintln!("push 写入失败: {e}");
                                process::exit(1);
                            }
                        }
                        let fin_cmd = format!(
                            "base64 -d '{qdst}.b64' > '{qdst}' && rm -f '{qdst}.b64'"
                        );
                        if let Err(e) = exec_checked(&target, &fin_cmd) {
                            eprintln!("push 解码失败: {e}");
                            process::exit(1);
                        }
                        println!("已传输 {} 字节: {src} -> {dst}", bytes.len());
                    }
                    Err(e) => {
                        eprintln!("读取本地文件失败 ({src}): {e}");
                        process::exit(1);
                    }
                }
                return;
            }
            "--pull" if i + 2 < args.len() => {
                let src = &args[i + 1];
                let dst = &args[i + 2];
                let qsrc = src.replace('\'', "'\\''");
                match exec_checked(&target, &format!("base64 -w0 '{qsrc}' && echo")) {
                    Ok(b64) => match b64_decode(b64.trim()) {
                        Ok(bytes) => {
                            if let Err(e) = std::fs::write(dst, &bytes) {
                                eprintln!("写入本地文件失败 ({dst}): {e}");
                                process::exit(1);
                            }
                            println!("已下载 {} 字节: {src} -> {dst}", bytes.len());
                        }
                        Err(e) => {
                            eprintln!("base64 解码失败: {e}");
                            process::exit(1);
                        }
                    },
                    Err(e) => {
                        eprintln!("pull 读取失败: {e}");
                        process::exit(1);
                    }
                }
                return;
            }
            "-e" | "--exec" => {
                exec_mode = true;
                cmd_parts.extend(args[i + 1..].iter().cloned());
                break;
            }
            "--" => {
                cmd_parts.extend(args[i + 1..].iter().cloned());
                break;
            }
            _ => {
                cmd_parts.extend(args[i..].iter().cloned());
                break;
            }
        }
    }

    // Apply per-distro default_user if -u wasn't explicitly specified
    if user_opt.is_none()
        && let Some(vm) = get_vm_entry(&target)
        && let Some(du) = vm["default_user"].as_str()
        && !du.is_empty()
        && du != "root"
    {
        user_opt = Some(du.to_string());
    }

    let linux_cwd = cd_dir
        .as_deref()
        .and_then(win_path_to_linux)
        .or_else(|| {
            env::current_dir()
                .ok()
                .and_then(|p| win_path_to_linux(&p.to_string_lossy()))
        })
        .unwrap_or_else(|| "/root".to_string());

    let stdin_is_tty = io::stdin().is_terminal();
    let stdout_is_tty = io::stdout().is_terminal();
    let mut raw_cmd = build_shell_command(&cmd_parts, exec_mode);

    if shell_type == "login" && !raw_cmd.is_empty() {
        raw_cmd = format!("bash -lc {}", sh_quote(&raw_cmd));
    }

    if let Some(ref u) = user_opt
        && u != "root"
    {
        let qu = sh_quote(u);
        if raw_cmd.is_empty() {
            raw_cmd = format!("su - {qu}");
        } else {
            raw_cmd = format!("su -s /bin/bash {qu} -c {}", sh_quote(&raw_cmd));
        }
    }

    // Interactive PTY when both stdin & stdout are TTYs and no command
    let want_pty = stdin_is_tty && stdout_is_tty && cmd_parts.is_empty();
    let has_piped_stdin = !stdin_is_tty && (cmd_parts.is_empty() || stdin_has_queued_data());
    let effective_cmd = if raw_cmd.is_empty() && has_piped_stdin {
        "bash".to_string()
    } else {
        raw_cmd
    };

    // Fast path: real-time streaming / native Linux PTY via agent_hub (127.0.0.1:18789)
    if let Some(code) = try_stream_exec(&target, &linux_cwd, &effective_cmd, want_pty, has_piped_stdin)
    {
        process::exit(code);
    }

    // Fallback for VMs without wtl-agent (e.g. Alpine initramfs)
    let fallback_cmd = if has_piped_stdin {
        let mut piped = Vec::new();
        let _ = io::stdin().read_to_end(&mut piped);
        let b64 = b64_encode(&piped);
        format!(
            "cd {} 2>/dev/null; printf '%s' '{b64}' | base64 -d | {effective_cmd}",
            sh_quote(&linux_cwd)
        )
    } else {
        format!("cd {} 2>/dev/null; {effective_cmd}", sh_quote(&linux_cwd))
    };
    run_http_fallback(&target, &fallback_cmd);
}

fn stdin_has_queued_data() -> bool {
    #[cfg(windows)]
    unsafe {
        const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
        const FILE_TYPE_DISK: u32 = 1;
        const FILE_TYPE_PIPE: u32 = 3;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
            fn GetFileType(h_file: *mut c_void) -> u32;
            fn PeekNamedPipe(
                h_named_pipe: *mut c_void,
                lp_buffer: *mut c_void,
                n_buffer_size: u32,
                lp_bytes_read: *mut u32,
                lp_total_bytes_avail: *mut u32,
                lp_bytes_left_this_message: *mut u32,
            ) -> i32;
        }
        let h = GetStdHandle(STD_INPUT_HANDLE);
        if h.is_null() {
            return false;
        }
        let ft = GetFileType(h);
        if ft == FILE_TYPE_DISK {
            return true;
        }
        if ft == FILE_TYPE_PIPE {
            let mut avail: u32 = 0;
            if PeekNamedPipe(
                h,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            ) != 0
            {
                return avail > 0;
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn exec_checked(target: &str, command: &str) -> Result<String, String> {
    let resp = http_req("POST", &format!("/api/vms/{target}/run"), command)?;
    let v: serde_json::Value =
        serde_json::from_str(&resp).map_err(|_| format!("Invalid response: {resp}"))?;
    if v["ok"].as_bool() == Some(true) && v["exit_code"].as_i64().unwrap_or(1) == 0 {
        Ok(v["output"].as_str().unwrap_or("").to_string())
    } else {
        Err(v["error"]
            .as_str()
            .or_else(|| v["output"].as_str())
            .unwrap_or(&resp)
            .to_string())
    }
}

fn b64_encode(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TBL[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TBL[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return Err(format!("非法 base64 字符: {}", b as char)),
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        if chunk.len() >= 2 {
            out.push((chunk[0] << 2) | (chunk[1] >> 4));
        }
        if chunk.len() >= 3 {
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
        }
        if chunk.len() == 4 {
            out.push((chunk[2] << 6) | chunk[3]);
        }
    }
    Ok(out)
}
