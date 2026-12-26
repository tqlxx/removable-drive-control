pub mod tray;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use chrono::Local;
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, RichText, Stroke, Vec2,
    ViewportCommand,
};

use crate::config::{
    self, AppConfig, EnvVarEntry, PathContext, PathEntry, PathInsertMode, ResolveRoot,
};
use crate::drive::{self, DriveInfo};
use crate::eject::{self, EjectOptions, EjectOutcome};
use crate::env_mgr::{self, EnvApplyReport, EnvRestoreReport};
use crate::font_mgr::{self, DiscoveredFont, FontInstallReport, FontStatus, FontUninstallReport};
use crate::handle_mgr::{self, ScanResult};
use crate::state::SessionState;
use crate::ui::tray::{TrayAction, TrayController};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Env,
    Fonts,
    Handles,
    LogsSettings,
}

enum BgEvent {
    EnvApplied {
        report: Result<EnvApplyReport, String>,
        state: SessionState,
    },
    EnvRestored {
        report: Result<EnvRestoreReport, String>,
        state: SessionState,
    },
    FontsScanned(Vec<DiscoveredFont>),
    FontsInstalled {
        report: Result<FontInstallReport, String>,
        state: SessionState,
    },
    FontsUninstalled {
        report: Result<FontUninstallReport, String>,
        state: SessionState,
    },
    QuickApplyDone {
        env_res: Result<EnvApplyReport, String>,
        font_res: Result<FontInstallReport, String>,
        state: SessionState,
    },
    QuickRestoreDone {
        env_res: Result<EnvRestoreReport, String>,
        font_res: Result<FontUninstallReport, String>,
        state: SessionState,
    },
    HandlesScanned(ScanResult),
    SingleKilled {
        pid: u32,
        result: Result<(), u32>,
    },
    ExplorerClosed(usize),
    AllReleased(handle_mgr::ReleaseReport),
    EjectDone(EjectOutcome),
}

#[derive(Debug, Clone)]
pub struct LaunchContext {
    pub config_path: PathBuf,
    pub origin_drive: String,
    pub origin_dir: PathBuf,
    pub relocated: bool,
}

pub struct RdcApp {
    config_path: PathBuf,
    config: AppConfig,
    origin_drive: String,
    base_dir: PathBuf,
    relocated: bool,
    drives: Vec<DriveInfo>,
    selected_drive_idx: usize,
    is_elevated: bool,
    session_state: SessionState,
    discovered_fonts: Vec<DiscoveredFont>,
    scan_result: Option<ScanResult>,
    active_tab: ActiveTab,
    logs: Vec<String>,
    busy_label: Option<String>,
    status_banner: Option<(String, bool)>, // (message, is_error)
    confirm_eject_dialog: bool,
    new_font_dir: String,
    force_quit: Arc<AtomicBool>,
    bg_tx: mpsc::Sender<BgEvent>,
    bg_rx: mpsc::Receiver<BgEvent>,
    tray: Option<TrayController>,
}

pub fn setup_chinese_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simkai.ttf",
    ];

    let mut loaded_bytes: Option<Vec<u8>> = None;
    for path in candidates {
        let p = Path::new(path);
        if let Ok(bytes) = std::fs::read(p) {
            if ttf_parser::Face::parse(&bytes, 0).is_ok() {
                loaded_bytes = Some(bytes);
                break;
            }
        }
    }

    if let Some(bytes) = loaded_bytes {
        let mut fonts = FontDefinitions::default();
        fonts
            .font_data
            .insert("cjk_ui".to_owned(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "cjk_ui".to_owned());
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push("cjk_ui".to_owned());
        ctx.set_fonts(fonts);
    }
}

fn apply_theme(ctx: &egui::Context) {
    // Force dark theme so Windows Light Mode does not override visuals back to light/black text.
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.panel_fill = Color32::from_rgb(20, 23, 29);
    visuals.faint_bg_color = Color32::from_rgb(28, 32, 41);
    visuals.selection.bg_fill = Color32::from_rgb(38, 118, 210);
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals(visuals);
}

impl RdcApp {
    pub fn new(cc: &eframe::CreationContext<'_>, launch: LaunchContext) -> Self {
        setup_chinese_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx);

        let config_path = launch.config_path;
        let (cfg, created) = match config::load_or_create_default(&config_path) {
            Ok(res) => res,
            Err(err) => (AppConfig::default(), {
                let _ = err;
                false
            }),
        };

        let exe_drive = launch.origin_drive;
        let base_dir = launch.origin_dir;
        let relocated = launch.relocated;

        let drives = drive::list_external_drives();
        let selected_drive_idx = Self::pick_default_drive_idx(&drives, &exe_drive);
        let serial = drives
            .get(selected_drive_idx)
            .map(|d| d.serial_number)
            .unwrap_or(0);
        let session_state = SessionState::load(serial);
        let is_elevated = drive::is_current_process_elevated();

        let (bg_tx, bg_rx) = mpsc::channel();
        let force_quit = Arc::new(AtomicBool::new(false));
        let tray = TrayController::new(cc.egui_ctx.clone(), Arc::clone(&force_quit)).ok();

        let mut app = Self {
            config_path,
            config: cfg,
            origin_drive: exe_drive,
            base_dir,
            relocated,
            drives,
            selected_drive_idx,
            is_elevated,
            session_state,
            discovered_fonts: Vec::new(),
            scan_result: None,
            active_tab: ActiveTab::Env,
            logs: Vec::new(),
            busy_label: None,
            status_banner: None,
            confirm_eject_dialog: false,
            new_font_dir: String::new(),
            force_quit,
            bg_tx,
            bg_rx,
            tray,
        };

        if app.relocated {
            app.log("已从移动存储自动迁移至临时目录运行（不占用移动盘句柄）。");
        }

        if created {
            app.log(format!(
                "已自动创建默认配置文件: {}",
                app.config_path.display()
            ));
        } else {
            app.log(format!("已加载配置文件: {}", app.config_path.display()));
        }
        if let Some(d) = app.current_drive() {
            app.log(format!("当前目标移动存储: {}", d.display_summary()));
        } else {
            app.log("未检测到移动存储设备（已隐藏本地磁盘），请插入 U 盘或移动硬盘后点击「刷新驱动器」。");
        }
        if app.tray.is_some() {
            app.log("系统托盘已就绪。");
        } else {
            app.log("警告：系统托盘初始化失败，仍可正常使用主窗口。");
        }

        if app.current_drive().is_some() {
            app.trigger_font_scan(cc.egui_ctx.clone());

            if app.config.general.auto_apply_on_start {
                app.log("检测到已启用「启动时自动应用环境」，正在自动配置...");
                app.trigger_quick_apply(cc.egui_ctx.clone());
            }
        }

        app
    }

    fn pick_default_drive_idx(drives: &[DriveInfo], exe_drive: &str) -> usize {
        if let Some(idx) = drives
            .iter()
            .position(|d| d.letter.eq_ignore_ascii_case(exe_drive))
        {
            return idx;
        }
        0
    }

    fn current_drive(&self) -> Option<&DriveInfo> {
        self.drives.get(self.selected_drive_idx)
    }

    fn current_ctx(&self) -> PathContext {
        let letter = self
            .current_drive()
            .map(|d| d.letter.as_str())
            .unwrap_or("C:");
        PathContext::new(
            letter,
            self.base_dir.clone(),
            self.config.general.resolve_root,
        )
    }

    fn log(&mut self, msg: impl Into<String>) {
        let ts = Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{ts}] {}", msg.into()));
        if self.logs.len() > 500 {
            self.logs.drain(0..100);
        }
    }

    fn refresh_drives(&mut self, egui_ctx: &egui::Context) {
        let prev_letter = self.current_drive().map(|d| d.letter.clone());
        self.drives = drive::list_external_drives();
        if let Some(prev) = prev_letter {
            if let Some(idx) = self
                .drives
                .iter()
                .position(|d| d.letter.eq_ignore_ascii_case(&prev))
            {
                self.selected_drive_idx = idx;
            } else {
                self.selected_drive_idx = 0;
            }
        } else {
            self.selected_drive_idx = 0;
        }
        self.reload_session_state();
        self.scan_result = None;
        if self.drives.is_empty() {
            self.discovered_fonts.clear();
            self.log("已刷新驱动器列表，未检测到移动存储设备（本地磁盘已隐藏）。");
        } else {
            self.log(format!(
                "已刷新移动存储列表，共发现 {} 个设备。",
                self.drives.len()
            ));
            self.trigger_font_scan(egui_ctx.clone());
        }
    }

    fn build_relaunch_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.relocated {
            args.push("--relocated".to_string());
        }
        args.push("--origin-drive".to_string());
        args.push(self.origin_drive.clone());
        args.push("--origin-dir".to_string());
        args.push(self.base_dir.to_string_lossy().to_string());
        args.push("--config".to_string());
        args.push(self.config_path.to_string_lossy().to_string());
        args.push("--wait-pid".to_string());
        args.push(std::process::id().to_string());
        args
    }

    fn reload_session_state(&mut self) {
        let serial = self.current_drive().map(|d| d.serial_number).unwrap_or(0);
        self.session_state = SessionState::load(serial);
    }

    fn save_config(&mut self) {
        match config::save_config(&self.config_path, &self.config) {
            Ok(()) => {
                self.status_banner = Some(("配置已保存到 rdc.toml".to_string(), false));
                self.log(format!("配置已保存: {}", self.config_path.display()));
            }
            Err(e) => {
                self.status_banner = Some((e.clone(), true));
                self.log(format!("保存配置失败: {e}"));
            }
        }
    }

    fn trigger_apply_env(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        if self.current_drive().is_none() {
            self.status_banner = Some(("未检测到移动存储设备".to_string(), true));
            return;
        }
        let cfg = self.config.clone();
        let ctx = self.current_ctx();
        let mut state = self.session_state.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some("正在应用环境变量与 PATH...".to_string());
        thread::spawn(move || {
            let report = env_mgr::apply_env(&cfg, &ctx, &mut state);
            let _ = tx.send(BgEvent::EnvApplied { report, state });
            egui_ctx.request_repaint();
        });
    }

    fn trigger_restore_env(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        let mut state = self.session_state.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some("正在还原环境变量与 PATH...".to_string());
        thread::spawn(move || {
            let report = env_mgr::restore_env(&mut state);
            let _ = tx.send(BgEvent::EnvRestored { report, state });
            egui_ctx.request_repaint();
        });
    }

    fn trigger_font_scan(&mut self, egui_ctx: egui::Context) {
        let cfg = self.config.clone();
        let ctx = self.current_ctx();
        let state = self.session_state.clone();
        let tx = self.bg_tx.clone();
        thread::spawn(move || {
            let fonts = font_mgr::scan_fonts(&cfg, &ctx, &state);
            let _ = tx.send(BgEvent::FontsScanned(fonts));
            egui_ctx.request_repaint();
        });
    }

    fn trigger_install_fonts(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        let fonts = self.discovered_fonts.clone();
        let mut state = self.session_state.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some("正在安装字体到当前用户...".to_string());
        thread::spawn(move || {
            let report = font_mgr::install_fonts(&fonts, &mut state);
            let _ = tx.send(BgEvent::FontsInstalled { report, state });
            egui_ctx.request_repaint();
        });
    }

    fn trigger_uninstall_fonts(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        let mut state = self.session_state.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some("正在卸载临时安装的字体...".to_string());
        thread::spawn(move || {
            let report = font_mgr::uninstall_fonts(&mut state);
            let _ = tx.send(BgEvent::FontsUninstalled { report, state });
            egui_ctx.request_repaint();
        });
    }

    fn trigger_quick_apply(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        if self.current_drive().is_none() {
            self.status_banner = Some(("未检测到移动存储设备".to_string(), true));
            return;
        }
        let cfg = self.config.clone();
        let ctx = self.current_ctx();
        let mut state = self.session_state.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some("正在一键开启工作环境（环境变量 + 字体）...".to_string());
        thread::spawn(move || {
            let env_res = env_mgr::apply_env(&cfg, &ctx, &mut state);
            let fonts = font_mgr::scan_fonts(&cfg, &ctx, &state);
            let font_res = font_mgr::install_fonts(&fonts, &mut state);
            let _ = tx.send(BgEvent::QuickApplyDone {
                env_res,
                font_res,
                state,
            });
            egui_ctx.request_repaint();
        });
    }

    fn trigger_quick_restore(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        let mut state = self.session_state.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some("正在还原环境与卸载临时字体...".to_string());
        thread::spawn(move || {
            let env_res = env_mgr::restore_env(&mut state);
            let font_res = font_mgr::uninstall_fonts(&mut state);
            let _ = tx.send(BgEvent::QuickRestoreDone {
                env_res,
                font_res,
                state,
            });
            egui_ctx.request_repaint();
        });
    }

    fn trigger_handle_scan(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        let Some(d) = self.current_drive() else {
            return;
        };
        let letter = d.letter.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some(format!("正在扫描 {letter} 的进程与文件句柄占用..."));
        thread::spawn(move || {
            let res = handle_mgr::scan_drive_occupiers(&letter);
            let _ = tx.send(BgEvent::HandlesScanned(res));
            egui_ctx.request_repaint();
        });
    }

    fn trigger_kill_single(&mut self, pid: u32, egui_ctx: egui::Context) {
        let tx = self.bg_tx.clone();
        self.busy_label = Some(format!("正在结束进程 PID {pid}..."));
        thread::spawn(move || {
            let res = handle_mgr::terminate_process(pid, true);
            let _ = tx.send(BgEvent::SingleKilled { pid, result: res });
            egui_ctx.request_repaint();
        });
    }

    fn trigger_close_explorer(&mut self, egui_ctx: egui::Context) {
        let hwnds: Vec<isize> = self
            .scan_result
            .as_ref()
            .map(|r| {
                r.processes
                    .iter()
                    .flat_map(|p| p.explorer_hwnds.iter().copied())
                    .collect()
            })
            .unwrap_or_default();
        if hwnds.is_empty() {
            self.log("当前没有需要关闭的资源管理器窗口。");
            return;
        }
        let tx = self.bg_tx.clone();
        thread::spawn(move || {
            let closed = handle_mgr::close_explorer_windows(&hwnds);
            let _ = tx.send(BgEvent::ExplorerClosed(closed));
            egui_ctx.request_repaint();
        });
    }

    fn trigger_release_all(&mut self, egui_ctx: egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        let Some(d) = self.current_drive() else {
            return;
        };
        if d.is_system_drive {
            self.status_banner = Some(("禁止对系统盘执行批量解除占用！".to_string(), true));
            return;
        }
        let letter = d.letter.clone();
        let tx = self.bg_tx.clone();
        self.busy_label = Some(format!("正在解除 {letter} 的所有占用..."));
        thread::spawn(move || {
            let report = handle_mgr::release_all_occupiers(&letter, true);
            let _ = tx.send(BgEvent::AllReleased(report));
            egui_ctx.request_repaint();
        });
    }

    fn trigger_safe_eject(&mut self, egui_ctx: &egui::Context) {
        if self.busy_label.is_some() {
            return;
        }
        let Some(d) = self.current_drive().cloned() else {
            return;
        };
        if d.is_system_drive {
            self.status_banner = Some(("禁止弹出系统盘！".to_string(), true));
            return;
        }

        let opts = EjectOptions {
            drive_letter: d.letter.clone(),
            volume_serial: d.serial_number,
            cleanup_env_and_fonts: self.config.general.cleanup_on_eject,
            force_kill_processes: true,
            wait_pid: Some(std::process::id()),
        };

        if eject::needs_self_relocation(&d.letter) {
            self.log("检测到本程序运行在目标移动盘上，正在启动临时目录弹出助手并退出主程序...");
            match eject::spawn_detached_eject_helper(&opts) {
                Ok(()) => {
                    self.force_quit.store(true, Ordering::SeqCst);
                    egui_ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                Err(e) => {
                    self.status_banner = Some((e.clone(), true));
                    self.log(e);
                }
            }
            return;
        }

        let tx = self.bg_tx.clone();
        let ctx_clone = egui_ctx.clone();
        self.busy_label = Some(format!("正在清理并安全弹出 {}...", d.letter));
        thread::spawn(move || {
            let outcome = eject::execute_safe_eject(&opts);
            let _ = tx.send(BgEvent::EjectDone(outcome));
            ctx_clone.request_repaint();
        });
    }

    fn process_bg_events(&mut self, egui_ctx: &egui::Context) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::EnvApplied { report, state } => {
                    self.busy_label = None;
                    self.session_state = state;
                    match report {
                        Ok(r) => {
                            let msg = format!(
                                "环境变量已应用：设置 {} 项变量，新增 {} 条 PATH。",
                                r.vars_set,
                                r.path_added.len()
                            );
                            self.log(&msg);
                            for w in r.warnings {
                                self.log(format!("⚠ {w}"));
                            }
                            self.status_banner = Some((msg, false));
                        }
                        Err(e) => {
                            self.log(format!("应用环境变量失败: {e}"));
                            self.status_banner = Some((e, true));
                        }
                    }
                }
                BgEvent::EnvRestored { report, state } => {
                    self.busy_label = None;
                    self.session_state = state;
                    match report {
                        Ok(r) => {
                            let msg = format!(
                                "环境变量已还原：恢复 {} 项、删除 {} 项、移除 {} 条 PATH。",
                                r.vars_restored, r.vars_deleted, r.path_removed
                            );
                            self.log(&msg);
                            for w in r.warnings {
                                self.log(format!("⚠ {w}"));
                            }
                            self.status_banner = Some((msg, false));
                        }
                        Err(e) => {
                            self.log(format!("还原环境变量失败: {e}"));
                            self.status_banner = Some((e, true));
                        }
                    }
                }
                BgEvent::FontsScanned(fonts) => {
                    self.discovered_fonts = fonts;
                }
                BgEvent::FontsInstalled { report, state } => {
                    self.busy_label = None;
                    self.session_state = state;
                    match report {
                        Ok(r) => {
                            let msg = format!(
                                "字体安装完成：新装/更新 {} 个，跳过已存在 {} 个。",
                                r.installed, r.skipped
                            );
                            self.log(&msg);
                            for w in r.warnings {
                                self.log(format!("⚠ {w}"));
                            }
                            self.status_banner = Some((msg, false));
                        }
                        Err(e) => {
                            self.log(format!("字体安装失败: {e}"));
                            self.status_banner = Some((e, true));
                        }
                    }
                    self.trigger_font_scan(egui_ctx.clone());
                }
                BgEvent::FontsUninstalled { report, state } => {
                    self.busy_label = None;
                    self.session_state = state;
                    match report {
                        Ok(r) => {
                            let msg = format!(
                                "字体卸载完成：移除注册 {} 个，删除缓存文件 {} 个。",
                                r.uninstalled, r.files_deleted
                            );
                            self.log(&msg);
                            for w in r.warnings {
                                self.log(format!("⚠ {w}"));
                            }
                            self.status_banner = Some((msg, false));
                        }
                        Err(e) => {
                            self.log(format!("字体卸载失败: {e}"));
                            self.status_banner = Some((e, true));
                        }
                    }
                    self.trigger_font_scan(egui_ctx.clone());
                }
                BgEvent::QuickApplyDone {
                    env_res,
                    font_res,
                    state,
                } => {
                    self.busy_label = None;
                    self.session_state = state;
                    let mut parts = Vec::new();
                    let mut has_err = false;
                    match env_res {
                        Ok(r) => {
                            parts.push(format!(
                                "变量 {} 项 / PATH +{}",
                                r.vars_set,
                                r.path_added.len()
                            ));
                            for w in r.warnings {
                                self.log(format!("⚠ {w}"));
                            }
                        }
                        Err(e) => {
                            has_err = true;
                            parts.push(format!("环境变量失败: {e}"));
                        }
                    }
                    match font_res {
                        Ok(r) => {
                            parts.push(format!("字体新装 {} 个", r.installed));
                            for w in r.warnings {
                                self.log(format!("⚠ {w}"));
                            }
                        }
                        Err(e) => {
                            has_err = true;
                            parts.push(format!("字体失败: {e}"));
                        }
                    }
                    let msg = format!("一键开启完成：{}", parts.join("，"));
                    self.log(&msg);
                    self.status_banner = Some((msg, has_err));
                    self.trigger_font_scan(egui_ctx.clone());
                }
                BgEvent::QuickRestoreDone {
                    env_res,
                    font_res,
                    state,
                } => {
                    self.busy_label = None;
                    self.session_state = state;
                    let mut parts = Vec::new();
                    let mut has_err = false;
                    match env_res {
                        Ok(r) => parts.push(format!(
                            "还原变量 {} / 删除 {} / PATH -{}",
                            r.vars_restored, r.vars_deleted, r.path_removed
                        )),
                        Err(e) => {
                            has_err = true;
                            parts.push(format!("还原变量失败: {e}"));
                        }
                    }
                    match font_res {
                        Ok(r) => parts.push(format!("卸载字体 {} 个", r.uninstalled)),
                        Err(e) => {
                            has_err = true;
                            parts.push(format!("卸载字体失败: {e}"));
                        }
                    }
                    let msg = format!("一键还原完成：{}", parts.join("，"));
                    self.log(&msg);
                    self.status_banner = Some((msg, has_err));
                    self.trigger_font_scan(egui_ctx.clone());
                }
                BgEvent::HandlesScanned(res) => {
                    self.busy_label = None;
                    let msg = format!(
                        "扫描完成（{} ms）：发现 {} 个占用进程，{} 个无权限访问进程。",
                        res.scan_ms,
                        res.processes.len(),
                        res.access_denied_pids.len()
                    );
                    self.log(&msg);
                    self.status_banner = Some((msg, false));
                    self.scan_result = Some(res);
                }
                BgEvent::SingleKilled { pid, result } => {
                    self.busy_label = None;
                    match result {
                        Ok(()) => {
                            self.log(format!("已结束进程 PID {pid}"));
                            self.trigger_handle_scan(egui_ctx.clone());
                        }
                        Err(code) => {
                            let msg = if code == 5 {
                                format!("结束进程 PID {pid} 失败：权限不足 (AccessDenied)，请以管理员身份重启。")
                            } else {
                                format!("结束进程 PID {pid} 失败 (错误码: {code})")
                            };
                            self.log(&msg);
                            self.status_banner = Some((msg, true));
                        }
                    }
                }
                BgEvent::ExplorerClosed(count) => {
                    self.log(format!("已发送关闭指令给 {count} 个资源管理器窗口。"));
                    self.trigger_handle_scan(egui_ctx.clone());
                }
                BgEvent::AllReleased(r) => {
                    self.busy_label = None;
                    let msg = format!(
                        "解除占用完成：关闭资源管理器窗口 {} 个，结束进程 {} 个，权限不足 {} 个。",
                        r.explorer_windows_closed,
                        r.processes_terminated,
                        r.access_denied_pids.len()
                    );
                    self.log(&msg);
                    for w in r.warnings {
                        self.log(format!("⚠ {w}"));
                    }
                    self.status_banner = Some((msg, !r.access_denied_pids.is_empty()));
                    self.trigger_handle_scan(egui_ctx.clone());
                }
                BgEvent::EjectDone(out) => {
                    self.busy_label = None;
                    self.log(format!("{} [方式: {}]", out.message, out.method));
                    if out.env_cleaned {
                        self.log("• 已清理环境变量与 PATH。");
                    }
                    if out.fonts_cleaned > 0 {
                        self.log(format!("• 已卸载 {} 个临时字体。", out.fonts_cleaned));
                    }
                    self.status_banner = Some((out.message.clone(), !out.success));
                    self.reload_session_state();
                    self.drives = drive::list_external_drives();
                    if self.selected_drive_idx >= self.drives.len() {
                        self.selected_drive_idx = 0;
                    }
                    if self.current_drive().is_some() {
                        self.trigger_font_scan(egui_ctx.clone());
                    } else {
                        self.discovered_fonts.clear();
                    }
                }
            }
        }
    }

    fn process_tray_actions(&mut self, egui_ctx: &egui::Context) {
        let actions = match &self.tray {
            Some(t) => t.drain_actions(),
            None => Vec::new(),
        };
        for act in actions {
            match act {
                TrayAction::Show => {
                    egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                TrayAction::QuickApply => {
                    egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
                    self.trigger_quick_apply(egui_ctx.clone());
                }
                TrayAction::QuickEject => {
                    egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
                    self.trigger_safe_eject(egui_ctx);
                }
                TrayAction::Quit => {
                    self.force_quit.store(true, Ordering::SeqCst);
                    egui_ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    fn render_header(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.heading("移动存储控制器");
            ui.add_space(12.0);

            let selected_text = self
                .current_drive()
                .map(|d| d.display_summary())
                .unwrap_or_else(|| "未检测到移动存储设备".to_string());

            let prev_idx = self.selected_drive_idx;
            egui::ComboBox::from_id_salt("drive_selector")
                .width(340.0)
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    if self.drives.is_empty() {
                        ui.label("暂无移动存储（本地磁盘已隐藏）");
                    } else {
                        for (idx, d) in self.drives.iter().enumerate() {
                            ui.selectable_value(
                                &mut self.selected_drive_idx,
                                idx,
                                d.display_summary(),
                            );
                        }
                    }
                });
            if prev_idx != self.selected_drive_idx {
                self.reload_session_state();
                self.scan_result = None;
                self.trigger_font_scan(ctx.clone());
            }

            if ui.button("刷新驱动器").clicked() {
                self.refresh_drives(ctx);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.is_elevated {
                    pill(ui, "管理员权限", Color32::from_rgb(46, 160, 96));
                } else {
                    if ui.button("管理员重启").clicked() {
                        let args = self.build_relaunch_args();
                        if let Err(e) = drive::relaunch_as_admin(&args) {
                            self.status_banner = Some((e.clone(), true));
                            self.log(e);
                        } else {
                            self.force_quit.store(true, Ordering::SeqCst);
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                    }
                    pill(ui, "普通权限", Color32::from_rgb(175, 190, 210));
                }
            });
        });
    }

    fn render_hero_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let is_busy = self.busy_label.is_some();
        let has_drive = self.current_drive().is_some();
        let is_sys = self
            .current_drive()
            .map(|d| d.is_system_drive)
            .unwrap_or(false);
        let can_eject = has_drive && !is_sys;

        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(28, 34, 44))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(52, 62, 80)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let apply_btn = egui::Button::new(
                        RichText::new("▶ 一键开启工作环境")
                            .size(14.5)
                            .strong()
                            .color(if !is_busy && has_drive {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(185, 192, 204)
                            }),
                    )
                    .fill(if !is_busy && has_drive {
                        Color32::from_rgb(33, 114, 214)
                    } else {
                        Color32::from_rgb(60, 72, 92)
                    })
                    .min_size(Vec2::new(185.0, 38.0));
                    if ui
                        .add_enabled(!is_busy && has_drive, apply_btn)
                        .on_disabled_hover_text(if !has_drive {
                            "未检测到移动存储设备"
                        } else {
                            "正在执行其他任务，请稍候"
                        })
                        .clicked()
                    {
                        self.trigger_quick_apply(ctx.clone());
                    }

                    let restore_btn = egui::Button::new(
                        RichText::new("↺ 还原环境与字体")
                            .size(14.0)
                            .color(Color32::from_rgb(235, 240, 248)),
                    )
                    .fill(Color32::from_rgb(52, 60, 76))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(80, 92, 114)))
                    .min_size(Vec2::new(165.0, 38.0));
                    if ui.add_enabled(!is_busy, restore_btn).clicked() {
                        self.trigger_quick_restore(ctx.clone());
                    }

                    let eject_btn = egui::Button::new(
                        RichText::new("▲ 一键解除占用并安全弹出")
                            .size(14.5)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(if !can_eject {
                        Color32::from_rgb(90, 90, 96)
                    } else {
                        Color32::from_rgb(200, 68, 68)
                    })
                    .min_size(Vec2::new(225.0, 38.0));
                    let resp = ui
                        .add_enabled(!is_busy && can_eject, eject_btn)
                        .on_disabled_hover_text(if !has_drive {
                            "未检测到移动存储设备"
                        } else if is_sys {
                            "当前选中的是系统盘，已禁用安全弹出保护"
                        } else {
                            "正在执行其他任务，请稍候"
                        });
                    if resp.clicked() {
                        self.confirm_eject_dialog = true;
                    }

                    ui.add_space(10.0);
                    ui.vertical(|ui| {
                        ui.checkbox(
                            &mut self.config.general.cleanup_on_eject,
                            RichText::new("弹出前自动清理环境变量与字体（无痕离开）")
                                .color(Color32::from_rgb(230, 236, 245)),
                        );
                        ui.horizontal(|ui| {
                            let env_tag = if self.session_state.has_env_changes() {
                                ("环境: 已注入", Color32::from_rgb(46, 160, 96))
                            } else {
                                ("环境: 未注入", Color32::from_rgb(175, 190, 210))
                            };
                            pill(ui, env_tag.0, env_tag.1);

                            let f_count = self.session_state.installed_fonts.len();
                            if f_count > 0 {
                                pill(
                                    ui,
                                    &format!("字体: 已装 {f_count}"),
                                    Color32::from_rgb(46, 160, 96),
                                );
                            } else {
                                pill(ui, "字体: 未临时安装", Color32::from_rgb(175, 190, 210));
                            }
                        });
                    });
                });
            });
    }

    fn render_env_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pctx = self.current_ctx();
        let has_drive = self.current_drive().is_some();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(
                    "占位符：${DRIVE} 盘符、${DRIVE_ROOT} 盘符根目录、${BASE} 程序所在目录",
                )
                .color(Color32::from_rgb(160, 175, 196)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("还原已注入").clicked() {
                    self.trigger_restore_env(ctx.clone());
                }
                if ui
                    .add_enabled(has_drive, egui::Button::new("仅应用环境变量"))
                    .clicked()
                {
                    self.trigger_apply_env(ctx.clone());
                }
                if ui.button("保存配置").clicked() {
                    self.save_config();
                }
            });
        });

        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .id_salt("env_scroll")
            .show(ui, |ui| {
                // PATH entries section
                ui.horizontal(|ui| {
                    ui.strong("PATH 条目（相对路径自动解析）");
                    if ui.button("+ 新增 PATH").clicked() {
                        self.config.path_entries.push(PathEntry::default());
                    }
                    if ui.button("选择目录添加").clicked() {
                        if let Some(folder) = rfd::FileDialog::new()
                            .set_directory(&pctx.drive_root)
                            .pick_folder()
                        {
                            let raw = make_portable_relative(&folder, &pctx);
                            self.config.path_entries.push(PathEntry {
                                path: raw,
                                mode: PathInsertMode::Prepend,
                                enabled: true,
                                note: String::new(),
                            });
                        }
                    }
                });
                ui.add_space(4.0);

                if self.config.path_entries.is_empty() {
                    ui.colored_label(
                        Color32::from_rgb(150, 165, 185),
                        "暂无 PATH 条目，可点击「+ 新增 PATH」或「选择目录添加」。",
                    );
                }

                let mut remove_path_idx: Option<usize> = None;
                for (i, entry) in self.config.path_entries.iter_mut().enumerate() {
                    let resolved = config::resolve_value(&entry.path, true, &pctx);
                    let exists = !resolved.is_empty() && Path::new(&resolved).exists();
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut entry.enabled, "");
                        ui.add(
                            egui::TextEdit::singleline(&mut entry.path)
                                .desired_width(210.0)
                                .hint_text(r"如 sdk\go\bin"),
                        );
                        egui::ComboBox::from_id_salt(("path_mode", i))
                            .width(72.0)
                            .selected_text(match entry.mode {
                                PathInsertMode::Prepend => "前置",
                                PathInsertMode::Append => "追加",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut entry.mode,
                                    PathInsertMode::Prepend,
                                    "前置",
                                );
                                ui.selectable_value(
                                    &mut entry.mode,
                                    PathInsertMode::Append,
                                    "追加",
                                );
                            });
                        ui.add(
                            egui::TextEdit::singleline(&mut entry.note)
                                .desired_width(140.0)
                                .hint_text("备注"),
                        );
                        let badge_color = if exists {
                            Color32::from_rgb(76, 200, 128)
                        } else {
                            Color32::from_rgb(220, 140, 80)
                        };
                        let mark = if exists { "✓" } else { "✗" };
                        ui.colored_label(badge_color, format!("{mark} {resolved}"));
                        if ui.small_button("删除").clicked() {
                            remove_path_idx = Some(i);
                        }
                    });
                }
                if let Some(i) = remove_path_idx {
                    self.config.path_entries.remove(i);
                }

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(6.0);

                // Custom env vars section
                ui.horizontal(|ui| {
                    ui.strong("自定义环境变量（HKCU\\Environment）");
                    if ui.button("+ 新增变量").clicked() {
                        self.config.env_vars.push(EnvVarEntry::default());
                    }
                });
                ui.add_space(4.0);

                let mut remove_var_idx: Option<usize> = None;
                for (i, var) in self.config.env_vars.iter_mut().enumerate() {
                    let resolved = config::resolve_value(&var.value, var.is_path, &pctx);
                    let exists =
                        var.is_path && !resolved.is_empty() && Path::new(&resolved).exists();
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut var.enabled, "");
                        ui.add(
                            egui::TextEdit::singleline(&mut var.key)
                                .desired_width(130.0)
                                .hint_text("变量名"),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut var.value)
                                .desired_width(210.0)
                                .hint_text(r"${DRIVE}\sdk\go"),
                        );
                        ui.checkbox(&mut var.is_path, "路径");
                        ui.add(
                            egui::TextEdit::singleline(&mut var.note)
                                .desired_width(115.0)
                                .hint_text("备注"),
                        );
                        let color = if !var.is_path {
                            Color32::from_rgb(160, 185, 220)
                        } else if exists {
                            Color32::from_rgb(76, 200, 128)
                        } else {
                            Color32::from_rgb(220, 140, 80)
                        };
                        let prefix = if var.is_path {
                            if exists {
                                "✓ "
                            } else {
                                "✗ "
                            }
                        } else {
                            "→ "
                        };
                        ui.colored_label(color, format!("{prefix}{resolved}"));
                        if ui.small_button("删除").clicked() {
                            remove_var_idx = Some(i);
                        }
                    });
                }
                if let Some(i) = remove_var_idx {
                    if i < self.config.env_vars.len() {
                        self.config.env_vars.remove(i);
                    }
                }
            });
    }

    fn render_fonts_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pctx = self.current_ctx();

        ui.horizontal(|ui| {
            ui.strong("字体目录（相对于盘符或程序目录）：");
            ui.add(
                egui::TextEdit::singleline(&mut self.new_font_dir)
                    .desired_width(190.0)
                    .hint_text("如 fonts"),
            );
            if ui.button("添加").clicked() {
                let t = self.new_font_dir.trim().to_string();
                if !t.is_empty() && !self.config.general.font_dirs.contains(&t) {
                    self.config.general.font_dirs.push(t);
                    self.new_font_dir.clear();
                    self.trigger_font_scan(ctx.clone());
                }
            }
            if ui.button("选择字体目录").clicked() {
                if let Some(folder) = rfd::FileDialog::new()
                    .set_directory(&pctx.drive_root)
                    .pick_folder()
                {
                    let rel = make_portable_relative(&folder, &pctx);
                    if !self.config.general.font_dirs.contains(&rel) {
                        self.config.general.font_dirs.push(rel);
                        self.trigger_font_scan(ctx.clone());
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let busy = self.busy_label.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new("一键卸载临时字体"))
                    .clicked()
                {
                    self.trigger_uninstall_fonts(ctx.clone());
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("一键安装字体"))
                    .clicked()
                {
                    self.trigger_install_fonts(ctx.clone());
                }
                if ui.button("重新扫描").clicked() {
                    self.trigger_font_scan(ctx.clone());
                }
            });
        });

        ui.horizontal_wrapped(|ui| {
            let mut rm = None;
            for (i, d) in self.config.general.font_dirs.iter().enumerate() {
                let resolved = config::resolve_value(d, true, &pctx);
                let exists = Path::new(&resolved).is_dir();
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        let c = if exists {
                            Color32::from_rgb(76, 200, 128)
                        } else {
                            Color32::from_rgb(220, 140, 80)
                        };
                        ui.colored_label(c, format!("{d} → {resolved}"));
                        if ui.small_button("×").clicked() {
                            rm = Some(i);
                        }
                    });
                });
            }
            if let Some(i) = rm {
                self.config.general.font_dirs.remove(i);
                self.trigger_font_scan(ctx.clone());
            }
        });

        ui.add_space(6.0);
        ui.label(
            RichText::new("说明：字体会复制到 %LOCALAPPDATA%\\Microsoft\\Windows\\Fonts 并仅在当前用户注册（无需管理员权限，且不会锁定移动硬盘）。")
                .color(Color32::from_rgb(155, 170, 190))
                .small(),
        );
        ui.add_space(6.0);

        if self.discovered_fonts.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label("未在配置的目录中发现 .ttf / .otf / .ttc 字体文件。");
            });
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("fonts_scroll")
            .show(ui, |ui| {
                egui::Grid::new("fonts_grid")
                    .striped(true)
                    .num_columns(4)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong("文件名");
                        ui.strong("识别字体名");
                        ui.strong("大小");
                        ui.strong("状态");
                        ui.end_row();

                        for f in &self.discovered_fonts {
                            ui.label(&f.file_name);
                            ui.label(&f.display_name);
                            ui.label(format!("{:.1} KB", f.size_bytes as f64 / 1024.0));
                            let color = match f.status {
                                FontStatus::NotInstalled => Color32::from_rgb(220, 165, 80),
                                FontStatus::InstalledByUs => Color32::from_rgb(76, 200, 128),
                                FontStatus::AlreadyOnSystem => Color32::from_rgb(130, 155, 190),
                            };
                            ui.colored_label(color, f.status.display_zh());
                            ui.end_row();
                        }
                    });
            });
    }

    fn render_handles_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.busy_label.is_some();
        let has_drive = self.current_drive().is_some();
        let is_sys = self
            .current_drive()
            .map(|d| d.is_system_drive)
            .unwrap_or(false);
        let can_act = has_drive && !is_sys;

        ui.horizontal(|ui| {
            if ui
                .add_enabled(!busy && has_drive, egui::Button::new("扫描占用"))
                .clicked()
            {
                self.trigger_handle_scan(ctx.clone());
            }
            if ui
                .add_enabled(!busy && has_drive, egui::Button::new("关闭资源管理器窗口"))
                .clicked()
            {
                self.trigger_close_explorer(ctx.clone());
            }
            if ui
                .add_enabled(!busy && can_act, egui::Button::new("结束全部占用"))
                .clicked()
            {
                self.trigger_release_all(ctx.clone());
            }
            if ui
                .add_enabled(!busy && can_act, egui::Button::new("执行安全弹出"))
                .clicked()
            {
                self.confirm_eject_dialog = true;
            }
        });

        ui.add_space(6.0);

        if !has_drive {
            ui.label("未检测到移动存储设备（本地磁盘已隐藏），请插入 U 盘或移动硬盘后刷新。");
            return;
        }

        let Some(res) = self.scan_result.clone() else {
            ui.label("点击「扫描占用」检测正在运行、加载 DLL、工作目录位于该盘、或打开该盘文件的所有进程。");
            return;
        };

        if !res.access_denied_pids.is_empty() && !self.is_elevated {
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(66, 48, 22))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(200, 145, 50)))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "有 {} 个高权限进程无法深入检查或结束，如需彻底解除占用请提权重启。",
                            res.access_denied_pids.len()
                        ));
                        if ui.button("以管理员身份重启").clicked() {
                            let args = self.build_relaunch_args();
                            if let Err(e) = drive::relaunch_as_admin(&args) {
                                self.status_banner = Some((e.clone(), true));
                                self.log(e);
                            } else {
                                self.force_quit.store(true, Ordering::SeqCst);
                                ctx.send_viewport_cmd(ViewportCommand::Close);
                            }
                        }
                    });
                });
            ui.add_space(6.0);
        }

        if res.processes.is_empty() {
            ui.colored_label(
                Color32::from_rgb(76, 200, 128),
                format!(
                    "✓ 未检测到任何占用进程（耗时 {} ms），可尝试安全弹出。",
                    res.scan_ms
                ),
            );
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("handles_scroll")
            .show(ui, |ui| {
                egui::Grid::new("handles_grid")
                    .striped(true)
                    .num_columns(5)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong("PID");
                        ui.strong("进程名");
                        ui.strong("占用类型");
                        ui.strong("详情");
                        ui.strong("操作");
                        ui.end_row();

                        for p in &res.processes {
                            let first_reason = p.reasons.first();
                            let cat = first_reason.map(|r| r.category_zh()).unwrap_or("占用");
                            let detail = if p.reasons.len() > 1 {
                                format!(
                                    "{}（共 {} 项）",
                                    first_reason.map(|r| r.detail()).unwrap_or(""),
                                    p.reasons.len()
                                )
                            } else {
                                first_reason.map(|r| r.detail()).unwrap_or("").to_string()
                            };

                            ui.label(p.pid.to_string());
                            ui.label(&p.name);
                            ui.label(cat);
                            ui.label(detail);
                            if p.is_explorer {
                                if ui.small_button("关闭窗口").clicked() {
                                    self.trigger_close_explorer(ctx.clone());
                                }
                            } else if ui.small_button("结束").clicked() {
                                self.trigger_kill_single(p.pid, ctx.clone());
                            }
                            ui.end_row();
                        }
                    });
            });
    }

    fn render_logs_settings_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("配置文件路径：");
            ui.monospace(self.config_path.to_string_lossy().to_string());
            if ui.button("打开所在目录").clicked() {
                if let Some(parent) = self.config_path.parent() {
                    let _ = Command::new("explorer.exe").arg(parent).spawn();
                }
            }
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("普通相对路径基准：");
            ui.radio_value(
                &mut self.config.general.resolve_root,
                ResolveRoot::Drive,
                "驱动器根目录（如 E:\\）",
            );
            ui.radio_value(
                &mut self.config.general.resolve_root,
                ResolveRoot::ExeDir,
                "程序所在目录",
            );
        });
        ui.checkbox(
            &mut self.config.general.auto_apply_on_start,
            "启动时自动应用环境变量与安装字体",
        );
        ui.checkbox(
            &mut self.config.general.scan_fonts_recursive,
            "递归扫描字体子目录",
        );
        ui.checkbox(
            &mut self.config.general.minimize_to_tray,
            "点击关闭窗口时最小化到系统托盘",
        );

        ui.horizontal(|ui| {
            if ui.button("保存设置").clicked() {
                self.save_config();
            }
            if ui.button("清空日志").clicked() {
                self.logs.clear();
            }
        });

        ui.add_space(8.0);
        ui.separator();
        ui.strong("运行日志");
        egui::ScrollArea::vertical()
            .id_salt("logs_scroll")
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &self.logs {
                    ui.monospace(line);
                }
            });
    }

    fn render_eject_confirm_modal(&mut self, ctx: &egui::Context) {
        if !self.confirm_eject_dialog {
            return;
        }
        let drive_label = self
            .current_drive()
            .map(|d| d.letter.clone())
            .unwrap_or_default();
        let relocating = eject::needs_self_relocation(&drive_label);

        egui::Window::new("确认安全弹出")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(format!("即将对驱动器 {drive_label} 执行以下操作："));
                if self.config.general.cleanup_on_eject {
                    ui.label("• 自动还原本次注入的用户级环境变量与 PATH");
                    ui.label("• 自动卸载本次临时安装的用户级字体");
                }
                ui.label("• 关闭浏览该盘的资源管理器窗口并结束占用该盘的进程");
                ui.label("• 刷新缓存、锁定卷并调用 Windows 安全删除硬件");
                if relocating {
                    ui.add_space(4.0);
                    ui.colored_label(
                        Color32::from_rgb(235, 190, 80),
                        "提示：本程序位于目标移动盘上，主窗口将自动退出并由临时目录助手完成弹出与弹窗提示。",
                    );
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("确认安全弹出").clicked() {
                        self.confirm_eject_dialog = false;
                        self.trigger_safe_eject(ctx);
                    }
                    if ui.button("取消").clicked() {
                        self.confirm_eject_dialog = false;
                    }
                });
            });
    }
}

impl eframe::App for RdcApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Intercept window close -> minimize to tray
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        let is_force_quit = self.force_quit.load(Ordering::SeqCst);
        if close_requested
            && self.config.general.minimize_to_tray
            && !is_force_quit
            && self.tray.is_some()
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            // Belt-and-suspenders guard in case winit's cached visibility flag drifted.
            crate::single_instance::hide_main_window();
        }

        self.process_tray_actions(ctx);
        self.process_bg_events(ctx);

        egui::TopBottomPanel::top("top_panel")
            .exact_height(112.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                self.render_header(ui, ctx);
                ui.add_space(6.0);
                self.render_hero_bar(ui, ctx);
            });

        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(label) = &self.busy_label {
                    ui.spinner();
                    ui.label(label);
                } else if let Some((msg, is_err)) = &self.status_banner {
                    let color = if *is_err {
                        Color32::from_rgb(235, 100, 100)
                    } else {
                        Color32::from_rgb(80, 200, 130)
                    };
                    ui.colored_label(color, msg);
                } else {
                    ui.label("就绪");
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.active_tab, ActiveTab::Env, "环境变量");
                ui.selectable_value(&mut self.active_tab, ActiveTab::Fonts, "字体管理");
                ui.selectable_value(&mut self.active_tab, ActiveTab::Handles, "占用检测与弹出");
                ui.selectable_value(&mut self.active_tab, ActiveTab::LogsSettings, "日志与设置");
            });
            ui.separator();

            match self.active_tab {
                ActiveTab::Env => self.render_env_tab(ui, ctx),
                ActiveTab::Fonts => self.render_fonts_tab(ui, ctx),
                ActiveTab::Handles => self.render_handles_tab(ui, ctx),
                ActiveTab::LogsSettings => self.render_logs_settings_tab(ui),
            }
        });

        self.render_eject_confirm_modal(ctx);
    }
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::NONE
        .fill(color.linear_multiply(0.22))
        .stroke(Stroke::new(1.0_f32, color))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.colored_label(color, RichText::new(text).small());
        });
}

/// Convert a picked absolute folder on the target drive into a portable relative path.
fn make_portable_relative(folder: &Path, ctx: &PathContext) -> String {
    let f_str = folder.to_string_lossy().to_string();
    let base_str = ctx
        .base_dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_string();

    if f_str.len() >= base_str.len() && f_str[..base_str.len()].eq_ignore_ascii_case(&base_str) {
        let rest = f_str[base_str.len()..].trim_start_matches(['\\', '/']);
        return if rest.is_empty() {
            ".".to_string()
        } else {
            format!(r".\{rest}")
        };
    }

    if f_str.len() >= ctx.drive_root.len()
        && f_str[..ctx.drive_root.len()].eq_ignore_ascii_case(&ctx.drive_root)
    {
        let rest = f_str[ctx.drive_root.len()..].trim_start_matches(['\\', '/']);
        return match ctx.resolve_root {
            ResolveRoot::Drive => rest.to_string(),
            ResolveRoot::ExeDir => format!(r"\{rest}"),
        };
    }

    f_str
}
