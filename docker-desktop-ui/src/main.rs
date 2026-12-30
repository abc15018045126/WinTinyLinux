#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Docker Desktop for Windows UI rewritten in pure safe Rust 2024 + `gpui-kit`
//! (`unsafe_code = "forbid"`), backed by our Linux VM's Docker-compatible REST API
//! (`127.0.0.1:2375` + `\\.\pipe\docker_engine`).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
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
const DOCKER_API: &str = "127.0.0.1:2375";
const DEFAULT_IMAGE: &str = "debian:bookworm-slim";

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Containers,
    Images,
    Volumes,
    Networks,
    Engine,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailTab {
    Logs,
    Inspect,
    Stats,
}

#[derive(Clone, Debug, Default)]
struct ContainerItem {
    id: String,
    short_id: String,
    name: String,
    image: String,
    state: String,
    status: String,
    ports: String,
}

#[derive(Clone, Debug, Default)]
struct ImageItem {
    id: String,
    short_id: String,
    repo_tag: String,
    size_mb: u64,
}

#[derive(Clone, Debug, Default)]
struct VolumeItem {
    name: String,
    driver: String,
    mountpoint: String,
}

#[derive(Clone, Debug, Default)]
struct NetworkItem {
    id: String,
    short_id: String,
    name: String,
    driver: String,
    scope: String,
    subnet: String,
}

#[derive(Clone, Debug, Default)]
struct DockerSnap {
    online: bool,
    api_version: String,
    containers: Vec<ContainerItem>,
    images: Vec<ImageItem>,
    volumes: Vec<VolumeItem>,
    networks: Vec<NetworkItem>,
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

fn decode_chunked(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') || trimmed.starts_with('{') || trimmed == "OK" {
        return trimmed.to_string();
    }
    let mut out = String::new();
    let mut rest = raw;
    while let Some((len_hex, after)) = rest.split_once("\r\n") {
        let Ok(len) = usize::from_str_radix(len_hex.trim(), 16) else {
            return trimmed.to_string();
        };
        if len == 0 {
            break;
        }
        if after.len() < len {
            out.push_str(after);
            break;
        }
        out.push_str(&after[..len]);
        rest = after[len..].strip_prefix("\r\n").unwrap_or(&after[len..]);
    }
    if out.is_empty() {
        trimmed.to_string()
    } else {
        out
    }
}

fn docker_http_req(method: &str, path: &str, body: Option<&str>) -> Option<String> {
    let sock = DOCKER_API.parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&sock, Duration::from_millis(500)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let payload = body.unwrap_or("");
    let content_hdr = if body.is_some() {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        )
    } else {
        String::new()
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{content_hdr}Connection: close\r\n\r\n{payload}"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let (_, resp_body) = text.split_once("\r\n\r\n")?;
    Some(decode_chunked(resp_body))
}

fn docker_http(method: &str, path: &str) -> Option<String> {
    docker_http_req(method, path, None)
}

fn fetch_snap() -> DockerSnap {
    let online = docker_http("GET", "/_ping")
        .as_deref()
        .map(|s| s.trim() == "OK")
        .unwrap_or(false);
    let mut snap = DockerSnap {
        online,
        api_version: "1.41".to_string(),
        ..Default::default()
    };
    if !snap.online {
        return snap;
    }

    if let Some(body) = docker_http("GET", "/version")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
        && let Some(ver) = v["ApiVersion"].as_str()
    {
        snap.api_version = ver.to_string();
    }

    if let Some(body) = docker_http("GET", "/containers/json?all=true")
        && let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&body)
    {
        for item in arr {
            let id = item["Id"].as_str().unwrap_or("").to_string();
            let short_id: String = id.chars().take(12).collect();
            let name = item["Names"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .unwrap_or(&short_id)
                .trim_start_matches('/')
                .to_string();
            let ports = item["Ports"]
                .as_array()
                .map(|pa| {
                    pa.iter()
                        .filter_map(|p| {
                            let priv_p = p["PrivatePort"].as_u64()?;
                            let pub_p = p["PublicPort"].as_u64();
                            let typ = p["Type"].as_str().unwrap_or("tcp");
                            Some(match pub_p {
                                Some(hp) => format!("{hp}:{priv_p}/{typ}"),
                                None => format!("{priv_p}/{typ}"),
                            })
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            snap.containers.push(ContainerItem {
                id,
                short_id,
                name,
                image: item["Image"].as_str().unwrap_or("").to_string(),
                state: item["State"].as_str().unwrap_or("unknown").to_string(),
                status: item["Status"].as_str().unwrap_or("").to_string(),
                ports,
            });
        }
    }

    if let Some(body) = docker_http("GET", "/images/json")
        && let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&body)
    {
        for item in arr {
            let raw_id = item["Id"].as_str().unwrap_or("");
            let clean = raw_id.strip_prefix("sha256:").unwrap_or(raw_id);
            let short_id: String = clean.chars().take(12).collect();
            let repo_tag = item["RepoTags"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .unwrap_or("<none>:<none>")
                .to_string();
            snap.images.push(ImageItem {
                id: raw_id.to_string(),
                short_id,
                repo_tag,
                size_mb: item["Size"].as_u64().unwrap_or(0) / (1024 * 1024),
            });
        }
    }

    if let Some(body) = docker_http("GET", "/volumes")
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
        && let Some(arr) = v["Volumes"].as_array()
    {
        for item in arr {
            snap.volumes.push(VolumeItem {
                name: item["Name"].as_str().unwrap_or("").to_string(),
                driver: item["Driver"].as_str().unwrap_or("local").to_string(),
                mountpoint: item["Mountpoint"].as_str().unwrap_or("").to_string(),
            });
        }
    }

    if let Some(body) = docker_http("GET", "/networks")
        && let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&body)
    {
        for item in arr {
            let id = item["Id"].as_str().unwrap_or("").to_string();
            let short_id: String = id.chars().take(12).collect();
            let subnet = item["IPAM"]["Config"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|c| c["Subnet"].as_str())
                .unwrap_or("-")
                .to_string();
            snap.networks.push(NetworkItem {
                id,
                short_id,
                name: item["Name"].as_str().unwrap_or("").to_string(),
                driver: item["Driver"].as_str().unwrap_or("").to_string(),
                scope: item["Scope"].as_str().unwrap_or("local").to_string(),
                subnet,
            });
        }
    }

    snap
}

fn fetch_logs(id: &str) -> String {
    let raw = docker_http(
        "GET",
        &format!("/containers/{id}/logs?stdout=true&stderr=true&tail=100"),
    )
    .unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect();
    if cleaned.trim().is_empty() {
        "(暂无日志输出)".to_string()
    } else {
        cleaned
    }
}

fn fetch_inspect(id: &str) -> String {
    if let Some(raw) = docker_http("GET", &format!("/containers/{id}/json"))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Ok(pretty) = serde_json::to_string_pretty(&v)
    {
        return pretty.chars().take(3500).collect();
    }
    "(无法获取容器 Inspect JSON)".to_string()
}

fn fetch_stats(id: &str) -> String {
    if let Some(raw) = docker_http("GET", &format!("/containers/{id}/stats?stream=false"))
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        let mem_usage = v["memory_stats"]["usage"].as_u64().unwrap_or(0);
        let mem_limit = v["memory_stats"]["limit"].as_u64().unwrap_or(0);
        let cpu_total = v["cpu_stats"]["cpu_usage"]["total_usage"].as_u64().unwrap_or(0);
        let pids = v["pids_stats"]["current"].as_u64().unwrap_or(0);
        return format!(
            "内存占用: {:.2} MB / {:.0} MB\nCPU 累计时间: {:.2} ms\n容器内进程数 (PIDs): {}",
            mem_usage as f64 / (1024.0 * 1024.0),
            mem_limit as f64 / (1024.0 * 1024.0),
            cpu_total as f64 / 1_000_000.0,
            pids
        );
    }
    "(容器未运行或暂无实时 Stats 数据)".to_string()
}

fn spawn_exec_terminal(container_id: &str) {
    let docker = bin_exe("docker.exe");
    if Command::new("wt.exe")
        .args(["new-tab", &docker, "exec", "-it", container_id, "bash"])
        .spawn()
        .is_err()
    {
        let _ = Command::new("powershell.exe")
            .args([
                "-NoExit",
                "-Command",
                &format!("& '{}' exec -it '{}' bash", docker, container_id),
            ])
            .spawn();
    }
}

fn run_docker_bg(args: Vec<String>) {
    let exe = bin_exe("docker.exe");
    std::thread::spawn(move || {
        let _ = Command::new(exe)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    });
}

struct DockerDesktopApp {
    tab: NavTab,
    snap: Arc<Mutex<DockerSnap>>,
    search_input: Entity<InputState>,
    pull_input: Entity<InputState>,
    vol_input: Entity<InputState>,
    net_input: Entity<InputState>,
    detail_cid: Option<(String, String)>,
    detail_tab: DetailTab,
    detail_text: String,
    notice: Option<String>,
    _subs: Vec<Subscription>,
}

impl DockerDesktopApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_placeholder("搜索容器、镜像、数据卷或网络...", window, cx);
            s
        });
        let pull_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_placeholder("拉取镜像（如 debian:bookworm-slim / nginx:alpine / redis）...", window, cx);
            s
        });
        let vol_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_placeholder("新数据卷名称（如 pgdata）...", window, cx);
            s
        });
        let net_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_placeholder("新网络名称（如 app-net）...", window, cx);
            s
        });

        let sub_search = cx.subscribe(&search_input, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });

        let snap = Arc::new(Mutex::new(fetch_snap()));
        let poll_snap = Arc::clone(&snap);
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(1800))
                .await;
            let s = Arc::clone(&poll_snap);
            std::thread::spawn(move || {
                let fresh = fetch_snap();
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
            tab: NavTab::Containers,
            snap,
            search_input,
            pull_input,
            vol_input,
            net_input,
            detail_cid: None,
            detail_tab: DetailTab::Logs,
            detail_text: String::new(),
            notice: None,
            _subs: vec![sub_search],
        }
    }

    fn trigger_refresh(&self) {
        let s = Arc::clone(&self.snap);
        std::thread::spawn(move || {
            let fresh = fetch_snap();
            if let Ok(mut g) = s.lock() {
                *g = fresh;
            }
        });
    }

    fn open_detail(&mut self, id: String, name: String, tab: DetailTab, cx: &mut Context<Self>) {
        self.detail_tab = tab;
        self.detail_text = match tab {
            DetailTab::Logs => fetch_logs(&id),
            DetailTab::Inspect => fetch_inspect(&id),
            DetailTab::Stats => fetch_stats(&id),
        };
        self.detail_cid = Some((id, name));
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .w_full()
            .h(px(48.))
            .px_4()
            .gap_3()
            .items_center()
            .bg(rgb(0x1D63ED))
            .text_color(rgb(0xFFFFFF))
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child("Docker Desktop"),
            )
            .child(
                div()
                    .w(px(340.))
                    .bg(rgb(0xFFFFFF))
                    .rounded(px(6.))
                    .text_color(rgb(0x111827))
                    .child(Input::new(&self.search_input).small()),
            )
            .child(div().flex_1())
            .child(
                Button::new("hdr-run-deb")
                    .small()
                    .label("+ 启动 Debian 12")
                    .on_click(cx.listener(|this, _, _, cx| {
                        run_docker_bg(vec![
                            "run".to_string(),
                            "-d".to_string(),
                            DEFAULT_IMAGE.to_string(),
                            "sleep".to_string(),
                            "infinity".to_string(),
                        ]);
                        this.tab = NavTab::Containers;
                        this.notice = Some("正在启动 debian:bookworm-slim 容器...".to_string());
                        this.trigger_refresh();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("hdr-refresh")
                    .small()
                    .ghost()
                    .label("刷新")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_refresh();
                        cx.notify();
                    })),
            )
    }

    fn render_sidebar(&self, snap: &DockerSnap, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(200.))
            .h_full()
            .bg(rgb(0xF1F5F9))
            .border_r_1()
            .border_color(rgb(0xE2E8F0))
            .p_3()
            .gap_1()
            .child(
                Button::new("nav-c")
                    .small()
                    .map(|b| if self.tab == NavTab::Containers { b.primary() } else { b.ghost() })
                    .label(format!("Containers ({})", snap.containers.len()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Containers;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("nav-i")
                    .small()
                    .map(|b| if self.tab == NavTab::Images { b.primary() } else { b.ghost() })
                    .label(format!("Images ({})", snap.images.len()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Images;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("nav-v")
                    .small()
                    .map(|b| if self.tab == NavTab::Volumes { b.primary() } else { b.ghost() })
                    .label(format!("Volumes ({})", snap.volumes.len()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Volumes;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("nav-n")
                    .small()
                    .map(|b| if self.tab == NavTab::Networks { b.primary() } else { b.ghost() })
                    .label(format!("Networks ({})", snap.networks.len()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Networks;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("nav-e")
                    .small()
                    .map(|b| if self.tab == NavTab::Engine { b.primary() } else { b.ghost() })
                    .label("Settings / Engine")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.tab = NavTab::Engine;
                        cx.notify();
                    })),
            )
    }

    fn render_footer(&self, snap: &DockerSnap) -> impl IntoElement {
        h_flex()
            .w_full()
            .h(px(28.))
            .px_3()
            .items_center()
            .justify_between()
            .bg(if snap.online { rgb(0x059669) } else { rgb(0xD97706) })
            .text_color(rgb(0xFFFFFF))
            .text_xs()
            .child(if snap.online {
                format!("● Engine running · Docker API v{}", snap.api_version)
            } else {
                "○ Engine standby (按需自动唤起)".to_string()
            })
            .child(format!(
                "Containers: {} · Images: {} · Volumes: {} · Networks: {} · \\\\.\\pipe\\docker_engine",
                snap.containers.len(),
                snap.images.len(),
                snap.volumes.len(),
                snap.networks.len()
            ))
    }

    fn render_containers(&self, snap: &DockerSnap, query: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered: Vec<&ContainerItem> = snap
            .containers
            .iter()
            .filter(|c| {
                query.is_empty()
                    || c.name.to_lowercase().contains(query)
                    || c.image.to_lowercase().contains(query)
            })
            .collect();

        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_3()
            .overflow_hidden()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xl()
                            .font_semibold()
                            .child("Containers"),
                    )
                    .child(
                        Button::new("c-prune")
                            .small()
                            .ghost()
                            .label("清理已停止容器")
                            .on_click(cx.listener(|this, _, _, cx| {
                                std::thread::spawn(|| {
                                    let _ = docker_http("POST", "/containers/prune");
                                });
                                this.notice = Some("已执行停止容器清理".to_string());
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
                    .gap_2()
                    .when(filtered.is_empty(), |el| {
                        el.child(
                            div()
                                .p_6()
                                .rounded(px(8.))
                                .bg(rgb(0xFFFFFF))
                                .border_1()
                                .border_color(rgb(0xE2E8F0))
                                .text_sm()
                                .text_color(rgb(0x64748B))
                                .child("暂无容器。可点击顶部「+ 启动 Debian 12」或在终端执行 `docker run`。"),
                        )
                    })
                    .children(filtered.into_iter().map(|c| {
                        let id = c.id.clone();
                        let cname = c.name.clone();
                        let short_id = c.short_id.clone();
                        let is_up = c.state.eq_ignore_ascii_case("running");
                        let id_tog = id.clone();
                        let id_rst = id.clone();
                        let id_exec = id.clone();
                        let id_det = id.clone();
                        let name_det = cname.clone();
                        let id_del = id.clone();

                        h_flex()
                            .w_full()
                            .p_3()
                            .rounded(px(8.))
                            .bg(rgb(0xFFFFFF))
                            .border_1()
                            .border_color(rgb(0xE2E8F0))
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
                                                    .bg(if is_up {
                                                        rgb(0x10B981)
                                                    } else {
                                                        rgb(0x94A3B8)
                                                    }),
                                            )
                                            .child(div().text_sm().font_semibold().child(cname))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x64748B))
                                                    .child(short_id),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x475569))
                                            .child(format!(
                                                "{} · {}{}",
                                                c.image,
                                                c.status,
                                                if c.ports.is_empty() {
                                                    String::new()
                                                } else {
                                                    format!(" · {}", c.ports)
                                                }
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new(SharedString::from(format!("ctog-{id}")))
                                            .xsmall()
                                            .map(|b| if is_up { b.danger() } else { b.primary() })
                                            .label(if is_up { "停止" } else { "启动" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let ep = format!(
                                                    "/containers/{id_tog}/{}",
                                                    if is_up { "stop" } else { "start" }
                                                );
                                                std::thread::spawn(move || {
                                                    let _ = docker_http("POST", &ep);
                                                });
                                                this.trigger_refresh();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("cexec-{id}")))
                                            .xsmall()
                                            .label("终端")
                                            .on_click(cx.listener(move |_, _, _, _| {
                                                spawn_exec_terminal(&id_exec);
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("cdet-{id}")))
                                            .xsmall()
                                            .ghost()
                                            .label("详情/日志")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_detail(
                                                    id_det.clone(),
                                                    name_det.clone(),
                                                    DetailTab::Logs,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("crst-{id}")))
                                            .xsmall()
                                            .ghost()
                                            .label("重启")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let ep = format!("/containers/{id_rst}/restart");
                                                std::thread::spawn(move || {
                                                    let _ = docker_http("POST", &ep);
                                                });
                                                this.trigger_refresh();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("cdel-{id}")))
                                            .xsmall()
                                            .ghost()
                                            .label("删除")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let ep = format!("/containers/{id_del}?force=true");
                                                std::thread::spawn(move || {
                                                    let _ = docker_http("DELETE", &ep);
                                                });
                                                this.trigger_refresh();
                                                cx.notify();
                                            })),
                                    ),
                            )
                    })),
            )
            .when_some(self.detail_cid.clone(), |el, (cid, cname)| {
                let cid_l = cid.clone();
                let cname_l = cname.clone();
                let cid_i = cid.clone();
                let cname_i = cname.clone();
                let cid_s = cid.clone();
                let cname_s = cname.clone();
                el.child(
                    v_flex()
                        .w_full()
                        .h(px(210.))
                        .rounded(px(8.))
                        .bg(rgb(0x0F172A))
                        .p_3()
                        .gap_2()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(rgb(0x93C5FD))
                                                .child(cname),
                                        )
                                        .child(
                                            Button::new("dt-logs")
                                                .xsmall()
                                                .map(|b| if self.detail_tab == DetailTab::Logs { b.primary() } else { b.ghost() })
                                                .label("Logs")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_detail(cid_l.clone(), cname_l.clone(), DetailTab::Logs, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("dt-insp")
                                                .xsmall()
                                                .map(|b| if self.detail_tab == DetailTab::Inspect { b.primary() } else { b.ghost() })
                                                .label("Inspect")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_detail(cid_i.clone(), cname_i.clone(), DetailTab::Inspect, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("dt-stats")
                                                .xsmall()
                                                .map(|b| if self.detail_tab == DetailTab::Stats { b.primary() } else { b.ghost() })
                                                .label("Stats")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_detail(cid_s.clone(), cname_s.clone(), DetailTab::Stats, cx);
                                                })),
                                        ),
                                )
                                .child(
                                    Button::new("dt-close")
                                        .xsmall()
                                        .ghost()
                                        .label("关闭")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.detail_cid = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_xs()
                                .text_color(rgb(0xE2E8F0))
                                .child(self.detail_text.clone()),
                        ),
                )
            })
    }

    fn render_images(&self, snap: &DockerSnap, query: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered: Vec<&ImageItem> = snap
            .images
            .iter()
            .filter(|i| query.is_empty() || i.repo_tag.to_lowercase().contains(query))
            .collect();

        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xl().font_semibold().child("Images"))
                    .child(
                        Button::new("i-prune")
                            .small()
                            .ghost()
                            .label("清理悬空镜像")
                            .on_click(cx.listener(|this, _, _, cx| {
                                std::thread::spawn(|| {
                                    let _ = docker_http("POST", "/images/prune");
                                });
                                this.notice = Some("已清理未使用镜像".to_string());
                                this.trigger_refresh();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.pull_input).small()))
                    .child(
                        Button::new("img-pull")
                            .small()
                            .primary()
                            .label("Pull 镜像")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let img = this.pull_input.read(cx).value().trim().to_string();
                                if !img.is_empty() {
                                    run_docker_bg(vec!["pull".to_string(), img.clone()]);
                                    this.notice = Some(format!("正在后台拉取: {img}"));
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .gap_2()
                    .children(filtered.into_iter().map(|img| {
                        let id = img.id.clone();
                        let tag = img.repo_tag.clone();
                        let tag_run = tag.clone();
                        let id_del = id.clone();
                        h_flex()
                            .w_full()
                            .p_3()
                            .rounded(px(8.))
                            .bg(rgb(0xFFFFFF))
                            .border_1()
                            .border_color(rgb(0xE2E8F0))
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().font_semibold().child(tag))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x64748B))
                                            .child(format!("ID: {} · {} MB", img.short_id, img.size_mb)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new(SharedString::from(format!("irun-{id}")))
                                            .xsmall()
                                            .primary()
                                            .label("运行")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                run_docker_bg(vec![
                                                    "run".to_string(),
                                                    "-d".to_string(),
                                                    tag_run.clone(),
                                                    "sleep".to_string(),
                                                    "infinity".to_string(),
                                                ]);
                                                this.tab = NavTab::Containers;
                                                this.notice = Some(format!("正在运行: {tag_run}"));
                                                this.trigger_refresh();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("idel-{id}")))
                                            .xsmall()
                                            .ghost()
                                            .label("删除")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let ep = format!("/images/{id_del}?force=true");
                                                std::thread::spawn(move || {
                                                    let _ = docker_http("DELETE", &ep);
                                                });
                                                this.trigger_refresh();
                                                cx.notify();
                                            })),
                                    ),
                            )
                    })),
            )
    }

    fn render_volumes(&self, snap: &DockerSnap, query: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered: Vec<&VolumeItem> = snap
            .volumes
            .iter()
            .filter(|v| query.is_empty() || v.name.to_lowercase().contains(query))
            .collect();

        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xl().font_semibold().child("Volumes"))
                    .child(
                        Button::new("v-prune")
                            .small()
                            .ghost()
                            .label("清理未使用卷")
                            .on_click(cx.listener(|this, _, _, cx| {
                                std::thread::spawn(|| {
                                    let _ = docker_http("POST", "/volumes/prune");
                                });
                                this.trigger_refresh();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.vol_input).small()))
                    .child(
                        Button::new("v-create")
                            .small()
                            .primary()
                            .label("+ 新建卷")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let name = this.vol_input.read(cx).value().trim().to_string();
                                if !name.is_empty() {
                                    let payload = serde_json::json!({ "Name": name }).to_string();
                                    std::thread::spawn(move || {
                                        let _ = docker_http_req("POST", "/volumes/create", Some(&payload));
                                    });
                                    this.trigger_refresh();
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .gap_2()
                    .when(filtered.is_empty(), |el| {
                        el.child(
                            div()
                                .p_6()
                                .rounded(px(8.))
                                .bg(rgb(0xFFFFFF))
                                .border_1()
                                .border_color(rgb(0xE2E8F0))
                                .text_sm()
                                .text_color(rgb(0x64748B))
                                .child("暂无数据卷，可在上方输入卷名创建。"),
                        )
                    })
                    .children(filtered.into_iter().map(|v| {
                        let name = v.name.clone();
                        let name_del = name.clone();
                        h_flex()
                            .w_full()
                            .p_3()
                            .rounded(px(8.))
                            .bg(rgb(0xFFFFFF))
                            .border_1()
                            .border_color(rgb(0xE2E8F0))
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().font_semibold().child(name))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x64748B))
                                            .child(format!("Driver: {} · {}", v.driver, v.mountpoint)),
                                    ),
                            )
                            .child(
                                Button::new(SharedString::from(format!("vdel-{}", v.name)))
                                    .xsmall()
                                    .ghost()
                                    .label("删除")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let ep = format!("/volumes/{name_del}?force=true");
                                        std::thread::spawn(move || {
                                            let _ = docker_http("DELETE", &ep);
                                        });
                                        this.trigger_refresh();
                                        cx.notify();
                                    })),
                            )
                    })),
            )
    }

    fn render_networks(&self, snap: &DockerSnap, query: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered: Vec<&NetworkItem> = snap
            .networks
            .iter()
            .filter(|n| query.is_empty() || n.name.to_lowercase().contains(query))
            .collect();

        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xl().font_semibold().child("Networks"))
                    .child(
                        Button::new("n-prune")
                            .small()
                            .ghost()
                            .label("清理未使用网络")
                            .on_click(cx.listener(|this, _, _, cx| {
                                std::thread::spawn(|| {
                                    let _ = docker_http("POST", "/networks/prune");
                                });
                                this.trigger_refresh();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.net_input).small()))
                    .child(
                        Button::new("n-create")
                            .small()
                            .primary()
                            .label("+ 新建网络")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let name = this.net_input.read(cx).value().trim().to_string();
                                if !name.is_empty() {
                                    let payload = serde_json::json!({ "Name": name }).to_string();
                                    std::thread::spawn(move || {
                                        let _ = docker_http_req("POST", "/networks/create", Some(&payload));
                                    });
                                    this.trigger_refresh();
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .gap_2()
                    .children(filtered.into_iter().map(|n| {
                        let id = n.id.clone();
                        let name = n.name.clone();
                        let id_del = id.clone();
                        h_flex()
                            .w_full()
                            .p_3()
                            .rounded(px(8.))
                            .bg(rgb(0xFFFFFF))
                            .border_1()
                            .border_color(rgb(0xE2E8F0))
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_sm().font_semibold().child(name))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x64748B))
                                            .child(format!(
                                                "ID: {} · Driver: {} · Scope: {} · Subnet: {}",
                                                n.short_id, n.driver, n.scope, n.subnet
                                            )),
                                    ),
                            )
                            .child(
                                Button::new(SharedString::from(format!("ndel-{id}")))
                                    .xsmall()
                                    .ghost()
                                    .label("删除")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let ep = format!("/networks/{id_del}");
                                        std::thread::spawn(move || {
                                            let _ = docker_http("DELETE", &ep);
                                        });
                                        this.trigger_refresh();
                                        cx.notify();
                                    })),
                            )
                    })),
            )
    }

    fn render_engine(&self, snap: &DockerSnap) -> impl IntoElement {
        v_flex()
            .flex_1()
            .size_full()
            .p_5()
            .gap_4()
            .child(div().text_xl().font_semibold().child("Docker Engine & Settings"))
            .child(
                v_flex()
                    .p_4()
                    .rounded(px(8.))
                    .bg(rgb(0xFFFFFF))
                    .border_1()
                    .border_color(rgb(0xE2E8F0))
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(0x334155))
                    .child(format!(
                        "引擎状态: {}",
                        if snap.online {
                            format!("在线 (Podman 4.9.3 / Docker Engine API v{})", snap.api_version)
                        } else {
                            "待机（调用 docker 或访问命名管道自动唤起）".to_string()
                        }
                    ))
                    .child("Windows 命名管道: \\\\.\\pipe\\docker_engine (Tokio 全双工安全实现)")
                    .child("本地 TCP 接口: http://127.0.0.1:2375")
                    .child("Linux Socket: /var/run/docker.sock")
                    .child("默认镜像: debian:bookworm-slim")
                    .child("内存与安全: 后台 ~13 MB · Rust 2024 + #![forbid(unsafe_code)]"),
            )
    }
}

impl Render for DockerDesktopApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = self.snap.lock().map(|g| g.clone()).unwrap_or_default();
        let query = self.search_input.read(cx).value().trim().to_lowercase();

        v_flex()
            .size_full()
            .bg(rgb(0xF8FAFC))
            .text_color(rgb(0x0F172A))
            .child(self.render_header(cx))
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .child(self.render_sidebar(&snap, cx))
                    .child(match self.tab {
                        NavTab::Containers => self.render_containers(&snap, &query, cx).into_any_element(),
                        NavTab::Images => self.render_images(&snap, &query, cx).into_any_element(),
                        NavTab::Volumes => self.render_volumes(&snap, &query, cx).into_any_element(),
                        NavTab::Networks => self.render_networks(&snap, &query, cx).into_any_element(),
                        NavTab::Engine => self.render_engine(&snap).into_any_element(),
                    }),
            )
            .child(self.render_footer(&snap))
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            let bounds = Bounds::centered(None, size(px(1160.), px(720.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Docker Desktop".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| DockerDesktopApp::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
