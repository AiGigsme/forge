use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use directories::ProjectDirs;
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::{
    diagnostics::{DiagnosticStore, SeverityFilter, SharedDiagnostics, read_store},
    document::parse_has_error,
    retrieval::is_declaration,
    workspace::Workspace,
};

const MAX_FILES: usize = 2_000;
const MAX_FINDINGS: usize = 200;
const MAX_EVIDENCE_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    Info,
    Warning,
    Risk,
}

impl Severity {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Risk => "risk",
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Risk => 0,
            Self::Warning => 1,
            Self::Info => 2,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub severity: Severity,
    pub category: String,
    pub title: String,
    pub detail: String,
    pub path: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub evidence: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LanguageStats {
    pub files: usize,
    pub lines: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MigrationAssessment {
    pub total_source_lines: usize,
    pub by_language: BTreeMap<String, LanguageStats>,
    pub manifests: Vec<String>,
    pub test_files: usize,
    pub native_asset_files: usize,
    #[serde(default)]
    pub advice: Vec<String>,
}

struct FileSummary {
    relative_path: String,
    language: String,
    lines: usize,
    imports: Vec<String>,
    test_signals: usize,
    is_entrypoint: bool,
    has_parse_error: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConversionSlice {
    pub path: String,
    pub language: String,
    pub lines: usize,
    pub internal_imports: usize,
    pub referenced_by: usize,
    pub has_tests: bool,
    pub score: i64,
    pub rationale: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ConversionPlan {
    pub strategy: String,
    pub slices: Vec<ConversionSlice>,
    pub blockers: Vec<String>,
    pub sequence: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnalysisReport {
    pub format_version: u32,
    pub workspace: PathBuf,
    pub generated_at: u64,
    pub generated_label: String,
    pub aggregate_hash: String,
    pub complete: bool,
    pub files_scanned: usize,
    pub total_lines: usize,
    pub parse_errors: usize,
    pub test_signals: usize,
    pub test_files: usize,
    pub diagnostics_errors: usize,
    pub diagnostics_warnings: usize,
    pub diagnostics_available: bool,
    pub diagnostics_pending: bool,
    pub positives: Vec<String>,
    #[serde(default)]
    pub conversion_plan: ConversionPlan,
    #[serde(default)]
    pub model_summary: Option<String>,
    pub findings: Vec<Finding>,
    pub total_findings: usize,
    pub migration: MigrationAssessment,
}

/// Diff between two consecutive reports (trend history, Forge 0.27).
/// Findings are matched by a stable key (category + path + title), not
/// their per-run sequential ids: lines are deliberately excluded so a
/// finding that merely moved within its file counts as persistent.
#[derive(Clone, Debug, Default)]
pub struct FindingTrend {
    pub previous_label: String,
    pub current_label: String,
    pub new: Vec<String>,
    pub fixed: Vec<String>,
    pub persistent_count: usize,
    pub new_count: usize,
    pub fixed_count: usize,
}

fn finding_key(finding: &Finding) -> String {
    format!(
        "{}|{}|{}",
        finding.category,
        finding.path.as_deref().unwrap_or(""),
        finding.title
    )
}

fn finding_label(finding: &Finding) -> String {
    match &finding.path {
        Some(path) => format!("{}: {} ({path})", finding.category, finding.title),
        None => format!("{}: {}", finding.category, finding.title),
    }
}

pub fn trend_between(previous: &AnalysisReport, current: &AnalysisReport) -> FindingTrend {
    use std::collections::BTreeMap;
    let count_by_key = |findings: &[Finding]| {
        let mut map: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for finding in findings {
            let entry = map
                .entry(finding_key(finding))
                .or_insert_with(|| (0, finding_label(finding)));
            entry.0 += 1;
        }
        map
    };
    let previous_counts = count_by_key(&previous.findings);
    let current_counts = count_by_key(&current.findings);
    let mut trend = FindingTrend {
        previous_label: previous.generated_label.clone(),
        current_label: current.generated_label.clone(),
        ..Default::default()
    };
    for (key, (current_count, label)) in &current_counts {
        let previous_count = previous_counts.get(key).map(|(count, _)| *count).unwrap_or(0);
        if *current_count > previous_count {
            let added = current_count - previous_count;
            trend.new_count += added;
            for _ in 0..added {
                trend.new.push(label.clone());
            }
        } else {
            trend.persistent_count += *current_count;
        }
    }
    for (key, (previous_count, label)) in &previous_counts {
        let current_count = current_counts.get(key).map(|(count, _)| *count).unwrap_or(0);
        if *previous_count > current_count {
            let removed = previous_count - current_count;
            trend.fixed_count += removed;
            for _ in 0..removed {
                trend.fixed.push(label.clone());
            }
        }
    }
    trend
}

#[derive(Debug)]
pub enum AnalyzerEvent {
    Progress(String),
    Done(Box<AnalysisReport>),
    Error(String),
}

pub struct AnalyzerHandle {
    sender: Sender<AnalyzerEvent>,
    receiver: Receiver<AnalyzerEvent>,
    cancel: Arc<AtomicBool>,
    running: bool,
}

impl AnalyzerHandle {
    pub fn new() -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        Self {
            sender,
            receiver,
            cancel: Arc::new(AtomicBool::new(false)),
            running: false,
        }
    }

    pub fn try_recv(&self) -> Result<AnalyzerEvent, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn start(&mut self, workspace: Workspace, diagnostics: SharedDiagnostics) {
        if self.running {
            return;
        }
        self.cancel.store(false, Ordering::Release);
        let cancel = self.cancel.clone();
        let sender = self.sender.clone();
        self.running = true;
        std::thread::spawn(move || {
            let progress_sender = sender.clone();
            let progress = move |message: &str| {
                let _ = progress_sender.send(AnalyzerEvent::Progress(message.to_owned()));
            };
            let result = analyze_workspace(&workspace, &diagnostics, &progress, &cancel);
            match result {
                Ok(report) => {
                    let _ = sender.send(AnalyzerEvent::Done(Box::new(report)));
                }
                Err(error) => {
                    let _ = sender.send(AnalyzerEvent::Error(error));
                }
            }
        });
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn note_finished(&mut self) {
        self.running = false;
    }
}

pub fn analyze_workspace(
    workspace: &Workspace,
    diagnostics: &SharedDiagnostics,
    progress: &dyn Fn(&str),
    cancel: &AtomicBool,
) -> Result<AnalysisReport, String> {
    let root = workspace
        .root()
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace: {error}"))?;
    let mut findings: Vec<Finding> = Vec::new();
    let mut positives: Vec<String> = Vec::new();
    let mut by_extension: BTreeMap<String, LanguageStats> = BTreeMap::new();
    let mut by_language: BTreeMap<String, LanguageStats> = BTreeMap::new();
    let mut aggregate = Sha256::new();
    let mut files_scanned = 0usize;
    let mut total_lines = 0usize;
    let mut parse_errors = 0usize;
    let mut test_signals = 0usize;
    let mut test_files = 0usize;
    let mut native_asset_files = 0usize;
    let mut has_readme = false;
    let mut has_license = false;
    let mut has_tests_dir = false;
    let mut complete = true;

    progress("Finding secret-looking filenames (contents are never read)…");
    let secret_files = find_secret_files(workspace);
    for relative in &secret_files {
        findings.push(make_finding(
            Severity::Risk,
            "secrets",
            "secret_like_file",
            "Secret-looking file present",
            "Filename suggests credentials or key material. Forge reports the name only and never reads the contents; verify it is ignored by version control.",
            Some(relative.clone()),
            None,
            None,
            None,
        ));
    }

    let files = workspace.list_all_files(MAX_FILES)?;
    if files.len() >= MAX_FILES {
        complete = false;
    }
    let secret_set: HashSet<String> = secret_files.iter().cloned().collect();
    let mut summaries: Vec<FileSummary> = Vec::new();

    for (index, path) in files.iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return Err("analysis cancelled".to_owned());
        }
        if index % 100 == 0 {
            progress(&format!("Scanning files ({index})…"));
        }
        let relative = workspace.display_path(path);
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let base = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if base.starts_with("readme") {
            has_readme = true;
        }
        if base.starts_with("license") || base.starts_with("licence") || base == "copying" {
            has_license = true;
        }
        if relative.starts_with("tests/") || relative.contains("/tests/") {
            has_tests_dir = true;
        }
        if is_native_asset(&extension) {
            native_asset_files += 1;
        }
        let language = language_label(&extension);
        by_language.entry(language.to_owned()).or_default().files += 1;

        if secret_set.contains(&relative) {
            aggregate.update(relative.as_bytes());
            aggregate.update(b"secret-present");
            continue;
        }

        let content = match workspace.read_file(path) {
            Ok(content) => content,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        files_scanned += 1;
        let line_count = content.lines().count();
        total_lines += line_count;
        by_language.entry(language.to_owned()).or_default().lines += line_count;
        by_extension.entry(extension.clone()).or_default().files += 1;
        by_extension.entry(extension.clone()).or_default().lines += line_count;
        aggregate.update(relative.as_bytes());
        aggregate.update(content_hash(&content).as_bytes());

        let mut has_parse_error = false;
        if parse_has_error(path, &content) == Some(true) {
            has_parse_error = true;
            parse_errors += 1;
            findings.push(make_finding(
                Severity::Risk,
                "build",
                "parse_error",
                "Tree-sitter reports a parse error",
                "The incremental parser could not produce a clean syntax tree for this file.",
                Some(relative.clone()),
                None,
                None,
                None,
            ));
        }

        let is_test_file = relative.contains("test") || relative.contains("spec");
        if is_test_file {
            test_files += 1;
        }
        let mut file_test_signals = 0usize;
        let mut imports: Vec<String> = Vec::new();
        for (line_index, line) in content.lines().enumerate() {
            imports.extend(extract_imports(line, &extension).into_iter().map(str::to_owned));
            if cancel.load(Ordering::Acquire) {
                return Err("analysis cancelled".to_owned());
            }
            let line_number = line_index + 1;
            if is_test_signal(line) {
                file_test_signals += 1;
            }
            if let Some(marker) = todo_marker(line) {
                findings.push(make_finding(
                    Severity::Warning,
                    "hygiene",
                    "todo_marker",
                    &format!("{marker} marker"),
                    "Tracked work marker found in source.",
                    Some(relative.clone()),
                    Some(line_number),
                    Some(line.find(marker).unwrap_or(0) + 1),
                    Some(cap_evidence(line)),
                ));
            }
            if extension == "rs" {
                if line.contains("unsafe") {
                    findings.push(make_finding(
                        Severity::Warning,
                        "risk",
                        "unsafe_block",
                        "unsafe code present",
                        "Heuristic substring match for `unsafe`; review the surrounding contract.",
                        Some(relative.clone()),
                        Some(line_number),
                        Some(line.find("unsafe").unwrap_or(0) + 1),
                        Some(cap_evidence(line)),
                    ));
                }
                if line.contains(".unwrap()") || line.contains(".expect(") {
                    if !is_test_file && !content_contains_test_module(&content) {
                        findings.push(make_finding(
                            Severity::Warning,
                            "risk",
                            "unwrap_expect",
                            "unwrap/expect call",
                            "Heuristic match outside detected test code; prefer explicit error handling where this is reachable.",
                            Some(relative.clone()),
                            Some(line_number),
                            None,
                            Some(cap_evidence(line)),
                        ));
                    }
                }
                for panic_macro in ["panic!(", "todo!(", "unimplemented!("] {
                    if line.contains(panic_macro) {
                        findings.push(make_finding(
                            Severity::Risk,
                            "risk",
                            "panic_macro",
                            &format!("{panic_macro} present"),
                            "Panicking macro found; verify it cannot be reached with untrusted input.",
                            Some(relative.clone()),
                            Some(line_number),
                            None,
                            Some(cap_evidence(line)),
                        ));
                    }
                }
            }
        }
        test_signals += file_test_signals;
        summaries.push(FileSummary {
            relative_path: relative.clone(),
            language: language.to_owned(),
            lines: line_count,
            imports,
            test_signals: file_test_signals,
            is_entrypoint: matches!(
                base.as_str(),
                "main.rs" | "main.py" | "main.js" | "main.ts" | "index.js" | "index.ts" | "index.tsx" | "app.py" | "server.py"
            ),
            has_parse_error,
        });

        if line_count > 2_000 {
            findings.push(make_finding(
                Severity::Warning,
                "structure",
                "large_file",
                "Very large file",
                &format!("{line_count} lines; consider splitting by responsibility."),
                Some(relative.clone()),
                None,
                None,
                None,
            ));
        }
        let content_lines: Vec<&str> = content.lines().collect();
        let declaration_starts: Vec<usize> = content_lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| is_declaration(line).then_some(index))
            .collect();
        for (position, start) in declaration_starts.iter().enumerate() {
            let end = declaration_starts
                .get(position + 1)
                .copied()
                .unwrap_or(content_lines.len());
            let span = end - *start;
            if span > 150 {
                findings.push(make_finding(
                    Severity::Warning,
                    "structure",
                    "long_declaration",
                    "Long declaration or block",
                    &format!("Approximately {span} lines; consider decomposing it."),
                    Some(relative.clone()),
                    Some(*start + 1),
                    None,
                    Some(cap_evidence(content_lines[*start])),
                ));
            }
        }
    }
    if cancel.load(Ordering::Acquire) {
        return Err("analysis cancelled".to_owned());
    }

    progress("Summarizing language-server diagnostics…");
    let (diag_available, diag_pending, diag_errors, diag_warnings) =
        summarize_diagnostics(workspace, diagnostics, &mut findings);

    if parse_errors == 0 && files_scanned > 0 {
        positives.push("No tree-sitter parse errors in scanned supported files.".to_owned());
    }
    if diag_available && !diag_pending && diag_errors == 0 {
        positives.push("rust-analyzer reports no errors for the current snapshot.".to_owned());
    }
    if test_signals > 0 {
        positives.push(format!(
            "{test_signals} test signal(s) found across {test_files} test-looking file(s)."
        ));
    }
    if has_readme {
        positives.push("README present.".to_owned());
    }
    if has_license {
        positives.push("LICENSE present.".to_owned());
    }
    if !has_readme {
        findings.push(info_finding("structure", "missing_readme", "No README found", "A short README helps the next reader orient quickly."));
    }
    if !has_license {
        findings.push(info_finding("structure", "missing_license", "No LICENSE found", "License presence clarifies reuse terms; absence is informational only."));
    }
    if test_signals == 0 && !has_tests_dir {
        findings.push(info_finding("tests", "no_test_signals", "No test signals found", "No common test markers or tests/ paths were detected in the scanned files."));
    }
    if native_asset_files > 0 {
        findings.push(make_finding(
            Severity::Info,
            "migration",
            "native_assets",
            "Native/binary assets present",
            &format!("{native_asset_files} binary or native asset file(s) detected; a Rust conversion would need an FFI/bundling plan for these."),
            None,
            None,
            None,
            None,
        ));
    }

    findings.sort_by(|left, right| {
        left.severity
            .rank()
            .cmp(&right.severity.rank())
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| left.line.cmp(&right.line))
            .then_with(|| left.title.cmp(&right.title))
    });
    let total_findings = findings.len();
    if total_findings > MAX_FINDINGS {
        findings.truncate(MAX_FINDINGS);
        complete = false;
    }

    let manifests: Vec<String> = ["Cargo.toml", "package.json", "pyproject.toml", "requirements.txt", "go.mod", "pom.xml", "build.gradle", "Gemfile", "composer.json"]
        .iter()
        .filter(|name| root.join(name).is_file())
        .map(|name| (*name).to_owned())
        .collect();
    let total_source_lines: usize = by_language.values().map(|stats| stats.lines).sum();
    let dominant_language = by_language
        .iter()
        .max_by_key(|(_, stats)| stats.lines)
        .map(|(language, _)| language.clone());
    let mut advice: Vec<String> = Vec::new();
    if manifests.iter().any(|name| name == "Cargo.toml") {
        advice.push("Rust is already present; port remaining slices incrementally behind the existing cargo test gate instead of rewriting working Rust.".to_owned());
    } else {
        advice.push("Start with one pure-logic slice behind characterization tests; do not big-bang rewrite the whole project to Rust.".to_owned());
    }
    if test_files == 0 && test_signals == 0 && total_source_lines > 0 {
        advice.push("No test signals detected: freeze behavior with characterization/golden tests before porting any slice.".to_owned());
    }
    if let Some(dominant) = &dominant_language {
        if dominant != "Rust" {
            advice.push(format!(
                "{dominant} dominates ({total_source_lines} total source lines); sequence leaf modules first and the shell/UI last."
            ));
        }
    }
    if native_asset_files > 0 {
        advice.push(format!(
            "{native_asset_files} native/binary asset file(s) detected: plan FFI or bundling for assets instead of rewriting them."
        ));
    }
    if total_source_lines > 20_000 {
        advice.push("Large codebase: treat conversion as a multi-slice program (parse/format, core logic, adapters, then entry points), deleting each old slice only after the Rust path is green.".to_owned());
    } else if total_source_lines > 0 {
        advice.push("Small/medium scope: one well-tested Rust crate slice is a realistic first step; keep the old app calling it through a CLI/IPC/FFI boundary.".to_owned());
    }
    let migration = MigrationAssessment {
        total_source_lines,
        by_language,
        manifests: manifests.clone(),
        test_files,
        native_asset_files,
        advice,
    };
    let conversion_plan = build_conversion_plan(
        &summaries,
        &manifests,
        test_files,
        test_signals,
        parse_errors,
        native_asset_files,
    );
    let generated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(AnalysisReport {
        format_version: 1,
        workspace: root,
        generated_at,
        generated_label: format_unix_timestamp(generated_at),
        aggregate_hash: hex(&aggregate.finalize()),
        complete,
        files_scanned,
        total_lines,
        parse_errors,
        test_signals,
        test_files,
        diagnostics_errors: diag_errors,
        diagnostics_warnings: diag_warnings,
        diagnostics_available: diag_available,
        diagnostics_pending: diag_pending,
        positives,
        conversion_plan,
        model_summary: None,
        findings,
        total_findings,
        migration,
    })
}

fn extract_imports<'a>(line: &'a str, extension: &str) -> Vec<&'a str> {
    let trimmed = line.trim();
    let mut targets = Vec::new();
    match extension {
        "rs" => {
            if let Some(rest) = trimmed.strip_prefix("use ") {
                targets.push(rest.trim_end_matches(';').trim());
            } else if let Some(rest) = trimmed.strip_prefix("mod ") {
                targets.push(rest.trim_end_matches(';').trim());
            }
        }
        "py" | "pyi" => {
            if let Some(rest) = trimmed.strip_prefix("from ") {
                if let Some(module) = rest.split_whitespace().next() {
                    targets.push(module);
                }
            } else if let Some(rest) = trimmed.strip_prefix("import ") {
                for part in rest.split(',') {
                    if let Some(module) = part.trim().split_whitespace().next() {
                        targets.push(module);
                    }
                }
            }
        }
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" => {
            if trimmed.starts_with("import ") || trimmed.contains(" from ") {
                if let Some(start) = trimmed.find(['\'', '"']) {
                    if let Some(end) = trimmed[start + 1..].find(trimmed[start..].chars().next().unwrap_or('"')) {
                        targets.push(&trimmed[start + 1..start + 1 + end]);
                    }
                }
            }
            if let Some(start) = trimmed.find("require(") {
                let rest = &trimmed[start + "require(".len()..];
                if let Some(first) = rest.chars().next() {
                    if first == '\'' || first == '"' {
                        if let Some(end) = rest[1..].find(first) {
                            targets.push(&rest[1..1 + end]);
                        }
                    }
                }
            }
        }
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" => {
            if let Some(rest) = trimmed.strip_prefix("#include") {
                let rest = rest.trim();
                for delim in ['"', '<'] {
                    if let Some(stripped) = rest.strip_prefix(delim) {
                        let end_char = if delim == '"' { '"' } else { '>' };
                        if let Some(end) = stripped.find(end_char) {
                            targets.push(&stripped[..end]);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    targets.into_iter().filter(|target| !target.is_empty()).collect()
}

fn module_tokens(target: &str) -> HashSet<String> {
    target
        .to_lowercase()
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

fn build_conversion_plan(
    summaries: &[FileSummary],
    manifests: &[String],
    test_files: usize,
    test_signals: usize,
    parse_errors: usize,
    native_asset_files: usize,
) -> ConversionPlan {
    let stems: Vec<String> = summaries
        .iter()
        .map(|summary| {
            Path::new(&summary.relative_path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
        })
        .collect();
    let stem_set: HashSet<&str> = stems.iter().map(String::as_str).collect();

    let mut slices: Vec<ConversionSlice> = Vec::new();
    for (index, summary) in summaries.iter().enumerate() {
        if matches!(
            summary.language.as_str(),
            "Rust" | "Python" | "JavaScript" | "TypeScript" | "C" | "C++" | "Go" | "Java" | "Ruby" | "PHP"
        ) == false
        {
            continue;
        }
        let internal_imports = summary
            .imports
            .iter()
            .filter(|target| module_tokens(target).iter().any(|token| stem_set.contains(token.as_str())))
            .count();
        let stem = &stems[index];
        let referenced_by = summaries
            .iter()
            .enumerate()
            .filter(|(other_index, _)| *other_index != index)
            .filter(|(_, other)| {
                other
                    .imports
                    .iter()
                    .any(|target| module_tokens(target).contains(stem))
            })
            .count();
        let stem_lower = stem.clone();
        let has_counterpart_test = summaries.iter().any(|other| {
            other.relative_path.to_lowercase().contains(&stem_lower)
                && (other.relative_path.to_lowercase().contains("test")
                    || other.relative_path.to_lowercase().contains("spec"))
        });
        let has_tests = summary.test_signals > 0 || has_counterpart_test;
        let generated = summary.relative_path.to_lowercase().contains("generated")
            || summary.relative_path.to_lowercase().contains("/vendor/");
        let mut score: i64 = 0;
        if (50..=1_500).contains(&summary.lines) {
            score += 30;
        } else if summary.lines < 50 {
            score += 10;
        } else {
            score -= 20;
        }
        score -= internal_imports as i64 * 8;
        score -= referenced_by as i64 * 6;
        if has_tests {
            score += 20;
        }
        if summary.is_entrypoint {
            score -= 25;
        }
        if generated {
            score -= 40;
        }
        if summary.has_parse_error {
            score -= 50;
        }
        if matches!(summary.language.as_str(), "Rust" | "Python" | "Go") {
            score += 5;
        }
        if matches!(summary.language.as_str(), "TypeScript" | "JavaScript") && summary.relative_path.ends_with(".tsx") {
            score -= 15;
        }
        let mut rationale_parts = Vec::new();
        if summary.lines >= 50 && summary.lines <= 1_500 {
            rationale_parts.push("right-sized slice".to_owned());
        }
        if internal_imports == 0 {
            rationale_parts.push("no detected internal imports (leaf candidate)".to_owned());
        }
        if has_tests {
            rationale_parts.push("test signals present".to_owned());
        }
        if summary.is_entrypoint {
            rationale_parts.push("entry point — port late".to_owned());
        }
        if summary.has_parse_error {
            rationale_parts.push("parse errors — fix before porting".to_owned());
        }
        if rationale_parts.is_empty() {
            rationale_parts.push("ranked by size and coupling heuristics".to_owned());
        }
        slices.push(ConversionSlice {
            path: summary.relative_path.clone(),
            language: summary.language.clone(),
            lines: summary.lines,
            internal_imports,
            referenced_by,
            has_tests,
            score,
            rationale: rationale_parts.join("; "),
        });
    }
    slices.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.lines.cmp(&right.lines))
            .then_with(|| left.path.cmp(&right.path))
    });
    slices.truncate(5);

    let mut blockers: Vec<String> = Vec::new();
    if parse_errors > 0 {
        blockers.push(format!("{parse_errors} file(s) have parse errors; fix or exclude them before porting."));
    }
    if test_files == 0 && test_signals == 0 {
        blockers.push("No test signals detected; freeze behavior with characterization tests first.".to_owned());
    }
    if native_asset_files > 0 {
        blockers.push(format!("{native_asset_files} native/binary asset(s) need an FFI/bundling plan."));
    }
    if !manifests.iter().any(|name| name == "Cargo.toml") {
        blockers.push("No Cargo.toml yet; create the Rust crate skeleton and test harness first.".to_owned());
    }

    let mut sequence: Vec<String> = Vec::new();
    if test_files == 0 && test_signals == 0 {
        sequence.push("Freeze behavior with characterization/golden tests for the first slice.".to_owned());
    } else {
        sequence.push("Keep the existing test suite as the porting contract.".to_owned());
    }
    if let Some(first) = slices.first() {
        sequence.push(format!(
            "Port first slice `{}` behind a CLI/IPC/FFI boundary, translating its tests first.",
            first.path
        ));
    }
    sequence.push("Port leaf pure-logic slices in ranked order; move adapters (IO/network/DB) after cores are green.".to_owned());
    sequence.push("Move entry points/shell/UI last; delete each old slice only after Rust tests pass.".to_owned());

    ConversionPlan {
        strategy: if manifests.iter().any(|name| name == "Cargo.toml") {
            "incremental Rust expansion".to_owned()
        } else {
            "strangler-fig migration to Rust".to_owned()
        },
        slices,
        blockers,
        sequence,
    }
}

fn summarize_diagnostics(
    workspace: &Workspace,
    diagnostics: &SharedDiagnostics,
    findings: &mut Vec<Finding>,
) -> (bool, bool, usize, usize) {
    let store: std::sync::RwLockReadGuard<'_, DiagnosticStore> = read_store(diagnostics);
    let status = store.status();
    let available = status.is_running();
    let pending = store.publication_pending(None);
    let errors = store.problems(None, SeverityFilter::Error, 500);
    let warnings = store.problems(None, SeverityFilter::Warning, 500);
    let error_count = errors.len();
    let warning_count = warnings.len();
    drop(store);

    if !available {
        findings.push(make_finding(
            Severity::Info,
            "build",
            "diagnostics_unavailable",
            "Language-server diagnostics unavailable",
            "rust-analyzer is not running, so build health is unknown rather than clean.",
            None,
            None,
            None,
            None,
        ));
        return (false, pending, error_count, warning_count);
    }
    if pending {
        findings.push(make_finding(
            Severity::Info,
            "build",
            "diagnostics_pending",
            "Diagnostics still pending",
            "rust-analyzer has not published results for the latest editor versions yet.",
            None,
            None,
            None,
            None,
        ));
    }
    for problem in errors.iter().take(50) {
        findings.push(make_finding(
            Severity::Risk,
            "build",
            "lsp_error",
            "Language-server error",
            &problem.diagnostic.message,
            Some(workspace.display_path(&problem.path)),
            Some(problem.diagnostic.range.start.line as usize + 1),
            Some(problem.diagnostic.range.start.character as usize + 1),
            Some(cap_evidence(&problem.diagnostic.message)),
        ));
    }
    if warning_count > 0 {
        findings.push(make_finding(
            Severity::Warning,
            "build",
            "lsp_warnings",
            "Language-server warnings present",
            &format!("{warning_count} warning(s) reported; see the Problems panel for details."),
            None,
            None,
            None,
            None,
        ));
    }
    (available, pending, error_count, warning_count)
}

fn find_secret_files(workspace: &Workspace) -> Vec<String> {
    let root = workspace.root().to_path_buf();
    let mut found = Vec::new();
    for entry in WalkBuilder::new(&root)
        .hidden(false)
        .require_git(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .follow_links(false)
        .max_depth(Some(6))
        .filter_entry(|entry| {
            !matches!(
                entry.path().file_name().and_then(|name| name.to_str()),
                Some(".git" | "target" | "node_modules")
            )
        })
        .build()
        .filter_map(Result::ok)
    {
        if entry.file_type().is_some_and(|kind| kind.is_file()) {
            let path = entry.path();
            if is_secret_filename(path) {
                found.push(workspace.display_path(path));
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

fn is_secret_filename(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name == ".env"
        || name.starts_with(".env.")
        || name == "id_rsa"
        || name == "id_ed25519"
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.contains("secret")
        || name.contains("credential")
}

fn is_native_asset(extension: &str) -> bool {
    matches!(
        extension,
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "pdf"
            | "zip"
            | "tar"
            | "gz"
            | "exe"
            | "dll"
            | "so"
            | "dylib"
            | "a"
            | "o"
            | "class"
            | "jar"
            | "wasm"
    )
}

fn language_label(extension: &str) -> &'static str {
    match extension {
        "rs" => "Rust",
        "py" | "pyi" => "Python",
        "js" | "mjs" | "cjs" | "jsx" => "JavaScript",
        "ts" | "tsx" => "TypeScript",
        "json" => "JSON",
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "C++",
        "go" => "Go",
        "java" => "Java",
        "rb" => "Ruby",
        "php" => "PHP",
        "sh" | "bash" | "zsh" => "Shell",
        "md" => "Markdown",
        "toml" => "TOML",
        "html" => "HTML",
        "css" => "CSS",
        _ => "Other",
    }
}

fn is_test_signal(line: &str) -> bool {
    line.contains("#[test]")
        || line.contains("#[tokio::test]")
        || line.contains("def test_")
        || line.contains("fn test_")
        || line.contains("func Test")
        || line.trim_start().starts_with("test(")
        || line.trim_start().starts_with("it(")
        || line.contains("@Test")
}

fn content_contains_test_module(content: &str) -> bool {
    content.contains("#[cfg(test)]") || content.contains("#[test]")
}

fn todo_marker(line: &str) -> Option<&'static str> {
    for marker in ["TODO", "FIXME", "HACK", "XXX"] {
        if line.contains(marker) {
            return Some(marker);
        }
    }
    None
}

fn cap_evidence(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= MAX_EVIDENCE_CHARS {
        trimmed.to_owned()
    } else {
        let mut capped: String = trimmed.chars().take(MAX_EVIDENCE_CHARS).collect();
        capped.push('…');
        capped
    }
}

fn make_finding(
    severity: Severity,
    category: &str,
    kind: &str,
    title: &str,
    detail: &str,
    path: Option<String>,
    line: Option<usize>,
    column: Option<usize>,
    evidence: Option<String>,
) -> Finding {
    let key = format!(
        "{category}|{kind}|{}|{}|{}",
        path.as_deref().unwrap_or_default(),
        line.map(|value| value.to_string()).unwrap_or_default(),
        title
    );
    Finding {
        id: format!("F-{}", &content_hash(&key)[..12]),
        severity,
        category: category.to_owned(),
        title: title.to_owned(),
        detail: detail.to_owned(),
        path,
        line,
        column,
        evidence,
    }
}

fn info_finding(category: &str, kind: &str, title: &str, detail: &str) -> Finding {
    make_finding(
        Severity::Info,
        category,
        kind,
        title,
        detail,
        None,
        None,
        None,
        None,
    )
}

fn content_hash(content: &str) -> String {
    hex(&Sha256::digest(content.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn format_unix_timestamp(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let day_seconds = seconds % 86_400;
    let (hour, minute) = (day_seconds / 3_600, (day_seconds % 3_600) / 60);
    // Civil-from-days algorithm (Howard Hinnant), public domain formula shape.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100 + yoe / 400);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

#[derive(Clone, Debug)]
pub struct AnalyzerStore {
    root: PathBuf,
}

impl AnalyzerStore {
    pub fn new() -> Self {
        let root = std::env::var_os("FORGE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                ProjectDirs::from("dev", "Forge", "Forge")
                    .map(|directories| directories.data_local_dir().to_path_buf())
            })
            .unwrap_or_else(|| PathBuf::from(".forge"))
            .join("analyzer");
        Self { root }
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn save(&self, report: &AnalysisReport) -> Result<(), String> {
        let workspace = report
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| report.workspace.clone());
        let directory = self.workspace_dir(&workspace, true)?;
        let path = directory.join("latest.json");
        // Rotate the current latest into previous.json for trend diffs
        // (best-effort: a failed rotation must not lose the new report).
        if path.is_file() {
            let _ = fs::copy(&path, directory.join("previous.json"));
        }
        let text = serde_json::to_string_pretty(report)
            .map_err(|error| format!("failed to encode analysis report: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .map_err(|error| format!("failed to write analysis report: {error}"))?;
            file.write_all(text.as_bytes())
                .map_err(|error| format!("failed to write analysis report: {error}"))?;
            file.sync_all()
                .map_err(|error| format!("failed to sync analysis report: {error}"))?;
        }
        #[cfg(not(unix))]
        {
            crate::document::atomic_write(&path, &text).map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub fn load_latest(&self, workspace: &Workspace) -> Option<AnalysisReport> {
        self.load_report(workspace, "latest.json")
    }

    /// The report superseded by the current latest (trend baseline).
    pub fn load_previous(&self, workspace: &Workspace) -> Option<AnalysisReport> {
        self.load_report(workspace, "previous.json")
    }

    fn load_report(&self, workspace: &Workspace, file_name: &str) -> Option<AnalysisReport> {
        let root = workspace.root().canonicalize().ok()?;
        let directory = self.workspace_dir(&root, false).ok()?;
        let path = directory.join(file_name);
        if fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
            return None;
        }
        let text = fs::read_to_string(path).ok()?;
        let report: AnalysisReport = serde_json::from_str(&text).ok()?;
        if report.format_version != 1 {
            return None;
        }
        let saved_workspace = report.workspace.canonicalize().ok()?;
        (saved_workspace == root).then_some(report)
    }

    fn workspace_dir(&self, workspace: &Path, create: bool) -> Result<PathBuf, String> {
        if create {
            ensure_private_dir(&self.root)?;
        }
        let canonical_root = self
            .root
            .canonicalize()
            .map_err(|error| format!("failed to resolve analyzer directory: {error}"))?;
        let directory = canonical_root.join(workspace_key(workspace));
        if create {
            ensure_private_dir(&directory)?;
        } else if !directory.is_dir() {
            return Err("analyzer directory does not exist".to_owned());
        }
        if fs::symlink_metadata(&directory)
            .map_err(|error| error.to_string())?
            .file_type()
            .is_symlink()
        {
            return Err("analyzer workspace directory is a symbolic link".to_owned());
        }
        let canonical = directory
            .canonicalize()
            .map_err(|error| format!("failed to resolve analyzer directory: {error}"))?;
        if canonical.parent() != Some(canonical_root.as_path()) {
            return Err("analyzer directory escapes the analyzer store".to_owned());
        }
        Ok(canonical)
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|error| format!("failed to create analyzer directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("failed to restrict analyzer directory: {error}"))?;
    }
    Ok(())
}

fn workspace_key(workspace: &Path) -> String {
    Sha256::digest(workspace.to_string_lossy().as_bytes())[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone, Debug)]
pub struct SummaryConfig {
    pub host: String,
    pub model: String,
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            host: std::env::var("OLLAMA_HOST")
                .unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned()),
            model: std::env::var("FORGE_MODEL").unwrap_or_else(|_| "qwen3-coder:30b".to_owned()),
        }
    }
}

#[derive(Debug)]
pub struct SummaryEvent {
    pub aggregate_hash: String,
    pub result: Result<String, String>,
}

pub struct SummaryHandle {
    sender: std::sync::mpsc::Sender<SummaryEvent>,
    receiver: std::sync::mpsc::Receiver<SummaryEvent>,
    running: bool,
}

impl SummaryHandle {
    pub fn new() -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        Self {
            sender,
            receiver,
            running: false,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn try_recv(&self) -> Result<SummaryEvent, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn submit(&mut self, config: SummaryConfig, report: AnalysisReport, context: egui::Context) {
        if self.running {
            return;
        }
        self.running = true;
        let sender = self.sender.clone();
        let aggregate_hash = report.aggregate_hash.clone();
        std::thread::spawn(move || {
            let result = summarize_report(&config, &report);
            let _ = sender.send(SummaryEvent {
                aggregate_hash,
                result,
            });
            context.request_repaint();
        });
    }

    pub fn note_finished(&mut self) {
        self.running = false;
    }
}

pub fn build_summary_prompt(report: &AnalysisReport) -> String {
    let findings: Vec<serde_json::Value> = report
        .findings
        .iter()
        .take(100)
        .map(|finding| {
            serde_json::json!({
                "id": finding.id,
                "severity": finding.severity.label(),
                "category": finding.category,
                "title": finding.title,
                "detail": finding.detail,
                "path": finding.path,
                "line": finding.line,
                "evidence": if finding.category == "secrets" { Value::Null } else { finding.evidence.clone().map(Value::String).unwrap_or(Value::Null) },
            })
        })
        .collect();
    let payload = serde_json::json!({
        "generated_label": report.generated_label,
        "complete": report.complete,
        "files_scanned": report.files_scanned,
        "total_lines": report.total_lines,
        "parse_errors": report.parse_errors,
        "test_signals": report.test_signals,
        "diagnostics": {
            "available": report.diagnostics_available,
            "pending": report.diagnostics_pending,
            "errors": report.diagnostics_errors,
            "warnings": report.diagnostics_warnings,
        },
        "positives": report.positives,
        "migration": report.migration,
        "findings": findings,
    });
    format!(
        "You are summarizing a deterministic project analysis for a code editor. Use ONLY the JSON evidence below. Write exactly these sections: ## Good, ## Needs attention, ## Risky, ## Unknowns, ## Rust conversion. Every factual claim must cite an exact finding ID from the JSON in square brackets, or a named metric from the JSON. Never invent a citation ID. Do not invent files, lines, causes, or fixes not present in the evidence. If evidence is missing, say unknown. For Rust conversion, recommend the first slice and sequence only from the migration metrics. Keep it under 500 words.\n\n{payload}",
        payload = serde_json::to_string_pretty(&payload).unwrap_or_default()
    )
}

pub fn summarize_report(config: &SummaryConfig, report: &AnalysisReport) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .map_err(|error| format!("failed to build summary client: {error}"))?;
    let host = config.host.trim().trim_end_matches('/');
    let url = if host.ends_with("/api") {
        format!("{host}/chat")
    } else {
        format!("{host}/api/chat")
    };
    let payload = serde_json::json!({
        "model": config.model,
        "stream": false,
        "messages": [
            {"role": "system", "content": "Summarize only the supplied deterministic evidence. Cite finding IDs for every factual claim."},
            {"role": "user", "content": build_summary_prompt(report)},
        ],
        "options": {"temperature": 0.2, "num_predict": 900},
    });
    let response = client
        .post(url)
        .json(&payload)
        .send()
        .map_err(|error| format!("could not reach Ollama at {}: {error}", config.host))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("failed to read summary response: {error}"))?;
    if !status.is_success() {
        return Err(format!("Ollama returned HTTP {status}: {}", body.trim()));
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&body).map_err(|error| format!("invalid summary JSON: {error}"))?;
    let text = parsed["message"]["content"].as_str().unwrap_or_default().trim();
    if text.is_empty() {
        return Err("summary model returned no text".to_owned());
    }
    let text = strip_unverified_citations(text, report);
    let mut capped: String = text.chars().take(6_000).collect();
    if text.chars().count() > 6_000 {
        capped.push('…');
    }
    Ok(capped)
}

fn strip_unverified_citations(text: &str, report: &AnalysisReport) -> String {
    let valid: HashSet<&str> = report.findings.iter().map(|finding| finding.id.as_str()).collect();
    let mut result = text.to_owned();
    let mut removed: Vec<String> = Vec::new();
    let mut search_from = 0;
    while let Some(start) = result[search_from..].find("[F-") {
        let start = search_from + start;
        let Some(end_offset) = result[start..].find(']') else {
            break;
        };
        let end = start + end_offset;
        let token = &result[start + 1..end];
        if !valid.contains(token) {
            removed.push(token.to_owned());
            result.replace_range(start..=end, "");
        } else {
            search_from = end + 1;
        }
        if search_from >= result.len() {
            break;
        }
    }
    if !removed.is_empty() {
        result.push_str(&format!(
            "\n\n(Note: removed unverified model citation(s): {})",
            removed.join(", ")
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::DiagnosticStore;
    use std::fs;

    #[test]
    fn conversion_plan_ranks_leaf_tested_slice_first() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let util_body = "def normalize(value):\n    return value.strip().lower()\n";
        fs::write(root.join("src/util.py"), util_body.repeat(30)).unwrap();
        fs::write(
            root.join("src/test_util.py"),
            "def test_normalize():\n    assert normalize(' A ') == 'a'\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.py"),
            "from util import normalize\n\ndef main():\n    print(normalize(' A '))\n",
        )
        .unwrap();
        fs::write(root.join("src/huge.py"), "# filler\n".repeat(2_500)).unwrap();

        let workspace = Workspace::new(&root).unwrap();
        let diagnostics = DiagnosticStore::shared();
        let report = analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.conversion_plan.strategy, "strangler-fig migration to Rust");
        assert_eq!(report.conversion_plan.slices[0].path, "src/util.py");
        assert!(report.conversion_plan.slices[0].has_tests);
        assert!(report.conversion_plan.sequence.iter().any(|step| step.contains("Port first slice")));
        assert!(report.conversion_plan.blockers.iter().any(|blocker| blocker.contains("Cargo.toml")));
    }

    #[test]
    fn timestamp_formatter_matches_known_date() {
        assert_eq!(format_unix_timestamp(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_unix_timestamp(1_700_000_000), "2023-11-14 22:13 UTC");
    }

    #[test]
    fn deterministic_scan_reports_evidence_without_reading_secrets() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("README.md"), "# Fixture\n").unwrap();
        fs::write(root.join(".env"), "MADE_UP_SECRET_SENTINEL=do-not-leak\n").unwrap();
        let long_fn = format!("fn huge() {{\n{} }}\n", "    let x = 1;\n".repeat(160));
        fs::write(
            root.join("src/main.rs"),
            format!(
                "fn main() {{\n    // TODO: replace placeholder\n    let value = unsafe {{ std::mem::transmute::<u8, u8>(1) }};\n    let _ = value.unwrap();\n}}\n{long_fn}"
            ),
        )
        .unwrap();
        fs::write(root.join("src/broken.py"), "def broken(:\n    pass\n").unwrap();
        fs::write(root.join("src/example.py"), "def test_answer():\n    assert answer() == 42\n").unwrap();

        let workspace = Workspace::new(&root).unwrap();
        let diagnostics = DiagnosticStore::shared();
        let report = analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();
        let debug = format!("{report:?}");
        assert!(!debug.contains("MADE_UP_SECRET_SENTINEL"), "secret contents leaked into report");
        assert!(report.findings.iter().any(|finding| finding.title.contains("Secret-looking")));
        assert!(report.findings.iter().any(|finding| finding.title.contains("parse error")));
        assert!(report.findings.iter().any(|finding| finding.title.contains("TODO")));
        assert!(report.findings.iter().any(|finding| finding.title.contains("unsafe")));
        assert!(report.findings.iter().any(|finding| finding.title.contains("Long declaration")));
        assert!(report.test_signals >= 1);
        assert!(report.migration.by_language.contains_key("Python"));
        assert!(!report.diagnostics_available);
        assert!(report.findings.iter().any(|finding| finding.title.contains("diagnostics unavailable")));
        assert!(report.migration.advice.iter().any(|advice| advice.contains("slice")));
    }

    #[test]
    fn unverified_model_citations_are_stripped() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() { /* TODO: x */ }\n").unwrap();
        let workspace = Workspace::new(&root).unwrap();
        let diagnostics = DiagnosticStore::shared();
        let report = analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();
        let valid_id = report.findings.first().map(|finding| finding.id.clone()).unwrap_or_default();
        let cleaned = strip_unverified_citations(
            &format!("Real [{valid_id}] and fake [F-123abc]."),
            &report,
        );
        assert!(cleaned.contains(&valid_id));
        assert!(!cleaned.contains("[F-123abc]"));
        assert!(cleaned.contains("removed unverified"));
    }

    fn finding(id: &str, category: &str, title: &str, path: Option<&str>) -> Finding {
        Finding {
            id: id.to_owned(),
            severity: Severity::Warning,
            category: category.to_owned(),
            title: title.to_owned(),
            detail: String::new(),
            path: path.map(str::to_owned),
            line: None,
            column: None,
            evidence: None,
        }
    }

    fn report_with(findings: Vec<Finding>, label: &str) -> AnalysisReport {
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let diagnostics = DiagnosticStore::shared();
        let mut report =
            analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();
        std::mem::forget(directory);
        report.findings = findings;
        report.generated_label = label.to_owned();
        report
    }

    #[test]
    fn trend_between_counts_new_fixed_and_persistent() {
        let previous = report_with(
            vec![
                finding("F-1", "todo", "Resolve TODO", Some("src/a.rs")),
                finding("F-2", "risk", "Long function", Some("src/a.rs")),
                finding("F-3", "risk", "Long function", Some("src/a.rs")),
            ],
            "prev",
        );
        let current = report_with(
            vec![
                finding("F-9", "risk", "Long function", Some("src/a.rs")),
                finding("F-8", "parse", "Parse error", Some("src/b.rs")),
            ],
            "curr",
        );
        let trend = trend_between(&previous, &current);
        // One of the two identical "Long function" findings persists, the
        // other is fixed; TODO fixed; parse error is new. Per-run ids
        // (F-9 vs F-2/F-3) intentionally differ and must not matter.
        assert_eq!(trend.persistent_count, 1);
        assert_eq!(trend.fixed_count, 2);
        assert_eq!(trend.new_count, 1);
        assert!(trend.new[0].contains("Parse error"), "{:?}", trend.new);
        assert!(trend.fixed.iter().any(|f| f.contains("Resolve TODO")));
        assert_eq!(trend.previous_label, "prev");
        assert_eq!(trend.current_label, "curr");
    }

    #[test]
    fn store_rotates_previous_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() { /* TODO: improve */ }\n").unwrap();
        let workspace = Workspace::new(&root).unwrap();
        let diagnostics = DiagnosticStore::shared();
        let store = AnalyzerStore::with_root(directory.path().join("analyzer-store"));

        let first =
            analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();
        store.save(&first).unwrap();
        assert!(store.load_previous(&workspace).is_none());

        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        let second =
            analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();
        store.save(&second).unwrap();
        assert_eq!(
            store.load_latest(&workspace).unwrap().aggregate_hash,
            second.aggregate_hash
        );
        assert_eq!(
            store.load_previous(&workspace).unwrap().aggregate_hash,
            first.aggregate_hash
        );
        let trend = trend_between(
            &store.load_previous(&workspace).unwrap(),
            &store.load_latest(&workspace).unwrap(),
        );
        assert!(trend.fixed_count >= 1, "TODO finding should be fixed: {trend:?}");
    }

    #[test]
    fn reports_persist_owner_only_and_summary_prompt_excludes_secret_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("README.md"), "# Fixture\n").unwrap();
        fs::write(root.join(".env"), "MADE_UP_SECRET_SENTINEL=do-not-leak\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() { /* TODO: improve */ }\n").unwrap();
        let workspace = Workspace::new(&root).unwrap();
        let diagnostics = DiagnosticStore::shared();
        let report = analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();

        let prompt = build_summary_prompt(&report);
        assert!(prompt.contains(&report.findings[0].id));
        assert!(prompt.contains("exact finding ID"));
        assert!(!prompt.contains("MADE_UP_SECRET_SENTINEL"));

        let store_root = directory.path().join("analyzer-store");
        let store = AnalyzerStore::with_root(store_root.clone());
        store.save(&report).unwrap();
        let loaded = store.load_latest(&workspace).unwrap();
        assert_eq!(loaded.aggregate_hash, report.aggregate_hash);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let key = workspace_key(&root);
            let dir_mode = fs::metadata(store_root.join(&key)).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(store_root.join(&key).join("latest.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
    }
}
