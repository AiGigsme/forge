use std::time::{Duration, Instant};

use forge::{
    agent::{ActiveFileContext, AgentConfig, AgentEvent, AgentHandle},
    command::{CommandHandle, CommandPolicy},
    diagnostics::DiagnosticStore,
    workspace::Workspace,
};
use serde_json::{Value, json};

#[test]
#[ignore = "requires Ollama and executes cargo check in a temporary failing crate"]
fn agent_receives_real_verification_after_approval() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"forge_agent_verify_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "compile_error!(\"FORGE_VERIFY_EXPECTED_FAILURE\");\n",
    )
    .unwrap();
    let workspace = Workspace::new(&root).unwrap();
    let diagnostics = DiagnosticStore::shared();
    let mut agent = AgentHandle::new().unwrap();
    let messages = vec![json!({
        "role": "user",
        "content": "Call request_command exactly once with program cargo, args [\"check\", \"--workspace\"], cwd ., and reason verify this crate. Do not use any other tool. After the editor sends the actual command result, briefly report whether compilation succeeded and name the error. Do not request another command."
    })];
    agent.submit(
        AgentConfig::default(),
        workspace.clone(),
        diagnostics.clone(),
        messages,
        None::<ActiveFileContext>,
        1,
        egui::Context::default(),
    );

    let request = loop {
        match next_agent_event(&agent, "command request") {
            AgentEvent::CommandRequested(request) => break request,
            AgentEvent::Error(error) => panic!("agent failed: {error}"),
            AgentEvent::Finished { .. } => panic!("agent finished without requesting verification"),
            _ => {}
        }
    };
    assert_eq!(request.command_line(), "cargo check --workspace");
    let conversation = loop {
        match next_agent_event(&agent, "agent pause") {
            AgentEvent::Finished { messages } => break messages,
            AgentEvent::Error(error) => panic!("agent failed: {error}"),
            _ => {}
        }
    };

    let mut commands = CommandHandle::new(CommandPolicy::default()).unwrap();
    commands
        .start(
            request,
            root,
            2,
            egui::Context::default(),
        )
        .unwrap();
    let output = loop {
        if let Ok(event) = commands.try_recv() {
            break event.result.unwrap();
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(!output.success());
    assert!(output.stderr.contains("FORGE_VERIFY_EXPECTED_FAILURE"));

    let mut resumed: Vec<Value> = conversation;
    resumed.push(json!({
        "role": "user",
        "content": format!("[Editor event] The user approved the requested command. Here is the actual result; report it and do not request another command:\n{}", output.to_json())
    }));
    agent.submit(
        AgentConfig::default(),
        workspace,
        diagnostics,
        resumed,
        None::<ActiveFileContext>,
        3,
        egui::Context::default(),
    );
    let mut response = String::new();
    loop {
        match next_agent_event(&agent, "verification response") {
            AgentEvent::Token(token) => response.push_str(&token),
            AgentEvent::Finished { .. } => break,
            AgentEvent::CommandRequested(_) => panic!("agent requested an unexpected second command"),
            AgentEvent::Error(error) => panic!("agent failed after verification: {error}"),
            _ => {}
        }
    }
    assert!(!response.trim().is_empty());
    assert!(
        response.to_ascii_lowercase().contains("fail")
            || response.contains("FORGE_VERIFY_EXPECTED_FAILURE")
    );
}

fn next_agent_event(agent: &AgentHandle, waiting_for: &str) -> AgentEvent {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Ok(envelope) = agent.try_recv() {
            return envelope.event;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for {waiting_for}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
