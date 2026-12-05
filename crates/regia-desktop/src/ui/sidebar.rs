//! 左侧 Thread 列表：只展示数据、转发点击，不拥有业务状态。
//!
//! 列表使用 GPUI Kit 的 Sidebar 组件族，点击交给 `AppView`。

use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::{
    Collapsible, Icon, Sizable as _, StyledExt as _,
    button::Button,
    button::ButtonVariants as _,
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    sidebar::{Sidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarItem, SidebarMenu, SidebarMenuItem},
    tooltip::Tooltip,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::model::{RowKind, ThreadPhase};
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

/// SidebarGroup has no label-tooltip API; keep its kit behavior and attach the
/// workspace path to the surrounding group as a managed tooltip.
#[derive(Clone)]
struct WorkspaceGroup {
    group: SidebarGroup<SidebarMenu>,
    path: Option<SharedString>,
}

impl Collapsible for WorkspaceGroup {
    fn is_collapsed(&self) -> bool {
        self.group.is_collapsed()
    }
    fn collapsed(mut self, collapsed: bool) -> Self {
        self.group = self.group.collapsed(collapsed);
        self
    }
}

impl SidebarItem for WorkspaceGroup {
    fn render(self, id: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = id.into();
        div()
            .id((id.clone(), "workspace-group-tooltip"))
            .when_some(self.path, |this, path| {
                this.tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx))
            })
            .child(self.group.render(id, window, cx))
    }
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
                .or_else(|| {
                    thread.rows().iter().find_map(|row| match &row.kind {
                        RowKind::UserMessage { text } if !text.trim().is_empty() => {
                            Some(text.trim().chars().take(24).collect())
                        }
                        _ => None,
                    })
                })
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
                busy: thread.phase == ThreadPhase::Running,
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
    state_and_tally: (&AppState, Hsla),
    management: (
        Option<(regia_protocol::ThreadId, Entity<InputState>)>,
        impl Fn(regia_protocol::ThreadId, &mut Window, &mut App) + Clone + 'static,
        impl Fn(regia_protocol::ThreadId, &mut Window, &mut App) + Clone + 'static,
    ),
    on_new: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_select: impl Fn(regia_protocol::ThreadId, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    on_add: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_settings: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    workspace_actions: (
        impl Fn(regia_protocol::ids::WorkspaceId, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
        impl Fn(regia_protocol::ids::WorkspaceId, &ClickEvent, &mut Window, &mut App) + Clone + 'static,
    ),
) -> impl IntoElement {
    let (state, tally) = state_and_tally;
    let (editing, on_rename, on_archive) = management;
    let (on_workspace_new, on_toggle) = workspace_actions;
    let rows = rows(state);
    let supported = state
        .hello
        .as_ref()
        .is_some_and(|hello| hello.capabilities.iter().any(|c| c == "workspaces"));
    let header = SidebarHeader::new()
        .child(div().text_sm().font_semibold().child(state.text("window-title")))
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
    let footer = SidebarFooter::new()
        .when(supported, |this| {
            this.child(
                Button::new("workspace-add")
                    .ghost()
                    .icon(IconName::Plus)
                    .label(state.text("workspace-add"))
                    .on_click(on_add),
            )
        })
        .child(
            Button::new("open-settings")
                .ghost()
                .icon(IconName::Settings)
                .accessibility_label(state.text("settings-title"))
                .tooltip(state.text("settings-title"))
                .on_click(on_settings),
        );
    let make_item = |row: &ThreadRow| {
        let select = on_select.clone();
        let thread_id = row.thread_id;
        let rename = on_rename.clone();
        let archive = on_archive.clone();
        let context_rename = rename.clone();
        let context_archive = archive.clone();
        let click_rename = rename.clone();
        let rename_label = state.text("thread-rename");
        let archive_label = state.text("thread-archive");
        let more_label = state.text("thread-more");
        let metadata_supported = state
            .hello
            .as_ref()
            .is_some_and(|hello| hello.capabilities.iter().any(|cap| cap == "thread_metadata"));
        let edit = editing
            .as_ref()
            .filter(|(id, _)| *id == thread_id)
            .map(|(_, input)| input.clone());
        let mut item = SidebarMenuItem::new(if edit.is_some() {
            String::new()
        } else {
            row.title.clone()
        })
        .when(row.busy, |item| {
            item.accessibility_label(format!("{}: {}", row.title, state.text("threads-status-running")))
        })
        .active(row.selected)
        .on_click(move |event, window, cx| {
            if metadata_supported && event.click_count() == 2 {
                click_rename(thread_id, window, cx);
            } else {
                select(thread_id, event, window, cx);
            }
        })
        .when(row.busy, |item| {
            item.border_l_2().border_color(tally).icon(
                Icon::default()
                    .data(crate::TALLY_DOT_SVG)
                    .text_color(tally)
                    .size(px(7.)),
            )
        });
        if metadata_supported {
            let rename_text = rename_label.clone();
            let archive_text = archive_label.clone();
            item = item.context_menu(move |menu, _, _| {
                let rename = context_rename.clone();
                let archive = context_archive.clone();
                menu.item(
                    PopupMenuItem::new(rename_text.clone())
                        .on_click(move |_, window, cx| rename(thread_id, window, cx)),
                )
                .item(
                    PopupMenuItem::new(archive_text.clone())
                        .on_click(move |_, window, cx| archive(thread_id, window, cx)),
                )
            });
            item = item.suffix(move |_, _| {
                if let Some(input) = &edit {
                    return Input::new(input).id("thread-rename-input").into_any_element();
                }
                let rename = rename.clone();
                let archive = archive.clone();
                let rename_label = rename_label.clone();
                let archive_label = archive_label.clone();
                Button::new(SharedString::from(format!("thread-more:{thread_id}")))
                    .ghost()
                    .icon(IconName::Ellipsis)
                    .accessibility_label(more_label.clone())
                    .dropdown_menu(move |menu, _, _| {
                        let rename = rename.clone();
                        let archive = archive.clone();
                        menu.item(
                            PopupMenuItem::new(rename_label.clone())
                                .on_click(move |_, window, cx| rename(thread_id, window, cx)),
                        )
                        .item(
                            PopupMenuItem::new(archive_label.clone())
                                .on_click(move |_, window, cx| archive(thread_id, window, cx)),
                        )
                    })
                    .into_any_element()
            });
        }
        item
    };
    let mut groups: Vec<WorkspaceGroup> = Vec::new();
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
                if state.draft_active && state.draft_cwd == workspace.path {
                    menu = menu.child(SidebarMenuItem::new(state.text("threads-untitled")).active(true));
                }
                menu = menu.children(rows.iter().filter(|row| row.workspace_id == Some(id)).map(&make_item));
            }
            groups.push(WorkspaceGroup {
                path: Some(workspace.path.clone().into()),
                group: SidebarGroup::new(
                    std::path::Path::new(&workspace.path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&workspace.name)
                        .to_owned(),
                )
                .suffix(move |_, _| {
                    let toggle = toggle.clone();
                    let new_thread = new_thread.clone();
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new(("workspace-toggle", seed))
                                .ghost()
                                .xsmall()
                                .icon(if collapsed {
                                    IconName::ChevronRight
                                } else {
                                    IconName::ChevronDown
                                })
                                .accessibility_label(toggle_label.clone())
                                .tooltip(toggle_label.clone())
                                .on_click(move |event, window, cx| toggle(id, event, window, cx)),
                        )
                        .child(
                            Button::new(("workspace-new-thread", seed))
                                .ghost()
                                .icon(IconName::Plus)
                                .accessibility_label(new_label.clone())
                                .tooltip(new_label.clone())
                                .on_click(move |event, window, cx| new_thread(id, event, window, cx)),
                        )
                })
                .child(menu),
            });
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
        let unassigned_draft = state.draft_active
            && !state
                .workspaces
                .iter()
                .any(|workspace| workspace.path == state.draft_cwd);
        if !unassigned.is_empty() || unassigned_draft {
            let mut menu = SidebarMenu::new();
            if unassigned_draft {
                menu = menu.child(SidebarMenuItem::new(state.text("threads-untitled")).active(true));
            }
            groups.push(WorkspaceGroup {
                path: None,
                group: SidebarGroup::new(state.text("workspace-unassigned"))
                    .child(menu.children(unassigned.into_iter().map(&make_item))),
            });
        }
    } else if !rows.is_empty() || state.draft_active {
        let mut menu = SidebarMenu::new();
        if state.draft_active {
            menu = menu.child(SidebarMenuItem::new(state.text("threads-untitled")).active(true));
        }
        groups.push(WorkspaceGroup {
            path: None,
            group: SidebarGroup::new(state.text("threads-header")).child(menu.children(rows.iter().map(&make_item))),
        });
    }
    if groups.is_empty() {
        groups.push(WorkspaceGroup {
            path: None,
            group: SidebarGroup::new(state.text("threads-header"))
                .child(SidebarMenu::new().child(SidebarMenuItem::new(state.text("threads-empty")).disable(true))),
        });
    }
    div().id("threads-list").test_support().size_full().child(
        Sidebar::new("workspace-sidebar")
            .collapsible(false)
            .w_full()
            .h_full()
            .header(header)
            .footer(footer)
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
