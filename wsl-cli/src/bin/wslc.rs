#![forbid(unsafe_code)]

//! Pure-Rust 2024 `wslc` — WSL OCI Container CLI (compatible with Microsoft `WSL-master/src/windows/wslc`).
//!
//! Features:
//! - Full `wslc` command tree: `container`, `image`, `network`, `volume`, `registry`, `system`,
//!   `session`, `settings`, `inspect`, `version`, plus all top-level shortcuts (`run`, `ps`, `exec`,
//!   `build`, `images`, `pull`, `push`, `rm`, `rmi`, `logs`, `start`, `stop`, `restart`, `kill`,
//!   `stats`, `cp`, `tag`, `save`, `load`, `login`, `logout`, `info`, `events`).
//! - Defaults to Debian (`debian:bookworm-slim`) for quick container shells (`wslc shell`).
//! - Automatic Windows -> Linux path translation for `-v/--volume`, `build` context, and `cp`.
//! - Seamless `localhost` port forwarding via WinTinyLinux `wtl-agent` (no extra proxy needed).

use std::env;
use std::path::Path;
use std::process::{self, Command};

const DEFAULT_BASE_IMAGE: &str = "debian:bookworm-slim";

fn sh_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':' | b'=' | b'@' | b'+')
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn win_path_to_linux(p: &str) -> Option<String> {
    let s = p.trim();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(s);
    let [drive, b':', ..] = clean.as_bytes() else {
        return None;
    };
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    let d = (*drive as char).to_ascii_lowercase();
    let rest = clean[2..].replace('\\', "/");
    if rest.is_empty() || rest == "/" {
        Some(format!("/mnt/{d}"))
    } else if rest.starts_with('/') {
        Some(format!("/mnt/{d}{rest}"))
    } else {
        Some(format!("/mnt/{d}/{rest}"))
    }
}

fn translate_volume_spec(spec: &str) -> String {
    // Handle `C:\path\on\win:/container/path[:ro]`
    let bytes = spec.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && let Some(colon_idx) = spec[2..].find(':')
    {
        let split_at = 2 + colon_idx;
        let host_part = &spec[..split_at];
        let rest = &spec[split_at..];
        if let Some(linux_host) = win_path_to_linux(host_part) {
            return format!("{linux_host}{rest}");
        }
    }
    spec.to_string()
}

fn wsl_exe_path() -> String {
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("wsl.exe");
        if sibling.is_file() {
            return sibling.to_string_lossy().to_string();
        }
    }
    "wsl.exe".to_string()
}

fn run_in_wsl(session: Option<&str>, linux_cmd: &str) -> i32 {
    let mut cmd = Command::new(wsl_exe_path());
    if let Some(s) = session {
        cmd.args(["-d", s]);
    }
    cmd.args(["--", "bash", "-c", linux_cmd]);
    match cmd.status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("wslc: 无法调用 wsl.exe: {e}");
            1
        }
    }
}

fn print_help() {
    println!("wslc — WSL OCI 容器 CLI (Rust 2024 + Podman/OCI + Debian 默认镜像)");
    println!("\n用法:");
    println!("  wslc [--session <Distro>] <COMMAND> [ARGS...]");
    println!("\n管理命令组 (对齐 Microsoft WSL-master wslc):");
    println!("  container   管理容器 (run/ps/exec/logs/start/stop/restart/kill/rm/cp/stats/inspect/prune/attach/create/export)");
    println!("  image       管理镜像 (ls/pull/push/build/rm/tag/inspect/save/load/import/prune)");
    println!("  network     管理网络 (ls/create/rm/connect/disconnect/inspect/prune)");
    println!("  volume      管理数据卷 (ls/create/rm/inspect/prune)");
    println!("  registry    镜像仓库认证 (login/logout)");
    println!("  session     管理底层 Linux 会话 (list/enter/shell/run/terminate)");
    println!("  system      查看 OCI 运行时信息 (info/events/df/prune)");
    println!("  settings    查看默认容器配置");
    println!("\n快捷命令:");
    println!("  shell [镜像]         一键进入交互式 Debian 容器 (默认 {DEFAULT_BASE_IMAGE})");
    println!("  run / ps / exec / build / images / pull / push / rm / rmi / logs / inspect / cp / stats / version");
    println!("\n示例:");
    println!("  wslc shell");
    println!("  wslc run --rm {DEFAULT_BASE_IMAGE} cat /etc/debian_version");
    println!("  wslc run --rm -v C:\\Users:/host {DEFAULT_BASE_IMAGE} ls /host");
    println!("  wslc run -d -p 8080:80 --name web nginx:alpine");
}

fn handle_session(args: &[String]) -> i32 {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("list");
    let wsl = wsl_exe_path();
    let mut cmd = Command::new(wsl);
    match sub {
        "list" | "ls" => {
            cmd.args(["-l", "-v"]);
        }
        "enter" | "shell" => {
            if let Some(d) = args.get(1) {
                cmd.args(["-d", d]);
            }
        }
        "terminate" | "stop" => {
            if let Some(d) = args.get(1) {
                cmd.args(["-t", d]);
            } else {
                cmd.arg("--shutdown");
            }
        }
        "run" => {
            if args.len() < 2 {
                eprintln!("用法: wslc session run <cmd...>");
                return 1;
            }
            cmd.arg("--");
            cmd.args(&args[1..]);
        }
        _ => {
            eprintln!("未知 session 子命令: {sub}（可用: list, enter, shell, run, terminate）");
            return 1;
        }
    }
    cmd.status().ok().and_then(|s| s.code()).unwrap_or(1)
}

fn forward_oci(session: Option<&str>, oci_args: &[String]) -> i32 {
    let mut translated: Vec<String> = Vec::with_capacity(oci_args.len());
    let mut i = 0;
    let is_build = oci_args.first().map(|s| s.as_str()) == Some("build")
        || (oci_args.first().map(|s| s.as_str()) == Some("image")
            && oci_args.get(1).map(|s| s.as_str()) == Some("build"));

    while i < oci_args.len() {
        let a = &oci_args[i];
        if (a == "-v" || a == "--volume") && i + 1 < oci_args.len() {
            translated.push(a.clone());
            translated.push(translate_volume_spec(&oci_args[i + 1]));
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--volume=") {
            translated.push(format!("--volume={}", translate_volume_spec(rest)));
            i += 1;
            continue;
        }
        if (a == "-f" || a == "--file" || a == "-o" || a == "--output" || a == "-i" || a == "--input")
            && i + 1 < oci_args.len()
        {
            translated.push(a.clone());
            let next = &oci_args[i + 1];
            translated.push(win_path_to_linux(next).unwrap_or_else(|| next.clone()));
            i += 2;
            continue;
        }
        if is_build && Path::new(a).exists()
            && let Some(lp) = win_path_to_linux(a)
        {
            translated.push(lp);
            i += 1;
            continue;
        }
        if let Some(lp) = win_path_to_linux(a) {
            translated.push(lp);
        } else {
            translated.push(a.clone());
        }
        i += 1;
    }

    let joined = translated
        .iter()
        .map(|s| sh_quote(s))
        .collect::<Vec<_>>()
        .join(" ");

    // Auto-detect podman or docker inside Linux VM
    let script = format!(
        "RT=$(command -v podman || command -v docker || true); \
         if [ -z \"$RT\" ]; then echo '错误: Linux 虚拟机内未安装 podman/docker，请运行: wsl -- apt-get install -y podman' >&2; exit 127; fi; \
         exec \"$RT\" {joined}"
    );
    run_in_wsl(session, &script)
}

fn main() {
    let invoked_as_docker = env::args()
        .next()
        .as_deref()
        .and_then(|p| Path::new(p).file_stem())
        .map(|s| s.to_string_lossy().eq_ignore_ascii_case("docker"))
        .unwrap_or(false);

    let raw: Vec<String> = env::args().skip(1).collect();
    if raw.is_empty() || raw[0] == "-h" || raw[0] == "--help" {
        if invoked_as_docker {
            process::exit(forward_oci(None, &["--help".to_string()]));
        }
        print_help();
        return;
    }

    let mut session: Option<String> = None;
    let mut idx = 0;
    while idx < raw.len() {
        if raw[idx] == "--session" && idx + 1 < raw.len() {
            session = Some(raw[idx + 1].clone());
            idx += 2;
        } else if let Some(val) = raw[idx].strip_prefix("--session=") {
            session = Some(val.to_string());
            idx += 1;
        } else {
            break;
        }
    }

    let args = &raw[idx..];
    if args.is_empty() {
        print_help();
        return;
    }

    match args[0].as_str() {
        "-v" | "--version" | "version" => {
            if invoked_as_docker {
                process::exit(forward_oci(session.as_deref(), args));
            }
            println!("wslc 版本: 2.4.0-oci (Rust 2024)");
            println!("默认容器镜像: {DEFAULT_BASE_IMAGE}");
            println!("底层引擎: WinTinyLinux (crosvm --release + WHPX + Podman/OCI)");
            let _ = forward_oci(session.as_deref(), &["version".to_string()]);
        }
        "settings" => {
            println!("默认会话: {}", session.as_deref().unwrap_or("默认分发 (Ubuntu 24.04)"));
            println!("默认基础镜像: {DEFAULT_BASE_IMAGE}");
            println!("OCI 运行时优先级: podman -> docker");
            println!("自动端口转发: 已启用 (127.0.0.1 + [::1])");
        }
        "session" => {
            process::exit(handle_session(&args[1..]));
        }
        "shell" => {
            let img = args
                .get(1)
                .map(|s| s.as_str())
                .unwrap_or(DEFAULT_BASE_IMAGE);
            let oci_args = vec![
                "run".to_string(),
                "--rm".to_string(),
                "-it".to_string(),
                img.to_string(),
                "bash".to_string(),
            ];
            process::exit(forward_oci(session.as_deref(), &oci_args));
        }
        "registry" => {
            // `wslc registry login` -> `podman login`
            if args.len() >= 2 {
                process::exit(forward_oci(session.as_deref(), &args[1..]));
            } else {
                eprintln!("用法: wslc registry <login|logout> [server]");
                process::exit(1);
            }
        }
        _ => {
            process::exit(forward_oci(session.as_deref(), args));
        }
    }
}
