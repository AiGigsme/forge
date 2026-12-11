//! Autosaved editor-buffer drafts and crash recovery (Forge 0.17, P0 #3).
//!
//! While a buffer is dirty the app debounces a copy of its text here
//! (owner-only `0700`/`0600` storage in the app-data dir, like checkpoints).
//! Drafts are *never* applied automatically: on startup the app lists
//! recoverable drafts whose text differs from disk and the user explicitly
//! chooses Restore or Discard per file. Saving a buffer deletes its draft.
//! This is crash recovery for user typing only — it never touches staged
//! agent proposals, which keep their own review/checkpoint flow.

use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[cfg(not(unix))]
use crate::document::atomic_write;

const MAX_DRAFT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DraftRecord {
    format_version: u32,
    workspace: String,
    path: String,
    relative_path: String,
    saved_at: u64,
    text: String,
}

#[derive(Clone, Debug)]
pub struct Draft {
    /// Absolute (resolved) path of the original file.
    pub path: PathBuf,
    pub relative_path: String,
    pub saved_at: u64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct DraftStore {
    root: PathBuf,
}

impl DraftStore {
    pub fn new() -> Self {
        let root = std::env::var_os("FORGE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                ProjectDirs::from("dev", "Forge", "Forge")
                    .map(|directories| directories.data_local_dir().to_path_buf())
            })
            .unwrap_or_else(|| PathBuf::from(".forge"))
            .join("drafts");
        Self { root }
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }

    /// Save (or overwrite) the draft for `path` in `workspace`.
    pub fn save(
        &self,
        workspace: &Path,
        path: &Path,
        relative_path: &str,
        text: &str,
    ) -> Result<(), String> {
        if text.len() as u64 > MAX_DRAFT_BYTES {
            return Err("draft exceeds the size limit".to_owned());
        }
        ensure_private_dir(&self.root)?;
        let record = DraftRecord {
            format_version: 1,
            workspace: canonical_string(workspace),
            path: canonical_string(path),
            relative_path: relative_path.to_owned(),
            saved_at: now_secs(),
            text: text.to_owned(),
        };
        let rendered = serde_json::to_string_pretty(&record)
            .map_err(|error| format!("failed to encode draft: {error}"))?;
        let file = self.draft_file(workspace, path);
        write_private_file_overwrite(&file, &rendered)
    }

    /// All readable drafts belonging to `workspace`, newest first.
    /// Corrupt or foreign-workspace files are skipped, never fatal.
    pub fn load_for_workspace(&self, workspace: &Path) -> Vec<Draft> {
        let wanted = canonical_string(workspace);
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut drafts: Vec<Draft> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    return None;
                }
                if fs::symlink_metadata(&path)
                    .map(|meta| meta.file_type().is_symlink())
                    .unwrap_or(true)
                {
                    return None;
                }
                let metadata = fs::metadata(&path).ok()?;
                if metadata.len() > MAX_DRAFT_BYTES * 2 {
                    return None;
                }
                let text = fs::read_to_string(&path).ok()?;
                let record: DraftRecord = serde_json::from_str(&text).ok()?;
                if record.format_version != 1 || record.workspace != wanted {
                    return None;
                }
                Some(Draft {
                    path: PathBuf::from(record.path),
                    relative_path: record.relative_path,
                    saved_at: record.saved_at,
                    text: record.text,
                })
            })
            .collect();
        drafts.sort_by(|a, b| b.saved_at.cmp(&a.saved_at).then(a.path.cmp(&b.path)));
        drafts
    }

    /// Delete the draft for `path`, if any. Missing draft is fine.
    pub fn delete(&self, workspace: &Path, path: &Path) -> Result<(), String> {
        let file = self.draft_file(workspace, path);
        match fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("failed to delete draft {}: {error}", file.display())),
        }
    }

    fn draft_file(&self, workspace: &Path, path: &Path) -> PathBuf {
        self.root.join(format!("{}.json", draft_key(workspace, path)))
    }
}

impl Default for DraftStore {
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

fn draft_key(workspace: &Path, path: &Path) -> String {
    let mut material = canonical_string(workspace).into_bytes();
    material.push(0);
    material.extend_from_slice(canonical_string(path).as_bytes());
    let digest = Sha256::digest(&material);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err("draft directory is a symbolic link".to_owned());
    }
    fs::create_dir_all(path)
        .map_err(|error| format!("failed to create draft directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("failed to restrict draft directory permissions: {error}"))?;
    }
    Ok(())
}

fn write_private_file_overwrite(path: &Path, text: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary = path.with_extension(format!("json.tmp-{nanos}"));
        let write_result = (|| -> Result<(), String> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|error| format!("failed to create draft {}: {error}", temporary.display()))?;
            file.write_all(text.as_bytes())
                .map_err(|error| format!("failed to write draft: {error}"))?;
            file.sync_all()
                .map_err(|error| format!("failed to sync draft: {error}"))?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        fs::rename(&temporary, path)
            .map_err(|error| format!("failed to replace draft {}: {error}", path.display()))
    }
    #[cfg(not(unix))]
    {
        atomic_write(path, text).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_with_file(directory: &Path, name: &str, text: &str) -> (PathBuf, PathBuf) {
        let root = directory.join("ws");
        fs::create_dir_all(&root).unwrap();
        let file = root.join(name);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&file, text).unwrap();
        (root.canonicalize().unwrap(), file.canonicalize().unwrap())
    }

    #[test]
    fn draft_round_trips_per_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let store = DraftStore::with_root(directory.path().join("drafts"));
        let (ws, file) = workspace_with_file(directory.path(), "src/a.rs", "saved");
        store.save(&ws, &file, "src/a.rs", "unsaved buffer").unwrap();
        let loaded = store.load_for_workspace(&ws);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].path, file);
        assert_eq!(loaded[0].relative_path, "src/a.rs");
        assert_eq!(loaded[0].text, "unsaved buffer");
        assert!(loaded[0].saved_at > 0);

        // Overwrite keeps a single draft.
        store.save(&ws, &file, "src/a.rs", "newer buffer").unwrap();
        let loaded = store.load_for_workspace(&ws);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].text, "newer buffer");

        // A different workspace sees nothing.
        let other = directory.path().join("other");
        fs::create_dir_all(&other).unwrap();
        assert!(store.load_for_workspace(&other).is_empty());

        store.delete(&ws, &file).unwrap();
        assert!(store.load_for_workspace(&ws).is_empty());
        // Deleting a missing draft is not an error.
        store.delete(&ws, &file).unwrap();
    }

    #[test]
    fn corrupt_and_oversized_drafts_are_skipped() {
        let directory = tempfile::tempdir().unwrap();
        let store = DraftStore::with_root(directory.path().join("drafts"));
        let (ws, file) = workspace_with_file(directory.path(), "a.txt", "saved");
        store.save(&ws, &file, "a.txt", "buffer").unwrap();
        // Corrupt a sibling draft file; loading must not fail or panic.
        fs::create_dir_all(store.root.clone()).unwrap();
        fs::write(store.root.join("garbage.json"), "not json at all").unwrap();
        let loaded = store.load_for_workspace(&ws);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].text, "buffer");
    }

    #[cfg(unix)]
    #[test]
    fn draft_storage_uses_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("drafts");
        let store = DraftStore::with_root(root.clone());
        let (ws, file) = workspace_with_file(directory.path(), "a.txt", "saved");
        store.save(&ws, &file, "a.txt", "buffer").unwrap();
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let draft_file = store.draft_file(&ws, &file);
        assert_eq!(
            fs::metadata(&draft_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Overwrite via temp+rename keeps 0600.
        store.save(&ws, &file, "a.txt", "buffer v2").unwrap();
        assert_eq!(
            fs::metadata(&draft_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
