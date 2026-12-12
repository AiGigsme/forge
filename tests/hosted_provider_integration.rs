use std::{fs, time::{Duration, Instant}};

use forge::{
    agent::{AgentConfig, AgentEvent, AgentHandle, ProviderKind, resolve_api_key},
    diagnostics::DiagnosticStore,
    workspace::Workspace,
};

#[test]
#[ignore = "requires a hosted API key in FORGE_API_KEY/OPENAI_API_KEY (and network); override endpoint/model with FORGE_API_BASE_URL/FORGE_HOSTED_MODEL"]
fn hosted_agent_lists_files_via_openai_compatible_api() {
    let api_key = resolve_api_key();
    if api_key.is_empty() {
        eprintln!("no FORGE_API_KEY/OPENAI_API_KEY in environment; skipping live hosted test");
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::write(root.join("notes.txt"), "hello\n").unwrap();
    let workspace = Workspace::new(&root).unwrap();

    let config = AgentConfig {
        host: std::env::var("FORGE_API_BASE_URL")
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_owned()),
        model: std::env::var("FORGE_HOSTED_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_owned()),
        provider: ProviderKind::OpenAiCompatible,
        api_key,
        mcp_servers: Vec::new(),
    };
    let mut agent = AgentHandle::new().unwrap();
    let messages = vec![serde_json::json!({
        "role": "user",
        "content": "Use the list_files tool to list the files in this workspace, then reply with exactly the file names you saw."
    })];
    agent.submit(
        config,
        workspace,
        DiagnosticStore::shared(),
        messages,
        None,
        1,
        egui::Context::default(),
    );

    let deadline = Instant::now() + Duration::from_secs(180);
    let mut transcript = String::new();
    loop {
        if let Ok(envelope) = agent.try_recv() {
            match envelope.event {
                AgentEvent::Token(text) => transcript.push_str(&text),
                AgentEvent::ToolFinished { output, .. } => transcript.push_str(&output),
                AgentEvent::Finished { .. } => {
                    assert!(
                        transcript.contains("notes.txt"),
                        "hosted agent never reported the planted file; transcript: {transcript:?}"
                    );
                    return;
                }
                AgentEvent::Error(error) => {
                    panic!("hosted agent errored (check base URL/model/key): {error}")
                }
                _ => {}
            }
        }
        if Instant::now() > deadline {
            agent.stop();
            panic!("timed out waiting for hosted agent; transcript: {transcript:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
