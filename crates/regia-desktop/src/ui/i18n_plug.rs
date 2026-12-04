//! i18n 接线：语言切换后刷新窗口标题与输入框占位文案。
//!
//! 文案本身由 `AppState::text` 提供；这里只处理「不属于任何视图属性、
//! 但由平台持有的字符串」（窗口标题）与输入框占位提示。

use gpui_kit::*;

use super::composer::Composer;
use crate::state::AppState;

/// 语言切换后同步窗口标题。
pub fn apply_to_window(window: &mut Window, state: &AppState) {
    window.set_window_title(&state.text("window-title"));
}

/// 语言切换后同步输入框占位文案。
pub fn update_placeholder(composer: &Entity<Composer>, state: &AppState, window: &mut Window, cx: &mut App) {
    let placeholder = state.text("composer-placeholder");
    composer.update(cx, |composer, cx| {
        composer.set_placeholder(placeholder, window, cx);
    });
}
