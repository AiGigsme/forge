use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::document::atomic_write;

/// Cumulative ghost-text counters, persisted so the default-on decision
/// can be made from recorded usage instead of a single session (0.22).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GhostMetrics {
    pub requests: u64,
    pub shown: u64,
    pub accepted: u64,
    pub dismissed: u64,
    pub stale: u64,
    pub last_latency_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSettings {
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub open_files: Vec<String>,
    #[serde(default)]
    pub active_file: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_true")]
    pub show_problems: bool,
    #[serde(default)]
    pub file_panel_width: Option<f32>,
    #[serde(default)]
    pub agent_panel_width: Option<f32>,
    #[serde(default)]
    pub problems_height: Option<f32>,
    #[serde(default)]
    pub completion_enabled: bool,
    #[serde(default)]
    pub completion_model: String,
    #[serde(default)]
    pub terminal_height: Option<f32>,
    /// Editor font size in points (Settings UI).
    #[serde(default)]
    pub editor_font_size: Option<f32>,
    /// Editor word wrap (default on when unset).
    #[serde(default)]
    pub word_wrap: Option<bool>,
    /// Theme preference: "dark" | "light" | "system".
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub ghost_metrics: Option<GhostMetrics>,
    /// Chat provider: "ollama" (default) | "openai". API keys are never
    /// stored here — they come from the environment at submit time.
    #[serde(default)]
    pub provider: Option<String>,
    /// Editor minimap visibility (default on when unset).
    #[serde(default)]
    pub minimap_enabled: Option<bool>,
    /// Split editor (second pane on the active document; default off).
    #[serde(default)]
    pub split_editor: Option<bool>,
    /// Explorer (left) panel visibility (default on when unset).
    #[serde(default)]
    pub show_file_panel: Option<bool>,
    /// Agent (right) panel visibility (default on when unset).
    #[serde(default)]
    pub show_agent_panel: Option<bool>,
}

fn default_true() -> bool {
    true
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            workspace: None,
            open_files: Vec::new(),
            active_file: None,
            model: String::new(),
            host: String::new(),
            show_problems: true,
            file_panel_width: None,
            agent_panel_width: None,
            problems_height: None,
            completion_enabled: false,
            completion_model: String::new(),
            terminal_height: None,
            editor_font_size: None,
            word_wrap: None,
            theme: None,
            ghost_metrics: None,
            provider: None,
            minimap_enabled: None,
            split_editor: None,
            show_file_panel: None,
            show_agent_panel: None,
        }
    }
}

impl SessionSettings {
    pub fn load() -> Option<Self> {
        Self::load_from(&Self::path()?)
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&Self::path().ok_or_else(|| "no session directory is available".to_owned())?)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create session directory: {error}"))?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|error| format!("failed to encode session: {error}"))?;
        atomic_write(path, &text).map_err(|error| error.to_string())
    }

    pub fn path() -> Option<PathBuf> {
        if let Some(root) = std::env::var_os("FORGE_DATA_DIR") {
            return Some(PathBuf::from(root).join("session.json"));
        }
        ProjectDirs::from("dev", "Forge", "Forge")
            .map(|directories| directories.data_local_dir().join("session.json"))
    }

    /// Workspace to open when neither an explicit argument nor a saved
    /// session provides one. The filesystem root is never a sane default
    /// workspace (a Finder/.app launch has cwd `/`, and walking `/` as a
    /// workspace is pathological), so fall back to the home directory in
    /// that case.
    pub fn fallback_workspace_dir(cwd: &Path, home: Option<&Path>) -> PathBuf {
        if cwd.parent().is_none() {
            if let Some(home) = home {
                if !home.as_os_str().is_empty() && home.parent().is_some() {
                    return home.to_path_buf();
                }
            }
        }
        cwd.to_path_buf()
    }

    pub fn matches_workspace(&self, workspace: &Path) -> bool {
        let Some(saved) = &self.workspace else {
            return false;
        };
        let (Ok(saved), Ok(current)) = (saved.canonicalize(), workspace.canonicalize()) else {
            return saved == workspace;
        };
        saved == current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_round_trips_and_matches_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().canonicalize().unwrap();
        let path = directory.path().join("session.json");
        let settings = SessionSettings {
            workspace: Some(workspace.clone()),
            open_files: vec!["src/main.rs".to_owned()],
            active_file: Some("src/main.rs".to_owned()),
            model: "qwen3:8b".to_owned(),
            host: "http://127.0.0.1:11434".to_owned(),
            show_problems: false,
            file_panel_width: Some(260.0),
            agent_panel_width: Some(420.0),
            problems_height: Some(190.0),
            completion_enabled: true,
            completion_model: "phi4-mini:latest".to_owned(),
            terminal_height: Some(260.0),
            editor_font_size: Some(16.5),
            word_wrap: Some(false),
            theme: Some("light".to_owned()),
            ghost_metrics: Some(GhostMetrics {
                requests: 10,
                shown: 4,
                accepted: 2,
                dismissed: 1,
                stale: 5,
                last_latency_ms: Some(320),
            }),
            provider: Some("openai".to_owned()),
            minimap_enabled: Some(false),
            split_editor: Some(true),
            show_file_panel: Some(false),
            show_agent_panel: Some(true),
        };
        settings.save_to(&path).unwrap();
        let loaded = SessionSettings::load_from(&path).unwrap();
        assert!(loaded.matches_workspace(&workspace));
        assert_eq!(loaded.model, "qwen3:8b");
        assert!(!loaded.show_problems);
        assert_eq!(loaded.file_panel_width, Some(260.0));
        assert!(loaded.completion_enabled);
        assert_eq!(loaded.completion_model, "phi4-mini:latest");
        assert_eq!(loaded.terminal_height, Some(260.0));
        assert_eq!(loaded.editor_font_size, Some(16.5));
        assert_eq!(loaded.word_wrap, Some(false));
        assert_eq!(loaded.theme.as_deref(), Some("light"));
        let ghost = loaded.ghost_metrics.unwrap();
        assert_eq!(
            (ghost.requests, ghost.shown, ghost.accepted, ghost.dismissed, ghost.stale),
            (10, 4, 2, 1, 5)
        );
        assert_eq!(ghost.last_latency_ms, Some(320));
        assert_eq!(loaded.provider.as_deref(), Some("openai"));
        assert_eq!(loaded.minimap_enabled, Some(false));
        assert_eq!(loaded.split_editor, Some(true));
        assert_eq!(loaded.show_file_panel, Some(false));
        assert_eq!(loaded.show_agent_panel, Some(true));
    }

    #[test]
    fn fallback_workspace_never_uses_filesystem_root() {
        let home = Path::new("/Users/tester");
        assert_eq!(
            SessionSettings::fallback_workspace_dir(Path::new("/"), Some(home)),
            home
        );
        assert_eq!(
            SessionSettings::fallback_workspace_dir(Path::new("/"), None),
            Path::new("/")
        );
        assert_eq!(
            SessionSettings::fallback_workspace_dir(Path::new("/"), Some(Path::new("/"))),
            Path::new("/")
        );
        assert_eq!(
            SessionSettings::fallback_workspace_dir(Path::new("/some/project"), Some(home)),
            Path::new("/some/project")
        );
    }
}
