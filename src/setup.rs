use std::{
    io::{BufRead as _, BufReader, Read},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use egui::Context;
use serde_json::Value;

use crate::agent::{LocalModel, fetch_model_tags};

#[derive(Clone, Debug)]
pub struct SetupChecks {
    pub host: String,
    pub models: Vec<LocalModel>,
    pub ollama_error: Option<String>,
    pub rust_analyzer: Option<String>,
    pub pyright: Option<String>,
    pub typescript: Option<String>,
}

#[derive(Debug)]
pub enum SetupEvent {
    Checks(Box<SetupChecks>),
    PullProgress(String),
    PullDone(String),
    PullError(String),
    InstallProgress(String),
    InstallDone,
    InstallError(String),
}

pub struct SetupHandle {
    sender: std::sync::mpsc::Sender<SetupEvent>,
    receiver: std::sync::mpsc::Receiver<SetupEvent>,
    cancel: Arc<AtomicBool>,
    checking: bool,
    pulling: bool,
    installing: bool,
}

impl SetupHandle {
    pub fn new() -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        Self {
            sender,
            receiver,
            cancel: Arc::new(AtomicBool::new(false)),
            checking: false,
            pulling: false,
            installing: false,
        }
    }

    pub fn is_checking(&self) -> bool {
        self.checking
    }

    pub fn is_pulling(&self) -> bool {
        self.pulling
    }

    pub fn is_installing(&self) -> bool {
        self.installing
    }

    pub fn try_recv(&self) -> Result<SetupEvent, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn note_finished(&mut self) {
        self.checking = false;
        self.pulling = false;
        self.installing = false;
    }

    pub fn stop_pull(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn submit_check(&mut self, host: String, context: Context) {
        if self.checking {
            return;
        }
        self.checking = true;
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let (models, ollama_error) = match fetch_model_tags(&host) {
                Ok(models) => (models, None),
                Err(error) => (Vec::new(), Some(error)),
            };
            let _ = sender.send(SetupEvent::Checks(Box::new(SetupChecks {
                host,
                models,
                ollama_error,
                rust_analyzer: rust_analyzer_version(),
                pyright: pyright_version(),
                typescript: binary_version("typescript-language-server", &["--version"]),
            })));
            context.request_repaint();
        });
    }

    pub fn submit_pull(&mut self, host: String, model: String, context: Context) {
        if self.pulling {
            return;
        }
        self.pulling = true;
        self.cancel.store(false, Ordering::Release);
        let cancel = self.cancel.clone();
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let result = pull_model(&host, &model, &cancel, &sender);
            match result {
                Ok(()) => {
                    let _ = sender.send(SetupEvent::PullDone(model));
                }
                Err(error) => {
                    let _ = sender.send(SetupEvent::PullError(error));
                }
            }
            context.request_repaint();
        });
    }

    pub fn submit_install_rust_analyzer(&mut self, context: Context) {
        if self.installing {
            return;
        }
        self.installing = true;
        self.cancel.store(false, Ordering::Release);
        let cancel = self.cancel.clone();
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let result = install_rust_analyzer(&cancel, &sender);
            match result {
                Ok(()) => {
                    let _ = sender.send(SetupEvent::InstallDone);
                }
                Err(error) => {
                    let _ = sender.send(SetupEvent::InstallError(error));
                }
            }
            context.request_repaint();
        });
    }
}

fn pull_model(
    host: &str,
    model: &str,
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<SetupEvent>,
) -> Result<(), String> {
    let trimmed = host.trim().trim_end_matches('/');
    let url = if trimmed.ends_with("/api") {
        format!("{trimmed}/pull")
    } else {
        format!("{trimmed}/api/pull")
    };
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|error| format!("failed to build pull client: {error}"))?;
    let response = client
        .post(&url)
        .json(&serde_json::json!({"model": model, "stream": true}))
        .send()
        .map_err(|error| format!("could not reach Ollama at {host}: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err(format!("Ollama pull returned HTTP {status}: {}", body.trim()));
    }
    let reader = BufReader::new(response);
    for line in reader.lines() {
        if cancel.load(Ordering::Acquire) {
            return Err("pull cancelled".to_owned());
        }
        let line = line.map_err(|error| format!("failed to read pull progress: {error}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line)
            .map_err(|error| format!("invalid pull progress JSON: {error}"))?;
        if let Some(error) = value["error"].as_str() {
            return Err(error.to_owned());
        }
        if let Some(progress) = format_pull_progress(&value) {
            let _ = sender.send(SetupEvent::PullProgress(progress));
        }
        if value["status"].as_str() == Some("success") {
            return Ok(());
        }
    }
    Ok(())
}

pub fn format_pull_progress(value: &Value) -> Option<String> {
    let status = value["status"].as_str()?;
    let total = value["total"].as_u64();
    let completed = value["completed"].as_u64();
    match (total, completed) {
        (Some(total), Some(completed)) if total > 0 => {
            let percent = (completed as f64 / total as f64 * 100.0).clamp(0.0, 100.0);
            Some(format!(
                "{status} — {percent:.0}% ({:.1} / {:.1} GB)",
                completed as f64 / 1_000_000_000.0,
                total as f64 / 1_000_000_000.0
            ))
        }
        _ => Some(status.to_owned()),
    }
}

fn install_rust_analyzer(
    cancel: &AtomicBool,
    sender: &std::sync::mpsc::Sender<SetupEvent>,
) -> Result<(), String> {
    let mut child = Command::new("rustup")
        .args(["component", "add", "rust-analyzer"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start `rustup component add rust-analyzer`: {error}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut readers = Vec::new();
    let streams: Vec<Box<dyn Read + Send>> = vec![
        Box::new(stdout.expect("rustup stdout was piped")),
        Box::new(stderr.expect("rustup stderr was piped")),
    ];
    for stream in streams {
        let sender = sender.clone();
        readers.push(std::thread::spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                let _ = sender.send(SetupEvent::InstallProgress(format!("rustup: {line}")));
            }
        }));
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if cancel.load(Ordering::Acquire) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("rust-analyzer install cancelled".to_owned());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(format!("failed waiting for rustup: {error}")),
        }
    };
    for reader in readers {
        let _ = reader.join();
    }
    if status.success() {
        Ok(())
    } else {
        Err(format!("rustup exited with status {status}"))
    }
}

fn rust_analyzer_version() -> Option<String> {
    binary_version("rust-analyzer", &["--version"])
}

fn pyright_version() -> Option<String> {
    // `pyright --version` works standalone; `pyright-langserver` has no
    // --version flag (it expects --stdio), so probe the CLI first.
    binary_version("pyright", &["--version"])
        .or_else(|| binary_version("pyright-langserver", &["--version"]))
}

fn binary_version(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    };
    if !status.success() {
        return None;
    }
    let mut output = String::new();
    child.stdout.take()?.read_to_string(&mut output).ok()?;
    output.lines().next().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_version_missing_binary_is_none() {
        assert_eq!(
            binary_version("forge-definitely-missing-binary-xyz", &["--version"]),
            None
        );
    }

    #[test]
    fn pull_progress_formats_percent_and_status() {
        let progress = format_pull_progress(&serde_json::json!({
            "status": "downloading", "total": 2_000_000_000u64, "completed": 500_000_000u64
        }));
        assert_eq!(progress.as_deref(), Some("downloading — 25% (0.5 / 2.0 GB)"));
        assert_eq!(
            format_pull_progress(&serde_json::json!({"status": "verifying sha256 digest"})).as_deref(),
            Some("verifying sha256 digest")
        );
        assert_eq!(format_pull_progress(&serde_json::json!({})), None);
    }
}
