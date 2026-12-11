use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use forge::{
    diagnostics::{DiagnosticStore, LspStatus, SeverityFilter, read_store},
    document::RopeBuffer,
    lsp::{LspEvent, LspHandle, LspServerKind},
};

#[test]
#[ignore = "requires the pyright-langserver executable (brew install pyright / pip install pyright)"]
fn pyright_diagnostics_round_trip_in_temporary_workspace() {
    // Probe via the `pyright` CLI: `pyright-langserver` itself has no
    // --version flag (it requires --stdio and exits nonzero without it).
    let available = Command::new("pyright")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        eprintln!("pyright-langserver not found; skipping live Pyright round trip");
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::write(
        root.join("pyproject.toml"),
        "[project]\nname = \"forge-pyright-fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let broken = "x: int = \"text\"\n\ndef answer() -> int:\n    return 42\n\nprint(answer())\n";
    let path = root.join("main.py");
    fs::write(&path, broken).unwrap();

    let diagnostics = DiagnosticStore::shared();
    let lsp = LspHandle::new_with_trust(root, diagnostics.clone(), egui::Context::default(), true);
    assert_eq!(lsp.server_kind(), Some(LspServerKind::Pyright));
    lsp.open_document(path.clone(), 1, broken.to_owned());

    wait_until(&lsp, "initial Pyright diagnostics", Duration::from_secs(60), || {
        let store = read_store(&diagnostics);
        store.published_version(&path) == Some(1)
            && !store.problems(Some(&path), SeverityFilter::Error, 20).is_empty()
    });
    assert!(read_store(&diagnostics).status().is_running());

    let fixed = "x: int = 42\n\ndef answer() -> int:\n    return 42\n\nprint(answer())\n";
    let mut buffer = RopeBuffer::new(broken);
    buffer.replace_all(fixed);
    let edits = buffer.take_lsp_edits();
    lsp.change_document(path.clone(), 2, fixed.to_owned(), edits);

    wait_until(&lsp, "cleared Pyright diagnostics", Duration::from_secs(60), || {
        let store = read_store(&diagnostics);
        store.published_version(&path) == Some(2)
            && store.problems(Some(&path), SeverityFilter::All, 20).is_empty()
    });
}

#[test]
#[ignore = "requires typescript-language-server (npm install -g typescript-language-server typescript)"]
fn typescript_diagnostics_round_trip_in_temporary_workspace() {
    let available = Command::new("typescript-language-server")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        eprintln!("typescript-language-server not found; skipping live TS round trip");
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::write(
        root.join("package.json"),
        "{\"name\":\"forge-ts-fixture\",\"version\":\"0.1.0\"}\n",
    )
    .unwrap();
    // typescript-language-server needs a TypeScript installation reachable
    // from the workspace (real projects carry it as a devDependency);
    // symlink the global npm install into the fixture's node_modules.
    #[cfg(unix)]
    if let Ok(output) = Command::new("npm").args(["root", "-g"]).output() {
        let global_root = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let target = Path::new(&global_root).join("typescript");
        if target.exists() {
            fs::create_dir_all(root.join("node_modules")).unwrap();
            std::os::unix::fs::symlink(&target, root.join("node_modules/typescript")).unwrap();
        }
    }
    let broken = "const x: number = \"text\";\n\nexport function answer(): number {\n    return 42;\n}\n";
    let path = root.join("main.ts");
    fs::write(&path, broken).unwrap();

    let diagnostics = DiagnosticStore::shared();
    let lsp = LspHandle::new_with_trust(root, diagnostics.clone(), egui::Context::default(), true);
    assert_eq!(lsp.server_kind(), Some(LspServerKind::TypeScript));
    lsp.open_document(path.clone(), 1, broken.to_owned());

    // typescript-language-server omits the diagnostics version field, so
    // key off the published problems themselves rather than a version.
    wait_until(&lsp, "initial TS diagnostics", Duration::from_secs(60), || {
        let store = read_store(&diagnostics);
        !store.problems(Some(&path), SeverityFilter::Error, 20).is_empty()
    });
    assert!(read_store(&diagnostics).status().is_running());

    let fixed = "const x: number = 42;\n\nexport function answer(): number {\n    return 42;\n}\n";
    let mut buffer = RopeBuffer::new(broken);
    buffer.replace_all(fixed);
    let edits = buffer.take_lsp_edits();
    lsp.change_document(path.clone(), 2, fixed.to_owned(), edits);

    // Cleared = no remaining errors. (An unused-variable Hint for `x`
    // legitimately remains and is not an error.)
    wait_until(&lsp, "cleared TS diagnostics", Duration::from_secs(60), || {
        let store = read_store(&diagnostics);
        store.problems(Some(&path), SeverityFilter::Error, 20).is_empty()
    });
}

#[test]
#[ignore = "requires rust-analyzer and pyright-langserver; mixed Rust+Python workspace (multi-server, 0.25)"]
fn mixed_rust_and_python_workspace_runs_both_servers() {
    let probe = |program: &str| {
        Command::new(program)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    if !probe("rust-analyzer") || !probe("pyright") {
        eprintln!("rust-analyzer and/or pyright missing; skipping mixed-workspace live test");
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"forge-mixed-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("pyproject.toml"),
        "[project]\nname = \"forge-mixed-fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let rust_path = root.join("src/main.rs");
    let rust_source = "fn main( { broken }\n";
    fs::write(&rust_path, rust_source).unwrap();
    let py_path = root.join("main.py");
    let py_source = "x: int = \"text\"\n";
    fs::write(&py_path, py_source).unwrap();

    let diagnostics = DiagnosticStore::shared();
    let lsp =
        LspHandle::new_with_trust(root, diagnostics.clone(), egui::Context::default(), true);
    let kinds = lsp.server_kinds();
    assert!(
        kinds.contains(&LspServerKind::RustAnalyzer) && kinds.contains(&LspServerKind::Pyright),
        "expected both servers running, got {kinds:?}"
    );
    lsp.open_document(rust_path.clone(), 1, rust_source.to_owned());
    lsp.open_document(py_path.clone(), 1, py_source.to_owned());

    wait_until(
        &lsp,
        "rust diagnostics in mixed workspace",
        Duration::from_secs(120),
        || {
            let store = read_store(&diagnostics);
            store.published_version(&rust_path) == Some(1)
                && !store
                    .problems(Some(&rust_path), SeverityFilter::Error, 20)
                    .is_empty()
        },
    );
    wait_until(&lsp, "pyright diagnostics in mixed workspace", Duration::from_secs(60), || {
        let store = read_store(&diagnostics);
        !store
            .problems(Some(&py_path), SeverityFilter::Error, 20)
            .is_empty()
    });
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
            if matches!(
                event,
                LspEvent::Log(_) | LspEvent::Status(_) | LspEvent::DiagnosticsChanged(_)
            ) {
                eprintln!("{event:?}");
            }
            if let LspEvent::Status(LspStatus::Failed(error)) = event {
                panic!("language server failed while waiting for {name}: {error}");
            }
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for {name}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
