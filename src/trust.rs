//! Workspace trust store (Forge 0.19, P0 #6).
//!
//! Opening a workspace must not, by itself, execute repository-controlled
//! code. rust-analyzer can run build scripts and proc macros found in a
//! Rust workspace, and semantic indexing reads (and embeds) workspace
//! files. Until the user explicitly trusts a workspace, Forge therefore
//! runs in *restricted mode*: no LSP server is started and the agent's
//! `search_codebase` indexing tool is refused. Editing, exact search,
//! file operations, the user-run terminal, and the Git panel (all explicit
//! user actions) remain available.
//!
//! Trust is per canonical workspace path, persisted in the app-data
//! directory (`trust.json`, owner-only), and revocable from the Setup
//! view. A missing/corrupt store means "trust nothing" — fail closed.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

#[cfg(not(unix))]
use crate::document::atomic_write;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TrustRecord {
    /// Canonical absolute paths the user has trusted.
    trusted: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct TrustStore {
    file: PathBuf,
}

impl TrustStore {
    pub fn new() -> Self {
        let file = std::env::var_os("FORGE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                ProjectDirs::from("dev", "Forge", "Forge")
                    .map(|directories| directories.data_local_dir().to_path_buf())
            })
            .unwrap_or_else(|| PathBuf::from(".forge"))
            .join("trust.json");
        Self { file }
    }

    pub fn with_file(file: PathBuf) -> Self {
        Self { file }
    }

    fn load(&self) -> Vec<String> {
        let Ok(text) = fs::read_to_string(&self.file) else {
            return Vec::new();
        };
        match serde_json::from_str::<TrustRecord>(&text) {
            Ok(record) => record.trusted,
            Err(_) => Vec::new(),
        }
    }

    fn save(&self, trusted: &[String]) -> Result<(), String> {
        let record = TrustRecord {
            trusted: trusted.to_vec(),
        };
        let rendered = serde_json::to_string_pretty(&record)
            .map_err(|error| format!("failed to encode trust record: {error}"))?;
        if let Some(parent) = self.file.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create trust directory: {error}"))?;
        }
        write_owner_only(&self.file, &rendered)
    }

    pub fn is_trusted(&self, workspace: &Path) -> bool {
        let wanted = canonical_string(workspace);
        self.load().iter().any(|path| path == &wanted)
    }

    /// All trusted workspace paths (canonical strings), sorted.
    pub fn list(&self) -> Vec<String> {
        let mut trusted = self.load();
        trusted.sort();
        trusted.dedup();
        trusted
    }

    pub fn trust(&self, workspace: &Path) -> Result<(), String> {
        let mut trusted = self.load();
        let canonical = canonical_string(workspace);
        if !trusted.iter().any(|path| path == &canonical) {
            trusted.push(canonical);
        }
        trusted.sort();
        self.save(&trusted)
    }

    pub fn revoke(&self, workspace: &Path) -> Result<(), String> {
        let canonical = canonical_string(workspace);
        let trusted: Vec<String> = self
            .load()
            .into_iter()
            .filter(|path| path != &canonical)
            .collect();
        self.save(&trusted)
    }
}

impl Default for TrustStore {
    fn default() -> Self {
        Self::new()
    }
}

fn canonical_string(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn write_owner_only(path: &Path, text: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|error| format!("failed to write trust record {}: {error}", path.display()))
    }
    #[cfg(not(unix))]
    {
        atomic_write(path, text).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in(directory: &Path) -> TrustStore {
        TrustStore::with_file(directory.join("trust.json"))
    }

    #[test]
    fn trust_round_trips_and_revokes() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("ws");
        fs::create_dir(&workspace).unwrap();
        let canonical = workspace.canonicalize().unwrap();
        let store = store_in(directory.path());

        // Unknown workspaces are untrusted (fail closed), even with no file.
        assert!(!store.is_trusted(&canonical));
        assert!(store.list().is_empty());

        store.trust(&canonical).unwrap();
        assert!(store.is_trusted(&canonical));
        // Non-canonical spellings of the same directory match (macOS /tmp
        // symlink spellings canonicalize identically).
        assert!(store.is_trusted(&workspace));
        assert_eq!(store.list(), vec![canonical.to_string_lossy().into_owned()]);

        // Trusting twice does not duplicate.
        store.trust(&canonical).unwrap();
        assert_eq!(store.list().len(), 1);

        store.revoke(&canonical).unwrap();
        assert!(!store.is_trusted(&canonical));
        // Revoking again is not an error.
        store.revoke(&canonical).unwrap();
    }

    #[test]
    fn corrupt_store_means_trust_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("trust.json");
        fs::write(&file, "{not json").unwrap();
        let store = store_in(directory.path());
        assert!(store.list().is_empty());
        assert!(!store.is_trusted(directory.path()));
        // And it can be overwritten with a valid record afterwards.
        let workspace = directory.path().canonicalize().unwrap();
        store.trust(&workspace).unwrap();
        assert!(store.is_trusted(&workspace));
    }

    #[cfg(unix)]
    #[test]
    fn trust_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let store = store_in(directory.path());
        let workspace = directory.path().canonicalize().unwrap();
        store.trust(&workspace).unwrap();
        let mode = fs::metadata(directory.path().join("trust.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
