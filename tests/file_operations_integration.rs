use std::fs;

use forge::{
    document::{Document, SaveFailure},
    drafts::DraftStore,
    workspace::Workspace,
};

#[test]
#[ignore = "exercises file operations, save-conflict and draft recovery against a temporary workspace"]
fn file_operations_external_change_and_drafts_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(directory.path()).unwrap();

    // Explorer file operations (user-initiated surface).
    let created = workspace.create_file("src/hello.rs").unwrap();
    fs::write(&created, "fn hello() {}\n").unwrap();
    let renamed = workspace
        .rename_path(&created, &directory.path().join("src/hi.rs"))
        .unwrap();
    assert!(!created.exists() && renamed.exists());

    // External-change safety: a disk edit after opening must not be
    // silently overwritten by a checked save.
    let mut document = Document::new(renamed.clone(), "fn hello() {}\n".to_owned()).unwrap();
    fs::write(&renamed, "external\n").unwrap();
    document.replace_all("buffer\n");
    assert_eq!(document.save_checked(), Err(SaveFailure::Conflict));
    assert_eq!(fs::read_to_string(&renamed).unwrap(), "external\n");
    document.reload_from_disk().unwrap();
    assert_eq!(document.buffer.text(), "external\n");

    // Drafts: autosaved buffer recoverable for the same workspace only.
    let store_root = directory.path().join("draft-store");
    let store = DraftStore::with_root(store_root);
    store
        .save(
            workspace.root(),
            &renamed,
            "src/hi.rs",
            "unsaved draft text",
        )
        .unwrap();
    let drafts = store.load_for_workspace(workspace.root());
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].relative_path, "src/hi.rs");
    assert_eq!(drafts[0].text, "unsaved draft text");
    store.delete(workspace.root(), &renamed).unwrap();
    assert!(store.load_for_workspace(workspace.root()).is_empty());

    workspace.delete_path(&renamed).unwrap();
    assert!(!renamed.exists());
}
