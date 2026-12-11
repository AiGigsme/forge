use std::time::{Duration, Instant};

use forge::{
    agent::{ActiveFileContext, AgentConfig, AgentEvent, AgentHandle},
    diagnostics::{DiagnosticStore, LspStatus},
    workspace::Workspace,
};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, PositionEncodingKind, Range};
use serde_json::json;

#[test]
#[ignore = "requires Ollama and the configured tool-capable model"]
fn ollama_agent_reads_shared_lsp_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("main.rs"), "fn main() {}\n").unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();
    let path = workspace.resolve(std::path::Path::new("main.rs")).unwrap();
    let diagnostics = DiagnosticStore::shared();
    {
        let mut store = diagnostics.write().unwrap();
        store.set_status(LspStatus::Running);
        store.note_document(path.clone(), 1, PositionEncodingKind::UTF16);
        store.publish(
            path,
            Some(1),
            PositionEncodingKind::UTF16,
            vec![Diagnostic {
                range: Range::new(Position::new(0, 0), Position::new(0, 1)),
                severity: Some(DiagnosticSeverity::ERROR),
                message: "FORGE_DEMO_DIAGNOSTIC".to_owned(),
                ..Default::default()
            }],
        );
    }

    let mut agent = AgentHandle::new().unwrap();
    let messages = vec![json!({
        "role": "user",
        "content": "Call get_diagnostics exactly once for main.rs. After receiving the tool result, briefly tell me the diagnostic message. Do not use any other tool."
    })];
    agent.submit(
        AgentConfig::default(),
        workspace,
        diagnostics,
        messages,
        None::<ActiveFileContext>,
        0,
        egui::Context::default(),
    );

    let deadline = Instant::now() + Duration::from_secs(180);
    let mut saw_diagnostic_tool = false;
    let mut finished = false;
    while !finished {
        if Instant::now() > deadline {
            panic!("timed out waiting for the Ollama diagnostics agent");
        }
        match agent.try_recv().map(|envelope| envelope.event) {
            Ok(AgentEvent::ToolFinished {
                name,
                success,
                output,
            }) if name == "get_diagnostics" => {
                assert!(success, "diagnostics tool failed: {output}");
                assert!(output.contains("FORGE_DEMO_DIAGNOSTIC"));
                assert!(output.contains("\"available\":true"));
                assert!(output.contains("\"pending\":false"));
                saw_diagnostic_tool = true;
            }
            Ok(AgentEvent::Finished { .. }) => finished = true,
            Ok(AgentEvent::Stopped { .. }) => panic!("agent stopped unexpectedly"),
            Ok(AgentEvent::Error(error)) => panic!("agent failed: {error}"),
            Ok(_) => {}
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                panic!("agent event channel disconnected")
            }
        }
    }
    assert!(saw_diagnostic_tool, "model did not call get_diagnostics");
}
