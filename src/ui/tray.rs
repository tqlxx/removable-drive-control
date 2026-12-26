use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use eframe::egui::{Context, ViewportCommand};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::single_instance;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    QuickApply,
    QuickEject,
    Quit,
}

fn dispatch_tray_action(
    action: TrayAction,
    queue: &Arc<Mutex<VecDeque<TrayAction>>>,
    egui_ctx: &Context,
    force_quit: &Arc<AtomicBool>,
) {
    if let Ok(mut guard) = queue.lock() {
        guard.push_back(action);
    }

    if action == TrayAction::Quit {
        force_quit.store(true, Ordering::SeqCst);
        egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        egui_ctx.send_viewport_cmd(ViewportCommand::Close);
        // Wake hidden HWND without stealing focus so Windows delivers WM_PAINT and eframe exits immediately.
        single_instance::wake_window_for_close();
        egui_ctx.request_repaint();
    } else {
        // Unhide HWND so Windows resumes WM_PAINT delivery, then send Visible(true) so winit's
        // internal WindowFlags::VISIBLE stays synchronized with actual OS window visibility.
        single_instance::activate_existing_window();
        egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
        egui_ctx.request_repaint();
    }
}

pub struct TrayController {
    _tray: TrayIcon,
    queue: Arc<Mutex<VecDeque<TrayAction>>>,
}

impl TrayController {
    pub fn new(egui_ctx: Context, force_quit: Arc<AtomicBool>) -> Result<Self, String> {
        let icon = build_drive_icon()?;

        let show_item = MenuItem::new("打开主界面", true, None);
        let apply_item = MenuItem::new("一键开启工作环境", true, None);
        let eject_item = MenuItem::new("一键清理并安全弹出", true, None);
        let quit_item = MenuItem::new("退出程序", true, None);

        let show_id: MenuId = show_item.id().clone();
        let apply_id: MenuId = apply_item.id().clone();
        let eject_id: MenuId = eject_item.id().clone();
        let quit_id: MenuId = quit_item.id().clone();

        let menu = Menu::new();
        menu.append(&show_item).map_err(|e| e.to_string())?;
        menu.append(&apply_item).map_err(|e| e.to_string())?;
        menu.append(&eject_item).map_err(|e| e.to_string())?;
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;
        menu.append(&quit_item).map_err(|e| e.to_string())?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("移动存储控制器")
            .with_icon(icon)
            .build()
            .map_err(|e| format!("创建系统托盘失败: {e}"))?;

        let queue = Arc::new(Mutex::new(VecDeque::new()));

        // Listener for tray menu clicks
        let q_menu = Arc::clone(&queue);
        let ctx_menu = egui_ctx.clone();
        let fq_menu = Arc::clone(&force_quit);
        thread::spawn(move || {
            let rx = MenuEvent::receiver();
            while let Ok(event) = rx.recv() {
                let action = if event.id == show_id {
                    Some(TrayAction::Show)
                } else if event.id == apply_id {
                    Some(TrayAction::QuickApply)
                } else if event.id == eject_id {
                    Some(TrayAction::QuickEject)
                } else if event.id == quit_id {
                    Some(TrayAction::Quit)
                } else {
                    None
                };

                if let Some(act) = action {
                    dispatch_tray_action(act, &q_menu, &ctx_menu, &fq_menu);
                }
            }
        });

        // Listener for tray icon left/double click
        let q_icon = Arc::clone(&queue);
        let ctx_icon = egui_ctx.clone();
        let fq_icon = Arc::clone(&force_quit);
        thread::spawn(move || {
            let rx = TrayIconEvent::receiver();
            while let Ok(event) = rx.recv() {
                let should_show = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if should_show {
                    dispatch_tray_action(TrayAction::Show, &q_icon, &ctx_icon, &fq_icon);
                }
            }
        });

        // Listener for second-instance wake signals (routes through exact same winit-sync path)
        let q_wake = Arc::clone(&queue);
        let ctx_wake = egui_ctx;
        let fq_wake = force_quit;
        single_instance::spawn_wake_listener(move || {
            dispatch_tray_action(TrayAction::Show, &q_wake, &ctx_wake, &fq_wake);
        });

        Ok(Self { _tray: tray, queue })
    }

    pub fn drain_actions(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        if let Ok(mut guard) = self.queue.lock() {
            while let Some(a) = guard.pop_front() {
                out.push(a);
            }
        }
        out
    }
}

/// Generate a crisp 32x32 RGBA rounded badge icon with a stylized USB/drive emblem.
fn build_drive_icon() -> Result<Icon, String> {
    const W: usize = 32;
    const H: usize = 32;
    let mut rgba = vec![0u8; W * H * 4];

    let set_px = |buf: &mut [u8], x: usize, y: usize, r: u8, g: u8, b: u8, a: u8| {
        if x < W && y < H {
            let i = (y * W + x) * 4;
            buf[i] = r;
            buf[i + 1] = g;
            buf[i + 2] = b;
            buf[i + 3] = a;
        }
    };

    // Rounded blue-teal badge
    for y in 0..H {
        for x in 0..W {
            let dx = if x < 6 {
                6 - x
            } else if x >= W - 6 {
                x - (W - 7)
            } else {
                0
            };
            let dy = if y < 6 {
                6 - y
            } else if y >= H - 6 {
                y - (H - 7)
            } else {
                0
            };
            if dx * dx + dy * dy <= 36 {
                let t = y as f32 / H as f32;
                let r = (24.0 + 10.0 * t) as u8;
                let g = (118.0 + 48.0 * (1.0 - t)) as u8;
                let b = (210.0 - 20.0 * t) as u8;
                set_px(&mut rgba, x, y, r, g, b, 255);
            }
        }
    }

    // White drive body (bottom)
    for y in 18..25 {
        for x in 7..25 {
            if (y == 18 || y == 24) && (x == 7 || x == 24) {
                continue;
            }
            set_px(&mut rgba, x, y, 245, 249, 255, 255);
        }
    }
    // Status LED dot inside drive body
    for y in 20..23 {
        for x in 20..23 {
            set_px(&mut rgba, x, y, 56, 224, 148, 255);
        }
    }

    // Eject upward triangle (top)
    for row in 0..7 {
        let y = 7 + row;
        let half = row + 1;
        let x0 = 16usize.saturating_sub(half);
        let x1 = (16 + half).min(W);
        for x in x0..x1 {
            set_px(&mut rgba, x, y, 245, 249, 255, 255);
        }
    }

    Icon::from_rgba(rgba, W as u32, H as u32).map_err(|e| format!("生成托盘图标失败: {e}"))
}
