//! 数据源抽象：桌面端只通过这个 trait 与后端交互。
//!
//! 参数与返回值使用 `regia-protocol` 类型；真实后端使用 `regia-client`。

mod mock;
mod real;

use async_trait::async_trait;
use regia_protocol::methods::{
    EventsPage, EventsPageParams, EventsSubscribeParams, EventsSubscribeResult, HelloParams, HelloResult,
    PermissionRespondParams, PermissionRespondResult, ProviderInfo, ProviderListResult, ThreadCreateParams,
    ThreadCreateResult, ThreadInfo, ThreadListResult, ThreadRef, ThreadSendParams, ThreadSendResult, TurnCancelParams,
    TurnCancelResult,
};
use regia_protocol::{ProtocolError, ThreadId};
use tokio::sync::{broadcast, mpsc, watch};

pub use mock::{MockBackend, MockOptions, MockScript};
pub use real::RealBackend;

/// 桌面内部保留未知错误码的参数键，不发送给 daemon。
pub const RAW_ERROR_KIND: &str = "__regia_raw_error_kind";

/// 在未知 kind 被协议枚举折叠前保存原始值，供所有 RPC 调用使用。
pub fn decode_protocol_error(value: serde_json::Value) -> Result<ProtocolError, serde_json::Error> {
    let raw = value.get("kind").and_then(|kind| kind.as_str()).map(str::to_owned);
    let mut error: ProtocolError = serde_json::from_value(value)?;
    if error.kind == regia_protocol::ErrorKind::Unknown
        && let Some(raw) = raw
    {
        error.params.insert(RAW_ERROR_KIND.into(), raw.into());
    }
    Ok(error)
}

/// 命令失败的来源，供调用方安全判断是否可以用原 ID 重试。
#[derive(Debug, Clone, PartialEq)]
pub enum CommandError {
    Disconnected,
    OutcomeUnknown(ProtocolError),
    Rejected {
        error: Box<ProtocolError>,
        raw_kind: Option<String>,
    },
}

impl CommandError {
    /// 在反序列化为 `ErrorKind` 前保存线上的原始 kind。
    pub fn from_wire(value: serde_json::Value) -> Result<Self, serde_json::Error> {
        let raw_kind = value.get("kind").and_then(|kind| kind.as_str()).map(str::to_owned);
        let error: ProtocolError = serde_json::from_value(value)?;
        Ok(Self::from_protocol(error, raw_kind))
    }

    pub fn from_protocol(error: ProtocolError, raw_kind: Option<String>) -> Self {
        let raw_kind = raw_kind.or_else(|| error.raw_kind.as_deref().map(str::to_owned));
        if error.params.get("reason").and_then(|value| value.as_str()) == Some("command_outcome_unknown") {
            Self::OutcomeUnknown(error)
        } else {
            Self::Rejected {
                error: Box::new(error),
                raw_kind,
            }
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::Disconnected | Self::OutcomeUnknown(_))
    }
}

impl From<ProtocolError> for CommandError {
    fn from(error: ProtocolError) -> Self {
        Self::from_protocol(error, None)
    }
}

/// 桌面端可见的连接状态。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionState {
    /// 正在建立连接（启动 daemon / hello）。
    #[default]
    Connecting,
    Connected,
    /// 连接已断开，等待重连。
    Offline {
        reason: Option<String>,
    },
    /// 正在重连。
    Reconnecting,
    DaemonUnavailable,
}

impl ConnectionState {
    pub fn is_online(&self) -> bool {
        matches!(self, ConnectionState::Connected)
    }
}

/// 后端推送。
#[derive(Debug, Clone)]
pub enum Notification {
    Event(Box<regia_protocol::EventEnvelope>),
    /// 流建立时的基准，之后的事件从该序号继续。
    Baseline(u64),
    /// 订阅落后过多；按当前游标重新订阅。
    Lagged {
        missed: u64,
    },
    Connection(ConnectionState),
    /// 状态 watch 仅用于展示，恢复刷新由有序代际通知驱动。
    ConnectionStatus(ConnectionState),
    Recovered(u64),
}

#[derive(Debug, Clone)]
pub struct ReceivedNotification {
    pub notification: Notification,
    pub received: std::time::Instant,
}

/// daemon 未运行时由桌面端负责拉起；桌面端只描述意图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonControl {
    /// 允许后端按需启动 daemon。
    AutoStart,
    /// 只连接已存在的 daemon。
    ConnectOnly,
}

/// 后端数据源。方法语义见 `docs/protocol.md`。
#[async_trait]
pub trait Backend: Send + Sync + 'static {
    /// 协议握手。`hello` 必须先于其他方法。
    async fn hello(&self, params: HelloParams) -> Result<HelloResult, ProtocolError>;

    async fn list_workspaces(&self) -> Result<regia_protocol::methods::WorkspaceListResult, ProtocolError> {
        Err(ProtocolError::new(regia_protocol::ErrorKind::MethodNotFound))
    }

    async fn create_workspace(
        &self,
        _params: regia_protocol::methods::WorkspaceCreateParams,
    ) -> Result<regia_protocol::methods::WorkspaceInfo, ProtocolError> {
        Err(ProtocolError::new(regia_protocol::ErrorKind::MethodNotFound))
    }

    async fn create_thread(&self, params: ThreadCreateParams) -> Result<ThreadCreateResult, CommandError>;

    async fn rename_thread(&self, _params: regia_protocol::methods::ThreadRenameParams) -> Result<(), CommandError> {
        Err(CommandError::from(ProtocolError::new(
            regia_protocol::ErrorKind::MethodNotFound,
        )))
    }
    async fn archive_thread(&self, _params: regia_protocol::methods::ThreadArchiveParams) -> Result<(), CommandError> {
        Err(CommandError::from(ProtocolError::new(
            regia_protocol::ErrorKind::MethodNotFound,
        )))
    }
    async fn auto_title_settings(&self) -> Result<regia_protocol::methods::AutoTitleSettings, ProtocolError> {
        Err(ProtocolError::new(regia_protocol::ErrorKind::MethodNotFound))
    }
    async fn set_auto_title(
        &self,
        _enabled: bool,
    ) -> Result<regia_protocol::methods::AutoTitleSettings, ProtocolError> {
        Err(ProtocolError::new(regia_protocol::ErrorKind::MethodNotFound))
    }

    async fn list_threads(&self) -> Result<ThreadListResult, ProtocolError>;

    async fn get_thread(&self, params: ThreadRef) -> Result<ThreadInfo, ProtocolError>;

    async fn send(&self, params: ThreadSendParams) -> Result<ThreadSendResult, CommandError>;

    async fn cancel_turn(&self, params: TurnCancelParams) -> Result<TurnCancelResult, CommandError>;

    async fn respond_permission(
        &self,
        params: PermissionRespondParams,
    ) -> Result<PermissionRespondResult, CommandError>;

    /// 订阅事件；`after_host_seq` 之后的事件先补发再进入实时。
    async fn subscribe(&self, params: EventsSubscribeParams) -> Result<EventsSubscribeResult, ProtocolError>;

    /// 读取历史的连续窗口。
    async fn page_events(&self, params: EventsPageParams) -> Result<EventsPage, ProtocolError>;

    async fn list_providers(&self) -> Result<ProviderListResult, ProtocolError>;

    /// 当前所有 Thread 的事件推送与连接状态变化。
    fn notifications(&self) -> broadcast::Receiver<Notification>;

    /// 有序事件流。后端负责断线恢复；消费端无需自行补发。
    fn ordered_notifications(&self) -> mpsc::UnboundedReceiver<ReceivedNotification>;

    /// 连接状态；UI 用它显示在线/离线并触发重连后的重新订阅。
    fn connection(&self) -> watch::Receiver<ConnectionState>;

    /// 模拟 daemon 重启（仅调试/验证用；真实后端为 no-op）。
    fn simulate_disconnect(&self) {}
}

/// Provider 能力并非 UI 语义，UI 只展示 id 与可用性。
pub fn provider_label(provider: &ProviderInfo) -> String {
    provider.id.clone()
}

/// 桌面端选择一个可用的 Provider。
pub fn first_available_provider(providers: &[ProviderInfo]) -> Option<&ProviderInfo> {
    providers
        .iter()
        .find(|provider| provider.available)
        .or_else(|| providers.first())
}

/// 把连接错误转成 UI 可显示的结构化信息。
pub fn connection_error_kind(error: &ProtocolError) -> regia_protocol::ErrorKind {
    error.kind
}

/// 默认 hello 参数。
pub fn default_hello_params() -> HelloParams {
    HelloParams {
        protocol: regia_protocol::ProtocolVersion::CURRENT,
        client_name: "regia-desktop".into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
    }
}

/// 从 `EventsPage` 里取出属于指定 Thread 的事件。
pub fn events_of_thread(page: &EventsPage, thread_id: ThreadId) -> Vec<regia_protocol::EventEnvelope> {
    page.events
        .iter()
        .filter(|event| event.thread_id == thread_id)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_errors_preserve_unknown_kind_and_outcome() {
        let error = CommandError::from_wire(serde_json::json!({"kind": "future_error", "params": {}})).unwrap();
        assert!(
            matches!(error, CommandError::Rejected { error, raw_kind: Some(raw) } if error.kind == regia_protocol::ErrorKind::Unknown && raw == "future_error")
        );
        let error = CommandError::from_wire(
            serde_json::json!({"kind": "internal", "params": {"reason": "command_outcome_unknown"}}),
        )
        .unwrap();
        assert!(matches!(error, CommandError::OutcomeUnknown(_)));
        assert!(CommandError::Disconnected.retryable());
        let error = decode_protocol_error(serde_json::json!({"kind": "future_read_error"})).unwrap();
        assert_eq!(
            crate::i18n::I18n::new(crate::i18n::Language::ZhCn).error(&error),
            "未知错误（future_read_error）"
        );
    }

    #[test]
    fn picks_first_available_provider() {
        let providers = vec![
            ProviderInfo {
                permission_modes: Vec::new(),
                models: Vec::new(),
                id: "codex".into(),
                available: false,
                version: None,
                capabilities: vec![],
                unavailable_reason: Some("not on PATH".into()),
            },
            ProviderInfo {
                permission_modes: Vec::new(),
                models: Vec::new(),
                id: "claude_code".into(),
                available: true,
                version: Some("2.1.335".into()),
                capabilities: vec!["permissions".into()],
                unavailable_reason: None,
            },
        ];
        assert_eq!(
            first_available_provider(&providers).map(|p| p.id.as_str()),
            Some("claude_code")
        );
    }
}
