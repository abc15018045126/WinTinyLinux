# WinTinyLinux

轻量级、纯 **Rust 2024** 编写的 Windows Linux 子系统与容器套件，基于 **Google `crosvm` + Windows WHPX** 硬件虚拟化，提供完整的 **WSL2 兼容命令行**、**Docker Engine 兼容管道 (`\\.\pipe\docker_engine`)** 以及 **3 个独立的 `gpui-kit` 原生桌面端**。

> 核心守护进程、9P2000.L 文件服务器、WebDAV 服务、Docker 命名管道桥接、系统托盘与 3 个桌面 UI 全部启用 **`#![forbid(unsafe_code)]`**，且通过 **`cargo clippy --all-targets` (`all = "deny"`)** 零警告编译。

---

## 核心特性

- **极低后台开销**：后台静默守护 `wintinyvm-ui --daemon` 仅占 **~11.5 MB** 内存，系统托盘企鹅图标 `wsl-tray` 仅 **~11.3 MB**，右键随时一键停机或彻底退出（无隐藏后台残留）。
- **原生 WHPX 性能（2 vCPU / 2 GB 实测）**：
  - Ubuntu 24.04.5 LTS 冷启动约 **4 秒**
  - `ext4` 磁盘顺序写入 **377 MB/s**
  - 全量 **LTP（Linux Test Project）** 实测：**1,756 项测试有效通过率 99.3%**（0 项虚拟机/WHPX 缺陷）
- **完整互操作体验**：
  - **9P2000.L 共享文件系统**：原生挂载 `/mnt/c`（支持符号链接、`df` 真实空间）
  - **WebDAV + 资源管理器 `🐧 Linux` 入口**：支持关机状态下点击自动冷启动唤起
  - **全自动端口转发**：自动将 Linux 监听的 IPv4/IPv6 TCP 与 UDP 端口转发到宿主机 `localhost`
  - **DNS 隧道 & `.exe` 互操作 & `WSLENV`**：Linux 内直接调用 Windows `.exe` 并双向同步环境变量
  - **Docker 兼容层**：`docker.exe` / `wslc.exe` + `\\.\pipe\docker_engine` 全双工命名管道 + `:2375` REST API v1.41（默认 Debian 12 `debian:bookworm-slim`）

---

## 独立项目结构

| 目录 | 产物 | 说明 |
|---|---|---|
| `vm-ui/` | `wintinyvm-ui.exe` | 虚拟机 Workstation UI + `--daemon` 后台引擎（9P / WebDAV / AgentHub / Docker Pipe） |
| `wsl-cli/` | `wsl.exe`, `wslc.exe`, `docker.exe` | 完整兼容官方 WSL 参数的命令行与 OCI/Docker CLI |
| `wsl-dashboard-ui/` | `wsl-dashboard.exe` | 独立 WSL 分发管理中心（GPUI-Kit） |
| `docker-desktop-ui/` | `docker-desktop.exe` | 独立 Docker Desktop 界面（Containers / Images / Volumes / Networks / Logs / Inspect / Stats） |
| `wsl-tray/` | `wsl-tray.exe` | 系统托盘企鹅图标与一键关机/彻底退出控制器 |
| `wtl-agent/` | `wtl-agent` (Linux ELF) | Linux 客体常驻守护与 `wslpath` / `wslinfo` / `wtl-interop` 多调用二进制 |

---

## 非侵入式安装与卸载

`install.ps1` 默认采用**安全不覆盖策略**：会先检测本机是否已有正常可用的 `wsl`、`docker` 或资源管理器 `Linux` 入口——**已有则绝不替换**，仅在缺失或异常时补充配置。

```powershell
# 安全安装（已有正常 WSL/Docker 时不覆盖）
.\install.ps1

# 如需显式强制优先使用本套工具替换失效的原生 WSL/Docker
.\install.ps1 -Force

# 完整清理卸载（还原 PATH、自启与资源管理器配置）
.\install.ps1 -Uninstall
```

---

## 从源码编译

需要 Rust 1.85+（支持 Edition 2024）与 Windows MSVC 工具链：

```powershell
# 分别编译各独立项目
foreach ($p in @("vm-ui", "wsl-cli", "wsl-dashboard-ui", "docker-desktop-ui", "wsl-tray")) {
    Push-Location $p
    cargo clippy --all-targets
    cargo build --release
    Pop-Location
}
```

底层 `crosvm.exe` 来自上游 [google/crosvm](https://github.com/google/crosvm)（BSD-3-Clause），Windows 编译需启用 `--no-default-features --features whpx,gpu,audio,net,slirp,qcow,balloon`（并在 `slirp` 特性中开启 `net_util/guest-to-host-net-loopback`）。

## License

本项目自研代码采用 [MIT License](./LICENSE)。上游依赖与致谢：`google/crosvm` (BSD-3-Clause)、`gpui-kit`、`tokio`、`tray-icon`、`Podman`。
