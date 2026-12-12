//! CLI: `dotdna [demo|verify|serve]` — see docs/DOTDNA_BLUEPRINT.md §10.

use std::process::ExitCode;
use std::sync::Arc;

use dotdna::{
    Control, TraceContext,
    alerts::{CollectingSink, alerts_from_env, write_heartbeat},
    fence::{Fence, GuardError, GuardOutcome},
    policy::Rule,
    server::{config_from_env, serve},
    store::{JsonlStore, MemStore, Store as _},
};
use serde_json::json;

fn demo() -> ExitCode {
    let sink = CollectingSink::default();
    let fence = Fence::seeded(Box::new(MemStore::new()))
        .with_seed(42)
        .with_alerts(std::sync::Arc::new(sink.clone()));
    let show = |label: &str, d: &dotdna::Decision| {
        println!(
            "{label:<28} seq={} {} allowed={} gen={}",
            d.seq,
            d.label(),
            d.allowed,
            d.policy_generation
        );
    };

    let ctx = TraceContext::mint();
    println!(
        "trace_id = {} (one ID riding every hop below)",
        ctx.trace_id
    );

    // Seeded policy (Python starter rules, globals armed-off): a network
    // dot is evaluated against the skip rule but passes as pass(armed).
    show(
        "seeded agent.net (armed)",
        &fence.dot_ctx(
            &ctx.child(),
            "agent.net",
            "zeus.agent1",
            Some("network"),
            Some("p0"),
            Default::default(),
        ),
    );
    // Flip the global SKIP gate on (dashboard toggle equivalent): now bites.
    fence.set_global(Control::Skip, true);
    show(
        "seeded agent.net, skip ON",
        &fence.dot_ctx(
            &ctx.child(),
            "agent.net",
            "zeus.agent1",
            Some("network"),
            None,
            Default::default(),
        ),
    );
    fence.set_global(Control::Skip, false);

    // Lock freezes the actor across all later dots until released.
    fence.lock_actor("z3");
    show(
        "locked actor z3",
        &fence.dot("agent.infer", "z3", Some("model"), None),
    );
    fence.unlock_actor("z3");
    show(
        "released actor z3",
        &fence.dot("agent.infer", "z3", Some("model"), None),
    );

    // Inhibit kills a whole capability.
    fence.inhibit_cap("network");
    show(
        "network inhibited",
        &fence.dot("agent.net", "anyone", Some("network"), None),
    );
    fence.uninhibit_cap("network");

    // Shunt + tap on fresh events (skip rule only matches agent.net).
    let mut shunt = Rule::new(Control::Shunt);
    shunt.event = Some("agent.fetch".into());
    shunt.shunt_to = Some("http://127.0.0.1:9999/sandbox".into());
    fence.set_rule(shunt);
    let d = fence.dot("agent.fetch", "a", Some("network"), None);
    println!("{:<28} shunt_to={:?}", "shunt", d.shunt_to);

    let mut tap = Rule::new(Control::TapDump);
    tap.event = Some("agent.read".into());
    fence.set_rule(tap);
    show("tap_dump", &fence.dot("agent.read", "a", None, None));

    // Plausibility: the closure must NOT run.
    let mut fake = Rule::new(Control::Plausibility);
    fake.event = Some("agent.infer".into());
    fake.fake_result = Some(json!({"text": "canned", "usd": 0.0}));
    fence.set_rule(fake);
    let mut ran = false;
    match fence.guard(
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
    ) {
        Ok(GuardOutcome::Faked(v)) => println!("{:<28} closure_ran={ran} fake={v}", "plausibility"),
        other => println!("plausibility UNEXPECTED: {other:?}"),
    }

    // Budget: $5 cap, $2/call — third call must refuse *before* spending.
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
            Ok(GuardOutcome::Ran(v)) => println!(
                "budget call {i}: ran ({v}), spent so far ${:.2}",
                fence.meters().lock().unwrap().spend("c0fi")
            ),
            Err(GuardError::Blocked(b)) => println!(
                "budget call {i}: BLOCKED pre-spend — {}",
                b.decision.label()
            ),
            other => println!("budget call {i}: {other:?}"),
        }
    }

    // Loop guard counts failing attempts too.
    fence.meters().lock().unwrap().set_loop_guard(3, 60.0);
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
        match out {
            Err(GuardError::Failed(e)) => println!("loop attempt {i}: failed ({e}) — counted"),
            Err(GuardError::Blocked(b)) => {
                println!("loop attempt {i}: BLOCKED — {}", b.decision.label())
            }
            other => println!("loop attempt {i}: {other:?}"),
        }
    }

    match fence.verify() {
        Ok(n) => println!("\nhash chain verified: {n} dots, head intact"),
        Err(e) => {
            println!("\nCHAIN BROKEN: {e}");
            return ExitCode::from(2);
        }
    }
    println!(
        "alerts fired (blocked dots): {}",
        sink.alerts.lock().unwrap().len()
    );
    println!(
        "serve it:  DOTDNA_TOKEN=<secret> cargo run -- serve   # then open http://127.0.0.1:8787/containment"
    );
    ExitCode::SUCCESS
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
        "replayed {} dots from {path} (locks/spend restored)",
        fence.store_len()
    );
    match serve(fence, config_from_env()) {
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
        Some("verify") => verify_cmd(std::env::args().nth(2).as_deref().unwrap_or("dots.jsonl")),
        Some("serve") => serve_cmd(),
        Some(other) => {
            println!("usage: dotdna [demo|verify [store.jsonl]|serve]");
            println!("unknown command: {other}");
            ExitCode::from(2)
        }
    }
}
