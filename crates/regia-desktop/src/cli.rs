//! 命令行参数：把启动选项解析成后端与界面的配置。
//!
//! `--script` / `--speed` / `--threads` 只影响 mock 后端；默认使用真实连接。

use std::time::Duration;

use crate::backend::{MockOptions, MockScript};
use crate::i18n::Language;

/// 流式分块的节奏。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    /// 每块 1ms：用于检查 2,000 行滚动与事件到可见延迟。
    Fast,
    /// 脚本默认速度。
    Normal,
    /// 每块 120ms：用于肉眼观察流式追加。
    Slow,
}

impl Pace {
    fn interval(self) -> Option<Duration> {
        match self {
            Pace::Fast => Some(Duration::from_millis(1)),
            Pace::Normal => None,
            Pace::Slow => Some(Duration::from_millis(120)),
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "fast" => Pace::Fast,
            "slow" => Pace::Slow,
            _ => Pace::Normal,
        }
    }
}

/// 进程启动参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Startup {
    /// 是否使用 mock 后端。
    pub mock: bool,
    pub script: MockScript,
    pub pace: Pace,
    pub seeded_threads: usize,
    /// 启动语言；`None` 表示跟随系统 locale。
    pub language: Option<Language>,
}

impl Default for Startup {
    fn default() -> Self {
        Self {
            mock: false,
            script: MockScript::Standard,
            pace: Pace::Normal,
            seeded_threads: 2,
            language: None,
        }
    }
}

impl Startup {
    /// 解析参数。无法识别的参数被忽略，而不是让进程启动失败。
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Self {
        let mut startup = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--mock" => startup.mock = true,
                "--script" => {
                    startup.script = match args.next().as_deref() {
                        Some("long") | Some("long-output") => MockScript::LongOutput,
                        Some("text") | Some("text-only") => MockScript::TextOnly,
                        _ => MockScript::Standard,
                    };
                }
                "--speed" => {
                    startup.pace = Pace::parse(args.next().as_deref().unwrap_or_default());
                }
                "--threads" => {
                    if let Some(count) = args.next().and_then(|value| value.parse().ok()) {
                        startup.seeded_threads = count;
                    }
                }
                "--locale" => {
                    startup.language = args.next().as_deref().and_then(Language::from_id);
                }
                _ => {}
            }
        }
        startup
    }

    /// 交给 `MockBackend` 的配置。
    pub fn mock_options(&self) -> MockOptions {
        let defaults = MockOptions::default();
        MockOptions {
            script: self.script,
            chunk_interval: self.pace.interval().unwrap_or(defaults.chunk_interval),
            seeded_threads: self.seeded_threads,
            ..defaults
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Startup {
        Startup::from_args(args.iter().map(|arg| (*arg).to_string()))
    }

    #[test]
    fn defaults_use_the_standard_script_and_system_locale() {
        let startup = parse(&[]);
        assert_eq!(startup, Startup::default());
        assert_eq!(startup.script, MockScript::Standard);
        assert_eq!(startup.language, None);
        assert_eq!(startup.seeded_threads, 2);
    }

    #[test]
    fn script_and_speed_select_the_mock_behaviour() {
        let startup = parse(&["--script", "long", "--speed", "fast"]);
        assert_eq!(startup.script, MockScript::LongOutput);
        assert_eq!(startup.pace, Pace::Fast);
        let options = startup.mock_options();
        assert_eq!(options.script, MockScript::LongOutput);
        assert_eq!(options.chunk_interval, Duration::from_millis(1));
    }

    #[test]
    fn normal_speed_keeps_the_script_interval() {
        let options = parse(&["--speed", "normal"]).mock_options();
        assert_eq!(options.chunk_interval, MockOptions::default().chunk_interval);
    }

    #[test]
    fn threads_and_locale_are_parsed() {
        let startup = parse(&["--threads", "5", "--locale", "zh-CN"]);
        assert_eq!(startup.seeded_threads, 5);
        assert_eq!(startup.language, Some(Language::ZhCn));
        assert_eq!(startup.mock_options().seeded_threads, 5);
    }

    #[test]
    fn unknown_values_and_arguments_leave_defaults_intact() {
        let startup = parse(&["--script", "nope", "--threads", "many", "--locale", "xx", "--verbose"]);
        assert_eq!(startup.script, MockScript::Standard);
        assert_eq!(startup.seeded_threads, 2);
        assert_eq!(startup.language, None);
    }

    #[test]
    fn text_script_alias_is_accepted() {
        assert_eq!(parse(&["--script", "text-only"]).script, MockScript::TextOnly);
        assert_eq!(parse(&["--script", "text"]).script, MockScript::TextOnly);
    }
}
