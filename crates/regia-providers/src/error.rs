//! Provider 层错误。调用方按 [`ProviderError::kind`] 映射为协议错误码。

use crate::Capability;
use regia_protocol::ErrorKind;
use regia_protocol::ids::{PermissionRequestId, TurnId};
use std::fmt;

/// Adapter/会话操作失败。变体只承载机器可读信息，不含面向用户的文案。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProviderError {
    /// 调用了 Adapter 未声明的能力；不会静默模拟。
    #[error("capability {capability} is not supported")]
    Unsupported { capability: Capability },
    /// 能力整体可用，但这次调用的具体形态不受支持（例如 `AllowForSession` 缺少可应用的
    /// 会话级原生建议）。调用方可以改用更窄的请求，状态不变。
    #[error("unsupported {capability}: {reason}")]
    UnsupportedWithReason { capability: Capability, reason: String },
    /// 某回合正在进行，且不能开始新回合。
    #[error("turn {turn_id} is in progress")]
    TurnInProgress { turn_id: TurnId },
    /// Provider reports an active turn without revealing its local identifier.
    #[error("provider reports a turn in progress")]
    TurnInProgressUnknown,
    /// 会话空闲，没有可取消的回合。
    #[error("no active turn")]
    NoActiveTurn,
    /// steering 的目标回合与当前回合不一致。
    #[error("steering target {expected} does not match active turn {active}")]
    TurnMismatch { expected: TurnId, active: TurnId },
    /// steering 的目标回合已不在运行。
    #[error("turn {turn_id} is not running")]
    TurnNotRunning { turn_id: TurnId },
    /// 权限请求已被回应过、已随回合终止失效，或从未存在。
    #[error("permission request {request_id} is no longer pending")]
    AlreadyDecided { request_id: PermissionRequestId },
    /// 原生会话 id 未知，无法恢复。
    #[error("unknown native session {native_session_id}")]
    UnknownSession { native_session_id: String },
    /// 该原生会话已被另一个活跃会话独占（同一 id 同时只能有一个 worker）。
    #[error("native session {native_session_id} is already in use")]
    SessionBusy { native_session_id: String },
    /// Provider 在登记取消前已拒绝请求。
    #[error("provider unavailable: {detail}")]
    CancelNotRegistered { detail: String },
    /// Agent 进程或连接不可用。
    #[error("provider unavailable: {detail}")]
    Unavailable { detail: String },
    /// Agent 进程在回合中退出。
    #[error("agent process exited during turn")]
    Crashed { detail: Option<String> },
    /// 其它内部错误。
    #[error("internal provider error: {detail}")]
    Internal { detail: String },
}

impl ProviderError {
    pub fn unsupported(capability: Capability) -> Self {
        Self::Unsupported { capability }
    }

    pub fn internal(detail: impl fmt::Display) -> Self {
        Self::Internal {
            detail: detail.to_string(),
        }
    }

    pub fn unavailable(detail: impl fmt::Display) -> Self {
        Self::Unavailable {
            detail: detail.to_string(),
        }
    }

    /// 映射为协议的稳定错误码。
    pub fn kind(&self) -> ErrorKind {
        match self {
            ProviderError::Unsupported { .. } | ProviderError::UnsupportedWithReason { .. } => ErrorKind::Unsupported,
            ProviderError::TurnInProgress { .. } | ProviderError::TurnInProgressUnknown => ErrorKind::TurnInProgress,
            ProviderError::NoActiveTurn => ErrorKind::NoActiveTurn,
            ProviderError::TurnMismatch { .. } => ErrorKind::TurnMismatch,
            ProviderError::TurnNotRunning { .. } => ErrorKind::TurnNotRunning,
            ProviderError::AlreadyDecided { .. } => ErrorKind::AlreadyDecided,
            ProviderError::UnknownSession { .. } => ErrorKind::NotFound,
            ProviderError::SessionBusy { .. } => ErrorKind::SessionBusy,
            ProviderError::Unavailable { .. }
            | ProviderError::CancelNotRegistered { .. }
            | ProviderError::Crashed { .. } => ErrorKind::ProviderUnavailable,
            ProviderError::Internal { .. } => ErrorKind::Internal,
        }
    }
}

impl From<ProviderError> for regia_protocol::ProtocolError {
    fn from(err: ProviderError) -> Self {
        let mut out = regia_protocol::ProtocolError::new(err.kind());
        match &err {
            ProviderError::Unsupported { capability } => {
                out = out.param("capability", capability.as_str());
            }
            ProviderError::UnsupportedWithReason { capability, reason } => {
                out = out
                    .param("capability", capability.as_str())
                    .param("reason", reason.clone());
            }
            ProviderError::TurnInProgress { turn_id } | ProviderError::TurnNotRunning { turn_id } => {
                out = out.param("turn_id", turn_id.to_string());
            }
            ProviderError::TurnMismatch { expected, active } => {
                out = out
                    .param("turn_id", expected.to_string())
                    .param("active_turn_id", active.to_string());
            }
            ProviderError::AlreadyDecided { request_id } => {
                out = out.param("request_id", request_id.to_string());
            }
            ProviderError::UnknownSession { native_session_id } | ProviderError::SessionBusy { native_session_id } => {
                out = out
                    .param("resource", "native_session")
                    .param("id", native_session_id.clone());
            }
            ProviderError::Internal { detail }
            | ProviderError::Unavailable { detail }
            | ProviderError::CancelNotRegistered { detail }
            | ProviderError::Crashed { detail: Some(detail) } => {
                out = out.detail(detail.clone());
            }
            ProviderError::TurnInProgressUnknown
            | ProviderError::NoActiveTurn
            | ProviderError::Crashed { detail: None } => {}
        }
        out
    }
}
