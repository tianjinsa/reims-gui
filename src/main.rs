#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod host_drop;
mod icon;
mod reims;
mod smb;
mod ui_lifecycle;
mod updater;
mod webdav;

use cpui::{
    App, AppControl, Appearance, BaseColor, Bitmap, Color, FileDialog, IconName, Locale, Options,
    Theme, Ui, Waker, Window,
};
use cpui_desktop::{Acquired, SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use cpui_notify::{Notification, Notifications};
use host_drop::{DEFAULT_DROP_PORT, DROP_PATH, DropResultEvent, DropTargetConfig, HostDropHandle};
use reims::{
    CreateVmForm, GpuOption, GuiPrefs, ReimsEnv, SettingsForm, SnapshotEntry, VmDetail, VmSummary,
    format_bytes,
};
use smb::WindowsSmbShare;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use updater::{DownloadProgress, InstalledReims, ReleaseAssetInfo};
use webdav::{SharedFolder, WebDavHandle};

const APP_ID: &str = "dev.reims-vgpu.console";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavPage {
    Dashboard,
    VmManage,
    Files,
    Settings,
    Snapshots,
    Remote,
    Updater,
    Logs,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VmManageTab {
    Create,
    ManageDelete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FilesTab {
    SharedFolders,
    HostDrop,
    LocalSendGuide,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogTab {
    Qemu,
    Serial,
    Console,
}

enum BgMsg {
    RefreshDone {
        vms: Vec<VmSummary>,
        detail: Option<VmDetail>,
        gpus: Option<Vec<GpuOption>>,
        snapshots: Option<Vec<SnapshotEntry>>,
        qemu_log: Option<String>,
        serial_log: Option<String>,
        smb_shares: Option<Vec<WindowsSmbShare>>,
        lan_ip: Option<Option<String>>,
        error: Option<String>,
    },
    ActionDone {
        title: String,
        ok: bool,
        output: String,
        reload_form: bool,
    },
    DoctorDone(Result<String, String>),
    DropFinished(DropResultEvent),
    ReleasesLoaded(Result<Vec<ReleaseAssetInfo>, String>),
    DownloadProgress(DownloadProgress),
    DownloadFinished {
        tag: String,
        res: Result<PathBuf, String>,
    },
}

struct PendingToast {
    title: String,
    description: Option<String>,
    ok: bool,
}

pub(crate) struct ReimsGuiApp {
    pub(crate) env: ReimsEnv,
    pub(crate) prefs: GuiPrefs,
    pub(crate) page: NavPage,
    pub(crate) vm_manage_tab: VmManageTab,
    files_tab: FilesTab,
    log_tab: LogTab,

    // Desktop integration (tray, single-instance, notifications)
    single_instance: Option<SingleInstance>,
    tray: Option<Tray>,
    tray_tried: bool,
    tray_icon_idle: Bitmap,
    tray_icon_running: Bitmap,
    last_tray_running: Option<bool>,
    last_tray_tooltip: String,
    last_tray_menu: Option<TrayMenu>,
    notifications: Option<Notifications>,
    window_hidden: bool,
    pending_hide: bool,
    quitting: bool,

    // Live VM state
    pub(crate) vms: Vec<VmSummary>,
    pub(crate) selected_vm: String,
    pub(crate) detail: Option<VmDetail>,
    pub(crate) gpus: Vec<GpuOption>,
    snapshots: Vec<SnapshotEntry>,
    lan_ip: Option<String>,

    // VM lifecycle (Create & Delete)
    pub(crate) create_form: CreateVmForm,
    pub(crate) delete_keep_files: bool,
    pub(crate) pending_delete_vm: Option<(String, bool)>,
    pub(crate) pending_select_after_create: Option<String>,

    // reims-vgpu Updater & Version manager
    pub(crate) installed_versions: Vec<InstalledReims>,
    pub(crate) online_releases: Vec<ReleaseAssetInfo>,
    pub(crate) releases_loading: bool,
    pub(crate) releases_error: Option<String>,
    pub(crate) show_nightly_releases: bool,
    pub(crate) download_progress: Option<DownloadProgress>,
    download_cancel: Option<Arc<AtomicBool>>,
    pub(crate) pending_delete_reims_dir: Option<(String, PathBuf)>,

    // Solution 1: Shared Folders (Built-in WebDAV + Windows SMB)
    webdav: Option<WebDavHandle>,
    webdav_error: Option<String>,
    new_webdav_name: String,
    new_webdav_path: String,
    new_webdav_ro: bool,
    smb_shares: Vec<WindowsSmbShare>,
    new_smb_name: String,
    new_smb_path: String,
    new_smb_ro: bool,

    // Solution 3: Host-Drop bridge
    host_drop: Option<HostDropHandle>,
    host_drop_error: Option<String>,
    drop_history: Vec<String>,

    // Editable settings form
    form: SettingsForm,
    form_loaded_for: Option<String>,

    // Snapshot inputs
    new_snapshot_name: String,
    pending_restore_snap: Option<String>,
    pending_delete_snap: Option<String>,

    // Logs & diagnostics
    qemu_log: String,
    serial_log: String,
    console_log: Vec<String>,
    doctor_output: String,
    doctor_loading: bool,

    // Async state & polling
    tx: Sender<BgMsg>,
    rx: Receiver<BgMsg>,
    waker_slot: Arc<Mutex<Option<Waker>>>,
    shared_selected_vm: Arc<Mutex<String>>,
    shared_env: Arc<Mutex<ReimsEnv>>,
    poller_started: bool,
    services_started: bool,
    pub(crate) busy_action: Option<String>,
    last_refresh: Option<Instant>,
    last_error: Option<String>,
    appearance: Appearance,
    pending_toasts: Vec<PendingToast>,
}

impl ReimsGuiApp {
    fn new(env: ReimsEnv, single_instance: Option<SingleInstance>) -> Self {
        let prefs = GuiPrefs::load(&env.prefs_path());
        let appearance = parse_appearance(&prefs.appearance);
        let selected_vm = prefs.selected_vm.clone();
        let shared_selected_vm = Arc::new(Mutex::new(selected_vm.clone()));
        let shared_env = Arc::new(Mutex::new(env.clone()));
        let installed_versions =
            updater::scan_installed_versions(&env.install_root, &env.ctl_exe);
        let initial_page = if env.is_ctl_available() {
            NavPage::Dashboard
        } else {
            NavPage::Updater
        };
        let (tx, rx) = mpsc::channel();
        let gpus = vec![GpuOption {
            value: "auto".into(),
            label: "自动选择（优先独显）".into(),
        }];

        Self {
            env,
            prefs,
            page: initial_page,
            vm_manage_tab: VmManageTab::Create,
            files_tab: FilesTab::SharedFolders,
            log_tab: LogTab::Qemu,
            single_instance,
            tray: None,
            tray_tried: false,
            tray_icon_idle: icon::tray_bitmap(false),
            tray_icon_running: icon::tray_bitmap(true),
            last_tray_running: None,
            last_tray_tooltip: String::new(),
            last_tray_menu: None,
            notifications: None,
            window_hidden: false,
            pending_hide: false,
            quitting: false,
            vms: Vec::new(),
            selected_vm,
            detail: None,
            gpus,
            snapshots: Vec::new(),
            lan_ip: None,
            create_form: CreateVmForm::default(),
            delete_keep_files: false,
            pending_delete_vm: None,
            pending_select_after_create: None,
            installed_versions,
            online_releases: Vec::new(),
            releases_loading: false,
            releases_error: None,
            show_nightly_releases: false,
            download_progress: None,
            download_cancel: None,
            pending_delete_reims_dir: None,
            webdav: None,
            webdav_error: None,
            new_webdav_name: String::new(),
            new_webdav_path: String::new(),
            new_webdav_ro: false,
            smb_shares: Vec::new(),
            new_smb_name: String::new(),
            new_smb_path: String::new(),
            new_smb_ro: false,
            host_drop: None,
            host_drop_error: None,
            drop_history: Vec::new(),
            form: SettingsForm::default(),
            form_loaded_for: None,
            new_snapshot_name: String::new(),
            pending_restore_snap: None,
            pending_delete_snap: None,
            qemu_log: String::new(),
            serial_log: String::new(),
            console_log: vec!["控制台已就绪，正在读取虚拟机状态…".into()],
            doctor_output: String::new(),
            doctor_loading: false,
            tx,
            rx,
            waker_slot: Arc::new(Mutex::new(None)),
            shared_selected_vm,
            shared_env,
            poller_started: false,
            services_started: false,
            busy_action: None,
            last_refresh: None,
            last_error: None,
            appearance,
            pending_toasts: Vec::new(),
        }
    }

    fn current_drop_config(&self) -> DropTargetConfig {
        let (port, is_lan) = self.effective_ssh();
        DropTargetConfig {
            enabled: self.prefs.host_drop_enabled,
            ssh_host: if !is_lan {
                "127.0.0.1".into()
            } else if self.prefs.ssh_host.trim().is_empty() {
                "127.0.0.2".into()
            } else {
                self.prefs.ssh_host.trim().to_string()
            },
            ssh_port: if port > 0 { port } else { 22 },
            ssh_user: self.prefs.ssh_user.clone(),
            remote_dir: self.prefs.host_drop_remote_dir.clone(),
            key_path: self.env.ssh_key_path(),
        }
    }

    fn effective_ssh_host(&self) -> String {
        let (_, is_lan) = self.effective_ssh();
        if !is_lan {
            "127.0.0.1".into()
        } else if self.prefs.ssh_host.trim().is_empty() {
            "127.0.0.2".into()
        } else {
            self.prefs.ssh_host.trim().to_string()
        }
    }

    fn is_vm_lan_enabled(&self) -> bool {
        let ssh_lan = self
            .detail
            .as_ref()
            .and_then(VmDetail::effective_ssh)
            .is_some_and(|(_, lan)| lan);
        let ls_lan = self
            .detail
            .as_ref()
            .and_then(VmDetail::effective_localsend)
            .is_some_and(|(_, lan)| lan);
        ssh_lan || ls_lan
    }

    fn sync_background_services(&mut self) {
        // WebDAV server lifecycle
        if self.prefs.webdav_enabled {
            let need_start = match &self.webdav {
                Some(h) => {
                    !h.is_running()
                        || h.port != self.prefs.webdav_port
                        || h.allow_lan != self.prefs.webdav_allow_lan
                }
                None => true,
            };
            if need_start {
                if let Some(old) = self.webdav.take() {
                    old.stop();
                }
                match WebDavHandle::start(
                    self.prefs.webdav_port,
                    self.prefs.webdav_allow_lan,
                    self.prefs.shared_folders.clone(),
                )
                {
                    Ok(handle) => {
                        self.webdav_error = None;
                        let bind_txt = if handle.allow_lan {
                            format!("0.0.0.0:{}（含局域网）", handle.port)
                        } else {
                            format!("127.0.0.1:{}（仅本机与虚拟机）", handle.port)
                        };
                        self.push_console(format!(
                            "✓ 内置共享文件夹 (WebDAV) 已监听 {bind_txt}"
                        ));
                        self.webdav = Some(handle);
                    }
                    Err(e) => {
                        self.webdav_error = Some(e.clone());
                        self.push_console(format!("✗ {e}"));
                    }
                }
            } else if let Some(h) = &self.webdav {
                h.update_shares(self.prefs.shared_folders.clone());
            }
        } else if let Some(old) = self.webdav.take() {
            old.stop();
            self.webdav_error = None;
            self.push_console("• 已停止内置共享文件夹 (WebDAV) 服务");
        }

        // Host-Drop HTTP receiver lifecycle
        let drop_cfg = self.current_drop_config();
        if let Some(hd) = &self.host_drop {
            hd.update_config(drop_cfg);
        } else {
            let tx = self.tx.clone();
            let waker_slot = self.waker_slot.clone();
            match HostDropHandle::start(DEFAULT_DROP_PORT, drop_cfg, move |ev| {
                let _ = tx.send(BgMsg::DropFinished(ev));
                if let Ok(g) = waker_slot.lock()
                    && let Some(w) = g.as_ref()
                {
                    w.wake();
                }
            }) {
                Ok(handle) => {
                    self.host_drop_error = None;
                    self.push_console(format!(
                        "✓ 窗口拖放接收服务已监听 http://127.0.0.1:{DEFAULT_DROP_PORT}{DROP_PATH}"
                    ));
                    self.host_drop = Some(handle);
                }
                Err(e) => {
                    self.host_drop_error = Some(e.clone());
                    self.push_console(format!("✗ {e}"));
                }
            }
        }
    }

    fn ensure_started(&mut self, waker: Waker) {
        if let Ok(mut guard) = self.waker_slot.lock() {
            if guard.is_none() {
                *guard = Some(waker.clone());
            }
        }
        if let Some(inst) = &self.single_instance {
            inst.wake_with(waker.clone());
        }
        if self.notifications.is_none() {
            self.notifications =
                Notifications::new("Reims vGPU 虚拟机控制台", waker.clone()).ok();
        }
        if !self.services_started {
            self.services_started = true;
            self.sync_background_services();
        }
        if !self.tray_tried {
            self.tray_tried = true;
            if let Ok(tray) = Tray::new(APP_ID, &self.tray_icon_idle) {
                tray.wake_with(waker);
                self.tray = Some(tray);
                self.sync_tray();
            }
        }
        if !self.poller_started {
            self.poller_started = true;
            self.trigger_refresh(true);

            let env = self.env.clone();
            let tx = self.tx.clone();
            let waker_slot = self.waker_slot.clone();
            let shared_selected_vm = self.shared_selected_vm.clone();
            let shared_env = self.shared_env.clone();
            thread::spawn(move || {
                loop {
                    thread::sleep(Duration::from_secs(3));
                    let env = shared_env
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| env.clone());
                    if !env.is_ctl_available() {
                        continue;
                    }
                    let vms = match env.list_vms() {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = tx.send(BgMsg::RefreshDone {
                                vms: Vec::new(),
                                detail: None,
                                gpus: None,
                                snapshots: None,
                                qemu_log: None,
                                serial_log: None,
                                smb_shares: None,
                                lan_ip: None,
                                error: Some(e),
                            });
                            if let Ok(g) = waker_slot.lock()
                                && let Some(w) = g.as_ref()
                            {
                                w.wake();
                            }
                            continue;
                        }
                    };
                    let cur_vm = shared_selected_vm
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let target = if vms.iter().any(|v| v.name == cur_vm) {
                        Some(cur_vm)
                    } else {
                        vms.first().map(|v| v.name.clone())
                    };
                    let detail = target.as_deref().and_then(|n| env.inspect_vm(n).ok());
                    let (qemu_log, serial_log) = match &detail {
                        Some(d) => (
                            Some(env.read_log_tail(&d.dir, "qemu.log", 160)),
                            Some(env.read_log_tail(&d.dir, "serial.log", 120)),
                        ),
                        None => (None, None),
                    };
                    let _ = tx.send(BgMsg::RefreshDone {
                        vms,
                        detail,
                        gpus: None,
                        snapshots: None,
                        qemu_log,
                        serial_log,
                        smb_shares: None,
                        lan_ip: None,
                        error: None,
                    });
                    if let Ok(g) = waker_slot.lock()
                        && let Some(w) = g.as_ref()
                    {
                        w.wake();
                    }
                }
            });
        }
    }

    pub(crate) fn sync_shared_env(&self) {
        if let Ok(mut g) = self.shared_env.lock() {
            *g = self.env.clone();
        }
    }

    pub(crate) fn select_vm(&mut self, name: &str) {
        self.selected_vm = name.to_string();
        if let Ok(mut g) = self.shared_selected_vm.lock() {
            *g = name.to_string();
        }
        self.prefs.selected_vm = name.to_string();
        self.prefs.save(&self.env.prefs_path());
        self.form.dirty = false;
        self.form_loaded_for = None;
        self.trigger_refresh(true);
        self.sync_tray();
    }

    pub(crate) fn refresh_installed_versions(&mut self) {
        self.installed_versions =
            updater::scan_installed_versions(&self.env.install_root, &self.env.ctl_exe);
    }

    pub(crate) fn activate_reims_ctl(&mut self, ctl_exe: PathBuf) {
        if let Some(version_dir) = ctl_exe.parent().and_then(|p| p.parent()) {
            self.prefs.active_reims_dir = version_dir.to_string_lossy().to_string();
        }
        self.env.ctl_exe = ctl_exe.clone();
        self.sync_shared_env();
        self.prefs.save(&self.env.prefs_path());
        updater::sync_cmd_wrapper(
            &self.env.install_root,
            &ctl_exe,
            &self.env.data_dir,
            &self.env.config_dir,
            &self.env.cache_dir,
        );
        self.refresh_installed_versions();
        self.push_console(format!(
            "✓ 已激活 reims-vgpu 内核：{}",
            ui_lifecycle::path_dir_name(
                ctl_exe
                    .parent()
                    .and_then(|p| p.parent())
                    .unwrap_or(ctl_exe.as_path())
            )
        ));
        self.trigger_refresh(true);
    }

    pub(crate) fn trigger_check_releases(&mut self) {
        if self.releases_loading {
            return;
        }
        self.releases_loading = true;
        self.releases_error = None;
        let tx = self.tx.clone();
        let waker_slot = self.waker_slot.clone();
        thread::spawn(move || {
            let res = updater::fetch_github_releases();
            let _ = tx.send(BgMsg::ReleasesLoaded(res));
            if let Ok(g) = waker_slot.lock()
                && let Some(w) = g.as_ref()
            {
                w.wake();
            }
        });
    }

    pub(crate) fn start_download_release(&mut self, rel: ReleaseAssetInfo) {
        if self.download_progress.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.download_cancel = Some(cancel.clone());
        self.download_progress = Some(DownloadProgress {
            tag: rel.tag_name.clone(),
            phase: "准备下载…".into(),
            downloaded_bytes: 0,
            total_bytes: rel.asset_size,
            speed_bps: 0.0,
        });
        self.push_console(format!("▶ 开始下载 reims-vgpu {} …", rel.tag_name));

        let install_root = self.env.install_root.clone();
        let mirror = self.prefs.github_mirror.clone();
        let tx = self.tx.clone();
        let waker_slot = self.waker_slot.clone();

        thread::spawn(move || {
            let tag = rel.tag_name.clone();
            let tx_prog = tx.clone();
            let wk_prog = waker_slot.clone();
            let res = updater::download_and_install_release(
                &rel,
                &install_root,
                &mirror,
                cancel,
                move |p| {
                    let _ = tx_prog.send(BgMsg::DownloadProgress(p));
                    if let Ok(g) = wk_prog.lock()
                        && let Some(w) = g.as_ref()
                    {
                        w.wake();
                    }
                },
            );
            let _ = tx.send(BgMsg::DownloadFinished { tag, res });
            if let Ok(g) = waker_slot.lock()
                && let Some(w) = g.as_ref()
            {
                w.wake();
            }
        });
    }

    pub(crate) fn cancel_download(&mut self) {
        if let Some(flag) = &self.download_cancel {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn trigger_refresh(&self, include_extra: bool) {
        let env = self.env.clone();
        let tx = self.tx.clone();
        let waker_slot = self.waker_slot.clone();
        let selected = self.selected_vm.clone();

        thread::spawn(move || {
            if !env.is_ctl_available() {
                let _ = tx.send(BgMsg::RefreshDone {
                    vms: Vec::new(),
                    detail: None,
                    gpus: None,
                    snapshots: None,
                    qemu_log: None,
                    serial_log: None,
                    smb_shares: if include_extra {
                        Some(smb::list_smb_shares())
                    } else {
                        None
                    },
                    lan_ip: if include_extra {
                        Some(smb::detect_lan_ipv4())
                    } else {
                        None
                    },
                    error: Some(
                        "尚未安装 reims-vgpu 内核，请前往「组件与更新」页面一键下载安装。".into(),
                    ),
                });
                if let Ok(g) = waker_slot.lock()
                    && let Some(w) = g.as_ref()
                {
                    w.wake();
                }
                return;
            }
            let vms = match env.list_vms() {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(BgMsg::RefreshDone {
                        vms: Vec::new(),
                        detail: None,
                        gpus: None,
                        snapshots: None,
                        qemu_log: None,
                        serial_log: None,
                        smb_shares: None,
                        lan_ip: None,
                        error: Some(e),
                    });
                    if let Ok(g) = waker_slot.lock()
                        && let Some(w) = g.as_ref()
                    {
                        w.wake();
                    }
                    return;
                }
            };

            let target = if vms.iter().any(|v| v.name == selected) {
                Some(selected)
            } else {
                vms.first().map(|v| v.name.clone())
            };

            let detail = target.as_deref().and_then(|n| env.inspect_vm(n).ok());
            let gpus = if include_extra {
                Some(env.list_gpus())
            } else {
                None
            };
            let snapshots = if include_extra {
                target
                    .as_deref()
                    .and_then(|n| env.list_snapshots(n).ok())
            } else {
                None
            };
            let smb_shares = if include_extra {
                Some(smb::list_smb_shares())
            } else {
                None
            };
            let lan_ip = if include_extra {
                Some(smb::detect_lan_ipv4())
            } else {
                None
            };
            let (qemu_log, serial_log) = match &detail {
                Some(d) => (
                    Some(env.read_log_tail(&d.dir, "qemu.log", 160)),
                    Some(env.read_log_tail(&d.dir, "serial.log", 120)),
                ),
                None => (None, None),
            };

            let _ = tx.send(BgMsg::RefreshDone {
                vms,
                detail,
                gpus,
                snapshots,
                qemu_log,
                serial_log,
                smb_shares,
                lan_ip,
                error: None,
            });
            if let Ok(g) = waker_slot.lock()
                && let Some(w) = g.as_ref()
            {
                w.wake();
            }
        });
    }

    pub(crate) fn run_bg_action(
        &mut self,
        title: impl Into<String>,
        reload_form: bool,
        task: impl FnOnce(ReimsEnv) -> Result<String, String> + Send + 'static,
    ) {
        if self.busy_action.is_some() {
            return;
        }
        let title = title.into();
        self.busy_action = Some(title.clone());
        self.push_console(format!("▶ {title}..."));
        self.sync_tray();

        let env = self.env.clone();
        let tx = self.tx.clone();
        let waker_slot = self.waker_slot.clone();

        thread::spawn(move || {
            let res = task(env);
            let (ok, output) = match res {
                Ok(out) => (true, out),
                Err(err) => (false, err),
            };
            let _ = tx.send(BgMsg::ActionDone {
                title,
                ok,
                output,
                reload_form,
            });
            if let Ok(g) = waker_slot.lock()
                && let Some(w) = g.as_ref()
            {
                w.wake();
            }
        });
    }

    fn run_doctor(&mut self) {
        if self.doctor_loading {
            return;
        }
        self.doctor_loading = true;
        let env = self.env.clone();
        let tx = self.tx.clone();
        let waker_slot = self.waker_slot.clone();
        thread::spawn(move || {
            let res = env.run(&["doctor"]);
            let _ = tx.send(BgMsg::DoctorDone(res));
            if let Ok(g) = waker_slot.lock()
                && let Some(w) = g.as_ref()
            {
                w.wake();
            }
        });
    }

    fn push_console(&mut self, line: impl Into<String>) {
        self.console_log.push(line.into());
        if self.console_log.len() > 200 {
            let drop_n = self.console_log.len() - 200;
            self.console_log.drain(0..drop_n);
        }
    }

    fn notify_system(&self, key: &str, title: impl Into<String>, body: Option<String>) {
        if let Some(notifs) = &self.notifications {
            let mut n = Notification::new(title);
            if let Some(b) = body
                && !b.is_empty()
            {
                n = n.body(b);
            }
            let _ = notifs.send(key, n);
        }
    }

    fn poll_messages(&mut self) {
        let mut tray_dirty = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BgMsg::RefreshDone {
                    vms,
                    detail,
                    gpus,
                    snapshots,
                    qemu_log,
                    serial_log,
                    smb_shares,
                    lan_ip,
                    error,
                } => {
                    self.last_refresh = Some(Instant::now());
                    self.last_error = error;
                    if vms.is_empty() {
                        self.vms.clear();
                        self.detail = None;
                    } else {
                        if !vms.iter().any(|v| v.name == self.selected_vm) {
                            self.selected_vm = vms[0].name.clone();
                            if let Ok(mut g) = self.shared_selected_vm.lock() {
                                *g = self.selected_vm.clone();
                            }
                        }
                        self.vms = vms;
                    }
                    if let Some(g) = gpus {
                        self.gpus = g;
                    }
                    if let Some(s) = snapshots {
                        self.snapshots = s;
                    }
                    if let Some(q) = qemu_log {
                        self.qemu_log = q;
                    }
                    if let Some(s) = serial_log {
                        self.serial_log = s;
                    }
                    if let Some(shares) = smb_shares {
                        self.smb_shares = shares;
                    }
                    if let Some(ip) = lan_ip {
                        self.lan_ip = ip;
                    }
                    if let Some(d) = detail {
                        let should_sync_form = !self.form.dirty
                            || self.form_loaded_for.as_deref() != Some(d.name.as_str());
                        if should_sync_form {
                            self.form = SettingsForm::from_detail(&d);
                            self.form_loaded_for = Some(d.name.clone());
                        }
                        self.detail = Some(d);
                        if let Some(hd) = &self.host_drop {
                            hd.update_config(self.current_drop_config());
                        }
                    }
                    tray_dirty = true;
                }
                BgMsg::ActionDone {
                    title,
                    ok,
                    output,
                    reload_form,
                } => {
                    self.busy_action = None;
                    if reload_form && ok {
                        self.form.dirty = false;
                    }
                    if !output.trim().is_empty() {
                        for l in output.lines() {
                            self.push_console(format!("  {l}"));
                        }
                    }
                    if ok {
                        self.push_console(format!("✓ {title} 完成"));
                        if let Some(new_vm) = self.pending_select_after_create.take() {
                            self.selected_vm = new_vm.clone();
                            if let Ok(mut g) = self.shared_selected_vm.lock() {
                                *g = new_vm.clone();
                            }
                            self.prefs.selected_vm = new_vm;
                            self.prefs.save(&self.env.prefs_path());
                            self.create_form = CreateVmForm::default();
                            self.page = NavPage::Dashboard;
                        }
                        self.refresh_installed_versions();
                        if self.window_hidden {
                            self.notify_system(
                                "action",
                                format!("{title}成功"),
                                Some(format!("虚拟机 {}", self.selected_vm)),
                            );
                        } else {
                            self.pending_toasts.push(PendingToast {
                                title: format!("{title} 成功"),
                                description: None,
                                ok: true,
                            });
                        }
                    } else {
                        self.pending_select_after_create = None;
                        let summary = truncate_one_line(&output, 120);
                        self.push_console(format!("✗ {title} 失败: {output}"));
                        if self.window_hidden {
                            self.notify_system("action", format!("{title}失败"), Some(summary));
                        } else {
                            self.pending_toasts.push(PendingToast {
                                title: format!("{title} 失败"),
                                description: Some(summary),
                                ok: false,
                            });
                        }
                    }
                    self.trigger_refresh(true);
                    tray_dirty = true;
                }
                BgMsg::DoctorDone(res) => {
                    self.doctor_loading = false;
                    self.doctor_output = match res {
                        Ok(s) => s,
                        Err(e) => format!("检查失败：\n{e}"),
                    };
                }
                BgMsg::DropFinished(ev) => {
                    let prefix = if ev.ok { "✓" } else { "✗" };
                    let line = format!("{prefix} {}", ev.summary);
                    self.push_console(&line);
                    self.drop_history.push(line);
                    if self.drop_history.len() > 30 {
                        self.drop_history.remove(0);
                    }
                    let title = if ev.ok {
                        format!("窗口拖放上传完成（{} 项）", ev.count)
                    } else {
                        "窗口拖放上传失败".into()
                    };
                    self.notify_system("host-drop", &title, Some(ev.summary.clone()));
                    if !self.window_hidden {
                        self.pending_toasts.push(PendingToast {
                            title,
                            description: Some(truncate_one_line(&ev.summary, 110)),
                            ok: ev.ok,
                        });
                    }
                }
                BgMsg::ReleasesLoaded(res) => {
                    self.releases_loading = false;
                    match res {
                        Ok(list) => {
                            self.releases_error = None;
                            self.online_releases = list;
                            self.refresh_installed_versions();
                        }
                        Err(e) => {
                            self.releases_error = Some(e);
                        }
                    }
                }
                BgMsg::DownloadProgress(p) => {
                    self.download_progress = Some(p);
                }
                BgMsg::DownloadFinished { tag, res } => {
                    self.download_progress = None;
                    self.download_cancel = None;
                    match res {
                        Ok(ctl_exe) => {
                            self.activate_reims_ctl(ctl_exe);
                            let msg = format!("reims-vgpu {tag} 下载并安装完成，已自动切换激活");
                            self.push_console(format!("✓ {msg}"));
                            if self.window_hidden {
                                self.notify_system("updater", "reims-vgpu 更新完成", Some(msg));
                            } else {
                                self.pending_toasts.push(PendingToast {
                                    title: format!("已安装并切换至 {tag}"),
                                    description: None,
                                    ok: true,
                                });
                            }
                        }
                        Err(err) => {
                            self.push_console(format!("✗ 下载 {tag} 失败: {err}"));
                            if self.window_hidden {
                                self.notify_system("updater", "reims-vgpu 下载失败", Some(err));
                            } else {
                                self.pending_toasts.push(PendingToast {
                                    title: format!("下载 {tag} 失败"),
                                    description: Some(truncate_one_line(&err, 120)),
                                    ok: false,
                                });
                            }
                        }
                    }
                }
            }
        }
        if tray_dirty {
            self.sync_tray();
        }
    }

    /// Returns `(port, is_lan)` for SSH, supporting both `--ssh-port` and `--forward ...-:22`.
    fn effective_ssh(&self) -> (u16, bool) {
        self.detail
            .as_ref()
            .and_then(VmDetail::effective_ssh)
            .unwrap_or((22, true))
    }

    fn ssh_command(&self) -> String {
        let (port, _) = self.effective_ssh();
        let host = self.effective_ssh_host();
        if port == 22 {
            format!("ssh {}@{host}", self.prefs.ssh_user)
        } else {
            format!("ssh -p {port} {}@{host}", self.prefs.ssh_user)
        }
    }

    fn build_tray_menu(&self) -> (TrayMenu, String, bool) {
        let vm = &self.selected_vm;
        let running = self.detail.as_ref().is_some_and(|d| d.running);
        let net_enabled = self
            .detail
            .as_ref()
            .and_then(|d| d.toml.as_ref())
            .map(|t| t.network.enabled)
            .unwrap_or(true);
        let busy = self.busy_action.is_some();
        let (ssh_port, _) = self.effective_ssh();
        let ssh_host = self.effective_ssh_host();

        let status_label = if let Some(act) = &self.busy_action {
            format!("{vm} · 正在{act}…")
        } else if let Some(d) = &self.detail {
            if d.running {
                match d.pid {
                    Some(pid) => format!("{vm} · 运行中 (PID {pid})"),
                    None => format!("{vm} · 运行中"),
                }
            } else {
                format!("{vm} · 已关机")
            }
        } else {
            format!("{vm} · 读取中…")
        };

        let mut menu = TrayMenu::new()
            .item(TrayItem::new("status", &status_label).disabled(true))
            .separator()
            .item(TrayItem::new("start", "启动虚拟机").disabled(busy || running))
            .item(TrayItem::new("start-headless", "无头启动").disabled(busy || running))
            .item(TrayItem::new("restart", "完全重启（重载配置）").disabled(busy || !running))
            .item(TrayItem::new("stop", "温和关机").disabled(busy || !running))
            .item(TrayItem::new("force-stop", "强制断电").disabled(busy || !running))
            .separator();

        // Network submenu
        let net_label = if net_enabled {
            "启用 NAT 网络（已开启）"
        } else {
            "启用 NAT 网络（已关闭）"
        };
        let mut net_sub = TrayMenu::new().item(
            TrayItem::new("toggle-network", net_label)
                .checked(net_enabled)
                .disabled(busy),
        );
        let vm_lan = self.is_vm_lan_enabled();
        net_sub = net_sub.item(
            TrayItem::new(
                "toggle-vm-lan",
                if vm_lan {
                    "允许局域网访问 SSH/LocalSend（已开启）"
                } else {
                    "允许局域网访问 SSH/LocalSend（仅本机）"
                },
            )
            .checked(vm_lan)
            .disabled(busy),
        );
        if running {
            net_sub = net_sub.item(
                TrayItem::new(
                    "toggle-network-restart",
                    if net_enabled {
                        "关闭网络并重启生效"
                    } else {
                        "开启网络并重启生效"
                    },
                )
                .disabled(busy),
            );
        }
        menu = menu.submenu("网络控制", net_sub);

        // File sharing quick submenu
        let webdav_on = self.webdav.as_ref().is_some_and(WebDavHandle::is_running);
        let file_sub = TrayMenu::new()
            .item(
                TrayItem::new(
                    "toggle-webdav",
                    format!("内置共享文件夹 WebDAV (:{})", self.prefs.webdav_port),
                )
                .checked(webdav_on),
            )
            .item(
                TrayItem::new("toggle-host-drop", "窗口拖放自动上传到 macOS")
                    .checked(self.prefs.host_drop_enabled),
            )
            .separator()
            .item(TrayItem::new("open-files", "打开文件传输与共享管理…"));
        menu = menu.submenu("文件共享与传输", file_sub);

        // Quick SSH
        menu = menu.item(
            TrayItem::new("open-ssh", format!("打开 SSH 终端 ({ssh_host}:{ssh_port})"))
                .disabled(!running || ssh_port == 0),
        );

        // Switch VM submenu
        if self.vms.len() > 1 {
            let mut vm_sub = TrayMenu::new();
            for item in &self.vms {
                let tag = if item.state == "running" {
                    format!("{}（运行中）", item.name)
                } else {
                    format!("{}（已关机）", item.name)
                };
                vm_sub = vm_sub.item(
                    TrayItem::new(format!("vm:{}", item.name), tag)
                        .checked(item.name == self.selected_vm),
                );
            }
            menu = menu.submenu("切换虚拟机", vm_sub);
        }

        let toggle_win_label = if self.window_hidden {
            "显示控制台窗口"
        } else {
            "隐藏到系统托盘"
        };

        menu = menu
            .separator()
            .item(TrayItem::new("toggle-window", toggle_win_label))
            .item(TrayItem::new("refresh", "立即刷新状态"))
            .separator()
            .item(TrayItem::new("quit", "退出控制台"));

        let tooltip = format!(
            "Reims vGPU — {status_label}\n网络: {} · WebDAV: {}",
            if net_enabled { "开启" } else { "关闭" },
            if webdav_on { "开启" } else { "关闭" }
        );

        (menu, tooltip, running)
    }

    fn sync_tray(&mut self) {
        let (menu, tooltip, running) = self.build_tray_menu();
        let Some(tray) = &self.tray else {
            return;
        };
        if self.last_tray_running != Some(running) {
            let bmp = if running {
                &self.tray_icon_running
            } else {
                &self.tray_icon_idle
            };
            tray.set_icon(bmp);
            self.last_tray_running = Some(running);
        }
        if self.last_tray_tooltip != tooltip {
            tray.set_tooltip(&tooltip);
            self.last_tray_tooltip = tooltip;
        }
        if self.last_tray_menu.as_ref() != Some(&menu) {
            tray.set_menu(&menu);
            self.last_tray_menu = Some(menu);
        }
    }

    fn handle_tray_events(&mut self, app: &mut AppControl<'_>) {
        let events: Vec<TrayEvent> = self.tray.iter().flat_map(Tray::events).collect();
        for ev in events {
            match ev {
                TrayEvent::Clicked => {
                    if self.window_hidden {
                        self.window_hidden = false;
                        app.focus_window(Window::MAIN);
                    } else {
                        self.window_hidden = true;
                        app.hide_window(Window::MAIN);
                    }
                    self.sync_tray();
                }
                TrayEvent::Menu(id) => self.dispatch_tray_menu(&id, app),
                _ => {}
            }
        }
    }

    fn dispatch_tray_menu(&mut self, id: &str, app: &mut AppControl<'_>) {
        let vm = self.selected_vm.clone();
        match id {
            "start" => {
                self.run_bg_action("启动虚拟机", false, move |env| env.run(&["start", &vm]));
            }
            "start-headless" => {
                self.run_bg_action("无头启动虚拟机", false, move |env| {
                    env.run(&["start", &vm, "--headless"])
                });
            }
            "restart" => {
                self.run_bg_action("重启虚拟机", false, move |env| {
                    let s1 = env.run(&["stop", &vm])?;
                    let s2 = env.run(&["start", &vm])?;
                    Ok(format!("{s1}\n{s2}"))
                });
            }
            "stop" => {
                self.run_bg_action("温和关机", false, move |env| env.run(&["stop", &vm]));
            }
            "force-stop" => {
                self.run_bg_action("强制断电", false, move |env| {
                    env.run(&["stop", &vm, "--force"])
                });
            }
            "toggle-network" => {
                let next = !self
                    .detail
                    .as_ref()
                    .and_then(|d| d.toml.as_ref())
                    .map(|t| t.network.enabled)
                    .unwrap_or(true);
                let label = if next { "开启网络" } else { "关闭网络" };
                self.run_bg_action(label, true, move |env| env.set_network(&vm, next));
            }
            "toggle-network-restart" => {
                let next = !self
                    .detail
                    .as_ref()
                    .and_then(|d| d.toml.as_ref())
                    .map(|t| t.network.enabled)
                    .unwrap_or(true);
                let label = if next {
                    "开启网络并重启"
                } else {
                    "关闭网络并重启"
                };
                self.run_bg_action(label, true, move |env| {
                    let s1 = env.set_network(&vm, next)?;
                    let s2 = env.run(&["stop", &vm])?;
                    let s3 = env.run(&["start", &vm])?;
                    Ok(format!("{s1}\n{s2}\n{s3}"))
                });
            }
            "toggle-vm-lan" => {
                if let Some(detail) = self.detail.clone() {
                    let next = !self.is_vm_lan_enabled();
                    let label = if next {
                        "开启局域网访问（重启虚拟机后生效）"
                    } else {
                        "关闭局域网访问（重启虚拟机后生效）"
                    };
                    self.run_bg_action(label, true, move |env| {
                        env.set_lan_access(&vm, &detail, next)
                    });
                }
            }
            "toggle-webdav" => {
                self.prefs.webdav_enabled = !self.prefs.webdav_enabled;
                self.prefs.save(&self.env.prefs_path());
                self.sync_background_services();
                self.sync_tray();
            }
            "toggle-host-drop" => {
                self.prefs.host_drop_enabled = !self.prefs.host_drop_enabled;
                self.prefs.save(&self.env.prefs_path());
                self.sync_background_services();
                self.sync_tray();
            }
            "open-files" => {
                self.page = NavPage::Files;
                self.window_hidden = false;
                app.focus_window(Window::MAIN);
                self.sync_tray();
            }
            "open-ssh" => {
                let (port, _) = self.effective_ssh();
                let user = self.prefs.ssh_user.clone();
                let host = self.effective_ssh_host();
                let key = self.env.ssh_key_path();
                if port > 0
                    && let Err(e) = self.env.open_ssh_terminal(&user, &host, port, Some(&key))
                {
                    self.notify_system("ssh", "无法打开 SSH 终端", Some(e));
                }
            }
            "toggle-window" => {
                if self.window_hidden {
                    self.window_hidden = false;
                    app.focus_window(Window::MAIN);
                } else {
                    self.window_hidden = true;
                    app.hide_window(Window::MAIN);
                }
                self.sync_tray();
            }
            "refresh" => {
                self.trigger_refresh(true);
            }
            "quit" => {
                self.quitting = true;
                if let Some(w) = self.webdav.take() {
                    w.stop();
                }
                if let Some(h) = self.host_drop.take() {
                    h.stop();
                }
                self.tray = None;
                app.quit();
            }
            other if other.starts_with("vm:") => {
                let chosen = other.trim_start_matches("vm:").to_string();
                self.selected_vm = chosen.clone();
                if let Ok(mut g) = self.shared_selected_vm.lock() {
                    *g = chosen.clone();
                }
                self.prefs.selected_vm = chosen;
                self.prefs.save(&self.env.prefs_path());
                self.form.dirty = false;
                self.form_loaded_for = None;
                self.trigger_refresh(true);
                self.sync_tray();
            }
            _ => {}
        }
    }

    fn render_sidebar(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let bg = theme.surface;

        ui.column()
            .w(232)
            .h_fill()
            .bg(bg)
            .p(14)
            .gap(12)
            .children(|ui| {
                ui.row().gap(10).items_center().px(6).py(4).children(|ui| {
                    ui.container(
                        cpui::Style::row()
                            .w(34)
                            .h(34)
                            .rounded(8)
                            .bg(theme.accent)
                            .items_center()
                            .justify_center(),
                    )
                    .children(|ui| {
                        ui.icon(IconName::Monitor)
                            .size(18)
                            .text_color(theme.accent_foreground);
                    });
                    ui.column().gap(1).children(|ui| {
                        ui.text("Reims vGPU").font_bold().text_size(15);
                        ui.text("macOS 虚拟机控制台").text_sm().muted();
                    });
                });

                if !self.vms.is_empty() {
                    let vm_opts: Vec<(String, String)> = self
                        .vms
                        .iter()
                        .map(|v| {
                            let dot = if v.state == "running" { "●" } else { "○" };
                            (v.name.clone(), format!("{dot} {}", v.name))
                        })
                        .collect();
                    let mut chosen = self.selected_vm.clone();
                    if ui.select(&mut chosen, &vm_opts).w_fill().changed() {
                        self.selected_vm = chosen.clone();
                        if let Ok(mut g) = self.shared_selected_vm.lock() {
                            *g = chosen.clone();
                        }
                        self.prefs.selected_vm = chosen;
                        self.prefs.save(&self.env.prefs_path());
                        self.form.dirty = false;
                        self.form_loaded_for = None;
                        self.trigger_refresh(true);
                        self.sync_tray();
                    }
                }

                ui.separator();

                let running = self.detail.as_ref().is_some_and(|d| d.running);
                let dirty = self.form.dirty;
                let snap_count = self.snapshots.len();
                let share_count = self.prefs.shared_folders.len();
                ui.column().gap(4).w_fill().children(|ui| {
                    if running {
                        ui.sidebar_item(&mut self.page, NavPage::Dashboard, "总览与控制")
                            .icon(IconName::Monitor)
                            .badge("运行中");
                    } else {
                        ui.sidebar_item(&mut self.page, NavPage::Dashboard, "总览与控制")
                            .icon(IconName::Monitor);
                    }
                    if !self.vms.is_empty() {
                        ui.sidebar_item(&mut self.page, NavPage::VmManage, "新建与管理")
                            .icon(IconName::Cube)
                            .badge(self.vms.len());
                    } else {
                        ui.sidebar_item(&mut self.page, NavPage::VmManage, "新建与管理")
                            .icon(IconName::Cube);
                    }
                    if share_count > 0 {
                        ui.sidebar_item(&mut self.page, NavPage::Files, "文件传输与共享")
                            .icon(IconName::FolderOpen)
                            .badge(share_count);
                    } else {
                        ui.sidebar_item(&mut self.page, NavPage::Files, "文件传输与共享")
                            .icon(IconName::FolderOpen);
                    }
                    if dirty {
                        ui.sidebar_item(&mut self.page, NavPage::Settings, "硬件与网络")
                            .icon(IconName::Settings)
                            .badge("未保存");
                    } else {
                        ui.sidebar_item(&mut self.page, NavPage::Settings, "硬件与网络")
                            .icon(IconName::Settings);
                    }
                    if snap_count > 0 {
                        ui.sidebar_item(&mut self.page, NavPage::Snapshots, "快照管理")
                            .icon(IconName::Camera)
                            .badge(snap_count);
                    } else {
                        ui.sidebar_item(&mut self.page, NavPage::Snapshots, "快照管理")
                            .icon(IconName::Camera);
                    }
                    ui.sidebar_item(&mut self.page, NavPage::Remote, "远程与诊断")
                        .icon(IconName::Terminal);
                    if self.download_progress.is_some() {
                        ui.sidebar_item(&mut self.page, NavPage::Updater, "组件与更新")
                            .icon(IconName::Download)
                            .badge("下载中");
                    } else if !self.env.is_ctl_available() {
                        ui.sidebar_item(&mut self.page, NavPage::Updater, "组件与更新")
                            .icon(IconName::Download)
                            .badge("未安装");
                    } else {
                        ui.sidebar_item(&mut self.page, NavPage::Updater, "组件与更新")
                            .icon(IconName::Download);
                    }
                    ui.sidebar_item(&mut self.page, NavPage::Logs, "实时日志")
                        .icon(IconName::FileText);
                });

                ui.spacer();

                if let Some(action) = &self.busy_action {
                    ui.row()
                        .w_fill()
                        .p(10)
                        .gap(8)
                        .rounded_md()
                        .bg_muted()
                        .items_center()
                        .children(|ui| {
                            ui.spinner().size(14);
                            ui.text(format!("正在{action}…")).text_sm().truncate();
                        });
                }

                ui.separator();

                ui.column().gap(8).w_fill().children(|ui| {
                    if ui
                        .switch(&mut self.prefs.close_to_tray, "关闭时最小化到托盘")
                        .changed()
                    {
                        self.prefs.save(&self.env.prefs_path());
                    }
                    const APPS: [(Appearance, &str); 3] = [
                        (Appearance::System, "外观：跟随系统"),
                        (Appearance::Light, "外观：浅色"),
                        (Appearance::Dark, "外观：深色"),
                    ];
                    if ui.select(&mut self.appearance, &APPS).w_fill().changed() {
                        ui.set_appearance(self.appearance);
                        self.prefs.appearance = appearance_to_str(self.appearance).into();
                        self.prefs.save(&self.env.prefs_path());
                    }
                    if ui
                        .button("立即刷新状态")
                        .outline()
                        .icon(IconName::Refresh)
                        .w_fill()
                        .clicked()
                    {
                        self.trigger_refresh(true);
                        ui.toast("已刷新虚拟机状态");
                    }
                });
            });
    }

    fn render_dashboard(&mut self, ui: &mut Ui<'_>) {
        let vm_name = self.selected_vm.clone();
        let detail = self.detail.clone();
        let busy = self.busy_action.is_some();

        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.column().gap(4).children(|ui| {
                    ui.row().gap(10).items_center().children(|ui| {
                        ui.title(&vm_name);
                        if let Some(d) = &detail {
                            if d.running {
                                let label = match (d.pid, d.headless) {
                                    (Some(pid), true) => format!("运行中（无头 · PID {pid}）"),
                                    (Some(pid), false) => format!("运行中 · PID {pid}"),
                                    (None, _) => "运行中".into(),
                                };
                                ui.badge(label).success();
                            } else {
                                ui.badge("已关机");
                            }
                        } else {
                            ui.badge("读取中…");
                        }
                    });
                    if let Some(d) = &detail {
                        ui.text(&d.kind).text_sm().muted();
                    }
                });

                let (ssh_port, _) = self.effective_ssh();
                let ssh_host = self.effective_ssh_host();
                let ssh_user = self.prefs.ssh_user.clone();
                let key_path = self.env.ssh_key_path();
                let running = detail.as_ref().is_some_and(|d| d.running);
                if ui
                    .button(format!("打开 SSH ({ssh_host}:{ssh_port})"))
                    .icon(IconName::Terminal)
                    .outline()
                    .disabled(!running || ssh_port == 0)
                    .clicked()
                {
                    match self
                        .env
                        .open_ssh_terminal(&ssh_user, &ssh_host, ssh_port, Some(&key_path))
                    {
                        Ok(()) => {
                            ui.toast("已启动 SSH 终端").success();
                        }
                        Err(e) => {
                            ui.toast("无法启动 SSH 终端").description(e).danger();
                        }
                    }
                }
            });

        if let Some(err) = &self.last_error {
            ui.alert(err).title("读取状态时出错").danger();
        }

        let running = detail.as_ref().is_some_and(|d| d.running);
        ui.card().w_fill().children(|ui| {
            ui.heading("电源与窗口控制");
            ui.text("支持在 Windows 右下角系统托盘右键一键启停、切换网络与开关文件共享服务。")
                .text_sm()
                .muted();

            ui.flow().gap(10).w_fill().children(|ui| {
                if ui
                    .button("启动虚拟机")
                    .primary()
                    .icon(IconName::Play)
                    .disabled(busy || running)
                    .clicked()
                {
                    let name = vm_name.clone();
                    self.run_bg_action("启动虚拟机", false, move |env| env.run(&["start", &name]));
                }

                if ui
                    .button("无头启动")
                    .outline()
                    .icon(IconName::EyeOff)
                    .disabled(busy || running)
                    .clicked()
                {
                    let name = vm_name.clone();
                    self.run_bg_action("无头启动虚拟机", false, move |env| {
                        env.run(&["start", &name, "--headless"])
                    });
                }

                if ui
                    .button("温和关机")
                    .outline()
                    .icon(IconName::Power)
                    .disabled(busy || !running)
                    .clicked()
                {
                    let name = vm_name.clone();
                    self.run_bg_action("温和关机", false, move |env| env.run(&["stop", &name]));
                }

                if ui
                    .button("完全重启（重载配置）")
                    .outline()
                    .icon(IconName::RotateCcw)
                    .disabled(busy || !running)
                    .clicked()
                {
                    let name = vm_name.clone();
                    self.run_bg_action("重启虚拟机", false, move |env| {
                        let s1 = env.run(&["stop", &name])?;
                        let s2 = env.run(&["start", &name])?;
                        Ok(format!("{s1}\n{s2}"))
                    });
                }

                if ui
                    .button("强制断电")
                    .danger()
                    .icon(IconName::Stop)
                    .disabled(busy || !running)
                    .clicked()
                {
                    ui.open_dialog("force-stop-confirm");
                }
            });
        });

        if ui
            .alert_dialog("force-stop-confirm", "确认强制断电？")
            .description("强制断电会立即终止 QEMU 进程，macOS 中未保存的文件可能丢失。建议优先使用「温和关机」。")
            .confirm("强制断电")
            .danger()
            .confirmed()
        {
            let name = vm_name.clone();
            self.run_bg_action("强制断电", false, move |env| {
                env.run(&["stop", &name, "--force"])
            });
        }

        if !self.env.is_ctl_available() {
            ui.card().w_fill().children(|ui| {
                ui.heading("尚未安装 reims-vgpu 内核");
                ui.text("首次使用可前往「组件与更新」一键下载官方 Windows x86_64 预编译包，随后在「新建与管理」中选择您的 macOS 镜像创建虚拟机。")
                    .text_sm()
                    .muted();
                if ui
                    .button("前往下载 reims-vgpu")
                    .primary()
                    .icon(IconName::Download)
                    .clicked()
                {
                    self.page = NavPage::Updater;
                }
            });
        } else if self.vms.is_empty() {
            ui.card().w_fill().children(|ui| {
                ui.heading("尚未创建虚拟机");
                ui.text("reims-vgpu 内核已就绪，点击下方按钮使用您准备好的 macOS 镜像创建第一台虚拟机。")
                    .text_sm()
                    .muted();
                if ui
                    .button("新建虚拟机")
                    .primary()
                    .icon(IconName::Plus)
                    .clicked()
                {
                    self.page = NavPage::VmManage;
                    self.vm_manage_tab = VmManageTab::Create;
                }
            });
        }

        if let Some(d) = &detail {
            ui.row().gap(12).w_fill().children(|ui| {
                ui.card().w_fill().children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Cpu).size(15);
                        ui.text("虚拟处理器").text_sm().muted();
                    });
                    ui.text(format!("{} vCPU", d.cpus))
                        .font_bold()
                        .text_size(20);
                    ui.text(if d.cpu_model.is_empty() {
                        "WHPX 硬件加速"
                    } else {
                        d.cpu_model.as_str()
                    })
                    .text_sm()
                    .muted()
                    .truncate();
                });

                ui.card().w_fill().children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Zap).size(15);
                        ui.text("内存分配").text_sm().muted();
                    });
                    ui.text(&d.memory).font_bold().text_size(20);
                    let mem_sub = match d.process_mem_mb {
                        Some(mb) => format!("当前宿主占用 {:.2} GB", mb as f64 / 1024.0),
                        None => "已关机（未占用内存）".into(),
                    };
                    ui.text(mem_sub).text_sm().muted().truncate();
                });

                ui.card().w_fill().children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::HardDrive).size(15);
                        ui.text("虚拟磁盘 (E 盘)").text_sm().muted();
                    });
                    let disk_used = d
                        .disk_bytes
                        .map(format_bytes)
                        .unwrap_or_else(|| "未知".into());
                    ui.text(disk_used).font_bold().text_size(20);
                    ui.text(&d.disk).text_sm().muted().truncate();
                });
            });

            ui.card().w_fill().children(|ui| {
                ui.heading("网络、文件服务与端口转发状态");
                ui.flow().gap(8).w_fill().children(|ui| {
                    if let Some((port, is_lan)) = d.effective_ssh() {
                        let scope = if is_lan { "本机+局域网" } else { "仅本机" };
                        let text = format!(
                            "SSH :{port} ({scope}) {}",
                            if d.ssh_reachable { "已连通" } else { "未监听" }
                        );
                        if d.ssh_reachable {
                            ui.badge(text).success();
                        } else {
                            ui.badge(text);
                        }
                    }
                    for &(hp, gp, ok) in &d.forward_probes {
                        if gp == 22 {
                            continue;
                        }
                        let tag = match gp {
                            5900 => "VNC",
                            445 => "SMB",
                            53317 => "LocalSend",
                            _ => "TCP",
                        };
                        let text = format!(
                            "{tag} :{hp}→{gp} {}",
                            if ok { "已连通" } else { "未监听" }
                        );
                        if ok {
                            ui.badge(text).success();
                        } else {
                            ui.badge(text);
                        }
                    }
                    if self.webdav.as_ref().is_some_and(WebDavHandle::is_running) {
                        ui.badge(format!("WebDAV 共享 :{} 运行中", self.prefs.webdav_port))
                            .success();
                    }
                    if self.host_drop.as_ref().is_some_and(HostDropHandle::is_running)
                        && self.prefs.host_drop_enabled
                    {
                        ui.badge(format!("窗口拖放 :{} 就绪", DEFAULT_DROP_PORT))
                            .success();
                    }
                });

                ui.separator();

                info_row(ui, "显示与分辨率", &d.display);
                info_row(ui, "图形设备", &d.gpu);
                info_row(ui, "网络配置", &d.network_text);
                info_row(ui, "虚拟机目录", &d.dir.display().to_string());

                ui.flow().gap(8).w_fill().children(|ui| {
                    if ui
                        .button("打开文件传输与共享")
                        .outline()
                        .small()
                        .icon(IconName::FolderOpen)
                        .clicked()
                    {
                        self.page = NavPage::Files;
                    }
                    let ssh_cmd = self.ssh_command();
                    if ui
                        .button("复制 SSH 命令")
                        .outline()
                        .small()
                        .icon(IconName::Copy)
                        .clicked()
                    {
                        ui.copy_text(&ssh_cmd);
                        ui.toast("已复制 SSH 命令").description(ssh_cmd);
                    }
                    if ui
                        .button("打开虚拟机目录")
                        .outline()
                        .small()
                        .icon(IconName::Folder)
                        .clicked()
                    {
                        let _ = self.env.open_folder(&d.dir);
                    }
                });
            });
        }

        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.heading("操作记录");
                    if ui.button("查看完整日志").ghost().small().clicked() {
                        self.page = NavPage::Logs;
                        self.log_tab = LogTab::Console;
                    }
                });
            let recent: String = self
                .console_log
                .iter()
                .rev()
                .take(6)
                .rev()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            ui.text(recent).mono().text_sm().muted().selectable();
        });
    }

    fn render_files(&mut self, ui: &mut Ui<'_>) {
        // Consume native folder picker results
        if let Some([path]) = ui.file_dialog_result("pick-webdav-dir") {
            let p_str = path.to_string_lossy().to_string();
            if self.new_webdav_name.trim().is_empty()
                && let Some(fname) = path.file_name()
            {
                self.new_webdav_name = sanitize_share_name(&fname.to_string_lossy());
            }
            self.new_webdav_path = p_str;
        }
        if let Some([path]) = ui.file_dialog_result("pick-smb-dir") {
            let p_str = path.to_string_lossy().to_string();
            if self.new_smb_name.trim().is_empty()
                && let Some(fname) = path.file_name()
            {
                self.new_smb_name = sanitize_share_name(&fname.to_string_lossy());
            }
            self.new_smb_path = p_str;
        }

        ui.column().gap(2).children(|ui| {
            ui.title("文件传输与共享中心");
            ui.text("集成「共享文件夹（内置 WebDAV + Windows SMB）」「窗口直接拖放上传」「LocalSend 互传指南」三种方案。")
                .text_sm()
                .muted();
        });

        const FTABS: [(FilesTab, &str); 3] = [
            (FilesTab::SharedFolders, "共享文件夹（方案一）"),
            (FilesTab::HostDrop, "窗口拖放上传（方案三）"),
            (FilesTab::LocalSendGuide, "LocalSend 帮助指南（方案二）"),
        ];
        ui.tabs(&mut self.files_tab, &FTABS);

        match self.files_tab {
            FilesTab::SharedFolders => self.render_files_shared_folders(ui),
            FilesTab::HostDrop => self.render_files_host_drop(ui),
            FilesTab::LocalSendGuide => self.render_files_localsend_guide(ui),
        }
    }

    fn render_files_shared_folders(&mut self, ui: &mut Ui<'_>) {
        let webdav_on = self.webdav.as_ref().is_some_and(WebDavHandle::is_running);
        let port = self.prefs.webdav_port;
        let root_url = format!("http://10.0.2.2:{port}/");

        // === 正向共享（Windows → macOS）方式 A：内置 WebDAV（免管理员权限，推荐）===
        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.heading("正向共享 · 方式 A：内置 WebDAV（免管理员权限，推荐）");
                        ui.badge("Windows → macOS").primary();
                        if webdav_on {
                            let scope = if self.prefs.webdav_allow_lan {
                                "本机+局域网"
                            } else {
                                "仅本机与虚拟机"
                            };
                            ui.badge(format!("运行中 :{port} · {scope}")).success();
                        } else {
                            ui.badge("已停止");
                        }
                    });
                    ui.row().gap(14).items_center().children(|ui| {
                        if ui
                            .switch(&mut self.prefs.webdav_allow_lan, "允许局域网访问")
                            .changed()
                        {
                            self.prefs.save(&self.env.prefs_path());
                            self.sync_background_services();
                        }
                        if ui
                            .switch(&mut self.prefs.webdav_enabled, "启用服务")
                            .changed()
                        {
                            self.prefs.save(&self.env.prefs_path());
                            self.sync_background_services();
                            self.sync_tray();
                        }
                    });
                });

            ui.text("把 Windows 文件夹共享给 macOS 使用（类似 VMware 共享文件夹）：由本程序内置运行，免管理员权限。在 macOS 访达按 ⌘K 粘贴下方地址，选「客人」即可像本地磁盘一样双向读写；关闭「允许局域网访问」时仅本机与虚拟机可见，更安全。")
                .text_sm()
                .muted();

            if let Some(err) = &self.webdav_error {
                ui.alert(err).title("WebDAV 服务启动失败").danger();
            }

            ui.flow().gap(8).items_center().children(|ui| {
                ui.text(format!("macOS 访达挂载地址：{root_url}"))
                    .mono()
                    .text_sm()
                    .selectable();
                if ui
                    .button("复制访达地址")
                    .primary()
                    .small()
                    .icon(IconName::Copy)
                    .clicked()
                {
                    ui.copy_text(&root_url);
                    ui.toast("已复制 WebDAV 挂载地址")
                        .description("在 macOS 访达按 ⌘K 粘贴连接即可")
                        .success();
                }
                if let Some(lan) = &self.lan_ip {
                    if self.prefs.webdav_allow_lan {
                        let lan_url = format!("http://{lan}:{port}/");
                        if ui
                            .button(format!("复制局域网地址 ({lan})"))
                            .outline()
                            .small()
                            .icon(IconName::Copy)
                            .clicked()
                        {
                            ui.copy_text(&lan_url);
                            ui.toast("已复制局域网 WebDAV 地址").description(lan_url);
                        }
                    }
                }
            });

            ui.separator();

            // Add new WebDAV shared folder
            ui.flow().gap(8).items_center().w_fill().children(|ui| {
                ui.text_input(&mut self.new_webdav_name)
                    .placeholder("共享名（如 Share）")
                    .w(200);
                ui.text_input(&mut self.new_webdav_path)
                    .placeholder("Windows 目录路径（如 E:\\共享）")
                    .w(280);
                if ui
                    .button("选择目录…")
                    .outline()
                    .small()
                    .icon(IconName::FolderOpen)
                    .clicked()
                {
                    ui.show_file_dialog(
                        "pick-webdav-dir",
                        FileDialog::open_folder().title("选择要共享给 macOS 的 Windows 目录"),
                    );
                }
                ui.switch(&mut self.new_webdav_ro, "只读");
                if ui
                    .button("添加共享")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .clicked()
                {
                    let name = sanitize_share_name(self.new_webdav_name.trim());
                    let path = self.new_webdav_path.trim().to_string();
                    if name.is_empty() || path.is_empty() {
                        ui.toast("请填写共享名和目录路径").danger();
                    } else if !std::path::Path::new(&path).is_dir() {
                        ui.toast("目录不存在").description(&path).danger();
                    } else if self
                        .prefs
                        .shared_folders
                        .iter()
                        .any(|s| s.name.eq_ignore_ascii_case(&name))
                    {
                        ui.toast("该共享名已存在").danger();
                    } else {
                        self.prefs.shared_folders.push(SharedFolder {
                            name: name.clone(),
                            path,
                            read_only: self.new_webdav_ro,
                        });
                        self.prefs.save(&self.env.prefs_path());
                        self.sync_background_services();
                        self.new_webdav_name.clear();
                        self.new_webdav_path.clear();
                        self.new_webdav_ro = false;
                        ui.toast(format!("已添加共享文件夹「{name}」")).success();
                    }
                }
            });

            ui.separator();

            // List configured WebDAV shared folders
            if self.prefs.shared_folders.is_empty() {
                ui.empty("尚未添加共享文件夹")
                    .icon(IconName::FolderOpen)
                    .description("点击上方「选择目录…」添加一个 Windows 文件夹即可立即在 macOS 访达挂载。");
            } else {
                let mut remove_idx: Option<usize> = None;
                let mut toggle_ro_idx: Option<usize> = None;
                let items = self.prefs.shared_folders.clone();
                for (idx, item) in items.iter().enumerate() {
                    let mount_url = format!("http://10.0.2.2:{port}/{}/", item.name);
                    ui.key(&item.name, |ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(4)
                            .children(|ui| {
                                ui.column().gap(2).children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text(&item.name).font_semibold();
                                        if item.read_only {
                                            ui.badge("只读");
                                        } else {
                                            ui.badge("可读写").success();
                                        }
                                    });
                                    ui.text(format!("{}  →  {mount_url}", item.path))
                                        .text_sm()
                                        .muted()
                                        .mono()
                                        .selectable();
                                });
                                ui.row().gap(6).children(|ui| {
                                    if ui
                                        .button("复制地址")
                                        .outline()
                                        .small()
                                        .icon(IconName::Copy)
                                        .clicked()
                                    {
                                        ui.copy_text(&mount_url);
                                        ui.toast("已复制挂载地址").description(&mount_url);
                                    }
                                    if ui
                                        .button("打开")
                                        .outline()
                                        .small()
                                        .icon(IconName::FolderOpen)
                                        .clicked()
                                    {
                                        let _ = self.env.open_folder(std::path::Path::new(&item.path));
                                    }
                                    if ui
                                        .button(if item.read_only { "改为读写" } else { "改为只读" })
                                        .ghost()
                                        .small()
                                        .clicked()
                                    {
                                        toggle_ro_idx = Some(idx);
                                    }
                                    if ui
                                        .button("移除")
                                        .danger()
                                        .small()
                                        .icon(IconName::Trash)
                                        .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                });
                            });
                        ui.separator();
                    });
                }
                if let Some(i) = toggle_ro_idx {
                    if let Some(entry) = self.prefs.shared_folders.get_mut(i) {
                        entry.read_only = !entry.read_only;
                    }
                    self.prefs.save(&self.env.prefs_path());
                    self.sync_background_services();
                }
                if let Some(i) = remove_idx {
                    let removed = self.prefs.shared_folders.remove(i);
                    self.prefs.save(&self.env.prefs_path());
                    self.sync_background_services();
                    ui.toast(format!("已移除共享「{}」", removed.name));
                }
            }
        });

        // === 正向共享（Windows → macOS）方式 B：Windows 原生 SMB 共享管理 ===
        let busy = self.busy_action.is_some();
        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.heading("正向共享 · 方式 B：Windows 原生 SMB（大文件满速 · 需 UAC）");
                        ui.badge("Windows → macOS").primary();
                    });
                    if ui
                        .button("刷新 SMB 列表")
                        .outline()
                        .small()
                        .icon(IconName::Refresh)
                        .clicked()
                    {
                        self.trigger_refresh(true);
                    }
                });

            ui.text("同样是把 Windows 文件夹共享给 macOS：通过 Windows 原生 SMB (445 端口) 共享，适合拷贝超大视频/镜像文件。在 macOS 访达按 ⌘K 输入 smb://10.0.2.2/共享名，用你的 Windows 账号密码登录并勾选「记住密码」。")
                .text_sm()
                .muted();

            ui.flow().gap(8).items_center().w_fill().children(|ui| {
                ui.text_input(&mut self.new_smb_name)
                    .placeholder("SMB 共享名（如 MacShare）")
                    .w(210);
                ui.text_input(&mut self.new_smb_path)
                    .placeholder("Windows 目录路径（如 E:\\共享）")
                    .w(280);
                if ui
                    .button("选择目录…")
                    .outline()
                    .small()
                    .icon(IconName::FolderOpen)
                    .clicked()
                {
                    ui.show_file_dialog(
                        "pick-smb-dir",
                        FileDialog::open_folder().title("选择要设为 Windows SMB 共享的目录"),
                    );
                }
                ui.switch(&mut self.new_smb_ro, "只读");
                if ui
                    .button("创建 SMB 共享（提权）")
                    .outline()
                    .small()
                    .icon(IconName::Plus)
                    .disabled(busy)
                    .clicked()
                {
                    let name = self.new_smb_name.trim().to_string();
                    let path = self.new_smb_path.trim().to_string();
                    let ro = self.new_smb_ro;
                    if name.is_empty() || path.is_empty() {
                        ui.toast("请先填写 SMB 共享名和目录路径").danger();
                    } else {
                        self.new_smb_name.clear();
                        self.new_smb_path.clear();
                        self.run_bg_action(format!("创建 SMB 共享 {name}"), false, move |_| {
                            smb::create_smb_share_elevated(&name, &path, ro)
                        });
                    }
                }
            });

            ui.separator();

            if self.smb_shares.is_empty() {
                ui.text("当前 Windows 尚未创建自定义 SMB 共享文件夹（系统隐藏共享 C$/E$ 已自动过滤）。在上方选择目录即可一键创建。")
                    .text_sm()
                    .muted();
            } else {
                let shares = self.smb_shares.clone();
                for s in shares {
                    let smb_url = format!("smb://10.0.2.2/{}", s.name);
                    ui.key(&s.name, |ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(4)
                            .children(|ui| {
                                ui.column().gap(2).children(|ui| {
                                    ui.text(&s.name).font_semibold();
                                    ui.text(format!("{}  →  {smb_url}", s.path))
                                        .text_sm()
                                        .muted()
                                        .mono()
                                        .selectable();
                                });
                                ui.row().gap(6).children(|ui| {
                                    if ui
                                        .button("复制 SMB 地址")
                                        .outline()
                                        .small()
                                        .icon(IconName::Copy)
                                        .clicked()
                                    {
                                        ui.copy_text(&smb_url);
                                        ui.toast("已复制 SMB 挂载地址").description(&smb_url);
                                    }
                                    if ui
                                        .button("打开")
                                        .outline()
                                        .small()
                                        .icon(IconName::FolderOpen)
                                        .clicked()
                                    {
                                        let _ = self.env.open_folder(std::path::Path::new(&s.path));
                                    }
                                    if ui
                                        .button("取消共享（提权）")
                                        .danger()
                                        .small()
                                        .icon(IconName::Trash)
                                        .disabled(busy)
                                        .clicked()
                                    {
                                        let name = s.name.clone();
                                        self.run_bg_action(
                                            format!("移除 SMB 共享 {name}"),
                                            false,
                                            move |_| smb::remove_smb_share_elevated(&name),
                                        );
                                    }
                                });
                            });
                        ui.separator();
                    });
                }
            }
        });

        // === 反向共享（macOS → Windows）：从物理机 Windows 访问 macOS 里的文件 ===
        let (ssh_port, _) = self.effective_ssh();
        let ssh_host = self.effective_ssh_host();
        let sftp_url = format!("sftp://{}@{}:{ssh_port}", self.prefs.ssh_user, ssh_host);
        ui.card().w_fill().children(|ui| {
            ui.row().gap(8).items_center().children(|ui| {
                ui.heading("反向共享：在 Windows 中直接访问 macOS 虚拟机文件");
                ui.badge("macOS → Windows");
            });
            ui.text("如果你想反过来在 Windows 里浏览、读取或写入 macOS 里的目录，提供以下两种方式：")
                .text_sm()
                .muted();

            ui.column().gap(6).p(12).rounded_md().bg_muted().w_fill().children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("推荐 · SFTP / SSH 全盘访问（已就绪，免改系统端口）").font_semibold();
                    ui.row().gap(6).children(|ui| {
                        if ui.button("复制 SFTP 地址").outline().small().icon(IconName::Copy).clicked() {
                            ui.copy_text(&sftp_url);
                            ui.toast("已复制 SFTP 地址").description(&sftp_url);
                        }
                        let key = self.env.ssh_key_path();
                        let user = self.prefs.ssh_user.clone();
                        if ui
                            .button("打开 SSH 终端")
                            .outline()
                            .small()
                            .icon(IconName::Terminal)
                            .disabled(ssh_port == 0)
                            .clicked()
                        {
                            let _ = self.env.open_ssh_terminal(&user, &ssh_host, ssh_port, Some(&key));
                        }
                    });
                });
                ui.text(format!(
                    "地址：{sftp_url}\n使用 WinSCP、FileZilla、RaiDrive（可映射为 Windows 本地盘符）或 VS Code Remote-SSH 连接即可读写 macOS 全盘。"
                ))
                .text_sm()
                .muted()
                .selectable();
            });

            ui.column().gap(6).p(12).rounded_md().bg_muted().w_fill().children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("macOS 原生 SMB 文件共享（已转发 127.0.0.1:1445 → 445）").font_semibold();
                    if ui.button("复制 127.0.0.1:1445").outline().small().icon(IconName::Copy).clicked() {
                        ui.copy_text("127.0.0.1:1445");
                        ui.toast("已复制 macOS SMB 转发地址 127.0.0.1:1445");
                    }
                });
                ui.text("需先在 macOS「系统设置 → 通用 → 共享 → 文件共享」中打开共享。由于 Windows 资源管理器默认仅连 445 端口（被宿主机占用），访问 1445 建议用支持自定义端口的客户端或直接使用上方 SFTP / 正向共享文件夹。")
                    .text_sm()
                    .muted();
            });
        });
    }

    fn render_files_host_drop(&mut self, ui: &mut Ui<'_>) {
        let vm_name = self.selected_vm.clone();
        let busy = self.busy_action.is_some();
        let receiver_ok = self.host_drop.as_ref().is_some_and(HostDropHandle::is_running);
        let expected_url = format!("http://127.0.0.1:{DEFAULT_DROP_PORT}{DROP_PATH}");
        let vm_drop_url = self
            .detail
            .as_ref()
            .and_then(|d| d.host_drop_url())
            .map(ToString::to_string);
        let vm_configured = vm_drop_url.as_deref() == Some(expected_url.as_str());
        let key_path = self.env.ssh_key_path();
        let key_exists = key_path.is_file();

        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.heading("窗口直接拖放上传（Host-Drop → SCP 桥接）");
                        if receiver_ok && self.prefs.host_drop_enabled {
                            ui.badge("接收服务运行中").success();
                        } else {
                            ui.badge("已暂停");
                        }
                    });
                    if ui
                        .switch(&mut self.prefs.host_drop_enabled, "接收拖放文件")
                        .changed()
                    {
                        self.prefs.save(&self.env.prefs_path());
                        self.sync_background_services();
                        self.sync_tray();
                    }
                });

            ui.text("保持本控制台在托盘运行：直接把 Windows 里的文件、文件夹或 .app/.dmg 拖进 macOS 虚拟机窗口，系统会自动通过 SCP 免密传到 macOS 桌面（或下方自定义目录），完成后弹出 Windows 通知。")
                .text_sm()
                .muted();

            if let Some(err) = &self.host_drop_error {
                ui.alert(err).title("拖放接收服务异常").danger();
            }

            ui.separator();

            // Step 1: VM env var status
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.column().gap(2).children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.text("1. 虚拟机窗口拖放环境变量").font_semibold();
                            if vm_configured {
                                ui.badge("已配置").success();
                            } else {
                                ui.badge("未配置").warning();
                            }
                        });
                        ui.text(format!(
                            "当前 {vm_name}: {}",
                            vm_drop_url.as_deref().unwrap_or("未设置")
                        ))
                        .text_sm()
                        .muted()
                        .mono();
                    });
                    if !vm_configured
                        && ui
                            .button("一键为当前虚拟机启用")
                            .primary()
                            .small()
                            .disabled(busy)
                            .clicked()
                    {
                        let name = vm_name.clone();
                        let u = expected_url.clone();
                        self.run_bg_action("配置窗口拖放环境变量", false, move |env| {
                            env.set_host_drop_env(&name, Some(&u))
                        });
                    }
                });

            ui.separator();

            // Step 2: Passwordless SSH key setup
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.column().gap(2).children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.text("2. macOS 免密 SSH 密钥（首次使用点一次）").font_semibold();
                            if key_exists {
                                ui.badge("本机密钥已生成").success();
                            } else {
                                ui.badge("尚未部署").warning();
                            }
                        });
                        ui.text(format!("密钥路径：{}", key_path.display()))
                            .text_sm()
                            .muted()
                            .mono();
                    });
                    let (ssh_port, _) = self.effective_ssh();
                    let host = self.effective_ssh_host();
                    let user = self.prefs.ssh_user.clone();
                    if ui
                        .button("一键生成并部署免密密钥")
                        .primary()
                        .small()
                        .icon(IconName::Key)
                        .clicked()
                    {
                        match host_drop::launch_deploy_key_terminal(&key_path, &host, ssh_port, &user)
                        {
                            Ok(()) => {
                                ui.toast("已打开部署终端")
                                    .description("请在弹出的终端中输入一次 macOS 密码完成免密绑定")
                                    .success();
                            }
                            Err(e) => {
                                ui.toast("部署启动失败").description(e).danger();
                            }
                        }
                    }
                });

            ui.separator();

            // Step 3: Remote target folder
            ui.column().gap(6).w_fill().children(|ui| {
                ui.text("3. 拖入文件后在 macOS 中的保存位置").font_semibold();
                ui.flow().gap(8).items_center().children(|ui| {
                    if ui
                        .text_input(&mut self.prefs.host_drop_remote_dir)
                        .placeholder("~/Desktop/")
                        .w(240)
                        .changed()
                    {
                        self.prefs.save(&self.env.prefs_path());
                        self.sync_background_services();
                    }
                    for preset in ["~/Desktop/", "~/Downloads/", "~/Documents/"] {
                        if ui.button(preset).outline().small().clicked() {
                            self.prefs.host_drop_remote_dir = preset.into();
                            self.prefs.save(&self.env.prefs_path());
                            self.sync_background_services();
                        }
                    }
                });
            });
        });

        // Recent drop history card
        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.heading("最近拖放传输记录");
                    if !self.drop_history.is_empty()
                        && ui.button("清空记录").ghost().small().clicked()
                    {
                        self.drop_history.clear();
                    }
                });
            if self.drop_history.is_empty() {
                ui.text("暂无拖放记录。部署免密密钥并启动 macOS 后，直接拖文件进虚拟机窗口即可在这里看到实时结果。")
                    .text_sm()
                    .muted();
            } else {
                let text = self.drop_history.join("\n");
                ui.text(text).mono().text_sm().selectable();
            }
        });
    }

    fn render_files_localsend_guide(&mut self, ui: &mut Ui<'_>) {
        let ls_fwd = self.detail.as_ref().and_then(VmDetail::effective_localsend);
        let ls_port = ls_fwd.map(|(p, _)| p).unwrap_or(53318);
        let lan_ip = self.lan_ip.clone().unwrap_or_else(|| "192.168.x.x".into());
        let busy = self.busy_action.is_some();
        let mut vm_lan = self.is_vm_lan_enabled();
        let vm_name = self.selected_vm.clone();

        // Status banner card
        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.heading("LocalSend 端口转发状态");
                        match ls_fwd {
                            Some((p, true)) => {
                                ui.badge(format!("已开启 0.0.0.0:{p} → 53317（本机+局域网）"))
                                    .success();
                            }
                            Some((p, false)) => {
                                ui.badge(format!("已开启 127.0.0.1:{p} → 53317（仅本机）"))
                                    .success();
                            }
                            None => {
                                ui.badge("未配置转发规则").warning();
                            }
                        }
                    });
                    ui.row().gap(10).items_center().children(|ui| {
                        if ui
                            .switch(&mut vm_lan, "允许局域网访问")
                            .disabled(busy)
                            .changed()
                            && let Some(detail) = self.detail.clone()
                        {
                            let name = vm_name.clone();
                            let label = if vm_lan {
                                "开启虚拟机局域网访问（重启生效）"
                            } else {
                                "关闭虚拟机局域网访问（重启生效）"
                            };
                            self.run_bg_action(label, true, move |env| {
                                env.set_lan_access(&name, &detail, vm_lan)
                            });
                        }
                        if vm_lan
                            && ui
                                .button("放行 Windows 防火墙（提权）")
                                .outline()
                                .small()
                                .icon(IconName::ShieldCheck)
                                .disabled(busy)
                                .clicked()
                        {
                            let qemu = self.env.qemu_exe_path();
                            let wd_port = self.prefs.webdav_port;
                            self.run_bg_action("放行 Windows 局域网防火墙规则", false, move |_| {
                                smb::allow_lan_firewall_elevated(&qemu, wd_port)
                            });
                        }
                    });
                });

            ui.text("说明：因为虚拟机使用 QEMU 用户态 NAT（10.0.2.0/24），LocalSend 默认依赖的 UDP 组播发现（224.0.0.167:53317）无法跨 NAT 边界，所以「附近设备」不会自动扫到对方。只需在两侧 LocalSend 的「收藏夹 / 手动输入 IP」里添加一次下方固定地址，之后即可像局域网一样一键秒传，且完全不影响 Clash / 代理。")
                .text_sm()
                .muted();
        });

        // Quick-copy address cards
        ui.card().w_fill().children(|ui| {
            ui.heading("第一步：在两侧 LocalSend 添加固定收藏地址（只需配一次）");

            // Direction 1: macOS -> Windows
            ui.column().gap(4).p(12).rounded_md().bg_muted().w_fill().children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("方向 A：从 macOS 发文件给 Windows 物理机").font_semibold();
                    if ui.button("复制 10.0.2.2").outline().small().icon(IconName::Copy).clicked() {
                        ui.copy_text("10.0.2.2");
                        ui.toast("已复制宿主机网关 10.0.2.2");
                    }
                });
                ui.text("1. 在 Windows 上打开 LocalSend（默认监听端口 53317 即可）。\n2. 在 macOS 的 LocalSend 点击「发送」→ 右上角「地址 / 手动添加」或「收藏夹 → 添加」。\n3. IP 地址填写：10.0.2.2（这是 QEMU NAT 下物理机 Windows 的固定网关），端口填写：53317。\n4. 保存为收藏（如命名“Windows 物理机”），以后选文件直接点它即可发送。")
                    .text_sm();
            });

            // Direction 2: Windows -> macOS
            ui.column().gap(4).p(12).rounded_md().bg_muted().w_fill().children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("方向 B：从 Windows 物理机发文件给 macOS 虚拟机").font_semibold();
                    ui.row().gap(6).children(|ui| {
                        if ui.button("复制 127.0.0.2").outline().small().icon(IconName::Copy).clicked() {
                            ui.copy_text("127.0.0.2");
                            ui.toast("已复制 127.0.0.2");
                        }
                        if ui.button(format!("复制端口 {ls_port}")).outline().small().icon(IconName::Copy).clicked() {
                            ui.copy_text(ls_port.to_string());
                            ui.toast(format!("已复制端口 {ls_port}"));
                        }
                    });
                });
                ui.text(format!(
                    "1. 在 macOS 上打开 LocalSend（保持默认端口 53317，注意 macOS 首次弹窗需允许本地网络权限）。\n2. 在 Windows 的 LocalSend 点击「发送」→「收藏夹 / 手动输入 IP」。\n3. IP 地址填写：127.0.0.2（或 127.0.0.1），端口填写：{ls_port}（本机 53317 留给 Windows 自己，{ls_port} 已自动转发到 macOS 的 53317，不会端口冲突！）。\n4. 保存为收藏（如命名“macOS 虚拟机”），以后一键发送。"
                ))
                .text_sm();
            });

            // Direction 3: LAN phone / other PC -> macOS
            ui.column().gap(4).p(12).rounded_md().bg_muted().w_fill().children(|ui| {
                ui.row().w_fill().justify_between().items_center().children(|ui| {
                    ui.text("方向 C：局域网其他手机/电脑直发给 macOS 虚拟机").font_semibold();
                    if ui.button(format!("复制 {lan_ip}")).outline().small().icon(IconName::Copy).clicked() {
                        ui.copy_text(&lan_ip);
                        ui.toast(format!("已复制本机局域网 IP {lan_ip}"));
                    }
                });
                ui.text(format!(
                    "1. 先点击本页右上角「一键放行 Windows 防火墙」，允许局域网访问端口 {ls_port}。\n2. 在手机或其他电脑的 LocalSend 中手动添加 IP：{lan_ip}，端口：{ls_port}。\n3. 确认 macOS 中的 LocalSend 正在运行，即可从局域网任意设备直接把文件传进 macOS。"
                ))
                .text_sm();
            });
        });

        // Troubleshooting card
        ui.card().w_fill().children(|ui| {
            ui.heading("常见问题排查");
            ui.text("• 连接提示超时或拒绝：请确认修改转发规则后已重启过一次 macOS 虚拟机，且接收端 LocalSend 处于打开状态。\n• macOS 端收不到：打开 macOS「系统设置 → 隐私与安全性 → 本地网络」，确认 LocalSend 开关已打开。\n• 传输更顺手的小技巧：在两端 LocalSend 设置里开启「快速保存（仅限收藏夹设备）」，以后传文件连“接受”都不用点，点完直接落盘！\n• 如需像 VMware 一样直接把 Windows 文件夹挂成磁盘，可切到左侧第一个标签「共享文件夹（方案一）」。")
                .text_sm()
                .muted();
        });
    }

    fn render_settings(&mut self, ui: &mut Ui<'_>) {
        let vm_name = self.selected_vm.clone();
        let busy = self.busy_action.is_some();
        let running = self.detail.as_ref().is_some_and(|d| d.running);

        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.title("硬件与网络配置");
                    ui.text(format!(
                        "编辑 {vm_name} 的配置参数（保存后在下次启动或重启虚拟机时生效）"
                    ))
                    .text_sm()
                    .muted();
                });
                if self.form.dirty {
                    ui.badge("有未保存修改").warning();
                }
            });

        ui.card().w_fill().children(|ui| {
            ui.heading("CPU 与内存");

            ui.column().gap(6).w_fill().children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        ui.text("虚拟 CPU 核心数").font_medium();
                        ui.badge(format!("{} vCPU", self.form.cpus)).primary();
                    });
                if ui.slider(&mut self.form.cpus, 2..=24).w_fill().changed() {
                    self.form.dirty = true;
                }
                ui.flow().gap(6).children(|ui| {
                    for preset in [4u32, 8, 12, 16, 20] {
                        let btn = ui.button(format!("{preset} 核")).small();
                        let clicked = if self.form.cpus == preset {
                            btn.primary().clicked()
                        } else {
                            btn.outline().clicked()
                        };
                        if clicked {
                            self.form.cpus = preset;
                            self.form.dirty = true;
                        }
                    }
                });
            });

            ui.separator();

            ui.column().gap(6).w_fill().children(|ui| {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .children(|ui| {
                        ui.text("内存大小（建议至少为主机 Windows 与 vGPU 留出 8 GB 内存）")
                            .font_medium();
                        ui.badge(format!("{} GB", self.form.memory_gb)).primary();
                    });
                if ui
                    .slider(&mut self.form.memory_gb, 4..=24)
                    .w_fill()
                    .changed()
                {
                    self.form.dirty = true;
                }
                ui.flow().gap(6).children(|ui| {
                    for preset in [8u32, 12, 16, 20] {
                        let btn = ui.button(format!("{preset} GB")).small();
                        let clicked = if self.form.memory_gb == preset {
                            btn.primary().clicked()
                        } else {
                            btn.outline().clicked()
                        };
                        if clicked {
                            self.form.memory_gb = preset;
                            self.form.dirty = true;
                        }
                    }
                });
            });
        });

        ui.card().w_fill().children(|ui| {
            ui.heading("显示、GPU 与外设");

            ui.column().gap(6).w_fill().children(|ui| {
                ui.text("初始窗口分辨率（支持如 1920x1080、2560x1440 或比例 16:9）")
                    .text_sm()
                    .muted();
                if ui
                    .text_input(&mut self.form.resolution)
                    .placeholder("1920x1080")
                    .w(260)
                    .changed()
                {
                    self.form.dirty = true;
                }
                ui.flow().gap(6).children(|ui| {
                    for preset in ["1920x1080", "2560x1440", "2560x1600", "3840x2160", "16:9"] {
                        if ui.button(preset).outline().small().clicked() {
                            self.form.resolution = preset.into();
                            self.form.dirty = true;
                        }
                    }
                });
            });

            ui.column().gap(6).w_fill().children(|ui| {
                ui.text("渲染显卡 (Vulkan GPU)").text_sm().muted();
                let gpu_items: Vec<(String, String)> = self
                    .gpus
                    .iter()
                    .map(|g| (g.value.clone(), g.label.clone()))
                    .collect();
                if ui
                    .select(&mut self.form.gpu, &gpu_items)
                    .w(380)
                    .changed()
                {
                    self.form.dirty = true;
                }
            });

            ui.flow().gap(20).w_fill().children(|ui| {
                if ui
                    .switch(&mut self.form.borderless, "无边框铺满屏幕")
                    .changed()
                {
                    self.form.dirty = true;
                }
                if ui.switch(&mut self.form.audio, "启用音频").changed() {
                    self.form.dirty = true;
                }
                if ui.switch(&mut self.form.logs, "记录运行日志").changed() {
                    self.form.dirty = true;
                }
            });
        });

        ui.card().w_fill().children(|ui| {
            ui.heading("网络与端口转发");

            if ui
                .switch(&mut self.form.network, "启用用户态 NAT 网络")
                .changed()
            {
                self.form.dirty = true;
            }

            ui.row().gap(12).items_center().children(|ui| {
                ui.text("专用本机 SSH 端口（0 表示由下方转发规则接管 0.0.0.0:22）：")
                    .text_sm();
                if ui
                    .text_input(&mut self.form.ssh_port)
                    .placeholder("0")
                    .w(90)
                    .changed()
                {
                    self.form.dirty = true;
                }
            });

            ui.column().gap(4).w_fill().children(|ui| {
                ui.text("端口转发规则（每行一条：127.0.0.1 仅本机，0.0.0.0 同时监听 127.0.0.1 / 127.0.0.2 与局域网网卡）")
                    .text_sm()
                    .muted();
                if ui
                    .textarea(&mut self.form.forwards_text)
                    .placeholder("tcp:0.0.0.0:22-:22\ntcp:127.0.0.1:5900-:5900\ntcp:127.0.0.1:1445-:445\ntcp:0.0.0.0:53318-:53317")
                    .w_fill()
                    .changed()
                {
                    self.form.dirty = true;
                }
                if ui
                    .button("填入推荐规则（SSH 22 局域网 + LocalSend 53318 + VNC + SMB）")
                    .outline()
                    .small()
                    .clicked()
                {
                    self.form.ssh_port = "0".into();
                    self.form.forwards_text =
                        "tcp:0.0.0.0:22-:22\ntcp:127.0.0.1:5900-:5900\ntcp:127.0.0.1:1445-:445\ntcp:0.0.0.0:53318-:53317"
                            .into();
                    self.form.dirty = true;
                }
            });
        });

        ui.row().gap(10).items_center().children(|ui| {
            if ui
                .button("保存配置")
                .primary()
                .icon(IconName::Save)
                .disabled(busy)
                .clicked()
            {
                let name = vm_name.clone();
                let form = self.form.clone();
                self.run_bg_action("保存配置", true, move |env| {
                    env.apply_settings(&name, &form)
                });
            }

            if running
                && ui
                    .button("保存并重启虚拟机生效")
                    .outline()
                    .icon(IconName::RotateCcw)
                    .disabled(busy)
                    .clicked()
            {
                let name = vm_name.clone();
                let form = self.form.clone();
                self.run_bg_action("保存并重启虚拟机", true, move |env| {
                    let s1 = env.apply_settings(&name, &form)?;
                    let s2 = env.run(&["stop", &name])?;
                    let s3 = env.run(&["start", &name])?;
                    Ok(format!("{s1}\n{s2}\n{s3}"))
                });
            }

            if self.form.dirty
                && ui.button("还原未保存更改").ghost().clicked()
            {
                if let Some(d) = &self.detail {
                    self.form = SettingsForm::from_detail(d);
                }
            }
        });
    }

    fn render_snapshots(&mut self, ui: &mut Ui<'_>) {
        let vm_name = self.selected_vm.clone();
        let busy = self.busy_action.is_some();
        let running = self.detail.as_ref().is_some_and(|d| d.running);

        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    ui.title("快照管理");
                    ui.text("qcow2 磁盘支持秒级快照，适合在测试应用或系统更新前留存干净还原点。")
                        .text_sm()
                        .muted();
                });
                if ui
                    .button("刷新快照")
                    .outline()
                    .small()
                    .icon(IconName::Refresh)
                    .clicked()
                {
                    self.trigger_refresh(true);
                }
            });

        if running {
            ui.alert("创建和恢复快照需要在虚拟机「已关机」状态下进行。你可以先点击下方按钮温和关机。")
                .title("虚拟机正在运行")
                .warning();
            if ui
                .button("温和关机以便操作快照")
                .outline()
                .icon(IconName::Power)
                .disabled(busy)
                .clicked()
            {
                let name = vm_name.clone();
                self.run_bg_action("温和关机", false, move |env| env.run(&["stop", &name]));
            }
        }

        ui.card().w_fill().children(|ui| {
            ui.heading("创建新快照");
            ui.row().gap(10).w_fill().items_center().children(|ui| {
                ui.text_input(&mut self.new_snapshot_name)
                    .placeholder("输入快照名称，例如：clean-install 或 before-test")
                    .w(340);
                let can_take = !busy && !running && !self.new_snapshot_name.trim().is_empty();
                if ui
                    .button("创建快照")
                    .primary()
                    .icon(IconName::Plus)
                    .disabled(!can_take)
                    .clicked()
                {
                    let name = vm_name.clone();
                    let snap = self.new_snapshot_name.trim().to_string();
                    self.new_snapshot_name.clear();
                    self.run_bg_action(format!("创建快照 {snap}"), false, move |env| {
                        env.run(&["snapshot", "take", &name, &snap])
                    });
                }
            });
        });

        ui.card().w_fill().children(|ui| {
            ui.heading("已有快照");
            if self.snapshots.is_empty() {
                ui.empty("还没有快照")
                    .icon(IconName::Camera)
                    .description("关机后在上方输入名称即可秒级创建一个系统还原点。");
            } else {
                let snaps = self.snapshots.clone();
                for snap in snaps {
                    ui.key(&snap.name, |ui| {
                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .py(6)
                            .children(|ui| {
                                ui.column().gap(2).children(|ui| {
                                    ui.text(&snap.name).font_semibold();
                                    if !snap.info.is_empty() {
                                        ui.text(&snap.info).text_sm().muted().mono();
                                    }
                                });
                                ui.row().gap(8).children(|ui| {
                                    if ui
                                        .button("恢复")
                                        .outline()
                                        .small()
                                        .icon(IconName::History)
                                        .disabled(busy || running)
                                        .clicked()
                                    {
                                        self.pending_restore_snap = Some(snap.name.clone());
                                        ui.open_dialog("snap-restore-confirm");
                                    }
                                    if ui
                                        .button("删除")
                                        .danger()
                                        .small()
                                        .icon(IconName::Trash)
                                        .disabled(busy || running)
                                        .clicked()
                                    {
                                        self.pending_delete_snap = Some(snap.name.clone());
                                        ui.open_dialog("snap-delete-confirm");
                                    }
                                });
                            });
                        ui.separator();
                    });
                }
            }
        });

        let restore_name = self.pending_restore_snap.clone().unwrap_or_default();
        if ui
            .alert_dialog("snap-restore-confirm", format!("确认恢复到快照「{restore_name}」？"))
            .description("恢复后，当前磁盘与该快照之后的所有更改都会被丢弃，操作不可撤销。")
            .confirm("确认恢复")
            .danger()
            .confirmed()
        {
            if let Some(snap) = self.pending_restore_snap.take() {
                let name = vm_name.clone();
                self.run_bg_action(format!("恢复快照 {snap}"), true, move |env| {
                    env.run(&["snapshot", "restore", &name, &snap])
                });
            }
        }

        let del_name = self.pending_delete_snap.clone().unwrap_or_default();
        if ui
            .alert_dialog("snap-delete-confirm", format!("确认删除快照「{del_name}」？"))
            .description("删除快照会释放其占用的磁盘空间，不影响虚拟机当前状态。")
            .confirm("删除快照")
            .danger()
            .confirmed()
        {
            if let Some(snap) = self.pending_delete_snap.take() {
                let name = vm_name.clone();
                self.run_bg_action(format!("删除快照 {snap}"), false, move |env| {
                    env.run(&["snapshot", "delete", &name, &snap])
                });
            }
        }
    }

    fn render_remote(&mut self, ui: &mut Ui<'_>) {
        let (ssh_port, ssh_lan) = self.effective_ssh();
        let lan_ip = self.lan_ip.clone();
        let busy = self.busy_action.is_some();
        let running = self.detail.as_ref().is_some_and(|d| d.running);
        let mut vm_lan = self.is_vm_lan_enabled();
        let vm_name = self.selected_vm.clone();
        let vm_dir = self
            .detail
            .as_ref()
            .map(|d| d.dir.clone())
            .unwrap_or_else(|| self.env.data_dir.join("vms").join(&self.selected_vm));

        ui.column().gap(2).children(|ui| {
            ui.title("远程访问与宿主机诊断");
            ui.text("支持 127.0.0.2 / 127.0.0.1 及局域网直连 SSH 22 端口，并提供一键放行防火墙与目录入口。")
                .text_sm()
                .muted();
        });

        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        ui.heading("SSH 与局域网访问");
                        if ssh_lan {
                            ui.badge(format!("0.0.0.0:{ssh_port}（本机+局域网）")).success();
                        } else {
                            ui.badge(format!("127.0.0.1:{ssh_port}（仅本机）"));
                        }
                    });
                    ui.row().gap(10).items_center().children(|ui| {
                        if ui
                            .switch(&mut vm_lan, "允许局域网访问（SSH & LocalSend）")
                            .disabled(busy)
                            .changed()
                            && let Some(detail) = self.detail.clone()
                        {
                            let name = vm_name.clone();
                            let label = if vm_lan {
                                "开启虚拟机局域网访问（重启虚拟机后生效）"
                            } else {
                                "关闭虚拟机局域网访问（重启虚拟机后生效）"
                            };
                            self.run_bg_action(label, true, move |env| {
                                env.set_lan_access(&name, &detail, vm_lan)
                            });
                        }
                        if running
                            && ui
                                .button("重启虚拟机使变更生效")
                                .outline()
                                .small()
                                .icon(IconName::RotateCcw)
                                .disabled(busy)
                                .clicked()
                        {
                            let name = vm_name.clone();
                            self.run_bg_action("重启虚拟机", false, move |env| {
                                let s1 = env.run(&["stop", &name])?;
                                let s2 = env.run(&["start", &name])?;
                                Ok(format!("{s1}\n{s2}"))
                            });
                        }
                    });
                });

            ui.text("提示：开启「允许局域网访问」时监听 0.0.0.0（支持 127.0.0.2、127.0.0.1 与局域网 IP）；关闭时仅监听 127.0.0.1，局域网设备无法连入。")
                .text_sm()
                .muted();

            ui.flow().gap(10).items_center().children(|ui| {
                ui.text("macOS 用户名：").text_sm();
                if ui
                    .text_input(&mut self.prefs.ssh_user)
                    .placeholder("macOS 用户名")
                    .w(140)
                    .changed()
                {
                    self.prefs.save(&self.env.prefs_path());
                    self.sync_background_services();
                }
                ui.text("本机连接 IP：").text_sm();
                if ui
                    .text_input(&mut self.prefs.ssh_host)
                    .placeholder("127.0.0.2")
                    .w(140)
                    .changed()
                {
                    self.prefs.save(&self.env.prefs_path());
                    self.sync_background_services();
                }
                for ip in ["127.0.0.2", "127.0.0.1"] {
                    if ui.button(ip).outline().small().clicked() {
                        self.prefs.ssh_host = ip.into();
                        self.prefs.save(&self.env.prefs_path());
                        self.sync_background_services();
                    }
                }
            });

            let ssh_cmd = self.ssh_command();
            let lan_ssh_cmd = lan_ip.as_deref().map(|ip| {
                if ssh_port == 22 {
                    format!("ssh {}@{ip}", self.prefs.ssh_user)
                } else {
                    format!("ssh -p {ssh_port} {}@{ip}", self.prefs.ssh_user)
                }
            });

            ui.column().gap(8).w_fill().children(|ui| {
                ui.row().gap(8).items_center().w_fill().children(|ui| {
                    ui.text(format!("本机直连：{ssh_cmd}")).mono().selectable();
                    ui.spacer();
                    if ui.button("复制").outline().small().icon(IconName::Copy).clicked() {
                        ui.copy_text(&ssh_cmd);
                        ui.toast("已复制 SSH 命令");
                    }
                    let key = self.env.ssh_key_path();
                    let host = self.effective_ssh_host();
                    if ui
                        .button("打开终端")
                        .primary()
                        .small()
                        .icon(IconName::Terminal)
                        .disabled(ssh_port == 0)
                        .clicked()
                    {
                        match self.env.open_ssh_terminal(
                            &self.prefs.ssh_user,
                            &host,
                            ssh_port,
                            Some(&key),
                        ) {
                            Ok(()) => {
                                ui.toast("已打开 SSH 终端").success();
                            }
                            Err(e) => {
                                ui.toast("打开终端失败").description(e).danger();
                            }
                        }
                    }
                });

                if ssh_lan && let Some(cmd) = &lan_ssh_cmd {
                    ui.row().gap(8).items_center().w_fill().children(|ui| {
                        ui.text(format!("局域网设备直连：{cmd}")).mono().text_sm().selectable();
                        ui.spacer();
                        if ui.button("复制").outline().small().icon(IconName::Copy).clicked() {
                            ui.copy_text(cmd);
                            ui.toast("已复制局域网 SSH 命令");
                        }
                        if ui
                            .button("放行 Windows 防火墙（提权）")
                            .outline()
                            .small()
                            .icon(IconName::ShieldCheck)
                            .disabled(busy)
                            .clicked()
                        {
                            let qemu = self.env.qemu_exe_path();
                            let wd_port = self.prefs.webdav_port;
                            self.run_bg_action("放行 Windows 防火墙", false, move |_| {
                                smb::allow_lan_firewall_elevated(&qemu, wd_port)
                            });
                        }
                    });
                }
            });
        });

        ui.card().w_fill().children(|ui| {
            ui.heading("VNC 与目录快捷入口");
            ui.text("VNC 屏幕共享：127.0.0.1:5900  ·  macOS SMB（反向）：127.0.0.1:1445")
                .text_sm()
                .muted();
            ui.flow().gap(8).children(|ui| {
                if ui
                    .button("复制 VNC 地址")
                    .outline()
                    .small()
                    .icon(IconName::Copy)
                    .clicked()
                {
                    ui.copy_text("127.0.0.1:5900");
                    ui.toast("已复制 127.0.0.1:5900");
                }
                if ui
                    .button("打开虚拟机目录")
                    .outline()
                    .small()
                    .icon(IconName::FolderOpen)
                    .clicked()
                {
                    let _ = self.env.open_folder(&vm_dir);
                }
                if ui
                    .button("打开数据根目录")
                    .outline()
                    .small()
                    .icon(IconName::Folder)
                    .clicked()
                {
                    let parent = self
                        .env
                        .data_dir
                        .parent()
                        .unwrap_or(self.env.data_dir.as_path());
                    let _ = self.env.open_folder(parent);
                }
                if ui
                    .button("打开内核安装目录")
                    .outline()
                    .small()
                    .icon(IconName::Wrench)
                    .clicked()
                {
                    let _ = self.env.open_folder(&self.env.install_root);
                }
            });
        });

        ui.card().w_fill().children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.heading("宿主机环境诊断 (reims-ctl doctor)");
                    if ui
                        .button(if self.doctor_loading {
                            "检查中…"
                        } else {
                            "运行诊断"
                        })
                        .outline()
                        .small()
                        .icon(IconName::ShieldCheck)
                        .disabled(self.doctor_loading)
                        .clicked()
                    {
                        self.run_doctor();
                    }
                });
            if self.doctor_output.is_empty() {
                ui.text("点击「运行诊断」检查 WHPX 虚拟化、Vulkan GPU、QEMU 与路径配置。")
                    .text_sm()
                    .muted();
            } else {
                ui.text(&self.doctor_output).mono().text_sm().selectable();
            }
        });
    }

    fn render_logs(&mut self, ui: &mut Ui<'_>) {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.title("实时日志");
                ui.row().gap(8).children(|ui| {
                    if ui
                        .button("刷新")
                        .outline()
                        .small()
                        .icon(IconName::Refresh)
                        .clicked()
                    {
                        self.trigger_refresh(false);
                    }
                    if self.log_tab == LogTab::Console
                        && ui
                            .button("清空操作记录")
                            .ghost()
                            .small()
                            .icon(IconName::Trash)
                            .clicked()
                    {
                        self.console_log.clear();
                    }
                });
            });

        const TABS: [(LogTab, &str); 3] = [
            (LogTab::Qemu, "QEMU / vGPU 日志"),
            (LogTab::Serial, "串口日志 (serial.log)"),
            (LogTab::Console, "控制台操作记录"),
        ];
        ui.tabs(&mut self.log_tab, &TABS);

        let content = match self.log_tab {
            LogTab::Qemu => {
                if self.qemu_log.is_empty() {
                    "（暂无 qemu.log 内容）".to_string()
                } else {
                    self.qemu_log.clone()
                }
            }
            LogTab::Serial => {
                if self.serial_log.is_empty() {
                    "（暂无 serial.log 内容）".to_string()
                } else {
                    self.serial_log.clone()
                }
            }
            LogTab::Console => {
                if self.console_log.is_empty() {
                    "（暂无操作记录）".to_string()
                } else {
                    self.console_log.join("\n")
                }
            }
        };

        ui.scroll()
            .fill()
            .stick_to_end()
            .p(14)
            .rounded_md()
            .bg_muted()
            .bordered()
            .children(|ui| {
                ui.text(&content).mono().text_sm().selectable();
            });
    }
}

impl App for ReimsGuiApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        self.ensure_started(app.waker());
        self.poll_messages();

        if std::mem::take(&mut self.pending_hide) {
            self.window_hidden = true;
            app.hide_window(Window::MAIN);
            self.sync_tray();
        }

        let activations: Vec<_> = self
            .single_instance
            .iter()
            .flat_map(SingleInstance::activations)
            .collect();
        if !activations.is_empty() {
            self.window_hidden = false;
            app.focus_window(Window::MAIN);
            self.sync_tray();
        }

        let clicked_notifs: Vec<_> = self
            .notifications
            .iter()
            .flat_map(Notifications::clicked)
            .collect();
        if !clicked_notifs.is_empty() {
            self.window_hidden = false;
            app.focus_window(Window::MAIN);
            self.sync_tray();
        }

        self.handle_tray_events(app);

        if self.quitting {
            app.quit();
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == Window::MAIN
            && !self.quitting
            && self.prefs.close_to_tray
            && self.tray.is_some()
        {
            self.pending_hide = true;
            return false;
        }
        self.quitting = true;
        if let Some(w) = self.webdav.take() {
            w.stop();
        }
        if let Some(h) = self.host_drop.take() {
            h.stop();
        }
        self.tray = None;
        true
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.ensure_started(ui.waker());
        self.poll_messages();

        for t in self.pending_toasts.drain(..) {
            let toast = ui.toast(t.title);
            let toast = match t.description {
                Some(desc) => toast.description(desc),
                None => toast,
            };
            if t.ok {
                toast.success();
            } else {
                toast.danger();
            }
        }

        let border = ui.theme().border;
        ui.row().fill().children(|ui| {
            self.render_sidebar(ui);
            ui.column().w(1).h_fill().bg(border).children(|_| {});

            if self.page == NavPage::Logs {
                ui.column().fill().p(24).gap(14).children(|ui| {
                    self.render_logs(ui);
                });
            } else {
                ui.scroll().fill().p(24).gap(16).children(|ui| match self.page {
                    NavPage::Dashboard => self.render_dashboard(ui),
                    NavPage::VmManage => self.render_vm_manage(ui),
                    NavPage::Files => self.render_files(ui),
                    NavPage::Settings => self.render_settings(ui),
                    NavPage::Snapshots => self.render_snapshots(ui),
                    NavPage::Remote => self.render_remote(ui),
                    NavPage::Updater => self.render_updater(ui),
                    NavPage::Logs => unreachable!(),
                });
            }
        });
    }
}

pub(crate) fn info_row(ui: &mut Ui<'_>, label: &str, value: &str) {
    ui.row()
        .w_fill()
        .justify_between()
        .gap(12)
        .items_center()
        .children(|ui| {
            ui.text(label).text_sm().muted();
            ui.text(value).text_sm().selectable().truncate();
        });
}

fn sanitize_share_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':' | '"' | '\'' | '?' | '*' | '<' | '>' | '|'))
        .collect();
    cleaned.trim().to_string()
}

fn truncate_one_line(s: &str, max_chars: usize) -> String {
    let first = s.lines().next().unwrap_or("").trim();
    let count = first.chars().count();
    if count > max_chars {
        let mut out: String = first.chars().take(max_chars).collect();
        out.push('…');
        out
    } else {
        first.to_string()
    }
}

fn parse_appearance(s: &str) -> Appearance {
    match s {
        "light" => Appearance::Light,
        "dark" => Appearance::Dark,
        _ => Appearance::System,
    }
}

fn appearance_to_str(a: Appearance) -> &'static str {
    match a {
        Appearance::Light => "light",
        Appearance::Dark => "dark",
        Appearance::System => "system",
    }
}

fn main() -> Result<(), cpui::Error> {
    let mut args = std::env::args().skip(1);
    let mut start_hidden = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--write-ico" => {
                let out = args
                    .next()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("reims-gui.ico"));
                icon::write_ico(&out).expect("failed to write icon");
                return Ok(());
            }
            "--tray" | "--minimized" => {
                start_hidden = true;
            }
            _ => {}
        }
    }

    let single_instance = match SingleInstance::acquire(APP_ID) {
        Ok(Acquired::Held(inst)) => Some(inst),
        Ok(Acquired::Forwarded) => return Ok(()),
        Err(_) => None,
    };

    let env = ReimsEnv::discover();
    let mut app = ReimsGuiApp::new(env, single_instance);
    app.window_hidden = start_hidden;
    let appearance = app.appearance;

    let accent = Color::hex(0x2563eb);
    let light = Theme::light()
        .with_base_color(BaseColor::Slate)
        .with_accent(accent)
        .with_radius(8.0);
    let dark = Theme::dark()
        .with_base_color(BaseColor::Slate)
        .with_accent(accent)
        .with_radius(8.0);

    let mut options = Options::new("Reims vGPU — macOS 虚拟机控制台")
        .size(1060, 720)
        .min_size(860, 580)
        .centered()
        .visible(!start_hidden)
        .appearance(appearance)
        .themes(light, dark)
        .locale(Locale::zh_cn());

    if let Some(bmp) = icon::app_bitmap() {
        options = options.icon(bmp);
    }

    cpui::run(options, app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{Context, Offscreen};
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[test]
    fn verify_webdav_roundtrip() {
        let tmp = std::env::temp_dir().join("reims_gui_webdav_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let port = 18987;
        let handle = WebDavHandle::start(
            port,
            false,
            vec![SharedFolder {
                name: "TestShare".into(),
                path: tmp.to_string_lossy().to_string(),
                read_only: false,
            }],
        )
        .expect("start webdav");

        // 1. PUT a file
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(
            b"PUT /TestShare/hello.txt HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 11\r\n\r\nhello-macos",
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 201"));

        // 2. PROPFIND listing
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(
            b"PROPFIND /TestShare/ HTTP/1.1\r\nHost: 127.0.0.1\r\nDepth: 1\r\nContent-Length: 0\r\n\r\n",
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 207"));
        assert!(resp.contains("/TestShare/hello.txt"));

        // 3. GET content back
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET /TestShare/hello.txt HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.ends_with("hello-macos"));

        handle.stop();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn verify_all_pages_and_tray_menu() {
        let env = ReimsEnv::discover();
        let vms = env.list_vms().expect("list_vms");
        assert!(vms.iter().any(|v| v.name == "macos-26"));
        let detail = env.inspect_vm("macos-26").expect("inspect_vm");
        assert_eq!(detail.effective_ssh(), Some((22, true)));
        assert_eq!(detail.effective_localsend(), Some((53318, true)));
        assert_eq!(
            detail.host_drop_url(),
            Some("http://127.0.0.1:17311/host-drop")
        );

        let mut app = ReimsGuiApp::new(env.clone(), None);
        app.poller_started = true;
        app.services_started = true;
        app.tray_tried = true;
        app.vms = vms;
        app.selected_vm = "macos-26".into();
        app.gpus = env.list_gpus();
        app.lan_ip = Some("192.168.145.1".into());
        app.form = SettingsForm::from_detail(&detail);
        app.form_loaded_for = Some("macos-26".into());
        app.detail = Some(detail);

        let (menu, tip, _) = app.build_tray_menu();
        assert!(tip.contains("macos-26"));
        assert_ne!(menu, TrayMenu::new());

        let dark = Theme::dark()
            .with_base_color(BaseColor::Slate)
            .with_accent(Color::hex(0x2563eb))
            .with_radius(8.0);
        let mut target = Offscreen::new(1060.0, 720.0, 1.5).expect("offscreen");
        let mut ctx = Context::new(dark);

        for page in [
            NavPage::Dashboard,
            NavPage::VmManage,
            NavPage::Files,
            NavPage::Settings,
            NavPage::Snapshots,
            NavPage::Remote,
            NavPage::Updater,
            NavPage::Logs,
        ] {
            app.page = page;
            if page == NavPage::Files {
                for tab in [
                    FilesTab::SharedFolders,
                    FilesTab::HostDrop,
                    FilesTab::LocalSendGuide,
                ] {
                    app.files_tab = tab;
                    ctx.frame(&mut target, &mut app);
                }
            } else if page == NavPage::VmManage {
                for tab in [VmManageTab::Create, VmManageTab::ManageDelete] {
                    app.vm_manage_tab = tab;
                    ctx.frame(&mut target, &mut app);
                }
            } else {
                ctx.frame(&mut target, &mut app);
            }
        }
    }
}
