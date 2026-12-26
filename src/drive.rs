use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, MAX_PATH};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceProperty, IOCTL_STORAGE_QUERY_PROPERTY,
    STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

const DRIVE_NO_ROOT_DIR: u32 = 1;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;
const DRIVE_RAMDISK: u32 = 6;
const BUS_TYPE_USB: i32 = 7;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriveKind {
    Removable,
    Fixed,
    Network,
    CdRom,
    RamDisk,
    Unknown,
}

impl DriveKind {
    pub fn display_zh(&self, is_usb_bus: bool) -> &'static str {
        match (self, is_usb_bus) {
            (DriveKind::Removable, _) => "可移动",
            (DriveKind::Fixed, true) => "USB外置",
            (DriveKind::Fixed, false) => "本地磁盘",
            (DriveKind::Network, _) => "网络驱动器",
            (DriveKind::CdRom, _) => "光驱",
            (DriveKind::RamDisk, _) => "内存盘",
            (DriveKind::Unknown, _) => "未知",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    pub letter: String,
    pub root_path: String,
    pub label: String,
    pub file_system: String,
    pub serial_number: u32,
    pub drive_kind: DriveKind,
    pub is_usb_bus: bool,
    pub is_system_drive: bool,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

impl DriveInfo {
    pub fn is_external(&self) -> bool {
        matches!(self.drive_kind, DriveKind::Removable) || self.is_usb_bus
    }

    pub fn display_summary(&self) -> String {
        let tag = self.drive_kind.display_zh(self.is_usb_bus);
        let label = if self.label.is_empty() {
            "未命名".to_string()
        } else {
            self.label.clone()
        };
        let used_gb =
            self.total_bytes.saturating_sub(self.free_bytes) as f64 / (1024.0 * 1024.0 * 1024.0);
        let total_gb = self.total_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let sys_mark = if self.is_system_drive {
            " [系统]"
        } else {
            ""
        };
        if self.total_bytes > 0 {
            format!(
                "{} [{}{}] {} ({:.1} GB / {:.1} GB)",
                self.letter, tag, sys_mark, label, used_gb, total_gb
            )
        } else {
            format!("{} [{}{}] {}", self.letter, tag, sys_mark, label)
        }
    }
}

pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn from_wide_null(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Normalize a drive letter string like `"e"`, `"e:"`, `"E:\\"` -> `"E:"`.
pub fn normalize_drive_letter(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let bytes = stripped.as_bytes();
    if !bytes.is_empty() && bytes[0].is_ascii_alphabetic() && (bytes.len() == 1 || bytes[1] == b':')
    {
        let ch = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!("{ch}:"));
    }
    None
}

/// Extract normalized uppercase drive letter (`"E:"`) from a normal or verbatim (`\\?\E:\...`) path.
pub fn extract_drive_letter(path: &Path) -> Option<String> {
    let s = path.to_string_lossy();
    normalize_drive_letter(&s)
}

/// Returns `(drive_letter, exe_dir)` for the currently running executable.
pub fn detect_exe_drive() -> Option<(String, PathBuf)> {
    let exe = std::env::current_exe().ok()?;
    let letter = extract_drive_letter(&exe)?;
    let dir = exe.parent()?.to_path_buf();
    Some((letter, dir))
}

fn system_drive_letter() -> String {
    std::env::var("SystemDrive")
        .ok()
        .and_then(|s| normalize_drive_letter(&s))
        .unwrap_or_else(|| "C:".to_string())
}

fn check_is_usb_bus(letter: &str) -> bool {
    let device_path = format!(r"\\.\{}", letter);
    let wide = to_wide(&device_path);
    unsafe {
        let handle: HANDLE = CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return false;
        }

        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0u8; 1],
        };
        let mut buf = [0u8; 512];
        let mut bytes_returned: u32 = 0;

        let ok = DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &query as *const _ as *const _,
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            buf.as_mut_ptr() as *mut _,
            buf.len() as u32,
            &mut bytes_returned,
            null_mut(),
        );
        CloseHandle(handle);

        if ok == 0 || (bytes_returned as usize) < size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
            return false;
        }
        let desc = &*(buf.as_ptr() as *const STORAGE_DEVICE_DESCRIPTOR);
        desc.BusType == BUS_TYPE_USB
    }
}

pub fn get_drive_info(letter: &str) -> Option<DriveInfo> {
    let letter = normalize_drive_letter(letter)?;
    let root_path = format!(r"{}\", letter);
    let root_wide = to_wide(&root_path);

    let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
    if drive_type == DRIVE_NO_ROOT_DIR {
        return None;
    }

    let drive_kind = match drive_type {
        DRIVE_REMOVABLE => DriveKind::Removable,
        DRIVE_FIXED => DriveKind::Fixed,
        DRIVE_REMOTE => DriveKind::Network,
        DRIVE_CDROM => DriveKind::CdRom,
        DRIVE_RAMDISK => DriveKind::RamDisk,
        _ => DriveKind::Unknown,
    };

    let mut label_buf = [0u16; MAX_PATH as usize + 1];
    let mut fs_buf = [0u16; MAX_PATH as usize + 1];
    let mut serial_number: u32 = 0;
    let mut max_comp_len: u32 = 0;
    let mut fs_flags: u32 = 0;

    let vol_ok = unsafe {
        GetVolumeInformationW(
            root_wide.as_ptr(),
            label_buf.as_mut_ptr(),
            label_buf.len() as u32,
            &mut serial_number,
            &mut max_comp_len,
            &mut fs_flags,
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        )
    };

    let (label, file_system) = if vol_ok != 0 {
        (from_wide_null(&label_buf), from_wide_null(&fs_buf))
    } else {
        (String::new(), String::new())
    };

    let mut free_avail: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    let space_ok = unsafe {
        GetDiskFreeSpaceExW(
            root_wide.as_ptr(),
            &mut free_avail,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if space_ok == 0 {
        total_bytes = 0;
        total_free = 0;
    }

    let is_usb_bus = if matches!(drive_kind, DriveKind::Removable | DriveKind::Fixed) {
        check_is_usb_bus(&letter)
    } else {
        false
    };

    let is_system_drive = letter.eq_ignore_ascii_case(&system_drive_letter());

    Some(DriveInfo {
        letter,
        root_path,
        label,
        file_system,
        serial_number,
        drive_kind,
        is_usb_bus,
        is_system_drive,
        total_bytes,
        free_bytes: total_free,
    })
}

pub fn list_drives() -> Vec<DriveInfo> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u8 {
        if (mask & (1u32 << i)) != 0 {
            let letter = format!("{}:", (b'A' + i) as char);
            if let Some(info) = get_drive_info(&letter) {
                drives.push(info);
            }
        }
    }
    drives
}

/// Returns only removable/USB external non-system drives (excludes local fixed disks).
pub fn list_external_drives() -> Vec<DriveInfo> {
    list_drives()
        .into_iter()
        .filter(|d| d.is_external() && !d.is_system_drive)
        .collect()
}

pub fn is_current_process_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation: TOKEN_ELEVATION = zeroed();
        let mut return_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut return_len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

pub fn relaunch_as_admin(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let exe_str = exe.to_string_lossy().to_string();
    let params = args
        .iter()
        .map(|a| {
            if a.contains(' ') {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let work_dir = exe
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let verb_w = to_wide("runas");
    let exe_w = to_wide(&exe_str);
    let params_w = to_wide(&params);
    let dir_w = to_wide(&work_dir);

    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            verb_w.as_ptr(),
            exe_w.as_ptr(),
            if params.is_empty() {
                null()
            } else {
                params_w.as_ptr()
            },
            dir_w.as_ptr(),
            SW_SHOWNORMAL,
        )
    } as isize;

    if result <= 32 {
        Err(format!("提权启动失败或用户取消 (错误码: {result})"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_drive_letter() {
        assert_eq!(
            extract_drive_letter(Path::new(r"e:\tools\app.exe")).as_deref(),
            Some("E:")
        );
        assert_eq!(
            extract_drive_letter(Path::new(r"\\?\F:\sdk\bin")).as_deref(),
            Some("F:")
        );
        assert_eq!(
            extract_drive_letter(Path::new(r"d:/workspace/proj")).as_deref(),
            Some("D:")
        );
        assert_eq!(extract_drive_letter(Path::new(r"\\server\share")), None);
        assert_eq!(normalize_drive_letter("g"), Some("G:".to_string()));
        assert_eq!(normalize_drive_letter("h:\\"), Some("H:".to_string()));
    }

    #[test]
    fn test_list_external_drives_excludes_system_and_local_fixed() {
        let external = list_external_drives();
        for d in &external {
            assert!(d.is_external(), "Drive {} should be external", d.letter);
            assert!(
                !d.is_system_drive,
                "System drive {} must be excluded",
                d.letter
            );
        }
    }

    #[test]
    fn test_list_drives_contains_system_drive() {
        let drives = list_drives();
        assert!(!drives.is_empty(), "Expected at least one logical drive");
        let sys = system_drive_letter();
        assert!(
            drives
                .iter()
                .any(|d| d.letter.eq_ignore_ascii_case(&sys) && d.is_system_drive),
            "System drive {sys} should be present and flagged"
        );
    }
}
