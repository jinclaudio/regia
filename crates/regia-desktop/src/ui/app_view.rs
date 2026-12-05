//! 应用视图：窗口里唯一的视图，持有 `AppState`、Composer 与聊天行实体。
//!
//! 渲染层只读状态、只派发命令；事件循环把后端推送应用到 `AppState`
//! 后再同步到实体（`ChatRows`、`Composer`），因此 render 里没有业务逻辑。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, TitleBar, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    collapsible::Collapsible,
    dialog::DialogFooter,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    popover::Popover,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use regia_protocol::event::PermissionDecision;
use regia_protocol::{CommandId, PermissionRequestId, ThreadId};

use super::chat::{self, ChatRows};
use super::composer::{self, Composer, ComposerEvent};
use super::i18n_plug;
use super::settings;
use super::sidebar;
use super::status_bar;
use crate::backend::{Backend, MockBackend, MockOptions};
use crate::i18n::Language;
use crate::model::RowId;
use crate::state::{AppState, UiCommand, UiEvent};

/// 错误横幅里标题与详情的分隔符：标点，不是文案。
const ERROR_SEPARATOR: &str = ": ";

fn provider_mark(provider: &str) -> AnyElement {
    match provider {
        "claude-code" | "claude_code" => Icon::default()
            .path("icons/providers/claude.svg")
            .size_4()
            .into_any_element(),
        "codex" | "openai" => Icon::default()
            .path("icons/providers/openai.svg")
            .size_4()
            .into_any_element(),
        _ => div()
            .text_sm()
            .child(provider.chars().next().unwrap_or('?').to_uppercase().to_string())
            .into_any_element(),
    }
}

fn provider_name(provider: &str) -> String {
    match provider {
        "claude-code" | "claude_code" => "Claude".into(),
        "codex" => "Codex".into(),
        _ => provider.to_owned(),
    }
}

fn resolve_model<'a>(
    provider: &str,
    models: &'a [regia_protocol::methods::ProviderModel],
    id: &str,
) -> Option<&'a regia_protocol::methods::ProviderModel> {
    if let Some(model) = models.iter().find(|model| model.id == id) {
        return Some(model);
    }
    if !matches!(provider, "claude-code" | "claude_code") {
        return None;
    }
    let (family, long) = (id.trim_end_matches("[1m]"), id.ends_with("[1m]"));
    if !matches!(family, "opus" | "sonnet" | "fable" | "haiku") {
        return None;
    }
    let prefix = format!("claude-{family}-");
    models
        .iter()
        .filter(|model| !model.hidden && model.id.starts_with(&prefix) && model.id.ends_with("[1m]") == long)
        .max_by_key(|model| {
            model
                .id
                .trim_end_matches("[1m]")
                .trim_start_matches(&prefix)
                .split('-')
                .filter_map(|part| part.parse::<u32>().ok())
                .collect::<Vec<_>>()
        })
}

fn permission_text_keys(id: &str) -> (&'static str, &'static str) {
    match id {
        "default" => ("permission-default", "permission-default-desc"),
        "manual" => ("permission-manual", "permission-manual-desc"),
        "acceptEdits" => ("permission-accept", "permission-accept-desc"),
        "auto" => ("permission-auto", "permission-auto-desc"),
        "dontAsk" => ("permission-dontask", "permission-dontask-desc"),
        "plan" => ("permission-plan", "permission-plan-desc"),
        "read-only" => ("permission-readonly", "permission-readonly-desc"),
        "ask" => ("permission-ask", "permission-ask-desc"),
        "auto-edit" => ("permission-autoedit", "permission-autoedit-desc"),
        "bypassPermissions" | "full-access" => ("permission-full", "permission-full-desc"),
        _ => ("permission-unknown", "permission-unknown-desc"),
    }
}

/// 侧栏宽度。
const SIDEBAR_WIDTH: f32 = 260.0;

/// 线程/运行时命名：只用于调试与 panic 信息，不是 UI 文案。
const DRIVER_THREAD: &str = "regia-driver";
const DRIVER_RUNTIME: &str = "regia-driver-runtime";

/// 视图自身的重绘判据：只有这些变了才 `cx.notify()`。
///
/// 聊天区由 `ChatRows` 自己通知，因此流式文本不会连带重绘侧栏与状态栏。
#[derive(Debug, Clone, PartialEq)]
struct ShellKey {
    rows: Vec<sidebar::ThreadRow>,
    workspaces: Vec<regia_protocol::methods::WorkspaceInfo>,
    workspace_support: bool,
    auto_title_enabled: Option<bool>,
    agent_support: bool,
    providers: Vec<regia_protocol::methods::ProviderInfo>,
    selected: Option<ThreadId>,
    renaming: Option<ThreadId>,
    draft_cwd: Option<String>,
    connection: crate::backend::ConnectionState,
    language: Language,
    busy: bool,
    can_send: bool,
    notice: Option<String>,
    error: Option<String>,
}

/// driver 的运行方式。
///
/// 生产用 [`DriverMode::Threaded`]：driver 独占一个 std 线程里的 tokio 运行时，
/// UI 线程只通过通道与它交互。UI 集成测试用 [`DriverMode::Injected`]：不启动
/// 线程，事件由测试同步投递，这样 GPUI 测试调度器看到的执行顺序是确定的
/// （跨线程唤醒会触发它的确定性断言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverMode {
    Threaded,
    Injected,
}

pub struct AppView {
    state: AppState,
    chat: Entity<ChatRows>,
    composer: Entity<Composer>,
    rename_input: Entity<InputState>,
    renaming: Option<ThreadId>,
    model_search: Entity<InputState>,
    model_picker_open: bool,
    model_picker_provider: String,
    model_picker_cursor: usize,
    model_picker_legacy_open: bool,
    pending_send: HashMap<ThreadId, PendingSend>,
    pending_create: Option<PendingCreate>,
    draft_revision: u64,
    focus_handle: FocusHandle,
    key: ShellKey,
    /// driver 线程句柄：进程结束时随进程退出，这里保留以显式表达所有权。
    _driver: Option<std::thread::JoinHandle<()>>,
    /// `Injected` 模式下由测试投递事件；生产模式为 `None`。
    injected: Option<tokio::sync::mpsc::UnboundedSender<UiEvent>>,
    /// `Injected` 模式下由测试读取派发的命令；生产模式为 `None`
    /// （命令由 driver 线程消费）。
    driver_commands: Option<tokio::sync::mpsc::UnboundedReceiver<UiCommand>>,
    _ui_task: Task<()>,
    _present_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

struct PendingCreate {
    command_id: CommandId,
    revision: u64,
    text: String,
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
}

struct PendingSend {
    thread_id: ThreadId,
    text: String,
    command_id: CommandId,
    waiting: bool,
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // mock 后端先行；接入真实 daemon 时只替换这一处构造。
        let backend: Arc<dyn Backend> = Arc::new(MockBackend::spawn(MockOptions::default()));
        Self::with_backend(backend, DriverMode::Threaded, window, cx)
    }

    /// 界面层唯一构造路径：后端由调用方提供，driver 的运行方式由 `mode` 决定。
    pub fn with_backend(
        backend: Arc<dyn Backend>,
        mode: DriverMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (state, commands) = AppState::new(backend.clone());
        let notifications = backend.ordered_notifications();
        let connection = backend.connection();
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();

        let (driver, injected, driver_commands) = match mode {
            DriverMode::Threaded => {
                let handle = std::thread::Builder::new()
                    .name(DRIVER_THREAD.into())
                    .spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .expect(DRIVER_RUNTIME);
                        runtime.block_on(crate::state::run_driver(
                            backend,
                            commands,
                            notifications,
                            connection,
                            events_tx,
                        ));
                    })
                    .expect(DRIVER_THREAD);
                (Some(handle), None, None)
            }
            DriverMode::Injected => {
                // 不启动线程：测试直接向同一个通道投递事件、读取派发的命令。
                let _ = (notifications, connection);
                (None, Some(events_tx), Some(commands))
            }
        };

        let chat = cx.new(ChatRows::new);
        let composer = cx.new(|cx| Composer::new(window, cx));
        let rename_input = cx.new(|cx| InputState::new(window, cx));
        let model_search = cx.new(|cx| InputState::new(window, cx).placeholder(state.text("model-picker-search")));
        i18n_plug::update_placeholder(&composer, &state, window, cx);

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(&rename_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.finish_rename(cx);
            }
        }));
        subscriptions.push(
            cx.subscribe_in(&model_search, window, |this, input, event, window, cx| match event {
                InputEvent::Change => {
                    this.model_picker_cursor = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let entries = this.model_picker_selectable_entries(input.read(cx).value().as_ref());
                    if let Some((provider, model)) = entries.get(this.model_picker_cursor).cloned() {
                        this.select_picker_model(provider, model, window, cx);
                    }
                }
                _ => {}
            }),
        );
        let scroller = chat.read(cx).scroller().clone();
        subscriptions.push(cx.observe(&scroller, |this, scroller, cx| {
            let scroll = scroller.read(cx);
            if scroll.is_scrolled_up()
                && scroll.logical_scroll_top().item_ix == 0
                && let Some(thread_id) = this.state.view.selected()
            {
                this.state.request_history(thread_id, true);
            }
        }));
        subscriptions.push(cx.subscribe_in(
            &composer,
            window,
            |this, _, event: &ComposerEvent, window, cx| match event {
                ComposerEvent::Submit => this.send_message(window, cx),
                ComposerEvent::DraftChanged => {
                    if this.refresh(cx) {
                        cx.notify();
                    }
                }
            },
        ));

        let ui_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events_rx.recv().await {
                if this
                    .update_in(cx, |view, window, cx| view.apply_ui_event(event, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut frames = cx.foreground_journal().collector();
        let window_id = window.window_handle().window_id();
        let present_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(50))
                    .await;
                let entries = frames.collect_unseen();
                if entries.lost > 0 {
                    tracing::warn!(lost = entries.lost, "frame journal lost entries");
                }
                for entry in entries.entries {
                    if let gpui_kit::profiler::journal::ForegroundJournalEntry::Boundary(
                        gpui_kit::profiler::journal::IntervalBoundary::Presented(frame),
                    ) = entry
                        && frame.frame.window_id == window_id
                        && this
                            .update(cx, |view, _| {
                                view.state.record_presented_frame(
                                    frame.frame.draw_start,
                                    frame.frame.draw_end,
                                    frame.presentation.present_end,
                                )
                            })
                            .is_err()
                    {
                        return;
                    }
                }
                if this
                    .update(cx, |view, cx| {
                        let scrolled_up = view.chat.read(cx).scroller().read(cx).is_scrolled_up();
                        view.state.expire_invisible(Instant::now(), scrolled_up);
                    })
                    .is_err()
                {
                    return;
                }
                if this.read_with(cx, |_, _| ()).is_err() {
                    return;
                }
            }
        });

        let mut view = Self {
            state,
            chat,
            composer,
            rename_input,
            renaming: None,
            model_search,
            model_picker_open: false,
            model_picker_provider: String::new(),
            model_picker_cursor: 0,
            model_picker_legacy_open: false,
            pending_send: HashMap::new(),
            pending_create: None,
            draft_revision: 0,
            focus_handle: cx.focus_handle(),
            key: ShellKey {
                rows: Vec::new(),
                workspaces: Vec::new(),
                workspace_support: false,
                auto_title_enabled: None,
                agent_support: false,
                providers: Vec::new(),
                selected: None,
                renaming: None,
                draft_cwd: None,
                connection: crate::backend::ConnectionState::Connecting,
                language: Language::En,
                busy: false,
                can_send: false,
                notice: None,
                error: None,
            },
            _driver: driver,
            injected,
            driver_commands,
            _ui_task: ui_task,
            _present_task: present_task,
            _subscriptions: subscriptions,
        };
        i18n_plug::apply_to_window(window, &view.state);
        view.refresh(cx);
        view
    }

    /// 输入区当前是否可发送（读取 Composer 状态，不暴露其实体）。
    pub fn composer_can_send(&self, cx: &App) -> bool {
        self.composer.read(cx).can_send()
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// 测试用：取走一条本应由 driver 消费的命令（`DriverMode::Injected` 时有效）。
    pub fn try_recv_command(&mut self) -> Option<UiCommand> {
        let commands = self.driver_commands.as_mut()?;
        commands.try_recv().ok()
    }

    /// 测试/嵌入用：同步投递一条 UI 事件（`DriverMode::Injected` 时有效）。
    ///
    /// 返回是否投递成功；生产模式下没有注入通道，返回 `false`。
    pub fn push_event(&self, event: UiEvent) -> bool {
        match &self.injected {
            Some(tx) => tx.send(event).is_ok(),
            None => false,
        }
    }

    /// 后端推送到达：应用到视图模型，再同步渲染实体。
    fn apply_ui_event(&mut self, event: UiEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let UiEvent::ThreadCreated(info) = &event
            && let Some(pending) = self.pending_create.take()
        {
            let thread_id = info.thread_id;
            let previous = self.state.view.selected();
            let current_draft = self.state.draft_active && self.draft_revision == pending.revision;
            self.state.apply_ui_event(event);
            if current_draft {
                self.state.draft_active = false;
            } else {
                self.state.view.select(previous);
            }
            let command_id = CommandId::new();
            if self.state.dispatch_command(UiCommand::SendMessage {
                command_id,
                thread_id,
                text: pending.text.clone(),
                model: pending.model,
                effort: pending.effort,
                permission_mode: pending.permission_mode,
            }) {
                self.pending_send.insert(
                    thread_id,
                    PendingSend {
                        thread_id,
                        text: pending.text,
                        command_id,
                        waiting: true,
                    },
                );
            }
            self.refresh(cx);
            cx.notify();
            return;
        }
        if let UiEvent::CommandFailed {
            command: UiCommand::CreateThread { command_id, .. },
            error,
        } = &event
            && self
                .pending_create
                .as_ref()
                .is_some_and(|pending| pending.command_id == *command_id)
            && !error.retryable()
        {
            self.pending_create = None;
        }
        if let UiEvent::ThreadSent {
            thread_id, command_id, ..
        } = &event
            && self
                .pending_send
                .get(thread_id)
                .is_some_and(|pending| pending.command_id == *command_id)
            && let Some(pending) = self.pending_send.remove(thread_id)
            && self.state.view.selected() == Some(pending.thread_id)
            && self.composer.read(cx).value(cx) == pending.text
        {
            self.composer.update(cx, |composer, cx| composer.clear(window, cx));
        }
        if let UiEvent::ActionFailed { hint: "send", error } = &event
            && let Some(thread_id) = self.state.view.selected()
        {
            let unknown =
                error.params.get("reason").and_then(|value| value.as_str()) == Some("command_outcome_unknown");
            if unknown || !self.state.connection().is_online() {
                if let Some(pending) = self.pending_send.get_mut(&thread_id) {
                    pending.waiting = false;
                }
            } else {
                self.pending_send.remove(&thread_id);
            }
        }
        if let UiEvent::CommandFailed {
            command: UiCommand::SendMessage {
                command_id, thread_id, ..
            },
            error,
        } = &event
            && self
                .pending_send
                .get(thread_id)
                .is_some_and(|pending| pending.command_id == *command_id)
        {
            if error.retryable() {
                if let Some(pending) = self.pending_send.get_mut(thread_id) {
                    pending.waiting = false;
                }
            } else {
                self.pending_send.remove(thread_id);
            }
        }
        let previous_selection = self.state.view.selected();
        self.state.apply_ui_event(event);
        if !self.state.draft_active
            && self.state.view.selected() != previous_selection
            && let Some(thread) = self.state.selected_thread()
        {
            let id = thread.info.thread_id;
            let provider = thread.info.provider.clone();
            let cwd = thread.info.cwd.clone();
            self.state.draft_provider = provider;
            self.state.draft_cwd = cwd;
            let (model, effort) = self.state.agent_options.get(&id).cloned().unwrap_or_default();
            self.state.draft_model = model;
            self.state.draft_effort = effort;
            self.state.draft_permission_mode = self.state.permission_modes.get(&id).cloned().flatten();
        }
        let changed = self.refresh_impl(cx, true);
        if changed {
            cx.notify();
        }
    }

    /// 把 `AppState` 同步到实体；返回视图自身是否需要重绘。
    fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        self.refresh_impl(cx, false)
    }

    fn refresh_impl(&mut self, cx: &mut Context<Self>, incremental: bool) -> bool {
        self.chat.update(cx, |chat, cx| {
            if incremental && let Some((thread_id, change)) = &self.state.row_change {
                if self.state.view.selected() != Some(*thread_id) {
                    return;
                }
                if chat.sync_change(&self.state, *thread_id, change, cx) {
                    return;
                }
            }
            chat.sync(&self.state, cx);
        });

        let busy = self
            .state
            .selected_thread()
            .map(|thread| thread.is_busy())
            .unwrap_or(false);
        let has_thread = self.state.selected_thread().is_some() || self.state.draft_active;
        let empty = self.composer.read(cx).is_empty(cx);
        let pending = self.state.view.selected().and_then(|id| self.pending_send.get(&id));
        let retry_matches =
            pending.is_none_or(|pending| !pending.waiting && pending.text == self.composer.read(cx).value(cx));
        let can_send = retry_matches
            && self.pending_create.is_none()
            && self.state.connection().is_online()
            && composer::send_enabled(busy && pending.is_none(), has_thread, empty);
        self.composer
            .update(cx, |composer, cx| composer.set_can_send(can_send, cx));

        let key = ShellKey {
            rows: sidebar::rows(&self.state),
            workspaces: self.state.workspaces.clone(),
            workspace_support: self
                .state
                .hello
                .as_ref()
                .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "workspaces")),
            auto_title_enabled: self.state.auto_title_enabled,
            agent_support: self
                .state
                .hello
                .as_ref()
                .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "agent_selection")),
            providers: self.state.providers.clone(),
            selected: self.state.view.selected(),
            renaming: self.renaming,
            draft_cwd: self.state.draft_active.then(|| self.state.draft_cwd.clone()),
            connection: self.state.connection(),
            language: self.state.language(),
            busy,
            can_send,
            notice: self.state.notice_text(),
            error: self.state.error_text(),
        };
        if key == self.key {
            return false;
        }
        self.key = key;
        true
    }

    /// 渲染层确认某行已可见；只记录延迟，不触发重绘。
    pub fn mark_row_visible(
        &mut self,
        row_id: RowId,
        now: Instant,
        text_start: usize,
        block_end: Option<usize>,
        text_end: Option<usize>,
    ) {
        if let Some(block_end) = block_end {
            self.state
                .mark_block_prepaint(row_id, now, text_start, block_end, text_end);
        } else {
            self.state.mark_rendered_range(row_id, now, text_start, text_end);
        }
    }

    pub fn copy_assistant_message(&self, row_id: RowId, cx: &mut App) {
        if let Some(thread) = self.state.selected_thread()
            && let Some(row) = thread.row_index(row_id).and_then(|index| thread.row_at(index))
            && let crate::model::RowKind::AssistantText { text } = &row.kind
        {
            let content = match row.turn_id {
                Some(turn_id) => thread
                    .rows()
                    .iter()
                    .filter_map(|entry| {
                        if entry.turn_id == Some(turn_id)
                            && let crate::model::RowKind::AssistantText { text } = &entry.kind
                        {
                            return Some(text.as_str());
                        }
                        None
                    })
                    .collect::<String>(),
                None => text.clone(),
            };
            cx.write_to_clipboard(ClipboardItem::new_string(content));
        }
    }

    // ---- 命令：全部经 `UiCommand` 交给后台 driver ----

    pub fn respond_permission(
        &mut self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        if !self.state.view.mark_permission_pending(request_id, decision) {
            return;
        }
        if !self.state.dispatch_command(UiCommand::RespondPermission {
            command_id: CommandId::new(),
            request_id,
            decision,
        }) {
            self.state.view.permission_failed(request_id);
        }
        if self.refresh(cx) {
            cx.notify();
        }
    }

    pub fn stop_turn(&mut self, _cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected_thread() else {
            return;
        };
        if !thread.is_busy() {
            return;
        }
        let Some(expected_turn_id) = thread.active_turn else {
            return;
        };
        let thread_id = thread.info.thread_id;
        let _ = self.state.dispatch_command(UiCommand::CancelTurn {
            command_id: CommandId::new(),
            thread_id,
            expected_turn_id,
        });
    }

    pub fn create_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected_thread() {
            self.state.draft_cwd = thread.info.cwd.clone();
        }
        self.enter_draft(window, cx);
    }

    fn enter_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self
            .state
            .workspaces
            .iter()
            .find(|workspace| workspace.path == self.state.draft_cwd)
        {
            self.state.collapsed_workspaces.remove(&workspace.workspace_id);
        }
        self.draft_revision = self.draft_revision.wrapping_add(1);
        self.state.draft_active = true;
        self.state.view.select(None);
        self.state.discard_pending_renders();
        self.refresh(cx);
        cx.notify();
        self.focus_composer(window, cx);
    }

    pub fn select_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if !self.state.view.select(Some(thread_id)) {
            return;
        }
        self.state.draft_active = false;
        self.draft_revision = self.draft_revision.wrapping_add(1);
        self.state.discard_pending_renders();
        if let Some(thread) = self.state.view.thread(thread_id) {
            self.state.draft_cwd = thread.info.cwd.clone();
            self.state.draft_provider = thread.info.provider.clone();
            let options = self
                .state
                .agent_options
                .get(&thread_id)
                .cloned()
                .unwrap_or_else(|| (thread.info.model.clone(), thread.info.effort.clone()));
            self.state.draft_model = options.0;
            self.state.draft_effort = options.1;
            self.state.draft_permission_mode = self.state.permission_modes.get(&thread_id).cloned().flatten();
        }
        self.state.request_history(thread_id, false);
        if self.refresh(cx) {
            cx.notify();
        }
    }

    pub fn refresh_threads(&mut self, cx: &mut Context<Self>) {
        let _ = self.state.commands.send(UiCommand::RefreshThreads);
        let _ = self.state.commands.send(UiCommand::RefreshProviders);
        cx.notify();
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| composer.focus(window, cx));
    }

    pub fn set_auto_title(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let _ = self.state.commands.send(UiCommand::SetAutoTitle { enabled });
        cx.notify();
    }

    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.state.commands.send(UiCommand::RefreshAutoTitle);
        settings::open_window_sheet(window, cx.entity(), cx);
    }

    /// Esc / 关闭动作：先关浮层，没有浮层时停止回合。
    pub fn dismiss_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.renaming.take().is_some() {
            self.focus_composer(window, cx);
            self.refresh(cx);
            cx.notify();
            return;
        }
        if self.model_picker_open {
            self.model_picker_open = false;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        if window.has_active_sheet(cx) {
            window.close_sheet(cx);
            return;
        }
        if self.composer.read(cx).is_composing(cx) {
            return;
        }
        self.stop_turn(cx);
    }

    /// 关闭错误横幅。
    pub fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        if self.state.clear_error() && self.refresh(cx) {
            cx.notify();
        }
    }

    pub fn simulate_restart(&mut self, cx: &mut Context<Self>) {
        let _ = self.state.commands.send(UiCommand::SimulateDisconnect);
        cx.notify();
    }

    pub fn set_language(&mut self, language: Language, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.set_language(language) {
            return;
        }
        i18n_plug::apply_to_window(window, &self.state);
        i18n_plug::update_placeholder(&self.composer, &self.state, window, cx);
        let placeholder = self.state.text("model-picker-search");
        self.model_search
            .update(cx, |input, cx| input.set_placeholder(placeholder, window, cx));
        self.refresh(cx);
        cx.notify();
    }

    fn begin_rename(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let title = self
            .state
            .view
            .thread(thread_id)
            .and_then(|thread| thread.info.title.clone())
            .unwrap_or_default();
        self.renaming = Some(thread_id);
        self.rename_input.update(cx, |input, cx| {
            input.set_value(title, window, cx);
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        self.refresh(cx);
        cx.notify();
    }

    fn finish_rename(&mut self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.renaming else { return };
        let title = self.rename_input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            return;
        }
        self.renaming = None;
        let _ = self.state.dispatch_command(UiCommand::RenameThread {
            command_id: CommandId::new(),
            thread_id,
            title,
        });
        self.refresh(cx);
        cx.notify();
    }

    fn confirm_archive(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.state.text("thread-archive-confirm");
        let confirm = self.state.text("thread-archive-confirm-action");
        let cancel = self.state.text("agent-cancel");
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog.title(title.clone()).footer(
                DialogFooter::new()
                    .child(
                        Button::new("archive-cancel")
                            .ghost()
                            .label(cancel.clone())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("archive-confirm").danger().label(confirm.clone()).on_click(
                        move |_, window, cx| {
                            if let Some(view) = view.upgrade() {
                                view.update(cx, |view, _| {
                                    let _ = view.state.dispatch_command(UiCommand::ArchiveThread {
                                        command_id: CommandId::new(),
                                        thread_id,
                                    });
                                });
                            }
                            window.close_dialog(cx);
                        },
                    )),
            )
        });
    }

    /// 发送输入框内容；成功后清空。忙碌时不发送。
    fn open_workspace_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.state.text("workspace-add");
        let placeholder = self.state.text("workspace-path-placeholder");
        let apply = self.state.text("agent-apply");
        let cancel = self.state.text("agent-cancel");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let input_for_click = input.clone();
            let view = view.clone();
            dialog.title(title.clone()).child(Input::new(&input)).footer(
                DialogFooter::new()
                    .child(
                        Button::new("workspace-cancel")
                            .ghost()
                            .label(cancel.clone())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("workspace-create").primary().label(apply.clone()).on_click(
                        move |_, window, cx| {
                            let path = input_for_click.read(cx).value().trim().to_owned();
                            if path.is_empty() {
                                return;
                            }
                            if let Some(view) = view.upgrade() {
                                view.update(cx, |view, _| {
                                    let _ = view.state.commands.send(UiCommand::CreateWorkspace { path });
                                });
                            }
                            window.close_dialog(cx);
                        },
                    )),
            )
        });
    }

    fn open_custom_model(&mut self, selected: Option<ThreadId>, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.state.text("agent-custom-model");
        let placeholder = self.state.text("agent-custom-model-placeholder");
        let apply = self.state.text("agent-apply");
        let cancel = self.state.text("agent-cancel");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let input_for_click = input.clone();
            let view = view.clone();
            dialog.title(title.clone()).child(Input::new(&input)).footer(
                DialogFooter::new()
                    .child(
                        Button::new("custom-model-cancel")
                            .ghost()
                            .label(cancel.clone())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("custom-model-apply")
                            .primary()
                            .label(apply.clone())
                            .on_click(move |_, window, cx| {
                                let name = input_for_click.read(cx).value().trim().to_owned();
                                if name.is_empty() {
                                    return;
                                }
                                if let Some(view) = view.upgrade() {
                                    view.update(cx, |view, cx| {
                                        if let Some(id) = selected {
                                            view.state.agent_options.entry(id).or_default().0 = Some(name.clone());
                                        }
                                        view.state.draft_model = Some(name);
                                        cx.notify();
                                    });
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
        });
    }

    fn model_picker_entries(&self, query: &str) -> Vec<(String, regia_protocol::methods::ProviderModel)> {
        let query = query.trim().to_lowercase();
        self.state
            .providers
            .iter()
            .filter(|provider| provider.available)
            .flat_map(|provider| {
                let selected = provider.id == self.model_picker_provider;
                let query = query.clone();
                provider
                    .models
                    .iter()
                    .filter(move |model| {
                        (query.is_empty() && selected
                            || !query.is_empty()
                                && (model.id.to_lowercase().contains(&query)
                                    || model
                                        .display_name
                                        .as_ref()
                                        .is_some_and(|name| name.to_lowercase().contains(&query))
                                    || provider.id.to_lowercase().contains(&query)))
                            && (!model.hidden || self.model_picker_legacy_open)
                    })
                    .cloned()
                    .map(|model| (provider.id.clone(), model))
            })
            .collect()
    }

    fn model_picker_selectable_entries(&self, query: &str) -> Vec<(String, regia_protocol::methods::ProviderModel)> {
        let active = self.state.selected_thread().map(|thread| thread.info.provider.as_str());
        let mut entries = self.model_picker_entries(query);
        entries.retain(|(provider, _)| active.is_none_or(|active| active == provider));
        entries.sort_by_key(|(_, model)| model.hidden);
        entries
    }

    fn select_picker_model(
        &mut self,
        provider: String,
        model: regia_protocol::methods::ProviderModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .state
            .selected_thread()
            .is_some_and(|thread| thread.info.provider != provider)
        {
            return;
        }
        self.state.draft_provider = provider;
        let effort = model.default_effort.clone().or_else(|| model.efforts.first().cloned());
        self.state.draft_model = Some(model.id.clone());
        self.state.draft_effort = effort.clone();
        if let Some(thread) = self.state.view.selected() {
            self.state.agent_options.insert(thread, (Some(model.id), effort));
        }
        self.model_picker_open = false;
        self.focus_composer(window, cx);
        cx.notify();
    }

    fn model_picker(
        &self,
        cx: &Context<Self>,
        provider_id: String,
        model_label: String,
        locked: bool,
    ) -> impl IntoElement + use<> {
        let open_view = cx.entity().downgrade();
        let select_view = cx.entity().downgrade();
        let search = self.model_search.clone();
        let search_focus = search.read(cx).focus_handle(cx);
        let query = search.read(cx).value().to_string();
        let selectable = self.model_picker_selectable_entries(&query);
        let cursor = selectable.get(self.model_picker_cursor);
        let active_provider = self.state.selected_thread().map(|thread| thread.info.provider.clone());
        let selected_provider = if self.model_picker_provider.is_empty() {
            provider_id.clone()
        } else {
            self.model_picker_provider.clone()
        };
        let blocked_text = self.state.text("model-picker-locked");
        let mut providers = v_flex().w(px(180.)).flex_shrink_0().gap_1().p_2();
        for provider in self.state.providers.iter().filter(|provider| provider.available) {
            let id = provider.id.clone();
            let disabled = active_provider.as_ref().is_some_and(|active| active != &id);
            let view = select_view.clone();
            let mut item = Button::new(SharedString::from(format!("picker-provider:{id}")))
                .ghost()
                .label("")
                .accessibility_label(provider_name(&id))
                .w_full()
                .disabled(disabled)
                .when(disabled, |button| button.tooltip(blocked_text.clone()))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(provider_mark(&id))
                        .child(provider_name(&id)),
                )
                .on_click(move |_, _, cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |view, cx| {
                            view.model_picker_provider = id.clone();
                            view.model_picker_cursor = 0;
                            cx.notify();
                        });
                    }
                });
            if provider.id == selected_provider {
                item = item.secondary();
            }
            providers = providers.child(item);
        }
        let mut rows = v_flex().gap_1();
        let mut legacy_rows = v_flex().gap_1();
        let mut last_group = String::new();
        for (provider, model) in self.model_picker_entries(&query) {
            if !query.trim().is_empty() && !model.hidden && last_group != provider {
                rows = rows.child(
                    div()
                        .px_2()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(provider_name(&provider)),
                );
                last_group = provider.clone();
            }
            let disabled = active_provider.as_ref().is_some_and(|active| active != &provider);
            let chosen = self.state.draft_provider == provider
                && self.state.draft_model.as_deref().map_or(model.is_default, |id| {
                    self.state
                        .providers
                        .iter()
                        .find(|item| item.id == provider)
                        .and_then(|item| resolve_model(&provider, &item.models, id))
                        .is_some_and(|resolved| resolved.id == model.id)
                });
            let cursor_selected = cursor.is_some_and(|(cursor_provider, cursor_model)| {
                cursor_provider == &provider && cursor_model.id == model.id
            });
            let description = model.id.clone();
            let hidden = model.hidden;
            let view = select_view.clone();
            let row_id = SharedString::from(format!("{}:{}", provider, model.id));
            let label = model.display_name.clone().unwrap_or_else(|| model.id.clone());
            let mut item = Button::new(row_id)
                .ghost()
                .label("")
                .accessibility_label(label.clone())
                .toggled(chosen)
                .h(px(48.))
                .w_full()
                .disabled(disabled)
                .when(disabled, |button| button.tooltip(blocked_text.clone()))
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .child(provider_mark(&provider))
                        .child(v_flex().flex_1().min_w_0().items_start().child(label).when(
                            !description.is_empty(),
                            |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .overflow_hidden()
                                        .child(description),
                                )
                            },
                        ))
                        .when(chosen, |row| row.child(gpui_kit::component::IconName::Check)),
                )
                .on_click(move |_, window, cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |view, cx| {
                            view.select_picker_model(provider.clone(), model.clone(), window, cx)
                        });
                    }
                });
            if cursor_selected {
                item = item.secondary();
            }
            if hidden {
                legacy_rows = legacy_rows.child(item);
            } else {
                rows = rows.child(item);
            }
        }
        let old_count = self
            .state
            .providers
            .iter()
            .find(|provider| provider.id == selected_provider)
            .map_or(0, |provider| {
                provider.models.iter().filter(|model| model.hidden).count()
            });
        if old_count > 0 {
            let view = select_view.clone();
            let text = self
                .state
                .text_with("model-picker-old", &[("count", old_count.to_string())]);
            rows = rows.child(
                Collapsible::new()
                    .open(self.model_picker_legacy_open)
                    .child(
                        Button::new("picker-legacy")
                            .ghost()
                            .label("")
                            .accessibility_label(text.clone())
                            .w_full()
                            .child(h_flex().w_full().justify_between().child(text).child(
                                if self.model_picker_legacy_open {
                                    gpui_kit::component::IconName::ChevronUp
                                } else {
                                    gpui_kit::component::IconName::ChevronDown
                                },
                            ))
                            .on_click(move |_, _, cx| {
                                if let Some(view) = view.upgrade() {
                                    view.update(cx, |view, cx| {
                                        view.model_picker_legacy_open = !view.model_picker_legacy_open;
                                        cx.notify();
                                    });
                                }
                            }),
                    )
                    .content(legacy_rows),
            );
        }
        let custom_view = select_view.clone();
        let custom_label = self.state.text("agent-custom-model");
        let selected_thread = self.state.view.selected();
        rows = rows.child(
            Button::new("picker-custom")
                .ghost()
                .label("")
                .accessibility_label(custom_label.clone())
                .w_full()
                .child(h_flex().w_full().child(custom_label))
                .on_click(move |_, window, cx| {
                    if let Some(view) = custom_view.upgrade() {
                        view.update(cx, |view, cx| {
                            view.model_picker_open = false;
                            view.open_custom_model(selected_thread, window, cx);
                        });
                    }
                }),
        );
        let panel = v_flex()
            .w(px(680.))
            .h(px(420.))
            .child(Input::new(&search).prefix(gpui_kit::component::IconName::Search))
            .child(
                h_flex().items_start().flex_1().min_h_0().child(providers).child(
                    v_flex()
                        .h_full()
                        .flex_1()
                        .min_w_0()
                        .p_2()
                        .child(provider_name(&selected_provider))
                        .child(rows.id("picker-model-list").flex_1().min_h_0().overflow_y_scrollbar()),
                ),
            );
        let title = provider_id.clone();
        Popover::new("model-picker")
            .anchor(Anchor::BottomLeft)
            .p_0()
            .open(self.model_picker_open)
            .track_focus(&search_focus)
            .trigger(
                Button::new("agent-model")
                    .ghost()
                    .label("")
                    .accessibility_label(model_label.clone())
                    .disabled(locked)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(provider_mark(&provider_id))
                            .child(model_label),
                    ),
            )
            .on_open_change(move |open, window, cx| {
                if let Some(view) = open_view.upgrade() {
                    view.update(cx, |view, cx| {
                        view.model_picker_open = *open;
                        if *open {
                            view.model_picker_provider = title.clone();
                            view.model_picker_cursor = 0;
                            view.model_search.update(cx, |input, cx| {
                                input.set_value("", window, cx);
                                input.focus(window, cx);
                            });
                        }
                        cx.notify();
                    });
                }
            })
            .child(
                panel
                    .id("model-picker-panel")
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        let query = this.model_search.read(cx).value();
                        let len = this.model_picker_selectable_entries(query.as_ref()).len();
                        match event.keystroke.key.as_str() {
                            "down" if len > 0 => {
                                this.model_picker_cursor = (this.model_picker_cursor + 1).min(len - 1);
                                cx.stop_propagation();
                                cx.notify();
                            }
                            "up" if len > 0 => {
                                this.model_picker_cursor = this.model_picker_cursor.saturating_sub(1);
                                cx.stop_propagation();
                                cx.notify();
                            }
                            _ => {}
                        }
                    })),
            )
    }

    fn agent_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let active_thread = self.state.view.selected();
        let selected_thread = active_thread.filter(|_| {
            self.state
                .selected_thread()
                .is_some_and(|thread| thread.info.provider == self.state.draft_provider)
        });
        let provider_id = self.state.draft_provider.clone();
        let models = self
            .state
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| p.models.clone())
            .unwrap_or_default();
        let options = if let Some(id) = selected_thread {
            self.state.agent_options.get(&id).cloned().unwrap_or_default()
        } else {
            (self.state.draft_model.clone(), self.state.draft_effort.clone())
        };
        let default_label = self.state.text("agent-default");
        let model_label = options
            .0
            .as_ref()
            .map(|id| {
                resolve_model(&provider_id, &models, id)
                    .and_then(|model| model.display_name.clone())
                    .unwrap_or_else(|| id.clone())
            })
            .or_else(|| {
                models
                    .iter()
                    .find(|model| model.is_default)
                    .map(|model| model.display_name.clone().unwrap_or_else(|| model.id.clone()))
            })
            .unwrap_or_else(|| self.state.text("agent-default-model"));
        let effort_label = self.state.text_with(
            "agent-effort-value",
            &[("effort", options.1.clone().unwrap_or(default_label))],
        );
        let effort_model = options
            .0
            .as_deref()
            .and_then(|id| resolve_model(&provider_id, &models, id))
            .or_else(|| models.iter().find(|m| m.is_default))
            .or_else(|| models.first());
        let default_effort = effort_model.and_then(|m| m.default_effort.clone());
        let efforts = effort_model.map(|m| m.efforts.clone()).unwrap_or_default();
        let effort_view = cx.entity().downgrade();
        let effort_current = options.1;
        let show_effort = effort_current.is_some() && effort_current != default_effort;
        let permission_support = self
            .state
            .hello
            .as_ref()
            .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "permission_modes"));
        let current_permission = selected_thread
            .and_then(|id| self.state.permission_modes.get(&id).cloned().flatten())
            .or_else(|| self.state.draft_permission_mode.clone());
        let permission_entries: Vec<_> = self
            .state
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .map(|p| {
                p.permission_modes
                    .iter()
                    .map(|mode| {
                        let (label, description) = permission_text_keys(&mode.id);
                        (
                            mode.id.clone(),
                            self.state.text_with(
                                "permission-item",
                                &[
                                    ("label", self.state.text(label)),
                                    ("description", self.state.text(description)),
                                ],
                            ),
                            mode.dangerous,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let selected_danger = permission_entries
            .iter()
            .any(|(id, _, danger)| *danger && Some(id) == current_permission.as_ref());
        let permission_value = current_permission
            .as_deref()
            .map(|id| self.state.text(permission_text_keys(id).0))
            .unwrap_or_else(|| self.state.text("permission-default"));
        let permission_label = permission_value;
        let permission_view = cx.entity().downgrade();
        let confirm_title = self.state.text("permission-confirm");
        let confirm_action = self.state.text("permission-confirm-action");
        let cancel_label = self.state.text("agent-cancel");
        let danger_color = cx.theme().danger;
        let locked =
            self.pending_create.is_some() || selected_thread.is_some_and(|id| self.pending_send.contains_key(&id));
        h_flex()
            .gap_1()
            .items_center()
            .child(self.model_picker(cx, provider_id.clone(), model_label, locked))
            .child(
                Button::new("agent-effort")
                    .ghost()
                    .icon(gpui_kit::assets::IconName::Brain)
                    .accessibility_label(effort_label.clone())
                    .tooltip(effort_label)
                    .when(show_effort, |button| {
                        button.label(effort_current.clone().unwrap_or_default())
                    })
                    .disabled(locked || efforts.is_empty())
                    .dropdown_menu(move |mut menu, _, _| {
                        for effort in efforts.clone() {
                            let view = effort_view.clone();
                            let checked = effort_current.as_deref() == Some(effort.as_str());
                            menu = menu.item(PopupMenuItem::new(effort.clone()).checked(checked).on_click(
                                move |_, _, cx| {
                                    if let Some(view) = view.upgrade() {
                                        view.update(cx, |view, cx| {
                                            if let Some(id) = selected_thread {
                                                view.state.agent_options.entry(id).or_default().1 =
                                                    Some(effort.clone());
                                                view.state.draft_effort = Some(effort.clone());
                                            } else {
                                                view.state.draft_effort = Some(effort.clone());
                                            }
                                            cx.notify();
                                        });
                                    }
                                },
                            ));
                        }
                        menu
                    }),
            )
            .when(permission_support && !permission_entries.is_empty(), |row| {
                row.child(
                    Button::new("agent-permission")
                        .ghost()
                        .icon(gpui_kit::assets::IconName::Shield)
                        .label(permission_label)
                        .when(selected_danger, |button| button.text_color(danger_color))
                        .dropdown_caret(true)
                        .disabled(locked)
                        .dropdown_menu(move |mut menu, _, _| {
                            for (id, label, dangerous) in permission_entries.clone() {
                                let view = permission_view.clone();
                                let checked = current_permission.as_deref().unwrap_or("default") == id.as_str();
                                let title = confirm_title.clone();
                                let action = confirm_action.clone();
                                let cancel = cancel_label.clone();
                                let item = PopupMenuItem::new(label).checked(checked);
                                let item = if dangerous { item.danger() } else { item };
                                menu = menu.item(item.on_click(move |_, window, cx| {
                                    let selected = id.clone();
                                    let view = view.clone();
                                    let apply = move |cx: &mut App| {
                                        if let Some(view) = view.upgrade() {
                                            view.update(cx, |view, cx| {
                                                if let Some(thread) = selected_thread {
                                                    view.state.permission_modes.insert(thread, Some(selected.clone()));
                                                }
                                                view.state.draft_permission_mode = Some(selected.clone());
                                                cx.notify();
                                            });
                                        }
                                    };
                                    if dangerous && !checked {
                                        let title = title.clone();
                                        let action = action.clone();
                                        let cancel = cancel.clone();
                                        window.open_alert_dialog(cx, move |dialog, _, _| {
                                            let apply = apply.clone();
                                            dialog
                                                .confirm()
                                                .title(title.clone())
                                                .ok_text(action.clone())
                                                .cancel_text(cancel.clone())
                                                .ok_variant(ButtonVariant::Danger)
                                                .on_ok(move |_, _, cx| {
                                                    apply(cx);
                                                    true
                                                })
                                        });
                                    } else {
                                        apply(cx);
                                    }
                                }));
                            }
                            menu
                        }),
                )
            })
    }

    fn send_message(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.connection().is_online() {
            return;
        }
        if self.state.draft_active {
            if self.pending_create.is_some() {
                return;
            }
            let text = self.composer.read(cx).value(cx);
            if text.trim().is_empty() {
                return;
            }
            let command_id = CommandId::new();
            let model = self.state.draft_model.clone();
            let effort = self.state.draft_effort.clone();
            let permission_mode = self.state.draft_permission_mode.clone();
            if self.state.dispatch_command(UiCommand::CreateThread {
                command_id,
                provider: self.state.draft_provider.clone(),
                cwd: self.state.draft_cwd.clone(),
                title: None,
                model: model.clone(),
                effort: effort.clone(),
                permission_mode: permission_mode.clone(),
            }) {
                self.pending_create = Some(PendingCreate {
                    command_id,
                    revision: self.draft_revision,
                    text,
                    model,
                    effort,
                    permission_mode,
                });
            }
            self.refresh(cx);
            cx.notify();
            return;
        }
        let Some(thread) = self.state.selected_thread() else {
            return;
        };
        let thread_id = thread.info.thread_id;
        let pending = self.pending_send.get(&thread_id);
        if pending.is_some_and(|pending| pending.waiting) || (thread.is_busy() && pending.is_none()) {
            return;
        }
        let text = self.composer.read(cx).value(cx);
        if text.trim().is_empty() {
            return;
        }
        if pending.is_some_and(|pending| pending.text != text) {
            return;
        }
        let command_id = pending.map_or_else(CommandId::new, |pending| pending.command_id);
        let (model, effort) = self.state.agent_options.get(&thread_id).cloned().unwrap_or_default();
        if self.state.dispatch_command(UiCommand::SendMessage {
            command_id,
            thread_id,
            text: text.clone(),
            model,
            effort,
            permission_mode: self.state.permission_modes.get(&thread_id).cloned().flatten(),
        }) {
            self.pending_send.insert(
                thread_id,
                PendingSend {
                    thread_id,
                    text,
                    command_id,
                    waiting: true,
                },
            );
        }
        self.refresh(cx);
        cx.notify();
    }
}

impl Focusable for AppView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let chat_open = self.state.selected_thread().is_some() || self.state.draft_active;
        let busy = self
            .state
            .selected_thread()
            .map(|thread| thread.is_busy())
            .unwrap_or(false);

        let on_new = cx.listener(|this, _: &ClickEvent, window, cx| {
            this.create_thread(window, cx);
        });
        let on_select = {
            let view = cx.entity().downgrade();
            move |thread_id: ThreadId, _: &ClickEvent, _window: &mut Window, cx: &mut App| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |view, cx| view.select_thread(thread_id, cx));
                }
            }
        };
        let on_rename = {
            let view = cx.entity().downgrade();
            move |thread_id: ThreadId, window: &mut Window, cx: &mut App| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |view, cx| view.begin_rename(thread_id, window, cx));
                }
            }
        };
        let on_archive = {
            let view = cx.entity().downgrade();
            move |thread_id: ThreadId, window: &mut Window, cx: &mut App| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |view, cx| view.confirm_archive(thread_id, window, cx));
                }
            }
        };
        let on_add = cx.listener(|this, _: &ClickEvent, window, cx| {
            this.open_workspace_dialog(window, cx);
        });
        let on_workspace_new = {
            let view = cx.entity().downgrade();
            move |id: regia_protocol::ids::WorkspaceId, _: &ClickEvent, window: &mut Window, cx: &mut App| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |view, cx| {
                        if let Some(workspace) = view
                            .state
                            .workspaces
                            .iter()
                            .find(|workspace| workspace.workspace_id == id)
                        {
                            view.state.draft_cwd = workspace.path.clone();
                            view.state.collapsed_workspaces.remove(&id);
                            view.enter_draft(window, cx);
                        }
                    });
                }
            }
        };
        let on_toggle = {
            let view = cx.entity().downgrade();
            move |id: regia_protocol::ids::WorkspaceId, _: &ClickEvent, _: &mut Window, cx: &mut App| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |view, cx| {
                        if !view.state.collapsed_workspaces.remove(&id) {
                            view.state.collapsed_workspaces.insert(id);
                        }
                        cx.notify();
                    });
                }
            }
        };
        let on_settings = cx.listener(|this, _: &ClickEvent, window, cx| {
            this.open_settings(window, cx);
        });

        let agent_support = self
            .state
            .hello
            .as_ref()
            .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "agent_selection"));
        let agent_controls = self.agent_controls(cx);
        let can_send = self.key.can_send;
        let on_send = cx.listener(|this, _: &ClickEvent, window, cx| {
            this.send_message(window, cx);
        });
        let on_stop = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.stop_turn(cx);
        });
        let on_dismiss_error = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.dismiss_error(cx);
        });
        let on_verify_send = cx.listener(|this, _: &ClickEvent, _, _| {
            let _ = this.state.commands.send(UiCommand::RefreshThreads);
            if let Some(thread_id) = this.state.retry_thread().or_else(|| {
                this.state
                    .view
                    .selected()
                    .filter(|id| this.pending_send.contains_key(id))
            }) {
                let _ = this.state.commands.send(UiCommand::VerifyThread { thread_id });
            }
        });
        let on_retry_command = cx.listener(|this, _: &ClickEvent, _, cx| {
            if let Some(command) = this.state.retry_command() {
                if let UiCommand::SendMessage {
                    command_id, thread_id, ..
                } = command
                    && let Some(pending) = this.pending_send.get_mut(&thread_id)
                    && pending.command_id == command_id
                {
                    pending.waiting = true;
                }
                this.refresh(cx);
                cx.notify();
            }
        });
        let on_abandon_create = cx.listener(|this, _: &ClickEvent, _, cx| {
            if this.state.abandon_create() {
                this.pending_create = None;
                this.refresh(cx);
                cx.notify();
            }
        });
        let on_abandon_send = cx.listener(|this, _: &ClickEvent, _, cx| {
            if let Some(thread_id) = this.state.view.selected()
                && this
                    .pending_send
                    .get(&thread_id)
                    .is_some_and(|pending| !pending.waiting)
            {
                this.pending_send.remove(&thread_id);
                this.refresh(cx);
                cx.notify();
            }
        });

        v_flex()
            .size_full()
            .font({
                let mut font = gpui_kit::font(theme.font_family.clone());
                font.fallbacks = Some(FontFallbacks::from_fonts(vec![crate::CJK_FALLBACK_FONT.into()]));
                font
            })
            .bg(theme.background)
            .text_color(theme.foreground)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &super::actions::NewThread, window, cx| this.create_thread(window, cx)))
            .on_action(cx.listener(|this, _: &super::actions::StopTurn, window, cx| this.dismiss_overlay(window, cx)))
            .on_action(
                cx.listener(|this, _: &super::actions::DismissOverlay, window, cx| this.dismiss_overlay(window, cx)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .h_full()
                            .w(px(SIDEBAR_WIDTH))
                            .flex_shrink_0()
                            .child(sidebar::render(
                                (&self.state, theme.danger),
                                (
                                    self.renaming.map(|id| (id, self.rename_input.clone())),
                                    on_rename,
                                    on_archive,
                                ),
                                on_new,
                                on_select,
                                on_add,
                                on_settings,
                                (on_workspace_new, on_toggle),
                            )),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .child(
                                div()
                                    .id("chat-area")
                                    .test_support()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .when(chat_open, |this| {
                                        this.child(chat::render(
                                            self.chat.clone(),
                                            &self.state,
                                            cx.entity().downgrade(),
                                            cx,
                                        ))
                                    })
                                    .when(!chat_open, |this| {
                                        this.child(
                                            v_flex().size_full().items_center().justify_center().child(
                                                div()
                                                    .text_sm()
                                                    .text_color(theme.muted_foreground)
                                                    .child(self.state.text("chat-empty")),
                                            ),
                                        )
                                    }),
                            )
                            .child(
                                v_flex()
                                    .w_full()
                                    .flex_shrink_0()
                                    .gap_2()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .px_3()
                                    .py_2()
                                    .when_some(self.key.error.clone(), |this, error| {
                                        // 拼接两个已本地化的片段；分隔符不是文案。
                                        let mut label = self.state.text("error-banner-title");
                                        label.push_str(ERROR_SEPARATOR);
                                        label.push_str(&error);
                                        this.child(
                                            h_flex()
                                                .id("error-banner")
                                                .test_support()
                                                .w_full()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .rounded(theme.radius / 2.)
                                                .bg(theme.danger.opacity(0.08))
                                                .px_2()
                                                .py_1()
                                                .child(div().min_w_0().text_xs().text_color(theme.danger).child(label))
                                                .when(self.state.has_retryable_create(), |this| {
                                                    this.child(
                                                        Button::new("abandon-create")
                                                            .ghost()
                                                            .xsmall()
                                                            .label(self.state.text("abandon-create"))
                                                            .on_click(on_abandon_create),
                                                    )
                                                })
                                                .when(self.state.has_retryable_command(), |this| {
                                                    this.child(
                                                        Button::new("retry-command")
                                                            .ghost()
                                                            .xsmall()
                                                            .label(self.state.text("composer-retry"))
                                                            .disabled(!self.state.connection().is_online())
                                                            .on_click(on_retry_command),
                                                    )
                                                })
                                                .when(
                                                    self.state.has_retryable_command()
                                                        || self
                                                            .state
                                                            .view
                                                            .selected()
                                                            .and_then(|id| self.pending_send.get(&id))
                                                            .is_some_and(|pending| !pending.waiting),
                                                    |this| {
                                                        this.child(
                                                            Button::new("verify-send")
                                                                .ghost()
                                                                .xsmall()
                                                                .label(self.state.text("verify-session"))
                                                                .on_click(on_verify_send),
                                                        )
                                                    },
                                                )
                                                .when(
                                                    self.state
                                                        .view
                                                        .selected()
                                                        .and_then(|id| self.pending_send.get(&id))
                                                        .is_some_and(|pending| !pending.waiting),
                                                    |this| {
                                                        this.child(
                                                            Button::new("abandon-send")
                                                                .ghost()
                                                                .xsmall()
                                                                .label(self.state.text("composer-abandon-wait"))
                                                                .on_click(on_abandon_send),
                                                        )
                                                    },
                                                )
                                                .child(
                                                    Button::new("error-dismiss")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(gpui_kit::assets::IconName::Close)
                                                        .accessibility_label(self.state.text("error-banner-dismiss"))
                                                        .tooltip(self.state.text("error-banner-dismiss"))
                                                        .on_click(on_dismiss_error),
                                                ),
                                        )
                                    })
                                    .when_some(self.state.notice_text(), |this, notice| {
                                        this.child(div().text_xs().text_color(theme.warning).child(notice))
                                    })
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .max_w(px(760.))
                                            .mx_auto()
                                            .border_1()
                                            .border_color(theme.border)
                                            .rounded(theme.radius)
                                            .p_2()
                                            .child(self.composer.clone())
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .justify_between()
                                                    .when(agent_support, |this| this.child(agent_controls))
                                                    .when(!busy, |this| {
                                                        this.child(
                                                            Button::new("composer-send")
                                                                .primary()
                                                                .icon(gpui_kit::assets::IconName::ArrowUp)
                                                                .label(self.state.text(
                                                                    if self.state.view.selected().is_some_and(|id| {
                                                                        self.pending_send.contains_key(&id)
                                                                    }) {
                                                                        "composer-retry"
                                                                    } else {
                                                                        "composer-send"
                                                                    },
                                                                ))
                                                                .disabled(!can_send)
                                                                .on_click(on_send),
                                                        )
                                                    })
                                                    .when(busy, |this| {
                                                        this.child(
                                                            Button::new("composer-stop")
                                                                .outline()
                                                                .icon(gpui_kit::assets::IconName::Square)
                                                                .label(self.state.text("composer-stop"))
                                                                .tooltip(self.state.text("composer-shortcut-stop"))
                                                                .on_click(on_stop),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .when(!chat_open, |this| {
                                        this.child(div().text_xs().text_color(theme.muted_foreground).child(if busy {
                                            self.state.text("composer-busy-hint")
                                        } else {
                                            self.state.text("composer-empty-disabled")
                                        }))
                                    }),
                            ),
                    ),
            )
            .child(status_bar::render(&self.state, &self.chat, cx))
    }
}

/// 主窗口选项：标题栏由 `TitleBar` 自己绘制。
pub fn window_options(cx: &mut App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1200.), px(800.)),
            cx,
        ))),
        window_min_size: Some(size(px(760.), px(520.))),
        ..TitleBar::window_options()
    }
}

#[cfg(test)]
mod model_alias_tests {
    use super::resolve_model;
    fn model(id: &str, name: &str) -> regia_protocol::methods::ProviderModel {
        regia_protocol::methods::ProviderModel {
            id: id.into(),
            display_name: Some(name.into()),
            is_default: false,
            hidden: false,
            efforts: vec![],
            default_effort: None,
        }
    }
    #[test]
    fn legacy_alias_resolves_latest_normal_model() {
        let models = vec![
            model("claude-opus-5-5[1m]", "Opus 5.5 [1m]"),
            model("claude-opus-4-9", "Opus 4.9"),
            model("claude-opus-5-5", "Opus 5.5"),
            model("claude-sonnet-5-5", "Sonnet 5.5"),
        ];
        assert_eq!(
            resolve_model("claude_code", &models, "opus")
                .unwrap()
                .display_name
                .as_deref(),
            Some("Opus 5.5")
        );
        assert_eq!(
            resolve_model("claude_code", &models, "opus[1m]").unwrap().id,
            "claude-opus-5-5[1m]"
        );
        assert!(resolve_model("codex", &models, "opus").is_none());
        assert!(resolve_model("claude_code", &models, "unknown").is_none());
    }
}
