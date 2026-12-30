//! 100% safe Rust 2024 Windows Named Pipe bridge for `\\.\pipe\docker_engine`.
//!
//! Uses `tokio::net::windows::named_pipe::ServerOptions` + `tokio::io::copy_bidirectional`
//! (zero `unsafe` code, full-duplex async I/O) to expose our Linux VM's Docker-compatible API
//! (`127.0.0.1:2375`) as a native Windows Docker Engine named pipe.

use crate::agent_hub::AgentHub;
use crate::linux_dav::ensure_default_vm_connected;
use crate::vm_model::AppStore;
use crate::vm_runner::VmManager;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

const DOCKER_PIPE_NAME: &str = r"\\.\pipe\docker_engine";
const DOCKER_TCP_ADDR: &str = "127.0.0.1:2375";

pub fn spawn_docker_pipe_server(
    hub: AgentHub,
    store: Arc<Mutex<AppStore>>,
    manager: VmManager,
) {
    thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            let Ok(mut server) = ServerOptions::new()
                .first_pipe_instance(true)
                .create(DOCKER_PIPE_NAME)
            else {
                return;
            };
            loop {
                if server.connect().await.is_err() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                let client_pipe = server;
                match ServerOptions::new().create(DOCKER_PIPE_NAME) {
                    Ok(next) => server = next,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        match ServerOptions::new().create(DOCKER_PIPE_NAME) {
                            Ok(next) => server = next,
                            Err(_) => return,
                        }
                    }
                }
                let hub_c = hub.clone();
                let store_c = Arc::clone(&store);
                let mgr_c = manager.clone();
                tokio::spawn(async move {
                    handle_pipe_client(client_pipe, hub_c, store_c, mgr_c).await;
                });
            }
        });
    });
}

async fn connect_docker_tcp(
    hub: AgentHub,
    store: Arc<Mutex<AppStore>>,
    manager: VmManager,
) -> Option<TcpStream> {
    if let Ok(Ok(s)) =
        tokio::time::timeout(Duration::from_millis(400), TcpStream::connect(DOCKER_TCP_ADDR)).await
    {
        return Some(s);
    }
    let awake = tokio::task::spawn_blocking(move || {
        ensure_default_vm_connected(&hub, &store, &manager)
    })
    .await
    .unwrap_or(false);
    if !awake {
        return None;
    }
    for _ in 0..30 {
        if let Ok(Ok(s)) = tokio::time::timeout(
            Duration::from_millis(300),
            TcpStream::connect(DOCKER_TCP_ADDR),
        )
        .await
        {
            return Some(s);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    None
}

async fn handle_pipe_client(
    pipe: NamedPipeServer,
    hub: AgentHub,
    store: Arc<Mutex<AppStore>>,
    manager: VmManager,
) {
    let Some(tcp) = connect_docker_tcp(hub, store, manager).await else {
        return;
    };
    let _ = tcp.set_nodelay(true);
    let (mut pr, mut pw) = tokio::io::split(pipe);
    let (mut tr, mut tw) = tcp.into_split();
    let p2t = async {
        let _ = tokio::io::copy(&mut pr, &mut tw).await;
    };
    let t2p = async {
        let _ = tokio::io::copy(&mut tr, &mut pw).await;
    };
    tokio::select! {
        _ = p2t => {}
        _ = t2p => {}
    }
}
