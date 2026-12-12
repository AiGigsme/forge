//! User-run Git panel backend (Forge 0.16, P0 #1 from RELEASE_READINESS).
//!
//! Safety model — this is a *human* tool, like the integrated terminal:
//! the agent has **no** Git tool and nothing here is reachable from a model
//! request. Every action is a fixed argument vector (never a shell string)
//! run with a sanitized environment, a timeout, and capped output. Clicking
//! Stage/Unstage/Commit in the panel is the user's explicit approval for
//! that exact operation.
//!
//! Read-only operations (status/diff) additionally disable optional locks,
//! any configured fsmonitor daemon (`-c core.fsmonitor=false`), external
//! diff and textconv drivers, and the pager, so merely *looking* at an
//! untrusted repository cannot execute repository-configured helpers.
//! Commit intentionally keeps the user's normal Git configuration (hooks,
//! signing) — exactly like running `git commit` in the terminal — and the
//! panel says so. See docs/RELEASE_READINESS.md P0 #5/#6: the workspace
//! trust gate is a separate item; this module never runs unattended.

use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use egui::Context;

const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
const DIFF_TIMEOUT: Duration = Duration::from_secs(15);
const MUTATION_TIMEOUT: Duration = Duration::from_secs(30);
const COMMIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_STATUS_BYTES: usize = 512 * 1024;
const MAX_DIFF_BYTES: usize = 128 * 1024;
const MAX_UNTRACKED_PREVIEW_BYTES: usize = 64 * 1024;
const MAX_STDERR_BYTES: usize = 32 * 1024;
const MAX_PATHS_PER_OPERATION: usize = 500;
const MAX_PATH_CHARS: usize = 1000;
const MAX_COMMIT_MESSAGE_CHARS: usize = 1000;

#[derive(Clone, Debug, Default)]
pub struct GitStatus {
    /// Repo root (canonical). Entry paths are relative to it.
    pub repo_root: PathBuf,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub no_commits_yet: bool,
    pub entries: Vec<GitEntry>,
    pub truncated: bool,
}

impl GitStatus {
    pub fn staged_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.has_staged()).count()
    }

    pub fn unstaged_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.has_unstaged() || entry.is_untracked())
            .count()
    }

    pub fn conflict_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_conflict()).count()
    }

    pub fn entry(&self, path: &str) -> Option<&GitEntry> {
        self.entries.iter().find(|entry| entry.path == path)
    }

    pub fn branch_label(&self) -> String {
        let mut label = match (&self.branch, self.no_commits_yet) {
            (Some(branch), true) => format!("{branch} (no commits yet)"),
            (Some(branch), false) => branch.clone(),
            (None, _) => "(detached HEAD)".to_owned(),
        };
        if let Some(upstream) = &self.upstream {
            label.push_str(&format!(" → {upstream}"));
        }
        if self.ahead > 0 {
            label.push_str(&format!(" ↑{}", self.ahead));
        }
        if self.behind > 0 {
            label.push_str(&format!(" ↓{}", self.behind));
        }
        label
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitEntry {
    pub index_code: char,
    pub worktree_code: char,
    /// Repo-root-relative path (the new path for renames/copies).
    pub path: String,
    pub orig_path: Option<String>,
}

impl GitEntry {
    pub fn is_untracked(&self) -> bool {
        self.index_code == '?' && self.worktree_code == '?'
    }

    // `U` (unmerged/conflicted) is deliberately excluded from both: a
    // conflicted entry is neither cleanly staged nor a plain worktree edit.
    // The UI offers Stage for conflicts separately (marking resolved).
    pub fn has_staged(&self) -> bool {
        matches!(self.index_code, 'M' | 'A' | 'D' | 'R' | 'C' | 'T')
    }

    pub fn has_unstaged(&self) -> bool {
        matches!(self.worktree_code, 'M' | 'A' | 'D' | 'T')
    }

    pub fn is_conflict(&self) -> bool {
        self.index_code == 'U'
            || self.worktree_code == 'U'
            || matches!(
                (self.index_code, self.worktree_code),
                ('A', 'A') | ('D', 'D')
            )
    }

    /// Two-column porcelain code, with spaces shown as `·` so the staged
    /// (left) vs unstaged (right) columns stay visually aligned.
    pub fn code_label(&self) -> String {
        let show = |code: char| if code == ' ' { '·' } else { code };
        format!("{}{}", show(self.index_code), show(self.worktree_code))
    }

    pub fn display_path(&self) -> String {
        match &self.orig_path {
            Some(orig) => format!("{orig} → {}", self.path),
            None => self.path.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct GitDiff {
    pub text: String,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub enum GitOpResult {
    Status(Box<GitStatus>),
    Diff {
        path: String,
        staged: bool,
        diff: GitDiff,
    },
    /// Stage/Unstage/Commit succeeded. `output` is Git's trimmed summary.
    Mutation { label: String, output: String },
}

#[derive(Debug)]
pub struct GitEvent {
    pub generation: u64,
    pub result: Result<GitOpResult, String>,
}

#[derive(Clone, Debug)]
enum GitJob {
    Status(PathBuf),
    Diff {
        root: PathBuf,
        path: String,
        staged: bool,
        untracked: bool,
    },
    Stage {
        root: PathBuf,
        paths: Vec<String>,
    },
    Unstage {
        root: PathBuf,
        paths: Vec<String>,
    },
    Commit {
        root: PathBuf,
        message: String,
    },
}

/// Background handle following the SetupHandle pattern: one operation at a
/// time, generation-tagged events so stale results can never be applied.
pub struct GitHandle {
    sender: std::sync::mpsc::Sender<GitEvent>,
    receiver: std::sync::mpsc::Receiver<GitEvent>,
    pending: bool,
    next_generation: u64,
    latest_generation: u64,
}

impl GitHandle {
    pub fn new() -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        Self {
            sender,
            receiver,
            pending: false,
            next_generation: 1,
            latest_generation: 0,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending
    }

    pub fn latest_generation(&self) -> u64 {
        self.latest_generation
    }

    pub fn try_recv(&self) -> Result<GitEvent, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn note_finished(&mut self, generation: u64) {
        if generation == self.latest_generation {
            self.pending = false;
        }
    }

    /// Forget any in-flight operation (workspace switch). Its event, when it
    /// eventually arrives, carries an old generation and is discarded.
    pub fn invalidate(&mut self) {
        self.latest_generation = self.next_generation;
        self.next_generation += 1;
        self.pending = false;
    }

    fn submit(&mut self, job: GitJob, context: Context) -> Result<u64, String> {
        if self.pending {
            return Err("a Git operation is already running".to_owned());
        }
        self.pending = true;
        let generation = self.next_generation;
        self.next_generation += 1;
        self.latest_generation = generation;
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let result = run_job(&job);
            let _ = sender.send(GitEvent { generation, result });
            context.request_repaint();
        });
        Ok(generation)
    }

    pub fn submit_status(&mut self, root: &Path, context: Context) -> Result<u64, String> {
        self.submit(GitJob::Status(root.to_path_buf()), context)
    }

    pub fn submit_diff(
        &mut self,
        root: &Path,
        path: &str,
        staged: bool,
        untracked: bool,
        context: Context,
    ) -> Result<u64, String> {
        self.submit(
            GitJob::Diff {
                root: root.to_path_buf(),
                path: path.to_owned(),
                staged,
                untracked,
            },
            context,
        )
    }

    pub fn submit_stage(
        &mut self,
        root: &Path,
        paths: Vec<String>,
        context: Context,
    ) -> Result<u64, String> {
        self.submit(
            GitJob::Stage {
                root: root.to_path_buf(),
                paths,
            },
            context,
        )
    }

    pub fn submit_unstage(
        &mut self,
        root: &Path,
        paths: Vec<String>,
        context: Context,
    ) -> Result<u64, String> {
        self.submit(
            GitJob::Unstage {
                root: root.to_path_buf(),
                paths,
            },
            context,
        )
    }

    pub fn submit_commit(
        &mut self,
        root: &Path,
        message: String,
        context: Context,
    ) -> Result<u64, String> {
        self.submit(
            GitJob::Commit {
                root: root.to_path_buf(),
                message,
            },
            context,
        )
    }
}

impl Default for GitHandle {
    fn default() -> Self {
        Self::new()
    }
}

fn run_job(job: &GitJob) -> Result<GitOpResult, String> {
    match job {
        GitJob::Status(root) => Ok(GitOpResult::Status(Box::new(status(root)?))),
        GitJob::Diff {
            root,
            path,
            staged,
            untracked,
        } => {
            let diff = if *untracked {
                untracked_preview(root, path)?
            } else {
                diff(root, path, *staged)?
            };
            Ok(GitOpResult::Diff {
                path: path.clone(),
                staged: *staged,
                diff,
            })
        }
        GitJob::Stage { root, paths } => {
            let label = format!("Staged {} file(s)", paths.len());
            let output = stage(root, paths)?;
            Ok(GitOpResult::Mutation { label, output })
        }
        GitJob::Unstage { root, paths } => {
            let label = format!("Unstaged {} file(s)", paths.len());
            let output = unstage(root, paths)?;
            Ok(GitOpResult::Mutation { label, output })
        }
        GitJob::Commit { root, message } => {
            let output = commit(root, message)?;
            Ok(GitOpResult::Mutation {
                label: "Committed staged changes".to_owned(),
                output,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Synchronous operations (GUI-free; used by GitHandle and by tests).

/// Status of the repository containing `root` (which may be a subdirectory).
pub fn status(root: &Path) -> Result<GitStatus, String> {
    let repo = repo_root(root)?;
    let mut args = global_args(true);
    args.extend(
        ["status", "--branch", "--porcelain=v1", "-z", "--untracked-files=normal"]
            .iter()
            .map(|arg| (*arg).to_owned()),
    );
    let run = run_git(&repo, &args, STATUS_TIMEOUT, MAX_STATUS_BYTES)?;
    let mut snapshot = parse_status(&run.stdout);
    snapshot.repo_root = repo;
    snapshot.truncated = run.truncated;
    Ok(snapshot)
}

/// Unified diff for one repo-root-relative path. `staged` selects the index
/// diff (`git diff --cached`) instead of the worktree diff.
pub fn diff(root: &Path, path: &str, staged: bool) -> Result<GitDiff, String> {
    validate_paths(std::slice::from_ref(&path.to_owned()))?;
    let repo = repo_root(root)?;
    let mut args = global_args(true);
    args.extend(["diff", "--no-ext-diff", "--no-textconv"].iter().map(|arg| (*arg).to_owned()));
    if staged {
        args.push("--cached".to_owned());
    }
    args.push("--".to_owned());
    args.push(literal_pathspec(path));
    let run = run_git(&repo, &args, DIFF_TIMEOUT, MAX_DIFF_BYTES)?;
    Ok(GitDiff {
        text: String::from_utf8_lossy(&run.stdout).into_owned(),
        truncated: run.truncated,
    })
}

/// Synthetic all-added diff for an untracked file (Git has no diff for it).
pub fn untracked_preview(root: &Path, path: &str) -> Result<GitDiff, String> {
    validate_paths(std::slice::from_ref(&path.to_owned()))?;
    let repo = repo_root(root)?;
    let absolute = repo.join(path);
    // Containment: canonicalize the file (or its parent for a broken
    // symlink) and require it to stay inside the repository.
    let resolved = match absolute.canonicalize() {
        Ok(resolved) => resolved,
        Err(_) => {
            let parent = absolute
                .parent()
                .ok_or_else(|| "path has no parent directory".to_owned())?;
            let parent = parent
                .canonicalize()
                .map_err(|error| format!("cannot resolve {path}: {error}"))?;
            if !parent.starts_with(&repo) {
                return Err("path escapes the repository".to_owned());
            }
            return Ok(GitDiff {
                text: format!("(untracked path is not a readable file: {path})"),
                truncated: false,
            });
        }
    };
    if !resolved.starts_with(&repo) {
        return Err("path escapes the repository".to_owned());
    }
    let metadata = std::fs::metadata(&resolved)
        .map_err(|error| format!("cannot inspect {path}: {error}"))?;
    if !metadata.is_file() {
        return Ok(GitDiff {
            text: format!("(untracked directory: {path}/)"),
            truncated: false,
        });
    }
    let mut bytes = Vec::new();
    let mut reader = std::fs::File::open(&resolved)
        .map_err(|error| format!("cannot read {path}: {error}"))?
        .take(MAX_UNTRACKED_PREVIEW_BYTES as u64 + 1);
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {path}: {error}"))?;
    let truncated = bytes.len() > MAX_UNTRACKED_PREVIEW_BYTES;
    bytes.truncate(MAX_UNTRACKED_PREVIEW_BYTES);
    if bytes.contains(&0) {
        return Ok(GitDiff {
            text: format!("(binary file, {path})"),
            truncated,
        });
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut preview = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        preview.push('+');
        preview.push_str(line);
    }
    if !text.ends_with('\n') && !text.is_empty() {
        preview.push_str("\n\\ No newline at end of file");
    }
    Ok(GitDiff {
        text: preview,
        truncated,
    })
}

pub fn stage(root: &Path, paths: &[String]) -> Result<String, String> {
    validate_paths(paths)?;
    let repo = repo_root(root)?;
    let mut args = global_args(false);
    args.extend(["add", "--"].iter().map(|arg| (*arg).to_owned()));
    args.extend(paths.iter().map(|path| literal_pathspec(path)));
    let run = run_git(&repo, &args, MUTATION_TIMEOUT, MAX_STDERR_BYTES)?;
    Ok(summary_output(&run))
}

pub fn unstage(root: &Path, paths: &[String]) -> Result<String, String> {
    validate_paths(paths)?;
    let repo = repo_root(root)?;
    let mut args = global_args(false);
    args.extend(
        ["restore", "--staged", "--"]
            .iter()
            .map(|arg| (*arg).to_owned()),
    );
    args.extend(paths.iter().map(|path| literal_pathspec(path)));
    let run = run_git(&repo, &args, MUTATION_TIMEOUT, MAX_STDERR_BYTES)?;
    Ok(summary_output(&run))
}

/// Commit the currently staged index with `message`. Runs the repository's
/// hooks and the user's signing configuration, exactly like terminal Git.
pub fn commit(root: &Path, message: &str) -> Result<String, String> {
    validate_commit_message(message)?;
    let repo = repo_root(root)?;
    let mut args = global_args(false);
    args.extend(["commit", "-m", message].iter().map(|arg| (*arg).to_owned()));
    let run = run_git(&repo, &args, COMMIT_TIMEOUT, MAX_DIFF_BYTES)?;
    Ok(summary_output(&run))
}

pub fn validate_paths(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("no files selected".to_owned());
    }
    if paths.len() > MAX_PATHS_PER_OPERATION {
        return Err(format!(
            "too many files for one Git operation (max {MAX_PATHS_PER_OPERATION})"
        ));
    }
    for path in paths {
        validate_path(path)?;
    }
    Ok(())
}

fn validate_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("empty path".to_owned());
    }
    if path.chars().count() > MAX_PATH_CHARS {
        return Err(format!("path is too long: {path}"));
    }
    if path.contains('\0') {
        return Err("path contains a NUL byte".to_owned());
    }
    // Defence in depth beyond the `--` separator and `:(literal)` prefix:
    // panel paths are repo-root-relative and never absolute, `..`, or
    // flag-shaped. (Paths containing glob characters stay usable because
    // of the literal pathspec prefix.)
    let candidate = Path::new(path);
    // `is_absolute` misses root-relative forms on Windows ("/x", "\x") and
    // drive-relative forms ("C:x" parses with a Prefix component below).
    if candidate.is_absolute() || path.starts_with('/') || path.starts_with('\\') {
        return Err(format!("path must be relative to the repository: {path}"));
    }
    if path.starts_with('-') || path.starts_with(':') {
        return Err(format!("refusing suspicious path: {path}"));
    }
    for component in candidate.components() {
        if matches!(
            component,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        ) {
            return Err(format!("path escapes the repository: {path}"));
        }
    }
    Ok(())
}

pub fn validate_commit_message(message: &str) -> Result<(), String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Err("enter a commit message".to_owned());
    }
    if trimmed.chars().count() > MAX_COMMIT_MESSAGE_CHARS {
        return Err(format!(
            "commit message is too long (max {MAX_COMMIT_MESSAGE_CHARS} characters)"
        ));
    }
    if trimmed.contains('\0') {
        return Err("commit message contains a NUL byte".to_owned());
    }
    Ok(())
}

fn literal_pathspec(path: &str) -> String {
    // `:(literal)` disables pathspec magic/globs, so a file literally named
    // `*.txt` or `:(exclude)x` can never widen the operation.
    format!(":(literal){path}")
}

// ---------------------------------------------------------------------------
// Parsing.

/// Parse `git status --branch --porcelain=v1 -z` output. Pure and tested
/// separately from the live fixture tests.
pub fn parse_status(output: &[u8]) -> GitStatus {
    let mut snapshot = GitStatus::default();
    let mut fields = output.split(|byte| *byte == 0).peekable();
    while let Some(field) = fields.next() {
        if field.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(field).into_owned();
        if let Some(header) = text.strip_prefix("## ") {
            parse_branch_header(header, &mut snapshot);
            continue;
        }
        let bytes = text.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            continue;
        }
        let index_code = bytes[0] as char;
        let worktree_code = bytes[1] as char;
        let path = text[3..].to_owned();
        let orig_path = if matches!(index_code, 'R' | 'C') {
            // In -z mode the next NUL-separated field is the origin path.
            fields
                .next()
                .map(|orig| String::from_utf8_lossy(orig).into_owned())
        } else {
            None
        };
        snapshot.entries.push(GitEntry {
            index_code,
            worktree_code,
            path,
            orig_path,
        });
    }
    snapshot
}

fn parse_branch_header(header: &str, snapshot: &mut GitStatus) {
    if let Some(branch) = header.strip_prefix("No commits yet on ") {
        snapshot.branch = Some(branch.trim().to_owned());
        snapshot.no_commits_yet = true;
        return;
    }
    if header.starts_with("HEAD (no branch)") {
        return;
    }
    let (main, bracket) = match header.split_once(" [") {
        Some((main, bracket)) => (main, Some(bracket.trim_end_matches(']'))),
        None => (header, None),
    };
    match main.split_once("...") {
        Some((branch, upstream)) => {
            snapshot.branch = Some(branch.to_owned());
            snapshot.upstream = Some(upstream.to_owned());
        }
        None => snapshot.branch = Some(main.to_owned()),
    }
    if let Some(bracket) = bracket {
        for part in bracket.split(", ") {
            if let Some(count) = part.strip_prefix("ahead ") {
                snapshot.ahead = count.trim().parse().unwrap_or(0);
            } else if let Some(count) = part.strip_prefix("behind ") {
                snapshot.behind = count.trim().parse().unwrap_or(0);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded subprocess runner.

struct GitRun {
    stdout: Vec<u8>,
    truncated: bool,
}

fn global_args(read_only: bool) -> Vec<String> {
    let mut args = vec![
        "--no-pager".to_owned(),
        "-c".to_owned(),
        "core.fsmonitor=false".to_owned(),
        "-c".to_owned(),
        "color.ui=never".to_owned(),
    ];
    if read_only {
        args.push("--no-optional-locks".to_owned());
    }
    args
}

fn repo_root(root: &Path) -> Result<PathBuf, String> {
    let canonical_group = root
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace: {error}"))?;
    let args: Vec<String> = global_args(true)
        .into_iter()
        .chain(["rev-parse", "--show-toplevel"].iter().map(|arg| (*arg).to_owned()))
        .collect();
    let run = run_git(&canonical_group, &args, STATUS_TIMEOUT, 4096)
        .map_err(|error| format!("not a Git repository (or `git` is unavailable): {error}"))?;
    let text = String::from_utf8_lossy(&run.stdout).trim().to_owned();
    if text.is_empty() {
        return Err("not a Git repository".to_owned());
    }
    PathBuf::from(text)
        .canonicalize()
        .map_err(|error| format!("cannot resolve repository root: {error}"))
}

fn run_git(
    cwd: &Path,
    args: &[String],
    timeout: Duration,
    max_stdout: usize,
) -> Result<GitRun, String> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("NO_COLOR", "1");
    // SSH_AUTH_SOCK lets SSH-based commit signing work like terminal Git.
    for key in ["PATH", "HOME", "TMPDIR", "TEMP", "TMP", "SSH_AUTH_SOCK"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to start `git`: {error}"))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "git stdout was not captured".to_owned())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "git stderr was not captured".to_owned())?;
    let stdout_reader = std::thread::spawn(move || read_capped(stdout_pipe, max_stdout));
    let stderr_reader = std::thread::spawn(move || read_capped(stderr_pipe, MAX_STDERR_BYTES));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_process_group(&mut child);
                    let _ = child.wait();
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    return Err(format!(
                        "git {} timed out after {}s",
                        args.last()
                            .map(|arg| arg.chars().take(40).collect::<String>())
                            .unwrap_or_default(),
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(format!("failed waiting for git: {error}")),
        }
    };
    let (stdout, stdout_truncated) = stdout_reader.join().unwrap_or_default();
    let (stderr, _) = stderr_reader.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr).trim().to_owned();
    if !status.success() {
        let detail = if stderr_text.is_empty() {
            String::from_utf8_lossy(&stdout).trim().to_owned()
        } else {
            stderr_text
        };
        let detail: String = detail.chars().take(600).collect();
        let subcommand = args
            .iter()
            .find(|arg| {
                matches!(
                    arg.as_str(),
                    "status" | "diff" | "add" | "restore" | "commit" | "rev-parse"
                )
            })
            .cloned()
            .unwrap_or_default();
        return Err(format!(
            "`git {subcommand}` failed{}: {detail}",
            match status.code() {
                Some(code) => format!(" (exit {code})"),
                None => " (terminated by signal)".to_owned(),
            }
        ));
    }
    Ok(GitRun {
        stdout,
        truncated: stdout_truncated,
    })
}

fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = i32::try_from(child.id()).ok() {
        // SAFETY: pid is our own just-spawned child; negative pid targets
        // its process group (child is a group leader via process_group(0)).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let remaining = cap.saturating_sub(captured.len());
                if remaining > 0 {
                    captured.extend_from_slice(&buffer[..count.min(remaining)]);
                }
                if count > remaining {
                    truncated = true;
                }
                // Keep draining past the cap so Git never blocks on a full pipe.
            }
            Err(_) => {
                truncated = true;
                break;
            }
        }
    }
    (captured, truncated)
}

fn summary_output(run: &GitRun) -> String {
    let text = String::from_utf8_lossy(&run.stdout).trim().to_owned();
    let text = if text.is_empty() {
        "ok".to_owned()
    } else {
        text
    };
    let text: String = text.chars().take(500).collect();
    if run.truncated {
        format!("{text} …")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn git_available() -> bool {
        StdCommand::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn fixture_git(cwd: &Path, args: &[&str]) {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "fixture git {args:?} failed");
    }

    fn init_repo(root: &Path) {
        fixture_git(root, &["init", "-q"]);
        fixture_git(root, &["config", "user.email", "forge@example.test"]);
        fixture_git(root, &["config", "user.name", "Forge Test"]);
        fixture_git(root, &["config", "commit.gpgsign", "false"]);
    }

    #[test]
    fn parses_branch_header_variants() {
        let mut snapshot = GitStatus::default();
        parse_branch_header("main...origin/main [ahead 2, behind 1]", &mut snapshot);
        assert_eq!(snapshot.branch.as_deref(), Some("main"));
        assert_eq!(snapshot.upstream.as_deref(), Some("origin/main"));
        assert_eq!((snapshot.ahead, snapshot.behind), (2, 1));

        let mut fresh = GitStatus::default();
        parse_branch_header("No commits yet on trunk", &mut fresh);
        assert_eq!(fresh.branch.as_deref(), Some("trunk"));
        assert!(fresh.no_commits_yet);

        let mut detached = GitStatus::default();
        parse_branch_header("HEAD (no branch)", &mut detached);
        assert_eq!(detached.branch, None);
    }

    #[test]
    fn parses_porcelain_z_entries_including_rename_origin() {
        let raw = b"## main...origin/main [ahead 1]\0 M unstaged.txt\0M  staged.txt\0MM both.txt\0R  new-name.txt\0old-name.txt\0?? untracked.txt\0UU conflicted.txt\0";
        let snapshot = parse_status(raw);
        assert_eq!(snapshot.branch.as_deref(), Some("main"));
        assert_eq!(snapshot.ahead, 1);
        assert_eq!(snapshot.entries.len(), 6);

        let unstaged = snapshot.entry("unstaged.txt").unwrap();
        assert!(!unstaged.has_staged() && unstaged.has_unstaged());
        assert_eq!(unstaged.code_label(), "·M");

        let both = snapshot.entry("both.txt").unwrap();
        assert!(both.has_staged() && both.has_unstaged());

        let renamed = snapshot.entry("new-name.txt").unwrap();
        assert_eq!(renamed.orig_path.as_deref(), Some("old-name.txt"));
        assert_eq!(renamed.display_path(), "old-name.txt → new-name.txt");

        assert!(snapshot.entry("untracked.txt").unwrap().is_untracked());
        assert!(snapshot.entry("conflicted.txt").unwrap().is_conflict());
        assert_eq!(snapshot.staged_count(), 3);
        assert_eq!(snapshot.unstaged_count(), 3);
        assert_eq!(snapshot.conflict_count(), 1);
    }

    #[test]
    fn validates_paths_and_commit_messages() {
        assert!(validate_paths(&[]).is_err());
        for bad in ["../escape.txt", "/abs.txt", "-f", ":(exclude)x", "a/../../b", ""] {
            assert!(
                validate_paths(&[bad.to_owned()]).is_err(),
                "accepted bad path {bad:?}"
            );
        }
        // Spaces and glob characters are legitimate file names; the literal
        // pathspec prefix keeps them exact.
        assert!(validate_paths(&["a b.txt".to_owned(), "*.txt".to_owned()]).is_ok());
        assert_eq!(literal_pathspec("a b.txt"), ":(literal)a b.txt");

        assert!(validate_commit_message("").is_err());
        assert!(validate_commit_message("   ").is_err());
        assert!(validate_commit_message("fix: thing").is_ok());
        assert!(validate_commit_message(&"x".repeat(1001)).is_err());
    }

    #[test]
    fn non_repository_reports_clearly() {
        if !git_available() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let error = status(directory.path()).unwrap_err();
        assert!(
            error.contains("not a Git repository"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn live_status_stage_commit_round_trip() {
        if !git_available() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        init_repo(root);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        std::fs::write(root.join("b.txt"), "bee\n").unwrap();
        fixture_git(root, &["add", "."]);
        fixture_git(root, &["commit", "-qm", "init"]);
        assert_eq!(status(root).unwrap().entries.len(), 0);

        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("new file.txt"), "fresh\n").unwrap();
        fixture_git(root, &["mv", "b.txt", "renamed.txt"]);

        let snapshot = status(root).unwrap();
        assert_eq!(snapshot.branch.as_deref(), Some("master"));
        assert_eq!(snapshot.entries.len(), 3, "entries: {:?}", snapshot.entries);
        let modified = snapshot.entry("a.txt").unwrap().clone();
        assert!(modified.has_unstaged() && !modified.has_staged());
        assert!(snapshot.entry("new file.txt").unwrap().is_untracked());
        let renamed = snapshot.entry("renamed.txt").unwrap();
        assert_eq!(renamed.orig_path.as_deref(), Some("b.txt"));

        // Unstaged diff shows the new line; staged diff is empty until staged.
        let worktree_diff = diff(root, "a.txt", false).unwrap();
        assert!(worktree_diff.text.contains("+two"), "{}", worktree_diff.text);
        assert!(diff(root, "a.txt", true).unwrap().text.is_empty());

        // Untracked preview is a synthetic all-added diff.
        let preview = untracked_preview(root, "new file.txt").unwrap();
        assert!(preview.text.contains("+fresh"), "{}", preview.text);

        // Stage everything (space-containing name exercises literal pathspecs).
        stage(
            root,
            &[
                "a.txt".to_owned(),
                "new file.txt".to_owned(),
                "renamed.txt".to_owned(),
            ],
        )
        .unwrap();
        let snapshot = status(root).unwrap();
        assert_eq!(snapshot.staged_count(), 3);
        assert_eq!(snapshot.unstaged_count(), 0);
        assert!(diff(root, "a.txt", true).unwrap().text.contains("+two"));

        // Post-stage worktree edit splits staged/unstaged again; unstage the
        // rename via restore --staged.
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let snapshot = status(root).unwrap();
        let split = snapshot.entry("a.txt").unwrap();
        assert!(split.has_staged() && split.has_unstaged());
        assert!(
            diff(root, "a.txt", false)
                .unwrap()
                .text
                .contains("+three")
        );
        unstage(root, &["renamed.txt".to_owned()]).unwrap();
        let snapshot = status(root).unwrap();
        let renamed = snapshot.entry("renamed.txt").unwrap();
        assert!(!renamed.has_staged(), "rename still staged: {renamed:?}");
        stage(root, &["renamed.txt".to_owned()]).unwrap();

        // Save the extra line so the commit leaves a clean tree.
        stage(root, &["a.txt".to_owned()]).unwrap();
        let output = commit(root, "second commit").unwrap();
        assert!(
            output.contains("second commit") || output.contains("file"),
            "unexpected commit output: {output}"
        );
        assert!(status(root).unwrap().entries.is_empty());
    }

    #[test]
    fn live_status_from_subdirectory_uses_repo_relative_paths() {
        if !git_available() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        init_repo(root);
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(root.join("top.txt"), "top\n").unwrap();
        fixture_git(root, &["add", "."]);
        fixture_git(root, &["commit", "-qm", "init"]);

        std::fs::write(root.join("top.txt"), "top\nmore\n").unwrap();
        let snapshot = status(&sub).unwrap();
        assert_eq!(snapshot.repo_root, root.canonicalize().unwrap());
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].path, "top.txt");
        // Diff also works when addressed from the subdirectory workspace.
        assert!(diff(&sub, "top.txt", false).unwrap().text.contains("+more"));
    }

    #[test]
    fn live_no_commits_yet_and_binary_preview() {
        if !git_available() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        init_repo(root);
        std::fs::write(root.join("bin.dat"), [0_u8, 1, 2, 3]).unwrap();
        let snapshot = status(root).unwrap();
        assert!(snapshot.no_commits_yet);
        assert!(snapshot.branch.is_some());
        assert_eq!(snapshot.entries.len(), 1);
        let preview = untracked_preview(root, "bin.dat").unwrap();
        assert!(preview.text.contains("binary"), "{}", preview.text);
    }
}
