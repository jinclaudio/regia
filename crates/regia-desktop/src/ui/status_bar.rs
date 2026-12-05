//! 底部状态栏：连接状态、Provider、目录、回合与延迟。
//!
//! 只读 `AppState` 与 `ChatRows`；不派发命令（设置入口在标题栏）。

use gpui_kit::component::{ActiveTheme as _, h_flex, status_bar::StatusBar};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::chat::ChatRows;
use crate::backend::ConnectionState;
use crate::state::AppState;

/// 状态栏里要展示的值；与渲染解耦，便于测试。
#[derive(Debug, Clone, PartialEq)]
pub struct StatusLine {
    pub connection_key: &'static str,
    pub turn_key: &'static str,
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: String,
    pub workspace: Option<String>,
    pub cursor: Option<u64>,
    pub latency_p95: Option<f64>,
}

impl StatusLine {
    pub fn derive(state: &AppState, latency_p95: Option<f64>) -> Self {
        let thread = state.selected_thread();
        Self {
            connection_key: state.connection_key(),
            turn_key: match thread.map(|thread| thread.is_busy()) {
                Some(true) => "status-turn-running",
                _ => "status-turn-idle",
            },
            provider: thread
                .map(|thread| thread.info.provider.clone())
                .or_else(|| {
                    crate::backend::first_available_provider(&state.providers).map(|provider| provider.id.clone())
                })
                .unwrap_or_default(),
            model: thread
                .and_then(|thread| state.agent_options.get(&thread.info.thread_id))
                .and_then(|options| options.0.clone()),
            effort: thread
                .and_then(|thread| state.agent_options.get(&thread.info.thread_id))
                .and_then(|options| options.1.clone()),
            cwd: thread
                .map(|thread| thread.info.cwd.clone())
                .unwrap_or_else(|| state.draft_cwd.clone()),
            workspace: thread
                .and_then(|thread| thread.info.workspace_id)
                .and_then(|id| state.workspaces.iter().find(|workspace| workspace.workspace_id == id))
                .map(|workspace| workspace.name.clone()),
            cursor: state.cursor(),
            latency_p95,
        }
    }
}

/// 连接状态 → 语义色。
fn connection_color(state: &AppState, theme: &gpui_kit::component::Theme) -> Hsla {
    match state.connection() {
        ConnectionState::Connected => theme.success,
        ConnectionState::Connecting | ConnectionState::Reconnecting => theme.warning,
        ConnectionState::Offline { .. } | ConnectionState::DaemonUnavailable => theme.danger,
    }
}

pub fn render(state: &AppState, chat: &Entity<ChatRows>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let line = StatusLine::derive(state, state.view.latency().p95());
    let _ = chat;
    StatusBar::new()
        .left(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_color(connection_color(state, theme))
                        .child(state.text(line.connection_key)),
                )
                .child(div().child(state.text(line.turn_key))),
        )
        .when_some(
            Some(line.provider).filter(|provider| !provider.is_empty()),
            |this, provider| this.left(div().child(state.text_with("status-provider", &[("provider", provider)]))),
        )
        .when_some(line.model, |this, model| {
            this.left(div().child(state.text_with("status-model", &[("model", model)])))
        })
        .when_some(line.effort, |this, effort| {
            this.left(div().child(state.text_with("status-effort", &[("effort", effort)])))
        })
        .when_some(line.workspace, |this, workspace| {
            this.left(div().child(state.text_with("status-workspace", &[("workspace", workspace)])))
        })
        .left(div().child(state.text_with("status-cwd", &[("cwd", line.cwd)])))
        .when_some(line.cursor, |this, cursor| {
            this.right(div().child(state.text_with("status-cursor", &[("seq", cursor.to_string())])))
        })
}
