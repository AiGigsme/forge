use std::path::{Path, PathBuf};

use crate::{proposal::EditBatch, workspace::Workspace};

/// File operations used by batch acceptance.
///
/// `read_disk` is the recovery source of truth. `read_buffer` returns `Some`
/// only for an open editor buffer; `snapshot` rejects a batch if that buffer
/// and disk disagree with each other or with the staged base.
pub trait BatchIo {
    fn read_disk(&mut self, path: &Path) -> Result<Option<String>, String>;
    fn read_buffer(&mut self, _path: &Path) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn snapshot(&mut self, path: &Path) -> Result<Option<String>, String> {
        let disk = self.read_disk(path)?;
        if let Some(buffer) = self.read_buffer(path)? {
            if buffer != disk.as_deref().unwrap_or_default() {
                return Err(format!(
                    "open buffer for {} differs from disk; save or discard the buffer before accepting",
                    path.display()
                ));
            }
        }
        Ok(disk)
    }
    fn write(&mut self, path: &Path, text: &str) -> Result<(), String>;
    fn delete(&mut self, path: &Path) -> Result<(), String>;
}

impl BatchIo for Workspace {
    fn read_disk(&mut self, path: &Path) -> Result<Option<String>, String> {
        self.read_optional(path)
    }

    fn write(&mut self, path: &Path, text: &str) -> Result<(), String> {
        self.write_file(path, text)
    }

    fn delete(&mut self, path: &Path) -> Result<(), String> {
        self.delete_file(path)
    }
}

struct Recovery {
    path: PathBuf,
    previous: Option<String>,
}

/// Validate every base before writing. Before each write, snapshot again so
/// an external change made during the transaction is detected. On failure,
/// attempt reverse-order rollback. This is best-effort recovery, not true
/// cross-file atomicity, and there remains a unavoidable filesystem TOCTOU
/// window between the final snapshot and rename/delete.
pub fn apply_batch(io: &mut dyn BatchIo, batch: &EditBatch) -> Result<(), String> {
    batch.validate()?;
    let mut recovery = Vec::with_capacity(batch.proposals.len());

    for proposal in &batch.proposals {
        let current = io.snapshot(&proposal.path).map_err(|error| {
            format!(
                "batch is stale: {} changed after it was proposed ({error}); no files were written",
                proposal.display_path
            )
        })?;
        validate_snapshot(proposal, &current).map_err(|detail| {
            format!(
                "batch is stale: {} changed after it was proposed ({detail}); no files were written",
                proposal.display_path
            )
        })?;
        recovery.push(Recovery {
            path: proposal.path.clone(),
            previous: current,
        });
    }

    for (index, proposal) in batch.proposals.iter().enumerate() {
        let snapshot_result = io
            .snapshot(&proposal.path)
            .and_then(|current| validate_snapshot(proposal, &current).map(|()| current));
        let failure = match snapshot_result {
            Err(error) => Some(format!("batch became stale before applying {}: {error}", proposal.display_path)),
            Ok(_) if proposal.delete => io.delete(&proposal.path).err(),
            Ok(_) => io.write(&proposal.path, &proposal.proposed).err(),
        };
        if let Some(error) = failure {
            let rollback_errors = rollback(io, &recovery[..index]);
            let rollback_message = if rollback_errors.is_empty() {
                "earlier writes were rolled back".to_owned()
            } else {
                format!(
                    "best-effort rollback also failed (manual recovery required): {}",
                    rollback_errors.join("; ")
                )
            };
            return Err(format!(
                "failed to apply {}: {error}; {rollback_message}",
                proposal.display_path
            ));
        }
    }
    Ok(())
}

fn validate_snapshot(
    proposal: &crate::proposal::EditProposal,
    current: &Option<String>,
) -> Result<(), String> {
    let current_text = current.as_deref().unwrap_or_default();
    if current.is_some() != proposal.base_exists || current_text != proposal.base {
        return Err(format!(
            "expected {} but found {}",
            if proposal.base_exists { "the staged base content" } else { "no file" },
            current
                .as_ref()
                .map(|_| "different content")
                .unwrap_or("no file")
        ));
    }
    Ok(())
}

fn rollback(io: &mut dyn BatchIo, recovery: &[Recovery]) -> Vec<String> {
    let mut rollback_errors = Vec::new();
    for recovery in recovery.iter().rev() {
        let rollback = match &recovery.previous {
            Some(text) => io.write(&recovery.path, text),
            None => io.delete(&recovery.path),
        };
        if let Err(error) = rollback {
            rollback_errors.push(format!(
                "{} (expected previous content available in the proposal/checkpoint): {error}",
                recovery.path.display()
            ));
        }
    }
    rollback_errors
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::proposal::{EditProposal, EditBatch};

    #[derive(Default)]
    struct FakeIo {
        files: BTreeMap<PathBuf, String>,
        buffers: BTreeMap<PathBuf, String>,
        fail_path: Option<PathBuf>,
        fail_rollback_path: Option<PathBuf>,
        has_failed: bool,
        mutate_after_write_path: Option<PathBuf>,
        mutation: Option<(PathBuf, String)>,
        writes: Vec<PathBuf>,
    }

    impl BatchIo for FakeIo {
        fn read_disk(&mut self, path: &Path) -> Result<Option<String>, String> {
            Ok(self.files.get(path).cloned())
        }

        fn read_buffer(&mut self, path: &Path) -> Result<Option<String>, String> {
            Ok(self.buffers.get(path).cloned())
        }

        fn write(&mut self, path: &Path, text: &str) -> Result<(), String> {
            if self.fail_path.as_deref() == Some(path) {
                self.has_failed = true;
                return Err("simulated write failure".to_owned());
            }
            if self.has_failed && self.fail_rollback_path.as_deref() == Some(path) {
                self.fail_rollback_path = None;
                return Err("simulated rollback failure".to_owned());
            }
            self.writes.push(path.to_path_buf());
            self.files.insert(path.to_path_buf(), text.to_owned());
            if self.mutate_after_write_path.as_deref() == Some(path) {
                self.mutate_after_write_path = None;
                if let Some((mutation_path, content)) = self.mutation.take() {
                    self.files.insert(mutation_path, content);
                }
            }
            Ok(())
        }

        fn delete(&mut self, path: &Path) -> Result<(), String> {
            if self.fail_path.as_deref() == Some(path) {
                self.has_failed = true;
                return Err("simulated delete failure".to_owned());
            }
            if self.has_failed && self.fail_rollback_path.as_deref() == Some(path) {
                self.fail_rollback_path = None;
                return Err("simulated rollback failure".to_owned());
            }
            self.writes.push(path.to_path_buf());
            self.files.remove(path);
            if self.mutate_after_write_path.as_deref() == Some(path) {
                self.mutate_after_write_path = None;
                if let Some((mutation_path, content)) = self.mutation.take() {
                    self.files.insert(mutation_path, content);
                }
            }
            Ok(())
        }
    }

    fn proposal(path: &str, base: &str, proposed: &str) -> EditProposal {
        EditProposal::with_metadata(
            PathBuf::from(path),
            path.to_owned(),
            base.to_owned(),
            true,
            proposed.to_owned(),
            false,
        )
    }

    #[test]
    fn one_stale_file_blocks_every_write() {
        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("a"), "old a".to_owned());
        io.files.insert(PathBuf::from("b"), "newer b".to_owned());
        let batch = EditBatch::new(
            1,
            vec![proposal("a", "old a", "new a"), proposal("b", "old b", "new b")],
        )
        .unwrap();

        let error = apply_batch(&mut io, &batch).unwrap_err();
        assert!(error.contains("batch is stale"));
        assert!(io.writes.is_empty());
        assert_eq!(io.files.get(Path::new("a")).unwrap(), "old a");
    }

    #[test]
    fn a_later_write_failure_rolls_back_earlier_files() {
        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("a"), "old a".to_owned());
        io.files.insert(PathBuf::from("b"), "old b".to_owned());
        io.fail_path = Some(PathBuf::from("b"));
        let batch = EditBatch::new(
            1,
            vec![proposal("a", "old a", "new a"), proposal("b", "old b", "new b")],
        )
        .unwrap();

        let error = apply_batch(&mut io, &batch).unwrap_err();
        assert!(error.contains("earlier writes were rolled back"));
        assert_eq!(io.files.get(Path::new("a")).unwrap(), "old a");
        assert_eq!(io.files.get(Path::new("b")).unwrap(), "old b");
        assert_eq!(io.writes, vec![PathBuf::from("a"), PathBuf::from("a")]);
    }

    #[test]
    fn applies_creation_and_deletion_in_one_batch() {
        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("delete"), "remove me".to_owned());
        let create = EditProposal::with_metadata(
            PathBuf::from("create"),
            "create".to_owned(),
            String::new(),
            false,
            "created".to_owned(),
            false,
        );
        let delete = EditProposal::with_metadata(
            PathBuf::from("delete"),
            "delete".to_owned(),
            "remove me".to_owned(),
            true,
            String::new(),
            true,
        );
        let batch = EditBatch::new(1, vec![create, delete]).unwrap();
        apply_batch(&mut io, &batch).unwrap();
        assert_eq!(io.files.get(Path::new("create")).unwrap(), "created");
        assert!(!io.files.contains_key(Path::new("delete")));
    }

    #[test]
    fn diverging_open_buffer_blocks_batch_even_when_disk_matches() {
        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("a"), "old a".to_owned());
        io.buffers.insert(PathBuf::from("a"), "dirty buffer".to_owned());
        let batch = EditBatch::new(1, vec![proposal("a", "old a", "new a")]).unwrap();
        let error = apply_batch(&mut io, &batch).unwrap_err();
        assert!(error.contains("differs from disk"));
        assert!(io.writes.is_empty());
        assert_eq!(io.files.get(Path::new("a")).unwrap(), "old a");
    }

    #[test]
    fn external_mutation_after_first_write_rolls_back_first_file() {
        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("a"), "old a".to_owned());
        io.files.insert(PathBuf::from("b"), "old b".to_owned());
        io.mutate_after_write_path = Some(PathBuf::from("a"));
        io.mutation = Some((PathBuf::from("b"), "external b".to_owned()));
        let batch = EditBatch::new(
            1,
            vec![proposal("a", "old a", "new a"), proposal("b", "old b", "new b")],
        )
        .unwrap();
        let error = apply_batch(&mut io, &batch).unwrap_err();
        assert!(error.contains("batch became stale"));
        assert_eq!(io.files.get(Path::new("a")).unwrap(), "old a");
        assert_eq!(io.files.get(Path::new("b")).unwrap(), "external b");
    }

    #[test]
    fn rollback_removes_creations_and_restores_deletions() {
        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("b"), "old b".to_owned());
        io.fail_path = Some(PathBuf::from("b"));
        let create = EditProposal::with_metadata(
            PathBuf::from("a"),
            "a".to_owned(),
            String::new(),
            false,
            "created".to_owned(),
            false,
        );
        let failing = proposal("b", "old b", "new b");
        let batch = EditBatch::new(1, vec![create, failing]).unwrap();
        assert!(apply_batch(&mut io, &batch).unwrap_err().contains("rolled back"));
        assert!(!io.files.contains_key(Path::new("a")));

        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("a"), "old a".to_owned());
        io.files.insert(PathBuf::from("b"), "old b".to_owned());
        io.fail_path = Some(PathBuf::from("b"));
        let delete = EditProposal::with_metadata(
            PathBuf::from("a"),
            "a".to_owned(),
            "old a".to_owned(),
            true,
            String::new(),
            true,
        );
        let failing = proposal("b", "old b", "new b");
        let batch = EditBatch::new(1, vec![delete, failing]).unwrap();
        assert!(apply_batch(&mut io, &batch).unwrap_err().contains("rolled back"));
        assert_eq!(io.files.get(Path::new("a")).unwrap(), "old a");
    }

    #[test]
    fn rollback_failure_is_reported_as_manual_recovery() {
        let mut io = FakeIo::default();
        io.files.insert(PathBuf::from("a"), "old a".to_owned());
        io.files.insert(PathBuf::from("b"), "old b".to_owned());
        io.fail_path = Some(PathBuf::from("b"));
        io.fail_rollback_path = Some(PathBuf::from("a"));
        let batch = EditBatch::new(
            1,
            vec![proposal("a", "old a", "new a"), proposal("b", "old b", "new b")],
        )
        .unwrap();
        let error = apply_batch(&mut io, &batch).unwrap_err();
        assert!(error.contains("manual recovery required"));
        assert_eq!(io.files.get(Path::new("a")).unwrap(), "new a");
    }
}
