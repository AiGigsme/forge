use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    proposal::{EditBatch, EditProposal},
    workspace::Workspace,
};

#[cfg(not(unix))]
use crate::document::atomic_write;

const MANIFEST_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckpointFile {
    pub relative_path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkpoint {
    pub format_version: u32,
    pub id: String,
    pub workspace: PathBuf,
    pub created_at: u64,
    pub files: Vec<CheckpointFile>,
}

#[derive(Clone, Debug)]
pub struct CheckpointSummary {
    pub id: String,
    pub created_at: u64,
    pub file_count: usize,
    pub paths: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CheckpointStore {
    root: PathBuf,
}

impl CheckpointStore {
    pub fn new() -> Self {
        let root = std::env::var_os("FORGE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                ProjectDirs::from("dev", "Forge", "Forge")
                    .map(|directories| directories.data_local_dir().to_path_buf())
            })
            .unwrap_or_else(|| PathBuf::from(".forge"))
            .join("checkpoints");
        Self { root }
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }

    fn workspace_dir(&self, workspace: &Path, create: bool) -> Result<PathBuf, String> {
        if create {
            ensure_private_dir(&self.root)?;
        }
        let canonical_root = self
            .root
            .canonicalize()
            .map_err(|error| format!("failed to resolve checkpoint directory: {error}"))?;
        let directory = canonical_root.join(workspace_key(workspace));
        if create {
            ensure_private_dir(&directory)?;
        } else if !directory.is_dir() {
            return Err("checkpoint directory does not exist".to_owned());
        }
        if fs::symlink_metadata(&directory)
            .map_err(|error| error.to_string())?
            .file_type()
            .is_symlink()
        {
            return Err("checkpoint workspace directory is a symbolic link".to_owned());
        }
        let canonical_directory = directory
            .canonicalize()
            .map_err(|error| format!("failed to resolve checkpoint directory: {error}"))?;
        if canonical_directory.parent() != Some(canonical_root.as_path()) {
            return Err("checkpoint directory escapes the checkpoint store".to_owned());
        }
        Ok(canonical_directory)
    }

    pub fn new_id() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{nanos:x}")
    }

    pub fn capture(&self, workspace: &Workspace, batch: &EditBatch) -> Result<CheckpointSummary, String> {
        batch.validate()?;
        let root = workspace.root().canonicalize().map_err(|error| error.to_string())?;
        let id = format!("{}-{}", Self::new_id(), batch.id);
        let checkpoint = Checkpoint {
            format_version: 1,
            id: id.clone(),
            workspace: root.clone(),
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            files: batch
                .proposals
                .iter()
                .map(|proposal| CheckpointFile {
                    relative_path: proposal.display_path.clone(),
                    before: proposal
                        .base_exists
                        .then(|| proposal.base.clone()),
                    after: (!proposal.delete).then(|| proposal.proposed.clone()),
                })
                .collect(),
        };
        let manifest = serde_json::to_string_pretty(&checkpoint)
            .map_err(|error| format!("failed to encode checkpoint: {error}"))?;
        if manifest.len() as u64 > MANIFEST_LIMIT_BYTES {
            return Err("checkpoint exceeds the 64 MiB manifest limit".to_owned());
        }
        let directory = self.workspace_dir(&root, true)?;
        let path = directory.join(format!("{id}.json"));
        if path.exists() || fs::symlink_metadata(&path).is_ok() {
            return Err("checkpoint ID collision; try again".to_owned());
        }
        write_private_file(&path, &manifest)?;
        Ok(summary(checkpoint))
    }

    pub fn list(&self, workspace: &Workspace) -> Vec<CheckpointSummary> {
        let Ok(root) = workspace.root().canonicalize() else {
            return Vec::new();
        };
        let Ok(directory) = self.workspace_dir(&root, false) else {
            return Vec::new();
        };
        let mut checkpoints: Vec<_> = fs::read_dir(directory)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                    return None;
                }
                let id = path.file_stem()?.to_string_lossy().into_owned();
                read_manifest(&self.root, &root, &id).ok().map(summary)
            })
            .collect();
        checkpoints.sort_by_key(|checkpoint| std::cmp::Reverse(checkpoint.created_at));
        checkpoints
    }

    pub fn delete(&self, workspace: &Workspace, id: &str) -> Result<(), String> {
        validate_id(id)?;
        let root = workspace.root().canonicalize().map_err(|error| error.to_string())?;
        let directory = self.workspace_dir(&root, false)?;
        let path = directory.join(format!("{id}.json"));
        if fs::symlink_metadata(&path)
            .map_err(|error| error.to_string())?
            .file_type()
            .is_symlink()
        {
            return Err("checkpoint manifest is a symbolic link".to_owned());
        }
        fs::remove_file(&path)
            .map_err(|error| format!("failed to delete checkpoint {id}: {error}"))?;
        let _ = fs::remove_dir(directory);
        Ok(())
    }

    pub fn restore_batch(
        &self,
        workspace: &Workspace,
        id: &str,
        batch_id: u64,
    ) -> Result<EditBatch, String> {
        let root = workspace.root().canonicalize().map_err(|error| error.to_string())?;
        let checkpoint = read_manifest(&self.root, &root, id)?;
        if checkpoint.workspace != root {
            return Err("checkpoint belongs to a different workspace".to_owned());
        }
        let mut proposals = Vec::with_capacity(checkpoint.files.len());
        for file in checkpoint.files {
            let relative = Path::new(&file.relative_path);
            if relative.is_absolute() {
                return Err("checkpoint contains an absolute path".to_owned());
            }
            let path = workspace.resolve(relative)?;
            let current = workspace.read_optional(&path)?;
            if current != file.after {
                return Err(format!(
                    "checkpoint restore is stale: {} changed after the checkpoint; no files were written",
                    file.relative_path
                ));
            }
            let base_exists = current.is_some();
            let base = current.unwrap_or_default();
            let delete = file.before.is_none();
            let proposed = file.before.unwrap_or_default();
            proposals.push(EditProposal::with_metadata(
                path,
                file.relative_path,
                base,
                base_exists,
                proposed,
                delete,
            ));
        }
        EditBatch::new(batch_id, proposals)
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|error| format!("failed to create checkpoint directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("failed to restrict checkpoint directory permissions: {error}"))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, text: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("failed to create checkpoint {}: {error}", path.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("failed to write checkpoint: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("failed to sync checkpoint: {error}"))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        atomic_write(path, text).map_err(|error| error.to_string())
    }
}

fn summary(checkpoint: Checkpoint) -> CheckpointSummary {
    CheckpointSummary {
        id: checkpoint.id,
        created_at: checkpoint.created_at,
        file_count: checkpoint.files.len(),
        paths: checkpoint
            .files
            .into_iter()
            .map(|file| file.relative_path)
            .collect(),
    }
}

fn read_manifest(root: &Path, workspace: &Path, id: &str) -> Result<Checkpoint, String> {
    validate_id(id)?;
    let store = CheckpointStore::with_root(root.to_path_buf());
    let directory = store.workspace_dir(workspace, false)?;
    let path = directory.join(format!("{id}.json"));
    if fs::symlink_metadata(&path)
        .map_err(|error| error.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("checkpoint manifest is a symbolic link".to_owned());
    }
    let metadata = fs::metadata(&path)
        .map_err(|error| format!("failed to inspect checkpoint {id}: {error}"))?;
    if metadata.len() > MANIFEST_LIMIT_BYTES {
        return Err("checkpoint exceeds the 64 MiB manifest limit".to_owned());
    }
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("failed to read checkpoint {id}: {error}"))?;
    let checkpoint: Checkpoint = serde_json::from_str(&text)
        .map_err(|error| format!("invalid checkpoint {id}: {error}"))?;
    if checkpoint.format_version != 1 || checkpoint.id != id {
        return Err("checkpoint format or identity is invalid".to_owned());
    }
    Ok(checkpoint)
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err("invalid checkpoint ID".to_owned());
    }
    Ok(())
}

fn workspace_key(workspace: &Path) -> String {
    let digest = Sha256::digest(workspace.to_string_lossy().as_bytes());
    digest[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::apply_batch;

    #[test]
    fn checkpoint_restore_is_reviewable_and_recreates_original_state() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        fs::write(workspace.root().join("a.txt"), "old a").unwrap();
        let first = EditProposal::with_metadata(
            workspace.root().join("a.txt"),
            "a.txt".to_owned(),
            "old a".to_owned(),
            true,
            "new a".to_owned(),
            false,
        );
        let second = EditProposal::with_metadata(
            workspace.root().join("b.txt"),
            "b.txt".to_owned(),
            String::new(),
            false,
            "new b".to_owned(),
            false,
        );
        let batch = EditBatch::new(1, vec![first, second]).unwrap();
        apply_batch(&mut workspace.clone(), &batch).unwrap();
        let store = CheckpointStore::with_root(directory.path().join("checkpoints"));
        let saved = store.capture(&workspace, &batch).unwrap();
        assert_eq!(store.list(&workspace).len(), 1);

        let restore = store.restore_batch(&workspace, &saved.id, 2).unwrap();
        assert!(restore.proposals[1].delete);
        apply_batch(&mut workspace.clone(), &restore).unwrap();
        assert_eq!(fs::read_to_string(workspace.root().join("a.txt")).unwrap(), "old a");
        assert!(!workspace.root().join("b.txt").exists());

        store.delete(&workspace, &saved.id).unwrap();
        assert!(store.list(&workspace).is_empty());
    }

    #[test]
    fn changed_files_block_checkpoint_restore() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        fs::write(workspace.root().join("a.txt"), "old").unwrap();
        let proposal = EditProposal::with_metadata(
            workspace.root().join("a.txt"),
            "a.txt".to_owned(),
            "old".to_owned(),
            true,
            "checkpoint".to_owned(),
            false,
        );
        let batch = EditBatch::single(1, proposal);
        apply_batch(&mut workspace.clone(), &batch).unwrap();
        let store = CheckpointStore::with_root(directory.path().join("checkpoints"));
        let saved = store.capture(&workspace, &batch).unwrap();
        fs::write(workspace.root().join("a.txt"), "newer edit").unwrap();
        assert!(store.restore_batch(&workspace, &saved.id, 2).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_storage_uses_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        fs::write(workspace.root().join("a.txt"), "old").unwrap();
        let proposal = EditProposal::with_metadata(
            workspace.root().join("a.txt"),
            "a.txt".to_owned(),
            "old".to_owned(),
            true,
            "new".to_owned(),
            false,
        );
        let batch = EditBatch::single(1, proposal);
        let store_root = directory.path().join("private-checkpoints");
        let store = CheckpointStore::with_root(store_root.clone());
        let saved = store.capture(&workspace, &batch).unwrap();
        let root_mode = fs::metadata(&store_root).unwrap().permissions().mode() & 0o777;
        let workspace_dir = store.workspace_dir(workspace.root(), false).unwrap();
        let dir_mode = fs::metadata(&workspace_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(workspace_dir.join(format!("{}.json", saved.id)))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(root_mode, 0o700);
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_checkpoint_workspace_directory_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        fs::write(workspace.root().join("a.txt"), "old").unwrap();
        let outside = directory.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let store_root = directory.path().join("checkpoints");
        fs::create_dir_all(&store_root).unwrap();
        std::os::unix::fs::symlink(&outside, store_root.join(workspace_key(workspace.root()))).unwrap();
        let proposal = EditProposal::with_metadata(
            workspace.root().join("a.txt"),
            "a.txt".to_owned(),
            "old".to_owned(),
            true,
            "new".to_owned(),
            false,
        );
        let store = CheckpointStore::with_root(store_root);
        assert!(store.capture(&workspace, &EditBatch::single(1, proposal)).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }
}
