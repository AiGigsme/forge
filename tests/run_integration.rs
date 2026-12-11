use std::time::{Duration, Instant};

use forge::run::{ResolvedRun, RunEvent, RunHandle};

#[test]
#[ignore = "spawns a process in a PTY (echo) in a temporary workspace"]
fn run_handle_streams_output_and_reports_exit_code() {
    let directory = tempfile::tempdir().unwrap();
    let resolved = ResolvedRun {
        name: "Echo".to_owned(),
        program: "echo".to_owned(),
        args: vec!["hello-run".to_owned()],
        env: Vec::new(),
        cwd: directory.path().canonicalize().unwrap(),
    };
    let mut handle = RunHandle::new();
    handle.start(&resolved, 100, 24).unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut output = String::new();
    loop {
        match handle.try_recv() {
            Ok(RunEvent::Output(text)) => output.push_str(&text),
            Ok(RunEvent::Exited) => {}
            Err(_) => {}
        }
        if let Some(code) = handle.poll_exit_status() {
            // Drain any final output that raced the exit poll.
            std::thread::sleep(Duration::from_millis(50));
            while let Ok(RunEvent::Output(text)) = handle.try_recv() {
                output.push_str(&text);
            }
            assert_eq!(code, 0, "echo should exit 0; output: {output:?}");
            assert!(
                output.contains("hello-run"),
                "expected PTY output to contain hello-run, saw: {output:?}"
            );
            return;
        }
        if Instant::now() >= deadline {
            handle.stop();
            panic!("timed out waiting for echo run; saw: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
