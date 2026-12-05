//! 统一事件。每条事件持久化后才广播，带 Host 内 `host_seq` 与 Thread 内 `thread_seq`。

use crate::ids::{NativeSessionId, PermissionRequestId, ThreadId, TurnId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 推送给客户端的事件信封。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub host_seq: u64,
    pub thread_id: ThreadId,
    pub thread_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// Unix 毫秒。
    pub ts_ms: i64,
    pub event: Event,
}

/// 事件本体（尚未分配序号）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    #[serde(flatten)]
    pub payload: EventPayload,
    /// 来源原生事件的引用（存储中 native_events 的序号），用于诊断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_ref: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_type: Option<String>,
}

impl From<EventPayload> for Event {
    fn from(payload: EventPayload) -> Self {
        Self {
            payload,
            native_ref: None,
            truncated: None,
            original_bytes: None,
            native_type: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    AllowForSession,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Add,
    Modify,
    Delete,
}

/// 事件负载。线格式由 `type` 区分；同一 `major` 内只允许追加变体。
///
/// 新增类型由 [`EventPayload::Unknown`] 兜底：旧客户端仍能完整解析信封、读取原始
/// `type` 与 JSON，并推进 `host_seq` 游标，不会因为遇到未知事件而断开。
///
/// 序列化与反序列化都是手写的（见 [`KnownPayload`]）：已知 `type` 的负载按严格形状读写，
/// 只有真正不认识的 `type` 才会落到 [`EventPayload::Unknown`]。
#[derive(Debug, Clone, PartialEq)]
pub enum EventPayload {
    /// 用户输入（回合开始）。
    UserMessage {
        text: String,
    },
    TurnStarted,
    TextDelta {
        text: String,
    },
    /// 仅当供应商公开提供推理内容时出现。
    Reasoning {
        text: String,
    },
    ToolCall {
        call_id: String,
        tool: String,
        input: Value,
    },
    ToolUpdate {
        call_id: String,
        status: ToolStatus,
        output: Option<String>,
    },
    PermissionRequest {
        request_id: PermissionRequestId,
        tool: String,
        input: Value,
    },
    PermissionResolved {
        request_id: PermissionRequestId,
        decision: PermissionDecision,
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
    /// 每个回合以且仅以一个 TurnEnd 结束。
    TurnEnd {
        outcome: TurnOutcome,
        reason: Option<String>,
    },
    /// 机器可读错误码；`detail` 仅供诊断。
    Error {
        code: String,
        detail: Option<String>,
    },
    /// 无法映射的原生事件，原样保留。
    NativeEvent {
        provider: String,
        raw: Value,
    },
    /// 会话级事件：Adapter 首次获知原生会话 id（例如 Claude Code 在首轮输出后才给出）。
    ///
    /// 该事件不属于任何回合（信封的 `turn_id` 为 `None`）；core 收到后持久化，供
    /// daemon 重启后恢复。若 Adapter 在建立会话时已知 id，可立即发出。
    NativeSessionAssigned {
        native_session_id: NativeSessionId,
    },
    ThreadUpdated {
        title: Option<String>,
        archived: bool,
    },
    /// 本端不认识的 `type`（较新的 daemon 在同一 `major` 内追加的事件类型）。
    ///
    /// `raw` 是去除 `type` 后的整段 JSON；`type_name` 保留原始类型。
    Unknown {
        type_name: String,
        raw: Map<String, Value>,
    },
}

/// 已知事件类型的线格式。只用于 serde 转换，不对外暴露。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum KnownPayload {
    UserMessage {
        text: String,
    },
    TurnStarted,
    TextDelta {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        call_id: String,
        tool: String,
        #[serde(default)]
        input: Value,
    },
    ToolUpdate {
        call_id: String,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    PermissionRequest {
        request_id: PermissionRequestId,
        tool: String,
        #[serde(default)]
        input: Value,
    },
    PermissionResolved {
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    },
    FileChange {
        path: String,
        kind: FileChangeKind,
    },
    Usage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    TurnEnd {
        outcome: TurnOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Error {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    NativeEvent {
        provider: String,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        raw: Value,
    },
    NativeSessionAssigned {
        native_session_id: NativeSessionId,
    },
    ThreadUpdated {
        title: Option<String>,
        archived: bool,
    },
}

/// 已知类型的线格式字符串，顺序与 [`EventPayload::KNOWN_TAGS`] 一致。
fn known_tag(known: &KnownPayload) -> &'static str {
    match known {
        KnownPayload::UserMessage { .. } => "user_message",
        KnownPayload::TurnStarted => "turn_started",
        KnownPayload::TextDelta { .. } => "text_delta",
        KnownPayload::Reasoning { .. } => "reasoning",
        KnownPayload::ToolCall { .. } => "tool_call",
        KnownPayload::ToolUpdate { .. } => "tool_update",
        KnownPayload::PermissionRequest { .. } => "permission_request",
        KnownPayload::PermissionResolved { .. } => "permission_resolved",
        KnownPayload::FileChange { .. } => "file_change",
        KnownPayload::Usage { .. } => "usage",
        KnownPayload::TurnEnd { .. } => "turn_end",
        KnownPayload::Error { .. } => "error",
        KnownPayload::NativeEvent { .. } => "native_event",
        KnownPayload::NativeSessionAssigned { .. } => "native_session_assigned",
        KnownPayload::ThreadUpdated { .. } => "thread_updated",
    }
}

impl From<KnownPayload> for EventPayload {
    fn from(known: KnownPayload) -> Self {
        match known {
            KnownPayload::UserMessage { text } => EventPayload::UserMessage { text },
            KnownPayload::TurnStarted => EventPayload::TurnStarted,
            KnownPayload::TextDelta { text } => EventPayload::TextDelta { text },
            KnownPayload::Reasoning { text } => EventPayload::Reasoning { text },
            KnownPayload::ToolCall { call_id, tool, input } => EventPayload::ToolCall { call_id, tool, input },
            KnownPayload::ToolUpdate {
                call_id,
                status,
                output,
            } => EventPayload::ToolUpdate {
                call_id,
                status,
                output,
            },
            KnownPayload::PermissionRequest {
                request_id,
                tool,
                input,
            } => EventPayload::PermissionRequest {
                request_id,
                tool,
                input,
            },
            KnownPayload::PermissionResolved { request_id, decision } => {
                EventPayload::PermissionResolved { request_id, decision }
            }
            KnownPayload::FileChange { path, kind } => EventPayload::FileChange { path, kind },
            KnownPayload::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            } => EventPayload::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            },
            KnownPayload::TurnEnd { outcome, reason } => EventPayload::TurnEnd { outcome, reason },
            KnownPayload::Error { code, detail } => EventPayload::Error { code, detail },
            KnownPayload::NativeEvent { provider, raw } => EventPayload::NativeEvent { provider, raw },
            KnownPayload::ThreadUpdated { title, archived } => EventPayload::ThreadUpdated { title, archived },
            KnownPayload::NativeSessionAssigned { native_session_id } => {
                EventPayload::NativeSessionAssigned { native_session_id }
            }
        }
    }
}

impl From<EventPayload> for KnownPayload {
    /// 未知事件没有已知线格式；调用方必须先确认 `kind` 已知。
    fn from(payload: EventPayload) -> Self {
        match payload {
            EventPayload::UserMessage { text } => KnownPayload::UserMessage { text },
            EventPayload::TurnStarted => KnownPayload::TurnStarted,
            EventPayload::TextDelta { text } => KnownPayload::TextDelta { text },
            EventPayload::Reasoning { text } => KnownPayload::Reasoning { text },
            EventPayload::ToolCall { call_id, tool, input } => KnownPayload::ToolCall { call_id, tool, input },
            EventPayload::ToolUpdate {
                call_id,
                status,
                output,
            } => KnownPayload::ToolUpdate {
                call_id,
                status,
                output,
            },
            EventPayload::PermissionRequest {
                request_id,
                tool,
                input,
            } => KnownPayload::PermissionRequest {
                request_id,
                tool,
                input,
            },
            EventPayload::PermissionResolved { request_id, decision } => {
                KnownPayload::PermissionResolved { request_id, decision }
            }
            EventPayload::FileChange { path, kind } => KnownPayload::FileChange { path, kind },
            EventPayload::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            } => KnownPayload::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            },
            EventPayload::TurnEnd { outcome, reason } => KnownPayload::TurnEnd { outcome, reason },
            EventPayload::Error { code, detail } => KnownPayload::Error { code, detail },
            EventPayload::NativeEvent { provider, raw } => KnownPayload::NativeEvent { provider, raw },
            EventPayload::ThreadUpdated { title, archived } => KnownPayload::ThreadUpdated { title, archived },
            EventPayload::NativeSessionAssigned { native_session_id } => {
                KnownPayload::NativeSessionAssigned { native_session_id }
            }
            EventPayload::Unknown { .. } => {
                unreachable!("unknown payloads are serialized through the raw JSON path")
            }
        }
    }
}

impl EventPayload {
    /// 所有已知类型的线格式字符串。
    const KNOWN_TAGS: &'static [&'static str] = &[
        "user_message",
        "turn_started",
        "text_delta",
        "reasoning",
        "tool_call",
        "tool_update",
        "permission_request",
        "permission_resolved",
        "file_change",
        "usage",
        "turn_end",
        "error",
        "native_event",
        "native_session_assigned",
        "thread_updated",
    ];

    /// 事件的机器可读类型名，与线格式的 `type` 字段一致。
    pub fn kind(&self) -> &str {
        match self {
            EventPayload::UserMessage { .. } => "user_message",
            EventPayload::TurnStarted => "turn_started",
            EventPayload::TextDelta { .. } => "text_delta",
            EventPayload::Reasoning { .. } => "reasoning",
            EventPayload::ToolCall { .. } => "tool_call",
            EventPayload::ToolUpdate { .. } => "tool_update",
            EventPayload::PermissionRequest { .. } => "permission_request",
            EventPayload::PermissionResolved { .. } => "permission_resolved",
            EventPayload::FileChange { .. } => "file_change",
            EventPayload::Usage { .. } => "usage",
            EventPayload::TurnEnd { .. } => "turn_end",
            EventPayload::Error { .. } => "error",
            EventPayload::NativeEvent { .. } => "native_event",
            EventPayload::NativeSessionAssigned { .. } => "native_session_assigned",
            EventPayload::ThreadUpdated { .. } => "thread_updated",
            EventPayload::Unknown { type_name, .. } => type_name,
        }
    }

    /// 把本端无法识别的事件类型原样包装，用于保存与转发。
    pub fn unknown(type_name: impl Into<String>, raw: Map<String, Value>) -> Self {
        EventPayload::Unknown {
            type_name: type_name.into(),
            raw,
        }
    }
}

impl Serialize for EventPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if let EventPayload::Unknown { type_name, raw } = self {
            let mut map = Map::with_capacity(raw.len() + 1);
            map.insert("type".to_owned(), Value::String(type_name.clone()));
            map.extend(raw.clone());
            return map.serialize(serializer);
        }
        KnownPayload::from(self.clone()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EventPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;

        let value = Value::deserialize(deserializer)?;
        let Value::Object(map) = value else {
            return Err(D::Error::custom("event payload must be a JSON object"));
        };
        let type_name = match map.get("type") {
            Some(Value::String(name)) => name.clone(),
            Some(_) => return Err(D::Error::custom("event payload field \"type\" must be a string")),
            None => return Err(D::Error::missing_field("type")),
        };

        // 已知类型按严格形状解析：畸形负载必须报错，而不是退化成 Unknown。
        if Self::KNOWN_TAGS.contains(&type_name.as_str()) {
            let known: KnownPayload = serde_json::from_value(Value::Object(map)).map_err(D::Error::custom)?;
            debug_assert_eq!(known_tag(&known), type_name);
            return Ok(known.into());
        }

        let mut raw = map;
        raw.remove("type");
        Ok(EventPayload::Unknown { type_name, raw })
    }
}
