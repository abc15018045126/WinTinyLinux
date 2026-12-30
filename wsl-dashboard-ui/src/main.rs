#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Standalone WSL Dashboard UI rewritten in pure safe Rust 2024 + `gpui-kit`
//! (`unsafe_code = "forbid"`), inspired by `wsl-dashboard-main`.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const API_ADDR: &str = "127.0.0.1:18787";

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Instances,
    Network,
    Settings,
}

#[derive(Clone, Debug, Default)]
struct DistroInfo {
    id: String,
    name: String,
    os_version: String,
    cpus: u64,
    memory_mb: u64,
    network_mode: String,
    running: bool,
}

#[derive(Clone, Debug, Default)]
struct WslSnapshot {
    daemon_online: bool,
    default_vm: String,
    crosvm_path: String,
    distros: Vec<DistroInfo>,
    tcp_ports: Vec<u16>,
    udp_ports: Vec<u16>,
}

fn bin_exe(name: &str) -> String {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let p = dir.join(name);
        if p.is_file() {
            return p.to_string_lossy().to_string();
        }
    }
    name.to_string()
}

fn ensure_daemon() {
    if let Ok(sock) = API_ADDR.parse()
        && TcpStream::connect_timeout(&sock, Duration::from_millis(200)).is_ok()
    {
        return;
    }
    let _ = Command::new(bin_exe("wintinyvm-ui.exe"))
        .arg("--daemon")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

fn http_req(method: &str, path: &str, body: &str) -> Option<String> {
    let sock = API_ADDR.parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&sock, Duration::from_millis(500)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let (_, resp_body) = text.split_once("\r\n\r\n")?;
    Some(resp_body.to_string())
}

fn fetch_snapshot() -> WslSnapshot {
    let mut snap = WslSnapshot::default();
    if let Some(body) = http_req("GET", "/api/vms", "")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
    {
        snap.daemon_online = true;
        snap.default_vm = v["default_vm"]
            .as_str()
            .unwrap_or("ubuntu-24-template")
            .to_string();
        snap.crosvm_path = v["crosvm_path"].as_str().unwrap_or("").to_string();
        if let Some(arr) = v["vms"].as_array() {
            for item in arr {
                snap.distros.push(DistroInfo {
                    id: item["id"].as_str().unwrap_or("").to_string(),
                    name: item["name"].as_str().unwrap_or("").to_string(),
                    os_version: item["os_version"].as_str().unwrap_or("").to_string(),
                    cpus: item["cpus"].as_u64().unwrap_or(2),
                    memory_mb: item["memory_mb"].as_u64().unwrap_or(2048),
                    network_mode: item["network_mode"].as_str().unwrap_or("").to_string(),
                    running: item["running"].as_bool().unwrap_or(false),
                });
            }
        }
    }
    if let Some(body) = http_req("GET", "/api/agent", "")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
    {
        if let Some(arr) = v["forwarded_ports"].as_array() {
            snap.tcp_ports = arr
                .iter()
                .filter_map(|x| x.as_u64().map(|p| p as u16))
                .collect();
        }
        if let Some(arr) = v["udp_forwarded_ports"].as_array() {
            snap.udp_ports = arr
                .iter()
                .filter_map(|x| x.as_u64().map(|p| p as u16))
                .collect();
        }
    }
    snap
}

fn spawn_terminal(distro_id: &str) {
    let wsl = bin_exe("wsl.exe");
    if Command::new("wt.exe")
        .args(["new-tab", &wsl, "-d", distro_id])
        .spawn()
        .is_err()
    {
        let _ = Command::new("powershell.exe")
            .args([
                "-NoExit",
                "-Command",
                &format!("& '{}' -d '{}'", wsl, distro_id),
            ])
            .spawn();
    }
}

fn open_explorer() {
    let _ = Command::new("explorer.exe")
        .arg("shell:::{7A6B2C3D-4E5F-4610-9123-456789ABCDEF}")
        .spawn();
}

fn run_wsl_bg(args: Vec<String>) {
    let wsl = bin_exe("wsl.exe");
    std::thread::spawn(move || {
        let _ = Command::new(wsl)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    });
}

struct WslDashboardApp {
    tab: NavTab,
    snap: Arc<Mutex<WslSnapshot>>,
    notice: Option<String>,
}

impl WslDashboardApp {
    fn new(cx: &mut Context<Self>) -> Self {
        ensure_daemon();
        let snap = Arc::new(Mutex::new(fetch_snapshot()));
        let poll_snap = Arc::clone(&snap);
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let s = Arc::clone(&poll_snap);
            std::thread::spawn(move || {
                let fresh = fetch_snapshot();
                if let Ok(mut g) = s.lock() {
                    *g = fresh;
                }
            });
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        })
        .detach();

        Self {
            tab: NavTab::Instances,
            snap,
            notice: None,
        }
    }

    fn trigger_refresh(&self) {
        let s = Arc::clone(&self.snap);
        std::thread::spawn(move || {
            let fresh = fetch_snapshot();
            if let Ok(mut g) = s.lock() {
                *g = fresh;
            }
        });
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(200.))
            .h_full()
            .bg(rgb(0xF3F4F6))
            .border_r_1()
            .border_color(rgb(0xE5E7EB))
            .p_3()
            .gap_2()
            .child(
                div()
                    .px_2()
                    .py_2()
                    .text_base()
                    .font_semibold()
                    .text_color(rgb(0x111827))
                    .child("WSL Dashboard"),
            )
            .child(
                Button::new("nav-inst")
                    .small()
                    .map(|b| if self.tab == NavTab::Instances { b.primary() } else { b.ghost() })
                    .label("分发实例")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Instances;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("nav-net")
                    .small()
                    .map(|b| if self.tab == NavTab::Network { b.primary() } else { b.ghost() })
                    .label("端口与网络")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Network;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("nav-set")
                    .small()
                    .map(|b| if self.tab == NavTab::Settings { b.primary() } else { b.ghost() })
                    .label("引擎与设置")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Settings;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("nav-exp")
                    .small()
                    .label("打开资源管理器")
                    .on_click(cx.listener(|_, _, _, _| {
                        open_explorer();
                    })),
            )
            .child(
                Button::new("nav-shut")
                    .small()
                    .danger()
                    .label("全部关机")
                    .on_click(cx.listener(|this, _, _, cx| {
                        run_wsl_bg(vec!["--shutdown".to_string()]);
                        this.notice = Some("已发送全部关机命令".to_string());
                        this.trigger_refresh();
                        cx.notify();
                    })),
            )
    }

    fn render_instances(&self, snap: &WslSnapshot, cx: &mut Context<Self>) -> impl IntoElement {
        let running = snap.distros.iter().filter(|d| d.running).count();
        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xl()
                                    .font_semibold()
                                    .text_color(rgb(0x111827))
                                    .child("Linux 分发实例"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x6B7280))
                                    .child(format!(
                                        "运行中 {running} / 共 {} 个 · 后台守护状态: {}",
                                        snap.distros.len(),
                                        if snap.daemon_online { "在线" } else { "启动中..." }
                                    )),
                            ),
                    )
                    .child(
                        Button::new("inst-ref")
                            .small()
                            .ghost()
                            .label("刷新")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_refresh();
                                cx.notify();
                            })),
                    ),
            )
            .when_some(self.notice.as_ref(), |el, msg| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(6.))
                        .bg(rgb(0xEFF6FF))
                        .border_1()
                        .border_color(rgb(0xBFDBFE))
                        .text_xs()
                        .text_color(rgb(0x1D4ED8))
                        .child(msg.clone()),
                )
            })
            .child(
                v_flex()
                    .flex_1()
                    .gap_3()
                    .children(snap.distros.iter().cloned().map(|d| {
                        let id = d.id.clone();
                        let is_def = snap.default_vm == id;
                        let is_run = d.running;
                        let id_tog = id.clone();
                        let id_term = id.clone();
                        let id_def = id.clone();
                        let id_trim = id.clone();
                        let mem = if d.memory_mb >= 1024 {
                            format!("{} GB", d.memory_mb / 1024)
                        } else {
                            format!("{} MB", d.memory_mb)
                        };

                        h_flex()
                            .w_full()
                            .p_4()
                            .rounded(px(8.))
                            .bg(rgb(0xFFFFFF))
                            .border_1()
                            .border_color(rgb(0xE5E7EB))
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .w(px(8.))
                                                    .h(px(8.))
                                                    .rounded_full()
                                                    .bg(if is_run {
                                                        rgb(0x10B981)
                                                    } else {
                                                        rgb(0x9CA3AF)
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .text_color(rgb(0x111827))
                                                    .child(d.name),
                                            )
                                            .when(is_def, |el| {
                                                el.child(
                                                    div()
                                                        .px_2()
                                                        .py(px(1.))
                                                        .rounded(px(4.))
                                                        .bg(rgb(0xDBEAFE))
                                                        .text_xs()
                                                        .text_color(rgb(0x1D4ED8))
                                                        .child("默认"),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(if is_run {
                                                        rgb(0xD1FAE5)
                                                    } else {
                                                        rgb(0xF3F4F6)
                                                    })
                                                    .text_xs()
                                                    .text_color(if is_run {
                                                        rgb(0x065F46)
                                                    } else {
                                                        rgb(0x4B5563)
                                                    })
                                                    .child(if is_run { "运行中" } else { "已停止" }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x6B7280))
                                            .child(format!(
                                                "{} · {} vCPU · {} · 网络: {}",
                                                d.os_version, d.cpus, mem, d.network_mode
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new(SharedString::from(format!("tog-{id}")))
                                            .small()
                                            .map(|b| if is_run { b.danger() } else { b.primary() })
                                            .label(if is_run { "停止" } else { "启动" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let path = format!(
                                                    "/api/vms/{id_tog}/{}",
                                                    if is_run { "stop" } else { "start" }
                                                );
                                                std::thread::spawn(move || {
                                                    let _ = http_req("POST", &path, "");
                                                });
                                                this.notice = Some(if is_run {
                                                    format!("正在停止 {id_tog}...")
                                                } else {
                                                    format!("正在启动 {id_tog}...")
                                                });
                                                this.trigger_refresh();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("term-{id}")))
                                            .small()
                                            .label("终端")
                                            .on_click(cx.listener(move |_, _, _, _| {
                                                spawn_terminal(&id_term);
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("def-{id}")))
                                            .small()
                                            .ghost()
                                            .label("设为默认")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                run_wsl_bg(vec!["-s".to_string(), id_def.clone()]);
                                                this.notice =
                                                    Some(format!("已将 {id_def} 设为默认分发"));
                                                this.trigger_refresh();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("trim-{id}")))
                                            .small()
                                            .ghost()
                                            .label("回收空间")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                run_wsl_bg(vec![
                                                    "--manage".to_string(),
                                                    id_trim.clone(),
                                                    "--compact".to_string(),
                                                ]);
                                                this.notice =
                                                    Some(format!("正在对 {id_trim} 执行 fstrim..."));
                                                cx.notify();
                                            })),
                                    ),
                            )
                    })),
            )
    }

    fn render_network(&self, snap: &WslSnapshot) -> impl IntoElement {
        let tcp = if snap.tcp_ports.is_empty() {
            "当前无转发端口".to_string()
        } else {
            snap.tcp_ports
                .iter()
                .map(|p| format!("127.0.0.1:{p} / [::1]:{p}"))
                .collect::<Vec<_>>()
                .join("  ·  ")
        };
        let udp = if snap.udp_ports.is_empty() {
            "当前无转发端口".to_string()
        } else {
            snap.udp_ports
                .iter()
                .map(|p| format!("127.0.0.1:{p}"))
                .collect::<Vec<_>>()
                .join("  ·  ")
        };
        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_4()
            .child(
                div()
                    .text_xl()
                    .font_semibold()
                    .text_color(rgb(0x111827))
                    .child("端口自动转发与网络互通"),
            )
            .child(
                v_flex()
                    .p_4()
                    .rounded(px(8.))
                    .bg(rgb(0xFFFFFF))
                    .border_1()
                    .border_color(rgb(0xE5E7EB))
                    .gap_2()
                    .child(div().text_sm().font_semibold().child("TCP 自动转发 (IPv4 + IPv6)"))
                    .child(div().text_xs().text_color(rgb(0x4B5563)).child(tcp))
                    .child(div().text_sm().font_semibold().pt_2().child("UDP 自动转发 (IPv4)"))
                    .child(div().text_xs().text_color(rgb(0x4B5563)).child(udp))
                    .child(
                        div()
                            .text_xs()
                            .pt_2()
                            .text_color(rgb(0x6B7280))
                            .child("DNS 隧道: 127.0.0.53:53 -> Windows 宿主机解析 · 9P 共享: /mnt/c -> C:\\"),
                    ),
            )
    }

    fn render_settings(&self, snap: &WslSnapshot) -> impl IntoElement {
        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_4()
            .child(
                div()
                    .text_xl()
                    .font_semibold()
                    .text_color(rgb(0x111827))
                    .child("引擎与路径信息"),
            )
            .child(
                v_flex()
                    .p_4()
                    .rounded(px(8.))
                    .bg(rgb(0xFFFFFF))
                    .border_1()
                    .border_color(rgb(0xE5E7EB))
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(0x374151))
                    .child(format!("默认分发 ID: {}", snap.default_vm))
                    .child(format!("crosvm 引擎: {}", snap.crosvm_path))
                    .child("后台控制 API: http://127.0.0.1:18787")
                    .child("WebDAV 文件入口: \\\\127.0.0.1@18790\\DavWWWRoot")
                    .child("安全约束: Rust 2024 + #![forbid(unsafe_code)]"),
            )
    }
}

impl Render for WslDashboardApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snap.lock().map(|g| g.clone()).unwrap_or_default();
        h_flex()
            .size_full()
            .bg(rgb(0xF8F9FA))
            .text_color(rgb(0x111827))
            .child(self.render_sidebar(cx))
            .child(match self.tab {
                NavTab::Instances => self.render_instances(&snap, cx).into_any_element(),
                NavTab::Network => self.render_network(&snap).into_any_element(),
                NavTab::Settings => self.render_settings(&snap).into_any_element(),
            })
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            let bounds = Bounds::centered(None, size(px(1020.), px(640.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("WSL Dashboard".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |_window, cx| cx.new(WslDashboardApp::new))
                .detach_and_log_err(cx);
        });
}
