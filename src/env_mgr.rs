use std::collections::HashSet;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

use crate::config::{resolve_value, AppConfig, PathContext, PathInsertMode};
use crate::drive::{from_wide_null, to_wide};
use crate::state::{OriginalRegValue, SessionState};

const ENV_SUBKEY: &str = "Environment";

#[derive(Debug, Clone, Default)]
pub struct EnvApplyReport {
    pub vars_set: usize,
    pub path_added: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EnvRestoreReport {
    pub vars_restored: usize,
    pub vars_deleted: usize,
    pub path_removed: usize,
    pub warnings: Vec<String>,
}

fn open_env_key(access: u32, create: bool) -> Result<HKEY, String> {
    let subkey = to_wide(ENV_SUBKEY);
    let mut hkey: HKEY = null_mut();
    let status = unsafe {
        if create {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                access,
                null(),
                &mut hkey,
                null_mut(),
            )
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, access, &mut hkey)
        }
    };
    if status != 0 {
        Err(format!(
            "打开 HKCU\\Environment 注册表项失败 (错误码: {status})"
        ))
    } else {
        Ok(hkey)
    }
}

pub fn read_hkcu_env(name: &str) -> Result<Option<(u32, String)>, String> {
    let hkey = open_env_key(KEY_QUERY_VALUE, false)?;
    let name_w = to_wide(name);
    let mut reg_type: REG_VALUE_TYPE = 0;
    let mut data_len: u32 = 0;

    let status = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            null(),
            &mut reg_type,
            null_mut(),
            &mut data_len,
        )
    };

    if status == ERROR_FILE_NOT_FOUND {
        unsafe { RegCloseKey(hkey) };
        return Ok(None);
    }
    if status != 0 && status != ERROR_MORE_DATA {
        unsafe { RegCloseKey(hkey) };
        return Err(format!("读取环境变量 {name} 失败 (错误码: {status})"));
    }

    let u16_len = (data_len as usize).div_ceil(2).max(1);
    let mut buf = vec![0u16; u16_len];
    let mut actual_len = (buf.len() * 2) as u32;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            null(),
            &mut reg_type,
            buf.as_mut_ptr() as *mut u8,
            &mut actual_len,
        )
    };
    unsafe { RegCloseKey(hkey) };

    if status != 0 {
        return Err(format!("读取环境变量 {name} 数据失败 (错误码: {status})"));
    }
    Ok(Some((reg_type, from_wide_null(&buf))))
}

pub fn write_hkcu_env(name: &str, reg_type: u32, value: &str) -> Result<(), String> {
    let hkey = open_env_key(KEY_SET_VALUE, true)?;
    let name_w = to_wide(name);
    let val_w = to_wide(value);
    let byte_len = (val_w.len() * 2) as u32;

    let status = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            reg_type,
            val_w.as_ptr() as *const u8,
            byte_len,
        )
    };
    unsafe { RegCloseKey(hkey) };

    if status != 0 {
        Err(format!("写入环境变量 {name} 失败 (错误码: {status})"))
    } else {
        Ok(())
    }
}

pub fn delete_hkcu_env(name: &str) -> Result<(), String> {
    let hkey = match open_env_key(KEY_SET_VALUE, false) {
        Ok(k) => k,
        Err(_) => return Ok(()),
    };
    let name_w = to_wide(name);
    let status = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
    unsafe { RegCloseKey(hkey) };

    if status != 0 && status != ERROR_FILE_NOT_FOUND {
        Err(format!("删除环境变量 {name} 失败 (错误码: {status})"))
    } else {
        Ok(())
    }
}

pub fn broadcast_env_change() {
    let env_w = to_wide("Environment");
    let mut result: usize = 0;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            env_w.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            3000,
            &mut result,
        );
    }
}

fn norm_path_key(entry: &str) -> String {
    let trimmed = entry.trim().replace('/', "\\");
    let without_trailing = trimmed.trim_end_matches('\\');
    if without_trailing.len() == 2 && without_trailing.ends_with(':') {
        format!("{}\\", without_trailing).to_ascii_lowercase()
    } else {
        without_trailing.to_ascii_lowercase()
    }
}

/// Pure function: merge prepend/append entries into `current` PATH string with case-insensitive deduplication.
/// Returns `(new_path_string, actually_added_entries)`.
pub fn merge_path(current: &str, prepend: &[String], append: &[String]) -> (String, Vec<String>) {
    let existing: Vec<String> = current
        .split(';')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();

    let mut seen: HashSet<String> = existing.iter().map(|s| norm_path_key(s)).collect();
    let mut actually_added: Vec<String> = Vec::new();
    let mut front: Vec<String> = Vec::new();
    let mut back: Vec<String> = Vec::new();

    for entry in prepend {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = norm_path_key(trimmed);
        if seen.insert(key) {
            front.push(trimmed.to_string());
            actually_added.push(trimmed.to_string());
        }
    }

    for entry in append {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = norm_path_key(trimmed);
        if seen.insert(key) {
            back.push(trimmed.to_string());
            actually_added.push(trimmed.to_string());
        }
    }

    let mut result = Vec::with_capacity(front.len() + existing.len() + back.len());
    result.extend(front);
    result.extend(existing);
    result.extend(back);

    (result.join(";"), actually_added)
}

/// Pure function: remove only entries matching `to_remove` (case-insensitive, ignoring trailing `\`).
pub fn strip_path_entries(current: &str, to_remove: &[String]) -> String {
    let remove_keys: HashSet<String> = to_remove
        .iter()
        .map(|s| norm_path_key(s))
        .filter(|k| !k.is_empty())
        .collect();

    current
        .split(';')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !remove_keys.contains(&norm_path_key(s)))
        .collect::<Vec<_>>()
        .join(";")
}

pub fn apply_env(
    cfg: &AppConfig,
    ctx: &PathContext,
    state: &mut SessionState,
) -> Result<EnvApplyReport, String> {
    let mut report = EnvApplyReport::default();
    state.drive_letter = ctx.drive.clone();

    // 1. Custom environment variables
    for var in &cfg.env_vars {
        if !var.enabled {
            continue;
        }
        let key = var.key.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("PATH") {
            continue;
        }

        if !state.original_vars.contains_key(key) {
            let existing = read_hkcu_env(key)?;
            let orig = existing.map(|(reg_type, data)| OriginalRegValue { reg_type, data });
            state.original_vars.insert(key.to_string(), orig);
        }

        let resolved = resolve_value(&var.value, var.is_path, ctx);
        let reg_type = if resolved.contains('%') {
            REG_EXPAND_SZ
        } else {
            REG_SZ
        };
        write_hkcu_env(key, reg_type, &resolved)?;
        report.vars_set += 1;
    }

    // 2. PATH entries
    let mut prepend = Vec::new();
    let mut append = Vec::new();
    for entry in &cfg.path_entries {
        if !entry.enabled {
            continue;
        }
        let resolved = resolve_value(&entry.path, true, ctx);
        if resolved.is_empty() {
            continue;
        }
        if !std::path::Path::new(&resolved).exists() {
            report
                .warnings
                .push(format!("PATH 目录当前不存在（仍已注入）: {resolved}"));
        }
        match entry.mode {
            PathInsertMode::Prepend => prepend.push(resolved),
            PathInsertMode::Append => append.push(resolved),
        }
    }

    if !prepend.is_empty() || !append.is_empty() {
        let existing_path = read_hkcu_env("Path")?;
        if state.injected_path_entries.is_empty() {
            state.original_path_existed = existing_path.is_some();
        }
        let (reg_type, current_val) = match existing_path {
            Some((rt, data)) => (
                if rt == REG_SZ || rt == REG_EXPAND_SZ {
                    rt
                } else {
                    REG_EXPAND_SZ
                },
                data,
            ),
            None => (REG_EXPAND_SZ, String::new()),
        };

        let (merged, added) = merge_path(&current_val, &prepend, &append);
        if !added.is_empty() {
            write_hkcu_env("Path", reg_type, &merged)?;
            for a in &added {
                let key = norm_path_key(a);
                if !state
                    .injected_path_entries
                    .iter()
                    .any(|x| norm_path_key(x) == key)
                {
                    state.injected_path_entries.push(a.clone());
                }
            }
            report.path_added = added;
        }
    }

    state.env_applied = state.has_env_changes();
    if let Err(e) = state.save() {
        report.warnings.push(format!("保存状态快照失败: {e}"));
    }
    broadcast_env_change();
    Ok(report)
}

pub fn restore_env(state: &mut SessionState) -> Result<EnvRestoreReport, String> {
    let mut report = EnvRestoreReport::default();

    // 1. Restore or delete custom variables
    let vars = std::mem::take(&mut state.original_vars);
    for (key, orig) in vars {
        match orig {
            Some(prev) => {
                if let Err(e) = write_hkcu_env(&key, prev.reg_type, &prev.data) {
                    report.warnings.push(e);
                } else {
                    report.vars_restored += 1;
                }
            }
            None => {
                if let Err(e) = delete_hkcu_env(&key) {
                    report.warnings.push(e);
                } else {
                    report.vars_deleted += 1;
                }
            }
        }
    }

    // 2. Strip only injected PATH entries
    let injected = std::mem::take(&mut state.injected_path_entries);
    if !injected.is_empty() {
        match read_hkcu_env("Path") {
            Ok(Some((reg_type, current))) => {
                let stripped = strip_path_entries(&current, &injected);
                let orig_count = current.split(';').filter(|s| !s.trim().is_empty()).count();
                let new_count = stripped.split(';').filter(|s| !s.trim().is_empty()).count();
                report.path_removed = orig_count.saturating_sub(new_count);

                if stripped.is_empty() && !state.original_path_existed {
                    if let Err(e) = delete_hkcu_env("Path") {
                        report.warnings.push(e);
                    }
                } else if let Err(e) = write_hkcu_env("Path", reg_type, &stripped) {
                    report.warnings.push(e);
                }
            }
            Ok(None) => {}
            Err(e) => report.warnings.push(e),
        }
    }

    state.env_applied = false;
    state.original_path_existed = false;
    if state.is_clean() {
        state.remove_if_empty();
    } else if let Err(e) = state.save() {
        report.warnings.push(format!("更新状态快照失败: {e}"));
    }

    broadcast_env_change();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_path_dedup_and_order() {
        let current = r"C:\Windows\System32;E:\tools\bin\;%USERPROFILE%\bin";
        let prepend = vec![
            r"E:\sdk\go\bin".to_string(),
            r"e:\tools\bin".to_string(), // duplicate (case + trailing slash)
        ];
        let append = vec![
            r"E:\sdk\node".to_string(),
            r"E:\sdk\go\bin\".to_string(), // duplicate of prepend
        ];

        let (merged, added) = merge_path(current, &prepend, &append);
        assert_eq!(
            merged,
            r"E:\sdk\go\bin;C:\Windows\System32;E:\tools\bin\;%USERPROFILE%\bin;E:\sdk\node"
        );
        assert_eq!(
            added,
            vec![r"E:\sdk\go\bin".to_string(), r"E:\sdk\node".to_string()]
        );
    }

    #[test]
    fn test_strip_path_preserves_third_party() {
        let current = r"E:\sdk\go\bin;C:\ThirdParty\bin;E:\tools\bin\;E:\sdk\node";
        let to_remove = vec![r"e:\sdk\go\bin\".to_string(), r"E:\SDK\NODE".to_string()];
        let stripped = strip_path_entries(current, &to_remove);
        assert_eq!(stripped, r"C:\ThirdParty\bin;E:\tools\bin\");
    }
}
