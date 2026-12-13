use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use forge::debug::{DebugEvent, DebugHandle, DebugLaunchConfig, resolve_adapter};

const FAKE_DAP_SERVER: &str = r#"#!/usr/bin/env node
let buf = Buffer.alloc(0);
let outSeq = 100;
function send(obj) {
  const b = Buffer.from(JSON.stringify(obj));
  process.stdout.write('Content-Length: ' + b.length + '\r\n\r\n');
  process.stdout.write(b);
}
function resp(req, body) {
  send({ seq: outSeq++, type: 'response', request_seq: req.seq, command: req.command, success: true, body: body || {} });
}
function evt(name, body) {
  send({ seq: outSeq++, type: 'event', event: name, body: body || {} });
}
let launchSeq = null;
process.stdin.on('data', (chunk) => {
  buf = Buffer.concat([buf, chunk]);
  while (true) {
    const headerEnd = buf.indexOf('\r\n\r\n');
    if (headerEnd < 0) break;
    const header = buf.slice(0, headerEnd).toString();
    const m = /Content-Length: (\d+)/i.exec(header);
    if (!m) break;
    const len = parseInt(m[1], 10);
    if (buf.length < headerEnd + 4 + len) break;
    const body = buf.slice(headerEnd + 4, headerEnd + 4 + len).toString();
    buf = buf.slice(headerEnd + 4 + len);
    let req;
    try { req = JSON.parse(body); } catch (e) { continue; }
    if (req.command === 'initialize') {
      resp(req, { supportsVariableType: true });
    } else if (req.command === 'launch') {
      launchSeq = req.seq;
      evt('initialized', {});
    } else if (req.command === 'configurationDone') {
      resp(req, {});
      if (launchSeq !== null) {
        send({ seq: outSeq++, type: 'response', request_seq: launchSeq, command: 'launch', success: true, body: {} });
        launchSeq = null;
        evt('stopped', { reason: 'entry', threadId: 1, allThreadsStopped: true });
      }
    } else if (req.command === 'setBreakpoints') {
      const bps = (req.arguments.breakpoints || []).map(() => ({ verified: true }));
      resp(req, { breakpoints: bps });
    } else if (req.command === 'threads') {
      resp(req, { threads: [{ id: 1, name: 'main' }] });
    } else if (req.command === 'stackTrace') {
      resp(req, { stackFrames: [{ id: 101, name: 'main', source: { name: 'main.rs', path: process.env.FAKE_SOURCE || '' }, line: 2 }], totalFrames: 1 });
    } else if (req.command === 'scopes') {
      resp(req, { scopes: [{ name: 'Locals', variablesReference: 77 }] });
    } else if (req.command === 'variables') {
      resp(req, { variables: [{ name: 'x', value: '42' }] });
    } else if (req.command === 'continue') {
      resp(req, { allThreadsContinued: true });
      evt('exited', { exitCode: 0 });
      evt('terminated', {});
    } else if (req.command === 'disconnect') {
      resp(req, {});
    } else {
      resp(req, {});
    }
  }
});
"#;

#[test]
#[ignore = "spawns a fake DAP adapter script over node stdio"]
fn fake_dap_adapter_launch_stop_frames_and_continue() {
    let node_ok = Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !node_ok {
        eprintln!("node not found; skipping fake DAP test");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let source_path = root.join("src/main.rs");
    fs::write(&source_path, "fn main() {\n    let x = 42;\n}\n").unwrap();
    let script = root.join("fake-dap.mjs");
    fs::write(&script, FAKE_DAP_SERVER).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // SAFETY: ignored tests are run explicitly by name in practice; the
    // fake-adapter tests set these before launching and remove them after.
    unsafe {
        std::env::set_var("FORGE_DEBUG_ADAPTER", &script);
        std::env::set_var("FAKE_SOURCE", &source_path);
    }

    let mut handle = DebugHandle::new();
    let launched = handle.launch(DebugLaunchConfig {
        program: root.join("target/debug/fake"),
        args: Vec::new(),
        cwd: root.clone(),
        stop_on_entry: true,
        env: vec![(
            "FAKE_SOURCE".to_owned(),
            source_path.to_string_lossy().into_owned(),
        )],
        breakpoints: vec![(source_path.clone(), vec![3])],
    });
    assert!(launched);

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut thread_id = 1u64;
    loop {
        match handle.try_recv_event() {
            Ok(DebugEvent::Stopped { thread_id: tid, .. }) => {
                thread_id = tid.unwrap_or(1);
            }
            Ok(DebugEvent::Frames { frames, variables }) => {
                assert!(
                    frames.iter().any(|frame| frame.name.contains("main")),
                    "expected main frame, got {frames:?}"
                );
                assert!(
                    variables.iter().any(|(name, value)| name == "x" && value == "42"),
                    "expected x=42 variable, got {variables:?}"
                );
                break;
            }
            Ok(DebugEvent::Error(message)) => panic!("fake DAP session errored: {message}"),
            _ => {}
        }
        if Instant::now() > deadline {
            handle.stop();
            panic!("timed out waiting for fake DAP frames");
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    assert!(handle.continue_thread(thread_id));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match handle.try_recv_event() {
            Ok(DebugEvent::Exited { .. }) | Ok(DebugEvent::Terminated) => break,
            Ok(DebugEvent::Error(message)) => panic!("fake DAP errored on continue: {message}"),
            _ => {}
        }
        if Instant::now() > deadline {
            handle.stop();
            panic!("timed out waiting for fake DAP exit");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // SAFETY: see set_var above.
    unsafe {
        std::env::remove_var("FORGE_DEBUG_ADAPTER");
        std::env::remove_var("FAKE_SOURCE");
    }
}

#[test]
#[ignore = "requires a DAP adapter (lldb-dap via Xcode CLT or codelldb) and builds a tiny Rust fixture"]
fn lldb_dap_launch_stop_and_continue_round_trip() {
    if resolve_adapter().is_err() {
        eprintln!("no debug adapter available; skipping live DAP test");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"forge-dap-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    let x = 42;\n    println!(\"{x}\");\n}\n",
    )
    .unwrap();
    let build = Command::new("cargo")
        .args(["build"])
        .current_dir(&root)
        .env("CARGO_TERM_COLOR", "never")
        .status()
        .unwrap();
    assert!(build.success(), "fixture cargo build failed");
    let program: PathBuf = root.join("target/debug/forge-dap-fixture");
    assert!(program.is_file(), "fixture binary missing at {program:?}");

    let mut handle = DebugHandle::new();
    let launched = handle.launch(DebugLaunchConfig {
        program: program.clone(),
        args: Vec::new(),
        cwd: root.clone(),
        stop_on_entry: true,
        env: Vec::new(),
        breakpoints: Vec::new(),
    });
    assert!(launched, "debug handle accepted no launch command");

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut thread_id: Option<u64> = None;
    loop {
        match handle.try_recv_event() {
            Ok(DebugEvent::Stopped { thread_id: tid, .. }) => {
                thread_id = tid;
            }
            Ok(DebugEvent::Frames { frames, .. }) => {
                assert!(
                    frames.iter().any(|frame| frame.name.contains("main")),
                    "expected a main frame, got {frames:?}"
                );
                break;
            }
            Ok(DebugEvent::Error(message)) => {
                panic!("debug session errored: {message}");
            }
            Ok(_) => {}
            Err(_) => {}
        }
        if Instant::now() > deadline {
            handle.stop();
            panic!("timed out waiting for stopped-at-entry frames");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(
        handle.continue_thread(thread_id.unwrap_or(1)),
        "continue command not accepted"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match handle.try_recv_event() {
            Ok(DebugEvent::Exited { .. }) | Ok(DebugEvent::Terminated) => break,
            Ok(DebugEvent::Error(message)) => panic!("debug session errored on continue: {message}"),
            _ => {}
        }
        if Instant::now() > deadline {
            handle.stop();
            panic!("timed out waiting for debuggee exit");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
