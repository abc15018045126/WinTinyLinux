# WinTinyLinux

[English](./README.md) | 简体中文

轻量级、纯 **Rust 2024** 编写的 Windows Linux 子系统与容器套件，基于 **Google `crosvm` + Windows WHPX** 硬件虚拟化，提供完整的 **WSL2 兼容命令行**、**Docker Engine 兼容管道 (`\\.\pipe\docker_engine`)** 以及 **3 个独立的 `gpui-kit` 原生桌面端**。

> 核心守护进程、9P2000.L 文件服务器、WebDAV 服务、Docker 命名管道桥接、系统托盘与 3 个桌面 UI 全部启用 **`#![forbid(unsafe_code)]`**，并通过 **`cargo clippy --all-targets` (`all = "deny"`)** 零警告编译。

---

## 核心特性

- **极低后台开销**：后台静默守护 `wintinyvm-ui --daemon` 仅占 **~11.5 MB** 内存，托盘企鹅 `wsl-tray` 仅 **~11.3 MB**，右键随时一键停机或彻底退出。
- **原生 WHPX 性能（2 vCPU / 2 GB 实测）**：
  - Ubuntu 24.04.5 LTS 冷启动约 **4 秒**
  - `ext4` 顺序写入 **377 MB/s**
  - 全量 **LTP（Linux Test Project）** 实测：**1,756 项测试有效通过率 99.3%**（0 项虚拟机/WHPX 缺陷）
- **完整互操作体验**：
  - **9P2000.L 共享挂载**：原生挂载 `/mnt/c`（支持符号链接与真实 `df` 容量）
  - **资源管理器 `🐧 Linux` 入口**：WebDAV 支持关机状态下点击自动冷启动唤起
  - **全自动端口转发**：自动转发 Linux 监听的 IPv4/IPv6 TCP 与 UDP 端口到宿主机 `localhost`
  - **Docker 兼容层**：`docker.exe` / `wslc.exe` + `\\.\pipe\docker_engine` 全双工管道 + `:2375` REST API v1.41（默认 Debian 12 镜像）

## 非侵入式安装与卸载

```powershell
# 安全安装（已有可用 WSL/Docker 时绝不覆盖）
.\install.ps1

# 显式强制替换失效的原生 WSL/Docker
.\install.ps1 -Force

# 完整清理卸载
.\install.ps1 -Uninstall
```

Release 预编译包请前往 [Releases](https://github.com/abc15018045126/WinTinyLinux/releases) 页面下载。
