use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResolveRoot {
    #[default]
    Drive,
    ExeDir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PathInsertMode {
    #[default]
    Prepend,
    Append,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub resolve_root: ResolveRoot,
    pub auto_apply_on_start: bool,
    pub cleanup_on_eject: bool,
    pub minimize_to_tray: bool,
    pub font_dirs: Vec<String>,
    pub scan_fonts_recursive: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            resolve_root: ResolveRoot::Drive,
            auto_apply_on_start: false,
            cleanup_on_eject: true,
            minimize_to_tray: true,
            font_dirs: vec!["fonts".to_string()],
            scan_fonts_recursive: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PathEntry {
    pub path: String,
    pub mode: PathInsertMode,
    pub enabled: bool,
    pub note: String,
}

impl Default for PathEntry {
    fn default() -> Self {
        Self {
            path: String::new(),
            mode: PathInsertMode::Prepend,
            enabled: true,
            note: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvVarEntry {
    pub key: String,
    pub value: String,
    pub is_path: bool,
    pub enabled: bool,
    pub note: String,
}

impl Default for EnvVarEntry {
    fn default() -> Self {
        Self {
            key: String::new(),
            value: String::new(),
            is_path: true,
            enabled: true,
            note: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub path_entries: Vec<PathEntry>,
    pub env_vars: Vec<EnvVarEntry>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            path_entries: vec![
                PathEntry {
                    path: r"sdk\go\bin".to_string(),
                    mode: PathInsertMode::Prepend,
                    enabled: false,
                    note: "示例：Go 编译器（按需启用）".to_string(),
                },
                PathEntry {
                    path: r"sdk\rust\cargo\bin".to_string(),
                    mode: PathInsertMode::Prepend,
                    enabled: false,
                    note: "示例：Rust Cargo bin".to_string(),
                },
                PathEntry {
                    path: r"sdk\node".to_string(),
                    mode: PathInsertMode::Prepend,
                    enabled: false,
                    note: "示例：Node.js".to_string(),
                },
                PathEntry {
                    path: r"tools\bin".to_string(),
                    mode: PathInsertMode::Prepend,
                    enabled: false,
                    note: "示例：常用便携工具".to_string(),
                },
            ],
            env_vars: vec![
                EnvVarEntry {
                    key: "GOROOT".to_string(),
                    value: r"${DRIVE}\sdk\go".to_string(),
                    is_path: true,
                    enabled: false,
                    note: "示例：Go 安装目录".to_string(),
                },
                EnvVarEntry {
                    key: "GOPATH".to_string(),
                    value: r"${DRIVE}\sdk\gopath".to_string(),
                    is_path: true,
                    enabled: false,
                    note: "示例：Go 工作区".to_string(),
                },
                EnvVarEntry {
                    key: "CARGO_HOME".to_string(),
                    value: r"${DRIVE}\sdk\rust\cargo".to_string(),
                    is_path: true,
                    enabled: false,
                    note: "示例：Cargo 目录".to_string(),
                },
                EnvVarEntry {
                    key: "RUSTUP_HOME".to_string(),
                    value: r"${DRIVE}\sdk\rust\rustup".to_string(),
                    is_path: true,
                    enabled: false,
                    note: "示例：Rustup 目录".to_string(),
                },
            ],
        }
    }
}

#[derive(Debug, Clone)]
pub struct PathContext {
    /// Uppercase drive letter with colon, e.g. `"E:"`
    pub drive: String,
    /// Drive root with trailing backslash, e.g. `"E:\\"`
    pub drive_root: String,
    /// Base directory (typically the exe's directory), e.g. `"E:\\tools\\rdc"`
    pub base_dir: PathBuf,
    pub resolve_root: ResolveRoot,
}

impl PathContext {
    pub fn new(drive_letter: &str, base_dir: PathBuf, resolve_root: ResolveRoot) -> Self {
        let drive = crate::drive::normalize_drive_letter(drive_letter)
            .unwrap_or_else(|| drive_letter.to_uppercase());
        let drive_root = format!(r"{}\", drive);
        Self {
            drive,
            drive_root,
            base_dir,
            resolve_root,
        }
    }
}

fn is_windows_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with(r"\\")
}

fn normalize_lexical(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut prefix = String::new();
    let mut has_root = false;

    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                prefix = p.as_os_str().to_string_lossy().to_string();
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(n) => {
                parts.push(n.to_string_lossy().to_string());
            }
        }
    }

    let mut out = prefix;
    if has_root {
        out.push('\\');
    }
    out.push_str(&parts.join("\\"));
    out
}

/// Resolve placeholders (`${DRIVE}`, `${DRIVE_ROOT}`, `${BASE}`) and relative paths dynamically.
pub fn resolve_value(raw: &str, is_path: bool, ctx: &PathContext) -> String {
    let base_trimmed = ctx
        .base_dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_string();

    let replaced = raw
        .trim()
        .replace("${DRIVE_ROOT}", &ctx.drive_root)
        .replace("${DRIVE}", &ctx.drive)
        .replace("${BASE}", &base_trimmed);

    if !is_path {
        return replaced;
    }

    if replaced.is_empty() {
        return String::new();
    }

    let win_slashes = replaced.replace('/', "\\");
    if is_windows_absolute(&win_slashes) {
        return normalize_lexical(Path::new(&win_slashes));
    }

    if let Some(rest) = win_slashes.strip_prefix('\\') {
        let joined = format!(r"{}\{}", ctx.drive, rest);
        return normalize_lexical(Path::new(&joined));
    }

    if win_slashes.starts_with(r".\")
        || win_slashes.starts_with(r"..\")
        || win_slashes == "."
        || win_slashes == ".."
    {
        let joined = ctx.base_dir.join(&win_slashes);
        return normalize_lexical(&joined);
    }

    let root = match ctx.resolve_root {
        ResolveRoot::Drive => PathBuf::from(&ctx.drive_root),
        ResolveRoot::ExeDir => ctx.base_dir.clone(),
    };
    let joined = root.join(&win_slashes);
    normalize_lexical(&joined)
}

pub fn default_config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("rdc.toml")))
        .unwrap_or_else(|| PathBuf::from("rdc.toml"))
}

const DEFAULT_TOML_HEADER: &str = r#"# 移动存储控制器配置文件 (rdc.toml)
# 支持占位符：
#   ${DRIVE}       -> 当前盘符（例如 E:）
#   ${DRIVE_ROOT}  -> 当前盘符根目录（例如 E:\）
#   ${BASE}        -> 本程序所在目录（例如 E:\tools\rdc）
# 相对路径规则：
#   \sdk\go        -> 始终相对于盘符根目录 (E:\sdk\go)
#   ./bin 或 ../x  -> 始终相对于程序所在目录
#   sdk\go\bin     -> 根据 resolve_root ("drive" 或 "exe_dir") 解析

"#;

pub fn load_or_create_default(path: &Path) -> Result<(AppConfig, bool), String> {
    if !path.exists() {
        let cfg = AppConfig::default();
        if let Err(_e) = save_config(path, &cfg) {
            // Do not fail startup if running from a read-only directory.
            return Ok((cfg, false));
        }
        return Ok((cfg, true));
    }

    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取配置文件失败 ({}): {e}", path.display()))?;
    let cfg: AppConfig =
        toml::from_str(&text).map_err(|e| format!("解析配置文件失败 ({}): {e}", path.display()))?;
    Ok((cfg, false))
}

pub fn save_config(path: &Path, cfg: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
        }
    }
    let body = toml::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败: {e}"))?;
    let full = format!("{DEFAULT_TOML_HEADER}{body}");
    std::fs::write(path, full)
        .map_err(|e| format!("写入配置文件失败 ({}): {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(root: ResolveRoot) -> PathContext {
        PathContext::new("E:", PathBuf::from(r"E:\apps\rdc"), root)
    }

    #[test]
    fn test_placeholder_expansion() {
        let ctx = test_ctx(ResolveRoot::Drive);
        assert_eq!(resolve_value(r"${DRIVE}\sdk\go", true, &ctx), r"E:\sdk\go");
        assert_eq!(resolve_value(r"${DRIVE_ROOT}rust", true, &ctx), r"E:\rust");
        assert_eq!(
            resolve_value(r"${BASE}\fonts", true, &ctx),
            r"E:\apps\rdc\fonts"
        );
    }

    #[test]
    fn test_relative_path_rules() {
        let ctx_drive = test_ctx(ResolveRoot::Drive);
        assert_eq!(
            resolve_value(r"sdk\go\bin", true, &ctx_drive),
            r"E:\sdk\go\bin"
        );
        assert_eq!(
            resolve_value(r"\tools\bin", true, &ctx_drive),
            r"E:\tools\bin"
        );
        assert_eq!(
            resolve_value(r"./fonts", true, &ctx_drive),
            r"E:\apps\rdc\fonts"
        );
        assert_eq!(
            resolve_value(r"../shared/bin", true, &ctx_drive),
            r"E:\apps\shared\bin"
        );

        let ctx_exe = test_ctx(ResolveRoot::ExeDir);
        assert_eq!(
            resolve_value(r"sdk/go/bin", true, &ctx_exe),
            r"E:\apps\rdc\sdk\go\bin"
        );
        assert_eq!(resolve_value(r"/root/bin", true, &ctx_exe), r"E:\root\bin");
    }

    #[test]
    fn test_non_path_preserved() {
        let ctx = test_ctx(ResolveRoot::Drive);
        assert_eq!(
            resolve_value("https://proxy.golang.org,direct", false, &ctx),
            "https://proxy.golang.org,direct"
        );
        assert_eq!(resolve_value("drive=${DRIVE}", false, &ctx), "drive=E:");
    }

    #[test]
    fn test_toml_roundtrip() {
        let cfg = AppConfig::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.general.font_dirs, cfg.general.font_dirs);
        assert_eq!(parsed.path_entries.len(), cfg.path_entries.len());
        assert_eq!(parsed.env_vars.len(), cfg.env_vars.len());
    }
}
