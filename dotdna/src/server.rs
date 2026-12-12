//! Stdlib HTTP server: the Replit-compatible contract, hardened (blueprint
//! §5.5, B7/B8). One thread per connection; no async runtime, no TLS here
//! (platform terminates it). Auth is header-only, never `?t=` in a URL.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    time::Duration,
};

use serde_json::{Map, Value, json};

use crate::{
    dot::{Control, TraceContext},
    fence::Fence,
    policy::Rule,
};

pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
}

const MAX_BODY: usize = 64 * 1024;
const CONTAINMENT_HTML: &str = include_str!("../containment_map.html");

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1" || host == "::1" || host == "localhost"
}

fn token_ok(cfg: &ServerConfig, provided: Option<&str>) -> bool {
    if cfg.token.is_empty() {
        return is_loopback_host(&cfg.host);
    }
    match provided {
        Some(p) => {
            // Constant-time-ish compare to avoid trivial timing leaks.
            let (a, b) = (p.as_bytes(), cfg.token.as_bytes());
            let mut diff = (a.len() ^ b.len()) as u8;
            for i in 0..a.len().max(b.len()) {
                diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
            }
            diff == 0
        }
        None => false,
    }
}

fn respond(stream: &mut TcpStream, status: u16, ctype: &str, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn json_response(stream: &mut TcpStream, status: u16, value: &Value) {
    respond(stream, status, "application/json", &value.to_string());
}

const DASHBOARD: &str = r#"<!doctype html><meta charset=utf-8><title>DotDNA</title>
<style>body{background:#070a10;color:#e6ecf4;font-family:ui-monospace,monospace;margin:20px}
table{border-collapse:collapse;font-size:12px}td,th{border:1px solid #1a2331;padding:3px 8px}
a{color:#4fd1a1}.bad{color:#ff5468}.ok{color:#4fd1a1}</style>
<h1>DotDNA <span style="color:#4fd1a1">fence</span></h1>
<p>dots: <b id=n>…</b> · chain: <b id=v>…</b> · <a href="/containment">containment map</a></p>
<label>token (header-only, kept in page memory): <input id=t type=password></label>
<button id=refresh>refresh state</button>
<pre id=s></pre><table id=d></table>
<script>
async function api(p,b){const r=await fetch(p,{method:b?'POST':'GET',headers:{'X-DotDNA-Token':document.getElementById('t').value,'Content-Type':'application/json'},body:b?JSON.stringify(b):undefined});return r.json()}
async function refresh(){let s=await api('/api/state');document.getElementById('s').textContent=JSON.stringify(s,null,1);
let rows=s.recent||[];document.getElementById('d').innerHTML='<tr><th>seq</th><th>event</th><th>actor</th><th>decision</th></tr>'+rows.map(d=>'<tr><td>'+d.seq+'</td><td>'+d.event+'</td><td>'+d.actor+'</td><td class="'+(d.fields.decision_action==='pass'?'ok':'bad')+'">'+(d.fields.decision_action||'')+'</td></tr>').join('')}
document.getElementById('refresh').onclick=refresh;refresh();
</script>"#;

fn handle(mut stream: TcpStream, fence: Arc<Fence>, cfg: Arc<ServerConfig>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() < 2 {
        json_response(&mut stream, 400, &json!({"error": "bad request line"}));
        return;
    }
    let (method, raw_path) = (parts[0], parts[1]);
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_length: usize = 0;
    let mut token_hdr: Option<String> = None;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = v.trim().parse().unwrap_or(0),
                "x-dotdna-token" => token_hdr = Some(v.trim().to_owned()),
                "authorization" => {
                    if let Some(t) = v.trim().strip_prefix("Bearer ") {
                        token_hdr = Some(t.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
    if content_length > MAX_BODY {
        json_response(&mut stream, 413, &json!({"error": "body too large"}));
        return;
    }
    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).is_err() {
        json_response(&mut stream, 400, &json!({"error": "short body"}));
        return;
    }
    let body_text = String::from_utf8_lossy(&body).into_owned();
    let authed = token_ok(&cfg, token_hdr.as_deref());

    match (method, path) {
        ("GET", "/") => respond(&mut stream, 200, "text/html; charset=utf-8", DASHBOARD),
        ("GET", "/containment") => respond(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            CONTAINMENT_HTML,
        ),
        ("GET", "/api/health") => json_response(
            &mut stream,
            200,
            &json!({"ok": true, "dots": fence.store_len(), "chain_ok": fence.verify().is_ok()}),
        ),
        ("GET", "/api/state") => {
            if !authed {
                json_response(&mut stream, 401, &json!({"error": "token required"}));
                return;
            }
            let (generation, locks, inhibits, rules) = {
                let policy_arc = fence.policy();
                let p = policy_arc.lock().unwrap();
                (
                    p.generation,
                    p.locks.iter().cloned().collect::<Vec<_>>(),
                    p.inhibits.iter().cloned().collect::<Vec<_>>(),
                    p.rules.len(),
                )
            };
            let recent: Vec<Value> = fence
                .recent(50)
                .iter()
                .map(|d| serde_json::to_value(d).unwrap_or(Value::Null))
                .collect();
            json_response(
                &mut stream,
                200,
                &json!({
                    "policy_generation": generation,
                    "locks": locks,
                    "inhibits": inhibits,
                    "rules": rules,
                    "dots": fence.store_len(),
                    "chain_ok": fence.verify().is_ok(),
                    "recent": recent,
                }),
            );
        }
        ("POST", "/api/dot") => {
            if !authed {
                json_response(&mut stream, 401, &json!({"error": "token required"}));
                return;
            }
            let req: Value = match serde_json::from_str(&body_text) {
                Ok(v) => v,
                Err(e) => {
                    json_response(&mut stream, 400, &json!({"error": e.to_string()}));
                    return;
                }
            };
            let get = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("");
            let ctx = match req.get("trace_id").and_then(Value::as_str) {
                Some(t) if !t.is_empty() => TraceContext::continuing(t),
                _ => TraceContext::mint(),
            };
            let fields = req
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let decision = fence.dot_ctx(
                &ctx,
                get("event"),
                if get("actor").is_empty() {
                    "site"
                } else {
                    get("actor")
                },
                req.get("cap").and_then(Value::as_str),
                req.get("cpu").and_then(Value::as_str),
                fields,
            );
            json_response(&mut stream, 200, &serde_json::to_value(&decision).unwrap());
        }
        ("POST", "/api/control") => {
            if !authed {
                json_response(&mut stream, 401, &json!({"error": "token required"}));
                return;
            }
            let req: Value = match serde_json::from_str(&body_text) {
                Ok(v) => v,
                Err(e) => {
                    json_response(&mut stream, 400, &json!({"error": e.to_string()}));
                    return;
                }
            };
            let control_name = req.get("control").and_then(Value::as_str).unwrap_or("pass");
            match Control::parse(control_name) {
                Ok(control) => {
                    let mut rule = Rule::new(control);
                    rule.enabled = req.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    rule.actor = req.get("actor").and_then(Value::as_str).map(str::to_owned);
                    rule.event = req.get("event").and_then(Value::as_str).map(str::to_owned);
                    rule.cap = req.get("cap").and_then(Value::as_str).map(str::to_owned);
                    rule.cpu = req.get("cpu").and_then(Value::as_str).map(str::to_owned);
                    rule.p = req.get("p").and_then(Value::as_f64).unwrap_or(0.5);
                    rule.shunt_to = req
                        .get("shunt_to")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    rule.fake_result = req.get("fake_result").cloned();
                    fence.set_rule(rule);
                    json_response(&mut stream, 200, &json!({"ok": true}));
                }
                Err(e) => json_response(&mut stream, 400, &json!({"error": e})),
            }
        }
        ("POST", "/api/lock") | ("POST", "/api/unlock") => {
            if !authed {
                json_response(&mut stream, 401, &json!({"error": "token required"}));
                return;
            }
            let req: Value = serde_json::from_str(&body_text).unwrap_or(Value::Object(Map::new()));
            let lock = path == "/api/lock";
            if let Some(actor) = req.get("actor").and_then(Value::as_str) {
                if lock {
                    fence.lock_actor(actor);
                } else {
                    fence.unlock_actor(actor);
                }
            } else if let Some(cap) = req.get("cap").and_then(Value::as_str) {
                if lock {
                    fence.inhibit_cap(cap);
                } else {
                    fence.uninhibit_cap(cap);
                }
            } else {
                json_response(&mut stream, 400, &json!({"error": "actor or cap required"}));
                return;
            }
            json_response(&mut stream, 200, &json!({"ok": true}));
        }
        _ => json_response(&mut stream, 404, &json!({"error": "not found"})),
    }
}

/// Bind and serve forever. Fails closed: a non-loopback bind with no token is
/// refused outright (blueprint B4/B8).
pub fn serve(fence: Arc<Fence>, cfg: ServerConfig) -> Result<(), String> {
    if !is_loopback_host(&cfg.host) && cfg.token.is_empty() {
        return Err(format!(
            "refusing to bind {} without DOTDNA_TOKEN (fail-closed; set a long random token)",
            cfg.host
        ));
    }
    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))
        .map_err(|e| format!("bind {}:{} failed: {e}", cfg.host, cfg.port))?;
    eprintln!(
        "dotdna listening on http://{}:{}  (dashboard /, map /containment)",
        cfg.host, cfg.port
    );
    let cfg = Arc::new(cfg);
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let (f, c) = (fence.clone(), (*cfg).clone_cfg());
                std::thread::spawn(move || handle(s, f, c));
            }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
    Ok(())
}

impl ServerConfig {
    fn clone_cfg(&self) -> Arc<Self> {
        Arc::new(ServerConfig {
            host: self.host.clone(),
            port: self.port,
            token: self.token.clone(),
        })
    }
}

pub fn config_from_env() -> ServerConfig {
    ServerConfig {
        host: std::env::var("DOTDNA_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
        port: std::env::var("DOTDNA_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8787),
        token: std::env::var("DOTDNA_TOKEN").unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;

    fn roundtrip(port: u16, request: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn token_guards_mutations_and_dot_round_trips() {
        let fence = Arc::new(Fence::new(Box::new(MemStore::new())));
        let cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            token: "sekrit".into(),
        };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg_arc = Arc::new(cfg);
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let (f, c) = (fence.clone(), cfg_arc.clone());
                std::thread::spawn(move || handle(s, f, c));
            }
        });
        std::thread::sleep(Duration::from_millis(50));

        let unauth = roundtrip(
            port,
            "POST /api/dot HTTP/1.1\r\nHost: x\r\nContent-Length: 22\r\n\r\n{\"event\":\"user.signup\"}",
        );
        assert!(
            unauth.contains("401"),
            "unauthenticated dot must 401: {unauth}"
        );

        let body = "{\"event\":\"user.signup\",\"actor\":\"humormeai\",\"cap\":\"db\"}";
        let auth = roundtrip(
            port,
            &format!(
                "POST /api/dot HTTP/1.1\r\nHost: x\r\nX-DotDNA-Token: sekrit\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(auth.contains("200"), "tokened dot must 200: {auth}");
        assert!(auth.contains("\"allowed\":true"), "{auth}");
    }

    #[test]
    fn non_loopback_without_token_refuses() {
        let fence = Arc::new(Fence::new(Box::new(MemStore::new())));
        let cfg = ServerConfig {
            host: "0.0.0.0".into(),
            port: 0,
            token: String::new(),
        };
        assert!(serve(fence, cfg).is_err());
    }
}
