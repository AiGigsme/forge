use std::{
    fs,
    path::{Path, PathBuf},
};

use ignore::WalkBuilder;
use lsp_types::NumberOrString;
use serde_json::{Value, json};

use crate::{
    command::CommandRequest,
    diagnostics::{DiagnosticStore, SeverityFilter},
    document::atomic_write,
    proposal::{EditBatch, EditProposal},
};

/// Editor/tool read cap. Files above this (and binary files) open as
/// read-only previews in the app instead of editable buffers (0.23).
const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
const MAX_TOOL_OUTPUT_CHARS: usize = 50_000;
const MAX_TREE_NODES: usize = 2_000;

#[derive(Clone, Debug)]
pub struct Workspace {
    root: PathBuf,
    /// Fail-closed indexing gate (Forge 0.19): semantic search builds a
    /// local embedding index over workspace files, so it stays off until
    /// the app marks the workspace trusted. Exact tools are unaffected.
    indexing_allowed: bool,
}

#[derive(Clone, Debug)]
pub struct SearchMatch {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct FileNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub children: Vec<FileNode>,
}

#[derive(Debug)]
pub struct ToolExecution {
    pub output: String,
    pub proposal: Option<EditProposal>,
    pub batch: Option<EditBatch>,
    pub command: Option<CommandRequest>,
    pub stop_for_review: bool,
}

impl ToolExecution {
    fn output(value: Value) -> Self {
        Self {
            output: bounded_output(&value.to_string()),
            proposal: None,
            batch: None,
            command: None,
            stop_for_review: false,
        }
    }

    fn proposal(proposal: EditProposal) -> Self {
        let output = json!({
            "status": "staged_for_human_review",
            "path": proposal.display_path,
            "message": "No file has been changed. Stop this agent turn and wait for the user to accept or reject the proposal."
        });
        Self {
            output: bounded_output(&output.to_string()),
            proposal: Some(proposal),
            batch: None,
            command: None,
            stop_for_review: true,
        }
    }

    fn batch(batch: EditBatch) -> Self {
        let output = json!({
            "status": "staged_for_human_review",
            "files": batch.proposals.iter().map(|proposal| proposal.display_path.as_str()).collect::<Vec<_>>(),
            "message": "No files have been changed. Stop this agent turn and wait for the user to accept or reject the coordinated batch."
        });
        Self {
            output: bounded_output(&output.to_string()),
            proposal: None,
            batch: Some(batch),
            command: None,
            stop_for_review: true,
        }
    }

    fn command(command: CommandRequest) -> Self {
        let output = json!({
            "status": "staged_for_human_approval",
            "command": command.command_line(),
            "message": "No command has run. Stop this agent turn and wait for an editor event containing approval and execution results."
        });
        Self {
            output: bounded_output(&output.to_string()),
            proposal: None,
            batch: None,
            command: Some(command),
            stop_for_review: true,
        }
    }
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, String> {
        let root = root
            .as_ref()
            .canonicalize()
            .map_err(|error| format!("cannot open workspace: {error}"))?;
        if !root.is_dir() {
            return Err(format!("workspace is not a directory: {}", root.display()));
        }
        if root.parent().is_none() {
            // Walking the filesystem root as a workspace is pathological
            // (the ignore crate's walker panics on a `/` walk root, and the
            // tree is meaningless). Direct users to a project folder.
            return Err(
                "refusing to open the filesystem root as a workspace — choose a project folder"
                    .to_owned(),
            );
        }
        Ok(Self {
            root,
            indexing_allowed: false,
        })
    }

    pub fn set_indexing_allowed(&mut self, allowed: bool) {
        self.indexing_allowed = allowed;
    }

    pub fn indexing_allowed(&self) -> bool {
        self.indexing_allowed
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn display_path(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// Resolve both relative model paths and absolute UI paths, rejecting any
    /// existing symlink or future parent that escapes the workspace.
    pub fn resolve(&self, path: &Path) -> Result<PathBuf, String> {
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };

        let resolved = if candidate.exists() {
            candidate
                .canonicalize()
                .map_err(|error| format!("cannot resolve {}: {error}", candidate.display()))?
        } else {
            let parent = candidate
                .parent()
                .ok_or_else(|| "path has no parent directory".to_owned())?;
            let parent = parent
                .canonicalize()
                .map_err(|error| format!("cannot resolve {}: {error}", parent.display()))?;
            let file_name = candidate
                .file_name()
                .ok_or_else(|| "path has no file name".to_owned())?;
            parent.join(file_name)
        };

        if !resolved.starts_with(&self.root) {
            return Err("path escapes the opened workspace".to_owned());
        }
        Ok(resolved)
    }

    pub fn read_file(&self, path: &Path) -> Result<String, String> {
        let path = self.resolve(path)?;
        let metadata = fs::metadata(&path)
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!("not a file: {}", self.display_path(&path)));
        }
        if metadata.len() > MAX_READ_BYTES {
            return Err(format!(
                "file exceeds the {} KiB editor/tool limit",
                MAX_READ_BYTES / 1024
            ));
        }
        let bytes = fs::read(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8 text".to_owned())
    }

    pub fn read_optional(&self, path: &Path) -> Result<Option<String>, String> {
        let path = self.resolve(path)?;
        if !path.exists() {
            return Ok(None);
        }
        self.read_file(&path).map(Some)
    }

    pub fn write_file(&self, path: &Path, text: &str) -> Result<(), String> {
        let path = self.resolve(path)?;
        atomic_write(&path, text).map_err(|error| error.to_string())
    }

    pub fn delete_file(&self, path: &Path) -> Result<(), String> {
        let path = self.resolve(path)?;
        fs::remove_file(&path)
            .map_err(|error| format!("failed to delete {}: {error}", path.display()))
    }

    /// Validate a workspace-relative path for creation and return its
    /// absolute target. The nearest existing ancestor must canonicalize
    /// inside the workspace (symlink-safe); missing intermediate segments
    /// are appended lexically and re-checked against the root.
    fn creatable_target(&self, relative: &str) -> Result<PathBuf, String> {
        let relative = relative.trim();
        if relative.is_empty() {
            return Err("enter a file or folder name".to_owned());
        }
        let candidate = Path::new(relative);
        if candidate.is_absolute() {
            return Err("path must be relative to the workspace".to_owned());
        }
        let mut components = candidate.components();
        let mut has_normal = false;
        for component in &mut components {
            match component {
                std::path::Component::Normal(_) => has_normal = true,
                _ => {
                    return Err(format!(
                        "path must be a plain workspace-relative path: {relative}"
                    ))
                }
            }
        }
        if !has_normal {
            return Err("path must name a file or folder".to_owned());
        }
        // Walk up to the nearest existing ancestor and canonicalize it.
        let mut ancestor = self.root.join(candidate);
        let mut missing: Vec<std::ffi::OsString> = Vec::new();
        while !ancestor.exists() {
            match ancestor.file_name() {
                Some(name) => missing.push(name.to_owned()),
                None => return Err(format!("path has no file name: {relative}")),
            }
            if !ancestor.pop() {
                return Err(format!("path escapes the workspace: {relative}"));
            }
        }
        let mut target = ancestor
            .canonicalize()
            .map_err(|error| format!("cannot resolve {relative}: {error}"))?;
        if !target.starts_with(&self.root) {
            return Err("path escapes the workspace".to_owned());
        }
        for name in missing.iter().rev() {
            target.push(name);
        }
        if !target.starts_with(&self.root) {
            return Err("path escapes the workspace".to_owned());
        }
        Ok(target)
    }

    /// Create a new empty file at a workspace-relative path, creating any
    /// missing parent folders. Refuses to overwrite anything existing.
    pub fn create_file(&self, relative: &str) -> Result<PathBuf, String> {
        let target = self.creatable_target(relative)?;
        if fs::symlink_metadata(&target).is_ok() {
            return Err(format!("already exists: {}", self.display_path(&target)));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                format!("failed to create parent folder {}: {error}", parent.display())
            })?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|error| {
                format!("failed to create {}: {error}", self.display_path(&target))
            })?;
        Ok(target)
    }

    /// Create a folder (and missing parents) at a workspace-relative path.
    /// Refuses if the target already exists.
    pub fn create_dir(&self, relative: &str) -> Result<PathBuf, String> {
        let target = self.creatable_target(relative)?;
        if fs::symlink_metadata(&target).is_ok() {
            return Err(format!("already exists: {}", self.display_path(&target)));
        }
        fs::create_dir_all(&target).map_err(|error| {
            format!("failed to create folder {}: {error}", self.display_path(&target))
        })?;
        Ok(target)
    }

    /// Like `resolve`, but the final component is preserved lexically so a
    /// symlink itself (not its target) is addressed. Its parent must exist.
    fn resolve_link_preserving(&self, path: &Path) -> Result<PathBuf, String> {
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let parent = candidate
            .parent()
            .ok_or_else(|| "path has no parent directory".to_owned())?;
        let parent = parent
            .canonicalize()
            .map_err(|error| format!("cannot resolve {}: {error}", candidate.display()))?;
        if !parent.starts_with(&self.root) {
            return Err("path escapes the opened workspace".to_owned());
        }
        let file_name = candidate
            .file_name()
            .ok_or_else(|| "path has no file name".to_owned())?;
        Ok(parent.join(file_name))
    }

    /// Rename/move `from` (absolute or relative, resolved inside the
    /// workspace) to `to` (resolved the same way; its parent must exist).
    /// Refuses to overwrite an existing target.
    pub fn rename_path(&self, from: &Path, to: &Path) -> Result<PathBuf, String> {
        let from = self.resolve_link_preserving(from)?;
        if from == self.root {
            return Err("cannot rename the workspace root".to_owned());
        }
        let to = self.resolve(to)?;
        if from == to {
            return Err("source and destination are the same".to_owned());
        }
        if fs::symlink_metadata(&to).is_ok() {
            return Err(format!(
                "destination already exists: {}",
                self.display_path(&to)
            ));
        }
        fs::rename(&from, &to).map_err(|error| {
            format!(
                "failed to rename {} to {}: {error}",
                self.display_path(&from),
                self.display_path(&to)
            )
        })?;
        Ok(to)
    }

    /// Delete a file, a symlink (the link itself, never its target), or an
    /// *empty* folder. Non-empty folders are refused — use the terminal
    /// for recursive deletion.
    pub fn delete_path(&self, path: &Path) -> Result<(), String> {
        let resolved = self.resolve_link_preserving(path)?;
        if resolved == self.root {
            return Err("cannot delete the workspace root".to_owned());
        }
        let metadata = fs::symlink_metadata(&resolved)
            .map_err(|error| format!("cannot inspect {}: {error}", resolved.display()))?;
        if metadata.file_type().is_dir() {
            fs::remove_dir(&resolved).map_err(|error| {
                format!(
                    "cannot delete folder {} (only empty folders can be deleted here): {error}",
                    self.display_path(&resolved)
                )
            })
        } else {
            fs::remove_file(&resolved)
                .map_err(|error| format!("failed to delete {}: {error}", resolved.display()))
        }
    }

    pub fn scan_tree(&self) -> FileNode {
        let mut remaining = MAX_TREE_NODES;
        FileNode {
            name: self
                .root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.root.display().to_string()),
            path: self.root.clone(),
            is_dir: true,
            children: self.scan_children(&self.root, &mut remaining),
        }
    }

    fn scan_children(&self, directory: &Path, remaining: &mut usize) -> Vec<FileNode> {
        if *remaining == 0 {
            return Vec::new();
        }

        let mut entries: Vec<_> = WalkBuilder::new(directory)
            .min_depth(Some(1))
            .max_depth(Some(1))
            .hidden(false)
            .require_git(false)
            .follow_links(false)
            .filter_entry(|entry| !is_ignored_directory(entry.path()))
            .build()
            .filter_map(Result::ok)
            .map(|entry| entry.into_path())
            .collect();
        entries.sort_by_key(|path| (!path.is_dir(), path.file_name().map(|name| name.to_owned())));

        let mut nodes = Vec::new();
        for path in entries {
            if *remaining == 0 {
                break;
            }
            *remaining -= 1;
            let is_dir = path.is_dir();
            let children = if is_dir {
                self.scan_children(&path, remaining)
            } else {
                Vec::new()
            };
            nodes.push(FileNode {
                name: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string()),
                path,
                is_dir,
                children,
            });
        }
        nodes
    }

    pub fn list_all_files(&self, limit: usize) -> Result<Vec<PathBuf>, String> {
        Ok(self.walk_files(self.root(), limit.clamp(1, 20_000))?.0)
    }

    pub fn search_workspace(
        &self,
        query: &str,
        path: &Path,
        limit: usize,
        case_sensitive: bool,
    ) -> Result<(Vec<SearchMatch>, bool), String> {
        if query.is_empty() {
            return Err("query cannot be empty".to_owned());
        }
        if query.len() > 1_000 {
            return Err("query is too long".to_owned());
        }
        let path = self.resolve(path)?;
        let limit = limit.clamp(1, 500);
        let needle = if case_sensitive {
            query.to_owned()
        } else {
            query.to_lowercase()
        };
        let (files, _) = self.walk_files(&path, 10_000)?;
        let mut matches = Vec::new();
        let mut truncated = false;

        'files: for file in files {
            let Ok(metadata) = fs::metadata(&file) else {
                continue;
            };
            if metadata.len() > MAX_SEARCH_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = fs::read(&file) else {
                continue;
            };
            let Ok(content) = String::from_utf8(bytes) else {
                continue;
            };
            for (index, line) in content.lines().enumerate() {
                let location = if case_sensitive {
                    line.find(&needle)
                } else {
                    line.to_lowercase().find(&needle)
                };
                if let Some(byte_column) = location {
                    let column = line[..byte_column.min(line.len())].chars().count();
                    matches.push(SearchMatch {
                        path: file.clone(),
                        line: index + 1,
                        column,
                        text: line.chars().take(500).collect(),
                    });
                    if matches.len() == limit {
                        truncated = true;
                        break 'files;
                    }
                }
            }
        }
        Ok((matches, truncated))
    }

    pub fn execute(
        &self,
        name: &str,
        arguments: &Value,
        diagnostics: Option<&DiagnosticStore>,
    ) -> Result<ToolExecution, String> {
        match name {
            "list_files" => self.tool_list_files(arguments),
            "read_file" => self.tool_read_file(arguments),
            "search_files" => self.tool_search_files(arguments),
            "propose_edit" => self.tool_propose_edit(arguments),
            "propose_batch" => self.tool_propose_batch(arguments),
            "get_diagnostics" => self.tool_get_diagnostics(arguments, diagnostics),
            "search_codebase" => self.tool_search_codebase(arguments),
            "request_command" => self.tool_request_command(arguments),
            _ => Err(format!("unknown tool: {name}")),
        }
    }

    fn tool_get_diagnostics(
        &self,
        arguments: &Value,
        diagnostics: Option<&DiagnosticStore>,
    ) -> Result<ToolExecution, String> {
        let diagnostics = diagnostics.ok_or_else(|| "diagnostics are not available".to_owned())?;
        let path = optional_string(arguments, "path")
            .map(|path| self.resolve(Path::new(path)))
            .transpose()?;
        let severity = SeverityFilter::parse(optional_string(arguments, "severity"))?;
        let limit = optional_usize(arguments, "max_results")
            .unwrap_or(50)
            .clamp(1, 200);
        let status = diagnostics.status();
        let pending = diagnostics.publication_pending(path.as_deref());
        let problems = diagnostics.problems(path.as_deref(), severity, limit);
        let results: Vec<_> = problems
            .into_iter()
            .map(|problem| {
                json!({
                    "path": self.display_path(&problem.path),
                    "severity": problem.diagnostic.severity.map(|severity| format!("{severity:?}").to_ascii_lowercase()),
                    "range": problem.diagnostic.range,
                    "source": problem.diagnostic.source,
                    "code": match &problem.diagnostic.code {
                        Some(NumberOrString::Number(number)) => json!(number),
                        Some(NumberOrString::String(code)) => json!(code),
                        None => Value::Null,
                    },
                    "message": problem.diagnostic.message,
                    "pending": problem.pending(),
                })
            })
            .collect();
        Ok(ToolExecution::output(json!({
            "available": status.is_running(),
            "server_status": status.label(),
            "pending": pending,
            "diagnostics": results,
        })))
    }

    fn tool_search_codebase(&self, arguments: &Value) -> Result<ToolExecution, String> {
        if !self.indexing_allowed {
            return Ok(ToolExecution::output(json!({
                "status": "restricted",
                "message": "Semantic indexing is disabled for this untrusted workspace. Ask the user to trust the workspace (Setup view), or use search_files, list_files, and read_file instead.",
                "results": [],
            })));
        }
        let query = required_string(arguments, "query")?;
        let limit = optional_usize(arguments, "max_results")
            .unwrap_or(8)
            .clamp(1, 20);
        let outcome = crate::retrieval::search_codebase(self, query, limit)?;
        let results = outcome
            .results
            .iter()
            .map(|ranked| {
                json!({
                    "path": ranked.chunk.relative_path,
                    "start_line": ranked.chunk.start_line,
                    "end_line": ranked.chunk.end_line,
                    "score": ranked.score,
                    "exact": ranked.exact,
                    "text": ranked.chunk.text,
                })
            })
            .collect::<Vec<_>>();
        Ok(ToolExecution::output(json!({
            "model": outcome.model,
            "indexed_files": outcome.indexed_files,
            "total_chunks": outcome.total_chunks,
            "results": results,
        })))
    }

    fn tool_list_files(&self, arguments: &Value) -> Result<ToolExecution, String> {
        let path = self.resolve(Path::new(optional_string(arguments, "path").unwrap_or(".")))?;
        let limit = optional_usize(arguments, "max_results")
            .unwrap_or(200)
            .clamp(1, 500);
        let (files, truncated) = self.walk_files(&path, limit)?;
        Ok(ToolExecution::output(json!({
            "files": files.iter().map(|path| self.display_path(path)).collect::<Vec<_>>(),
            "truncated": truncated,
        })))
    }

    fn tool_read_file(&self, arguments: &Value) -> Result<ToolExecution, String> {
        let path = required_string(arguments, "path")?;
        let start = optional_usize(arguments, "start_line").unwrap_or(1).max(1);
        let end = optional_usize(arguments, "end_line")
            .unwrap_or(start.saturating_add(999))
            .min(start.saturating_add(1_999));
        if end < start {
            return Err("end_line must be greater than or equal to start_line".to_owned());
        }

        let resolved = self.resolve(Path::new(path))?;
        let content = self.read_file(&resolved)?;
        let lines: Vec<_> = content.lines().collect();
        let selected = lines
            .iter()
            .skip(start - 1)
            .take(end - start + 1)
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolExecution::output(json!({
            "path": self.display_path(&resolved),
            "start_line": start,
            "end_line": end.min(lines.len()),
            "total_lines": lines.len(),
            "content": selected,
        })))
    }

    fn tool_search_files(&self, arguments: &Value) -> Result<ToolExecution, String> {
        let query = required_string(arguments, "query")?;
        let path = Path::new(optional_string(arguments, "path").unwrap_or("."));
        let limit = optional_usize(arguments, "max_results")
            .unwrap_or(50)
            .clamp(1, 100);
        let case_sensitive = arguments
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (matches, truncated) = self.search_workspace(query, path, limit, case_sensitive)?;
        let matches = matches
            .iter()
            .map(|item| {
                json!({
                    "path": self.display_path(&item.path),
                    "line": item.line,
                    "column": item.column,
                    "text": item.text,
                })
            })
            .collect::<Vec<_>>();
        Ok(ToolExecution::output(json!({
            "matches": matches,
            "truncated": truncated,
        })))
    }

    fn tool_request_command(&self, arguments: &Value) -> Result<ToolExecution, String> {
        let program = required_string(arguments, "program")?.to_owned();
        let cwd = optional_string(arguments, "cwd").unwrap_or(".");
        let reason = required_string(arguments, "reason")?.to_owned();
        let args = arguments
            .get("args")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing array argument: args".to_owned())?
            .iter()
            .map(|argument| {
                argument
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "every command arg must be a string".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let request = CommandRequest {
            program,
            args,
            cwd: PathBuf::from(cwd),
            reason,
        };
        let cwd = request.validate(self.root())?;
        let request = CommandRequest { cwd, ..request };
        Ok(ToolExecution::command(request))
    }

    fn tool_propose_edit(&self, arguments: &Value) -> Result<ToolExecution, String> {
        let path = required_string(arguments, "path")?;
        let old_string = required_string(arguments, "old_string")?;
        let new_string = required_string(arguments, "new_string")?;
        Ok(ToolExecution::proposal(self.stage_edit(path, old_string, new_string)?))
    }

    fn tool_propose_batch(&self, arguments: &Value) -> Result<ToolExecution, String> {
        let edits = arguments
            .get("edits")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing array argument: edits".to_owned())?;
        if edits.is_empty() || edits.len() > EditBatch::MAX_FILES {
            return Err(format!(
                "propose_batch requires 1–{} edits",
                EditBatch::MAX_FILES
            ));
        }
        let mut proposals = Vec::with_capacity(edits.len());
        for edit in edits {
            let path = required_string(edit, "path")?;
            let old_string = required_string(edit, "old_string")?;
            let new_string = required_string(edit, "new_string")?;
            proposals.push(self.stage_edit(path, old_string, new_string)?);
        }
        Ok(ToolExecution::batch(EditBatch::new(0, proposals)?))
    }

    fn stage_edit(
        &self,
        path: &str,
        old_string: &str,
        new_string: &str,
    ) -> Result<EditProposal, String> {
        if new_string.len() > MAX_READ_BYTES as usize {
            return Err("proposed file exceeds the editor size limit".to_owned());
        }

        let resolved = self.resolve(Path::new(path))?;
        let current = self.read_optional(&resolved)?;
        let base_exists = current.is_some();
        let base = current.unwrap_or_default();
        let updated = if base.is_empty() {
            if !old_string.is_empty() {
                return Err("old_string must be empty when creating a file".to_owned());
            }
            new_string.to_owned()
        } else {
            if old_string.is_empty() {
                return Err("old_string cannot be empty when editing an existing file".to_owned());
            }
            let occurrences = base.matches(old_string).count();
            if occurrences != 1 {
                return Err(format!(
                    "old_string must match exactly once; found {occurrences} matches"
                ));
            }
            base.replacen(old_string, new_string, 1)
        };

        if updated == base {
            return Err("proposal does not change the file".to_owned());
        }
        if updated.len() > MAX_READ_BYTES as usize {
            return Err("proposed file exceeds the editor size limit".to_owned());
        }

        let display_path = self.display_path(&resolved);
        Ok(EditProposal::with_metadata(
            resolved,
            display_path,
            base,
            base_exists,
            updated,
            false,
        ))
    }

    fn walk_files(&self, path: &Path, limit: usize) -> Result<(Vec<PathBuf>, bool), String> {
        if path.is_file() {
            return Ok((vec![path.to_path_buf()], false));
        }
        if !path.is_dir() {
            return Err(format!("not a directory: {}", self.display_path(path)));
        }

        let mut files = Vec::new();
        let mut truncated = false;
        for entry in WalkBuilder::new(path)
            .hidden(false)
            .require_git(false)
            .follow_links(false)
            .filter_entry(|entry| !is_ignored_directory(entry.path()))
            .build()
            .filter_map(Result::ok)
        {
            if entry.file_type().is_some_and(|kind| kind.is_file()) {
                if files.len() == limit {
                    truncated = true;
                    break;
                }
                files.push(entry.into_path());
            }
        }
        files.sort();
        Ok((files, truncated))
    }
}

fn required_string<'a>(arguments: &'a Value, key: &str) -> Result<&'a str, String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument: {key}"))
}

fn optional_string<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    arguments.get(key).and_then(Value::as_str)
}

fn optional_usize(arguments: &Value, key: &str) -> Option<usize> {
    arguments
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
}

fn bounded_output(output: &str) -> String {
    if output.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        return output.to_owned();
    }
    let mut bounded = output.chars().take(MAX_TOOL_OUTPUT_CHARS).collect::<String>();
    bounded.push_str("\n… tool output truncated …");
    bounded
}

fn is_ignored_directory(path: &Path) -> bool {
    path.is_dir()
        && matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some(".git" | "target" | "node_modules")
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("main.rs"), "fn main() {}\n").unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        (directory, workspace)
    }

    #[test]
    fn rejects_paths_that_escape_the_workspace() {
        let (_directory, workspace) = workspace();
        let error = workspace.resolve(Path::new("../outside.txt")).unwrap_err();
        assert!(error.contains("escapes"));
    }

    #[test]
    fn requires_a_unique_edit_match_and_only_stages_a_diff() {
        let (directory, workspace) = workspace();
        fs::write(directory.path().join("main.rs"), "fn main() {}\n").unwrap();
        let result = workspace
            .execute(
                "propose_edit",
                &json!({
                    "path": "main.rs",
                    "old_string": "fn main() {}",
                    "new_string": "fn main() { println!(\"forge\"); }"
                }),
                None,
            )
            .unwrap();

        assert!(result.stop_for_review);
        assert!(result.proposal.is_some());
        assert_eq!(
            fs::read_to_string(directory.path().join("main.rs")).unwrap(),
            "fn main() {}\n",
            "the model tool must not write the file"
        );
    }

    #[test]
    fn rejects_ambiguous_edit_matches() {
        let (directory, workspace) = workspace();
        fs::write(directory.path().join("main.rs"), "let x = 1;\nlet x = 1;\n").unwrap();
        let error = workspace
            .execute(
                "propose_edit",
                &json!({"path": "main.rs", "old_string": "let x = 1;", "new_string": "let y = 2;"}),
                None,
            )
            .unwrap_err();
        assert!(error.contains("found 2 matches"));
    }

    #[test]
    fn propose_batch_validates_all_files_without_writing() {
        let (directory, workspace) = workspace();
        fs::write(directory.path().join("a.txt"), "old a").unwrap();
        fs::write(directory.path().join("b.txt"), "old b").unwrap();
        let result = workspace
            .execute(
                "propose_batch",
                &json!({"edits":[
                    {"path":"a.txt","old_string":"old a","new_string":"new a"},
                    {"path":"b.txt","old_string":"old b","new_string":"new b"}
                ]}),
                None,
            )
            .unwrap();
        assert!(result.stop_for_review);
        assert_eq!(result.batch.unwrap().file_count(), 2);
        assert_eq!(fs::read_to_string(directory.path().join("a.txt")).unwrap(), "old a");
        assert_eq!(fs::read_to_string(directory.path().join("b.txt")).unwrap(), "old b");

        fs::write(directory.path().join("empty.txt"), "").unwrap();
        let empty = workspace
            .execute(
                "propose_edit",
                &json!({"path":"empty.txt","old_string":"","new_string":"content"}),
                None,
            )
            .unwrap();
        assert!(empty.proposal.unwrap().base_exists);
    }

    #[test]
    fn command_tool_stages_but_never_executes_cargo() {
        let (_directory, workspace) = workspace();
        let result = workspace
            .execute(
                "request_command",
                &json!({
                    "program": "cargo",
                    "args": ["check", "--workspace"],
                    "cwd": ".",
                    "reason": "verify the current change"
                }),
                None,
            )
            .unwrap();
        assert!(result.stop_for_review);
        let command = result.command.unwrap();
        assert!(command.cwd.is_absolute());
        assert_eq!(command.command_line(), "cargo check --workspace");
        assert!(result.output.contains("No command has run"));

        let rejected = workspace.execute(
            "request_command",
            &json!({"program":"cargo","args":["run"],"reason":"run app"}),
            None,
        );
        assert!(rejected.is_err());
    }

    #[test]
    fn diagnostics_tool_reports_pending_results_and_server_availability() {
        use lsp_types::{
            Diagnostic, DiagnosticSeverity, Position, PositionEncodingKind, Range,
        };

        let (_directory, workspace) = workspace();
        let path = workspace.resolve(Path::new("main.rs")).unwrap();
        let mut store = DiagnosticStore::default();
        store.set_status(crate::diagnostics::LspStatus::Running);
        store.note_document(path.clone(), 2, PositionEncodingKind::UTF16);
        store.publish(
            path,
            Some(1),
            PositionEncodingKind::UTF16,
            vec![Diagnostic {
                range: Range::new(Position::new(0, 0), Position::new(0, 1)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: "expected u32".to_owned(),
                ..Default::default()
            }],
        );

        let result = workspace
            .execute(
                "get_diagnostics",
                &json!({"path":"main.rs","severity":"error"}),
                Some(&store),
            )
            .unwrap();
        assert!(result.output.contains("\"available\":true"));
        assert!(result.output.contains("\"pending\":true"));
        assert!(result.output.contains("expected u32"));

        store.set_status(crate::diagnostics::LspStatus::Stopped);
        let unavailable = workspace
            .execute("get_diagnostics", &json!({}), Some(&store))
            .unwrap();
        assert!(unavailable.output.contains("\"available\":false"));
        assert!(unavailable.output.contains("\"server_status\":\"stopped\""));
    }

    #[test]
    fn lists_and_searches_files_with_gitignore_support() {
        let (directory, workspace) = workspace();
        fs::write(directory.path().join(".gitignore"), "ignored.rs\n").unwrap();
        fs::write(directory.path().join("ignored.rs"), "needle\n").unwrap();
        fs::write(directory.path().join("visible.rs"), "// needle\n").unwrap();

        let listed = workspace.execute("list_files", &json!({}), None).unwrap();
        assert!(listed.output.contains("visible.rs"));
        assert!(!listed.output.contains("ignored.rs"));

        let found = workspace
            .execute("search_files", &json!({"query": "NEEDLE"}), None)
            .unwrap();
        assert!(found.output.contains("visible.rs"));
        assert!(!found.output.contains("ignored.rs"));

        let files = workspace.list_all_files(100).unwrap();
        assert!(files.iter().any(|path| path.ends_with("visible.rs")));
        assert!(!files.iter().any(|path| path.ends_with("ignored.rs")));
        let (matches, truncated) = workspace
            .search_workspace("needle", workspace.root(), 10, false)
            .unwrap();
        assert!(!truncated);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line, 1);
        assert_eq!(matches[0].column, 3);
    }

    #[test]
    fn create_file_and_dir_validate_and_never_overwrite() {
        let (directory, workspace) = workspace();
        let created = workspace.create_file("src/nested/new.rs").unwrap();
        assert!(created.is_file());
        assert_eq!(fs::read_to_string(&created).unwrap(), "");
        // Refuses existing targets instead of truncating them.
        assert!(workspace.create_file("src/nested/new.rs").is_err());
        fs::write(&created, "keep me").unwrap();
        assert!(workspace.create_file("src/nested/new.rs").is_err());
        assert_eq!(fs::read_to_string(&created).unwrap(), "keep me");

        let dir = workspace.create_dir("src/other").unwrap();
        assert!(dir.is_dir());
        assert!(workspace.create_dir("src/other").is_err());

        for bad in ["", "  ", "../evil.txt", "/abs.txt", ".", "a/../b.txt"] {
            assert!(
                workspace.create_file(bad).is_err(),
                "create_file accepted {bad:?}"
            );
            assert!(
                workspace.create_dir(bad).is_err(),
                "create_dir accepted {bad:?}"
            );
        }
        assert!(!directory.path().join("evil.txt").exists());
    }

    #[test]
    fn create_through_symlinked_parent_that_escapes_is_refused() {
        #[cfg(unix)]
        {
            let (directory, workspace) = workspace();
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), directory.path().join("link")).unwrap();
            assert!(workspace.create_file("link/evil.txt").is_err());
            assert!(!outside.path().join("evil.txt").exists());
        }
    }

    #[test]
    fn rename_and_delete_paths_are_workspace_contained() {
        let (directory, workspace) = workspace();
        fs::write(directory.path().join("old.txt"), "data").unwrap();
        let renamed = workspace
            .rename_path(
                &directory.path().join("old.txt"),
                &directory.path().join("new.txt"),
            )
            .unwrap();
        assert!(!directory.path().join("old.txt").exists());
        assert_eq!(fs::read_to_string(&renamed).unwrap(), "data");

        // Destination must not exist; escapes are refused.
        assert!(workspace
            .rename_path(&renamed, &directory.path().join("new.txt"))
            .is_err());
        assert!(workspace
            .rename_path(&renamed, Path::new("../outside.txt"))
            .is_err());
        assert!(workspace.rename_path(workspace.root(), workspace.root()).is_err());

        workspace.delete_path(&renamed).unwrap();
        assert!(!renamed.exists());

        // Non-empty folders refused; empty folder and plain file deleted.
        fs::create_dir(directory.path().join("full")).unwrap();
        fs::write(directory.path().join("full/child.txt"), "x").unwrap();
        assert!(workspace
            .delete_path(&directory.path().join("full"))
            .is_err());
        workspace
            .delete_path(&directory.path().join("full/child.txt"))
            .unwrap();
        workspace.delete_path(&directory.path().join("full")).unwrap();
        assert!(!directory.path().join("full").exists());
        assert!(workspace.delete_path(workspace.root()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn delete_symlink_removes_link_not_target() {
        let (directory, workspace) = workspace();
        fs::write(directory.path().join("real.txt"), "data").unwrap();
        std::os::unix::fs::symlink(
            "real.txt",
            directory.path().join("link.txt"),
        )
        .unwrap();
        workspace
            .delete_path(&directory.path().join("link.txt"))
            .unwrap();
        assert!(directory.path().join("real.txt").exists());
        assert!(fs::symlink_metadata(directory.path().join("link.txt")).is_err());
    }

    #[test]
    fn scan_tree_returns_workspace_entries() {
        let (directory, workspace) = workspace();
        fs::create_dir(directory.path().join("src")).unwrap();
        fs::write(directory.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let tree = workspace.scan_tree();
        assert!(tree.is_dir);
        let names: Vec<&str> = tree.children.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"src"), "src missing from {names:?}");
        assert!(names.contains(&"main.rs"), "main.rs missing from {names:?}");
        let src = tree.children.iter().find(|c| c.name == "src").unwrap();
        assert!(src.is_dir);
        assert!(src.children.iter().any(|c| c.name == "main.rs"));
    }

    #[test]
    fn semantic_indexing_is_fail_closed_until_allowed() {
        let (_directory, mut workspace) = workspace();
        assert!(!workspace.indexing_allowed());
        let blocked = workspace
            .execute("search_codebase", &json!({"query": "anything"}), None)
            .unwrap();
        assert!(blocked.output.contains("\"restricted\""), "{}", blocked.output);
        assert!(blocked.output.contains("untrusted workspace"), "{}", blocked.output);
        // Exact tools are unaffected by the indexing gate.
        let listed = workspace.execute("list_files", &json!({}), None).unwrap();
        assert!(listed.output.contains("main.rs"));
        workspace.set_indexing_allowed(true);
        assert!(workspace.indexing_allowed());
    }

    #[test]
    fn read_file_allows_two_mib_and_rejects_larger() {
        let (directory, workspace) = workspace();
        // 600 KiB exceeds the old 512 KiB cap and must now read fine.
        let medium = "a".repeat(600 * 1024);
        fs::write(directory.path().join("medium.txt"), &medium).unwrap();
        let read = workspace.read_file(&directory.path().join("medium.txt")).unwrap();
        assert_eq!(read.len(), medium.len());

        let huge = vec![b'a'; (2 * 1024 * 1024 + 1) as usize];
        fs::write(directory.path().join("huge.txt"), &huge).unwrap();
        let error = workspace.read_file(&directory.path().join("huge.txt")).unwrap_err();
        assert!(error.contains("2048 KiB"), "{error}");
    }

    #[test]
    fn filesystem_root_is_refused_as_workspace() {
        let error = Workspace::new("/").unwrap_err();
        assert!(error.contains("filesystem root"), "{error}");
    }
}
