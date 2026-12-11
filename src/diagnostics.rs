use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use lsp_types::{Diagnostic, DiagnosticSeverity, PositionEncodingKind};

pub type SharedDiagnostics = Arc<RwLock<DiagnosticStore>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LspStatus {
    Stopped,
    Starting,
    Running,
    Failed(String),
}

impl LspStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Failed(_) => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeverityFilter {
    All,
    Error,
    Warning,
    Information,
    Hint,
}

impl SeverityFilter {
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.unwrap_or("all").to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "error" => Ok(Self::Error),
            "warning" | "warn" => Ok(Self::Warning),
            "information" | "info" => Ok(Self::Information),
            "hint" => Ok(Self::Hint),
            other => Err(format!("unknown diagnostic severity: {other}")),
        }
    }

    fn matches(self, severity: Option<DiagnosticSeverity>) -> bool {
        let severity = severity.unwrap_or(DiagnosticSeverity::ERROR);
        match self {
            Self::All => true,
            Self::Error => severity == DiagnosticSeverity::ERROR,
            Self::Warning => severity == DiagnosticSeverity::WARNING,
            Self::Information => severity == DiagnosticSeverity::INFORMATION,
            Self::Hint => severity == DiagnosticSeverity::HINT,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Problem {
    pub path: PathBuf,
    pub diagnostic: Diagnostic,
    pub version: Option<i64>,
    pub current_version: Option<i64>,
    pub epoch: u64,
    pub current_epoch: u64,
    pub encoding: PositionEncodingKind,
}

impl Problem {
    pub fn pending(&self) -> bool {
        if self.current_version.is_some() && self.epoch != self.current_epoch {
            return true;
        }
        match (self.version, self.current_version) {
            (Some(published), Some(current)) => published < current,
            (None, Some(_)) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
struct FileDiagnostics {
    epoch: u64,
    is_open: bool,
    version: Option<i64>,
    current_version: Option<i64>,
    encoding: PositionEncodingKind,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Default)]
pub struct DiagnosticStore {
    epoch: u64,
    status: LspStatus,
    files: BTreeMap<PathBuf, FileDiagnostics>,
}

impl Default for LspStatus {
    fn default() -> Self {
        Self::Stopped
    }
}

impl DiagnosticStore {
    pub fn shared() -> SharedDiagnostics {
        Arc::new(RwLock::new(Self::default()))
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn begin_session(&mut self) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        self.files.clear();
        self.epoch
    }

    pub fn set_status(&mut self, status: LspStatus) {
        self.status = status;
    }

    pub fn set_status_if_epoch(&mut self, epoch: u64, status: LspStatus) -> bool {
        if epoch != self.epoch {
            return false;
        }
        self.status = status;
        true
    }

    pub fn status(&self) -> LspStatus {
        self.status.clone()
    }

    pub fn note_document(
        &mut self,
        path: PathBuf,
        version: i64,
        encoding: PositionEncodingKind,
    ) {
        let epoch = self.epoch;
        let file = self.files.entry(path).or_insert_with(|| FileDiagnostics {
            epoch,
            is_open: false,
            version: None,
            current_version: None,
            encoding: encoding.clone(),
            diagnostics: Vec::new(),
        });
        if !file.is_open || file.epoch != epoch {
            file.version = None;
            file.epoch = epoch;
        }
        file.is_open = true;
        file.current_version = Some(version);
        file.encoding = encoding;
    }

    pub fn close_document(&mut self, path: &Path) {
        if let Some(file) = self.files.get_mut(path) {
            file.current_version = None;
            file.is_open = false;
        }
    }

    pub fn publish(
        &mut self,
        path: PathBuf,
        version: Option<i64>,
        encoding: PositionEncodingKind,
        diagnostics: Vec<Diagnostic>,
    ) {
        let epoch = self.epoch;
        self.publish_if_epoch(epoch, path, version, encoding, diagnostics);
    }

    pub fn publish_if_epoch(
        &mut self,
        epoch: u64,
        path: PathBuf,
        version: Option<i64>,
        encoding: PositionEncodingKind,
        diagnostics: Vec<Diagnostic>,
    ) -> bool {
        if epoch != self.epoch {
            return false;
        }
        if let (Some(new_version), Some(existing)) = (version, self.files.get(&path)) {
            if let Some(existing_version) = existing.version {
                if new_version < existing_version {
                    return false;
                }
            }
        }
        let (is_open, current_version) = self
            .files
            .get(&path)
            .map(|file| (file.is_open, file.current_version))
            .unwrap_or((false, None));
        self.files.insert(
            path,
            FileDiagnostics {
                epoch,
                is_open,
                version,
                current_version,
                encoding,
                diagnostics,
            },
        );
        true
    }

    pub fn clear(&mut self) {
        self.begin_session();
        self.status = LspStatus::Stopped;
    }

    pub fn problems(
        &self,
        path: Option<&Path>,
        severity: SeverityFilter,
        limit: usize,
    ) -> Vec<Problem> {
        let mut problems: Vec<_> = self
            .files
            .iter()
            .filter(|(file_path, _)| path.is_none_or(|path| *file_path == path))
            .flat_map(|(file_path, file)| {
                file.diagnostics
                    .iter()
                    .filter(|diagnostic| severity.matches(diagnostic.severity))
                    .map(|diagnostic| Problem {
                        path: file_path.clone(),
                        diagnostic: diagnostic.clone(),
                        version: file.version,
                        current_version: file.current_version,
                        epoch: file.epoch,
                        current_epoch: self.epoch,
                        encoding: file.encoding.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        problems.sort_by_key(|problem| {
            (
                problem.path.clone(),
                problem.diagnostic.range.start.line,
                problem.diagnostic.range.start.character,
                severity_rank(problem.diagnostic.severity),
            )
        });
        problems.truncate(limit.clamp(1, 500));
        problems
    }

    pub fn problem_count(&self) -> usize {
        self.files.values().map(|file| file.diagnostics.len()).sum()
    }

    pub fn published_version(&self, path: &Path) -> Option<i64> {
        self.files.get(path).and_then(|file| file.version)
    }

    pub fn publication_pending(&self, path: Option<&Path>) -> bool {
        self.files.iter().any(|(file_path, file)| {
            path.is_none_or(|path| path == file_path)
                && file.is_open
                && (file.epoch != self.epoch
                    || match (file.version, file.current_version) {
                        (Some(published), Some(current)) => published < current,
                        (None, Some(_)) => true,
                        _ => false,
                    })
        })
    }

    /// Encoding recorded for one open file by its serving actor
    /// (multi-server workspaces mix encodings per language).
    pub fn encoding_for(&self, path: &Path) -> Option<PositionEncodingKind> {
        self.files.get(path).map(|file| file.encoding.clone())
    }

    pub fn position_encoding(&self) -> PositionEncodingKind {
        self.files
            .values()
            .next()
            .map(|file| file.encoding.clone())
            .unwrap_or_else(|| PositionEncodingKind::UTF16)
    }
}

pub fn read_store(store: &SharedDiagnostics) -> RwLockReadGuard<'_, DiagnosticStore> {
    store.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn write_store(store: &SharedDiagnostics) -> RwLockWriteGuard<'_, DiagnosticStore> {
    store
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn severity_rank(severity: Option<DiagnosticSeverity>) -> u8 {
    match severity.unwrap_or(DiagnosticSeverity::ERROR) {
        DiagnosticSeverity::ERROR => 0,
        DiagnosticSeverity::WARNING => 1,
        DiagnosticSeverity::INFORMATION => 2,
        DiagnosticSeverity::HINT => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::{Position, Range};

    fn diagnostic(message: &str, severity: DiagnosticSeverity) -> Diagnostic {
        Diagnostic {
            range: Range::new(Position::new(0, 0), Position::new(0, 1)),
            severity: Some(severity),
            message: message.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn tracks_versions_filters_and_clears_diagnostics() {
        let path = PathBuf::from("/workspace/main.rs");
        let mut store = DiagnosticStore::default();
        store.note_document(path.clone(), 2, PositionEncodingKind::UTF16);
        store.publish(
            path.clone(),
            Some(1),
            PositionEncodingKind::UTF16,
            vec![
                diagnostic("broken", DiagnosticSeverity::ERROR),
                diagnostic("style", DiagnosticSeverity::WARNING),
            ],
        );

        let problems = store.problems(None, SeverityFilter::All, 50);
        assert_eq!(problems.len(), 2);
        assert!(problems[0].pending());
        assert_eq!(
            store.problems(None, SeverityFilter::Error, 50).len(),
            1
        );

        store.publish(
            path.clone(),
            Some(2),
            PositionEncodingKind::UTF16,
            Vec::new(),
        );
        assert_eq!(store.problem_count(), 0);
        assert!(store.problems(Some(&path), SeverityFilter::All, 50).is_empty());
    }

    #[test]
    fn empty_diagnostic_sets_still_report_pending_publication() {
        let path = PathBuf::from("/workspace/main.rs");
        let mut store = DiagnosticStore::default();
        store.note_document(path.clone(), 1, PositionEncodingKind::UTF16);
        assert!(store.publication_pending(Some(&path)));

        store.publish(
            path.clone(),
            Some(1),
            PositionEncodingKind::UTF16,
            Vec::new(),
        );
        assert!(!store.publication_pending(Some(&path)));
        store.note_document(path.clone(), 2, PositionEncodingKind::UTF16);
        assert!(store.publication_pending(Some(&path)));
    }

    #[test]
    fn reopening_after_a_high_version_is_pending_and_older_publications_are_ignored() {
        let path = PathBuf::from("/workspace/main.rs");
        let mut store = DiagnosticStore::default();
        store.note_document(path.clone(), 5, PositionEncodingKind::UTF16);
        store.publish(
            path.clone(),
            Some(5),
            PositionEncodingKind::UTF16,
            vec![diagnostic("broken", DiagnosticSeverity::ERROR)],
        );
        store.close_document(&path);
        store.note_document(path.clone(), 1, PositionEncodingKind::UTF16);
        let problem = store.problems(None, SeverityFilter::All, 50).remove(0);
        assert!(problem.pending());
        assert!(store.publication_pending(Some(&path)));

        store.publish(
            path.clone(),
            Some(1),
            PositionEncodingKind::UTF16,
            vec![diagnostic("fresh", DiagnosticSeverity::ERROR)],
        );
        assert!(!store.problems(None, SeverityFilter::All, 50)[0].pending());
        store.publish(
            path.clone(),
            Some(0),
            PositionEncodingKind::UTF16,
            vec![diagnostic("stale", DiagnosticSeverity::ERROR)],
        );
        assert_eq!(store.problems(None, SeverityFilter::All, 50)[0].diagnostic.message, "fresh");
    }

    #[test]
    fn new_server_epoch_invalidates_old_publications_and_status() {
        let path = PathBuf::from("/workspace/main.rs");
        let mut store = DiagnosticStore::default();
        let old_epoch = store.epoch();
        store.note_document(path.clone(), 1, PositionEncodingKind::UTF16);
        store.publish(
            path.clone(),
            Some(1),
            PositionEncodingKind::UTF16,
            vec![diagnostic("old", DiagnosticSeverity::ERROR)],
        );
        let new_epoch = store.begin_session();
        assert!(new_epoch > old_epoch);
        assert!(!store.publish_if_epoch(
            old_epoch,
            path.clone(),
            Some(1),
            PositionEncodingKind::UTF16,
            vec![diagnostic("old late", DiagnosticSeverity::ERROR)],
        ));
        assert!(!store.set_status_if_epoch(old_epoch, LspStatus::Failed("late".to_owned())));
        assert_eq!(store.problem_count(), 0);
    }

    #[test]
    fn closed_documents_keep_workspace_diagnostics_but_not_pending_versions() {
        let path = PathBuf::from("/workspace/main.rs");
        let mut store = DiagnosticStore::default();
        store.note_document(path.clone(), 3, PositionEncodingKind::UTF16);
        store.publish(
            path.clone(),
            Some(3),
            PositionEncodingKind::UTF16,
            vec![diagnostic("broken", DiagnosticSeverity::ERROR)],
        );
        store.close_document(&path);
        let problem = store.problems(None, SeverityFilter::All, 50).remove(0);
        assert!(!problem.pending());
    }
}
