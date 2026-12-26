#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod drive;
mod eject;
mod env_mgr;
mod font_mgr;
mod handle_mgr;
mod single_instance;
mod state;
mod ui;

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use eframe::egui::ViewportBuilder;

use crate::eject::EjectOptions;
use crate::ui::LaunchContext;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn spawn_temp_self_delete(exe_path: &Path) {
    let self_str = exe_path.to_string_lossy().to_string();
    let cmd_line = format!("ping 127.0.0.1 -n 3 > nul & del /f /q \"{self_str}\"");
    let _ = Command::new("cmd.exe")
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/C", &cmd_line])
        .spawn();
}

fn relocate_to_temp_and_spawn(
    exe_drive: &str,
    exe_dir: &Path,
    config_path: &Path,
) -> Result<(), String> {
    let current_exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let pid = std::process::id();
    let temp_runtime_dir = std::env::temp_dir().join("removable-drive-control");
    std::fs::create_dir_all(&temp_runtime_dir).map_err(|e| format!("创建临时运行目录失败: {e}"))?;

    let target_exe = temp_runtime_dir.join(format!("rdc_runtime_{pid}.exe"));
    std::fs::copy(&current_exe, &target_exe).map_err(|e| format!("复制程序到临时目录失败: {e}"))?;

    Command::new(&target_exe)
        .current_dir(&temp_runtime_dir)
        .args([
            "--relocated",
            "--origin-drive",
            exe_drive,
            "--origin-dir",
            &exe_dir.to_string_lossy(),
            "--config",
            &config_path.to_string_lossy(),
            "--wait-pid",
            &pid.to_string(),
        ])
        .spawn()
        .map_err(|e| format!("启动临时目录实例失败: {e}"))?;

    Ok(())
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

    let drives = drive::list_external_drives();
    println!("检测到 {} 个移动存储设备:", drives.len());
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

    let explicit_config = arg_value(&args, "--config").map(PathBuf::from);
    let config_path = explicit_config
        .clone()
        .unwrap_or_else(config::default_config_path);

    // 3. Headless diagnostic mode
    if args.iter().any(|a| a == "--check") {
        run_check_mode(config_path);
        return;
    }

    // 4. Desktop GUI + system tray
    let relocated = args.iter().any(|a| a == "--relocated");
    let wait_pid = arg_value(&args, "--wait-pid").and_then(|s| s.parse::<u32>().ok());

    // Fast single-instance check before any temp copy (skip only when waiting on a handoff PID)
    if wait_pid.is_none() && single_instance::is_another_instance_running() {
        single_instance::signal_existing_instance();
        return;
    }

    let (detected_drive, detected_dir) = drive::detect_exe_drive().unwrap_or_else(|| {
        (
            "C:".to_string(),
            std::env::current_dir().unwrap_or_default(),
        )
    });

    // If launched directly from removable/USB storage, immediately relocate to %TEMP% and exit
    // so this executable never holds an open handle on the removable drive.
    if !relocated {
        if let Some(info) = drive::get_drive_info(&detected_drive) {
            if info.is_external() && !info.is_system_drive {
                let effective_cfg =
                    explicit_config.unwrap_or_else(|| detected_dir.join("rdc.toml"));
                if relocate_to_temp_and_spawn(&detected_drive, &detected_dir, &effective_cfg)
                    .is_ok()
                {
                    return;
                }
            }
        }
    }

    let Some(_instance_guard) = single_instance::SingleInstanceGuard::acquire(wait_pid) else {
        single_instance::signal_existing_instance();
        return;
    };

    let origin_drive = arg_value(&args, "--origin-drive").unwrap_or(detected_drive);
    let origin_dir = arg_value(&args, "--origin-dir")
        .map(PathBuf::from)
        .unwrap_or(detected_dir);

    let launch_ctx = LaunchContext {
        config_path,
        origin_drive,
        origin_dir,
        relocated,
    };

    let native_options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(single_instance::MAIN_WINDOW_TITLE)
            .with_inner_size([980.0, 680.0])
            .with_min_inner_size([820.0, 560.0]),
        ..Default::default()
    };

    let res = eframe::run_native(
        "removable-drive-control",
        native_options,
        Box::new(move |cc| Ok(Box::new(ui::RdcApp::new(cc, launch_ctx)))),
    );
    if let Err(e) = res {
        eprintln!("GUI 启动失败: {e}");
    }

    if relocated {
        if let Ok(self_exe) = std::env::current_exe() {
            spawn_temp_self_delete(&self_exe);
        }
    }
}
