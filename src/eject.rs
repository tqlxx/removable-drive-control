use std::mem::{size_of, zeroed};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::thread;
use std::time::Duration;

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, CM_Get_Parent, CM_Request_Device_EjectW, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, DN_REMOVABLE, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, MAX_PATH,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::{
    FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, IOCTL_STORAGE_EJECT_MEDIA,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_MEDIA_REMOVAL, PREVENT_MEDIA_REMOVAL,
    STORAGE_DEVICE_NUMBER,
};
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
use windows_sys::Win32::System::IO::DeviceIoControl;

const SYNCHRONIZE: u32 = 0x0010_0000;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_TOPMOST,
};

use crate::drive::{detect_exe_drive, from_wide_null, normalize_drive_letter, to_wide};
use crate::state::SessionState;
use crate::{env_mgr, font_mgr, handle_mgr};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const GUID_DEVINTERFACE_DISK: GUID = GUID {
    data1: 0x53f56307,
    data2: 0xb6bf,
    data3: 0x11d0,
    data4: [0x94, 0xf2, 0x00, 0xa0, 0xc9, 0x1e, 0xfb, 0x8b],
};

#[derive(Debug, Clone)]
pub struct EjectOptions {
    pub drive_letter: String,
    pub volume_serial: u32,
    pub cleanup_env_and_fonts: bool,
    pub force_kill_processes: bool,
    pub wait_pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct EjectOutcome {
    pub success: bool,
    pub env_cleaned: bool,
    pub fonts_cleaned: usize,
    pub processes_closed: usize,
    pub explorer_closed: usize,
    pub access_denied_pids: Vec<u32>,
    pub method: String,
    pub message: String,
}

pub fn needs_self_relocation(target_drive: &str) -> bool {
    let Some(target) = normalize_drive_letter(target_drive) else {
        return false;
    };
    if let Some((exe_drive, _)) = detect_exe_drive() {
        exe_drive.eq_ignore_ascii_case(&target)
    } else {
        false
    }
}

pub fn spawn_detached_eject_helper(opts: &EjectOptions) -> Result<(), String> {
    let current_exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let pid = std::process::id();
    let temp_dir = std::env::temp_dir();
    let helper_path = temp_dir.join(format!("rdc_eject_helper_{pid}.exe"));

    std::fs::copy(&current_exe, &helper_path)
        .map_err(|e| format!("复制弹出助手到临时目录失败: {e}"))?;

    Command::new(&helper_path)
        .current_dir(&temp_dir)
        .args([
            "--eject-helper",
            "--drive",
            &opts.drive_letter,
            "--serial",
            &opts.volume_serial.to_string(),
            "--wait-pid",
            &pid.to_string(),
            "--cleanup",
            if opts.cleanup_env_and_fonts {
                "true"
            } else {
                "false"
            },
            "--force-kill",
            if opts.force_kill_processes {
                "true"
            } else {
                "false"
            },
        ])
        .spawn()
        .map_err(|e| format!("启动弹出助手进程失败: {e}"))?;

    Ok(())
}

pub fn run_eject_helper(opts: EjectOptions) {
    if let Some(wait_pid) = opts.wait_pid {
        unsafe {
            let h = OpenProcess(SYNCHRONIZE, 0, wait_pid);
            if !h.is_null() {
                let res = WaitForSingleObject(h, 5000);
                CloseHandle(h);
                if res != WAIT_OBJECT_0 {
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }

    let outcome = execute_safe_eject(&opts);

    let title = if outcome.success {
        "移动存储控制器 - 安全弹出成功"
    } else {
        "移动存储控制器 - 安全弹出失败"
    };
    let flags = if outcome.success {
        MB_OK | MB_ICONINFORMATION | MB_TOPMOST
    } else if !outcome.access_denied_pids.is_empty() {
        MB_OK | MB_ICONWARNING | MB_TOPMOST
    } else {
        MB_OK | MB_ICONERROR | MB_TOPMOST
    };

    let mut body = outcome.message.clone();
    if outcome.env_cleaned {
        body.push_str("\n• 已自动还原用户级环境变量与 PATH");
    }
    if outcome.fonts_cleaned > 0 {
        body.push_str(&format!(
            "\n• 已卸载临时安装的字体 {} 个",
            outcome.fonts_cleaned
        ));
    }
    if outcome.explorer_closed > 0 || outcome.processes_closed > 0 {
        body.push_str(&format!(
            "\n• 已关闭资源管理器窗口 {} 个、结束进程 {} 个",
            outcome.explorer_closed,
            outcome.processes_terminated_display()
        ));
    }
    if !outcome.access_denied_pids.is_empty() {
        body.push_str(&format!(
            "\n\n提示：检测到 {} 个高权限占用进程（PID: {:?}），请以管理员身份运行本工具后重试。",
            outcome.access_denied_pids.len(),
            outcome.access_denied_pids
        ));
    }

    let title_w = to_wide(title);
    let body_w = to_wide(&body);
    unsafe {
        MessageBoxW(null_mut(), body_w.as_ptr(), title_w.as_ptr(), flags);
    }

    // Schedule self-deletion from %TEMP%
    if let Ok(self_exe) = std::env::current_exe() {
        let self_str = self_exe.to_string_lossy().to_string();
        let cmd_line = format!("ping 127.0.0.1 -n 3 > nul & del /f /q \"{self_str}\"");
        let _ = Command::new("cmd.exe")
            .current_dir(std::env::temp_dir())
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/C", &cmd_line])
            .spawn();
    }
}

impl EjectOutcome {
    fn processes_terminated_display(&self) -> usize {
        self.processes_closed
    }
}

fn query_storage_device_number(handle: HANDLE) -> Option<(u32, u32)> {
    let mut sdn: STORAGE_DEVICE_NUMBER = unsafe { zeroed() };
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            null(),
            0,
            &mut sdn as *mut _ as *mut _,
            size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok != 0 {
        Some((sdn.DeviceType, sdn.DeviceNumber))
    } else {
        None
    }
}

fn open_volume_handle(drive_upper: &str, access: u32) -> Result<HANDLE, u32> {
    let vol_path = format!(r"\\.\{}", drive_upper);
    let vol_w = to_wide(&vol_path);
    let h = unsafe {
        CreateFileW(
            vol_w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        Err(unsafe { GetLastError() })
    } else {
        Ok(h)
    }
}

fn lock_and_dismount_volume(drive_upper: &str) -> (Option<(u32, u32)>, bool, Option<u32>) {
    let mut dev_num = None;
    let h = match open_volume_handle(drive_upper, GENERIC_READ | GENERIC_WRITE) {
        Ok(h) => h,
        Err(err) => {
            // Try read-only just to query device number for CfgMgr32
            if let Ok(h_ro) = open_volume_handle(drive_upper, 0) {
                dev_num = query_storage_device_number(h_ro);
                unsafe { CloseHandle(h_ro) };
            }
            return (dev_num, false, Some(err));
        }
    };

    dev_num = query_storage_device_number(h);
    unsafe {
        FlushFileBuffers(h);
    }

    let mut locked = false;
    let mut returned: u32 = 0;
    for _ in 0..4 {
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_LOCK_VOLUME,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        if ok != 0 {
            locked = true;
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }

    let mut dismounted = false;
    if locked {
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_DISMOUNT_VOLUME,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        dismounted = ok != 0;
    }

    // CRITICAL: Always close volume handle BEFORE CM_Request_Device_EjectW!
    unsafe { CloseHandle(h) };
    (dev_num, dismounted, None)
}

fn find_disk_devinst(target_type: u32, target_number: u32) -> Option<u32> {
    unsafe {
        let dev_info = SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_DISK,
            null(),
            null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if dev_info == INVALID_HANDLE_VALUE as isize || dev_info == 0 {
            return None;
        }

        let mut index: u32 = 0;
        let mut found: Option<u32> = None;

        loop {
            let mut iface_data: SP_DEVICE_INTERFACE_DATA = zeroed();
            iface_data.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if SetupDiEnumDeviceInterfaces(
                dev_info,
                null(),
                &GUID_DEVINTERFACE_DISK,
                index,
                &mut iface_data,
            ) == 0
            {
                break;
            }
            index += 1;

            let mut required: u32 = 0;
            SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                null_mut(),
                0,
                &mut required,
                null_mut(),
            );
            if required == 0 {
                continue;
            }

            let mut detail_buf = vec![0u8; required as usize];
            let detail_ptr = detail_buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail_ptr).cbSize = if cfg!(target_pointer_width = "64") {
                8
            } else {
                6
            };

            let mut devinfo_data: SP_DEVINFO_DATA = zeroed();
            devinfo_data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;

            if SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &iface_data,
                detail_ptr,
                required,
                null_mut(),
                &mut devinfo_data,
            ) == 0
            {
                continue;
            }

            let path_ptr = (*detail_ptr).DevicePath.as_ptr();
            let h = CreateFileW(
                path_ptr,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            );
            if h == INVALID_HANDLE_VALUE || h.is_null() {
                continue;
            }
            let num = query_storage_device_number(h);
            CloseHandle(h);

            if num == Some((target_type, target_number)) {
                found = Some(devinfo_data.DevInst);
                break;
            }
        }

        SetupDiDestroyDeviceInfoList(dev_info);
        found
    }
}

fn veto_type_zh(veto_type: i32) -> &'static str {
    match veto_type {
        1 => "不支持该操作",
        2 => "存在未完成打开的句柄",
        3 => "存在挂起的关闭操作",
        4 => "存在未完成的 Windows 应用程序",
        5 => "设备正在被其他组件使用",
        6 => "存在驱动服务占用",
        7 => "系统拒绝卸载",
        8 => "存在非兼容设备",
        9 => "设备句柄未关闭",
        _ => "未知原因",
    }
}

fn eject_via_cfgmgr(target_type: u32, target_number: u32) -> Result<(), String> {
    let Some(disk_devinst) = find_disk_devinst(target_type, target_number) else {
        return Err("未在 SetupAPI 中匹配到对应磁盘设备节点".to_string());
    };

    // Walk up up to 3 parent levels to find the removable USB enclosure / hub node.
    let mut eject_node = disk_devinst;
    let mut current = disk_devinst;
    for level in 0..3 {
        let mut parent: u32 = 0;
        let cr = unsafe { CM_Get_Parent(&mut parent, current, 0) };
        if cr != CR_SUCCESS || parent == 0 {
            break;
        }
        let mut status: u32 = 0;
        let mut problem: u32 = 0;
        let sr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, parent, 0) };
        if sr == CR_SUCCESS && (status & DN_REMOVABLE) != 0 {
            eject_node = parent;
        } else if level == 0 && eject_node == disk_devinst {
            // Immediate parent of a USB disk is typically the USB mass storage device node.
            eject_node = parent;
        }
        current = parent;
    }

    let mut last_err = String::new();
    for attempt in 0..3 {
        let mut veto_type: i32 = 0;
        let mut veto_buf = [0u16; MAX_PATH as usize];
        let cr = unsafe {
            CM_Request_Device_EjectW(
                eject_node,
                &mut veto_type,
                veto_buf.as_mut_ptr(),
                veto_buf.len() as u32,
                0,
            )
        };
        if cr == CR_SUCCESS {
            return Ok(());
        }
        let veto_name = from_wide_null(&veto_buf);
        last_err = format!(
            "CM_Request_Device_Eject 失败 (CR={cr}, 原因={} {}, 对象={veto_name})",
            veto_type,
            veto_type_zh(veto_type)
        );
        if attempt < 2 {
            thread::sleep(Duration::from_millis(400));
        }
    }

    Err(last_err)
}

fn eject_via_ioctl_fallback(drive_upper: &str) -> Result<(), String> {
    let h = open_volume_handle(drive_upper, GENERIC_READ | GENERIC_WRITE)
        .map_err(|e| format!("打开卷句柄失败 (错误码: {e})"))?;

    let mut returned: u32 = 0;
    let mut locked = false;
    for _ in 0..3 {
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_LOCK_VOLUME,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        if ok != 0 {
            locked = true;
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }

    if locked {
        unsafe {
            DeviceIoControl(
                h,
                FSCTL_DISMOUNT_VOLUME,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            );
        }
    }

    let pmr = PREVENT_MEDIA_REMOVAL {
        PreventMediaRemoval: 0,
    };
    unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_MEDIA_REMOVAL,
            &pmr as *const _ as *const _,
            size_of::<PREVENT_MEDIA_REMOVAL>() as u32,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        );
    }

    let eject_ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_EJECT_MEDIA,
            null(),
            0,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    let err = if eject_ok == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };
    unsafe { CloseHandle(h) };

    if eject_ok != 0 || locked {
        Ok(())
    } else {
        Err(format!("卷锁定与 IOCTL 弹出均失败 (错误码: {err})"))
    }
}

pub fn execute_safe_eject(opts: &EjectOptions) -> EjectOutcome {
    let Some(drive_upper) = normalize_drive_letter(&opts.drive_letter) else {
        return EjectOutcome {
            success: false,
            env_cleaned: false,
            fonts_cleaned: 0,
            processes_closed: 0,
            explorer_closed: 0,
            access_denied_pids: Vec::new(),
            method: "none".to_string(),
            message: format!("无效盘符: {}", opts.drive_letter),
        };
    };

    // Guard against accidentally ejecting system drive
    let sys_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    if drive_upper.eq_ignore_ascii_case(&sys_drive) {
        return EjectOutcome {
            success: false,
            env_cleaned: false,
            fonts_cleaned: 0,
            processes_closed: 0,
            explorer_closed: 0,
            access_denied_pids: Vec::new(),
            method: "blocked".to_string(),
            message: "禁止安全弹出系统盘！".to_string(),
        };
    }

    // 1. Trace-free cleanup before eject
    let mut env_cleaned = false;
    let mut fonts_cleaned = 0usize;
    if opts.cleanup_env_and_fonts {
        let mut state = SessionState::load(opts.volume_serial);
        if state.has_env_changes() {
            if let Ok(r) = env_mgr::restore_env(&mut state) {
                env_cleaned = r.vars_restored > 0 || r.vars_deleted > 0 || r.path_removed > 0;
            }
        }
        if !state.installed_fonts.is_empty() {
            if let Ok(r) = font_mgr::uninstall_fonts(&mut state) {
                fonts_cleaned = r.uninstalled;
            }
        }
    }

    // 2. Release occupying explorer windows & processes
    let rel = handle_mgr::release_all_occupiers(&drive_upper, opts.force_kill_processes);
    thread::sleep(Duration::from_millis(350));

    // 3. Flush, lock, dismount volume & query disk number, then close handle!
    let (dev_num_opt, _dismounted, _open_err) = lock_and_dismount_volume(&drive_upper);

    // 4. Primary eject via CfgMgr32
    let mut cfgmgr_err = None;
    if let Some((dev_type, dev_num)) = dev_num_opt {
        match eject_via_cfgmgr(dev_type, dev_num) {
            Ok(()) => {
                return EjectOutcome {
                    success: true,
                    env_cleaned,
                    fonts_cleaned,
                    processes_closed: rel.processes_terminated,
                    explorer_closed: rel.explorer_windows_closed,
                    access_denied_pids: rel.access_denied_pids,
                    method: "CM_Request_Device_Eject".to_string(),
                    message: format!("驱动器 {drive_upper} 已安全弹出，现在可以放心拔出设备！"),
                };
            }
            Err(e) => {
                cfgmgr_err = Some(e);
            }
        }
    }

    // 5. Fallback via storage eject IOCTL
    match eject_via_ioctl_fallback(&drive_upper) {
        Ok(()) => EjectOutcome {
            success: true,
            env_cleaned,
            fonts_cleaned,
            processes_closed: rel.processes_terminated,
            explorer_closed: rel.explorer_windows_closed,
            access_denied_pids: rel.access_denied_pids,
            method: "IOCTL_STORAGE_EJECT_MEDIA".to_string(),
            message: format!(
                "驱动器 {drive_upper} 已卸载卷并完成弹出（后备模式）。如设备指示灯仍闪烁请稍等片刻再拔出。"
            ),
        },
        Err(ioctl_err) => {
            let reason = cfgmgr_err.unwrap_or_default();
            EjectOutcome {
                success: false,
                env_cleaned,
                fonts_cleaned,
                processes_closed: rel.processes_terminated,
                explorer_closed: rel.explorer_windows_closed,
                access_denied_pids: rel.access_denied_pids,
                method: "failed".to_string(),
                message: format!(
                    "驱动器 {drive_upper} 安全弹出失败。\n{reason}\n{ioctl_err}"
                ),
            }
        }
    }
}
