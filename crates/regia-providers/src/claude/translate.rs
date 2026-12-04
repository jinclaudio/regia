//! Claude Code 原生帧 → 统一事件的状态机。
//!
//! 该层不持有进程或异步资源，只把一帧帧 JSON 转变为 [`Output`]（写事件 / 回写控制帧），
//! 因此录制的 fixtures 可以完整回放，离线断言统一事件序列。
//!
//! # 回合生命周期（唯一的状态机）
//!
//! 回合槽位由 [`Lifecycle`] 表达，所有转移只在 `begin_turn` / `begin_cancel` /
//! `apply_result` / `apply_receipt` / `on_eof` 五个入口集中发生：
//!
//! | 当前状态 | 输入 | 新状态 | 附带动作 |
//! |---|---|---|---|
//! | `Idle` | `begin_turn(B)` | `Running(B, interrupt=None)` | 登记回合 |
//! | `Running(A, None)` | `begin_cancel(A)` | `Running(A, Some(irq))` | 返回 interrupt 帧 |
//! | `Running(A, _)` | `begin_turn(B)` | `Running(A, _)` | `TurnInProgress{A}` |
//! | `Running(A, _)` | `result(A)` 无中断 | `Idle` | `TurnEnd{原终态}` |
//! | `Running(A, None)` | `result(A)` | `Idle` | `TurnEnd{原终态}` |
//! | `Running(A, Some(irq))` | `result(A)`，已收回执 | `Idle` | 回执 success 且 result 证明中断 → `Cancelled`，否则原终态 |
//! | `Running(A, Some(irq))` | `result(A)`，无回执 | `Unwinding(A, outcome)` | `TurnEnd{原终态}`（不得是 Cancelled） |
//! | `Unwinding(A, _)` | `control_response(irq)`（success 或 error） | `Idle` | 槽位释放 |
//! | `Unwinding(A, _)` | 回执超时 | `Idle` | 会话级 `Error{interrupt_unacknowledged}` + 关闭 |
//! | `Unwinding(A, _)` | `on_eof` | `Idle` | 会话级 `Error(agent_crashed)`，**不补发 `TurnEnd`** |
//! | `Running/Unwinding(A)` | `begin_turn(B)` | 不变 | `TurnInProgress{A}` |
//! | `Idle` / `Unwinding` | `result`（迟到的） | 不变 | `NativeEvent{turn_id=A}`，不产生 TurnEnd |
//! | `Running(A, _)` | `on_eof` | `Idle` | `Error(agent_crashed)` + 该回合唯一 `TurnEnd{Failed}` |
//!
//! 规则要点：
//!
//! - 槽位只在「A 的 `result` 已提交」且「A 的 interrupt 已收到回执（success 或 error）」
//!   同时满足时释放。回执缺失时停在 `Unwinding`，B 的 `send` 一律 `TurnInProgress`。
//! - 中断确认只认与 interrupt 的 `request_id` 匹配且 `subtype: "success"` 的
//!   `control_response`；`error` 回执不算确认，`cancel_turn` 返回结构化错误。
//! - 终态 `Cancelled` 需要「回执 success」且「result **正向证明**是中断」：
//!   `is_error: true`、`subtype: "error_during_execution"`，且 `terminal_reason` 为
//!   `aborted_streaming` / `aborted_tools`（Claude Code 2.1.335 中断收尾的特征，见
//!   `interrupt.jsonl`）。`terminal_reason` 缺失或取到其它值（`max_turns` / `api_error` …）
//!   一律不算：普通 `error_during_execution` 保留 `Failed`。
//! - 自然 success / `error_max_turns` 等保留原终态，`cancel_turn` 返回 `TurnNotRunning`。
//! - 迟到（已结束回合之后、下一回合开始之前）的 result / 输出一律归属 A，
//!   result 只保留为 `NativeEvent`，绝不归给 B、也绝不产生第二个 TurnEnd。
//!
//! # 权限
//!
//! `control_request` / `can_use_tool` 变成 `PermissionRequest`，回写 `control_response`。
//! `AllowForSession` 只在原生 `permission_suggestions` **逐项严格匹配协议定义**且全部
//! `destination: "session"` 时接受（见 [`super::wire::SuggestionSet`]）；否则返回
//! `UnsupportedWithReason` 并保留待决请求，仍可改用 `Allow` / `Deny`。
//!
//! CLI 可以撤回尚未回应的审批（`control_cancel_request`，实测：中断一个正在等待审批的
//! 回合时先于 `result` 到达）。撤回按**原生 `request_id`** 精确定位待决请求，立即使其
//! 失效并产生 `PermissionResolved{Deny}`——协议没有「撤回/过期」枚举，`Deny` 是唯一
//! 不会冒充用户批准的现有表示，且不产生回写帧。此后再 `respond` 同一请求返回
//! `AlreadyDecided`（不会返回 `Ok`，也不会发出 `PermissionResolved{Allow}`）。
//!
//! # 归属
//!
//! 迟到帧按**原生标识**登记归属：`hook_id`（`system/hook_started` 与 `hook_response`
//! 共享）、`api_message_id` / `message.id`、`tool_use_id`。同一 ID 的后续帧沿用首次登记
//! 的回合，即使该回合已经结束、新回合已经开始。归属不明（没有任何已登记标识）且晚于
//! 回合结束的帧作为**会话级** `NativeEvent`（`turn_id: None`），绝不冒充下一回合的输出。
//!
//! # 未知帧
//!
//! 只有严格通过白名单结构体校验的骨架帧被丢弃；其余帧（含带未知嵌套内容块的
//! `assistant` / `user` 帧）整帧作为 `NativeEvent` 保留。

use crate::event::{AdapterEvent, NativeEvent};
use crate::{Capabilities, Capability, ProviderError};
use regia_protocol::event::{EventPayload, PermissionDecision, ToolStatus, TurnOutcome};
use regia_protocol::ids::{NativeSessionId, PermissionRequestId, TurnId};
use serde_json::{Value, json};
use std::collections::HashMap;

use super::wire::{Classified, ContentBlock, PROVIDER_ID, PermissionAsk, ResultOutcome, SuggestionSet, UsageInfo};

/// 翻译层的产物：需要发出的事件，或需要写回 Claude Code stdin 的控制帧。
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Event(Box<AdapterEvent>),
    Write(Value),
}

impl Output {
    fn event(event: AdapterEvent) -> Self {
        Self::Event(Box::new(event))
    }
}

/// 已登记的一次 interrupt。
#[derive(Debug, Clone, PartialEq)]
struct Interrupt {
    request_id: String,
    /// `Some(true)` = CLI 回执 success，`Some(false)` = 回执 error（拒绝），`None` = 无回执。
    receipt: Option<bool>,
}

/// 回合槽位的唯一状态。
#[derive(Debug, Clone, PartialEq)]
enum Lifecycle {
    /// 空闲：没有回合占用槽位。
    Idle,
    /// A 进行中，`result` 尚未到达。
    Running { turn: TurnId, interrupt: Option<Interrupt> },
    /// A 的 `result` 已提交终态，但其 interrupt 仍无回执：槽位保持占用。
    Unwinding {
        turn: TurnId,
        outcome: TurnOutcome,
        interrupt: Interrupt,
    },
}

/// 取消的推进状态。由适配层的 `cancel_turn` 轮询。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelStatus {
    /// 尚未收到该回合的 `result`：取消仍在进行，终态未知。
    Pending,
    /// 该回合已以 `Cancelled` 结束，`cancel_turn` 可以返回 `Ok`。
    Cancelled,
    /// 该回合已结束，但终态不是取消（回执前到达自然完成/普通错误，或 result 不足以
    /// 证明中断）。`cancel_turn` 必须返回结构化错误，不得返回 `Ok`。
    Finished(TurnOutcome),
    /// CLI 明确回执 `control_response/error`：中断被拒绝，回合仍在运行。
    /// `cancel_turn` 必须返回结构化错误。
    Rejected,
    /// 进程在确认前退出：按崩溃处理。
    Crashed,
    /// 没有与该回合关联的取消记录（调用方错误）。
    Unknown,
}

/// `begin_cancel` 的结果：需要写回的 interrupt 帧（重复请求时为 `None`）。
#[derive(Debug, Clone, PartialEq)]
pub struct CancelStart {
    pub turn_id: TurnId,
    /// `None` 表示同一回合已经请求过取消（幂等）。
    pub frame: Option<Value>,
}

/// 待回应的原生权限请求。
#[derive(Debug, Clone)]
struct PendingAsk {
    turn_id: Option<TurnId>,
    ask: PermissionAsk,
}

/// 一次取消的完整记录，跨「请求 → 回执 → 终态」保留，供 `cancel_status` 查询。
#[derive(Debug, Clone)]
struct CancelRecord {
    turn_id: TurnId,
    /// 该回合 `result` 提交的终态。
    finished: Option<TurnOutcome>,
    /// 进程在终态之前退出。
    crashed: bool,
    /// 中断被 CLI 明确拒绝（`control_response/error`），回合仍在运行。
    rejected: bool,
}

/// 帧翻译状态机。
#[derive(Debug)]
pub struct Translator {
    native_id: Option<NativeSessionId>,
    /// 已发出过 `NativeSessionAssigned`（或恢复会话时已知 id），之后的 init 帧不再重复上报。
    announced: bool,
    lifecycle: Lifecycle,
    /// 最近一次已提交终态的回合：迟到帧归属到它，绝不归给下一回合。
    last_finished: Option<TurnId>,
    pending: HashMap<PermissionRequestId, PendingAsk>,
    /// 原生审批 id → 我们的请求 id（撤回帧只带原生 id）。
    native_asks: HashMap<String, PermissionRequestId>,
    /// 原生标识（`hook_id` / `api_message_id` / `message.id` / `tool_use_id`）→ 首次归属的回合。
    owners: HashMap<String, Option<TurnId>>,
    /// **只**由 `assistant` 快照登记的 `tool_use` 调用 id → 归属回合。
    ///
    /// `FileChange` 门禁只用这个集合：审批帧（`can_use_tool`）的 `tool_use_id` 只用于帧
    /// 归属，绝不等于「本回合观察到该工具调用」（审批可能在快照之前、也可能来自别的来源）。
    observed_calls: HashMap<String, Option<TurnId>>,
    /// 最近一次取消的完整记录。
    cancel: Option<CancelRecord>,
    /// 本轮已用增量表达过文本的消息 id：`assistant` 快照里的同一段文本不再重复上报。
    text_done: Option<String>,
}

impl Default for Translator {
    fn default() -> Self {
        Self::new()
    }
}

impl Translator {
    pub fn new() -> Self {
        Self {
            native_id: None,
            announced: false,
            lifecycle: Lifecycle::Idle,
            last_finished: None,
            pending: HashMap::new(),
            native_asks: HashMap::new(),
            owners: HashMap::new(),
            observed_calls: HashMap::new(),
            cancel: None,
            text_done: None,
        }
    }

    /// 恢复既有原生会话：id 已知，因此初始化帧不再产生分配事件。
    pub fn resumed(native_id: NativeSessionId) -> Self {
        Self {
            native_id: Some(native_id),
            announced: true,
            ..Self::new()
        }
    }

    pub fn native_session_id(&self) -> Option<NativeSessionId> {
        self.native_id.clone()
    }

    /// 当前占用槽位的回合：`Running` 或 `Unwinding`。
    pub fn active_turn(&self) -> Option<TurnId> {
        match &self.lifecycle {
            Lifecycle::Idle => None,
            Lifecycle::Running { turn, .. } | Lifecycle::Unwinding { turn, .. } => Some(*turn),
        }
    }

    /// 是否停在「result 已到、interrupt 回执未到」的状态（适配层据此设置回执超时）。
    pub fn awaiting_receipt(&self) -> bool {
        matches!(self.lifecycle, Lifecycle::Unwinding { .. })
    }

    /// 登记回合。已有回合占用槽位（含 `Unwinding`）时返回 `TurnInProgress`。
    pub fn begin_turn(&mut self, turn_id: TurnId) -> Result<(), ProviderError> {
        if let Some(active) = self.active_turn() {
            return Err(ProviderError::TurnInProgress { turn_id: active });
        }
        self.lifecycle = Lifecycle::Running {
            turn: turn_id,
            interrupt: None,
        };
        self.text_done = None;
        // 上一回合观察到的工具调用不再有用（门禁还要求 turn_id == active），清掉以免长期会话无界增长。
        self.observed_calls.clear();
        Ok(())
    }

    /// 撤回回合登记（写入 stdin 失败时回滚，避免会话卡在「进行中」）。
    pub fn abort_turn(&mut self, turn_id: TurnId) {
        if self.active_turn() == Some(turn_id) {
            self.lifecycle = Lifecycle::Idle;
            self.retain_asks(|ask| ask.turn_id != Some(turn_id));
        }
    }

    /// 请求取消。仅当目标仍是当前运行中的回合时返回 `Ok`，并给出要写回的中断帧。
    ///
    /// 同一回合重复请求是幂等的（`frame` 为 `None`），不会重复发中断。
    /// result 已提交（`Unwinding` 或已结束）时返回 `TurnNotRunning`：取消已经太晚。
    pub fn begin_cancel(&mut self, turn_id: Option<TurnId>) -> Result<CancelStart, ProviderError> {
        let Lifecycle::Running { turn, interrupt: slot } = &mut self.lifecycle else {
            return Err(match turn_id {
                Some(turn_id) => ProviderError::TurnNotRunning { turn_id },
                None => ProviderError::NoActiveTurn,
            });
        };
        if let Some(expected) = turn_id
            && expected != *turn
        {
            return Err(ProviderError::TurnNotRunning { turn_id: expected });
        }
        let target = *turn;
        if let Some(existing) = slot {
            if existing.receipt != Some(false) {
                // 中断已在途（或已确认）：不重复写入。
                return Ok(CancelStart {
                    turn_id: target,
                    frame: None,
                });
            }
            // 上一次中断被 CLI 明确拒绝：允许重新请求一次。
            if let Some(record) = self.cancel.as_mut()
                && record.turn_id == target
            {
                record.rejected = false;
            }
        }
        let request_id = format!("regia-interrupt-{}", PermissionRequestId::new());
        *slot = Some(Interrupt {
            request_id: request_id.clone(),
            receipt: None,
        });
        self.cancel = Some(CancelRecord {
            turn_id: target,
            finished: None,
            crashed: false,
            rejected: false,
        });
        Ok(CancelStart {
            turn_id: target,
            frame: Some(json!({
                "type": "control_request",
                "request_id": request_id,
                "request": { "subtype": "interrupt" },
            })),
        })
    }

    /// 撤回刚登记的取消（interrupt 帧没能入队时）。
    pub fn abort_cancel(&mut self, turn_id: TurnId) {
        if let Lifecycle::Running { turn, interrupt } = &mut self.lifecycle
            && *turn == turn_id
        {
            *interrupt = None;
        }
        if self.cancel.as_ref().map(|record| record.turn_id) == Some(turn_id) {
            self.cancel = None;
        }
    }

    /// 取消的推进状态。`cancel_turn` 只在 [`CancelStatus::Cancelled`] 时返回 `Ok`。
    pub fn cancel_status(&self, turn_id: TurnId) -> CancelStatus {
        let Some(record) = self.cancel.as_ref().filter(|record| record.turn_id == turn_id) else {
            return CancelStatus::Unknown;
        };
        match record.finished {
            Some(TurnOutcome::Cancelled) => CancelStatus::Cancelled,
            Some(outcome) => CancelStatus::Finished(outcome),
            None if record.crashed => CancelStatus::Crashed,
            None if record.rejected => CancelStatus::Rejected,
            None => CancelStatus::Pending,
        }
    }

    /// 回应用户决定。请求不存在、已被回应或已随回合终止失效时返回 `AlreadyDecided`。
    ///
    /// `AllowForSession` 只有在原生 `permission_suggestions` 逐项严格匹配协议定义、且全部
    /// 指向会话作用域时才接受；否则返回 `UnsupportedWithReason`，请求保持待决，用户仍可
    /// 改为 `Allow` 或 `Deny`。
    pub fn respond(
        &mut self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    ) -> Result<Vec<Output>, ProviderError> {
        let Some(pending) = self.pending.get(&request_id) else {
            return Err(ProviderError::AlreadyDecided { request_id });
        };
        let response = match decision {
            PermissionDecision::Deny => json!({
                "behavior": "deny",
                "message": "denied_by_user",
            }),
            PermissionDecision::Allow => json!({
                "behavior": "allow",
                "updatedInput": pending.ask.input.clone(),
            }),
            PermissionDecision::AllowForSession => {
                let permissions = match &pending.ask.parsed_suggestions {
                    SuggestionSet::Supported {
                        items,
                        session_scoped: true,
                    } => items.clone(),
                    SuggestionSet::Supported { .. } => {
                        return Err(ProviderError::UnsupportedWithReason {
                            capability: Capability::PermissionRequests,
                            reason: "request carries permission suggestions that are not session-scoped".to_owned(),
                        });
                    }
                    SuggestionSet::Empty => {
                        return Err(ProviderError::UnsupportedWithReason {
                            capability: Capability::PermissionRequests,
                            reason: "request carries no applicable session-scoped permission suggestions".to_owned(),
                        });
                    }
                    SuggestionSet::Unsupported => {
                        return Err(ProviderError::UnsupportedWithReason {
                            capability: Capability::PermissionRequests,
                            reason: "request carries permission suggestions outside the native protocol shape"
                                .to_owned(),
                        });
                    }
                };
                json!({
                    "behavior": "allow",
                    "updatedInput": pending.ask.input.clone(),
                    "updatedPermissions": permissions,
                })
            }
        };
        let pending = self.pending.remove(&request_id).expect("checked above");
        let frame = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": pending.ask.request_id,
                "response": response,
            },
        });
        let resolved = AdapterEvent::new(
            pending.turn_id,
            EventPayload::PermissionResolved { request_id, decision },
            Some(NativeEvent::new(PROVIDER_ID, frame.clone())),
        );
        Ok(vec![Output::event(resolved), Output::Write(frame)])
    }

    /// 处理一帧原生 JSON。回合生命周期帧走集中转移，其余帧按当前归属上报。
    pub fn on_frame(&mut self, raw: Value) -> Vec<Output> {
        match super::wire::classify(&raw) {
            Classified::ControlResponse { request_id, success } => self.apply_receipt(request_id.as_deref(), success),
            Classified::ApprovalWithdrawn { request_id } => self.apply_withdrawal(&request_id),
            Classified::Result {
                outcome,
                subtype,
                usage,
                interrupted,
            } => self.apply_result(outcome, subtype, usage, interrupted, raw),
            other => self.apply_event(other, raw),
        }
    }

    /// 非生命周期帧：会话级 init、增量、工具调用/结果、权限请求、未知帧。
    fn apply_event(&mut self, classified: Classified, raw: Value) -> Vec<Output> {
        match classified {
            Classified::SessionInit { session_id } => self.on_init(session_id, raw),
            Classified::TextDelta { message_id, text } => {
                let turn_id = self.frame_owner(&raw, message_id.as_deref());
                if message_id.is_some() {
                    self.text_done = message_id;
                }
                vec![self.turn_output(turn_id, EventPayload::TextDelta { text }, raw)]
            }
            Classified::ReasoningDelta { message_id, text } => {
                let turn_id = self.frame_owner(&raw, message_id.as_deref());
                if message_id.is_some() {
                    self.text_done = message_id;
                }
                vec![self.turn_output(turn_id, EventPayload::Reasoning { text }, raw)]
            }
            // 严格校验通过的骨架帧。
            Classified::Consumed => Vec::new(),
            Classified::AssistantContent {
                message_id,
                blocks,
                has_unknown,
            } => self.on_assistant(message_id, blocks, has_unknown, raw),
            Classified::ToolResults {
                results,
                has_unknown,
                file_changes,
            } => self.on_tool_results(results, file_changes, has_unknown, raw),
            Classified::PermissionAsk(ask) => self.on_permission(*ask, raw),
            Classified::Unmapped => {
                let turn_id = self.frame_owner(&raw, None);
                vec![self.unmapped(turn_id, raw)]
            }
            // 生命周期帧在上面已分派。
            Classified::ControlResponse { .. } | Classified::ApprovalWithdrawn { .. } | Classified::Result { .. } => {
                Vec::new()
            }
        }
    }

    /// `control_response`：只记录回执，不直接改变回合终态。
    ///
    /// 与当前 interrupt 的 request_id 匹配才有效；error 回执同时标记「被拒绝」。
    fn apply_receipt(&mut self, request_id: Option<&str>, success: bool) -> Vec<Output> {
        let Some(request_id) = request_id else {
            return Vec::new();
        };
        let mut matched = false;
        match &mut self.lifecycle {
            Lifecycle::Running { interrupt, .. } => {
                if let Some(interrupt) = interrupt
                    && interrupt.request_id == request_id
                {
                    interrupt.receipt = Some(success);
                    matched = true;
                }
            }
            Lifecycle::Unwinding { interrupt, .. } => {
                if interrupt.request_id == request_id {
                    matched = true;
                }
            }
            Lifecycle::Idle => {}
        }
        if !matched {
            // 别人的回执（含中断回显、审批答复的回显）：不改变任何状态。
            return Vec::new();
        }
        if !success && let Some(record) = self.cancel.as_mut() {
            record.rejected = true;
        }
        if let Lifecycle::Unwinding { turn, .. } = &self.lifecycle {
            // result 已提交，回执（success 或 error）到齐 → 槽位释放。
            let turn = *turn;
            self.lifecycle = Lifecycle::Idle;
            self.last_finished = Some(turn);
        }
        Vec::new()
    }

    /// `control_cancel_request`：CLI 撤回一个尚未回应的审批。
    ///
    /// 按**原生 `request_id`** 精确定位待决请求（我们对外用的是自己的
    /// `PermissionRequestId`），立即使其失效。协议没有「撤回/过期」枚举，`Deny` 是唯一
    /// 不会冒充用户批准的现有表示；这里不产生任何回写帧。之后 `respond` 该请求会得到
    /// `AlreadyDecided`，绝不会发出 `PermissionResolved{Allow}`。
    fn apply_withdrawal(&mut self, native_request_id: &str) -> Vec<Output> {
        let Some(request_id) = self.native_asks.remove(native_request_id) else {
            // 撤回的是别的控制请求（或我们从未登记的原生 id）：不改变任何状态。
            return Vec::new();
        };
        let Some(pending) = self.pending.remove(&request_id) else {
            return Vec::new();
        };
        let withdrawn = NativeEvent::new(
            PROVIDER_ID,
            json!({
                "type": "control_cancel_request",
                "request_id": native_request_id,
            }),
        );
        vec![Output::event(AdapterEvent::new(
            pending.turn_id,
            EventPayload::PermissionResolved {
                request_id,
                decision: PermissionDecision::Deny,
            },
            Some(withdrawn),
        ))]
    }

    /// 按谓词移除待决审批（同时清理原生 id 映射）。
    fn retain_asks(&mut self, keep: impl Fn(&PendingAsk) -> bool) {
        let dropped: Vec<PermissionRequestId> = self
            .pending
            .iter()
            .filter(|(_, ask)| !keep(ask))
            .map(|(request_id, _)| *request_id)
            .collect();
        for request_id in dropped {
            if let Some(ask) = self.pending.remove(&request_id) {
                self.native_asks.remove(&ask.ask.request_id);
            }
        }
    }

    /// `result`：回合的唯一天然终点；同时是槽位释放的唯一推手之一。
    fn apply_result(
        &mut self,
        outcome: ResultOutcome,
        subtype: Option<String>,
        usage: Option<UsageInfo>,
        interrupted: bool,
        raw: Value,
    ) -> Vec<Output> {
        let Lifecycle::Running { turn, interrupt } = &self.lifecycle else {
            // 迟到或重复的结果：整帧保留，归属上一回合，不产生第二个 TurnEnd。
            let turn_id = self.frame_owner(&raw, None);
            return vec![self.unmapped(turn_id, raw)];
        };
        let turn_id = *turn;
        let interrupt = interrupt.clone();
        self.retain_asks(|ask| ask.turn_id != Some(turn_id));

        let mapped = match outcome {
            ResultOutcome::Success => TurnOutcome::Completed,
            ResultOutcome::Failure => TurnOutcome::Failed,
        };
        // 取消只认「回执 success」+「result 证明中断」；回执 error 或未回执一律不算。
        let cancelled = interrupt
            .as_ref()
            .is_some_and(|interrupt| interrupt.receipt == Some(true))
            && interrupted;
        let final_outcome = if cancelled { TurnOutcome::Cancelled } else { mapped };

        if let Some(record) = self.cancel.as_mut()
            && record.turn_id == turn_id
        {
            record.finished = Some(final_outcome);
        }

        // 槽位释放条件：result 已提交 且 interrupt 回执已到（或从未请求中断）。
        match interrupt {
            None => {
                self.lifecycle = Lifecycle::Idle;
                self.last_finished = Some(turn_id);
            }
            Some(interrupt) if interrupt.receipt.is_some() => {
                self.lifecycle = Lifecycle::Idle;
                self.last_finished = Some(turn_id);
            }
            Some(interrupt) => {
                self.lifecycle = Lifecycle::Unwinding {
                    turn: turn_id,
                    outcome: final_outcome,
                    interrupt,
                };
            }
        }

        let reason = match final_outcome {
            TurnOutcome::Completed => None,
            TurnOutcome::Cancelled => Some("cancelled".to_owned()),
            _ => subtype.clone(),
        };
        let native = NativeEvent::new(PROVIDER_ID, raw);
        let mut outputs = Vec::new();
        if let Some(usage) = usage
            && (usage.input_tokens.is_some() || usage.output_tokens.is_some() || usage.cost_usd.is_some())
        {
            outputs.push(Output::event(AdapterEvent::for_turn(
                turn_id,
                EventPayload::Usage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cost_usd: usage.cost_usd,
                },
                Some(native.clone()),
            )));
        }
        if final_outcome == TurnOutcome::Failed {
            outputs.push(Output::event(AdapterEvent::for_turn(
                turn_id,
                EventPayload::Error {
                    code: "claude_result_error".to_owned(),
                    detail: subtype,
                },
                Some(native.clone()),
            )));
        }
        outputs.push(Output::event(AdapterEvent::for_turn(
            turn_id,
            EventPayload::TurnEnd {
                outcome: final_outcome,
                reason,
            },
            Some(native),
        )));
        outputs
    }

    /// 停在 `Unwinding` 超过回执上限：不猜，收尾会话。
    ///
    /// 该回合的 `TurnEnd` 已按原终态发出（每回合恰好一个），因此这里只补一个**会话级**
    /// `Error{interrupt_unacknowledged}`（`turn_id == None`）：core 会拒绝归属到已结束
    /// 回合的后续事件，会话级错误不会被丢弃。适配层随后关闭进程，消费者读到 EOF。
    pub fn on_receipt_timeout(&mut self) -> Vec<Output> {
        let Lifecycle::Unwinding { turn, .. } = &self.lifecycle else {
            return Vec::new();
        };
        let turn_id = *turn;
        self.lifecycle = Lifecycle::Idle;
        self.last_finished = Some(turn_id);
        let raw = json!({
            "type": "regia_interrupt_unacknowledged",
            "turn_id": turn_id.to_string(),
        });
        vec![Output::event(AdapterEvent::session_level(
            EventPayload::Error {
                code: "interrupt_unacknowledged".to_owned(),
                detail: Some("claude did not acknowledge the interrupt before the turn ended".to_owned()),
            },
            Some(NativeEvent::new(PROVIDER_ID, raw)),
        ))]
    }

    /// 进程 stdout 结束：不变量「一个回合恰好一个 `TurnEnd`」在这里兜底。
    ///
    /// 回合中进程退出一律是失败：即使已请求取消，只要该回合的 `result` 没到，终态就不可知，
    /// 因此给出 `Error(agent_crashed)` + `TurnEnd{Failed}`，而不是把崩溃粉饰成取消。
    ///
    /// 但 `Unwinding` 意味着该回合的 `result` 已提交、`TurnEnd` 已经发出：此时退出只说明
    /// 回执永远不回来，**不得补发第二个 `TurnEnd`**，改为发会话级 `Error{agent_crashed}`
    /// （`turn_id: None`，core 不会因回合已结束而丢弃）。
    pub fn on_eof(&mut self, exit_code: Option<i32>) -> Vec<Output> {
        self.pending.clear();
        self.native_asks.clear();
        self.observed_calls.clear();
        let unwinding = matches!(self.lifecycle, Lifecycle::Unwinding { .. });
        let turn = self.active_turn();
        self.lifecycle = Lifecycle::Idle;
        if let Some(record) = self.cancel.as_mut()
            && record.finished.is_none()
            && turn == Some(record.turn_id)
        {
            record.crashed = true;
        }
        let Some(turn_id) = turn else {
            // 回合外交互退出：会话不可用，但不需要制造终止事件。
            return Vec::new();
        };
        self.last_finished = Some(turn_id);
        let interrupted = matches!(self.cancel.as_ref(), Some(record) if record.turn_id == turn_id);
        let raw = json!({
            "type": "regia_process_exit",
            "exit_code": exit_code,
            "cancel_requested": interrupted,
            "turn_already_ended": unwinding,
            "turn_id": turn_id.to_string(),
        });
        let error = EventPayload::Error {
            code: "agent_crashed".to_owned(),
            detail: exit_code.map(|code| format!("claude exited with status {code}")),
        };
        if unwinding {
            // 该回合的终点已经按真实 result 发出过了。
            return vec![Output::event(AdapterEvent::session_level(
                error,
                Some(NativeEvent::new(PROVIDER_ID, raw)),
            ))];
        }
        vec![
            turn_event(turn_id, error, raw.clone()),
            turn_event(
                turn_id,
                EventPayload::TurnEnd {
                    outcome: TurnOutcome::Failed,
                    reason: Some("agent process exited during turn".to_owned()),
                },
                raw,
            ),
        ]
    }

    fn on_init(&mut self, session_id: Option<String>, raw: Value) -> Vec<Output> {
        let Some(session_id) = session_id else {
            let turn_id = self.frame_owner(&raw, None);
            return vec![self.unmapped(turn_id, raw)];
        };
        let id = NativeSessionId(session_id);
        if self.announced {
            if self.native_id.as_ref() == Some(&id) {
                // 每个回合前 Claude Code 都会重新发一次 init：内容已由首次分配事件承载。
                return Vec::new();
            }
            let turn_id = self.frame_owner(&raw, None);
            return vec![self.unmapped(turn_id, raw)];
        }
        self.native_id = Some(id.clone());
        self.announced = true;
        vec![Output::event(AdapterEvent::native_session_assigned(
            id,
            PROVIDER_ID,
            raw,
        ))]
    }

    fn on_assistant(
        &mut self,
        message_id: Option<String>,
        blocks: Vec<ContentBlock>,
        has_unknown: bool,
        raw: Value,
    ) -> Vec<Output> {
        let turn_id = self.frame_owner(&raw, message_id.as_deref());
        let duplicate_text = message_id.is_some() && message_id == self.text_done;
        let mut outputs = Vec::new();
        // 帧里有不认识的嵌套内容块：先把原始 JSON 完整保留，再上报可映射的部分。
        if has_unknown {
            outputs.push(self.unmapped(turn_id, raw.clone()));
        }
        for block in blocks {
            match block {
                ContentBlock::Text(text) => {
                    if !duplicate_text {
                        outputs.push(self.turn_output(turn_id, EventPayload::TextDelta { text }, raw.clone()));
                    }
                }
                ContentBlock::ToolUse { call_id, tool, input } => {
                    // 登记「本回合观察到该工具调用」：只有命中登记的结果才能生成 FileChange。
                    self.register_owner(&call_id, turn_id);
                    self.observed_calls.insert(call_id.clone(), turn_id);
                    outputs.push(self.turn_output(
                        turn_id,
                        EventPayload::ToolCall { call_id, tool, input },
                        raw.clone(),
                    ));
                }
            }
        }
        if outputs.is_empty() {
            // 快照没有产出任何统一事件（文本已被增量表达过）：整帧仍携带统一事件没有表达的
            // 信息（`thinking_duration_ms`、`signature`、逐消息 `usage`、`aborted` …），
            // 原样保留为 `NativeEvent`，绝不静默丢弃。
            outputs.push(self.unmapped(turn_id, raw));
        }
        outputs
    }

    fn on_tool_results(
        &mut self,
        results: Vec<super::wire::ToolResultBlock>,
        file_changes: Vec<super::wire::FileChangeBlock>,
        has_unknown: bool,
        raw: Value,
    ) -> Vec<Output> {
        let frame_turn = self.frame_owner(&raw, None);
        let native = NativeEvent::new(PROVIDER_ID, raw);
        let mut outputs = Vec::new();
        if has_unknown {
            outputs.push(self.unmapped(frame_turn, native.raw.clone()));
        }
        // 只认「已登记的调用」且只认**当前进行中**的回合：迟到结果不改写历史回合的文件视图。
        let active = self.active_turn();
        for result in results {
            // 结果按自己的 `tool_use_id` 归属：该调用首次出现时登记在哪个回合，就仍归哪个
            // 回合，绝不因为新回合开始而改归 B。
            let turn_id = self.owners.get(&result.call_id).copied().unwrap_or(frame_turn);
            // 是否「本回合真的观察到过这个 `tool_use`」：只看 `assistant` 快照登记的集合。
            // 审批帧里的 `tool_use_id` 只是归属标识，不能当作已观察到的调用。
            let observed = self.observed_calls.get(&result.call_id).copied() == Some(turn_id);
            let call_id = result.call_id.clone();
            let status = if result.is_error {
                ToolStatus::Failed
            } else {
                ToolStatus::Completed
            };
            outputs.push(Output::event(AdapterEvent::new(
                turn_id,
                EventPayload::ToolUpdate {
                    call_id: result.call_id,
                    status,
                    output: result.output,
                },
                Some(native.clone()),
            )));
            if observed && turn_id.is_some() && turn_id == active {
                for change in file_changes.iter().filter(|change| change.call_id == call_id) {
                    outputs.push(Output::event(AdapterEvent::new(
                        turn_id,
                        EventPayload::FileChange {
                            path: change.path.clone(),
                            kind: change.kind,
                        },
                        Some(native.clone()),
                    )));
                }
            }
        }
        outputs
    }

    fn on_permission(&mut self, ask: PermissionAsk, raw: Value) -> Vec<Output> {
        let request_id = PermissionRequestId::new();
        let turn_id = self.frame_owner(&raw, None);
        self.native_asks.insert(ask.request_id.clone(), request_id);
        self.pending.insert(
            request_id,
            PendingAsk {
                turn_id,
                ask: ask.clone(),
            },
        );
        let event = AdapterEvent::new(
            turn_id,
            EventPayload::PermissionRequest {
                request_id,
                tool: ask.tool,
                input: ask.input,
            },
            Some(NativeEvent::new(PROVIDER_ID, raw)),
        );
        vec![Output::event(event)]
    }

    /// 一帧的原生标识：`hook_id`、`api_message_id`、`message.id`、`tool_use_id`。
    fn frame_ids(raw: &Value, message_id: Option<&str>) -> Vec<String> {
        use super::wire::string_at;
        let mut ids: Vec<String> = Vec::new();
        for path in [
            &["hook_id"][..],
            &["event", "hook_id"][..],
            &["api_message_id"][..],
            &["message", "id"][..],
            &["event", "message", "id"][..],
            &["request", "tool_use_id"][..],
        ] {
            if let Some(id) = string_at(raw, path) {
                ids.push(id.to_owned());
            }
        }
        if let Some(message_id) = message_id {
            ids.push(message_id.to_owned());
        }
        ids
    }

    /// 按原生标识确定归属。
    ///
    /// 1. 任一标识已被登记 → 沿用首次登记的回合（A 的迟到 hook 输出仍归 A）；
    /// 2. 否则有进行中的回合 → 归该回合并登记这些标识；
    /// 3. 否则带 `hook_id` 但从未登记（钩子输出晚于回合结束、归属不明）→ **会话级**
    ///    （`None`），绝不冒充下一回合的输出；
    /// 4. 否则（无标识的迟到输出）→ 最近结束的回合（迟到帧归 A）。
    ///
    /// hook 帧的特殊规则见 [`Self::hook_owner`]：未登记的 hook **响应**绝不回落到当前
    /// 活动回合（否则 A 的迟到 hook 输出会被算成 B 的输出）。
    fn frame_owner(&mut self, raw: &Value, message_id: Option<&str>) -> Option<TurnId> {
        let ids = Self::frame_ids(raw, message_id);
        for id in &ids {
            if let Some(owner) = self.owners.get(id) {
                return *owner;
            }
        }
        if Self::is_hook_frame(raw) {
            return self.hook_owner(raw);
        }
        let owner = self.active_turn();
        if owner.is_some() {
            for id in ids {
                self.owners.insert(id, owner);
            }
            return owner;
        }
        self.last_finished
    }

    /// 帧是否属于 hook（顶层或 `event` 内层带 `hook_id`）。
    fn is_hook_frame(raw: &Value) -> bool {
        super::wire::string_at(raw, &["hook_id"]).is_some()
            || super::wire::string_at(raw, &["event", "hook_id"]).is_some()
    }

    /// 未登记 ID 的 hook 帧归属。
    ///
    /// 只有 `hook_started` 能在**进行中的回合**里首次登记：它宣告钩子此刻开始，因此属于
    /// 当前回合。`hook_response`（及其它 hook 帧）是「完成」帧，必须命中已登记的
    /// `hook_id`；未登记说明对应的 `hook_started` 从未被看到（例如会话开始前已启动、
    /// 或该帧被过滤），归属不明 → 会话级（`None`），绝不冒充正在运行的回合。
    fn hook_owner(&mut self, raw: &Value) -> Option<TurnId> {
        if super::wire::string_at(raw, &["subtype"]) != Some("hook_started") {
            return None;
        }
        let active = self.active_turn()?;
        for path in [&["hook_id"][..], &["event", "hook_id"][..]] {
            if let Some(id) = super::wire::string_at(raw, path) {
                self.owners.insert(id.to_owned(), Some(active));
            }
        }
        Some(active)
    }

    /// 把某个原生标识登记到指定回合（已登记时不覆盖：首次归属优先）。
    fn register_owner(&mut self, id: &str, turn_id: Option<TurnId>) {
        self.owners.entry(id.to_owned()).or_insert(turn_id);
    }

    /// 回合内事件。
    fn turn_output(&self, turn_id: Option<TurnId>, payload: EventPayload, raw: Value) -> Output {
        Output::event(AdapterEvent::new(
            turn_id,
            payload,
            Some(NativeEvent::new(PROVIDER_ID, raw)),
        ))
    }

    fn unmapped(&self, turn_id: Option<TurnId>, raw: Value) -> Output {
        Output::event(AdapterEvent::unmapped(turn_id, PROVIDER_ID, raw))
    }

    /// 会话声明的能力（`Session` 用它做门控）。
    pub fn capabilities() -> Capabilities {
        Capabilities::new([
            Capability::Resume,
            Capability::Cancel,
            Capability::PermissionRequests,
            Capability::Usage,
        ])
    }
}

/// 用固定回合构造事件（`on_eof` / 超时收尾在清空槽位之后仍需归属）。
fn turn_event(turn_id: TurnId, payload: EventPayload, raw: Value) -> Output {
    Output::event(AdapterEvent::for_turn(
        turn_id,
        payload,
        Some(NativeEvent::new(PROVIDER_ID, raw)),
    ))
}

/// 构造写入 stdin 的用户消息帧。
pub fn user_frame(text: &str) -> Value {
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{ "type": "text", "text": text }],
        },
    })
}
