//! 聊天区：把 `ThreadView::rows()` 变成虚拟列表里的可渲染行。
//!
//! 设计要点：
//! - `ChatRows` 是独立实体，`AppView` 在应用事件后调用 `sync` 把视图模型同步过来；
//!   `MessageScroller` 的行渲染闭包只读这份快照，避免与 `AppView` 借用冲突。
//! - 助手文本按块分配 `TextViewState`，冻结块由虚拟列表复用，活动块增量追加。
//! - 行在 prepaint 时确认已解析的原文范围，帧 journal 再确认提交延迟。

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, Theme,
    button::{Button, ButtonVariants as _},
    collapsible::Collapsible,
    h_flex,
    message_scroller::{MessageScroller, MessageScrollerState},
    text::{TextView, TextViewState},
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use regia_protocol::PermissionRequestId;
use regia_protocol::event::{FileChangeKind, PermissionDecision, ToolStatus, TurnOutcome};

use super::app_view::AppView;
use crate::model::{RowId, RowKind};
use crate::state::AppState;
use std::time::Instant;

/// 固定文案快照：语言切换后在 `sync` 里整体刷新。
#[derive(Debug, Clone, Default)]
pub struct Labels {
    pub reasoning: String,
    pub tool_input: String,
    pub tool_output: String,
    pub tool_running: String,
    pub tool_completed: String,
    pub tool_failed: String,
    pub permission_pending: String,
    pub permission_expired: String,
    pub permission_allow: String,
    pub permission_allow_session: String,
    pub permission_deny: String,
    pub permission_approved: String,
    pub permission_approved_session: String,
    pub permission_denied: String,
    pub permission_resolved_elsewhere: String,
    pub permission_input: String,
    pub copy_message: String,
}

impl Labels {
    fn from_state(state: &AppState) -> Self {
        Self {
            reasoning: state.text("chat-reasoning"),
            tool_input: state.text("chat-tool-input"),
            tool_output: state.text("chat-tool-output"),
            tool_running: state.text("chat-tool-running"),
            tool_completed: state.text("chat-tool-completed"),
            tool_failed: state.text("chat-tool-failed"),
            permission_pending: state.text("permission-pending"),
            permission_expired: state.text("permission-expired"),
            permission_allow: state.text("permission-allow"),
            permission_allow_session: state.text("permission-allow-session"),
            permission_deny: state.text("permission-deny"),
            permission_approved: state.text("permission-approved"),
            permission_approved_session: state.text("permission-approved-session"),
            permission_denied: state.text("permission-denied"),
            permission_resolved_elsewhere: state.text("permission-resolved-elsewhere"),
            permission_input: state.text("permission-input"),
            copy_message: state.text("chat-copy-message"),
        }
    }
}

/// 一行在 UI 里的形态。
#[derive(Clone)]
pub enum ChatRow {
    User {
        text: String,
    },
    Footer {
        text: String,
        assistant_id: RowId,
    },
    Assistant {
        state: Entity<TextViewState>,
        /// 已经推送给 `TextViewState` 的源文本字节数。
        pushed: usize,
        source: String,
        start: usize,
        key: u64,
        prefix_len: usize,
        raw_len: usize,
    },
    Reasoning {
        state: Entity<TextViewState>,
        pushed: usize,
        source: String,
        expanded: bool,
    },
    Tool {
        tool: String,
        status: ToolStatus,
        input: String,
        input_data: serde_json::Value,
        output: Option<String>,
        expanded: bool,
    },
    Permission {
        request_id: PermissionRequestId,
        tool: String,
        input: String,
        /// 已生效决议。
        decision: Option<PermissionDecision>,
        /// 本地已发出、等待结果。
        pending: Option<PermissionDecision>,
        resolved_elsewhere: bool,
        expired: bool,
    },
    FileChange {
        path: String,
        kind: FileChangeKind,
    },
    /// 已本地化的单行说明（用量、回合结束、错误、未知事件）。
    Note {
        text: String,
        tone: Tone,
    },
}

/// 说明行的语义色调。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Muted,
    Success,
    Warning,
    Danger,
}

fn row_start(row: &ChatRow) -> usize {
    match row {
        ChatRow::Assistant { start, .. } => *start,
        _ => 0,
    }
}

fn row_key(row: &ChatRow) -> u64 {
    match row {
        ChatRow::Assistant { key, .. } => *key,
        ChatRow::Footer { .. } => u64::MAX,
        _ => 0,
    }
}

/// 聊天行的所有者。
pub struct ChatRows {
    scroller: Entity<MessageScrollerState>,
    rows: Vec<(RowId, ChatRow)>,
    labels: Labels,
    /// 当前展示的会话；切换会话时整体重置列表。
    thread: Option<regia_protocol::ThreadId>,
}

impl ChatRows {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        Self {
            scroller,
            rows: Vec::new(),
            labels: Labels::default(),
            thread: None,
        }
    }

    pub fn scroller(&self) -> &Entity<MessageScrollerState> {
        &self.scroller
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    /// 行快照；渲染闭包只取这一份，避免持有借用。
    pub fn row(&self, index: usize) -> Option<(RowId, ChatRow)> {
        self.rows.get(index).cloned()
    }

    /// 尝试只同步发生变化的一行；结构不匹配时由调用方回退完整同步。
    pub fn sync_change(
        &mut self,
        state: &AppState,
        thread_id: regia_protocol::ThreadId,
        change: &crate::model::RowChange,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.thread != Some(thread_id) {
            return false;
        }
        let Some(thread) = state.view.thread(thread_id) else {
            return false;
        };
        let Some(index) = thread.row_index(change.row_id) else {
            return false;
        };
        let Some(entry) = thread.row_at(index) else {
            return false;
        };
        if matches!(entry.kind, RowKind::Usage { .. } | RowKind::TurnEnd { .. }) {
            return false;
        }
        if matches!(entry.kind, RowKind::AssistantText { .. }) {
            return self.sync_assistant(entry.id, thread, cx);
        }
        if change.is_new_row {
            if index + 1 != thread.rows().len() {
                return false;
            }
            let row = self.create_row(&entry.kind, state, cx);
            self.rows.push((entry.id, row));
            self.scroller.update(cx, |scroller, cx| {
                scroller.append(1, cx);
            });
            cx.notify();
            true
        } else {
            let Some(index) = self.rows.iter().position(|(id, _)| *id == entry.id) else {
                return false;
            };
            let Some((id, row)) = self.rows.get(index).cloned() else {
                return false;
            };
            if id != entry.id {
                return false;
            }
            let (row, changed) = self.refresh_row(row, &entry.kind, state, cx);
            self.rows[index].1 = row;
            if changed {
                self.scroller.update(cx, |scroller, cx| {
                    scroller.remeasure_items(index..index + 1, cx);
                });
                cx.notify();
            }
            true
        }
    }

    fn sync_assistant(&mut self, id: RowId, thread: &crate::model::ThreadView, cx: &mut Context<Self>) -> bool {
        let Some(blocks) = thread.message_blocks(id) else {
            return false;
        };
        let old_len = self.rows.len();
        let start = self
            .rows
            .iter()
            .position(|(row_id, _)| *row_id == id)
            .unwrap_or(old_len);
        if self.rows[start..].iter().any(|(row_id, _)| *row_id != id) {
            return false;
        }
        let mut dirty = None;
        let active = blocks.active();
        for (block_index, block) in blocks
            .frozen()
            .iter()
            .chain((!active.source.is_empty()).then_some(&active))
            .enumerate()
        {
            let index = start + block_index;
            if index < old_len {
                if index + 1 < old_len {
                    continue;
                }
                let (row, changed) = self.refresh_assistant(self.rows[index].1.clone(), block, cx);
                self.rows[index].1 = row;
                if changed {
                    dirty.get_or_insert(index);
                }
            } else {
                self.rows.push((id, Self::assistant_block(block, cx)));
                dirty.get_or_insert(index);
            }
        }
        if self.rows.len() > old_len {
            self.scroller
                .update(cx, |scroller, cx| scroller.append(self.rows.len() - old_len, cx));
        }
        if let Some(first) = dirty {
            self.scroller
                .update(cx, |scroller, cx| scroller.remeasure_items(first..self.rows.len(), cx));
            cx.notify();
        }
        true
    }

    fn assistant_block(block: &crate::markdown_blocks::MarkdownBlock, cx: &mut Context<Self>) -> ChatRow {
        let source = block.render_source();
        let view = cx.new(|cx| TextViewState::markdown(&source, cx).selectable(true));
        ChatRow::Assistant {
            state: view,
            pushed: source.len(),
            source,
            start: block.start,
            key: block.key,
            prefix_len: block.prefix_len(),
            raw_len: block.source.len(),
        }
    }

    fn refresh_assistant(
        &self,
        row: ChatRow,
        block: &crate::markdown_blocks::MarkdownBlock,
        cx: &mut Context<Self>,
    ) -> (ChatRow, bool) {
        if let ChatRow::Assistant {
            state,
            pushed,
            source,
            key,
            ..
        } = row
            && key == block.key
        {
            let next = block.render_source();
            let (state, changed) = push_text(state, pushed, &source, &next, cx);
            return (
                ChatRow::Assistant {
                    state,
                    pushed: next.len(),
                    source: next,
                    start: block.start,
                    key,
                    prefix_len: block.prefix_len(),
                    raw_len: block.source.len(),
                },
                changed,
            );
        }
        (Self::assistant_block(block, cx), true)
    }

    /// 与视图模型对齐。返回是否需要重绘。
    pub fn sync(&mut self, state: &AppState, cx: &mut Context<Self>) -> bool {
        self.labels = Labels::from_state(state);
        let thread = state.selected_thread();
        let thread_id = thread.map(|thread| thread.info.thread_id);
        let previous_len = self.rows.len();
        let switched = self.thread != thread_id;
        self.thread = thread_id;

        let Some(thread) = thread else {
            let changed = !self.rows.is_empty() || switched;
            self.rows.clear();
            if changed {
                self.scroller.update(cx, |scroller, cx| scroller.reset(0, cx));
            }
            return changed;
        };

        let mut rows: Vec<(RowId, ChatRow)> = Vec::with_capacity(thread.rows().len());
        let mut dirty: Vec<usize> = Vec::new();
        let mut created = false;
        let previous_rows: std::collections::HashMap<(RowId, u64), ChatRow> = self
            .rows
            .iter()
            .map(|(id, row)| ((*id, row_key(row)), row.clone()))
            .collect();

        let mut turn_footers = std::collections::HashMap::new();
        for entry in thread.rows() {
            let Some(turn_id) = entry.turn_id else { continue };
            let footer = turn_footers.entry(turn_id).or_insert((None, None, None));
            match &entry.kind {
                RowKind::AssistantText { .. } => footer.0 = Some(entry.id),
                RowKind::Usage {
                    output_tokens,
                    cost_usd,
                    ..
                } => footer.1 = Some((*output_tokens, *cost_usd)),
                RowKind::TurnEnd { .. } => footer.2 = Some(entry.id),
                _ => {}
            }
        }
        for entry in thread.rows() {
            if matches!(
                entry.kind,
                RowKind::Usage { .. }
                    | RowKind::TurnEnd {
                        outcome: TurnOutcome::Completed,
                        ..
                    }
            ) {
                continue;
            }
            if let Some(blocks) = thread.message_blocks(entry.id) {
                let active = blocks.active();
                for block in blocks
                    .frozen()
                    .iter()
                    .chain((!active.source.is_empty()).then_some(&active))
                {
                    let index = rows.len();
                    let (row, changed) = match previous_rows.get(&(entry.id, block.key)).cloned() {
                        Some(row) => self.refresh_assistant(row, block, cx),
                        None => {
                            created = true;
                            (Self::assistant_block(block, cx), true)
                        }
                    };
                    if changed {
                        dirty.push(index);
                    }
                    rows.push((entry.id, row));
                }
                if let Some((Some(last), usage, Some(footer_id))) = entry.turn_id.and_then(|id| turn_footers.get(&id))
                    && *last == entry.id
                {
                    let text = usage
                        .map(|(output, cost)| usage_text(state, None, output, cost))
                        .unwrap_or_default();
                    rows.push((
                        *footer_id,
                        ChatRow::Footer {
                            text,
                            assistant_id: entry.id,
                        },
                    ));
                    dirty.push(rows.len() - 1);
                }
                continue;
            }
            let index = rows.len();
            let reused = previous_rows.get(&(entry.id, 0)).cloned();
            match reused {
                Some(row) => {
                    let (row, changed) = self.refresh_row(row, &entry.kind, state, cx);
                    if changed {
                        dirty.push(index);
                    }
                    rows.push((entry.id, row));
                }
                None => {
                    created = true;
                    rows.push((entry.id, self.create_row(&entry.kind, state, cx)));
                    dirty.push(index);
                }
            }
        }

        let same_shape: Vec<_> = rows.iter().map(|(id, row)| (*id, row_key(row))).collect();
        let previous_shape: Vec<_> = self.rows.iter().map(|(id, row)| (*id, row_key(row))).collect();
        self.rows = rows;

        if !switched
            && !previous_shape.is_empty()
            && same_shape.len() > previous_shape.len()
            && same_shape.ends_with(&previous_shape)
        {
            let added = same_shape.len() - previous_shape.len();
            self.scroller.update(cx, |scroller, cx| {
                scroller.prepend(added, cx);
                scroller.remeasure_items(0..same_shape.len(), cx);
            });
            cx.notify();
            return true;
        }
        if switched {
            let len = self.rows.len();
            self.scroller.update(cx, |scroller, cx| scroller.reset(len, cx));
            cx.notify();
            return true;
        }
        if !same_shape.starts_with(&previous_shape) {
            let mut current = previous_shape;
            self.scroller.update(cx, |scroller, cx| {
                for (index, key) in same_shape.iter().enumerate() {
                    if current.get(index) == Some(key) {
                        continue;
                    }
                    if let Some(position) = current[index..].iter().position(|candidate| candidate == key) {
                        let end = index + position;
                        scroller.splice(index..end, 0, cx);
                        current.drain(index..end);
                    } else {
                        scroller.splice(index..index, 1, cx);
                        current.insert(index, *key);
                    }
                }
                if current.len() > same_shape.len() {
                    scroller.splice(same_shape.len()..current.len(), 0, cx);
                }
                if !dirty.is_empty() {
                    scroller.remeasure_items(dirty[0]..dirty[dirty.len() - 1] + 1, cx);
                }
            });
            cx.notify();
            return true;
        }
        if created || !dirty.is_empty() {
            if self.rows.len() > previous_len {
                let added = self.rows.len() - previous_len;
                self.scroller.update(cx, |scroller, cx| {
                    scroller.append(added, cx);
                });
            }
            if !dirty.is_empty() {
                self.scroller.update(cx, |scroller, cx| {
                    scroller.remeasure_items(dirty[0]..dirty[dirty.len() - 1] + 1, cx);
                });
            }
            cx.notify();
            return true;
        }
        false
    }

    /// 复用已有行：文本行按前缀增量推送，其余按需替换。
    fn refresh_row(&self, row: ChatRow, kind: &RowKind, state: &AppState, cx: &mut Context<Self>) -> (ChatRow, bool) {
        match (row, kind) {
            (
                ChatRow::Assistant {
                    state: view,
                    pushed,
                    source,
                    ..
                },
                RowKind::AssistantText { text },
            ) => {
                let (view, changed) = push_text(view, pushed, &source, text, cx);
                let pushed = text.len();
                (
                    ChatRow::Assistant {
                        state: view,
                        pushed,
                        source: text.clone(),
                        start: 0,
                        key: 0,
                        prefix_len: 0,
                        raw_len: text.len(),
                    },
                    changed,
                )
            }
            (
                ChatRow::Reasoning {
                    state: view,
                    pushed,
                    source,
                    expanded,
                },
                RowKind::Reasoning { text },
            ) => {
                let (view, changed) = push_text(view, pushed, &source, text, cx);
                let pushed = text.len();
                (
                    ChatRow::Reasoning {
                        state: view,
                        pushed,
                        source: text.clone(),
                        expanded,
                    },
                    changed,
                )
            }
            (
                ChatRow::Tool {
                    tool,
                    status,
                    input,
                    input_data,
                    output,
                    expanded,
                },
                RowKind::ToolCall {
                    tool: new_tool,
                    input: new_input,
                    status: new_status,
                    output: new_output,
                    ..
                },
            ) => {
                let input_changed = input_data != *new_input;
                let changed = status != *new_status || output != *new_output || tool != *new_tool || input_changed;
                (
                    ChatRow::Tool {
                        tool: new_tool.clone(),
                        status: *new_status,
                        input: if input_changed { format_json(new_input) } else { input },
                        input_data: if input_changed { new_input.clone() } else { input_data },
                        output: new_output.clone(),
                        expanded,
                    },
                    changed,
                )
            }
            (ChatRow::Permission { .. }, RowKind::Permission { .. })
            | (ChatRow::FileChange { .. }, RowKind::FileChange { .. })
            | (ChatRow::User { .. }, RowKind::UserMessage { .. })
            | (ChatRow::Note { .. }, RowKind::Usage { .. })
            | (ChatRow::Note { .. }, RowKind::TurnEnd { .. })
            | (ChatRow::Note { .. }, RowKind::Error { .. })
            | (ChatRow::Note { .. }, RowKind::Unknown { .. }) => {
                let fresh = self.create_row(kind, state, cx);
                (fresh, true)
            }
            // 行类型变化（极少见）：丢弃旧行重建。
            (_, kind) => (self.create_row(kind, state, cx), true),
        }
    }

    fn create_row(&self, kind: &RowKind, state: &AppState, cx: &mut Context<Self>) -> ChatRow {
        match kind {
            RowKind::UserMessage { text } => ChatRow::User { text: text.clone() },
            RowKind::AssistantText { text } => {
                let view = cx.new(|cx| TextViewState::markdown(text, cx).selectable(true));
                ChatRow::Assistant {
                    state: view,
                    pushed: text.len(),
                    source: text.clone(),
                    start: 0,
                    key: 0,
                    prefix_len: 0,
                    raw_len: text.len(),
                }
            }
            RowKind::Reasoning { text } => {
                let view = cx.new(|cx| TextViewState::markdown(text, cx).selectable(true));
                ChatRow::Reasoning {
                    state: view,
                    pushed: text.len(),
                    source: text.clone(),
                    expanded: false,
                }
            }
            RowKind::ToolCall {
                tool,
                input,
                status,
                output,
                ..
            } => ChatRow::Tool {
                tool: tool.clone(),
                status: *status,
                input: format_json(input),
                input_data: input.clone(),
                output: output.clone(),
                expanded: false,
            },
            RowKind::Permission {
                request_id,
                tool,
                input,
                decision,
                pending,
                resolved_elsewhere,
                expired,
            } => ChatRow::Permission {
                request_id: *request_id,
                tool: tool.clone(),
                input: format_json(input),
                decision: *decision,
                pending: *pending,
                resolved_elsewhere: *resolved_elsewhere,
                expired: *expired,
            },
            RowKind::FileChange { path, kind } => ChatRow::FileChange {
                path: path.clone(),
                kind: *kind,
            },
            RowKind::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            } => ChatRow::Note {
                text: usage_text(state, *input_tokens, *output_tokens, *cost_usd),
                tone: Tone::Muted,
            },
            RowKind::TurnEnd { outcome, reason } => ChatRow::Note {
                text: if *outcome == TurnOutcome::Completed {
                    String::new()
                } else {
                    turn_end_text(state, *outcome, reason.as_deref())
                },
                tone: match outcome {
                    TurnOutcome::Completed => Tone::Success,
                    TurnOutcome::Cancelled | TurnOutcome::Interrupted => Tone::Warning,
                    TurnOutcome::Failed => Tone::Danger,
                },
            },
            RowKind::Error { code, detail } => ChatRow::Note {
                text: error_text(state, code, detail.as_deref()),
                tone: Tone::Danger,
            },
            RowKind::Truncated {
                original_bytes,
                unavailable,
            } => ChatRow::Note {
                text: truncation_text(state, *original_bytes, *unavailable),
                tone: Tone::Warning,
            },
            RowKind::Unknown { type_name, .. } => ChatRow::Note {
                text: state.text_with("chat-unknown-event", &[("type", type_name.clone())]),
                tone: Tone::Muted,
            },
        }
    }

    /// 折叠/展开工具或推理行。
    pub fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some((_, row)) = self.rows.get_mut(index) else {
            return;
        };
        match row {
            ChatRow::Tool { expanded, .. } => *expanded = !*expanded,
            ChatRow::Reasoning { expanded, .. } => *expanded = !*expanded,
            _ => return,
        }
        self.scroller.update(cx, |scroller, cx| scroller.remeasure(cx));
        cx.notify();
    }
}

fn truncation_text(state: &AppState, original_bytes: Option<u64>, unavailable: bool) -> String {
    let key = match (unavailable, original_bytes) {
        (true, Some(_)) => "chat-event-unavailable-bytes",
        (true, None) => "chat-event-unavailable",
        (false, Some(_)) => "chat-event-truncated-bytes",
        (false, None) => "chat-event-truncated",
    };
    match original_bytes {
        Some(bytes) => state.text_with(key, &[("bytes", bytes.to_string())]),
        None => state.text(key),
    }
}

/// 用量行：数字来自协议，模板来自 Fluent。
fn usage_text(state: &AppState, input: Option<u64>, output: Option<u64>, cost: Option<f64>) -> String {
    state.text_with(
        "chat-usage",
        &[
            ("input", input.map(|value| value.to_string()).unwrap_or_default()),
            ("output", output.map(|value| value.to_string()).unwrap_or_default()),
            ("cost", cost.map(|cost| format!("${cost:.2}")).unwrap_or_default()),
        ],
    )
}

fn turn_end_text(state: &AppState, outcome: TurnOutcome, reason: Option<&str>) -> String {
    let key = match outcome {
        TurnOutcome::Completed => "chat-turn-completed",
        TurnOutcome::Cancelled => "chat-turn-cancelled",
        TurnOutcome::Failed => "chat-turn-failed",
        TurnOutcome::Interrupted => "chat-turn-interrupted",
    };
    let summary = state.text(key);
    match reason.filter(|reason| !reason.trim().is_empty()) {
        Some(reason) => state.text_with(
            "chat-turn-with-reason",
            &[("summary", summary), ("reason", reason.to_owned())],
        ),
        None => summary,
    }
}

/// 错误行：错误码映射为本地化文案；provider 的 detail 原样附加。
fn error_text(state: &AppState, code: &str, detail: Option<&str>) -> String {
    let summary = state.text_with("chat-error", &[("code", code.to_owned())]);
    match detail.filter(|detail| !detail.trim().is_empty()) {
        Some(detail) => state.text_with(
            "chat-error-detail",
            &[("summary", summary), ("detail", detail.to_owned())],
        ),
        None => summary,
    }
}

/// 把 `source` 相对 `pushed` 的增量推给 `TextViewState`。
fn push_text(
    state: Entity<TextViewState>,
    pushed: usize,
    previous: &str,
    source: &str,
    cx: &mut App,
) -> (Entity<TextViewState>, bool) {
    if source == previous {
        return (state, false);
    }
    let prefix_ok = source.len() >= pushed
        && pushed <= previous.len()
        && previous.as_bytes().get(..pushed).is_some()
        && source.starts_with(&previous[..pushed.min(previous.len())]);
    state.update(cx, |state, cx| {
        if prefix_ok && source.len() >= pushed {
            state.push_str(&source[pushed..], cx);
        } else {
            // 历史重放或内容被替换：整段替换。
            state.set_text(source, cx);
        }
    });
    (state, true)
}

pub fn format_json(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// 渲染整个聊天区。
pub fn render(chat: Entity<ChatRows>, state: &AppState, app: WeakEntity<AppView>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let scroller = chat.read(cx).scroller().clone();
    let app = app.clone();
    let renderer_chat = chat.clone();
    div()
        .size_full()
        .bg(theme.background)
        .text_color(theme.foreground)
        .when(chat.read(cx).is_empty(), |this| {
            this.child(
                v_flex().size_full().items_center().justify_center().child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(state.text("chat-empty")),
                ),
            )
        })
        .when(!chat.read(cx).is_empty(), |this| {
            this.child(
                MessageScroller::new("chat-rows", scroller, move |index, _, cx| {
                    let rows = renderer_chat.clone();
                    let Some((id, row)) = rows.read(cx).row(index) else {
                        return div().into_any_element();
                    };
                    render_row(index, id, row, rows.clone(), app.clone(), cx)
                })
                .with_row_style(StyleRefinement::default().pb(px(0.)))
                .with_jump_button_label(state.text("chat-jump-latest"))
                .into_any_element(),
            )
        })
}

/// 渲染单行。`window`/`cx` 由虚拟列表提供，这里只读快照数据。
fn render_row(
    index: usize,
    id: RowId,
    row: ChatRow,
    chat: Entity<ChatRows>,
    app: WeakEntity<AppView>,
    cx: &mut App,
) -> AnyElement {
    let labels = chat.read(cx).labels().clone();
    let theme = cx.theme();
    let app_for_prepaint = app.clone();
    let mut container = v_flex().w_full().max_w(px(760.)).mx_auto().min_w_0().gap_2().px_1();
    if index > 0 {
        let previous = chat.read(cx).row(index - 1).map(|(_, row)| row);
        container = if matches!(row, ChatRow::User { .. }) && matches!(previous, Some(ChatRow::Footer { .. })) {
            // The medium icon button makes the footer taller than its 12px text.
            // Account for that extra height so the visible gap remains 24px.
            container.pt(px(14.))
        } else if matches!(row, ChatRow::User { .. }) || matches!(previous, Some(ChatRow::User { .. })) {
            container.pt(px(24.))
        } else {
            container.pt(px(8.))
        };
    }
    let text_start = row_start(&row);
    let key = row_key(&row);
    let block_end = match &row {
        ChatRow::Assistant { start, raw_len, .. } => Some(start + raw_len),
        ChatRow::Reasoning {
            source, expanded: true, ..
        } => Some(source.len()),
        _ => None,
    };
    let text_end = match &row {
        ChatRow::Assistant {
            state,
            source,
            start,
            prefix_len,
            raw_len,
            ..
        } => {
            let rendered = state.read(cx).rendered_text();
            source
                .starts_with(rendered.source())
                .then_some(start + rendered.source().len().saturating_sub(*prefix_len).min(*raw_len))
        }
        ChatRow::Reasoning {
            state,
            source,
            expanded: true,
            ..
        } => {
            let rendered = state.read(cx).rendered_text();
            source.starts_with(rendered.source()).then_some(rendered.source().len())
        }
        _ => None,
    };

    container = match row {
        ChatRow::User { text } => container.child(
            h_flex().w_full().justify_end().child(
                div()
                    .max_w(relative(0.85))
                    .rounded(theme.radius_lg)
                    .bg(theme.secondary)
                    .text_color(theme.secondary_foreground)
                    .px_3()
                    .py_2()
                    .child(plain_lines(text)),
            ),
        ),
        ChatRow::Assistant { state, .. } => container.child(TextView::new(&state).selectable(true).stream_fade(true)),
        ChatRow::Footer { text, assistant_id } => {
            let app = app.clone();
            container.child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(div().text_size(px(12.)).text_color(theme.muted_foreground).child(text))
                    .child(
                        Button::new(("copy-assistant", assistant_id.0))
                            .ghost()
                            .icon(IconName::Copy)
                            .accessibility_label(labels.copy_message.clone())
                            .tooltip(labels.copy_message.clone())
                            .on_click(move |_, _, cx| {
                                if let Some(view) = app.upgrade() {
                                    view.update(cx, |view, cx| view.copy_assistant_message(assistant_id, cx));
                                }
                            }),
                    ),
            )
        }
        ChatRow::Reasoning { state, expanded, .. } => {
            let toggle = {
                let chat = chat.clone();
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    chat.update(cx, |chat, cx| chat.toggle(index, cx));
                }
            };
            container.child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        h_flex()
                            .id(("reasoning-toggle", id.0))
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .on_click(toggle)
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .text_color(theme.muted_foreground),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(labels.reasoning.clone()),
                            ),
                    )
                    .child(
                        Collapsible::new().open(expanded).content(
                            div()
                                .w_full()
                                .min_w_0()
                                .border_l_2()
                                .border_color(theme.border)
                                .pl_3()
                                .text_color(theme.muted_foreground)
                                .child(TextView::new(&state).selectable(true).stream_fade(true)),
                        ),
                    ),
            )
        }
        ChatRow::Tool {
            tool,
            status,
            input,
            output,
            expanded,
            ..
        } => {
            let toggle = {
                let chat = chat.clone();
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    chat.update(cx, |chat, cx| chat.toggle(index, cx));
                }
            };
            let (status_text, status_color) = match status {
                ToolStatus::Running => (labels.tool_running.clone(), theme.warning),
                ToolStatus::Completed => (labels.tool_completed.clone(), theme.success),
                ToolStatus::Failed => (labels.tool_failed.clone(), theme.danger),
            };
            let detail = v_flex()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(labels.tool_input.clone()),
                )
                .child(mono_block(input, theme))
                .when_some(output, |this, output| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(labels.tool_output.clone()),
                    )
                    .child(mono_block(output, theme))
                });
            container.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted)
                    .child(
                        h_flex()
                            .id(("tool-toggle", id.0))
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .cursor_pointer()
                            .on_click(toggle)
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .text_color(theme.muted_foreground),
                            )
                            .child(
                                Icon::new(gpui_kit::assets::IconName::SquareTerminal)
                                    .xsmall()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(div().flex_1().min_w_0().truncate().text_sm().child(tool))
                            .child(div().text_xs().text_color(status_color).child(status_text)),
                    )
                    .child(
                        Collapsible::new()
                            .open(expanded)
                            .content(div().w_full().min_w_0().px_3().pb_3().child(detail)),
                    ),
            )
        }
        ChatRow::Permission {
            request_id,
            tool,
            input,
            decision,
            pending,
            resolved_elsewhere,
            expired,
        } => {
            let settled = expired || decision.is_some() || pending.is_some();
            let app_for = app.clone();
            let button = |which: u64, label: String, content: PermissionDecision, variant: fn(Button) -> Button| {
                let app = app_for.clone();
                variant(
                    Button::new(("permission-decision", id.0 * 4 + which))
                        .label(label)
                        .disabled(settled)
                        .on_click(move |_, _, cx| {
                            if let Some(view) = app.upgrade() {
                                view.update(cx, |view, cx| view.respond_permission(request_id, content, cx));
                            }
                        }),
                )
            };
            let verdict = if let Some(decision) = decision {
                Some(match decision {
                    PermissionDecision::Allow => labels.permission_approved.clone(),
                    PermissionDecision::AllowForSession => labels.permission_approved_session.clone(),
                    PermissionDecision::Deny => labels.permission_denied.clone(),
                })
            } else if expired {
                Some(labels.permission_expired.clone())
            } else if resolved_elsewhere {
                Some(labels.permission_resolved_elsewhere.clone())
            } else if pending.is_some() {
                Some(labels.permission_pending.clone())
            } else {
                None
            };
            container.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.warning)
                    .bg(theme.muted)
                    .p_3()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::CircleAlert).small().text_color(theme.warning))
                            .child(div().text_sm().font_semibold().child(tool)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(labels.permission_input.clone()),
                    )
                    .child(mono_block(input, theme))
                    .when_some(verdict, |this, verdict| {
                        this.child(div().text_xs().text_color(theme.muted_foreground).child(verdict))
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(button(
                                0,
                                labels.permission_allow.clone(),
                                PermissionDecision::Allow,
                                |button| button.primary(),
                            ))
                            .child(button(
                                1,
                                labels.permission_allow_session.clone(),
                                PermissionDecision::AllowForSession,
                                |button| button.outline(),
                            ))
                            .child(button(
                                2,
                                labels.permission_deny.clone(),
                                PermissionDecision::Deny,
                                |button| button.danger(),
                            )),
                    ),
            )
        }
        ChatRow::FileChange { path, kind } => {
            let (mark, color) = match kind {
                FileChangeKind::Add => ("+", theme.success),
                FileChangeKind::Modify => ("~", theme.warning),
                FileChangeKind::Delete => ("-", theme.danger),
            };
            container.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .text_color(color)
                            .font_family(theme.mono_font_family.clone())
                            .child(mark),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .child(path),
                    ),
            )
        }
        ChatRow::Note { text, tone } => {
            let color = match tone {
                Tone::Muted => theme.muted_foreground,
                Tone::Success => theme.success,
                Tone::Warning => theme.warning,
                Tone::Danger => theme.danger,
            };
            container.when(!text.is_empty(), |this| {
                this.child(div().w_full().text_xs().text_color(color).child(text))
            })
        }
    };

    container
        .id(SharedString::from(format!("chat-row-{}-{key}", id.0)))
        .on_prepaint(move |bounds, _, cx| {
            if bounds.size.width > px(0.) && bounds.size.height > px(0.) {
                let now = Instant::now();
                cx.defer(move |cx| {
                    if let Some(view) = app_for_prepaint.upgrade() {
                        view.update(cx, |view, _| {
                            view.mark_row_visible(id, now, text_start, block_end, text_end)
                        });
                    }
                });
            }
        })
        .into_any_element()
}

/// 等宽代码块：保留原始文本，不做翻译。
fn mono_block(text: String, theme: &Theme) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .rounded(theme.radius / 2.)
        .bg(theme.secondary)
        .p_2()
        .font_family(theme.mono_font_family.clone())
        .text_xs()
        .child(text)
}

/// 用户消息按行显示，保留原文的换行。
fn plain_lines(text: String) -> impl IntoElement {
    v_flex()
        .w_full()
        .min_w_0()
        .text_sm()
        .children(plain_lines_text(&text).into_iter().map(|line| {
            div()
                .w_full()
                .min_w_0()
                .when(line.is_empty(), |this| this.child(" "))
                .when(!line.is_empty(), |this| this.child(line))
        }))
}

/// 按行拆分（空行保留），便于测试与渲染共用一套规则。
fn plain_lines_text(text: &str) -> Vec<String> {
    text.split('\n').map(|line| line.to_owned()).collect()
}

#[cfg(test)]
mod tests {
    // 不用 `super::*` glob：父模块里的 `use gpui_kit::*` 会连带引入它的 `test`
    // 宏，与内建 `#[test]` 属性冲突。
    use super::{format_json, plain_lines_text, truncation_text, turn_end_text, usage_text};
    use crate::backend::{MockBackend, MockOptions, MockScript};
    use crate::state::AppState;
    use regia_protocol::event::TurnOutcome;
    use serde_json::json;
    use std::sync::Arc;

    #[gpui_kit::test]
    fn history_prepend_preserves_block_anchor_and_tail_follow(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        use regia_protocol::event::{Event, EventPayload};
        use regia_protocol::methods::{ThreadInfo, ThreadStatus};
        use regia_protocol::{EventEnvelope, ThreadId, TurnId};

        cx.update(gpui_kit::init);
        let rows = cx.new(super::ChatRows::new);
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(crate::state::UiEvent::Threads(vec![ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id,
            provider: "claude_code".into(),
            cwd: "/tmp".into(),
            title: None,
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: 0,
            last_activity_ms: 0,
            last_thread_seq: 0,
        }]));
        let event = |sequence, payload| EventEnvelope {
            host_seq: sequence,
            thread_id,
            thread_seq: sequence,
            turn_id: Some(turn_id),
            ts_ms: 0,
            event: Event::from(payload),
        };
        state.apply_notification(crate::backend::Notification::Event(Box::new(event(
            2,
            EventPayload::TextDelta {
                text: "line\n".repeat(1_200),
            },
        ))));
        cx.update(|cx| {
            rows.update(cx, |rows, cx| {
                rows.sync(&state, cx);
            })
        });
        let scroller = cx.read(|cx| rows.read(cx).scroller().clone());
        cx.update(|cx| scroller.update(cx, |scroll, cx| assert!(scroll.scroll_to_item(1, cx))));
        let before = cx.read(|cx| scroller.read(cx).logical_scroll_top().item_ix);
        state.apply_ui_event(crate::state::UiEvent::History {
            thread_id,
            from_seq: 1,
            events: vec![event(1, EventPayload::UserMessage { text: "earlier".into() })],
        });
        cx.update(|cx| {
            rows.update(cx, |rows, cx| {
                rows.sync(&state, cx);
            })
        });
        let after = cx.read(|cx| scroller.read(cx).logical_scroll_top().item_ix);
        assert_eq!(after, before + 1);
        cx.update(|cx| scroller.update(cx, |scroll, cx| scroll.scroll_to_end(cx)));
        assert!(cx.read(|cx| scroller.read(cx).is_following_tail()));
    }

    #[gpui_kit::test]
    fn complex_history_insert_preserves_existing_block_anchor(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        use regia_protocol::event::{Event, EventPayload};
        use regia_protocol::methods::{ThreadInfo, ThreadStatus};
        use regia_protocol::{EventEnvelope, ThreadId, TurnId};

        cx.update(gpui_kit::init);
        let rows = cx.new(super::ChatRows::new);
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _) = AppState::new(backend);
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(crate::state::UiEvent::Threads(vec![ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id,
            provider: "claude_code".into(),
            cwd: "/tmp".into(),
            title: None,
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: 0,
            last_activity_ms: 0,
            last_thread_seq: 0,
        }]));
        let event = |sequence, text: String| EventEnvelope {
            host_seq: sequence,
            thread_id,
            thread_seq: sequence,
            turn_id: Some(turn_id),
            ts_ms: 0,
            event: Event::from(EventPayload::TextDelta { text }),
        };
        state.apply_notification(crate::backend::Notification::Event(Box::new(event(
            2,
            "line\n".repeat(1_200),
        ))));
        cx.update(|cx| {
            rows.update(cx, |rows, cx| {
                rows.sync(&state, cx);
            })
        });
        let scroller = cx.read(|cx| rows.read(cx).scroller().clone());
        cx.update(|cx| scroller.update(cx, |scroll, cx| assert!(scroll.scroll_to_item(1, cx))));
        let old_key = cx.read(|cx| {
            let rows = rows.read(cx);
            let (id, row) = &rows.rows[1];
            (*id, super::row_key(row))
        });
        state.apply_ui_event(crate::state::UiEvent::History {
            thread_id,
            from_seq: 1,
            events: vec![event(1, "earlier\n\n```rust\nlet value = 1;\n".into())],
        });
        cx.update(|cx| {
            rows.update(cx, |rows, cx| {
                rows.sync(&state, cx);
            })
        });
        let anchored = cx.read(|cx| {
            let index = scroller.read(cx).logical_scroll_top().item_ix;
            let rows = rows.read(cx);
            let (id, row) = &rows.rows[index];
            (*id, super::row_key(row))
        });
        assert_eq!(anchored, old_key);
    }

    fn state() -> AppState {
        let backend = Arc::new(MockBackend::spawn(MockOptions::instant(MockScript::TextOnly)));
        let (mut state, _rx) = AppState::new(backend);
        state.set_language(crate::i18n::Language::En);
        state
    }

    #[gpui_kit::test]
    fn completed_turn_has_one_footer_after_all_assistant_blocks(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        use regia_protocol::event::{Event, EventPayload};
        use regia_protocol::methods::{ThreadInfo, ThreadStatus};
        use regia_protocol::{EventEnvelope, ThreadId, TurnId};

        cx.update(gpui_kit::init);
        let rows = cx.new(super::ChatRows::new);
        let mut state = state();
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(crate::state::UiEvent::Threads(vec![ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id,
            provider: "fake".into(),
            cwd: "/tmp".into(),
            title: None,
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: 0,
            last_activity_ms: 0,
            last_thread_seq: 0,
        }]));
        let payloads = [
            EventPayload::UserMessage {
                text: "question".into(),
            },
            EventPayload::TextDelta {
                text: "paragraph\n\n".repeat(400),
            },
            EventPayload::Usage {
                input_tokens: Some(4),
                output_tokens: Some(232),
                cost_usd: Some(0.2528),
            },
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Completed,
                reason: None,
            },
        ];
        for (index, payload) in payloads.into_iter().enumerate() {
            let seq = index as u64 + 1;
            state.apply_notification(crate::backend::Notification::Event(Box::new(EventEnvelope {
                host_seq: seq,
                thread_id,
                thread_seq: seq,
                turn_id: Some(turn_id),
                ts_ms: 0,
                event: Event::from(payload),
            })));
        }
        cx.update(|cx| {
            rows.update(cx, |rows, cx| {
                rows.sync(&state, cx);
            })
        });
        cx.read(|cx| {
            let rows = rows.read(cx);
            let footers: Vec<_> = rows
                .rows
                .iter()
                .enumerate()
                .filter_map(|(index, (_, row))| match row {
                    super::ChatRow::Footer { text, .. } => Some((index, text)),
                    _ => None,
                })
                .collect();
            assert_eq!(footers.len(), 1);
            assert_eq!(footers[0].0 + 1, rows.rows.len());
            assert!(footers[0].1.contains("232"));
            assert!(footers[0].1.contains("$0.25"));
            assert!(
                rows.rows
                    .iter()
                    .filter(|(_, row)| matches!(row, super::ChatRow::Assistant { .. }))
                    .count()
                    > 1
            );
            assert!(
                !rows
                    .rows
                    .iter()
                    .any(|(_, row)| matches!(row, super::ChatRow::Note { .. }))
            );
        });
    }

    #[test]
    fn json_is_pretty_printed() {
        let text = format_json(&json!({"command": "ls"}));
        assert!(text.contains("\"command\""));
        assert!(text.contains('\n'), "pretty output is multi-line");
    }

    #[test]
    fn usage_line_is_localized() {
        let text = usage_text(&state(), Some(10), Some(20), Some(0.5));
        assert!(text.contains("20"), "{text}");
        assert!(text.contains("0.50"), "{text}");
    }

    #[test]
    fn truncation_and_unavailable_copy_is_localized() {
        let mut state = state();
        assert!(truncation_text(&state, Some(4096), false).contains("4096"));
        assert!(truncation_text(&state, None, true).contains("unavailable"));
        state.set_language(crate::i18n::Language::ZhCn);
        assert!(truncation_text(&state, Some(4096), false).contains("截断"));
        assert!(truncation_text(&state, None, true).contains("无法显示"));
    }

    #[test]
    fn turn_end_copy_differs_per_outcome() {
        let state = state();
        let texts: Vec<String> = [
            TurnOutcome::Completed,
            TurnOutcome::Cancelled,
            TurnOutcome::Failed,
            TurnOutcome::Interrupted,
        ]
        .into_iter()
        .map(|outcome| turn_end_text(&state, outcome, None))
        .collect();
        let unique: std::collections::HashSet<_> = texts.iter().collect();
        assert_eq!(unique.len(), texts.len());
        assert!(texts.iter().all(|text| !text.is_empty()));
    }

    #[gpui_kit::test]
    fn history_before_truncated_row_preserves_scroll_anchor(cx: &mut gpui_kit::TestAppContext) {
        use crate::backend::Notification;
        use crate::state::UiEvent;
        use gpui_kit::{AppContext as _, ListOffset, px};
        use regia_protocol::methods::{ThreadInfo, ThreadStatus};
        use regia_protocol::{Event, EventEnvelope, EventPayload, ThreadId, TurnId};
        cx.update(gpui_kit::init);
        let mut state = state();
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        state.apply_ui_event(UiEvent::Threads(vec![ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id,
            provider: "fake".into(),
            cwd: "/tmp".into(),
            title: None,
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: 0,
            last_activity_ms: 0,
            last_thread_seq: 0,
        }]));
        let mut event = EventEnvelope {
            host_seq: 2,
            thread_id,
            thread_seq: 2,
            turn_id: Some(turn_id),
            ts_ms: 2,
            event: Event::from(EventPayload::TextDelta { text: "partial".into() }),
        };
        event.event.truncated = Some(true);
        state.apply_notification(Notification::Event(Box::new(event)));
        let chat = cx.update(|cx| cx.new(super::ChatRows::new));
        cx.update(|cx| {
            chat.update(cx, |chat, cx| {
                chat.sync(&state, cx);
            })
        });
        let scroller = cx.update(|cx| chat.read(cx).scroller().clone());
        let before = cx.update(|cx| {
            scroller.update(cx, |scroll, cx| {
                assert!(scroll.scroll_to_offset(
                    ListOffset {
                        item_ix: 1,
                        offset_in_item: px(0.)
                    },
                    cx
                ))
            });
            let anchor = scroller.read(cx).logical_scroll_top();
            (chat.read(cx).row(anchor.item_ix).unwrap().0, anchor)
        });
        let old = EventEnvelope {
            host_seq: 1,
            thread_id,
            thread_seq: 1,
            turn_id: None,
            ts_ms: 1,
            event: Event::from(EventPayload::UserMessage { text: "old".into() }),
        };
        state.apply_ui_event(UiEvent::History {
            thread_id,
            events: vec![old],
            from_seq: 1,
        });
        cx.update(|cx| {
            chat.update(cx, |chat, cx| {
                chat.sync(&state, cx);
            })
        });
        cx.update(|cx| {
            let after = scroller.read(cx).logical_scroll_top();
            assert_eq!(after.item_ix, before.1.item_ix + 1);
            assert_eq!(after.offset_in_item, before.1.offset_in_item);
            assert_eq!(chat.read(cx).row(after.item_ix).unwrap().0, before.0);
        });
    }

    #[test]
    fn multiline_user_text_keeps_every_line() {
        // 渲染层按行拆分；这里只验证拆分结果与输入行数一致。
        let lines = plain_lines_text("a\n\nb");
        assert_eq!(lines, vec!["a", "", "b"]);
    }
}
