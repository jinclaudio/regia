//! 左侧 Thread 列表：只展示数据、转发点击，不拥有业务状态。
//!
//! 列表使用 GPUI Kit 的 Sidebar 组件族，点击交给 `AppView`。

use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _,
    button::Button,
    button::ButtonVariants as _,
    h_flex,
    sidebar::{Sidebar, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem},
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
    pub workspace_id: Option<regia_protocol::ids::WorkspaceId>,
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
                workspace_id: thread.info.workspace_id,
                title,
                provider: {
                    let options = state.agent_options.get(&thread.info.thread_id);
                    let model = options
                        .and_then(|options| options.0.as_deref())
                        .or(thread.info.model.as_deref());
                    let effort = options
                        .and_then(|options| options.1.as_deref())
                        .or(thread.info.effort.as_deref());
                    [Some(thread.info.provider.as_str()), model, effort]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ")
                },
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

/// Render workspace groups with the kit's sidebar components.
pub fn render(
    state: &AppState,
    rows: &[ThreadRow],
    on_new: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_select: impl Fn(regia_protocol::ThreadId, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    on_add: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_workspace_new: impl Fn(regia_protocol::ids::WorkspaceId, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    on_toggle: impl Fn(regia_protocol::ids::WorkspaceId, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let supported = state
        .hello
        .as_ref()
        .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "workspaces"));
    let header = SidebarHeader::new()
        .child(div().text_sm().font_semibold().child(state.text("threads-header")))
        .when(supported, |this| {
            this.child(
                Button::new("workspace-add")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .accessibility_label(state.text("workspace-add"))
                    .tooltip(state.text("workspace-add"))
                    .on_click(on_add),
            )
        })
        .when(!supported, |this| {
            this.child(
                Button::new("threads-new")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .accessibility_label(state.text("threads-new"))
                    .tooltip(state.text("threads-new"))
                    .on_click(on_new),
            )
        });
    let make_item = |row: &ThreadRow| {
        let select = on_select.clone();
        let thread_id = row.thread_id;
        let details = format!("{} · {}", row.provider, state.text(row.status_key));
        SidebarMenuItem::new(row.title.clone())
            .active(row.selected)
            .on_click(move |event, window, cx| select(thread_id, event, window, cx))
            .suffix(move |_, cx| {
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(details.clone())
            })
    };
    let mut groups: Vec<SidebarGroup<SidebarMenu>> = Vec::new();
    if supported {
        for workspace in &state.workspaces {
            let id = workspace.workspace_id;
            let seed = uuid_seed(regia_protocol::ThreadId(id.0));
            let collapsed = state.collapsed_workspaces.contains(&id);
            let toggle = on_toggle.clone();
            let new_thread = on_workspace_new.clone();
            let toggle_label = state.text("workspace-toggle");
            let new_label = state.text("workspace-new-thread");
            let mut menu = SidebarMenu::new();
            if !collapsed {
                menu = menu.children(rows.iter().filter(|row| row.workspace_id == Some(id)).map(&make_item));
            }
            groups.push(
                SidebarGroup::new(workspace.name.clone())
                    .suffix(move |_, _| {
                        let toggle = toggle.clone();
                        let new_thread = new_thread.clone();
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(("workspace-toggle", seed))
                                    .ghost()
                                    .xsmall()
                                    .label(if collapsed { "▸" } else { "▾" })
                                    .accessibility_label(toggle_label.clone())
                                    .tooltip(toggle_label.clone())
                                    .on_click(move |event, window, cx| toggle(id, event, window, cx)),
                            )
                            .child(
                                Button::new(("workspace-new-thread", seed))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .accessibility_label(new_label.clone())
                                    .tooltip(new_label.clone())
                                    .on_click(move |event, window, cx| new_thread(id, event, window, cx)),
                            )
                    })
                    .child(menu),
            );
        }
        let unassigned: Vec<_> = rows
            .iter()
            .filter(|row| {
                !state
                    .workspaces
                    .iter()
                    .any(|workspace| Some(workspace.workspace_id) == row.workspace_id)
            })
            .collect();
        if !unassigned.is_empty() {
            groups.push(
                SidebarGroup::new(state.text("workspace-unassigned"))
                    .child(SidebarMenu::new().children(unassigned.into_iter().map(&make_item))),
            );
        }
    } else if !rows.is_empty() {
        groups.push(
            SidebarGroup::new(state.text("threads-header"))
                .child(SidebarMenu::new().children(rows.iter().map(&make_item))),
        );
    }
    if groups.is_empty() {
        groups.push(
            SidebarGroup::new(state.text("threads-header"))
                .child(SidebarMenu::new().child(SidebarMenuItem::new(state.text("threads-empty")).disable(true))),
        );
    }
    div().id("threads-list").test_support().size_full().child(
        Sidebar::new("workspace-sidebar")
            .collapsible(false)
            .w_full()
            .h_full()
            .header(header)
            .children(groups),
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
