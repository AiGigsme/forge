use std::time::{Duration, Instant};

use forge::agent::ModelCatalogHandle;

#[test]
#[ignore = "requires a running Ollama server with at least one local model"]
fn ollama_catalog_lists_local_models() {
    let host = std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned());
    let mut handle = ModelCatalogHandle::new();
    handle.submit(host, egui::Context::default());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(event) = handle.try_recv() {
            let models = event.result.expect("model catalog fetch should succeed");
            assert!(!models.is_empty(), "Ollama returned no local models");
            assert!(models.iter().all(|model| !model.name.is_empty()));
            eprintln!("{} local model(s); first: {}", models.len(), models[0].name);
            return;
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for Ollama model catalog");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
