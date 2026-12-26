use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginalRegValue {
    pub reg_type: u32,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFontRecord {
    pub display_name: String,
    pub reg_value_name: String,
    pub dest_path: String,
    pub source_file: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionState {
    pub drive_letter: String,
    pub volume_serial: u32,
    pub env_applied: bool,
    /// Original value before first injection; `None` means the variable did not exist.
    pub original_vars: BTreeMap<String, Option<OriginalRegValue>>,
    /// Exact resolved PATH entries we injected into HKCU\Environment\Path.
    pub injected_path_entries: Vec<String>,
    pub original_path_existed: bool,
    pub installed_fonts: Vec<InstalledFontRecord>,
}

impl SessionState {
    pub fn state_dir() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("removable-drive-control")
    }

    pub fn file_path(volume_serial: u32) -> PathBuf {
        Self::state_dir().join(format!("session_{volume_serial:08X}.json"))
    }

    pub fn is_clean(&self) -> bool {
        self.original_vars.is_empty()
            && self.injected_path_entries.is_empty()
            && self.installed_fonts.is_empty()
    }

    pub fn has_env_changes(&self) -> bool {
        !self.original_vars.is_empty() || !self.injected_path_entries.is_empty()
    }

    pub fn load_from(path: &std::path::Path, volume_serial: u32) -> Self {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(state) = serde_json::from_str::<SessionState>(&text) {
                return state;
            }
        }
        SessionState {
            volume_serial,
            ..Default::default()
        }
    }

    pub fn load(volume_serial: u32) -> Self {
        let path = Self::file_path(volume_serial);
        Self::load_from(&path, volume_serial)
    }

    pub fn save_to(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建状态目录失败: {e}"))?;
        }
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("序列化会话状态失败: {e}"))?;
        std::fs::write(path, json).map_err(|e| format!("保存会话状态失败: {e}"))?;
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::file_path(self.volume_serial);
        self.save_to(&path)
    }

    pub fn remove_if_empty_at(&self, path: &std::path::Path) {
        if self.is_clean() {
            let _ = std::fs::remove_file(path);
            if let Some(parent) = path.parent() {
                // Only succeeds if directory is empty.
                let _ = std::fs::remove_dir(parent);
            }
        }
    }

    pub fn remove_if_empty(&self) {
        let path = Self::file_path(self.volume_serial);
        self.remove_if_empty_at(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_state_save_load_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("rdc_state_test_{}", std::process::id()));
        let file = dir.join("session_AABBCCDD.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut state = SessionState {
            drive_letter: "E:".to_string(),
            volume_serial: 0xAABBCCDD,
            env_applied: true,
            ..Default::default()
        };
        state
            .original_vars
            .entry("GOROOT".to_string())
            .or_insert(Some(OriginalRegValue {
                reg_type: 1,
                data: r"C:\Go".to_string(),
            }));
        // Simulate double apply: must preserve original snapshot.
        state
            .original_vars
            .entry("GOROOT".to_string())
            .or_insert(Some(OriginalRegValue {
                reg_type: 1,
                data: r"E:\sdk\go".to_string(),
            }));

        state.save_to(&file).unwrap();
        let loaded = SessionState::load_from(&file, 0xAABBCCDD);
        assert_eq!(
            loaded
                .original_vars
                .get("GOROOT")
                .unwrap()
                .as_ref()
                .unwrap()
                .data,
            r"C:\Go"
        );

        let mut cleared = loaded;
        cleared.original_vars.clear();
        cleared.remove_if_empty_at(&file);
        assert!(!file.exists(), "Empty session file should be deleted");
        assert!(!dir.exists(), "Empty session directory should be deleted");
    }
}
