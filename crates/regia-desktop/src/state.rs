//! 应用级状态：后端连接、视图模型与本地化器的唯一所有者。
//!
//! 视图层（`ui`）只读这里的状态并派发命令；事件循环把后端推送应用
//! 到视图模型，并在断线重连后按游标重新订阅。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regia_protocol::event::PermissionDecision;
use regia_protocol::methods::{
    EventsPageParams, EventsSubscribeParams, HelloResult, PermissionRespondParams, ProviderInfo, ThreadCreateParams,
    ThreadSendParams, TurnCancelParams,
};
use regia_protocol::{CommandId, PermissionRequestId, ProtocolError, ThreadId, TurnId};
use tokio::sync::mpsc;

use crate::backend::{Backend, CommandError, ConnectionState, Notification, ReceivedNotification};
use crate::i18n::{I18n, Language};
use crate::model::{ApplyOutcome, RowChange, RowId, ThreadView, ViewModel};

/// UI 命令：全部由后台任务执行，UI 线程不做 IO。
#[derive(Debug, Clone, PartialEq)]
pub enum UiCommand {
    RefreshThreads,
    RefreshWorkspaces,
    CreateWorkspace {
        path: String,
    },
    CreateThread {
        command_id: CommandId,
        provider: String,
        cwd: String,
        title: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        permission_mode: Option<String>,
    },
    RenameThread {
        command_id: CommandId,
        thread_id: ThreadId,
        title: String,
    },
    ArchiveThread {
        command_id: CommandId,
        thread_id: ThreadId,
    },
    RefreshAutoTitle,
    SetAutoTitle {
        enabled: bool,
    },
    SendMessage {
        command_id: CommandId,
        thread_id: ThreadId,
        text: String,
        model: Option<String>,
        effort: Option<String>,
        permission_mode: Option<String>,
    },
    CancelTurn {
        command_id: CommandId,
        thread_id: ThreadId,
        expected_turn_id: TurnId,
    },
    RespondPermission {
        command_id: CommandId,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    },
    /// 按游标重新订阅（断线重连或落后时）。
    Resubscribe {
        after_host_seq: Option<u64>,
    },
    SimulateDisconnect,
    LoadHistory {
        thread_id: ThreadId,
        from_seq: u64,
    },
    RefreshProviders,
    VerifyThread {
        thread_id: ThreadId,
    },
}

impl UiCommand {
    pub fn command_id(&self) -> Option<CommandId> {
        match self {
            Self::CreateThread { command_id, .. }
            | Self::RenameThread { command_id, .. }
            | Self::ArchiveThread { command_id, .. }
            | Self::SendMessage { command_id, .. }
            | Self::CancelTurn { command_id, .. }
            | Self::RespondPermission { command_id, .. } => Some(*command_id),
            _ => None,
        }
    }
}

/// 后台任务回报给 UI 的结果。
#[derive(Debug, Clone)]
pub enum UiEvent {
    Notification(Notification),
    ReceivedNotification {
        notification: Notification,
        received: std::time::Instant,
    },
    Threads(Vec<regia_protocol::methods::ThreadInfo>),
    ThreadCreated(regia_protocol::methods::ThreadInfo),
    ThreadRefreshed(regia_protocol::methods::ThreadInfo),
    AutoTitleSettings(bool),
    Providers(Vec<ProviderInfo>),
    Workspaces(Vec<regia_protocol::methods::WorkspaceInfo>),
    ThreadSent {
        command_id: CommandId,
        thread_id: ThreadId,
        turn_id: regia_protocol::TurnId,
    },
    TurnCancelled {
        cancelled: bool,
    },
    PermissionAccepted {
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    },
    PermissionRejected {
        request_id: PermissionRequestId,
    },
    History {
        thread_id: ThreadId,
        events: Vec<regia_protocol::EventEnvelope>,
        from_seq: u64,
    },
    HistoryFailed {
        thread_id: ThreadId,
        error: ProtocolError,
    },
    Handshake(HelloResult),
    Subscribed {
        after_host_seq: u64,
        replayed: u64,
    },
    Error(ProtocolError),
    ActionFailed {
        hint: &'static str,
        error: ProtocolError,
    },
    CommandFailed {
        command: UiCommand,
        error: CommandError,
    },
    CommandCompleted {
        command_id: CommandId,
    },
}

/// 已经到达视图模型但尚未确认渲染的事件，用于统计事件到可见的延迟。
#[derive(Debug, Clone)]
pub struct PendingRender {
    pub row_id: RowId,
    pub received: std::time::Instant,
    text_end: Option<usize>,
    text_start: usize,
    fragments: Vec<(usize, usize, std::time::Instant)>,
    blocks: Vec<(usize, usize, Option<usize>, std::time::Instant)>,
    last_block_prepaint: Option<std::time::Instant>,
    text_seq: Option<u64>,
}

impl PendingRender {
    /// 该样本是否观察到涉及它的虚拟块 prepaint。
    pub fn has_prepainted_block(&self) -> bool {
        self.last_block_prepaint.is_some()
    }
}

#[derive(Debug, Clone, Copy)]
struct AwaitingPresent {
    received: std::time::Instant,
    painted: std::time::Instant,
}

#[derive(Debug, Clone, Copy)]
struct PresentedFrame {
    draw_start: std::time::Instant,
    draw_end: std::time::Instant,
    present_end: std::time::Instant,
}

/// 判断同一帧中解析并 prepaint 的片段是否覆盖所有要求的源范围。
/// 空范围不能作为确认依据，由调用方单独处理不可见样本。
fn frame_coverage(
    required: &[std::ops::Range<usize>],
    fragments: &[(usize, usize, std::time::Instant)],
    draw_start: std::time::Instant,
    draw_end: std::time::Instant,
) -> Option<std::time::Instant> {
    if required.is_empty() || required.iter().any(|range| range.is_empty()) {
        return None;
    }
    let mut in_frame: Vec<_> = fragments
        .iter()
        .copied()
        .filter(|(_, _, painted)| *painted >= draw_start && *painted <= draw_end)
        .collect();
    in_frame.sort_unstable_by_key(|fragment| fragment.0);
    let mut last_paint = draw_start;
    for range in required {
        let mut covered = range.start;
        for &(start, end, painted) in &in_frame {
            if start > covered {
                break;
            }
            if end > covered {
                covered = end;
                last_paint = last_paint.max(painted);
            }
            if covered >= range.end {
                break;
            }
        }
        if covered < range.end {
            return None;
        }
    }
    Some(last_paint)
}

/// 待确认渲染的条数上限。虚拟列表一次只渲染可见行（十几行），
/// 这个上限足够覆盖多个回合，又不会随会话长度无限增长。
pub const PENDING_RENDER_LIMIT: usize = 4096;

/// 会话级应用状态。
pub struct AppState {
    pub backend: Arc<dyn Backend>,
    pub view: ViewModel,
    pub i18n: I18n,
    pub hello: Option<HelloResult>,
    pub auto_title_enabled: Option<bool>,
    pub providers: Vec<ProviderInfo>,
    pub workspaces: Vec<regia_protocol::methods::WorkspaceInfo>,
    pub collapsed_workspaces: HashSet<regia_protocol::ids::WorkspaceId>,
    pub draft_model: Option<String>,
    pub draft_effort: Option<String>,
    pub draft_permission_mode: Option<String>,
    pub permission_modes: HashMap<ThreadId, Option<String>>,
    pub agent_options: HashMap<ThreadId, (Option<String>, Option<String>)>,
    /// 上一次动作的错误，设置页与状态栏显示。
    pub last_error: Option<ProtocolError>,
    /// 新会话使用的 Provider 与目录。
    pub draft_provider: String,
    pub draft_cwd: String,
    pub draft_active: bool,
    /// 提示（例如 `turn_in_progress`）：不是错误，只提醒。
    pub notice: Option<ProtocolError>,
    pub commands: mpsc::UnboundedSender<UiCommand>,
    pub pending_renders: Vec<PendingRender>,
    pub row_change: Option<(ThreadId, RowChange)>,
    awaiting_present: Vec<AwaitingPresent>,
    presented_frames: Vec<PresentedFrame>,
    presented_latency: crate::model::LatencyTracker,
    confirmed_samples: usize,
    invisible_samples: usize,
    history: HashMap<ThreadId, (u64, bool)>,
    retry_history_after_inflight: HashSet<ThreadId>,
    recovered_generation: Option<u64>,
    threads_loaded: bool,
    providers_loaded: bool,
    pending_commands: HashMap<CommandId, UiCommand>,
    retry_command: Option<CommandId>,
    retry_errors: HashMap<CommandId, CommandError>,
    command_error: Option<CommandError>,
}

impl AppState {
    pub fn new(backend: Arc<dyn Backend>) -> (Self, mpsc::UnboundedReceiver<UiCommand>) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let cwd = std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| ".".into());
        let state = Self {
            backend,
            view: ViewModel::new(),
            i18n: I18n::default(),
            hello: None,
            auto_title_enabled: None,
            providers: Vec::new(),
            workspaces: Vec::new(),
            collapsed_workspaces: HashSet::new(),
            draft_model: None,
            draft_effort: None,
            draft_permission_mode: None,
            permission_modes: HashMap::new(),
            agent_options: HashMap::new(),
            last_error: None,
            draft_provider: "claude_code".into(),
            draft_cwd: cwd,
            draft_active: false,
            notice: None,
            commands,
            pending_renders: Vec::new(),
            row_change: None,
            awaiting_present: Vec::new(),
            presented_frames: Vec::new(),
            presented_latency: crate::model::LatencyTracker::with_capacity(PENDING_RENDER_LIMIT),
            confirmed_samples: 0,
            invisible_samples: 0,
            history: HashMap::new(),
            retry_history_after_inflight: HashSet::new(),
            recovered_generation: None,
            threads_loaded: false,
            providers_loaded: false,
            pending_commands: HashMap::new(),
            retry_command: None,
            retry_errors: HashMap::new(),
            command_error: None,
        };
        (state, command_rx)
    }

    pub fn set_language(&mut self, language: Language) -> bool {
        self.i18n.set_language(language)
    }

    pub fn language(&self) -> Language {
        self.i18n.language()
    }

    pub fn text(&self, key: &str) -> String {
        self.i18n.text(key)
    }

    pub fn text_with(&self, key: &str, args: &[(&str, String)]) -> String {
        self.i18n.text_with(key, args)
    }

    /// Drop samples from a view that is no longer selected so later paints cannot inflate latency.
    pub fn discard_pending_renders(&mut self) {
        self.invisible_samples += self.pending_renders.len();
        self.pending_renders.clear();
    }

    pub fn selected_thread(&self) -> Option<&ThreadView> {
        self.view.selected_thread()
    }

    pub fn request_history(&mut self, thread_id: ThreadId, older: bool) {
        let Some(thread) = self.view.thread(thread_id) else {
            return;
        };
        let previous = self.history.get(&thread_id).copied();
        if previous.is_some_and(|(_, loading)| loading) {
            return;
        }
        let from_seq = match (previous, older) {
            (Some((first, false)), true) if first > 1 => first.saturating_sub(500).max(1),
            (Some(_), _) => return,
            (None, _) => thread.info.last_thread_seq.saturating_sub(499).max(1),
        };
        let first = previous.map_or(u64::MAX, |(first, _)| first);
        if self
            .commands
            .send(UiCommand::LoadHistory { thread_id, from_seq })
            .is_ok()
        {
            self.history.insert(thread_id, (first, true));
        }
    }

    pub fn refresh_history(&mut self, thread_id: ThreadId) {
        self.history.remove(&thread_id);
        self.request_history(thread_id, false);
    }

    pub fn dispatch_command(&mut self, command: UiCommand) -> bool {
        let Some(id) = command.command_id() else {
            return false;
        };
        if matches!(command, UiCommand::CreateThread { .. })
            && self
                .pending_commands
                .values()
                .any(|pending| matches!(pending, UiCommand::CreateThread { .. }))
        {
            return false;
        }
        if self.commands.send(command.clone()).is_err() {
            return false;
        }
        self.pending_commands.insert(id, command);
        self.retry_errors.remove(&id);
        self.retry_command = self.retry_errors.keys().next().copied();
        self.command_error = self
            .retry_command
            .and_then(|next| self.retry_errors.get(&next).cloned());
        true
    }

    pub fn retry_command(&mut self) -> Option<UiCommand> {
        let id = self.retry_command?;
        let command = self.pending_commands.get(&id)?.clone();
        if self.commands.send(command.clone()).is_err() {
            return None;
        }
        self.retry_errors.remove(&id);
        self.retry_command = self.retry_errors.keys().next().copied();
        self.command_error = self
            .retry_command
            .and_then(|next| self.retry_errors.get(&next).cloned());
        Some(command)
    }

    pub fn has_retryable_create(&self) -> bool {
        self.retry_command
            .and_then(|id| self.pending_commands.get(&id))
            .is_some_and(|command| matches!(command, UiCommand::CreateThread { .. }))
    }

    pub fn abandon_create(&mut self) -> bool {
        let Some(id) = self.retry_command else {
            return false;
        };
        if !self.has_retryable_create() {
            return false;
        }
        self.pending_commands.remove(&id);
        self.retry_errors.remove(&id);
        self.retry_command = self.retry_errors.keys().next().copied();
        self.command_error = self
            .retry_command
            .and_then(|next| self.retry_errors.get(&next).cloned());
        true
    }

    pub fn has_retryable_command(&self) -> bool {
        self.retry_command.is_some()
    }

    pub fn retry_thread(&self) -> Option<ThreadId> {
        match self.pending_commands.get(&self.retry_command?)? {
            UiCommand::SendMessage { thread_id, .. } | UiCommand::CancelTurn { thread_id, .. } => Some(*thread_id),
            UiCommand::RespondPermission { request_id, .. } => self.view.threads().iter().find(|thread| {
                thread.rows().iter().any(|row| matches!(&row.kind, crate::model::RowKind::Permission { request_id: id, .. } if id == request_id))
            }).map(|thread| thread.info.thread_id),
            _ => None,
        }
    }

    pub fn selected_provider(&self) -> Option<&ProviderInfo> {
        self.selected_thread()
            .and_then(|thread| {
                self.providers
                    .iter()
                    .find(|provider| provider.id == thread.info.provider)
            })
            .or_else(|| self.providers.first())
    }

    /// 重连后按游标重新订阅需要携带的游标。
    pub fn cursor(&self) -> Option<u64> {
        self.view.cursor()
    }

    pub fn request_resubscribe(&mut self) {
        let _ = self.commands.send(UiCommand::Resubscribe {
            after_host_seq: self.cursor(),
        });
    }

    /// 应用一条后端推送；返回是否产生了可见变化（需要重绘）。
    pub fn apply_notification(&mut self, notification: Notification) -> bool {
        self.apply_notification_received(notification, std::time::Instant::now())
    }

    fn apply_notification_received(&mut self, notification: Notification, received: std::time::Instant) -> bool {
        self.row_change = None;
        match notification {
            Notification::Baseline(cursor) => {
                self.view.set_initial_cursor(cursor);
                true
            }
            Notification::Event(envelope) => {
                if matches!(
                    envelope.event.payload,
                    regia_protocol::event::EventPayload::ThreadUpdated { .. }
                ) {
                    let _ = self.commands.send(UiCommand::RefreshThreads);
                }
                let replaying = self
                    .view
                    .thread(envelope.thread_id)
                    .is_some_and(|thread| envelope.thread_seq <= thread.applied_thread_seq);
                let previous = replaying.then(|| self.pending_text_snapshot(envelope.thread_id));
                let outcome = self.view.apply_event(&envelope);
                if let Some(previous) = previous {
                    self.rebase_pending_text(envelope.thread_id, previous);
                }
                if matches!(outcome, ApplyOutcome::Applied { .. })
                    && matches!(
                        envelope.event.payload,
                        regia_protocol::event::EventPayload::TurnEnd { .. }
                    )
                {
                    let expired: Vec<_> = self
                        .view
                        .thread(envelope.thread_id)
                        .into_iter()
                        .flat_map(|thread| thread.rows())
                        .filter_map(|row| {
                            if let crate::model::RowKind::Permission {
                                request_id,
                                expired: true,
                                ..
                            } = &row.kind
                            {
                                Some(*request_id)
                            } else {
                                None
                            }
                        })
                        .collect();
                    let commands: Vec<_> = self.pending_commands.iter().filter_map(|(id, command)| {
                        if matches!(command, UiCommand::RespondPermission { request_id, .. } if expired.contains(request_id)) { Some(*id) } else { None }
                    }).collect();
                    let removed = !commands.is_empty();
                    for id in commands {
                        self.pending_commands.remove(&id);
                        self.retry_errors.remove(&id);
                        if self.retry_command == Some(id) {
                            self.retry_command = self.retry_errors.keys().next().copied();
                        }
                    }
                    if removed {
                        self.command_error = self.retry_command.and_then(|id| self.retry_errors.get(&id).cloned());
                    }
                }
                match outcome {
                    ApplyOutcome::Applied { change: Some(change) } => {
                        if !matches!(
                            envelope.event.payload,
                            regia_protocol::event::EventPayload::TurnEnd { .. }
                        ) && envelope.event.truncated != Some(true)
                            && !matches!(&envelope.event.payload, regia_protocol::event::EventPayload::Error { code, .. } if code == "event_too_large")
                        {
                            self.row_change = Some((envelope.thread_id, change.clone()));
                        }
                        // 每条增量都保留独立的本地接收时间。
                        let text_end = self
                            .view
                            .thread(envelope.thread_id)
                            .and_then(|thread| thread.row_index(change.row_id).and_then(|index| thread.row_at(index)))
                            .and_then(|row| match &row.kind {
                                crate::model::RowKind::AssistantText { text }
                                | crate::model::RowKind::Reasoning { text } => Some(text.len()),
                                _ => None,
                            });
                        let text_start = match (&envelope.event.payload, text_end) {
                            (
                                regia_protocol::event::EventPayload::TextDelta { text }
                                | regia_protocol::event::EventPayload::Reasoning { text },
                                Some(end),
                            ) => end.saturating_sub(text.len()),
                            _ => 0,
                        };
                        if self.view.selected() == Some(envelope.thread_id) {
                            self.track_pending_render(change.row_id, received, text_end, text_start);
                            if text_end.is_some()
                                && let Some(pending) = self.pending_renders.last_mut()
                            {
                                pending.text_seq = Some(envelope.thread_seq);
                            }
                        }
                        if matches!(
                            envelope.event.payload,
                            regia_protocol::event::EventPayload::TurnEnd { .. }
                        ) {
                            self.log_latency_summary();
                        }
                        true
                    }
                    // 状态型事件没有行；重复与结束后的事件都不需要渲染新的行。
                    ApplyOutcome::Applied { change: None } => {
                        if self.view.selected() == Some(envelope.thread_id)
                            && matches!(
                                envelope.event.payload,
                                regia_protocol::event::EventPayload::TextDelta { .. }
                                    | regia_protocol::event::EventPayload::Reasoning { .. }
                            )
                            && let Some((id, start, end)) = self
                                .view
                                .thread(envelope.thread_id)
                                .and_then(|thread| thread.text_event_range(envelope.thread_seq))
                        {
                            self.track_pending_render(id, received, Some(end), start);
                            if let Some(pending) = self.pending_renders.last_mut() {
                                pending.text_seq = Some(envelope.thread_seq);
                            }
                        }
                        true
                    }
                    ApplyOutcome::Duplicate | ApplyOutcome::DuplicateThread | ApplyOutcome::AfterTurnEnd => true,
                    ApplyOutcome::UnknownThread => {
                        let _ = self.commands.send(UiCommand::RefreshThreads);
                        true
                    }
                    ApplyOutcome::Gap { .. } => {
                        tracing::error!("ordered backend stream has a gap");
                        true
                    }
                }
            }
            Notification::ConnectionStatus(state) => {
                let online = state.is_online();
                self.view.set_connection(state);
                if online
                    && let Some(thread_id) = self.view.selected()
                    && self.retry_history_after_inflight.contains(&thread_id)
                    && !self.history.contains_key(&thread_id)
                {
                    self.retry_history_after_inflight.remove(&thread_id);
                    self.request_history(thread_id, false);
                }
                true
            }
            Notification::Recovered(generation) => {
                if self.recovered_generation.is_some_and(|previous| generation <= previous) {
                    return false;
                }
                let first = self.recovered_generation.is_none() && generation == 1;
                self.recovered_generation = Some(generation);
                if let Some(thread_id) = self.view.selected() {
                    if self
                        .history
                        .get(&thread_id)
                        .is_some_and(|(first, loading)| *first == u64::MAX && *loading)
                    {
                        self.retry_history_after_inflight.insert(thread_id);
                    } else if !self.history.contains_key(&thread_id) {
                        if self.view.connection().is_online() {
                            self.request_history(thread_id, false);
                        } else {
                            self.retry_history_after_inflight.insert(thread_id);
                        }
                    }
                }
                if !first
                    && self
                        .hello
                        .as_ref()
                        .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "workspaces"))
                {
                    let _ = self.commands.send(UiCommand::RefreshWorkspaces);
                }
                if !first || !self.threads_loaded {
                    let _ = self.commands.send(UiCommand::RefreshThreads);
                }
                if !first || !self.providers_loaded {
                    let _ = self.commands.send(UiCommand::RefreshProviders);
                }
                true
            }
            Notification::Connection(state) => {
                let resume = self.view.set_connection(state);
                if resume {
                    if let Some(thread_id) = self.view.selected()
                        && self
                            .history
                            .get(&thread_id)
                            .is_some_and(|(first, loading)| *first == u64::MAX && *loading)
                    {
                        self.retry_history_after_inflight.insert(thread_id);
                    }
                    let _ = self.commands.send(UiCommand::RefreshThreads);
                    let _ = self.commands.send(UiCommand::RefreshProviders);
                }
                true
            }
            Notification::Lagged { .. } => {
                self.request_resubscribe();
                true
            }
        }
    }

    /// 渲染层确认某行已可见：记录事件到可见的延迟样本。
    ///
    /// 每 20 个样本输出一次 p95；回合结束（`TurnEnd`）时也输出一次，
    /// 这样短回合（只有一两行新内容）也能看到指标。
    pub fn mark_rendered(&mut self, row_id: RowId, now: std::time::Instant) {
        self.mark_rendered_through(row_id, now, Some(usize::MAX));
    }

    pub fn mark_rendered_through(&mut self, row_id: RowId, now: std::time::Instant, text_end: Option<usize>) {
        self.mark_rendered_range(row_id, now, 0, text_end);
    }

    /// 记录虚拟列表实际 prepaint 的块，包括尚未解析完成的块。
    pub fn mark_block_prepaint(
        &mut self,
        row_id: RowId,
        now: std::time::Instant,
        block_start: usize,
        block_end: usize,
        parsed_end: Option<usize>,
    ) {
        for pending in &mut self.pending_renders {
            let Some(end) = pending.text_end else { continue };
            let start = pending.text_start.max(block_start);
            let end = end.min(block_end);
            if pending.row_id == row_id && pending.received <= now && start < end {
                pending.blocks.push((start, end, parsed_end, now));
                pending.last_block_prepaint = Some(now);
            }
        }
    }

    /// 仅在用户已滚离尾部时，将持续没有块 prepaint 的文本样本计为不可见。
    pub fn expire_invisible(&mut self, now: std::time::Instant, scrolled_up: bool) {
        if !scrolled_up {
            return;
        }
        let Some(thread) = self.selected_thread() else { return };
        let row_ids: std::collections::HashSet<_> = thread.rows().iter().map(|row| row.id).collect();
        let before = self.pending_renders.len();
        self.pending_renders.retain(|pending| {
            pending.text_end.is_none()
                || pending.text_start == usize::MAX
                || !row_ids.contains(&pending.row_id)
                || now.saturating_duration_since(pending.last_block_prepaint.unwrap_or(pending.received))
                    < std::time::Duration::from_secs(2)
        });
        let expired = before - self.pending_renders.len();
        if expired > 0 {
            self.invisible_samples += expired;
            self.log_presented_latency();
        }
    }

    pub fn mark_rendered_range(
        &mut self,
        row_id: RowId,
        now: std::time::Instant,
        text_start: usize,
        text_end: Option<usize>,
    ) {
        self.pending_renders.retain_mut(|pending| {
            if pending.row_id == row_id
                && pending.received <= now
                && pending.text_end.is_none_or(|end| {
                    pending.text_start >= text_start
                        && (end > text_start || end == 0 && text_start == 0)
                        && text_end.is_some_and(|painted| painted >= end)
                })
            {
                let millis = now.saturating_duration_since(pending.received).as_secs_f64() * 1000.0;
                self.view.latency_mut().record(millis);
                self.awaiting_present.push(AwaitingPresent {
                    received: pending.received,
                    painted: now,
                });
                false
            } else {
                if pending.row_id == row_id
                    && pending.received <= now
                    && let (Some(end), Some(painted_end)) = (pending.text_end, text_end)
                {
                    let start = pending.text_start.max(text_start);
                    let end = end.min(painted_end);
                    if start < end {
                        pending.fragments.push((start, end, now));
                    }
                }
                true
            }
        });
        let samples = self.view.latency().len();
        if samples.is_multiple_of(20) {
            log_latency(self.view.latency());
        }
        self.match_presented_frames();
    }

    pub fn record_presented_frame(
        &mut self,
        draw_start: std::time::Instant,
        draw_end: std::time::Instant,
        present_end: std::time::Instant,
    ) {
        self.pending_renders.retain_mut(|pending| {
            let Some(end) = pending.text_end else { return true };
            let mut observed = false;
            let mut complete = true;
            let mut last_block_paint = draw_start;
            for &(_, required_end, parsed_end, painted) in &pending.blocks {
                if painted >= draw_start && painted <= draw_end {
                    observed = true;
                    complete &= parsed_end.is_some_and(|parsed| parsed >= required_end);
                    last_block_paint = last_block_paint.max(painted);
                }
            }
            pending.blocks.retain(|(_, _, _, painted)| *painted > draw_end);
            if observed && complete {
                self.view.latency_mut().record(
                    last_block_paint
                        .saturating_duration_since(pending.received)
                        .as_secs_f64()
                        * 1000.0,
                );
                self.presented_latency
                    .record(present_end.saturating_duration_since(pending.received).as_secs_f64() * 1000.0);
                self.confirmed_samples += 1;
                return false;
            }
            let last_paint = frame_coverage(
                std::slice::from_ref(&(pending.text_start..end)),
                &pending.fragments,
                draw_start,
                draw_end,
            );
            pending.fragments.retain(|(_, _, painted)| *painted > draw_end);
            if let Some(last_paint) = last_paint {
                self.view
                    .latency_mut()
                    .record(last_paint.saturating_duration_since(pending.received).as_secs_f64() * 1000.0);
                let millis = present_end.saturating_duration_since(pending.received).as_secs_f64() * 1000.0;
                self.presented_latency.record(millis);
                self.confirmed_samples += 1;
                false
            } else {
                true
            }
        });
        self.presented_frames.push(PresentedFrame {
            draw_start,
            draw_end,
            present_end,
        });
        if self.presented_frames.len() > 64 {
            self.presented_frames.remove(0);
        }
        self.match_presented_frames();
    }

    fn match_presented_frames(&mut self) {
        self.awaiting_present.retain(|sample| {
            if let Some(frame) = self
                .presented_frames
                .iter()
                .find(|frame| sample.painted >= frame.draw_start && sample.painted <= frame.draw_end)
            {
                let millis = frame
                    .present_end
                    .saturating_duration_since(sample.received)
                    .as_secs_f64()
                    * 1000.0;
                self.presented_latency.record(millis);
                self.confirmed_samples += 1;
                false
            } else {
                true
            }
        });
        self.log_presented_latency();
        if self.awaiting_present.len() > PENDING_RENDER_LIMIT {
            let excess = self.awaiting_present.len() - PENDING_RENDER_LIMIT;
            self.awaiting_present.drain(..excess);
        }
    }

    fn log_presented_latency(&self) {
        if let Some(p95) = self.presented_latency.p95() {
            tracing::debug!(
                p95_ms = p95,
                p99_ms = self.presented_latency.p99().unwrap_or(p95),
                samples = self.presented_latency.len(),
                confirmed = self.confirmed_samples,
                invisible = self.invisible_samples,
                "local-receive-to-present latency"
            );
        } else {
            tracing::debug!(
                samples = 0,
                confirmed = self.confirmed_samples,
                invisible = self.invisible_samples,
                "local-receive-to-present latency"
            );
        }
    }

    /// 记录一个待渲染事件，同一行可以对应多个样本。
    ///
    /// 虚拟列表只渲染可见行，因此列表外的行永远不会被确认；超过上限时
    /// 按到达顺序丢弃最老的条目（它已经不可见，再测也没有意义）。
    fn track_pending_render(
        &mut self,
        row_id: RowId,
        now: std::time::Instant,
        text_end: Option<usize>,
        text_start: usize,
    ) {
        if self.pending_renders.len() >= PENDING_RENDER_LIMIT {
            self.pending_renders.remove(0);
            tracing::warn!("unpresented event sample discarded at capacity");
        }
        self.pending_renders.push(PendingRender {
            row_id,
            received: now,
            text_end,
            text_start,
            fragments: Vec::new(),
            blocks: Vec::new(),
            last_block_prepaint: None,
            text_seq: None,
        });
    }

    fn pending_text_snapshot(&self, thread_id: ThreadId) -> HashMap<RowId, String> {
        self.view
            .thread(thread_id)
            .into_iter()
            .flat_map(|thread| thread.rows())
            .filter_map(|row| {
                if !self
                    .pending_renders
                    .iter()
                    .any(|pending| pending.row_id == row.id && pending.text_end.is_some())
                {
                    return None;
                }
                match &row.kind {
                    crate::model::RowKind::AssistantText { text } | crate::model::RowKind::Reasoning { text } => {
                        Some((row.id, text.clone()))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    fn rebase_pending_text(&mut self, thread_id: ThreadId, previous: HashMap<RowId, String>) {
        let Some(thread) = self.view.thread(thread_id) else {
            return;
        };
        self.pending_renders.retain_mut(|pending| {
            let Some(old) = previous.get(&pending.row_id) else {
                return true;
            };
            if let Some(sequence) = pending.text_seq {
                if let Some((id, start, end)) = thread.text_event_range(sequence) {
                    pending.row_id = id;
                    pending.text_start = start;
                    pending.text_end = Some(end);
                } else {
                    tracing::warn!(
                        row_id = pending.row_id.0,
                        sequence,
                        "sample event is absent after history replay"
                    );
                    pending.text_start = usize::MAX;
                    pending.text_end = Some(usize::MAX);
                }
                pending.fragments.clear();
                pending.blocks.clear();
                pending.last_block_prepaint = None;
                return true;
            }
            let current = thread.row_index(pending.row_id).and_then(|index| thread.row_at(index));
            let text = current.and_then(|row| match &row.kind {
                crate::model::RowKind::AssistantText { text } | crate::model::RowKind::Reasoning { text } => Some(text),
                _ => None,
            });
            if let Some(prefix) = text.and_then(|text| text.strip_suffix(old)) {
                pending.text_start = pending.text_start.saturating_add(prefix.len());
                if let Some(end) = &mut pending.text_end {
                    *end = end.saturating_add(prefix.len());
                }
                pending.fragments.clear();
                pending.blocks.clear();
                pending.last_block_prepaint = None;
                true
            } else {
                tracing::warn!(
                    row_id = pending.row_id.0,
                    "sample cannot be located after history replay"
                );
                pending.text_start = usize::MAX;
                pending.text_end = Some(usize::MAX);
                pending.fragments.clear();
                pending.blocks.clear();
                pending.last_block_prepaint = None;
                true
            }
        });
    }

    /// 回合收尾时输出一次延迟指标（含样本不足 20 的短回合）。
    pub fn log_latency_summary(&self) {
        log_latency(self.view.latency());
    }

    pub fn apply_ui_event(&mut self, event: UiEvent) -> bool {
        self.row_change = None;
        match event {
            UiEvent::Notification(notification) => self.apply_notification(notification),
            UiEvent::ReceivedNotification { notification, received } => {
                self.apply_notification_received(notification, received)
            }
            UiEvent::Threads(threads) => {
                self.threads_loaded = true;
                for thread in &threads {
                    self.permission_modes
                        .entry(thread.thread_id)
                        .or_insert_with(|| thread.permission_mode.clone());
                    self.agent_options
                        .entry(thread.thread_id)
                        .or_insert_with(|| (thread.model.clone(), thread.effort.clone()));
                }
                self.view.set_threads(threads);
                if self.draft_active {
                    self.view.select(None);
                }
                if let Some(thread_id) = self.view.selected() {
                    // A previous initial history read may have failed while offline.
                    // request_history is a no-op when history is loaded or in flight.
                    self.request_history(thread_id, false);
                }
                // 又拿到一次成功的响应：之前那次失败已经过时，别让横幅一直挂着。
                self.last_error = None;
                true
            }
            UiEvent::ThreadCreated(info) => {
                self.last_error = None;
                if self.view.selected() != Some(info.thread_id) {
                    self.discard_pending_renders();
                }
                self.permission_modes
                    .insert(info.thread_id, info.permission_mode.clone());
                self.agent_options
                    .insert(info.thread_id, (info.model.clone(), info.effort.clone()));
                self.view.upsert_thread(info.clone());
                self.view.select(Some(info.thread_id));
                self.request_history(info.thread_id, false);
                true
            }
            UiEvent::ThreadRefreshed(info) => {
                self.view.upsert_thread(info);
                true
            }
            UiEvent::Workspaces(workspaces) => {
                self.workspaces = workspaces;
                true
            }
            UiEvent::AutoTitleSettings(enabled) => {
                self.auto_title_enabled = Some(enabled);
                true
            }
            UiEvent::Providers(providers) => {
                self.providers_loaded = true;
                self.providers = providers;
                if !self
                    .providers
                    .iter()
                    .any(|provider| provider.id == self.draft_provider && provider.available)
                    && let Some(provider) = crate::backend::first_available_provider(&self.providers)
                {
                    self.draft_provider = provider.id.clone();
                }
                true
            }
            UiEvent::ThreadSent { .. } => {
                self.notice = None;
                self.last_error = None;
                true
            }
            UiEvent::TurnCancelled { cancelled } => {
                if !cancelled {
                    self.notice = Some(ProtocolError::new(regia_protocol::ErrorKind::NoActiveTurn));
                }
                true
            }
            UiEvent::PermissionAccepted { request_id, decision } => {
                self.view.permission_accepted(request_id, decision);
                true
            }
            UiEvent::PermissionRejected { request_id } => {
                self.view.permission_failed(request_id);
                true
            }
            UiEvent::History {
                thread_id,
                events,
                from_seq,
            } => {
                self.retry_history_after_inflight.remove(&thread_id);
                let previous = self.pending_text_snapshot(thread_id);
                self.view.apply_history(thread_id, &events);
                self.rebase_pending_text(thread_id, previous);
                let first = self
                    .history
                    .get(&thread_id)
                    .map_or(from_seq, |(first, _)| (*first).min(from_seq));
                self.history.insert(thread_id, (first, false));
                true
            }
            UiEvent::HistoryFailed { thread_id, error } => {
                if let Some((first, loading)) = self.history.get_mut(&thread_id) {
                    *loading = false;
                    if *first == u64::MAX {
                        self.history.remove(&thread_id);
                    }
                }
                self.last_error = Some(error);
                if self.view.selected() == Some(thread_id)
                    && self.view.connection().is_online()
                    && self.retry_history_after_inflight.remove(&thread_id)
                {
                    self.request_history(thread_id, false);
                }
                true
            }
            UiEvent::Handshake(hello) => {
                self.hello = Some(hello);
                self.view.set_connection(ConnectionState::Connected);
                true
            }
            UiEvent::Subscribed {
                after_host_seq,
                replayed,
            } => {
                if replayed == 0 {
                    self.view.set_initial_cursor(after_host_seq);
                }
                true
            }
            UiEvent::Error(error) => {
                self.last_error = Some(error);
                true
            }
            UiEvent::ActionFailed { error, .. } => {
                match error.kind {
                    // 并发结果，说明其他客户端先决议；卡片同步由事件流完成。
                    regia_protocol::ErrorKind::AlreadyDecided => {
                        self.notice = Some(error);
                    }
                    // 回合进行中：把 Provider 的原话提示出来。
                    regia_protocol::ErrorKind::TurnInProgress => {
                        self.notice = Some(error);
                    }
                    _ => self.last_error = Some(error),
                }
                true
            }
            UiEvent::CommandFailed { command, error } => {
                if let Some(id) = command.command_id() {
                    if !self.pending_commands.contains_key(&id) {
                        return false;
                    }
                    if error.retryable() {
                        self.pending_commands.insert(id, command);
                        self.retry_errors.insert(id, error.clone());
                        self.retry_command.get_or_insert(id);
                    } else {
                        self.pending_commands.remove(&id);
                    }
                }
                self.command_error = self
                    .retry_command
                    .and_then(|id| self.retry_errors.get(&id).cloned())
                    .or(Some(error));
                true
            }
            UiEvent::CommandCompleted { command_id } => {
                self.pending_commands.remove(&command_id);
                self.retry_errors.remove(&command_id);
                if self.retry_command == Some(command_id) {
                    self.retry_command = self.retry_errors.keys().next().copied();
                }
                self.command_error = self.retry_command.and_then(|id| self.retry_errors.get(&id).cloned());
                true
            }
        }
    }

    pub fn connection(&self) -> ConnectionState {
        self.view.connection()
    }

    /// 上一次动作失败的本地化文案；显示在输入区上方，可手动消除。
    pub fn error_text(&self) -> Option<String> {
        if let Some(error) = &self.command_error {
            return Some(match error {
                CommandError::Disconnected => self.text("error-disconnected"),
                CommandError::OutcomeUnknown(_) => self.text("error-outcome-unknown"),
                CommandError::Rejected { error, raw_kind } if error.kind == regia_protocol::ErrorKind::Unknown => {
                    self.i18n.text_with(
                        "error-unknown",
                        &[("code", raw_kind.as_deref().unwrap_or("unknown").to_owned())],
                    )
                }
                CommandError::Rejected { error, .. } => self.i18n.error(error),
            });
        }
        self.last_error.as_ref().map(|error| {
            if error.params.get("reason").and_then(|value| value.as_str()) == Some("command_outcome_unknown") {
                self.text("error-outcome-unknown")
            } else {
                self.i18n.error(error)
            }
        })
    }

    pub fn notice_text(&self) -> Option<String> {
        self.notice.as_ref().map(|error| self.i18n.error(error))
    }

    /// 用户确认后清除错误提示。
    pub fn clear_error(&mut self) -> bool {
        let command_error = if self.retry_command.is_none() {
            self.command_error.take().is_some()
        } else {
            false
        };
        self.last_error.take().is_some() || command_error
    }

    /// 状态栏文案的 key。
    pub fn connection_key(&self) -> &'static str {
        match self.connection() {
            ConnectionState::Connecting => "status-connecting",
            ConnectionState::Connected => "status-connected",
            ConnectionState::Offline { reason: Some(reason) } if reason == "protocol_incompatible" => {
                "error-protocol_incompatible"
            }
            ConnectionState::Offline { .. } => "status-offline",
            ConnectionState::Reconnecting => "status-reconnecting",
            ConnectionState::DaemonUnavailable => "status-daemon-unavailable",
        }
    }
}

/// 输出事件到可见延迟的 p95（debug 日志，指标用，不是用户文案）。
fn log_latency(latency: &crate::model::LatencyTracker) {
    let Some(p95) = latency.p95() else {
        return;
    };
    tracing::debug!(
        p95_ms = p95,
        samples = latency.len(),
        "local-receive-to-prepaint latency"
    );
}

/// 后台驱动的运行循环：执行 `UiCommand`、转发后端推送。
///
/// 在独立的 tokio 运行时中执行；UI 线程只通过通道与它交互。
pub async fn run_driver(
    backend: Arc<dyn Backend>,
    mut commands: mpsc::UnboundedReceiver<UiCommand>,
    mut notifications: mpsc::UnboundedReceiver<ReceivedNotification>,
    mut connection: tokio::sync::watch::Receiver<ConnectionState>,
    ui_events: mpsc::UnboundedSender<UiEvent>,
) {
    let send = |event: UiEvent| {
        let _ = ui_events.send(event);
    };
    // 初始化 RPC 与事件流独立推进，慢请求不会阻塞投影。
    let startup_backend = backend.clone();
    let startup_events = ui_events.clone();
    let mut startup = tokio::spawn(async move {
        let send = |event| {
            let _ = startup_events.send(event);
        };
        match startup_backend.hello(crate::backend::default_hello_params()).await {
            Ok(hello) => {
                let supports_workspaces = hello.capabilities.iter().any(|capability| capability == "workspaces");
                send(UiEvent::Handshake(hello));
                if supports_workspaces {
                    refresh_workspaces(&startup_backend, &send).await;
                }
            }
            Err(error) => send(UiEvent::ActionFailed { hint: "hello", error }),
        }
        refresh_threads(&startup_backend, &send).await;
        refresh_providers(&startup_backend, &send).await;
    });
    let command_backend = backend.clone();
    let command_events = ui_events.clone();
    let mut command_task = tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            let send = |event| {
                let _ = command_events.send(event);
            };
            handle_command(&command_backend, command, &send).await;
        }
    });
    let mut startup_done = false;
    let mut deferred_recoveries = Vec::new();
    loop {
        tokio::select! {
            _ = &mut startup, if !startup_done => {
                startup_done = true;
                for received in deferred_recoveries.drain(..) {
                    let ReceivedNotification { notification, received } = received;
                    send(UiEvent::ReceivedNotification { notification, received });
                }
            }
            _ = &mut command_task => break,
            notification = notifications.recv() => {
                match notification {
                    Some(received) if !startup_done && matches!(received.notification, Notification::Recovered(_)) => deferred_recoveries.push(received),
                    Some(received) => send(UiEvent::ReceivedNotification { notification: received.notification, received: received.received }),
                    None => break,
                }
            }
            changed = connection.changed() => {
                if changed.is_err() {
                    break;
                }
                let state = connection.borrow_and_update().clone();
                send(UiEvent::Notification(Notification::ConnectionStatus(state)));
            }
        }
    }
    command_task.abort();
    startup.abort();
}

async fn refresh_workspaces(backend: &Arc<dyn Backend>, send: &impl Fn(UiEvent)) {
    match backend.list_workspaces().await {
        Ok(result) => send(UiEvent::Workspaces(result.workspaces)),
        Err(error) => send(UiEvent::ActionFailed {
            hint: "refresh_workspaces",
            error,
        }),
    }
}

async fn refresh_threads(back: &Arc<dyn Backend>, send: &impl Fn(UiEvent)) {
    match back.list_threads().await {
        Ok(list) => send(UiEvent::Threads(list.threads)),
        Err(error) => send(UiEvent::ActionFailed {
            hint: "refresh_threads",
            error,
        }),
    }
}

async fn refresh_providers(backend: &Arc<dyn Backend>, send: &impl Fn(UiEvent)) {
    match backend.list_providers().await {
        Ok(list) => send(UiEvent::Providers(list.providers)),
        Err(error) => send(UiEvent::ActionFailed {
            hint: "providers",
            error,
        }),
    }
}

async fn handle_command(backend: &Arc<dyn Backend>, command: UiCommand, send: &impl Fn(UiEvent)) {
    match command {
        UiCommand::RefreshAutoTitle => {
            if let Ok(result) = backend.auto_title_settings().await {
                send(UiEvent::AutoTitleSettings(result.enabled));
            }
        }
        UiCommand::SetAutoTitle { enabled } => match backend.set_auto_title(enabled).await {
            Ok(result) => send(UiEvent::AutoTitleSettings(result.enabled)),
            Err(error) => send(UiEvent::ActionFailed {
                hint: "auto_title",
                error,
            }),
        },
        UiCommand::RenameThread {
            command_id,
            thread_id,
            title,
        } => {
            let command = UiCommand::RenameThread {
                command_id,
                thread_id,
                title: title.clone(),
            };
            match backend
                .rename_thread(regia_protocol::methods::ThreadRenameParams {
                    command_id,
                    thread_id,
                    title,
                })
                .await
            {
                Ok(()) => {
                    send(UiEvent::CommandCompleted { command_id });
                    refresh_threads(backend, send).await;
                }
                Err(error) => send(UiEvent::CommandFailed { command, error }),
            }
        }
        UiCommand::ArchiveThread { command_id, thread_id } => {
            let command = UiCommand::ArchiveThread { command_id, thread_id };
            match backend
                .archive_thread(regia_protocol::methods::ThreadArchiveParams { command_id, thread_id })
                .await
            {
                Ok(()) => {
                    send(UiEvent::CommandCompleted { command_id });
                    refresh_threads(backend, send).await;
                }
                Err(error) => send(UiEvent::CommandFailed { command, error }),
            }
        }
        UiCommand::RefreshWorkspaces => refresh_workspaces(backend, send).await,
        UiCommand::CreateWorkspace { path } => {
            match backend
                .create_workspace(regia_protocol::methods::WorkspaceCreateParams { path, name: None })
                .await
            {
                Ok(_) => refresh_workspaces(backend, send).await,
                Err(error) => send(UiEvent::ActionFailed {
                    hint: "create_workspace",
                    error,
                }),
            }
        }
        UiCommand::RefreshThreads => refresh_threads(backend, send).await,
        UiCommand::RefreshProviders => refresh_providers(backend, send).await,
        UiCommand::CreateThread {
            command_id,
            provider,
            cwd,
            title,
            model,
            effort,
            permission_mode,
        } => {
            let command = UiCommand::CreateThread {
                command_id,
                provider: provider.clone(),
                cwd: cwd.clone(),
                title: title.clone(),
                model: model.clone(),
                effort: effort.clone(),
                permission_mode: permission_mode.clone(),
            };
            let params = ThreadCreateParams {
                permission_mode,
                model,
                effort,
                command_id,
                provider,
                cwd,
                title,
            };
            match backend.create_thread(params).await {
                Ok(created) => {
                    send(UiEvent::CommandCompleted { command_id });
                    send(UiEvent::ThreadCreated(created.thread));
                    refresh_threads(backend, send).await;
                }
                Err(error) => send(UiEvent::CommandFailed { command, error }),
            }
        }
        UiCommand::SendMessage {
            command_id,
            thread_id,
            text,
            model,
            effort,
            permission_mode,
        } => {
            let command = UiCommand::SendMessage {
                command_id,
                thread_id,
                text: text.clone(),
                model: model.clone(),
                effort: effort.clone(),
                permission_mode: permission_mode.clone(),
            };
            let params = ThreadSendParams {
                permission_mode,
                model,
                effort,
                command_id,
                thread_id,
                text,
            };
            match backend.send(params).await {
                Ok(result) => {
                    send(UiEvent::CommandCompleted { command_id });
                    send(UiEvent::ThreadSent {
                        command_id,
                        thread_id,
                        turn_id: result.turn_id,
                    });
                }
                Err(error) => send(UiEvent::CommandFailed { command, error }),
            }
        }
        UiCommand::CancelTurn {
            command_id,
            thread_id,
            expected_turn_id,
        } => {
            let params = TurnCancelParams {
                command_id,
                thread_id,
                expected_turn_id: Some(expected_turn_id),
            };
            match backend.cancel_turn(params).await {
                Ok(result) => {
                    send(UiEvent::CommandCompleted { command_id });
                    send(UiEvent::TurnCancelled {
                        cancelled: result.cancelled,
                    });
                }
                Err(error) => send(UiEvent::CommandFailed {
                    command: UiCommand::CancelTurn {
                        command_id,
                        thread_id,
                        expected_turn_id,
                    },
                    error,
                }),
            }
        }
        UiCommand::RespondPermission {
            command_id,
            request_id,
            decision,
        } => {
            let params = PermissionRespondParams {
                command_id,
                thread_id: None,
                request_id,
                decision,
            };
            match backend.respond_permission(params).await {
                Ok(result) => {
                    send(UiEvent::CommandCompleted { command_id });
                    send(UiEvent::PermissionAccepted {
                        request_id: result.request_id,
                        decision: result.decision,
                    });
                }
                Err(error) => {
                    if !error.retryable() {
                        send(UiEvent::PermissionRejected { request_id });
                    }
                    send(UiEvent::CommandFailed {
                        command: UiCommand::RespondPermission {
                            command_id,
                            request_id,
                            decision,
                        },
                        error,
                    });
                }
            }
        }
        UiCommand::Resubscribe { after_host_seq } => {
            match backend.subscribe(EventsSubscribeParams { after_host_seq }).await {
                Ok(result) => send(UiEvent::Subscribed {
                    after_host_seq: result.after_host_seq,
                    replayed: result.replayed,
                }),
                Err(error) => send(UiEvent::ActionFailed {
                    hint: "subscribe",
                    error,
                }),
            }
        }
        UiCommand::SimulateDisconnect => backend.simulate_disconnect(),
        UiCommand::VerifyThread { thread_id } => {
            match backend
                .get_thread(regia_protocol::methods::ThreadRef { thread_id })
                .await
            {
                Ok(info) => {
                    let from_seq = info.last_thread_seq.saturating_sub(499).max(1);
                    send(UiEvent::ThreadRefreshed(info));
                    load_history(backend, thread_id, from_seq, send).await;
                }
                Err(error) => send(UiEvent::ActionFailed {
                    hint: "verify_thread",
                    error,
                }),
            }
        }
        UiCommand::LoadHistory { thread_id, from_seq } => {
            load_history(backend, thread_id, from_seq, send).await;
        }
    }
}

async fn load_history(backend: &Arc<dyn Backend>, thread_id: ThreadId, from_seq: u64, send: &impl Fn(UiEvent)) {
    let end = from_seq.saturating_add(500);
    let mut next = from_seq;
    let mut events = Vec::new();
    loop {
        match backend
            .page_events(EventsPageParams {
                thread_id,
                from_seq: next,
                limit: (end - next) as u32,
            })
            .await
        {
            Ok(page) => {
                let last = page.events.last().map(|event| event.thread_seq);
                events.extend(page.events);
                let Some(last) = last else {
                    break;
                };
                let following = last.saturating_add(1);
                if !page.has_more || following <= next || following >= end {
                    break;
                }
                next = following;
            }
            Err(error) => {
                send(UiEvent::HistoryFailed { thread_id, error });
                return;
            }
        }
    }
    send(UiEvent::History {
        thread_id,
        events,
        from_seq,
    });
}

/// 把 Provider 列表转成可直接显示的行（id + 版本）。
pub fn provider_rows(providers: &[ProviderInfo]) -> Vec<(String, String)> {
    providers
        .iter()
        .map(|provider| {
            (
                provider.id.clone(),
                provider.version.clone().unwrap_or_else(|| "-".into()),
            )
        })
        .collect()
}

/// 订阅参数：从游标之后开始。
pub fn subscribe_params(cursor: Option<u64>) -> EventsSubscribeParams {
    EventsSubscribeParams { after_host_seq: cursor }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{MockBackend, MockOptions, MockScript};
    use regia_protocol::methods::{ThreadCreateParams, ThreadInfo, ThreadStatus};
    use regia_protocol::{Event, EventEnvelope, EventPayload, TurnId};

    #[test]
    fn targeted_cancel_upgrade_error_reaches_banner_text() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _commands) = AppState::new(backend);
        let command = UiCommand::CancelTurn {
            command_id: CommandId::new(),
            thread_id: ThreadId::new(),
            expected_turn_id: TurnId::new(),
        };
        assert!(state.dispatch_command(command.clone()));
        let error = ProtocolError::new(regia_protocol::ErrorKind::Unsupported)
            .param("reason", "targeted_cancel_requires_daemon_upgrade");
        state.apply_ui_event(UiEvent::CommandFailed {
            command,
            error: CommandError::from(error),
        });
        let text = state.error_text().unwrap();
        assert!(
            text.contains("daemon") && (text.contains("Restart") || text.contains("重启")),
            "{text}"
        );
    }

    #[test]
    fn visible_ranges_require_coverage_in_one_frame() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let first = start + Duration::from_millis(1);
        let second = start + Duration::from_millis(2);
        let later = start + Duration::from_millis(4);
        let fragments = [(0, 5, first), (5, 10, second), (20, 25, second), (25, 30, later)];
        assert_eq!(
            frame_coverage(&[2..10, 20..25], &fragments, start, second),
            Some(second)
        );
        assert_eq!(frame_coverage(&[2..10, 20..30], &fragments, start, second), None);
        assert_eq!(frame_coverage(&[2..10, 20..30], &fragments, start, later), Some(later));
        assert_eq!(frame_coverage(&[], &fragments, start, later), None);
        assert_eq!(
            frame_coverage(std::slice::from_ref(&(10..20)), &fragments, start, later),
            None
        );
    }

    #[test]
    fn abandoned_uncertain_create_allows_another_create() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let create = || UiCommand::CreateThread {
            command_id: CommandId::new(),
            provider: "fake".into(),
            cwd: "/tmp".into(),
            title: None,
            model: None,
            effort: None,
            permission_mode: None,
        };
        let first = create();
        assert!(state.dispatch_command(first.clone()));
        commands.try_recv().unwrap();
        state.apply_ui_event(UiEvent::CommandFailed {
            command: first,
            error: CommandError::Disconnected,
        });
        assert!(state.has_retryable_create());
        assert!(state.abandon_create());
        assert!(state.dispatch_command(create()));
    }

    #[test]
    fn long_delta_confirms_only_after_all_prepainted_blocks_are_parsed() {
        use std::time::{Duration, Instant};
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let now = Instant::now();
        let text = format!("```rust\n{}```", "let a = 1;\n".repeat(2_000));
        let end = text.len();
        state.track_pending_render(RowId(1), now, Some(end), 0);
        let middle = end / 2;
        state.mark_block_prepaint(RowId(1), now + Duration::from_millis(1), middle, end, Some(middle));
        state.record_presented_frame(now, now + Duration::from_millis(2), now + Duration::from_millis(3));
        assert_eq!(state.pending_renders.len(), 1);
        state.mark_block_prepaint(RowId(1), now + Duration::from_millis(4), middle, end, Some(end));
        state.record_presented_frame(
            now + Duration::from_millis(3),
            now + Duration::from_millis(5),
            now + Duration::from_millis(6),
        );
        assert!(state.pending_renders.is_empty());
        assert_eq!(state.presented_latency.len(), 1);
        assert_eq!(state.invisible_samples, 0);
    }

    #[test]
    fn unparsed_prepainted_block_prevents_confirmation() {
        use std::time::{Duration, Instant};
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let now = Instant::now();
        state.track_pending_render(RowId(1), now, Some(12), 0);
        state.mark_block_prepaint(RowId(1), now + Duration::from_millis(1), 0, 6, Some(6));
        state.mark_block_prepaint(RowId(1), now + Duration::from_millis(1), 6, 12, Some(8));
        state.record_presented_frame(now, now + Duration::from_millis(2), now + Duration::from_millis(3));
        assert_eq!(state.pending_renders.len(), 1);
        assert!(state.presented_latency.is_empty());
    }

    #[test]
    fn scrolled_away_unseen_delta_is_counted_once_as_invisible() {
        use std::time::{Duration, Instant};
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        state.view.select(Some(thread_id));
        let now = Instant::now();
        state.apply_notification_received(
            Notification::Event(Box::new(envelope(
                1,
                thread_id,
                1,
                Some(TurnId::new()),
                EventPayload::TextDelta {
                    text: format!("```rust\n{}```", "let a = 1;\n".repeat(2_000)),
                },
            ))),
            now,
        );
        assert_eq!(state.pending_renders.len(), 1);
        let row_id = state.pending_renders[0].row_id;
        state.expire_invisible(now + Duration::from_secs(3), false);
        assert_eq!(state.pending_renders.len(), 1);
        state.expire_invisible(now + Duration::from_secs(3), true);
        state.expire_invisible(now + Duration::from_secs(4), true);
        assert_eq!(state.invisible_samples, 1);
        assert!(state.pending_renders.is_empty());
        assert!(state.presented_latency.is_empty());
        state.track_pending_render(row_id, now, Some(usize::MAX), usize::MAX);
        state.expire_invisible(now + Duration::from_secs(5), true);
        assert_eq!(state.invisible_samples, 1);
        assert_eq!(state.pending_renders.len(), 1);
    }

    #[test]
    fn uncertain_commands_retry_with_original_ids_and_parameters() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let request_id = PermissionRequestId::new();
        for command in [
            UiCommand::CreateThread {
                command_id: CommandId::new(),
                provider: "fake".into(),
                cwd: "/tmp".into(),
                title: None,
                model: None,
                effort: None,
                permission_mode: None,
            },
            UiCommand::CancelTurn {
                command_id: CommandId::new(),
                thread_id,
                expected_turn_id: TurnId::new(),
            },
            UiCommand::RespondPermission {
                command_id: CommandId::new(),
                request_id,
                decision: PermissionDecision::Deny,
            },
        ] {
            let id = command.command_id().unwrap();
            assert!(state.dispatch_command(command.clone()));
            assert_eq!(commands.try_recv().unwrap(), command);
            state.apply_ui_event(UiEvent::CommandFailed {
                command: command.clone(),
                error: CommandError::Disconnected,
            });
            assert!(state.has_retryable_command());
            if matches!(command, UiCommand::CreateThread { .. }) {
                assert!(!state.dispatch_command(UiCommand::CreateThread {
                    command_id: CommandId::new(),
                    provider: "fake".into(),
                    cwd: "/tmp".into(),
                    title: None,
                    model: None,
                    effort: None,
                    permission_mode: None,
                }));
            }
            assert_eq!(state.retry_command().unwrap(), command);
            assert_eq!(commands.try_recv().unwrap(), command);
            state.apply_ui_event(UiEvent::CommandCompleted { command_id: id });
        }
    }

    #[test]
    fn turn_end_clears_uncertain_permission_command() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _commands) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        let request_id = PermissionRequestId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "codex")]));
        state.apply_notification(Notification::Event(Box::new(envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::PermissionRequest {
                request_id,
                tool: "tool".into(),
                input: serde_json::json!({}),
            },
        ))));
        let command = UiCommand::RespondPermission {
            command_id: CommandId::new(),
            request_id,
            decision: PermissionDecision::Allow,
        };
        assert!(state.dispatch_command(command.clone()));
        state.apply_ui_event(UiEvent::CommandFailed {
            command: command.clone(),
            error: CommandError::Disconnected,
        });
        assert!(state.has_retryable_command());
        state.apply_notification(Notification::Event(Box::new(envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TurnEnd {
                outcome: regia_protocol::event::TurnOutcome::Interrupted,
                reason: None,
            },
        ))));
        assert!(!state.has_retryable_command());
        state.apply_ui_event(UiEvent::CommandFailed {
            command,
            error: CommandError::Disconnected,
        });
        assert!(
            !state.has_retryable_command(),
            "late failure must not resurrect the expired request"
        );
    }

    #[test]
    fn unknown_command_error_displays_original_kind() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _commands) = AppState::new(backend);
        state.set_language(Language::ZhCn);
        let error = CommandError::from_wire(serde_json::json!({"kind": "future_failure"})).unwrap();
        let command = UiCommand::CancelTurn {
            command_id: CommandId::new(),
            thread_id: ThreadId::new(),
            expected_turn_id: TurnId::new(),
        };
        assert!(state.dispatch_command(command.clone()));
        state.apply_ui_event(UiEvent::CommandFailed { command, error });
        assert_eq!(state.error_text().unwrap(), "未知错误（future_failure）");
    }

    #[test]
    fn initial_subscription_cursor_survives_lag_before_first_event() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        state.apply_ui_event(UiEvent::Subscribed {
            after_host_seq: 42,
            replayed: 0,
        });
        state.apply_notification(Notification::Lagged { missed: 1 });
        assert!(matches!(
            commands.try_recv(),
            Ok(UiCommand::Resubscribe {
                after_host_seq: Some(42)
            })
        ));
    }

    #[test]
    fn history_loads_recent_page_then_earlier_pages() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let id = ThreadId::new();
        let mut thread = info(id, "codex");
        thread.last_thread_seq = 1200;
        state.apply_ui_event(UiEvent::Threads(vec![thread]));
        for expected in [701, 201, 1] {
            assert!(
                matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { thread_id, from_seq }) if thread_id == id && from_seq == expected)
            );
            state.apply_ui_event(UiEvent::History {
                thread_id: id,
                events: vec![],
                from_seq: expected,
            });
            state.request_history(id, true);
        }
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn failed_initial_history_is_retried_on_thread_refresh() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let id = ThreadId::new();
        let thread = info(id, "codex");
        state.apply_ui_event(UiEvent::Threads(vec![thread.clone()]));
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { thread_id, .. }) if thread_id == id));
        state.apply_ui_event(UiEvent::HistoryFailed {
            thread_id: id,
            error: ProtocolError::new(regia_protocol::ErrorKind::Internal),
        });
        state.apply_ui_event(UiEvent::Threads(vec![thread.clone()]));
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { thread_id, .. }) if thread_id == id));
        state.apply_ui_event(UiEvent::History {
            thread_id: id,
            events: vec![],
            from_seq: 1,
        });
        state.apply_ui_event(UiEvent::Threads(vec![thread]));
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn history_failure_after_reconnect_retries_inflight_request() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(id, "codex")]));
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { .. })));
        state.apply_notification(Notification::Connection(ConnectionState::Reconnecting));
        state.apply_notification(Notification::Connection(ConnectionState::Connected));
        while matches!(
            commands.try_recv(),
            Ok(UiCommand::RefreshThreads | UiCommand::RefreshProviders)
        ) {}
        state.apply_ui_event(UiEvent::HistoryFailed {
            thread_id: id,
            error: ProtocolError::new(regia_protocol::ErrorKind::Internal),
        });
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { thread_id, .. }) if thread_id == id));
    }

    #[test]
    fn notice_renders_in_current_language() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        state.set_language(Language::En);
        state.apply_ui_event(UiEvent::TurnCancelled { cancelled: false });
        let en = state.notice_text().unwrap();
        state.set_language(Language::ZhCn);
        let zh = state.notice_text().unwrap();
        assert_ne!(en, zh);
        assert!(zh.contains("回合"));
    }

    fn info(thread_id: ThreadId, provider: &str) -> ThreadInfo {
        ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id,
            provider: provider.into(),
            cwd: "/tmp/project".into(),
            title: None,
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: 0,
            last_activity_ms: 0,
            last_thread_seq: 0,
        }
    }

    fn envelope(
        host_seq: u64,
        thread_id: ThreadId,
        thread_seq: u64,
        turn_id: Option<TurnId>,
        payload: EventPayload,
    ) -> EventEnvelope {
        EventEnvelope {
            host_seq,
            thread_id,
            thread_seq,
            turn_id,
            ts_ms: 0,
            event: Event::from(payload),
        }
    }

    #[test]
    fn language_switch_updates_copy_without_losing_state() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        // 首启语言跟随系统 locale，测试里固定为 en 以便断言。
        state.set_language(Language::En);
        let thread_id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        assert_eq!(state.text("threads-new"), "New thread");
        assert!(state.set_language(Language::ZhCn));
        assert_eq!(state.text("threads-new"), "新建会话");
        assert_eq!(state.view.selected(), Some(thread_id));
    }

    #[test]
    fn visible_rows_record_latency() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        let thread_id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        let turn_id = TurnId::new();
        state.apply_notification(Notification::Event(Box::new(envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::TurnStarted,
        ))));
        state.apply_notification(Notification::Event(Box::new(envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta { text: "hello".into() },
        ))));
        let pending = state.pending_renders.first().map(|p| p.row_id);
        assert!(pending.is_some());
        if let Some(row_id) = pending {
            state.mark_rendered(row_id, std::time::Instant::now());
        }
        assert_eq!(state.pending_renders.len(), 0);
        assert_eq!(state.view.latency().len(), 1);
    }

    #[test]
    fn streaming_appends_record_each_event_on_prepaint() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        let thread_id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        let turn_id = TurnId::new();
        // 同一行的连续增量分别采样。
        for host_seq in 1..=5u64 {
            state.apply_notification(Notification::Event(Box::new(envelope(
                host_seq,
                thread_id,
                host_seq,
                Some(turn_id),
                EventPayload::TextDelta {
                    text: format!("chunk {host_seq} "),
                },
            ))));
        }
        assert_eq!(state.pending_renders.len(), 5, "each chunk has a pending sample");
        let row_id = state.pending_renders[0].row_id;
        state.mark_rendered(row_id, std::time::Instant::now());
        assert!(state.pending_renders.is_empty());
        assert_eq!(state.view.latency().len(), 5);
    }

    #[test]
    fn truncated_text_delta_retains_a_pending_sample() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        let mut event = envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::TextDelta { text: "partial".into() },
        );
        event.event.truncated = Some(true);
        state.apply_notification(Notification::Event(Box::new(event)));
        assert_eq!(state.pending_renders.len(), 1);
        assert_eq!(state.pending_renders[0].text_seq, Some(1));
        assert_eq!(state.pending_renders[0].text_end, Some(7));
        assert!(
            state.row_change.is_none(),
            "truncation still requires full UI synchronization"
        );
    }

    #[test]
    fn recovery_history_preserves_truncated_text_and_notice_ids() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        state.view.select(Some(thread_id));
        let earlier = envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::TextDelta { text: "before ".into() },
        );
        let mut partial = envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta { text: "partial".into() },
        );
        partial.event.truncated = Some(true);
        state.apply_ui_event(UiEvent::History {
            thread_id,
            events: vec![partial],
            from_seq: 2,
        });
        let ids: Vec<_> = state
            .view
            .thread(thread_id)
            .unwrap()
            .rows()
            .iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        state.apply_notification(Notification::Recovered(1));
        state.apply_ui_event(UiEvent::History {
            thread_id,
            events: vec![earlier],
            from_seq: 1,
        });
        let rows = state.view.thread(thread_id).unwrap().rows();
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), ids);
        assert!(matches!(&rows[0].kind, crate::model::RowKind::AssistantText { text } if text == "before partial"));
        assert!(matches!(rows[1].kind, crate::model::RowKind::Truncated { .. }));
    }

    #[test]
    fn presentation_samples_wait_for_matching_draw() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let received = std::time::Instant::now();
        let painted = received + std::time::Duration::from_millis(5);
        state.pending_renders.push(PendingRender {
            row_id: RowId(1),
            received,
            text_end: None,
            text_start: 0,
            fragments: Vec::new(),
            blocks: Vec::new(),
            last_block_prepaint: None,
            text_seq: None,
        });
        state.pending_renders.push(PendingRender {
            row_id: RowId(1),
            received,
            text_end: None,
            text_start: 0,
            fragments: Vec::new(),
            blocks: Vec::new(),
            last_block_prepaint: None,
            text_seq: None,
        });
        state.mark_rendered(RowId(1), painted);
        state.record_presented_frame(
            received,
            received + std::time::Duration::from_millis(4),
            received + std::time::Duration::from_millis(6),
        );
        assert!(state.presented_latency.is_empty());
        state.record_presented_frame(
            received + std::time::Duration::from_millis(4),
            received + std::time::Duration::from_millis(8),
            received + std::time::Duration::from_millis(12),
        );
        assert_eq!(state.presented_latency.len(), 2);
        assert_eq!(state.presented_latency.p95(), Some(12.0));
    }

    #[test]
    fn burst_preserves_each_receive_time_until_presented() {
        use std::time::{Duration, Instant};

        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        state.presented_latency = crate::model::LatencyTracker::with_capacity(2_000);
        let start = Instant::now();
        for offset in 0..2_000 {
            state.track_pending_render(
                RowId(1),
                start + Duration::from_millis(offset),
                Some(offset as usize + 1),
                offset as usize,
            );
        }
        let draw_start = start + Duration::from_millis(2_000);
        let painted = draw_start + Duration::from_millis(1);
        state.mark_rendered_through(RowId(1), painted, Some(2_000));
        assert!(state.presented_latency.is_empty());
        state.record_presented_frame(draw_start, painted, painted + Duration::from_millis(1));
        assert_eq!(state.presented_latency.len(), 2_000);
        assert!((state.presented_latency.p95().unwrap() - 1_902.0).abs() < 0.001);
        assert!((state.presented_latency.p99().unwrap() - 1_982.0).abs() < 0.001);
    }

    #[test]
    fn pending_text_waits_for_its_parsed_prefix() {
        use std::time::{Duration, Instant};

        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let start = Instant::now();
        state.track_pending_render(RowId(1), start, Some(3), 0);
        state.track_pending_render(RowId(1), start + Duration::from_millis(1), Some(6), 3);
        let first = start + Duration::from_millis(5);
        state.mark_rendered_through(RowId(1), first, Some(3));
        state.record_presented_frame(start, first, first + Duration::from_millis(1));
        assert_eq!(state.presented_latency.len(), 1);
        assert_eq!(state.pending_renders.len(), 1);
        let second = start + Duration::from_millis(10);
        state.mark_rendered_through(RowId(1), second, Some(6));
        state.record_presented_frame(
            first + Duration::from_millis(1),
            second,
            second + Duration::from_millis(1),
        );
        assert!(state.pending_renders.is_empty());
        assert_eq!(state.presented_latency.len(), 2);
        assert_eq!(state.presented_latency.p95(), Some(10.0));
    }

    #[test]
    fn a_partial_block_never_confirms_a_cross_block_delta() {
        use std::time::{Duration, Instant};
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let now = Instant::now();
        state.track_pending_render(RowId(1), now, Some(12), 4);
        state.mark_rendered_range(RowId(1), now + Duration::from_millis(1), 8, Some(12));
        assert_eq!(state.pending_renders.len(), 1);
        assert!(state.view.latency().is_empty());
    }

    #[test]
    fn cross_block_delta_requires_all_parts_in_one_frame() {
        use std::time::{Duration, Instant};
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let now = Instant::now();
        state.track_pending_render(RowId(1), now, Some(12), 4);
        state.mark_rendered_range(RowId(1), now + Duration::from_millis(1), 0, Some(8));
        state.record_presented_frame(now, now + Duration::from_millis(2), now + Duration::from_millis(3));
        state.mark_rendered_range(RowId(1), now + Duration::from_millis(4), 8, Some(12));
        state.record_presented_frame(
            now + Duration::from_millis(3),
            now + Duration::from_millis(5),
            now + Duration::from_millis(6),
        );
        assert_eq!(state.pending_renders.len(), 1);
        state.mark_rendered_range(RowId(1), now + Duration::from_millis(7), 0, Some(8));
        state.mark_rendered_range(RowId(1), now + Duration::from_millis(8), 8, Some(12));
        state.record_presented_frame(
            now + Duration::from_millis(6),
            now + Duration::from_millis(9),
            now + Duration::from_millis(10),
        );
        assert!(state.pending_renders.is_empty());
        assert_eq!(state.presented_latency.len(), 1);
        assert_eq!(state.presented_latency.p95(), Some(10.0));
    }

    #[test]
    fn historical_prefix_rebases_pending_sample() {
        use std::time::{Duration, Instant};
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        let now = Instant::now();
        state.apply_notification_received(
            Notification::Event(Box::new(envelope(
                2,
                thread_id,
                2,
                Some(turn_id),
                EventPayload::TextDelta { text: "tail".into() },
            ))),
            now,
        );
        let row_id = state.pending_renders[0].row_id;
        state.apply_ui_event(UiEvent::History {
            thread_id,
            from_seq: 1,
            events: vec![envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::TextDelta { text: "prefix ".into() },
            )],
        });
        assert_eq!(state.pending_renders[0].text_start, 7);
        assert_eq!(state.pending_renders[0].text_end, Some(11));
        state.mark_rendered_range(row_id, now + Duration::from_millis(1), 0, Some(7));
        assert_eq!(state.pending_renders.len(), 1);
        state.mark_rendered_range(row_id, now + Duration::from_millis(2), 0, Some(11));
        assert!(state.pending_renders.is_empty());
    }

    #[test]
    fn history_split_relocates_each_pending_text_event() {
        use std::time::Instant;
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        let now = Instant::now();
        state.apply_notification_received(
            Notification::Event(Box::new(envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::TextDelta { text: "aa".into() },
            ))),
            now,
        );
        state.apply_notification_received(
            Notification::Event(Box::new(envelope(
                2,
                thread_id,
                3,
                Some(turn_id),
                EventPayload::TextDelta { text: "cc".into() },
            ))),
            now,
        );
        assert_eq!(state.pending_renders[0].row_id, state.pending_renders[1].row_id);
        state.apply_ui_event(UiEvent::History {
            thread_id,
            from_seq: 2,
            events: vec![envelope(
                3,
                thread_id,
                2,
                Some(turn_id),
                EventPayload::UserMessage { text: "middle".into() },
            )],
        });
        assert_ne!(state.pending_renders[0].row_id, state.pending_renders[1].row_id);
        assert_eq!(
            (state.pending_renders[0].text_start, state.pending_renders[0].text_end),
            (0, Some(2))
        );
        assert_eq!(
            (state.pending_renders[1].text_start, state.pending_renders[1].text_end),
            (0, Some(2))
        );
        let thread = state.view.thread(thread_id).unwrap();
        assert!(
            matches!(&thread.row_at(thread.row_index(state.pending_renders[1].row_id).unwrap()).unwrap().kind,
            crate::model::RowKind::AssistantText { text } if text == "cc")
        );
    }

    #[test]
    fn history_terminal_event_does_not_confirm_a_later_ignored_delta() {
        use std::time::Instant;
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        let now = Instant::now();
        state.apply_notification_received(
            Notification::Event(Box::new(envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::TextDelta { text: "aa".into() },
            ))),
            now,
        );
        state.apply_notification_received(
            Notification::Event(Box::new(envelope(
                2,
                thread_id,
                3,
                Some(turn_id),
                EventPayload::TextDelta { text: "cc".into() },
            ))),
            now,
        );
        state.apply_ui_event(UiEvent::History {
            thread_id,
            from_seq: 2,
            events: vec![envelope(
                3,
                thread_id,
                2,
                Some(turn_id),
                EventPayload::TurnEnd {
                    outcome: regia_protocol::event::TurnOutcome::Completed,
                    reason: None,
                },
            )],
        });
        assert_eq!(state.pending_renders[1].text_seq, Some(3));
        assert_eq!(state.pending_renders[1].text_end, Some(usize::MAX));
    }

    #[test]
    fn workspace_state_tracks_thread_association() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let workspace_id = regia_protocol::ids::WorkspaceId::new();
        let thread_id = ThreadId::new();
        let mut thread = info(thread_id, "claude_code");
        thread.workspace_id = Some(workspace_id);
        state.apply_ui_event(UiEvent::Threads(vec![thread]));
        state.apply_ui_event(UiEvent::Workspaces(vec![regia_protocol::methods::WorkspaceInfo {
            workspace_id,
            name: "Project".into(),
            path: "/project".into(),
            created_ms: 1,
        }]));
        assert_eq!(state.selected_thread().unwrap().info.workspace_id, Some(workspace_id));
        assert_eq!(state.workspaces[0].name, "Project");
    }

    #[test]
    fn background_thread_events_do_not_create_render_samples() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let selected = ThreadId::new();
        let background = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![
            info(selected, "claude_code"),
            info(background, "claude_code"),
        ]));
        let background = if state.view.selected() == Some(background) {
            selected
        } else {
            background
        };
        state.apply_notification(Notification::Event(Box::new(envelope(
            1,
            background,
            1,
            Some(TurnId::new()),
            EventPayload::UserMessage {
                text: "background".into(),
            },
        ))));
        assert!(state.pending_renders.is_empty());
        assert_eq!(state.view.thread(background).unwrap().rows().len(), 1);
    }

    #[test]
    fn pending_renders_never_grow_past_the_limit() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        let thread_id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        // 每个事件一个独立回合、一行；远超上限也不会无限增长。
        let total = PENDING_RENDER_LIMIT as u64 + 100;
        for host_seq in 1..=total {
            state.apply_notification(Notification::Event(Box::new(envelope(
                host_seq,
                thread_id,
                host_seq,
                Some(TurnId::new()),
                EventPayload::UserMessage {
                    text: format!("message {host_seq}"),
                },
            ))));
        }
        assert_eq!(
            state.view.thread(thread_id).map(|thread| thread.rows().len()),
            Some(total as usize),
            "every user message becomes its own row"
        );
        assert_eq!(state.pending_renders.len(), PENDING_RENDER_LIMIT);
    }

    #[test]
    fn a_successful_action_clears_the_stale_error() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        state.set_language(Language::En);
        state.apply_ui_event(UiEvent::ActionFailed {
            hint: "refresh_threads",
            error: ProtocolError::new(regia_protocol::ErrorKind::ShuttingDown),
        });
        assert!(state.error_text().is_some(), "failure is recorded");
        state.apply_ui_event(UiEvent::Threads(Vec::new()));
        assert!(
            state.error_text().is_none(),
            "a later success must not leave a stale error banner"
        );
    }

    #[test]
    fn initial_subscription_retries_history_failed_before_recovery_after_online() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(id, "fake")]));
        state.apply_ui_event(UiEvent::Providers(vec![]));
        state.view.select(Some(id));
        state.request_history(id, false);
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { .. })));
        state.apply_ui_event(UiEvent::HistoryFailed {
            thread_id: id,
            error: ProtocolError::new(regia_protocol::ErrorKind::Internal),
        });
        state.apply_notification(Notification::Recovered(1));
        assert!(commands.try_recv().is_err());
        state.apply_notification(Notification::ConnectionStatus(ConnectionState::Connected));
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { thread_id, .. }) if thread_id == id));
    }

    #[test]
    fn initial_subscription_skips_successful_startup_metadata_and_retries_failed_history() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let thread = info(thread_id, "fake");
        state.apply_ui_event(UiEvent::Threads(vec![thread.clone()]));
        state.apply_ui_event(UiEvent::Providers(vec![]));
        state.view.select(Some(thread_id));
        state.request_history(thread_id, false);
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { .. })));
        state.apply_notification(Notification::Recovered(1));
        state.apply_notification(Notification::ConnectionStatus(ConnectionState::Connected));
        assert!(commands.try_recv().is_err(), "successful startup reads must not repeat");
        state.apply_ui_event(UiEvent::HistoryFailed {
            thread_id,
            error: ProtocolError::new(regia_protocol::ErrorKind::Internal),
        });
        assert!(matches!(commands.try_recv(), Ok(UiCommand::LoadHistory { thread_id: id, .. }) if id == thread_id));
    }

    #[test]
    fn recovered_generation_refreshes_once_even_when_watch_coalesces() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        state.apply_notification(Notification::ConnectionStatus(ConnectionState::Connected));
        // The intermediate disconnected state can be lost by the watch consumer.
        state.apply_notification(Notification::ConnectionStatus(ConnectionState::Connected));
        assert!(state.apply_notification(Notification::Recovered(2)));
        assert!(matches!(commands.try_recv(), Ok(UiCommand::RefreshThreads)));
        assert!(matches!(commands.try_recv(), Ok(UiCommand::RefreshProviders)));
        assert!(!state.apply_notification(Notification::Recovered(2)));
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn incompatible_daemon_has_specific_status() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        state.apply_notification(Notification::Connection(ConnectionState::Offline {
            reason: Some("protocol_incompatible".into()),
        }));
        assert_eq!(state.connection_key(), "error-protocol_incompatible");
    }

    #[test]
    fn reconnect_refreshes_metadata_without_resubscribing() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let thread_id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        state.apply_notification(Notification::Event(Box::new(envelope(
            7,
            thread_id,
            1,
            None,
            EventPayload::TurnStarted,
        ))));
        state.apply_notification(Notification::Connection(ConnectionState::Offline { reason: None }));
        state.apply_notification(Notification::Connection(ConnectionState::Reconnecting));
        state.apply_notification(Notification::Connection(ConnectionState::Connected));
        let mut refreshed = false;
        while let Ok(command) = commands.try_recv() {
            assert!(!matches!(command, UiCommand::Resubscribe { .. }));
            refreshed |= matches!(command, UiCommand::RefreshThreads);
        }
        assert!(refreshed, "offline -> connected refreshes metadata");
    }

    #[test]
    fn already_decided_clears_pending_card() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        let thread_id = ThreadId::new();
        state.apply_ui_event(UiEvent::Threads(vec![info(thread_id, "claude_code")]));
        let request_id = PermissionRequestId::new();
        state.apply_notification(Notification::Event(Box::new(envelope(
            1,
            thread_id,
            1,
            Some(TurnId::new()),
            EventPayload::PermissionRequest {
                request_id,
                tool: "Bash".into(),
                input: serde_json::json!({"command": "ls"}),
            },
        ))));
        assert!(
            state
                .view
                .mark_permission_pending(request_id, PermissionDecision::Allow)
        );
        state.apply_ui_event(UiEvent::PermissionRejected { request_id });
        let pending = state.view.thread(thread_id).and_then(|thread| {
            thread.rows.iter().find_map(|row| match &row.kind {
                crate::model::RowKind::Permission { pending, .. } => Some(*pending),
                _ => None,
            })
        });
        assert_eq!(pending, Some(None), "pending must be cleared after rejection");
    }

    #[test]
    fn create_thread_selects_and_loads_history() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, mut commands) = AppState::new(backend);
        let thread_id = ThreadId::new();
        assert!(state.apply_ui_event(UiEvent::ThreadCreated(info(thread_id, "codex"))));
        assert_eq!(state.view.selected(), Some(thread_id));
        assert!(state.view.thread(thread_id).is_some());
        assert!(matches!(
            commands.try_recv(),
            Ok(UiCommand::LoadHistory { thread_id: id, .. }) if id == thread_id
        ));
    }

    #[test]
    fn permission_mode_is_preserved_in_thread_state() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let mut thread = info(thread_id, "codex");
        thread.permission_mode = Some("read-only".into());
        state.apply_ui_event(UiEvent::ThreadCreated(thread.clone()));
        assert_eq!(
            state.permission_modes.get(&thread_id).and_then(Option::as_deref),
            Some("read-only")
        );
        state.permission_modes.insert(thread_id, Some("ask".into()));
        state.apply_ui_event(UiEvent::Threads(vec![thread]));
        assert_eq!(
            state.permission_modes.get(&thread_id).and_then(Option::as_deref),
            Some("ask")
        );
    }

    #[test]
    fn subscribe_params_carry_cursor() {
        assert_eq!(subscribe_params(None).after_host_seq, None);
        assert_eq!(subscribe_params(Some(42)).after_host_seq, Some(42));
    }

    #[test]
    fn provider_rows_show_version() {
        let providers = vec![ProviderInfo {
            permission_modes: Vec::new(),
            models: Vec::new(),
            id: "claude_code".into(),
            available: true,
            version: Some("2.1.335".into()),
            capabilities: vec![],
            unavailable_reason: None,
        }];
        assert_eq!(
            provider_rows(&providers),
            vec![("claude_code".to_string(), "2.1.335".to_string())]
        );
    }

    #[test]
    fn handshake_sets_connected() {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        state.apply_ui_event(UiEvent::Handshake(HelloResult {
            protocol: regia_protocol::ProtocolVersion::CURRENT,
            daemon_version: "test".into(),
            host_id: regia_protocol::HostId::new(),
            capabilities: vec![],
        }));
        assert!(state.connection().is_online());
        assert_eq!(state.connection_key(), "status-connected");
    }

    #[test]
    fn mock_backend_round_trip_through_state() {
        use crate::backend::Backend;
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let created = backend
                .create_thread(ThreadCreateParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    provider: "claude_code".into(),
                    cwd: "/tmp".into(),
                    title: Some("t".into()),
                })
                .await
                .expect("create");
            state.apply_ui_event(UiEvent::ThreadCreated(created.thread.clone()));
        });
        assert_eq!(state.view.threads().len(), 1);
    }

    #[test]
    fn driver_consumes_events_while_rpc_is_blocked() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let backend = Arc::new(MockBackend::spawn(MockOptions {
                script: MockScript::LongOutput,
                chunk_interval: std::time::Duration::from_secs(2),
                seeded_threads: 0,
                disconnect_for: std::time::Duration::from_secs(1),
                permission_timeout: std::time::Duration::from_secs(5),
            }));
            let thread = backend
                .create_thread(ThreadCreateParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    provider: "codex".into(),
                    cwd: "/tmp".into(),
                    title: None,
                })
                .await
                .unwrap()
                .thread;
            let notifications = backend.ordered_notifications();
            let connection = backend.connection();
            let (commands_tx, commands_rx) = mpsc::unbounded_channel();
            let (events_tx, mut events_rx) = mpsc::unbounded_channel();
            let back: Arc<dyn Backend> = backend.clone();
            let driver = tokio::spawn(run_driver(back, commands_rx, notifications, connection, events_tx));
            loop {
                if matches!(events_rx.recv().await, Some(UiEvent::Providers(_))) {
                    break;
                }
            }
            let turn = backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    thread_id: thread.thread_id,
                    text: "hello".into(),
                })
                .await
                .unwrap();
            loop {
                if let Some(UiEvent::ReceivedNotification {
                    notification: Notification::Event(event),
                    ..
                }) = events_rx.recv().await
                    && matches!(event.event.payload, EventPayload::TurnStarted)
                {
                    break;
                }
            }
            commands_tx.send(UiCommand::SimulateDisconnect).unwrap();
            commands_tx.send(UiCommand::RefreshThreads).unwrap();
            let interrupted = tokio::time::timeout(std::time::Duration::from_millis(500), async {
                loop {
                    if let Some(UiEvent::ReceivedNotification {
                        notification: Notification::Event(event),
                        ..
                    }) = events_rx.recv().await
                        && matches!(
                            event.event.payload,
                            EventPayload::TurnEnd {
                                outcome: regia_protocol::event::TurnOutcome::Interrupted,
                                ..
                            }
                        )
                    {
                        break event.turn_id;
                    }
                }
            })
            .await
            .expect("event must arrive while refresh RPC waits");
            assert_eq!(interrupted, Some(turn.turn_id));
            drop(commands_tx);
            driver.abort();
        });
    }
}
