use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};

use egui::Context;
use serde_json::{Value, json};
use tokio::{
    io::AsyncReadExt as _,
    process::{Child, Command},
    runtime::Runtime,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub reason: String,
}

impl CommandRequest {
    pub fn cargo_check(root: &Path) -> Self {
        Self {
            program: "cargo".to_owned(),
            args: vec!["check".to_owned(), "--workspace".to_owned()],
            cwd: root.to_path_buf(),
            reason: "Check whether the accepted Rust changes compile.".to_owned(),
        }
    }

    pub fn cargo_test(root: &Path) -> Self {
        Self {
            program: "cargo".to_owned(),
            args: vec!["test".to_owned(), "--workspace".to_owned()],
            cwd: root.to_path_buf(),
            reason: "Run the workspace tests for the accepted Rust changes.".to_owned(),
        }
    }

    pub fn command_line(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn validate(&self, root: &Path) -> Result<PathBuf, String> {
        let root = root
            .canonicalize()
            .map_err(|error| format!("cannot resolve workspace root: {error}"))?;
        let cwd = if self.cwd.is_absolute() {
            self.cwd.clone()
        } else {
            root.join(&self.cwd)
        };
        let cwd = cwd
            .canonicalize()
            .map_err(|error| format!("cannot resolve command directory: {error}"))?;
        if !cwd.starts_with(&root) {
            return Err("command directory escapes the workspace".to_owned());
        }
        if !cwd.is_dir() {
            return Err("command directory is not a directory".to_owned());
        }
        if self.reason.chars().count() > 500 {
            return Err("command reason is too long".to_owned());
        }
        if self.args.is_empty() || self.args.len() > 16 {
            return Err("command must contain 1–16 arguments".to_owned());
        }
        if self.args.iter().any(|argument| argument.len() > 200) {
            return Err("command argument is too long".to_owned());
        }

        CommandPolicy::default().validate_request(self)?;
        Ok(cwd)
    }
}

#[derive(Clone, Debug)]
pub struct CommandPolicy {
    pub allowed_programs: BTreeSet<String>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl Default for CommandPolicy {
    fn default() -> Self {
        Self {
            allowed_programs: BTreeSet::from(["cargo".to_owned()]),
            timeout: Duration::from_secs(120),
            max_output_bytes: 64 * 1024,
        }
    }
}

impl CommandPolicy {
    pub fn validate_request(&self, request: &CommandRequest) -> Result<(), String> {
        if !self.allowed_programs.contains(&request.program) {
            return Err(format!("program is not allowed: {}", request.program));
        }
        if request.program != "cargo" {
            return Err("only the constrained Cargo runner is available".to_owned());
        }
        let Some(subcommand) = request.args.first().map(String::as_str) else {
            return Err("missing Cargo subcommand".to_owned());
        };
        if !matches!(subcommand, "check" | "test") {
            return Err(format!("Cargo subcommand is not allowed: {subcommand}"));
        }
        const ALLOWED_FLAGS: &[&str] = &[
            "--workspace",
            "--all-targets",
            "--no-fail-fast",
            "--quiet",
            "--offline",
            "--locked",
        ];
        for argument in &request.args[1..] {
            if !ALLOWED_FLAGS.contains(&argument.as_str()) {
                return Err(format!(
                    "Cargo argument is not allowed by the verification policy: {argument}"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    Exited(Option<i32>),
    TimedOut,
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct CommandOutput {
    pub request: CommandRequest,
    pub outcome: CommandOutcome,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub duration: Duration,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.outcome == CommandOutcome::Exited(Some(0))
    }

    pub fn status_label(&self) -> String {
        match self.outcome {
            CommandOutcome::Exited(Some(code)) => format!("exit code {code}"),
            CommandOutcome::Exited(None) => "terminated by signal".to_owned(),
            CommandOutcome::TimedOut => "timed out".to_owned(),
            CommandOutcome::Cancelled => "cancelled".to_owned(),
        }
    }

    pub fn to_json(&self) -> Value {
        let (status, exit_code) = match self.outcome {
            CommandOutcome::Exited(code) => ("exited", code),
            CommandOutcome::TimedOut => ("timed_out", None),
            CommandOutcome::Cancelled => ("cancelled", None),
        };
        json!({
            "program": self.request.program,
            "args": self.request.args,
            "cwd": self.request.cwd,
            "status": status,
            "exit_code": exit_code,
            "success": self.success(),
            "stdout": self.stdout,
            "stderr": self.stderr,
            "truncated": self.truncated,
            "duration_ms": self.duration.as_millis(),
        })
    }

    pub fn display_text(&self) -> String {
        let mut text = format!(
            "$ {}\nstatus: {}\n",
            self.request.command_line(),
            self.status_label()
        );
        if !self.stdout.is_empty() {
            text.push_str("\nstdout:\n");
            text.push_str(&self.stdout);
        }
        if !self.stderr.is_empty() {
            text.push_str("\nstderr:\n");
            text.push_str(&self.stderr);
        }
        if self.truncated {
            text.push_str("\n… output truncated by Forge …");
        }
        text
    }
}

#[derive(Debug)]
pub struct CommandEvent {
    pub generation: u64,
    pub result: Result<CommandOutput, String>,
}

pub struct CommandHandle {
    policy: CommandPolicy,
    runtime: Option<Runtime>,
    sender: std::sync::mpsc::Sender<CommandEvent>,
    receiver: std::sync::mpsc::Receiver<CommandEvent>,
    cancel: Arc<AtomicBool>,
    current_pid: Arc<AtomicI32>,
}

impl CommandHandle {
    pub fn new(policy: CommandPolicy) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("forge-command")
            .build()
            .map_err(|error| format!("failed to start command runtime: {error}"))?;
        let (sender, receiver) = std::sync::mpsc::channel();
        Ok(Self {
            policy,
            runtime: Some(runtime),
            sender,
            receiver,
            cancel: Arc::new(AtomicBool::new(false)),
            current_pid: Arc::new(AtomicI32::new(0)),
        })
    }

    pub fn try_recv(&self) -> Result<CommandEvent, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
        signal_current_process_group(&self.current_pid);
    }

    pub fn start(
        &mut self,
        request: CommandRequest,
        workspace_root: PathBuf,
        generation: u64,
        context: Context,
    ) -> Result<(), String> {
        request.validate(&workspace_root)?;
        self.cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        let sender = self.sender.clone();
        let policy = self.policy.clone();
        let pid_slot = self.current_pid.clone();
        let Some(runtime) = &self.runtime else {
            return Err("command runtime is stopped".to_owned());
        };
        runtime.spawn(async move {
            let result = execute_with_policy_inner(
                request,
                &workspace_root,
                &policy,
                &cancel,
                Some(pid_slot),
            )
            .await;
            let _ = sender.send(CommandEvent { generation, result });
            context.request_repaint();
        });
        Ok(())
    }
}

impl Drop for CommandHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        signal_current_process_group(&self.current_pid);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn signal_current_process_group(pid_slot: &AtomicI32) {
    let pid = pid_slot.load(Ordering::Acquire);
    if pid > 0 {
        signal_process_group(pid);
    }
}

fn signal_process_group(pid: i32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
}

pub async fn execute_with_policy(
    request: CommandRequest,
    workspace_root: &Path,
    policy: &CommandPolicy,
    cancel: &AtomicBool,
) -> Result<CommandOutput, String> {
    execute_with_policy_inner(request, workspace_root, policy, cancel, None).await
}

async fn execute_with_policy_inner(
    request: CommandRequest,
    workspace_root: &Path,
    policy: &CommandPolicy,
    cancel: &AtomicBool,
    pid_slot: Option<Arc<AtomicI32>>,
) -> Result<CommandOutput, String> {
    let cwd = request.validate(workspace_root)?;
    policy.validate_request(&request)?;
    let started = Instant::now();
    let mut command = Command::new(&request.program);
    command
        .args(&request.args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("CI", "1")
        .env("CARGO_TERM_COLOR", "never");
    for key in [
        "PATH",
        "HOME",
        "TMPDIR",
        "TEMP",
        "TMP",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "PKG_CONFIG_PATH",
        "SDKROOT",
        "DEVELOPER_DIR",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(unix)]
    command.process_group(0);
    command.kill_on_drop(true);

    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to start {}: {error}", request.command_line()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "command stdout was not captured".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "command stderr was not captured".to_owned())?;
    if let Some(slot) = &pid_slot {
        if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
            slot.store(pid, Ordering::Release);
        }
    }
    let result = run_child(child, stdout, stderr, policy, cancel, started).await;
    if let Some(slot) = &pid_slot {
        slot.store(0, Ordering::Release);
    }
    let executed = result?;
    Ok(CommandOutput {
        request,
        outcome: executed.outcome,
        stdout: executed.stdout,
        stderr: executed.stderr,
        truncated: executed.truncated,
        duration: executed.duration,
    })
}

struct ExecutedChild {
    outcome: CommandOutcome,
    stdout: String,
    stderr: String,
    truncated: bool,
    duration: Duration,
}

async fn run_child(
    mut child: Child,
    mut stdout: tokio::process::ChildStdout,
    mut stderr: tokio::process::ChildStderr,
    policy: &CommandPolicy,
    cancel: &AtomicBool,
    started: Instant,
) -> Result<ExecutedChild, String> {
    let child_pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    let deadline = tokio::time::Instant::now() + policy.timeout;
    let termination_grace = Duration::from_secs(1);
    let mut outcome: Option<CommandOutcome> = None;
    let mut terminating = false;
    let mut termination_deadline: Option<tokio::time::Instant> = None;
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut stdout_buffer = [0_u8; 8192];
    let mut stderr_buffer = [0_u8; 8192];

    loop {
        if outcome.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => outcome = Some(CommandOutcome::Exited(status.code())),
                Ok(None) => {}
                Err(error) => return Err(format!("failed to wait for command: {error}")),
            }
        }

        let now = tokio::time::Instant::now();
        if !terminating && cancel.load(Ordering::Acquire) {
            terminate_process_group(&mut child, child_pid).await;
            outcome = Some(CommandOutcome::Cancelled);
            terminating = true;
            termination_deadline = Some(now + termination_grace);
        } else if !terminating && now >= deadline {
            terminate_process_group(&mut child, child_pid).await;
            outcome = Some(CommandOutcome::TimedOut);
            terminating = true;
            termination_deadline = Some(now + termination_grace);
        }

        if outcome.is_some() && stdout_done && stderr_done {
            if let Some(pid) = child_pid {
                signal_process_group(pid);
            }
            break;
        }
        if termination_deadline.is_some_and(|deadline| now >= deadline) {
            stdout_truncated |= !stdout_done;
            stderr_truncated |= !stderr_done;
            // Last chance to reap a descendant still holding the pipes
            // (the EOF path above signals again too; a grandchild that
            // ignored the first group signal gets this one).
            if let Some(pid) = child_pid {
                signal_process_group(pid);
            }
            break;
        }

        if stdout_done && stderr_done {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }

        tokio::select! {
            read = stdout.read(&mut stdout_buffer), if !stdout_done => {
                match read {
                    Ok(0) => stdout_done = true,
                    Ok(count) => stdout_truncated |= append_capped(
                        &mut stdout_bytes,
                        &stdout_buffer[..count],
                        policy.max_output_bytes,
                    ),
                    Err(_) => {
                        stdout_done = true;
                        stdout_truncated = true;
                    }
                }
            }
            read = stderr.read(&mut stderr_buffer), if !stderr_done => {
                match read {
                    Ok(0) => stderr_done = true,
                    Ok(count) => stderr_truncated |= append_capped(
                        &mut stderr_bytes,
                        &stderr_buffer[..count],
                        policy.max_output_bytes,
                    ),
                    Err(_) => {
                        stderr_done = true;
                        stderr_truncated = true;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }

    Ok(ExecutedChild {
        outcome: outcome.expect("command loop always records an outcome"),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        truncated: stdout_truncated || stderr_truncated,
        duration: started.elapsed(),
    })
}

fn append_capped(captured: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    let remaining = limit.saturating_sub(captured.len());
    if remaining > 0 {
        captured.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    chunk.len() > remaining
}

async fn terminate_process_group(child: &mut Child, pid: Option<i32>) {
    if let Some(pid) = pid.or_else(|| child.id().and_then(|pid| i32::try_from(pid).ok())) {
        signal_process_group(pid);
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[cfg(test)]
async fn read_capped<R>(mut reader: R, limit: usize) -> Result<(String, bool), String>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let mut captured = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| format!("failed to read command output: {error}"))?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(captured.len());
        if remaining > 0 {
            captured.extend_from_slice(&buffer[..read.min(remaining)]);
        }
        if read > remaining {
            truncated = true;
        }
    }
    Ok((String::from_utf8_lossy(&captured).into_owned(), truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: &[&str]) -> CommandRequest {
        CommandRequest {
            program: "cargo".to_owned(),
            args: args.iter().map(|argument| (*argument).to_owned()).collect(),
            cwd: PathBuf::from("."),
            reason: "test".to_owned(),
        }
    }

    #[test]
    fn policy_accepts_only_narrow_cargo_verification() {
        let policy = CommandPolicy::default();
        assert!(policy.validate_request(&request(&["check", "--workspace"])).is_ok());
        assert!(policy.validate_request(&request(&["test", "--locked"])).is_ok());
        for args in [
            &["run"][..],
            &["fmt"][..],
            &["check", "--manifest-path", "../Cargo.toml"][..],
            &["test", "--config", "evil.toml"][..],
            &["check", "; rm -rf /"][..],
        ] {
            assert!(policy.validate_request(&request(args)).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn rejects_non_cargo_programs_and_workspace_escapes() {
        let directory = tempfile::tempdir().unwrap();
        let mut invalid = request(&["check"]);
        invalid.program = "cargo; echo injected".to_owned();
        assert!(invalid.validate(directory.path()).is_err());

        let mut escaping = request(&["check"]);
        escaping.cwd = PathBuf::from("..");
        assert!(escaping.validate(directory.path()).is_err());
    }

    #[tokio::test]
    async fn capped_output_is_valid_utf8_and_marks_truncation() {
        let (mut writer, reader) = tokio::io::duplex(64);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            writer.write_all(&[0xf0, 0x9f, 0xa6, 0x80, b'a', b'b', 0xff]).await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let (text, truncated) = read_capped(reader, 5).await.unwrap();
        assert!(truncated);
        assert_eq!(text.as_bytes().len(), 5);
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deadline_covers_descendant_holding_stdout_and_reaps_group() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("fake-cargo.sh");
        let pid_file = directory.path().join("grandchild.pid");
        // Portable grandchild: plain `sleep` holding the inherited stdout
        // pipe (the previous `exec -a` argv0 trick only works in bash,
        // not dash — Ubuntu's /bin/sh — where the grandchild died at once).
        std::fs::write(
            &script,
            "#!/bin/sh\nsleep 63 &\necho $! > \"$1\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = Command::new("/bin/sh")
            .arg(&script)
            .arg(&pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let policy = CommandPolicy {
            timeout: Duration::from_millis(250),
            ..Default::default()
        };
        let output = run_child(
            child,
            stdout,
            stderr,
            &policy,
            &AtomicBool::new(false),
            Instant::now(),
        )
        .await
        .unwrap();
        assert_eq!(output.outcome, CommandOutcome::TimedOut);
        assert!(output.duration < Duration::from_secs(5));

        let pid_text = std::fs::read_to_string(&pid_file).unwrap();
        let pid: i32 = pid_text.trim().parse().unwrap();
        // SAFETY: pid came from our own just-spawned script's $! record.
        // A zombie still answers kill(pid, 0) but is dead for our purposes
        // (it holds no pipes); treat Linux state Z as reaped.
        #[cfg(target_os = "linux")]
        let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(')').next().map(|rest| rest.trim_start().starts_with('Z')))
            .unwrap_or(false);
        #[cfg(not(target_os = "linux"))]
        let zombie = false;
        let alive = unsafe { libc::kill(pid, 0) } == 0 && !zombie;
        if alive {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        assert!(!alive, "grandchild holding stdout survived command timeout");
    }
}
