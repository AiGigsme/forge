use std::fs;

use forge::{retrieval::search_codebase_with_store, workspace::Workspace};

#[test]
#[ignore = "requires Ollama embeddings and builds a temporary local index"]
fn hybrid_retrieval_ranks_session_validation_first() {
    let directory = tempfile::tempdir().unwrap();
    let store_directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("src/auth.rs"),
        "pub fn verify_session_token(token: &str) -> bool {\n    token == \"secret-token\"\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/billing.rs"),
        "pub fn charge_card(customer: &str, cents: u64) -> bool {\n    cents > 0 && !customer.is_empty()\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/cache.rs"),
        "pub fn cached_value(key: &str) -> Option<String> {\n    if key == \"warm\" { Some(\"value\".to_owned()) } else { None }\n}\n",
    )
    .unwrap();

    let workspace = Workspace::new(&root).unwrap();
    let outcome = search_codebase_with_store(
        &workspace,
        "where is a user session token validated before access is granted?",
        3,
        store_directory.path(),
    )
    .unwrap();
    assert!(outcome.indexed_files >= 3);
    assert!(!outcome.results.is_empty());
    eprintln!(
        "top retrieval result: {} score {}",
        outcome.results[0].chunk.relative_path, outcome.results[0].score
    );
    assert_eq!(outcome.results[0].chunk.relative_path, "src/auth.rs");

    // A second call reuses the persisted index and returns the same top hit.
    let again = search_codebase_with_store(
        &workspace,
        "validate the login session credential",
        3,
        store_directory.path(),
    )
    .unwrap();
    assert_eq!(again.results[0].chunk.relative_path, "src/auth.rs");
}
