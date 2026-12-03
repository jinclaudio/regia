//! Claude Code Provider Adapter（任务 5.1 / 5.2）。
//!
//! 由三块组成：
//!
//! - [`wire`]：原生 `stream-json` 帧的纯函数分类，可用录制 fixtures 离线测试；
//! - [`translate`]：帧序列 → 统一事件的状态机（回合终点、取消、权限、原生 id）；
//! - [`adapter`]：长驻子进程、读/写线程与 [`crate::SessionDriver`] 实现。
//!
//! 权限通路选定 SDK 控制协议的 `can_use_tool`（`--permission-prompt-tool stdio`），
//! 实测依据见 `openspec/changes/s0-local-foundation/design.md` D5 的实测结论段。

pub mod adapter;
pub mod translate;
pub mod wire;

pub use adapter::ClaudeAdapter;
pub use translate::{Output, Translator};
pub use wire::{Classified, PROVIDER_ID};
