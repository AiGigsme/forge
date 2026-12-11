use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use egui::Context;
use serde_json::json;
use tokio::runtime::Runtime;

#[derive(Clone, Debug)]
pub struct CompletionConfig {
    pub host: String,
    pub model: String,
}

#[derive(Clone, Debug)]
pub struct CompletionRequest {
    pub id: u64,
    pub path: PathBuf,
    pub revision: u64,
    pub cursor: usize,
    pub prefix: String,
    pub suffix: String,
}

#[derive(Debug)]
pub struct CompletionEvent {
    pub id: u64,
    pub path: PathBuf,
    pub revision: u64,
    pub cursor: usize,
    pub latency_ms: u64,
    pub result: Result<String, String>,
}

pub struct CompletionHandle {
    runtime: Option<Runtime>,
    sender: std::sync::mpsc::Sender<CompletionEvent>,
    receiver: std::sync::mpsc::Receiver<CompletionEvent>,
    cancel: Arc<AtomicBool>,
}

impl CompletionHandle {
    pub fn new() -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("forge-completion")
            .build()
            .map_err(|error| format!("failed to start completion runtime: {error}"))?;
        let (sender, receiver) = std::sync::mpsc::channel();
        Ok(Self {
            runtime: Some(runtime),
            sender,
            receiver,
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn try_recv(&self) -> Result<CompletionEvent, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn submit(&mut self, config: CompletionConfig, request: CompletionRequest, context: Context) {
        self.cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        let sender = self.sender.clone();
        let client = match reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                let _ = sender.send(CompletionEvent {
                    id: request.id,
                    path: request.path.clone(),
                    revision: request.revision,
                    cursor: request.cursor,
                    latency_ms: 0,
                    result: Err(error.to_string()),
                });
                context.request_repaint();
                return;
            }
        };
        let Some(runtime) = &self.runtime else {
            return;
        };
        runtime.spawn(async move {
            let started = Instant::now();
            let result = fetch_completion(&client, &config, &request, &cancel).await;
            let _ = sender.send(CompletionEvent {
                id: request.id,
                path: request.path.clone(),
                revision: request.revision,
                cursor: request.cursor,
                latency_ms: started.elapsed().as_millis() as u64,
                result,
            });
            context.request_repaint();
        });
    }
}

impl Drop for CompletionHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

async fn fetch_completion(
    client: &reqwest::Client,
    config: &CompletionConfig,
    request: &CompletionRequest,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }
    if config.model.trim().is_empty() {
        return Err("completion model is empty".to_owned());
    }
    let payload = json!({
        "model": config.model.trim(),
        "stream": false,
        "messages": [
            {"role": "system", "content": "You are a code completion engine. Output only the code to insert at the cursor. No explanation, no markdown fences."},
            {"role": "user", "content": completion_prompt(&request.prefix, &request.suffix)},
        ],
        "options": {"temperature": 0.0, "num_predict": 160, "num_ctx": 4096},
    });
    let response = client
        .post(chat_url(&config.host))
        .json(&payload)
        .send()
        .await
        .map_err(|error| format!("could not reach Ollama at {}: {error}", config.host))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("failed to read completion response: {error}"))?;
    if !status.is_success() {
        return Err(format!("Ollama returned HTTP {status}: {}", body.trim()));
    }
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&body).map_err(|error| format!("invalid completion JSON: {error}"))?;
    if let Some(error) = parsed.get("error").and_then(serde_json::Value::as_str) {
        return Err(format!("Ollama error: {error}"));
    }
    let raw = parsed["message"]["content"]
        .as_str()
        .unwrap_or_default();
    sanitize_completion(raw).ok_or_else(|| "completion model returned no usable code".to_owned())
}

fn chat_url(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    if host.ends_with("/api") {
        format!("{host}/chat")
    } else {
        format!("{host}/api/chat")
    }
}

pub fn completion_prompt(prefix: &str, suffix: &str) -> String {
    format!(
        "Complete the missing code at <CURSOR>. Return only the code to insert at the cursor, with no explanation or markdown fences. Do not repeat code before or after the cursor, and keep it brief.\n\n<FILE>\n{prefix}<CURSOR>{suffix}\n</FILE>"
    )
}

pub fn sanitize_completion(raw: &str) -> Option<String> {
    let mut text = raw.trim_matches(|c| c == '\r').to_owned();
    if let Some(stripped) = text.strip_prefix("```") {
        text = stripped
            .lines()
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(end) = text.rfind("```") {
            text.truncate(end);
        }
    }
    // Preserve meaningful leading indentation, but drop trailing blank lines.
    while text.ends_with([' ', '\t', '\r']) {
        text.pop();
    }
    while text.ends_with('\n') {
        text.pop();
    }
    if text.trim().is_empty() {
        return None;
    }
    if text.chars().count() > 600 {
        let mut truncated: String = text.chars().take(601).collect();
        truncated.pop();
        if let Some(last_space) = truncated.rfind(char::is_whitespace) {
            truncated.truncate(last_space);
        }
        text = truncated;
    }
    let line_count = text.lines().count();
    if line_count > 16 {
        text = text.lines().take(16).collect::<Vec<_>>().join("\n");
    }
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_marks_cursor_and_sanitizer_strips_fences_and_caps() {
        let prompt = completion_prompt("fn a() ", " }");
        assert!(prompt.contains("fn a() <CURSOR> }"));
        assert_eq!(sanitize_completion("```rust\nlet x = 1;\n```").as_deref(), Some("let x = 1;"));
        assert_eq!(sanitize_completion("  \n"), None);
        let long = "word ".repeat(300);
        let sanitized = sanitize_completion(&long).unwrap();
        assert!(sanitized.chars().count() <= 600);
    }
}
