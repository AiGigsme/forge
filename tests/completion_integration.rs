use std::time::{Duration, Instant};

use forge::completion::{CompletionConfig, CompletionHandle, CompletionRequest};

#[test]
#[ignore = "requires Ollama and a code completion model"]
fn ollama_completion_returns_code_for_cursor() {
    let model = std::env::var("FORGE_COMPLETION_MODEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "qwen3-coder:30b".to_owned());
    let host = std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned());
    let mut completion = CompletionHandle::new().unwrap();
    let prefix = "fn add(a: i32, b: i32) -> i32 {\n    a + ";
    completion.submit(
        CompletionConfig { host, model },
        CompletionRequest {
            id: 1,
            path: "src/main.rs".into(),
            revision: 1,
            cursor: prefix.chars().count(),
            prefix: prefix.to_owned(),
            suffix: "\n}\n".to_owned(),
        },
        egui::Context::default(),
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Ok(event) = completion.try_recv() {
            let text = event.result.expect("completion should succeed");
            eprintln!("completion latency {} ms: {text:?}", event.latency_ms);
            assert!(text.contains('b'), "unexpected completion: {text}");
            return;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for completion");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
