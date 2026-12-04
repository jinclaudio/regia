//! Fluent 本地化：en 与 zh-CN 编译期内嵌，运行时切换无需重启。
//!
//! 约定：
//! - 所有 UI 文案只通过 key 引用；`Agent` 输出、代码、日志不经过此模块。
//! - 缺失 key 回退 en；debug 构建记录缺失警告。
//! - 协议错误码映射为 `error-<snake_case kind>`；未知错误码显示通用文案并附带原始码。
//! - 伪本地化（`pseudo`）把文案加长，用于检查布局。

use std::borrow::Cow;

use fluent_bundle::{FluentArgs, FluentBundle, FluentResource};
use regia_protocol::{ErrorKind, ProtocolError};
use unic_langid::LanguageIdentifier;

const EN_FTL: &str = include_str!("../../locales/en/main.ftl");
const ZH_CN_FTL: &str = include_str!("../../locales/zh-CN/main.ftl");

/// 界面语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    #[default]
    En,
    ZhCn,
    /// 伪本地化：文案加长并加标记，仅用于布局检查。
    Pseudo,
}

impl Language {
    pub const ALL: [Language; 3] = [Language::En, Language::ZhCn, Language::Pseudo];

    /// 语言 id；也是设置项持久化用的稳定值。
    pub fn id(self) -> &'static str {
        match self {
            Language::En => "en",
            Language::ZhCn => "zh-CN",
            Language::Pseudo => "pseudo",
        }
    }

    /// 语言名称的资源键。
    pub fn label_key(self) -> &'static str {
        match self {
            Language::En => "language-en",
            Language::ZhCn => "language-zh-cn",
            Language::Pseudo => "language-pseudo",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|language| language.id().eq_ignore_ascii_case(id))
    }

    /// 按系统 locale 选择；不匹配时使用 en。
    pub fn from_system() -> Self {
        let Some(locale) = sys_locale::get_locale() else {
            return Language::En;
        };
        Self::from_locale(&locale)
    }

    pub fn from_locale(locale: &str) -> Self {
        match locale.split(['_', '-']).next() {
            Some("zh") => Language::ZhCn,
            _ => Language::En,
        }
    }

    fn langid(self) -> LanguageIdentifier {
        match self {
            Language::En | Language::Pseudo => "en".parse().expect("en langid"),
            Language::ZhCn => "zh-CN".parse().expect("zh-CN langid"),
        }
    }
}

fn build(locale: Language, source: &str) -> FluentBundle<FluentResource> {
    let resource = FluentResource::try_new(source.to_owned()).expect("bundled .ftl must parse; see fluent syntax");
    let mut bundle = FluentBundle::new(vec![locale.langid()]);
    // 关闭双向隔离标记：GPUI 文本渲染会把标记字符画出来。
    bundle.set_use_isolating(false);
    bundle
        .add_resource(resource)
        .expect("bundled .ftl must not contain duplicate messages");
    bundle
}

/// 本地化器。`FluentBundle` 内部使用非 `Send` 的 memoizer，
/// 因此它只属于渲染线程（视图持有实例），不放进全局静态。
pub struct I18n {
    en: FluentBundle<FluentResource>,
    pseudo: FluentBundle<FluentResource>,
    zh_cn: FluentBundle<FluentResource>,
    language: Language,
}

impl Default for I18n {
    fn default() -> Self {
        Self::new(Language::from_system())
    }
}

impl I18n {
    pub fn new(language: Language) -> Self {
        // 解析资源失败属于编程错误；在启动时立即暴露。
        let en = build(Language::En, EN_FTL);
        let mut pseudo = build(Language::En, EN_FTL);
        pseudo.set_transform(Some(|text| Cow::Owned(pseudo_localize(text))));
        let zh_cn = build(Language::ZhCn, ZH_CN_FTL);
        Self {
            en,
            pseudo,
            zh_cn,
            language,
        }
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// 运行时切换语言；返回是否发生变化。
    pub fn set_language(&mut self, language: Language) -> bool {
        if self.language == language {
            return false;
        }
        self.language = language;
        true
    }

    /// 取文案；缺失时回退 en，再缺失时返回 key 本身（并告警）。
    pub fn text(&self, key: &str) -> String {
        self.text_with(key, &[])
    }

    /// 带参数的文案。
    pub fn text_with(&self, key: &str, args: &[(&str, String)]) -> String {
        let mut fluent_args = FluentArgs::new();
        for (name, value) in args {
            fluent_args.set(*name, value.clone());
        }
        let has_args = !args.is_empty();

        let primary = self.bundle(self.language);
        if let Some(value) = format(primary, key, has_args.then_some(&fluent_args), self.language) {
            return value;
        }

        // 回退 en。伪本地化以 en 为源。
        if self.language != Language::En
            && let Some(value) = format(&self.en, key, has_args.then_some(&fluent_args), Language::En)
        {
            if cfg!(debug_assertions) {
                tracing::warn!(key, language = self.language.id(), "missing translation");
            }
            return value;
        }
        if cfg!(debug_assertions) {
            tracing::warn!(key, "missing translation in all locales");
        }
        self.pseudoize(key.to_owned())
    }

    /// 协议错误的本地化文案。
    pub fn error(&self, error: &ProtocolError) -> String {
        if error.kind == ErrorKind::Unknown
            && let Some(raw) = error.raw_kind.as_deref().or_else(|| {
                error
                    .params
                    .get(crate::backend::RAW_ERROR_KIND)
                    .and_then(|raw| raw.as_str())
            })
        {
            return self.text_with("error-unknown", &[("code", raw.to_owned())]);
        }
        self.error_kind(error.kind, &error.params)
    }

    /// 错误码 → 文案。未知错误码显示通用文案并附带原始码。
    pub fn error_kind(&self, kind: ErrorKind, params: &serde_json::Map<String, serde_json::Value>) -> String {
        if kind == ErrorKind::Internal
            && params.get("reason").and_then(|value| value.as_str()) == Some("create_interrupted_before_commit")
        {
            return self.text("error-create-interrupted");
        }
        if kind == ErrorKind::Unsupported {
            if params.get("reason").and_then(|value| value.as_str()) == Some("targeted_cancel_requires_daemon_upgrade")
            {
                return self.text("error-cancel-daemon-upgrade");
            }
            if !params.contains_key("provider") || !params.contains_key("capability") {
                return self.text("error-unsupported-generic");
            }
        }
        let wrapper = ErrorText { kind };
        let key = format!("error-{}", wrapper.snake_case());
        // `ErrorKind::Unknown` 本身没有具体文案：走通用文案并附带原始码。
        let key_exists = kind != ErrorKind::Unknown
            && (self.has_message(self.language, &key) || self.has_message(Language::En, &key));
        if !key_exists {
            let code = wrapper.snake_case();
            return self.text_with("error-unknown", &[("code", code.to_owned())]);
        }
        let mut args: Vec<(&str, String)> = Vec::new();
        for (name, value) in params {
            args.push((name, display_value(value)));
        }
        self.text_with(&key, &args)
    }

    fn has_message(&self, language: Language, key: &str) -> bool {
        self.bundle(language)
            .get_message(key)
            .is_some_and(|message| message.value().is_some())
    }

    fn bundle(&self, language: Language) -> &FluentBundle<FluentResource> {
        match language {
            Language::En => &self.en,
            Language::Pseudo => &self.pseudo,
            Language::ZhCn => &self.zh_cn,
        }
    }

    fn pseudoize(&self, value: String) -> String {
        if self.language == Language::Pseudo {
            pseudo_localize(&value)
        } else {
            value
        }
    }
}

/// 未知错误码与通用错误文案使用的错误名。
struct ErrorText {
    kind: ErrorKind,
}

impl ErrorText {
    fn snake_case(&self) -> &'static str {
        match self.kind {
            ErrorKind::ProtocolIncompatible => "protocol_incompatible",
            ErrorKind::HandshakeRequired => "handshake_required",
            ErrorKind::InvalidRequest => "invalid_request",
            ErrorKind::MethodNotFound => "method_not_found",
            ErrorKind::InvalidParams => "invalid_params",
            ErrorKind::NotFound => "not_found",
            ErrorKind::WorkspaceNotFound => "workspace_not_found",
            ErrorKind::ProviderUnavailable => "provider_unavailable",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::TurnInProgress => "turn_in_progress",
            ErrorKind::TurnMismatch => "turn_mismatch",
            ErrorKind::TurnNotRunning => "turn_not_running",
            ErrorKind::SessionBusy => "session_busy",
            ErrorKind::NoActiveTurn => "no_active_turn",
            ErrorKind::AlreadyDecided => "already_decided",
            ErrorKind::CommandIdConflict => "command_id_conflict",
            ErrorKind::Lagged => "lagged",
            ErrorKind::ShuttingDown => "shutting_down",
            ErrorKind::Internal => "internal",
            ErrorKind::Unknown => "unknown",
        }
    }
}

fn display_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null | serde_json::Value::Bool(_) => value.to_string(),
        serde_json::Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn format(
    bundle: &FluentBundle<FluentResource>,
    key: &str,
    args: Option<&FluentArgs>,
    _language: Language,
) -> Option<String> {
    let message = bundle.get_message(key)?;
    let pattern = message.value()?;
    let mut errors = Vec::new();
    let value = bundle.format_pattern(pattern, args, &mut errors);
    let text = match value {
        Cow::Borrowed(text) => text.to_owned(),
        Cow::Owned(text) => text,
    };
    if errors.is_empty() {
        return Some(text);
    }
    // 调用方没给齐参数时 Fluent 会原样保留 `{ $name }`：不能把模板语法
    // 显示给用户，因此去掉残留占位符与随之悬空的标点。
    if cfg!(debug_assertions) {
        tracing::warn!(key, ?errors, "message is missing arguments");
    }
    Some(drop_placeholders(&text))
}

/// 去掉未替换的 `{ $name }` 占位符，并清掉因此变得悬空的结尾标点。
fn drop_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start..].find('}') else {
            break;
        };
        let inner = rest[start + 1..start + end].trim();
        if !inner.starts_with('$') {
            out.push_str(&rest[..start + end + 1]);
            rest = &rest[start + end + 1..];
            continue;
        }
        out.push_str(&rest[..start]);
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    // 只剩空括号的片段（`Error ()`）同样没有信息量。
    for pair in ["()", "（）", "[]", "「」"] {
        if out.trim_end().ends_with(pair) {
            let cut = out.trim_end().len() - pair.len();
            out.truncate(cut);
        }
    }
    let trimmed = out.trim_end_matches([' ', '\t', ':', '：', ',', '，', '、']);
    if trimmed.is_empty() {
        return out.trim().to_owned();
    }
    trimmed.to_owned()
}

/// 伪本地化：把每个拉丁/数字片段拉长并把 CJK 扩展，用于发现截断。
pub fn pseudo_localize(source: &str) -> String {
    let mut out = String::with_capacity(source.len() * 2 + 4);
    out.push('⟦');
    let mut last_was_space = false;
    for ch in source.chars() {
        if ch.is_ascii_alphabetic() {
            out.push(ch.to_ascii_uppercase());
            out.push('·');
            last_was_space = false;
        } else if ch.is_whitespace() {
            if !last_was_space {
                out.push(' ');
            }
            last_was_space = true;
        } else {
            out.push(ch);
            out.push('宽');
            last_was_space = false;
        }
    }
    out.push('⟧');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interrupted_create_has_actionable_localized_text() {
        let error = ProtocolError::new(ErrorKind::Internal).param("reason", "create_interrupted_before_commit");
        let english = I18n::new(Language::En).error(&error);
        let chinese = I18n::new(Language::ZhCn).error(&error);
        assert!(english.contains("create") && english.contains("again"), "{english}");
        assert!(chinese.contains("保存前") && chinese.contains("重新创建"), "{chinese}");
    }

    #[test]
    fn unsupported_without_parameters_has_complete_text() {
        for language in [Language::En, Language::ZhCn] {
            let i18n = I18n::new(language);
            let text = i18n.error(&ProtocolError::new(ErrorKind::Unsupported));
            assert_eq!(text, i18n.text("error-unsupported-generic"));
            assert!(!text.contains('{'));
        }
    }

    #[test]
    fn pseudo_localization_preserves_interpolated_values() {
        let i18n = I18n::new(Language::Pseudo);
        let path = "/tmp/My Project/file.rs";
        let text = i18n.text_with("error-not_found", &[("id", path.to_owned())]);
        assert!(text.contains(path), "{text}");
        assert!(text.contains('⟦'));
    }

    #[test]
    fn bundled_resources_parse_and_are_complete() {
        let i18n = I18n::new(Language::En);
        // 关键 key 在两种语言都存在。
        for key in [
            "app-title",
            "threads-new",
            "composer-placeholder",
            "composer-send",
            "composer-stop",
            "status-connecting",
            "status-connected",
            "status-offline",
            "status-reconnecting",
            "permission-allow",
            "permission-allow-session",
            "permission-deny",
            "permission-resolved-elsewhere",
            "settings-title",
            "settings-language",
            "error-unknown",
            "error-not_found",
            "error-provider_unavailable",
        ] {
            assert!(i18n.has_message(Language::En, key), "en missing {key}");
            assert!(i18n.has_message(Language::ZhCn, key), "zh-CN missing {key}");
        }
    }

    #[test]
    fn runtime_switch_changes_all_texts() {
        let mut i18n = I18n::new(Language::En);
        assert_eq!(i18n.text("threads-new"), "New thread");
        assert!(i18n.set_language(Language::ZhCn));
        assert_eq!(i18n.text("threads-new"), "新建会话");
        assert!(!i18n.set_language(Language::ZhCn), "no-op switch reports false");
        assert!(i18n.set_language(Language::En));
        assert_eq!(i18n.text("threads-new"), "New thread");
    }

    #[test]
    fn missing_key_falls_back_to_english() {
        let mut i18n = I18n::new(Language::ZhCn);
        // 只存在于 en 的测试 key。
        assert_eq!(i18n.text("test-en-only"), "English only");
        assert!(i18n.set_language(Language::En));
        assert_eq!(i18n.text("does-not-exist"), "does-not-exist");
    }

    #[test]
    fn errors_are_localized_with_params() {
        let mut i18n = I18n::new(Language::En);
        let error = ProtocolError::not_found("thread", "abc");
        assert_eq!(i18n.error(&error), "Thread not found: abc");

        assert!(i18n.set_language(Language::ZhCn));
        assert_eq!(i18n.error(&error), "会话不存在：abc");

        let unsupported = ProtocolError::new(ErrorKind::Unsupported)
            .param("provider", "codex")
            .param("capability", "steering");
        assert_eq!(i18n.error(&unsupported), "codex 不支持该能力：steering");
    }

    #[test]
    fn unknown_error_code_shows_generic_text_with_code() {
        let i18n = I18n::new(Language::En);
        let mut params = serde_json::Map::new();
        params.insert("resource".into(), json!("thread"));
        let text = i18n.error_kind(ErrorKind::Unknown, &params);
        assert!(text.contains("unknown"), "generic text must mention code: {text}");
        // 带参数时才出现括号；不带参数不能显示模板语法。
        assert_eq!(
            i18n.text_with("error-unknown", &[("code", "teapot".into())]),
            "Unexpected error (teapot)"
        );
        assert_eq!(i18n.text("error-unknown"), "Unexpected error");
        assert!(
            !drop_placeholders("Unexpected error ({ $code })").contains('('),
            "an empty bracket pair is dropped together with the placeholder"
        );
    }

    #[test]
    fn pseudo_locale_lengthens_text() {
        let i18n = I18n::new(Language::Pseudo);
        let text = i18n.text("threads-new");
        assert!(text.starts_with('⟦') && text.ends_with('⟧'));
        assert!(text.chars().count() > "New thread".chars().count() * 2);
    }

    /// 两种语言必须定义同一组 key：漏译在运行时只会告警，不会报错，
    /// 所以用扫描测试在 CI 里拦住。
    #[test]
    fn both_locales_define_the_same_keys() {
        /// 只在 en 里存在的 key 用于验证回退行为。
        const EN_ONLY: [&str; 1] = ["test-en-only"];

        fn keys(source: &str) -> std::collections::BTreeSet<&str> {
            source
                .lines()
                .filter_map(|line| {
                    if line.is_empty() || line.starts_with('#') || line.starts_with(' ') {
                        return None;
                    }
                    let (key, value) = line.split_once(" =")?;
                    assert!(!value.trim().is_empty(), "{key} has an empty translation");
                    Some(key)
                })
                .collect()
        }

        let en = keys(EN_FTL);
        let zh = keys(ZH_CN_FTL);
        let missing_in_zh: Vec<&&str> = en.difference(&zh).filter(|key| !EN_ONLY.contains(key)).collect();
        let missing_in_en: Vec<&&str> = zh.difference(&en).collect();
        assert!(missing_in_zh.is_empty(), "zh-CN is missing: {missing_in_zh:?}");
        assert!(missing_in_en.is_empty(), "en is missing: {missing_in_en:?}");
    }

    /// 参数缺失时不能把 Fluent 模板语法显示给用户。
    #[test]
    fn missing_arguments_do_not_leak_placeholders() {
        let i18n = I18n::new(Language::En);
        let error = ProtocolError::new(ErrorKind::ProviderUnavailable);
        let text = i18n.error(&error);
        assert!(!text.contains('{'), "placeholder leaked into user text: {text:?}");
        assert!(text.starts_with("Provider unavailable"), "kept the message: {text:?}");

        // 括号出现在正文里时不被误删。
        assert_eq!(drop_placeholders("use {braces} literally"), "use {braces} literally");
        assert_eq!(drop_placeholders("Thread not found: { $id }"), "Thread not found");
        assert_eq!(drop_placeholders("会话不存在：{ $id }"), "会话不存在");
    }

    #[test]
    fn system_locale_mapping() {
        assert_eq!(Language::from_locale("zh_CN.UTF-8"), Language::ZhCn);
        assert_eq!(Language::from_locale("zh-Hans-CN"), Language::ZhCn);
        assert_eq!(Language::from_locale("en_US"), Language::En);
        assert_eq!(Language::from_locale("de_DE"), Language::En);
    }
}
