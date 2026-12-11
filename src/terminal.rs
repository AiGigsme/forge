use std::{
    io::{Read as _, Write as _},
    path::Path,
    sync::{Arc, Mutex, mpsc},
};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

#[derive(Debug)]
pub enum TerminalEvent {
    Output(String),
    Exited(String),
}

pub struct TerminalHandle {
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn std::io::Write + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    receiver: mpsc::Receiver<TerminalEvent>,
    running: bool,
    killed: Arc<Mutex<bool>>,
}

impl TerminalHandle {
    pub fn new() -> Self {
        let (_sender, receiver) = mpsc::channel();
        Self {
            master: None,
            writer: None,
            child: None,
            receiver,
            running: false,
            killed: Arc::new(Mutex::new(false)),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn try_recv(&self) -> Result<TerminalEvent, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn start(&mut self, cwd: &Path, cols: u16, rows: u16) -> Result<(), String> {
        if self.running {
            return Ok(());
        }
        let (sender, receiver) = mpsc::channel();
        self.receiver = receiver;
        let system = native_pty_system();
        let pair = system
            .openpty(PtySize {
                rows: rows.max(4),
                cols: cols.max(20),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("failed to open terminal: {error}"))?;
        let shell = default_shell();
        let mut command = CommandBuilder::new(&shell);
        command.cwd(cwd);
        command.env("TERM", "xterm-256color");
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| format!("failed to start {shell}: {error}"))?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| format!("failed to open terminal reader: {error}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| format!("failed to open terminal writer: {error}"))?;
        self.master = Some(pair.master);
        self.writer = Some(writer);
        self.child = Some(child);
        self.running = true;
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        let _ = sender.send(TerminalEvent::Exited("shell exited".to_owned()));
                        break;
                    }
                    Ok(count) => {
                        let text = strip_ansi(&String::from_utf8_lossy(&buffer[..count]));
                        if !text.is_empty() {
                            let _ = sender.send(TerminalEvent::Output(text));
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(TerminalEvent::Exited(format!("terminal read ended: {error}")));
                        break;
                    }
                }
            }
        });
        Ok(())
    }

    pub fn write_line(&mut self, line: &str) -> Result<(), String> {
        let Some(writer) = self.writer.as_mut() else {
            return Err("terminal is not running".to_owned());
        };
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush())
            .map_err(|error| format!("failed to write to terminal: {error}"))
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        let Some(writer) = self.writer.as_mut() else {
            return Err("terminal is not running".to_owned());
        };
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|error| format!("failed to write to terminal: {error}"))
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(master) = &self.master {
            let _ = master.resize(PtySize {
                rows: rows.max(4),
                cols: cols.max(20),
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }

    pub fn stop(&mut self) {
        self.running = false;
        if let Ok(mut killed) = self.killed.lock() {
            *killed = true;
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.writer = None;
        self.master = None;
    }
}

impl Drop for TerminalHandle {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn default_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL") {
        if !shell.trim().is_empty() {
            return shell;
        }
    }
    #[cfg(windows)]
    {
        "powershell.exe".to_owned()
    }
    #[cfg(not(windows))]
    {
        if std::path::Path::new("/bin/zsh").exists() {
            "/bin/zsh".to_owned()
        } else {
            "/bin/sh".to_owned()
        }
    }
}

pub fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            if character != '\r' {
                output.push(character);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                // CSI: consume until final byte 0x40..=0x7e.
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                // OSC: consume until BEL or ST (ESC \).
                let mut previous = '\0';
                for next in chars.by_ref() {
                    if next == '\u{7}' || (previous == '\u{1b}' && next == '\\') {
                        break;
                    }
                    previous = next;
                }
            }
            Some(_) | None => {
                // Two-character escape sequence: drop both bytes.
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_carriage_returns() {
        let input = "\u{1b}[1;31mred\u{1b}[0m plain\r\n\u{1b}]8;;https://example.com\u{7}link\u{1b}]8;;\u{7} done\n";
        assert_eq!(strip_ansi(input), "red plain\nlink done\n");
        assert_eq!(strip_ansi("plain\n"), "plain\n");
    }
}
