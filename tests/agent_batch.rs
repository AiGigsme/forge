use std::{fs, time::{Duration, Instant}};

use forge::{
    agent::{ActiveFileContext, AgentConfig, AgentEvent, AgentHandle},
    batch::apply_batch,
    checkpoint::CheckpointStore,
    diagnostics::DiagnosticStore,
    workspace::Workspace,
};
use serde_json::json;

#[test]
#[ignore = "requires Ollama and applies/restores a temporary two-file batch"]
fn model_batch_applies_and_restores_with_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    fs::write(workspace.root().join("a.txt"), "old a\n").unwrap();
    fs::write(workspace.root().join("b.txt"), "old b\n").unwrap();
    let mut agent = AgentHandle::new().unwrap();
    agent.submit(
        AgentConfig::default(),
        workspace.clone(),
        DiagnosticStore::shared(),
        vec![json!({
            "role": "user",
            "content": "Inspect a.txt and b.txt with read_file if needed. Then finish by calling propose_batch exactly once with two edits: in a.txt replace old a with new a, and in b.txt replace old b with new b. Use exact old_string values. Do not use propose_edit or request_command, and do not merely describe the edits."
        })],
        None::<ActiveFileContext>,
        4,
        egui::Context::default(),
    );

    let batch = loop {
        match next_agent_event(&agent) {
            AgentEvent::BatchProposed(batch) => break batch,
            AgentEvent::Error(error) => panic!("agent failed: {error}"),
            AgentEvent::Finished { .. } => panic!("agent finished without a batch"),
            _ => {}
        }
    };
    assert_eq!(batch.file_count(), 2);
    assert_eq!(fs::read_to_string(workspace.root().join("a.txt")).unwrap(), "old a\n");
    assert_eq!(fs::read_to_string(workspace.root().join("b.txt")).unwrap(), "old b\n");

    apply_batch(&mut workspace.clone(), &batch).unwrap();
    assert_eq!(fs::read_to_string(workspace.root().join("a.txt")).unwrap(), "new a\n");
    assert_eq!(fs::read_to_string(workspace.root().join("b.txt")).unwrap(), "new b\n");

    let store = CheckpointStore::with_root(directory.path().join("checkpoints"));
    let saved = store.capture(&workspace, &batch).unwrap();
    let restore = store.restore_batch(&workspace, &saved.id, 5).unwrap();
    apply_batch(&mut workspace.clone(), &restore).unwrap();
    assert_eq!(fs::read_to_string(workspace.root().join("a.txt")).unwrap(), "old a\n");
    assert_eq!(fs::read_to_string(workspace.root().join("b.txt")).unwrap(), "old b\n");
}

fn next_agent_event(agent: &AgentHandle) -> AgentEvent {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Ok(envelope) = agent.try_recv() {
            eprintln!("{:?}", envelope.event);
            return envelope.event;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for model batch");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
