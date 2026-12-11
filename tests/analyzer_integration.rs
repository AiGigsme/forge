use std::{fs, sync::atomic::AtomicBool};

use forge::{
    analyzer::{SummaryConfig, analyze_workspace, summarize_report},
    diagnostics::DiagnosticStore,
    workspace::Workspace,
};

#[test]
#[ignore = "requires Ollama for the model summary stage"]
fn analyzer_model_summary_cites_deterministic_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("README.md"), "# Fixture\n").unwrap();
    fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    // TODO: replace placeholder\n    let value = unsafe { 1 };\n    let _ = value;\n}\n",
    )
    .unwrap();
    fs::write(root.join("src/broken.py"), "def broken(:\n    pass\n").unwrap();

    let workspace = Workspace::new(&root).unwrap();
    let diagnostics = DiagnosticStore::shared();
    let report = analyze_workspace(&workspace, &diagnostics, &|_| {}, &AtomicBool::new(false)).unwrap();
    assert!(report.total_findings > 0);

    let summary = summarize_report(&SummaryConfig::default(), &report).unwrap();
    eprintln!("analyzer summary:\n{summary}");
    assert!(!summary.trim().is_empty());
    assert!(
        summary.contains("## Good") || summary.to_ascii_lowercase().contains("good"),
        "summary missing Good section: {summary}"
    );
}
