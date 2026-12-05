//! 与 GPUI 渲染解耦的视图模型：把协议事件应用到可渲染的行列表。
//!
//! 这里只有纯逻辑（不依赖 GPUI、不做 IO），因此可以在普通单元测试里验证
//! 事件流、游标补发、TurnEnd 唯一性与权限卡片决议同步。

use std::collections::{BTreeMap, HashMap, HashSet};

use regia_protocol::event::{EventPayload, FileChangeKind, PermissionDecision, ToolStatus, TurnOutcome};
use regia_protocol::methods::{ThreadInfo, ThreadStatus};
use regia_protocol::{EventEnvelope, PermissionRequestId, ThreadId, TurnId};
use serde_json::{Map, Value};

use crate::backend::ConnectionState;
use crate::markdown_blocks::MarkdownBlocks;

/// 视图模型内稳定的行标识，渲染层用它作为 `ElementId` 与延迟测量的键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowId(pub u64);

#[derive(Debug, Clone, PartialEq)]
pub enum RowKind {
    UserMessage {
        text: String,
    },
    /// 一个回合内的助手文本，流式追加到同一行。
    AssistantText {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        call_id: String,
        tool: String,
        input: Value,
        status: ToolStatus,
        output: Option<String>,
    },
    Permission {
        request_id: PermissionRequestId,
        tool: String,
        input: Value,
        /// 已生效的决议；None 表示仍在等待。
        decision: Option<PermissionDecision>,
        /// 本客户端已发出、尚未收到结果的决议。
        pending: Option<PermissionDecision>,
        /// 决议来自其他客户端（与本地 pending 不一致或本地未回应）。
        resolved_elsewhere: bool,
        expired: bool,
    },
    FileChange {
        path: String,
        kind: FileChangeKind,
    },
    Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost_usd: Option<f64>,
    },
    TurnEnd {
        outcome: TurnOutcome,
        reason: Option<String>,
    },
    Error {
        code: String,
        detail: Option<String>,
    },
    /// 内容被截断，或客户端因事件过大而丢弃了内容。
    Truncated {
        original_bytes: Option<u64>,
        unavailable: bool,
    },
    /// 本端不认识的协议事件，原样保留类型名与 JSON。
    Unknown {
        type_name: String,
        raw: Map<String, Value>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RowEntry {
    pub id: RowId,
    pub turn_id: Option<TurnId>,
    pub kind: RowKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThreadPhase {
    #[default]
    Idle,
    Running,
    WaitingPermission,
    Interrupted,
    Failed,
}

impl ThreadPhase {
    pub fn from_status(status: ThreadStatus) -> Self {
        match status {
            ThreadStatus::Idle => ThreadPhase::Idle,
            ThreadStatus::Running => ThreadPhase::Running,
            ThreadStatus::WaitingPermission => ThreadPhase::WaitingPermission,
            ThreadStatus::Interrupted => ThreadPhase::Interrupted,
            ThreadStatus::Failed => ThreadPhase::Failed,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThreadView {
    pub info: ThreadInfo,
    pub rows: Vec<RowEntry>,
    pub phase: ThreadPhase,
    pub active_turn: Option<TurnId>,
    /// Thread 内已应用的最大 `thread_seq`。
    pub applied_thread_seq: u64,
    snapshot_seq: u64,
    /// 已结束的回合；每个回合只允许一条 TurnEnd。
    pub ended_turns: HashSet<TurnId>,
    /// 正在等待决议的权限请求。
    pub pending_permissions: HashSet<PermissionRequestId>,
    events: BTreeMap<u64, EventEnvelope>,
    row_origins: HashMap<u64, RowId>,
    truncated_origins: HashMap<u64, RowId>,
    row_indices: HashMap<RowId, usize>,
    message_blocks: HashMap<RowId, MarkdownBlocks>,
    text_event_ranges: HashMap<u64, (RowId, usize, usize)>,
}

impl ThreadView {
    fn new(info: ThreadInfo) -> Self {
        Self {
            phase: ThreadPhase::from_status(info.status),
            active_turn: info.active_turn,
            applied_thread_seq: 0,
            snapshot_seq: info.last_thread_seq,
            ended_turns: HashSet::new(),
            pending_permissions: HashSet::new(),
            events: BTreeMap::new(),
            row_origins: HashMap::new(),
            truncated_origins: HashMap::new(),
            row_indices: HashMap::new(),
            message_blocks: HashMap::new(),
            text_event_ranges: HashMap::new(),
            info,
            rows: Vec::new(),
        }
    }

    pub fn rows(&self) -> &[RowEntry] {
        &self.rows
    }

    /// 行在列表中的下标（渲染层虚拟列表使用）。
    pub fn row_index(&self, id: RowId) -> Option<usize> {
        self.row_indices.get(&id).copied()
    }

    /// 行在内的时间线顺序；虚拟列表用它做测量键。
    pub fn row_at(&self, index: usize) -> Option<&RowEntry> {
        self.rows.get(index)
    }

    pub(crate) fn message_blocks(&self, id: RowId) -> Option<&MarkdownBlocks> {
        self.message_blocks.get(&id)
    }

    pub(crate) fn text_event_range(&self, sequence: u64) -> Option<(RowId, usize, usize)> {
        self.text_event_ranges.get(&sequence).copied()
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.phase, ThreadPhase::Running | ThreadPhase::WaitingPermission)
    }
}

/// 应用一条事件的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// 事件被应用；`change` 只在事件对应某一行时才有值
    /// （状态型事件如 `TurnStarted` 不产生行）。
    Applied { change: Option<RowChange> },
    /// `host_seq` 已应用过。
    Duplicate,
    /// 事件属于未知 Thread；游标已推进，需要刷新 Thread 列表。
    UnknownThread,
    /// `host_seq` 出现缺口：需要按 `expected` 之前的游标重新订阅。
    Gap { expected: u64 },
    /// 该 Thread 的 `thread_seq` 回退或重复。
    DuplicateThread,
    /// 回合已结束，后续事件被忽略（仍推进游标）。
    AfterTurnEnd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowChange {
    pub row_id: RowId,
    pub is_new_row: bool,
}

/// 视图模型之外的会话元数据（Provider、工作目录）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadMeta {
    pub provider: String,
    pub cwd: String,
}

#[derive(Debug, Clone, Default)]
pub struct ViewModel {
    threads: Vec<ThreadView>,
    selected: Option<ThreadId>,
    connection: ConnectionState,
    /// 已应用的最大 `host_seq`；重连补发从这里之后继续。
    cursor: Option<u64>,
    next_row_id: u64,
    generations: HashMap<ThreadId, u64>,
    latency: LatencyTracker,
    unknown_events: HashMap<ThreadId, Vec<EventEnvelope>>,
}

impl ViewModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn connection(&self) -> ConnectionState {
        self.connection.clone()
    }

    pub fn cursor(&self) -> Option<u64> {
        self.cursor
    }

    pub fn set_initial_cursor(&mut self, cursor: u64) {
        if self.cursor.is_none() {
            self.cursor = Some(cursor);
        }
    }

    pub fn threads(&self) -> &[ThreadView] {
        &self.threads
    }

    pub fn selected(&self) -> Option<ThreadId> {
        self.selected
    }

    pub fn select(&mut self, thread_id: Option<ThreadId>) -> bool {
        if self.threads.iter().any(|t| Some(t.info.thread_id) == thread_id) || thread_id.is_none() {
            self.selected = thread_id;
            true
        } else {
            false
        }
    }

    pub fn selected_thread(&self) -> Option<&ThreadView> {
        self.selected
            .and_then(|id| self.threads.iter().find(|t| t.info.thread_id == id))
    }

    pub fn thread(&self, thread_id: ThreadId) -> Option<&ThreadView> {
        self.threads.iter().find(|t| t.info.thread_id == thread_id)
    }

    /// 连接状态变化。返回重连后是否应重新订阅（进入 Connected 且此前非 Connected）。
    pub fn set_connection(&mut self, state: ConnectionState) -> bool {
        let was_connected = matches!(self.connection, ConnectionState::Connected);
        let now_connected = matches!(state, ConnectionState::Connected);
        self.connection = state;
        !was_connected && now_connected
    }

    pub fn set_threads(&mut self, infos: Vec<ThreadInfo>) {
        let mut existing: HashMap<ThreadId, ThreadView> = std::mem::take(&mut self.threads)
            .into_iter()
            .map(|t| (t.info.thread_id, t))
            .collect();
        let mut next = Vec::with_capacity(infos.len());
        for info in infos {
            let mut view = existing.remove(&info.thread_id).unwrap_or_else(|| {
                self.generations.insert(
                    info.thread_id,
                    self.generations.get(&info.thread_id).copied().unwrap_or(0),
                );
                ThreadView::new(info.clone())
            });
            if info.last_thread_seq >= view.applied_thread_seq {
                view.phase = ThreadPhase::from_status(info.status);
                view.active_turn = info.active_turn;
                view.snapshot_seq = info.last_thread_seq;
                view.info = info.clone();
            }
            next.push(view);
        }
        // 服务端已不存在的 Thread 被丢弃。
        self.threads = next;
        if let Some(selected) = self.selected
            && !self.threads.iter().any(|t| t.info.thread_id == selected)
        {
            self.selected = self.threads.first().map(|t| t.info.thread_id);
        }
        if self.selected.is_none() {
            self.selected = self.threads.first().map(|t| t.info.thread_id);
        }
        for index in 0..self.threads.len() {
            let thread_id = self.threads[index].info.thread_id;
            if let Some(events) = self.unknown_events.remove(&thread_id) {
                for event in events {
                    self.apply_recorded(index, &event);
                }
            }
        }
    }

    pub fn upsert_thread(&mut self, info: ThreadInfo) -> bool {
        if let Some(view) = self.threads.iter_mut().find(|t| t.info.thread_id == info.thread_id) {
            if info.last_thread_seq >= view.applied_thread_seq {
                view.info = info.clone();
                view.phase = ThreadPhase::from_status(info.status);
                view.active_turn = info.active_turn;
                view.snapshot_seq = info.last_thread_seq;
            }
            return false;
        }
        self.threads.push(ThreadView::new(info));
        let index = self.threads.len() - 1;
        let thread_id = self.threads[index].info.thread_id;
        if let Some(events) = self.unknown_events.remove(&thread_id) {
            for event in events {
                self.apply_recorded(index, &event);
            }
        }
        if self.selected.is_none() {
            self.selected = self.threads.first().map(|t| t.info.thread_id);
        }
        true
    }

    /// 应用一条实时事件。
    pub fn apply_event(&mut self, envelope: &EventEnvelope) -> ApplyOutcome {
        if let Some(cursor) = self.cursor {
            if envelope.host_seq <= cursor {
                return ApplyOutcome::Duplicate;
            }
            if envelope.host_seq != cursor + 1 {
                return ApplyOutcome::Gap { expected: cursor + 1 };
            }
        }

        let Some(index) = self.threads.iter().position(|t| t.info.thread_id == envelope.thread_id) else {
            self.unknown_events
                .entry(envelope.thread_id)
                .or_default()
                .push(envelope.clone());
            self.cursor = Some(envelope.host_seq);
            return ApplyOutcome::UnknownThread;
        };

        let outcome = if envelope.thread_seq <= self.threads[index].applied_thread_seq
            && !self.threads[index].events.contains_key(&envelope.thread_seq)
        {
            self.apply_history(envelope.thread_id, std::slice::from_ref(envelope));
            ApplyOutcome::Applied { change: None }
        } else {
            self.apply_recorded(index, envelope)
        };
        // 即使事件被忽略，游标也必须推进：daemon 的序号不会回退。
        self.cursor = Some(envelope.host_seq);
        outcome
    }

    /// 应用历史分页：不移动实时游标，按 Thread 内序号去重。
    pub fn apply_history(&mut self, thread_id: ThreadId, events: &[EventEnvelope]) -> usize {
        let Some(index) = self.threads.iter().position(|t| t.info.thread_id == thread_id) else {
            return 0;
        };
        let mut applied = 0;
        for envelope in events {
            if envelope.thread_id != thread_id {
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.threads[index].events.entry(envelope.thread_seq)
            {
                entry.insert(envelope.clone());
                applied += 1;
            }
        }
        if applied == 0 {
            return 0;
        }
        let view = &mut self.threads[index];
        let saved_origins = std::mem::take(&mut view.row_origins);
        let saved_truncated_origins = std::mem::take(&mut view.truncated_origins);
        let saved_blocks = view.message_blocks.clone();
        let pending: HashMap<_, _> = view
            .rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Permission {
                    request_id,
                    pending: Some(decision),
                    ..
                } => Some((*request_id, *decision)),
                _ => None,
            })
            .collect();
        view.snapshot_seq = view.snapshot_seq.max(view.applied_thread_seq);
        view.applied_thread_seq = 0;
        view.rows.clear();
        view.row_indices.clear();
        view.message_blocks.clear();
        view.text_event_ranges.clear();
        view.pending_permissions.clear();
        view.ended_turns.clear();
        let replay: Vec<_> = view.events.values().cloned().collect();
        for event in replay {
            let outcome = self.apply_to_thread(index, &event);
            if let ApplyOutcome::Applied { change: Some(change) } = outcome {
                let view = &mut self.threads[index];
                if change.is_new_row {
                    let row_index =
                        view.rows.len() - 1 - usize::from(view.rows.last().is_some_and(|row| row.id != change.row_id));
                    let row = &mut view.rows[row_index];
                    debug_assert_eq!(row.id, change.row_id);
                    if let Some(id) = saved_origins.get(&event.thread_seq) {
                        for (row_id, _, _) in view.text_event_ranges.values_mut() {
                            if *row_id == row.id {
                                *row_id = *id;
                            }
                        }
                        if let Some(blocks) = view.message_blocks.remove(&row.id) {
                            view.message_blocks.insert(*id, blocks);
                        }
                        row.id = *id;
                    }
                    view.row_origins.insert(event.thread_seq, row.id);
                } else if let Some(&old_id) = saved_origins.get(&event.thread_seq)
                    && !view.rows.iter().any(|row| row.id == old_id)
                    && !saved_origins.values().any(|id| *id == change.row_id)
                    && let Some(row) = view.rows.iter_mut().find(|row| row.id == change.row_id)
                {
                    for (row_id, _, _) in view.text_event_ranges.values_mut() {
                        if *row_id == change.row_id {
                            *row_id = old_id;
                        }
                    }
                    if let Some(blocks) = view.message_blocks.remove(&change.row_id) {
                        view.message_blocks.insert(old_id, blocks);
                    }
                    row.id = old_id;
                    for id in view.row_origins.values_mut() {
                        if *id == change.row_id {
                            *id = old_id;
                        }
                    }
                }
            }
            let truncated = event.event.truncated == Some(true)
                || matches!(&event.event.payload, EventPayload::Error { code, .. } if code == "event_too_large");
            let row_id = if truncated
                && let Some(row) = self.threads[index].rows.last_mut()
                && matches!(row.kind, RowKind::Truncated { .. })
            {
                if let Some(id) = saved_truncated_origins.get(&event.thread_seq) {
                    row.id = *id;
                }
                Some(row.id)
            } else {
                None
            };
            if let Some(id) = row_id {
                self.threads[index].truncated_origins.insert(event.thread_seq, id);
            }
        }
        for (id, old) in saved_blocks {
            if let Some(current) = self.threads[index].message_blocks.get_mut(&id) {
                let old_source = old.source();
                let current_source = current.source();
                if !old_source.is_empty()
                    && let Some(prefix) = current_source.strip_suffix(&old_source)
                    && let Some(restored) = MarkdownBlocks::prepend_preserving(prefix, &old)
                {
                    *current = restored;
                }
            }
        }
        for (request_id, decision) in pending {
            self.mark_permission_pending(request_id, decision);
        }
        self.threads[index].row_indices = self.threads[index]
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id, index))
            .collect();
        applied
    }

    fn apply_recorded(&mut self, index: usize, envelope: &EventEnvelope) -> ApplyOutcome {
        if self.threads[index].events.contains_key(&envelope.thread_seq) {
            return ApplyOutcome::DuplicateThread;
        }
        let outcome = self.apply_to_thread(index, envelope);
        let view = &mut self.threads[index];
        view.events.insert(envelope.thread_seq, envelope.clone());
        if let ApplyOutcome::Applied { change: Some(change) } = &outcome
            && change.is_new_row
        {
            view.row_origins.insert(envelope.thread_seq, change.row_id);
            let row_index =
                view.rows.len() - 1 - usize::from(view.rows.last().is_some_and(|row| row.id != change.row_id));
            debug_assert_eq!(view.rows[row_index].id, change.row_id);
            view.row_indices.insert(change.row_id, row_index);
        }
        if (envelope.event.truncated == Some(true)
            || matches!(&envelope.event.payload, EventPayload::Error { code, .. } if code == "event_too_large"))
            && let Some(row) = view.rows.last()
            && matches!(row.kind, RowKind::Truncated { .. })
        {
            view.truncated_origins.insert(envelope.thread_seq, row.id);
            view.row_indices.insert(row.id, view.rows.len() - 1);
        }
        outcome
    }

    fn apply_to_thread(&mut self, index: usize, envelope: &EventEnvelope) -> ApplyOutcome {
        let mut row_counter = self.next_row_id;
        let mut next_row = || {
            row_counter += 1;
            RowId(row_counter)
        };
        let view = &mut self.threads[index];
        if envelope.thread_seq <= view.applied_thread_seq {
            return ApplyOutcome::DuplicateThread;
        }
        // TurnEnd 之后不应再有该回合的事件；这同时保证重复补发时状态不回退。
        if let Some(turn_id) = envelope.turn_id
            && view.ended_turns.contains(&turn_id)
            && !matches!(
                envelope.event.payload,
                EventPayload::UserMessage { .. } | EventPayload::Unknown { .. }
            )
        {
            let unavailable =
                matches!(&envelope.event.payload, EventPayload::Error { code, .. } if code == "event_too_large");
            if envelope.event.truncated == Some(true) || unavailable {
                let id = next_row();
                view.rows.push(RowEntry {
                    id,
                    turn_id: envelope.turn_id,
                    kind: RowKind::Truncated {
                        original_bytes: envelope.event.original_bytes,
                        unavailable,
                    },
                });
                view.row_indices.insert(id, view.rows.len() - 1);
                self.next_row_id = row_counter;
                view.applied_thread_seq = envelope.thread_seq;
                return ApplyOutcome::Applied {
                    change: Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    }),
                };
            }
            self.next_row_id = row_counter;
            view.applied_thread_seq = view.applied_thread_seq.max(envelope.thread_seq);
            return ApplyOutcome::AfterTurnEnd;
        }

        let change =
            match &envelope.event.payload {
                EventPayload::UserMessage { text } => {
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::UserMessage { text: text.clone() },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
                EventPayload::TurnStarted => {
                    if envelope.thread_seq > view.snapshot_seq {
                        view.phase = ThreadPhase::Running;
                        view.active_turn = envelope.turn_id;
                    }
                    None
                }
                EventPayload::TextDelta { text } => {
                    let existing = view.rows.last_mut().filter(|row| {
                        row.turn_id == envelope.turn_id && matches!(row.kind, RowKind::AssistantText { .. })
                    });
                    match existing {
                        Some(row) => {
                            if let RowKind::AssistantText { text: buffer } = &mut row.kind {
                                buffer.push_str(text);
                            }
                            view.message_blocks.entry(row.id).or_default().append(text);
                            Some(RowChange {
                                row_id: row.id,
                                is_new_row: false,
                            })
                        }
                        None => {
                            let id = next_row();
                            view.rows.push(RowEntry {
                                id,
                                turn_id: envelope.turn_id,
                                kind: RowKind::AssistantText { text: text.clone() },
                            });
                            view.message_blocks.entry(id).or_default().append(text);
                            Some(RowChange {
                                row_id: id,
                                is_new_row: true,
                            })
                        }
                    }
                }
                EventPayload::Reasoning { text } => {
                    let existing = view
                        .rows
                        .last_mut()
                        .filter(|row| row.turn_id == envelope.turn_id && matches!(row.kind, RowKind::Reasoning { .. }));
                    match existing {
                        Some(row) => {
                            if let RowKind::Reasoning { text: buffer } = &mut row.kind {
                                buffer.push_str(text);
                            }
                            Some(RowChange {
                                row_id: row.id,
                                is_new_row: false,
                            })
                        }
                        None => {
                            let id = next_row();
                            view.rows.push(RowEntry {
                                id,
                                turn_id: envelope.turn_id,
                                kind: RowKind::Reasoning { text: text.clone() },
                            });
                            Some(RowChange {
                                row_id: id,
                                is_new_row: true,
                            })
                        }
                    }
                }
                EventPayload::ToolCall { call_id, tool, input } => {
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::ToolCall {
                            call_id: call_id.clone(),
                            tool: tool.clone(),
                            input: input.clone(),
                            status: ToolStatus::Running,
                            output: None,
                        },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
                EventPayload::ToolUpdate {
                    call_id,
                    status,
                    output,
                } => {
                    let row = view
                        .rows
                        .iter_mut()
                        .rev()
                        .find(|row| matches!(&row.kind, RowKind::ToolCall { call_id: id, .. } if id == call_id));
                    row.map(|row| {
                        if let RowKind::ToolCall {
                            status: row_status,
                            output: row_output,
                            ..
                        } = &mut row.kind
                        {
                            *row_status = *status;
                            if output.is_some() {
                                *row_output = output.clone();
                            }
                        }
                        RowChange {
                            row_id: row.id,
                            is_new_row: false,
                        }
                    })
                }
                EventPayload::PermissionRequest {
                    request_id,
                    tool,
                    input,
                } => {
                    view.pending_permissions.insert(*request_id);
                    if envelope.thread_seq > view.snapshot_seq && view.active_turn.is_none() {
                        view.active_turn = envelope.turn_id;
                    }
                    if envelope.thread_seq > view.snapshot_seq && view.active_turn == envelope.turn_id {
                        view.phase = ThreadPhase::WaitingPermission;
                    }
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::Permission {
                            request_id: *request_id,
                            tool: tool.clone(),
                            input: input.clone(),
                            decision: None,
                            pending: None,
                            resolved_elsewhere: false,
                            expired: false,
                        },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
                EventPayload::PermissionResolved { request_id, decision } => {
                    let row = view.rows.iter_mut().rev().find(
                        |row| matches!(&row.kind, RowKind::Permission { request_id: id, .. } if id == request_id),
                    );
                    let change = row.map(|row| {
                        if let RowKind::Permission {
                            decision: row_decision,
                            pending,
                            resolved_elsewhere,
                            ..
                        } = &mut row.kind
                        {
                            let local = *pending == Some(*decision);
                            *row_decision = Some(*decision);
                            *pending = None;
                            *resolved_elsewhere = !local;
                        }
                        RowChange {
                            row_id: row.id,
                            is_new_row: false,
                        }
                    });
                    // 决议结束后回合回到运行态；权限卡片不再等待。
                    view.pending_permissions.remove(request_id);
                    if envelope.thread_seq > view.snapshot_seq
                        && view.active_turn == envelope.turn_id
                        && view.pending_permissions.is_empty()
                        && view.phase == ThreadPhase::WaitingPermission
                    {
                        view.phase = ThreadPhase::Running;
                    }
                    change
                }
                EventPayload::FileChange { path, kind } => {
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::FileChange {
                            path: path.clone(),
                            kind: *kind,
                        },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
                EventPayload::Usage {
                    input_tokens,
                    output_tokens,
                    cost_usd,
                } => {
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::Usage {
                            input_tokens: *input_tokens,
                            output_tokens: *output_tokens,
                            cost_usd: *cost_usd,
                        },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
                EventPayload::TurnEnd { outcome, reason } => {
                    for row in &view.rows {
                        if row.turn_id == envelope.turn_id
                            && let Some(blocks) = view.message_blocks.get_mut(&row.id)
                        {
                            blocks.finish();
                        }
                    }
                    if let Some(turn_id) = envelope.turn_id
                        && !view.ended_turns.insert(turn_id)
                    {
                        view.applied_thread_seq = view.applied_thread_seq.max(envelope.thread_seq);
                        return ApplyOutcome::AfterTurnEnd;
                    }
                    if let Some(turn_id) = envelope.turn_id {
                        for row in &mut view.rows {
                            if row.turn_id == Some(turn_id)
                                && let RowKind::Permission {
                                    request_id,
                                    decision,
                                    pending,
                                    expired,
                                    ..
                                } = &mut row.kind
                                && decision.is_none()
                            {
                                *expired = true;
                                *pending = None;
                                view.pending_permissions.remove(request_id);
                            }
                        }
                    }
                    if envelope.thread_seq > view.snapshot_seq && view.active_turn == envelope.turn_id {
                        view.phase = match outcome {
                            TurnOutcome::Cancelled => ThreadPhase::Idle,
                            TurnOutcome::Failed => ThreadPhase::Failed,
                            TurnOutcome::Interrupted => ThreadPhase::Interrupted,
                            TurnOutcome::Completed => ThreadPhase::Idle,
                        };
                        view.active_turn = None;
                        view.info.status = match outcome {
                            TurnOutcome::Completed | TurnOutcome::Cancelled => ThreadStatus::Idle,
                            TurnOutcome::Failed => ThreadStatus::Failed,
                            TurnOutcome::Interrupted => ThreadStatus::Interrupted,
                        };
                    }
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::TurnEnd {
                            outcome: *outcome,
                            reason: reason.clone(),
                        },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
                EventPayload::Error { code, .. } if code == "event_too_large" => None,
                EventPayload::Error { code, detail } => {
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::Error {
                            code: code.clone(),
                            detail: detail.clone(),
                        },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
                EventPayload::ThreadUpdated { title, .. } => {
                    view.info.title = title.clone();
                    None
                }
                // 原生事件只用于诊断，不进入会话界面，但游标仍需推进。
                EventPayload::NativeEvent { .. } | EventPayload::NativeSessionAssigned { .. } => None,
                EventPayload::Unknown { type_name, raw } => {
                    let id = next_row();
                    view.rows.push(RowEntry {
                        id,
                        turn_id: envelope.turn_id,
                        kind: RowKind::Unknown {
                            type_name: type_name.clone(),
                            raw: raw.clone(),
                        },
                    });
                    Some(RowChange {
                        row_id: id,
                        is_new_row: true,
                    })
                }
            };

        if let Some(change) = &change
            && let Some(row) = view.rows.last()
            && row.id == change.row_id
            && let (Some(text_len), Some(delta_len)) = (
                match &row.kind {
                    RowKind::AssistantText { text } | RowKind::Reasoning { text } => Some(text.len()),
                    _ => None,
                },
                match &envelope.event.payload {
                    EventPayload::TextDelta { text } | EventPayload::Reasoning { text } => Some(text.len()),
                    _ => None,
                },
            )
        {
            view.text_event_ranges.insert(
                envelope.thread_seq,
                (row.id, text_len.saturating_sub(delta_len), text_len),
            );
        }

        let unavailable =
            matches!(&envelope.event.payload, EventPayload::Error { code, .. } if code == "event_too_large");
        let change = if envelope.event.truncated == Some(true) || unavailable {
            let id = next_row();
            view.rows.push(RowEntry {
                id,
                turn_id: envelope.turn_id,
                kind: RowKind::Truncated {
                    original_bytes: envelope.event.original_bytes,
                    unavailable,
                },
            });
            view.row_indices = view
                .rows
                .iter()
                .enumerate()
                .map(|(index, row)| (row.id, index))
                .collect();
            change.or(Some(RowChange {
                row_id: id,
                is_new_row: true,
            }))
        } else {
            change
        };
        view.applied_thread_seq = view.applied_thread_seq.max(envelope.thread_seq);
        view.info.last_thread_seq = view.info.last_thread_seq.max(envelope.thread_seq);
        view.info.last_activity_ms = view.info.last_activity_ms.max(envelope.ts_ms);
        view.info.active_turn = view.active_turn;
        // 行 id 分配在借用 `view` 期间只能走局部计数器，必须写回，
        // 否则所有新行都会拿到同一个 id。
        self.next_row_id = row_counter;

        // 状态型事件（TurnStarted、原生事件）没有对应的行。
        ApplyOutcome::Applied { change }
    }

    /// 本地已发出权限决议（尚未收到结果）。
    pub fn mark_permission_pending(&mut self, request_id: PermissionRequestId, decision: PermissionDecision) -> bool {
        for view in &mut self.threads {
            if let Some(row) = view
                .rows
                .iter_mut()
                .rev()
                .find(|row| matches!(&row.kind, RowKind::Permission { request_id: id, .. } if id == &request_id))
                && let RowKind::Permission {
                    decision: row_decision,
                    pending,
                    expired,
                    ..
                } = &mut row.kind
            {
                if row_decision.is_some() || *expired {
                    return false;
                }
                *pending = Some(decision);
                return true;
            }
        }
        false
    }

    /// 本地权限决议被接受。
    pub fn permission_accepted(&mut self, request_id: PermissionRequestId, decision: PermissionDecision) {
        for view in &mut self.threads {
            if let Some(row) = view
                .rows
                .iter_mut()
                .rev()
                .find(|row| matches!(&row.kind, RowKind::Permission { request_id: id, .. } if id == &request_id))
                && let RowKind::Permission {
                    decision: row_decision,
                    pending,
                    resolved_elsewhere,
                    ..
                } = &mut row.kind
            {
                *row_decision = Some(decision);
                *pending = None;
                *resolved_elsewhere = false;
            }
            view.pending_permissions.remove(&request_id);
        }
    }

    /// 本地权限决议失败（例如 `already_decided`），撤销 pending 标记。
    pub fn permission_failed(&mut self, request_id: PermissionRequestId) {
        for view in &mut self.threads {
            if let Some(row) = view
                .rows
                .iter_mut()
                .rev()
                .find(|row| matches!(&row.kind, RowKind::Permission { request_id: id, .. } if id == &request_id))
                && let RowKind::Permission { pending, .. } = &mut row.kind
            {
                *pending = None;
            }
        }
    }

    pub fn latency_mut(&mut self) -> &mut LatencyTracker {
        &mut self.latency
    }

    pub fn latency(&self) -> &LatencyTracker {
        &self.latency
    }

    pub fn generation(&self, thread_id: ThreadId) -> u64 {
        self.generations.get(&thread_id).copied().unwrap_or(0)
    }
}

/// 事件到可见的延迟采样（毫秒）。
///
/// 固定窗口，避免长时间运行后无界增长。
#[derive(Debug, Clone)]
pub struct LatencyTracker {
    samples: Vec<f64>,
    capacity: usize,
}

/// 默认窗口大小：足以覆盖 p95 且内存恒定。
pub const LATENCY_WINDOW: usize = 512;

impl Default for LatencyTracker {
    fn default() -> Self {
        Self::with_capacity(LATENCY_WINDOW)
    }
}

impl LatencyTracker {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            samples: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    pub fn record(&mut self, millis: f64) {
        if self.samples.len() == self.capacity {
            self.samples.remove(0);
        }
        self.samples.push(millis);
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// 最近窗口的 p95；样本不足时返回最大值。
    pub fn p95(&self) -> Option<f64> {
        self.percentile(0.95)
    }

    pub fn p99(&self) -> Option<f64> {
        self.percentile(0.99)
    }

    fn percentile(&self, percentile: f64) -> Option<f64> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted = self.samples.clone();
        sorted.sort_by(f64::total_cmp);
        let index = ((sorted.len() as f64) * percentile).ceil() as usize;
        let index = index.clamp(1, sorted.len()) - 1;
        Some(sorted[index])
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_protocol::event::Event;
    use regia_protocol::methods::{ThreadInfo, ThreadStatus};
    use regia_protocol::{EventEnvelope, PermissionRequestId, ThreadId, TurnId};
    use serde_json::json;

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
            ts_ms: 1_700_000_000_000 + host_seq as i64,
            event: Event::from(payload),
        }
    }

    fn thread_info(thread_id: ThreadId) -> ThreadInfo {
        ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id,
            provider: "claude_code".into(),
            cwd: "/tmp/project".into(),
            title: Some("demo".into()),
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: 1_700_000_000_000,
            last_activity_ms: 1_700_000_000_000,
            last_thread_seq: 0,
        }
    }

    fn seeded() -> (ViewModel, ThreadId, TurnId) {
        let mut vm = ViewModel::new();
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        vm.set_threads(vec![thread_info(thread_id)]);
        (vm, thread_id, turn_id)
    }

    #[test]
    fn truncated_and_oversized_events_survive_live_and_history_replay() {
        let (mut vm, thread_id, turn_id) = seeded();
        let mut partial = envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::TextDelta { text: "partial".into() },
        );
        partial.event.truncated = Some(true);
        partial.event.original_bytes = Some(4096);
        let mut oversized = envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::Error {
                code: "event_too_large".into(),
                detail: None,
            },
        );
        oversized.event.truncated = Some(true);
        oversized.event.original_bytes = Some(8192);
        vm.apply_event(&partial);
        vm.apply_event(&oversized);
        let rows = vm.thread(thread_id).unwrap().rows();
        assert!(matches!(&rows[0].kind, RowKind::AssistantText { text } if text == "partial"));
        assert!(matches!(
            rows[1].kind,
            RowKind::Truncated {
                original_bytes: Some(4096),
                unavailable: false
            }
        ));
        assert!(matches!(
            rows[2].kind,
            RowKind::Truncated {
                original_bytes: Some(8192),
                unavailable: true
            }
        ));
        let (mut history_vm, _, _) = seeded();
        history_vm.set_threads(vec![thread_info(thread_id)]);
        assert_eq!(history_vm.apply_history(thread_id, &[partial, oversized]), 2);
        let history_rows = history_vm.thread(thread_id).unwrap().rows();
        assert_eq!(
            rows.iter().map(|row| &row.kind).collect::<Vec<_>>(),
            history_rows.iter().map(|row| &row.kind).collect::<Vec<_>>()
        );
    }

    #[test]
    fn truncated_rows_keep_identity_when_earlier_history_arrives() {
        let (mut vm, thread_id, turn_id) = seeded();
        let mut partial = envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta { text: "partial".into() },
        );
        partial.event.truncated = Some(true);
        let outcome = vm.apply_event(&partial);
        let ids: Vec<_> = vm.thread(thread_id).unwrap().rows().iter().map(|row| row.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(
            matches!(outcome, ApplyOutcome::Applied { change: Some(RowChange { row_id, is_new_row: true }) } if row_id == ids[0])
        );
        let older = envelope(1, thread_id, 1, None, EventPayload::UserMessage { text: "old".into() });
        assert_eq!(vm.apply_history(thread_id, &[older]), 1);
        let thread = vm.thread(thread_id).unwrap();
        assert_eq!(thread.rows()[1].id, ids[0]);
        assert_eq!(thread.rows()[2].id, ids[1]);
        assert_eq!(thread.row_index(ids[0]), Some(1));
        assert_eq!(thread.row_index(ids[1]), Some(2));
    }

    #[test]
    fn truncated_delta_preserves_updated_row_and_notice_ids() {
        let (mut vm, thread_id, turn_id) = seeded();
        let first = envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta { text: "a".into() },
        );
        vm.apply_event(&first);
        let body = vm.thread(thread_id).unwrap().rows()[0].id;
        let mut partial = envelope(
            3,
            thread_id,
            3,
            Some(turn_id),
            EventPayload::TextDelta { text: "b".into() },
        );
        partial.event.truncated = Some(true);
        assert!(
            matches!(vm.apply_event(&partial), ApplyOutcome::Applied { change: Some(RowChange { row_id, is_new_row: false }) } if row_id == body)
        );
        let notice = vm.thread(thread_id).unwrap().rows()[1].id;
        let older = envelope(1, thread_id, 1, None, EventPayload::UserMessage { text: "old".into() });
        vm.apply_history(thread_id, &[older]);
        let rows = vm.thread(thread_id).unwrap().rows();
        assert_eq!(rows[1].id, body);
        assert_eq!(rows[2].id, notice);
        assert!(matches!(&rows[1].kind, RowKind::AssistantText { text } if text == "ab"));
    }

    #[test]
    fn unknown_thread_events_are_projected_after_metadata_arrives() {
        let mut vm = ViewModel::new();
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        let event = envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::TextDelta { text: "hello".into() },
        );
        assert_eq!(vm.apply_event(&event), ApplyOutcome::UnknownThread);
        vm.set_threads(vec![thread_info(thread_id)]);
        let rows = &vm.thread(thread_id).unwrap().rows;
        assert!(matches!(&rows[0].kind, RowKind::AssistantText { text } if text == "hello"));
        assert_eq!(vm.apply_event(&event), ApplyOutcome::Duplicate);
    }

    #[test]
    fn history_before_live_is_merged_in_thread_order_and_deduplicated() {
        let (mut vm, thread_id, turn_id) = seeded();
        let live = envelope(
            3,
            thread_id,
            3,
            Some(turn_id),
            EventPayload::TextDelta { text: "B".into() },
        );
        vm.apply_event(&live);
        let live_id = vm.thread(thread_id).unwrap().rows[0].id;
        let history = [
            envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::TextDelta { text: "A".into() },
            ),
            envelope(
                2,
                thread_id,
                2,
                Some(turn_id),
                EventPayload::ToolCall {
                    call_id: "call".into(),
                    tool: "tool".into(),
                    input: json!({}),
                },
            ),
            live,
        ];
        assert_eq!(vm.apply_history(thread_id, &history), 2);
        assert_eq!(vm.apply_history(thread_id, &history), 0);
        let rows = &vm.thread(thread_id).unwrap().rows;
        assert_eq!(rows.len(), 3);
        assert!(matches!(&rows[0].kind, RowKind::AssistantText { text } if text == "A"));
        assert!(matches!(&rows[1].kind, RowKind::ToolCall { .. }));
        assert!(matches!(&rows[2].kind, RowKind::AssistantText { text } if text == "B"));
        assert_eq!(rows[2].id, live_id);
    }

    #[test]
    fn historical_complete_prefix_preserves_existing_block_keys() {
        let (mut vm, thread_id, turn_id) = seeded();
        let live_text = "line\n".repeat(1_100);
        let live = envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta {
                text: live_text.clone(),
            },
        );
        vm.apply_event(&live);
        let thread = vm.thread(thread_id).unwrap();
        let id = thread.rows()[0].id;
        let before = thread.message_blocks(id).unwrap();
        let keys: Vec<_> = before
            .frozen()
            .iter()
            .map(|block| block.key)
            .chain(std::iter::once(before.active().key))
            .collect();
        let old = envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::TextDelta {
                text: "earlier\n\n".into(),
            },
        );
        assert_eq!(vm.apply_history(thread_id, &[old]), 1);
        let thread = vm.thread(thread_id).unwrap();
        assert_eq!(thread.rows()[0].id, id);
        let after = thread.message_blocks(id).unwrap();
        let new_keys: Vec<_> = after
            .frozen()
            .iter()
            .map(|block| block.key)
            .chain(std::iter::once(after.active().key))
            .collect();
        assert!(new_keys.ends_with(&keys));
        assert_eq!(after.source(), format!("earlier\n\n{live_text}"));
    }

    #[test]
    fn historical_open_fence_keeps_old_block_keys() {
        let (mut vm, thread_id, turn_id) = seeded();
        let live_text = "line\n".repeat(1_200);
        vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta {
                text: live_text.clone(),
            },
        ));
        let thread = vm.thread(thread_id).unwrap();
        let id = thread.rows()[0].id;
        let blocks = thread.message_blocks(id).unwrap();
        let keys: Vec<_> = blocks
            .frozen()
            .iter()
            .map(|block| block.key)
            .chain(std::iter::once(blocks.active().key))
            .collect();
        let prefix = "earlier\n\n```rust\nlet value = 1;\n";
        vm.apply_history(
            thread_id,
            &[envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::TextDelta { text: prefix.into() },
            )],
        );
        let blocks = vm.thread(thread_id).unwrap().message_blocks(id).unwrap();
        let new_keys = blocks
            .frozen()
            .iter()
            .map(|block| block.key)
            .chain(std::iter::once(blocks.active().key));
        let mut matched = 0;
        for key in new_keys {
            if keys.get(matched) == Some(&key) {
                matched += 1;
            }
        }
        assert_eq!(matched, keys.len());
        assert_eq!(blocks.source(), format!("{prefix}{live_text}"));
    }

    #[test]
    fn earlier_adjacent_text_keeps_existing_row_id() {
        let (mut vm, thread_id, turn_id) = seeded();
        vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta { text: "B".into() },
        ));
        let id = vm.thread(thread_id).unwrap().rows[0].id;
        vm.apply_history(
            thread_id,
            &[envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::TextDelta { text: "A".into() },
            )],
        );
        let rows = &vm.thread(thread_id).unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert!(matches!(&rows[0].kind, RowKind::AssistantText { text } if text == "AB"));
    }

    #[test]
    fn unknown_event_after_turn_end_retains_raw_payload() {
        let (mut vm, thread_id, turn_id) = seeded();
        vm.apply_event(&envelope(1, thread_id, 1, Some(turn_id), EventPayload::TurnStarted));
        vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Completed,
                reason: None,
            },
        ));
        let raw = json!({"value": "unchanged"}).as_object().unwrap().clone();
        vm.apply_event(&envelope(
            3,
            thread_id,
            3,
            Some(turn_id),
            EventPayload::Unknown {
                type_name: "future_event".into(),
                raw: raw.clone(),
            },
        ));
        assert!(vm.thread(thread_id).unwrap().rows.iter().any(|row| matches!(&row.kind, RowKind::Unknown { type_name, raw: actual } if type_name == "future_event" && *actual == raw)));
    }

    #[test]
    fn historical_turn_events_do_not_override_snapshot() {
        let mut vm = ViewModel::new();
        let thread_id = ThreadId::new();
        let old_turn = TurnId::new();
        let active = TurnId::new();
        let mut info = thread_info(thread_id);
        info.status = ThreadStatus::Running;
        info.active_turn = Some(active);
        info.last_thread_seq = 5;
        vm.set_threads(vec![info]);
        vm.apply_history(
            thread_id,
            &[
                envelope(1, thread_id, 1, Some(old_turn), EventPayload::TurnStarted),
                envelope(
                    2,
                    thread_id,
                    2,
                    Some(old_turn),
                    EventPayload::TurnEnd {
                        outcome: TurnOutcome::Failed,
                        reason: None,
                    },
                ),
            ],
        );
        let view = vm.thread(thread_id).unwrap();
        assert_eq!(view.active_turn, Some(active));
        assert_eq!(view.phase, ThreadPhase::Running);
    }

    #[test]
    fn text_after_tool_call_starts_a_new_row() {
        let (mut vm, thread_id, turn_id) = seeded();
        let payloads = [
            EventPayload::TextDelta { text: "A".into() },
            EventPayload::ToolCall {
                call_id: "call".into(),
                tool: "tool".into(),
                input: json!({}),
            },
            EventPayload::TextDelta { text: "B".into() },
        ];
        for (index, payload) in payloads.into_iter().enumerate() {
            let seq = index as u64 + 1;
            vm.apply_event(&envelope(seq, thread_id, seq, Some(turn_id), payload));
        }
        let rows = &vm.thread(thread_id).unwrap().rows;
        assert_eq!(rows.len(), 3);
        assert!(matches!(&rows[0].kind, RowKind::AssistantText { text } if text == "A"));
        assert!(matches!(&rows[1].kind, RowKind::ToolCall { .. }));
        assert!(matches!(&rows[2].kind, RowKind::AssistantText { text } if text == "B"));
    }

    #[test]
    fn old_turn_end_does_not_stop_active_turn() {
        let (mut vm, thread_id, old_turn) = seeded();
        let new_turn = TurnId::new();
        vm.apply_event(&envelope(1, thread_id, 1, Some(new_turn), EventPayload::TurnStarted));
        vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(old_turn),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Interrupted,
                reason: None,
            },
        ));
        let view = vm.thread(thread_id).unwrap();
        assert_eq!(view.active_turn, Some(new_turn));
        assert_eq!(view.phase, ThreadPhase::Running);
    }

    #[test]
    fn turn_end_expires_unresolved_permission() {
        let (mut vm, thread_id, turn_id) = seeded();
        let request_id = PermissionRequestId::new();
        vm.apply_event(&envelope(1, thread_id, 1, Some(turn_id), EventPayload::TurnStarted));
        vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::PermissionRequest {
                request_id,
                tool: "tool".into(),
                input: json!({}),
            },
        ));
        assert!(vm.mark_permission_pending(request_id, PermissionDecision::Allow));
        vm.apply_event(&envelope(
            3,
            thread_id,
            3,
            Some(turn_id),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Cancelled,
                reason: None,
            },
        ));
        let view = vm.thread(thread_id).unwrap();
        assert!(view.pending_permissions.is_empty());
        assert!(view.rows.iter().any(|row| matches!(
            row.kind,
            RowKind::Permission {
                expired: true,
                pending: None,
                decision: None,
                ..
            }
        )));
        assert!(!vm.mark_permission_pending(request_id, PermissionDecision::Deny));
    }

    #[test]
    fn applies_stream_to_view_model() {
        let (mut vm, thread_id, turn_id) = seeded();
        let events = vec![
            envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::UserMessage { text: "hello".into() },
            ),
            envelope(2, thread_id, 2, Some(turn_id), EventPayload::TurnStarted),
            envelope(
                3,
                thread_id,
                3,
                Some(turn_id),
                EventPayload::TextDelta {
                    text: "# Title\n\n".into(),
                },
            ),
            envelope(
                4,
                thread_id,
                4,
                Some(turn_id),
                EventPayload::TextDelta {
                    text: "```rust\nfn main() {}\n```\n".into(),
                },
            ),
            envelope(
                5,
                thread_id,
                5,
                Some(turn_id),
                EventPayload::ToolCall {
                    call_id: "call-1".into(),
                    tool: "Bash".into(),
                    input: json!({"command": "ls"}),
                },
            ),
            envelope(
                6,
                thread_id,
                6,
                Some(turn_id),
                EventPayload::ToolUpdate {
                    call_id: "call-1".into(),
                    status: ToolStatus::Completed,
                    output: Some("a.txt".into()),
                },
            ),
            envelope(
                7,
                thread_id,
                7,
                Some(turn_id),
                EventPayload::TurnEnd {
                    outcome: TurnOutcome::Completed,
                    reason: None,
                },
            ),
        ];
        for event in &events {
            assert!(matches!(vm.apply_event(event), ApplyOutcome::Applied { .. }));
        }

        let view = vm.thread(thread_id).expect("thread");
        assert_eq!(view.rows.len(), 4, "user, assistant, tool, turn end");
        // 行 id 是渲染元素与待渲染记录的身份：必须唯一，否则界面会复用到行元素。
        let ids: std::collections::HashSet<RowId> = view.rows.iter().map(|row| row.id).collect();
        assert_eq!(ids.len(), view.rows.len(), "row ids must be unique: {ids:?}");
        assert_eq!(view.phase, ThreadPhase::Idle);
        assert_eq!(vm.cursor(), Some(7));

        let assistant = view
            .rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::AssistantText { text } => Some(text.clone()),
                _ => None,
            })
            .expect("assistant row");
        assert_eq!(assistant, "# Title\n\n```rust\nfn main() {}\n```\n");

        let tool = view
            .rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::ToolCall { status, output, .. } => Some((*status, output.clone())),
                _ => None,
            })
            .expect("tool row");
        assert_eq!(tool, (ToolStatus::Completed, Some("a.txt".into())));
    }

    #[test]
    fn turn_end_is_unique_per_turn() {
        let (mut vm, thread_id, turn_id) = seeded();
        vm.apply_event(&envelope(1, thread_id, 1, Some(turn_id), EventPayload::TurnStarted));
        let first = vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Completed,
                reason: None,
            },
        ));
        assert!(matches!(first, ApplyOutcome::Applied { .. }));

        let second = vm.apply_event(&envelope(
            3,
            thread_id,
            3,
            Some(turn_id),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                reason: Some("late".into()),
            },
        ));
        assert_eq!(second, ApplyOutcome::AfterTurnEnd);

        let view = vm.thread(thread_id).expect("thread");
        let ends = view
            .rows
            .iter()
            .filter(|row| matches!(row.kind, RowKind::TurnEnd { .. }))
            .count();
        assert_eq!(ends, 1);
        assert_eq!(view.phase, ThreadPhase::Idle);
        assert_eq!(vm.cursor(), Some(3));
    }

    #[test]
    fn permission_card_syncs_from_other_client() {
        let (mut vm, thread_id, turn_id) = seeded();
        let request_id = PermissionRequestId::new();
        vm.apply_event(&envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::PermissionRequest {
                request_id,
                tool: "Bash".into(),
                input: json!({"command": "rm -rf build"}),
            },
        ));
        assert_eq!(
            vm.thread(thread_id).expect("thread").phase,
            ThreadPhase::WaitingPermission
        );
        assert!(vm.mark_permission_pending(request_id, PermissionDecision::Allow));

        // 另一个客户端先做出了不同决议。
        vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::PermissionResolved {
                request_id,
                decision: PermissionDecision::Deny,
            },
        ));
        let view = vm.thread(thread_id).expect("thread");
        let row = view
            .rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Permission {
                    decision,
                    resolved_elsewhere,
                    ..
                } => Some((*decision, *resolved_elsewhere)),
                _ => None,
            })
            .expect("permission row");
        assert_eq!(row, (Some(PermissionDecision::Deny), true));
        assert_eq!(view.phase, ThreadPhase::Running);
    }

    #[test]
    fn local_permission_resolution_is_not_marked_elsewhere() {
        let (mut vm, thread_id, turn_id) = seeded();
        let request_id = PermissionRequestId::new();
        vm.apply_event(&envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::PermissionRequest {
                request_id,
                tool: "Read".into(),
                input: json!({"path": "/tmp/a"}),
            },
        ));
        assert!(vm.mark_permission_pending(request_id, PermissionDecision::AllowForSession));
        vm.apply_event(&envelope(
            2,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::PermissionResolved {
                request_id,
                decision: PermissionDecision::AllowForSession,
            },
        ));
        let row = vm
            .thread(thread_id)
            .expect("thread")
            .rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Permission {
                    decision,
                    resolved_elsewhere,
                    ..
                } => Some((*decision, *resolved_elsewhere)),
                _ => None,
            })
            .expect("permission row");
        assert_eq!(row, (Some(PermissionDecision::AllowForSession), false));
    }

    #[test]
    fn gap_triggers_replay_from_cursor() {
        let (mut vm, thread_id, turn_id) = seeded();
        vm.apply_event(&envelope(1, thread_id, 1, Some(turn_id), EventPayload::TurnStarted));
        let outcome = vm.apply_event(&envelope(
            3,
            thread_id,
            2,
            Some(turn_id),
            EventPayload::TextDelta {
                text: "lost one".into(),
            },
        ));
        assert_eq!(outcome, ApplyOutcome::Gap { expected: 2 });
        assert_eq!(vm.cursor(), Some(1));

        // 按游标补齐（与补发事件一起重放）后不重复。
        let replay = vec![
            envelope(
                2,
                thread_id,
                2,
                Some(turn_id),
                EventPayload::TextDelta { text: "first ".into() },
            ),
            envelope(
                3,
                thread_id,
                3,
                Some(turn_id),
                EventPayload::TextDelta { text: "second".into() },
            ),
        ];
        for event in &replay {
            assert!(matches!(vm.apply_event(event), ApplyOutcome::Applied { .. }));
        }
        // 再次收到已应用的事件会被判为重复。
        assert_eq!(vm.apply_event(&replay[1]), ApplyOutcome::Duplicate);
        let text = vm
            .thread(thread_id)
            .expect("thread")
            .rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::AssistantText { text } => Some(text.clone()),
                _ => None,
            })
            .expect("assistant row");
        assert_eq!(text, "first second");
    }

    #[test]
    fn history_paging_does_not_move_live_cursor() {
        let (mut vm, thread_id, turn_id) = seeded();
        let history = vec![
            envelope(
                1,
                thread_id,
                1,
                Some(turn_id),
                EventPayload::UserMessage { text: "old".into() },
            ),
            envelope(2, thread_id, 2, Some(turn_id), EventPayload::TurnStarted),
        ];
        // 历史分页先应用到空视图。
        assert_eq!(vm.apply_history(thread_id, &history), 2);
        assert_eq!(vm.cursor(), None, "history must not move the live cursor");
        // 实时事件建立游标后，历史与实时游标互不影响。
        vm.apply_event(&envelope(100, thread_id, 100, None, EventPayload::TurnStarted));
        assert_eq!(vm.cursor(), Some(100));
        assert_eq!(vm.thread(thread_id).expect("thread").applied_thread_seq, 100);
        // 再次应用同一页历史不会重复。
        assert_eq!(vm.apply_history(thread_id, &history), 0);
    }

    #[test]
    fn unknown_thread_advances_cursor() {
        let (mut vm, thread_id, _turn) = seeded();
        let other = ThreadId::new();
        let outcome = vm.apply_event(&envelope(1, other, 1, None, EventPayload::TurnStarted));
        assert_eq!(outcome, ApplyOutcome::UnknownThread);
        assert_eq!(vm.cursor(), Some(1));
        // 已知 Thread 的事件继续正常工作。
        assert!(matches!(
            vm.apply_event(&envelope(2, thread_id, 1, None, EventPayload::TurnStarted)),
            ApplyOutcome::Applied { .. }
        ));
    }

    #[test]
    fn reconnect_with_cursor_does_not_duplicate_rows() {
        let (mut vm, thread_id, turn_id) = seeded();
        let first = envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::UserMessage { text: "hi".into() },
        );
        vm.apply_event(&first);
        vm.apply_event(&envelope(2, thread_id, 2, Some(turn_id), EventPayload::TurnStarted));
        // 断线期间产生事件 3..4。
        let missed = [
            envelope(
                3,
                thread_id,
                3,
                Some(turn_id),
                EventPayload::TextDelta { text: "a".into() },
            ),
            envelope(
                4,
                thread_id,
                4,
                Some(turn_id),
                EventPayload::TextDelta { text: "b".into() },
            ),
        ];
        // 重连后从游标 2 补发，包含已应用的事件。
        for event in [&first, &missed[0], &missed[1], &missed[1]] {
            vm.apply_event(event);
        }
        let view = vm.thread(thread_id).expect("thread");
        assert_eq!(
            view.rows
                .iter()
                .filter(|row| matches!(row.kind, RowKind::UserMessage { .. }))
                .count(),
            1
        );
        let text = view
            .rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::AssistantText { text } => Some(text.clone()),
                _ => None,
            })
            .expect("assistant row");
        assert_eq!(text, "ab");
    }

    #[test]
    fn latency_p95_tracks_samples() {
        let mut tracker = LatencyTracker::with_capacity(200);
        assert_eq!(tracker.p99(), None);
        for value in 1..=100 {
            tracker.record(value as f64);
        }
        assert_eq!(tracker.p95(), Some(95.0));
        assert_eq!(tracker.p99(), Some(99.0));
        for value in 101..=200 {
            tracker.record(value as f64);
        }
        assert_eq!(tracker.len(), 200);
        assert_eq!(tracker.p95(), Some(190.0));
        assert_eq!(tracker.p99(), Some(198.0));
        tracker.record(201.0);
        assert_eq!(tracker.p99(), Some(199.0));
    }

    #[test]
    fn language_switch_is_independent_of_threads() {
        // 视图模型不保存文案；切换语言只影响渲染层（由 i18n 测试覆盖）。
        let (mut vm, thread_id, turn_id) = seeded();
        vm.apply_event(&envelope(
            1,
            thread_id,
            1,
            Some(turn_id),
            EventPayload::TextDelta {
                text: "Agent output stays verbatim".into(),
            },
        ));
        let before = vm
            .thread(thread_id)
            .expect("thread")
            .rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::AssistantText { text } => Some(text.clone()),
                _ => None,
            });
        assert_eq!(before.as_deref(), Some("Agent output stays verbatim"));
    }
}
