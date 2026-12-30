use crate::vm_model::{AppStore, VmConfig, VmState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FullStateSnapshot {
    pub crosvm_path: String,
    pub vms: Vec<VmConfig>,
    pub states: HashMap<String, VmState>,
    pub pids: HashMap<String, Option<u32>>,
    pub consoles: HashMap<String, Vec<String>>,
    pub active_vm: Option<String>,
}

pub trait VmBackend: Send + Sync + 'static {
    fn crosvm_path(&self) -> String;
    fn vms(&self) -> Vec<VmConfig>;
    fn state(&self, vm_id: &str) -> VmState;
    fn pid(&self, vm_id: &str) -> Option<u32>;
    fn console_lines(&self, vm_id: &str) -> Vec<String>;
    fn running_count(&self) -> usize;
    fn config_file_display(&self) -> String;
    fn take_focus_request(&self) -> Option<String>;

    fn start_vm(&self, vm_id: &str) -> Result<(), String>;
    fn stop_vm(&self, vm_id: &str);
    fn send_input(&self, vm_id: &str, command: &str) -> Result<(), String>;
    fn clear_console(&self, vm_id: &str);
    fn save_vm(&self, crosvm_path: Option<String>, vm: VmConfig) -> Result<(), String>;
    fn delete_vm(&self, vm_id: &str);
    fn poll_tick(&self) {}
}

#[cfg(not(target_arch = "wasm32"))]
pub struct NativeBackend {
    pub store: Arc<Mutex<AppStore>>,
    pub manager: crate::vm_runner::VmManager,
}

#[cfg(not(target_arch = "wasm32"))]
impl VmBackend for NativeBackend {
    fn crosvm_path(&self) -> String {
        self.store.lock().unwrap().crosvm_path.clone()
    }

    fn vms(&self) -> Vec<VmConfig> {
        self.store.lock().unwrap().vms.clone()
    }

    fn state(&self, vm_id: &str) -> VmState {
        self.manager.state(vm_id)
    }

    fn pid(&self, vm_id: &str) -> Option<u32> {
        self.manager.pid(vm_id)
    }

    fn console_lines(&self, vm_id: &str) -> Vec<String> {
        self.manager.console_lines(vm_id)
    }

    fn running_count(&self) -> usize {
        self.manager.running_count()
    }

    fn config_file_display(&self) -> String {
        crate::vm_model::store_file_path()
            .to_string_lossy()
            .to_string()
    }

    fn take_focus_request(&self) -> Option<String> {
        self.manager.take_focus_request()
    }

    fn start_vm(&self, vm_id: &str) -> Result<(), String> {
        let (exe, vm_opt) = {
            let s = self.store.lock().unwrap();
            (
                s.crosvm_path.clone(),
                s.vms.iter().find(|v| v.id == vm_id).cloned(),
            )
        };
        if let Some(vm) = vm_opt {
            self.manager.start_vm(&exe, &vm)
        } else {
            Err("未找到虚拟机".to_string())
        }
    }

    fn stop_vm(&self, vm_id: &str) {
        self.manager.stop_vm(vm_id);
    }

    fn send_input(&self, vm_id: &str, command: &str) -> Result<(), String> {
        self.manager.send_input(vm_id, command)
    }

    fn clear_console(&self, vm_id: &str) {
        self.manager.clear_console(vm_id);
    }

    fn save_vm(&self, crosvm_path: Option<String>, vm: VmConfig) -> Result<(), String> {
        let mut s = self.store.lock().unwrap();
        if let Some(p) = crosvm_path
            && !p.is_empty() {
                s.crosvm_path = p;
            }
        if let Some(existing) = s.vms.iter_mut().find(|v| v.id == vm.id) {
            *existing = vm;
        } else {
            s.vms.push(vm);
        }
        s.save()
    }

    fn delete_vm(&self, vm_id: &str) {
        self.manager.stop_vm(vm_id);
        let mut s = self.store.lock().unwrap();
        s.vms.retain(|v| v.id != vm_id);
        let _ = s.save();
    }
}

#[cfg(target_arch = "wasm32")]
pub struct WebBackend {
    cache: Arc<Mutex<FullStateSnapshot>>,
    pending_focus: Arc<Mutex<Option<String>>>,
    last_active: Arc<Mutex<Option<String>>>,
    inflight: Arc<Mutex<bool>>,
}

#[cfg(target_arch = "wasm32")]
impl WebBackend {
    pub fn new() -> Self {
        let backend = Self {
            cache: Arc::new(Mutex::new(FullStateSnapshot::default())),
            pending_focus: Arc::new(Mutex::new(None)),
            last_active: Arc::new(Mutex::new(None)),
            inflight: Arc::new(Mutex::new(false)),
        };
        backend.trigger_refresh();
        backend
    }

    fn trigger_refresh(&self) {
        {
            let mut flag = self.inflight.lock().unwrap();
            if *flag {
                return;
            }
            *flag = true;
        }
        let cache = Arc::clone(&self.cache);
        let pending_focus = Arc::clone(&self.pending_focus);
        let last_active = Arc::clone(&self.last_active);
        let inflight = Arc::clone(&self.inflight);
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok(text) = web_fetch("GET", "/api/state", None).await {
                if let Ok(snap) = serde_json::from_str::<FullStateSnapshot>(&text) {
                    if let Some(ref act) = snap.active_vm {
                        let mut prev = last_active.lock().unwrap();
                        if prev.as_deref() != Some(act.as_str()) {
                            *prev = Some(act.clone());
                            *pending_focus.lock().unwrap() = Some(act.clone());
                        }
                    }
                    *cache.lock().unwrap() = snap;
                }
            }
            *inflight.lock().unwrap() = false;
        });
    }
}

#[cfg(target_arch = "wasm32")]
async fn web_fetch(method: &str, url: &str, body: Option<String>) -> Result<String, String> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let window = web_sys::window().ok_or_else(|| "no window".to_string())?;
    let opts = web_sys::RequestInit::new();
    opts.set_method(method);
    if let Some(b) = body {
        opts.set_body(&wasm_bindgen::JsValue::from_str(&b));
    }
    let request = web_sys::Request::new_with_str_and_init(url, &opts)
        .map_err(|e| format!("{:?}", e))?;
    let resp_val = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|e| format!("{:?}", e))?;
    let resp: web_sys::Response = resp_val.dyn_into().map_err(|e| format!("{:?}", e))?;
    let text_promise = resp.text().map_err(|e| format!("{:?}", e))?;
    let text_val = JsFuture::from(text_promise)
        .await
        .map_err(|e| format!("{:?}", e))?;
    Ok(text_val.as_string().unwrap_or_default())
}

#[cfg(target_arch = "wasm32")]
impl VmBackend for WebBackend {
    fn crosvm_path(&self) -> String {
        self.cache.lock().unwrap().crosvm_path.clone()
    }

    fn vms(&self) -> Vec<VmConfig> {
        self.cache.lock().unwrap().vms.clone()
    }

    fn state(&self, vm_id: &str) -> VmState {
        self.cache
            .lock()
            .unwrap()
            .states
            .get(vm_id)
            .cloned()
            .unwrap_or(VmState::Stopped)
    }

    fn pid(&self, vm_id: &str) -> Option<u32> {
        self.cache
            .lock()
            .unwrap()
            .pids
            .get(vm_id)
            .copied()
            .flatten()
    }

    fn console_lines(&self, vm_id: &str) -> Vec<String> {
        self.cache
            .lock()
            .unwrap()
            .consoles
            .get(vm_id)
            .cloned()
            .unwrap_or_default()
    }

    fn running_count(&self) -> usize {
        self.cache
            .lock()
            .unwrap()
            .states
            .values()
            .filter(|s| s.is_running())
            .count()
    }

    fn config_file_display(&self) -> String {
        "http://127.0.0.1:18787 (远程同步 vms.json)".to_string()
    }

    fn take_focus_request(&self) -> Option<String> {
        self.pending_focus.lock().unwrap().take()
    }

    fn start_vm(&self, vm_id: &str) -> Result<(), String> {
        let url = format!("/api/vms/{}/start", vm_id);
        wasm_bindgen_futures::spawn_local(async move {
            let _ = web_fetch("POST", &url, None).await;
        });
        Ok(())
    }

    fn stop_vm(&self, vm_id: &str) {
        let url = format!("/api/vms/{}/stop", vm_id);
        wasm_bindgen_futures::spawn_local(async move {
            let _ = web_fetch("POST", &url, None).await;
        });
    }

    fn send_input(&self, vm_id: &str, command: &str) -> Result<(), String> {
        let url = format!("/api/vms/{}/exec", vm_id);
        let body = command.to_string();
        wasm_bindgen_futures::spawn_local(async move {
            let _ = web_fetch("POST", &url, Some(body)).await;
        });
        Ok(())
    }

    fn clear_console(&self, vm_id: &str) {
        let url = format!("/api/vms/{}/clear", vm_id);
        wasm_bindgen_futures::spawn_local(async move {
            let _ = web_fetch("POST", &url, None).await;
        });
    }

    fn save_vm(&self, crosvm_path: Option<String>, vm: VmConfig) -> Result<(), String> {
        let payload = serde_json::json!({
            "crosvm_path": crosvm_path,
            "vm": vm,
        })
        .to_string();
        wasm_bindgen_futures::spawn_local(async move {
            let _ = web_fetch("POST", "/api/vms/save", Some(payload)).await;
        });
        Ok(())
    }

    fn delete_vm(&self, vm_id: &str) {
        let url = format!("/api/vms/{}/delete", vm_id);
        wasm_bindgen_futures::spawn_local(async move {
            let _ = web_fetch("POST", &url, None).await;
        });
    }

    fn poll_tick(&self) {
        self.trigger_refresh();
    }
}
