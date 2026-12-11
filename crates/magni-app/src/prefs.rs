use crate::i18n::Locale;
use crate::theme::ThemeMode;
use magni_core::{McpConfig, mcp_config_path};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub fn load_mcp_config(data_dir: &Path) -> McpConfig {
    fs::read(mcp_config_path(data_dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_mcp_config(cfg: &McpConfig, data_dir: &Path) -> Result<(), String> {
    let path = mcp_config_path(data_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed creating dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| format!("serialize mcp.json: {e}"))?;
    fs::write(&tmp, bytes).map_err(|e| format!("write mcp.json: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("commit mcp.json: {e}"))?;
    Ok(())
}

const PREFS_FILE_NAME: &str = "ui_prefs.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct UiPrefs {
    #[serde(default)]
    pub theme: Option<ThemeMode>,
    #[serde(default)]
    pub locale: Option<Locale>,
    /// Which app opens Markdown hits: MyMD (default when installed) or the OS default.
    #[serde(default)]
    pub markdown_opener: Option<MarkdownOpener>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MarkdownOpener {
    Mymd,
    System,
}

impl UiPrefs {
    pub fn path_for(data_dir: &Path) -> PathBuf {
        data_dir.join(PREFS_FILE_NAME)
    }

    pub fn load(data_dir: &Path) -> Self {
        let path = Self::path_for(data_dir);
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) {
        if let Err(err) = fs::create_dir_all(data_dir) {
            tracing::warn!("failed creating prefs dir {}: {err}", data_dir.display());
            return;
        }
        let path = Self::path_for(data_dir);
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                if let Err(err) = fs::write(&path, json) {
                    tracing::warn!("failed saving UI prefs {}: {err}", path.display());
                }
            }
            Err(err) => {
                tracing::warn!("failed serializing UI prefs: {err}");
            }
        }
    }

    pub fn effective_theme(&self, cli_override: Option<ThemeMode>) -> ThemeMode {
        cli_override.or(self.theme).unwrap_or(ThemeMode::Dark)
    }

    pub fn effective_locale(&self, cli_override: Option<Locale>) -> Locale {
        cli_override
            .or(self.locale)
            .unwrap_or_else(Locale::detect_system)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_prefs_and_cli_override() {
        let dir = std::env::temp_dir().join(format!(
            "mymagni-prefs-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);

        let prefs = UiPrefs {
            theme: Some(ThemeMode::Light),
            locale: Some(Locale::ZhTw),
            markdown_opener: Some(MarkdownOpener::System),
        };
        prefs.save(&dir);

        let loaded = UiPrefs::load(&dir);
        assert_eq!(loaded, prefs);
        assert_eq!(loaded.effective_theme(None), ThemeMode::Light);
        assert_eq!(loaded.effective_theme(Some(ThemeMode::Dark)), ThemeMode::Dark);
        assert_eq!(loaded.effective_locale(None), Locale::ZhTw);
        assert_eq!(loaded.effective_locale(Some(Locale::En)), Locale::En);

        let _ = fs::remove_dir_all(&dir);
    }
}
