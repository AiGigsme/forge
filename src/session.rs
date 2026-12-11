use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::document::atomic_write;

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
        if cwd == Path::new("/") {
            if let Some(home) = home {
                if !home.as_os_str().is_empty() && home != Path::new("/") {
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
