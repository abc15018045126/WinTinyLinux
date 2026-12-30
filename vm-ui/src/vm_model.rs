use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VmConfig {
    pub id: String,
    pub name: String,
    pub os_family: String,
    pub os_version: String,
    pub memory_mb: u32,
    pub cpus: u32,
    pub kernel_path: String,
    pub initrd_path: String,
    pub disk_path: String,
    pub kernel_params: String,
    pub network_mode: String,
    pub description: String,
    pub work_dir: String,
    #[serde(default)]
    pub enable_gpu: bool,
    #[serde(default)]
    pub enable_audio: bool,
    #[serde(default)]
    pub enable_shared_fs: bool,
    #[serde(default)]
    pub default_user: Option<String>,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub iso_path: String,
}

impl VmConfig {
    pub fn memory_label(&self) -> String {
        if self.memory_mb >= 1024 && self.memory_mb % 1024 == 0 {
            format!("{} GB", self.memory_mb / 1024)
        } else {
            format!("{} MB", self.memory_mb)
        }
    }

    pub fn disk_label(&self) -> String {
        if self.disk_path.trim().is_empty() {
            "仅内存 (Initramfs)".to_string()
        } else {
            Path::new(&self.disk_path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| self.disk_path.clone())
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppStore {
    pub crosvm_path: String,
    #[serde(default)]
    pub default_vm: Option<String>,
    pub vms: Vec<VmConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VmState {
    Stopped,
    Running,
    Error(String),
}

impl VmState {
    pub fn label(&self) -> String {
        match self {
            VmState::Stopped => "已关机".to_string(),
            VmState::Running => "正在运行 (WHPX)".to_string(),
            VmState::Error(e) => format!("错误: {}", e),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, VmState::Running)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn workspace_root() -> std::path::PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if cwd.join("assets").is_dir() {
        return cwd;
    }
    if let Some(parent) = cwd.parent()
        && parent.join("assets").is_dir() {
            return parent.to_path_buf();
        }
    let compile_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(std::path::PathBuf::from);
    if let Some(root) = compile_root
        && root.join("assets").is_dir() {
            return root;
        }
    cwd
}

#[cfg(not(target_arch = "wasm32"))]
pub fn detect_crosvm_exe() -> String {
    let root = workspace_root();
    let user_profile = std::env::var("USERPROFILE").unwrap_or_default();
    let candidates = vec![
        root.join("crosvm.exe"),
        root.join("crosvm-main\\target\\release\\crosvm.exe"),
        root.join("crosvm-main\\target\\debug\\crosvm.exe"),
        std::path::PathBuf::from(&user_profile).join(".cargo\\shared-target\\release\\crosvm.exe"),
        std::path::PathBuf::from(&user_profile).join(".cargo\\shared-target\\debug\\crosvm.exe"),
    ];
    for c in candidates {
        if c.is_file() {
            return c.to_string_lossy().to_string();
        }
    }
    "crosvm.exe".to_string()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn detect_vboxmanage_exe() -> Option<String> {
    for c in [
        r"C:\Program Files\Oracle\VirtualBox\VBoxManage.exe",
        r"C:\Program Files (x86)\Oracle\VirtualBox\VBoxManage.exe",
    ] {
        if Path::new(c).is_file() {
            return Some(c.to_string());
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("VBoxManage.exe");
            if p.is_file() {
                return Some(p.to_string_lossy().to_string());
            }
        }
    }
    None
}

#[cfg(not(target_arch = "wasm32"))]
pub fn store_file_path() -> std::path::PathBuf {
    workspace_root().join("vms.json")
}

#[cfg(not(target_arch = "wasm32"))]
impl AppStore {
    pub fn load_or_default() -> Self {
        let path = store_file_path();
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(mut store) = serde_json::from_str::<AppStore>(&text) {
                if store.crosvm_path.is_empty() || !Path::new(&store.crosvm_path).is_file() {
                    store.crosvm_path = detect_crosvm_exe();
                }
                return store;
            }
        let store = Self::default_store();
        let _ = store.save();
        store
    }

    pub fn save(&self) -> Result<(), String> {
        let path = store_file_path();
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| e.to_string())
    }

    pub fn default_store() -> Self {
        let root = workspace_root();
        let vmlinuz = root
            .join("assets\\vmlinuz-virt")
            .to_string_lossy()
            .to_string();
        let initrd = root
            .join("assets\\initramfs-virt")
            .to_string_lossy()
            .to_string();
        let ub_vmlinuz = root
            .join("assets\\ubuntu\\vmlinuz-ubuntu")
            .to_string_lossy()
            .to_string();
        let ub_initrd = root
            .join("assets\\ubuntu\\initrd-ubuntu")
            .to_string_lossy()
            .to_string();
        let ub_disk = root
            .join("assets\\ubuntu\\ubuntu-24.04.raw")
            .to_string_lossy()
            .to_string();
        let root_str = root.to_string_lossy().to_string();

        Self {
            crosvm_path: detect_crosvm_exe(),
            default_vm: Some("ubuntu-24-template".to_string()),
            vms: vec![
                VmConfig {
                    id: "ubuntu-24-template".to_string(),
                    name: "Ubuntu 24.04 x64".to_string(),
                    os_family: "Linux".to_string(),
                    os_version: "Ubuntu 24.04 LTS".to_string(),
                    memory_mb: 2048,
                    cpus: 2,
                    kernel_path: ub_vmlinuz,
                    initrd_path: ub_initrd,
                    disk_path: ub_disk,
                    kernel_params: "console=ttyS0 no_timer_check root=LABEL=cloudimg-rootfs rw modprobe.blacklist=virtio_input drm_kms_helper.fbdev_emulation=0".to_string(),
                    network_mode: "NAT".to_string(),
                    description: "Ubuntu 24.04 LTS（crosvm + WHPX，20GB 稀疏磁盘，systemd + /mnt/c 9P 共享 + virtio-gpu + WASAPI 音频）。".to_string(),
                    work_dir: root_str.clone(),
                    enable_gpu: true,
                    enable_audio: true,
                    enable_shared_fs: true,
                    default_user: None,
                    backend: "crosvm".to_string(),
                    iso_path: String::new(),
                },
                VmConfig {
                    id: "alpine-whpx-1".to_string(),
                    name: "Alpine Linux 6.12 (WHPX)".to_string(),
                    os_family: "Linux".to_string(),
                    os_version: "Alpine Linux 6.12 x86_64".to_string(),
                    memory_mb: 512,
                    cpus: 2,
                    kernel_path: vmlinuz,
                    initrd_path: initrd,
                    disk_path: String::new(),
                    kernel_params: "console=ttyS0 rdinit=/bin/sh".to_string(),
                    network_mode: "禁用".to_string(),
                    description: "内置 Alpine Linux 6.12 极简内核，基于 crosvm + Windows WHPX 硬件虚拟化。".to_string(),
                    work_dir: root_str,
                    enable_gpu: false,
                    enable_audio: false,
                    enable_shared_fs: false,
                    default_user: None,
                    backend: "crosvm".to_string(),
                    iso_path: String::new(),
                },
            ],
        }
    }
}
