//! 左侧 Thread 列表：只展示数据、转发点击，不拥有业务状态。
//!
//! 列表行使用 `ListItem`（带选中样式与可访问名称），点击交给 `AppView`。

use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, button::Button, button::ButtonVariants as _, h_flex,
    list::ListItem, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::model::ThreadPhase;
use crate::state::AppState;

/// 一行的展示数据：由 `AppState` 派生，避免在渲染里读协议细节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRow {
    pub id: crate::model::RowId,
    pub thread_id: regia_protocol::ThreadId,
    pub title: String,
    pub provider: String,
    pub status_key: &'static str,
    pub busy: bool,
    pub selected: bool,
}

/// Thread 状态 → 文案 key。
pub fn status_key(phase: ThreadPhase) -> &'static str {
    match phase {
        ThreadPhase::Idle => "threads-status-idle",
        ThreadPhase::Running => "threads-status-running",
        ThreadPhase::WaitingPermission => "threads-status-waiting-permission",
        ThreadPhase::Interrupted => "threads-status-interrupted",
        ThreadPhase::Failed => "threads-status-failed",
    }
}

/// 由应用状态派生列表行。
pub fn rows(state: &AppState) -> Vec<ThreadRow> {
    let selected = state.view.selected();
    state
        .view
        .threads()
        .iter()
        .map(|thread| {
            let title = thread
                .info
                .title
                .clone()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| state.text("threads-untitled"));
            ThreadRow {
                // 行 id 由 Thread 自身派生：ThreadId 是 UUIDv7，跨会话稳定。
                id: crate::model::RowId(uuid_seed(thread.info.thread_id)),
                thread_id: thread.info.thread_id,
                title,
                provider: thread.info.provider.clone(),
                status_key: status_key(thread.phase),
                busy: thread.is_busy(),
                selected: selected == Some(thread.info.thread_id),
            }
        })
        .collect()
}

/// 把 ThreadId 映射到稳定的 `u64`（仅用于 `ElementId`）。
fn uuid_seed(thread_id: regia_protocol::ThreadId) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    thread_id.hash(&mut hasher);
    hasher.finish()
}

/// 渲染整个侧栏。`on_select` 与 `on_new` 由 `AppView` 提供。
pub fn render(
    state: &AppState,
    rows: &[ThreadRow],
    on_new: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_select: impl Fn(regia_protocol::ThreadId, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let empty = rows.is_empty();
    v_flex()
        .size_full()
        .bg(theme.sidebar)
        .text_color(theme.sidebar_foreground)
        .border_r_1()
        .border_color(theme.sidebar_border)
        .child(
            h_flex()
                .w_full()
                .px_3()
                .py_2()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(theme.sidebar_border)
                .child(div().text_sm().font_semibold().child(state.text("threads-header")))
                .child(
                    Button::new("threads-new")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        // tooltip 不是可访问名称：图标按钮必须显式给名称。
                        .accessibility_label(state.text("threads-new"))
                        .tooltip(state.text("threads-new"))
                        .on_click(on_new),
                ),
        )
        .child(
            v_flex()
                .id("threads-list")
                .test_support()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .py_1()
                .when(empty, |this| {
                    this.child(
                        div()
                            .px_3()
                            .py_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(state.text("threads-empty")),
                    )
                })
                .children(rows.iter().cloned().map(move |row| {
                    let thread_id = row.thread_id;
                    let on_select = on_select.clone();
                    ListItem::new(("thread-row", row.id.0))
                        .selected(row.selected)
                        .accessibility_label(row.title.clone())
                        .on_click(move |event, window, cx| {
                            on_select(thread_id, event, window, cx);
                        })
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(div().text_sm().truncate().child(row.title.clone()))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(row.provider.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(if row.busy {
                                                    theme.warning
                                                } else {
                                                    theme.muted_foreground
                                                })
                                                .child(state.text(row.status_key)),
                                        ),
                                ),
                        )
                        .suffix(move |_, cx| {
                            if row.busy {
                                Icon::new(IconName::Loader)
                                    .xsmall()
                                    .text_color(cx.theme().warning)
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        })
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::{status_key, uuid_seed};
    use crate::model::ThreadPhase;

    #[test]
    fn status_keys_cover_every_phase() {
        for phase in [
            ThreadPhase::Idle,
            ThreadPhase::Running,
            ThreadPhase::WaitingPermission,
            ThreadPhase::Interrupted,
            ThreadPhase::Failed,
        ] {
            assert!(status_key(phase).starts_with("threads-status-"));
        }
    }

    #[test]
    fn thread_id_hash_is_stable() {
        let id = regia_protocol::ThreadId::new();
        assert_eq!(uuid_seed(id), uuid_seed(id));
    }
}
