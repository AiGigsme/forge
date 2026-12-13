use std::path::{Path, PathBuf};

use forge::{
    agent::{AgentHandle, ModelCatalogHandle},
    analyzer::{AnalyzerHandle, SummaryHandle},
    app::ForgeApp,
    command::{CommandHandle, CommandPolicy},
    completion::CompletionHandle,
    git::GitHandle,
    debug::DebugHandle,
    run::RunHandle,
    session::SessionSettings,
    setup::SetupHandle,
    terminal::TerminalHandle,
    workspace::Workspace,
};

fn main() -> anyhow::Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let root = arguments.next().map(PathBuf::from).unwrap_or_else(|| {
        SessionSettings::load()
            .and_then(|settings| settings.workspace)
            .filter(|workspace| workspace.is_dir() && workspace.parent().is_some())
            .unwrap_or_else(|| {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let home = std::env::var_os("HOME").filter(|home| !home.is_empty());
                SessionSettings::fallback_workspace_dir(
                    &cwd,
                    home.as_deref().map(Path::new),
                )
            })
    });
    let initial_file = arguments.next().map(PathBuf::from);
    let workspace = Workspace::new(root).map_err(anyhow::Error::msg)?;
    let agent = AgentHandle::new()?;
    let command = CommandHandle::new(CommandPolicy::default()).map_err(anyhow::Error::msg)?;
    let completion = CompletionHandle::new().map_err(anyhow::Error::msg)?;
    let analyzer = AnalyzerHandle::new();
    let model_catalog = ModelCatalogHandle::new();
    let setup = SetupHandle::new();
    let terminal = TerminalHandle::new();
    let git = GitHandle::new();
    let run = RunHandle::new();
    let debug = DebugHandle::new();
    let summary = SummaryHandle::new();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Forge — Local AI Code Editor")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([1000.0, 650.0]),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    eframe::run_native(
        "Forge",
        options,
        Box::new(move |cc| {
            Ok(Box::new(ForgeApp::new(
                cc,
                workspace,
                agent,
                command,
                completion,
                analyzer,
                model_catalog,
                summary,
                setup,
                terminal,
                git,
                run,
                debug,
                initial_file,
            )))
        }),
    )?;

    Ok(())
}
