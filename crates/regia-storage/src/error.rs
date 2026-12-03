//! 存储层错误。对外只暴露与本层语义相关的稳定变体，调用方据此映射为协议错误码。

use regia_protocol::ids::{PermissionRequestId, ThreadId, TurnId};

pub type Result<T> = std::result::Result<T, StorageError>;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("thread {0} not found")]
    ThreadNotFound(ThreadId),

    #[error("turn {0} not found")]
    TurnNotFound(TurnId),

    /// 回合存在，但已经离开 `running`，不能再次结束。
    #[error("turn {0} is not running")]
    TurnNotRunning(TurnId),

    /// 回合属于另一个 Thread。
    #[error("turn {turn_id} does not belong to thread {thread_id}")]
    TurnNotInThread { turn_id: TurnId, thread_id: ThreadId },

    #[error("thread {0} already has a running turn")]
    TurnInProgress(ThreadId),

    #[error("permission request {0} not found")]
    PermissionRequestNotFound(PermissionRequestId),

    /// 事件引用了不存在的原生事件。
    #[error("native event {0} not found")]
    NativeRefNotFound(u64),

    /// 事件引用的原生事件属于另一个 Thread。
    #[error("native event {native_ref} does not belong to thread {thread_id}")]
    NativeRefNotInThread { native_ref: u64, thread_id: ThreadId },

    /// 事件引用的原生事件属于另一个回合。
    #[error("native event {0} belongs to a different turn")]
    NativeRefNotInTurn(u64),

    /// 同一个 `command_id` 已用于另一个方法；拒绝把它解码成当前方法的结果。
    #[error("command_id {command_id} was already used for method {stored}, not {requested}")]
    CommandIdConflict {
        command_id: String,
        requested: String,
        stored: String,
    },

    /// 数据库来自更新版本的构建；只能由更新的二进制打开。
    #[error("database schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: u32, supported: u32 },

    /// 存储中的数据无法按当前 schema 解释。
    #[error("corrupt stored data: {0}")]
    Corrupt(String),
}
