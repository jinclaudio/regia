//! 统一事件。每条事件持久化后才广播，带 Host 内 `host_seq` 与 Thread 内 `thread_seq`。

use crate::ids::{PermissionRequestId, ThreadId, TurnId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
}

impl From<EventPayload> for Event {
    fn from(payload: EventPayload) -> Self {
        Self {
            payload,
            native_ref: None,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    /// 每个回合以且仅以一个 TurnEnd 结束。
    TurnEnd {
        outcome: TurnOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// 机器可读错误码；`detail` 仅供诊断。
    Error {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// 无法映射的原生事件，原样保留。
    NativeEvent {
        provider: String,
        raw: Value,
    },
}
