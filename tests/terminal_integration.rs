use std::time::{Duration, Instant};

use forge::terminal::{TerminalEvent, TerminalHandle};

#[test]
#[ignore = "spawns the user's shell in a PTY"]
fn terminal_echoes_command_output() {
    let directory = tempfile::tempdir().unwrap();
    let mut terminal = TerminalHandle::new();
    terminal.start(directory.path(), 100, 24).unwrap();
    terminal.write_line("echo forge-terminal-ok").unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut output = String::new();
    while Instant::now() < deadline {
        if let Ok(event) = terminal.try_recv() {
            match event {
                TerminalEvent::Output(text) => {
                    output.push_str(&text);
                    if output.contains("forge-terminal-ok") {
                        terminal.stop();
                        return;
                    }
                }
                TerminalEvent::Exited(message) => panic!("terminal exited early: {message}"),
            }
        } else {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    terminal.stop();
    panic!("timed out waiting for terminal echo; saw: {output:?}");
}
