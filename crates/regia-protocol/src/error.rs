use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 稳定的机器可读错误码。客户端据此本地化；新增变体只能追加。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    ProtocolIncompatible,
    HandshakeRequired,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    NotFound,
    WorkspaceNotFound,
    ProviderUnavailable,
    Unsupported,
    TurnInProgress,
    NoActiveTurn,
    AlreadyDecided,
    /// 同一个 `command_id` 已被用于另一个方法。
    CommandIdConflict,
    /// steering 的目标回合与当前回合不一致。
    TurnMismatch,
    /// 想追加输入的回合已不在运行（已结束或从未开始）。
    TurnNotRunning,
    /// 目标原生会话已被另一个活跃会话独占。
    SessionBusy,
    Lagged,
    ShuttingDown,
    Internal,
    /// 未来版本新增、本端不认识的错误码。
    #[serde(other)]
    Unknown,
}

impl ErrorKind {
    /// JSON-RPC `error.code`。语义以 `kind` 为准，code 只做粗分类。
    pub fn rpc_code(self) -> i64 {
        match self {
            ErrorKind::InvalidRequest => -32600,
            ErrorKind::MethodNotFound => -32601,
            ErrorKind::InvalidParams => -32602,
            ErrorKind::Internal => -32603,
            _ => -32000,
        }
    }
}

/// 放在 JSON-RPC `error.data` 中的结构化错误。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{kind:?}")]
pub struct ProtocolError {
    pub kind: ErrorKind,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
    /// 仅供诊断的英文信息；客户端不得依赖其内容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ProtocolError {
    pub fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            params: Map::new(),
            detail: None,
        }
    }

    pub fn param(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.params.insert(key.to_owned(), value.into());
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn not_found(resource: &str, id: impl ToString) -> Self {
        Self::new(ErrorKind::NotFound)
            .param("resource", resource)
            .param("id", id.to_string())
    }
}
