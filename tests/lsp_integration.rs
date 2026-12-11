use std::{
    fs,
    time::{Duration, Instant},
};

use egui::{TextBuffer as _, text::CharIndex};
use forge::{
    diagnostics::{DiagnosticStore, LspStatus, SeverityFilter, read_store},
    document::RopeBuffer,
    lsp::{LspEvent, LspHandle},
    text_position::char_to_position,
};
use ropey::Rope;

#[test]
#[ignore = "requires the rust-analyzer executable and may compile a temporary crate"]
fn rust_analyzer_navigation_completion_and_diagnostics_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"forge_lsp_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let source = "fn answer() -> u32 { 42 }\n\nfn main() {\n    let value = answer();\n    println!(\"{value}\");\n}\n";
    let path = root.join("src/main.rs");
    fs::write(&path, source).unwrap();

    let diagnostics = DiagnosticStore::shared();
    let context = egui::Context::default();
    let lsp = LspHandle::new(root, diagnostics.clone(), context);
    lsp.open_document(path.clone(), 1, source.to_owned());

    wait_until(&lsp, "initial diagnostics", Duration::from_secs(45), || {
        read_store(&diagnostics).published_version(&path) == Some(1)
    });
    assert!(read_store(&diagnostics).status().is_running());

    let rope = Rope::from_str(source);
    let cursor = source.rfind("answer").unwrap() + 1;
    let position = char_to_position(&rope, cursor, &lsp.position_encoding());
    let targets = wait_semantic_success(
        "definition",
        &lsp,
        || lsp.request_definition(1, path.clone(), rope.len_chars() as u64, position),
        |event| match event {
            LspEvent::Definition { result, .. } => Some(result),
            _ => None,
        },
    );
    assert!(!targets.is_empty());
    assert_eq!(targets[0].selection_range.start.line, 0);

    let hover = wait_semantic_success(
        "hover",
        &lsp,
        || lsp.request_hover(2, path.clone(), rope.len_chars() as u64, position),
        |event| match event {
            LspEvent::Hover { result, .. } => Some(result),
            _ => None,
        },
    );
    assert!(hover.is_some_and(|text| text.contains("answer")));

    let completions = wait_semantic_success(
        "completion",
        &lsp,
        || lsp.request_completion(3, path.clone(), rope.len_chars() as u64, position),
        |event| match event {
            LspEvent::Completion { result, .. } => Some(result),
            _ => None,
        },
    );
    assert!(completions.iter().any(|item| item.label.contains("answer")));

    let invalid = source.replace("let value = answer();", "let value = ;");
    let mut invalid_buffer = RopeBuffer::new(source);
    let call_start = source.find("let value = answer();").unwrap() + "let value = ".len();
    invalid_buffer.delete_char_range(CharIndex(call_start)..CharIndex(call_start + "answer();".len()));
    invalid_buffer.insert_text(";", CharIndex(call_start));
    assert_eq!(invalid_buffer.text(), invalid);
    let invalid_edits = invalid_buffer.take_lsp_edits();
    assert_eq!(invalid_edits.len(), 2);
    lsp.change_document(path.clone(), 2, invalid.clone(), invalid_edits);
    wait_until(&lsp, "error diagnostic", Duration::from_secs(30), || {
        let store = read_store(&diagnostics);
        store.published_version(&path) == Some(2)
            && !store.problems(Some(&path), SeverityFilter::Error, 20).is_empty()
    });

    let mut restore_buffer = RopeBuffer::new(&invalid);
    let semicolon = invalid.find("let value = ;").unwrap() + "let value = ".len();
    restore_buffer.delete_char_range(CharIndex(semicolon)..CharIndex(semicolon + 1));
    restore_buffer.insert_text("answer();", CharIndex(semicolon));
    assert_eq!(restore_buffer.text(), source);
    let restore_edits = restore_buffer.take_lsp_edits();
    lsp.change_document(path.clone(), 3, source.to_owned(), restore_edits);
    lsp.save_document(path.clone(), 3, source.to_owned(), Vec::new());
    wait_until(&lsp, "diagnostics clear", Duration::from_secs(30), || {
        let store = read_store(&diagnostics);
        store.published_version(&path) == Some(3)
            && store.problems(Some(&path), SeverityFilter::All, 20).is_empty()
    });
}

fn wait_semantic_success<T>(
    name: &str,
    lsp: &LspHandle,
    mut request: impl FnMut(),
    mut extract: impl FnMut(LspEvent) -> Option<Result<T, String>>,
) -> T {
    for attempt in 0..12 {
        request();
        let result = wait_for_event(name, lsp, &mut extract);
        match result {
            Err(error) if error == "content modified" && attempt < 11 => {
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(error) => panic!("{name} failed: {error}"),
            Ok(value) => return value,
        }
    }
    unreachable!("transient retry loop always returns or panics")
}

fn wait_for_event<T>(
    name: &str,
    lsp: &LspHandle,
    mut extract: impl FnMut(LspEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Ok(event) = lsp.try_recv() {
            if let LspEvent::Status(LspStatus::Failed(error)) = &event {
                panic!("rust-analyzer failed while waiting for {name}: {error}");
            }
            if matches!(event, LspEvent::Log(_) | LspEvent::Status(_)) {
                eprintln!("{event:?}");
            }
            if let Some(value) = extract(event) {
                return value;
            }
        } else if Instant::now() > deadline {
            panic!("timed out waiting for {name}");
        } else {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

fn wait_until(
    lsp: &LspHandle,
    name: &str,
    timeout: Duration,
    mut predicate: impl FnMut() -> bool,
) {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        while let Ok(event) = lsp.try_recv() {
            if matches!(event, LspEvent::Log(_) | LspEvent::Status(_) | LspEvent::DiagnosticsChanged(_)) {
                eprintln!("{event:?}");
            }
            if let LspEvent::Status(LspStatus::Failed(error)) = event {
                panic!("rust-analyzer failed while waiting for {name}: {error}");
            }
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for {name}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
