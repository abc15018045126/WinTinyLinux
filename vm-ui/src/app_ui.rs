use crate::backend::VmBackend;
use crate::vm_model::VmConfig;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Hardware,
    Options,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HardwareSection {
    Memory,
    Cpu,
    Disk,
    Kernel,
    Network,
    Display,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OptionSection {
    General,
    Power,
    Advanced,
}

struct SettingsDraft {
    vm_id: String,
    tab: SettingsTab,
    hw_section: HardwareSection,
    opt_section: OptionSection,
    memory_mb: u32,
    cpus: u32,
    os_family: String,
    network_mode: String,
    name_input: Entity<InputState>,
    os_version_input: Entity<InputState>,
    memory_input: Entity<InputState>,
    kernel_input: Entity<InputState>,
    initrd_input: Entity<InputState>,
    disk_input: Entity<InputState>,
    params_input: Entity<InputState>,
    work_dir_input: Entity<InputState>,
    desc_input: Entity<InputState>,
    crosvm_input: Entity<InputState>,
}

pub struct WorkstationApp {
    backend: Arc<dyn VmBackend>,
    shared_active_vm: Option<Arc<Mutex<Option<String>>>>,
    open_tabs: Vec<String>,
    active_tab: Option<String>,
    show_library: bool,
    status_notice: Option<String>,
    search_input: Entity<InputState>,
    console_input: Entity<InputState>,
    settings_draft: Option<SettingsDraft>,
    _subscriptions: Vec<Subscription>,
}

impl WorkstationApp {
    pub fn new(
        backend: Arc<dyn VmBackend>,
        shared_active_vm: Option<Arc<Mutex<Option<String>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_placeholder("在此处键入内容进行搜索", window, cx);
            s
        });
        let console_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_placeholder("输入 Linux 命令后按回车发送到虚拟机串口...", window, cx);
            s
        });

        let sub_enter = cx.subscribe_in(
            &console_input,
            window,
            |this, state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let cmd = state.read(cx).value().to_string();
                    let trimmed = cmd.trim().to_string();
                    if !trimmed.is_empty() {
                        if let Some(vm_id) = this.active_tab.clone()
                            && let Err(e) = this.backend.send_input(&vm_id, &trimmed) {
                                this.status_notice = Some(e);
                            }
                        state.update(cx, |s, cx| s.set_value("", window, cx));
                        cx.notify();
                    }
                }
            },
        );

        let sub_search = cx.subscribe(&search_input, |_this, _state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });

        // Poll backend (console output, AI focus requests, web state sync) every 300ms
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let keep_going = this
                .update(cx, |this, cx| {
                    this.backend.poll_tick();
                    if this.active_tab.is_none()
                        && let Some(first) = this.backend.vms().first() {
                            this.select_vm(first.id.clone(), cx);
                            return;
                        }
                    if let Some(vm_id) = this.backend.take_focus_request() {
                        this.select_vm(vm_id, cx);
                    } else {
                        cx.notify();
                    }
                })
                .is_ok();
            if !keep_going {
                break;
            }
        })
        .detach();

        let first_id = backend.vms().first().map(|v| v.id.clone());
        let open_tabs = first_id.iter().cloned().collect();
        if let Some(ref shared) = shared_active_vm {
            *shared.lock().unwrap() = first_id.clone();
        }

        Self {
            backend,
            shared_active_vm,
            open_tabs,
            active_tab: first_id,
            show_library: true,
            status_notice: None,
            search_input,
            console_input,
            settings_draft: None,
            _subscriptions: vec![sub_enter, sub_search],
        }
    }

    fn selected_vm(&self) -> Option<VmConfig> {
        let id = self.active_tab.as_ref()?;
        self.backend.vms().into_iter().find(|v| &v.id == id)
    }

    fn select_vm(&mut self, vm_id: String, cx: &mut Context<Self>) {
        if !self.open_tabs.contains(&vm_id) {
            self.open_tabs.push(vm_id.clone());
        }
        self.active_tab = Some(vm_id.clone());
        if let Some(ref shared) = self.shared_active_vm {
            *shared.lock().unwrap() = Some(vm_id);
        }
        self.status_notice = None;
        cx.notify();
    }

    fn close_tab(&mut self, vm_id: &str, cx: &mut Context<Self>) {
        self.open_tabs.retain(|id| id != vm_id);
        if self.active_tab.as_deref() == Some(vm_id) {
            self.active_tab = self.open_tabs.last().cloned();
            if let Some(ref shared) = self.shared_active_vm {
                *shared.lock().unwrap() = self.active_tab.clone();
            }
        }
        cx.notify();
    }

    fn start_active_vm(&mut self, cx: &mut Context<Self>) {
        let Some(vm) = self.selected_vm() else {
            return;
        };
        match self.backend.start_vm(&vm.id) {
            Ok(()) => self.status_notice = Some(format!("已启动 {} (WHPX)", vm.name)),
            Err(e) => self.status_notice = Some(e),
        }
        cx.notify();
    }

    fn stop_active_vm(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.active_tab.clone() else {
            return;
        };
        self.backend.stop_vm(&id);
        self.status_notice = Some("已关闭虚拟机电源".to_string());
        cx.notify();
    }

    fn restart_active_vm(&mut self, cx: &mut Context<Self>) {
        let Some(vm) = self.selected_vm() else {
            return;
        };
        self.backend.stop_vm(&vm.id);
        match self.backend.start_vm(&vm.id) {
            Ok(()) => self.status_notice = Some(format!("已重启 {}", vm.name)),
            Err(e) => self.status_notice = Some(e),
        }
        cx.notify();
    }

    fn create_new_vm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let existing = self.backend.vms();
        let idx = existing.len() + 1;
        let base_kernel = existing
            .first()
            .map(|v| v.kernel_path.clone())
            .unwrap_or_default();
        let base_initrd = existing
            .first()
            .map(|v| v.initrd_path.clone())
            .unwrap_or_default();
        let base_dir = existing
            .first()
            .map(|v| v.work_dir.clone())
            .unwrap_or_default();

        let id = format!("vm-{}", idx);
        let new_vm = VmConfig {
            id: id.clone(),
            name: format!("Linux 虚拟机 {}", idx),
            os_family: "Linux".to_string(),
            os_version: "Ubuntu 64 位".to_string(),
            memory_mb: 1024,
            cpus: 2,
            kernel_path: base_kernel,
            initrd_path: base_initrd,
            disk_path: String::new(),
            kernel_params: "console=ttyS0 no_timer_check rdinit=/bin/sh".to_string(),
            network_mode: "NAT".to_string(),
            description: "新建 crosvm + WHPX 虚拟机".to_string(),
            work_dir: base_dir,
            enable_gpu: false,
            enable_audio: false,
            enable_shared_fs: true,
            default_user: None,
            backend: "crosvm".to_string(),
            iso_path: String::new(),
        };
        let _ = self.backend.save_vm(None, new_vm);

        self.select_vm(id, cx);
        self.open_settings(SettingsTab::Hardware, HardwareSection::Memory, window, cx);
    }

    fn delete_active_vm(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.active_tab.clone() else {
            return;
        };
        self.backend.delete_vm(&id);
        self.open_tabs.retain(|t| t != &id);
        self.active_tab = self.open_tabs.last().cloned();
        self.status_notice = Some("已删除虚拟机配置".to_string());
        cx.notify();
    }

    fn open_settings(
        &mut self,
        tab: SettingsTab,
        hw_section: HardwareSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(vm) = self.selected_vm() else {
            return;
        };
        let crosvm_path = self.backend.crosvm_path();

        let make_input = |val: String,
                          placeholder: &'static str,
                          window: &mut Window,
                          cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut st = InputState::new(window, cx);
                st.set_placeholder(placeholder, window, cx);
                st.set_value(val, window, cx);
                st
            })
        };

        let draft = SettingsDraft {
            vm_id: vm.id.clone(),
            tab,
            hw_section,
            opt_section: OptionSection::General,
            memory_mb: vm.memory_mb,
            cpus: vm.cpus,
            os_family: vm.os_family.clone(),
            network_mode: vm.network_mode.clone(),
            name_input: make_input(vm.name, "虚拟机名称", window, cx),
            os_version_input: make_input(vm.os_version, "例如 Ubuntu 24.04 x64", window, cx),
            memory_input: make_input(vm.memory_mb.to_string(), "内存 (MB)", window, cx),
            kernel_input: make_input(vm.kernel_path, "vmlinuz 路径", window, cx),
            initrd_input: make_input(vm.initrd_path, "initramfs 路径（可选）", window, cx),
            disk_input: make_input(vm.disk_path, "磁盘镜像路径 (.raw / .qcow2)", window, cx),
            params_input: make_input(vm.kernel_params, "内核启动参数", window, cx),
            work_dir_input: make_input(vm.work_dir, "工作目录", window, cx),
            desc_input: make_input(vm.description, "虚拟机描述", window, cx),
            crosvm_input: make_input(crosvm_path, "crosvm.exe 路径", window, cx),
        };
        self.settings_draft = Some(draft);
        cx.notify();
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.settings_draft.take() else {
            return;
        };
        let name = draft.name_input.read(cx).value().trim().to_string();
        let os_version = draft.os_version_input.read(cx).value().trim().to_string();
        let mem_parsed = draft
            .memory_input
            .read(cx)
            .value()
            .trim()
            .parse::<u32>()
            .unwrap_or(draft.memory_mb)
            .clamp(128, 65536);
        let kernel_path = draft.kernel_input.read(cx).value().trim().to_string();
        let initrd_path = draft.initrd_input.read(cx).value().trim().to_string();
        let disk_path = draft.disk_input.read(cx).value().trim().to_string();
        let kernel_params = draft.params_input.read(cx).value().trim().to_string();
        let work_dir = draft.work_dir_input.read(cx).value().trim().to_string();
        let description = draft.desc_input.read(cx).value().trim().to_string();
        let crosvm_path = draft.crosvm_input.read(cx).value().trim().to_string();

        let vms = self.backend.vms();
        let existing = vms.iter().find(|v| v.id == draft.vm_id);
        let is_win = draft.os_family.eq_ignore_ascii_case("Windows");
        let updated = VmConfig {
            id: draft.vm_id,
            name: if name.is_empty() {
                "Linux VM".to_string()
            } else {
                name
            },
            os_family: draft.os_family,
            os_version,
            memory_mb: mem_parsed,
            cpus: draft.cpus,
            kernel_path,
            initrd_path,
            disk_path,
            kernel_params,
            network_mode: draft.network_mode,
            description,
            work_dir,
            enable_gpu: existing.map(|v| v.enable_gpu).unwrap_or(false),
            enable_audio: existing.map(|v| v.enable_audio).unwrap_or(false),
            enable_shared_fs: existing.map(|v| v.enable_shared_fs).unwrap_or(true),
            default_user: existing.and_then(|v| v.default_user.clone()),
            backend: existing
                .map(|v| v.backend.clone())
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| {
                    if is_win {
                        "virtualbox".to_string()
                    } else {
                        "crosvm".to_string()
                    }
                }),
            iso_path: existing.map(|v| v.iso_path.clone()).unwrap_or_default(),
        };
        let _ = self.backend.save_vm(Some(crosvm_path), updated);
        self.status_notice = Some("虚拟机设置已保存".to_string());
        cx.notify();
    }

    fn render_top_chrome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_running = self
            .active_tab
            .as_deref()
            .map(|id| self.backend.state(id).is_running())
            .unwrap_or(false);
        let has_vm = self.active_tab.is_some();

        v_flex()
            .w_full()
            .bg(rgb(0xF5F6F7))
            .border_b_1()
            .border_color(rgb(0xD4D4D4))
            .child(
                h_flex()
                    .h(px(26.))
                    .px_3()
                    .gap_4()
                    .items_center()
                    .border_b_1()
                    .border_color(rgb(0xE5E5E5))
                    .text_xs()
                    .text_color(rgb(0x222222))
                    .child("文件(F)")
                    .child("编辑(E)")
                    .child("查看(V)")
                    .child("虚拟机(M)")
                    .child("选项卡(T)")
                    .child("帮助(H)")
                    .child(div().flex_1())
                    .child(
                        div()
                            .px_2()
                            .py(px(2.))
                            .rounded(px(3.))
                            .bg(rgb(0xE8F3FF))
                            .text_color(rgb(0x0066CC))
                            .child("WHPX + slirp NAT · 同源桌面/网页/AI API (:18787)"),
                    ),
            )
            .child(
                h_flex()
                    .h(px(38.))
                    .px_2()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new("tb-new")
                            .small()
                            .ghost()
                            .label("+ 新建")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_new_vm(window, cx);
                            })),
                    )
                    .child(div().w(px(1.)).h(px(18.)).bg(rgb(0xD4D4D4)).mx_1())
                    .child(
                        Button::new("tb-start")
                            .small()
                            .ghost()
                            .label("▶ 开启")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_active_vm(cx);
                            })),
                    )
                    .child(
                        Button::new("tb-stop")
                            .small()
                            .ghost()
                            .label("■ 关机")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stop_active_vm(cx);
                            })),
                    )
                    .child(
                        Button::new("tb-restart")
                            .small()
                            .ghost()
                            .label("↻ 重启")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.restart_active_vm(cx);
                            })),
                    )
                    .child(div().w(px(1.)).h(px(18.)).bg(rgb(0xD4D4D4)).mx_1())
                    .child(
                        Button::new("tb-settings")
                            .small()
                            .ghost()
                            .label("⚙ 设置")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_settings(
                                    SettingsTab::Hardware,
                                    HardwareSection::Memory,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("tb-lib")
                            .small()
                            .ghost()
                            .label(if self.show_library {
                                "◧ 隐藏库"
                            } else {
                                "◧ 显示库"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_library = !this.show_library;
                                cx.notify();
                            })),
                    )
                    .when(has_vm && !active_running, |el| {
                        el.child(
                            Button::new("tb-delete")
                                .small()
                                .ghost()
                                .label("🗑 删除")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.delete_active_vm(cx);
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .when_some(self.status_notice.clone(), |el, msg| {
                        el.child(div().px_2().text_xs().text_color(rgb(0x444444)).child(msg))
                    }),
            )
    }

    fn render_library_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search_input.read(cx).value().to_lowercase();
        let vms: Vec<VmConfig> = self
            .backend
            .vms()
            .into_iter()
            .filter(|v| {
                query.is_empty()
                    || v.name.to_lowercase().contains(&query)
                    || v.os_version.to_lowercase().contains(&query)
            })
            .collect();

        v_flex()
            .w(px(235.))
            .h_full()
            .bg(rgb(0xFFFFFF))
            .border_r_1()
            .border_color(rgb(0xD4D4D4))
            .child(
                h_flex()
                    .h(px(26.))
                    .px_2()
                    .items_center()
                    .justify_between()
                    .bg(rgb(0xF0F0F0))
                    .border_b_1()
                    .border_color(rgb(0xD8D8D8))
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(rgb(0x333333))
                            .child("库"),
                    )
                    .child(
                        div()
                            .id("close-lib")
                            .cursor_pointer()
                            .px_1()
                            .text_xs()
                            .text_color(rgb(0x666666))
                            .child("×")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_library = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .p_1()
                    .border_b_1()
                    .border_color(rgb(0xE5E5E5))
                    .child(Input::new(&self.search_input).small()),
            )
            .child(
                v_flex()
                    .flex_1()
                    .p_1()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .px_2()
                            .py_1()
                            .gap_1()
                            .items_center()
                            .text_xs()
                            .font_semibold()
                            .text_color(rgb(0x333333))
                            .child("▾ 🖥 My Computer"),
                    )
                    .children(vms.into_iter().map(|vm| {
                        let is_selected = self.active_tab.as_deref() == Some(&vm.id);
                        let running = self.backend.state(&vm.id).is_running();
                        let vm_id = vm.id.clone();

                        h_flex()
                            .id(SharedString::from(format!("lib-vm-{}", vm.id)))
                            .pl_5()
                            .pr_2()
                            .py(px(5.))
                            .gap_2()
                            .items_center()
                            .rounded(px(2.))
                            .cursor_pointer()
                            .bg(if is_selected {
                                rgb(0xCCE8FF)
                            } else {
                                rgb(0xFFFFFF)
                            })
                            .hover(|s| {
                                s.bg(if is_selected {
                                    rgb(0xCCE8FF)
                                } else {
                                    rgb(0xF0F6FC)
                                })
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_vm(vm_id.clone(), cx);
                            }))
                            .child(
                                div()
                                    .w(px(8.))
                                    .h(px(8.))
                                    .rounded_full()
                                    .bg(if running {
                                        rgb(0x16A34A)
                                    } else {
                                        rgb(0xA3A3A3)
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x1A1A1A))
                                    .truncate()
                                    .child(vm.name),
                            )
                    })),
            )
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let all_vms = self.backend.vms();
        let tab_items: Vec<(String, String)> = self
            .open_tabs
            .iter()
            .filter_map(|id| {
                all_vms
                    .iter()
                    .find(|v| &v.id == id)
                    .map(|v| (v.id.clone(), v.name.clone()))
            })
            .collect();

        let is_home = self.active_tab.is_none();

        h_flex()
            .h(px(30.))
            .w_full()
            .px_1()
            .pt_1()
            .gap_1()
            .bg(rgb(0xECECEC))
            .border_b_1()
            .border_color(rgb(0xD4D4D4))
            .child(
                h_flex()
                    .id("tab-home")
                    .px_3()
                    .h_full()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .rounded_t(px(3.))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(if is_home {
                        rgb(0xC8C8C8)
                    } else {
                        rgb(0xDCDCDC)
                    })
                    .bg(if is_home {
                        rgb(0xFFFFFF)
                    } else {
                        rgb(0xE4E4E4)
                    })
                    .text_xs()
                    .text_color(rgb(0x222222))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_tab = None;
                        cx.notify();
                    }))
                    .child("🏠 主页"),
            )
            .children(tab_items.into_iter().map(|(id, name)| {
                let is_active = self.active_tab.as_deref() == Some(&id);
                let running = self.backend.state(&id).is_running();
                let id_select = id.clone();
                let id_close = id.clone();

                h_flex()
                    .id(SharedString::from(format!("tab-{}", id)))
                    .px_3()
                    .h_full()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .rounded_t(px(3.))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(if is_active {
                        rgb(0xC8C8C8)
                    } else {
                        rgb(0xDCDCDC)
                    })
                    .bg(if is_active {
                        rgb(0xFFFFFF)
                    } else {
                        rgb(0xE4E4E4)
                    })
                    .text_xs()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_vm(id_select.clone(), cx);
                    }))
                    .child(
                        div()
                            .w(px(7.))
                            .h(px(7.))
                            .rounded_full()
                            .bg(if running {
                                rgb(0x16A34A)
                            } else {
                                rgb(0x9CA3AF)
                            }),
                    )
                    .child(
                        div()
                            .font_semibold()
                            .text_color(rgb(0x1A1A1A))
                            .child(name),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("tab-close-{}", id)))
                            .px_1()
                            .text_color(rgb(0x777777))
                            .hover(|s| s.text_color(rgb(0xDC2626)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.close_tab(&id_close, cx);
                            }))
                            .child("×"),
                    )
            }))
    }

    fn render_home_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let vm_count = self.backend.vms().len();
        let crosvm_path = self.backend.crosvm_path();
        let running = self.backend.running_count();

        v_flex()
            .flex_1()
            .p_6()
            .gap_5()
            .bg(rgb(0xFFFFFF))
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_2xl()
                            .font_semibold()
                            .text_color(rgb(0x005A9E))
                            .child("WinTinyVM Workstation"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x555555))
                            .child("单一 GPUI-Kit 代码同时运行于 Windows 桌面与浏览器，底层 crosvm + WHPX + slirp NAT"),
                    ),
            )
            .child(
                h_flex()
                    .gap_4()
                    .child(
                        v_flex()
                            .id("home-create-vm")
                            .w(px(230.))
                            .p_4()
                            .gap_2()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(0xD4D4D4))
                            .bg(rgb(0xF9FAFB))
                            .hover(|s| s.bg(rgb(0xEFF6FF)).border_color(rgb(0x0066CC)))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_new_vm(window, cx);
                            }))
                            .child(
                                div()
                                    .text_lg()
                                    .font_semibold()
                                    .text_color(rgb(0x0066CC))
                                    .child("+ 创建新的虚拟机"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x555555))
                                    .child("配置 CPU、内存、内核或 Ubuntu 磁盘镜像"),
                            ),
                    )
                    .child(
                        v_flex()
                            .w(px(340.))
                            .p_4()
                            .gap_2()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(0xD4D4D4))
                            .bg(rgb(0xF9FAFB))
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(rgb(0x222222))
                                    .child("运行环境总览"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x444444))
                                    .child(format!("虚拟机总数：{} 台（运行中 {} 台）", vm_count, running)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x444444))
                                    .child(format!("底层引擎：{}", crosvm_path)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x0066CC))
                                    .child("AI 文本视图：GET http://127.0.0.1:18787/api/ui"),
                            ),
                    ),
            )
    }

    fn render_vm_tab(&self, vm: VmConfig, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.backend.state(&vm.id);
        let running = state.is_running();
        let pid = self.backend.pid(&vm.id);
        let console_lines = self.backend.console_lines(&vm.id);

        let device_row = |id: &'static str,
                          label: &'static str,
                          value: String,
                          section: HardwareSection,
                          cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .px_2()
                .py(px(5.))
                .items_center()
                .justify_between()
                .rounded(px(2.))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(0xE8F3FF)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_settings(SettingsTab::Hardware, section, window, cx);
                }))
                .child(div().text_xs().text_color(rgb(0x333333)).child(label))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x555555))
                        .max_w(px(155.))
                        .truncate()
                        .child(value),
                )
        };

        let quick_cmd_btn = |id: &'static str, cmd: &'static str, cx: &mut Context<Self>| {
            Button::new(id)
                .xsmall()
                .ghost()
                .label(cmd)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(vm_id) = this.active_tab.clone() {
                        if let Err(e) = this.backend.send_input(&vm_id, cmd) {
                            this.status_notice = Some(e);
                        }
                        cx.notify();
                    }
                }))
        };

        h_flex()
            .flex_1()
            .w_full()
            .bg(rgb(0xFFFFFF))
            .child(
                v_flex()
                    .w(px(290.))
                    .h_full()
                    .p_4()
                    .gap_4()
                    .border_r_1()
                    .border_color(rgb(0xE5E5E5))
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().text_xl().child("🖳"))
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_semibold()
                                            .text_color(rgb(0x005A9E))
                                            .child(vm.name.clone()),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .pl_2()
                                    .gap_1()
                                    .child(if running {
                                        div()
                                            .id("link-stop-vm")
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(rgb(0xDC2626))
                                            .hover(|s| s.underline())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.stop_active_vm(cx);
                                            }))
                                            .child("■ 关闭此虚拟机")
                                    } else {
                                        div()
                                            .id("link-start-vm")
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(rgb(0x0066CC))
                                            .hover(|s| s.underline())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.start_active_vm(cx);
                                            }))
                                            .child("▶ 开启此虚拟机")
                                    })
                                    .child(
                                        div()
                                            .id("link-edit-settings")
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(rgb(0x0066CC))
                                            .hover(|s| s.underline())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_settings(
                                                    SettingsTab::Hardware,
                                                    HardwareSection::Memory,
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child("⚙ 编辑虚拟机设置"),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .child(
                                div()
                                    .pb_1()
                                    .border_b_1()
                                    .border_color(rgb(0xE0E0E0))
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(rgb(0x005A9E))
                                    .child("▾ 设备"),
                            )
                            .child(device_row(
                                "dev-mem",
                                "内存",
                                vm.memory_label(),
                                HardwareSection::Memory,
                                cx,
                            ))
                            .child(device_row(
                                "dev-cpu",
                                "处理器",
                                format!("{} 核", vm.cpus),
                                HardwareSection::Cpu,
                                cx,
                            ))
                            .child(device_row(
                                "dev-disk",
                                "硬盘 (VirtIO)",
                                vm.disk_label(),
                                HardwareSection::Disk,
                                cx,
                            ))
                            .child(device_row(
                                "dev-kernel",
                                "Linux 内核",
                                std::path::Path::new(&vm.kernel_path)
                                    .file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_else(|| "未设置".to_string()),
                                HardwareSection::Kernel,
                                cx,
                            ))
                            .child(device_row(
                                "dev-net",
                                "网络适配器",
                                vm.network_mode.clone(),
                                HardwareSection::Network,
                                cx,
                            ))
                            .child(device_row(
                                "dev-disp",
                                "显示 / 串口",
                                "ttyS0 (实时控制台)".to_string(),
                                HardwareSection::Display,
                                cx,
                            )),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .pb_1()
                                    .border_b_1()
                                    .border_color(rgb(0xE0E0E0))
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(rgb(0x005A9E))
                                    .child("▾ 描述"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x555555))
                                    .child(if vm.description.is_empty() {
                                        "在此处键入对该虚拟机的描述。".to_string()
                                    } else {
                                        vm.description.clone()
                                    }),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .p_5()
                    .gap_4()
                    .child(
                        v_flex()
                            .flex_1()
                            .w_full()
                            .min_w_0()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(rgb(0x2B2F36))
                            .bg(rgb(0x0B0F14))
                            .overflow_hidden()
                            .child(if running || !console_lines.is_empty() {
                                let recent: Vec<String> = console_lines
                                    .iter()
                                    .rev()
                                    .take(26)
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .into_iter()
                                    .rev()
                                    .collect();
                                v_flex()
                                    .flex_1()
                                    .w_full()
                                    .min_w_0()
                                    .child(
                                        h_flex()
                                            .h(px(28.))
                                            .px_3()
                                            .items_center()
                                            .justify_between()
                                            .bg(rgb(0x161B22))
                                            .border_b_1()
                                            .border_color(rgb(0x2B2F36))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x4ADE80))
                                                    .child(if running {
                                                        format!(
                                                            "● ttyS0 实时控制台 (PID: {})",
                                                            pid.unwrap_or(0)
                                                        )
                                                    } else {
                                                        "○ 控制台历史输出 (已关机)".to_string()
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .child(quick_cmd_btn("q-uname", "uname -a", cx))
                                                    .child(quick_cmd_btn("q-ls", "ls -la /", cx))
                                                    .child(quick_cmd_btn("q-free", "free -m", cx))
                                                    .child(
                                                        Button::new("q-copy")
                                                            .xsmall()
                                                            .ghost()
                                                            .label("复制全部")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                if let Some(id) = &this.active_tab {
                                                                    let all = this.backend.console_lines(id).join("\n");
                                                                    cx.write_to_clipboard(ClipboardItem::new_string(all));
                                                                    this.status_notice = Some("已复制全部控制台输出到剪贴板".to_string());
                                                                    cx.notify();
                                                                }
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new("q-clear")
                                                            .xsmall()
                                                            .ghost()
                                                            .label("清屏")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                if let Some(id) = &this.active_tab {
                                                                    this.backend.clear_console(id);
                                                                    cx.notify();
                                                                }
                                                            })),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .w_full()
                                            .min_w_0()
                                            .p_3()
                                            .gap(px(2.))
                                            .overflow_hidden()
                                            .children(recent.into_iter().enumerate().map(|(idx, line)| {
                                                let color = if line.starts_with("[crosvm]") {
                                                    rgb(0x93C5FD)
                                                } else if line.starts_with("~ #")
                                                    || line.starts_with("root@")
                                                {
                                                    rgb(0x4ADE80)
                                                } else {
                                                    rgb(0xE5E7EB)
                                                };
                                                let copy_line = line.clone();
                                                div()
                                                    .id(SharedString::from(format!("cline-{}", idx)))
                                                    .w_full()
                                                    .whitespace_normal()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(rgb(0x161B22)))
                                                    .text_xs()
                                                    .text_color(color)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.write_to_clipboard(ClipboardItem::new_string(copy_line.clone()));
                                                        this.status_notice = Some("已复制该行到剪贴板".to_string());
                                                        cx.notify();
                                                    }))
                                                    .child(line)
                                            })),
                                    )
                                    .child(
                                        h_flex()
                                            .p_2()
                                            .gap_2()
                                            .items_center()
                                            .bg(rgb(0x161B22))
                                            .border_t_1()
                                            .border_color(rgb(0x2B2F36))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(rgb(0x4ADE80))
                                                    .child("~ #"),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .child(Input::new(&self.console_input).small()),
                                            )
                                            .child(
                                                Button::new("btn-send-cmd")
                                                    .small()
                                                    .primary()
                                                    .label("发送")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        let cmd = this
                                                            .console_input
                                                            .read(cx)
                                                            .value()
                                                            .trim()
                                                            .to_string();
                                                        if !cmd.is_empty() {
                                                            if let Some(id) = this.active_tab.clone()
                                                                && let Err(e) = this
                                                                    .backend
                                                                    .send_input(&id, &cmd)
                                                                {
                                                                    this.status_notice = Some(e);
                                                                }
                                                            this.console_input.update(cx, |s, cx| {
                                                                s.set_value("", window, cx);
                                                            });
                                                            cx.notify();
                                                        }
                                                    })),
                                            ),
                                    )
                            } else {
                                v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_3()
                                    .bg(rgb(0x14171C))
                                    .child(
                                        div()
                                            .text_base()
                                            .font_semibold()
                                            .text_color(rgb(0x9CA3AF))
                                            .child(format!("{} · 已关机", vm.name)),
                                    )
                                    .child(
                                        Button::new("screen-start-btn")
                                            .primary()
                                            .label("▶ 开启此虚拟机 (WHPX)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.start_active_vm(cx);
                                            })),
                                    )
                            }),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .pt_2()
                            .border_t_1()
                            .border_color(rgb(0xE0E0E0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(rgb(0x005A9E))
                                    .child("▾ 虚拟机详细信息"),
                            )
                            .child(
                                h_flex()
                                    .gap_6()
                                    .text_xs()
                                    .text_color(rgb(0x333333))
                                    .child(format!("状态：{}", state.label()))
                                    .child(format!("操作系统：{}", vm.os_version))
                                    .child("虚拟化引擎：crosvm + WHPX + slirp NAT"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x666666))
                                    .child(format!(
                                        "配置文件：{}",
                                        self.backend.config_file_display()
                                    )),
                            ),
                    ),
            )
    }

    fn render_settings_modal(
        &self,
        draft: &SettingsDraft,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_hw = draft.tab == SettingsTab::Hardware;
        let mem_presets: &[(u32, &str)] = &[
            (256, "256 MB"),
            (512, "512 MB"),
            (1024, "1 GB"),
            (2048, "2 GB"),
            (4096, "4 GB"),
            (8192, "8 GB"),
            (16384, "16 GB"),
        ];
        let cpu_presets: &[u32] = &[1, 2, 4, 8, 16];

        let left_hw_item = |id: &'static str,
                            label: &'static str,
                            summary: String,
                            section: HardwareSection,
                            active: bool,
                            cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .px_2()
                .py(px(6.))
                .items_center()
                .justify_between()
                .cursor_pointer()
                .bg(if active { rgb(0xCCE8FF) } else { rgb(0xFFFFFF) })
                .hover(|s| s.bg(if active { rgb(0xCCE8FF) } else { rgb(0xF3F4F6) }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(d) = this.settings_draft.as_mut() {
                        d.hw_section = section;
                        cx.notify();
                    }
                }))
                .child(div().text_xs().text_color(rgb(0x111111)).child(label))
                .child(div().text_xs().text_color(rgb(0x555555)).child(summary))
        };

        let left_opt_item = |id: &'static str,
                             label: &'static str,
                             section: OptionSection,
                             active: bool,
                             cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .px_2()
                .py(px(6.))
                .items_center()
                .cursor_pointer()
                .bg(if active { rgb(0xCCE8FF) } else { rgb(0xFFFFFF) })
                .hover(|s| s.bg(if active { rgb(0xCCE8FF) } else { rgb(0xF3F4F6) }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(d) = this.settings_draft.as_mut() {
                        d.opt_section = section;
                        cx.notify();
                    }
                }))
                .child(div().text_xs().text_color(rgb(0x111111)).child(label))
        };

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0., 0., 0., 0.35))
            .child(
                v_flex()
                    .w(px(760.))
                    .h(px(540.))
                    .bg(rgb(0xF3F3F3))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(rgb(0xB0B0B0))
                    .shadow_lg()
                    .child(
                        h_flex()
                            .h(px(34.))
                            .px_3()
                            .items_center()
                            .justify_between()
                            .bg(rgb(0xFFFFFF))
                            .border_b_1()
                            .border_color(rgb(0xDFDFDF))
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(rgb(0x1A1A1A))
                                    .child("虚拟机设置"),
                            )
                            .child(
                                div()
                                    .id("modal-close-x")
                                    .cursor_pointer()
                                    .px_2()
                                    .text_sm()
                                    .text_color(rgb(0x555555))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings_draft = None;
                                        cx.notify();
                                    }))
                                    .child("×"),
                            ),
                    )
                    .child(
                        h_flex()
                            .px_3()
                            .pt_2()
                            .gap_1()
                            .child(
                                div()
                                    .id("stab-hw")
                                    .px_3()
                                    .py_1()
                                    .cursor_pointer()
                                    .rounded_t(px(3.))
                                    .border_t_1()
                                    .border_l_1()
                                    .border_r_1()
                                    .border_color(rgb(0xCCCCCC))
                                    .bg(if is_hw { rgb(0xFFFFFF) } else { rgb(0xE8E8E8) })
                                    .text_xs()
                                    .font_semibold()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(d) = this.settings_draft.as_mut() {
                                            d.tab = SettingsTab::Hardware;
                                            cx.notify();
                                        }
                                    }))
                                    .child("硬件"),
                            )
                            .child(
                                div()
                                    .id("stab-opt")
                                    .px_3()
                                    .py_1()
                                    .cursor_pointer()
                                    .rounded_t(px(3.))
                                    .border_t_1()
                                    .border_l_1()
                                    .border_r_1()
                                    .border_color(rgb(0xCCCCCC))
                                    .bg(if !is_hw { rgb(0xFFFFFF) } else { rgb(0xE8E8E8) })
                                    .text_xs()
                                    .font_semibold()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(d) = this.settings_draft.as_mut() {
                                            d.tab = SettingsTab::Options;
                                            cx.notify();
                                        }
                                    }))
                                    .child("选项"),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .mx_3()
                            .mb_2()
                            .p_3()
                            .gap_4()
                            .bg(rgb(0xFFFFFF))
                            .border_1()
                            .border_color(rgb(0xCCCCCC))
                            .child(
                                v_flex()
                                    .w(px(230.))
                                    .h_full()
                                    .border_1()
                                    .border_color(rgb(0xD4D4D4))
                                    .bg(rgb(0xFFFFFF))
                                    .child(if is_hw {
                                        v_flex()
                                            .child(left_hw_item(
                                                "hw-mem",
                                                "内存",
                                                format!("{} MB", draft.memory_mb),
                                                HardwareSection::Memory,
                                                draft.hw_section == HardwareSection::Memory,
                                                cx,
                                            ))
                                            .child(left_hw_item(
                                                "hw-cpu",
                                                "处理器",
                                                format!("{} 核", draft.cpus),
                                                HardwareSection::Cpu,
                                                draft.hw_section == HardwareSection::Cpu,
                                                cx,
                                            ))
                                            .child(left_hw_item(
                                                "hw-disk",
                                                "硬盘 (VirtIO)",
                                                "磁盘镜像".to_string(),
                                                HardwareSection::Disk,
                                                draft.hw_section == HardwareSection::Disk,
                                                cx,
                                            ))
                                            .child(left_hw_item(
                                                "hw-kernel",
                                                "内核与 Initrd",
                                                "bzImage".to_string(),
                                                HardwareSection::Kernel,
                                                draft.hw_section == HardwareSection::Kernel,
                                                cx,
                                            ))
                                            .child(left_hw_item(
                                                "hw-net",
                                                "网络适配器",
                                                draft.network_mode.clone(),
                                                HardwareSection::Network,
                                                draft.hw_section == HardwareSection::Network,
                                                cx,
                                            ))
                                            .child(left_hw_item(
                                                "hw-disp",
                                                "显示与串口",
                                                "ttyS0".to_string(),
                                                HardwareSection::Display,
                                                draft.hw_section == HardwareSection::Display,
                                                cx,
                                            ))
                                    } else {
                                        v_flex()
                                            .child(left_opt_item(
                                                "opt-gen",
                                                "常规",
                                                OptionSection::General,
                                                draft.opt_section == OptionSection::General,
                                                cx,
                                            ))
                                            .child(left_opt_item(
                                                "opt-pwr",
                                                "电源与描述",
                                                OptionSection::Power,
                                                draft.opt_section == OptionSection::Power,
                                                cx,
                                            ))
                                            .child(left_opt_item(
                                                "opt-adv",
                                                "高级 (crosvm 引擎)",
                                                OptionSection::Advanced,
                                                draft.opt_section == OptionSection::Advanced,
                                                cx,
                                            ))
                                    }),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .h_full()
                                    .p_3()
                                    .gap_3()
                                    .border_1()
                                    .border_color(rgb(0xE0E0E0))
                                    .bg(rgb(0xFAFAFA))
                                    .child(if is_hw {
                                        match draft.hw_section {
                                            HardwareSection::Memory => v_flex()
                                                .gap_3()
                                                .child(div().text_sm().font_semibold().child("内存"))
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(div().text_xs().child("此虚拟机的内存(M):"))
                                                        .child(
                                                            div().w(px(120.)).child(
                                                                Input::new(&draft.memory_input)
                                                                    .small(),
                                                            ),
                                                        )
                                                        .child(div().text_xs().child("MB")),
                                                )
                                                .child(
                                                    h_flex().flex_wrap().gap_2().children(
                                                        mem_presets.iter().map(|&(mb, label)| {
                                                            let active = draft.memory_mb == mb;
                                                            let mut btn = Button::new(
                                                                SharedString::from(format!(
                                                                    "mem-{}",
                                                                    mb
                                                                )),
                                                            )
                                                            .small()
                                                            .label(label);
                                                            btn = if active {
                                                                btn.primary()
                                                            } else {
                                                                btn.secondary()
                                                            };
                                                            btn.on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    if let Some(d) = this
                                                                        .settings_draft
                                                                        .as_mut()
                                                                    {
                                                                        d.memory_mb = mb;
                                                                        d.memory_input.update(
                                                                            cx,
                                                                            |s, cx| {
                                                                                s.set_value(
                                                                                    mb.to_string(),
                                                                                    window,
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        );
                                                                        cx.notify();
                                                                    }
                                                                },
                                                            ))
                                                        }),
                                                    ),
                                                ),
                                            HardwareSection::Cpu => v_flex()
                                                .gap_3()
                                                .child(div().text_sm().font_semibold().child("处理器"))
                                                .child(h_flex().gap_2().children(
                                                    cpu_presets.iter().map(|&c| {
                                                        let active = draft.cpus == c;
                                                        let mut btn = Button::new(
                                                            SharedString::from(format!("cpu-{}", c)),
                                                        )
                                                        .small()
                                                        .label(format!("{} 核", c));
                                                        btn = if active {
                                                            btn.primary()
                                                        } else {
                                                            btn.secondary()
                                                        };
                                                        btn.on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let Some(d) =
                                                                    this.settings_draft.as_mut()
                                                                {
                                                                    d.cpus = c;
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                    }),
                                                )),
                                            HardwareSection::Disk => v_flex()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_semibold()
                                                        .child("硬盘 (VirtIO Block)"),
                                                )
                                                .child(Input::new(&draft.disk_input).small()),
                                            HardwareSection::Kernel => v_flex()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_semibold()
                                                        .child("Linux 内核与 Initrd"),
                                                )
                                                .child(div().text_xs().child("内核路径 (vmlinuz):"))
                                                .child(Input::new(&draft.kernel_input).small())
                                                .child(div().text_xs().child("Initrd 路径:"))
                                                .child(Input::new(&draft.initrd_input).small())
                                                .child(div().text_xs().child("内核启动参数:"))
                                                .child(Input::new(&draft.params_input).small()),
                                            HardwareSection::Network => v_flex()
                                                .gap_3()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_semibold()
                                                        .child("网络适配器"),
                                                )
                                                .child(h_flex().gap_2().children(
                                                    ["NAT", "仅主机", "禁用"].iter().map(|&mode| {
                                                        let active = draft.network_mode == mode;
                                                        let mut btn = Button::new(
                                                            SharedString::from(format!(
                                                                "net-{}",
                                                                mode
                                                            )),
                                                        )
                                                        .small()
                                                        .label(mode);
                                                        btn = if active {
                                                            btn.primary()
                                                        } else {
                                                            btn.secondary()
                                                        };
                                                        btn.on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let Some(d) =
                                                                    this.settings_draft.as_mut()
                                                                {
                                                                    d.network_mode =
                                                                        mode.to_string();
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                    }),
                                                )),
                                            HardwareSection::Display => v_flex()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_semibold()
                                                        .child("显示与串口控制台"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(0x555555))
                                                        .child("ttyS0 实时串口同步到桌面端、网页端与 AI API。"),
                                                ),
                                        }
                                    } else {
                                        match draft.opt_section {
                                            OptionSection::General => v_flex()
                                                .gap_2()
                                                .child(div().text_sm().font_semibold().child("常规"))
                                                .child(div().text_xs().child("虚拟机名称(N):"))
                                                .child(Input::new(&draft.name_input).small())
                                                .child(div().text_xs().child("版本(V):"))
                                                .child(Input::new(&draft.os_version_input).small())
                                                .child(div().text_xs().child("工作目录(D):"))
                                                .child(Input::new(&draft.work_dir_input).small()),
                                            OptionSection::Power => v_flex()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_semibold()
                                                        .child("电源与描述"),
                                                )
                                                .child(Input::new(&draft.desc_input).small()),
                                            OptionSection::Advanced => v_flex()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_semibold()
                                                        .child("底层引擎设置 (crosvm + WHPX)"),
                                                )
                                                .child(Input::new(&draft.crosvm_input).small()),
                                        }
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .h(px(44.))
                            .px_3()
                            .gap_2()
                            .items_center()
                            .justify_end()
                            .child(
                                Button::new("modal-ok")
                                    .small()
                                    .primary()
                                    .label("确定")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_settings(cx);
                                    })),
                            )
                            .child(
                                Button::new("modal-cancel")
                                    .small()
                                    .secondary()
                                    .label("取消")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings_draft = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
    }
}

impl Render for WorkstationApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected_vm = self.selected_vm();

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0xFFFFFF))
            .text_color(rgb(0x1A1A1A))
            .child(self.render_top_chrome(cx))
            .child(
                h_flex()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .when(self.show_library, |el| {
                        el.child(self.render_library_sidebar(cx))
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .overflow_hidden()
                            .child(self.render_tab_bar(cx))
                            .child(if let Some(vm) = selected_vm {
                                self.render_vm_tab(vm, cx).into_any_element()
                            } else {
                                self.render_home_tab(cx).into_any_element()
                            }),
                    ),
            )
            .when_some(self.settings_draft.as_ref(), |el, draft| {
                el.child(self.render_settings_modal(draft, cx))
            })
    }
}
