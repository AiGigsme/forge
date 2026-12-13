//! Optional DotDNA emission (M2 integration, env-gated).
//!
//! When `DOTDNA_URL` is unset (the default) every function here is a no-op
//! and Forge behaves exactly as before. When set, two human chokepoints emit
//! fire-and-forget dots to a `dotdna` server: command approval
//! (`forge.command.approved`) and edit-batch acceptance
//! (`forge.edit.accepted`). Emission runs on a detached thread with a 2 s
//! timeout: a down/slow monitor must never block or break editing in the
//! local editor (the fence for other agents lives in their own wrappers;
//! this module is notification, not enforcement — see
//! `docs/DOTDNA_BLUEPRINT.md` §7). Failures are logged to stderr once per
//! emission attempt, never silently swallowed.
//!
//! ## Use cases
//!
//! - **Audit approvals:** every user-approved `cargo check`/`cargo test`
//!   leaves a `forge.command.approved` dot (see `app.rs::approve_command`).
//! - **Audit accepted edits:** every accepted AI batch leaves a
//!   `forge.edit.accepted` dot with file count + summary
//!   (`app.rs::accept_proposal`).
//! - **Your own events:** call `emit("my.event", Some("cap"), json!({...}))`
//!   from any Forge code path; unset `DOTDNA_URL` makes it a no-op.
//!
//! ## Deploy (manager side)
//!
//! ```sh
//! cd dotdna && DOTDNA_TOKEN=<long-secret> cargo run -- serve   # manager
//! DOTDNA_URL=http://127.0.0.1:8787 DOTDNA_TOKEN=<same> cargo run  # this editor
//! cd ../dotdna && cargo run -- demo      # all scenarios incl. this payload live
//! cd ../dotdna && cargo run -- report    # ledger report for the dot store
//! ```
//!
//! The `dotdna demo` S8/S9 scenarios exercise this exact payload over real
//! HTTP; `emit_posts_forge_payload_to_local_server` below proves the
//! emitter itself against a local capture server.

use serde_json::{Value, json};

pub fn endpoint(base: &str) -> String {
    format!("{}/api/dot", base.trim_end_matches('/'))
}

pub fn enabled(base: Option<&str>) -> bool {
    base.is_some_and(|b| !b.trim().is_empty())
}

/// The `/api/dot` payload (compatible with both the Rust server and the
/// original Python `report_dot.py` contract).
pub fn payload(event: &str, cap: Option<&str>, fields: Value) -> Value {
    json!({
        "event": event,
        "actor": "forge",
        "cap": cap,
        "fields": fields,
    })
}

/// Emit one dot if `DOTDNA_URL` is configured. Never blocks the caller.
pub fn emit(event: &str, cap: Option<&str>, fields: Value) {
    let Ok(base) = std::env::var("DOTDNA_URL") else {
        return;
    };
    if !enabled(Some(&base)) {
        return;
    }
    let token = std::env::var("DOTDNA_TOKEN").unwrap_or_default();
    let event = event.to_owned();
    let body = payload(&event, cap, fields);
    let url = endpoint(&base);
    std::thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[dotdna] client build failed: {e}");
                return;
            }
        };
        let mut req = client.post(&url).json(&body);
        if !token.is_empty() {
            req = req.header("X-DotDNA-Token", token);
        }
        if let Err(e) = req.send() {
            eprintln!("[dotdna] emit {event} failed: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_without_url() {
        assert!(!enabled(None));
        assert!(!enabled(Some("")));
        assert!(!enabled(Some("   ")));
        assert!(enabled(Some("http://127.0.0.1:8787")));
    }

    #[test]
    fn endpoint_trims_trailing_slash() {
        assert_eq!(endpoint("http://h:8787/"), "http://h:8787/api/dot");
        assert_eq!(endpoint("http://h:8787"), "http://h:8787/api/dot");
    }

    /// Live proof: `emit` actually POSTs the Forge payload (with header
    /// token) to a local server. Env-mutating, hence serialized by mutex;
    /// no other test in this module reads DOTDNA_* env.
    #[test]
    fn emit_posts_forge_payload_to_local_server() {
        use std::{
            io::{BufRead, BufReader, Read as _, Write as _},
            net::TcpListener,
            sync::{Mutex, mpsc},
            time::Duration,
        };
        static LOCK: Mutex<()> = Mutex::new(());
        let _guard = LOCK.lock().unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut len = 0usize;
            let mut token_hdr = String::new();
            loop {
                let mut line = String::new();
                let (Ok(0) | Err(_)) = reader.read_line(&mut line) else {
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                        if k.trim().eq_ignore_ascii_case("x-dotdna-token") {
                            token_hdr = v.trim().to_owned();
                        }
                    }
                    continue;
                };
                break;
            }
            let mut body = vec![0u8; len];
            let _ = reader.read_exact(&mut body);
            let captured = format!(
                "{first}TOKEN:{token_hdr}\n{}",
                String::from_utf8_lossy(&body)
            );
            let mut s = stream;
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let _ = tx.send(captured);
        });

        // SAFETY (test-only): serialized by LOCK; vars removed before return.
        unsafe {
            std::env::set_var("DOTDNA_URL", format!("http://127.0.0.1:{port}"));
            std::env::set_var("DOTDNA_TOKEN", "test-token");
        }
        emit(
            "forge.command.approved",
            Some("command"),
            json!({"command": "cargo test"}),
        );
        let captured = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("emitter must POST within 10s");
        unsafe {
            std::env::remove_var("DOTDNA_URL");
            std::env::remove_var("DOTDNA_TOKEN");
        }
        assert!(captured.contains("POST /api/dot"), "{captured}");
        assert!(captured.contains("TOKEN:test-token"), "{captured}");
        assert!(
            captured.contains("\"event\":\"forge.command.approved\""),
            "{captured}"
        );
        assert!(captured.contains("\"actor\":\"forge\""), "{captured}");
        assert!(
            captured.contains("\"command\":\"cargo test\""),
            "{captured}"
        );
    }

    #[test]
    fn payload_shape_matches_server_contract() {
        let p = payload(
            "forge.command.approved",
            Some("command"),
            json!({"command": "cargo test"}),
        );
        assert_eq!(p["event"], "forge.command.approved");
        assert_eq!(p["actor"], "forge");
        assert_eq!(p["cap"], "command");
        assert_eq!(p["fields"]["command"], "cargo test");
    }
}
