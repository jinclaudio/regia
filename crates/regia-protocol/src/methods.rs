//! 方法名与参数/结果类型。命名规则 `noun.verb`。

use crate::ProtocolVersion;
use crate::event::{EventEnvelope, PermissionDecision};
use crate::ids::{CommandId, HostId, PermissionRequestId, ThreadId, TurnId, WorkspaceId};
use serde::{Deserialize, Serialize};

pub const HELLO: &str = "hello";
pub const WORKSPACE_CREATE: &str = "workspace.create";
pub const WORKSPACE_LIST: &str = "workspace.list";
pub const WORKSPACE_RENAME: &str = "workspace.rename";
pub const WORKSPACE_REMOVE: &str = "workspace.remove";
pub const THREAD_CREATE: &str = "thread.create";
pub const THREAD_LIST: &str = "thread.list";
pub const THREAD_GET: &str = "thread.get";
pub const THREAD_RENAME: &str = "thread.rename";
pub const THREAD_ARCHIVE: &str = "thread.archive";
pub const SETTINGS_GET: &str = "settings.get";
pub const SETTINGS_AUTO_TITLE: &str = "settings.auto_title";
pub const THREAD_SEND: &str = "thread.send";
pub const TURN_CANCEL: &str = "turn.cancel";
pub const PERMISSION_RESPOND: &str = "permission.respond";
pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
pub const EVENTS_UNSUBSCRIBE: &str = "events.unsubscribe";
pub const EVENTS_PAGE: &str = "events.page";
pub const PROVIDER_LIST: &str = "provider.list";
pub const DAEMON_STATUS: &str = "daemon.status";
pub const DAEMON_SHUTDOWN: &str = "daemon.shutdown";

/// daemon → 客户端通知。
pub const NOTIFY_EVENT: &str = "event";
pub const NOTIFY_LAGGED: &str = "lagged";
pub const NOTIFY_REPLAY_COMPLETE: &str = "replay_complete";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol: ProtocolVersion,
    pub client_name: String,
    pub client_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol: ProtocolVersion,
    pub daemon_version: String,
    pub host_id: HostId,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub path: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCreateParams {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRef {
    pub workspace_id: WorkspaceId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRenameParams {
    pub workspace_id: WorkspaceId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceListResult {
    pub workspaces: Vec<WorkspaceInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Idle,
    Running,
    WaitingPermission,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    pub thread_id: ThreadId,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub status: ThreadStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<TurnId>,
    pub created_ms: i64,
    pub last_activity_ms: i64,
    pub last_thread_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadCreateParams {
    pub command_id: CommandId,
    pub provider: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoTitleSettings {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadRenameParams {
    pub command_id: CommandId,
    pub thread_id: ThreadId,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadArchiveParams {
    pub command_id: CommandId,
    pub thread_id: ThreadId,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadListParams {
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadRef {
    pub thread_id: ThreadId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadSendParams {
    pub command_id: CommandId,
    pub thread_id: ThreadId,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadSendResult {
    pub turn_id: TurnId,
    /// true 表示作为 steering 插入了正在进行的回合。
    pub steered: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnCancelParams {
    pub command_id: CommandId,
    pub thread_id: ThreadId,
    /// 如果指定，只取消此回合，旧客户端可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRespondParams {
    pub command_id: CommandId,
    /// 可选的所属 Thread，用于校验请求归属；旧客户端可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub request_id: PermissionRequestId,
    pub decision: PermissionDecision,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsSubscribeParams {
    /// 从该 host_seq 之后开始补发；None 表示只要实时事件。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_host_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsUnsubscribeParams {
    pub subscription_id: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsPageParams {
    pub thread_id: ThreadId,
    /// 闭区间起点（thread_seq）。
    pub from_seq: u64,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsPage {
    pub events: Vec<EventEnvelope>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPermissionMode {
    pub id: String,
    pub is_default: bool,
    pub dangerous: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ProviderModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_modes: Vec<ProviderPermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub host_id: HostId,
    pub daemon_version: String,
    pub pid: u32,
    pub started_ms: i64,
    pub last_host_seq: u64,
    pub running_threads: u32,
    #[serde(default)]
    pub active_subscriptions: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadCreateResult {
    pub thread: ThreadInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadListResult {
    pub threads: Vec<ThreadInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnCancelResult {
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRespondResult {
    pub request_id: PermissionRequestId,
    pub decision: PermissionDecision,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsSubscribeResult {
    /// 实时事件将从该 host_seq 之后开始推送；`replayed` 为确认时预计补发条数。
    pub after_host_seq: u64,
    pub replayed: u64,
    /// 标识此连接上的订阅代际。
    pub subscription_id: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderListResult {
    pub providers: Vec<ProviderInfo>,
}

/// `lagged` 通知的参数：客户端错过了 `missed` 条事件，应按游标重新订阅。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaggedParams {
    pub missed: u64,
    /// 标识发生溢出的订阅。
    pub subscription_id: u64,
}
