//! Out-of-band alerts (blueprint M3, B3): a fence you have to be watching is
//! not watching. Sinks are deliberately boring: log line, append-only JSONL
//! file (tail it from cron/any watcher), or HTTP webhook POST (http:// only
//! with stdlib TCP; https termination belongs to a proxy/Platform — same
//! split as the server itself). Alerting must never break the fence path:
//! sink errors are logged, never propagated into decisions.

use std::{
    io::Write as _,
    net::TcpStream,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::Serialize;

use crate::dot::{Decision, now_ms};

#[derive(Clone, Debug, Serialize)]
pub struct Alert {
    pub ts_ms: u64,
    pub kind: String,
    pub actor: String,
    pub event: String,
    pub action: String,
    pub control: String,
    pub policy_generation: u64,
    pub detail: String,
}

impl Alert {
    pub fn from_decision(event: &str, actor: &str, d: &Decision) -> Self {
        Self {
            ts_ms: now_ms(),
            kind: format!("blocked:{}", d.action.as_str()),
            actor: actor.to_owned(),
            event: event.to_owned(),
            action: d.python_action().to_owned(),
            control: d.control.as_str().to_owned(),
            policy_generation: d.policy_generation,
            detail: d.reason.clone(),
        }
    }
}

pub trait AlertSink: Send + Sync {
    fn alert(&self, alert: &Alert);
}

pub struct NoopSink;
impl AlertSink for NoopSink {
    fn alert(&self, _alert: &Alert) {}
}

pub struct LogSink;
impl AlertSink for LogSink {
    fn alert(&self, a: &Alert) {
        eprintln!(
            "[dotdna-alert] {} {} actor={} event={} ({})",
            a.kind, a.detail, a.actor, a.event, a.control
        );
    }
}

pub struct FileSink {
    file: Arc<Mutex<std::fs::File>>,
}

impl FileSink {
    pub fn open(path: &str) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .map_err(|e| format!("alert file {path}: {e}"))?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
        })
    }
}

impl AlertSink for FileSink {
    fn alert(&self, a: &Alert) {
        if let Ok(mut f) = self.file.lock() {
            let _ = writeln!(f, "{}", serde_json::to_string(a).unwrap_or_default());
            let _ = f.flush();
        }
    }
}

/// Minimal HTTP webhook over stdlib TCP. `https://` is refused loudly at
/// construction time by the caller (see `alerts_from_env`), never silently
/// downgraded.
pub struct WebhookSink {
    host: String,
    port: u16,
    path: String,
}

impl WebhookSink {
    pub fn parse_http(url: &str) -> Result<Self, String> {
        let rest = url.strip_prefix("http://").ok_or_else(|| {
            format!(
                "alert webhook {url:?} is not http:// (https needs a terminating proxy; refusing)"
            )
        })?;
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_owned(), p.parse::<u16>().map_err(|e| e.to_string())?),
            None => (hostport.to_owned(), 80),
        };
        Ok(Self {
            host,
            port,
            path: path.to_owned(),
        })
    }
}

impl AlertSink for WebhookSink {
    fn alert(&self, a: &Alert) {
        let body = serde_json::to_string(a).unwrap_or_default();
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.path,
            self.host,
            self.port,
            body.len(),
            body
        );
        if let Ok(mut s) = TcpStream::connect((self.host.as_str(), self.port)) {
            let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = s.write_all(req.as_bytes());
        }
    }
}

/// Test sink: collects alerts in memory.
#[derive(Default, Clone)]
pub struct CollectingSink {
    pub alerts: Arc<Mutex<Vec<Alert>>>,
}
impl AlertSink for CollectingSink {
    fn alert(&self, a: &Alert) {
        self.alerts.lock().unwrap().push(a.clone());
    }
}

/// Build the sink chain from env: DOTDNA_ALERT_FILE, DOTDNA_ALERT_WEBHOOK,
/// DOTDNA_ALERT_LOG=0 to silence the always-on log sink.
pub fn alerts_from_env() -> Arc<dyn AlertSink> {
    let mut sinks: Vec<Arc<dyn AlertSink>> = Vec::new();
    if std::env::var("DOTDNA_ALERT_LOG").as_deref() != Ok("0") {
        sinks.push(Arc::new(LogSink));
    }
    if let Ok(path) = std::env::var("DOTDNA_ALERT_FILE") {
        match FileSink::open(&path) {
            Ok(s) => sinks.push(Arc::new(s)),
            Err(e) => eprintln!("[dotdna-alert] file sink disabled: {e}"),
        }
    }
    if let Ok(url) = std::env::var("DOTDNA_ALERT_WEBHOOK") {
        match WebhookSink::parse_http(&url) {
            Ok(s) => sinks.push(Arc::new(s)),
            Err(e) => eprintln!("[dotdna-alert] webhook sink disabled: {e}"),
        }
    }
    Arc::new(MultiSink(sinks))
}

struct MultiSink(Vec<Arc<dyn AlertSink>>);
impl AlertSink for MultiSink {
    fn alert(&self, a: &Alert) {
        for s in &self.0 {
            s.alert(a);
        }
    }
}

/// Dead-man heartbeat (B3): overwritten atomically-ish each tick; an external
/// watcher (cron, another host) alarms on staleness. Returns the path written.
pub fn write_heartbeat(path: &str, seq: u64, head: &str) -> Result<(), String> {
    let body = format!(
        "{{\"ts_ms\":{},\"seq\":{},\"head\":{}}}\n",
        now_ms(),
        seq,
        serde_json::to_string(head).unwrap_or_else(|_| "\"\"".into())
    );
    std::fs::write(path, body).map_err(|e| format!("heartbeat {path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dot::Action;

    #[test]
    fn webhook_refuses_https() {
        assert!(WebhookSink::parse_http("https://example.com/hook").is_err());
        let s = WebhookSink::parse_http("http://127.0.0.1:9999/hook").unwrap();
        assert_eq!(
            (s.host.as_str(), s.port, s.path.as_str()),
            ("127.0.0.1", 9999, "/hook")
        );
    }

    #[test]
    fn file_sink_appends_jsonl() {
        let dir = std::env::temp_dir().join(format!("dotdna-alert-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alerts.jsonl");
        let _ = std::fs::remove_file(&path);
        let sink = FileSink::open(path.to_str().unwrap()).unwrap();
        let d = Decision {
            action: Action::Skip,
            ..Default::default()
        };
        sink.alert(&Alert::from_decision("agent.net", "a", &d));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"actor\":\"a\"") && text.contains("blocked"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
