//! Composer：多行输入与发送/停止的输入区状态所有者。
//!
//! 只拥有输入状态与「请求发送」这一事件；发送给谁、是否允许发送由
//! `AppView` 决定，因此这里不需要知道线程模型。

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::*;

/// 输入区在元素树里的稳定 id（UI 集成测试与可访问性定位用）。
pub const INPUT_ID: &str = "composer-input";

/// Composer 向父视图发出的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerEvent {
    /// 用户按 Enter 或点击发送，且输入非空。
    Submit,
    /// 草稿变化：父视图据此重算发送按钮是否可用。
    DraftChanged,
}

pub struct Composer {
    input: Entity<TextareaState>,
    /// 输入为空或不可发送时禁用发送按钮。
    can_send: bool,
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Composer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                // Enter 发送、Shift+Enter 换行；Esc 不清理输入，交给全局快捷键。
                .submit_on_enter(true)
        });
        // Enter 只是提示父视图；真正的清空发生在父视图接受发送之后。
        cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            InputEvent::PressEnter { secondary, shift } if !secondary && !shift => {
                this.emit_submit(cx);
            }
            InputEvent::Change => cx.emit(ComposerEvent::DraftChanged),
            _ => {}
        })
        .detach();
        Self { input, can_send: false }
    }

    pub fn value(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// 父视图同步过来的可发送状态（测试与调试用）。
    pub fn can_send(&self) -> bool {
        self.can_send
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        self.value(cx).trim().is_empty()
    }

    pub fn is_composing(&self, cx: &App) -> bool {
        self.input.read(cx).is_composing()
    }

    /// 由父视图同步：会话是否可以选择、回合是否在运行。
    pub fn set_can_send(&mut self, can_send: bool, cx: &mut Context<Self>) {
        if self.can_send != can_send {
            self.can_send = can_send;
            cx.notify();
        }
    }

    /// 语言切换后更新占位文案。
    pub fn set_placeholder(&mut self, placeholder: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
    }

    /// 发送成功后清空输入。
    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |state, cx| {
            state.focus_handle(cx).focus(window, cx);
        });
    }

    fn emit_submit(&mut self, cx: &mut Context<Self>) {
        if self.can_send && !self.is_empty(cx) {
            cx.emit(ComposerEvent::Submit);
        }
    }

    /// 渲染输入框；按钮由父视图渲染，因为它们的语义属于会话。
    ///
    /// 外层带稳定 id（`composer-input`），UI 集成测试据此定位输入区。
    pub fn render_input(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .id(INPUT_ID)
            .test_support()
            .flex_1()
            .min_w_0()
            .text_color(theme.foreground)
            .child(Textarea::new(&self.input).bordered(false))
    }
}

impl Render for Composer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_input(cx))
    }
}

/// 发送按钮是否可用：回合结束、已选会话且输入非空。
pub fn send_enabled(busy: bool, has_thread: bool, empty: bool) -> bool {
    !busy && has_thread && !empty
}

#[cfg(test)]
mod tests {
    use super::send_enabled;

    #[test]
    fn send_requires_idle_thread_and_text() {
        assert!(send_enabled(false, true, false));
        assert!(!send_enabled(true, true, false), "busy turn blocks send");
        assert!(!send_enabled(false, false, false), "no thread blocks send");
        assert!(!send_enabled(false, true, true), "empty draft blocks send");
    }
}
