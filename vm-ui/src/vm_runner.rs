use crate::vm_model::{VmConfig, VmState};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_CONSOLE_LINES: usize = 600;

pub struct VmRuntime {
    pub state: VmState,
    pub lines: VecDeque<String>,
    pub total_lines: usize,
    pub net_initialized: bool,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    pub pid: Option<u32>,
}

impl Default for VmRuntime {
    fn default() -> Self {
        Self {
            state: VmState::Stopped,
            lines: VecDeque::new(),
            total_lines: 0,
            net_initialized: false,
            child: None,
            stdin: None,
            pid: None,
        }
    }
}

impl VmRuntime {
    fn push_line(&mut self, line: String) {
        let clean = strip_ansi(&line);
        if self.lines.len() >= MAX_CONSOLE_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(clean);
        self.total_lines += 1;
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\r' || (c.is_control() && c != '\t') {
            // drop stray control chars
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Clone, Default)]
pub struct VmManager {
    runtimes: Arc<Mutex<HashMap<String, Arc<Mutex<VmRuntime>>>>>,
    pending_focus: Arc<Mutex<Option<String>>>,
}

impl VmManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request_focus(&self, vm_id: &str) {
        if let Ok(mut f) = self.pending_focus.lock() {
            *f = Some(vm_id.to_string());
        }
    }

    pub fn take_focus_request(&self) -> Option<String> {
        self.pending_focus.lock().ok().and_then(|mut f| f.take())
    }

    fn get_or_create(&self, vm_id: &str) -> Arc<Mutex<VmRuntime>> {
        let mut map = self.runtimes.lock().unwrap();
        map.entry(vm_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(VmRuntime::default())))
            .clone()
    }

    pub fn state(&self, vm_id: &str) -> VmState {
        let rt = self.get_or_create(vm_id);
        let mut guard = rt.lock().unwrap();
        if let Some(child) = guard.child.as_mut()
            && let Ok(Some(status)) = child.try_wait() {
                guard.child = None;
                guard.stdin = None;
                guard.pid = None;
                if status.success() {
                    guard.state = VmState::Stopped;
                    guard.push_line("[VM] 虚拟机已正常关机。".to_string());
                } else {
                    guard.state = VmState::Stopped;
                    guard.push_line(format!("[VM] 虚拟机进程已退出 (code: {:?})。", status.code()));
                }
            }
        guard.state.clone()
    }

    pub fn pid(&self, vm_id: &str) -> Option<u32> {
        let rt = self.get_or_create(vm_id);
        rt.lock().unwrap().pid
    }

    pub fn console_lines(&self, vm_id: &str) -> Vec<String> {
        let rt = self.get_or_create(vm_id);
        rt.lock().unwrap().lines.iter().cloned().collect()
    }

    pub fn clear_console(&self, vm_id: &str) {
        let rt = self.get_or_create(vm_id);
        rt.lock().unwrap().lines.clear();
    }

    pub fn start_vm(&self, crosvm_exe: &str, cfg: &VmConfig) -> Result<(), String> {
        if cfg.backend.eq_ignore_ascii_case("virtualbox")
            || cfg.os_family.eq_ignore_ascii_case("Windows")
        {
            return self.start_virtualbox_vm(cfg);
        }
        if !Path::new(crosvm_exe).is_file() {
            return Err(format!("找不到 crosvm.exe: {}", crosvm_exe));
        }
        if !Path::new(&cfg.kernel_path).is_file() {
            return Err(format!("找不到内核文件: {}", cfg.kernel_path));
        }

        let rt = self.get_or_create(&cfg.id);
        {
            let mut guard = rt.lock().unwrap();
            if guard.state.is_running() {
                return Ok(());
            }
            guard.lines.clear();
            guard.push_line(format!(
                "[WinTinyVM] 正在通过 WHPX 启动 {} ({} vCPU, {})...",
                cfg.name,
                cfg.cpus,
                cfg.memory_label()
            ));
        }

        let has_disk = !cfg.disk_path.trim().is_empty() && Path::new(&cfg.disk_path).is_file();
        let use_mp = has_disk || cfg.network_mode == "NAT" || cfg.enable_gpu || cfg.enable_audio;
        let mut cmd = Command::new(crosvm_exe);
        cmd.arg(if use_mp { "run-mp" } else { "run" })
            .arg("--hypervisor")
            .arg("whpx")
            .arg("--mem")
            .arg(cfg.memory_mb.to_string())
            .arg("--cpus")
            .arg(cfg.cpus.to_string());

        if !cfg.initrd_path.trim().is_empty() && Path::new(&cfg.initrd_path).is_file() {
            cmd.arg("--initrd").arg(&cfg.initrd_path);
        }

        if has_disk {
            cmd.arg("--block").arg(format!("path={}", cfg.disk_path));
        }

        if cfg.enable_gpu {
            cmd.arg("--gpu")
                .arg("backend=2d,displays=[[mode=windowed[1280,720]]]")
                .arg("--display-window-keyboard")
                .arg("--display-window-mouse");
        }
        // Note: on Windows `crosvm run-mp` with feature `audio` automatically creates
        // the WASAPI-backed vhost-user virtio-snd device via broker `start_up_snd()`.

        cmd.arg("--serial")
            .arg("type=stdout,hardware=serial,num=1,stdin=true,earlycon=true");

        for token in cfg.kernel_params.split_whitespace() {
            cmd.arg("--params").arg(token);
        }

        cmd.arg(&cfg.kernel_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|e| format!("启动 crosvm 失败: {}", e))?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        {
            let mut guard = rt.lock().unwrap();
            guard.child = Some(child);
            guard.stdin = stdin;
            guard.pid = Some(pid);
            guard.state = VmState::Running;
        }

        if let Some(out) = stdout {
            let rt_out = rt.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(out);
                let mut buf = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut buf) {
                    if n == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&buf)
                        .trim_end_matches(&['\r', '\n'][..])
                        .to_string();
                    buf.clear();
                    if let Ok(mut g) = rt_out.lock() {
                        g.push_line(text);
                    }
                }
            });
        }

        if let Some(err) = stderr {
            let rt_err = rt.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(err);
                let mut buf = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut buf) {
                    if n == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&buf)
                        .trim_end_matches(&['\r', '\n'][..])
                        .to_string();
                    buf.clear();
                    if !text.is_empty() && !text.contains("devices::virtio::input")
                        && let Ok(mut g) = rt_err.lock() {
                            g.push_line(format!("[crosvm] {}", text));
                        }
                }
            });
        }

        Ok(())
    }

    pub fn send_input(&self, vm_id: &str, command: &str) -> Result<(), String> {
        let rt = self.get_or_create(vm_id);
        let mut guard = rt.lock().unwrap();
        if let Some(stdin) = guard.stdin.as_mut() {
            let payload = format!("{}\n", command);
            stdin
                .write_all(payload.as_bytes())
                .and_then(|_| stdin.flush())
                .map_err(|e| format!("写入串口失败: {}", e))?;
            guard.push_line(format!("~ # {}", command));
            Ok(())
        } else {
            Err("虚拟机未在运行".to_string())
        }
    }

    fn start_virtualbox_vm(&self, cfg: &VmConfig) -> Result<(), String> {
        let Some(vbox) = crate::vm_model::detect_vboxmanage_exe() else {
            return Err(
                "未检测到 VirtualBox，请先安装 VirtualBox（例如: winget install Oracle.VirtualBox）"
                    .to_string(),
            );
        };
        let rt = self.get_or_create(&cfg.id);
        {
            let mut guard = rt.lock().unwrap();
            if guard.state.is_running() {
                return Ok(());
            }
            guard.lines.clear();
            guard.push_line(format!(
                "[VirtualBox] 正在启动 {} ({} vCPU, {})...",
                cfg.name,
                cfg.cpus,
                cfg.memory_label()
            ));
        }

        // Register VM in VirtualBox if not already present
        let exists = Command::new(&vbox)
            .args(["showvminfo", &cfg.id])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        if !exists {
            let ostype = if cfg.os_version.contains("11") {
                "Windows11_64"
            } else {
                "Windows10_64"
            };
            let out = Command::new(&vbox)
                .args(["createvm", "--name", &cfg.id, "--ostype", ostype, "--register"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("VBoxManage createvm 失败: {e}"))?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            let _ = Command::new(&vbox)
                .args([
                    "modifyvm",
                    &cfg.id,
                    "--memory",
                    &cfg.memory_mb.max(2048).to_string(),
                    "--cpus",
                    &cfg.cpus.max(2).to_string(),
                    "--firmware",
                    "efi",
                    "--vram",
                    "128",
                    "--graphicscontroller",
                    "vboxsvga",
                    "--nic1",
                    "nat",
                    "--audio-out",
                    "on",
                    "--clipboard-mode",
                    "bidirectional",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            let _ = Command::new(&vbox)
                .args([
                    "storagectl",
                    &cfg.id,
                    "--name",
                    "SATA",
                    "--add",
                    "sata",
                    "--controller",
                    "IntelAhci",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            if !cfg.disk_path.trim().is_empty() {
                if !Path::new(&cfg.disk_path).is_file() {
                    let _ = Command::new(&vbox)
                        .args([
                            "createmedium",
                            "disk",
                            "--filename",
                            &cfg.disk_path,
                            "--size",
                            "40960",
                        ])
                        .creation_flags(CREATE_NO_WINDOW)
                        .status();
                }
                let _ = Command::new(&vbox)
                    .args([
                        "storageattach",
                        &cfg.id,
                        "--storagectl",
                        "SATA",
                        "--port",
                        "0",
                        "--device",
                        "0",
                        "--type",
                        "hdd",
                        "--medium",
                        &cfg.disk_path,
                    ])
                    .creation_flags(CREATE_NO_WINDOW)
                    .status();
            }
            if !cfg.iso_path.trim().is_empty() && Path::new(&cfg.iso_path).is_file() {
                let _ = Command::new(&vbox)
                    .args([
                        "storageattach",
                        &cfg.id,
                        "--storagectl",
                        "SATA",
                        "--port",
                        "1",
                        "--device",
                        "0",
                        "--type",
                        "dvddrive",
                        "--medium",
                        &cfg.iso_path,
                    ])
                    .creation_flags(CREATE_NO_WINDOW)
                    .status();
            }
        }

        let start_out = Command::new(&vbox)
            .args(["startvm", &cfg.id, "--type", "gui"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("VBoxManage startvm 失败: {e}"))?;
        if !start_out.status.success() {
            return Err(String::from_utf8_lossy(&start_out.stderr).trim().to_string());
        }
        {
            let mut guard = rt.lock().unwrap();
            guard.state = VmState::Running;
            guard.push_line(format!(
                "[VirtualBox] {} 已启动（独立 GUI 桌面窗口已打开）。",
                cfg.name
            ));
        }
        Ok(())
    }

    pub fn stop_vm(&self, vm_id: &str) {
        if let Some(vbox) = crate::vm_model::detect_vboxmanage_exe() {
            let _ = Command::new(&vbox)
                .args(["controlvm", vm_id, "poweroff"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        let rt = self.get_or_create(vm_id);
        let mut guard = rt.lock().unwrap();
        guard.stdin = None;
        if let Some(mut child) = guard.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        guard.pid = None;
        guard.net_initialized = false;
        guard.state = VmState::Stopped;
        guard.push_line("[WinTinyVM] 已强制关闭虚拟机电源。".to_string());
    }

    pub fn run_command_sync(
        &self,
        crosvm_exe: &str,
        cfg: &VmConfig,
        command: &str,
        timeout_secs: u64,
    ) -> Result<(i32, String), String> {
        let was_running = self.state(&cfg.id).is_running();
        if !was_running {
            self.start_vm(crosvm_exe, cfg)?;
            // Wait up to 35s for guest shell prompt to be ready
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(35);
            while std::time::Instant::now() < deadline {
                if !self.state(&cfg.id).is_running() {
                    return Err("虚拟机启动失败或提前退出".to_string());
                }
                let ready = {
                    let rt = self.get_or_create(&cfg.id);
                    let g = rt.lock().unwrap();
                    g.lines.iter().any(|l| {
                        l.contains("no job control in this shell")
                            || l.contains("Run /bin/sh as init process")
                            || l.contains("(automatic login)")
                            || l.contains("root@")
                            || l.contains("~ #")
                    })
                };
                if ready {
                    thread::sleep(std::time::Duration::from_millis(400));
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(150));
            }
        }

        // One-time NAT network setup on first command if NAT enabled
        let need_net = cfg.network_mode == "NAT" && {
            let rt = self.get_or_create(&cfg.id);
            let mut g = rt.lock().unwrap();
            if !g.net_initialized {
                g.net_initialized = true;
                true
            } else {
                false
            }
        };
        if need_net {
            let mut net_init = "mount -t proc proc /proc 2>/dev/null; mount -t sysfs sys /sys 2>/dev/null; ip link set lo up 2>/dev/null; mkdir -p /dev/shm 2>/dev/null; mountpoint -q /dev/shm 2>/dev/null || mount -t tmpfs tmpfs /dev/shm 2>/dev/null; IF=$(ls /sys/class/net 2>/dev/null | grep -v lo | head -n1); if [ -n \"$IF\" ] && ! ip -4 addr show $IF 2>/dev/null | grep -q 'inet '; then ip link set $IF up 2>/dev/null; ip addr add 10.0.2.15/24 dev $IF 2>/dev/null; ip route add default via 10.0.2.2 2>/dev/null; fi; [ -s /etc/resolv.conf ] || printf 'nameserver 223.5.5.5\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf".to_string();
            if cfg.enable_shared_fs {
                net_init.push_str("; mkdir -p /mnt/c 2>/dev/null; mountpoint -q /mnt/c 2>/dev/null || mount -t 9p -o trans=tcp,port=5640,version=9p2000.L,aname=C,msize=65536 10.0.2.2 /mnt/c 2>/dev/null");
            }
            let _ = self.send_input(&cfg.id, &net_init);
            thread::sleep(std::time::Duration::from_millis(700));
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(123456);
        let begin_mark = format!("__WTL_B_{}__", nonce);
        let end_prefix = format!("__WTL_E_{}__:", nonce);

        let rt = self.get_or_create(&cfg.id);
        let start_total = rt.lock().unwrap().total_lines;

        let wrapped = format!(
            "echo {}; {}; echo {}$?",
            begin_mark, command, end_prefix
        );
        self.send_input(&cfg.id, &wrapped)?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        while std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(80));
            let snapshot: Vec<String> = {
                let g = rt.lock().unwrap();
                let new_count = g.total_lines.saturating_sub(start_total);
                let skip = g.lines.len().saturating_sub(new_count);
                g.lines.iter().skip(skip).cloned().collect()
            };

            let mut capturing = false;
            let mut captured = Vec::new();
            for line in &snapshot {
                let trimmed = line.trim();
                // Skip echoed command line itself
                if trimmed.contains(&begin_mark) && trimmed.contains(&end_prefix) {
                    continue;
                }
                if trimmed == begin_mark {
                    capturing = true;
                    continue;
                }
                if capturing {
                    if let Some(code_str) = trimmed.strip_prefix(&end_prefix) {
                        let code = code_str.trim().parse::<i32>().unwrap_or(0);
                        return Ok((code, captured.join("\n")));
                    }
                    if !trimmed.starts_with("[crosvm] ") {
                        captured.push(line.clone());
                    }
                }
            }
        }
        Err(format!("命令执行超时 ({}s)", timeout_secs))
    }

    pub fn stop_all(&self) {
        let ids: Vec<String> = self.runtimes.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.stop_vm(&id);
        }
    }

    pub fn running_count(&self) -> usize {
        let map = self.runtimes.lock().unwrap();
        map.values()
            .filter(|rt| rt.lock().map(|g| g.state.is_running()).unwrap_or(false))
            .count()
    }
}
