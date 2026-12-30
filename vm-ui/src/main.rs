#![forbid(unsafe_code)]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    use gpui_kit::*;
    use std::net::TcpStream;
    use std::sync::{Arc, Mutex};
    use wintinyvm_ui::api_server;
    use wintinyvm_ui::app_ui::WorkstationApp;
    use wintinyvm_ui::backend::{NativeBackend, VmBackend};
    use wintinyvm_ui::vm_model::AppStore;
    use wintinyvm_ui::vm_runner::VmManager;

    let daemon_mode = std::env::args().any(|a| a == "--daemon");
    if daemon_mode && TcpStream::connect(api_server::API_ADDR).is_ok() {
        return;
    }

    let store = Arc::new(Mutex::new(AppStore::load_or_default()));
    let manager = VmManager::new();
    let shared_active = Arc::new(Mutex::new(None));
    let hub = wintinyvm_ui::agent_hub::AgentHub::new();
    hub.spawn_listener();
    wintinyvm_ui::linux_dav::spawn_linux_dav_server(
        hub.clone(),
        Arc::clone(&store),
        manager.clone(),
    );
    wintinyvm_ui::docker_pipe::spawn_docker_pipe_server(
        hub.clone(),
        Arc::clone(&store),
        manager.clone(),
    );
    wintinyvm_ui::p9_server::spawn_p9_server();
    api_server::spawn_api_server(
        Arc::clone(&store),
        manager.clone(),
        Arc::clone(&shared_active),
        hub,
    );

    if daemon_mode {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let tray_exe = dir.join("wsl-tray.exe");
            if tray_exe.is_file() {
                let _ = std::process::Command::new(tray_exe).spawn();
            }
        }
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }

    let backend: Arc<dyn VmBackend> = Arc::new(NativeBackend {
        store: Arc::clone(&store),
        manager: manager.clone(),
    });
    let manager_cleanup = manager.clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let bounds = Bounds::centered(None, size(px(1220.), px(780.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("WinTinyVM Workstation (crosvm + WHPX)".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let b = Arc::clone(&backend);
            let act = Arc::clone(&shared_active);
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| WorkstationApp::new(b, Some(act), window, cx))
            })
            .detach_and_log_err(cx);
        });

    manager_cleanup.stop_all();
}

#[cfg(target_arch = "wasm32")]
fn main() {}
