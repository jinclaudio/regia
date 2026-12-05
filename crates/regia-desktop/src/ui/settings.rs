//! 设置面板：语言、快捷键说明、模拟 daemon 重启。
//!
//! 面板由 `WindowExt::open_sheet` 打开；builder 可能重跑，因此这里不创建
//! 持久实体，只读 `AppView` 状态并派发动作。

use gpui_kit::component::{
    ActiveTheme as _, StyledExt as _, WindowExt as _, h_flex, kbd::Kbd, radio::RadioGroup, sheet::Sheet,
    switch::Switch, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::AppView;
use crate::i18n::Language;

/// 语言选项在 `Language::ALL` 里的下标。
fn index_of(language: Language) -> usize {
    Language::ALL
        .into_iter()
        .position(|candidate| candidate == language)
        .unwrap_or(0)
}

/// 快捷键说明行。
fn shortcut_row(action: String, keys: Vec<Keystroke>) -> impl IntoElement {
    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(div().text_sm().child(action))
        .child(h_flex().items_center().gap_1().children(keys.into_iter().map(Kbd::new)))
}

/// 打开设置面板（右侧 Sheet）。
pub fn open_window_sheet(window: &mut Window, view: Entity<AppView>, cx: &mut App) {
    window.open_sheet(cx, move |sheet, window, cx| build_sheet(sheet, &view, window, cx));
}

fn build_sheet(sheet: Sheet, view: &Entity<AppView>, _window: &mut Window, cx: &mut App) -> Sheet {
    let state = view.read(cx).state();
    let language = state.language();
    let shortcuts = shortcut_strokes();

    let view_for_language = view.clone();
    let on_language = move |index: &usize, window: &mut Window, cx: &mut App| {
        let Some(language) = Language::ALL.get(*index) else {
            return;
        };
        view_for_language.update(cx, |view, cx| {
            view.set_language(*language, window, cx);
        });
    };

    let view_for_auto_title = view.clone();
    let auto_title = state.auto_title_enabled;
    let on_auto_title = move |enabled: &bool, _: &mut Window, cx: &mut App| {
        view_for_auto_title.update(cx, |view, cx| view.set_auto_title(*enabled, cx));
    };

    let view_for_restart = view.clone();
    let on_restart = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
        view_for_restart.update(cx, |view, cx| view.simulate_restart(cx));
    };

    let close = move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
        window.close_sheet(cx);
    };

    sheet
        .title(div().text_sm().font_semibold().child(state.text("settings-title")))
        .child(
            v_flex()
                .w_full()
                .gap_4()
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(state.text("settings-language")),
                        )
                        .child(
                            RadioGroup::new("settings-language")
                                .selected_index(Some(index_of(language)))
                                .on_click(on_language)
                                .children(Language::ALL.map(|option| {
                                    gpui_kit::component::radio::Radio::new(option.id())
                                        .label(state.text(option.label_key()))
                                })),
                        ),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(state.text("settings-shortcuts")),
                        )
                        .child(shortcut_row(state.text("settings-shortcut-stop"), shortcuts.stop))
                        .child(shortcut_row(state.text("settings-shortcut-send"), shortcuts.send))
                        .child(shortcut_row(state.text("settings-shortcut-newline"), shortcuts.newline)),
                )
                .when_some(auto_title, |this, enabled| {
                    this.child(
                        Switch::new("settings-auto-title")
                            .label(state.text("settings-auto-title"))
                            .checked(enabled)
                            .on_change(on_auto_title),
                    )
                })
                .child(
                    gpui_kit::component::button::Button::new("settings-restart")
                        .outline()
                        .label(state.text("settings-mock"))
                        .on_click(on_restart),
                ),
        )
        .footer(
            h_flex().w_full().justify_end().child(
                gpui_kit::component::button::Button::new("settings-close")
                    .label(state.text("settings-close"))
                    .on_click(close),
            ),
        )
}

/// 从已注册的键位里取出各动作的实际组合，避免文案与键位表脱节。
struct ShortcutStrokes {
    stop: Vec<Keystroke>,
    send: Vec<Keystroke>,
    newline: Vec<Keystroke>,
}

fn shortcut_strokes() -> ShortcutStrokes {
    /// 注册表里的组合写在这里；`parse` 只是把字符串拆成 `Keystroke`。
    fn strokes(combo: &'static str) -> Vec<Keystroke> {
        Keystroke::parse(combo).into_iter().collect()
    }
    ShortcutStrokes {
        stop: strokes("ctrl-."),
        send: strokes("enter"),
        newline: strokes("shift-enter"),
    }
}
