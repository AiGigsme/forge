use std::time::{Duration, Instant};

use forge::setup::{SetupEvent, SetupHandle};

#[test]
#[ignore = "requires a running Ollama server"]
fn setup_check_reports_ollama_models() {
    let host = std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned());
    let mut setup = SetupHandle::new();
    setup.submit_check(host, egui::Context::default());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(event) = setup.try_recv() {
            if let SetupEvent::Checks(checks) = event {
                assert!(checks.ollama_error.is_none(), "ollama error: {:?}", checks.ollama_error);
                assert!(!checks.models.is_empty());
                eprintln!("rust-analyzer: {:?}", checks.rust_analyzer);
                return;
            }
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for setup checks");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
