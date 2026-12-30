# WinTinyLinux

English | [简体中文](./README_zh.md)

A lightweight, pure **Rust 2024** Linux subsystem and container suite for Windows, powered by **Google `crosvm` + Windows WHPX** hardware virtualization. It provides a drop-in **WSL2-compatible CLI**, a native **Docker Engine API bridge (`\\.\pipe\docker_engine`)**, and **three standalone `gpui-kit` desktop applications**.

> All host services (9P2000.L file server, WebDAV server, Agent Hub, Docker Named Pipe bridge, System Tray, and all 3 GPUI-Kit desktop UIs) enforce **`#![forbid(unsafe_code)]`** and compile with zero warnings under **`cargo clippy --all-targets` (`all = "deny"`)**.

---

## Key Highlights

- **Ultra-Low Background Footprint**:
  - Silent background daemon (`wintinyvm-ui --daemon`): **~11.5 MB RAM**
  - Taskbar system tray (`wsl-tray.exe`): **~11.3 MB RAM** with right-click quick controls to open UIs, stop all VMs, or completely exit with zero hidden processes
- **Native WHPX Performance (Measured on 2 vCPU / 2 GB RAM)**:
  - Ubuntu 24.04.5 LTS cold boot: **~4 seconds**
  - `ext4` sequential write throughput: **377 MB/s**
  - Full **LTP (Linux Test Project)** compliance: **1,756 tests executed, 99.3% effective pass rate** (0 hypervisor/VM defects)
- **Full Windows ↔ Linux Interoperability**:
  - **9P2000.L Host Mount**: Native `/mnt/c` mount with symlink support and real `df` disk space reporting
  - **Windows Explorer `🐧 Linux` Integration**: Built-in WebDAV server with automatic on-demand cold-boot wakeup
  - **Automatic Localhost Port Forwarding**: Linux listening IPv4/IPv6 TCP & UDP ports automatically bind on Windows `127.0.0.1` / `[::1]`
  - **DNS Tunneling, `.exe` Interop & `WSLENV`**: Run Windows `.exe` binaries seamlessly from Linux with bidirectional `WSLENV` mapping
  - **Native Docker Compatibility**: `docker.exe` / `wslc.exe` + full-duplex `\\.\pipe\docker_engine` named pipe + `:2375` REST API v1.41 (default base image: `debian:bookworm-slim`)

---

## Project Architecture

| Directory | Binary | Description |
|---|---|---|
| [`vm-ui/`](./vm-ui) | `wintinyvm-ui.exe` | Classic VM Workstation UI + `--daemon` engine (9P, WebDAV, Agent Hub, Docker Pipe) |
| [`wsl-cli/`](./wsl-cli) | `wsl.exe`, `wslc.exe`, `docker.exe` | WSL2-compatible CLI & OCI/Docker CLI with automatic Windows-to-Linux path translation |
| [`wsl-dashboard-ui/`](./wsl-dashboard-ui) | `wsl-dashboard.exe` | Standalone WSL distribution manager built with `gpui-kit` |
| [`docker-desktop-ui/`](./docker-desktop-ui) | `docker-desktop.exe` | Standalone Docker Desktop UI (Containers, Images, Volumes, Networks, Logs, Inspect, Stats) |
| [`wsl-tray/`](./wsl-tray) | `wsl-tray.exe` | Lightweight system tray icon with one-click VM shutdown and full daemon exit |
| [`wtl-agent/`](./wtl-agent) | `wtl-agent` (Linux ELF) | Multi-call guest daemon (`wtl-agent`, `wslpath`, `wslinfo`, `wtl-interop`) |
| [`crosvm/`](./crosvm) | `crosvm.exe` | Upstream [google/crosvm](https://github.com/google/crosvm) VMM submodule (BSD-3-Clause) |

---

## Non-Invasive Installation

`install.ps1` **never overwrites** an existing working `wsl` or `docker` installation by default. It probes your environment first and only registers commands/Explorer shortcuts when they are absent or non-functional (unless `-Force` is explicitly passed).

```powershell
# Safe install (preserves existing working WSL / Docker)
.\install.ps1

# Explicitly prioritize WinTinyLinux over broken/missing system WSL & Docker
.\install.ps1 -Force

# Cleanly uninstall (restores PATH, autostart, and Explorer sidebar)
.\install.ps1 -Uninstall
```

Prebuilt release binaries are available on the [Releases](https://github.com/abc15018045126/WinTinyLinux/releases) page.

---

## Building from Source

Requires Rust 1.85+ (Edition 2024) and the Windows MSVC toolchain:

```powershell
foreach ($proj in @("vm-ui", "wsl-cli", "wsl-dashboard-ui", "docker-desktop-ui", "wsl-tray")) {
    Push-Location $proj
    cargo clippy --all-targets
    cargo build --release
    Pop-Location
}
```

To build `crosvm.exe` from the [`crosvm`](./crosvm) submodule on Windows:

```powershell
git submodule update --init --depth 1 crosvm
cd crosvm
cargo build --release --no-default-features --features whpx,gpu,audio,net,slirp,qcow,balloon
```

*(Enable `net_util/guest-to-host-net-loopback` under the `slirp` feature in `crosvm/Cargo.toml` for guest-to-host `10.0.2.2` loopback access.)*

---

## License

First-party crates in this repository are licensed under the [MIT License](./LICENSE).
Upstream VMM submodule [`google/crosvm`](https://github.com/google/crosvm) is licensed under BSD-3-Clause.
