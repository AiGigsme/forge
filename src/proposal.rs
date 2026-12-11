use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use similar::TextDiff;

/// A model- or checkpoint-authored edit that cannot touch disk until accepted.
#[derive(Clone, Debug)]
pub struct EditProposal {
    pub path: PathBuf,
    pub display_path: String,
    pub base: String,
    pub base_exists: bool,
    pub proposed: String,
    pub delete: bool,
    pub unified_diff: String,
}

impl EditProposal {
    pub fn new(
        path: PathBuf,
        display_path: String,
        base: String,
        proposed: String,
    ) -> Self {
        let base_exists = !base.is_empty();
        Self::with_metadata(
            path,
            display_path,
            base,
            base_exists,
            proposed,
            false,
        )
    }

    pub fn with_metadata(
        path: PathBuf,
        display_path: String,
        base: String,
        base_exists: bool,
        proposed: String,
        delete: bool,
    ) -> Self {
        let old_label = if base_exists {
            format!("a/{display_path}")
        } else {
            "/dev/null".to_owned()
        };
        let new_label = if delete {
            "/dev/null".to_owned()
        } else {
            format!("b/{display_path}")
        };
        let unified_diff = TextDiff::from_lines(&base, &proposed)
            .unified_diff()
            .context_radius(3)
            .header(&old_label, &new_label)
            .to_string();

        Self {
            path,
            display_path,
            base,
            base_exists,
            proposed,
            delete,
            unified_diff,
        }
    }

    pub fn is_new_file(&self) -> bool {
        !self.base_exists
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Clone, Debug)]
pub struct EditBatch {
    pub id: u64,
    pub proposals: Vec<EditProposal>,
}

impl EditBatch {
    pub const MAX_FILES: usize = 32;

    pub fn new(id: u64, proposals: Vec<EditProposal>) -> Result<Self, String> {
        let batch = Self { id, proposals };
        batch.validate()?;
        Ok(batch)
    }

    pub fn single(id: u64, proposal: EditProposal) -> Self {
        Self {
            id,
            proposals: vec![proposal],
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.proposals.is_empty() {
            return Err("an edit batch cannot be empty".to_owned());
        }
        if self.proposals.len() > Self::MAX_FILES {
            return Err(format!(
                "an edit batch cannot exceed {} files",
                Self::MAX_FILES
            ));
        }
        let mut paths = HashSet::new();
        for proposal in &self.proposals {
            if !paths.insert(proposal.path.clone()) {
                return Err(format!(
                    "batch contains duplicate path: {}",
                    proposal.display_path
                ));
            }
            if proposal.delete && !proposal.base_exists {
                return Err(format!(
                    "cannot delete a file that does not exist: {}",
                    proposal.display_path
                ));
            }
        }
        Ok(())
    }

    pub fn file_count(&self) -> usize {
        self.proposals.len()
    }

    pub fn summary(&self) -> String {
        if self.proposals.len() == 1 {
            self.proposals[0].display_path.clone()
        } else {
            format!("{} files", self.proposals.len())
        }
    }

    pub fn unified_diff(&self) -> String {
        self.proposals
            .iter()
            .map(|proposal| proposal.unified_diff.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(path: &str) -> EditProposal {
        EditProposal::new(
            PathBuf::from(path),
            "file.rs".to_owned(),
            "old\n".to_owned(),
            "new\n".to_owned(),
        )
    }

    #[test]
    fn creates_a_unified_diff_without_applying_it() {
        let proposal = EditProposal::new(
            PathBuf::from("/workspace/src/main.rs"),
            "src/main.rs".to_owned(),
            "fn main() {}\n".to_owned(),
            "fn main() { println!(\"forge\"); }\n".to_owned(),
        );

        assert!(proposal.unified_diff.contains("--- a/src/main.rs"));
        assert!(proposal.unified_diff.contains("+++ b/src/main.rs"));
        assert!(proposal.unified_diff.contains("-fn main() {}"));
        assert!(proposal.unified_diff.contains("+fn main()"));
    }

    #[test]
    fn batches_reject_empty_and_duplicate_paths() {
        assert!(EditBatch::new(1, Vec::new()).is_err());
        assert!(EditBatch::new(1, vec![proposal("/a"), proposal("/a")]).is_err());
        assert_eq!(EditBatch::single(1, proposal("/a")).file_count(), 1);
    }
}
