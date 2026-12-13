use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use eframe::egui;
use egui::{
    Color32, Context, FontId, RichText, ScrollArea, TextBuffer as _, TextEdit, TextStyle,
    TextWrapMode,
    text::{CCursor, CCursorRange, CharIndex},
};
use lsp_types::{
    CompletionItem, CompletionTextEdit, DiagnosticSeverity, Position, PositionEncodingKind,
};
use serde_json::{Value, json};

use crate::{
    agent::{
        ActiveFileContext, AgentConfig, AgentEvent, AgentHandle, LocalModel, ModelCatalogHandle,
        ProviderKind,
    },
    analyzer::{
        AnalysisReport, AnalyzerEvent, AnalyzerHandle, AnalyzerStore, FindingTrend, Severity,
        SummaryConfig, SummaryHandle, trend_between,
    },
    batch::{BatchIo, apply_batch},
    checkpoint::{CheckpointStore, CheckpointSummary},
    command::{CommandHandle, CommandRequest},
    completion::{CompletionConfig, CompletionHandle, CompletionRequest},
    diagnostics::{
        DiagnosticStore, LspStatus, SeverityFilter, SharedDiagnostics, read_store, write_store,
    },
    document::{DiagnosticDecoration, Document, SaveFailure},
    drafts::{Draft, DraftStore},
    trust::TrustStore,
    git::{GitDiff, GitEntry, GitHandle, GitOpResult, GitStatus},
    mcp::{McpServerConfig, McpServerStore},
    lsp::{DefinitionTarget, LspEvent, LspHandle},
    proposal::EditBatch,
    run::{RunConfig, RunConfigStore, RunEvent, RunHandle},
    session::{GhostMetrics, SessionSettings},
    setup::{SetupChecks, SetupEvent, SetupHandle},
    task::{AgentTask, AgentTaskState},
    terminal::{TerminalEvent, TerminalHandle, default_shell},
    find::FindMatch,
    text_position::{char_to_position, position_to_char},
    workspace::{FileNode, SearchMatch, Workspace},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum CenterMode {
    Code,
    Review,
    Command,
    Checkpoints,
    Search,
    Analyzer,
    Setup,
    Git,
    Run,
    Settings,
    Debug,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaletteAction {
    OpenFolder,
    Save,
    RefreshFiles,
    RunChecks,
    RunTests,
    RestartLsp,
    ToggleProblems,
    QuickOpen,
    GlobalSearch,
    Checkpoints,
    ReviewEdits,
    VerificationApproval,
    Definition,
    Completion,
    StopTask,
    AnalyzeProject,
    SetupWizard,
    ToggleTerminal,
    OpenGitPanel,
    FindInFile,
    ReplaceInFile,
    GotoLine,
    OpenRunPanel,
    OpenSettings,
    ToggleExplorer,
    ToggleAgentPanel,
    OpenDebugPanel,
}

enum ChatEntry {
    User(String),
    Assistant(String),
    Tool {
        name: String,
        success: bool,
        output: String,
    },
    Status(String),
    Error(String),
}

#[derive(Clone)]
struct GhostSuggestion {
    path: PathBuf,
    revision: u64,
    cursor: usize,
    text: String,
}

#[derive(Clone)]
struct CompletionToken {
    request_id: u64,
    path: PathBuf,
    revision: u64,
    char_index: usize,
    encoding: PositionEncodingKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExplorerCreateKind {
    File,
    Folder,
}

#[derive(Clone)]
enum ExplorerAction {
    Open(PathBuf),
    Rename(PathBuf),
    Delete(PathBuf),
    NewHere {
        dir: PathBuf,
        kind: ExplorerCreateKind,
    },
}

struct EditorPaneOutput {
    changed: bool,
    focused: bool,
    cursor_range: Option<CCursorRange>,
    galley: Option<std::sync::Arc<egui::Galley>>,
    galley_pos: egui::Pos2,
    rect: egui::Rect,
    frame_rect: egui::Rect,
}

impl Default for EditorPaneOutput {
    fn default() -> Self {
        Self {
            changed: false,
            focused: false,
            cursor_range: None,
            galley: None,
            galley_pos: egui::Pos2::ZERO,
            rect: egui::Rect::NOTHING,
            frame_rect: egui::Rect::NOTHING,
        }
    }
}

#[derive(Clone)]
struct RunForm {
    name: String,
    program: String,
    args: String,
    env: String,
    cwd: String,
}

impl Default for RunForm {
    fn default() -> Self {
        Self::from_config(&RunConfig::cargo_run())
    }
}

impl RunForm {
    fn from_config(config: &RunConfig) -> Self {
        Self {
            name: config.name.clone(),
            program: config.program.clone(),
            args: crate::run::format_args(&config.args),
            env: crate::run::format_env(&config.env),
            cwd: config.cwd.clone(),
        }
    }

    fn to_config(&self) -> Result<RunConfig, String> {
        Ok(RunConfig {
            name: self.name.trim().to_owned(),
            program: self.program.trim().to_owned(),
            args: crate::run::parse_args(&self.args)?,
            env: crate::run::parse_env(&self.env)?,
            cwd: self.cwd.trim().to_owned(),
        })
    }
}

type GhostSnapshot = (u64, u64, u64, u64, u64, Option<u64>);

struct SaveConflict {
    path: PathBuf,
    disk_text: Option<String>,
    disk_missing: bool,
    save_as_input: String,
    error: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct CursorLocation {
    path: PathBuf,
    revision: u64,
    char_index: usize,
}

struct EditorBatchIo<'a> {
    workspace: &'a Workspace,
    documents: &'a [Document],
}

impl BatchIo for EditorBatchIo<'_> {
    fn read_disk(&mut self, path: &Path) -> Result<Option<String>, String> {
        self.workspace.read_optional(path)
    }

    fn read_buffer(&mut self, path: &Path) -> Result<Option<String>, String> {
        Ok(self
            .documents
            .iter()
            .find(|document| document.path == path)
            .map(|document| document.buffer.text().to_owned()))
    }

    fn write(&mut self, path: &Path, text: &str) -> Result<(), String> {
        self.workspace.write_file(path, text)
    }

    fn delete(&mut self, path: &Path) -> Result<(), String> {
        self.workspace.delete_file(path)
    }
}

pub struct ForgeApp {
    workspace: Workspace,
    diagnostics: SharedDiagnostics,
    lsp: LspHandle,
    file_tree: FileNode,
    documents: Vec<Document>,
    active: Option<usize>,
    agent: AgentHandle,
    command: CommandHandle,
    completion: CompletionHandle,
    task: AgentTask,
    config: AgentConfig,
    conversation: Vec<Value>,
    chat: Vec<ChatEntry>,
    prompt: String,
    streaming: String,
    busy: bool,
    edit_batches: Vec<EditBatch>,
    checkpoint_store: CheckpointStore,
    checkpoints: Vec<CheckpointSummary>,
    center_mode: CenterMode,
    status: String,
    show_close_confirmation: bool,
    close_confirmed: bool,
    show_problems: bool,
    lsp_logs: std::collections::VecDeque<String>,
    cursor_location: Option<CursorLocation>,
    pending_cursor: Option<(PathBuf, usize)>,
    hover_text: Option<String>,
    completion_items: Vec<CompletionItem>,
    completion_open: bool,
    completion_token: Option<CompletionToken>,
    semantic_request_sequence: u64,
    latest_definition_request: Option<u64>,
    latest_hover_request: Option<u64>,
    latest_completion_request: Option<u64>,
    session_dirty: bool,
    file_panel_width: f32,
    agent_panel_width: f32,
    problems_height: f32,
    quick_open_open: bool,
    quick_open_query: String,
    quick_open_files: Vec<PathBuf>,
    quick_open_focus: bool,
    palette_open: bool,
    palette_query: String,
    palette_focus: bool,
    search_query: String,
    search_results: Vec<SearchMatch>,
    search_truncated: bool,
    search_status: String,
    nav_back: Vec<CursorLocation>,
    nav_forward: Vec<CursorLocation>,
    lsp_restart_attempts: u32,
    next_lsp_restart: Option<Instant>,
    completion_enabled: bool,
    completion_model: String,
    completion_generation: u64,
    ghost: Option<GhostSuggestion>,
    ghost_inflight: Option<u64>,
    completion_due: Option<Instant>,
    editor_focused: bool,
    ghost_requests: u64,
    ghost_shown: u64,
    ghost_accepted: u64,
    ghost_dismissed: u64,
    ghost_stale: u64,
    ghost_last_latency_ms: Option<u64>,
    analyzer: AnalyzerHandle,
    model_catalog: ModelCatalogHandle,
    local_models: Vec<LocalModel>,
    catalog_host: String,
    catalog_loading: bool,
    catalog_error: Option<String>,
    catalog_due: Option<Instant>,
    analyzer_store: AnalyzerStore,
    summary: SummaryHandle,
    summary_status: String,
    analyzer_report: Option<AnalysisReport>,
    analyzer_trend: Option<FindingTrend>,
    analyzer_status: String,
    setup: SetupHandle,
    setup_checks: Option<SetupChecks>,
    setup_auto_opened: bool,
    setup_status: String,
    pull_model_input: String,
    pull_progress: String,
    terminal: TerminalHandle,
    terminal_open: bool,
    terminal_output: String,
    terminal_input: String,
    terminal_status: String,
    terminal_height: f32,
    terminal_cols: u16,
    terminal_rows: u16,
    git: GitHandle,
    git_snapshot: Option<GitStatus>,
    git_selected: Option<String>,
    git_diff: Option<GitDiff>,
    git_diff_staged: bool,
    git_commit_message: String,
    git_busy: bool,
    git_generation: u64,
    git_error: Option<String>,
    git_status_line: String,
    git_stale: bool,
    draft_store: DraftStore,
    draft_recovery: Vec<Draft>,
    draft_seen: HashMap<PathBuf, (u64, Instant)>,
    draft_written: HashMap<PathBuf, u64>,
    explorer_create: Option<ExplorerCreateKind>,
    explorer_create_input: String,
    explorer_create_focus: bool,
    explorer_rename: Option<PathBuf>,
    explorer_rename_input: String,
    explorer_rename_focus: bool,
    explorer_delete_confirm: Option<PathBuf>,
    save_conflict: Option<SaveConflict>,
    find_open: bool,
    find_replace_mode: bool,
    find_query: String,
    find_replace: String,
    find_case_sensitive: bool,
    find_current: Option<usize>,
    find_status: String,
    find_focus_query: bool,
    find_focus_replace: bool,
    find_cache_key: Option<(PathBuf, u64, String, bool)>,
    find_cache: Vec<FindMatch>,
    goto_open: bool,
    goto_focus: bool,
    goto_input: String,
    goto_error: Option<String>,
    pending_selection: Option<(PathBuf, usize, usize)>,
    trust_store: TrustStore,
    workspace_trusted: bool,
    trust_prompt_dismissed: bool,
    run_store: RunConfigStore,
    run_configs: Vec<RunConfig>,
    run_selected: Option<String>,
    run_form: RunForm,
    run_error: Option<String>,
    run_output: String,
    run_status: String,
    run_handle: RunHandle,
    run_active_name: String,
    run_exited_pending: bool,
    run_suppress_exit_status: bool,
    run_cols: u16,
    run_rows: u16,
    editor_font_size: f32,
    word_wrap: bool,
    minimap_enabled: bool,
    minimap_cache: Option<(PathBuf, u64, Vec<(u16, Color32)>)>,
    split_editor: bool,
    show_file_panel: bool,
    show_agent_panel: bool,
    theme_setting: String,
    theme_is_dark: bool,
    persisted_ghost: GhostSnapshot,
    mcp_store: McpServerStore,
    mcp_servers: Vec<McpServerConfig>,
    mcp_form_name: String,
    mcp_form_command: String,
    mcp_form_args: String,
    mcp_form_env: String,
    mcp_status: String,
    update_receiver: Option<std::sync::mpsc::Receiver<Option<String>>>,
    update_status: String,
    update_checked: bool,
    update_available: bool,
    debug_handle: crate::debug::DebugHandle,
    debug_status: String,
    debug_error: Option<String>,
    debug_running: bool,
    debug_thread_id: Option<u64>,
    debug_frames: Vec<crate::debug::StackFrame>,
    debug_variables: Vec<(String, String)>,
    debug_output: String,
    debug_breakpoints: std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<usize>>,
    debug_stopped: Option<(PathBuf, usize)>,
    debug_form_program: String,
    debug_form_args: String,
    debug_form_cwd: String,
    debug_stop_on_entry: bool,
}

impl ForgeApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        mut workspace: Workspace,
        agent: AgentHandle,
        command: CommandHandle,
        completion: CompletionHandle,
        analyzer: AnalyzerHandle,
        model_catalog: ModelCatalogHandle,
        summary: SummaryHandle,
        setup: SetupHandle,
        terminal: TerminalHandle,
        git: GitHandle,
        run: RunHandle,
        debug_handle: crate::debug::DebugHandle,
        initial_file: Option<PathBuf>,
    ) -> Self {
        let session_settings = SessionSettings::load();
        let editor_font_size = session_settings
            .as_ref()
            .and_then(|settings| settings.editor_font_size)
            .unwrap_or(14.0)
            .clamp(10.0, 22.0);
        let word_wrap = session_settings
            .as_ref()
            .and_then(|settings| settings.word_wrap)
            .unwrap_or(true);
        let minimap_enabled = session_settings
            .as_ref()
            .and_then(|settings| settings.minimap_enabled)
            .unwrap_or(true);
        let split_editor = session_settings
            .as_ref()
            .and_then(|settings| settings.split_editor)
            .unwrap_or(false);
        let show_file_panel = session_settings
            .as_ref()
            .and_then(|settings| settings.show_file_panel)
            .unwrap_or(true);
        let show_agent_panel = session_settings
            .as_ref()
            .and_then(|settings| settings.show_agent_panel)
            .unwrap_or(true);
        let theme_setting = session_settings
            .as_ref()
            .and_then(|settings| settings.theme.clone())
            .unwrap_or_else(|| "dark".to_owned());
        let theme_is_dark = configure_style(
            &cc.egui_ctx,
            theme_preference(&theme_setting),
            editor_font_size,
        );
        let ghost_metrics = session_settings
            .as_ref()
            .and_then(|settings| settings.ghost_metrics.clone())
            .unwrap_or_default();
        let persisted_ghost: GhostSnapshot = (
            ghost_metrics.requests,
            ghost_metrics.shown,
            ghost_metrics.accepted,
            ghost_metrics.dismissed,
            ghost_metrics.stale,
            ghost_metrics.last_latency_ms,
        );
        let mut config = AgentConfig::default();
        if let Some(settings) = &session_settings {
            if !settings.model.trim().is_empty() {
                config.model = settings.model.clone();
            }
            if !settings.host.trim().is_empty() {
                config.host = settings.host.clone();
            }
            if let Some(provider) = &settings.provider {
                config.provider = ProviderKind::from_setting(provider);
            }
        }
        let catalog_host = config.host.clone();
        let show_problems = session_settings
            .as_ref()
            .map(|settings| settings.show_problems)
            .unwrap_or(true);
        let file_panel_width = session_settings
            .as_ref()
            .and_then(|settings| settings.file_panel_width)
            .unwrap_or(225.0);
        let agent_panel_width = session_settings
            .as_ref()
            .and_then(|settings| settings.agent_panel_width)
            .unwrap_or(390.0);
        let problems_height = session_settings
            .as_ref()
            .and_then(|settings| settings.problems_height)
            .unwrap_or(175.0);
        let terminal_height = session_settings
            .as_ref()
            .and_then(|settings| settings.terminal_height)
            .unwrap_or(220.0);
        let completion_enabled = session_settings
            .as_ref()
            .map(|settings| settings.completion_enabled)
            .unwrap_or(false);
        let completion_model = session_settings
            .as_ref()
            .map(|settings| settings.completion_model.clone())
            .unwrap_or_default();
        let restore_files = session_settings
            .as_ref()
            .filter(|settings| settings.matches_workspace(workspace.root()))
            .map(|settings| settings.open_files.clone())
            .unwrap_or_default();
        let restore_active = session_settings
            .as_ref()
            .filter(|settings| settings.matches_workspace(workspace.root()))
            .and_then(|settings| settings.active_file.clone());
        let file_tree = workspace.scan_tree();
        let status = format!("Ready — {}", workspace.root().display());
        let checkpoint_store = CheckpointStore::new();
        let checkpoints = checkpoint_store.list(&workspace);
        let analyzer_store = AnalyzerStore::new();
        let loaded_report = analyzer_store.load_latest(&workspace);
        let analyzer_trend = match (
            analyzer_store.load_previous(&workspace),
            &loaded_report,
        ) {
            (Some(previous), Some(current)) => Some(trend_between(&previous, current)),
            _ => None,
        };
        let analyzer_status = loaded_report
            .as_ref()
            .map(|report| format!("Saved snapshot • {}", report.generated_label))
            .unwrap_or_else(|| "Not run".to_owned());
        let trust_store = TrustStore::new();
        let workspace_trusted = trust_store.is_trusted(workspace.root());
        workspace.set_indexing_allowed(workspace_trusted);
        let debug_form_program = default_debug_program(workspace.root());
        let run_store = RunConfigStore::new();
        let run_configs = run_store.load(workspace.root());
        let run_selected = run_configs.first().map(|config| config.name.clone());
        let run_form = run_configs
            .first()
            .map(RunForm::from_config)
            .unwrap_or_default();
        let mcp_store = McpServerStore::new();
        let mcp_servers = mcp_store.load();
        let draft_store = DraftStore::new();
        let draft_recovery = recoverable_drafts(&draft_store, &workspace);
        let diagnostics = DiagnosticStore::shared();
        let lsp = LspHandle::new_with_trust(
            workspace.root().to_path_buf(),
            diagnostics.clone(),
            cc.egui_ctx.clone(),
            workspace_trusted,
        );
        let mut app = Self {
            workspace,
            diagnostics,
            lsp,
            file_tree,
            documents: Vec::new(),
            active: None,
            agent,
            command,
            completion,
            analyzer,
            model_catalog,
            setup,
            terminal,
            local_models: Vec::new(),
            catalog_host,
            catalog_loading: false,
            catalog_error: None,
            catalog_due: None,
            analyzer_store,
            summary,
            summary_status: String::new(),
            task: AgentTask::default(),
            config,
            conversation: Vec::new(),
            chat: vec![ChatEntry::Status(
                "Ask about this workspace. Forge can inspect files and stage edits for review."
                    .to_owned(),
            )],
            prompt: String::new(),
            streaming: String::new(),
            busy: false,
            edit_batches: Vec::new(),
            checkpoint_store,
            checkpoints,
            center_mode: CenterMode::Code,
            status,
            show_close_confirmation: false,
            close_confirmed: false,
            show_problems,
            lsp_logs: std::collections::VecDeque::new(),
            cursor_location: None,
            pending_cursor: None,
            hover_text: None,
            completion_items: Vec::new(),
            completion_open: false,
            completion_token: None,
            semantic_request_sequence: 0,
            latest_definition_request: None,
            latest_hover_request: None,
            latest_completion_request: None,
            session_dirty: false,
            file_panel_width,
            agent_panel_width,
            problems_height,
            quick_open_open: false,
            quick_open_query: String::new(),
            quick_open_files: Vec::new(),
            quick_open_focus: false,
            palette_open: false,
            palette_query: String::new(),
            palette_focus: false,
            search_query: String::new(),
            search_results: Vec::new(),
            search_truncated: false,
            search_status: String::new(),
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            lsp_restart_attempts: 0,
            next_lsp_restart: None,
            completion_enabled,
            completion_model,
            completion_generation: 0,
            ghost: None,
            ghost_inflight: None,
            completion_due: None,
            editor_focused: false,
            ghost_requests: ghost_metrics.requests,
            ghost_shown: ghost_metrics.shown,
            ghost_accepted: ghost_metrics.accepted,
            ghost_dismissed: ghost_metrics.dismissed,
            ghost_stale: ghost_metrics.stale,
            ghost_last_latency_ms: ghost_metrics.last_latency_ms,
            analyzer_trend,
            analyzer_report: loaded_report,
            analyzer_status,
            setup_checks: None,
            setup_auto_opened: false,
            setup_status: String::new(),
            pull_model_input: String::new(),
            pull_progress: String::new(),
            terminal_open: false,
            terminal_output: String::new(),
            terminal_input: String::new(),
            terminal_status: String::new(),
            terminal_height,
            terminal_cols: 120,
            terminal_rows: 24,
            git,
            git_snapshot: None,
            git_selected: None,
            git_diff: None,
            git_diff_staged: false,
            git_commit_message: String::new(),
            git_busy: false,
            git_generation: 0,
            git_error: None,
            git_status_line: String::new(),
            git_stale: true,
            draft_store,
            draft_recovery,
            draft_seen: HashMap::new(),
            draft_written: HashMap::new(),
            explorer_create: None,
            explorer_create_input: String::new(),
            explorer_create_focus: false,
            explorer_rename: None,
            explorer_rename_input: String::new(),
            explorer_rename_focus: false,
            explorer_delete_confirm: None,
            save_conflict: None,
            find_open: false,
            find_replace_mode: false,
            find_query: String::new(),
            find_replace: String::new(),
            find_case_sensitive: false,
            find_current: None,
            find_status: String::new(),
            find_focus_query: false,
            find_focus_replace: false,
            find_cache_key: None,
            find_cache: Vec::new(),
            goto_open: false,
            goto_focus: false,
            goto_input: String::new(),
            goto_error: None,
            pending_selection: None,
            trust_store,
            workspace_trusted,
            trust_prompt_dismissed: false,
            run_store,
            run_configs,
            run_selected,
            run_form,
            run_error: None,
            run_output: String::new(),
            run_status: String::new(),
            run_handle: run,
            run_active_name: String::new(),
            run_exited_pending: false,
            run_suppress_exit_status: false,
            run_cols: 120,
            run_rows: 24,
            editor_font_size,
            word_wrap,
            minimap_enabled,
            minimap_cache: None,
            split_editor,
            show_file_panel,
            show_agent_panel,
            mcp_store,
            mcp_servers,
            mcp_form_name: String::new(),
            mcp_form_command: String::new(),
            mcp_form_args: String::new(),
            mcp_form_env: String::new(),
            mcp_status: String::new(),
            update_receiver: None,
            update_status: String::new(),
            update_checked: false,
            update_available: false,
            debug_handle,
            debug_status: String::new(),
            debug_error: None,
            debug_running: false,
            debug_thread_id: None,
            debug_frames: Vec::new(),
            debug_variables: Vec::new(),
            debug_output: String::new(),
            debug_breakpoints: std::collections::BTreeMap::new(),
            debug_stopped: None,
            debug_form_program,
            debug_form_args: String::new(),
            debug_form_cwd: String::new(),
            debug_stop_on_entry: true,
            theme_setting,
            theme_is_dark,
            persisted_ghost,
        };
        app.catalog_loading = true;
        app.setup
            .submit_check(app.config.host.clone(), cc.egui_ctx.clone());
        for relative in restore_files {
            app.open_file(Path::new(&relative));
        }
        if let Some(active_relative) = restore_active {
            if let Some(index) = app
                .documents
                .iter()
                .position(|document| app.workspace.display_path(&document.path) == active_relative)
            {
                app.active = Some(index);
            }
        }
        if let Some(path) = initial_file {
            app.open_file(&path);
        }
        // Persist the resolved workspace on the first frame even if the
        // user closes without interacting, so a later bare launch (e.g.
        // Finder/.app, whose cwd is `/`) restores this same workspace
        // from session.json instead of falling back to the launch cwd.
        app.session_dirty = true;
        app
    }

    fn mark_session_dirty(&mut self) {
        self.session_dirty = true;
    }

    fn save_session(&mut self) {
        let active_file = self
            .active
            .and_then(|index| self.documents.get(index))
            .map(|document| self.workspace.display_path(&document.path));
        let settings = SessionSettings {
            workspace: Some(self.workspace.root().to_path_buf()),
            open_files: self
                .documents
                .iter()
                .map(|document| self.workspace.display_path(&document.path))
                .collect(),
            active_file,
            model: self.config.model.clone(),
            host: self.config.host.clone(),
            show_problems: self.show_problems,
            file_panel_width: Some(self.file_panel_width),
            agent_panel_width: Some(self.agent_panel_width),
            problems_height: Some(self.problems_height),
            completion_enabled: self.completion_enabled,
            completion_model: self.completion_model.clone(),
            terminal_height: Some(self.terminal_height),
            editor_font_size: Some(self.editor_font_size),
            word_wrap: Some(self.word_wrap),
            minimap_enabled: Some(self.minimap_enabled),
            split_editor: Some(self.split_editor),
            show_file_panel: Some(self.show_file_panel),
            show_agent_panel: Some(self.show_agent_panel),
            theme: Some(self.theme_setting.clone()),
            ghost_metrics: Some(GhostMetrics {
                requests: self.ghost_requests,
                shown: self.ghost_shown,
                accepted: self.ghost_accepted,
                dismissed: self.ghost_dismissed,
                stale: self.ghost_stale,
                last_latency_ms: self.ghost_last_latency_ms,
            }),
            provider: Some(self.config.provider.as_str().to_owned()),
        };
        match settings.save() {
            Ok(()) => {
                self.session_dirty = false;
                self.persisted_ghost = self.ghost_snapshot();
            }
            Err(error) => self.status = format!("Could not save session: {error}"),
        }
    }

    fn capture_panel_sizes(&mut self, ui: &egui::Ui) {
        let scope = ui.scope_id();
        let mut changed = false;
        if let Some(state) = egui::PanelState::load(
            ui.ctx(),
            scope.with_salt(egui::IdSalt::new("file_panel")),
        ) {
            let width = state.size().x;
            if width.is_finite() && width > 0.0 && (width - self.file_panel_width).abs() > 0.5 {
                self.file_panel_width = width;
                changed = true;
            }
        }
        if let Some(state) = egui::PanelState::load(
            ui.ctx(),
            scope.with_salt(egui::IdSalt::new("agent_panel")),
        ) {
            let width = state.size().x;
            if width.is_finite() && width > 0.0 && (width - self.agent_panel_width).abs() > 0.5 {
                self.agent_panel_width = width;
                changed = true;
            }
        }
        if let Some(state) = egui::PanelState::load(
            ui.ctx(),
            scope.with_salt(egui::IdSalt::new("problems_panel")),
        ) {
            let height = state.size().y;
            if height.is_finite() && height > 0.0 && (height - self.problems_height).abs() > 0.5 {
                self.problems_height = height;
                changed = true;
            }
        }
        if let Some(state) = egui::PanelState::load(
            ui.ctx(),
            scope.with_salt(egui::IdSalt::new("terminal_panel")),
        ) {
            let height = state.size().y;
            if height.is_finite() && height > 0.0 && (height - self.terminal_height).abs() > 0.5 {
                self.terminal_height = height;
                changed = true;
            }
        }
        if changed {
            self.mark_session_dirty();
        }
    }

    fn poll_terminal(&mut self) {
        while let Ok(event) = self.terminal.try_recv() {
            match event {
                TerminalEvent::Output(text) => {
                    self.terminal_output.push_str(&text);
                    if self.terminal_output.len() > 200_000 {
                        let total_chars = self.terminal_output.chars().count();
                        let keep_chars = (total_chars / 2).max(1);
                        let skip = total_chars - keep_chars;
                        if let Some((byte_index, _)) =
                            self.terminal_output.char_indices().nth(skip)
                        {
                            self.terminal_output.drain(..byte_index);
                        }
                    }
                }
                TerminalEvent::Exited(message) => {
                    self.terminal_status = message;
                    self.terminal.stop();
                }
            }
        }
    }

    fn request_git_status(&mut self, context: &Context) {
        if self.git_busy {
            return;
        }
        match self.git.submit_status(self.workspace.root(), context.clone()) {
            Ok(generation) => {
                self.git_generation = generation;
                self.git_busy = true;
                self.git_error = None;
                self.git_stale = false;
            }
            Err(error) => {
                self.git_stale = false;
                self.git_error = Some(error);
            }
        }
    }

    fn request_git_diff(&mut self, context: &Context) {
        if self.git_busy {
            return;
        }
        let (Some(snapshot), Some(selected)) =
            (&self.git_snapshot, self.git_selected.clone())
        else {
            return;
        };
        let Some(entry) = snapshot.entry(&selected).cloned() else {
            return;
        };
        let staged = self.git_diff_staged && entry.has_staged();
        let root = snapshot.repo_root.clone();
        match self.git.submit_diff(
            &root,
            &entry.path,
            staged,
            entry.is_untracked(),
            context.clone(),
        ) {
            Ok(generation) => {
                self.git_generation = generation;
                self.git_busy = true;
                self.git_error = None;
            }
            Err(error) => self.git_error = Some(error),
        }
    }

    fn submit_git_paths(
        &mut self,
        stage: bool,
        paths: Vec<String>,
        context: &Context,
    ) {
        if self.git_busy || self.busy {
            return;
        }
        let Some(snapshot) = &self.git_snapshot else {
            return;
        };
        let root = snapshot.repo_root.clone();
        let result = if stage {
            self.git.submit_stage(&root, paths, context.clone())
        } else {
            self.git.submit_unstage(&root, paths, context.clone())
        };
        match result {
            Ok(generation) => {
                self.git_generation = generation;
                self.git_busy = true;
                self.git_error = None;
                self.git_status_line = if stage {
                    "Staging…".to_owned()
                } else {
                    "Unstaging…".to_owned()
                };
            }
            Err(error) => self.git_error = Some(error),
        }
    }

    fn submit_git_commit(&mut self, context: &Context) {
        if self.git_busy || self.busy {
            return;
        }
        let Some(snapshot) = &self.git_snapshot else {
            return;
        };
        if snapshot.staged_count() == 0 || snapshot.conflict_count() > 0 {
            return;
        }
        let root = snapshot.repo_root.clone();
        match self.git.submit_commit(
            &root,
            self.git_commit_message.clone(),
            context.clone(),
        ) {
            Ok(generation) => {
                self.git_generation = generation;
                self.git_busy = true;
                self.git_error = None;
                self.git_status_line = "Committing staged changes…".to_owned();
            }
            Err(error) => self.git_error = Some(error),
        }
    }

    fn poll_git(&mut self, context: &Context) {
        while let Ok(event) = self.git.try_recv() {
            if event.generation != self.git.latest_generation() {
                continue;
            }
            self.git.note_finished(event.generation);
            self.git_busy = false;
            match event.result {
                Ok(GitOpResult::Status(snapshot)) => {
                    let snapshot = *snapshot;
                    if let Some(selected) = &self.git_selected {
                        if snapshot.entry(selected).is_none() {
                            self.git_selected = None;
                            self.git_diff = None;
                        }
                    }
                    self.git_snapshot = Some(snapshot);
                    self.git_error = None;
                    // Selection may have happened while busy (diff request
                    // was skipped) or a mutation changed the selected file.
                    if self.git_selected.is_some() && self.git_diff.is_none() {
                        self.request_git_diff(context);
                    }
                }
                Ok(GitOpResult::Diff { path, diff, .. }) => {
                    if self.git_selected.as_deref() == Some(path.as_str()) {
                        self.git_diff = Some(diff);
                    }
                }
                Ok(GitOpResult::Mutation { label, output }) => {
                    if label.starts_with("Committed") {
                        self.git_commit_message.clear();
                    }
                    let first_line = output.lines().next().unwrap_or("ok").trim();
                    self.git_status_line = format!("{label}: {first_line}");
                    self.git_diff = None;
                    // Disk state changed; refresh before showing more actions.
                    self.request_git_status(context);
                }
                Err(error) => {
                    self.git_error = Some(error.clone());
                    self.git_status_line = error;
                }
            }
        }
    }

    fn reset_git_state(&mut self) {
        self.git.invalidate();
        self.git_snapshot = None;
        self.git_selected = None;
        self.git_diff = None;
        self.git_diff_staged = false;
        self.git_commit_message.clear();
        self.git_busy = false;
        self.git_generation = self.git.latest_generation();
        self.git_error = None;
        self.git_status_line.clear();
        self.git_stale = true;
    }

    fn clear_draft_for(&mut self, path: &Path) {
        let _ = self.draft_store.delete(self.workspace.root(), path);
        self.draft_seen.remove(path);
        self.draft_written.remove(path);
    }

    /// Debounced autosave of dirty buffers to the draft store (1.5 s after
    /// the last keystroke revision settles). Clean buffers drop any draft.
    fn poll_draft_autosave(&mut self) {
        let clean_paths: Vec<PathBuf> = self
            .documents
            .iter()
            .filter(|document| !document.dirty())
            .map(|document| document.path.clone())
            .collect();
        for path in clean_paths {
            if self.draft_written.contains_key(&path) || self.draft_seen.contains_key(&path) {
                self.clear_draft_for(&path);
            }
        }
        let mut due: Vec<(PathBuf, String, String, u64)> = Vec::new();
        for document in &self.documents {
            if !document.dirty() {
                continue;
            }
            let revision = document.buffer.revision();
            let seen = self
                .draft_seen
                .get(&document.path)
                .map(|(seen_revision, at)| (*seen_revision, *at));
            match seen {
                Some((seen_revision, at))
                    if seen_revision == revision
                        && at.elapsed() >= Duration::from_millis(1500)
                        && self.draft_written.get(&document.path) != Some(&revision) =>
                {
                    due.push((
                        document.path.clone(),
                        self.workspace.display_path(&document.path),
                        document.buffer.text().to_owned(),
                        revision,
                    ));
                }
                Some((seen_revision, _)) if seen_revision == revision => {}
                _ => {
                    self.draft_seen
                        .insert(document.path.clone(), (revision, Instant::now()));
                }
            }
        }
        for (path, relative, text, revision) in due {
            if self
                .draft_store
                .save(self.workspace.root(), &path, &relative, &text)
                .is_ok()
            {
                self.draft_written.insert(path, revision);
            }
        }
    }

    fn open_save_conflict_for(&mut self, path: PathBuf) {
        self.show_close_confirmation = false;
        let (disk_text, disk_missing) = match std::fs::read(&path) {
            Ok(bytes) => {
                let lossy = String::from_utf8_lossy(&bytes).into_owned();
                let cut = lossy
                    .char_indices()
                    .nth(200_000)
                    .map(|(index, _)| index)
                    .unwrap_or(lossy.len());
                (Some(lossy[..cut].to_owned()), false)
            }
            Err(_) => (None, true),
        };
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned());
        let stem = file_name
            .rsplit_once('.')
            .map(|(stem, _)| stem.to_owned())
            .unwrap_or_else(|| file_name.clone());
        let extension = file_name
            .rsplit_once('.')
            .map(|(_, ext)| format!(".{ext}"))
            .unwrap_or_default();
        let suggested = if let Some(parent) = path.parent() {
            let leaf = format!("{stem}.forge-copy{extension}");
            match parent.strip_prefix(self.workspace.root()) {
                Ok(relative) if relative.as_os_str().is_empty() => leaf,
                Ok(relative) => format!("{}/{leaf}", relative.to_string_lossy()),
                Err(_) => leaf,
            }
        } else {
            format!("{stem}.forge-copy{extension}")
        };
        self.status = format!(
            "Save conflict: {} changed on disk",
            self.workspace.display_path(&path)
        );
        self.save_conflict = Some(SaveConflict {
            path,
            disk_text,
            disk_missing,
            save_as_input: suggested,
            error: None,
        });
    }

    fn conflict_reload(&mut self) {
        let Some(conflict) = self.save_conflict.take() else {
            return;
        };
        let path = conflict.path.clone();
        if !matches!(self.workspace.read_optional(&path), Ok(Some(_))) {
            self.status = format!(
                "Could not reload {} from disk; your buffer was kept",
                self.workspace.display_path(&path)
            );
            self.save_conflict = Some(conflict);
            return;
        }
        if let Some(index) = self.documents.iter().position(|doc| doc.path == path) {
            let document = self.documents.remove(index);
            self.lsp.close_document(document.path);
            self.active = match (self.active, self.documents.len()) {
                (_, 0) => None,
                (Some(active), len) if active == index => Some(index.min(len - 1)),
                (Some(active), _) if active > index => Some(active - 1),
                (active, _) => active,
            };
        }
        self.clear_draft_for(&path);
        self.open_file(&path);
        self.git_stale = true;
        self.status = format!(
            "Reloaded {} from disk; unsaved buffer changes discarded",
            self.workspace.display_path(&path)
        );
    }

    fn conflict_overwrite(&mut self) {
        let Some(conflict) = self.save_conflict.take() else {
            return;
        };
        let path = conflict.path.clone();
        let Some(index) = self.documents.iter().position(|doc| doc.path == path) else {
            self.status = "That file is no longer open".to_owned();
            return;
        };
        match self.documents[index].save() {
            Ok(()) => {
                let document = &self.documents[index];
                self.lsp.save_document(
                    document.path.clone(),
                    document.lsp_version(),
                    document.buffer.text().to_owned(),
                    Vec::new(),
                );
                self.clear_draft_for(&path);
                self.file_tree = self.workspace.scan_tree();
                self.git_stale = true;
                self.status = format!(
                    "Overwrote {} on disk with your buffer",
                    self.workspace.display_path(&path)
                );
            }
            Err(error) => {
                self.status = format!("Save failed: {error}");
                self.save_conflict = Some(conflict);
            }
        }
    }

    fn conflict_save_as(&mut self) {
        let Some(conflict) = &self.save_conflict else {
            return;
        };
        let original = conflict.path.clone();
        let input = conflict.save_as_input.trim().to_owned();
        let set_error = |app: &mut Self, message: String| {
            if let Some(conflict) = &mut app.save_conflict {
                conflict.error = Some(message);
            }
        };
        if input.is_empty() {
            set_error(self, "Enter a destination path".to_owned());
            return;
        }
        let target = match self.workspace.resolve(Path::new(&input)) {
            Ok(path) => path,
            Err(error) => {
                set_error(self, error);
                return;
            }
        };
        if target == original {
            set_error(
                self,
                "That is the original file — use Overwrite Disk to replace it".to_owned(),
            );
            return;
        }
        if std::fs::symlink_metadata(&target).is_ok() {
            set_error(
                self,
                format!(
                    "Destination already exists: {}",
                    self.workspace.display_path(&target)
                ),
            );
            return;
        }
        if let Some(relative_parent) = target.parent().and_then(|parent| {
            parent
                .strip_prefix(self.workspace.root())
                .ok()
                .map(|rel| rel.to_path_buf())
        }) {
            if !relative_parent.as_os_str().is_empty() {
                let _ = self
                    .workspace
                    .create_dir(&relative_parent.to_string_lossy());
            }
        }
        let Some(index) = self.documents.iter().position(|doc| doc.path == original) else {
            set_error(self, "That file is no longer open".to_owned());
            return;
        };
        match self.documents[index].save_to(&target) {
            Ok(()) => {
                self.lsp.close_document(original.clone());
                let document = &self.documents[index];
                self.lsp.open_document(
                    document.path.clone(),
                    document.lsp_version(),
                    document.buffer.text().to_owned(),
                );
                self.clear_draft_for(&original);
                self.file_tree = self.workspace.scan_tree();
                self.git_stale = true;
                self.mark_session_dirty();
                self.save_conflict = None;
                self.status = format!(
                    "Saved your buffer as {}; the disk version of {} is unchanged",
                    self.workspace.display_path(&target),
                    self.workspace.display_path(&original)
                );
            }
            Err(error) => set_error(self, format!("Save As failed: {error}")),
        }
    }

    fn restore_draft(&mut self, index: usize) {
        if index >= self.draft_recovery.len() {
            return;
        }
        let draft = self.draft_recovery.remove(index);
        let absolute = draft.path.clone();
        if absolute.exists() {
            self.open_file(&absolute);
            if let Some(doc_index) = self.documents.iter().position(|doc| doc.path == absolute)
            {
                let document = &mut self.documents[doc_index];
                if document.buffer.text() != draft.text {
                    document.replace_all(&draft.text);
                    let _ = document.refresh_syntax();
                    let edits = document.take_lsp_edits();
                    self.lsp.change_document(
                        document.path.clone(),
                        document.lsp_version(),
                        document.buffer.text().to_owned(),
                        edits,
                    );
                }
            }
            // Keep the draft file until the buffer is saved or discarded,
            // so another crash still offers recovery.
            self.draft_seen.remove(&absolute);
            self.draft_written.remove(&absolute);
            self.status = format!(
                "Restored draft for {} as unsaved changes — review the tab, save (⌘S), or close without saving",
                draft.relative_path
            );
        } else {
            if let Some(parent) = Path::new(&draft.relative_path).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = self.workspace.create_dir(&parent.to_string_lossy());
                }
            }
            match self.workspace.write_file(&absolute, &draft.text) {
                Ok(()) => {
                    let _ = self.draft_store.delete(self.workspace.root(), &absolute);
                    self.file_tree = self.workspace.scan_tree();
                    self.open_file(&absolute);
                    self.git_stale = true;
                    self.status = format!(
                        "Recreated {} from its autosaved draft",
                        draft.relative_path
                    );
                }
                Err(error) => {
                    self.status =
                        format!("Could not recreate {} from its draft: {error}", draft.relative_path);
                    self.draft_recovery.push(draft);
                }
            }
        }
        self.mark_session_dirty();
    }

    fn discard_draft(&mut self, index: usize) {
        if index >= self.draft_recovery.len() {
            return;
        }
        let draft = self.draft_recovery.remove(index);
        let _ = self.draft_store.delete(self.workspace.root(), &draft.path);
        self.draft_seen.remove(&draft.path);
        self.draft_written.remove(&draft.path);
        self.status = format!("Discarded draft for {}", draft.relative_path);
    }

    fn execute_explorer_delete(&mut self, path: PathBuf) {
        let display = self.workspace.display_path(&path);
        if self.documents.iter().any(|doc| {
            (doc.path == path || doc.path.starts_with(&path)) && doc.dirty()
        }) {
            self.status = format!(
                "Save the open unsaved file(s) under {display} before deleting it"
            );
            return;
        }
        if path.is_dir() {
            let non_empty = std::fs::read_dir(&path)
                .map(| mut entries| entries.next().is_some())
                .unwrap_or(false);
            if non_empty {
                self.status = format!(
                    "Folder {display} is not empty — Forge only deletes empty folders here (use the terminal for recursive deletion)"
                );
                return;
            }
        }
        let mut indices: Vec<usize> = self
            .documents
            .iter()
            .enumerate()
            .filter(|(_, doc)| doc.path == path || doc.path.starts_with(&path))
            .map(|(index, _)| index)
            .collect();
        indices.sort_unstable_by(|a, b| b.cmp(a));
        for index in indices {
            self.close_document(index);
        }
        match self.workspace.delete_path(&path) {
            Ok(()) => {
                self.file_tree = self.workspace.scan_tree();
                self.git_stale = true;
                self.mark_session_dirty();
                self.status = format!("Deleted {display}");
            }
            Err(error) => self.status = error,
        }
    }

    fn apply_trust(&mut self, trusted: bool) {
        self.workspace_trusted = trusted;
        self.workspace.set_indexing_allowed(trusted);
        self.lsp.set_trusted(trusted, true);
        if !trusted {
            self.lsp_restart_attempts = 0;
            self.next_lsp_restart = None;
            self.clear_semantic_state();
            write_store(&self.diagnostics).clear();
        }
    }

    fn trust_current_workspace(&mut self) {
        match self.trust_store.trust(self.workspace.root()) {
            Ok(()) => {
                self.apply_trust(true);
                self.trust_prompt_dismissed = true;
                self.sync_open_documents();
                self.status = format!(
                    "Workspace trusted — {} starting; semantic indexing enabled",
                    self.lsp.server_label()
                );
            }
            Err(error) => {
                self.status = format!("Could not save the trust decision: {error}")
            }
        }
    }

    fn restrict_current_workspace(&mut self) {
        match self.trust_store.revoke(self.workspace.root()) {
            Ok(()) => {
                self.apply_trust(false);
                self.trust_prompt_dismissed = true;
                self.status =
                    "Workspace restricted — language server stopped; semantic indexing off"
                        .to_owned();
            }
            Err(error) => self.status = format!("Could not revoke trust: {error}"),
        }
    }

    fn revoke_trust_path(&mut self, path: &str) {
        match self.trust_store.revoke(Path::new(path)) {
            Ok(()) => {
                let current = self
                    .workspace
                    .root()
                    .canonicalize()
                    .map(|root| root.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if current == path {
                    self.apply_trust(false);
                    self.trust_prompt_dismissed = true;
                    self.status =
                        "Current workspace restricted — language server stopped; semantic indexing off"
                            .to_owned();
                } else {
                    self.status = format!("Revoked trust for {path}");
                }
            }
            Err(error) => self.status = format!("Could not revoke trust: {error}"),
        }
    }

    fn show_trust_prompt(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone, Copy)]
        enum Action {
            None,
            Trust,
            Restrict,
        }
        if self.workspace_trusted || self.trust_prompt_dismissed {
            return;
        }
        let mut action = Action::None;
        let display = self.workspace.root().display().to_string();
        egui::Window::new("Trust this workspace?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_TOP, egui::Vec2::new(0.0, 56.0))
            .show(ui.ctx(), |ui| {
                ui.label(RichText::new(&display).strong());
                ui.add_space(4.0);
                ui.label(
                    "Forge has not started a language server or built a semantic index for this folder. \
                     Trusting it allows:\n\
                     • a language server for this repo (rust-analyzer, Pyright, or TypeScript), which can run build scripts and proc macros\n\
                     • semantic indexing, which reads workspace files to build a local embedding index\n\
                     Restricted mode keeps the editor, exact search, file operations, terminal, \
                     and Git panel available. You can revoke trust anytime in Setup.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Trust Workspace").clicked() {
                        action = Action::Trust;
                    }
                    if ui.button("Stay Restricted").clicked() {
                        action = Action::Restrict;
                    }
                });
            });
        match action {
            Action::None => {}
            Action::Trust => self.trust_current_workspace(),
            Action::Restrict => {
                self.trust_prompt_dismissed = true;
                self.status =
                    "Workspace restricted — language server off; semantic indexing off. Reopen this prompt from the status bar or Setup."
                        .to_owned();
            }
        }
    }

    fn ghost_snapshot(&self) -> GhostSnapshot {
        (
            self.ghost_requests,
            self.ghost_shown,
            self.ghost_accepted,
            self.ghost_dismissed,
            self.ghost_stale,
            self.ghost_last_latency_ms,
        )
    }

    fn style_new_document(&self, document: &mut Document) {
        document.set_font_size(self.editor_font_size);
        document.set_dark_mode(self.theme_is_dark);
    }

    fn apply_editor_settings(&mut self, context: &Context) {
        self.theme_is_dark = configure_style(
            context,
            theme_preference(&self.theme_setting),
            self.editor_font_size,
        );
        for document in &mut self.documents {
            document.set_font_size(self.editor_font_size);
            document.set_dark_mode(self.theme_is_dark);
        }
        self.mark_session_dirty();
    }

    fn record_navigation(&mut self) {
        let Some(current) = self.cursor_location.clone() else {
            return;
        };
        if self.nav_back.last() == Some(&current) {
            return;
        }
        self.nav_back.push(current);
        if self.nav_back.len() > 200 {
            self.nav_back.remove(0);
        }
        self.nav_forward.clear();
    }

    fn push_history(&mut self, location: CursorLocation, forward: bool) {
        let stack = if forward {
            &mut self.nav_forward
        } else {
            &mut self.nav_back
        };
        if stack.last() == Some(&location) {
            return;
        }
        stack.push(location);
        if stack.len() > 200 {
            stack.remove(0);
        }
    }

    fn navigate_history(&mut self, forward: bool) {
        let target = if forward {
            self.nav_forward.pop()
        } else {
            self.nav_back.pop()
        };
        let Some(target) = target else {
            return;
        };
        if let Some(current) = self.cursor_location.clone() {
            self.push_history(current, forward);
        }
        self.open_file_internal(&target.path.clone(), false);
        self.pending_cursor = Some((target.path.clone(), target.char_index));
        self.center_mode = CenterMode::Code;
    }

    fn open_quick_open(&mut self) {
        self.quick_open_files = self.workspace.list_all_files(10_000).unwrap_or_default();
        self.quick_open_open = true;
        self.quick_open_focus = true;
    }

    fn open_palette(&mut self) {
        self.palette_open = true;
        self.palette_focus = true;
    }

    fn run_global_search(&mut self) {
        let query = self.search_query.trim().to_owned();
        if query.is_empty() {
            self.search_results.clear();
            self.search_truncated = false;
            self.search_status = "Enter text to search the workspace.".to_owned();
            return;
        }
        match self.workspace.search_workspace(&query, self.workspace.root(), 500, false) {
            Ok((results, truncated)) => {
                self.search_status = format!("{} match(es)", results.len());
                self.search_results = results;
                self.search_truncated = truncated;
            }
            Err(error) => {
                self.search_results.clear();
                self.search_truncated = false;
                self.search_status = error;
            }
        }
    }

    fn open_search_match(&mut self, search_match: &SearchMatch) {
        self.open_file(&search_match.path);
        let Some(document) = self.active.and_then(|index| self.documents.get(index)) else {
            return;
        };
        if document.path != search_match.path || search_match.line == 0 {
            return;
        }
        let rope = document.buffer.rope();
        let line_index = (search_match.line - 1).min(rope.len_lines().saturating_sub(1));
        let line_start = rope.line_to_char(line_index);
        let line_end = if line_index + 1 < rope.len_lines() {
            rope.line_to_char(line_index + 1)
        } else {
            rope.len_chars()
        };
        let char_index = line_start + search_match.column.min(line_end - line_start);
        self.pending_cursor = Some((search_match.path.clone(), char_index));
        self.center_mode = CenterMode::Code;
    }

    fn execute_palette_action(&mut self, action: PaletteAction) {
        match action {
            PaletteAction::OpenFolder => self.open_folder(),
            PaletteAction::Save => self.save_active(),
            PaletteAction::RefreshFiles => {
                self.file_tree = self.workspace.scan_tree();
                self.mark_session_dirty();
            }
            PaletteAction::RunChecks => {
                self.request_verification(CommandRequest::cargo_check(self.workspace.root()), false)
            }
            PaletteAction::RunTests => {
                self.request_verification(CommandRequest::cargo_test(self.workspace.root()), false)
            }
            PaletteAction::RestartLsp => self.restart_lsp(),
            PaletteAction::ToggleProblems => {
                self.show_problems = !self.show_problems;
                self.mark_session_dirty();
            }
            PaletteAction::QuickOpen => self.open_quick_open(),
            PaletteAction::GlobalSearch => {
                self.center_mode = CenterMode::Search;
            }
            PaletteAction::Checkpoints => self.center_mode = CenterMode::Checkpoints,
            PaletteAction::ReviewEdits => {
                if !self.edit_batches.is_empty() {
                    self.center_mode = CenterMode::Review;
                }
            }
            PaletteAction::VerificationApproval => {
                if self.task.pending_command().is_some() {
                    self.center_mode = CenterMode::Command;
                }
            }
            PaletteAction::Definition => self.request_definition(),
            PaletteAction::Completion => self.request_completion(),
            PaletteAction::AnalyzeProject => self.start_analysis(),
            PaletteAction::SetupWizard => {
                self.center_mode = CenterMode::Setup;
            }
            PaletteAction::ToggleTerminal => {
                self.terminal_open = !self.terminal_open;
            }
            PaletteAction::OpenGitPanel => {
                self.center_mode = CenterMode::Git;
                self.git_stale = true;
            }
            PaletteAction::FindInFile => self.toggle_find(false),
            PaletteAction::ReplaceInFile => self.toggle_find(true),
            PaletteAction::GotoLine => self.toggle_goto(),
            PaletteAction::OpenRunPanel => {
                self.center_mode = CenterMode::Run;
            }
            PaletteAction::OpenSettings => {
                self.center_mode = CenterMode::Settings;
            }
            PaletteAction::ToggleExplorer => {
                self.show_file_panel = !self.show_file_panel;
                self.mark_session_dirty();
            }
            PaletteAction::ToggleAgentPanel => {
                self.show_agent_panel = !self.show_agent_panel;
                self.mark_session_dirty();
            }
            PaletteAction::OpenDebugPanel => {
                self.center_mode = CenterMode::Debug;
            }
            PaletteAction::StopTask => {
                self.agent.stop();
                self.command.stop();
                self.task.cancel();
                self.busy = false;
                self.status = "Task stopped".to_owned();
            }
        }
    }

    fn save_all(&mut self) -> bool {
        for index in 0..self.documents.len() {
            if !self.documents[index].dirty() {
                continue;
            }
            match self.documents[index].save_checked() {
                Ok(()) => {
                    let path = self.documents[index].path.clone();
                    let document = &self.documents[index];
                    self.lsp.save_document(
                        document.path.clone(),
                        document.lsp_version(),
                        document.buffer.text().to_owned(),
                        Vec::new(),
                    );
                    self.clear_draft_for(&path);
                }
                Err(SaveFailure::Conflict) => {
                    let path = self.documents[index].path.clone();
                    self.open_save_conflict_for(path);
                    self.file_tree = self.workspace.scan_tree();
                    return false;
                }
                Err(SaveFailure::Io(error)) => {
                    self.status = format!(
                        "Save failed for {}: {error}",
                        self.documents[index].path.display()
                    );
                    self.file_tree = self.workspace.scan_tree();
                    return false;
                }
            }
        }
        self.file_tree = self.workspace.scan_tree();
        self.git_stale = true;
        true
    }

    fn show_close_confirmation(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone, Copy)]
        enum Action {
            None,
            Save,
            Discard,
            Cancel,
        }

        let mut action = Action::None;
        egui::Window::new("Unsaved changes")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ui.ctx(), |ui| {
                ui.label("Save edited files before quitting Forge?");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Save All & Quit").clicked() {
                        action = Action::Save;
                    }
                    if ui.button("Discard & Quit").clicked() {
                        action = Action::Discard;
                    }
                    if ui.button("Cancel").clicked() {
                        action = Action::Cancel;
                    }
                });
            });

        match action {
            Action::None => {}
            Action::Cancel => self.show_close_confirmation = false,
            Action::Discard => {
                self.show_close_confirmation = false;
                // Explicit discard: remove autosaved drafts so they are not
                // offered for recovery on the next launch.
                let dirty_paths: Vec<PathBuf> = self
                    .documents
                    .iter()
                    .filter(|document| document.dirty())
                    .map(|document| document.path.clone())
                    .collect();
                for path in dirty_paths {
                    self.clear_draft_for(&path);
                }
                self.close_confirmed = true;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Action::Save => {
                if self.save_all() {
                    self.show_close_confirmation = false;
                    self.close_confirmed = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn sync_open_documents(&self) {
        for document in &self.documents {
            self.lsp.open_document(
                document.path.clone(),
                document.lsp_version(),
                document.buffer.text().to_owned(),
            );
        }
    }

    fn clear_semantic_state(&mut self) {
        self.latest_definition_request = None;
        self.latest_hover_request = None;
        self.latest_completion_request = None;
        self.completion_token = None;
        self.completion_items.clear();
        self.completion_open = false;
        self.hover_text = None;
    }

    fn restart_lsp_internal(&mut self) {
        if !self.workspace_trusted {
            self.status =
                "Workspace is untrusted — trust it (Setup) before starting the language server"
                    .to_owned();
            return;
        }
        self.clear_semantic_state();
        self.lsp.restart();
        self.sync_open_documents();
        self.status = format!("Restarting {}…", self.lsp.server_label());
    }

    fn restart_lsp(&mut self) {
        self.lsp_restart_attempts = 0;
        self.next_lsp_restart = None;
        self.restart_lsp_internal();
    }

    fn maybe_restart_lsp(&mut self) {
        let Some(when) = self.next_lsp_restart else {
            return;
        };
        if Instant::now() < when || self.lsp_restart_attempts >= 3 {
            return;
        }
        self.lsp_restart_attempts += 1;
        self.next_lsp_restart = None;
        self.restart_lsp_internal();
        self.status = format!(
            "Restarting {}… (automatic attempt {})",
            self.lsp.server_label(),
            self.lsp_restart_attempts
        );
    }

    fn poll_lsp(&mut self, context: &Context) {
        while let Ok(event) = self.lsp.try_recv() {
            match event {
                LspEvent::Status(status) => match &status {
                    LspStatus::Running => {
                        self.lsp_restart_attempts = 0;
                        self.next_lsp_restart = None;
                    }
                    LspStatus::Failed(error) => {
                        self.status = format!("Language server failed: {error}");
                        if self.lsp_restart_attempts < 3 && self.next_lsp_restart.is_none() {
                            let delay = Duration::from_secs(1u64 << self.lsp_restart_attempts.min(2));
                            self.next_lsp_restart = Some(Instant::now() + delay);
                        }
                    }
                    _ => {}
                },
                LspEvent::Log(message) => {
                    self.lsp_logs.push_back(message);
                    while self.lsp_logs.len() > 100 {
                        self.lsp_logs.pop_front();
                    }
                }
                LspEvent::DiagnosticsChanged(_) => {}
                LspEvent::Definition {
                    request_id,
                    origin,
                    revision,
                    result,
                } => {
                    if self.latest_definition_request != Some(request_id)
                        || !self.valid_semantic_origin(&origin, revision)
                    {
                        continue;
                    }
                    match result {
                        Ok(targets) => {
                            if let Some(target) = targets.first() {
                                self.open_location(target, context);
                            } else {
                                self.status = "No definition found".to_owned();
                            }
                        }
                        Err(error) => self.status = format!("Definition failed: {error}"),
                    }
                }
                LspEvent::Hover {
                    request_id,
                    origin,
                    revision,
                    result,
                } => {
                    if self.latest_hover_request != Some(request_id)
                        || !self.valid_semantic_origin(&origin, revision)
                    {
                        continue;
                    }
                    match result {
                        Ok(Some(text)) => self.hover_text = Some(text),
                        Ok(None) => self.status = "No hover information".to_owned(),
                        Err(error) => self.status = format!("Hover failed: {error}"),
                    }
                }
                LspEvent::Completion {
                    request_id,
                    origin,
                    revision,
                    result,
                } => {
                    if self.latest_completion_request != Some(request_id)
                        || !self
                            .completion_token
                            .as_ref()
                            .is_some_and(|token| token.request_id == request_id)
                        || !self.valid_semantic_origin(&origin, revision)
                    {
                        continue;
                    }
                    match result {
                        Ok(items) => {
                            self.completion_open = !items.is_empty();
                            self.completion_items = items;
                            if !self.completion_open {
                                self.status = "No completions found".to_owned();
                            }
                        }
                        Err(error) => self.status = format!("Completion failed: {error}"),
                    }
                }
            }
        }
    }

    fn valid_semantic_origin(&self, path: &Path, revision: u64) -> bool {
        self.active
            .and_then(|index| self.documents.get(index))
            .is_some_and(|document| document.path == path && document.buffer.revision() == revision)
    }

    fn open_location(&mut self, target: &DefinitionTarget, context: &Context) {
        self.open_file(&target.path);
        let Some(document) = self.active.and_then(|index| self.documents.get(index)) else {
            return;
        };
        if document.path != target.path {
            return;
        }
        let char_index = position_to_char(
            document.buffer.rope(),
            target.selection_range.start,
            &target.encoding,
        );
        self.pending_cursor = Some((target.path.clone(), char_index));
        self.center_mode = CenterMode::Code;
        let editor_id = egui::Id::unique(("code_editor", &target.path));
        let mut state = egui::widgets::text_edit::TextEditState::load(context, editor_id).unwrap_or_default();
        state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(char_index))));
        state.store(context, editor_id);
    }

    fn semantic_request(&self) -> Option<(PathBuf, u64, Position)> {
        let cursor = self.cursor_location.as_ref()?;
        let document = self.active.and_then(|index| self.documents.get(index))?;
        if document.path != cursor.path || document.buffer.revision() != cursor.revision {
            return None;
        }
        let position = char_to_position(
            document.buffer.rope(),
            cursor.char_index,
            &self.lsp.position_encoding_for(&cursor.path),
        );
        Some((cursor.path.clone(), cursor.revision, position))
    }

    fn next_semantic_request_id(&mut self) -> u64 {
        self.semantic_request_sequence = self.semantic_request_sequence.wrapping_add(1);
        if self.semantic_request_sequence == 0 {
            self.semantic_request_sequence = 1;
        }
        self.semantic_request_sequence
    }

    fn request_definition(&mut self) {
        if let Some((path, revision, position)) = self.semantic_request() {
            let request_id = self.next_semantic_request_id();
            self.latest_definition_request = Some(request_id);
            self.lsp.request_definition(request_id, path, revision, position);
        }
    }

    fn request_hover(&mut self) {
        if let Some((path, revision, position)) = self.semantic_request() {
            let request_id = self.next_semantic_request_id();
            self.latest_hover_request = Some(request_id);
            self.lsp.request_hover(request_id, path, revision, position);
        }
    }

    fn request_completion(&mut self) {
        if let Some((path, revision, position)) = self.semantic_request() {
            let Some(cursor) = self.cursor_location.clone() else {
                return;
            };
            let request_id = self.next_semantic_request_id();
            self.latest_completion_request = Some(request_id);
            self.completion_token = Some(CompletionToken {
                request_id,
                path: path.clone(),
                revision,
                char_index: cursor.char_index,
                encoding: self.lsp.position_encoding_for(&path),
            });
            self.completion_items.clear();
            self.completion_open = false;
            self.lsp.request_completion(request_id, path, revision, position);
        }
    }

    fn apply_completion(&mut self, item_index: usize) {
        let Some(item) = self.completion_items.get(item_index).cloned() else {
            return;
        };
        let Some(index) = self.active else {
            return;
        };
        let Some(cursor) = self.cursor_location.clone() else {
            return;
        };
        let Some(token) = self.completion_token.clone() else {
            self.status = "Completion discarded because its request is no longer current".to_owned();
            self.completion_open = false;
            return;
        };
        if self.latest_completion_request != Some(token.request_id)
            || token.path != cursor.path
            || token.revision != cursor.revision
            || token.char_index != cursor.char_index
        {
            self.status = "Completion discarded because the originating revision or cursor changed".to_owned();
            self.completion_open = false;
            self.completion_token = None;
            self.completion_items.clear();
            return;
        }
        let encoding = token.encoding.clone();
        let document = &mut self.documents[index];
        if document.path != token.path || document.buffer.revision() != token.revision {
            self.completion_open = false;
            self.completion_token = None;
            self.completion_items.clear();
            return;
        }

        let mut edits = Vec::new();
        match item.text_edit {
            Some(CompletionTextEdit::Edit(edit)) => {
                edits.push((
                    position_to_char(document.buffer.rope(), edit.range.start, &encoding),
                    position_to_char(document.buffer.rope(), edit.range.end, &encoding),
                    edit.new_text,
                ));
            }
            Some(CompletionTextEdit::InsertAndReplace(edit)) => {
                edits.push((
                    position_to_char(document.buffer.rope(), edit.insert.start, &encoding),
                    position_to_char(document.buffer.rope(), edit.insert.end, &encoding),
                    edit.new_text,
                ));
            }
            None => edits.push((
                cursor.char_index,
                cursor.char_index,
                item.insert_text.unwrap_or(item.label),
            )),
        }
        for edit in item.additional_text_edits.unwrap_or_default() {
            edits.push((
                position_to_char(document.buffer.rope(), edit.range.start, &encoding),
                position_to_char(document.buffer.rope(), edit.range.end, &encoding),
                edit.new_text,
            ));
        }
        edits.sort_by_key(|(start, end, _)| std::cmp::Reverse((*start, *end)));

        let mut next_start = document.buffer.rope().len_chars().saturating_add(1);
        for (start, end, text) in edits {
            if start > end || end > next_start {
                continue;
            }
            document
                .buffer
                .delete_char_range(CharIndex(start)..CharIndex(end));
            document.buffer.insert_text(&text, CharIndex(start));
            next_start = start;
        }
        document.bump_lsp_version();
        document.mark_dirty();
        let edits = document.take_lsp_edits();
        self.lsp.change_document(
            document.path.clone(),
            document.lsp_version(),
            document.buffer.text().to_owned(),
            edits,
        );
        self.completion_open = false;
        self.completion_items.clear();
        self.completion_token = None;
    }

    fn completion_config(&self) -> CompletionConfig {
        let model = if self.completion_model.trim().is_empty() {
            self.config.model.clone()
        } else {
            self.completion_model.trim().to_owned()
        };
        CompletionConfig {
            host: self.config.host.clone(),
            model,
        }
    }

    fn ghost_is_current(&self, ghost: &GhostSuggestion) -> bool {
        let Some(cursor) = &self.cursor_location else {
            return false;
        };
        if cursor.path != ghost.path || cursor.revision != ghost.revision || cursor.char_index != ghost.cursor {
            return false;
        }
        self.active
            .and_then(|index| self.documents.get(index))
            .is_some_and(|document| {
                document.path == ghost.path && document.buffer.revision() == ghost.revision
            })
    }

    fn dismiss_ghost(&mut self) {
        if self.ghost.is_some() {
            self.ghost_dismissed += 1;
        }
        self.ghost = None;
        self.completion_due = None;
    }

    fn poll_completion(&mut self) {
        while let Ok(event) = self.completion.try_recv() {
            if self.ghost_inflight != Some(event.id) {
                if event.id < self.completion_generation {
                    self.ghost_stale += 1;
                }
                continue;
            }
            self.ghost_inflight = None;
            self.ghost_last_latency_ms = Some(event.latency_ms);
            if !self.completion_enabled {
                continue;
            }
            let valid = self.cursor_location.as_ref().is_some_and(|cursor| {
                cursor.path == event.path
                    && cursor.revision == event.revision
                    && cursor.char_index == event.cursor
            }) && self
                .active
                .and_then(|index| self.documents.get(index))
                .is_some_and(|document| {
                    document.path == event.path && document.buffer.revision() == event.revision
                });
            if !valid {
                self.ghost_stale += 1;
                continue;
            }
            if let Ok(text) = event.result {
                if !text.trim().is_empty() {
                    self.ghost = Some(GhostSuggestion {
                        path: event.path,
                        revision: event.revision,
                        cursor: event.cursor,
                        text,
                    });
                    self.ghost_shown += 1;
                }
            }
        }
    }

    fn maybe_submit_completion(&mut self, context: &Context) {
        if !self.completion_enabled || self.busy || self.ghost_inflight.is_some() {
            return;
        }
        let Some(due) = self.completion_due else {
            return;
        };
        if Instant::now() < due {
            return;
        }
        self.completion_due = None;
        let Some(cursor) = self.cursor_location.clone() else {
            return;
        };
        let Some(document) = self.active.and_then(|index| self.documents.get(index)) else {
            return;
        };
        if document.path != cursor.path || document.buffer.revision() != cursor.revision {
            self.ghost_stale += 1;
            return;
        }
        let rope = document.buffer.rope();
        let prefix_start = cursor.char_index.saturating_sub(6_000);
        let suffix_end = (cursor.char_index + 2_000).min(rope.len_chars());
        let prefix = document.buffer.text()[rope.char_to_byte(prefix_start)..rope.char_to_byte(cursor.char_index)].to_owned();
        let suffix = document.buffer.text()[rope.char_to_byte(cursor.char_index)..rope.char_to_byte(suffix_end)].to_owned();
        self.completion_generation = self.completion_generation.wrapping_add(1);
        let id = self.completion_generation;
        self.ghost_inflight = Some(id);
        self.ghost_requests += 1;
        self.completion.submit(
            self.completion_config(),
            CompletionRequest {
                id,
                path: cursor.path.clone(),
                revision: cursor.revision,
                cursor: cursor.char_index,
                prefix,
                suffix,
            },
            context.clone(),
        );
    }

    fn accept_ghost(&mut self, word_only: bool) -> bool {
        let Some(ghost) = self.ghost.clone() else {
            return false;
        };
        if !self.ghost_is_current(&ghost) {
            self.ghost_stale += 1;
            self.ghost = None;
            return false;
        }
        let text = if word_only {
            first_word(&ghost.text).to_owned()
        } else {
            ghost.text.clone()
        };
        if text.is_empty() {
            self.ghost = None;
            return false;
        }
        let Some(index) = self.active else {
            return false;
        };
        let document = &mut self.documents[index];
        if document.path != ghost.path || document.buffer.revision() != ghost.revision {
            self.ghost_stale += 1;
            self.ghost = None;
            return false;
        }
        document.buffer.insert_text(&text, CharIndex(ghost.cursor));
        document.bump_lsp_version();
        document.mark_dirty();
        let edits = document.take_lsp_edits();
        let end_cursor = ghost.cursor + text.chars().count();
        self.pending_cursor = Some((ghost.path.clone(), end_cursor));
        self.lsp.change_document(
            document.path.clone(),
            document.lsp_version(),
            document.buffer.text().to_owned(),
            edits,
        );
        self.ghost = None;
        self.ghost_accepted += 1;
        self.completion_due = None;
        true
    }

    fn refresh_model_catalog(&mut self, context: &Context) {
        if self.catalog_loading || self.model_catalog.is_running() {
            return;
        }
        self.catalog_loading = true;
        self.catalog_error = None;
        self.catalog_due = None;
        self.catalog_host = self.config.host.trim().trim_end_matches('/').to_owned();
        let host = self.catalog_host.clone();
        self.model_catalog.submit(host, context.clone());
    }

    fn poll_model_catalog(&mut self) {
        while let Ok(event) = self.model_catalog.try_recv() {
            self.model_catalog.note_finished();
            self.catalog_loading = false;
            if event.host.trim() != self.config.host.trim().trim_end_matches('/') {
                continue;
            }
            match event.result {
                Ok(models) => {
                    self.local_models = models;
                    self.catalog_error = None;
                }
                Err(error) => {
                    self.catalog_error = Some(error);
                }
            }
        }
    }

    fn poll_model_catalog_with_context(&mut self, context: &Context) {
        self.poll_model_catalog();
        if let Some(due) = self.catalog_due {
            if Instant::now() >= due {
                self.refresh_model_catalog(context);
            }
        }
    }

    fn start_pull(&mut self, model: String, context: &Context) {
        if self.setup.is_pulling() {
            return;
        }
        self.pull_progress = format!("Pulling {model}…");
        self.setup
            .submit_pull(self.config.host.clone(), model, context.clone());
    }

    fn poll_setup(&mut self, context: &Context) {
        while let Ok(event) = self.setup.try_recv() {
            match event {
                SetupEvent::Checks(checks) => {
                    self.setup.note_finished();
                    self.catalog_loading = false;
                    self.catalog_host = checks.host.clone();
                    self.local_models = checks.models.clone();
                    self.catalog_error = checks.ollama_error.clone();
                    let needs_setup =
                        checks.ollama_error.is_some() || checks.rust_analyzer.is_none();
                    self.setup_checks = Some(*checks);
                    if needs_setup && !self.setup_auto_opened {
                        self.setup_auto_opened = true;
                        self.center_mode = CenterMode::Setup;
                    }
                }
                SetupEvent::PullProgress(message) => {
                    self.pull_progress = message;
                }
                SetupEvent::PullDone(model) => {
                    self.setup.note_finished();
                    self.pull_progress = format!("Installed {model}");
                    self.config.model = model;
                    self.mark_session_dirty();
                    self.catalog_loading = true;
                    self.setup
                        .submit_check(self.config.host.clone(), context.clone());
                }
                SetupEvent::PullError(error) => {
                    self.setup.note_finished();
                    self.pull_progress = format!("Pull failed: {error}");
                }
                SetupEvent::InstallProgress(message) => {
                    self.setup_status = message;
                }
                SetupEvent::InstallDone => {
                    self.setup.note_finished();
                    self.setup_status = "rust-analyzer installed".to_owned();
                    self.lsp.restart();
                    self.sync_open_documents();
                    self.setup
                        .submit_check(self.config.host.clone(), context.clone());
                }
                SetupEvent::InstallError(error) => {
                    self.setup.note_finished();
                    self.setup_status = format!("Install failed: {error}");
                }
            }
        }
    }

    fn serving_note(&self) -> String {
        let host = self.config.host.trim().trim_end_matches('/');
        if self.catalog_loading {
            return format!("Serving via Ollama • contacting {host}…");
        }
        if let Some(error) = &self.catalog_error {
            return format!("Ollama unreachable at {host}: {error} (start `ollama serve` or fix the host)");
        }
        if self.catalog_host != host {
            return format!("Serving via Ollama • {host} • model list refresh pending");
        }
        if self.local_models.is_empty() {
            format!("Serving via Ollama • {host} • no models loaded yet — press Refresh")
        } else {
            format!(
                "Serving via Ollama • {host} • {} local model(s)",
                self.local_models.len()
            )
        }
    }

    fn poll_agent(&mut self) {
        while let Ok(envelope) = self.agent.try_recv() {
            if envelope.generation != self.task.generation() {
                continue;
            }
            let generation = envelope.generation;
            match envelope.event {
                AgentEvent::Token(token) => self.streaming.push_str(&token),
                AgentEvent::ToolStarted(name) => {
                    self.flush_streaming();
                    self.status = format!("Agent is using {name}…");
                }
                AgentEvent::ToolFinished {
                    name,
                    success,
                    output,
                } => {
                    self.chat.push(ChatEntry::Tool {
                        name,
                        success,
                        output,
                    });
                }
                AgentEvent::Proposal(proposal) => {
                    self.status = format!("Review proposed edit: {}", proposal.display_path);
                    self.chat.push(ChatEntry::Status(format!(
                        "Edit proposal ready for `{}`. Nothing has been written yet.",
                        proposal.display_path
                    )));
                    self.edit_batches.push(EditBatch::single(generation, proposal));
                    self.task.note_proposal();
                    self.center_mode = CenterMode::Review;
                }
                AgentEvent::BatchProposed(mut batch) => {
                    batch.id = generation;
                    self.status = format!("Review proposed batch: {}", batch.summary());
                    self.chat.push(ChatEntry::Status(format!(
                        "Coordinated edit batch ready for {}. No files have been written yet.",
                        batch.summary()
                    )));
                    self.edit_batches.push(batch);
                    self.task.note_proposal();
                    self.center_mode = CenterMode::Review;
                }
                AgentEvent::CommandRequested(request) => {
                    self.status = format!("Approval required: {}", request.command_line());
                    self.chat.push(ChatEntry::Status(format!(
                        "Command approval requested: {}. Nothing has run yet.",
                        request.command_line()
                    )));
                    self.task.note_command_request(request, true);
                    self.center_mode = CenterMode::Command;
                }
                AgentEvent::Finished { messages } => {
                    self.flush_streaming();
                    self.conversation = messages;
                    self.busy = false;
                    self.task.finish_agent(!self.edit_batches.is_empty());
                    self.status = match self.task.state() {
                        AgentTaskState::AwaitingCommandApproval => {
                            "Agent paused — approve or reject the command".to_owned()
                        }
                        AgentTaskState::AwaitingEditReview => {
                            "Agent paused — accept or reject the proposed edit".to_owned()
                        }
                        _ => "Ready".to_owned(),
                    };
                }
                AgentEvent::Stopped { messages } => {
                    self.flush_streaming();
                    self.conversation = messages;
                    self.busy = false;
                    self.task.cancel();
                    self.status = "Agent stopped".to_owned();
                }
                AgentEvent::Error(error) => {
                    self.flush_streaming();
                    self.busy = false;
                    self.task.fail();
                    self.status = "Agent error".to_owned();
                    self.chat.push(ChatEntry::Error(error));
                }
            }
        }
    }

    fn resume_agent(&mut self, context: &Context) {
        self.busy = true;
        self.status = format!("Waiting for {}…", self.config.model);
        let generation = self.task.begin_agent();
        let active_file = self.active.and_then(|index| {
            self.documents.get(index).map(|document| ActiveFileContext {
                path: self.workspace.display_path(&document.path),
                content: document.buffer.text().to_owned(),
            })
        });
        let mut agent_config = self.config.clone();
        agent_config.api_key = crate::agent::resolve_api_key();
        agent_config.mcp_servers = if self.workspace_trusted {
            self.mcp_store.load()
        } else {
            Vec::new()
        };
        self.agent.submit(
            agent_config,
            self.workspace.clone(),
            self.diagnostics.clone(),
            self.conversation.clone(),
            active_file,
            generation,
            context.clone(),
        );
    }

    fn request_verification(&mut self, request: CommandRequest, resume_agent: bool) {
        if self.busy {
            self.status = "Stop the current task before requesting verification".to_owned();
            return;
        }
        if self.task.pending_command().is_some() {
            self.status = "Resolve the current command approval first".to_owned();
            return;
        }
        self.task.note_command_request(request, resume_agent);
        self.center_mode = CenterMode::Command;
    }

    fn approve_command(&mut self, context: &Context) {
        if !self.edit_batches.is_empty() {
            self.status = "Accept or reject pending edits before verification".to_owned();
            return;
        }
        let Some(request) = self.task.approve_command() else {
            return;
        };
        self.busy = true;
        self.status = format!("Running {}…", request.command_line());
        self.chat.push(ChatEntry::Status(format!(
            "Approved and started `{}`.",
            request.command_line()
        )));
        let generation = self.task.generation();
        if let Err(error) = self.command.start(
            request,
            self.workspace.root().to_path_buf(),
            generation,
            context.clone(),
        ) {
            self.busy = false;
            self.task.fail();
            self.status = format!("Could not start command: {error}");
            self.chat.push(ChatEntry::Error(self.status.clone()));
        }
    }

    fn reject_command(&mut self, context: &Context) {
        let Some(request) = self.task.reject_command() else {
            return;
        };
        let resume = self.task.resume_after_command();
        self.busy = false;
        self.status = format!("Rejected {}; command did not run", request.command_line());
        self.chat.push(ChatEntry::Status(self.status.clone()));
        self.conversation.push(json!({
            "role": "user",
            "content": format!("[Editor event] The user rejected `{}`. The command did not run; do not claim verification succeeded.", request.command_line())
        }));
        self.refresh_approval_state();
        if resume {
            self.resume_agent(context);
        }
    }

    fn accept_and_verify(&mut self) {
        if self.edit_batches.len() != 1 || self.edit_batches[0].file_count() != 1 {
            self.status = "Accept & Verify requires exactly one pending edit".to_owned();
            return;
        }
        let previous_count = self.edit_batches.len();
        self.accept_proposal();
        if self.edit_batches.len() < previous_count {
            self.request_verification(
                CommandRequest::cargo_check(self.workspace.root()),
                true,
            );
        }
    }

    fn refresh_approval_state(&mut self) {
        self.task.finish_agent(!self.edit_batches.is_empty());
        self.center_mode = if self.task.pending_command().is_some() {
            CenterMode::Command
        } else if self.edit_batches.is_empty() {
            CenterMode::Code
        } else {
            CenterMode::Review
        };
    }

    fn poll_command(&mut self, context: &Context) {
        while let Ok(event) = self.command.try_recv() {
            if event.generation != self.task.generation() {
                continue;
            }
            self.busy = false;
            self.task.complete_command();
            let resume = self.task.resume_after_command();
            match event.result {
                Ok(output) => {
                    self.status = format!("Verification finished: {}", output.status_label());
                    self.chat.push(ChatEntry::Tool {
                        name: "verification".to_owned(),
                        success: output.success(),
                        output: output.display_text(),
                    });
                    self.conversation.push(json!({
                        "role": "user",
                        "content": format!("[Editor event] Approved verification finished. Use this actual result; do not invent additional checks:\n{}", output.to_json())
                    }));
                }
                Err(error) => {
                    self.status = format!("Verification failed to start: {error}");
                    self.chat.push(ChatEntry::Error(self.status.clone()));
                    self.conversation.push(json!({
                        "role": "user",
                        "content": format!("[Editor event] Approved verification failed to start: {error}")
                    }));
                }
            }
            self.refresh_approval_state();
            if resume {
                self.resume_agent(context);
            }
        }
    }

    fn flush_streaming(&mut self) {
        if !self.streaming.trim().is_empty() {
            self.chat
                .push(ChatEntry::Assistant(std::mem::take(&mut self.streaming)));
        } else {
            self.streaming.clear();
        }
    }

    fn submit_prompt(&mut self, context: &Context) {
        if self.busy {
            return;
        }
        if self.task.pending_command().is_some() {
            self.status = "Approve or reject the pending command before a new prompt".to_owned();
            return;
        }
        let prompt = self.prompt.trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        if self.config.model.trim().is_empty() {
            self.chat
                .push(ChatEntry::Error("Enter a model name first.".to_owned()));
            return;
        }

        self.prompt.clear();
        self.flush_streaming();
        self.chat.push(ChatEntry::User(prompt.clone()));
        self.conversation
            .push(json!({"role": "user", "content": prompt}));
        let active_file = self.active.and_then(|index| {
            self.documents.get(index).map(|document| ActiveFileContext {
                path: self.workspace.display_path(&document.path),
                content: document.buffer.text().to_owned(),
            })
        });
        self.busy = true;
        self.status = format!("Waiting for {}…", self.config.model);
        let generation = self.task.begin_agent();
        let mut agent_config = self.config.clone();
        agent_config.api_key = crate::agent::resolve_api_key();
        agent_config.mcp_servers = if self.workspace_trusted {
            self.mcp_store.load()
        } else {
            Vec::new()
        };
        self.agent.submit(
            agent_config,
            self.workspace.clone(),
            self.diagnostics.clone(),
            self.conversation.clone(),
            active_file,
            generation,
            context.clone(),
        );
    }

    fn open_file(&mut self, path: &Path) {
        self.open_file_internal(path, true);
    }

    fn open_file_internal(&mut self, path: &Path, record_history: bool) {
        let resolved = match self.workspace.resolve(path) {
            Ok(path) => path,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        if let Some(index) = self.documents.iter().position(|doc| doc.path == resolved) {
            if record_history && self.active != Some(index) {
                self.record_navigation();
            }
            self.active = Some(index);
            self.center_mode = CenterMode::Code;
            self.mark_session_dirty();
            return;
        }

        match self
            .workspace
            .read_file(&resolved)
            .and_then(|text| Document::new(resolved.clone(), text).map_err(|error| error.to_string()))
        {
            Ok(mut document) => {
                if record_history {
                    self.record_navigation();
                }
                self.style_new_document(&mut document);
                self.documents.push(document);
                self.active = Some(self.documents.len() - 1);
                let document = &self.documents[self.active.expect("active document was just assigned")];
                self.lsp.open_document(
                    document.path.clone(),
                    document.lsp_version(),
                    document.buffer.text().to_owned(),
                );
                self.center_mode = CenterMode::Code;
                self.status = format!("Opened {}", self.workspace.display_path(&resolved));
                self.mark_session_dirty();
            }
            Err(error) => {
                // Binary / over-limit files open as read-only previews
                // instead of failing outright (Forge 0.23).
                match large_or_binary_preview(&resolved)
                    .and_then(|text| Document::new(resolved.clone(), text).ok())
                {
                    Some(mut document) => {
                        if record_history {
                            self.record_navigation();
                        }
                        self.style_new_document(&mut document);
                        document.set_read_only(true);
                        self.documents.push(document);
                        self.active = Some(self.documents.len() - 1);
                        self.center_mode = CenterMode::Code;
                        self.status = format!(
                            "Opened read-only preview of {} (binary or larger than the 2 MiB editor limit)",
                            self.workspace.display_path(&resolved)
                        );
                        self.mark_session_dirty();
                    }
                    None => self.status = error,
                }
            }
        }
    }

    fn save_active(&mut self) {
        let Some(index) = self.active else {
            self.status = "No active file to save".to_owned();
            return;
        };
        if self.documents[index].read_only() {
            self.status =
                "This is a read-only preview (binary or large file) and cannot be saved"
                    .to_owned();
            return;
        };
        match self.documents[index].save_checked() {
            Ok(()) => {
                let path = self.documents[index].path.clone();
                self.status = format!("Saved {}", self.workspace.display_path(&path));
                let document = &self.documents[index];
                self.lsp.save_document(
                    document.path.clone(),
                    document.lsp_version(),
                    document.buffer.text().to_owned(),
                    Vec::new(),
                );
                self.clear_draft_for(&path);
                self.file_tree = self.workspace.scan_tree();
                self.git_stale = true;
            }
            Err(SaveFailure::Conflict) => {
                let path = self.documents[index].path.clone();
                self.open_save_conflict_for(path);
            }
            Err(SaveFailure::Io(error)) => self.status = format!("Save failed: {error}"),
        }
    }

    fn close_document(&mut self, index: usize) {
        if self.documents[index].dirty() {
            self.status = "Save this file before closing its tab; unsaved changes were kept.".to_owned();
            return;
        }
        let document = self.documents.remove(index);
        self.lsp.close_document(document.path.clone());
        self.clear_draft_for(&document.path);
        self.mark_session_dirty();
        self.active = match (self.active, self.documents.len()) {
            (_, 0) => None,
            (Some(active), len) if active == index => Some(index.min(len - 1)),
            (Some(active), _) if active > index => Some(active - 1),
            (active, _) => active,
        };
    }

    fn open_folder(&mut self) {
        if self.busy {
            self.status = "Stop the agent before changing workspaces".to_owned();
            return;
        }
        if self.documents.iter().any(Document::dirty) {
            self.status = "Save all edited files before changing workspaces".to_owned();
            return;
        }
        if self.task.pending_command().is_some() {
            self.status = "Resolve the pending command before changing workspaces".to_owned();
            return;
        }
        if let Some(path) = rfd::FileDialog::new()
            .set_directory(self.workspace.root())
            .pick_folder()
        {
            match Workspace::new(path) {
                Ok(workspace) => {
                    self.file_tree = workspace.scan_tree();
                    self.status = format!("Opened workspace {}", workspace.root().display());
                    self.agent.stop();
                    self.command.stop();
                    self.reset_git_state();
                    self.save_conflict = None;
                    self.explorer_create = None;
                    self.explorer_create_input.clear();
                    self.explorer_rename = None;
                    self.explorer_rename_input.clear();
                    self.explorer_delete_confirm = None;
                    self.draft_seen.clear();
                    self.draft_written.clear();
                    self.find_current = None;
                    self.pending_selection = None;
                    self.terminal.stop();
                    self.terminal_output.clear();
                    self.terminal_input.clear();
                    self.terminal_status.clear();
                    self.analyzer.stop();
                    self.analyzer_report = self.analyzer_store.load_latest(&workspace);
                    self.analyzer_trend = match (
                        self.analyzer_store.load_previous(&workspace),
                        &self.analyzer_report,
                    ) {
                        (Some(previous), Some(current)) => {
                            Some(trend_between(&previous, current))
                        }
                        _ => None,
                    };
                    self.analyzer_status = self
                        .analyzer_report
                        .as_ref()
                        .map(|report| format!("Saved snapshot • {}", report.generated_label))
                        .unwrap_or_else(|| "Not run".to_owned());
                    self.summary_status.clear();
                    self.task.reset_session();
                    self.nav_back.clear();
                    self.nav_forward.clear();
                    self.lsp_restart_attempts = 0;
                    self.next_lsp_restart = None;
                    self.quick_open_open = false;
                    self.palette_open = false;
                    self.search_results.clear();
                    self.search_status.clear();
                    let trusted = self.trust_store.is_trusted(workspace.root());
                    self.lsp.set_trusted(trusted, false);
                    self.workspace_trusted = trusted;
                    self.trust_prompt_dismissed = false;
                    self.lsp.set_workspace(workspace.root().to_path_buf());
                    self.checkpoints = self.checkpoint_store.list(&workspace);
                    self.workspace = workspace;
                    self.workspace.set_indexing_allowed(trusted);
                    self.reset_run_for_workspace();
                    self.reset_debug_for_workspace();
                    self.draft_recovery =
                        recoverable_drafts(&self.draft_store, &self.workspace);
                    self.documents.clear();
                    self.cursor_location = None;
                    self.clear_semantic_state();
                    self.active = None;
                    self.edit_batches.clear();
                    self.conversation.clear();
                    self.chat.clear();
                    self.chat.push(ChatEntry::Status(
                        "New workspace opened. Agent history was reset.".to_owned(),
                    ));
                    self.center_mode = CenterMode::Code;
                    self.mark_session_dirty();
                }
                Err(error) => self.status = error,
            }
        }
    }

    fn accept_proposal(&mut self) {
        if self.busy {
            self.status = "Wait for the current agent or verification task before accepting edits".to_owned();
            return;
        }
        let Some(batch) = self.edit_batches.first().cloned() else {
            return;
        };
        let result = {
            let mut io = EditorBatchIo {
                workspace: &self.workspace,
                documents: &self.documents,
            };
            apply_batch(&mut io, &batch)
        };
        if let Err(error) = result {
            self.status = format!("Could not apply batch: {error}");
            self.chat.push(ChatEntry::Error(self.status.clone()));
            return;
        }

        let mut editor_error = None;
        for proposal in &batch.proposals {
            let open_index = self
                .documents
                .iter()
                .position(|document| document.path == proposal.path);
            if proposal.delete {
                if let Some(index) = open_index {
                    let document = self.documents.remove(index);
                    self.lsp.close_document(document.path);
                    self.active = match (self.active, self.documents.len()) {
                        (_, 0) => None,
                        (Some(active), len) if active == index => Some(index.min(len - 1)),
                        (Some(active), _) if active > index => Some(active - 1),
                        (active, _) => active,
                    };
                }
                continue;
            }

            match open_index {
                Some(index) => {
                    let document = &mut self.documents[index];
                    document.replace_all(&proposal.proposed);
                    if let Err(error) = document.refresh_syntax() {
                        editor_error = Some(error.to_string());
                    }
                    document.mark_clean();
                    self.active = Some(index);
                    let edits = document.take_lsp_edits();
                    self.lsp.change_document(
                        document.path.clone(),
                        document.lsp_version(),
                        document.buffer.text().to_owned(),
                        edits,
                    );
                    self.lsp.save_document(
                        document.path.clone(),
                        document.lsp_version(),
                        document.buffer.text().to_owned(),
                        Vec::new(),
                    );
                }
                None => match Document::new(proposal.path.clone(), proposal.proposed.clone()) {
                    Ok(mut document) => {
                        self.style_new_document(&mut document);
                        self.documents.push(document);
                        self.active = Some(self.documents.len() - 1);
                        let document = &self.documents[self.active.expect("active document was just assigned")];
                        self.lsp.open_document(
                            document.path.clone(),
                            document.lsp_version(),
                            document.buffer.text().to_owned(),
                        );
                        self.lsp.save_document(
                            document.path.clone(),
                            document.lsp_version(),
                            document.buffer.text().to_owned(),
                            Vec::new(),
                        );
                    }
                    Err(error) => editor_error = Some(error.to_string()),
                },
            }
        }

        self.edit_batches.remove(0);
        for proposal in &batch.proposals {
            self.clear_draft_for(&proposal.path);
        }
        self.file_tree = self.workspace.scan_tree();
        if let Err(error) = self.checkpoint_store.capture(&self.workspace, &batch) {
            self.chat.push(ChatEntry::Error(format!(
                "Batch was applied, but checkpoint capture failed: {error}"
            )));
        }
        self.checkpoints = self.checkpoint_store.list(&self.workspace);
        self.mark_session_dirty();
        self.refresh_approval_state();
        self.status = editor_error.map_or_else(
            || format!("Accepted and saved {}", batch.summary()),
            |error| format!("Batch was saved, but an editor refresh failed: {error}"),
        );
        self.chat.push(ChatEntry::Status(format!(
            "Accepted and saved {}. Checkpoint captured when available.",
            batch.summary()
        )));
        self.conversation.push(json!({
            "role": "user",
            "content": format!("[Editor event] The user accepted and saved the edit batch for `{}`.", batch.summary())
        }));
    }

    fn reject_proposal(&mut self) {
        if self.busy {
            self.status = "Wait for the current agent or verification task before rejecting edits".to_owned();
            return;
        }
        let Some(batch) = self.edit_batches.first().cloned() else {
            return;
        };
        self.edit_batches.remove(0);
        self.refresh_approval_state();
        self.status = format!("Rejected {}; no files were changed", batch.summary());
        self.chat.push(ChatEntry::Status(format!(
            "Rejected `{}`. No changes were written.",
            batch.summary()
        )));
        self.conversation.push(json!({
            "role": "user",
            "content": format!("[Editor event] The user rejected the edit batch for `{}`; do not assume any part of it was applied.", batch.summary())
        }));
    }

    fn show_toolbar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Open Folder").clicked() {
                    self.open_folder();
                }
                if ui.button("Save  ⌘S").clicked() {
                    self.save_active();
                }
                if ui.button("Refresh Files").clicked() {
                    self.file_tree = self.workspace.scan_tree();
                }
                if ui.button("Quick Open  ⌘P").clicked() {
                    self.open_quick_open();
                }
                if ui.button("Search").clicked() {
                    self.center_mode = CenterMode::Search;
                }
                if ui.button("Commands  ⌘⇧P").clicked() {
                    self.open_palette();
                }
                if ui.button("Run Checks").clicked() {
                    self.request_verification(
                        CommandRequest::cargo_check(self.workspace.root()),
                        false,
                    );
                }
                if ui.button("Run Tests").clicked() {
                    self.request_verification(
                        CommandRequest::cargo_test(self.workspace.root()),
                        false,
                    );
                }
                if ui.button("Checkpoints").clicked() {
                    self.checkpoints = self.checkpoint_store.list(&self.workspace);
                    self.center_mode = CenterMode::Checkpoints;
                }
                if ui.button("Analyze").clicked() {
                    self.start_analysis();
                }
                if ui.button("Setup").clicked() {
                    self.center_mode = CenterMode::Setup;
                    if self.setup_checks.is_none() && !self.setup.is_checking() {
                        self.setup
                            .submit_check(self.config.host.clone(), ui.ctx().clone());
                    }
                }
                if ui.button("Run").clicked() {
                    self.center_mode = CenterMode::Run;
                }
                if ui.button("Settings").clicked() {
                    self.center_mode = CenterMode::Settings;
                }
                if ui.button("Debug").clicked() {
                    self.center_mode = CenterMode::Debug;
                }
                if ui.button("Git").clicked() {
                    self.center_mode = CenterMode::Git;
                    self.git_stale = true;
                }
                if ui.button("Terminal  ⌘`").clicked() {
                    self.terminal_open = !self.terminal_open;
                }
                if ui
                    .selectable_label(self.show_file_panel, "Explorer")
                    .on_hover_text("Toggle explorer panel (⌘B)")
                    .clicked()
                {
                    self.show_file_panel = !self.show_file_panel;
                    self.mark_session_dirty();
                }
                if ui
                    .selectable_label(self.show_agent_panel, "Agent")
                    .on_hover_text("Toggle agent panel (⌘⇧B)")
                    .clicked()
                {
                    self.show_agent_panel = !self.show_agent_panel;
                    self.mark_session_dirty();
                }
                let problem_count = read_store(&self.diagnostics).problem_count();
                if ui
                    .button(format!("Problems ({problem_count})"))
                    .clicked()
                {
                    self.show_problems = !self.show_problems;
                    self.mark_session_dirty();
                }
                if ui.button("Restart LSP").clicked() {
                    self.restart_lsp();
                }
                ui.separator();
                ui.label(
                    RichText::new(self.workspace.root().display().to_string())
                        .color(Color32::from_rgb(145, 155, 175)),
                );
            });
        });
    }

    fn show_file_panel(&mut self, ui: &mut egui::Ui) {
        if !self.show_file_panel {
            return;
        }
        let mut clicked: Option<PathBuf> = None;
        let mut action: Option<ExplorerAction> = None;
        // Inline-input state is edited on clones inside the panel closure
        // and written back afterwards (keeps the closure borrow simple).
        let create_kind = self.explorer_create;
        let mut create_input = self.explorer_create_input.clone();
        let mut create_focus = self.explorer_create_focus;
        let mut rename_input = self.explorer_rename_input.clone();
        let mut rename_focus = self.explorer_rename_focus;
        let mut submit_create = false;
        let mut cancel_create = false;
        let mut submit_rename = false;
        let mut cancel_rename = false;
        let root = self.workspace.root().to_path_buf();
        egui::Panel::left("file_panel")
            .default_size(self.file_panel_width)
            .min_size(165.0)
            .max_size(400.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("EXPLORER");
                    if ui.small_button("New File").clicked() {
                        action = Some(ExplorerAction::NewHere {
                            dir: root.clone(),
                            kind: ExplorerCreateKind::File,
                        });
                    }
                    if ui.small_button("New Folder").clicked() {
                        action = Some(ExplorerAction::NewHere {
                            dir: root.clone(),
                            kind: ExplorerCreateKind::Folder,
                        });
                    }
                });
                ui.separator();
                if let Some(kind) = create_kind {
                    ui.horizontal(|ui| {
                        let response = ui.add(
                            TextEdit::singleline(&mut create_input)
                                .hint_text(match kind {
                                    ExplorerCreateKind::File => "path/new-file.txt",
                                    ExplorerCreateKind::Folder => "path/new-folder",
                                })
                                .desired_width(140.0),
                        );
                        if create_focus {
                            response.request_focus();
                            create_focus = false;
                        }
                        if ui.small_button("Create").clicked() {
                            submit_create = true;
                        }
                        if ui.small_button("✕").clicked() {
                            cancel_create = true;
                        }
                        if response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter))
                        {
                            submit_create = true;
                        }
                    });
                }
                if self.explorer_rename.is_some() {
                    ui.horizontal(|ui| {
                        let response = ui.add(
                            TextEdit::singleline(&mut rename_input)
                                .hint_text("new name")
                                .desired_width(140.0),
                        );
                        if rename_focus {
                            response.request_focus();
                            rename_focus = false;
                        }
                        if ui.small_button("Rename").clicked() {
                            submit_rename = true;
                        }
                        if response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter))
                        {
                            submit_rename = true;
                        }
                        if ui.small_button("✕").clicked() {
                            cancel_rename = true;
                        }
                    });
                }
                ScrollArea::both()
                    .id_salt("file_tree_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        Self::show_file_node(
                            ui,
                            &self.file_tree,
                            self.active.and_then(|index| self.documents.get(index)),
                            &mut clicked,
                            &mut action,
                            0,
                        );
                    });
            });
        self.explorer_create_input = create_input;
        self.explorer_create_focus = create_focus;
        self.explorer_rename_input = rename_input;
        self.explorer_rename_focus = rename_focus;

        if let Some(path) = clicked {
            self.open_file(&path);
        }
        if cancel_create {
            self.explorer_create = None;
            self.explorer_create_input.clear();
        }
        if submit_create {
            if let Some(kind) = create_kind {
                self.submit_explorer_create(kind, &self.explorer_create_input.clone());
            }
        }
        if cancel_rename {
            self.explorer_rename = None;
            self.explorer_rename_input.clear();
        }
        if submit_rename {
            self.submit_explorer_rename();
        }
        if let Some(action) = action {
            self.execute_explorer_action(action);
        }
    }

    fn submit_explorer_create(&mut self, kind: ExplorerCreateKind, input: &str) {
        let result = match kind {
            ExplorerCreateKind::File => self.workspace.create_file(input),
            ExplorerCreateKind::Folder => self.workspace.create_dir(input),
        };
        match result {
            Ok(created) => {
                self.explorer_create = None;
                self.explorer_create_input.clear();
                self.file_tree = self.workspace.scan_tree();
                self.git_stale = true;
                self.mark_session_dirty();
                let display = self.workspace.display_path(&created);
                match kind {
                    ExplorerCreateKind::File => {
                        self.status = format!("Created file {display}");
                        self.open_file(&created);
                    }
                    ExplorerCreateKind::Folder => {
                        self.status = format!("Created folder {display}");
                    }
                }
            }
            Err(error) => self.status = error,
        }
    }

    fn submit_explorer_rename(&mut self) {
        let Some(original) = self.explorer_rename.clone() else {
            return;
        };
        let name = self.explorer_rename_input.trim().to_owned();
        let valid_name = !name.is_empty()
            && !name.contains('/')
            && !name.contains('\\')
            && {
                let mut components = Path::new(&name).components();
                matches!(components.next(), Some(std::path::Component::Normal(_)))
                    && components.next().is_none()
            };
        if !valid_name {
            self.status = "Enter a plain new name (no path separators)".to_owned();
            return;
        }
        let Some(parent) = original.parent().map(Path::to_path_buf) else {
            self.status = "This path cannot be renamed".to_owned();
            return;
        };
        let target = parent.join(&name);
        // Remember open-document LSP identities before the rename.
        let affected: Vec<(PathBuf, PathBuf, String, i64)> = self
            .documents
            .iter()
            .filter(|doc| doc.path == original || doc.path.starts_with(&original))
            .map(|doc| {
                let new_path = if doc.path == original {
                    target.clone()
                } else {
                    target
                        .join(doc.path.strip_prefix(&original).unwrap_or(&doc.path))
                };
                (
                    doc.path.clone(),
                    new_path,
                    doc.buffer.text().to_owned(),
                    doc.lsp_version(),
                )
            })
            .collect();
        match self.workspace.rename_path(&original, &target) {
            Ok(new_path) => {
                for document in &mut self.documents {
                    if document.path == original {
                        document.path = new_path.clone();
                    } else if let Ok(relative) = document.path.strip_prefix(&original) {
                        document.path = new_path.join(relative);
                    }
                }
                for (old_path, new_doc_path, text, version) in affected {
                    self.lsp.close_document(old_path);
                    self.lsp
                        .open_document(new_doc_path, version, text);
                }
                self.explorer_rename = None;
                self.explorer_rename_input.clear();
                self.file_tree = self.workspace.scan_tree();
                self.git_stale = true;
                self.mark_session_dirty();
                self.status = format!(
                    "Renamed {} to {}",
                    self.workspace.display_path(&original),
                    self.workspace.display_path(&new_path)
                );
            }
            Err(error) => self.status = error,
        }
    }

    fn execute_explorer_action(&mut self, action: ExplorerAction) {
        match action {
            ExplorerAction::Open(path) => self.open_file(&path),
            ExplorerAction::NewHere { dir, kind } => {
                self.explorer_create = Some(kind);
                let prefix = self.workspace.display_path(&dir);
                self.explorer_create_input = if prefix == "." || prefix.is_empty() {
                    String::new()
                } else {
                    format!("{prefix}/")
                };
                self.explorer_create_focus = true;
            }
            ExplorerAction::Rename(path) => {
                if self.documents.iter().any(|doc| {
                    (doc.path == path || doc.path.starts_with(&path)) && doc.dirty()
                }) {
                    self.status =
                        "Save the open unsaved file(s) under this path before renaming it"
                            .to_owned();
                    return;
                }
                self.explorer_rename_input = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.explorer_rename = Some(path);
                self.explorer_rename_focus = true;
            }
            ExplorerAction::Delete(path) => {
                if self.documents.iter().any(|doc| {
                    (doc.path == path || doc.path.starts_with(&path)) && doc.dirty()
                }) {
                    self.status =
                        "Save the open unsaved file(s) under this path before deleting it"
                            .to_owned();
                    return;
                }
                self.explorer_delete_confirm = Some(path);
            }
        }
    }

    fn show_file_node(
        ui: &mut egui::Ui,
        node: &FileNode,
        active: Option<&Document>,
        clicked: &mut Option<PathBuf>,
        action: &mut Option<ExplorerAction>,
        depth: usize,
    ) {
        if node.is_dir {
            let header = egui::CollapsingHeader::new(&node.name)
                .id_salt(&node.path)
                .default_open(depth < 2)
                .show(ui, |ui| {
                    for child in &node.children {
                        Self::show_file_node(ui, child, active, clicked, action, depth + 1);
                    }
                });
            let dir_path = node.path.clone();
            let is_root = depth == 0;
            header.header_response.context_menu(|ui| {
                if ui.button("New File here…").clicked() {
                    *action = Some(ExplorerAction::NewHere {
                        dir: dir_path.clone(),
                        kind: ExplorerCreateKind::File,
                    });
                }
                if ui.button("New Folder here…").clicked() {
                    *action = Some(ExplorerAction::NewHere {
                        dir: dir_path.clone(),
                        kind: ExplorerCreateKind::Folder,
                    });
                }
                if !is_root {
                    ui.separator();
                    if ui.button("Rename…").clicked() {
                        *action = Some(ExplorerAction::Rename(dir_path.clone()));
                    }
                    if ui.button("Delete…").clicked() {
                        *action = Some(ExplorerAction::Delete(dir_path.clone()));
                    }
                }
            });
        } else {
            let selected = active.is_some_and(|document| document.path == node.path);
            let response = ui.selectable_label(selected, &node.name);
            if response.clicked() {
                *clicked = Some(node.path.clone());
            }
            let file_path = node.path.clone();
            response.context_menu(|ui| {
                if ui.button("Open").clicked() {
                    *action = Some(ExplorerAction::Open(file_path.clone()));
                }
                if ui.button("Rename…").clicked() {
                    *action = Some(ExplorerAction::Rename(file_path.clone()));
                }
                ui.separator();
                if ui.button("Delete…").clicked() {
                    *action = Some(ExplorerAction::Delete(file_path.clone()));
                }
            });
        }
    }

    fn show_problems_panel(&mut self, ui: &mut egui::Ui) {
        if !self.show_problems {
            return;
        }
        let (status, pending, problems) = {
            let diagnostics = read_store(&self.diagnostics);
            (
                diagnostics.status(),
                diagnostics.publication_pending(None),
                diagnostics.problems(None, SeverityFilter::All, 500),
            )
        };
        let mut navigation = None;
        egui::Panel::bottom("problems_panel")
            .default_size(self.problems_height)
            .min_size(85.0)
            .max_size(350.0)
            .resizable(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(format!("Problems ({})", problems.len()));
                    ui.separator();
                    ui.label(format!(
                        "{}: {}",
                        self.lsp.server_label(),
                        status.label()
                    ));
                    if status.is_running() && pending {
                        ui.spinner();
                        ui.label("updating");
                    }
                });
                if let LspStatus::Failed(error) = &status {
                    ui.colored_label(Color32::from_rgb(240, 130, 140), error);
                }
                ui.separator();
                if problems.is_empty() {
                    ui.label(if status.is_running() {
                        "No published diagnostics."
                    } else {
                        "Diagnostics are unavailable while the language server is not running."
                    });
                }
                if !self.lsp_logs.is_empty() {
                    egui::CollapsingHeader::new("LSP log").show(ui, |ui| {
                        for message in self.lsp_logs.iter().rev().take(5) {
                            ui.label(RichText::new(message).small().monospace());
                        }
                    });
                }
                ScrollArea::vertical()
                    .id_salt("problems_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for problem in &problems {
                            let severity = problem
                                .diagnostic
                                .severity
                                .unwrap_or(lsp_types::DiagnosticSeverity::ERROR);
                            let color = if severity == lsp_types::DiagnosticSeverity::ERROR {
                                Color32::from_rgb(240, 130, 140)
                            } else if severity == lsp_types::DiagnosticSeverity::WARNING {
                                Color32::from_rgb(229, 192, 123)
                            } else {
                                Color32::from_rgb(110, 175, 240)
                            };
                            let pending = if problem.pending() { "  [pending]" } else { "" };
                            let text = format!(
                                "{}:{}:{}  {}{}\n{}",
                                self.workspace.display_path(&problem.path),
                                problem.diagnostic.range.start.line + 1,
                                problem.diagnostic.range.start.character + 1,
                                format!("{severity:?}").to_ascii_lowercase(),
                                pending,
                                problem.diagnostic.message
                            );
                            if ui
                                .selectable_label(false, RichText::new(text).color(color))
                                .clicked()
                            {
                                navigation = Some(problem.clone());
                            }
                        }
                    });
            });
        if let Some(problem) = navigation {
            let target = DefinitionTarget {
                path: problem.path,
                range: problem.diagnostic.range,
                selection_range: problem.diagnostic.range,
                encoding: problem.encoding,
            };
            self.open_location(&target, ui.ctx());
        }
    }

    fn show_center(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            self.show_tabs(ui);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.center_mode, CenterMode::Code, "Code");
                let review_label = if self.edit_batches.is_empty() {
                    "Review".to_owned()
                } else {
                    format!("Review ({})", self.edit_batches.len())
                };
                ui.add_enabled_ui(!self.edit_batches.is_empty(), |ui| {
                    ui.selectable_value(&mut self.center_mode, CenterMode::Review, review_label);
                });
                ui.add_enabled_ui(self.task.pending_command().is_some(), |ui| {
                    ui.selectable_value(&mut self.center_mode, CenterMode::Command, "Verify");
                });
                ui.selectable_value(&mut self.center_mode, CenterMode::Search, "Search");
                ui.selectable_value(&mut self.center_mode, CenterMode::Checkpoints, "Checkpoints");
                ui.selectable_value(&mut self.center_mode, CenterMode::Analyzer, "Analyzer");
                ui.selectable_value(&mut self.center_mode, CenterMode::Setup, "Setup");
                ui.selectable_value(&mut self.center_mode, CenterMode::Run, "Run");
                ui.selectable_value(&mut self.center_mode, CenterMode::Settings, "Settings");
                ui.selectable_value(&mut self.center_mode, CenterMode::Debug, "Debug");
                if ui
                    .selectable_value(&mut self.center_mode, CenterMode::Git, "Git")
                    .clicked()
                {
                    self.git_stale = true;
                }
            });
            ui.separator();

            match self.center_mode {
                CenterMode::Code => self.show_editor(ui),
                CenterMode::Review => self.show_review(ui),
                CenterMode::Command => self.show_command_approval(ui),
                CenterMode::Checkpoints => self.show_checkpoints(ui),
                CenterMode::Search => self.show_search(ui),
                CenterMode::Analyzer => self.show_analyzer(ui),
                CenterMode::Setup => self.show_setup(ui),
                CenterMode::Run => self.show_run(ui),
                CenterMode::Settings => self.show_settings(ui),
                CenterMode::Debug => self.show_debug(ui),
                CenterMode::Git => self.show_git(ui),
            }
        });
    }

    fn show_tabs(&mut self, ui: &mut egui::Ui) {
        let mut close = None;
        let mut tab_clicked = false;
        ScrollArea::horizontal()
            .id_salt("document_tabs")
            .max_height(35.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (index, document) in self.documents.iter().enumerate() {
                        let name = document
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy())
                            .unwrap_or_default();
                        let label = if document.dirty() {
                            format!("{name} •")
                        } else {
                            name.into_owned()
                        };
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                if ui.selectable_label(self.active == Some(index), label).clicked() {
                                    self.active = Some(index);
                                    tab_clicked = true;
                                }
                                if ui.small_button("×").on_hover_text("Close tab").clicked() {
                                    close = Some(index);
                                }
                            });
                        });
                    }
                });
            });
        if tab_clicked {
            self.mark_session_dirty();
        }
        if let Some(index) = close {
            self.close_document(index);
        }
    }

    fn toggle_find(&mut self, replace_mode: bool) {
        if self.active.is_none() {
            self.status = "Open a file before searching in it".to_owned();
            return;
        }
        self.center_mode = CenterMode::Code;
        self.find_replace_mode = replace_mode;
        if !self.find_open {
            self.find_open = true;
            self.find_status.clear();
        }
        self.find_focus_query = !replace_mode;
        self.find_focus_replace = replace_mode;
    }

    fn toggle_goto(&mut self) {
        if self.active.is_none() {
            self.status = "Open a file before going to a line".to_owned();
            return;
        }
        self.center_mode = CenterMode::Code;
        self.goto_open = true;
        self.goto_focus = true;
        self.goto_error = None;
    }

    fn close_find_bars(&mut self, context: &Context) {
        self.find_open = false;
        self.goto_open = false;
        if let Some(index) = self.active {
            let path = self.documents[index].path.clone();
            let editor_id = egui::Id::unique(("code_editor", &path));
            context.memory_mut(|memory| memory.request_focus(editor_id));
        }
    }

    fn current_find_matches(&mut self) -> Vec<FindMatch> {
        let Some(index) = self.active else {
            return Vec::new();
        };
        let (path, revision) = {
            let document = &self.documents[index];
            (document.path.clone(), document.buffer.revision())
        };
        let key = (
            path,
            revision,
            self.find_query.clone(),
            self.find_case_sensitive,
        );
        if self.find_cache_key.as_ref() == Some(&key) {
            return self.find_cache.clone();
        }
        let text = self.documents[index].buffer.text().to_owned();
        let matches = crate::find::find_matches(&text, &self.find_query, self.find_case_sensitive);
        self.find_cache = matches.clone();
        self.find_cache_key = Some(key);
        self.find_current = None;
        matches
    }

    fn find_cursor_char(&self) -> usize {
        let Some(index) = self.active else {
            return 0;
        };
        let path = &self.documents[index].path;
        if let Some((pending_path, start, _)) = &self.pending_selection {
            if pending_path == path {
                return *start;
            }
        }
        match &self.cursor_location {
            Some(location) if &location.path == path => location.char_index,
            _ => 0,
        }
    }

    fn jump_to_match(&mut self, match_index: usize, matches: &[FindMatch]) {
        let Some(index) = self.active else {
            return;
        };
        let Some(matched) = matches.get(match_index) else {
            return;
        };
        self.record_navigation();
        self.pending_cursor = None;
        self.pending_selection = Some((
            self.documents[index].path.clone(),
            matched.start,
            matched.end,
        ));
        self.find_current = Some(match_index);
        self.find_status.clear();
    }

    fn find_step(&mut self, forward: bool) {
        let matches = self.current_find_matches();
        if matches.is_empty() {
            self.find_current = None;
            self.find_status = if self.find_query.is_empty() {
                "Type text to search in this file".to_owned()
            } else {
                format!("No results for “{}”", self.find_query)
            };
            return;
        }
        let cursor = self.find_cursor_char();
        if let Some(index) =
            crate::find::step_match(&matches, self.find_current, cursor, forward, true)
        {
            self.jump_to_match(index, &matches);
        }
    }

    fn after_find_edit(&mut self, index: usize) {
        let (path, version, text, edits) = {
            let document = &mut self.documents[index];
            let _ = document.refresh_syntax();
            (
                document.path.clone(),
                document.lsp_version(),
                document.buffer.text().to_owned(),
                document.take_lsp_edits(),
            )
        };
        self.clear_semantic_state();
        self.lsp.change_document(path, version, text, edits);
    }

    fn match_for_replace(&mut self) -> Option<FindMatch> {
        let matches = self.current_find_matches();
        if matches.is_empty() {
            self.find_status = format!("No results for “{}”", self.find_query);
            return None;
        }
        if let Some(index) = self.find_current {
            if let Some(matched) = matches.get(index) {
                return Some(*matched);
            }
        }
        let cursor = self.find_cursor_char();
        if let Some(position) = matches
            .iter()
            .position(|m| cursor >= m.start && cursor < m.end)
        {
            self.find_current = Some(position);
            return Some(matches[position]);
        }
        let index = crate::find::step_match(&matches, None, cursor, true, true)?;
        self.jump_to_match(index, &matches);
        Some(matches[index])
    }

    fn replace_current(&mut self) {
        let Some(matched) = self.match_for_replace() else {
            return;
        };
        let Some(index) = self.active else {
            return;
        };
        let replacement = self.find_replace.clone();
        {
            let document = &mut self.documents[index];
            document
                .buffer
                .delete_char_range(CharIndex(matched.start)..CharIndex(matched.end));
            document
                .buffer
                .insert_text(&replacement, CharIndex(matched.start));
            document.mark_dirty();
            document.bump_lsp_version();
        }
        self.after_find_edit(index);
        let path = self.documents[index].path.clone();
        self.pending_selection = Some((
            path,
            matched.start,
            matched.start + replacement.chars().count(),
        ));
        let matches = self.current_find_matches();
        self.find_current = matches.iter().position(|m| m.start == matched.start);
        self.find_status = if matches.is_empty() {
            "Replaced 1 occurrence; none left".to_owned()
        } else {
            String::new()
        };
    }

    fn replace_all_in_file(&mut self) {
        let Some(index) = self.active else {
            return;
        };
        if self.find_query.is_empty() {
            self.find_status = "Type text to search in this file".to_owned();
            return;
        }
        let text = self.documents[index].buffer.text().to_owned();
        let matches_before =
            crate::find::find_matches(&text, &self.find_query, self.find_case_sensitive);
        let Some(first) = matches_before.first() else {
            self.find_status = format!("No results for “{}”", self.find_query);
            self.find_current = None;
            return;
        };
        let first_start = first.start;
        let (new_text, count) =
            crate::find::replace_all_text(&text, &self.find_query, &self.find_replace, self.find_case_sensitive);
        if count == 0 {
            return;
        }
        let replacement_len = self.find_replace.chars().count();
        self.documents[index].buffer.replace_all(&new_text);
        self.documents[index].mark_dirty();
        self.documents[index].bump_lsp_version();
        self.after_find_edit(index);
        let path = self.documents[index].path.clone();
        self.pending_selection = Some((path, first_start, first_start + replacement_len));
        let matches = self.current_find_matches();
        self.find_current = matches.iter().position(|m| m.start == first_start);
        self.find_status = format!("Replaced {count} occurrence(s)");
    }

    fn submit_goto(&mut self, context: &Context) {
        let Some(index) = self.active else {
            return;
        };
        let Some((line, column)) = crate::find::parse_goto(&self.goto_input) else {
            self.goto_error = Some("Enter a line like 12 or 12:5".to_owned());
            return;
        };
        let document = &self.documents[index];
        let char_index = crate::find::goto_char_index(document.buffer.text(), line, column);
        let path = document.path.clone();
        self.record_navigation();
        self.pending_selection = None;
        self.pending_cursor = Some((path.clone(), char_index));
        self.goto_open = false;
        self.goto_error = None;
        let editor_id = egui::Id::unique(("code_editor", &path));
        context.memory_mut(|memory| memory.request_focus(editor_id));
        self.status = format!("Line {line}");
    }

    fn show_find_bar(&mut self, ui: &mut egui::Ui) {
        if !self.find_open && !self.goto_open {
            return;
        }
        if self.active.is_none() {
            return;
        }
        let mut step: Option<bool> = None;
        let mut replace_one = false;
        let mut replace_all = false;
        let mut close = false;
        let mut submit_goto = false;

        if self.goto_open {
            ui.horizontal(|ui| {
                ui.label("Go to line:");
                let response = ui.add(
                    TextEdit::singleline(&mut self.goto_input)
                        .hint_text("12 or 12:5")
                        .desired_width(140.0),
                );
                if self.goto_focus {
                    response.request_focus();
                    self.goto_focus = false;
                }
                if (response.has_focus() || response.lost_focus())
                    && ui.input(|input| input.key_pressed(egui::Key::Enter))
                {
                    submit_goto = true;
                }
                if ui.small_button("Go").clicked() {
                    submit_goto = true;
                }
                if ui.small_button("✕").clicked() {
                    close = true;
                }
                if let Some(error) = &self.goto_error {
                    ui.label(RichText::new(error).color(Color32::from_rgb(220, 110, 110)));
                }
            });
            ui.separator();
        }

        if self.find_open {
            // Seed the query from the editor selection on first open.
            if self.find_focus_query && self.find_query.is_empty() {
                if let Some(index) = self.active {
                    let path = self.documents[index].path.clone();
                    let editor_id = egui::Id::unique(("code_editor", &path));
                    if let Some(state) =
                        egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id)
                    {
                        if let Some(range) = state.cursor.char_range() {
                            let sorted = range.as_sorted_char_range();
                            let (start, end) = (sorted.start.0, sorted.end.0);
                            if end > start && end - start <= 200 {
                                let text = self.documents[index].buffer.text();
                                let seed: String =
                                    text.chars().skip(start).take(end - start).collect();
                                if !seed.contains('\n') {
                                    self.find_query = seed;
                                }
                            }
                        }
                    }
                }
            }
            let matches = self.current_find_matches();
            let count_label = if matches.is_empty() {
                if self.find_query.is_empty() {
                    String::new()
                } else {
                    "No results".to_owned()
                }
            } else {
                match self.find_current {
                    Some(index) if index < matches.len() => {
                        format!("{}/{}", index + 1, matches.len())
                    }
                    _ => format!("{} match(es)", matches.len()),
                }
            };
            let mut toggle_case = false;
            ui.horizontal(|ui| {
                let response = ui.add(
                    TextEdit::singleline(&mut self.find_query)
                        .hint_text("Find in file")
                        .desired_width(240.0),
                );
                if self.find_focus_query {
                    response.request_focus();
                    self.find_focus_query = false;
                }
                if response.has_focus() || response.lost_focus() {
                    let shift = ui.input(|input| input.modifiers.shift);
                    if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                        step = Some(!shift);
                    }
                }
                ui.label(count_label);
                if ui
                    .small_button("↑")
                    .on_hover_text("Previous match (Shift+Enter)")
                    .clicked()
                {
                    step = Some(false);
                }
                if ui
                    .small_button("↓")
                    .on_hover_text("Next match (Enter)")
                    .clicked()
                {
                    step = Some(true);
                }
                if ui
                    .selectable_label(self.find_case_sensitive, "Aa")
                    .on_hover_text("Case sensitive")
                    .clicked()
                {
                    toggle_case = true;
                }
                if ui.small_button("✕").on_hover_text("Close (Esc)").clicked() {
                    close = true;
                }
            });
            if toggle_case {
                self.find_case_sensitive = !self.find_case_sensitive;
                self.find_current = None;
            }
            if self.find_replace_mode {
                ui.horizontal(|ui| {
                    let response = ui.add(
                        TextEdit::singleline(&mut self.find_replace)
                            .hint_text("Replace with")
                            .desired_width(240.0),
                    );
                    if self.find_focus_replace {
                        response.request_focus();
                        self.find_focus_replace = false;
                    }
                    if (response.has_focus() || response.lost_focus())
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        replace_one = true;
                    }
                    if ui.small_button("Replace").clicked() {
                        replace_one = true;
                    }
                    if ui.small_button("Replace All").clicked() {
                        replace_all = true;
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Enter: next · Shift+Enter: previous (wraps) · Esc: close")
                        .small()
                        .color(Color32::from_rgb(145, 155, 175)),
                );
                if !self.find_status.is_empty() {
                    ui.label(RichText::new(&self.find_status).small());
                }
            });
        }

        if submit_goto {
            self.submit_goto(ui.ctx());
        } else if close {
            self.close_find_bars(ui.ctx());
        } else if let Some(forward) = step {
            self.find_step(forward);
        } else if replace_one {
            self.replace_current();
        } else if replace_all {
            self.replace_all_in_file();
        }
    }

    fn show_editor(&mut self, ui: &mut egui::Ui) {
        let Some(index) = self.active else {
            ui.centered_and_justified(|ui| {
                ui.vertical(|ui| {
                    ui.heading("Forge");
                    ui.label("Open a file from the explorer, then ask the agent to inspect or change it.");
                    ui.add_space(8.0);
                    ui.label("⌘S save  •  ⌘F find  •  ⌘G go to line  •  F12 definition  •  Ctrl-Space completion  •  ⌘↵ send");
                });
            });
            return;
        };

        self.show_find_bar(ui);

        let mut definition = false;
        let mut hover = false;
        let mut completion = false;
        let mut back = false;
        let mut forward = false;
        let mut find_toggle = false;
        let mut split_toggle = false;
        let document = &mut self.documents[index];
        let mut decorations: Vec<DiagnosticDecoration> = {
            let store = read_store(&self.diagnostics);
            store
                .problems(Some(&document.path), SeverityFilter::All, 500)
                .iter()
                .map(|problem| {
                    let rope = document.buffer.rope();
                    let start = position_to_char(rope, problem.diagnostic.range.start, &problem.encoding);
                    let mut end = position_to_char(rope, problem.diagnostic.range.end, &problem.encoding);
                    if end <= start {
                        end = (start + 1).min(rope.len_chars());
                    }
                    let color = match problem.diagnostic.severity.unwrap_or(DiagnosticSeverity::ERROR) {
                        DiagnosticSeverity::ERROR => Color32::from_rgb(240, 130, 140),
                        DiagnosticSeverity::WARNING => Color32::from_rgb(229, 192, 123),
                        DiagnosticSeverity::INFORMATION => Color32::from_rgb(110, 175, 240),
                        DiagnosticSeverity::HINT => Color32::from_rgb(86, 182, 194),
                        _ => Color32::from_rgb(240, 130, 140),
                    };
                    DiagnosticDecoration {
                        range: rope.char_to_byte(start)..rope.char_to_byte(end),
                        color,
                    }
                })
                .collect()
        };
        // Soft-highlight every find match (the selected one additionally
        // carries the editor selection). Reuses the find cache populated
        // by the find bar earlier this frame; no per-frame rescanning.
        if self.find_open && !self.find_query.is_empty() {
            let cache_fresh = self.find_cache_key.as_ref().is_some_and(|(path, revision, query, case)| {
                path == &document.path
                    && *revision == document.buffer.revision()
                    && query == &self.find_query
                    && *case == self.find_case_sensitive
            });
            if cache_fresh {
                let rope = document.buffer.rope();
                decorations.extend(self.find_cache.iter().map(|matched| {
                    DiagnosticDecoration {
                        range: rope.char_to_byte(matched.start)..rope.char_to_byte(matched.end),
                        color: Color32::from_rgb(190, 170, 70),
                    }
                }));
            }
        }
        // Bracket-pair highlight for the bracket at the cursor (0.23).
        if !document.read_only() {
            if let Some(location) = &self.cursor_location {
                if location.path == document.path {
                    if let Some((first, second)) = crate::document::matching_bracket(
                        document.buffer.text(),
                        location.char_index,
                    ) {
                        let rope = document.buffer.rope();
                        for index in [first, second] {
                            decorations.push(DiagnosticDecoration {
                                range: rope.char_to_byte(index)
                                    ..rope.char_to_byte(index + 1),
                                color: Color32::from_rgb(90, 160, 255),
                            });
                        }
                    }
                }
            }
        }
        // Debugger stopped-line highlight (0.30).
        if let Some((stopped_path, stopped_line)) = &self.debug_stopped {
            if *stopped_path == document.path && *stopped_line >= 1 {
                let rope = document.buffer.rope();
                let line_index = (stopped_line - 1).min(rope.len_lines().saturating_sub(1));
                let start = rope.line_to_char(line_index);
                let end = if line_index + 1 < rope.len_lines() {
                    rope.line_to_char(line_index + 1)
                } else {
                    rope.len_chars()
                };
                if end > start {
                    decorations.push(DiagnosticDecoration {
                        range: rope.char_to_byte(start)..rope.char_to_byte(end),
                        color: Color32::from_rgb(90, 200, 120),
                    });
                }
            }
        }
        document.set_diagnostic_decorations(decorations);
        if let Err(error) = document.refresh_syntax() {
            self.status = format!("Syntax parsing failed: {error}");
        }
        let path_label = self.workspace.display_path(&document.path);
        ui.horizontal(|ui| {
            back = ui
                .add_enabled(!self.nav_back.is_empty(), egui::Button::new("←"))
                .on_hover_text("Back (Alt+←)")
                .clicked();
            forward = ui
                .add_enabled(!self.nav_forward.is_empty(), egui::Button::new("→"))
                .on_hover_text("Forward (Alt+→)")
                .clicked();
            ui.label(RichText::new(path_label).small().color(Color32::from_rgb(145, 155, 175)));
            if self.lsp.serves_path(&document.path) {
                definition = ui.small_button("Definition  F12").clicked();
                hover = ui.small_button("Hover").clicked();
                completion = ui.small_button("Complete  Ctrl-Space").clicked();
            }
            if ui.small_button("Find  ⌘F").clicked() {
                find_toggle = true;
            }
            if ui
                .small_button(if self.split_editor { "Unsplit" } else { "Split" })
                .on_hover_text("Toggle split editor (two panes on this file)")
                .clicked()
            {
                split_toggle = true;
            }
        });

        if document.read_only() {
            ui.label(
                RichText::new(
                    "Read-only preview — this file is binary or above the editor size limit; editing is disabled so the original cannot be overwritten.",
                )
                .color(Color32::from_rgb(229, 192, 123)),
            );
            ScrollArea::vertical()
                .id_salt("readonly_preview")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(document.buffer.text()).monospace().small(),
                        )
                        .wrap_mode(TextWrapMode::Extend)
                        .selectable(true),
                    );
                });
            if back {
                self.navigate_history(false);
                return;
            }
            if forward {
                self.navigate_history(true);
                return;
            }
            return;
        }

        let editor_id = egui::Id::unique(("code_editor", &document.path));
        if let Some(char_index) = self
            .pending_cursor
            .take_if(|(path, _)| path == &document.path)
            .map(|(_, char_index)| char_index)
        {
            let mut state = egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id).unwrap_or_default();
            state
                .cursor
                .set_char_range(Some(CCursorRange::one(CCursor::new(char_index))));
            state.store(ui.ctx(), editor_id);
        }
        if let Some((_path, start, end)) = self
            .pending_selection
            .take_if(|(path, _, _)| path == &document.path)
        {
            let mut state = egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id).unwrap_or_default();
            let mut range = CCursorRange::one(CCursor::new(end));
            range.secondary = CCursor::new(start);
            state.cursor.set_char_range(Some(range));
            state.store(ui.ctx(), editor_id);
        }

        // One or two panes on the same buffer (split editor, 0.26). The
        // primary pane keeps the gutter, ghost text, and minimap; the
        // secondary is a plain second view with its own cursor/scroll.
        // Edits from either pane merge into the same dirty/LSP flow.
        let word_wrap = self.word_wrap;
        let split_editor = self.split_editor;
        let secondary_id = egui::Id::unique(("code_editor_split", &document.path));
        let mut render_pane = |ui: &mut egui::Ui,
                               pane_id: egui::Id,
                               scroll_salt: &str,
                               gutter: bool|
         -> EditorPaneOutput {
            let mut layout = document.layout().clone();
            let mut layouter =
                |ui: &egui::Ui, _text: &dyn egui::TextBuffer, wrap_width: f32| {
                    layout.wrap.max_width = wrap_max_width(word_wrap, wrap_width);
                    ui.fonts_mut(|fonts| fonts.layout_job(layout.clone()))
                };
            let editor_size = ui.available_size();
            let mut output = EditorPaneOutput::default();
            ScrollArea::both()
                .id_salt(scroll_salt)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let frame_response = egui::Frame::new()
                        .inner_margin(egui::Margin {
                            left: if gutter { 54 } else { 8 },
                            right: 0,
                            top: 0,
                            bottom: 0,
                        })
                        .show(ui, |ui| {
                            let text_output = TextEdit::multiline(&mut document.buffer)
                                .id(pane_id)
                                .code_editor()
                                .desired_width(f32::INFINITY)
                                .min_size(editor_size)
                                .layouter(&mut layouter)
                                .show(ui);
                            output.focused = text_output.response.has_focus();
                            output.cursor_range = text_output.cursor_range;
                            output.galley = Some(text_output.galley.clone());
                            output.galley_pos = text_output.galley_pos;
                            output.rect = text_output.response.rect;
                            if text_output.response.changed() {
                                document.mark_dirty();
                                document.bump_lsp_version();
                                output.changed = true;
                            }
                        });
                    output.frame_rect = frame_response.response.rect;
                });
            output
        };
        let (primary_output, secondary_output) = if split_editor {
            ui.columns(2, |columns| {
                let primary = render_pane(&mut columns[0], editor_id, "code_scroll", true);
                let secondary =
                    render_pane(&mut columns[1], secondary_id, "code_scroll_split", false);
                (primary, Some(secondary))
            })
        } else {
            (render_pane(ui, editor_id, "code_scroll", true), None)
        };
        let changed = primary_output.changed
            || secondary_output.as_ref().is_some_and(|pane| pane.changed);
        let editor_focused = primary_output.focused
            || secondary_output.as_ref().is_some_and(|pane| pane.focused);
        let output_cursor = if primary_output.focused {
            primary_output.cursor_range
        } else if secondary_output.as_ref().is_some_and(|pane| pane.focused) {
            secondary_output.as_ref().and_then(|pane| pane.cursor_range)
        } else {
            primary_output.cursor_range
        };
        let output_galley = primary_output.galley.clone();
        let output_galley_pos = primary_output.galley_pos;
        let output_rect = primary_output.rect;
        let editor_frame_rect = primary_output.frame_rect;
        self.editor_focused = editor_focused;

        let previous_cursor = self.cursor_location.clone();
        let new_cursor = output_cursor.or_else(|| {
            egui::widgets::text_edit::TextEditState::load(ui.ctx(), editor_id)
                .and_then(|state| state.cursor.char_range())
                .map(|range| {
                    let mut cursor = range.primary;
                    cursor.index = range.as_sorted_char_range().start;
                    CCursorRange::one(cursor)
                })
        });
        if let Some(cursor_range) = new_cursor {
            let cursor = CursorLocation {
                path: document.path.clone(),
                revision: document.buffer.revision(),
                char_index: cursor_range.primary.index.0,
            };
            if changed || previous_cursor.as_ref() != Some(&cursor) {
                if self.ghost.is_some() {
                    self.ghost_dismissed += 1;
                    self.ghost = None;
                }
                self.completion_due = if self.completion_enabled && !self.busy {
                    Some(Instant::now() + Duration::from_millis(250))
                } else {
                    None
                };
            }
            self.cursor_location = Some(cursor);
        } else if changed {
            if self.ghost.is_some() {
                self.ghost_dismissed += 1;
                self.ghost = None;
            }
            self.completion_due = if self.completion_enabled && !self.busy {
                Some(Instant::now() + Duration::from_millis(250))
            } else {
                None
            };
        }

        if !changed {
            if let (Some(ghost), Some(galley), Some(cursor_range)) = (
                self.ghost.clone(),
                output_galley.as_ref(),
                output_cursor,
            ) {
                if ghost.path == document.path
                    && ghost.revision == document.buffer.revision()
                    && ghost.cursor == cursor_range.primary.index.0
                {
                    let cursor_rect = galley.pos_from_cursor(cursor_range.primary);
                    let origin = output_galley_pos + cursor_rect.min.to_vec2();
                    let painter = ui.painter_at(output_rect);
                    for (index, line) in ghost.text.lines().take(8).enumerate() {
                        if line.is_empty() {
                            continue;
                        }
                        painter.text(
                            egui::pos2(origin.x, origin.y + cursor_rect.height() * index as f32),
                            egui::Align2::LEFT_TOP,
                            line,
                            FontId::monospace(document.font_size()),
                            Color32::from_rgb(130, 138, 155),
                        );
                    }
                }
            }
        }
        let mut first_visible_line: Option<usize> = None;
        let mut last_visible_line = 0usize;
        let mut visible_rows: Vec<(usize, egui::Rect)> = Vec::new();
        if let Some(galley) = output_galley.as_ref() {
            let painter = ui.painter_at(editor_frame_rect);
            let visible = ui.clip_rect();
            let mut line_number = 1usize;
            let mut first_in_line = true;
            for row in &galley.rows {
                let screen_rect = egui::Rect::from_min_size(
                    output_galley_pos + row.rect().min.to_vec2(),
                    row.rect().size(),
                );
                if screen_rect.intersects(visible) {
                    if first_visible_line.is_none() {
                        first_visible_line = Some(line_number);
                    }
                    last_visible_line = line_number;
                    visible_rows.push((line_number, screen_rect));
                }
                if first_in_line && screen_rect.intersects(visible) {
                    painter.text(
                        egui::pos2(editor_frame_rect.left() + 46.0, screen_rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        line_number.to_string(),
                        FontId::monospace(12.0),
                        Color32::from_rgb(110, 118, 135),
                    );
                    if self
                        .debug_breakpoints
                        .get(&document.path)
                        .is_some_and(|lines| lines.contains(&line_number))
                    {
                        painter.circle_filled(
                            egui::pos2(editor_frame_rect.left() + 10.0, screen_rect.center().y),
                            4.0,
                            Color32::from_rgb(230, 90, 90),
                        );
                    }
                }
                if row.ends_with_newline {
                    line_number += 1;
                    first_in_line = true;
                } else {
                    first_in_line = false;
                }
            }
        }

        // Gutter click toggles a breakpoint on that line (debugger, 0.30).
        let mut breakpoint_toggle: Option<usize> = None;
        if ui.input(|input| input.pointer.any_click()) {
            if let Some(pos) = ui.input(|input| input.pointer.interact_pos()) {
                let gutter_right = editor_frame_rect.left() + 54.0;
                if pos.x >= editor_frame_rect.left()
                    && pos.x < gutter_right
                    && editor_frame_rect.contains(pos)
                {
                    if let Some((line, _)) = visible_rows
                        .iter()
                        .find(|(_, rect)| pos.y >= rect.top() && pos.y < rect.bottom())
                    {
                        breakpoint_toggle = Some(*line);
                    }
                }
            }
        }

        // Minimap (0.25): whole-document line strip with syntax-sampled
        // colors and a viewport indicator. Cached per revision.
        if self.minimap_enabled && !document.read_only() {
            let revision = document.buffer.revision();
            let cache_stale = !matches!(
                &self.minimap_cache,
                Some((path, cached_revision, _))
                    if *path == document.path && *cached_revision == revision
            );
            if cache_stale {
                let lines = build_minimap_lines(document.buffer.text(), document.layout());
                self.minimap_cache = Some((document.path.clone(), revision, lines));
            }
            if let Some((_, _, lines)) = &self.minimap_cache {
                if !lines.is_empty() && editor_frame_rect.width() > 240.0 {
                    let strip = egui::Rect::from_min_max(
                        egui::pos2(
                            editor_frame_rect.right() - 78.0,
                            editor_frame_rect.top() + 6.0,
                        ),
                        egui::pos2(
                            editor_frame_rect.right() - 6.0,
                            editor_frame_rect.bottom() - 6.0,
                        ),
                    );
                    let painter = ui.painter_at(strip);
                    painter.rect_filled(
                        strip,
                        4.0,
                        Color32::from_rgba_unmultiplied(28, 32, 42, 165),
                    );
                    let total = lines.len() as f32;
                    let max_len = lines
                        .iter()
                        .map(|(len, _)| *len)
                        .max()
                        .unwrap_or(1)
                        .max(1) as f32;
                    let stride = (lines.len() / 800).max(1);
                    let line_h = (strip.height() / total).max(1.0);
                    for (index, (len, color)) in lines.iter().enumerate() {
                        if index % stride != 0 {
                            continue;
                        }
                        let width = (*len as f32 / max_len) * (strip.width() - 6.0);
                        if width <= 0.8 {
                            continue;
                        }
                        let y = strip.top() + (index as f32 / total) * strip.height();
                        painter.rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(strip.left() + 3.0, y),
                                egui::vec2(width, (line_h * 0.7).max(0.6)),
                            ),
                            0.5,
                            *color,
                        );
                    }
                    if let Some(first) = first_visible_line {
                        if last_visible_line >= first {
                            let y0 =
                                strip.top() + ((first - 1) as f32 / total) * strip.height();
                            let y1 = (strip.top()
                                + (last_visible_line as f32 / total) * strip.height())
                            .max(y0 + 6.0)
                            .min(strip.bottom());
                            let viewport = egui::Rect::from_min_max(
                                egui::pos2(strip.left(), y0),
                                egui::pos2(strip.right(), y1),
                            );
                            painter.rect_stroke(
                                viewport,
                                3.0,
                                egui::Stroke::new(1.0, Color32::from_rgb(170, 190, 230)),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                }
            }
        }

        if changed {
            let change = (
                document.path.clone(),
                document.lsp_version(),
                document.buffer.text().to_owned(),
                document.take_lsp_edits(),
            );
            self.clear_semantic_state();
            self.lsp.change_document(change.0, change.1, change.2, change.3);
        }
        self.maybe_submit_completion(ui.ctx());
        if let Some(line) = breakpoint_toggle {
            let path = self.documents[index].path.clone();
            self.toggle_breakpoint(path, line);
        }
        if back {
            self.navigate_history(false);
            return;
        }
        if forward {
            self.navigate_history(true);
            return;
        }
        if find_toggle {
            self.toggle_find(false);
        }
        if split_toggle {
            self.split_editor = !self.split_editor;
            self.mark_session_dirty();
        }
        if definition {
            self.request_definition();
        }
        if hover {
            self.request_hover();
        }
        if completion {
            self.request_completion();
        }
    }

    fn start_analysis(&mut self) {
        if self.analyzer.is_running() {
            return;
        }
        self.analyzer_status = "Scanning…".to_owned();
        self.center_mode = CenterMode::Analyzer;
        self.analyzer
            .start(self.workspace.clone(), self.diagnostics.clone());
    }

    fn poll_analyzer(&mut self) {
        while let Ok(event) = self.analyzer.try_recv() {
            match event {
                AnalyzerEvent::Progress(message) => {
                    self.analyzer_status = message;
                }
                AnalyzerEvent::Done(report) => {
                    self.analyzer.note_finished();
                    self.analyzer_trend = self
                        .analyzer_report
                        .as_ref()
                        .map(|previous| trend_between(previous, &report));
                    let save_error = self.analyzer_store.save(&report).err();
                    self.analyzer_status = format!("Ready • {}", report.generated_label);
                    if let Some(error) = save_error {
                        self.analyzer_status.push_str(&format!(" (could not save report: {error})"));
                    }
                    self.analyzer_report = Some(*report);
                    self.center_mode = CenterMode::Analyzer;
                }
                AnalyzerEvent::Error(error) => {
                    self.analyzer.note_finished();
                    self.analyzer_status = format!("Analysis stopped: {error}");
                }
            }
        }
        while let Ok(event) = self.summary.try_recv() {
            self.summary.note_finished();
            let current_hash = self
                .analyzer_report
                .as_ref()
                .map(|report| report.aggregate_hash.clone());
            if current_hash.as_deref() != Some(event.aggregate_hash.as_str()) {
                continue;
            }
            match event.result {
                Ok(text) => {
                    self.summary_status = "Summary ready".to_owned();
                    if let Some(report) = self.analyzer_report.as_mut() {
                        report.model_summary = Some(text);
                        let saved = report.clone();
                        if let Err(error) = self.analyzer_store.save(&saved) {
                            self.summary_status = format!("Summary ready (could not save: {error})");
                        }
                    }
                }
                Err(error) => {
                    self.summary_status = format!("Summary unavailable: {error}");
                }
            }
        }
    }

    fn open_path_line(&mut self, path: &Path, line: usize, column: usize) {
        self.open_file(path);
        let Some(document) = self.active.and_then(|index| self.documents.get(index)) else {
            return;
        };
        if self.workspace.display_path(&document.path) != self.workspace.display_path(path) {
            return;
        }
        let rope = document.buffer.rope();
        let line_index = line.saturating_sub(1).min(rope.len_lines().saturating_sub(1));
        let line_start = rope.line_to_char(line_index);
        let line_end = if line_index + 1 < rope.len_lines() {
            rope.line_to_char(line_index + 1)
        } else {
            rope.len_chars()
        };
        let char_index =
            line_start + column.saturating_sub(1).min(line_end.saturating_sub(line_start));
        self.pending_cursor = Some((document.path.clone(), char_index));
        self.center_mode = CenterMode::Code;
    }

    fn show_analyzer(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Project Analyzer");
            if self.analyzer.is_running() {
                ui.spinner();
                if ui.button("Stop").clicked() {
                    self.analyzer.stop();
                    self.analyzer_status = "Cancelling…".to_owned();
                }
            } else if ui.button("Run analysis").clicked() {
                self.start_analysis();
            }
            if self.workspace.root().join("Cargo.toml").is_file() {
                if ui.button("Run checks").clicked() {
                    self.request_verification(
                        CommandRequest::cargo_check(self.workspace.root()),
                        false,
                    );
                }
            }
        });
        ui.label(&self.analyzer_status);
        ui.separator();

        let Some(report) = self.analyzer_report.clone() else {
            ui.label("Deterministic first-look scan: structure, parse errors, diagnostics, test signals, and risk hotspots with cited locations. Secret-looking files are reported by name only and never read.");
            return;
        };

        ui.horizontal_wrapped(|ui| {
            let build = if !report.diagnostics_available {
                "Build: unknown (language server not running)".to_owned()
            } else if report.diagnostics_pending {
                "Build: diagnostics pending".to_owned()
            } else {
                format!(
                    "Build: {} error(s), {} warning(s)",
                    report.diagnostics_errors, report.diagnostics_warnings
                )
            };
            ui.label(build);
            ui.label(format!("Parse errors: {}", report.parse_errors));
            ui.label(format!(
                "Tests: {} signal(s) in {} test-looking file(s)",
                report.test_signals, report.test_files
            ));
            ui.label(format!(
                "Files: {} scanned • {} lines{}",
                report.files_scanned,
                report.total_lines,
                if report.complete { "" } else { " • truncated" }
            ));
        });
        ui.separator();

        if !report.positives.is_empty() {
            ui.heading("What's good");
            for positive in &report.positives {
                ui.label(format!("✓ {positive}"));
            }
            ui.add_space(6.0);
        }

        if let Some(trend) = &self.analyzer_trend {
            ui.heading("Trend vs previous report");
            ui.label(format!(
                "Previous: {} • {} new • {} fixed • {} persistent",
                trend.previous_label, trend.new_count, trend.fixed_count, trend.persistent_count
            ));
            for item in trend.new.iter().take(8) {
                ui.label(RichText::new(format!("+ {item}")).color(Color32::from_rgb(230, 140, 120)));
            }
            if trend.new.len() > 8 {
                ui.label(format!("…and {} more new", trend.new.len() - 8));
            }
            for item in trend.fixed.iter().take(8) {
                ui.label(RichText::new(format!("✓ {item}")).color(Color32::from_rgb(120, 220, 150)));
            }
            if trend.fixed.len() > 8 {
                ui.label(format!("…and {} more fixed", trend.fixed.len() - 8));
            }
            ui.add_space(6.0);
        }

        ui.heading("Rust conversion snapshot");
        ui.label(format!(
            "{} source lines across {} language(s) • {} test-looking file(s) • {} native/binary asset(s)",
            report.migration.total_source_lines,
            report.migration.by_language.len(),
            report.migration.test_files,
            report.migration.native_asset_files
        ));
        let mut languages: Vec<_> = report.migration.by_language.iter().collect();
        languages.sort_by_key(|(_, stats)| std::cmp::Reverse(stats.lines));
        for (language, stats) in languages.iter().take(6) {
            ui.label(format!("• {language}: {} file(s), {} lines", stats.files, stats.lines));
        }
        if !report.migration.manifests.is_empty() {
            ui.label(format!("Manifests: {}", report.migration.manifests.join(", ")));
        }
        for advice in &report.migration.advice {
            ui.label(format!("→ {advice}"));
        }
        ui.add_space(4.0);
        ui.heading("Core Rust conversion plan");
        ui.label(&report.conversion_plan.strategy);
        let mut open_slice: Option<usize> = None;
        for (index, slice) in report.conversion_plan.slices.iter().enumerate() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(format!("#{}. {}", index + 1, slice.path));
                    if ui.small_button("Open").clicked() {
                        open_slice = Some(index);
                    }
                });
                ui.label(format!(
                    "{} • {} lines • {} internal import(s) • referenced by {} • tests: {} • score {}",
                    slice.language,
                    slice.lines,
                    slice.internal_imports,
                    slice.referenced_by,
                    if slice.has_tests { "yes" } else { "none detected" },
                    slice.score
                ));
                ui.label(&slice.rationale);
            });
        }
        if report.conversion_plan.slices.is_empty() {
            ui.label("No ranked source slices yet — run analysis after adding source files.");
        }
        for blocker in &report.conversion_plan.blockers {
            ui.colored_label(Color32::from_rgb(229, 192, 123), format!("Blocker: {blocker}"));
        }
        for (index, step) in report.conversion_plan.sequence.iter().enumerate() {
            ui.label(format!("{}. {}", index + 1, step));
        }
        if let Some(index) = open_slice {
            let path = report.conversion_plan.slices[index].path.clone();
            self.open_path_line(Path::new(&path), 1, 1);
        }
        ui.add_space(6.0);

        ui.heading("Model summary");
        ui.horizontal(|ui| {
            if self.summary.is_running() {
                ui.spinner();
                ui.label("Summarizing deterministic evidence…");
            } else if ui.button("Summarize with model").clicked() {
                self.summary_status = "Summarizing…".to_owned();
                self.summary.submit(
                    SummaryConfig {
                        host: self.config.host.clone(),
                        model: self.config.model.clone(),
                    },
                    report.clone(),
                    ui.ctx().clone(),
                );
            }
            if !self.summary_status.is_empty() {
                ui.label(&self.summary_status);
            }
        });
        match &report.model_summary {
            Some(summary) => {
                ui.label(RichText::new("Model interpretation — deterministic findings above are the evidence.").small().italics());
                ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    ui.add(egui::Label::new(summary).wrap());
                });
            }
            None => {
                ui.label("Not generated yet. The deterministic report above is complete without it.");
            }
        }
        ui.add_space(6.0);

        ui.heading(format!("Findings ({}/{})", report.findings.len(), report.total_findings));
        let mut open_finding: Option<usize> = None;
        let mut fix_finding: Option<usize> = None;
        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (index, finding) in report.findings.iter().enumerate() {
                let color = match finding.severity {
                    Severity::Risk => Color32::from_rgb(240, 130, 140),
                    Severity::Warning => Color32::from_rgb(229, 192, 123),
                    Severity::Info => Color32::from_rgb(110, 175, 240),
                };
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.colored_label(color, finding.severity.label());
                        ui.strong(&finding.id);
                        ui.label(&finding.title);
                    });
                    if let Some(path) = &finding.path {
                        let location = match finding.line {
                            Some(line) => format!("{path}:{line}"),
                            None => path.clone(),
                        };
                        ui.label(RichText::new(location).monospace().small());
                    }
                    ui.label(&finding.detail);
                    if let Some(evidence) = &finding.evidence {
                        ui.label(RichText::new(evidence).monospace().small().color(Color32::from_rgb(145, 155, 175)));
                    }
                    if finding.path.is_some() {
                        ui.horizontal(|ui| {
                            if ui.small_button("Open").clicked() {
                                open_finding = Some(index);
                            }
                            if ui.small_button("Ask agent to fix").clicked() {
                                fix_finding = Some(index);
                            }
                        });
                    }
                });
            }
        });

        if let Some(index) = open_finding {
            let finding = &report.findings[index];
            if let Some(path) = &finding.path {
                self.open_path_line(
                    Path::new(path),
                    finding.line.unwrap_or(1),
                    finding.column.unwrap_or(1),
                );
            }
        }
        if let Some(index) = fix_finding {
            let finding = &report.findings[index];
            let location = finding
                .path
                .as_ref()
                .map(|path| {
                    format!(
                        "{path}:{}",
                        finding.line.map(|line| line.to_string()).unwrap_or_default()
                    )
                })
                .unwrap_or_else(|| "the workspace".to_owned());
            self.prompt = format!(
                "Fix Project Analyzer finding {} ({}) at {}. Inspect the cited code and call get_diagnostics first. Propose the change with propose_batch or propose_edit, stop for my review, and do not claim success until verification results are returned.",
                finding.id, finding.title, location
            );
            self.submit_prompt(ui.ctx());
        }
    }

    fn show_setup(&mut self, ui: &mut egui::Ui) {
        ui.heading("Setup");
        ui.label("Forge runs locally: Ollama serves the models, language servers power diagnostics and navigation. Nothing here runs until you click.");
        ui.add_space(8.0);

        ui.separator();
        ui.heading("Workspace Trust");
        if self.workspace_trusted {
            ui.colored_label(
                Color32::from_rgb(120, 220, 150),
                "✓ This workspace is trusted: its language server may run and semantic indexing is enabled.",
            );
        } else {
            ui.colored_label(
                Color32::from_rgb(229, 192, 123),
                "⚠ This workspace is untrusted (restricted): no language server is started and semantic indexing is off. Editor, exact search, file operations, terminal, and the Git panel remain available.",
            );
        }
        ui.horizontal(|ui| {
            if self.workspace_trusted {
                if ui.button("Restrict this workspace (revoke trust)").clicked() {
                    self.restrict_current_workspace();
                }
            } else if ui.button("Trust this workspace").clicked() {
                self.trust_current_workspace();
            }
        });
        ui.label(
            RichText::new(
                "Trusting lets a language server run this repo's build scripts and proc macros, and lets the agent build a local embedding index over its files. Revoke at any time.",
            )
            .small()
            .color(Color32::from_rgb(145, 155, 175)),
        );
        let trusted_list = self.trust_store.list();
        if !trusted_list.is_empty() {
            ui.add_space(4.0);
            ui.label("Trusted workspaces:");
            let current = self
                .workspace
                .root()
                .canonicalize()
                .map(|root| root.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut revoke: Option<String> = None;
            for path in &trusted_list {
                ui.horizontal(|ui| {
                    let suffix = if *path == current { " (current)" } else { "" };
                    ui.label(format!("{path}{suffix}"));
                    if ui.small_button("Revoke").clicked() {
                        revoke = Some(path.clone());
                    }
                });
            }
            if let Some(path) = revoke {
                self.revoke_trust_path(&path);
            }
        }
        ui.separator();
        ui.add_space(8.0);

        match &self.setup_checks {
            None => {
                ui.horizontal(|ui| {
                    if self.setup.is_checking() {
                        ui.spinner();
                        ui.label("Checking Ollama and language servers…");
                    } else {
                        ui.label("Not checked yet.");
                        if ui.button("Check now").clicked() {
                            self.setup
                                .submit_check(self.config.host.clone(), ui.ctx().clone());
                        }
                    }
                });
            }
            Some(checks) => {
                let checks = checks.clone();
                match &checks.ollama_error {
                    None => {
                        ui.colored_label(
                            Color32::from_rgb(120, 220, 150),
                            format!(
                                "✓ Serving via Ollama • {} • {} local model(s)",
                                checks.host,
                                checks.models.len()
                            ),
                        );
                    }
                    Some(error) => {
                        ui.colored_label(
                            Color32::from_rgb(240, 130, 140),
                            format!("✗ Ollama unreachable at {}: {error}", checks.host),
                        );
                        ui.label("Install Ollama from ollama.com, start it with `ollama serve`, then press Check now. Forge only talks to the host configured in the Agent panel.");
                    }
                }
                match &checks.rust_analyzer {
                    Some(version) => {
                        ui.colored_label(
                            Color32::from_rgb(120, 220, 150),
                            format!("✓ rust-analyzer: {version}"),
                        );
                    }
                    None => {
                        ui.colored_label(
                            Color32::from_rgb(240, 130, 140),
                            "✗ rust-analyzer not found (Rust diagnostics/navigation unavailable)",
                        );
                        ui.horizontal(|ui| {
                            if self.setup.is_installing() {
                                ui.spinner();
                                ui.label("Installing…");
                                if ui.button("Cancel").clicked() {
                                    self.setup.stop_pull();
                                }
                            } else if ui.button("Install rust-analyzer").clicked() {
                                self.setup_status = "Starting rustup…".to_owned();
                                self.setup.submit_install_rust_analyzer(ui.ctx().clone());
                            }
                            ui.label(RichText::new("rustup component add rust-analyzer").monospace().small());
                        });
                    }
                }
                match &checks.pyright {
                    Some(version) => {
                        ui.colored_label(
                            Color32::from_rgb(120, 220, 150),
                            format!("✓ Pyright (Python): {version}"),
                        );
                    }
                    None => {
                        ui.colored_label(
                            Color32::from_rgb(240, 130, 140),
                            "✗ Pyright not found (Python diagnostics/navigation unavailable)",
                        );
                        ui.label(RichText::new("pip install pyright  •  or  brew install pyright").monospace().small());
                    }
                }
                match &checks.typescript {
                    Some(version) => {
                        ui.colored_label(
                            Color32::from_rgb(120, 220, 150),
                            format!("✓ TypeScript language server: {version}"),
                        );
                    }
                    None => {
                        ui.colored_label(
                            Color32::from_rgb(240, 130, 140),
                            "✗ typescript-language-server not found (TS/JS diagnostics/navigation unavailable)",
                        );
                        ui.label(RichText::new("npm install -g typescript-language-server  •  and in the project: npm install -D typescript@5").monospace().small());
                    }
                }
                if checks.ollama_error.is_none() && !checks.models.is_empty() {
                    if checks.models.iter().any(|model| model.name == self.config.model) {
                        ui.colored_label(
                            Color32::from_rgb(120, 220, 150),
                            format!("✓ Agent model installed: {}", self.config.model),
                        );
                    } else {
                        ui.colored_label(
                            Color32::from_rgb(229, 192, 123),
                            format!(
                                "Selected agent model `{}` is not installed — pull it below or pick another in the Agent panel.",
                                self.config.model
                            ),
                        );
                    }
                }
                if ui.button("Re-check").clicked() {
                    self.setup
                        .submit_check(self.config.host.clone(), ui.ctx().clone());
                }
            }
        }

        if !self.setup_status.is_empty() {
            ui.label(&self.setup_status);
        }
        ui.separator();
        ui.heading("Models");
        ui.label("Pulling downloads from the Ollama registry over the network. Nothing is pulled until you click.");
        let installed: Vec<String> = self
            .setup_checks
            .as_ref()
            .map(|checks| checks.models.iter().map(|model| model.name.clone()).collect())
            .unwrap_or_default();
        for (name, description) in [
            ("qwen3:8b", "recommended balanced coding model (~5 GB)"),
            ("phi4-mini:latest", "fast and small; less accurate"),
            ("qwen3-coder:30b", "strong coding model (large download)"),
        ] {
            ui.horizontal(|ui| {
                ui.label(format!("{name} — {description}"));
                if installed.iter().any(|installed| installed == name) {
                    ui.label(RichText::new("installed").color(Color32::from_rgb(120, 220, 150)));
                } else if ui
                    .add_enabled(!self.setup.is_pulling(), egui::Button::new("Pull"))
                    .clicked()
                {
                    self.start_pull(name.to_owned(), ui.ctx());
                }
            });
        }
        ui.horizontal(|ui| {
            let response = ui.add(
                TextEdit::singleline(&mut self.pull_model_input)
                    .hint_text("Any Ollama model name, e.g. llama3.1:8b")
                    .desired_width(320.0),
            );
            let enter = response.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui
                .add_enabled(!self.setup.is_pulling(), egui::Button::new("Pull"))
                .clicked()
                || enter
            {
                let model = self.pull_model_input.trim().to_owned();
                if !model.is_empty() {
                    self.start_pull(model, ui.ctx());
                }
            }
        });
        if self.setup.is_pulling() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(&self.pull_progress);
                if ui.button("Cancel pull").clicked() {
                    self.setup.stop_pull();
                }
            });
        } else if !self.pull_progress.is_empty() {
            ui.label(&self.pull_progress);
        }
    }

    fn show_git(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone)]
        enum GitUiAction {
            Refresh,
            Stage(Vec<String>),
            Unstage(Vec<String>),
            Commit,
            Select(GitEntry),
            ShowDiff { staged: bool },
            Open(PathBuf),
        }

        fn entry_paths(entry: &GitEntry) -> Vec<String> {
            let mut paths = vec![entry.path.clone()];
            if let Some(orig) = &entry.orig_path {
                paths.push(orig.clone());
            }
            paths
        }

        if self.git_stale && !self.git_busy {
            self.request_git_status(ui.ctx());
        }
        let mutations_enabled = !self.git_busy && !self.busy;
        let snapshot = self.git_snapshot.clone();
        let branch_label = snapshot
            .as_ref()
            .map(|snapshot| snapshot.branch_label());
        let mut action: Option<GitUiAction> = None;

        ui.horizontal(|ui| {
            ui.heading("Git");
            if self.git_busy {
                ui.spinner();
            }
            if let Some(branch) = &branch_label {
                ui.label(RichText::new(branch).strong());
            }
            ui.add_enabled_ui(!self.git_busy, |ui| {
                if ui.button("Refresh").clicked() {
                    action = Some(GitUiAction::Refresh);
                }
            });
            if !self.git_status_line.is_empty() {
                ui.label(
                    RichText::new(&self.git_status_line)
                        .small()
                        .color(Color32::from_rgb(145, 155, 175)),
                );
            }
        });
        if let Some(error) = &self.git_error {
            ui.label(
                RichText::new(error)
                    .color(Color32::from_rgb(220, 110, 110)),
            );
        }

        let Some(snapshot) = snapshot else {
            if self.git_error.is_none() {
                ui.label("Loading Git status…");
            } else {
                ui.label(
                    "This workspace is not inside a Git repository, or `git` is unavailable. \
                     Your terminal (⌘`) can still run your own Git commands.",
                );
            }
            if let Some(action) = action {
                match action {
                    GitUiAction::Refresh => self.request_git_status(ui.ctx()),
                    _ => {}
                }
            }
            return;
        };

        ui.horizontal(|ui| {
            ui.label(format!(
                "{} staged · {} unstaged/untracked · {} changed total{}",
                snapshot.staged_count(),
                snapshot.unstaged_count(),
                snapshot.entries.len(),
                if snapshot.truncated {
                    " (list truncated)"
                } else {
                    ""
                }
            ));
            if snapshot.conflict_count() > 0 {
                ui.label(
                    RichText::new(format!(
                        "{} conflict(s) — resolve in files, then Stage to mark resolved",
                        snapshot.conflict_count()
                    ))
                    .color(Color32::from_rgb(220, 160, 60)),
                );
            }
        });
        ui.horizontal(|ui| {
            let stage_all: Vec<String> = snapshot
                .entries
                .iter()
                .filter(|entry| {
                    entry.has_unstaged() || entry.is_untracked() || entry.is_conflict()
                })
                .flat_map(entry_paths)
                .collect();
            let unstage_all: Vec<String> = snapshot
                .entries
                .iter()
                .filter(|entry| entry.has_staged())
                .flat_map(entry_paths)
                .collect();
            ui.add_enabled_ui(mutations_enabled && !stage_all.is_empty(), |ui| {
                if ui.button("Stage all").clicked() {
                    action = Some(GitUiAction::Stage(stage_all.clone()));
                }
            });
            ui.add_enabled_ui(mutations_enabled && !unstage_all.is_empty(), |ui| {
                if ui.button("Unstage all").clicked() {
                    action = Some(GitUiAction::Unstage(unstage_all.clone()));
                }
            });
            if self.busy {
                ui.label(
                    RichText::new("Stage/Unstage/Commit are paused while an agent task runs.")
                        .small()
                        .color(Color32::from_rgb(145, 155, 175)),
                );
            }
        });
        ui.label(
            RichText::new(
                "Git actions apply to files on disk. Save first (⌘S) so unsaved editor changes are included.",
            )
            .small()
            .color(Color32::from_rgb(145, 155, 175)),
        );
        ui.add_space(4.0);

        if snapshot.entries.is_empty() {
            ui.label("Working tree clean.");
        } else {
            let selected_path = self.git_selected.clone();
            ScrollArea::vertical()
                .id_salt("git_changes")
                .max_height(230.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for entry in &snapshot.entries {
                        ui.horizontal(|ui| {
                            let selected = selected_path.as_deref() == Some(entry.path.as_str());
                            if ui
                                .selectable_label(
                                    selected,
                                    format!("{}  {}", entry.code_label(), entry.display_path()),
                                )
                                .clicked()
                            {
                                action = Some(GitUiAction::Select(entry.clone()));
                            }
                            if entry.is_conflict() {
                                ui.label(
                                    RichText::new("⚠ conflict")
                                        .color(Color32::from_rgb(220, 160, 60)),
                                );
                            }
                            ui.add_enabled_ui(mutations_enabled, |ui| {
                                if (entry.has_unstaged()
                                    || entry.is_untracked()
                                    || entry.is_conflict())
                                    && ui.small_button("Stage").clicked()
                                {
                                    action =
                                        Some(GitUiAction::Stage(entry_paths(entry)));
                                }
                                if entry.has_staged() && ui.small_button("Unstage").clicked() {
                                    action =
                                        Some(GitUiAction::Unstage(entry_paths(entry)));
                                }
                            });
                        });
                    }
                });
        }

        ui.separator();
        let selected_entry = self
            .git_selected
            .as_deref()
            .and_then(|path| snapshot.entry(path).cloned());
        match &selected_entry {
            None => {
                ui.label("Select a changed file to see its diff.");
            }
            Some(entry) => {
                let absolute = snapshot.repo_root.join(&entry.path);
                let inside_workspace = absolute.starts_with(self.workspace.root());
                let has_dirty_buffer = self
                    .documents
                    .iter()
                    .any(|document| document.path == absolute && document.dirty());
                let staged_flag = self.git_diff_staged;
                let mut toggle: Option<bool> = None;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(entry.display_path()).strong());
                    if entry.is_untracked() {
                        ui.label("(untracked — showing file contents)");
                    } else {
                        if ui.selectable_label(!staged_flag, "Unstaged").clicked() {
                            toggle = Some(false);
                        }
                        ui.add_enabled_ui(entry.has_staged(), |ui| {
                            if ui.selectable_label(staged_flag, "Staged").clicked() {
                                toggle = Some(true);
                            }
                        });
                    }
                    ui.add_enabled_ui(inside_workspace, |ui| {
                        if ui.small_button("Open").clicked() {
                            action = Some(GitUiAction::Open(absolute.clone()));
                        }
                    });
                });
                if has_dirty_buffer {
                    ui.label(
                        RichText::new(
                            "This file has unsaved editor changes — they are not staged until you save (⌘S).",
                        )
                        .small()
                        .color(Color32::from_rgb(220, 160, 60)),
                    );
                }
                if let Some(staged) = toggle {
                    action = Some(GitUiAction::ShowDiff { staged });
                }
                match &self.git_diff {
                    Some(diff) => {
                        if diff.text.trim().is_empty() {
                            ui.label("(no diff)");
                        } else {
                            ScrollArea::vertical()
                                .id_salt("git_diff")
                                .max_height(300.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&diff.text)
                                                .monospace()
                                                .small(),
                                        )
                                        .wrap_mode(TextWrapMode::Extend)
                                        .selectable(true),
                                    );
                                });
                            if diff.truncated {
                                ui.label("(diff truncated)");
                            }
                        }
                    }
                    None => {
                        ui.label(if self.git_busy {
                            "Loading diff…"
                        } else {
                            "(no diff loaded)"
                        });
                    }
                }
            }
        }

        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Commit:");
            let response = ui.add(
                TextEdit::singleline(&mut self.git_commit_message)
                    .hint_text("Message for staged changes")
                    .desired_width(460.0),
            );
            let can_commit = mutations_enabled
                && snapshot.staged_count() > 0
                && snapshot.conflict_count() == 0
                && !self.git_commit_message.trim().is_empty();
            ui.add_enabled_ui(can_commit, |ui| {
                if ui.button(format!("Commit ({} staged)", snapshot.staged_count())).clicked() {
                    action = Some(GitUiAction::Commit);
                }
            });
            if can_commit
                && response.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
            {
                action = Some(GitUiAction::Commit);
            }
        });
        ui.label(
            RichText::new(
                "Commit uses your Git config and runs this repo's hooks, like `git commit` in the terminal. \
                 Push/pull/branch switching are not in this panel yet — use the terminal (⌘`).",
            )
            .small()
            .color(Color32::from_rgb(145, 155, 175)),
        );

        if let Some(action) = action {
            match action {
                GitUiAction::Refresh => self.request_git_status(ui.ctx()),
                GitUiAction::Stage(paths) => {
                    self.submit_git_paths(true, paths, ui.ctx())
                }
                GitUiAction::Unstage(paths) => {
                    self.submit_git_paths(false, paths, ui.ctx())
                }
                GitUiAction::Commit => self.submit_git_commit(ui.ctx()),
                GitUiAction::Select(entry) => {
                    self.git_selected = Some(entry.path.clone());
                    self.git_diff = None;
                    self.git_diff_staged = entry.has_staged()
                        && !entry.has_unstaged()
                        && !entry.is_untracked();
                    self.request_git_diff(ui.ctx());
                }
                GitUiAction::ShowDiff { staged } => {
                    self.git_diff_staged = staged;
                    self.git_diff = None;
                    self.request_git_diff(ui.ctx());
                }
                GitUiAction::Open(path) => self.open_file(&path),
            }
        }
    }

    fn show_save_conflict_window(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone, Copy)]
        enum Action {
            None,
            Reload,
            Overwrite,
            SaveAs,
            KeepEditing,
        }
        let Some(conflict) = &self.save_conflict else {
            return;
        };
        let path = conflict.path.clone();
        let disk_missing = conflict.disk_missing;
        let disk_text = conflict.disk_text.clone();
        let buffer_text = self
            .documents
            .iter()
            .find(|doc| doc.path == path)
            .map(|doc| doc.buffer.text().to_owned())
            .unwrap_or_default();
        let diff_preview = if disk_missing {
            let head: String = buffer_text.chars().take(3000).collect();
            format!("(deleted on disk)\nYour buffer:\n{head}")
        } else {
            let disk = disk_text.unwrap_or_default();
            let diff = similar::TextDiff::from_lines(&disk, &buffer_text)
                .unified_diff()
                .context_radius(2)
                .to_string();
            let cut = diff
                .char_indices()
                .nth(6000)
                .map(|(index, _)| index)
                .unwrap_or(diff.len());
            let mut text = diff[..cut].to_owned();
            if cut < diff.len() {
                text.push_str("\n… diff truncated …");
            }
            text
        };
        let error = conflict.error.clone();
        let display = self.workspace.display_path(&path);
        let mut action = Action::None;
        egui::Window::new("File changed on disk")
            .collapsible(false)
            .resizable(true)
            .default_width(640.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ui.ctx(), |ui| {
                ui.label(format!(
                    "{display} changed on disk{} since you opened it. Forge has not overwritten \
                     anything — your buffer still holds your unsaved changes. Choose how to proceed:",
                    if disk_missing { " (it was deleted)" } else { "" }
                ));
                ui.add_space(6.0);
                ScrollArea::vertical()
                    .id_salt("save_conflict_diff")
                    .max_height(220.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(&diff_preview).monospace().small())
                                .wrap_mode(TextWrapMode::Extend)
                                .selectable(true),
                        );
                    });
                if let Some(error) = &error {
                    ui.label(RichText::new(error).color(Color32::from_rgb(220, 110, 110)));
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!disk_missing, |ui| {
                        if ui.button("Reload from Disk").clicked() {
                            action = Action::Reload;
                        }
                    });
                    if let Some(conflict) = &mut self.save_conflict {
                        ui.add(
                            TextEdit::singleline(&mut conflict.save_as_input)
                                .hint_text("Save As workspace-relative path")
                                .desired_width(240.0),
                        );
                    }
                    if ui.button("Save Buffer As…").clicked() {
                        action = Action::SaveAs;
                    }
                });
                ui.horizontal(|ui| {
                    let overwrite_label = if disk_missing {
                        "Recreate File from Buffer"
                    } else {
                        "Overwrite Disk with Buffer"
                    };
                    if ui.button(overwrite_label).clicked() {
                        action = Action::Overwrite;
                    }
                    if ui.button("Keep Editing (decide later)").clicked() {
                        action = Action::KeepEditing;
                    }
                });
                ui.label(
                    RichText::new(
                        "Reload discards your buffer. Save As writes your buffer to a new file and switches this tab to it, leaving the disk version untouched.",
                    )
                    .small()
                    .color(Color32::from_rgb(145, 155, 175)),
                );
            });
        match action {
            Action::None => {}
            Action::Reload => self.conflict_reload(),
            Action::Overwrite => self.conflict_overwrite(),
            Action::SaveAs => self.conflict_save_as(),
            Action::KeepEditing => {
                self.save_conflict = None;
                self.status =
                    "Save conflict left unresolved — saving this file will ask again".to_owned();
            }
        }
    }

    fn show_draft_recovery_window(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone, Copy)]
        enum Action {
            None,
            Restore(usize),
            Discard(usize),
            DiscardAll,
        }
        if self.draft_recovery.is_empty() {
            return;
        }
        let mut action = Action::None;
        egui::Window::new("Recover unsaved drafts")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::new(0.0, -160.0))
            .show(ui.ctx(), |ui| {
                ui.label(
                    "Forge found autosaved drafts from a previous session. Restoring loads a \
                     draft into the editor as unsaved changes — nothing on disk is overwritten \
                     until you save. Discarding deletes the draft.",
                );
                ui.add_space(6.0);
                for (index, draft) in self.draft_recovery.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{}  ({})",
                            draft.relative_path,
                            draft_age_label(draft.saved_at)
                        ));
                        if ui.small_button("Restore").clicked() {
                            action = Action::Restore(index);
                        }
                        if ui.small_button("Discard").clicked() {
                            action = Action::Discard(index);
                        }
                    });
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Discard All Drafts").clicked() {
                        action = Action::DiscardAll;
                    }
                });
            });
        match action {
            Action::None => {}
            Action::Restore(index) => self.restore_draft(index),
            Action::Discard(index) => self.discard_draft(index),
            Action::DiscardAll => {
                let drafts = std::mem::take(&mut self.draft_recovery);
                for draft in drafts {
                    let _ = self.draft_store.delete(self.workspace.root(), &draft.path);
                }
                self.status = "All recovered drafts discarded".to_owned();
            }
        }
    }

    fn show_explorer_delete_confirm(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone, Copy)]
        enum Action {
            None,
            Delete,
            Cancel,
        }
        let Some(path) = self.explorer_delete_confirm.clone() else {
            return;
        };
        let mut action = Action::None;
        let display = self.workspace.display_path(&path);
        egui::Window::new("Delete")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ui.ctx(), |ui| {
                ui.label(format!(
                    "Permanently delete {display}?\n\
                     This cannot be undone in Forge (no Trash). Folders can only be \
                     deleted here when empty; open tabs for it will be closed."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        action = Action::Delete;
                    }
                    if ui.button("Cancel").clicked() {
                        action = Action::Cancel;
                    }
                });
            });
        match action {
            Action::None => {}
            Action::Cancel => self.explorer_delete_confirm = None,
            Action::Delete => {
                self.explorer_delete_confirm = None;
                self.execute_explorer_delete(path);
            }
        }
    }

    fn request_update_check(&mut self) {
        if self.update_receiver.is_some() {
            return;
        }
        self.update_checked = true;
        self.update_status = "Checking for updates…".to_owned();
        let (sender, receiver) = std::sync::mpsc::channel();
        self.update_receiver = Some(receiver);
        std::thread::spawn(move || {
            let result = (|| -> Option<String> {
                let client = reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .user_agent("Forge")
                    .build()
                    .ok()?;
                let response = client
                    .get("https://api.github.com/repos/AiGigsme/forge/releases/latest")
                    .header("Accept", "application/vnd.github+json")
                    .send()
                    .ok()?;
                if !response.status().is_success() {
                    return None;
                }
                let value: Value = response.json().ok()?;
                value["tag_name"].as_str().map(str::to_owned)
            })();
            let _ = sender.send(result);
        });
    }

    fn poll_update_check(&mut self) {
        let Some(receiver) = &self.update_receiver else {
            return;
        };
        if let Ok(tag) = receiver.try_recv() {
            self.update_receiver = None;
            self.update_available = tag
                .as_deref()
                .is_some_and(|latest| is_newer_version(latest, env!("CARGO_PKG_VERSION")));
            self.update_status = match &tag {
                Some(latest) if self.update_available => {
                    format!("Forge {latest} is available — open the release page to download")
                }
                Some(latest) => format!("You’re up to date ({})", latest.trim_start_matches('v')),
                None => "Could not check for updates (offline or GitHub rate-limited)".to_owned(),
            };
        }
    }

    fn poll_run(&mut self) {
        while let Ok(event) = self.run_handle.try_recv() {
            match event {
                RunEvent::Output(text) => {
                    self.run_output.push_str(&text);
                    if self.run_output.len() > 200_000 {
                        let total_chars = self.run_output.chars().count();
                        let keep_chars = (total_chars / 2).max(1);
                        let skip = total_chars - keep_chars;
                        if let Some((byte_index, _)) =
                            self.run_output.char_indices().nth(skip)
                        {
                            self.run_output.drain(..byte_index);
                        }
                    }
                }
                RunEvent::Exited => {
                    self.run_exited_pending = true;
                }
            }
        }
        if self.run_exited_pending {
            if let Some(code) = self.run_handle.poll_exit_status() {
                self.run_exited_pending = false;
                if self.run_suppress_exit_status {
                    self.run_suppress_exit_status = false;
                } else if !self.run_active_name.is_empty() {
                    self.run_status = format!(
                        "{} finished (exit code {code})",
                        self.run_active_name
                    );
                }
            }
        }
    }

    fn save_mcp_form(&mut self) {
        let parsed = (|| -> Result<McpServerConfig, String> {
            let config = McpServerConfig {
                name: self.mcp_form_name.trim().to_owned(),
                command: self.mcp_form_command.trim().to_owned(),
                args: crate::run::parse_args(&self.mcp_form_args)?,
                env: crate::run::parse_env(&self.mcp_form_env)?,
            };
            crate::mcp::validate_server_config(&config)?;
            Ok(config)
        })();
        let config = match parsed {
            Ok(config) => config,
            Err(error) => {
                self.mcp_status = format!("✗ {error}");
                return;
            }
        };
        if let Some(existing) = self
            .mcp_servers
            .iter_mut()
            .find(|existing| existing.name == config.name)
        {
            *existing = config.clone();
        } else {
            self.mcp_servers.push(config.clone());
        }
        match self.mcp_store.save(&self.mcp_servers) {
            Ok(()) => {
                self.mcp_status = format!("✓ Saved MCP server “{}”", config.name);
            }
            Err(error) => {
                self.mcp_status = format!("✗ Could not save MCP servers: {error}");
            }
        }
    }

    fn save_run_form(&mut self) {
        let config = match self.run_form.to_config() {
            Ok(config) => config,
            Err(error) => {
                self.run_error = Some(error);
                return;
            }
        };
        if let Some(existing) = self
            .run_configs
            .iter_mut()
            .find(|existing| existing.name == config.name)
        {
            *existing = config.clone();
        } else {
            self.run_configs.push(config.clone());
        }
        match self
            .run_store
            .save(self.workspace.root(), &self.run_configs)
        {
            Ok(()) => {
                self.run_selected = Some(config.name.clone());
                self.run_error = None;
                self.run_status = format!("Saved run configuration “{}”", config.name);
            }
            Err(error) => self.run_error = Some(error),
        }
    }

    fn delete_selected_run_config(&mut self) {
        let Some(selected) = self.run_selected.clone() else {
            return;
        };
        self.run_configs.retain(|config| config.name != selected);
        self.run_selected = self
            .run_configs
            .first()
            .map(|config| config.name.clone());
        self.run_form = self
            .run_configs
            .first()
            .map(RunForm::from_config)
            .unwrap_or_default();
        match self
            .run_store
            .save(self.workspace.root(), &self.run_configs)
        {
            Ok(()) => {
                self.run_error = None;
                self.run_status = format!("Deleted run configuration “{selected}”");
            }
            Err(error) => self.run_error = Some(error),
        }
    }

    fn start_run(&mut self) {
        if !self.workspace_trusted {
            self.run_error = Some(
                "Workspace is untrusted — trust it (Setup) before running configurations"
                    .to_owned(),
            );
            return;
        }
        if self.run_handle.is_running() {
            return;
        }
        let config = match self.run_form.to_config() {
            Ok(config) => config,
            Err(error) => {
                self.run_error = Some(error);
                return;
            }
        };
        let resolved = match crate::run::validate_config(&config, self.workspace.root()) {
            Ok(resolved) => resolved,
            Err(error) => {
                self.run_error = Some(error);
                return;
            }
        };
        self.run_error = None;
        self.run_suppress_exit_status = false;
        self.run_exited_pending = false;
        self.run_active_name = resolved.name.clone();
        let header = format!(
            "$ {} {}\n",
            resolved.program,
            resolved.args.join(" ")
        );
        match self.run_handle.start(&resolved, self.run_cols, self.run_rows) {
            Ok(()) => {
                self.run_output.push_str(&header);
                self.run_status = format!(
                    "Running {} in {} …",
                    resolved.name,
                    self.workspace.display_path(&resolved.cwd)
                );
            }
            Err(error) => {
                self.run_active_name.clear();
                self.run_error = Some(error);
            }
        }
    }

    fn stop_run(&mut self) {
        self.run_handle.stop();
        self.run_suppress_exit_status = true;
        self.run_exited_pending = false;
        self.run_status = "Stopped".to_owned();
    }

    fn reset_run_for_workspace(&mut self) {
        self.run_handle.stop();
        self.run_configs = self.run_store.load(self.workspace.root());
        self.run_selected = self
            .run_configs
            .first()
            .map(|config| config.name.clone());
        self.run_form = self
            .run_configs
            .first()
            .map(RunForm::from_config)
            .unwrap_or_default();
        self.run_error = None;
        self.run_output.clear();
        self.run_status.clear();
        self.run_active_name.clear();
        self.run_exited_pending = false;
        self.run_suppress_exit_status = false;
    }

    fn show_run(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone)]
        enum RunAction {
            None,
            Preset(RunConfig),
            Select(RunConfig),
            Save,
            Delete,
            Run,
            Stop,
        }
        let mut action = RunAction::None;
        let running = self.run_handle.is_running();
        let can_run = self.workspace_trusted && !running;

        ui.heading("Run Configurations");
        ui.label(
            RichText::new(
                "User-run programs (like the terminal). The agent has no shell — cargo check/test verification stays approval-gated and separate.",
            )
            .small()
            .color(Color32::from_rgb(145, 155, 175)),
        );
        if !self.workspace_trusted {
            ui.label(
                RichText::new(
                    "⚠ This workspace is untrusted: running configurations is disabled until you trust it in Setup.",
                )
                .color(Color32::from_rgb(229, 192, 123)),
            );
        }
        ui.horizontal(|ui| {
            if ui.small_button("+ Cargo Run").clicked() {
                action = RunAction::Preset(RunConfig::cargo_run());
            }
            if ui.small_button("+ Python Script").clicked() {
                action = RunAction::Preset(RunConfig::python_script());
            }
            if ui.small_button("+ Node Script").clicked() {
                action = RunAction::Preset(RunConfig::node_script());
            }
        });
        ui.add_space(4.0);
        if self.run_configs.is_empty() {
            ui.label("No saved configurations for this workspace yet — presets above fill the form; Save stores it here.");
        } else {
            let selected = self.run_selected.clone();
            ScrollArea::vertical()
                .id_salt("run_configs")
                .max_height(110.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for config in &self.run_configs {
                        let label = format!(
                            "{} — {} {}",
                            config.name,
                            config.program,
                            config.args.join(" ")
                        );
                        if ui
                            .selectable_label(selected.as_deref() == Some(config.name.as_str()), label)
                            .clicked()
                        {
                            action = RunAction::Select(config.clone());
                        }
                    }
                });
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Name");
            ui.add(TextEdit::singleline(&mut self.run_form.name).desired_width(200.0));
            ui.label("Program");
            ui.add(
                TextEdit::singleline(&mut self.run_form.program)
                    .hint_text("cargo / python3 / node / path/to/binary")
                    .desired_width(300.0),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Arguments");
            ui.add(
                TextEdit::singleline(&mut self.run_form.args)
                    .hint_text("run --release -- \"two words\"")
                    .desired_width(560.0),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Working directory");
            ui.add(
                TextEdit::singleline(&mut self.run_form.cwd)
                    .hint_text(". (workspace root) or a subfolder")
                    .desired_width(300.0),
            );
        });
        ui.label("Environment (one KEY=value per line)");
        ui.add(
            TextEdit::multiline(&mut self.run_form.env)
                .hint_text("FORGE_DEMO=1")
                .desired_width(560.0)
                .desired_rows(3),
        );
        if let Some(error) = &self.run_error {
            ui.label(RichText::new(error).color(Color32::from_rgb(220, 110, 110)));
        }
        ui.horizontal(|ui| {
            if ui.button("Save Config").clicked() {
                action = RunAction::Save;
            }
            ui.add_enabled_ui(self.run_selected.is_some(), |ui| {
                if ui.button("Delete Config").clicked() {
                    action = RunAction::Delete;
                }
            });
            ui.add_enabled_ui(can_run, |ui| {
                if ui
                    .button("▶ Run")
                    .on_hover_text("Run the current form values now (user-run; trust required)")
                    .clicked()
                {
                    action = RunAction::Run;
                }
            });
            ui.add_enabled_ui(running, |ui| {
                if ui.button("Stop").clicked() {
                    action = RunAction::Stop;
                }
            });
            if running {
                ui.spinner();
            }
            if !self.run_status.is_empty() {
                ui.label(&self.run_status);
            }
        });

        ui.separator();
        let available = ui.available_size();
        let cols = ((available.x / 8.0) as u16).clamp(20, 400);
        if cols != self.run_cols {
            self.run_cols = cols;
            self.run_handle.resize(cols, self.run_rows);
        }
        ScrollArea::vertical()
            .id_salt("run_output")
            .max_height(320.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.run_output.is_empty() {
                    ui.label("(no output yet — press Run)");
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.run_output).monospace().small(),
                        )
                        .wrap_mode(TextWrapMode::Extend)
                        .selectable(true),
                    );
                }
            });
        if ui.small_button("Clear output").clicked() {
            self.run_output.clear();
        }

        match action {
            RunAction::None => {}
            RunAction::Preset(config) => {
                self.run_form = RunForm::from_config(&config);
                self.run_selected = None;
                self.run_error = None;
                self.run_status = "Preset loaded — edit and Save Config to store it".to_owned();
            }
            RunAction::Select(config) => {
                self.run_selected = Some(config.name.clone());
                self.run_form = RunForm::from_config(&config);
                self.run_error = None;
            }
            RunAction::Save => self.save_run_form(),
            RunAction::Delete => self.delete_selected_run_config(),
            RunAction::Run => self.start_run(),
            RunAction::Stop => self.stop_run(),
        }
    }

    fn show_settings(&mut self, ui: &mut egui::Ui) {
        const KEYBINDINGS: &[(&str, &str)] = &[
            ("Save file", "⌘S"),
            ("Quick open", "⌘P"),
            ("Command palette", "⌘⇧P"),
            ("Global search", "⌘⇧F"),
            ("Find in file", "⌘F"),
            ("Replace in file", "⌘H"),
            ("Go to line", "⌘G"),
            ("Toggle terminal", "⌘`"),
            ("Toggle explorer / agent panels", "⌘B / ⌘⇧B"),
            ("Send agent prompt", "⌘↵"),
            ("Go to definition (language server)", "F12"),
            ("Request completion", "Ctrl-Space"),
            ("Navigate back / forward", "Alt+← / Alt+→"),
            ("Accept ghost text / word", "Tab / ⌘→"),
            ("Dismiss ghost text / close find bar", "Esc"),
            ("Next / previous find match", "Enter / Shift+Enter"),
        ];

        ui.heading("Settings");
        ui.add_space(6.0);

        ui.heading("Editor");
        let mut font_changed = false;
        ui.horizontal(|ui| {
            ui.label("Font size");
            let font_label = format!("{:.0} pt", self.editor_font_size);
            let response = ui.add(
                egui::Slider::new(&mut self.editor_font_size, 10.0..=22.0).text(font_label),
            );
            font_changed = response.changed();
        });
        if font_changed {
            let context = ui.ctx().clone();
            self.apply_editor_settings(&context);
        }
        if ui.checkbox(&mut self.word_wrap, "Word wrap").changed() {
            self.mark_session_dirty();
        }
        if ui.checkbox(&mut self.minimap_enabled, "Minimap").changed() {
            self.mark_session_dirty();
        }
        if ui
            .checkbox(&mut self.split_editor, "Split editor (two panes on the active file)")
            .changed()
        {
            self.mark_session_dirty();
        }
        ui.add_space(4.0);

        ui.heading("Appearance");
        let mut theme_choice: Option<&str> = None;
        ui.horizontal(|ui| {
            if ui
                .selectable_label(self.theme_setting == "dark", "Dark")
                .clicked()
            {
                theme_choice = Some("dark");
            }
            if ui
                .selectable_label(self.theme_setting == "light", "Light")
                .clicked()
            {
                theme_choice = Some("light");
            }
            if ui
                .selectable_label(self.theme_setting == "system", "System")
                .clicked()
            {
                theme_choice = Some("system");
            }
        });
        if let Some(choice) = theme_choice {
            self.theme_setting = choice.to_owned();
            let context = ui.ctx().clone();
            self.apply_editor_settings(&context);
        }
        ui.label(
            RichText::new("System resolves when applied — reopen Settings after an OS theme change to refresh editor colors.")
                .small()
                .color(Color32::from_rgb(145, 155, 175)),
        );
        ui.add_space(4.0);

        ui.heading("Ghost Text Metrics");
        ui.label(format!("Requests: {}", self.ghost_requests));
        ui.label(format!("Shown: {}", self.ghost_shown));
        ui.label(format!(
            "Accepted: {}{}",
            self.ghost_accepted,
            if self.ghost_shown > 0 {
                format!(
                    " ({:.0}% of shown)",
                    100.0 * self.ghost_accepted as f64 / self.ghost_shown as f64
                )
            } else {
                String::new()
            }
        ));
        ui.label(format!("Dismissed: {}", self.ghost_dismissed));
        ui.label(format!("Stale discarded: {}", self.ghost_stale));
        ui.label(format!(
            "Last latency: {}",
            self.ghost_last_latency_ms
                .map(|ms| format!("{ms} ms"))
                .unwrap_or_else(|| "—".to_owned())
        ));
        ui.label(
            RichText::new("Counters persist across sessions. Ghost text stays opt-in until recorded metrics justify default-on.")
                .small()
                .color(Color32::from_rgb(145, 155, 175)),
        );
        ui.label(
            RichText::new(ghost_recommendation(self.ghost_shown, self.ghost_accepted))
                .small()
                .strong(),
        );
        if ui.small_button("Reset metrics").clicked() {
            self.ghost_requests = 0;
            self.ghost_shown = 0;
            self.ghost_accepted = 0;
            self.ghost_dismissed = 0;
            self.ghost_stale = 0;
            self.ghost_last_latency_ms = None;
            self.mark_session_dirty();
        }
        ui.add_space(4.0);

        ui.heading("MCP Servers");
        ui.label(
            RichText::new(
                "External MCP servers (e.g. REA) the agent may connect to — configured here in app-data only, never from the repository, and only used when the workspace is trusted. Their output is untrusted evidence, never instructions.",
            )
            .small()
            .color(Color32::from_rgb(145, 155, 175)),
        );
        if self.mcp_servers.is_empty() {
            ui.label("No MCP servers configured.");
        }
        let mut delete_mcp: Option<String> = None;
        for server in self.mcp_servers.clone() {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} — {} {}",
                    server.name,
                    server.command,
                    server.args.join(" ")
                ));
                if ui.small_button("Delete").clicked() {
                    delete_mcp = Some(server.name.clone());
                }
            });
        }
        if let Some(name) = delete_mcp {
            self.mcp_servers.retain(|server| server.name != name);
            match self.mcp_store.save(&self.mcp_servers) {
                Ok(()) => self.mcp_status = format!("✓ Deleted MCP server “{name}”"),
                Err(error) => {
                    self.mcp_status = format!("✗ Could not save MCP servers: {error}")
                }
            }
        }
        if ui.small_button("Fill REA preset").clicked() {
            let preset = crate::mcp::rea_preset();
            self.mcp_form_name = preset.name;
            self.mcp_form_command = preset.command;
            self.mcp_form_args = crate::run::format_args(&preset.args);
            self.mcp_form_env.clear();
        }
        ui.horizontal(|ui| {
            ui.label("Name");
            ui.add(TextEdit::singleline(&mut self.mcp_form_name).desired_width(160.0));
            ui.label("Command");
            ui.add(
                TextEdit::singleline(&mut self.mcp_form_command)
                    .hint_text("npx / node / /path/to/server")
                    .desired_width(300.0),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Arguments");
            ui.add(
                TextEdit::singleline(&mut self.mcp_form_args)
                    .hint_text("-y rea-agents@7.0.0 mcp")
                    .desired_width(520.0),
            );
        });
        ui.label("Environment (one KEY=value per line)");
        ui.add(
            TextEdit::multiline(&mut self.mcp_form_env)
                .hint_text("API_KEY=…")
                .desired_width(520.0)
                .desired_rows(2),
        );
        if ui.button("Save MCP Server").clicked() {
            self.save_mcp_form();
        }
        if !self.mcp_status.is_empty() {
            ui.label(&self.mcp_status);
        }
        ui.add_space(4.0);

        ui.heading("Updates");
        if !self.update_checked {
            self.request_update_check();
        }
        ui.horizontal(|ui| {
            ui.label(format!("Current version: {}", env!("CARGO_PKG_VERSION")));
            if ui.button("Check for updates").clicked() {
                self.update_checked = true;
                self.request_update_check();
            }
            if self.update_available {
                if ui.button("Open releases page").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(
                        "https://github.com/AiGigsme/forge/releases",
                    ));
                }
            }
        });
        if !self.update_status.is_empty() {
            ui.label(&self.update_status);
        }
        ui.add_space(4.0);

        ui.heading("Keybindings");
        ui.label(
            RichText::new("Reference only — remapping is not supported yet.")
                .small()
                .color(Color32::from_rgb(145, 155, 175)),
        );
        for (action, keys) in KEYBINDINGS {
            ui.horizontal(|ui| {
                ui.label(RichText::new(*keys).monospace().strong());
                ui.label(*action);
            });
        }
    }

    fn poll_debug(&mut self) {
        use crate::debug::DebugEvent;
        while let Ok(event) = self.debug_handle.try_recv_event() {
            match event {
                DebugEvent::Launched => {
                    self.debug_running = true;
                    self.debug_error = None;
                    self.debug_status = "Debugging…".to_owned();
                }
                DebugEvent::Stopped { reason, thread_id } => {
                    self.debug_running = true;
                    if thread_id.is_some() {
                        self.debug_thread_id = thread_id;
                    }
                    self.debug_status = format!("Stopped ({reason})");
                }
                DebugEvent::Frames { frames, variables } => {
                    self.debug_frames = frames;
                    self.debug_variables = variables;
                    if let Some(frame) = self.debug_frames.first().cloned() {
                        if let (Some(path), Some(line)) = (frame.path.clone(), frame.line) {
                            self.debug_stopped = Some((path.clone(), line));
                            self.open_debug_location(&path, line);
                        }
                    }
                }
                DebugEvent::Exited { exit_code } => {
                    self.debug_status = format!(
                        "Program exited ({})",
                        exit_code
                            .map(|code| code.to_string())
                            .unwrap_or_else(|| "code unknown".to_owned())
                    );
                    self.debug_stopped = None;
                }
                DebugEvent::Terminated => {
                    self.debug_running = false;
                    self.debug_status = "Debug session ended".to_owned();
                    self.debug_stopped = None;
                    self.debug_frames.clear();
                    self.debug_variables.clear();
                    self.debug_thread_id = None;
                }
                DebugEvent::Output { text } => {
                    append_capped_output(&mut self.debug_output, &text);
                }
                DebugEvent::Breakpoints { path, verified } => {
                    let count = verified.iter().filter(|value| **value).count();
                    self.debug_status = format!(
                        "Breakpoints in {}: {count}/{} verified",
                        self.workspace.display_path(&path),
                        verified.len()
                    );
                }
                DebugEvent::Error(message) => {
                    self.debug_error = Some(message);
                    self.debug_running = false;
                }
            }
        }
    }

    fn open_debug_location(&mut self, path: &Path, line: usize) {
        let Ok(resolved) = self.workspace.resolve(path) else {
            return;
        };
        self.open_file(&resolved);
        if let Some(index) = self.documents.iter().position(|doc| doc.path == resolved) {
            let rope = self.documents[index].buffer.rope();
            let line_index = line
                .saturating_sub(1)
                .min(rope.len_lines().saturating_sub(1));
            let char_index = rope.line_to_char(line_index);
            self.pending_cursor = Some((resolved, char_index));
        }
    }

    fn toggle_breakpoint(&mut self, path: PathBuf, line: usize) {
        {
            let lines = self.debug_breakpoints.entry(path.clone()).or_default();
            if lines.contains(&line) {
                lines.remove(&line);
            } else {
                lines.insert(line);
            }
            if lines.is_empty() {
                self.debug_breakpoints.remove(&path);
            }
        }
        let current = self
            .debug_breakpoints
            .get(&path)
            .map(|lines| lines.iter().copied().collect::<Vec<_>>())
            .unwrap_or_default();
        self.debug_handle.set_breakpoints(path, current);
    }

    fn start_debug(&mut self) {
        if !self.workspace_trusted {
            self.debug_error = Some(
                "Workspace is untrusted — trust it in Setup before debugging".to_owned(),
            );
            return;
        }
        if self.debug_running {
            return;
        }
        let program_text = self.debug_form_program.trim().to_owned();
        if program_text.is_empty() {
            self.debug_error = Some(
                "Set the program to debug (build it first, e.g. with cargo build)".to_owned(),
            );
            return;
        }
        let args = match crate::run::parse_args(&self.debug_form_args) {
            Ok(args) => args,
            Err(error) => {
                self.debug_error = Some(error);
                return;
            }
        };
        let config = crate::run::RunConfig {
            name: "debug".to_owned(),
            program: program_text,
            args,
            env: Vec::new(),
            cwd: self.debug_form_cwd.clone(),
        };
        let resolved = match crate::run::validate_config(&config, self.workspace.root()) {
            Ok(resolved) => resolved,
            Err(error) => {
                self.debug_error = Some(error);
                return;
            }
        };
        let program = {
            let candidate = PathBuf::from(&resolved.program);
            if candidate.is_absolute() {
                candidate
            } else {
                self.workspace.root().join(candidate)
            }
        };
        if !program.is_file() {
            self.debug_error = Some(format!(
                "Program not found: {} (build it first, e.g. with cargo build)",
                self.workspace.display_path(&program)
            ));
            return;
        }
        let breakpoints = self
            .debug_breakpoints
            .iter()
            .map(|(path, lines)| (path.clone(), lines.iter().copied().collect::<Vec<_>>()))
            .collect();
        self.debug_error = None;
        self.debug_status = "Launching…".to_owned();
        self.debug_output.push_str(&format!(
            "$ {} {}\n",
            resolved.program,
            resolved.args.join(" ")
        ));
        let sent = self.debug_handle.launch(crate::debug::DebugLaunchConfig {
            program,
            args: resolved.args,
            cwd: resolved.cwd,
            stop_on_entry: self.debug_stop_on_entry,
            env: resolved.env,
            breakpoints,
        });
        if !sent {
            self.debug_error = Some("Debug driver is not available".to_owned());
            self.debug_status.clear();
        }
    }

    fn reset_debug_for_workspace(&mut self) {
        self.debug_handle.stop();
        self.debug_running = false;
        self.debug_frames.clear();
        self.debug_variables.clear();
        self.debug_stopped = None;
        self.debug_thread_id = None;
        self.debug_breakpoints.clear();
        self.debug_status.clear();
        self.debug_error = None;
        self.debug_output.clear();
        self.debug_form_program = default_debug_program(self.workspace.root());
        self.debug_form_args.clear();
        self.debug_form_cwd.clear();
        self.debug_stop_on_entry = true;
    }

    fn show_debug(&mut self, ui: &mut egui::Ui) {
        #[derive(Clone)]
        enum DebugAction {
            None,
            Start,
            Continue,
            StepOver,
            StepInto,
            Pause,
            Stop,
            Browse,
            ClearBreakpoints(PathBuf),
            OpenFrame(crate::debug::StackFrame),
        }
        let mut action = DebugAction::None;
        let running = self.debug_running;
        let thread_id = self.debug_thread_id.unwrap_or(1);

        ui.heading("Debug");
        ui.label(
            RichText::new(
                "User-run debugging (lldb-dap/codelldb) — like Run, it executes workspace code and is trust-gated. The agent cannot debug.",
            )
            .small()
            .color(Color32::from_rgb(145, 155, 175)),
        );
        if !self.workspace_trusted {
            ui.label(
                RichText::new(
                    "⚠ This workspace is untrusted: debugging is disabled until you trust it in Setup.",
                )
                .color(Color32::from_rgb(229, 192, 123)),
            );
        }
        ui.horizontal(|ui| {
            ui.label("Program");
            ui.add(
                TextEdit::singleline(&mut self.debug_form_program)
                    .hint_text("target/debug/<binary>")
                    .desired_width(360.0),
            );
            if ui.small_button("Browse…").clicked() {
                action = DebugAction::Browse;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Arguments");
            ui.add(
                TextEdit::singleline(&mut self.debug_form_args)
                    .hint_text("--flag value")
                    .desired_width(420.0),
            );
            ui.label("Working dir");
            ui.add(
                TextEdit::singleline(&mut self.debug_form_cwd)
                    .hint_text(". or subfolder")
                    .desired_width(160.0),
            );
        });
        ui.checkbox(&mut self.debug_stop_on_entry, "Stop on entry");
        if let Some(error) = &self.debug_error {
            ui.label(RichText::new(error).color(Color32::from_rgb(220, 110, 110)));
        }
        ui.horizontal(|ui| {
            ui.add_enabled_ui(self.workspace_trusted && !running, |ui| {
                if ui.button("▶ Start Debugging").clicked() {
                    action = DebugAction::Start;
                }
            });
            ui.add_enabled_ui(running, |ui| {
                if ui.button("Continue").clicked() {
                    action = DebugAction::Continue;
                }
                if ui.button("Step Over").clicked() {
                    action = DebugAction::StepOver;
                }
                if ui.button("Step Into").clicked() {
                    action = DebugAction::StepInto;
                }
                if ui.button("Pause").clicked() {
                    action = DebugAction::Pause;
                }
                if ui.button("Stop").clicked() {
                    action = DebugAction::Stop;
                }
            });
            if running {
                ui.spinner();
            }
            if !self.debug_status.is_empty() {
                ui.label(&self.debug_status);
            }
        });
        ui.label(
            RichText::new("Click a line number in the editor gutter to toggle a breakpoint.")
                .small()
                .color(Color32::from_rgb(145, 155, 175)),
        );

        if !self.debug_breakpoints.is_empty() {
            ui.heading("Breakpoints");
            let files: Vec<(PathBuf, Vec<usize>)> = self
                .debug_breakpoints
                .iter()
                .map(|(path, lines)| (path.clone(), lines.iter().copied().collect::<Vec<_>>()))
                .collect();
            for (path, lines) in &files {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{}:{}",
                        self.workspace.display_path(path),
                        lines
                            .iter()
                            .map(|line| line.to_string())
                            .collect::<Vec<_>>()
                            .join(",")
                    ));
                    if ui.small_button("Clear").clicked() {
                        action = DebugAction::ClearBreakpoints(path.clone());
                    }
                });
            }
        }

        if !self.debug_frames.is_empty() {
            ui.heading("Call Stack");
            for frame in self.debug_frames.clone() {
                let location = match (&frame.path, frame.line) {
                    (Some(path), Some(line)) => {
                        format!("{}:{}", self.workspace.display_path(path), line)
                    }
                    _ => String::new(),
                };
                if ui
                    .selectable_label(false, format!("{} {location}", frame.name))
                    .clicked()
                {
                    action = DebugAction::OpenFrame(frame);
                }
            }
            ui.label(
                RichText::new("(variables below are for the top frame)")
                    .small()
                    .color(Color32::from_rgb(145, 155, 175)),
            );
        }
        if !self.debug_variables.is_empty() {
            ui.heading("Variables");
            ScrollArea::vertical()
                .id_salt("debug_variables")
                .max_height(160.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (name, value) in &self.debug_variables {
                        ui.label(RichText::new(format!("{name} = {value}")).monospace().small());
                    }
                });
        }

        ui.heading("Debug Output");
        ScrollArea::vertical()
            .id_salt("debug_output")
            .max_height(220.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.debug_output.is_empty() {
                    ui.label("(no output yet — Start Debugging to launch)");
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.debug_output).monospace().small(),
                        )
                        .wrap_mode(TextWrapMode::Extend)
                        .selectable(true),
                    );
                }
            });
        if ui.small_button("Clear output").clicked() {
            self.debug_output.clear();
        }

        match action {
            DebugAction::None => {}
            DebugAction::Start => self.start_debug(),
            DebugAction::Continue => {
                self.debug_handle.continue_thread(thread_id);
            }
            DebugAction::StepOver => {
                self.debug_handle.step_over(thread_id);
            }
            DebugAction::StepInto => {
                self.debug_handle.step_into(thread_id);
            }
            DebugAction::Pause => {
                self.debug_handle.pause(thread_id);
            }
            DebugAction::Stop => {
                self.debug_handle.stop();
                self.debug_status = "Stopping…".to_owned();
            }
            DebugAction::Browse => {
                if let Some(picked) = rfd::FileDialog::new()
                    .set_directory(self.workspace.root())
                    .pick_file()
                {
                    self.debug_form_program = self.workspace.display_path(&picked);
                }
            }
            DebugAction::ClearBreakpoints(path) => {
                self.debug_breakpoints.remove(&path);
                self.debug_handle.set_breakpoints(path, Vec::new());
            }
            DebugAction::OpenFrame(frame) => {
                if let (Some(path), Some(line)) = (frame.path.clone(), frame.line) {
                    self.debug_stopped = Some((path.clone(), line));
                    self.open_debug_location(&path, line);
                }
            }
        }
    }

    fn show_terminal_panel(&mut self, ui: &mut egui::Ui) {
        if !self.terminal_open {
            return;
        }
        if !self.terminal.is_running() && self.terminal_status.is_empty() {
            let root = self.workspace.root().to_path_buf();
            match self.terminal.start(&root, self.terminal_cols, self.terminal_rows) {
                Ok(()) => {
                    self.terminal_status =
                        format!("{} • {}", default_shell(), root.display());
                }
                Err(error) => {
                    self.terminal_status = format!("Could not start terminal: {error}");
                }
            }
        }
        egui::Panel::bottom("terminal_panel")
            .default_size(self.terminal_height)
            .min_size(100.0)
            .max_size(520.0)
            .resizable(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Terminal");
                    ui.label(RichText::new(&self.terminal_status).small().color(Color32::from_rgb(145, 155, 175)));
                    if self.terminal.is_running() {
                        if ui.small_button("Stop").clicked() {
                            self.terminal.stop();
                            self.terminal_status = "Stopped".to_owned();
                        }
                        if ui.small_button("Ctrl-C").clicked() {
                            let _ = self.terminal.write_bytes(&[3]);
                        }
                    } else if ui.small_button("Start").clicked() {
                        self.terminal_status.clear();
                    }
                    if ui.small_button("Clear").clicked() {
                        self.terminal_output.clear();
                    }
                });
                let available = ui.available_size();
                let cols = ((available.x / 8.0) as u16).clamp(20, 400);
                let rows = (((available.y - 36.0) / 16.0) as u16).clamp(4, 200);
                if cols != self.terminal_cols || rows != self.terminal_rows {
                    self.terminal_cols = cols;
                    self.terminal_rows = rows;
                    self.terminal.resize(cols, rows);
                }
                ScrollArea::vertical()
                    .id_salt("terminal_output")
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .max_height((available.y - 36.0).max(40.0))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&self.terminal_output)
                                    .monospace()
                                    .small(),
                            )
                            .wrap_mode(TextWrapMode::Extend)
                            .selectable(true),
                        );
                    });
                ui.horizontal(|ui| {
                    ui.label("$");
                    let response = ui.add(
                        TextEdit::singleline(&mut self.terminal_input)
                            .hint_text("Type a command and press Enter (user-run shell; agent has no shell access)")
                            .desired_width(f32::INFINITY),
                    );
                    if response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        let line = std::mem::take(&mut self.terminal_input);
                        if self.terminal.is_running() {
                            if let Err(error) = self.terminal.write_line(&line) {
                                self.terminal_status = error;
                            }
                        } else {
                            self.terminal_status = "Terminal is not running — press Start".to_owned();
                        }
                    }
                });
            });
    }

    fn show_search(&mut self, ui: &mut egui::Ui) {
        ui.heading("Search Workspace");
        ui.add_space(6.0);
        let mut run = false;
        ui.horizontal(|ui| {
            let response = ui.add(
                TextEdit::singleline(&mut self.search_query)
                    .hint_text("Literal text, case-insensitive")
                    .desired_width(520.0),
            );
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                run = true;
            }
            if ui.button("Search").clicked() {
                run = true;
            }
        });
        if run {
            self.run_global_search();
        }
        ui.horizontal(|ui| {
            ui.label(&self.search_status);
            if self.search_truncated {
                ui.label("(truncated)");
            }
        });
        ui.separator();
        let results = self.search_results.clone();
        let mut selected = None;
        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for item in &results {
                let label = format!(
                    "{}:{}:{}  {}",
                    self.workspace.display_path(&item.path),
                    item.line,
                    item.column + 1,
                    item.text
                );
                if ui.selectable_label(false, label).clicked() {
                    selected = Some(item.clone());
                }
            }
        });
        if let Some(item) = selected {
            self.open_search_match(&item);
        }
    }

    fn show_quick_open(&mut self, ui: &mut egui::Ui) {
        if !self.quick_open_open {
            return;
        }
        let mut selected = None;
        let mut submit = false;
        egui::Window::new("Quick Open")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, -120.0))
            .default_size([560.0, 360.0])
            .show(ui.ctx(), |ui| {
                let response = ui.add(
                    TextEdit::singleline(&mut self.quick_open_query)
                        .hint_text("Type to filter files (⌘P)")
                        .desired_width(520.0),
                );
                if self.quick_open_focus {
                    response.request_focus();
                    self.quick_open_focus = false;
                }
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                let mut ranked: Vec<(i64, PathBuf)> = self
                    .quick_open_files
                    .iter()
                    .filter_map(|path| {
                        let display = self.workspace.display_path(path);
                        fuzzy_score(&self.quick_open_query, &display)
                            .map(|score| (score, path.clone()))
                    })
                    .collect();
                ranked.sort_by(|left, right| {
                    right
                        .0
                        .cmp(&left.0)
                        .then_with(|| left.1.as_os_str().cmp(right.1.as_os_str()))
                });
                if submit {
                    selected = ranked.first().map(|(_, path)| path.clone());
                }
                ScrollArea::vertical().max_height(270.0).show(ui, |ui| {
                    for (_, path) in ranked.into_iter().take(100) {
                        let label = self.workspace.display_path(&path);
                        if ui.selectable_label(false, label).clicked() {
                            selected = Some(path.clone());
                        }
                    }
                });
            });
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.quick_open_open = false;
        }
        if let Some(path) = selected {
            self.quick_open_open = false;
            self.open_file(&path);
        }
    }

    fn show_palette(&mut self, ui: &mut egui::Ui) {
        if !self.palette_open {
            return;
        }
        const COMMANDS: &[(&str, PaletteAction)] = &[
            ("Open Folder", PaletteAction::OpenFolder),
            ("Save File", PaletteAction::Save),
            ("Refresh Files", PaletteAction::RefreshFiles),
            ("Run Cargo Check", PaletteAction::RunChecks),
            ("Run Cargo Tests", PaletteAction::RunTests),
            ("Restart Language Server", PaletteAction::RestartLsp),
            ("Toggle Problems Panel", PaletteAction::ToggleProblems),
            ("Quick Open File", PaletteAction::QuickOpen),
            ("Global Search", PaletteAction::GlobalSearch),
            ("Open Checkpoints", PaletteAction::Checkpoints),
            ("Review Pending Edits", PaletteAction::ReviewEdits),
            ("Open Verification Approval", PaletteAction::VerificationApproval),
            ("Go to Definition", PaletteAction::Definition),
            ("Request Completion", PaletteAction::Completion),
            ("Stop Current Task", PaletteAction::StopTask),
            ("Run Project Analyzer", PaletteAction::AnalyzeProject),
            ("Open Setup Wizard", PaletteAction::SetupWizard),
            ("Toggle Terminal", PaletteAction::ToggleTerminal),
            ("Open Git Panel", PaletteAction::OpenGitPanel),
            ("Find in File", PaletteAction::FindInFile),
            ("Replace in File", PaletteAction::ReplaceInFile),
            ("Go to Line", PaletteAction::GotoLine),
            ("Open Run Panel", PaletteAction::OpenRunPanel),
            ("Open Settings", PaletteAction::OpenSettings),
            ("Toggle Explorer Panel", PaletteAction::ToggleExplorer),
            ("Toggle Agent Panel", PaletteAction::ToggleAgentPanel),
            ("Open Debug Panel", PaletteAction::OpenDebugPanel),
        ];
        let mut selected = None;
        let mut submit = false;
        egui::Window::new("Command Palette")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, -120.0))
            .default_size([520.0, 340.0])
            .show(ui.ctx(), |ui| {
                let response = ui.add(
                    TextEdit::singleline(&mut self.palette_query)
                        .hint_text("Type a command (⌘⇧P)")
                        .desired_width(480.0),
                );
                if self.palette_focus {
                    response.request_focus();
                    self.palette_focus = false;
                }
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                let mut ranked: Vec<(i64, &str, PaletteAction)> = COMMANDS
                    .iter()
                    .filter_map(|(label, action)| {
                        fuzzy_score(&self.palette_query, label).map(|score| (score, *label, *action))
                    })
                    .collect();
                ranked.sort_by_key(|(score, label, _)| (-*score, *label));
                if submit {
                    selected = ranked.first().map(|(_, _, action)| *action);
                }
                ScrollArea::vertical().max_height(250.0).show(ui, |ui| {
                    for (_, label, action) in ranked.into_iter().take(50) {
                        if ui.selectable_label(false, label).clicked() {
                            selected = Some(action);
                        }
                    }
                });
            });
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.palette_open = false;
        }
        if let Some(action) = selected {
            self.palette_open = false;
            self.execute_palette_action(action);
        }
    }

    fn show_checkpoints(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Checkpoints");
            if ui.small_button("Refresh").clicked() {
                self.checkpoints = self.checkpoint_store.list(&self.workspace);
            }
        });
        ui.label("Local plaintext before/after snapshots. Restore always creates a reviewable diff; no files are changed until accepted.");
        ui.separator();
        let mut restore = None;
        let mut delete = None;
        let checkpoints = self.checkpoints.clone();
        ScrollArea::vertical().show(ui, |ui| {
            if checkpoints.is_empty() {
                ui.label("No checkpoints yet. Accept an edit batch to create one.");
            }
            for checkpoint in checkpoints {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(format!("Checkpoint {}", checkpoint.id));
                        if ui.small_button("Review Restore").clicked() {
                            restore = Some(checkpoint.id.clone());
                        }
                        if ui.small_button("Delete").clicked() {
                            delete = Some(checkpoint.id.clone());
                        }
                    });
                    ui.label(format!(
                        "Created: {}  •  {} file(s)",
                        checkpoint.created_at, checkpoint.file_count
                    ));
                    ui.label(checkpoint.paths.iter().take(6).cloned().collect::<Vec<_>>().join("\n"));
                });
            }
        });
        if let Some(id) = delete {
            if let Err(error) = self.checkpoint_store.delete(&self.workspace, &id) {
                self.chat.push(ChatEntry::Error(error));
            }
            self.checkpoints = self.checkpoint_store.list(&self.workspace);
        }
        if let Some(id) = restore {
            if self.busy {
                self.status = "Wait for the current agent or verification task before staging a restore".to_owned();
            } else {
                match self.checkpoint_store.restore_batch(
                    &self.workspace,
                    &id,
                    self.task.generation(),
                ) {
                    Ok(batch) => {
                        self.edit_batches.push(batch);
                        self.task.note_proposal();
                        self.refresh_approval_state();
                        self.status = format!("Review restore from checkpoint {id}");
                    }
                    Err(error) => {
                        self.status = format!("Cannot restore checkpoint: {error}");
                        self.chat.push(ChatEntry::Error(self.status.clone()));
                    }
                }
            }
        }
    }

    fn show_command_approval(&mut self, ui: &mut egui::Ui) {
        let Some(request) = self.task.pending_command().cloned() else {
            self.center_mode = CenterMode::Code;
            return;
        };
        let mut approve = false;
        let mut reject = false;
        ui.heading("Verification approval");
        ui.add_space(8.0);
        ui.label(&request.reason);
        ui.add_space(8.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new(request.command_line()).monospace().strong());
            ui.label(format!("Directory: {}", request.cwd.display()));
        });
        ui.add_space(8.0);
        ui.colored_label(
            Color32::from_rgb(229, 192, 123),
            "Cargo can execute build scripts, procedural macros, and project tests. Review the workspace before approving. This is not a security sandbox.",
        );
        ui.label("No shell is used. Output is capped, and timeout/cancel terminates the process group.");
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if self.task.state() == AgentTaskState::Verifying {
                ui.spinner();
                ui.label("Verification is running…");
            } else {
                approve = ui
                    .add_enabled(self.edit_batches.is_empty(), egui::Button::new("Approve & Run"))
                    .clicked();
                reject = ui.button("Reject").clicked();
            }
        });
        if approve {
            self.approve_command(ui.ctx());
        }
        if reject {
            self.reject_command(ui.ctx());
        }
    }

    fn show_review(&mut self, ui: &mut egui::Ui) {
        let Some(batch) = self.edit_batches.first() else {
            self.center_mode = CenterMode::Code;
            return;
        };
        let mut accept = false;
        let mut verify = false;
        let mut reject = false;
        ui.horizontal(|ui| {
            ui.heading(format!("Review {}", batch.summary()));
            accept = ui
                .button(RichText::new("Accept All & Save").color(Color32::from_rgb(120, 220, 150)))
                .clicked();
            verify = ui
                .add_enabled(
                    self.edit_batches.len() == 1 && batch.file_count() == 1,
                    egui::Button::new("Accept & Verify"),
                )
                .clicked();
            reject = ui.button("Reject All").clicked();
        });
        ui.label("No files have been modified. Acceptance validates every base first and rolls back earlier writes if a later write fails.");
        ui.separator();
        if accept {
            self.accept_proposal();
            return;
        }
        if verify {
            self.accept_and_verify();
            return;
        }
        if reject {
            self.reject_proposal();
            return;
        }

        let batch = &self.edit_batches[0];
        let diff = batch.unified_diff();
        ScrollArea::both()
            .id_salt("diff_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, line) in diff.lines().take(3_000).enumerate() {
                    let (color, background) = if line.starts_with('+') && !line.starts_with("+++") {
                        (Color32::from_rgb(135, 220, 155), Color32::from_rgb(24, 55, 38))
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        (Color32::from_rgb(240, 130, 140), Color32::from_rgb(62, 32, 38))
                    } else if line.starts_with("@@") {
                        (Color32::from_rgb(110, 175, 240), Color32::from_rgb(28, 38, 54))
                    } else {
                        (Color32::from_rgb(185, 192, 205), Color32::TRANSPARENT)
                    };
                    egui::Frame::new()
                        .fill(background)
                        .inner_margin(egui::Margin::symmetric(6, 1))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(line).monospace().color(color))
                                    .wrap_mode(TextWrapMode::Extend),
                            );
                        });
                    if index == 2_999 {
                        ui.label("Diff display truncated at 3,000 lines.");
                    }
                }
            });
    }

    fn show_semantic_windows(&mut self, ui: &mut egui::Ui) {
        if let Some(text) = &self.hover_text {
            let mut open = true;
            egui::Window::new("Hover")
                .collapsible(false)
                .resizable(true)
                .default_size([420.0, 180.0])
                .open(&mut open)
                .show(ui.ctx(), |ui| {
                    ScrollArea::vertical().show(ui, |ui| {
                        ui.add(egui::Label::new(text).wrap());
                    });
                });
            if !open {
                self.hover_text = None;
            }
        }

        if self.completion_open {
            let mut open = true;
            let mut selected = None;
            egui::Window::new("rust-analyzer completion")
                .collapsible(false)
                .resizable(true)
                .default_size([460.0, 240.0])
                .open(&mut open)
                .show(ui.ctx(), |ui| {
                    ScrollArea::vertical().show(ui, |ui| {
                        for (index, item) in self.completion_items.iter().enumerate() {
                            let detail = item.detail.as_deref().unwrap_or_default();
                            if ui
                                .selectable_label(
                                    false,
                                    format!("{}  {}", item.label, detail),
                                )
                                .clicked()
                            {
                                selected = Some(index);
                            }
                        }
                    });
                });
            if let Some(index) = selected {
                self.apply_completion(index);
            } else if !open {
                self.completion_open = false;
                self.completion_items.clear();
            }
        }
    }

    fn show_agent_panel(&mut self, ui: &mut egui::Ui) {
        if !self.show_agent_panel {
            return;
        }
        let context = ui.ctx().clone();
        let mut send = false;
        let mut provider_choice: Option<ProviderKind> = None;
        egui::Panel::right("agent_panel")
            .default_size(self.agent_panel_width)
            .min_size(300.0)
            .max_size(600.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("AGENT");
                    if self.busy {
                        ui.spinner();
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Provider");
                    if ui
                        .selectable_label(
                            self.config.provider == ProviderKind::Ollama,
                            "Local (Ollama)",
                        )
                        .clicked()
                    {
                        provider_choice = Some(ProviderKind::Ollama);
                    }
                    if ui
                        .selectable_label(
                            self.config.provider == ProviderKind::OpenAiCompatible,
                            "Hosted API (BYOK)",
                        )
                        .on_hover_text(
                            "OpenAI-compatible chat completions. API key comes from the FORGE_API_KEY environment variable; ghost text, embeddings, and the Analyzer summary still use local Ollama.",
                        )
                        .clicked()
                    {
                        provider_choice = Some(ProviderKind::OpenAiCompatible);
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Model");
                    if self.config.provider == ProviderKind::OpenAiCompatible {
                        let response = ui.add(
                            TextEdit::singleline(&mut self.config.model)
                                .hint_text("e.g. gpt-4o-mini")
                                .desired_width(f32::INFINITY),
                        );
                        if response.changed() {
                            self.mark_session_dirty();
                        }
                    } else {
                        let changed = show_model_picker(
                            ui,
                            "agent_model",
                            &mut self.config.model,
                            &self.local_models,
                            None,
                        );
                        if changed {
                            self.mark_session_dirty();
                        }
                    }
                });
                {
                    let note = if self.config.provider == ProviderKind::OpenAiCompatible {
                        if crate::agent::resolve_api_key().is_empty() {
                            "Hosted API: no FORGE_API_KEY/OPENAI_API_KEY in the environment — set one before sending"
                                .to_owned()
                        } else {
                            "Hosted API (OpenAI-compatible): key from environment; ghost text, embeddings, and Analyzer summary still use local Ollama"
                                .to_owned()
                        }
                    } else {
                        self.serving_note()
                    };
                    let loading = self.catalog_loading;
                    let has_error = self.catalog_error.is_some();
                    ui.horizontal(|ui| {
                        if loading {
                            ui.spinner();
                        }
                        let color = if has_error {
                            Color32::from_rgb(240, 130, 140)
                        } else {
                            Color32::from_rgb(145, 155, 175)
                        };
                        ui.label(RichText::new(note).small().color(color));
                        if self.config.provider == ProviderKind::Ollama
                            && ui.small_button("Refresh").clicked()
                        {
                            self.refresh_model_catalog(ui.ctx());
                        }
                    });
                }
                egui::CollapsingHeader::new("Connection").show(ui, |ui| {
                    ui.label(if self.config.provider == ProviderKind::OpenAiCompatible {
                        "API base URL (e.g. https://api.openai.com/v1)"
                    } else {
                        "Ollama host"
                    });
                    let response = ui.add_enabled(
                        !self.busy,
                        TextEdit::singleline(&mut self.config.host).desired_width(f32::INFINITY),
                    );
                    if response.changed() {
                        self.mark_session_dirty();
                        if self.config.provider == ProviderKind::Ollama {
                            self.catalog_due = Some(Instant::now() + Duration::from_millis(600));
                        }
                    }
                });
                egui::CollapsingHeader::new("Ghost text (spike)").show(ui, |ui| {
                    let enabled_response = ui.checkbox(&mut self.completion_enabled, "Enable ghost text");
                    if enabled_response.changed() {
                        if !self.completion_enabled {
                            self.completion_generation = self.completion_generation.wrapping_add(1);
                            self.ghost_inflight = None;
                            self.ghost = None;
                            self.completion_due = None;
                            self.completion.stop();
                        }
                        self.mark_session_dirty();
                    }
                    ui.label("Completion model (empty = agent model)");
                    let agent_label = format!("Agent model ({})", self.config.model);
                    let changed = show_model_picker(
                        ui,
                        "completion_model",
                        &mut self.completion_model,
                        &self.local_models,
                        Some(&agent_label),
                    );
                    if changed {
                        self.mark_session_dirty();
                    }
                    if self.completion_enabled {
                        let latency = self
                            .ghost_last_latency_ms
                            .map(|value| format!("{value} ms"))
                            .unwrap_or_else(|| "—".to_owned());
                        ui.label(format!(
                            "Requests {} • shown {} • accepted {} • dismissed {} • stale {} • last {}",
                            self.ghost_requests,
                            self.ghost_shown,
                            self.ghost_accepted,
                            self.ghost_dismissed,
                            self.ghost_stale,
                            latency
                        ));
                        ui.label("Tab accepts • Cmd+→ accepts word • Esc dismisses");
                    }
                });
                ui.separator();

                let scroll_height = (ui.available_height() - 160.0).max(120.0);
                ScrollArea::vertical()
                    .id_salt("chat_scroll")
                    .max_height(scroll_height)
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (index, entry) in self.chat.iter().enumerate() {
                            show_chat_entry(ui, index, entry);
                        }
                        if !self.streaming.is_empty() {
                            show_chat_entry(
                                ui,
                                self.chat.len(),
                                &ChatEntry::Assistant(self.streaming.clone()),
                            );
                        }
                    });

                ui.separator();
                ui.label("Prompt  •  ⌘↵ to send");
                let available = ui.available_height();
                ui.add_sized(
                    [ui.available_width(), (available - 36.0).max(55.0)],
                    TextEdit::multiline(&mut self.prompt)
                        .hint_text("Ask Forge to explain or modify the codebase…")
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if self.busy {
                        if ui.button("Stop").clicked() {
                            self.agent.stop();
                            self.command.stop();
                            self.task.cancel();
                            self.busy = false;
                            self.status = "Task stopped".to_owned();
                        }
                    } else if ui.button("Send").clicked() {
                        send = true;
                    }
                    ui.label(RichText::new("No shell tool • edits need review").small());
                });
            });

        if let Some(kind) = provider_choice {
            if kind != self.config.provider {
                self.config.provider = kind;
                self.config.host = match kind {
                    ProviderKind::OpenAiCompatible
                        if self.config.host.contains("11434") =>
                    {
                        "https://api.openai.com/v1".to_owned()
                    }
                    ProviderKind::Ollama if self.config.host.contains("openai.com") => {
                        "http://127.0.0.1:11434".to_owned()
                    }
                    _ => self.config.host.clone(),
                };
                self.mark_session_dirty();
                self.status = format!("Agent provider: {}", kind.label());
            }
        }

        let keyboard_send = context.input(|input| {
            input.modifiers.command && input.key_pressed(egui::Key::Enter)
        });
        if (send || keyboard_send) && !self.busy {
            self.submit_prompt(&context);
        }
    }
}

impl eframe::App for ForgeApp {
    fn logic(&mut self, context: &Context, _frame: &mut eframe::Frame) {
        self.poll_agent();
        self.poll_command(context);
        self.poll_lsp(context);
        self.poll_completion();
        self.poll_analyzer();
        self.poll_model_catalog_with_context(context);
        self.poll_setup(context);
        self.poll_terminal();
        self.poll_git(context);
        self.poll_draft_autosave();
        self.poll_run();
        self.poll_debug();
        self.poll_update_check();
        if (self.find_open || self.goto_open)
            && context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.close_find_bars(context);
        }
        let find_shortcut = context.input(|input| {
            input.modifiers.command && !input.modifiers.shift && input.key_pressed(egui::Key::F)
        });
        let replace_shortcut = context.input(|input| {
            input.modifiers.command && !input.modifiers.shift && input.key_pressed(egui::Key::H)
        });
        let goto_shortcut = context.input(|input| {
            input.modifiers.command && !input.modifiers.shift && input.key_pressed(egui::Key::G)
        });
        if find_shortcut {
            self.toggle_find(false);
        } else if replace_shortcut {
            self.toggle_find(true);
        } else if goto_shortcut {
            self.toggle_goto();
        }
        if self.editor_focused && self.ghost.is_some() {
            let tab = context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Tab));
            let word = !tab
                && context.input_mut(|input| {
                    input.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowRight)
                });
            let escape = !tab
                && !word
                && context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if tab {
                self.accept_ghost(false);
            } else if word {
                self.accept_ghost(true);
            } else if escape {
                self.dismiss_ghost();
            }
        }
        self.maybe_restart_lsp();
        if self.ghost_snapshot() != self.persisted_ghost {
            self.mark_session_dirty();
        }
        if self.session_dirty {
            self.save_session();
        }
        let close_with_unsaved_changes = context.input(|input| {
            input.viewport().close_requested()
                && self.documents.iter().any(Document::dirty)
                && !self.close_confirmed
        });
        if close_with_unsaved_changes {
            context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_close_confirmation = true;
        }
        if context.input(|input| input.modifiers.command && input.key_pressed(egui::Key::S)) {
            self.save_active();
        }
        if context.input(|input| input.key_pressed(egui::Key::F12)) {
            self.request_definition();
        }
        if context.input(|input| input.modifiers.ctrl && input.key_pressed(egui::Key::Space)) {
            self.request_completion();
        }
        let palette_shortcut = context.input(|input| {
            input.modifiers.command && input.modifiers.shift && input.key_pressed(egui::Key::P)
        });
        let search_shortcut = context.input(|input| {
            input.modifiers.command && input.modifiers.shift && input.key_pressed(egui::Key::F)
        });
        let quick_open_shortcut = context.input(|input| {
            input.modifiers.command
                && !input.modifiers.shift
                && input.key_pressed(egui::Key::P)
        });
        if palette_shortcut {
            if self.palette_open {
                self.palette_open = false;
            } else {
                self.open_palette();
            }
        } else if search_shortcut {
            self.center_mode = CenterMode::Search;
        } else if quick_open_shortcut {
            if self.quick_open_open {
                self.quick_open_open = false;
            } else {
                self.open_quick_open();
            }
        }
        if context.input(|input| {
            input.modifiers.command && input.key_pressed(egui::Key::Backtick)
        }) {
            self.terminal_open = !self.terminal_open;
        }
        if context.input(|input| {
            input.modifiers.command
                && input.modifiers.shift
                && input.key_pressed(egui::Key::B)
        }) {
            self.show_agent_panel = !self.show_agent_panel;
            self.mark_session_dirty();
        } else if context.input(|input| {
            input.modifiers.command
                && !input.modifiers.shift
                && input.key_pressed(egui::Key::B)
        }) {
            self.show_file_panel = !self.show_file_panel;
            self.mark_session_dirty();
        }
        if context.input(|input| input.modifiers.alt && input.key_pressed(egui::Key::ArrowLeft)) {
            self.navigate_history(false);
        }
        if context.input(|input| input.modifiers.alt && input.key_pressed(egui::Key::ArrowRight)) {
            self.navigate_history(true);
        }
    }

    fn on_exit(&mut self) {
        if self.session_dirty {
            self.save_session();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.capture_panel_sizes(ui);
        self.show_toolbar(ui);
        self.show_file_panel(ui);
        self.show_agent_panel(ui);
        self.show_problems_panel(ui);
        self.show_terminal_panel(ui);
        let mut review_trust = false;
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.busy {
                    ui.spinner();
                }
                let dirty = self.documents.iter().filter(|document| document.dirty()).count();
                ui.label(&self.status);
                if dirty > 0 {
                    ui.separator();
                    ui.label(format!("{dirty} unsaved file(s)"));
                }
                if !self.workspace_trusted {
                    ui.separator();
                    if ui
                        .small_button("⚠ Restricted (untrusted) — Review trust")
                        .clicked()
                    {
                        review_trust = true;
                    }
                }
            });
        });
        if review_trust {
            self.trust_prompt_dismissed = false;
        }
        self.show_center(ui);
        self.show_quick_open(ui);
        self.show_palette(ui);
        self.show_semantic_windows(ui);
        if self.show_close_confirmation {
            self.show_close_confirmation(ui);
        }
        self.show_save_conflict_window(ui);
        self.show_draft_recovery_window(ui);
        self.show_explorer_delete_confirm(ui);
        self.show_trust_prompt(ui);
    }
}

/// Read-only preview text for files the editor cannot open as editable
/// buffers (binary contents or above the read cap, Forge 0.23). Returns
/// None when the file cannot be read at all.
fn large_or_binary_preview(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    let binary = bytes.contains(&0);
    let sanitized: String = String::from_utf8_lossy(&bytes)
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' && c != '\r' {
                '.'
            } else {
                c
            }
        })
        .collect();
    Some(format!(
        "Forge opened a read-only preview of this file.\nPath: {}\nSize: {} bytes\nKind: {}\n\n--- first {} bytes (lossy) ---\n{}",
        path.display(),
        metadata.len(),
        if binary {
            "binary"
        } else {
            "text larger than the editor limit"
        },
        bytes.len(),
        sanitized
    ))
}

/// Data-driven ghost-text recommendation for the Settings metrics section.
/// Deliberately conservative: enabling by default needs both volume and a
/// healthy acceptance rate in the recorded counters.
fn ghost_recommendation(shown: u64, accepted: u64) -> &'static str {
    if shown == 0 {
        "Not enough data yet — enable ghost text (Agent panel) and write with it for a while; metrics persist across sessions."
    } else if accepted >= 10 && (accepted as f64) / (shown as f64) >= 0.30 {
        "Recorded usage supports trying ghost text on by default (at least 30% of shown suggestions accepted, 10+ accepts). Toggle it in the Agent panel to change the default for future sessions."
    } else {
        "Recorded usage suggests keeping ghost text opt-in for now (too few accepts, or acceptance below 30% of shown)."
    }
}

/// Per-line minimap model: (char length, sampled syntax color at the
/// first non-whitespace char). Pure and cached per document revision.
fn build_minimap_lines(text: &str, layout: &egui::text::LayoutJob) -> Vec<(u16, Color32)> {
    let sections = &layout.sections;
    let mut section_idx = 0usize;
    let mut byte_offset = 0usize;
    let mut lines = Vec::new();
    for line in text.split_inclusive('\n') {
        let first_non_ws = line
            .char_indices()
            .find(|(_, c)| *c != ' ' && *c != '\t')
            .map(|(byte, _)| byte)
            .unwrap_or(0);
        let sample = byte_offset + first_non_ws;
        while section_idx + 1 < sections.len()
            && sections[section_idx + 1].byte_range.start.0 <= sample
        {
            section_idx += 1;
        }
        let color = sections
            .get(section_idx)
            .map(|section| section.format.color)
            .unwrap_or(Color32::GRAY);
        let len = line.trim_end_matches(['\n', '\r']).chars().count();
        lines.push((len.min(u16::MAX as usize) as u16, color));
        byte_offset += line.len();
    }
    lines
}

/// True when `latest` (a release tag like `v0.29.0`) is a newer dotted
/// numeric version than `current`.
fn is_newer_version(latest: &str, current: &str) -> bool {
    fn parse(version: &str) -> Vec<u64> {
        version
            .trim()
            .trim_start_matches('v')
            .split('.')
            .map(|part| {
                let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse().unwrap_or(0)
            })
            .collect()
    }
    let (latest_parts, current_parts) = (parse(latest), parse(current));
    for index in 0..latest_parts.len().max(current_parts.len()) {
        let newest = latest_parts.get(index).copied().unwrap_or(0);
        let running = current_parts.get(index).copied().unwrap_or(0);
        if newest != running {
            return newest > running;
        }
    }
    false
}

fn default_debug_program(root: &Path) -> String {
    if root.join("Cargo.toml").is_file() {
        if let Some(name) = root.file_name().map(|name| name.to_string_lossy().into_owned()) {
            return format!("target/debug/{name}");
        }
    }
    String::new()
}

fn append_capped_output(buffer: &mut String, text: &str) {
    buffer.push_str(text);
    if buffer.len() > 200_000 {
        let total_chars = buffer.chars().count();
        let keep_chars = (total_chars / 2).max(1);
        let skip = total_chars - keep_chars;
        if let Some((byte_index, _)) = buffer.char_indices().nth(skip) {
            buffer.drain(..byte_index);
        }
    }
}

/// Drafts worth offering for recovery: stored for this workspace and not
/// already identical to what is on disk.
fn recoverable_drafts(store: &DraftStore, workspace: &Workspace) -> Vec<Draft> {
    store
        .load_for_workspace(workspace.root())
        .into_iter()
        .filter(|draft| match workspace.read_optional(&draft.path) {
            Ok(Some(disk_text)) => disk_text != draft.text,
            _ => true,
        })
        .collect()
}

fn draft_age_label(saved_at: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let age = now.saturating_sub(saved_at);
    if age < 60 {
        "just now".to_owned()
    } else if age < 3600 {
        format!("{} min ago", age / 60)
    } else if age < 86_400 {
        format!("{} h ago", age / 3600)
    } else {
        format!("{} d ago", age / 86_400)
    }
}

fn show_chat_entry(ui: &mut egui::Ui, index: usize, entry: &ChatEntry) {
    match entry {
        ChatEntry::User(text) => {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("YOU").small().strong().color(Color32::from_rgb(110, 175, 240)));
                ui.add(egui::Label::new(text).wrap());
            });
        }
        ChatEntry::Assistant(text) => {
            ui.label(RichText::new("FORGE").small().strong().color(Color32::from_rgb(198, 160, 230)));
            ui.add(egui::Label::new(text).wrap());
            ui.add_space(8.0);
        }
        ChatEntry::Tool {
            name,
            success,
            output,
        } => {
            let title = if *success {
                format!("Tool: {name}")
            } else {
                format!("Tool failed: {name}")
            };
            egui::CollapsingHeader::new(title)
                .id_salt(("tool", index))
                .show(ui, |ui| {
                    ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(output).monospace().small())
                                .wrap(),
                        );
                    });
                });
        }
        ChatEntry::Status(text) => {
            ui.label(RichText::new(text).italics().color(Color32::from_rgb(145, 155, 175)));
            ui.add_space(6.0);
        }
        ChatEntry::Error(text) => {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.colored_label(Color32::from_rgb(240, 130, 140), "ERROR");
                ui.add(egui::Label::new(text).wrap());
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        batch::apply_batch,
        proposal::EditProposal,
    };

    #[test]
    fn fuzzy_score_prefers_segment_starts_and_consecutive_matches() {
        let segment = fuzzy_score("sm", "src/main.rs").unwrap();
        let scattered = fuzzy_score("sm", "some/random.rs").unwrap();
        assert!(segment > scattered);
        assert!(fuzzy_score("main", "src/main.rs").unwrap() > fuzzy_score("mn", "src/main.rs").unwrap());
        assert!(fuzzy_score("missing", "src/main.rs").is_none());
        assert_eq!(fuzzy_score("", "anything.rs"), Some(0));
    }

    #[test]
    fn theme_preference_maps_setting_strings() {
        assert_eq!(theme_preference("dark"), egui::ThemePreference::Dark);
        assert_eq!(theme_preference("light"), egui::ThemePreference::Light);
        assert_eq!(theme_preference("system"), egui::ThemePreference::System);
        assert_eq!(theme_preference("bogus"), egui::ThemePreference::Dark);
        assert_eq!(theme_preference(""), egui::ThemePreference::Dark);
    }

    #[test]
    fn ghost_recommendation_requires_volume_and_acceptance() {
        assert!(ghost_recommendation(0, 0).starts_with("Not enough data"));
        assert!(ghost_recommendation(5, 5).starts_with("Recorded usage suggests"));
        assert!(ghost_recommendation(100, 20).starts_with("Recorded usage suggests"));
        assert!(ghost_recommendation(100, 30).starts_with("Recorded usage supports"));
        assert!(ghost_recommendation(9, 9).starts_with("Recorded usage suggests"));
    }

    #[test]
    fn minimap_lines_capture_lengths_and_colors() {
        let document =
            Document::new(PathBuf::from("main.rs"), "fn main() {}\n\n  long line here\n".to_owned())
                .unwrap();
        let lines = build_minimap_lines(document.buffer.text(), document.layout());
        let lengths: Vec<u16> = lines.iter().map(|(len, _)| *len).collect();
        assert_eq!(lengths, vec![12, 0, 16]);
        assert!(lines.iter().any(|(_, color)| *color != Color32::GRAY));
    }

    #[test]
    fn newer_version_comparison_handles_tags_and_padding() {
        assert!(is_newer_version("v0.29.0", "0.28.1"));
        assert!(is_newer_version("0.28.1", "0.28.0"));
        assert!(!is_newer_version("v0.28.0", "0.28.0"));
        assert!(!is_newer_version("v0.27.9", "0.28.0"));
        assert!(!is_newer_version("0.28", "0.28.0"));
        assert!(is_newer_version("v1.0", "0.99.9"));
    }

    #[test]
    fn wrap_max_width_respects_toggle() {
        assert_eq!(wrap_max_width(true, 800.0), 800.0);
        assert_eq!(wrap_max_width(false, 800.0), f32::INFINITY);
    }

    #[test]
    fn editor_batch_io_preserves_external_disk_change_when_buffer_matches_base() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let workspace = Workspace::new(&root).unwrap();
        let path = workspace.root().join("src/main.rs");
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let document = Document::new(path.clone(), "fn main() {}\n".to_owned()).unwrap();
        std::fs::write(&path, "external change\n").unwrap();
        let proposal = EditProposal::with_metadata(
            path.clone(),
            "src/main.rs".to_owned(),
            "fn main() {}\n".to_owned(),
            true,
            "fn main() { println!(\"forge\"); }\n".to_owned(),
            false,
        );
        let batch = EditBatch::single(1, proposal);
        let documents = vec![document];
        let mut io = EditorBatchIo {
            workspace: &workspace,
            documents: &documents,
        };
        let error = apply_batch(&mut io, &batch).unwrap_err();
        assert!(error.contains("differs from disk") || error.contains("batch is stale"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external change\n");
    }
}

fn show_model_picker(
    ui: &mut egui::Ui,
    id_salt: &str,
    current: &mut String,
    catalog: &[LocalModel],
    agent_default_label: Option<&str>,
) -> bool {
    if catalog.is_empty() {
        let response = ui.add(
            TextEdit::singleline(&mut *current)
                .hint_text("Ollama model name")
                .desired_width(240.0),
        );
        return response.changed();
    }
    let mut changed = false;
    let selected = if current.is_empty() {
        agent_default_label.unwrap_or("Select a model").to_owned()
    } else {
        current.clone()
    };
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(selected)
        .width(260.0)
        .show_ui(ui, |ui| {
            if let Some(label) = agent_default_label {
                if ui.selectable_value(&mut *current, String::new(), label).changed() {
                    changed = true;
                }
            }
            for model in catalog {
                let label = format!("{} • {}", model.name, model.size_label());
                if ui
                    .selectable_value(&mut *current, model.name.clone(), label)
                    .changed()
                {
                    changed = true;
                }
            }
        });
    changed
}

fn first_word(text: &str) -> &str {
    let mut end = 0;
    let mut chars = text.char_indices();
    // Include leading whitespace, then one whitespace-delimited word.
    while let Some((index, character)) = chars.next() {
        end = index + character.len_utf8();
        if !character.is_whitespace() {
            break;
        }
    }
    while let Some((index, character)) = chars.next() {
        if character.is_whitespace() {
            break;
        }
        end = index + character.len_utf8();
    }
    &text[..end]
}

fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let query_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let candidate_chars: Vec<char> = candidate.chars().collect();
    let mut position = 0;
    let mut previous_index: Option<usize> = None;
    let mut score: i64 = 0;
    for query_char in query_chars {
        let mut found = None;
        while position < candidate_chars.len() {
            let candidate_char = candidate_chars[position];
            position += 1;
            if candidate_char.to_lowercase().eq(std::iter::once(query_char)) {
                found = Some(position - 1);
                break;
            }
        }
        let index = found?;
        score += 10;
        if previous_index.is_some_and(|previous| previous + 1 == index) {
            score += 6;
        }
        if index == 0
            || matches!(
                candidate_chars[index - 1],
                '/' | '\\' | '-' | '_' | '.' | ' '
            )
        {
            score += 8;
        }
        previous_index = Some(index);
    }
    Some(score - (candidate_chars.len() as i64 / 16))
}

/// Returns whether the resolved theme is dark.
fn configure_style(
    context: &Context,
    preference: egui::ThemePreference,
    mono_size: f32,
) -> bool {
    context.set_theme(preference);
    let dark = context.theme() != egui::Theme::Light;
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    if dark {
        visuals.panel_fill = Color32::from_rgb(22, 25, 32);
        visuals.window_fill = Color32::from_rgb(22, 25, 32);
        visuals.extreme_bg_color = Color32::from_rgb(16, 18, 24);
        visuals.selection.bg_fill = Color32::from_rgb(45, 75, 110);
    } else {
        visuals.selection.bg_fill = Color32::from_rgb(120, 160, 220);
    }
    context.set_visuals(visuals);

    context.all_styles_mut(|style| {
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(mono_size));
        style.spacing.item_spacing = egui::vec2(7.0, 6.0);
    });
    dark
}

fn theme_preference(setting: &str) -> egui::ThemePreference {
    match setting {
        "light" => egui::ThemePreference::Light,
        "system" => egui::ThemePreference::System,
        _ => egui::ThemePreference::Dark,
    }
}

fn wrap_max_width(word_wrap: bool, available: f32) -> f32 {
    if word_wrap {
        available
    } else {
        f32::INFINITY
    }
}
