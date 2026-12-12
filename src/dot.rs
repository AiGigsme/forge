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
