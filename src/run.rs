//! User-run configurations (Forge 0.20, P0 #7).
//!
//! A run configuration is a named program + args + env + working
//! directory that the *user* launches from the Run panel. This is
//! deliberately separate from agent verification: the agent still has no
//! shell and `request_command` still only stages `cargo check`/`cargo
//! test` through the approval flow. Running a configuration executes code
//! from the workspace (like the integrated terminal), streams its output
//! through a PTY, and is therefore gated on workspace trust in the app —
//! configs themselves are stored in app-data (never in the repo), so a
//! cloned repository cannot smuggle in a run configuration.

use std::{
    collections::HashMap,
    io::Read as _,
    path::{Path, PathBuf},
    sync::mpsc,
};

use directories::ProjectDirs;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};

use crate::{terminal::strip_ansi, trust::write_owner_only};

const MAX_NAME_CHARS: usize = 64;
const MAX_PROGRAM_CHARS: usize = 512;
const MAX_ARGS: usize = 64;
const MAX_ARG_CHARS: usize = 4096;
const MAX_ENV_VARS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunConfig {
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub cwd: String,
}

impl RunConfig {
    pub fn cargo_run() -> Self {
        Self {
            name: "Cargo Run".to_owned(),
            program: "cargo".to_owned(),
            args: vec!["run".to_owned()],
            env: Vec::new(),
            cwd: String::new(),
        }
    }

    pub fn python_script() -> Self {
        Self {
            name: "Python Script".to_owned(),
            program: "python3".to_owned(),
            args: vec!["main.py".to_owned()],
            env: Vec::new(),
            cwd: String::new(),
        }
    }

    pub fn node_script() -> Self {
        Self {
            name: "Node Script".to_owned(),
            program: "node".to_owned(),
            args: vec!["index.js".to_owned()],
            env: Vec::new(),
            cwd: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedRun {
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Absolute, canonical, workspace-contained working directory.
    pub cwd: PathBuf,
}

/// Shell-like tokenizer for the args field: whitespace separates, single
/// and double quotes group, backslash escapes the next char inside double
/// quotes / unquoted (literal inside single quotes).
pub fn parse_args(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = input.chars().peekable();
    #[derive(PartialEq)]
    enum Mode {
        Unquoted,
        Single,
        Double,
    }
    let mut mode = Mode::Unquoted;
    while let Some(character) = chars.next() {
        match mode {
            Mode::Single => {
                if character == '\'' {
                    mode = Mode::Unquoted;
                } else {
                    current.push(character);
                }
            }
            Mode::Double => match character {
                '"' => mode = Mode::Unquoted,
                '\\' => match chars.next() {
                    Some(next) => current.push(next),
                    None => current.push('\\'),
                },
                _ => current.push(character),
            },
            Mode::Unquoted => match character {
                '\'' => {
                    mode = Mode::Single;
                    started = true;
                }
                '"' => {
                    mode = Mode::Double;
                    started = true;
                }
                '\\' => {
                    started = true;
                    match chars.next() {
                        Some(next) => current.push(next),
                        None => return Err("trailing backslash in arguments".to_owned()),
                    }
                }
                character if character.is_whitespace() => {
                    if started {
                        args.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                _ => {
                    started = true;
                    current.push(character);
                }
            },
        }
    }
    if mode != Mode::Unquoted {
        return Err("unterminated quote in arguments".to_owned());
    }
    if started {
        args.push(current);
    }
    Ok(args)
}

/// Render args back into a single editable string (inverse of
/// `parse_args` for ordinary values).
pub fn format_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .chars()
                    .all(|c| !c.is_whitespace() && c != '"' && c != '\'' && c != '\\')
            {
                arg.clone()
            } else {
                let mut escaped = String::with_capacity(arg.len());
                for c in arg.chars() {
                    match c {
                        '"' => escaped.push_str("\\\""),
                        '\\' => escaped.push_str("\\\\"),
                        other => escaped.push(other),
                    }
                }
                format!("\"{escaped}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse the env textarea: one `KEY=value` per line; blanks and `#`
/// comments ignored. Duplicate keys are an error (ambiguous config).
pub fn parse_env(input: &str) -> Result<Vec<(String, String)>, String> {
    let mut env: Vec<(String, String)> = Vec::new();
    for line in input.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("env line must be KEY=value: {line}"));
        };
        let key = key.trim();
        validate_env_key(key)?;
        if env.iter().any(|(existing, _)| existing == key) {
            return Err(format!("duplicate env variable: {key}"));
        }
        env.push((key.to_owned(), value.trim().to_owned()));
    }
    Ok(env)
}

pub fn format_env(env: &[(String, String)]) -> String {
    env.iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn validate_env_key(key: &str) -> Result<(), String> {
    let valid = !key.is_empty()
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(format!("invalid env variable name: {key}"))
    }
}

/// Validate a configuration against a workspace root and resolve its
/// working directory. Execution itself needs no further checks: the
/// program/args go to `execvp`-style spawning (no shell), and the app
/// additionally requires workspace trust before starting.
pub fn validate_config(
    config: &RunConfig,
    workspace_root: &Path,
) -> Result<ResolvedRun, String> {
    let name = config.name.trim();
    if name.is_empty() {
        return Err("configuration needs a name".to_owned());
    }
    if name.chars().count() > MAX_NAME_CHARS || name.chars().any(|c| c.is_control()) {
        return Err(format!(
            "configuration name must be 1–{MAX_NAME_CHARS} printable characters"
        ));
    }
    let program = config.program.trim();
    if program.is_empty() {
        return Err("configuration needs a program (e.g. cargo, python3, node)".to_owned());
    }
    if program.chars().count() > MAX_PROGRAM_CHARS
        || program.contains('\0')
        || program.starts_with('-')
    {
        return Err(format!("invalid program: {program}"));
    }
    if config.args.len() > MAX_ARGS {
        return Err(format!("too many arguments (max {MAX_ARGS})"));
    }
    for arg in &config.args {
        if arg.chars().count() > MAX_ARG_CHARS || arg.contains('\0') {
            return Err("an argument is too long or contains NUL".to_owned());
        }
    }
    if config.env.len() > MAX_ENV_VARS {
        return Err(format!("too many env variables (max {MAX_ENV_VARS})"));
    }
    for (key, value) in &config.env {
        validate_env_key(key)?;
        if value.contains('\0') {
            return Err(format!("env value for {key} contains NUL"));
        }
    }
    let root = workspace_root
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace: {error}"))?;
    let cwd_text = config.cwd.trim();
    let cwd = if cwd_text.is_empty() || cwd_text == "." {
        root.clone()
    } else {
        let candidate = root.join(cwd_text);
        let resolved = candidate
            .canonicalize()
            .map_err(|error| format!("working directory {cwd_text} does not exist: {error}"))?;
        if !resolved.starts_with(&root) {
            return Err("working directory escapes the workspace".to_owned());
        }
        if !resolved.is_dir() {
            return Err(format!("working directory is not a folder: {cwd_text}"));
        }
        resolved
    };
    Ok(ResolvedRun {
        name: name.to_owned(),
        program: program.to_owned(),
        args: config.args.clone(),
        env: config.env.clone(),
        cwd,
    })
}

// ---------------------------------------------------------------------------
// Per-workspace persistence (app-data only, never inside the repo).

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RunConfigFile {
    #[serde(default)]
    workspaces: HashMap<String, Vec<RunConfig>>,
}

#[derive(Clone, Debug)]
pub struct RunConfigStore {
    file: PathBuf,
}

impl RunConfigStore {
    pub fn new() -> Self {
        let file = std::env::var_os("FORGE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                ProjectDirs::from("dev", "Forge", "Forge")
                    .map(|directories| directories.data_local_dir().to_path_buf())
            })
            .unwrap_or_else(|| PathBuf::from(".forge"))
            .join("run_configs.json");
        Self { file }
    }

    pub fn with_file(file: PathBuf) -> Self {
        Self { file }
    }

    fn load_file(&self) -> RunConfigFile {
        let Ok(text) = std::fs::read_to_string(&self.file) else {
            return RunConfigFile::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn load(&self, workspace: &Path) -> Vec<RunConfig> {
        let key = canonical_string(workspace);
        self.load_file().workspaces.get(&key).cloned().unwrap_or_default()
    }

    pub fn save(&self, workspace: &Path, configs: &[RunConfig]) -> Result<(), String> {
        let mut file = self.load_file();
        let key = canonical_string(workspace);
        if configs.is_empty() {
            file.workspaces.remove(&key);
        } else {
            file.workspaces.insert(key, configs.to_vec());
        }
        let rendered = serde_json::to_string_pretty(&file)
            .map_err(|error| format!("failed to encode run configurations: {error}"))?;
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create run config directory: {error}"))?;
        }
        write_owner_only(&self.file, &rendered)
    }
}

impl Default for RunConfigStore {
    fn default() -> Self {
        Self::new()
    }
}

fn canonical_string(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

// ---------------------------------------------------------------------------
// PTY runner (user-run only; see module docs).

#[derive(Debug)]
pub enum RunEvent {
    Output(String),
    Exited,
}

pub struct RunHandle {
    _master: Option<Box<dyn MasterPty + Send>>,
    _writer: Option<Box<dyn std::io::Write + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    receiver: mpsc::Receiver<RunEvent>,
    running: bool,
    exit_status: Option<u32>,
}

const HOST_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TEMP",
    "TMP",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "SDKROOT",
    "DEVELOPER_DIR",
    "SSH_AUTH_SOCK",
    "VIRTUAL_ENV",
];

impl RunHandle {
    pub fn new() -> Self {
        let (_sender, receiver) = mpsc::channel();
        Self {
            _master: None,
            _writer: None,
            child: None,
            receiver,
            running: false,
            exit_status: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn try_recv(&self) -> Result<RunEvent, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    /// Non-blocking exit-code poll. Once Some, the process is finished and
    /// `is_running` flips to false.
    pub fn poll_exit_status(&mut self) -> Option<u32> {
        if let Some(code) = self.exit_status {
            return Some(code);
        }
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.exit_code();
                self.exit_status = Some(code);
                self.running = false;
                Some(code)
            }
            _ => None,
        }
    }

    pub fn start(
        &mut self,
        resolved: &ResolvedRun,
        cols: u16,
        rows: u16,
    ) -> Result<(), String> {
        if self.running {
            return Err("a run configuration is already running".to_owned());
        }
        let (sender, receiver) = mpsc::channel();
        self.receiver = receiver;
        self.exit_status = None;
        let system = native_pty_system();
        let pair = system
            .openpty(PtySize {
                rows: rows.max(4),
                cols: cols.max(20),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("failed to open PTY: {error}"))?;
        let mut command = CommandBuilder::new(&resolved.program);
        command.args(&resolved.args);
        command.cwd(&resolved.cwd);
        command.env_clear();
        command.env("TERM", "xterm-256color");
        for key in HOST_ENV_KEYS {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        for (key, value) in &resolved.env {
            command.env(key, value);
        }
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| {
                format!(
                    "failed to start `{}`: {error} (is it installed and on PATH?)",
                    resolved.program
                )
            })?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| format!("failed to open run output reader: {error}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| format!("failed to open run input writer: {error}"))?;
        self._master = Some(pair.master);
        self._writer = Some(writer);
        self.child = Some(child);
        self.running = true;
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let text = strip_ansi(&String::from_utf8_lossy(&buffer[..count]));
                        if !text.is_empty() {
                            let _ = sender.send(RunEvent::Output(text));
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = sender.send(RunEvent::Exited);
        });
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(master) = &self._master {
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
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self._writer = None;
        self._master = None;
    }
}

impl Default for RunHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_handles_quotes_and_escapes() {
        assert_eq!(parse_args("").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_args("run --release").unwrap(),
            vec!["run".to_owned(), "--release".to_owned()]
        );
        assert_eq!(
            parse_args("--name \"two words\" 'single quoted'").unwrap(),
            vec![
                "--name".to_owned(),
                "two words".to_owned(),
                "single quoted".to_owned()
            ]
        );
        assert_eq!(
            parse_args(r"a\ b").unwrap(),
            vec!["a b".to_owned()]
        );
        assert_eq!(parse_args("''").unwrap(), vec![String::new()]);
        assert!(parse_args("\"unterminated").is_err());
        assert!(parse_args("'unterminated").is_err());
        assert!(parse_args("trailing\\").is_err());
    }

    #[test]
    fn format_args_round_trips_through_parse_args() {
        let args = vec![
            "plain".to_owned(),
            "two words".to_owned(),
            "with\"quote".to_owned(),
            "back\\slash".to_owned(),
            String::new(),
        ];
        let rendered = format_args(&args);
        assert_eq!(parse_args(&rendered).unwrap(), args);
    }

    #[test]
    fn parse_env_validates_keys_and_duplicates() {
        let env = parse_env("FOO=bar\n# comment\n\nEMPTY=\nSPACED = value ").unwrap();
        assert_eq!(
            env,
            vec![
                ("FOO".to_owned(), "bar".to_owned()),
                ("EMPTY".to_owned(), String::new()),
                ("SPACED".to_owned(), "value".to_owned()),
            ]
        );
        assert_eq!(parse_env("NOEQUALS").unwrap_err().contains("KEY=value"), true);
        assert!(parse_env("1BAD=x").is_err());
        assert!(parse_env("BAD-KEY=x").is_err());
        assert!(parse_env("A=1\nA=2").is_err());
        assert_eq!(format_env(&env), "FOO=bar\nEMPTY=\nSPACED=value");
    }

    #[test]
    fn validate_config_resolves_cwd_and_rejects_escapes() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();

        let resolved = validate_config(&RunConfig::cargo_run(), &root).unwrap();
        assert_eq!(resolved.cwd, root);
        assert_eq!(resolved.args, vec!["run".to_owned()]);

        let mut subdir = RunConfig::cargo_run();
        subdir.cwd = "sub".to_owned();
        assert_eq!(validate_config(&subdir, &root).unwrap().cwd, root.join("sub"));

        let mut escape = RunConfig::cargo_run();
        escape.cwd = "../outside".to_owned();
        assert!(validate_config(&escape, &root).is_err());

        let mut missing = RunConfig::cargo_run();
        missing.cwd = "nope".to_owned();
        assert!(validate_config(&missing, &root).is_err());

        let mut unnamed = RunConfig::cargo_run();
        unnamed.name = "  ".to_owned();
        assert!(validate_config(&unnamed, &root).is_err());

        let mut no_program = RunConfig::cargo_run();
        no_program.program = String::new();
        assert!(validate_config(&no_program, &root).is_err());

        let mut bad_env = RunConfig::cargo_run();
        bad_env.env = vec![("1BAD".to_owned(), "x".to_owned())];
        assert!(validate_config(&bad_env, &root).is_err());
    }

    #[test]
    fn store_round_trips_per_workspace_and_tolerates_corruption() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("run_configs.json");
        let store = RunConfigStore::with_file(file.clone());
        let ws_a = directory.path().join("a");
        let ws_b = directory.path().join("b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        assert!(store.load(&ws_a).is_empty());
        store.save(&ws_a, &[RunConfig::cargo_run()]).unwrap();
        store.save(&ws_b, &[RunConfig::python_script()]).unwrap();
        assert_eq!(store.load(&ws_a), vec![RunConfig::cargo_run()]);
        assert_eq!(store.load(&ws_b), vec![RunConfig::python_script()]);

        store.save(&ws_a, &[]).unwrap();
        assert!(store.load(&ws_a).is_empty());
        assert_eq!(store.load(&ws_b).len(), 1);

        std::fs::write(&file, "{broken").unwrap();
        assert!(store.load(&ws_b).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn store_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("run_configs.json");
        let store = RunConfigStore::with_file(file.clone());
        let workspace = directory.path().canonicalize().unwrap();
        store.save(&workspace, &[RunConfig::cargo_run()]).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
