//! Codex CLI 的 App Server 接入（`codex app-server`，stdio JSON-RPC）。
//!
//! 结构：
//!
//! - [`types`]：由 `codex app-server generate-json-schema`（0.169.0）的快照手写的、
//!   只覆盖用到的消息类型，参与映射的结构封闭（未知字段/枚举即解析失败）；schema 快照在
//!   `crates/regia-providers/schemas/codex-0.169.0/`；
//! - [`native`]：子进程与按行分隔 JSON-RPC 的传输，把响应按 id 交回等待方，通知与
//!   服务端请求（审批）以及 EOF / 写失败进入**同一条**入站队列（失败不会越过已排队的帧）；
//! - [`mapping`]：纯函数把原生帧映射为统一事件，便于用 fixtures 做离线测试；
//! - [`driver`]：Adapter 与会话驱动；后台任务（单写者）是唯一的回合状态机，取消事务、
//!   审批写入与终态提交都在这里串行完成，保证回合归属与「每回合恰好一个 TurnEnd」。
//!
//! 设计要点见 `openspec/changes/s0-local-foundation/design.md` D6，协议映射表见
//! `docs/providers.md`（任务 5.5）。

pub mod driver;
mod mapping;
mod native;
mod schema_check;
pub mod types;

pub use driver::{CodexAdapter, CodexConfig};
pub use types::{AskForApproval, SandboxMode, Version};

/// 供集成测试使用的离线回放入口：把录制的服务端帧按到达顺序映射为统一事件。
///
/// 只用于 `tests/`（不参与生产路径），不启动子进程、不访问网络。
#[doc(hidden)]
pub mod test_support {
    use super::mapping::{MappedFrame, map_frame};
    use super::native::classify;
    use regia_protocol::event::EventPayload;
    use serde_json::Value;

    /// 回放一段服务端帧。返回 `(事件名, 负载, 原生回合 id)`，只包含映射出来的统一事件。
    pub fn replay_offline(frames: &[Value]) -> Vec<(String, EventPayload, Option<String>)> {
        let mut out = Vec::new();
        for frame in frames {
            match map_frame(classify(frame.clone())) {
                MappedFrame::Events(events) => {
                    for event in events {
                        out.push((event.event.to_owned(), event.payload, event.native_turn));
                    }
                }
                MappedFrame::TurnCompleted {
                    native_turn,
                    outcome,
                    reason,
                    raw: _,
                } => {
                    out.push((
                        "turn_end".to_owned(),
                        EventPayload::TurnEnd { outcome, reason },
                        Some(native_turn),
                    ));
                }
                MappedFrame::Approval(approval) => {
                    out.push((
                        "permission_request".to_owned(),
                        EventPayload::PermissionRequest {
                            request_id: regia_protocol::ids::PermissionRequestId::new(),
                            tool: approval.tool.clone(),
                            input: approval.input.clone(),
                        },
                        Some(approval.native_turn),
                    ));
                }
                MappedFrame::TurnStarted { native_turn } => {
                    out.push(("turn_started".to_owned(), EventPayload::TurnStarted, Some(native_turn)));
                }
                MappedFrame::Ignore => {}
                MappedFrame::Withdrawn { request_id, raw } => {
                    // 离线回放没有待决审批表，因此无法把撤回关联到本地 `PermissionRequestId`：
                    // 这里只演示「撤回 → `PermissionResolved{Deny}`」这一层语义（生产路径的
                    // 关联在 `driver::Pump::apply` 里按 pending 表完成）。`serverRequest/resolved`
                    // 本身不带 `turnId`，归属来自被撤回的那个待决请求。
                    let _ = raw;
                    let _ = request_id;
                    out.push((
                        "permission_resolved".to_owned(),
                        EventPayload::PermissionResolved {
                            request_id: regia_protocol::ids::PermissionRequestId::new(),
                            decision: regia_protocol::event::PermissionDecision::Deny,
                        },
                        None,
                    ));
                }
                MappedFrame::UnsupportedRequest { raw, native_turn, .. } => {
                    out.push((
                        "native_event".to_owned(),
                        EventPayload::NativeEvent {
                            provider: "codex".to_owned(),
                            raw,
                        },
                        native_turn,
                    ));
                }
            }
        }
        out
    }
}
