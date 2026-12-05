//! 应用视图：窗口里唯一的视图，持有 `AppState`、Composer 与聊天行实体。
//!
//! 渲染层只读状态、只派发命令；事件循环把后端推送应用到 `AppState`
//! 后再同步到实体（`ChatRows`、`Composer`），因此 render 里没有业务逻辑。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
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
    agent_support: bool,
    providers: Vec<regia_protocol::methods::ProviderInfo>,
    selected: Option<ThreadId>,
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
    pending_send: HashMap<ThreadId, PendingSend>,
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
        i18n_plug::update_placeholder(&composer, &state, window, cx);

        let mut subscriptions = Vec::new();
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
            pending_send: HashMap::new(),
            focus_handle: cx.focus_handle(),
            key: ShellKey {
                rows: Vec::new(),
                workspaces: Vec::new(),
                workspace_support: false,
                agent_support: false,
                providers: Vec::new(),
                selected: None,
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
        self.state.apply_ui_event(event);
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
        let has_thread = self.state.selected_thread().is_some();
        let empty = self.composer.read(cx).is_empty(cx);
        let pending = self.state.view.selected().and_then(|id| self.pending_send.get(&id));
        let retry_matches =
            pending.is_none_or(|pending| !pending.waiting && pending.text == self.composer.read(cx).value(cx));
        let can_send = retry_matches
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
            agent_support: self
                .state
                .hello
                .as_ref()
                .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "agent_selection")),
            providers: self.state.providers.clone(),
            selected: self.state.view.selected(),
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
        let provider = self.state.draft_provider.clone();
        let cwd = self.state.draft_cwd.clone();
        let _ = self.state.dispatch_command(UiCommand::CreateThread {
            command_id: CommandId::new(),
            provider,
            cwd,
            title: None,
            model: self.state.draft_model.clone(),
            effort: self.state.draft_effort.clone(),
        });
        self.focus_composer(window, cx);
    }

    pub fn select_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if !self.state.view.select(Some(thread_id)) {
            return;
        }
        self.state.discard_pending_renders();
        if let Some(thread) = self.state.view.thread(thread_id) {
            self.state.draft_provider = thread.info.provider.clone();
            let options = self
                .state
                .agent_options
                .get(&thread_id)
                .cloned()
                .unwrap_or_else(|| (thread.info.model.clone(), thread.info.effort.clone()));
            self.state.draft_model = options.0;
            self.state.draft_effort = options.1;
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

    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        settings::open_window_sheet(window, cx.entity(), cx);
    }

    /// Esc / 关闭动作：先关浮层，没有浮层时停止回合。
    pub fn dismiss_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        self.refresh(cx);
        cx.notify();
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
            .clone()
            .or_else(|| {
                models
                    .iter()
                    .find(|model| model.is_default)
                    .map(|model| model.id.clone())
            })
            .unwrap_or_else(|| self.state.text("agent-default-model"));
        let effort_label = options.1.clone().unwrap_or(default_label);
        let efforts = models
            .iter()
            .find(|m| Some(&m.id) == options.0.as_ref())
            .or_else(|| models.iter().find(|m| m.is_default))
            .or_else(|| models.first())
            .map(|m| m.efforts.clone())
            .unwrap_or_default();
        let providers: Vec<_> = self
            .state
            .providers
            .iter()
            .filter(|p| p.available)
            .map(|p| p.id.clone())
            .collect();
        let draft_provider = self.state.draft_provider.clone();
        let provider_view = cx.entity().downgrade();
        let model_view = cx.entity().downgrade();
        let custom_label = self.state.text("agent-custom-model");
        let effort_view = cx.entity().downgrade();
        let model_current = options.0;
        let effort_current = options.1;
        let locked = selected_thread.is_some_and(|id| self.pending_send.contains_key(&id));
        h_flex()
            .gap_1()
            .items_center()
            .child(
                Button::new("agent-provider")
                    .outline()
                    .xsmall()
                    .label(draft_provider.clone())
                    .icon(gpui_kit::assets::IconName::ChevronDown)
                    .dropdown_menu(move |mut menu, _, _| {
                        for provider in providers.clone() {
                            let view = provider_view.clone();
                            let checked = provider == draft_provider;
                            menu = menu.item(PopupMenuItem::new(provider.clone()).checked(checked).on_click(
                                move |_, _, cx| {
                                    if let Some(view) = view.upgrade() {
                                        view.update(cx, |view, cx| {
                                            view.state.draft_provider = provider.clone();
                                            view.state.draft_model = None;
                                            view.state.draft_effort = None;
                                            cx.notify();
                                        });
                                    }
                                },
                            ));
                        }
                        menu
                    }),
            )
            .child(
                Button::new("agent-model")
                    .outline()
                    .xsmall()
                    .label(model_label)
                    .icon(gpui_kit::assets::IconName::ChevronDown)
                    .disabled(locked)
                    .dropdown_menu(move |mut menu, _, _| {
                        for model in models.clone() {
                            let view = model_view.clone();
                            let checked = model_current.as_deref() == Some(model.id.as_str());
                            menu = menu.item(PopupMenuItem::new(model.id.clone()).checked(checked).on_click(
                                move |_, _, cx| {
                                    if let Some(view) = view.upgrade() {
                                        view.update(cx, |view, cx| {
                                            if let Some(id) = selected_thread {
                                                let value = view.state.agent_options.entry(id).or_default();
                                                value.0 = Some(model.id.clone());
                                                value.1 = model
                                                    .default_effort
                                                    .clone()
                                                    .or_else(|| model.efforts.first().cloned());
                                                view.state.draft_model = value.0.clone();
                                                view.state.draft_effort = value.1.clone();
                                            } else {
                                                view.state.draft_model = Some(model.id.clone());
                                                view.state.draft_effort = model
                                                    .default_effort
                                                    .clone()
                                                    .or_else(|| model.efforts.first().cloned());
                                            }
                                            cx.notify();
                                        });
                                    }
                                },
                            ));
                        }
                        let view = model_view.clone();
                        menu.item(PopupMenuItem::new(custom_label.clone()).on_click(move |_, window, cx| {
                            if let Some(view) = view.upgrade() {
                                view.update(cx, |view, cx| view.open_custom_model(selected_thread, window, cx));
                            }
                        }))
                    }),
            )
            .child(
                Button::new("agent-effort")
                    .outline()
                    .xsmall()
                    .label(effort_label)
                    .icon(gpui_kit::assets::IconName::ChevronDown)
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
    }

    fn send_message(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.connection().is_online() {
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
        let chat_open = self.state.selected_thread().is_some();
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
                            view.create_thread(window, cx);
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
                                on_new,
                                on_select,
                                on_add,
                                on_settings,
                                on_workspace_new,
                                on_toggle,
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
                                                                .small()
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
                                                                .small()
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
