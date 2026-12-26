#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod drive;
mod eject;
mod env_mgr;
mod font_mgr;
mod handle_mgr;
mod state;
mod ui;

use std::path::PathBuf;

use eframe::egui::ViewportBuilder;

use crate::eject::EjectOptions;

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn run_check_mode(config_path: PathBuf) {
    #[cfg(not(debug_assertions))]
    unsafe {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }

    println!("=== 移动存储控制器诊断 (--check) ===");
    println!("管理员权限: {}", drive::is_current_process_elevated());
    match drive::detect_exe_drive() {
        Some((drv, dir)) => println!("程序所在盘: {drv} ({})", dir.display()),
        None => println!("程序所在盘: 未识别"),
    }
    println!("配置文件: {}", config_path.display());

    let drives = drive::list_drives();
    println!("检测到 {} 个逻辑驱动器:", drives.len());
    for d in &drives {
        println!(
            "  - {} | serial={:08X} | fs={} | usb={} | external={}",
            d.display_summary(),
            d.serial_number,
            d.file_system,
            d.is_usb_bus,
            d.is_external()
        );
    }

    match config::load_or_create_default(&config_path) {
        Ok((cfg, created)) => {
            println!(
                "配置加载成功 (newly_created={created}): path_entries={}, env_vars={}, font_dirs={:?}",
                cfg.path_entries.len(),
                cfg.env_vars.len(),
                cfg.general.font_dirs
            );
        }
        Err(e) => {
            eprintln!("配置加载失败: {e}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // 1. Detached eject helper mode (relocated to %TEMP%)
    if args.iter().any(|a| a == "--eject-helper") {
        let drive_letter = arg_value(&args, "--drive").unwrap_or_default();
        let volume_serial = arg_value(&args, "--serial")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let wait_pid = arg_value(&args, "--wait-pid").and_then(|s| s.parse::<u32>().ok());
        let cleanup_env_and_fonts = arg_value(&args, "--cleanup")
            .map(|s| s != "false")
            .unwrap_or(true);
        let force_kill_processes = arg_value(&args, "--force-kill")
            .map(|s| s != "false")
            .unwrap_or(true);

        eject::run_eject_helper(EjectOptions {
            drive_letter,
            volume_serial,
            cleanup_env_and_fonts,
            force_kill_processes,
            wait_pid,
        });
        return;
    }

    // 2. Elevated handle cleanup mode
    if args.iter().any(|a| a == "--elevated-kill") {
        let Some(drive_letter) = arg_value(&args, "--drive") else {
            std::process::exit(2);
        };
        let report = handle_mgr::release_all_occupiers(&drive_letter, true);
        if report.access_denied_pids.is_empty() {
            std::process::exit(0);
        } else {
            std::process::exit(1);
        }
    }

    let config_path = arg_value(&args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(config::default_config_path);

    // 3. Headless diagnostic mode
    if args.iter().any(|a| a == "--check") {
        run_check_mode(config_path);
        return;
    }

    // 4. Desktop GUI + system tray
    let native_options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("移动存储控制器")
            .with_inner_size([980.0, 680.0])
            .with_min_inner_size([820.0, 560.0]),
        ..Default::default()
    };

    let res = eframe::run_native(
        "removable-drive-control",
        native_options,
        Box::new(move |cc| Ok(Box::new(ui::RdcApp::new(cc, config_path)))),
    );
    if let Err(e) = res {
        eprintln!("GUI 启动失败: {e}");
    }
}
