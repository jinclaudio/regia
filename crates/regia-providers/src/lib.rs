//! Provider 契约：统一事件、能力声明、会话与可复用契约测试。
//!
//! 分层见 `openspec/changes/s0-local-foundation/design.md` D4：
//!
//! - [`ProviderAdapter`] 是 object-safe 的 Adapter trait，core 用 `Arc<dyn ProviderAdapter>` 管理多个 Provider。
//! - [`Session`] 表示一个已建立的 Agent 会话；`send` / `cancel` / `steer` / `respond_permission` /
//!   [`Session::take_stream`] 是上层使用的会话接口，能力门控在 [`Session`] 内完成，未声明能力一律返回
//!   [`ProviderError::Unsupported`]，不会静默模拟。
//! - Adapter 只产出 `regia-protocol` 的统一事件（[`AdapterEvent`]）。每个事件都带类型化的
//!   `turn_id`（会话级事件为 `None`，例如首轮后才分配的原生会话 id），并携带来源原生帧，
//!   以便 core 建立 `native_ref`；无法映射的原生帧其来源就是原始帧本身。
//! - 原生会话 id 可能晚于会话创建才可用：`Session::native_session_id()` 先返回 `None`，
//!   Adapter 随后以会话级 `EventPayload::NativeSessionAssigned` 事件告知，core 持久化后
//!   即可在 daemon 重启时 `resume_session`。
//! - [`fake`] 是脚本化 Adapter，供 core、daemon 与 UI 测试复用。
//! - [`contract`] 是可复用契约测试套件；真实 Adapter 的 live 测试在 `REGIA_LIVE=1` 或 `#[ignore]` 下复用同一套断言。
//!
//! 异步运行时为 tokio；Adapter 负责按 [`SessionContext`] 启动 Agent 进程/连接，进程工作目录与环境变量
//! 只作用于该会话，不得修改全局 `HOME` 或登录状态。
//!
//! 面向 5.x 的形态：两种原生协议都由同一个 [`SessionDriver`] 承载——Claude Code 的长驻
//! `stream-json` 进程与 Codex 的 App Server JSON-RPC 连接都在 Adapter 内部起一个后台任务，
//! 把读到的帧翻译成 [`AdapterEvent`] 写入 [`EventChannel`]。因此上层只面对统一的
//! `Session::send` / `cancel` / `steer` / `respond_permission` 与一条事件流，
//! 不需要知道是进程还是 RPC 连接。

pub mod adapter;
mod capabilities;
pub mod claude;
pub mod codex;
mod context;
pub mod contract;
mod error;
mod event;
pub mod fake;
mod process;
mod session;
mod stream;

pub use adapter::ProviderAdapter;
pub use capabilities::{Capabilities, Capability};
pub use context::SessionContext;
pub use error::ProviderError;
pub use event::{AdapterEvent, NativeEvent, TurnInput};
pub use session::{Session, SessionDriver};
pub use stream::{EventChannel, EventStream};
