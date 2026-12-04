//! GPUI 视图层。
//!
//! 分层约定（见 `.agents/skills/gpui-kit/references/coding-guides.md`）：
//!
//! - `AppView` 是窗口里唯一的应用视图，持有 `AppState` 与窗口级实体；
//! - `ChatRows` 是虚拟列表的行为所有者，只渲染 `ThreadView::rows()`；
//! - 每一行各自渲染，assistant 文本按块使用 `TextViewState`，活动块增量 `push_str`；
//! - 所有文案来自 `AppState::text`（Fluent key），不在视图里写字面量。

mod actions;
mod app_view;
mod chat;
mod composer;
mod i18n_plug;
mod settings;
mod sidebar;
mod status_bar;

/// 硬编码文案扫描器：CI 与单元测试共用同一实现。
pub mod strings;

pub use actions::install;
pub use app_view::{AppView, DriverMode, window_options};
