//! 会话：上层与单个 Agent 会话的唯一交互入口。
//!
//! [`Session`] 包装 Adapter 提供的 [`SessionDriver`]，在这里统一做能力门控：
//! 未声明能力一律返回 [`ProviderError::Unsupported`]，驱动实现不需要重复判断。
//! 回合归属与顺序由驱动保证（每个 [`crate::AdapterEvent`] 都带类型化的 `turn_id`）。

use crate::stream::{EventStream, StreamControl};
use crate::{Capabilities, Capability, ProviderError, TurnInput};
use async_trait::async_trait;
use regia_protocol::event::PermissionDecision;
use regia_protocol::ids::{NativeSessionId, PermissionRequestId, TurnId};
use std::path::PathBuf;
use std::sync::Arc;

/// Adapter 的会话实现（引擎侧）。
///
/// - [`SessionDriver::send`] 开始一个回合；该回合的事件都带同一个 `turn_id`。
/// - [`SessionDriver::cancel`] 结束指定回合（`None` 表示当前回合），会话本身保持可用。
/// - [`SessionDriver::steer`] 只在 `expected_turn` 仍是当前回合时交付输入；否则返回
///   [`ProviderError::TurnMismatch`] 或 [`ProviderError::TurnNotRunning`]。
/// - [`SessionDriver::respond_permission`] 把用户决定原样交回 Agent（`AllowForSession`
///   不得降级）；请求随所属回合终止而失效。
/// - [`SessionDriver::close`] 必须唤醒并等待后台任务结束：先发出最终事件，再释放发送端。
#[async_trait]
pub trait SessionDriver: Send + Sync + std::fmt::Debug {
    /// 会话自身声明的能力（通常等于 Adapter 的能力，Adapter 可按会话配置收窄）。
    fn capabilities(&self) -> Capabilities;

    /// 原生会话 id；Adapter 在首轮输出后才分配时，先返回 `None`，
    /// 随后通过 `NativeSessionAssigned` 会话级事件告知。
    fn native_session_id(&self) -> Option<NativeSessionId>;

    /// 开始一个回合。`turn_id` 由 core 分配，事件都必须归属到它。
    async fn send(&self, turn_id: TurnId, input: TurnInput) -> Result<(), ProviderError>;

    /// 取消当前回合。`turn_id` 为 `None` 表示取消任意进行中的回合。
    async fn cancel(&self, turn_id: Option<TurnId>) -> Result<(), ProviderError>;

    /// 把输入追加到 `expected_turn`（必须仍是当前回合）。
    ///
    /// 默认返回 `Unsupported`，声明了 `steering` 的 Adapter 必须覆盖。
    async fn steer(&self, _expected_turn: TurnId, _input: TurnInput) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported {
            capability: Capability::Steering,
        })
    }

    /// 回应权限请求。
    async fn respond_permission(
        &self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError>;

    /// 强制终止并等待回收。
    async fn force_terminate(&self) -> Result<(), ProviderError> {
        self.close().await
    }

    /// 释放会话资源（终止 Agent 进程/连接）并等待后台任务结束。幂等。
    async fn close(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

/// 已建立的 Agent 会话。
#[derive(Debug)]
pub struct Session {
    driver: Arc<dyn SessionDriver>,
    stream: Option<EventStream>,
    control: StreamControl,
    cwd: PathBuf,
}

impl Session {
    /// 由 Adapter 构造。`stream` 必须与 `driver` 产出的事件一致。
    pub fn new(driver: Arc<dyn SessionDriver>, stream: EventStream, cwd: PathBuf) -> Self {
        let control = stream.control();
        Self {
            driver,
            stream: Some(stream),
            control,
            cwd,
        }
    }

    /// Agent 的工作目录（与创建时传入的 [`crate::SessionContext::cwd`] 一致）。
    pub fn cwd(&self) -> &PathBuf {
        &self.cwd
    }

    pub fn capabilities(&self) -> Capabilities {
        self.driver.capabilities()
    }

    pub fn supports(&self, capability: Capability) -> bool {
        self.driver.capabilities().contains(capability)
    }

    /// 当前已知的原生会话 id。若 Adapter 在首轮后才分配，之前为 `None`；
    /// 收到会话级 `NativeSessionAssigned` 事件后再调用即可拿到。
    pub fn native_session_id(&self) -> Option<NativeSessionId> {
        self.driver.native_session_id()
    }

    /// 取用事件的读取端（只能取一次）。
    ///
    /// core 通常在这里拿走流并交给自己的事件循环；之后仍可用 `&Session` 调
    /// [`Session::send`] / [`Session::cancel`] / [`Session::steer`]。
    pub fn take_stream(&mut self) -> Option<EventStream> {
        self.stream.take()
    }

    /// 借用事件流（测试或单消费者循序读取时使用）。已被 [`Session::take_stream`]
    /// 取走时会 panic。
    pub fn subscribe(&mut self) -> &mut EventStream {
        self.stream
            .as_mut()
            .expect("event stream was taken; use take_stream exactly once")
    }

    async fn require(&self, capability: Capability) -> Result<(), ProviderError> {
        if self.supports(capability) {
            Ok(())
        } else {
            Err(ProviderError::Unsupported { capability })
        }
    }

    /// 开始一个回合。
    ///
    /// 回合进行中再次发送时驱动返回 `TurnInProgress`（core 据此回答 `turn_in_progress`）；
    /// 追加输入必须使用 [`Session::steer`]，绝不会把新消息伪装成已插入当前回合。
    pub async fn send(&self, turn_id: TurnId, input: impl Into<TurnInput>) -> Result<(), ProviderError> {
        self.driver.send(turn_id, input.into()).await
    }

    /// 取消进行中的回合。未声明 `cancel` 时返回 `Unsupported`。
    pub async fn cancel(&self) -> Result<(), ProviderError> {
        self.require(Capability::Cancel).await?;
        self.driver.cancel(None).await
    }

    /// 取消指定回合。
    pub async fn cancel_turn(&self, turn_id: TurnId) -> Result<(), ProviderError> {
        self.require(Capability::Cancel).await?;
        self.driver.cancel(Some(turn_id)).await
    }

    /// 把输入追加到指定回合。未声明 `steering` 时返回 `Unsupported`；
    /// 回合已不是当前回合时返回结构化错误。
    pub async fn steer(&self, expected_turn: TurnId, input: impl Into<TurnInput>) -> Result<(), ProviderError> {
        self.require(Capability::Steering).await?;
        self.driver.steer(expected_turn, input.into()).await
    }

    /// 回应权限请求。未声明 `permission_requests` 时返回 `Unsupported`；
    /// 请求随回合终止失效后返回 `AlreadyDecided`。
    pub async fn respond_permission(
        &self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError> {
        self.require(Capability::PermissionRequests).await?;
        self.driver.respond_permission(request_id, decision).await
    }

    /// 强制终止进程组并等待回收。
    pub async fn force_terminate(&self) -> Result<(), ProviderError> {
        self.driver.force_terminate().await
    }

    /// 主动释放会话：驱动唤醒后台任务、发出最终事件、释放发送端，随后事件流结束。
    ///
    /// 已入队的事件仍可读出；读完后再调用 [`EventStream::recv`] 会返回 `None`。
    /// 这里只发「关闭请求」，EOF 由驱动的后台任务 drop 发送端触发，因此终止事件不会被吞掉。
    pub async fn close(&self) -> Result<(), ProviderError> {
        let result = self.driver.close().await;
        self.control.request_close();
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // 只请求关闭：后台任务会先发出终止事件再 drop 发送端。已经 `take_stream` 的消费者
        // 因此仍能读到终止事件，然后才收到 EOF。
        self.control.request_close();
    }
}
