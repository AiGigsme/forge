pub mod protocol;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::mpsc::{Receiver, Sender},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use egui::Context;
use lsp_types::{
    CompletionItem, CompletionResponse, GotoDefinitionResponse, Hover, HoverContents, Location,
    MarkedString, Position, PositionEncodingKind, PublishDiagnosticsParams,
};
use protocol::{read_message, write_message};
use url::Url;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    runtime::Runtime,
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
    time::Instant,
};

use crate::{
    diagnostics::{LspStatus, SharedDiagnostics, read_store, write_store},
    document::RecordedLspEdit,
};

const CHANGE_DEBOUNCE: Duration = Duration::from_millis(60);
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncKind {
    Full,
    Incremental,
}

#[derive(Clone, Copy, Debug)]
enum SemanticKind {
    Definition,
    Hover,
    Completion,
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct DefinitionTarget {
    pub path: PathBuf,
    pub range: lsp_types::Range,
    pub selection_range: lsp_types::Range,
    pub encoding: PositionEncodingKind,
}

#[derive(Debug)]
pub enum LspEvent {
    Status(LspStatus),
    Log(String),
    DiagnosticsChanged(PathBuf),
    Definition {
        request_id: u64,
        origin: PathBuf,
        revision: u64,
        result: Result<Vec<DefinitionTarget>, String>,
    },
    Hover {
        request_id: u64,
        origin: PathBuf,
        revision: u64,
        result: Result<Option<String>, String>,
    },
    Completion {
        request_id: u64,
        origin: PathBuf,
        revision: u64,
        result: Result<Vec<CompletionItem>, String>,
    },
}

enum LspCommand {
    Open {
        path: PathBuf,
        version: i64,
        text: String,
    },
    Change {
        path: PathBuf,
        version: i64,
        text: String,
        edits: Vec<RecordedLspEdit>,
    },
    Save {
        path: PathBuf,
        version: i64,
        text: String,
        edits: Vec<RecordedLspEdit>,
    },
    Close {
        path: PathBuf,
    },
    Semantic {
        request_id: u64,
        kind: SemanticKind,
        path: PathBuf,
        revision: u64,
        position: Position,
    },
    Shutdown,
}

/// Which language server Forge runs for a workspace (Forge 0.21).
///
/// One server at a time (v1): detection priority is Rust > Python >
/// TypeScript/JavaScript by workspace marker files. Mixed-language
/// workspaces get the highest-priority server; the others stay
/// syntax-only until a multi-server manager replaces this selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LspServerKind {
    RustAnalyzer,
    Pyright,
    TypeScript,
}

impl LspServerKind {
    pub fn detect(root: &Path) -> Option<Self> {
        Self::detect_all(root).into_iter().next()
    }

    /// All servers applicable to this workspace, in priority order
    /// (multi-server since 0.25: mixed-language workspaces run each
    /// detected server concurrently, routed by file extension).
    pub fn detect_all(root: &Path) -> Vec<Self> {
        let has = |name: &str| root.join(name).is_file();
        let mut kinds = Vec::new();
        if has("Cargo.toml") {
            kinds.push(Self::RustAnalyzer);
        }
        if has("pyproject.toml")
            || has("setup.py")
            || has("setup.cfg")
            || has("requirements.txt")
            || has("Pipfile")
        {
            kinds.push(Self::Pyright);
        }
        if has("package.json") || has("tsconfig.json") || has("jsconfig.json") {
            kinds.push(Self::TypeScript);
        }
        kinds
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::RustAnalyzer => "rust-analyzer",
            Self::Pyright => "Pyright",
            Self::TypeScript => "TypeScript language server",
        }
    }

    pub fn command(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::RustAnalyzer => ("rust-analyzer", &[]),
            Self::Pyright => ("pyright-langserver", &["--stdio"]),
            Self::TypeScript => ("typescript-language-server", &["--stdio"]),
        }
    }

    pub fn install_hint(self) -> &'static str {
        match self {
            Self::RustAnalyzer => "install it with `rustup component add rust-analyzer`",
            Self::Pyright => "install it with `pip install pyright` or `brew install pyright`",
            Self::TypeScript => {
                "install it with `npm install -g typescript-language-server` and add typescript@5 to the workspace (`npm install -D typescript@5`; TS 7 dropped tsserver.js)"
            }
        }
    }

    pub fn serves_path(self, path: &Path) -> bool {
        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            return false;
        };
        match self {
            Self::RustAnalyzer => extension == "rs",
            Self::Pyright => matches!(extension, "py" | "pyi"),
            Self::TypeScript => matches!(
                extension,
                "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs"
            ),
        }
    }
}

struct ServerSlot {
    kind: LspServerKind,
    runtime: Runtime,
    commands: UnboundedSender<LspCommand>,
}

pub struct LspHandle {
    root: PathBuf,
    diagnostics: SharedDiagnostics,
    context: Context,
    /// One slot per running server (multi-server since 0.25). All slots
    /// share a single diagnostics epoch (bumped once per `start` batch),
    /// so stale-event invalidation works at handle granularity.
    slots: Vec<ServerSlot>,
    event_sender: Sender<LspEvent>,
    events: Receiver<LspEvent>,
    /// Workspace trust gate (Forge 0.19): while false, no language-server
    /// process is ever started — starting one can execute build scripts
    /// and proc macros from an untrusted workspace.
    trusted: bool,
}

impl LspHandle {
    pub fn new(root: PathBuf, diagnostics: SharedDiagnostics, context: Context) -> Self {
        Self::new_with_trust(root, diagnostics, context, true)
    }

    pub fn new_with_trust(
        root: PathBuf,
        diagnostics: SharedDiagnostics,
        context: Context,
        trusted: bool,
    ) -> Self {
        let (event_sender, events) = std::sync::mpsc::channel();
        let mut handle = Self {
            root,
            diagnostics,
            context,
            slots: Vec::new(),
            event_sender,
            events,
            trusted,
        };
        if handle.trusted {
            handle.start();
        }
        handle
    }

    /// Highest-priority running server (compat helper for single-server
    /// callers/tests).
    pub fn server_kind(&self) -> Option<LspServerKind> {
        self.slots.first().map(|slot| slot.kind)
    }

    /// All running servers, in detection priority order.
    pub fn server_kinds(&self) -> Vec<LspServerKind> {
        self.slots.iter().map(|slot| slot.kind).collect()
    }

    pub fn server_label(&self) -> String {
        if self.slots.is_empty() {
            "language server".to_owned()
        } else {
            self.slots
                .iter()
                .map(|slot| slot.kind.label())
                .collect::<Vec<_>>()
                .join(" + ")
        }
    }

    /// Whether any running server handles this path (drives document sync
    /// routing and the editor's semantic-action buttons).
    pub fn serves_path(&self, path: &Path) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.kind.serves_path(path))
    }

    /// Negotiated encoding for the server serving `path` (recorded per
    /// file by its actor at open/change time; falls back to the store's
    /// first-file encoding for not-yet-open files).
    pub fn position_encoding_for(&self, path: &Path) -> PositionEncodingKind {
        read_store(&self.diagnostics)
            .encoding_for(path)
            .unwrap_or_else(|| self.position_encoding())
    }

    pub fn is_trusted(&self) -> bool {
        self.trusted
    }

    pub fn is_running(&self) -> bool {
        !self.slots.is_empty()
    }

    /// Apply a trust change. Revoking stops the server immediately;
    /// trusting optionally starts it for the current root right away
    /// (workspace-switch code passes `autostart: false` and lets
    /// `set_workspace` perform the start for the new root).
    pub fn set_trusted(&mut self, trusted: bool, autostart: bool) {
        self.trusted = trusted;
        if trusted {
            if autostart && self.slots.is_empty() {
                self.start();
            }
        } else {
            self.stop();
        }
    }

    pub fn try_recv(&self) -> Result<LspEvent, std::sync::mpsc::TryRecvError> {
        self.events.try_recv()
    }

    pub fn start(&mut self) {
        if !self.slots.is_empty() || !self.trusted {
            return;
        }
        let kinds = LspServerKind::detect_all(&self.root);
        if kinds.is_empty() {
            return;
        }
        let epoch = write_store(&self.diagnostics).begin_session();
        let mut failure: Option<String> = None;
        for kind in kinds {
            if kind == LspServerKind::TypeScript && typescript_tsserver_missing(&self.root) {
                failure = Some(format!(
                    "{} cannot start: this workspace's typescript has no lib/tsserver.js (TypeScript 7 dropped it) — use typescript@5 in the workspace",
                    kind.label()
                ));
                continue;
            }
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name(format!("forge-lsp-{}", kind.label()))
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    failure = Some(error.to_string());
                    continue;
                }
            };
            let (command_sender, command_receiver) = tokio::sync::mpsc::unbounded_channel();
            runtime.spawn(run_lsp(
                epoch,
                kind,
                self.root.clone(),
                command_receiver,
                self.event_sender.clone(),
                self.context.clone(),
                self.diagnostics.clone(),
            ));
            self.slots.push(ServerSlot {
                kind,
                runtime,
                commands: command_sender,
            });
        }
        if self.slots.is_empty() {
            if let Some(message) = failure {
                self.set_status(LspStatus::Failed(message));
            }
        }
    }

    pub fn restart(&mut self) {
        self.stop();
        if self.trusted {
            self.start();
        }
    }

    pub fn set_workspace(&mut self, root: PathBuf) {
        self.stop();
        self.root = root;
        write_store(&self.diagnostics).clear();
        if self.trusted {
            self.start();
        }
    }

    pub fn position_encoding(&self) -> PositionEncodingKind {
        read_store(&self.diagnostics).position_encoding()
    }

    fn serves(&self, path: &Path) -> bool {
        self.serves_path(path)
    }

    pub fn open_document(&self, path: PathBuf, version: i64, text: String) {
        if !self.serves(&path) {
            return;
        }
        // The serving actor records the document with its own negotiated
        // encoding (multi-server: encodings differ per server).
        if let Some(sender) = self.sender_for_path(&path) {
            let _ = sender.send(LspCommand::Open { path, version, text });
        }
    }

    pub fn change_document(
        &self,
        path: PathBuf,
        version: i64,
        text: String,
        edits: Vec<RecordedLspEdit>,
    ) {
        if !self.serves(&path) {
            return;
        }
        if let Some(sender) = self.sender_for_path(&path) {
            let _ = sender.send(LspCommand::Change {
                path,
                version,
                text,
                edits,
            });
        }
    }

    pub fn save_document(
        &self,
        path: PathBuf,
        version: i64,
        text: String,
        edits: Vec<RecordedLspEdit>,
    ) {
        if !self.serves(&path) {
            return;
        }
        if let Some(sender) = self.sender_for_path(&path) {
            let _ = sender.send(LspCommand::Save {
                path,
                version,
                text,
                edits,
            });
        }
    }

    pub fn close_document(&self, path: PathBuf) {
        if !self.serves(&path) {
            return;
        }
        write_store(&self.diagnostics).close_document(&path);
        if let Some(sender) = self.sender_for_path(&path) {
            let _ = sender.send(LspCommand::Close { path });
        }
    }

    pub fn request_definition(
        &self,
        request_id: u64,
        path: PathBuf,
        revision: u64,
        position: Position,
    ) {
        if let Some(sender) = self.sender_for_path(&path) {
            let _ = sender.send(LspCommand::Semantic {
                request_id,
                kind: SemanticKind::Definition,
                path,
                revision,
                position,
            });
        }
    }

    pub fn request_hover(
        &self,
        request_id: u64,
        path: PathBuf,
        revision: u64,
        position: Position,
    ) {
        if let Some(sender) = self.sender_for_path(&path) {
            let _ = sender.send(LspCommand::Semantic {
                request_id,
                kind: SemanticKind::Hover,
                path,
                revision,
                position,
            });
        }
    }

    pub fn request_completion(
        &self,
        request_id: u64,
        path: PathBuf,
        revision: u64,
        position: Position,
    ) {
        if let Some(sender) = self.sender_for_path(&path) {
            let _ = sender.send(LspCommand::Semantic {
                request_id,
                kind: SemanticKind::Completion,
                path,
                revision,
                position,
            });
        }
    }

    pub fn stop(&mut self) {
        for slot in self.slots.drain(..) {
            let _ = slot.commands.send(LspCommand::Shutdown);
            slot.runtime.shutdown_background();
        }
        self.set_status(LspStatus::Stopped);
    }

    fn sender_for_path(&self, path: &Path) -> Option<UnboundedSender<LspCommand>> {
        self.slots
            .iter()
            .find(|slot| slot.kind.serves_path(path))
            .map(|slot| slot.commands.clone())
    }

    fn set_status(&self, status: LspStatus) {
        write_store(&self.diagnostics).set_status(status);
    }
}

impl Drop for LspHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_lsp(
    epoch: u64,
    kind: LspServerKind,
    root: PathBuf,
    commands: UnboundedReceiver<LspCommand>,
    events: Sender<LspEvent>,
    context: Context,
    diagnostics: SharedDiagnostics,
) {
    set_status(
        epoch,
        LspStatus::Starting,
        &events,
        &context,
        &diagnostics,
    );
    let failure = match run_lsp_inner(
        epoch,
        kind,
        root,
        commands,
        events.clone(),
        context.clone(),
        diagnostics.clone(),
    )
    .await
    {
        Ok(()) => None,
        Err(error) => Some(
            error
                .chain()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(": "),
        ),
    };
    let status = match failure {
        Some(error) => LspStatus::Failed(error),
        None => LspStatus::Stopped,
    };
    set_status(epoch, status, &events, &context, &diagnostics);
}

async fn run_lsp_inner(
    epoch: u64,
    kind: LspServerKind,
    root: PathBuf,
    mut commands: UnboundedReceiver<LspCommand>,
    events: Sender<LspEvent>,
    context: Context,
    diagnostics: SharedDiagnostics,
) -> Result<()> {
    let label = kind.label();
    let mut child = spawn_server(kind, &root)?;
    let stdin = child
        .stdin
        .take()
        .with_context(|| format!("{label} stdin is missing"))?;
    let stdout = child
        .stdout
        .take()
        .with_context(|| format!("{label} stdout is missing"))?;
    let stderr = child
        .stderr
        .take()
        .with_context(|| format!("{label} stderr is missing"))?;

    spawn_stderr_logger(stderr, events.clone(), context.clone(), label);
    let mut reader = BufReader::new(stdout);
    let mut writer = stdin;
    let root_url = Url::from_directory_path(&root)
        .map_err(|()| anyhow::anyhow!("cannot convert workspace to a URI"))?;
    let (encoding, sync_kind) = initialize(&mut reader, &mut writer, &root_url, label).await?;
    set_status(
        epoch,
        LspStatus::Running,
        &events,
        &context,
        &diagnostics,
    );

    let (outgoing, outgoing_receiver) = tokio::sync::mpsc::unbounded_channel();
    let writer_task = tokio::spawn(writer_loop(writer, outgoing_receiver));
    let (incoming, incoming_receiver) = tokio::sync::mpsc::unbounded_channel();
    let reader_task = tokio::spawn(reader_loop(reader, incoming));

    let mut actor = Actor {
        epoch,
        server_label: label,
        encoding,
        sync_kind,
        open_documents: HashSet::new(),
        pending_changes: HashMap::new(),
        pending_requests: HashMap::new(),
        next_request_id: 1,
        outgoing,
        events: events.clone(),
        context: context.clone(),
        diagnostics: diagnostics.clone(),
    };
    let mut interval = tokio::time::interval(CHANGE_DEBOUNCE);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut incoming_receiver = incoming_receiver;
    let running = loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(command) => {
                        if !actor.handle_command(command) {
                            break true;
                        }
                    }
                    None => break true,
                }
            }
            message = incoming_receiver.recv() => {
                match message {
                    Some(ReaderEvent::Message(message)) => {
                        if !actor.handle_message(message) {
                            break true;
                        }
                    }
                    Some(ReaderEvent::Closed(error)) => {
                        if let Some(error) = error {
                            emit(&events, &context, LspEvent::Log(error));
                        }
                        break false;
                    }
                    None => break false,
                }
            }
            _ = interval.tick() => actor.flush_changes(),
        }
    };

    actor.flush_changes();
    drop(actor);
    writer_task.abort();
    reader_task.abort();
    let _ = child.start_kill();
    if !running {
        bail!("{label} connection closed unexpectedly");
    }
    Ok(())
}

/// True when the workspace has a local `typescript` install without
/// `lib/tsserver.js` (TypeScript 7 dropped it; typescript-language-server
/// cannot initialize against it). Absent local install is fine — the
/// server may find a global one.
fn typescript_tsserver_missing(root: &Path) -> bool {
    let package = root.join("node_modules/typescript");
    package.is_dir() && !package.join("lib/tsserver.js").exists()
}

fn spawn_server(kind: LspServerKind, root: &Path) -> Result<Child> {
    let (program, args) = kind.command();
    tokio::process::Command::new(program)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "failed to start {}; {}",
                kind.label(),
                kind.install_hint()
            )
        })
}

async fn initialize(
    reader: &mut BufReader<ChildStdout>,
    writer: &mut ChildStdin,
    root: &Url,
    label: &str,
) -> Result<(PositionEncodingKind, SyncKind)> {
    let workspace_name = root
        .path_segments()
        .and_then(|segments| segments.filter(|segment| !segment.is_empty()).next_back())
        .unwrap_or("workspace");
    let params = json!({
        "processId": std::process::id(),
        "clientInfo": {"name": "Forge", "version": env!("CARGO_PKG_VERSION")},
        "rootUri": root.as_str(),
        "workspaceFolders": [{"uri": root.as_str(), "name": workspace_name}],
        "capabilities": {
            "general": {"positionEncodings": ["utf-8", "utf-16"]},
            "workspace": {"configuration": true, "workspaceFolders": true},
            "textDocument": {
                "synchronization": {"didSave": true, "change": 2},
                "publishDiagnostics": {"versionSupport": true, "relatedInformation": true},
                "definition": {"linkSupport": true},
                "hover": {"contentFormat": ["markdown", "plaintext"]},
                "completion": {
                    "completionItem": {
                        "snippetSupport": false,
                        "documentationFormat": ["markdown", "plaintext"],
                        "insertReplaceSupport": true
                    }
                }
            }
        }
    });
    write_message(writer, &json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":params}))
        .await?;

    let response = tokio::time::timeout(INITIALIZE_TIMEOUT, async {
        loop {
            let Some(message) = read_message(reader).await? else {
                bail!("{label} exited during initialization");
            };
            if message.get("id").and_then(Value::as_i64) == Some(0)
                && message.get("method").is_none()
            {
                if let Some(error) = message.get("error") {
                    bail!("initialize failed: {}", error["message"].as_str().unwrap_or("unknown error"));
                }
                return Ok(message["result"].clone());
            }
            if message.get("method").is_some() && message.get("id").is_some() {
                let response = server_request_response(&message);
                write_message(writer, &response).await?;
            }
        }
    })
    .await
    .with_context(|| format!("timed out initializing {label}"))??;

    write_message(
        writer,
        &json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
    )
    .await?;
    let encoding = response["capabilities"]["positionEncoding"]
        .as_str()
        .and_then(|encoding| match encoding {
            "utf-8" => Some(PositionEncodingKind::UTF8),
            "utf-16" => Some(PositionEncodingKind::UTF16),
            _ => None,
        })
        .unwrap_or(PositionEncodingKind::UTF16);
    Ok((encoding, sync_kind_from_capabilities(&response)))
}

fn sync_kind_from_capabilities(result: &Value) -> SyncKind {
    let sync = &result["capabilities"]["textDocumentSync"];
    let value = match sync {
        Value::Number(number) => number.as_u64(),
        Value::Object(options) => options
            .get("change")
            .and_then(Value::as_u64)
            .or_else(|| {
                options
                    .get("change")
                    .and_then(|change| change.get("kind"))
                    .and_then(Value::as_u64)
            }),
        _ => None,
    };
    if value == Some(2) {
        SyncKind::Incremental
    } else {
        SyncKind::Full
    }
}

fn content_changes(
    sync_kind: SyncKind,
    encoding: &PositionEncodingKind,
    text: &str,
    edits: &[RecordedLspEdit],
) -> Value {
    if sync_kind == SyncKind::Incremental && !edits.is_empty() {
        json!(edits
            .iter()
            .map(|edit| json!({
                "range": edit.to_lsp_range(encoding),
                "text": edit.text,
            }))
            .collect::<Vec<_>>())
    } else {
        json!([{"text": text}])
    }
}

async fn writer_loop(
    mut writer: ChildStdin,
    mut messages: UnboundedReceiver<Value>,
) {
    while let Some(message) = messages.recv().await {
        if write_message(&mut writer, &message).await.is_err() {
            break;
        }
    }
}

enum ReaderEvent {
    Message(Value),
    Closed(Option<String>),
}

async fn reader_loop(
    mut reader: BufReader<ChildStdout>,
    messages: UnboundedSender<ReaderEvent>,
) {
    loop {
        match read_message(&mut reader).await {
            Ok(Some(message)) => {
                if messages.send(ReaderEvent::Message(message)).is_err() {
                    break;
                }
            }
            Ok(None) => {
                let _ = messages.send(ReaderEvent::Closed(None));
                break;
            }
            Err(error) => {
                let _ = messages.send(ReaderEvent::Closed(Some(error.to_string())));
                break;
            }
        }
    }
}

fn spawn_stderr_logger(
    stderr: tokio::process::ChildStderr,
    events: Sender<LspEvent>,
    context: Context,
    label: &'static str,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            emit(&events, &context, LspEvent::Log(format!("{label}: {line}")));
        }
    });
}

struct PendingChange {
    version: i64,
    text: String,
    edits: Vec<RecordedLspEdit>,
    changed_at: Instant,
}

struct PendingRequest {
    kind: SemanticKind,
    client_request_id: u64,
    path: PathBuf,
    revision: u64,
}

struct Actor {
    epoch: u64,
    server_label: &'static str,
    encoding: PositionEncodingKind,
    sync_kind: SyncKind,
    open_documents: HashSet<Url>,
    pending_changes: HashMap<Url, PendingChange>,
    pending_requests: HashMap<i64, PendingRequest>,
    next_request_id: i64,
    outgoing: UnboundedSender<Value>,
    events: Sender<LspEvent>,
    context: Context,
    diagnostics: SharedDiagnostics,
}

impl Actor {
    fn handle_command(&mut self, command: LspCommand) -> bool {
        match command {
            LspCommand::Open { path, version, text } => {
                let Ok(url) = file_url(&path) else {
                    return true;
                };
                write_store(&self.diagnostics).note_document(
                    path.clone(),
                    version,
                    self.encoding.clone(),
                );
                self.open_documents.insert(url.clone());
                self.send(json!({
                    "jsonrpc":"2.0",
                    "method":"textDocument/didOpen",
                    "params": {"textDocument": {"uri":url.as_str(),"languageId":language_id_for_path(&path),"version":version,"text":text}}
                }));
            }
            LspCommand::Change {
                path,
                version,
                text,
                edits,
            } => {
                let Ok(url) = file_url(&path) else {
                    return true;
                };
                write_store(&self.diagnostics).note_document(
                    path.clone(),
                    version,
                    self.encoding.clone(),
                );
                if self.open_documents.contains(&url) {
                    // Edits recorded against successive buffer states are
                    // appended so one debounced notification replays the
                    // whole sequence since the last synced version.
                    let change = self.pending_changes.entry(url).or_insert(PendingChange {
                        version,
                        text: String::new(),
                        edits: Vec::new(),
                        changed_at: Instant::now(),
                    });
                    change.version = version;
                    change.text = text;
                    if edits.is_empty() {
                        change.edits.clear();
                    } else {
                        change.edits.extend(edits);
                    }
                    change.changed_at = Instant::now();
                }
            }
            LspCommand::Save {
                path,
                version,
                text,
                edits,
            } => {
                let Ok(url) = file_url(&path) else {
                    return true;
                };
                if self.open_documents.contains(&url) {
                    if let Some(pending) = self.pending_changes.remove(&url) {
                        self.send_pending_change(&url, &pending);
                    } else {
                        self.send_change_event(&url, version, &text, &edits);
                    }
                    self.send(json!({
                        "jsonrpc":"2.0",
                        "method":"textDocument/didSave",
                        "params": {"textDocument":{"uri":url.as_str(),"version":version},"text":text}
                    }));
                } else {
                    self.pending_changes.remove(&url);
                }
            }
            LspCommand::Close { path } => {
                let Ok(url) = file_url(&path) else {
                    return true;
                };
                self.pending_changes.remove(&url);
                if self.open_documents.remove(&url) {
                    self.send(json!({
                        "jsonrpc":"2.0",
                        "method":"textDocument/didClose",
                        "params": {"textDocument":{"uri":url.as_str()}}
                    }));
                }
            }
            LspCommand::Semantic {
                request_id: client_request_id,
                kind,
                path,
                revision,
                position,
            } => {
                let Ok(url) = file_url(&path) else {
                    return true;
                };
                if !self.open_documents.contains(&url) {
                    return true;
                }
                // Semantic requests must observe the latest buffer, not a
                // debounced earlier revision.
                if let Some(change) = self.pending_changes.remove(&url) {
                    self.send_pending_change(&url, &change);
                }
                let method = match kind {
                    SemanticKind::Definition => "textDocument/definition",
                    SemanticKind::Hover => "textDocument/hover",
                    SemanticKind::Completion => "textDocument/completion",
                    SemanticKind::Shutdown => return true,
                };
                let id = self.request_id();
                self.pending_requests.insert(
                    id,
                    PendingRequest {
                        kind,
                        client_request_id,
                        path,
                        revision,
                    },
                );
                self.send(json!({
                    "jsonrpc":"2.0",
                    "id":id,
                    "method":method,
                    "params": {"textDocument":{"uri":url.as_str()},"position":position}
                }));
            }
            LspCommand::Shutdown => {
                let id = self.request_id();
                self.pending_requests.insert(
                    id,
                    PendingRequest {
                        kind: SemanticKind::Shutdown,
                        client_request_id: 0,
                        path: PathBuf::new(),
                        revision: 0,
                    },
                );
                self.send(json!({"jsonrpc":"2.0","id":id,"method":"shutdown","params":null}));
            }
        }
        true
    }

    fn handle_message(&mut self, message: Value) -> bool {
        if message.get("method").is_some() && message.get("id").is_some() {
            self.send(server_request_response(&message));
            return true;
        }
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            match method {
                "textDocument/publishDiagnostics" => self.publish_diagnostics(&message),
                "window/logMessage" | "window/showMessage" => {
                    let text = message["params"]["message"].as_str().unwrap_or_default();
                    emit(
                        &self.events,
                        &self.context,
                        LspEvent::Log(format!("{}: {text}", self.server_label)),
                    );
                }
                _ => {}
            }
            return true;
        }
        if let Some(id) = message.get("id").and_then(Value::as_i64) {
            let Some(request) = self.pending_requests.remove(&id) else {
                return true;
            };
            if matches!(request.kind, SemanticKind::Shutdown) {
                self.send(json!({"jsonrpc":"2.0","method":"exit","params":null}));
                return false;
            }
            let result = if let Some(error) = message.get("error") {
                Err(error["message"]
                    .as_str()
                    .unwrap_or("language server request failed")
                    .to_owned())
            } else {
                Ok(message["result"].clone())
            };
            self.semantic_response(request, result);
        }
        true
    }

    fn semantic_response(
        &self,
        request: PendingRequest,
        result: Result<Value, String>,
    ) {
        match request.kind {
            SemanticKind::Definition => {
                let result = result.and_then(|value| {
                    parse_definition(value, &self.encoding)
                });
                emit(
                    &self.events,
                    &self.context,
                    LspEvent::Definition {
                        request_id: request.client_request_id,
                        origin: request.path,
                        revision: request.revision,
                        result,
                    },
                );
            }
            SemanticKind::Hover => {
                let result = result.and_then(parse_hover);
                emit(
                    &self.events,
                    &self.context,
                    LspEvent::Hover {
                        request_id: request.client_request_id,
                        origin: request.path,
                        revision: request.revision,
                        result,
                    },
                );
            }
            SemanticKind::Completion => {
                let result = result.and_then(parse_completion);
                emit(
                    &self.events,
                    &self.context,
                    LspEvent::Completion {
                        request_id: request.client_request_id,
                        origin: request.path,
                        revision: request.revision,
                        result,
                    },
                );
            }
            SemanticKind::Shutdown => {}
        }
    }

    fn publish_diagnostics(&self, message: &Value) {
        let Ok(params) = serde_json::from_value::<PublishDiagnosticsParams>(message["params"].clone())
        else {
            emit(
                &self.events,
                &self.context,
                LspEvent::Log("received invalid publishDiagnostics params".to_owned()),
            );
            return;
        };
        let Ok(path) = uri_to_file_path(&params.uri) else {
            return;
        };
        let accepted = write_store(&self.diagnostics).publish_if_epoch(
            self.epoch,
            path.clone(),
            params.version.map(i64::from),
            self.encoding.clone(),
            params.diagnostics,
        );
        if !accepted {
            return;
        }
        emit(
            &self.events,
            &self.context,
            LspEvent::DiagnosticsChanged(path),
        );
    }

    fn flush_changes(&mut self) {
        let ready: Vec<_> = self
            .pending_changes
            .iter()
            .filter(|(_, change)| change.changed_at.elapsed() >= CHANGE_DEBOUNCE)
            .map(|(url, _)| url.clone())
            .collect();
        for url in ready {
            if let Some(change) = self.pending_changes.remove(&url) {
                self.send_pending_change(&url, &change);
            }
        }
    }

    fn send_pending_change(&self, url: &Url, change: &PendingChange) {
        self.send_change_event(url, change.version, &change.text, &change.edits);
    }

    fn send_change_event(
        &self,
        url: &Url,
        version: i64,
        text: &str,
        edits: &[RecordedLspEdit],
    ) {
        self.send(json!({
            "jsonrpc":"2.0",
            "method":"textDocument/didChange",
            "params": {
                "textDocument": {"uri": url.as_str(), "version": version},
                "contentChanges": content_changes(self.sync_kind, &self.encoding, text, edits),
            }
        }));
    }

    fn request_id(&mut self) -> i64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn send(&self, message: Value) {
        let _ = self.outgoing.send(message);
    }
}

/// LSP `languageId` for a path, by extension. Servers correct wrong ids,
/// but sending the right one avoids a class of silent mismatches.
fn language_id_for_path(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("rs") => "rust",
        Some("py" | "pyi") => "python",
        Some("ts" | "mts" | "cts") => "typescript",
        Some("tsx") => "typescriptreact",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("jsx") => "javascriptreact",
        Some("json") => "json",
        _ => "plaintext",
    }
}

fn file_url(path: &Path) -> Result<Url> {
    Url::from_file_path(path).map_err(|()| anyhow::anyhow!("cannot convert {} to a file URI", path.display()))
}

fn uri_to_file_path(uri: &lsp_types::Uri) -> Result<PathBuf, String> {
    let url = Url::parse(uri.as_str()).map_err(|error| format!("invalid file URI: {error}"))?;
    url.to_file_path()
        .map_err(|()| "language server URI is not a local file".to_owned())
}

fn server_request_response(request: &Value) -> Value {
    let id = request["id"].clone();
    let method = request["method"].as_str().unwrap_or_default();
    match method {
        "workspace/configuration" => {
            let count = request["params"]["items"]
                .as_array()
                .map(Vec::len)
                .unwrap_or(0);
            json!({"jsonrpc":"2.0","id":id,"result":vec![Value::Null;count]})
        }
        "workspace/workspaceFolders" => {
            json!({"jsonrpc":"2.0","id":id,"result":null})
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest" => json!({"jsonrpc":"2.0","id":id,"result":null}),
        _ => json!({
            "jsonrpc":"2.0",
            "id":id,
            "error":{"code":-32601,"message":format!("Forge does not support server request {method}")}
        }),
    }
}

fn parse_definition(
    value: Value,
    encoding: &PositionEncodingKind,
) -> Result<Vec<DefinitionTarget>, String> {
    let response: Option<GotoDefinitionResponse> = serde_json::from_value(value)
        .map_err(|error| format!("invalid definition response: {error}"))?;
    let locations: Vec<Location> = match response {
        None => Vec::new(),
        Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
        Some(GotoDefinitionResponse::Array(locations)) => locations,
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    };
    locations
        .into_iter()
        .map(|location| {
            let path = uri_to_file_path(&location.uri)?;
            Ok(DefinitionTarget {
                path,
                range: location.range,
                selection_range: location.range,
                encoding: encoding.clone(),
            })
        })
        .collect()
}

fn parse_hover(value: Value) -> Result<Option<String>, String> {
    let hover: Option<Hover> = serde_json::from_value(value)
        .map_err(|error| format!("invalid hover response: {error}"))?;
    Ok(hover.map(|hover| match hover.contents {
        HoverContents::Scalar(marked) => marked_string(marked),
        HoverContents::Array(marked) => marked
            .into_iter()
            .map(marked_string)
            .collect::<Vec<_>>()
            .join("\n\n"),
        HoverContents::Markup(content) => content.value,
    }))
}

fn marked_string(value: MarkedString) -> String {
    match value {
        MarkedString::String(text) => text,
        MarkedString::LanguageString(language) => {
            format!("```{}\n{}\n```", language.language, language.value)
        }
    }
}

fn parse_completion(value: Value) -> Result<Vec<CompletionItem>, String> {
    let response: Option<CompletionResponse> = serde_json::from_value(value)
        .map_err(|error| format!("invalid completion response: {error}"))?;
    let mut items = match response {
        None => Vec::new(),
        Some(CompletionResponse::Array(items)) => items,
        Some(CompletionResponse::List(list)) => list.items,
    };
    items.truncate(100);
    Ok(items)
}

fn set_status(
    epoch: u64,
    status: LspStatus,
    events: &Sender<LspEvent>,
    context: &Context,
    diagnostics: &SharedDiagnostics,
) {
    if write_store(diagnostics).set_status_if_epoch(epoch, status.clone()) {
        emit(events, context, LspEvent::Status(status));
    }
}

fn emit(events: &Sender<LspEvent>, context: &Context, event: LspEvent) {
    let _ = events.send(event);
    context.request_repaint();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_definition_hover_and_completion_shapes() {
        let location = Location {
            uri: Url::from_file_path(std::env::temp_dir().join("main.rs"))
                .unwrap()
                .as_str()
                .parse()
                .unwrap(),
            range: lsp_types::Range::new(Position::new(1, 2), Position::new(1, 5)),
        };
        let targets = parse_definition(
            serde_json::to_value(GotoDefinitionResponse::Scalar(location)).unwrap(),
            &PositionEncodingKind::UTF16,
        )
        .unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].range.start.line, 1);

        let hover = parse_hover(serde_json::json!({"contents":{"kind":"markdown","value":"`Type`"}}))
            .unwrap();
        assert_eq!(hover.as_deref(), Some("`Type`"));

        let items = parse_completion(serde_json::json!([
            {"label":"println!","insertText":"println!"}
        ]))
        .unwrap();
        assert_eq!(items[0].label, "println!");
    }

    #[test]
    fn document_notifications_do_not_take_nested_diagnostic_locks() {
        let directory = tempfile::tempdir().unwrap();
        let diagnostics = crate::diagnostics::DiagnosticStore::shared();
        let handle = LspHandle::new(
            directory.path().canonicalize().unwrap(),
            diagnostics,
            Context::default(),
        );
        let path = directory.path().join("main.rs");
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            handle.open_document(path.clone(), 1, "fn main() {}".to_owned());
            handle.change_document(path, 2, "fn main() { broken }".to_owned(), Vec::new());
            sender.send(()).unwrap();
        });
        receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("document notification deadlocked the diagnostics lock");
        worker.join().unwrap();
    }

    #[test]
    fn server_detection_prioritizes_rust_then_python_then_typescript() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert_eq!(LspServerKind::detect(root), None);

        std::fs::write(root.join("package.json"), "{}").unwrap();
        assert_eq!(LspServerKind::detect(root), Some(LspServerKind::TypeScript));

        std::fs::write(root.join("requirements.txt"), "requests\n").unwrap();
        assert_eq!(LspServerKind::detect(root), Some(LspServerKind::Pyright));

        std::fs::write(root.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        assert_eq!(
            LspServerKind::detect(root),
            Some(LspServerKind::RustAnalyzer)
        );
    }

    #[test]
    fn detect_all_returns_every_applicable_server_in_priority_order() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("requirements.txt"), "requests\n").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        assert_eq!(
            LspServerKind::detect_all(root),
            vec![
                LspServerKind::RustAnalyzer,
                LspServerKind::Pyright,
                LspServerKind::TypeScript,
            ]
        );
        assert_eq!(LspServerKind::detect(root), Some(LspServerKind::RustAnalyzer));
    }

    #[test]
    fn typescript_tsserver_missing_detects_ts7_layout() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert!(!typescript_tsserver_missing(root));
        let lib = root.join("node_modules/typescript/lib");
        std::fs::create_dir_all(&lib).unwrap();
        assert!(typescript_tsserver_missing(root));
        std::fs::write(lib.join("tsserver.js"), "").unwrap();
        assert!(!typescript_tsserver_missing(root));
    }

    #[test]
    fn server_kinds_serve_only_their_languages() {
        use std::path::PathBuf as P;
        assert!(LspServerKind::RustAnalyzer.serves_path(&P::from("a.rs")));
        assert!(!LspServerKind::RustAnalyzer.serves_path(&P::from("a.py")));
        assert!(LspServerKind::Pyright.serves_path(&P::from("a.py")));
        assert!(LspServerKind::Pyright.serves_path(&P::from("a.pyi")));
        assert!(!LspServerKind::Pyright.serves_path(&P::from("a.rs")));
        for file in ["a.ts", "a.tsx", "a.js", "a.jsx", "a.mts", "a.cjs"] {
            assert!(
                LspServerKind::TypeScript.serves_path(&P::from(file)),
                "{file}"
            );
        }
        assert!(!LspServerKind::TypeScript.serves_path(&P::from("a.py")));
        assert_eq!(
            LspServerKind::Pyright.command(),
            ("pyright-langserver", &["--stdio"][..])
        );
        assert_eq!(
            LspServerKind::TypeScript.command(),
            ("typescript-language-server", &["--stdio"][..])
        );
    }

    #[test]
    fn python_workspace_handle_selects_pyright_when_trusted() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("pyproject.toml"), "[project]\nname=\"x\"\n").unwrap();
        let diagnostics = crate::diagnostics::DiagnosticStore::shared();
        let mut handle = LspHandle::new_with_trust(
            directory.path().canonicalize().unwrap(),
            diagnostics,
            Context::default(),
            false,
        );
        assert!(!handle.is_running());
        assert_eq!(handle.server_kind(), None);
        handle.set_trusted(true, true);
        assert_eq!(handle.server_kind(), Some(LspServerKind::Pyright));
        assert!(handle.is_running());
        handle.stop();
        assert_eq!(handle.server_kind(), None);
    }

    #[test]
    fn untrusted_handle_never_starts_until_trusted() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("Cargo.toml"), "[package]\nname=\"x\"\nversion=\"0.1.0\"\nedition=\"2021\"\n").unwrap();
        let diagnostics = crate::diagnostics::DiagnosticStore::shared();
        let mut handle = LspHandle::new_with_trust(
            directory.path().canonicalize().unwrap(),
            diagnostics,
            Context::default(),
            false,
        );
        assert!(!handle.is_trusted());
        assert!(!handle.is_running());
        // Manual/auto restart must not bypass the gate.
        handle.restart();
        assert!(!handle.is_running());
        // Trusting starts the runtime; revoking stops it again.
        handle.set_trusted(true, true);
        assert!(handle.is_running());
        handle.set_trusted(false, true);
        assert!(!handle.is_running());
        // Workspace switch while untrusted must not start either.
        handle.set_workspace(directory.path().canonicalize().unwrap());
        assert!(!handle.is_running());
    }

    #[test]
    fn sync_kind_and_content_changes_support_incremental_with_full_fallback() {
        assert_eq!(
            sync_kind_from_capabilities(&json!({"capabilities":{"textDocumentSync":{"change":2}}})),
            SyncKind::Incremental
        );
        assert_eq!(
            sync_kind_from_capabilities(&json!({"capabilities":{"textDocumentSync":{"change":1}}})),
            SyncKind::Full
        );
        assert_eq!(
            sync_kind_from_capabilities(&json!({"capabilities":{"textDocumentSync":2}})),
            SyncKind::Incremental
        );

        let edits = vec![RecordedLspEdit::new((0, 1, 2), (0, 3, 5), "x".to_owned())];
        let incremental = content_changes(SyncKind::Incremental, &PositionEncodingKind::UTF16, "full", &edits);
        assert_eq!(incremental[0]["range"]["start"]["character"], 1);
        assert_eq!(incremental[0]["range"]["end"]["character"], 3);
        assert_eq!(incremental[0]["text"], "x");

        let utf8 = content_changes(SyncKind::Incremental, &PositionEncodingKind::UTF8, "full", &edits);
        assert_eq!(utf8[0]["range"]["start"]["character"], 2);
        assert_eq!(utf8[0]["range"]["end"]["character"], 5);

        for (kind, recorded) in [(SyncKind::Full, edits.as_slice()), (SyncKind::Incremental, [].as_slice())] {
            let full = content_changes(kind, &PositionEncodingKind::UTF16, "full text", recorded);
            assert_eq!(full, json!([{"text": "full text"}]));
        }
    }

    #[test]
    fn server_requests_receive_bounded_valid_responses() {
        let configuration = server_request_response(&json!({
            "id":9,"method":"workspace/configuration","params":{"items":[{},{}]}
        }));
        assert_eq!(configuration["result"].as_array().unwrap().len(), 2);

        let unknown = server_request_response(&json!({"id":10,"method":"unknown/request"}));
        assert_eq!(unknown["error"]["code"], -32601);
    }
}
