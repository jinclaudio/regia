//! 原生帧 → 统一事件。纯函数：不碰 I/O，便于用录制的 fixtures 做离线测试。
//!
//! 输入是 [`CodexIncoming`]，输出是 [`MappedFrame`]。`turn_id`（core 的回合 id）由会话
//! 驱动按「Codex 原生回合 id → 本地回合 id」映射补齐；这里只带上原生回合 id。
//!
//! # 严格映射
//!
//! 每个参与映射的帧都必须被 [`crate::codex::types`] 里的**封闭**类型完整解析：未知字段、
//! 未知枚举值、缺少必填字段一律解析失败。失败时整帧降级为 [`EventPayload::NativeEvent`]
//! （保留回合归属），**绝不**产出「半懂」的统一事件：
//!
//! - 文本增量多出未知字段 → 不是 `TextDelta`，而是原生事件；
//! - `fileChange` 条目里的 `kind.type` 不认识 → 不是 `FileChange`；
//! - 只有 `item/completed` 且 `status == completed` 的 `fileChange` 才产生 `FileChange`；
//!   `item/started` 即便自称 `completed` 也不会被当成结果。
//!
//! # 原生保真
//!
//! 每个统一事件携带的 `raw` 都是**收到的完整原始帧**（含 JSON-RPC 信封），不重建、不包装。
//! 未知通知即使带 `turnId` 也保留回合归属，驱动可据此把它归到当前回合。

use crate::Capability;
use crate::NativeEvent;
use crate::ProviderError;
use crate::codex::native::CodexIncoming;
use crate::codex::types::{
    AgentMessageDeltaNotification, CommandExecutionApprovalParams, CommandExecutionItem, CommandExecutionStatus,
    ErrorNotification, FileChangeApprovalParams, FileChangeItem, ItemCompletedNotification, ItemStartedNotification,
    McpToolCallItem, McpToolCallStatus, PatchApplyStatus, PermissionsApprovalParams, ServerRequestResolvedNotification,
    ThreadStartedNotification, TokenUsageNotification, TurnError, TurnNotification, TurnStatus, WebSearchItem,
};
use regia_protocol::event::{EventPayload, FileChangeKind, PermissionDecision, ToolStatus, TurnOutcome};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

pub(crate) const PROVIDER: &str = "codex";

/// 一条统一事件及其来源。
#[derive(Debug, Clone)]
pub(crate) struct Mapped {
    pub payload: EventPayload,
    /// 完整的原始帧（含 RPC 信封）。
    pub raw: Value,
    /// Codex 的回合 id（与 core 的 `TurnId` 不同，由驱动映射）。
    pub native_turn: Option<String>,
    /// 原生通知方法名，用于诊断与测试断言。
    pub event: &'static str,
}

impl Mapped {
    fn new(event: &'static str, payload: EventPayload, raw: Value, native_turn: Option<String>) -> Self {
        Self {
            payload,
            raw,
            native_turn,
            event,
        }
    }

    /// 转为统一事件；`turn_id` 为驱动映射后的本地回合 id。
    pub(crate) fn into_adapter(self, turn_id: Option<regia_protocol::ids::TurnId>) -> crate::AdapterEvent {
        crate::AdapterEvent::new(turn_id, self.payload, Some(NativeEvent::new(PROVIDER, self.raw)))
    }
}

pub(crate) use crate::codex::types::OutputDeltaOnly;
/// 单个原生帧的映射结果。
#[derive(Debug, Clone)]
pub(crate) enum MappedFrame {
    /// 零到多个统一事件。
    Events(Vec<Mapped>),
    /// 故意不产生事件（例如我们自己输入的 `userMessage` 回显、已由增量送达的正文）。
    ///
    /// 只有当**另一个已发出的统一事件完整承载了该帧的信息**时才能用它；否则必须
    /// 保留为 `NativeEvent`（见 [`unknown`]）。
    Ignore,
    /// `turn/started`：携带原生回合 id。
    TurnStarted { native_turn: String },
    /// `turn/completed`：唯一终止事件。`raw` 是原始帧本身。
    TurnCompleted {
        native_turn: String,
        outcome: TurnOutcome,
        reason: Option<String>,
        raw: Value,
    },
    /// 审批请求：驱动分配 `PermissionRequestId` 后再登记、发请求、回响应。
    Approval(Approval),
    /// 服务端撤回了尚未回应的请求（`serverRequest/resolved`）：按原生 `requestId` 失效。
    /// `raw` 是撤回通知本身，作为 `PermissionResolved{Deny}` 的原生来源。
    Withdrawn { request_id: Value, raw: Value },
    /// 不处理的 server request：内容保留为原生帧，并回 JSON-RPC 错误。
    /// `native_turn` 是帧自带的原生回合 id（若有），用于保守地保留归属。
    UnsupportedRequest {
        id: Value,
        native_turn: Option<String>,
        raw: Value,
    },
}

/// 审批请求的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalKind {
    CommandExecution,
    FileChange,
    Permissions,
}

/// 一个审批请求（已解析）。
#[derive(Debug, Clone)]
pub(crate) struct Approval {
    /// 服务端请求的 JSON-RPC id，回应时必须原样带回。
    pub rpc_id: Value,
    pub kind: ApprovalKind,
    pub native_turn: String,
    /// 展示给用户的工具名。
    pub tool: String,
    /// 结构化输入（保持 JSON，便于存储脱敏）。
    pub input: Value,
    /// 权限提升请求的 profile，原样回传。
    pub permissions: Value,
    /// 服务端实际允许的决策（`availableDecisions` 与 schema 分支的交集）；
    /// `None` 表示请求没有限制，按 schema 全集处理。
    pub offered: Option<Vec<String>>,
    /// 完整的原始请求帧。
    pub raw: Value,
}

impl Approval {
    /// 把统一的 [`PermissionDecision`] 映射为 Codex 的响应 JSON。
    ///
    /// 只发送服务端**确实提供过**的决策值：
    /// - `Allow` 需要 `accept`；`AllowForSession` 需要 `acceptForSession`；
    /// - `Deny` 优先 `cancel`（拒绝并中断），没有时用 `decline`；
    /// - 请求没有提供任何可用形态时返回结构化错误，**不猜**、不降级，请求保持待决。
    pub(crate) fn response(&self, decision: PermissionDecision) -> Result<Value, ProviderError> {
        let offered = self.offered.as_deref();
        let offers = |value: &str| offered.is_none_or(|list| list.iter().any(|v| v == value));
        let missing = |value: &str| ProviderError::UnsupportedWithReason {
            capability: Capability::PermissionRequests,
            reason: format!("this approval does not offer `{value}`"),
        };
        match self.kind {
            ApprovalKind::CommandExecution | ApprovalKind::FileChange => {
                let value = match decision {
                    PermissionDecision::Allow => {
                        if !offers("accept") {
                            return Err(missing("accept"));
                        }
                        "accept"
                    }
                    PermissionDecision::AllowForSession => {
                        if !offers("acceptForSession") {
                            return Err(missing("acceptForSession"));
                        }
                        "acceptForSession"
                    }
                    // 拒绝总是要发出某个值：优先「拒绝并中断」，否则「拒绝后继续」。
                    PermissionDecision::Deny => {
                        if offers("cancel") {
                            "cancel"
                        } else if offers("decline") {
                            "decline"
                        } else {
                            return Err(missing("decline"));
                        }
                    }
                };
                Ok(json!({ "decision": value }))
            }
            ApprovalKind::Permissions => {
                if decision == PermissionDecision::Deny {
                    // 权限提升没有「拒绝」响应体：空 profile + 仅限本回合。
                    Ok(json!({ "permissions": {}, "scope": "turn" }))
                } else {
                    let scope = if decision == PermissionDecision::AllowForSession {
                        "session"
                    } else {
                        "turn"
                    };
                    Ok(json!({ "permissions": self.permissions, "scope": scope }))
                }
            }
        }
    }
}

/// 把一条入站帧映射为统一输出。
///
/// 响应由驱动的会话任务按 `id` 关联（握手、线程、回合、中断），不在这里映射。
pub(crate) fn map_frame(frame: CodexIncoming) -> MappedFrame {
    match frame {
        CodexIncoming::Notification { method, params, raw } => map_notification(&method, params, raw),
        CodexIncoming::Request {
            id,
            method,
            params,
            raw,
        } => map_request(id, &method, params, raw),
        CodexIncoming::Response { .. } | CodexIncoming::Closed | CodexIncoming::Broken { .. } => MappedFrame::Ignore,
    }
}

fn map_notification(method: &str, params: Value, raw: Value) -> MappedFrame {
    match method {
        // 线程元数据：会话建立时已由 Adapter 发出 `NativeSessionAssigned`，且那一条的
        // `native` 就是 `thread/start` / `thread/resume` 的完整响应信封。这里再发一次会让
        // 同一个事实出现两条事件，但它**不是**「信息已被完整承载」的重复：这两条
        // `thread/started` 与响应帧是不同来源的原生帧。因此保留为 `NativeEvent`（会话级，
        // 不带回合归属），不丢帧。
        "thread/started" => match parse::<ThreadStartedNotification>(&params) {
            // 形状校验通过：仍然保留原帧（信息不重叠，不能 `Ignore`）。
            Some(_) => unknown(raw),
            None => unknown(raw),
        },
        "turn/started" => match parse::<TurnNotification>(&params) {
            Some(n) => MappedFrame::TurnStarted { native_turn: n.turn.id },
            None => unknown(raw),
        },
        "turn/completed" => map_turn_completed(params, raw),
        "item/agentMessage/delta" => map_delta_text(params, raw),
        "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => map_delta_reasoning(params, raw),
        // 命令/文件改动的逐块输出增量。累计正文最终出现在 `item/completed` 的
        // `aggregatedOutput` 里，但进程可能在最终结果之前退出（崩溃、取消、被杀），此时
        // 这些增量是唯一到过本地的输出。信息没有被**已发出**的统一事件完整承载，因此整帧
        // 以 `NativeEvent` 保留（带回合归属），不丢。
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => map_output_delta(params, raw),
        "item/started" | "item/completed" => map_item(method, params, raw),
        "thread/tokenUsage/updated" => map_usage(params, raw),
        "error" => map_error(params, raw),
        // 服务端撤回一个尚未回应的请求（中断一个正在等待审批的回合时先发它）。
        "serverRequest/resolved" => map_server_request_resolved(params, raw),
        _ => unknown(raw),
    }
}

/// 逐块输出增量：**校验形状**后保留原帧。
///
/// 形状不认识时同样保留原帧（`unknown` 走的是同一条「不丢信息」路径），差别只在诊断：
/// 校验失败不会被误认为「我们已经理解这条增量」。
fn map_output_delta(params: Value, raw: Value) -> MappedFrame {
    // 校验仅用于离线测试断言（`schema_check` 覆盖两种 outputDelta），生产路径无论
    // 形状是否通过都保留原帧。
    let _ = parse::<OutputDeltaOnly>(&params);
    unknown(raw)
}

fn map_server_request_resolved(params: Value, raw: Value) -> MappedFrame {
    let Some(n) = parse::<ServerRequestResolvedNotification>(&params) else {
        return unknown(raw);
    };
    MappedFrame::Withdrawn {
        request_id: n.request_id,
        raw,
    }
}

/// 按封闭类型解析；失败返回 `None`（调用方降级为原生事件）。
fn parse<T: DeserializeOwned>(params: &Value) -> Option<T> {
    serde_json::from_value(params.clone()).ok()
}

fn map_delta_text(params: Value, raw: Value) -> MappedFrame {
    let Some(n) = parse::<AgentMessageDeltaNotification>(&params) else {
        return unknown(raw);
    };
    MappedFrame::Events(vec![Mapped::new(
        "text_delta",
        EventPayload::TextDelta { text: n.delta },
        raw,
        Some(n.turn_id),
    )])
}

/// 推理增量：`textDelta` 与 `summaryTextDelta` 都映射为 `Reasoning`。
///
/// 两种通知的字段集合不同（`contentIndex` / `summaryIndex`），因此分别解析后再取 `delta`。
fn map_delta_reasoning(params: Value, raw: Value) -> MappedFrame {
    let Some((turn_id, text)) = reasoning_delta(&params) else {
        return unknown(raw);
    };
    MappedFrame::Events(vec![Mapped::new(
        "reasoning",
        EventPayload::Reasoning { text },
        raw,
        Some(turn_id),
    )])
}

fn reasoning_delta(params: &Value) -> Option<(String, String)> {
    use crate::codex::types::{ReasoningSummaryDeltaNotification, ReasoningTextDeltaNotification};
    if let Some(n) = parse::<ReasoningTextDeltaNotification>(params) {
        return Some((n.turn_id, n.delta));
    }
    parse::<ReasoningSummaryDeltaNotification>(params).map(|n| (n.turn_id, n.delta))
}

fn map_turn_completed(params: Value, raw: Value) -> MappedFrame {
    let Some(n) = parse::<TurnNotification>(&params) else {
        return unknown(raw);
    };
    let outcome = match n.turn.status {
        TurnStatus::Completed => TurnOutcome::Completed,
        // Codex 的 `interrupted` = 用户中断（turn/interrupt）。
        TurnStatus::Interrupted => TurnOutcome::Cancelled,
        TurnStatus::Failed => TurnOutcome::Failed,
        // inProgress：不是终止，转成原生帧。
        TurnStatus::InProgress => return unknown(raw),
    };
    let reason = n.turn.error.as_ref().map(turn_error_reason);
    MappedFrame::TurnCompleted {
        native_turn: n.turn.id,
        outcome,
        reason,
        raw,
    }
}

/// 回合错误的人类可读原因：错误分类 + 附加细节（不用于本地化文案，仅供诊断）。
fn turn_error_reason(error: &TurnError) -> String {
    let mut reason = error
        .codex_error_info
        .as_ref()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| error.message.clone());
    if let Some(details) = &error.additional_details
        && !details.is_empty()
    {
        reason.push_str(": ");
        reason.push_str(details);
    }
    reason
}

/// 条目类型：从 `item.type` 上取出标签，其余字段交给封闭结构体解析。
///
/// 不能直接用 `#[serde(tag = "type")]` 的 newtype 变体：`serde` 在该组合下**不会**执行
/// `deny_unknown_fields`，未知字段会被静默忽略（见 `tests` 里的回归）。这里先把标签摘掉，
/// 再让结构体自己拒绝未知字段。
fn split_item(item: &Value) -> Option<(String, Value)> {
    let mut object: Map<String, Value> = item.as_object()?.clone();
    let kind = object.remove("type")?.as_str()?.to_owned();
    Some((kind, Value::Object(object)))
}

fn map_item(method: &str, params: Value, raw: Value) -> MappedFrame {
    let completed = method == "item/completed";
    let notification = if completed {
        parse::<ItemCompletedNotification>(&params).map(|n| (n.turn_id, n.item))
    } else {
        parse::<ItemStartedNotification>(&params).map(|n| (n.turn_id, n.item))
    };
    let Some((native_turn, item)) = notification else {
        return unknown(raw);
    };
    let Some((kind, body)) = split_item(&item) else {
        return unknown(raw);
    };
    match kind.as_str() {
        // 我们自己输入的用户消息回显：正文已由 core 记录（我们发出的 `turn/start` 输入），
        // 且这里没有产生任何统一事件。**不满足**「已被完整承载」→ 保留原帧。
        "userMessage" | "hookPrompt" => unknown(raw),
        // 正文已经由增量流式送达；但这只是「两者都有」而非「一定到过」——若在增量之前
        // 进程就死了，这条条目是唯一完整的正文。仍不丢失。
        "agentMessage" | "reasoning" | "plan" => unknown(raw),
        "commandExecution" => map_command_execution(completed, &body, raw, native_turn),
        "fileChange" => map_file_change(completed, &body, raw, native_turn),
        "webSearch" => map_web_search(completed, &body, raw, native_turn),
        "mcpToolCall" => map_mcp_tool_call(completed, &body, raw, native_turn),
        // 其它条目（图片、collab、review 模式等）尚未建模：保留原生帧。
        _ => unknown(raw),
    }
}

fn map_command_execution(completed: bool, body: &Value, raw: Value, native_turn: String) -> MappedFrame {
    let Some(item) = parse::<CommandExecutionItem>(body) else {
        return unknown(raw);
    };
    // `item/started` 只在确实「进行中」时才宣告调用；声称已完成的启动帧不可信。
    if !completed {
        if item.status != CommandExecutionStatus::InProgress {
            return unknown(raw);
        }
        let payload = EventPayload::ToolCall {
            call_id: item.id,
            tool: "command_execution".to_owned(),
            input: json!({
                "command": item.command,
                "cwd": item.cwd,
                "actions": item.command_actions,
            }),
        };
        return MappedFrame::Events(vec![Mapped::new("tool_call", payload, raw, Some(native_turn))]);
    }
    let status = match item.status {
        CommandExecutionStatus::Completed => ToolStatus::Completed,
        CommandExecutionStatus::Failed | CommandExecutionStatus::Declined => ToolStatus::Failed,
        CommandExecutionStatus::InProgress => ToolStatus::Running,
    };
    let payload = EventPayload::ToolUpdate {
        call_id: item.id,
        status,
        output: item.aggregated_output,
    };
    MappedFrame::Events(vec![Mapped::new("tool_update", payload, raw, Some(native_turn))])
}

/// `fileChange`：**只有** `item/completed` 且 `status == completed` 才代表文件真的被改动。
fn map_file_change(completed: bool, body: &Value, raw: Value, native_turn: String) -> MappedFrame {
    let Some(item) = parse::<FileChangeItem>(body) else {
        return unknown(raw);
    };
    match item.status {
        PatchApplyStatus::Completed if completed => {
            let events: Vec<Mapped> = item
                .changes
                .into_iter()
                .map(|change| {
                    let kind = match change.kind {
                        crate::codex::types::PatchChangeKind::Add => FileChangeKind::Add,
                        crate::codex::types::PatchChangeKind::Delete => FileChangeKind::Delete,
                        crate::codex::types::PatchChangeKind::Update { .. } => FileChangeKind::Modify,
                    };
                    Mapped::new(
                        "file_change",
                        EventPayload::FileChange {
                            path: change.path,
                            kind,
                        },
                        raw.clone(),
                        Some(native_turn.clone()),
                    )
                })
                .collect();
            if events.is_empty() {
                // 没有改动列表：不是可用结果。
                return unknown(raw);
            }
            MappedFrame::Events(events)
        }
        // 被拒绝或失败的改动没有发生：发工具失败更新，不发 FileChange。
        PatchApplyStatus::Declined | PatchApplyStatus::Failed => {
            let payload = EventPayload::ToolUpdate {
                call_id: item.id,
                status: ToolStatus::Failed,
                output: None,
            };
            MappedFrame::Events(vec![Mapped::new("tool_update", payload, raw, Some(native_turn))])
        }
        // 进行中（或启动帧自称完成）：此时还没有可确认的文件改动，不产生 `FileChange`；
        // 但帧本身带着 diff 等结果出来之前就无法再现的内容（进程可能随时死），因此整帧
        // 保留为 `NativeEvent`（带回合归属）。
        PatchApplyStatus::InProgress | PatchApplyStatus::Completed => unknown(raw),
    }
}

fn map_web_search(completed: bool, body: &Value, raw: Value, native_turn: String) -> MappedFrame {
    let Some(item) = parse::<WebSearchItem>(body) else {
        return unknown(raw);
    };
    if !completed {
        let payload = EventPayload::ToolCall {
            call_id: item.id,
            tool: "web_search".to_owned(),
            input: json!({ "query": item.query, "action": item.action }),
        };
        return MappedFrame::Events(vec![Mapped::new("tool_call", payload, raw, Some(native_turn))]);
    }
    let payload = EventPayload::ToolUpdate {
        call_id: item.id,
        // `results` 缺失说明没有读回结果；Web 搜索没有失败枚举，按完成处理。
        status: ToolStatus::Completed,
        output: item.results.map(|results| results.to_string()),
    };
    MappedFrame::Events(vec![Mapped::new("tool_update", payload, raw, Some(native_turn))])
}

fn map_mcp_tool_call(completed: bool, body: &Value, raw: Value, native_turn: String) -> MappedFrame {
    let Some(item) = parse::<McpToolCallItem>(body) else {
        return unknown(raw);
    };
    if !completed {
        if item.status != McpToolCallStatus::InProgress {
            return unknown(raw);
        }
        let payload = EventPayload::ToolCall {
            call_id: item.id,
            tool: format!("mcp:{}:{}", item.server, item.tool),
            input: item.arguments,
        };
        return MappedFrame::Events(vec![Mapped::new("tool_call", payload, raw, Some(native_turn))]);
    }
    let status = match item.status {
        McpToolCallStatus::Completed => ToolStatus::Completed,
        McpToolCallStatus::Failed => ToolStatus::Failed,
        McpToolCallStatus::InProgress => ToolStatus::Running,
    };
    let payload = EventPayload::ToolUpdate {
        call_id: item.id,
        status,
        output: item.result.map(|result| result.to_string()),
    };
    MappedFrame::Events(vec![Mapped::new("tool_update", payload, raw, Some(native_turn))])
}

fn map_usage(params: Value, raw: Value) -> MappedFrame {
    let Some(n) = parse::<TokenUsageNotification>(&params) else {
        return unknown(raw);
    };
    let last = n.token_usage.last;
    let payload = EventPayload::Usage {
        input_tokens: Some(last.input_tokens),
        output_tokens: Some(last.output_with_reasoning()),
        cost_usd: None,
    };
    MappedFrame::Events(vec![Mapped::new("usage", payload, raw, Some(n.turn_id))])
}

fn map_error(params: Value, raw: Value) -> MappedFrame {
    let Some(n) = parse::<ErrorNotification>(&params) else {
        return unknown(raw);
    };
    // `willRetry` 表示 Codex 会在同一回合自动重试：保留为原生帧（不当作失败）。
    if n.will_retry {
        return unknown(raw);
    }
    let code = n
        .error
        .codex_error_info
        .as_ref()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "codex_error".to_owned());
    let payload = EventPayload::Error {
        code,
        detail: Some(n.error.message),
    };
    MappedFrame::Events(vec![Mapped::new("error", payload, raw, n.turn_id)])
}

fn map_request(id: Value, method: &str, params: Value, raw: Value) -> MappedFrame {
    // 被拒绝的请求也要保留回合归属：上游会把可关联的请求（例如 MCP elicitation）
    // 连同当前 `turnId` 一起发过来，丢掉它会让“不支持的请求”变成无归属的会话级事件。
    // 注意 `params_turn_id` 取的是**整帧**的 `params`（它自己再取一层 `params`）。
    let native_turn = params_turn_id(&raw);
    let unsupported = |id: Value| MappedFrame::UnsupportedRequest {
        id,
        native_turn: native_turn.clone(),
        raw: raw.clone(),
    };
    match method {
        "item/commandExecution/requestApproval" => {
            let Some(p) = parse::<CommandExecutionApprovalParams>(&params) else {
                return unsupported(id);
            };
            let offered = p.offered_decisions().map(|list| {
                list.into_iter()
                    .map(|decision| decision.wire().to_owned())
                    .collect::<Vec<_>>()
            });
            let input = json!({
                "command": p.command,
                "cwd": p.cwd,
                "reason": p.reason,
                "command_actions": p.command_actions,
                "available_decisions": p.available_decisions,
                "proposed_execpolicy_amendment": p.proposed_execpolicy_amendment,
                "item_id": p.item_id,
                "kind": p.kind,
            });
            MappedFrame::Approval(Approval {
                rpc_id: id,
                kind: ApprovalKind::CommandExecution,
                native_turn: p.turn_id,
                tool: "command_execution".to_owned(),
                input,
                permissions: Value::Null,
                offered,
                raw,
            })
        }
        "item/fileChange/requestApproval" => {
            let Some(p) = parse::<FileChangeApprovalParams>(&params) else {
                return unsupported(id);
            };
            let offered = p.offered_decisions().map(|list| {
                list.into_iter()
                    .map(|decision| decision.wire().to_owned())
                    .collect::<Vec<_>>()
            });
            let input = json!({
                "grant_root": p.grant_root,
                "reason": p.reason,
                "item_id": p.item_id,
                "available_decisions": p.available_decisions,
            });
            MappedFrame::Approval(Approval {
                rpc_id: id,
                kind: ApprovalKind::FileChange,
                native_turn: p.turn_id,
                tool: "file_change".to_owned(),
                input,
                permissions: Value::Null,
                offered,
                raw,
            })
        }
        "item/permissions/requestApproval" => {
            let Some(p) = parse::<PermissionsApprovalParams>(&params) else {
                return unsupported(id);
            };
            let input = json!({
                "cwd": p.cwd,
                "permissions": p.permissions,
                "reason": p.reason,
                "item_id": p.item_id,
            });
            MappedFrame::Approval(Approval {
                rpc_id: id,
                kind: ApprovalKind::Permissions,
                native_turn: p.turn_id,
                tool: "permissions".to_owned(),
                input,
                permissions: p.permissions,
                offered: None,
                raw,
            })
        }
        _ => unsupported(id),
    }
}

/// 无法映射的帧：统一负载是 `NativeEvent`，来源就是原始帧本身。
///
/// 帧带 `turnId`（或 `turn.id`）时保留回合归属，驱动可把它归到当前回合，而不是当作
/// 会话级事件。
fn unknown(raw: Value) -> MappedFrame {
    let native_turn = params_turn_id(&raw);
    MappedFrame::Events(vec![Mapped::new(
        "native_event",
        EventPayload::NativeEvent {
            provider: PROVIDER.to_owned(),
            raw: raw.clone(),
        },
        raw,
        native_turn,
    )])
}

/// 从帧的 `params` 里取原生回合 id：`turnId` 优先，其次 `turn.id`。
///
/// 通知、服务端请求与响应都用同一套取值规则（响应是 `{"turn": {"id": ...}}`，
/// 请求/通知是 `turnId`）。
fn params_turn_id(raw: &Value) -> Option<String> {
    let params = raw.get("params")?;
    params
        .get("turnId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            params
                .get("turn")
                .and_then(|turn| turn.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(method: &str, params: Value) -> CodexIncoming {
        CodexIncoming::Notification {
            method: method.to_owned(),
            params: params.clone(),
            raw: json!({"jsonrpc": "2.0", "method": method, "params": params}),
        }
    }

    fn events_of(frame: CodexIncoming) -> Vec<Mapped> {
        match map_frame(frame) {
            MappedFrame::Events(events) => events,
            other => panic!("expected events, got {other:?}"),
        }
    }

    fn assert_native(frame: CodexIncoming) {
        let events = events_of(frame);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(events[0].payload, EventPayload::NativeEvent { .. }),
            "expected NativeEvent, got {:?}",
            events[0].payload
        );
    }

    fn command_item(status: &str, extra: Value) -> Value {
        let mut item = json!({
            "type": "commandExecution",
            "id": "exec-1",
            "command": "pwd",
            "commandActions": [],
            "cwd": "/tmp",
            "status": status,
            "aggregatedOutput": null,
            "durationMs": null,
            "exitCode": null,
            "pluginId": null,
            "processId": null,
            "scriptPath": null,
            "source": "agent",
        });
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                item[key] = value;
            }
        }
        item
    }

    fn file_change_item(status: &str, kind: Value) -> Value {
        json!({
            "type": "fileChange",
            "id": "fc-1",
            "status": status,
            "changes": [{"path": "a.txt", "kind": kind, "diff": "+"}],
        })
    }

    #[test]
    fn maps_agent_message_delta_to_text_delta() {
        let events = events_of(notification(
            "item/agentMessage/delta",
            json!({"threadId":"t","turnId":"turn-1","itemId":"m","delta":"hi"}),
        ));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload, EventPayload::TextDelta { text: "hi".to_owned() });
        assert_eq!(events[0].native_turn.as_deref(), Some("turn-1"));
        // 原生帧保留 RPC 信封。
        assert_eq!(events[0].raw["jsonrpc"], "2.0");
        assert_eq!(events[0].raw["method"], "item/agentMessage/delta");
    }

    /// 未知字段让整帧降级：绝不产出「半懂」的 `TextDelta`。
    #[test]
    fn unknown_field_on_a_delta_degrades_to_native_event() {
        assert_native(notification(
            "item/agentMessage/delta",
            json!({"threadId":"t","turnId":"turn-1","itemId":"m","delta":"hi","futureField":1}),
        ));
    }

    #[test]
    fn maps_reasoning_delta() {
        let events = events_of(notification(
            "item/reasoning/textDelta",
            json!({"threadId":"t","turnId":"turn-1","itemId":"r","contentIndex":0,"delta":"think"}),
        ));
        assert_eq!(
            events[0].payload,
            EventPayload::Reasoning {
                text: "think".to_owned()
            }
        );
        let summary = events_of(notification(
            "item/reasoning/summaryTextDelta",
            json!({"threadId":"t","turnId":"turn-1","itemId":"r","summaryIndex":0,"delta":"sum"}),
        ));
        assert_eq!(summary[0].payload, EventPayload::Reasoning { text: "sum".to_owned() });
    }

    #[test]
    fn maps_turn_completed_status() {
        for (status, outcome) in [
            ("completed", TurnOutcome::Completed),
            ("interrupted", TurnOutcome::Cancelled),
            ("failed", TurnOutcome::Failed),
        ] {
            match map_frame(notification(
                "turn/completed",
                json!({"threadId":"t","turn":{"id":"turn-1","items":[],"status":status}}),
            )) {
                MappedFrame::TurnCompleted { outcome: got, raw, .. } => {
                    assert_eq!(got, outcome);
                    // 终止事件的来源是原始 turn/completed 帧，不是重建的摘要。
                    assert_eq!(raw["method"], "turn/completed");
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        // inProgress 不是终止：保留为原生帧。
        assert_native(notification(
            "turn/completed",
            json!({"threadId":"t","turn":{"id":"turn-1","items":[],"status":"inProgress"}}),
        ));
    }

    #[test]
    fn maps_command_execution_item() {
        let started = events_of(notification(
            "item/started",
            json!({"threadId":"t","turnId":"turn-1","startedAtMs":1,"item":command_item("inProgress", json!({}))}),
        ));
        match &started[0].payload {
            EventPayload::ToolCall { call_id, tool, .. } => {
                assert_eq!(call_id, "exec-1");
                assert_eq!(tool, "command_execution");
            }
            other => panic!("unexpected {other:?}"),
        }
        let completed = events_of(notification(
            "item/completed",
            json!({"threadId":"t","turnId":"turn-1","completedAtMs":1,
                   "item": command_item("completed", json!({"aggregatedOutput": "done"}))}),
        ));
        assert_eq!(
            completed[0].payload,
            EventPayload::ToolUpdate {
                call_id: "exec-1".to_owned(),
                status: ToolStatus::Completed,
                output: Some("done".to_owned()),
            }
        );
    }

    #[test]
    fn maps_file_change_completion_to_per_file_events() {
        let events = events_of(notification(
            "item/completed",
            json!({"threadId":"t","turnId":"turn-1","completedAtMs":1,"item":{
                "type":"fileChange","id":"fc-1","status":"completed","changes":[
                    {"path":"a.txt","kind":{"type":"add"},"diff":"+"},
                    {"path":"b.txt","kind":{"type":"delete"},"diff":"-"},
                    {"path":"c.txt","kind":{"type":"update","move_path":null},"diff":"~"}
                ]
            }}),
        ));
        assert_eq!(events.len(), 3);
        assert_eq!(
            events[0].payload,
            EventPayload::FileChange {
                path: "a.txt".to_owned(),
                kind: FileChangeKind::Add
            }
        );
        assert_eq!(
            events[1].payload,
            EventPayload::FileChange {
                path: "b.txt".to_owned(),
                kind: FileChangeKind::Delete
            }
        );
        assert_eq!(
            events[2].payload,
            EventPayload::FileChange {
                path: "c.txt".to_owned(),
                kind: FileChangeKind::Modify
            }
        );
    }

    /// 未知 `kind.type` 不得被猜成 `Modify`。
    #[test]
    fn unknown_patch_kind_degrades_to_native_event() {
        assert_native(notification(
            "item/completed",
            json!({"threadId":"t","turnId":"turn-1","completedAtMs":1,
                   "item": file_change_item("completed", json!({"type":"teleport"}))}),
        ));
    }

    /// `item/started` 里自称 `completed` 的 fileChange 不是结果。
    #[test]
    fn started_file_change_never_reports_a_file_change() {
        let frame = notification(
            "item/started",
            json!({"threadId":"t","turnId":"turn-1","startedAtMs":1,
                   "item": file_change_item("completed", json!({"type":"add"}))}),
        );
        match map_frame(frame) {
            MappedFrame::Ignore => {}
            MappedFrame::Events(events) => assert!(
                events
                    .iter()
                    .all(|event| !matches!(event.payload, EventPayload::FileChange { .. })),
                "started fileChange must not produce FileChange: {:?}",
                events[0].payload
            ),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// 被拒绝/失败的 fileChange 没有真正修改文件，不能发 FileChange。
    #[test]
    fn declined_file_change_is_a_failed_tool_update() {
        for status in ["declined", "failed"] {
            let events = events_of(notification(
                "item/completed",
                json!({"threadId":"t","turnId":"turn-1","completedAtMs":1,
                       "item": file_change_item(status, json!({"type":"add"}))}),
            ));
            assert!(
                events
                    .iter()
                    .all(|event| !matches!(event.payload, EventPayload::FileChange { .. })),
                "status {status} must not produce FileChange"
            );
            assert!(events.iter().any(|event| matches!(
                event.payload,
                EventPayload::ToolUpdate {
                    status: ToolStatus::Failed,
                    ..
                }
            )));
        }
    }

    /// 嵌套形状的额外字段同样让整帧降级（minor #6）。
    ///
    /// `kind` 是 `{"type":"add"}` 这样的对象分支；旧实现只校验了顶层字段，于是
    /// `{"type":"add","futureField":true}` 仍会被当成 `FileChange{Add}`。
    #[test]
    fn extra_field_inside_patch_kind_degrades_to_native_event() {
        for kind in [
            json!({"type": "add", "futureField": true}),
            json!({"type": "delete", "content": "x"}),
            json!({"type": "update", "move_path": null, "futureField": 1}),
        ] {
            let frame = notification(
                "item/completed",
                json!({"threadId":"t","turnId":"turn-1","completedAtMs":1,
                       "item": file_change_item("completed", kind.clone())}),
            );
            // 直接断言「这个 kind 解析失败」，而不是只断言结果：门禁失效时这条先失败。
            let parsed: Result<crate::codex::types::PatchChangeKind, _> = serde_json::from_value(kind.clone());
            assert!(
                parsed.is_err(),
                "an extra field inside a patch kind must fail to parse: {kind}"
            );
            let events = events_of(frame);
            assert!(
                events
                    .iter()
                    .all(|event| !matches!(event.payload, EventPayload::FileChange { .. })),
                "a patch kind with an extra field must not produce FileChange: {kind}"
            );
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event.payload, EventPayload::NativeEvent { .. })),
                "the frame must be preserved: {kind}"
            );
        }
    }

    /// `commandActions[]` 里未知的 `type` 让整帧降级（minor #6）。
    ///
    /// 命令动作是「这个工具要做什么」的一部分，未知形态比没有更糟；旧实现原样透传，
    /// 于是 `{"type":"futureAction"}` 仍会产出 `PermissionRequest` / `ToolCall`。
    #[test]
    fn unknown_command_action_degrades_to_native_event() {
        let item = command_item(
            "inProgress",
            json!({
                "commandActions": [{"type": "futureAction", "command": "ls"}]
            }),
        );
        assert_native(notification(
            "item/started",
            json!({"threadId":"t","turnId":"turn-1","startedAtMs":1,"item":item}),
        ));
        // 审批请求走同一条校验：未知动作让请求变成「不支持」，绝不产出 PermissionRequest。
        let frame = CodexIncoming::Request {
            id: json!(7),
            method: "item/commandExecution/requestApproval".to_owned(),
            params: json!({
                "threadId": "t", "turnId": "turn-1", "itemId": "exec-1", "startedAtMs": 1,
                "command": "ls",
                "commandActions": [{"type": "futureAction", "command": "ls"}],
                "availableDecisions": ["accept", "cancel"],
            }),
            raw: json!({"jsonrpc": "2.0", "id": 7, "method": "item/commandExecution/requestApproval"}),
        };
        assert!(
            matches!(map_frame(frame), MappedFrame::UnsupportedRequest { .. }),
            "an approval request with an unknown command action must not be approved"
        );
    }

    /// 条目里出现 schema 之外的字段：整帧降级，不产出半懂的事件。
    #[test]
    fn unknown_item_field_degrades_to_native_event() {
        let item = command_item("inProgress", json!({"futureField": 1}));
        assert_native(notification(
            "item/started",
            json!({"threadId":"t","turnId":"turn-1","startedAtMs":1,"item":item}),
        ));
    }

    #[test]
    fn unknown_notification_is_preserved() {
        let raw = json!({"jsonrpc":"2.0","method":"future/event","params":{"x":1}});
        let events = events_of(CodexIncoming::Notification {
            method: "future/event".to_owned(),
            params: json!({"x":1}),
            raw: raw.clone(),
        });
        match &events[0].payload {
            EventPayload::NativeEvent { raw: kept, .. } => assert_eq!(kept, &raw),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// 带 turnId 的未知通知保留回合归属（不会被当成会话级事件）。
    #[test]
    fn unknown_notification_keeps_turn_attribution() {
        let events = events_of(notification(
            "future/event",
            json!({"threadId":"t","turnId":"turn-1","x":1}),
        ));
        assert_eq!(events[0].native_turn.as_deref(), Some("turn-1"));
    }

    fn command_approval(offered: Option<Vec<&str>>) -> Approval {
        Approval {
            rpc_id: json!(0),
            kind: ApprovalKind::CommandExecution,
            native_turn: "turn-1".to_owned(),
            tool: "command_execution".to_owned(),
            input: Value::Null,
            permissions: Value::Null,
            offered: offered.map(|list| list.into_iter().map(str::to_owned).collect()),
            raw: Value::Null,
        }
    }

    #[test]
    fn approval_decisions_map_to_offered_values() {
        let approval = command_approval(Some(vec!["accept", "cancel"]));
        assert_eq!(
            approval.response(PermissionDecision::Allow).unwrap(),
            json!({"decision":"accept"})
        );
        assert_eq!(
            approval.response(PermissionDecision::Deny).unwrap(),
            json!({"decision":"cancel"})
        );
    }

    /// `acceptForSession` 不在可用决策里：明确报错，不降级为 `accept`。
    #[test]
    fn allow_for_session_is_rejected_when_not_offered() {
        let approval = command_approval(Some(vec!["accept", "cancel"]));
        match approval.response(PermissionDecision::AllowForSession) {
            Err(ProviderError::UnsupportedWithReason { capability, reason }) => {
                assert_eq!(capability, Capability::PermissionRequests);
                assert!(reason.contains("acceptForSession"), "{reason}");
            }
            other => panic!("expected UnsupportedWithReason, got {other:?}"),
        }
        // 同一请求仍可用 Allow 回应。
        assert!(approval.response(PermissionDecision::Allow).is_ok());
    }

    #[test]
    fn approval_without_restrictions_accepts_all_decisions() {
        let approval = command_approval(None);
        assert_eq!(
            approval.response(PermissionDecision::AllowForSession).unwrap(),
            json!({"decision":"acceptForSession"})
        );
    }

    #[test]
    fn approval_deny_declines_when_interrupt_not_offered() {
        let approval = command_approval(Some(vec!["accept", "decline"]));
        assert_eq!(
            approval.response(PermissionDecision::Deny).unwrap(),
            json!({"decision":"decline"})
        );
    }

    /// 服务端只提供 `accept`：拒绝也必须报错，不能擅自发 `decline`。
    #[test]
    fn deny_is_rejected_when_neither_cancel_nor_decline_is_offered() {
        let approval = command_approval(Some(vec!["accept"]));
        match approval.response(PermissionDecision::Deny) {
            Err(ProviderError::UnsupportedWithReason { .. }) => {}
            other => panic!("expected UnsupportedWithReason, got {other:?}"),
        }
    }

    #[test]
    fn permissions_approval_echoes_profile_and_scope() {
        let profile = json!({"network":{"enabled":true}});
        let approval = Approval {
            rpc_id: json!(0),
            kind: ApprovalKind::Permissions,
            native_turn: "turn-1".to_owned(),
            tool: "permissions".to_owned(),
            input: Value::Null,
            permissions: profile.clone(),
            offered: None,
            raw: Value::Null,
        };
        assert_eq!(
            approval.response(PermissionDecision::Allow).unwrap(),
            json!({"permissions": profile, "scope": "turn"})
        );
        assert_eq!(
            approval.response(PermissionDecision::AllowForSession).unwrap(),
            json!({"permissions": profile, "scope": "session"})
        );
        assert_eq!(
            approval.response(PermissionDecision::Deny).unwrap(),
            json!({"permissions": {}, "scope": "turn"})
        );
    }

    #[test]
    fn retryable_error_is_not_a_failure_event() {
        assert_native(notification(
            "error",
            json!({"threadId":"t","turnId":"turn-1","willRetry":true,
                   "error":{"message":"rate limited"}}),
        ));
    }

    #[test]
    fn unsupported_server_request_is_flagged() {
        let frame = CodexIncoming::Request {
            id: json!(9),
            method: "account/chatgptAuthTokens/refresh".to_owned(),
            params: json!({}),
            raw: json!({"id":9,"method":"account/chatgptAuthTokens/refresh"}),
        };
        assert!(matches!(map_frame(frame), MappedFrame::UnsupportedRequest { .. }));
    }

    #[test]
    fn approval_request_keeps_offered_decisions() {
        let params = json!({
            "threadId":"t","turnId":"turn-1","itemId":"exec-1","startedAtMs":1,
            "availableDecisions":["accept",{"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["pwd"]}},"cancel"]
        });
        let frame = CodexIncoming::Request {
            id: json!(0),
            method: "item/commandExecution/requestApproval".to_owned(),
            params: params.clone(),
            raw: json!({"jsonrpc":"2.0","id":0,"method":"item/commandExecution/requestApproval","params":params}),
        };
        let MappedFrame::Approval(approval) = map_frame(frame) else {
            panic!("expected approval");
        };
        // 对象分支被丢弃：只保留我们真的会发送的字符串决策。
        assert_eq!(
            approval.offered.as_deref(),
            Some(["accept".to_owned(), "cancel".to_owned()].as_slice())
        );
        // 原始请求帧保留（含 id）。
        assert_eq!(approval.raw["id"], 0);
    }
}
