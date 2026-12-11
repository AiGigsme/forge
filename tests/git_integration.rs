use std::{path::Path, process::Command, process::Stdio};

use forge::git::{commit, diff, stage, status, unstage};

fn fixture_git(cwd: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "fixture git {args:?} failed");
}

#[test]
#[ignore = "requires the git executable; creates a temporary repository"]
fn git_panel_round_trip_in_temporary_repo() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fixture_git(root, &["init", "-q"]);
    fixture_git(root, &["config", "user.email", "forge@example.test"]);
    fixture_git(root, &["config", "user.name", "Forge Test"]);
    fixture_git(root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    fixture_git(root, &["add", "."]);
    fixture_git(root, &["commit", "-qm", "init"]);

    std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
    let snapshot = status(root).unwrap();
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].path, "a.txt");
    assert!(diff(root, "a.txt", false).unwrap().text.contains("+two"));

    stage(root, &["a.txt".to_owned()]).unwrap();
    assert_eq!(status(root).unwrap().staged_count(), 1);
    unstage(root, &["a.txt".to_owned()]).unwrap();
    let snapshot = status(root).unwrap();
    assert_eq!(snapshot.staged_count(), 0);
    assert_eq!(snapshot.unstaged_count(), 1);

    stage(root, &["a.txt".to_owned()]).unwrap();
    let output = commit(root, "second commit").unwrap();
    assert!(!output.is_empty());
    assert!(status(root).unwrap().entries.is_empty());
}
