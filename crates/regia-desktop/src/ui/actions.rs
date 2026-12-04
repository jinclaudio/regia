//! 窗口级动作与键位。
//!
//! 键位不挂 context，因此在 Composer 之外的任何位置都能触发；Sheet、Dialog
//! 等浮层内的控件先拿到按键，所以设置面板打开时按 Esc 只关面板。

use gpui_kit::*;

use super::app_view::AppView;

actions!(
    regia,
    [
        /// 停止当前回合（Ctrl+. 与 Escape）。
        StopTurn,
        /// 新建会话。
        NewThread,
        /// 聚焦 Composer。
        FocusComposer,
        /// 打开设置。
        OpenSettings,
        /// 刷新会话列表。
        RefreshThreads,
        /// 关闭最上层浮层（只在没有浮层时停止回合）。
        DismissOverlay,
    ]
);

/// 应用级键位：只绑定无 context 的组合，避免与输入框内建键位冲突。
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("ctrl-.", StopTurn, None),
        KeyBinding::new("ctrl-n", NewThread, None),
        KeyBinding::new("ctrl-l", FocusComposer, None),
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("escape", DismissOverlay, None),
    ]
}

/// 安装全局动作监听。`App::on_action` 只在这些动作没有任何元素处理时才运行，
/// 因此浮层与输入框可以先消费按键。
pub fn install(cx: &mut App) {
    cx.bind_keys(key_bindings());
    cx.on_action(|_: &StopTurn, cx: &mut App| {
        let _ = with_view(cx, |view, window, cx| view.dismiss_overlay(window, cx));
    });
    cx.on_action(|_: &NewThread, cx: &mut App| {
        let _ = with_view(cx, |view, window, cx| view.create_thread(window, cx));
    });
    cx.on_action(|_: &FocusComposer, cx: &mut App| {
        let _ = with_view(cx, |view, window, cx| view.focus_composer(window, cx));
    });
    cx.on_action(|_: &OpenSettings, cx: &mut App| {
        let _ = with_view(cx, |view, window, cx| view.open_settings(window, cx));
    });
    cx.on_action(|_: &RefreshThreads, cx: &mut App| {
        let _ = with_view(cx, |view, _, cx| view.refresh_threads(cx));
    });
    cx.on_action(|_: &DismissOverlay, cx: &mut App| {
        let _ = with_view(cx, |view, window, cx| view.dismiss_overlay(window, cx));
    });
}

/// 每个窗口只有一个 `AppView`；动作监听没有窗口参数，按窗口自上而下查找。
///
/// 返回是否找到目标视图：焦点窗口优先，找不到时再遍历其余窗口。
fn with_view(cx: &mut App, f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>)) -> bool {
    let mut handles: Vec<AnyWindowHandle> = Vec::new();
    if let Some(active) = cx.active_window() {
        handles.push(active);
    }
    handles.extend(
        cx.windows()
            .into_iter()
            .filter(|handle| Some(*handle) != cx.active_window()),
    );
    for handle in handles {
        let found = handle
            .update(cx, |_, window, cx| {
                // 窗口根视图是 `Root`，`AppView` 挂在它下面。
                let Some(root) = window.root::<gpui_kit::base::Root>().flatten() else {
                    return false;
                };
                let Some(view) = root.read(cx).view().clone().downcast::<AppView>().ok() else {
                    return false;
                };
                view.update(cx, |view, cx| f(view, window, cx));
                true
            })
            .unwrap_or(false);
        if found {
            return true;
        }
    }
    false
}
