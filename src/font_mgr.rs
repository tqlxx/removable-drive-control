use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Duration;

use ttf_parser::{name_id, Face, PlatformId};
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::Graphics::Gdi::{AddFontResourceW, RemoveFontResourceW};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_FONTCHANGE,
};

use crate::config::{resolve_value, AppConfig, PathContext};
use crate::drive::to_wide;
use crate::state::{InstalledFontRecord, SessionState};

const FONTS_REG_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontStatus {
    NotInstalled,
    InstalledByUs,
    AlreadyOnSystem,
}

impl FontStatus {
    pub fn display_zh(&self) -> &'static str {
        match self {
            FontStatus::NotInstalled => "未安装",
            FontStatus::InstalledByUs => "已由本工具安装",
            FontStatus::AlreadyOnSystem => "系统已存在",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredFont {
    pub source_path: PathBuf,
    pub file_name: String,
    pub display_name: String,
    pub reg_value_name: String,
    pub size_bytes: u64,
    pub status: FontStatus,
}

#[derive(Debug, Clone, Default)]
pub struct FontInstallReport {
    pub installed: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FontUninstallReport {
    pub uninstalled: usize,
    pub files_deleted: usize,
    pub warnings: Vec<String>,
}

pub fn user_fonts_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Microsoft").join("Windows").join("Fonts")
}

pub fn system_fonts_dir() -> PathBuf {
    let win = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    win.join("Fonts")
}

fn is_font_file(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"),
        None => false,
    }
}

fn font_type_suffix(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("otf") => "(OpenType)",
        _ => "(TrueType)",
    }
}

fn extract_name_record(face: &Face<'_>, target_id: u16) -> Option<String> {
    let mut fallback: Option<String> = None;
    for name in face.names() {
        if name.name_id != target_id {
            continue;
        }
        let is_unicode = matches!(name.platform_id, PlatformId::Windows | PlatformId::Unicode);
        if !is_unicode {
            continue;
        }
        if let Some(decoded) = name.to_string() {
            let trimmed = decoded.trim().to_string();
            if trimmed.is_empty() {
                continue;
            }
            if name.language_id == 0x0409 {
                return Some(trimmed);
            }
            if fallback.is_none() {
                fallback = Some(trimmed);
            }
        }
    }
    fallback
}

pub fn parse_font_display_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Font")
        .to_string();
    let Ok(bytes) = std::fs::read(path) else {
        return stem;
    };
    let Ok(face) = Face::parse(&bytes, 0) else {
        return stem;
    };
    extract_name_record(&face, name_id::FULL_NAME)
        .or_else(|| extract_name_record(&face, name_id::FAMILY))
        .unwrap_or(stem)
}

fn collect_font_files(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if recursive {
                collect_font_files(&path, true, out);
            }
        } else if is_font_file(&path) {
            out.push(path);
        }
    }
}

pub fn scan_fonts(cfg: &AppConfig, ctx: &PathContext, state: &SessionState) -> Vec<DiscoveredFont> {
    let mut paths = Vec::new();
    let mut seen_paths = HashSet::new();

    for raw_dir in &cfg.general.font_dirs {
        let resolved = resolve_value(raw_dir, true, ctx);
        if resolved.is_empty() {
            continue;
        }
        let dir = Path::new(&resolved);
        if !dir.is_dir() {
            continue;
        }
        let mut found = Vec::new();
        collect_font_files(dir, cfg.general.scan_fonts_recursive, &mut found);
        for p in found {
            let key = p.to_string_lossy().to_ascii_lowercase();
            if seen_paths.insert(key) {
                paths.push(p);
            }
        }
    }

    paths.sort();

    let installed_by_us: HashSet<String> = state
        .installed_fonts
        .iter()
        .map(|f| {
            Path::new(&f.dest_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
        })
        .collect();

    let u_dir = user_fonts_dir();
    let s_dir = system_fonts_dir();

    paths
        .into_iter()
        .map(|source_path| {
            let file_name = source_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("font.ttf")
                .to_string();
            let display_name = parse_font_display_name(&source_path);
            let reg_value_name = format!("{display_name} {}", font_type_suffix(&source_path));
            let size_bytes = std::fs::metadata(&source_path)
                .map(|m| m.len())
                .unwrap_or(0);

            let lower_name = file_name.to_ascii_lowercase();
            let status = if installed_by_us.contains(&lower_name) {
                FontStatus::InstalledByUs
            } else if u_dir.join(&file_name).exists() || s_dir.join(&file_name).exists() {
                FontStatus::AlreadyOnSystem
            } else {
                FontStatus::NotInstalled
            };

            DiscoveredFont {
                source_path,
                file_name,
                display_name,
                reg_value_name,
                size_bytes,
                status,
            }
        })
        .collect()
}

fn open_fonts_reg_key(create: bool) -> Result<HKEY, String> {
    let subkey = to_wide(FONTS_REG_SUBKEY);
    let mut hkey: HKEY = null_mut();
    let status = unsafe {
        if create {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut hkey,
                null_mut(),
            )
        } else {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        }
    };
    if status != 0 {
        Err(format!("打开用户字体注册表项失败 (错误码: {status})"))
    } else {
        Ok(hkey)
    }
}

fn write_font_reg(name: &str, dest_path: &str) -> Result<(), String> {
    let hkey = open_fonts_reg_key(true)?;
    let name_w = to_wide(name);
    let val_w = to_wide(dest_path);
    let status = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_SZ,
            val_w.as_ptr() as *const u8,
            (val_w.len() * 2) as u32,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if status != 0 {
        Err(format!("写入字体注册表值 {name} 失败 (错误码: {status})"))
    } else {
        Ok(())
    }
}

fn delete_font_reg(name: &str) -> Result<(), String> {
    let hkey = match open_fonts_reg_key(false) {
        Ok(k) => k,
        Err(_) => return Ok(()),
    };
    let name_w = to_wide(name);
    let status = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
    unsafe { RegCloseKey(hkey) };
    if status != 0 && status != ERROR_FILE_NOT_FOUND {
        Err(format!("删除字体注册表值 {name} 失败 (错误码: {status})"))
    } else {
        Ok(())
    }
}

pub fn broadcast_font_change() {
    let mut res: usize = 0;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_FONTCHANGE,
            0,
            0,
            SMTO_ABORTIFHUNG,
            3000,
            &mut res,
        );
    }
}

/// Copies fonts from removable drive into `%LOCALAPPDATA%\Microsoft\Windows\Fonts` so Windows GDI
/// never holds an open handle against the removable drive.
pub fn install_fonts(
    fonts: &[DiscoveredFont],
    state: &mut SessionState,
) -> Result<FontInstallReport, String> {
    let mut report = FontInstallReport::default();
    if fonts.is_empty() {
        return Ok(report);
    }

    let dest_dir = user_fonts_dir();
    std::fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("创建用户字体目录失败 ({}): {e}", dest_dir.display()))?;

    for font in fonts {
        if font.status == FontStatus::AlreadyOnSystem {
            report.skipped += 1;
            continue;
        }

        let dest_path = dest_dir.join(&font.file_name);
        let dest_str = dest_path.to_string_lossy().to_string();

        if let Err(e) = std::fs::copy(&font.source_path, &dest_path) {
            if !dest_path.exists() {
                report
                    .warnings
                    .push(format!("复制字体 {} 失败: {e}", font.file_name));
                continue;
            }
            // If file already exists and is locked by GDI, proceed to ensure it's registered.
        }

        if let Err(e) = write_font_reg(&font.reg_value_name, &dest_str) {
            report.warnings.push(e);
            continue;
        }

        let dest_w = to_wide(&dest_str);
        let added = unsafe { AddFontResourceW(dest_w.as_ptr()) };
        if added == 0 {
            report.warnings.push(format!(
                "AddFontResourceW 未返回新增计数: {}",
                font.file_name
            ));
        }

        let already_recorded = state
            .installed_fonts
            .iter()
            .any(|r| r.dest_path.eq_ignore_ascii_case(&dest_str));
        if !already_recorded {
            state.installed_fonts.push(InstalledFontRecord {
                display_name: font.display_name.clone(),
                reg_value_name: font.reg_value_name.clone(),
                dest_path: dest_str,
                source_file: font.source_path.to_string_lossy().to_string(),
            });
        }
        report.installed += 1;
    }

    if report.installed > 0 {
        broadcast_font_change();
        if let Err(e) = state.save() {
            report.warnings.push(format!("保存状态快照失败: {e}"));
        }
    }

    Ok(report)
}

pub fn uninstall_fonts(state: &mut SessionState) -> Result<FontUninstallReport, String> {
    let mut report = FontUninstallReport::default();
    let records = std::mem::take(&mut state.installed_fonts);
    if records.is_empty() {
        return Ok(report);
    }

    for rec in records {
        let dest_w = to_wide(&rec.dest_path);
        unsafe {
            RemoveFontResourceW(dest_w.as_ptr());
        }
        if let Err(e) = delete_font_reg(&rec.reg_value_name) {
            report.warnings.push(e);
        }

        let path = Path::new(&rec.dest_path);
        if path.exists() {
            let mut deleted = false;
            for attempt in 0..3 {
                match std::fs::remove_file(path) {
                    Ok(()) => {
                        deleted = true;
                        report.files_deleted += 1;
                        break;
                    }
                    Err(e) if attempt == 2 => {
                        report.warnings.push(format!(
                            "字体文件仍被运行中程序占用，稍后可手动删除 ({}): {e}",
                            rec.dest_path
                        ));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
            let _ = deleted;
        }
        report.uninstalled += 1;
    }

    broadcast_font_change();
    if state.is_clean() {
        state.remove_if_empty();
    } else if let Err(e) = state.save() {
        report.warnings.push(format!("更新状态快照失败: {e}"));
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_real_windows_font_if_present() {
        let candidate = Path::new(r"C:\Windows\Fonts\arial.ttf");
        if candidate.exists() {
            let name = parse_font_display_name(candidate);
            assert!(!name.is_empty());
            assert!(
                name.to_ascii_lowercase().contains("arial"),
                "Unexpected font name: {name}"
            );
        }
    }

    #[test]
    fn test_scan_temp_font_folder() {
        let dir = std::env::temp_dir().join(format!("rdc_font_test_{}", std::process::id()));
        let sub = dir.join("nested");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("dummy.ttf"), b"not-a-real-ttf").unwrap();
        std::fs::write(sub.join("other.otf"), b"not-a-real-otf").unwrap();
        std::fs::write(dir.join("ignore.txt"), b"txt").unwrap();

        let mut cfg = AppConfig::default();
        cfg.general.font_dirs = vec![dir.to_string_lossy().to_string()];
        cfg.general.scan_fonts_recursive = true;
        let ctx = PathContext::new("C:", dir.clone(), crate::config::ResolveRoot::Drive);
        let state = SessionState::default();

        let fonts = scan_fonts(&cfg, &ctx, &state);
        assert_eq!(fonts.len(), 2);
        assert!(fonts
            .iter()
            .any(|f| f.file_name == "dummy.ttf" && f.reg_value_name.ends_with("(TrueType)")));
        assert!(fonts
            .iter()
            .any(|f| f.file_name == "other.otf" && f.reg_value_name.ends_with("(OpenType)")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
