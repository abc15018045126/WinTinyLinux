#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Ultra-lightweight 100% safe Rust 2024 Windows System Tray controller (`unsafe_code = "forbid"`).
//!
//! Displays a clear Penguin icon in the Windows taskbar notification area so the Linux/Docker
//! background daemon is never hidden — right-click to open WSL Dashboard, Docker Desktop,
//! VM Workstation, Explorer `Linux`, stop all VMs, or completely exit the daemon.

use std::io::Write;
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::Duration;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn build_penguin_icon() -> Icon {
    const W: u32 = 32;
    const H: u32 = 32;
    let mut rgba = vec![0u8; (W * H * 4) as usize];

    let set_px = |buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
        if (0..32).contains(&x) && (0..32).contains(&y) {
            let idx = ((y as u32 * W + x as u32) * 4) as usize;
            buf[idx] = r;
            buf[idx + 1] = g;
            buf[idx + 2] = b;
            buf[idx + 3] = a;
        }
    };

    for y in 0..32i32 {
        for x in 0..32i32 {
            let dx = x as f32 - 15.5;
            let head_d = (dx * dx + (y as f32 - 9.0).powi(2)).sqrt();
            let body_d = ((dx / 9.5).powi(2) + ((y as f32 - 19.5) / 10.5).powi(2)).sqrt();
            let belly_d = ((dx / 6.2).powi(2) + ((y as f32 - 20.5) / 7.5).powi(2)).sqrt();
            if head_d <= 6.8 || body_d <= 1.0 {
                set_px(&mut rgba, x, y, 28, 34, 45, 255);
            }
            if belly_d <= 1.0 {
                set_px(&mut rgba, x, y, 245, 248, 252, 255);
            }
        }
    }
    for (ex, ey) in [(13, 8), (18, 8)] {
        for dy in -1..=1 {
            for dx in -1..=1 {
                set_px(&mut rgba, ex + dx, ey + dy, 255, 255, 255, 255);
            }
        }
        set_px(&mut rgba, ex, ey, 15, 23, 42, 255);
    }
    for y in 10..=12 {
        let half = 13 - y;
        for x in (15 - half)..=(16 + half) {
            set_px(&mut rgba, x, y, 245, 158, 11, 255);
        }
    }
    for y in 28..=30 {
        for x in 8..=13 {
            set_px(&mut rgba, x, y, 245, 158, 11, 255);
        }
        for x in 18..=23 {
            set_px(&mut rgba, x, y, 245, 158, 11, 255);
        }
    }
    Icon::from_rgba(rgba, W, H).expect("valid 32x32 RGBA tray icon")
}

fn spawn_sibling(name: &str, args: &[&str], hidden: bool) {
    let target = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(name)))
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let mut cmd = Command::new(target);
    cmd.args(args);
    if hidden {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd.spawn();
}

fn request_daemon_shutdown() {
    if let Ok(sock) = "127.0.0.1:18787".parse()
        && let Ok(mut s) = TcpStream::connect_timeout(&sock, Duration::from_millis(500))
    {
        let _ = s.write_all(
            b"POST /api/daemon/shutdown HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
}

fn main() {
    // Single-instance guard via local TCP port 18791
    let Ok(_single_lock) = std::net::TcpListener::bind("127.0.0.1:18791") else {
        return;
    };

    let event_loop = EventLoopBuilder::new().build();

    let menu = Menu::new();
    let item_wsl = MenuItem::new("打开 WSL Dashboard", true, None);
    let item_docker = MenuItem::new("打开 Docker Desktop", true, None);
    let item_vm = MenuItem::new("打开虚拟机 Workstation", true, None);
    let item_explorer = MenuItem::new("打开资源管理器 Linux", true, None);
    let item_stop_vms = MenuItem::new("关闭所有虚拟机 (释放内存)", true, None);
    let item_quit = MenuItem::new("彻底退出 Linux/Docker 后台服务", true, None);

    let _ = menu.append(&item_wsl);
    let _ = menu.append(&item_docker);
    let _ = menu.append(&item_vm);
    let _ = menu.append(&item_explorer);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_stop_vms);
    let _ = menu.append(&item_quit);

    let _tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Linux / Docker 子系统 (WHPX) · 右键管理与彻底退出")
        .with_icon(build_penguin_icon())
        .build()
        .ok();

    let id_wsl = item_wsl.id().clone();
    let id_docker = item_docker.id().clone();
    let id_vm = item_vm.id().clone();
    let id_explorer = item_explorer.id().clone();
    let id_stop_vms = item_stop_vms.id().clone();
    let id_quit = item_quit.id().clone();
    let menu_rx = MenuEvent::receiver();

    event_loop.run(move |_event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        while let Ok(ev) = menu_rx.try_recv() {
            if ev.id == id_wsl {
                spawn_sibling("wsl-dashboard.exe", &[], false);
            } else if ev.id == id_docker {
                spawn_sibling("docker-desktop.exe", &[], false);
            } else if ev.id == id_vm {
                spawn_sibling("wintinyvm-ui.exe", &[], false);
            } else if ev.id == id_explorer {
                let _ = Command::new("explorer.exe")
                    .arg("shell:::{7A6B2C3D-4E5F-4610-9123-456789ABCDEF}")
                    .spawn();
            } else if ev.id == id_stop_vms {
                spawn_sibling("wsl.exe", &["--shutdown"], true);
            } else if ev.id == id_quit {
                request_daemon_shutdown();
                *control_flow = ControlFlow::Exit;
            }
        }
    });
}
