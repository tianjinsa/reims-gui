use crate::reims::{CreateSourceMode, CreateVmForm, format_bytes};
use crate::updater::{self, ReleaseAssetInfo};
use crate::{NavPage, ReimsGuiApp, VmManageTab};
use cpui::{FileDialog, IconName, Ui};
use std::path::{Path, PathBuf};

impl ReimsGuiApp {
    pub(crate) fn render_vm_manage(&mut self, ui: &mut Ui<'_>) {
        // Consume native file/folder picker results for VM creation
        if let Some([path]) = ui.file_dialog_result("pick-create-image") {
            self.create_form.image_path = path.to_string_lossy().to_string();
            // Suggest a VM name from filename if name is still blank
            if self.create_form.name.trim().is_empty()
                && let Some(stem) = path.file_stem()
            {
                let suggested: String = stem
                    .to_string_lossy()
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect();
                let trimmed = suggested.trim_matches('-').to_string();
                if !trimmed.is_empty() {
                    self.create_form.name = trimmed;
                }
            }
        }
        if let Some([path]) = ui.file_dialog_result("pick-create-opencore") {
            self.create_form.opencore_path = path.to_string_lossy().to_string();
        }
        if let Some([path]) = ui.file_dialog_result("pick-create-dir") {
            self.create_form.custom_dir = path.to_string_lossy().to_string();
        }

        ui.column().gap(2).children(|ui| {
            ui.title("虚拟机生命周期管理");
            ui.text("基于您自备的 macOS 镜像创建新虚拟机、弹出安装镜像或安全删除已有虚拟机。")
                .text_sm()
                .muted();
        });

        if !self.env.is_ctl_available() {
            ui.alert("尚未检测到 reims-ctl.exe，请先前往「组件与更新」页面一键下载安装 reims-vgpu 内核。")
                .title("缺少 reims-vgpu 组件")
                .warning();
            if ui
                .button("前往下载安装 reims-vgpu")
                .primary()
                .icon(IconName::Download)
                .clicked()
            {
                self.page = NavPage::Updater;
            }
            return;
        }

        const VTABS: [(VmManageTab, &str); 2] = [
            (VmManageTab::Create, "新建虚拟机（自备 macOS 镜像）"),
            (VmManageTab::ManageDelete, "已有虚拟机与删除"),
        ];
        ui.tabs(&mut self.vm_manage_tab, &VTABS);

        match self.vm_manage_tab {
            VmManageTab::Create => self.render_vm_create_form(ui),
            VmManageTab::ManageDelete => self.render_vm_list_delete(ui),
        }
    }

    fn render_vm_create_form(&mut self, ui: &mut Ui<'_>) {
        let busy = self.busy_action.is_some();

        // 1. Name & User-provided macOS Image Source
        ui.card().w_fill().children(|ui| {
            ui.heading("1. 虚拟机名称与 macOS 镜像（由用户提供）");
            ui.text("支持两种创建方式：① 挂载您准备好的 macOS 安装/恢复镜像（.dmg / .img）全新安装；② 直接导入已装好系统的虚拟磁盘（.qcow2 / .vmdk / .vdi / .raw）。OpenCore 引导与 OVMF 固件将由 reims-ctl 自动生成。")
                .text_sm()
                .muted();

            ui.flow().gap(10).items_center().w_fill().children(|ui| {
                ui.text("虚拟机名称：").text_sm();
                ui.text_input(&mut self.create_form.name)
                    .placeholder("如 macos-15 或 macos-dev")
                    .w(230);
                let default_vms_dir = self.env.data_dir.join("vms");
                ui.text(format!(
                    "自定义存放目录（留空默认 {}\\<名称>）：",
                    default_vms_dir.display()
                ))
                    .text_sm()
                    .muted();
            });

            ui.flow().gap(8).items_center().w_fill().children(|ui| {
                ui.text_input(&mut self.create_form.custom_dir)
                    .placeholder("留空使用默认数据目录（推荐）")
                    .w(380);
                if ui
                    .button("选择目录…")
                    .outline()
                    .small()
                    .icon(IconName::FolderOpen)
                    .clicked()
                {
                    ui.show_file_dialog(
                        "pick-create-dir",
                        FileDialog::open_folder().title("选择新虚拟机的存放目录"),
                    );
                }
                if !self.create_form.custom_dir.is_empty()
                    && ui.button("恢复默认").ghost().small().clicked()
                {
                    self.create_form.custom_dir.clear();
                }
            });

            ui.separator();

            const MODES: [(CreateSourceMode, &str); 2] = [
                (
                    CreateSourceMode::Installer,
                    "从安装镜像新建（BaseSystem.dmg / 安装 DMG / IMG）",
                ),
                (
                    CreateSourceMode::ExistingDisk,
                    "从已有虚拟磁盘导入（QCOW2 / VMDK / VDI / VHD / RAW）",
                ),
            ];
            ui.tabs(&mut self.create_form.source_mode, &MODES);

            // File picker for user-provided image
            let is_installer = self.create_form.source_mode == CreateSourceMode::Installer;
            ui.column().gap(6).w_fill().children(|ui| {
                ui.text(if is_installer {
                    "选择您的 macOS 安装镜像文件（.dmg / .img / .iso）："
                } else {
                    "选择您的已有 macOS 虚拟磁盘文件（.qcow2 / .raw / .vmdk / .vdi / .vhd）："
                })
                .font_medium();

                ui.flow().gap(8).items_center().w_fill().children(|ui| {
                    ui.text_input(&mut self.create_form.image_path)
                        .placeholder(if is_installer {
                            "例如 E:\\Images\\BaseSystem.dmg 或 macOS.img"
                        } else {
                            "例如 E:\\Images\\macos-disk.qcow2 或 .vmdk"
                        })
                        .w(440);
                    if ui
                        .button("浏览选择镜像…")
                        .primary()
                        .small()
                        .icon(IconName::FolderOpen)
                        .clicked()
                    {
                        let dialog = if is_installer {
                            FileDialog::open_file()
                                .title("选择 macOS 安装镜像 (DMG / IMG)")
                                .filter("macOS 安装镜像", &["dmg", "img", "iso", "raw"])
                                .filter("所有文件", &["*"])
                        } else {
                            FileDialog::open_file()
                                .title("选择已有 macOS 虚拟磁盘")
                                .filter("虚拟磁盘镜像", &["qcow2", "raw", "img", "vmdk", "vdi", "vhd", "vhdx"])
                                .filter("所有文件", &["*"])
                        };
                        ui.show_file_dialog("pick-create-image", dialog);
                    }
                });
            });

            if is_installer {
                // Disk size & installer language
                ui.column().gap(6).w_fill().children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.text("新建虚拟磁盘容量（qcow2 精简置备，按实际占用增长）")
                                .font_medium();
                            ui.badge(format!("{} GB", self.create_form.disk_size_gb))
                                .primary();
                        });
                    ui.slider(&mut self.create_form.disk_size_gb, 64..=512)
                        .w_fill();
                    ui.flow().gap(6).children(|ui| {
                        for preset in [64u32, 128, 256, 512] {
                            let btn = ui.button(format!("{preset} GB")).small();
                            let clicked = if self.create_form.disk_size_gb == preset {
                                btn.primary().clicked()
                            } else {
                                btn.outline().clicked()
                            };
                            if clicked {
                                self.create_form.disk_size_gb = preset;
                            }
                        }
                    });
                });

                ui.flow().gap(10).items_center().children(|ui| {
                    ui.text("安装器默认语言 (prev-lang)：").text_sm();
                    const LANGS: [(&str, &str); 3] = [
                        ("zh-Hans:252", "简体中文 (zh-Hans:252)"),
                        ("en-US:0", "English (en-US:0)"),
                        ("", "留空（开机手动选择）"),
                    ];
                    let lang_opts: Vec<(String, String)> = LANGS
                        .iter()
                        .map(|(v, l)| ((*v).to_string(), (*l).to_string()))
                        .collect();
                    ui.select(&mut self.create_form.prev_lang, &lang_opts).w(240);
                });
            } else {
                // Existing disk mode options
                ui.switch(
                    &mut self.create_form.disk_in_place,
                    "原地直接使用该磁盘（in-place，不复制文件；关闭则复制/转换为 qcow2 存入虚拟机目录）",
                );
                ui.flow().gap(8).items_center().w_fill().children(|ui| {
                    ui.text("自定义 OpenCore 镜像（可选，留空自动生成）：").text_sm();
                    ui.text_input(&mut self.create_form.opencore_path)
                        .placeholder("留空自动生成（推荐）")
                        .w(300);
                    if ui
                        .button("选择 OpenCore…")
                        .outline()
                        .small()
                        .icon(IconName::FolderOpen)
                        .clicked()
                    {
                        ui.show_file_dialog(
                            "pick-create-opencore",
                            FileDialog::open_file()
                                .title("选择 OpenCore 镜像（可选）")
                                .filter("磁盘/镜像", &["qcow2", "img", "raw"]),
                        );
                    }
                });
            }
        });

        // 2. Hardware configuration
        ui.card().w_fill().children(|ui| {
            ui.heading("2. 硬件与显示配置");

            ui.row().gap(16).w_fill().children(|ui| {
                ui.column().gap(6).w_fill().children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.text("vCPU 核心数").font_medium();
                            ui.badge(format!("{} 核", self.create_form.cpus)).primary();
                        });
                    ui.slider(&mut self.create_form.cpus, 2..=24).w_fill();
                    ui.flow().gap(6).children(|ui| {
                        for p in [4u32, 8, 12, 16] {
                            let btn = ui.button(format!("{p} 核")).small();
                            let clicked = if self.create_form.cpus == p {
                                btn.primary().clicked()
                            } else {
                                btn.outline().clicked()
                            };
                            if clicked {
                                self.create_form.cpus = p;
                            }
                        }
                    });
                });

                ui.column().gap(6).w_fill().children(|ui| {
                    ui.row()
                        .w_fill()
                        .justify_between()
                        .items_center()
                        .children(|ui| {
                            ui.text("内存大小").font_medium();
                            ui.badge(format!("{} GB", self.create_form.memory_gb))
                                .primary();
                        });
                    ui.slider(&mut self.create_form.memory_gb, 4..=24).w_fill();
                    ui.flow().gap(6).children(|ui| {
                        for p in [8u32, 12, 16, 20] {
                            let btn = ui.button(format!("{p} GB")).small();
                            let clicked = if self.create_form.memory_gb == p {
                                btn.primary().clicked()
                            } else {
                                btn.outline().clicked()
                            };
                            if clicked {
                                self.create_form.memory_gb = p;
                            }
                        }
                    });
                });
            });

            ui.separator();

            ui.flow().gap(10).items_center().w_fill().children(|ui| {
                ui.text("分辨率：").text_sm();
                ui.text_input(&mut self.create_form.resolution)
                    .placeholder("1920x1080")
                    .w(150);
                for preset in ["1920x1080", "2560x1440", "16:9"] {
                    if ui.button(preset).outline().small().clicked() {
                        self.create_form.resolution = preset.into();
                    }
                }
                ui.text("显卡：").text_sm();
                let gpu_items: Vec<(String, String)> = self
                    .gpus
                    .iter()
                    .map(|g| (g.value.clone(), g.label.clone()))
                    .collect();
                ui.select(&mut self.create_form.gpu, &gpu_items).w(280);
            });

            ui.flow().gap(20).children(|ui| {
                ui.switch(&mut self.create_form.audio, "启用音频");
                ui.switch(&mut self.create_form.logs, "启用运行日志");
                ui.switch(&mut self.create_form.network, "启用 NAT 网络（离线安装可暂时关闭）");
            });
        });

        // 3. Network forwards & convenience presets
        ui.card().w_fill().children(|ui| {
            ui.heading("3. 端口转发与快捷集成");

            ui.flow().gap(18).children(|ui| {
                ui.switch(
                    &mut self.create_form.setup_recommended_forwards,
                    "自动配置 SSH 转发",
                );
                if self.create_form.setup_recommended_forwards {
                    ui.switch(
                        &mut self.create_form.add_vnc_smb_localsend,
                        "同时转发 VNC / SMB / LocalSend",
                    );
                    ui.switch(&mut self.create_form.allow_lan, "允许局域网访问");
                }
            });

            if self.create_form.setup_recommended_forwards {
                ui.text("多台虚拟机同时运行时请使用不同宿主机端口（如已有 macos-26 占用 22/5900/1445/53318，新机器默认已错开为 2222/5901/1446/53319）：")
                    .text_sm()
                    .muted();
                ui.flow().gap(10).items_center().children(|ui| {
                    ui.text("SSH 端口：").text_sm();
                    ui.text_input(&mut self.create_form.ssh_port).w(80);
                    if self.create_form.add_vnc_smb_localsend {
                        ui.text("VNC：").text_sm();
                        ui.text_input(&mut self.create_form.vnc_port).w(80);
                        ui.text("SMB：").text_sm();
                        ui.text_input(&mut self.create_form.smb_port).w(80);
                        ui.text("LocalSend：").text_sm();
                        ui.text_input(&mut self.create_form.localsend_port).w(85);
                    }
                });
            }

            ui.separator();

            ui.flow().gap(20).children(|ui| {
                ui.switch(
                    &mut self.create_form.enable_host_drop,
                    "自动启用窗口拖放上传（方案三）",
                );
                ui.switch(&mut self.create_form.start_after_create, "创建完成后立即启动");
            });
        });

        // Action bar
        ui.row().gap(10).items_center().children(|ui| {
            let can_submit = !busy
                && !self.create_form.name.trim().is_empty()
                && !self.create_form.image_path.trim().is_empty();
            if ui
                .button("立即创建虚拟机")
                .primary()
                .icon(IconName::Plus)
                .disabled(!can_submit)
                .clicked()
            {
                let form = self.create_form.clone();
                let new_name = form.name.trim().to_string();
                self.pending_select_after_create = Some(new_name.clone());
                self.run_bg_action(format!("创建虚拟机 {new_name}"), true, move |env| {
                    env.create_vm(&form)
                });
            }
            if ui.button("重置表单").ghost().disabled(busy).clicked() {
                self.create_form = CreateVmForm::default();
            }
            if busy {
                ui.text("正在转换镜像并创建虚拟机，过程可能需要数十秒，请查看操作记录…")
                    .text_sm()
                    .muted();
            }
        });
    }

    fn render_vm_list_delete(&mut self, ui: &mut Ui<'_>) {
        let busy = self.busy_action.is_some();

        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.heading("已有虚拟机列表");
                    ui.row().gap(12).items_center().children(|ui| {
                        ui.switch(
                            &mut self.delete_keep_files,
                            "删除时保留磁盘与目录文件 (--keep-files)",
                        );
                        if ui
                            .button("刷新列表")
                            .outline()
                            .small()
                            .icon(IconName::Refresh)
                            .clicked()
                        {
                            self.trigger_refresh(true);
                        }
                    });
                });

            if !self.delete_keep_files {
            ui.text("注意：当前未开启「保留磁盘文件」，删除虚拟机时将彻底移除其目录及 disk.qcow2 磁盘以释放磁盘空间，操作不可撤销。")
                .text_sm()
                .muted();
            }

            ui.separator();

            if self.vms.is_empty() {
                ui.empty("还没有任何虚拟机")
                    .icon(IconName::Cube)
                    .description("切到上方「新建虚拟机」标签，选择您的 macOS 镜像即可开始创建。");
            } else {
                let vms = self.vms.clone();
                for vm in vms {
                    let is_selected = vm.name == self.selected_vm;
                    let is_running = vm.state == "running";
                    let has_installer = is_selected
                        && self
                            .detail
                            .as_ref()
                            .is_some_and(|d| !d.installer.is_empty() && d.installer != "none");
                    let vm_dir = self.env.data_dir.join("vms").join(&vm.name);

                    ui.key(&vm.name, |ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(6)
                            .children(|ui| {
                                ui.column().gap(2).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text(&vm.name).font_semibold();
                                        if is_running {
                                            ui.badge("运行中").success();
                                        } else {
                                            ui.badge("已关机");
                                        }
                                        if is_selected {
                                            ui.badge("当前选中").primary();
                                        }
                                    });
                                    ui.text(vm_dir.display().to_string())
                                        .text_sm()
                                        .muted()
                                        .mono();
                                });

                                ui.row().gap(6).children(|ui| {
                                    if !is_selected
                                        && ui
                                            .button("切换操作")
                                            .outline()
                                            .small()
                                            .clicked()
                                    {
                                        self.select_vm(&vm.name);
                                        self.page = NavPage::Dashboard;
                                    }
                                    if has_installer
                                        && ui
                                            .button("弹出安装镜像")
                                            .outline()
                                            .small()
                                            .disabled(busy)
                                            .clicked()
                                    {
                                        let name = vm.name.clone();
                                        self.run_bg_action(
                                            format!("弹出 {name} 安装镜像"),
                                            false,
                                            move |env| env.eject_installer(&name),
                                        );
                                    }
                                    if ui
                                        .button("打开目录")
                                        .outline()
                                        .small()
                                        .icon(IconName::FolderOpen)
                                        .clicked()
                                    {
                                        let _ = self.env.open_folder(&vm_dir);
                                    }
                                    if ui
                                        .button("删除虚拟机")
                                        .danger()
                                        .small()
                                        .icon(IconName::Trash)
                                        .disabled(busy)
                                        .clicked()
                                    {
                                        self.pending_delete_vm = Some((vm.name.clone(), is_running));
                                        ui.open_dialog("vm-delete-confirm");
                                    }
                                });
                            });
                        ui.separator();
                    });
                }
            }
        });

        // Danger confirmation dialog for deleting a VM
        let (del_name, del_running) = self
            .pending_delete_vm
            .clone()
            .unwrap_or_else(|| (String::new(), false));
        let desc = if self.delete_keep_files {
            if del_running {
                "该虚拟机正在运行，确认后将先强制停止再从列表移除，但会保留目录和磁盘文件（--keep-files）。"
            } else {
                "确认从虚拟机列表中移除该虚拟机？磁盘与目录文件将被保留（--keep-files）。"
            }
        } else if del_running {
            "该虚拟机正在运行！确认后将先强制停止进程，并彻底删除虚拟机目录及所有磁盘/快照文件，无法恢复！"
        } else {
            "确认彻底删除该虚拟机及其整个目录、disk.qcow2 磁盘与所有快照？此操作无法撤销！"
        };
        if ui
            .alert_dialog("vm-delete-confirm", format!("确认删除虚拟机「{del_name}」？"))
            .description(desc)
            .confirm(if self.delete_keep_files {
                "移除记录（保留文件）"
            } else {
                "彻底删除虚拟机"
            })
            .danger()
            .confirmed()
        {
            if let Some((name, was_running)) = self.pending_delete_vm.take() {
                let keep = self.delete_keep_files;
                self.run_bg_action(format!("删除虚拟机 {name}"), true, move |env| {
                    env.delete_vm(&name, keep, was_running)
                });
            }
        }
    }

    pub(crate) fn render_updater(&mut self, ui: &mut Ui<'_>) {
        // Consume install root folder picker
        if let Some([path]) = ui.file_dialog_result("pick-install-root") {
            let p_str = path.to_string_lossy().to_string();
            self.prefs.reims_install_root = p_str;
            self.env.install_root = path.clone();
            self.sync_shared_env();
            self.prefs.save(&self.env.prefs_path());
            self.refresh_installed_versions();
        }

        let downloading = self.download_progress.is_some();

        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.title("reims-vgpu 内核下载与版本更新");
                    ui.text("直接从 GitHub Releases 检查、下载、解压并无缝切换 reims-vgpu 版本，安装目录可自由指定。")
                        .text_sm()
                        .muted();
                });
                ui.row().gap(8).children(|ui| {
                    if ui
                        .button("打开 GitHub Releases")
                        .outline()
                        .small()
                        .icon(IconName::ExternalLink)
                        .clicked()
                    {
                        updater::open_url("https://github.com/steelbrain/reims-vgpu/releases");
                    }
                    if ui
                        .button(if self.releases_loading {
                            "检查中…"
                        } else {
                            "检查在线更新"
                        })
                        .primary()
                        .small()
                        .icon(IconName::Refresh)
                        .disabled(self.releases_loading)
                        .clicked()
                    {
                        self.trigger_check_releases();
                    }
                });
            });

        // 1. Current active runtime & settings card
        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.heading("当前激活的 reims-vgpu 内核");
                        if self.env.is_ctl_available() {
                            ui.badge("已就绪").success();
                        } else {
                            ui.badge("未安装").danger();
                        }
                    });
                    if ui
                        .button("打开安装目录")
                        .outline()
                        .small()
                        .icon(IconName::FolderOpen)
                        .clicked()
                    {
                        let _ = std::fs::create_dir_all(&self.env.install_root);
                        let _ = self.env.open_folder(&self.env.install_root);
                    }
                });

            let cur_ver = self
                .installed_versions
                .iter()
                .find(|v| v.is_active)
                .map(|v| v.version_text.as_str())
                .unwrap_or_else(|| {
                    if self.env.is_ctl_available() {
                        "已安装（点击刷新读取版本）"
                    } else {
                        "未找到 reims-ctl.exe，请在下方一键下载安装"
                    }
                });
            crate::info_row(ui, "当前版本", cur_ver);
            crate::info_row(ui, "reims-ctl 路径", &self.env.ctl_exe.display().to_string());

            ui.separator();

            ui.flow().gap(8).items_center().w_fill().children(|ui| {
                ui.text("安装目录：").text_sm();
                if ui
                    .text_input(&mut self.prefs.reims_install_root)
                    .placeholder("选择或输入 reims-vgpu 安装目录")
                    .w(260)
                    .changed()
                {
                    self.env.install_root = PathBuf::from(self.prefs.reims_install_root.trim());
                    self.sync_shared_env();
                    self.prefs.save(&self.env.prefs_path());
                }
                if ui
                    .button("选择目录…")
                    .outline()
                    .small()
                    .icon(IconName::FolderOpen)
                    .clicked()
                {
                    ui.show_file_dialog(
                        "pick-install-root",
                        FileDialog::open_folder().title("选择 reims-vgpu 安装根目录"),
                    );
                }
                ui.text("GitHub 加速前缀（可选）：").text_sm();
                if ui
                    .text_input(&mut self.prefs.github_mirror)
                    .placeholder("留空直连（如 https://gh-proxy.com/）")
                    .w(240)
                    .changed()
                {
                    self.prefs.save(&self.env.prefs_path());
                }
            });
        });

        // 2. Live download progress card
        if let Some(prog) = self.download_progress.clone() {
            let frac = if prog.total_bytes > 0 {
                Some((prog.downloaded_bytes as f64 / prog.total_bytes as f64).clamp(0.0, 1.0))
            } else {
                None
            };
            ui.card().w_fill().children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.spinner().size(15);
                            ui.heading(format!("正在安装 {} — {}", prog.tag, prog.phase));
                        });
                        if ui.button("取消下载").danger().small().clicked() {
                            self.cancel_download();
                        }
                    });
                ui.progress(frac).w_fill();
                let speed = updater::format_speed(prog.speed_bps);
                let pct = frac.map(|f| format!("{:.1}%", f * 100.0)).unwrap_or_default();
                let detail_line = if speed.is_empty() {
                    format!(
                        "{} / {}  {pct}",
                        format_bytes(prog.downloaded_bytes),
                        format_bytes(prog.total_bytes)
                    )
                } else {
                    format!(
                        "{} / {}  ({pct}) · {speed}",
                        format_bytes(prog.downloaded_bytes),
                        format_bytes(prog.total_bytes)
                    )
                };
                ui.text(detail_line).mono().text_sm().muted();
            });
        }

        // 3. GitHub Releases online list
        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.heading("GitHub 在线可下载版本（Windows x86_64）");
                    ui.switch(&mut self.show_nightly_releases, "显示 Nightly 每日构建");
                });

            if let Some(err) = &self.releases_error {
                ui.alert(err).title("获取在线版本列表失败").danger();
            }

            let filtered: Vec<ReleaseAssetInfo> = self
                .online_releases
                .iter()
                .filter(|r| self.show_nightly_releases || !r.is_nightly)
                .cloned()
                .collect();

            if filtered.is_empty() {
                ui.text("点击右上角「检查在线更新」拉取 steelbrain/reims-vgpu 最新 Windows 预编译包列表（下载支持断点续传，解压后自动删除压缩包并切换为当前版本）。")
                    .text_sm()
                    .muted();
            } else {
                for rel in filtered {
                    let folder_stem = rel
                        .asset_name
                        .strip_suffix(".zip")
                        .unwrap_or(&rel.tag_name);
                    let already_installed = self
                        .installed_versions
                        .iter()
                        .any(|v| v.folder_name == folder_stem);
                    let is_active = self
                        .installed_versions
                        .iter()
                        .any(|v| v.folder_name == folder_stem && v.is_active);

                    ui.key(&rel.tag_name, |ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(5)
                            .children(|ui| {
                                ui.column().gap(2).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text(&rel.tag_name).font_semibold();
                                        if rel.is_nightly {
                                            ui.badge("Nightly");
                                        } else {
                                            ui.badge("正式版").primary();
                                        }
                                        if is_active {
                                            ui.badge("当前使用中").success();
                                        } else if already_installed {
                                            ui.badge("本地已下载");
                                        }
                                    });
                                    ui.text(format!(
                                        "{} · {} · 发布于 {}",
                                        rel.asset_name,
                                        format_bytes(rel.asset_size),
                                        rel.published_at
                                    ))
                                    .text_sm()
                                    .muted();
                                });

                                ui.row().gap(6).children(|ui| {
                                    if !rel.html_url.is_empty()
                                        && ui
                                            .button("更新日志")
                                            .ghost()
                                            .small()
                                            .icon(IconName::ExternalLink)
                                            .clicked()
                                    {
                                        updater::open_url(&rel.html_url);
                                    }
                                    let btn_label = if already_installed {
                                        "重新下载覆盖"
                                    } else {
                                        "下载并安装"
                                    };
                                    let btn = ui
                                        .button(btn_label)
                                        .small()
                                        .icon(IconName::Download)
                                        .disabled(downloading);
                                    let clicked = if already_installed {
                                        btn.outline().clicked()
                                    } else {
                                        btn.primary().clicked()
                                    };
                                    if clicked {
                                        self.start_download_release(rel.clone());
                                    }
                                });
                            });
                        ui.separator();
                    });
                }
            }
        });

        // 4. Local installed versions list
        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.heading("本地已安装版本管理");
                    if ui
                        .button("重新扫描本地目录")
                        .outline()
                        .small()
                        .icon(IconName::Refresh)
                        .clicked()
                    {
                        self.refresh_installed_versions();
                    }
                });

            if self.installed_versions.is_empty() {
                ui.text("当前安装目录下未扫描到已解压的 reims-vgpu 版本。")
                    .text_sm()
                    .muted();
            } else {
                let versions = self.installed_versions.clone();
                for ver in versions {
                    ui.key(&ver.folder_name, |ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(5)
                            .children(|ui| {
                                ui.column().gap(2).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text(&ver.folder_name).font_semibold();
                                        if ver.is_active {
                                            ui.badge("当前激活").success();
                                        }
                                    });
                                    ui.text(format!(
                                        "{} · {}",
                                        ver.version_text,
                                        ver.dir.display()
                                    ))
                                    .text_sm()
                                    .muted()
                                    .mono();
                                });

                                ui.row().gap(6).children(|ui| {
                                    if !ver.is_active
                                        && ui
                                            .button("切换为此版本")
                                            .primary()
                                            .small()
                                            .icon(IconName::Check)
                                            .disabled(downloading)
                                            .clicked()
                                    {
                                        self.activate_reims_ctl(ver.ctl_exe.clone());
                                        ui.toast(format!("已切换至 {}", ver.folder_name))
                                            .success();
                                    }
                                    if ui
                                        .button("打开目录")
                                        .outline()
                                        .small()
                                        .icon(IconName::FolderOpen)
                                        .clicked()
                                    {
                                        let _ = self.env.open_folder(&ver.dir);
                                    }
                                    if !ver.is_active
                                        && ui
                                            .button("删除旧版")
                                            .danger()
                                            .small()
                                            .icon(IconName::Trash)
                                            .disabled(downloading)
                                            .clicked()
                                    {
                                        self.pending_delete_reims_dir =
                                            Some((ver.folder_name.clone(), ver.dir.clone()));
                                        ui.open_dialog("reims-ver-delete-confirm");
                                    }
                                });
                            });
                        ui.separator();
                    });
                }
            }
        });

        let del_ver_name = self
            .pending_delete_reims_dir
            .as_ref()
            .map(|(n, _)| n.clone())
            .unwrap_or_default();
        if ui
            .alert_dialog(
                "reims-ver-delete-confirm",
                format!("确认删除旧版本「{del_ver_name}」？"),
            )
            .description("仅删除该版本的程序目录，不会影响您的 macOS 虚拟机与磁盘数据。")
            .confirm("删除旧版本")
            .danger()
            .confirmed()
        {
            if let Some((name, dir)) = self.pending_delete_reims_dir.take() {
                let active_ctl = self.env.ctl_exe.clone();
                self.run_bg_action(format!("删除旧版 {name}"), false, move |_| {
                    updater::remove_installed_version(&dir, &active_ctl)
                });
            }
        }
    }
}

pub(crate) fn path_dir_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| p.display().to_string())
}
