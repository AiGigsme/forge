use std::{fs, time::Duration};

use forge::command::{
    CommandEvent, CommandHandle, CommandOutcome, CommandPolicy, CommandRequest,
};

#[test]
#[ignore = "runs constrained cargo commands in a temporary fixture"]
fn cargo_check_test_and_compiler_failure_return_real_results() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    create_crate(&root, false);
    fs::write(
        root.join("src/lib.rs"),
        "pub fn answer() -> u32 { 42 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn answer_works() { assert_eq!(super::answer(), 42); }\n}\n",
    )
    .unwrap();
    let mut commands = CommandHandle::new(CommandPolicy::default()).unwrap();

    commands
        .start(
            CommandRequest::cargo_check(&root),
            root.clone(),
            7,
            egui::Context::default(),
        )
        .unwrap();
    let check = wait_for_generation(&commands, 7).unwrap();
    assert!(check.success(), "{}", check.display_text());

    commands
        .start(
            CommandRequest::cargo_test(&root),
            root.clone(),
            8,
            egui::Context::default(),
        )
        .unwrap();
    let test = wait_for_generation(&commands, 8).unwrap();
    assert!(test.success(), "{}", test.display_text());

    fs::write(root.join("src/lib.rs"), "compile_error!(\"FORGE_EXPECTED_FAILURE\");\n").unwrap();
    commands
        .start(
            CommandRequest::cargo_check(&root),
            root,
            9,
            egui::Context::default(),
        )
        .unwrap();
    let failure = wait_for_generation(&commands, 9).unwrap();
    assert_eq!(failure.outcome, CommandOutcome::Exited(Some(101)));
    assert!(failure.stderr.contains("FORGE_EXPECTED_FAILURE"));
}

#[test]
#[ignore = "runs and terminates a controlled sleeping Cargo build script"]
fn timeout_and_cancel_terminate_process_groups() {
    for cancelled in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        create_crate(&root, true);
        let policy = CommandPolicy {
            timeout: if cancelled {
                Duration::from_secs(120)
            } else {
                Duration::from_millis(250)
            },
            ..Default::default()
        };
        let mut commands = CommandHandle::new(policy).unwrap();
        commands
            .start(
                CommandRequest::cargo_check(&root),
                root,
                11,
                egui::Context::default(),
            )
            .unwrap();
        if cancelled {
            std::thread::sleep(Duration::from_millis(100));
            commands.stop();
        }
        let output = wait_for_generation(&commands, 11).unwrap();
        if cancelled {
            assert_eq!(output.outcome, CommandOutcome::Cancelled);
        } else {
            assert_eq!(output.outcome, CommandOutcome::TimedOut);
        }
        assert!(output.duration < Duration::from_secs(10));
    }
}

fn create_crate(root: &std::path::Path, sleeping_build_script: bool) {
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"forge_command_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    if sleeping_build_script {
        fs::write(
            root.join("build.rs"),
            "fn main() { std::thread::sleep(std::time::Duration::from_secs(60)); }\n",
        )
        .unwrap();
    }
}

fn wait_for_generation(
    commands: &CommandHandle,
    generation: u64,
) -> Result<forge::command::CommandOutput, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(CommandEvent {
            generation: event_generation,
            result,
        }) = commands.try_recv()
        {
            if event_generation == generation {
                return result;
            }
        }
        if std::time::Instant::now() > deadline {
            panic!("timed out waiting for command generation {generation}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
