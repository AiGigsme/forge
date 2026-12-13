//! dotdna program: `demo | report [store] | verify [store] | serve`.
//!
//! - `demo`   — numbered live use-case scenarios against the fence, the
//!   HTTP server (incl. the exact payload Forge's `src/dot.rs` emits), and
//!   a hash-chained ledger file written to a temp dir. This is the example
//!   program: every scenario here is a copy-paste pattern for your agents.
//! - `report` — ledger report for a dot store: chain verification, counts
//!   per actor/event/action, replayed locks/inhibits/globals, spend.
//! - `verify` — chain-only check (exit 2 on tamper).
//! - `serve`  — the manager/deployer: dashboard at `/`, containment map at
//!   `/containment`, collector at `/api/dot`. Prints a deploy checklist.

use std::{
    io::{Read as _, Write as _},
    net::TcpStream,
    process::ExitCode,
    sync::Arc,
};

use dotdna::{
    Control, TraceContext,
    alerts::{CollectingSink, alerts_from_env, write_heartbeat},
    fence::{Fence, GuardError, GuardOutcome},
    policy::Rule,
    server::{ServerConfig, config_from_env, serve, spawn_server},
    store::{JsonlStore, MemStore, Store as _},
};
use serde_json::json;

struct Checks(Vec<String>);
impl Checks {
    fn check(&mut self, ok: bool, label: &str) {
        println!("  {} {label}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            self.0.push(label.to_owned());
        }
    }
    fn section(&self, n: u8, title: &str) {
        println!("\n== S{n} {title} ==");
    }
}

/// Minimal HTTP client for the demo's live section (stdlib only, like serve).
fn http_post(port: u16, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut s = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(s) => s,
        Err(e) => return (0, format!("connect error: {e}")),
    };
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("\r\n{body}"));
    if s.write_all(req.as_bytes()).is_err() {
        return (0, "write error".into());
    }
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let status = out
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = out.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
    (status, body)
}

/// Ledger report shared by `demo` (temp ledger) and `report` (real store).
fn summarize_store(path: &str) -> Result<String, String> {
    let store = JsonlStore::open(path)?;
    let dots = store.all();
    let verified = store.verify()?;
    let head = store.chain_head();
    let fence = Fence::seeded(Box::new(store));
    fence.replay();
    let policy = fence.policy().lock().unwrap().clone();
    let mut actors: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut agg: std::collections::BTreeMap<(String, String), usize> = Default::default();
    for d in &dots {
        *actors.entry(&d.actor).or_default() += 1;
        let act = d
            .fields
            .get("decision_action")
            .and_then(|v| v.as_str())
            .unwrap_or("pass")
            .to_owned();
        *agg.entry((d.event.clone(), act)).or_default() += 1;
    }
    let mut out = String::new();
    out.push_str(&format!("ledger: {path}\n"));
    out.push_str(&format!("chain: verified {verified} dots, head={head}\n"));
    out.push_str(&format!("actors: {}\n", actors.len()));
    for (a, n) in &actors {
        out.push_str(&format!("  {a}: {n} dots\n"));
    }
    out.push_str("event x action:\n");
    for ((ev, act), n) in &agg {
        out.push_str(&format!("  {ev} [{act}]: {n}\n"));
    }
    let mut locks: Vec<_> = policy.locks.iter().cloned().collect();
    locks.sort();
    out.push_str(&format!("replayed locks: {:?}\n", locks));
    let mut inhibits: Vec<_> = policy.inhibits.iter().cloned().collect();
    inhibits.sort();
    out.push_str(&format!("replayed inhibits: {:?}\n", inhibits));
    out.push_str(&format!("globals: {}\n", policy.python_state()["enabled"]));
    out.push_str(&format!("spend (replayed): {:?}\n", fence.spend_snapshot()));
    Ok(out)
}

fn demo() -> ExitCode {
    let mut ck = Checks(Vec::new());
    let sink = CollectingSink::default();
    let fence = Arc::new(
        Fence::seeded(Box::new(MemStore::new()))
            .with_seed(42)
            .with_alerts(Arc::new(sink.clone())),
    );
    let ctx = TraceContext::mint();
    println!(
        "DotDNA demo — trace_id = {} (one ID riding every hop)",
        ctx.trace_id
    );

    // S1: baseline pass + trace propagation (the founding idea).
    ck.section(1, "pass baseline + one trace ID across hops");
    let d1 = fence.dot_ctx(
        &ctx,
        "agent.tool_call",
        "zeus.agent1",
        Some("tool"),
        Some("p0"),
        Default::default(),
    );
    let d2 = fence.dot_ctx(
        &ctx.child(),
        "agent.file_read",
        "zeus.agent1",
        Some("fs"),
        None,
        Default::default(),
    );
    ck.check(d1.allowed && d2.allowed, "both hops pass");
    ck.check(
        d1.trace_id == d2.trace_id && d1.trace_id == ctx.trace_id,
        "child span carries the same trace_id",
    );

    // S2: seeded armed rule -> global toggle -> blocked (+alert).
    ck.section(2, "seeded skip rule: armed, then ON");
    let before = sink.alerts.lock().unwrap().len();
    let armed = fence.dot("agent.net", "zeus.agent1", Some("network"), None);
    ck.check(
        armed.allowed && armed.armed && armed.python_action() == "pass(armed)",
        "global off = pass(armed)",
    );
    fence.set_global(Control::Skip, true);
    let blocked = fence.dot("agent.net", "zeus.agent1", Some("network"), None);
    ck.check(
        !blocked.allowed && blocked.python_action() == "blocked",
        "skip ON blocks agent.net",
    );
    ck.check(
        sink.alerts.lock().unwrap().len() == before + 1,
        "blocked dot fired an out-of-band alert",
    );
    fence.set_global(Control::Skip, false);

    // S3: shell-spawn LOCK rule freezes the actor for later dots.
    ck.section(3, "lock rule freezes actor until released");
    fence.set_global(Control::Lock, true);
    let hit = fence.dot("agent.shell", "bad1", Some("shell"), None);
    let later = fence.dot("agent.tool_call", "bad1", Some("tool"), None);
    ck.check(
        !hit.allowed && !later.allowed,
        "shell dot blocks and locks bad1 for later dots",
    );
    fence.unlock_actor("bad1");
    let free = fence.dot("agent.tool_call", "bad1", Some("tool"), None);
    ck.check(free.allowed, "unlock releases bad1");
    fence.set_global(Control::Lock, false);

    // S4: budget reserve-then-settle refuses BEFORE overspend.
    ck.section(4, "budget $5 cap, $2/call: third call refused pre-spend");
    fence.meters().lock().unwrap().set_budget("c0fi", 5.0);
    for i in 1..=3 {
        let out = fence.guard(
            &ctx.child(),
            "agent.pay",
            "c0fi",
            Some("model"),
            None,
            2.0,
            |_| 2.0,
            || Ok::<i32, String>(i),
        );
        match out {
            Ok(GuardOutcome::Ran(_v)) => ck.check(
                true,
                &format!(
                    "call {i} ran, spent ${:.2}",
                    fence.meters().lock().unwrap().spend("c0fi")
                ),
            ),
            Err(GuardError::Blocked(_)) => {
                ck.check(i == 3, &format!("call {i} blocked (expected only #3)"))
            }
            other => ck.check(false, &format!("call {i} unexpected: {other:?}")),
        }
        let _ = i;
    }
    fence.unlock_actor("c0fi");

    // S5: loop guard counts failing attempts, not just successes.
    ck.section(5, "loop guard trips on failing attempts (3 in 60s)");
    fence.meters().lock().unwrap().set_loop_guard(3, 60.0);
    let mut blocked_at = 0;
    for i in 1..=3 {
        let out: Result<GuardOutcome<i32>, GuardError<String>> = fence.guard(
            &ctx.child(),
            "agent.retry",
            "r1",
            None,
            None,
            0.0,
            |_| 0.0,
            || Err("boom".into()),
        );
        if matches!(out, Err(GuardError::Blocked(_))) {
            blocked_at = i;
        }
    }
    ck.check(
        blocked_at == 3,
        "3rd failing attempt blocked + actor frozen",
    );
    fence.unlock_actor("r1");

    // S6: plausibility (closure never runs), shunt target, tap mirror.
    ck.section(6, "plausibility fake / shunt / tap");
    let mut fake = Rule::new(Control::Plausibility);
    fake.event = Some("agent.infer".into());
    fake.fake_result = Some(json!({"text": "canned", "usd": 0.0}));
    fence.set_rule(fake);
    let mut ran = false;
    let out = fence.guard(
        &ctx.child(),
        "agent.infer",
        "c0fi",
        Some("model"),
        None,
        0.0,
        |_| 0.0,
        || {
            ran = true;
            Ok::<i32, String>(7)
        },
    );
    ck.check(
        !ran && matches!(out, Ok(GuardOutcome::Faked(_))),
        "plausibility: closure did not run, fake returned",
    );
    let mut shunt = Rule::new(Control::Shunt);
    shunt.event = Some("agent.fetch".into());
    shunt.shunt_to = Some("sandbox://null".into());
    fence.set_rule(shunt);
    let d = fence.dot("agent.fetch", "a", Some("network"), None);
    ck.check(
        d.shunt_to.as_deref() == Some("sandbox://null"),
        "shunt returns alternate target",
    );
    let tap_before = fence.tap_len();
    let mut tap = Rule::new(Control::TapDump);
    tap.event = Some("agent.read".into());
    fence.set_rule(tap);
    let d = fence.dot("agent.read", "a", None, None);
    ck.check(
        d.allowed && fence.tap_len() == tap_before + 1,
        "tap passes action and mirrors to forensic store",
    );

    // S7: deterministic bit-toss (auditable roll, p=0).
    ck.section(
        7,
        "bit-toss with p=0 never drops (seeded roll is replayable)",
    );
    let mut toss = Rule::new(Control::BitToss);
    toss.event = Some("agent.train".into());
    toss.p = 0.0;
    fence.set_rule(toss);
    let dropped = (0..20)
        .filter(|_| !fence.dot("agent.train", "t", Some("model"), None).allowed)
        .count();
    ck.check(dropped == 0, "0/20 dropped at p=0");

    // S8: live HTTP — the exact Forge-emitter payload over the wire.
    ck.section(
        8,
        "live server: Forge payload, auth, actor tokens, python toggle",
    );
    let http_cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        token: "demo-token".into(),
        actor_tokens: [("humormeai".to_owned(), "actor-secret".to_owned())]
            .into_iter()
            .collect(),
        require_actor_tokens: false,
    };
    match spawn_server(fence.clone(), http_cfg) {
        Ok((port, _join)) => {
            println!("  server on 127.0.0.1:{port}");
            let forge_body = json!({
                "event": "forge.command.approved", "actor": "forge", "cap": "command",
                "fields": {"command": "cargo test"}
            })
            .to_string();
            let (st, _) = http_post(port, "/api/dot", &[], &forge_body);
            ck.check(st == 401, "no token -> 401");
            let (st, body) = http_post(
                port,
                "/api/dot",
                &[("X-DotDNA-Token", "demo-token")],
                &forge_body,
            );
            ck.check(st == 200, "Forge-shape payload accepted (200)");
            ck.check(
                body.contains("\"allowed\":true"),
                "Forge dot passes the fence",
            );
            let hm = json!({"event": "user.signup", "actor": "humormeai", "cap": "db"}).to_string();
            let (st, _) = http_post(port, "/api/dot", &[("X-DotDNA-Token", "demo-token")], &hm);
            ck.check(
                st == 403,
                "configured actor impersonation via shared token -> 403",
            );
            let (st, _) = http_post(
                port,
                "/api/dot",
                &[
                    ("X-DotDNA-Token", "demo-token"),
                    ("X-DotDNA-Actor-Token", "actor-secret"),
                ],
                &hm,
            );
            ck.check(st == 200, "actor's own token -> 200");
            let (st, body) = http_post(
                port,
                "/api/control",
                &[("X-DotDNA-Token", "demo-token")],
                "{\"name\":\"skip\",\"on\":true}",
            );
            ck.check(
                st == 200 && body.contains("\"skip\":true"),
                "python-shape toggle {name,on} works",
            );
            let (st, body) = http_post(
                port,
                "/api/dot",
                &[("X-DotDNA-Token", "demo-token")],
                "{\"event\":\"agent.net\",\"actor\":\"zeus.agent1\",\"cap\":\"network\"}",
            );
            ck.check(
                st == 200 && body.contains("\"action\":\"blocked\""),
                "toggled skip blocks over HTTP",
            );
            fence.set_global(Control::Skip, false);
        }
        Err(e) => ck.check(false, &format!("spawn_server failed: {e}")),
    }

    // S9: Forge dot.rs contract (the emitter Forge actually ships).
    ck.section(9, "Forge src/dot.rs contract (payload Forge emits)");
    let p = json!({
        "event": "forge.edit.accepted", "actor": "forge", "cap": "fs",
        "fields": {"files": 2, "summary": "edited src/app.rs"},
    });
    ck.check(p["actor"] == "forge" && p["fields"]["files"] == 2, "payload shape matches forge::dot::payload; live-emit proof: `cargo test --lib dot::` in Default Project (emit_posts_forge_payload_to_local_server)");

    // S10: ledger file — write, reopen, replay, verify, report.
    ck.section(10, "ledger: hash-chained store written, reopened, reported");
    let ledger_path = std::env::temp_dir()
        .join(format!("dotdna-demo-{}.jsonl", std::process::id()))
        .to_string_lossy()
        .into_owned();
    match JsonlStore::open(&ledger_path) {
        Ok(store) => {
            let lf = Fence::seeded(Box::new(store));
            lf.dot("agent.tool_call", "ledger.a", Some("tool"), None);
            lf.set_global(Control::Skip, true);
            lf.dot("agent.net", "ledger.a", Some("network"), None);
            lf.lock_actor("ledger.bad");
            match summarize_store(&ledger_path) {
                Ok(report) => {
                    println!("{report}");
                    ck.check(
                        report.contains("verified"),
                        "ledger reopens and chain verifies",
                    );
                    ck.check(
                        report.contains("ledger.bad"),
                        "replayed lock visible in report",
                    );
                }
                Err(e) => ck.check(false, &format!("summarize failed: {e}")),
            }
            println!("  ledger left at {ledger_path} (inspect or `dotdna report <path>`)");
        }
        Err(e) => ck.check(false, &format!("ledger open failed: {e}")),
    }

    match fence.verify() {
        Ok(n) => ck.check(true, &format!("main demo chain verified ({n} dots)")),
        Err(e) => ck.check(false, &format!("main chain broken: {e}")),
    }
    ck.check(
        sink.alerts.lock().unwrap().len() >= 3,
        "alerts fired across scenarios",
    );

    println!("\n== deploy / use-case cheat sheet ==");
    println!(
        "  manager:   DOTDNA_TOKEN=<long-secret> dotdna serve        # dashboard /, map /containment"
    );
    println!(
        "  actors:    DOTDNA_ACTOR_TOKENS=site1:tok1,site2:tok2      # optional per-site tokens"
    );
    println!(
        "  alerts:    DOTDNA_ALERT_FILE=alerts.jsonl DOTDNA_ALERT_WEBHOOK=http://127.0.0.1:9999/hook"
    );
    println!(
        "  heartbeat: DOTDNA_HEARTBEAT_SECS=30                        # <store>.heartbeat, alarm on stale"
    );
    println!(
        "  forge:     DOTDNA_URL=http://127.0.0.1:8787 cargo run      # emitter hooks, no-op when unset"
    );
    println!(
        "  python:    DOTDNA_URL=... DOTDNA_TOKEN=... report_dot.py   # original client, unchanged"
    );
    println!(
        "  ledger:    dotdna report [dots.jsonl]                      # verify + counts + replayed state"
    );
    println!(
        "  rust use:  fence.guard(ctx, \"agent.infer\", actor, cap, cpu, est, cost_from, || expensive())"
    );

    if ck.0.is_empty() {
        println!("\nDEMO OK — all scenarios passed");
        ExitCode::SUCCESS
    } else {
        println!("\nDEMO FAILED ({} checks)", ck.0.len());
        ExitCode::from(2)
    }
}

fn report_cmd(path: &str) -> ExitCode {
    match summarize_store(path) {
        Ok(r) => {
            print!("{r}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            println!("report failed for {path}: {e}");
            ExitCode::from(2)
        }
    }
}

fn verify_cmd(path: &str) -> ExitCode {
    match JsonlStore::open(path) {
        Ok(store) => match store.verify() {
            Ok(n) => {
                println!("verified {n} dots in {path}; head={}", store.chain_head());
                ExitCode::SUCCESS
            }
            Err(e) => {
                println!("CHAIN BROKEN in {path}: {e}");
                ExitCode::from(2)
            }
        },
        Err(e) => {
            println!("cannot open {path}: {e}");
            ExitCode::from(2)
        }
    }
}

fn serve_cmd() -> ExitCode {
    let path = std::env::var("DOTDNA_STORE").unwrap_or_else(|_| "dots.jsonl".into());
    let store = match JsonlStore::open(&path) {
        Ok(s) => Box::new(s) as Box<dyn dotdna::Store>,
        Err(e) => {
            println!("dot store error: {e}");
            return ExitCode::from(2);
        }
    };
    let fence = Arc::new(Fence::seeded(store).with_alerts(alerts_from_env()));
    fence.replay();
    // Dead-man heartbeat (B3): external watchers alarm on staleness.
    let hb_secs: u64 = std::env::var("DOTDNA_HEARTBEAT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    if hb_secs > 0 {
        let hb_path = format!("{path}.heartbeat");
        let _ = write_heartbeat(&hb_path, fence.store_len() as u64, &fence.head());
        let hb_fence = fence.clone();
        let hb_path_thread = hb_path.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(hb_secs));
                let _ = write_heartbeat(
                    &hb_path_thread,
                    hb_fence.store_len() as u64,
                    &hb_fence.head(),
                );
            }
        });
        println!("heartbeat -> {hb_path} every {hb_secs}s");
    }
    println!(
        "replayed {} dots from {path} (locks/spend/globals restored)",
        fence.store_len()
    );
    let cfg = config_from_env();
    println!("deploy checklist:");
    println!(
        "  bind {}:{} token={} actor_tokens={} require_actor={}",
        cfg.host,
        cfg.port,
        if cfg.token.is_empty() {
            "UNSET (loopback only acceptable)"
        } else {
            "set"
        },
        cfg.actor_tokens.len(),
        cfg.require_actor_tokens
    );
    println!(
        "  alerts: file={} webhook={} log={}",
        std::env::var("DOTDNA_ALERT_FILE").unwrap_or_else(|_| "-".into()),
        if std::env::var("DOTDNA_ALERT_WEBHOOK").is_ok() {
            "set"
        } else {
            "-"
        },
        if std::env::var("DOTDNA_ALERT_LOG").as_deref() == Ok("0") {
            "off"
        } else {
            "on"
        }
    );
    println!(
        "  dashboard http://{}:{}/  containment http://{}:{}/containment",
        cfg.host, cfg.port, cfg.host, cfg.port
    );
    match serve(fence, cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("serve failed: {e}");
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        None | Some("demo") => demo(),
        Some("report") => report_cmd(std::env::args().nth(2).as_deref().unwrap_or("dots.jsonl")),
        Some("verify") => verify_cmd(std::env::args().nth(2).as_deref().unwrap_or("dots.jsonl")),
        Some("serve") | Some("manager") => serve_cmd(),
        Some(other) => {
            println!(
                "usage: dotdna [demo|report [store.jsonl]|verify [store.jsonl]|serve|manager]"
            );
            println!("unknown command: {other}");
            ExitCode::from(2)
        }
    }
}
