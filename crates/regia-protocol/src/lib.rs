//! Regia daemon 协议类型。
//!
//! 线格式：JSON-RPC 2.0，每条消息一行 UTF-8 JSON。本 crate 只有类型，不做 IO。
//! 规则：协议中不出现面向用户的自然语言文案；错误使用稳定的 [`ErrorKind`] 与结构化参数。

pub mod error;
pub mod event;
pub mod ids;
pub mod methods;
pub mod rpc;

pub use error::{ErrorKind, ProtocolError};
pub use event::{Event, EventEnvelope, EventPayload, TurnOutcome};
pub use ids::{CommandId, HostId, NativeSessionId, PermissionRequestId, ThreadId, TurnId};

/// 协议版本 `major.minor`。主版本不同即不兼容。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub const CURRENT: ProtocolVersion = ProtocolVersion { major: 0, minor: 6 };

    pub fn is_compatible_with(self, other: ProtocolVersion) -> bool {
        self.major == other.major
    }
}
