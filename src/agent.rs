use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use egui::Context;
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use crate::{
    command::CommandRequest,
    diagnostics::{SharedDiagnostics, read_store},
    proposal::{EditBatch, EditProposal},
    workspace::Workspace,
};

const MAX_AGENT_STEPS: usize = 8;
const ACTIVE_FILE_CONTEXT_CHARS: usize = 30_000;

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub host: String,
    pub model: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            host: std::env::var("OLLAMA_HOST")
                .unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned()),
            model: std::env::var("FORGE_MODEL")
                .unwrap_or_else(|_| "qwen3-coder:30b".to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocalModel {
    pub name: String,
    pub size_bytes: Option<u64>,
    pub parameter_size: Option<String>,
    pub quantization: Option<String>,
}

impl LocalModel {
    pub fn size_label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(size) = self.size_bytes {
            parts.push(format!("{:.1} GB", size as f64 / 1_000_000_000.0));
        }
        if let Some(params) = &self.parameter_size {
            parts.push(params.clone());
        }
        if let Some(quant) = &self.quantization {
            parts.push(quant.clone());
        }
        if parts.is_empty() {
            "local".to_owned()
        } else {
            parts.join(" • ")
        }
    }
}

pub fn parse_model_tags(value: &Value) -> Result<Vec<LocalModel>, String> {
    let models = value["models"]
        .as_array()
        .ok_or_else(|| "Ollama /api/tags response has no models array".to_owned())?;
    let mut parsed: Vec<LocalModel> = models
        .iter()
        .filter_map(|model| {
            let name = model["name"].as_str()?.to_owned();
            Some(LocalModel {
                name,
                size_bytes: model["size"].as_u64(),
                parameter_size: model["details"]["parameter_size"].as_str().map(str::to_owned),
                quantization: model["details"]["quantization_level"].as_str().map(str::to_owned),
            })
        })
        .collect();
    parsed.sort_by(|left, right| left.name.cmp(&right.name));
    parsed.dedup_by(|left, right| left.name == right.name);
    Ok(parsed)
}

#[derive(Debug)]
pub struct ModelCatalogEvent {
    pub host: String,
    pub result: Result<Vec<LocalModel>, String>,
}

pub struct ModelCatalogHandle {
    sender: std::sync::mpsc::Sender<ModelCatalogEvent>,
    receiver: std::sync::mpsc::Receiver<ModelCatalogEvent>,
    running: bool,
}

impl ModelCatalogHandle {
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

    pub fn try_recv(&self) -> Result<ModelCatalogEvent, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn note_finished(&mut self) {
        self.running = false;
    }

    pub fn submit(&mut self, host: String, context: Context) {
        if self.running {
            return;
        }
        self.running = true;
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let result = fetch_model_tags(&host);
            let _ = sender.send(ModelCatalogEvent { host, result });
            context.request_repaint();
        });
    }
}

pub(crate) fn fetch_model_tags(host: &str) -> Result<Vec<LocalModel>, String> {
    let trimmed = host.trim().trim_end_matches('/');
    let url = if trimmed.ends_with("/api") {
        format!("{trimmed}/tags")
    } else {
        format!("{trimmed}/api/tags")
    };
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| format!("failed to build model catalog client: {error}"))?;
    let response = client
        .get(&url)
        .send()
        .map_err(|error| format!("could not reach Ollama at {host}: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("failed to read model catalog: {error}"))?;
    if !status.is_success() {
        return Err(format!("Ollama model catalog returned HTTP {status}: {}", body.trim()));
    }
    let parsed: Value =
        serde_json::from_str(&body).map_err(|error| format!("invalid model catalog JSON: {error}"))?;
    parse_model_tags(&parsed)
}

#[derive(Clone, Debug)]
pub struct ActiveFileContext {
    pub path: String,
    pub content: String,
}

#[derive(Debug)]
pub struct AgentEventEnvelope {
    pub generation: u64,
    pub event: AgentEvent,
}

#[derive(Debug)]
pub enum AgentEvent {
    Token(String),
    ToolStarted(String),
    ToolFinished {
        name: String,
        success: bool,
        output: String,
    },
    Proposal(EditProposal),
    BatchProposed(EditBatch),
    CommandRequested(CommandRequest),
    Finished {
        messages: Vec<Value>,
    },
    Stopped {
        messages: Vec<Value>,
    },
    Error(String),
}

pub struct AgentHandle {
    runtime: Option<Runtime>,
    sender: std::sync::mpsc::Sender<AgentEventEnvelope>,
    receiver: std::sync::mpsc::Receiver<AgentEventEnvelope>,
    cancel: Arc<AtomicBool>,
}

impl AgentHandle {
    pub fn new() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("forge-agent")
            .build()
            .context("failed to start the async agent runtime")?;
        let (sender, receiver) = std::sync::mpsc::channel();
        Ok(Self {
            runtime: Some(runtime),
            sender,
            receiver,
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn try_recv(&self) -> Result<AgentEventEnvelope, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        config: AgentConfig,
        workspace: Workspace,
        diagnostics: SharedDiagnostics,
        messages: Vec<Value>,
        active_file: Option<ActiveFileContext>,
        generation: u64,
        context: Context,
    ) {
        self.cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        let sender = self.sender.clone();
        let client = match reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                emit(&sender, &context, generation, AgentEvent::Error(error.to_string()));
                return;
            }
        };

        if let Some(runtime) = &self.runtime {
            runtime.spawn(async move {
                match run_agent(
                    client,
                    config,
                    workspace,
                    diagnostics,
                    messages,
                    active_file,
                    generation,
                    sender.clone(),
                    context.clone(),
                    cancel.clone(),
                )
                .await
                {
                    Ok(RunOutcome::Finished(messages)) => {
                        emit(&sender, &context, generation, AgentEvent::Finished { messages });
                    }
                    Ok(RunOutcome::Stopped(messages)) => {
                        emit(&sender, &context, generation, AgentEvent::Stopped { messages });
                    }
                    Err(error) => {
                        emit(
                            &sender,
                            &context,
                            generation,
                            AgentEvent::Error(format_error_chain(&error)),
                        );
                    }
                }
            });
        }
    }
}

impl Drop for AgentHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

enum RunOutcome {
    Finished(Vec<Value>),
    Stopped(Vec<Value>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    function: ToolFunction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ToolFunction {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Default, Deserialize)]
struct StreamMessage {
    #[serde(default)]
    content: String,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    message: Option<StreamMessage>,
    #[serde(default)]
    error: Option<String>,
}

struct StreamedResponse {
    content: String,
    tool_calls: Vec<ToolCall>,
    stopped: bool,
}

#[allow(clippy::too_many_arguments)]
async fn run_agent(
    client: reqwest::Client,
    config: AgentConfig,
    workspace: Workspace,
    diagnostics: SharedDiagnostics,
    mut messages: Vec<Value>,
    active_file: Option<ActiveFileContext>,
    generation: u64,
    sender: std::sync::mpsc::Sender<AgentEventEnvelope>,
    context: Context,
    cancel: Arc<AtomicBool>,
) -> Result<RunOutcome> {
    if config.model.trim().is_empty() {
        bail!("choose an Ollama model before sending a prompt");
    }
    let system_prompt = system_prompt(active_file.as_ref());

    for _step in 0..MAX_AGENT_STEPS {
        if cancel.load(Ordering::Acquire) {
            return Ok(RunOutcome::Stopped(messages));
        }

        let mut request_messages = Vec::with_capacity(messages.len() + 1);
        request_messages.push(json!({"role": "system", "content": system_prompt}));
        request_messages.extend(messages.clone());
        let request = json!({
            "model": config.model.trim(),
            "messages": request_messages,
            "tools": tool_definitions(),
            "stream": true,
        });

        let response = tokio::select! {
            biased;
            _ = wait_for_cancel(&cancel) => return Ok(RunOutcome::Stopped(messages)),
            response = client
                .post(chat_url(&config.host))
                .json(&request)
                .send() => response
                .with_context(|| {
                    format!(
                        "could not reach Ollama at {}; start it with `ollama serve`",
                        config.host
                    )
                })?,
        };
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "Ollama returned HTTP {status}: {}. Check that `{}` is installed with `ollama list`.",
                body.trim(),
                config.model
            );
        }

        let streamed = stream_response(
            response,
            &sender,
            &context,
            generation,
            &cancel,
        )
        .await?;
        if streamed.stopped {
            return Ok(RunOutcome::Stopped(messages));
        }

        let mut assistant = json!({
            "role": "assistant",
            "content": streamed.content,
        });
        if !streamed.tool_calls.is_empty() {
            assistant["tool_calls"] = serde_json::to_value(&streamed.tool_calls)?;
        }
        messages.push(assistant);

        if streamed.tool_calls.is_empty() {
            return Ok(RunOutcome::Finished(messages));
        }

        let mut stop_for_review = false;
        for call in streamed.tool_calls {
            let name = call.function.name.clone();
            emit(
                &sender,
                &context,
                generation,
                AgentEvent::ToolStarted(name.clone()),
            );
            if stop_for_review {
                let output = blocked_tool_output();
                emit(
                    &sender,
                    &context,
                    generation,
                    AgentEvent::ToolFinished {
                        name: name.clone(),
                        success: false,
                        output: output.clone(),
                    },
                );
                messages.push(tool_message(&call, output));
                continue;
            }
            let arguments = match normalize_arguments(call.function.arguments.clone()) {
                Ok(arguments) => arguments,
                Err(error) => {
                    let output = json!({"error": error}).to_string();
                    emit(
                        &sender,
                        &context,
                        generation,
                        AgentEvent::ToolFinished {
                            name: name.clone(),
                            success: false,
                            output: output.clone(),
                        },
                    );
                    messages.push(tool_message(&call, output));
                    continue;
                }
            };

            let execution = if name == "get_diagnostics" {
                let diagnostics_snapshot = read_store(&diagnostics);
                workspace.execute(&name, &arguments, Some(&diagnostics_snapshot))
            } else {
                workspace.execute(&name, &arguments, None)
            };
            match execution {
                Ok(execution) => {
                    if let Some(proposal) = execution.proposal {
                        stop_for_review = execution.stop_for_review && is_blocking_tool(&name);
                        emit(&sender, &context, generation, AgentEvent::Proposal(proposal));
                    }
                    if let Some(batch) = execution.batch {
                        stop_for_review = execution.stop_for_review && is_blocking_tool(&name);
                        emit(
                            &sender,
                            &context,
                            generation,
                            AgentEvent::BatchProposed(batch),
                        );
                    }
                    if let Some(command) = execution.command {
                        stop_for_review = execution.stop_for_review && is_blocking_tool(&name);
                        emit(
                            &sender,
                            &context,
                            generation,
                            AgentEvent::CommandRequested(command),
                        );
                    }
                    emit(
                        &sender,
                        &context,
                        generation,
                        AgentEvent::ToolFinished {
                            name: name.clone(),
                            success: true,
                            output: execution.output.clone(),
                        },
                    );
                    messages.push(tool_message(&call, execution.output));
                }
                Err(error) => {
                    let output = json!({"error": error}).to_string();
                    emit(
                        &sender,
                        &context,
                        generation,
                        AgentEvent::ToolFinished {
                            name: name.clone(),
                            success: false,
                            output: output.clone(),
                        },
                    );
                    messages.push(tool_message(&call, output));
                }
            }

            if cancel.load(Ordering::Acquire) {
                return Ok(RunOutcome::Stopped(messages));
            }
        }

        if stop_for_review {
            return Ok(RunOutcome::Finished(messages));
        }
    }

    bail!("agent reached the {MAX_AGENT_STEPS}-step safety limit")
}

async fn stream_response(
    response: reqwest::Response,
    sender: &std::sync::mpsc::Sender<AgentEventEnvelope>,
    context: &Context,
    generation: u64,
    cancel: &AtomicBool,
) -> Result<StreamedResponse> {
    let mut stream = response.bytes_stream();
    let mut buffered = Vec::new();
    let mut content = String::new();
    let mut tool_calls = Vec::new();

    loop {
        let chunk = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel) => {
                return Ok(StreamedResponse {
                    content,
                    tool_calls,
                    stopped: true,
                });
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else {
            break;
        };
        buffered.extend_from_slice(&chunk.context("failed while reading Ollama's stream")?);
        while let Some(newline) = buffered.iter().position(|byte| *byte == b'\n') {
            let line: Vec<_> = buffered.drain(..=newline).collect();
            if let Some(chunk) = parse_stream_line(&line)? {
                if let Some(error) = chunk.error {
                    bail!("Ollama error: {error}");
                }
                if let Some(message) = chunk.message {
                    if !message.content.is_empty() {
                        content.push_str(&message.content);
                        emit(sender, context, generation, AgentEvent::Token(message.content));
                    }
                    tool_calls.extend(message.tool_calls);
                }
            }
        }
    }

    if !buffered.is_empty() {
        if let Some(chunk) = parse_stream_line(&buffered)? {
            if let Some(error) = chunk.error {
                bail!("Ollama error: {error}");
            }
            if let Some(message) = chunk.message {
                content.push_str(&message.content);
                if !message.content.is_empty() {
                    emit(sender, context, generation, AgentEvent::Token(message.content));
                }
                tool_calls.extend(message.tool_calls);
            }
        }
    }

    Ok(StreamedResponse {
        content,
        tool_calls,
        stopped: false,
    })
}

async fn wait_for_cancel(cancel: &AtomicBool) {
    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn is_blocking_tool(name: &str) -> bool {
    matches!(name, "propose_edit" | "propose_batch" | "request_command")
}

fn blocked_tool_output() -> String {
    json!({
        "error": "not executed: Forge allows only one edit or command approval action per assistant response; stop after the first staged action"
    })
    .to_string()
}

fn parse_stream_line(line: &[u8]) -> Result<Option<StreamChunk>> {
    let line = trim_ascii_whitespace(line);
    if line.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(line)
        .map(Some)
        .context("received invalid JSON in Ollama's stream")
}

fn trim_ascii_whitespace(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(u8::is_ascii_whitespace) {
        value = &value[1..];
    }
    while value.last().is_some_and(u8::is_ascii_whitespace) {
        value = &value[..value.len() - 1];
    }
    value
}

fn normalize_arguments(arguments: Value) -> std::result::Result<Value, String> {
    match arguments {
        Value::Object(_) => Ok(arguments),
        Value::String(json) if json.trim().is_empty() => Ok(json!({})),
        Value::String(json) => serde_json::from_str(&json)
            .map_err(|error| format!("tool arguments are not valid JSON: {error}")),
        Value::Null => Ok(json!({})),
        _ => Err("tool arguments must be a JSON object".to_owned()),
    }
}

fn tool_message(call: &ToolCall, output: String) -> Value {
    let mut message = json!({
        "role": "tool",
        "tool_name": call.function.name,
        "content": output,
    });
    if let Some(id) = &call.id {
        message["tool_call_id"] = Value::String(id.clone());
    }
    message
}

fn chat_url(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    if host.ends_with("/api") {
        format!("{host}/chat")
    } else {
        format!("{host}/api/chat")
    }
}

fn system_prompt(active_file: Option<&ActiveFileContext>) -> String {
    let mut prompt = r#"You are Forge's coding agent inside a native Rust editor.
Inspect before editing. Use the available tools rather than inventing file contents.
All tool paths are relative to the opened workspace. Respect the workspace boundary.
Use read_file, list_files, and search_files as needed. Use search_codebase for natural-language
concepts when exact symbols are unknown, then read the cited files before editing. There is
deliberately no shell tool.
Use get_diagnostics for current rust-analyzer errors and warnings. If pending is true, the
language server has not caught up with the latest editor version; do not treat pending
results as a clean bill of health. An unavailable server is not the same as zero diagnostics.
request_command only stages cargo check or cargo test for separate human approval. It never
runs a command. Stop after requesting it and wait for an editor event with actual output.
Never claim a command ran or tests passed unless an editor event contains those results.

To change one file, call propose_edit with an exact old_string that occurs exactly once and
its replacement new_string. To create a file, use an empty old_string and put the complete
file in new_string. For a coordinated multi-file change, call propose_batch with the full
edits array. These tools only stage diffs for human review; they NEVER write disk.
After proposing an edit or batch, stop and wait. Never claim an edit was applied unless a
later user message explicitly says the user accepted it. Keep answers concise and technical."#
        .to_owned();

    if let Some(active) = active_file {
        let mut content = active
            .content
            .chars()
            .take(ACTIVE_FILE_CONTEXT_CHARS)
            .collect::<String>();
        if active.content.chars().count() > ACTIVE_FILE_CONTEXT_CHARS {
            content.push_str("\n… active file context truncated …");
        }
        prompt.push_str(&format!(
            "\n\nThe user's active editor buffer is `{}`. It may contain unsaved edits:\n```text\n{}\n```",
            active.path, content
        ));
    }
    prompt
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "List workspace files while respecting .gitignore. Paths in results are relative.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Optional relative directory; defaults to workspace root"},
                        "max_results": {"type": "integer", "minimum": 1, "maximum": 500}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a UTF-8 workspace file or a 1-based line range. Inspect before proposing an edit.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer", "minimum": 1},
                        "end_line": {"type": "integer", "minimum": 1}
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_files",
                "description": "Search workspace text files with a literal, case-insensitive-by-default query.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"},
                        "path": {"type": "string", "description": "Optional relative directory"},
                        "case_sensitive": {"type": "boolean"},
                        "max_results": {"type": "integer", "minimum": 1, "maximum": 100}
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_codebase",
                "description": "Search the local hybrid exact/embedding codebase index for a natural-language concept. Returns ranked path/line citations; read cited files before editing.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"},
                        "max_results": {"type": "integer", "minimum": 1, "maximum": 20}
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_diagnostics",
                "description": "Read rust-analyzer diagnostics for the workspace or one file. Check available, server_status, and pending; pending results are not fresh.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Optional relative file path"},
                        "severity": {"type": "string", "enum": ["all", "error", "warning", "information", "hint"]},
                        "max_results": {"type": "integer", "minimum": 1, "maximum": 200}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "request_command",
                "description": "Request human approval for cargo check or cargo test. This only stages a command; it never executes it. Stop after calling and wait for an editor result event.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "program": {"type": "string", "enum": ["cargo"]},
                        "args": {"type": "array", "items": {"type": "string"}, "description": "check or test plus only approved workspace flags"},
                        "cwd": {"type": "string", "description": "Optional workspace-relative directory"},
                        "reason": {"type": "string", "description": "Why verification is needed"}
                    },
                    "required": ["program", "args", "reason"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_batch",
                "description": "Stage a coordinated multi-file edit batch for human review. Validate all files first. This does not write files. Stop after calling it.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "edits": {
                            "type": "array",
                            "maxItems": 32,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": {"type": "string"},
                                    "old_string": {"type": "string", "description": "Exact text occurring once; empty only for a new/empty file"},
                                    "new_string": {"type": "string", "description": "Replacement text, or complete content for a new file"}
                                },
                                "required": ["path", "old_string", "new_string"]
                            }
                        }
                    },
                    "required": ["edits"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_edit",
                "description": "Stage one exact replacement as a diff for human review. This does not write the file. Stop after calling it.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Relative file path"},
                        "old_string": {"type": "string", "description": "Exact text occurring once; empty only for a new/empty file"},
                        "new_string": {"type": "string", "description": "Replacement text, or complete content for a new file"}
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            }
        }),
    ]
}

fn emit(
    sender: &std::sync::mpsc::Sender<AgentEventEnvelope>,
    context: &Context,
    generation: u64,
    event: AgentEvent,
) {
    let _ = sender.send(AgentEventEnvelope { generation, event });
    context.request_repaint();
}

fn format_error_chain(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_streamed_content_and_tool_calls() {
        let content = parse_stream_line(br#"{"message":{"content":"hello"},"done":false}"#)
            .unwrap()
            .unwrap();
        assert_eq!(content.message.unwrap().content, "hello");
        assert!(parse_stream_line(b"  \n").unwrap().is_none());

        let tool = parse_stream_line(
            br#"{"message":{"tool_calls":[{"function":{"name":"read_file","arguments":{"path":"src/main.rs"}}}]}}"#,
        )
        .unwrap()
        .unwrap();
        let calls = tool.message.unwrap().tool_calls;
        assert_eq!(calls[0].function.name, "read_file");
        assert_eq!(calls[0].function.arguments["path"], "src/main.rs");
    }

    #[test]
    fn parses_ollama_model_tags_sorted_with_sizes() {
        let models = parse_model_tags(&json!({
            "models": [
                {"name": "qwen3:8b", "size": 5_200_000_000u64, "details": {"parameter_size": "8.2B", "quantization_level": "Q4_K_M"}},
                {"name": "phi4-mini:latest", "size": 2_500_000_000u64},
                {"name": "qwen3:8b", "size": 5_200_000_000u64}
            ]
        }))
        .unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name, "phi4-mini:latest");
        assert_eq!(models[1].name, "qwen3:8b");
        assert_eq!(models[1].size_label(), "5.2 GB • 8.2B • Q4_K_M");
    }

    #[test]
    fn accepts_ollama_hosts_with_or_without_api_suffix() {
        assert_eq!(chat_url("http://localhost:11434"), "http://localhost:11434/api/chat");
        assert_eq!(chat_url("http://localhost:11434/api/"), "http://localhost:11434/api/chat");
    }

    #[test]
    fn supports_models_that_encode_arguments_as_json_strings() {
        let arguments = normalize_arguments(Value::String("{\"path\":\"main.rs\"}".to_owned())).unwrap();
        assert_eq!(arguments["path"], "main.rs");
    }

    #[test]
    fn tool_surface_has_no_unsupervised_shell_or_write() {
        let definitions = serde_json::to_string(&tool_definitions()).unwrap();
        assert!(definitions.contains("propose_edit"));
        assert!(!definitions.contains("run_terminal_command"));
        assert!(!definitions.contains("write_file"));
    }

    #[test]
    fn tool_definitions_use_valid_schema_types_and_gate_blocking_calls() {
        fn validate_types(value: &Value) {
            let valid = ["object", "array", "string", "integer", "number", "boolean", "null"];
            match value {
                Value::Object(map) => {
                    if let Some(Value::String(kind)) = map.get("type") {
                        assert!(valid.contains(&kind.as_str()), "invalid schema type {kind}");
                    }
                    map.values().for_each(validate_types);
                }
                Value::Array(values) => values.iter().for_each(validate_types),
                _ => {}
            }
        }
        for definition in tool_definitions() {
            validate_types(&definition["function"]["parameters"]);
        }
        assert!(is_blocking_tool("propose_edit"));
        assert!(is_blocking_tool("propose_batch"));
        assert!(is_blocking_tool("request_command"));
        assert!(!is_blocking_tool("read_file"));
        assert!(blocked_tool_output().contains("not executed"));
    }
}
