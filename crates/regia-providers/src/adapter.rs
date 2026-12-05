//! Adapter trait。core 以 `Arc<dyn ProviderAdapter>` 管理多个 Provider。

use crate::error::ProviderError;
use crate::{Capabilities, Session, SessionContext};
use async_trait::async_trait;
use regia_protocol::ids::NativeSessionId;

/// 一个 Agent 供应商的接入点。
///
/// - [`ProviderAdapter::capabilities`] 必须在建立会话前可调用，且不产生副作用。
/// - [`ProviderAdapter::start_session`] 创建新的原生会话；[`ProviderAdapter::resume_session`]
///   在既有原生会话上继续。二者返回的 [`Session`] 是上层唯一的交互入口。
/// - 未声明 `resume` 的 Adapter 调用 [`ProviderAdapter::resume_session`] MUST 返回
///   `ProviderError::Unsupported`，不得退化为新建会话。
///
/// 该 trait 是 object-safe 的（`async_trait` 的 `Send` future），可以直接由 `dyn` 持有。
/// 语音/视听的扩展能力不进入 trait 本身，而是通过 [`Capabilities`] 声明并在 [`Session`] 上暴露。
#[async_trait]
pub trait ProviderAdapter: Send + Sync + std::fmt::Debug {
    /// 稳定的 Provider id（`claude-code`、`codex`、`fake`）。
    fn id(&self) -> &'static str;

    /// Adapter 可选能力。建立会话前即可调用。
    fn capabilities(&self) -> Capabilities;

    /// 在 [`SessionContext::cwd`] 中创建新的原生会话。
    async fn start_session(&self, ctx: SessionContext) -> Result<Session, ProviderError>;

    /// 在 [`SessionContext::resume`] 指向的原生会话上继续；未声明 `resume` 时返回 `Unsupported`。
    async fn resume_session(&self, ctx: SessionContext) -> Result<Session, ProviderError>;

    /// Provider model catalogue; empty if unavailable.
    async fn models(&self) -> Vec<regia_protocol::methods::ProviderModel> {
        Vec::new()
    }

    /// Stop and reap every process, including sessions still initializing.
    async fn shutdown(&self) {}

    /// 探测本机 CLI/服务是否可用，不建立会话。供 `provider.list` 使用。
    async fn probe(&self) -> Result<Option<String>, ProviderError> {
        Ok(None)
    }
}

/// 便捷函数：恢复时缺少原生会话 id 的统一错误。
pub fn missing_resume_id() -> ProviderError {
    ProviderError::Unavailable {
        detail: "resume_session requires SessionContext::resume".to_owned(),
    }
}

/// 便捷函数：把既有 id 传给 `resume_session`。
pub fn resume_context(mut ctx: SessionContext, id: NativeSessionId) -> SessionContext {
    ctx.resume = Some(id);
    ctx
}
