//! User-run debugger (DAP) client (Forge 0.30, P1 leftover).
//!
//! A driver task owns one DAP session (adapter process over stdio with
//! Content-Length framing, reusing the LSP protocol helpers). The app
//! talks to it through commands/events. Launching a debug session runs
//! workspace code — like Run configurations it is therefore a purely
//! user-initiated action that the app gates on workspace trust; the
//! agent has no debug tool and herewith no way to start, step, or
//! inspect a paused program.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::Command,
    sync::mpsc,
};

use crate::lsp::protocol;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct DebugLaunchConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stop_on_entry: bool,
    pub env: Vec<(String, String)>,
    /// Breakpoints to install during launch: (file, 1-based lines).
    pub breakpoints: Vec<(PathBuf, Vec<usize>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StackFrame {
    pub name: String,
    pub path: Option<PathBuf>,
    pub line: Option<usize>,
}

#[derive(Clone, Debug)]
pub enum DebugCommand {
    Launch(Box<DebugLaunchConfig>),
    Continue { thread_id: u64 },
    StepOver { thread_id: u64 },
    StepInto { thread_id: u64 },
    Pause { thread_id: u64 },
    Stop,
    SetBreakpoints { path: PathBuf, lines: Vec<usize> },
}

#[derive(Clone, Debug)]
pub enum DebugEvent {
    Launched,
    Stopped { reason: String, thread_id: Option<u64> },
    Exited { exit_code: Option<i64> },
    Terminated,
    Output { text: String },
    Frames { frames: Vec<StackFrame>, variables: Vec<(String, String)> },
    Breakpoints { path: PathBuf, verified: Vec<bool> },
    Error(String),
}

/// Resolve the DAP adapter binary + adapterID. Pure core takes the
/// environment inputs explicitly for tests.
fn resolve_adapter_from(
    override_path: Option<&str>,
    path_var: &str,
    clt_lldb_dap: &Path,
) -> Result<(PathBuf, &'static str), String> {
    if let Some(override_path) = override_path {
        let path = PathBuf::from(override_path);
        let adapter_id = if override_path.contains("codelldb") {
            "codelldb"
        } else {
            "lldb"
        };
        return Ok((path, adapter_id));
    }
    // codelldb (when installed) is the better native debugger experience;
    // the CLT lldb-dap is the zero-install fallback on macOS.
    if path_var
        .split(':')
        .map(|dir| Path::new(dir).join("codelldb"))
        .any(|candidate| candidate.is_file())
    {
        return Ok((PathBuf::from("codelldb"), "codelldb"));
    }
    if clt_lldb_dap.is_file() {
        return Ok((clt_lldb_dap.to_path_buf(), "lldb"));
    }
    for (program, adapter_id) in [("lldb-dap", "lldb")] {
        if path_var
            .split(':')
            .map(|dir| Path::new(dir).join(program))
            .any(|candidate| candidate.is_file())
        {
            return Ok((PathBuf::from(program), adapter_id));
        }
    }
    Err(
        "no debug adapter found (looked for $FORGE_DEBUG_ADAPTER, codelldb, lldb-dap, \
         and the CommandLineTools lldb-dap); install codelldb or Xcode Command Line Tools"
            .to_owned(),
    )
}

pub fn resolve_adapter() -> Result<(PathBuf, &'static str), String> {
    let override_path = std::env::var("FORGE_DEBUG_ADAPTER")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let path_var = std::env::var("PATH").unwrap_or_default();
    resolve_adapter_from(
        override_path.as_deref(),
        &path_var,
        Path::new("/Library/Developer/CommandLineTools/usr/bin/lldb-dap"),
    )
}

pub fn launch_arguments(config: &DebugLaunchConfig) -> Value {
    let env: serde_json::Map<String, Value> = config
        .env
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    json!({
        "program": config.program.to_string_lossy(),
        "args": config.args,
        "cwd": config.cwd.to_string_lossy(),
        "stopOnEntry": config.stop_on_entry,
        "env": env,
    })
}

pub fn set_breakpoints_arguments(path: &Path, lines: &[usize]) -> Value {
    json!({
        "source": {"name": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "path": path.to_string_lossy()},
        "breakpoints": lines.iter().map(|line| json!({"line": line})).collect::<Vec<_>>(),
        "lines": lines,
    })
}

// ---------------------------------------------------------------------------
// DAP client (one outstanding request at a time; events are backlogged
// and returned to the driver between requests).

struct DapClient {
    writer: mpsc::UnboundedSender<String>,
    incoming: mpsc::UnboundedReceiver<Value>,
    backlog: VecDeque<Value>,
    next_id: i64,
    child: tokio::process::Child,
    stderr_tail: Arc<std::sync::Mutex<VecDeque<String>>>,
}

impl DapClient {
    async fn connect(
        adapter_path: &Path,
        config: &DebugLaunchConfig,
    ) -> Result<Self, String> {
        let mut command = Command::new(adapter_path);
        command
            .current_dir(&config.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear();
        for key in [
            "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TMPDIR", "TEMP", "TMP",
            "SDKROOT", "DEVELOPER_DIR",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        for (key, value) in &config.env {
            command.env(key, value);
        }
        #[cfg(unix)]
        command.process_group(0);
        command.kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to start debug adapter {}: {error}", adapter_path.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "debug adapter stdin missing".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "debug adapter stdout missing".to_owned())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "debug adapter stderr missing".to_owned())?;
        let stderr_tail = Arc::new(std::sync::Mutex::new(VecDeque::<String>::new()));
        let sink = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut tail) = sink.lock() {
                    if tail.len() >= 20 {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            }
        });
        let (value_sender, value_receiver) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match protocol::read_message(&mut reader).await {
                    Ok(Some(message)) => {
                        if value_sender.send(message).is_err() {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        });
        let (writer_sender, mut writer_receiver) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = writer_receiver.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });
        Ok(Self {
            writer: writer_sender,
            incoming: value_receiver,
            backlog: VecDeque::new(),
            next_id: 1,
            child,
            stderr_tail,
        })
    }

    fn stderr_detail(&self) -> String {
        let Ok(tail) = self.stderr_tail.lock() else {
            return String::new();
        };
        if tail.is_empty() {
            return String::new();
        }
        let joined = tail.iter().rev().take(3).rev().cloned().collect::<Vec<_>>().join(" | ");
        let trimmed: String = joined.chars().take(400).collect();
        format!(" (adapter stderr: {trimmed})")
    }

    fn send(&self, value: &Value) -> Result<(), String> {
        let frame = protocol::encode_message(value)
            .map_err(|error| format!("failed to encode DAP message: {error}"))?;
        let line = String::from_utf8_lossy(&frame).into_owned();
        self.writer
            .send(line)
            .map_err(|_| "debug adapter input closed".to_owned())
    }

    /// Send a request without awaiting its response (for launch /
    /// configurationDone, whose responses adapters may defer until
    /// configuration completes). Returns the seq to correlate later.
    fn send_request(&mut self, method: &str, params: Value) -> Result<i64, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"seq": id, "type": "request", "command": method, "arguments": params}))?;
        Ok(id)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        // DAP envelopes are {seq, type:"request", command, arguments} —
        // not JSON-RPC. Responses correlate via request_seq.
        let id = self.send_request(method, params)?;
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "debug adapter timed out on {method}{}",
                    self.stderr_detail()
                ));
            }
            let Some(message) = (tokio::time::timeout(remaining, self.incoming.recv()).await)
                .map_err(|_| {
                    format!("debug adapter timed out on {method}{}", self.stderr_detail())
                })?
            else {
                return Err(format!(
                    "debug adapter closed the connection during {method}{}",
                    self.stderr_detail()
                ));
            };
            match message["type"].as_str() {
                Some("request") => {
                    // Server->client request: answer unsupported.
                    let response = json!({
                        "seq": 0,
                        "type": "response",
                        "request_seq": message["seq"].clone(),
                        "command": message["command"].clone(),
                        "success": false,
                        "message": "unsupported server->client request",
                    });
                    let _ = self.send(&response);
                }
                Some("event") => self.backlog.push_back(message),
                Some("response")
                    if message["request_seq"].as_i64() == Some(id) =>
                {
                    if message["success"].as_bool() != Some(true) {
                        return Err(format!(
                            "debug adapter error on {method}: {}",
                            message["message"].as_str().unwrap_or("unknown error")
                        ));
                    }
                    return Ok(message["body"].clone());
                }
                _ => self.backlog.push_back(message),
            }
        }
    }

    fn take_backlog(&mut self) -> Vec<Value> {
        self.backlog.drain(..).collect()
    }

    async fn shutdown(mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok()) {
            // SAFETY: pid is our own just-spawned child (group leader).
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
    }
}

// ---------------------------------------------------------------------------
// Driver task: owns the client, serializes commands against events.

async fn fetch_stack(
    client: &mut DapClient,
    preferred_thread: Option<u64>,
    events: &mpsc::UnboundedSender<DebugEvent>,
) {
    let thread_id = match client.request("threads", json!({})).await {
        Ok(result) => {
            let ids: Vec<u64> = result["threads"]
                .as_array()
                .map(|threads| {
                    threads
                        .iter()
                        .filter_map(|thread| thread["id"].as_u64())
                        .collect()
                })
                .unwrap_or_default();
            if preferred_thread.is_some_and(|preferred| ids.contains(&preferred)) {
                preferred_thread
            } else {
                ids.first().copied()
            }
        }
        Err(_) => preferred_thread,
    };
    let Some(thread_id) = thread_id else {
        let _ = events.send(DebugEvent::Frames { frames: Vec::new(), variables: Vec::new() });
        return;
    };
    let stack = match client
        .request(
            "stackTrace",
            json!({"threadId": thread_id, "startFrame": 0, "levels": 25}),
        )
        .await
    {
        Ok(result) => result,
        Err(error) => {
            let _ = events.send(DebugEvent::Output { text: format!("stackTrace failed: {error}") });
            return;
        }
    };
    let frames: Vec<StackFrame> = stack["stackFrames"]
        .as_array()
        .map(|frames| {
            frames
                .iter()
                .map(|frame| StackFrame {
                    name: frame["name"].as_str().unwrap_or("?").to_owned(),
                    path: frame["source"]["path"]
                        .as_str()
                        .map(PathBuf::from),
                    line: frame["line"].as_u64().map(|line| line as usize),
                })
                .collect()
        })
        .unwrap_or_default();
    let mut variables = Vec::new();
    if let Some(first) = frames.first() {
        if let Some(frame_id) = stack["stackFrames"][0]["id"].as_i64() {
            if let Ok(scopes) = client
                .request("scopes", json!({"frameId": frame_id}))
                .await
            {
                if let Some(reference) = scopes["scopes"][0]["variablesReference"].as_i64() {
                    if reference > 0 {
                        if let Ok(vars) = client
                            .request(
                                "variables",
                                json!({"variablesReference": reference, "count": 100}),
                            )
                            .await
                        {
                            if let Some(list) = vars["variables"].as_array() {
                                variables = list
                                    .iter()
                                    .take(100)
                                    .map(|var| {
                                        (
                                            var["name"].as_str().unwrap_or("?").to_owned(),
                                            var["value"].as_str().unwrap_or_default().to_owned(),
                                        )
                                    })
                                    .collect();
                            }
                        }
                    }
                }
            }
        }
        let _ = first;
    }
    let _ = events.send(DebugEvent::Frames { frames, variables });
}

#[allow(clippy::too_many_arguments)]
async fn handle_event(
    message: Value,
    client: &mut DapClient,
    events: &mpsc::UnboundedSender<DebugEvent>,
    launch_pending: &mut bool,
    pending_breakpoints: &[(PathBuf, Vec<usize>)],
    pending_responses: &mut std::collections::HashMap<i64, String>,
) {
    // Deferred responses (launch/configurationDone/setBreakpoints sent
    // without awaiting) arrive here: surface failures, drop successes.
    if message["type"].as_str() == Some("response") {
        if let Some(seq) = message["request_seq"].as_i64() {
            if let Some(command) = pending_responses.remove(&seq) {
                if message["success"].as_bool() != Some(true) {
                    let _ = events.send(DebugEvent::Error(format!(
                        "{command} failed: {}",
                        message["message"].as_str().unwrap_or("unknown error")
                    )));
                }
            }
        }
        return;
    }
    let Some(method) = message["event"].as_str().or_else(|| message["method"].as_str()) else {
        return;
    };
    match method {
        "initialized" => {
            if *launch_pending {
                for (path, lines) in pending_breakpoints {
                    if let Ok(seq) = client.send_request(
                        "setBreakpoints",
                        set_breakpoints_arguments(path, lines),
                    ) {
                        pending_responses.insert(seq, "setBreakpoints".to_owned());
                    }
                }
                if let Ok(seq) = client.send_request("configurationDone", json!({})) {
                    pending_responses.insert(seq, "configurationDone".to_owned());
                }
                *launch_pending = false;
            }
        }
        "stopped" => {
            let body = &message["body"];
            let reason = body["reason"].as_str().unwrap_or("stopped").to_owned();
            let thread_id = body["threadId"].as_u64();
            let _ = events.send(DebugEvent::Stopped { reason, thread_id });
            fetch_stack(client, thread_id, events).await;
        }
        "exited" => {
            let exit_code = message["body"]["exitCode"].as_i64();
            let _ = events.send(DebugEvent::Exited { exit_code });
        }
        "terminated" => {
            pending_responses.clear();
            let _ = events.send(DebugEvent::Terminated);
        }
        "output" => {
            let text = message["body"]["output"].as_str().unwrap_or_default().to_owned();
            if !text.is_empty() {
                let _ = events.send(DebugEvent::Output { text });
            }
        }
        _ => {}
    }
}

async fn driver_loop(
    mut commands: mpsc::UnboundedReceiver<DebugCommand>,
    events: mpsc::UnboundedSender<DebugEvent>,
) {
    let mut client: Option<DapClient> = None;
    let mut launch_pending = false;
    let mut pending_breakpoints: Vec<(PathBuf, Vec<usize>)> = Vec::new();
    let mut pending_responses: std::collections::HashMap<i64, String> =
        std::collections::HashMap::new();
    loop {
        // Drain events backlogged during requests first.
        if let Some(active) = client.as_mut() {
            let backlog = active.take_backlog();
            for message in backlog {
                handle_event(
                    message,
                    active,
                    &events,
                    &mut launch_pending,
                    &pending_breakpoints,
                    &mut pending_responses,
                )
                .await;
            }
        }
        tokio::select! {
            biased;
            maybe_command = commands.recv() => {
                let Some(command) = maybe_command else {
                    if let Some(active) = client.take() {
                        active.shutdown().await;
                    }
                    break;
                };
                match command {
                    DebugCommand::Launch(config) => {
                        if client.is_some() {
                            let _ = events.send(DebugEvent::Error(
                                "a debug session is already running (stop it first)".to_owned(),
                            ));
                            continue;
                        }
                        let launched = async {
                            let (adapter_path, adapter_id) = resolve_adapter()?;
                            let mut dap = DapClient::connect(&adapter_path, &config).await?;
                            dap.request(
                                "initialize",
                                json!({
                                    "adapterID": adapter_id,
                                    "pathFormat": "path",
                                    "linesStartAt1": true,
                                    "columnsStartAt1": true,
                                    "supportsVariableType": true,
                                }),
                            )
                            .await
                            .map_err(|error| format!("debug adapter initialize failed: {error}"))?;
                            // Deferred launch: adapters may not respond
                            // to launch until after configurationDone.
                            let launch_seq = dap
                                .send_request("launch", launch_arguments(&config))
                                .map_err(|error| format!("debug launch failed: {error}"))?;
                            Ok::<(DapClient, i64), String>((dap, launch_seq))
                        }
                        .await;
                        match launched {
                            Ok((dap, launch_seq)) => {
                                client = Some(dap);
                                launch_pending = true;
                                pending_breakpoints = config.breakpoints.clone();
                                pending_responses.insert(launch_seq, "launch".to_owned());
                                let _ = events.send(DebugEvent::Launched);
                            }
                            Err(error) => {
                                let _ = events.send(DebugEvent::Error(error));
                            }
                        }
                    }
                    DebugCommand::Continue { thread_id } => {
                        match client.as_mut() {
                            Some(active) => {
                                let _ = active.request("continue", json!({"threadId": thread_id})).await;
                            }
                            None => { let _ = events.send(DebugEvent::Error("no debug session".to_owned())); }
                        }
                    }
                    DebugCommand::StepOver { thread_id } => {
                        match client.as_mut() {
                            Some(active) => {
                                let _ = active.request("next", json!({"threadId": thread_id, "granularity": "statement"})).await;
                            }
                            None => { let _ = events.send(DebugEvent::Error("no debug session".to_owned())); }
                        }
                    }
                    DebugCommand::StepInto { thread_id } => {
                        match client.as_mut() {
                            Some(active) => {
                                let _ = active.request("stepIn", json!({"threadId": thread_id, "granularity": "statement"})).await;
                            }
                            None => { let _ = events.send(DebugEvent::Error("no debug session".to_owned())); }
                        }
                    }
                    DebugCommand::Pause { thread_id } => {
                        match client.as_mut() {
                            Some(active) => {
                                let _ = active.request("pause", json!({"threadId": thread_id})).await;
                            }
                            None => { let _ = events.send(DebugEvent::Error("no debug session".to_owned())); }
                        }
                    }
                    DebugCommand::SetBreakpoints { path, lines } => {
                        match client.as_mut() {
                            Some(active) => {
                                match active.request("setBreakpoints", set_breakpoints_arguments(&path, &lines)).await {
                                    Ok(result) => {
                                        let verified = result["breakpoints"]
                                            .as_array()
                                            .map(|items| items.iter().map(|bp| bp["verified"].as_bool().unwrap_or(false)).collect())
                                            .unwrap_or_default();
                                        let _ = events.send(DebugEvent::Breakpoints { path, verified });
                                    }
                                    Err(error) => {
                                        let _ = events.send(DebugEvent::Output { text: format!("setBreakpoints failed: {error}") });
                                    }
                                }
                            }
                            None => {
                                // Remember for launch.
                                pending_breakpoints.retain(|(existing, _)| existing != &path);
                                if !lines.is_empty() {
                                    pending_breakpoints.push((path, lines));
                                }
                            }
                        }
                    }
                    DebugCommand::Stop => {
                        if let Some(mut active) = client.take() {
                            let _ = active.request("disconnect", json!({"terminateDebuggee": true, "restart": false})).await;
                            active.shutdown().await;
                        }
                        launch_pending = false;
                        pending_responses.clear();
                        let _ = events.send(DebugEvent::Terminated);
                    }
                }
            }
            message = async {
                match client.as_mut() {
                    Some(active) => active.incoming.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match message {
                    Some(message) => {
                        if let Some(active) = client.as_mut() {
                            handle_event(
                                message,
                                active,
                                &events,
                                &mut launch_pending,
                                &pending_breakpoints,
                                &mut pending_responses,
                            )
                            .await;
                        }
                    }
                    None => {
                        client = None;
                        launch_pending = false;
                        let _ = events.send(DebugEvent::Terminated);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// App-facing handle (synchronous sends, non-blocking event polling).

pub struct DebugHandle {
    runtime: Option<tokio::runtime::Runtime>,
    commands: Option<mpsc::UnboundedSender<DebugCommand>>,
    events: mpsc::UnboundedReceiver<DebugEvent>,
}

impl DebugHandle {
    pub fn new() -> Self {
        let (command_sender, command_receiver) = mpsc::unbounded_channel();
        let (event_sender, event_receiver) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("forge-debug")
            .build()
            .ok();
        if let Some(runtime) = &runtime {
            runtime.spawn(driver_loop(command_receiver, event_sender));
        }
        let has_runtime = runtime.is_some();
        Self {
            runtime,
            commands: if has_runtime { Some(command_sender) } else { None },
            events: event_receiver,
        }
    }

    fn send(&self, command: DebugCommand) -> bool {
        match &self.commands {
            Some(sender) => sender.send(command).is_ok(),
            None => false,
        }
    }

    pub fn launch(&self, config: DebugLaunchConfig) -> bool {
        self.send(DebugCommand::Launch(Box::new(config)))
    }

    pub fn continue_thread(&self, thread_id: u64) -> bool {
        self.send(DebugCommand::Continue { thread_id })
    }

    pub fn step_over(&self, thread_id: u64) -> bool {
        self.send(DebugCommand::StepOver { thread_id })
    }

    pub fn step_into(&self, thread_id: u64) -> bool {
        self.send(DebugCommand::StepInto { thread_id })
    }

    pub fn pause(&self, thread_id: u64) -> bool {
        self.send(DebugCommand::Pause { thread_id })
    }

    pub fn stop(&self) -> bool {
        self.send(DebugCommand::Stop)
    }

    pub fn set_breakpoints(&self, path: PathBuf, lines: Vec<usize>) -> bool {
        self.send(DebugCommand::SetBreakpoints { path, lines })
    }

    pub fn try_recv_event(
        &mut self,
    ) -> Result<DebugEvent, mpsc::error::TryRecvError> {
        self.events.try_recv()
    }
}

impl Default for DebugHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DebugHandle {
    fn drop(&mut self) {
        let _ = self.send(DebugCommand::Stop);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_arguments_shape() {
        let config = DebugLaunchConfig {
            program: PathBuf::from("/tmp/app"),
            args: vec!["--flag".to_owned()],
            cwd: PathBuf::from("/tmp"),
            stop_on_entry: true,
            env: vec![("A".to_owned(), "1".to_owned())],
            breakpoints: Vec::new(),
        };
        let value = launch_arguments(&config);
        assert_eq!(value["program"], "/tmp/app");
        assert_eq!(value["args"][0], "--flag");
        assert_eq!(value["stopOnEntry"], true);
        assert_eq!(value["env"]["A"], "1");
    }

    #[test]
    fn set_breakpoints_arguments_shape() {
        let value = set_breakpoints_arguments(Path::new("/tmp/src/main.rs"), &[3, 9]);
        assert_eq!(value["source"]["path"], "/tmp/src/main.rs");
        assert_eq!(value["breakpoints"][0]["line"], 3);
        assert_eq!(value["breakpoints"][1]["line"], 9);
        assert_eq!(value["lines"][1], 9);
    }

    #[test]
    fn adapter_resolution_prefers_override_then_clt_then_path() {
        let missing = Path::new("/nonexistent/lldb-dap");
        let (path, id) = resolve_adapter_from(Some("/x/codelldb"), "", missing).unwrap();
        assert_eq!(path, PathBuf::from("/x/codelldb"));
        assert_eq!(id, "codelldb");

        let clt = std::env::temp_dir().join("lldb-dap");
        std::fs::write(&clt, "").unwrap();
        let (path, id) = resolve_adapter_from(None, "/usr/bin", &clt).unwrap();
        assert_eq!(path, clt);
        assert_eq!(id, "lldb");
        // codelldb in PATH beats the CLT fallback.
        let bin_dir = std::env::temp_dir().join("forge-dap-test-bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(bin_dir.join("codelldb"), "").unwrap();
        let (path, id) =
            resolve_adapter_from(None, bin_dir.to_string_lossy().as_ref(), &clt).unwrap();
        assert_eq!(path, PathBuf::from("codelldb"));
        assert_eq!(id, "codelldb");
        let _ = std::fs::remove_dir_all(&bin_dir);
        let _ = std::fs::remove_file(&clt);

        let no_clt = Path::new("/definitely/missing/lldb-dap");
        let (path, id) = resolve_adapter_from(None, "/usr/bin:/bin", no_clt)
            .unwrap_or_else(|_| (PathBuf::new(), ""));
        // /usr/bin may or may not contain codelldb on this machine; the
        // contract is: Ok only with a real candidate, else Err.
        if !path.as_os_str().is_empty() {
            assert!(id == "codelldb" || id == "lldb");
        }
        assert!(resolve_adapter_from(None, "/nonexistent-dir", no_clt).is_err());
    }
}
