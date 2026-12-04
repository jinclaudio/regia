//! regia-desktop：GPUI 桌面客户端。
//!
//! 启动流程：初始化日志与 GPUI → 选择真实或脚本化后端 → 打开主窗口。
//!
//! 命令行（可选）：
//! - `--mock`：使用脚本化 MockBackend；
//! - `--script standard|long|text`：选择 MockBackend 的行为脚本；
//! - `--speed fast|normal`：流式分块间隔（`fast` 用于检查 2,000 行滚动）；
//! - `--threads N`：预置会话数量；
//! - `--locale en|zh-CN|pseudo`：启动语言（默认跟随系统）。

use std::sync::Arc;

use gpui_kit::AppContext as _;
use gpui_kit::component::{ActiveTheme as _, Theme};

use regia_desktop::backend::{Backend, MockBackend, RealBackend};
use regia_desktop::cli::Startup;
use regia_desktop::ui::{self, AppView, DriverMode};

/// 崩溃信息里的定位标签，不是用户可见文案。
const MAIN_WINDOW: &str = "regia-desktop:main-window";

fn init_logging() {
    use tracing_subscriber::{EnvFilter, fmt};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = fmt().with_env_filter(filter).try_init();
}

fn main() {
    init_logging();
    let startup = Startup::from_args(std::env::args().skip(1));

    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);

    app.run(move |cx| {
        gpui_kit::init(cx);
        // 主题跟随系统；窗口创建后 GPUI 还会按窗口外观再同步一次。
        Theme::sync_system_appearance(None, cx);
        ui::install(cx);

        let backend: Arc<dyn Backend> = if startup.mock {
            Arc::new(MockBackend::spawn(startup.mock_options()))
        } else {
            Arc::new(RealBackend::new())
        };
        let language = startup.language;

        let (handle, view) = gpui_kit::open_window(ui::window_options(cx), cx, move |window, cx| {
            cx.new(|cx| AppView::with_backend(backend, DriverMode::Threaded, window, cx))
        })
        .expect(MAIN_WINDOW);

        // 启动语言在窗口创建后应用：标题栏与输入框占位文案由视图统一切换。
        if let Some(language) = language
            && let Err(error) = handle.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.set_language(language, window, cx));
            })
        {
            tracing::debug!(?error, "startup language could not be applied");
        }

        tracing::debug!(theme = %cx.theme().theme_name(), "regia-desktop started");
    });
}
