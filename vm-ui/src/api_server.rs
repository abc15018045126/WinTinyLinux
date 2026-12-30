use crate::agent_hub::AgentHub;
use crate::backend::FullStateSnapshot;
use crate::vm_model::{AppStore, VmConfig, workspace_root};
use crate::vm_runner::VmManager;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

pub const API_ADDR: &str = "127.0.0.1:18787";

pub fn spawn_api_server(
    store: Arc<Mutex<AppStore>>,
    manager: VmManager,
    active_vm: Arc<Mutex<Option<String>>>,
    hub: AgentHub,
) {
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(API_ADDR) else {
            return;
        };
        for stream in listener.incoming().flatten() {
            let store = Arc::clone(&store);
            let manager = manager.clone();
            let active_vm = Arc::clone(&active_vm);
            let hub = hub.clone();
            thread::spawn(move || handle_client(stream, store, manager, active_vm, hub));
        }
    });
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 65536 {
            return None;
        }
    }

    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut content_len: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Some((method, path, body))
}

fn web_dist_dir() -> PathBuf {
    workspace_root().join("vm-ui\\web_dist")
}

fn handle_client(
    mut stream: TcpStream,
    store: Arc<Mutex<AppStore>>,
    manager: VmManager,
    active_vm: Arc<Mutex<Option<String>>>,
    hub: AgentHub,
) {
    let Some((method, raw_path, body_bytes)) = read_http_request(&mut stream) else {
        return;
    };
    let path = raw_path.split('?').next().unwrap_or("/");
    let body = String::from_utf8_lossy(&body_bytes).trim().to_string();

    let (status, content_type, resp_bytes) =
        route(&method, path, &body, &store, &manager, &active_vm, &hub);

    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&resp_bytes);
}

fn route(
    method: &str,
    path: &str,
    body: &str,
    store: &Arc<Mutex<AppStore>>,
    manager: &VmManager,
    active_vm: &Arc<Mutex<Option<String>>>,
    hub: &AgentHub,
) -> (&'static str, &'static str, Vec<u8>) {
    if method == "OPTIONS" {
        return ("204 No Content", "text/plain", Vec::new());
    }

    // Serve identical GPUI-Kit Wasm web UI at / and /pkg/*
    if method == "GET" && (path == "/" || path == "/index.html") {
        let idx = web_dist_dir().join("index.html");
        if let Ok(bytes) = std::fs::read(&idx) {
            return ("200 OK", "text/html; charset=utf-8", bytes);
        }
    }
    if method == "GET" && path == "/font.ttf"
        && let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf")
            .or_else(|_| std::fs::read(r"C:\Windows\Fonts\arial.ttf"))
        {
            return ("200 OK", "font/ttf", bytes);
        }
    if method == "GET" && path == "/font_cjk.ttf"
        && let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\simhei.ttf") {
            return ("200 OK", "font/ttf", bytes);
        }
    if method == "GET" && !path.starts_with("/api/") {
        let rel = path.trim_start_matches('/');
        if !rel.contains("..") && !rel.is_empty() {
            let file_path = web_dist_dir().join(rel);
            if let Ok(bytes) = std::fs::read(&file_path) {
                let mime = if rel.ends_with(".wasm") {
                    "application/wasm"
                } else if rel.ends_with(".js") {
                    "application/javascript; charset=utf-8"
                } else if rel.ends_with(".css") {
                    "text/css; charset=utf-8"
                } else {
                    "application/octet-stream"
                };
                return ("200 OK", mime, bytes);
            }
        }
    }

    // Full state snapshot for GPUI-Kit Wasm frontend
    if method == "GET" && path == "/api/state" {
        let s = store.lock().unwrap();
        let mut states = HashMap::new();
        let mut pids = HashMap::new();
        let mut consoles = HashMap::new();
        for vm in &s.vms {
            states.insert(vm.id.clone(), manager.state(&vm.id));
            pids.insert(vm.id.clone(), manager.pid(&vm.id));
            consoles.insert(vm.id.clone(), manager.console_lines(&vm.id));
        }
        let snap = FullStateSnapshot {
            crosvm_path: s.crosvm_path.clone(),
            vms: s.vms.clone(),
            states,
            pids,
            consoles,
            active_vm: active_vm.lock().unwrap().clone(),
        };
        return (
            "200 OK",
            "application/json; charset=utf-8",
            serde_json::to_vec(&snap).unwrap_or_default(),
        );
    }

    // AI Text View: exact plain-text mirror of the Workstation UI
    if method == "GET" && path == "/api/ui" {
        let s = store.lock().unwrap();
        let cur = active_vm.lock().unwrap().clone();
        let mut out = String::new();
        out.push_str("# WinTinyVM Workstation (crosvm + WHPX)\n\n");
        out.push_str("## 库 (My Computer)\n");
        for vm in &s.vms {
            let st = manager.state(&vm.id);
            let mark = if cur.as_deref() == Some(&vm.id) {
                ">"
            } else {
                "-"
            };
            let dot = if st.is_running() { "[运行中]" } else { "[已关机]" };
            out.push_str(&format!(
                "{} {} ({}) {} | {} | {} vCPU\n",
                mark,
                vm.name,
                vm.id,
                dot,
                vm.memory_label(),
                vm.cpus
            ));
        }
        if let Some(vm) = cur
            .as_deref()
            .and_then(|id| s.vms.iter().find(|v| v.id == id))
            .or_else(|| s.vms.first())
        {
            let st = manager.state(&vm.id);
            out.push_str(&format!("\n## 当前选中虚拟机: {} ({})\n", vm.name, vm.id));
            out.push_str(&format!("- 状态: {}\n", st.label()));
            out.push_str(&format!("- 内存: {}\n", vm.memory_label()));
            out.push_str(&format!("- 处理器: {} 核\n", vm.cpus));
            out.push_str(&format!("- 硬盘 (VirtIO): {}\n", vm.disk_label()));
            out.push_str(&format!("- 网络适配器: {}\n", vm.network_mode));
            out.push_str(&format!("- 启动参数: {}\n", vm.kernel_params));
            out.push_str("\n## 实时控制台 (最近 30 行)\n```text\n");
            let lines = manager.console_lines(&vm.id);
            let start = lines.len().saturating_sub(30);
            for l in &lines[start..] {
                out.push_str(l);
                out.push('\n');
            }
            out.push_str("```\n\n## 可用控制 API\n");
            out.push_str(&format!("- 启动: POST /api/vms/{}/start\n", vm.id));
            out.push_str(&format!("- 关机: POST /api/vms/{}/stop\n", vm.id));
            out.push_str(&format!(
                "- 执行命令: POST /api/vms/{}/exec (body=命令文本)\n",
                vm.id
            ));
            out.push_str(&format!("- 查看全部日志: GET /api/vms/{}/console\n", vm.id));
        }
        return ("200 OK", "text/plain; charset=utf-8", out.into_bytes());
    }

    if method == "POST" && path == "/api/daemon/shutdown" {
        let mgr = manager.clone();
        thread::spawn(move || {
            mgr.stop_all();
            thread::sleep(std::time::Duration::from_millis(150));
            std::process::exit(0);
        });
        return (
            "200 OK",
            "application/json; charset=utf-8",
            br#"{"ok":true}"#.to_vec(),
        );
    }

    if method == "GET" && path == "/api/agent" {
        let payload = serde_json::json!({
            "ubuntu_connected": hub.is_connected("ubuntu-24-template"),
            "connected_vms": hub.connected_vms(),
            "forwarded_ports": hub.active_forwards(),
            "udp_forwarded_ports": hub.active_udp_forwards(),
        });
        return (
            "200 OK",
            "application/json; charset=utf-8",
            serde_json::to_vec_pretty(&payload).unwrap_or_default(),
        );
    }

    if method == "GET" && path == "/api/vms" {
        let s = store.lock().unwrap();
        let default_vm = s
            .default_vm
            .clone()
            .unwrap_or_else(|| "ubuntu-24-template".to_string());
        let items: Vec<serde_json::Value> = s
            .vms
            .iter()
            .map(|vm| {
                let st = manager.state(&vm.id);
                serde_json::json!({
                    "id": vm.id,
                    "name": vm.name,
                    "os_version": vm.os_version,
                    "memory_mb": vm.memory_mb,
                    "cpus": vm.cpus,
                    "disk_path": vm.disk_path,
                    "default_user": vm.default_user,
                    "network_mode": vm.network_mode,
                    "state": st.label(),
                    "running": st.is_running(),
                    "pid": manager.pid(&vm.id),
                })
            })
            .collect();
        let payload = serde_json::json!({
            "engine": "crosvm + WHPX",
            "crosvm_path": s.crosvm_path,
            "default_vm": default_vm,
            "vms": items,
        });
        return (
            "200 OK",
            "application/json; charset=utf-8",
            serde_json::to_vec_pretty(&payload).unwrap_or_default(),
        );
    }

    if method == "POST" && path == "/api/vms/default" {
        let vm_id = body.trim().to_string();
        let mut s = store.lock().unwrap();
        if s.vms.iter().any(|v| v.id == vm_id) {
            s.default_vm = Some(vm_id);
            let _ = s.save();
            return (
                "200 OK",
                "application/json; charset=utf-8",
                br#"{"ok":true}"#.to_vec(),
            );
        }
        return (
            "404 Not Found",
            "application/json; charset=utf-8",
            br#"{"ok":false,"error":"vm not found"}"#.to_vec(),
        );
    }

    if method == "POST" && path == "/api/vms/save" {
        #[derive(serde::Deserialize)]
        struct SaveReq {
            crosvm_path: Option<String>,
            vm: VmConfig,
        }
        if let Ok(req) = serde_json::from_str::<SaveReq>(body) {
            let mut s = store.lock().unwrap();
            if let Some(p) = req.crosvm_path
                && !p.is_empty() {
                    s.crosvm_path = p;
                }
            if let Some(existing) = s.vms.iter_mut().find(|v| v.id == req.vm.id) {
                *existing = req.vm;
            } else {
                s.vms.push(req.vm);
            }
            let _ = s.save();
            return (
                "200 OK",
                "application/json; charset=utf-8",
                br#"{"ok":true}"#.to_vec(),
            );
        }
        return (
            "400 Bad Request",
            "application/json; charset=utf-8",
            br#"{"ok":false,"error":"invalid json"}"#.to_vec(),
        );
    }

    let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
    if segs.len() == 4 && segs[0] == "api" && segs[1] == "vms" {
        let vm_id = segs[2];
        let action = segs[3];
        match (method, action) {
            ("GET", "console") => {
                let text = manager.console_lines(vm_id).join("\n");
                return ("200 OK", "text/plain; charset=utf-8", text.into_bytes());
            }
            ("POST", "start") => {
                let (exe, vm_opt) = {
                    let s = store.lock().unwrap();
                    (
                        s.crosvm_path.clone(),
                        s.vms.iter().find(|v| v.id == vm_id).cloned(),
                    )
                };
                if let Some(vm) = vm_opt {
                    match manager.start_vm(&exe, &vm) {
                        Ok(()) => {
                            manager.request_focus(vm_id);
                            *active_vm.lock().unwrap() = Some(vm_id.to_string());
                            return (
                                "200 OK",
                                "application/json; charset=utf-8",
                                br#"{"ok":true,"action":"started"}"#.to_vec(),
                            );
                        }
                        Err(e) => {
                            return (
                                "500 Internal Server Error",
                                "application/json; charset=utf-8",
                                serde_json::json!({"ok": false, "error": e})
                                    .to_string()
                                    .into_bytes(),
                            );
                        }
                    }
                }
                return (
                    "404 Not Found",
                    "application/json; charset=utf-8",
                    br#"{"ok":false,"error":"vm not found"}"#.to_vec(),
                );
            }
            ("POST", "stop") => {
                manager.stop_vm(vm_id);
                return (
                    "200 OK",
                    "application/json; charset=utf-8",
                    br#"{"ok":true,"action":"stopped"}"#.to_vec(),
                );
            }
            ("POST", "clear") => {
                manager.clear_console(vm_id);
                return (
                    "200 OK",
                    "application/json; charset=utf-8",
                    br#"{"ok":true}"#.to_vec(),
                );
            }
            ("POST", "delete") => {
                manager.stop_vm(vm_id);
                let mut s = store.lock().unwrap();
                s.vms.retain(|v| v.id != vm_id);
                let _ = s.save();
                return (
                    "200 OK",
                    "application/json; charset=utf-8",
                    br#"{"ok":true}"#.to_vec(),
                );
            }
            ("POST", "run") => {
                if body.is_empty() {
                    return (
                        "400 Bad Request",
                        "application/json; charset=utf-8",
                        br#"{"ok":false,"error":"empty command"}"#.to_vec(),
                    );
                }
                let (exe, vm_opt) = {
                    let s = store.lock().unwrap();
                    (
                        s.crosvm_path.clone(),
                        s.vms.iter().find(|v| v.id == vm_id).cloned(),
                    )
                };
                if let Some(vm) = vm_opt {
                    manager.request_focus(vm_id);
                    *active_vm.lock().unwrap() = Some(vm_id.to_string());

                    // Fast path: if VM is stopped and has a disk (e.g. Ubuntu), boot it and give wtl-agent a chance to connect
                    if !manager.state(vm_id).is_running() && !vm.disk_path.trim().is_empty()
                        && let Ok(()) = manager.start_vm(&exe, &vm) {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(12);
                            while std::time::Instant::now() < deadline {
                                if hub.is_connected(vm_id) {
                                    break;
                                }
                                if !manager.state(vm_id).is_running() {
                                    break;
                                }
                                thread::sleep(std::time::Duration::from_millis(100));
                            }
                        }

                    // Prefer concurrent, streaming-clean wtl-agent channel when connected
                    if hub.is_connected(vm_id) {
                        match hub.exec(vm_id, "", body, &[], 300) {
                            Ok(res) => {
                                let payload = serde_json::json!({
                                    "ok": true,
                                    "exit_code": res.exit_code,
                                    "output": res.stdout,
                                    "stderr": res.stderr,
                                    "via": "agent",
                                });
                                return (
                                    "200 OK",
                                    "application/json; charset=utf-8",
                                    serde_json::to_vec(&payload).unwrap_or_default(),
                                );
                            }
                            Err(e) => {
                                return (
                                    "500 Internal Server Error",
                                    "application/json; charset=utf-8",
                                    serde_json::json!({"ok": false, "error": e})
                                        .to_string()
                                        .into_bytes(),
                                );
                            }
                        }
                    }

                    match manager.run_command_sync(&exe, &vm, body, 300) {
                        Ok((exit_code, output)) => {
                            let payload = serde_json::json!({
                                "ok": true,
                                "exit_code": exit_code,
                                "output": output,
                            });
                            return (
                                "200 OK",
                                "application/json; charset=utf-8",
                                serde_json::to_vec(&payload).unwrap_or_default(),
                            );
                        }
                        Err(e) => {
                            return (
                                "500 Internal Server Error",
                                "application/json; charset=utf-8",
                                serde_json::json!({"ok": false, "error": e})
                                    .to_string()
                                    .into_bytes(),
                            );
                        }
                    }
                }
                return (
                    "404 Not Found",
                    "application/json; charset=utf-8",
                    br#"{"ok":false,"error":"vm not found"}"#.to_vec(),
                );
            }
            ("POST", "exec") => {
                if body.is_empty() {
                    return (
                        "400 Bad Request",
                        "application/json; charset=utf-8",
                        br#"{"ok":false,"error":"empty command"}"#.to_vec(),
                    );
                }
                match manager.send_input(vm_id, body) {
                    Ok(()) => {
                        manager.request_focus(vm_id);
                        *active_vm.lock().unwrap() = Some(vm_id.to_string());
                        return (
                            "200 OK",
                            "application/json; charset=utf-8",
                            br#"{"ok":true,"sent":true}"#.to_vec(),
                        );
                    }
                    Err(e) => {
                        return (
                            "400 Bad Request",
                            "application/json; charset=utf-8",
                            serde_json::json!({"ok": false, "error": e})
                                .to_string()
                                .into_bytes(),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    (
        "404 Not Found",
        "application/json; charset=utf-8",
        br#"{"ok":false,"endpoints":["GET /","GET /api/ui","GET /api/vms","GET /api/state","GET /api/vms/:id/console","POST /api/vms/:id/start","POST /api/vms/:id/stop","POST /api/vms/:id/exec"]}"#.to_vec(),
    )
}
