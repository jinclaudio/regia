use serde::{Deserialize, Serialize};
use std::fmt;
pub use uuid::Uuid;

macro_rules! id_type {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            /// 生成按时间排序的新 id（UUIDv7）。
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

id_type!(
    /// Host 标识，daemon 首次启动时生成并持久化。
    HostId
);
id_type!(
    /// 本地工作区。
    WorkspaceId
);
id_type!(
    /// 会话（Thread）。
    ThreadId
);
id_type!(
    /// 回合：一次用户输入到 TurnEnd。
    TurnId
);
id_type!(
    /// 客户端生成的幂等命令 id。
    CommandId
);
id_type!(
    /// 权限请求。
    PermissionRequestId
);

/// Provider 原生会话 id（Claude Code session id、Codex thread id），格式由 Provider 决定。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NativeSessionId(pub String);

macro_rules! from_uuid {
    ($($t:ident),*) => {$(
        impl From<Uuid> for $t {
            fn from(u: Uuid) -> Self { Self(u) }
        }
    )*};
}
from_uuid!(HostId, WorkspaceId, ThreadId, TurnId, CommandId, PermissionRequestId);
