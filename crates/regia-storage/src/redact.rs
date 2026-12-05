//! 写入前脱敏。
//!
//! 两层保护：
//! 1. 已知秘密值（从环境变量或显式注入）在任意字符串中出现都会被替换。
//! 2. 字段名看起来像凭据的 JSON 值整体替换，即使其内容不在已知秘密列表中。
//!
//! 事件在写入前经过本模块处理，返回给调用方的信封与库中内容一致。

use regia_protocol::event::{Event, EventPayload};
use serde_json::{Map, Value};

pub const MASK: &str = "[REDACTED]";

/// 名称包含这些片段的字段一律视为凭据。
const SECRET_KEY_PARTS: &[&str] = &[
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "authorization",
    "privatekey",
    "accesskey",
    "sessionkey",
    "cookie",
];

/// 名称包含这些片段的环境变量被当作已知秘密值收集。
const SECRET_ENV_PARTS: &[&str] = &["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"];

/// 短于该长度的环境变量值不参与替换，避免把常见短字符串全局抹掉。
const MIN_SECRET_LEN: usize = 8;

/// 已知秘密值的集合。构造后不可变，可以安全地共享。
///
/// `Debug` 只输出秘密个数，绝不输出值本身：错误报告、日志与 panic 信息都不能泄漏凭据。
#[derive(Default, Clone)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("secrets", &format_args!("<{} redacted>", self.secrets.len()))
            .finish()
    }
}

impl Redactor {
    /// 从当前进程环境收集秘密值。长度不足 [`MIN_SECRET_LEN`] 的值被忽略。
    pub fn from_env() -> Self {
        Self::from_pairs(std::env::vars())
    }

    /// 从 `(名称, 值)` 序列中挑出秘密值。与 [`Redactor::from_env`] 共用筛选规则，便于测试。
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        let secrets: Vec<String> = pairs
            .into_iter()
            .filter(|(name, value)| {
                let name = name.to_ascii_uppercase();
                value.len() >= MIN_SECRET_LEN && SECRET_ENV_PARTS.iter().any(|part| name.contains(part))
            })
            .map(|(_, value)| value)
            .collect();
        Self::with_secrets(secrets)
    }

    /// 显式注入已知秘密值（例如启动 Agent 时下发的 key）。
    pub fn with_secrets(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut secrets: Vec<String> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
        // 先替换长值，避免短值是长值前缀时留下残片。
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Self { secrets }
    }

    pub fn secrets(&self) -> &[String] {
        &self.secrets
    }

    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    pub fn redact_str(&self, text: &mut String) {
        for secret in &self.secrets {
            if text.contains(secret.as_str()) {
                *text = text.replace(secret.as_str(), MASK);
            }
        }
    }

    /// 递归脱敏 JSON：已知秘密值替换，凭据字段整体替换。
    pub fn redact_json(&self, value: &mut Value) {
        match value {
            Value::String(s) => self.redact_str(s),
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_json(item)),
            Value::Object(map) => self.redact_object(map),
            _ => {}
        }
    }

    fn redact_object(&self, map: &mut Map<String, Value>) {
        // 键本身也可能携带秘密值（例如 Provider 把 key 当作映射的键）。
        // 先递归处理值，再重建键，避免在遍历中修改映射结构。
        let mut rebuilt = Map::with_capacity(map.len());
        for (key, mut value) in std::mem::take(map) {
            if is_secret_key(&key) {
                if !value.is_null() {
                    value = Value::String(MASK.to_owned());
                }
            } else {
                self.redact_json(&mut value);
            }
            let mut key = key;
            self.redact_str(&mut key);
            rebuilt.insert(key, value);
        }
        *map = rebuilt;
    }

    /// 原地脱敏事件；所有可能携带文本的字段都覆盖到。
    pub fn redact_event(&self, event: &mut Event) {
        match &mut event.payload {
            EventPayload::UserMessage { text }
            | EventPayload::TextDelta { text }
            | EventPayload::Reasoning { text } => self.redact_str(text),
            EventPayload::ToolCall { input, .. } | EventPayload::PermissionRequest { input, .. } => {
                self.redact_json(input)
            }
            EventPayload::ToolUpdate { output, .. } => {
                if let Some(output) = output {
                    self.redact_str(output);
                }
            }
            EventPayload::FileChange { path, .. } => self.redact_str(path),
            EventPayload::Error { detail, .. } => {
                if let Some(detail) = detail {
                    self.redact_str(detail);
                }
            }
            EventPayload::NativeEvent { raw, .. } => self.redact_json(raw),
            EventPayload::TurnEnd { reason, .. } => {
                if let Some(reason) = reason {
                    self.redact_str(reason);
                }
            }
            EventPayload::Unknown { type_name, raw } => {
                self.redact_str(type_name);
                let mut value = Value::Object(std::mem::take(raw));
                self.redact_json(&mut value);
                if let Value::Object(map) = value {
                    *raw = map;
                }
            }
            EventPayload::ThreadUpdated { title, .. } => {
                if let Some(title) = title {
                    self.redact_str(title);
                }
            }
            EventPayload::NativeSessionAssigned { native_session_id } => self.redact_str(&mut native_session_id.0),
            EventPayload::TurnStarted | EventPayload::PermissionResolved { .. } | EventPayload::Usage { .. } => {}
        }
    }
}

/// 字段名是否是凭据。
///
/// 归一化（去掉 `-`、`_` 并小写）后，名称以某个秘密词结尾即视为凭据：
/// `api_key`、`X-Api-Key`、`ACCESS_TOKEN`、`client_secret` 都命中，
/// 而 `token_count`、`max_tokens` 这类指标字段不会命中。
///
/// 这是补充防线；真正的保护来自对已知秘密值的精确替换。
pub fn is_secret_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    SECRET_KEY_PARTS.iter().any(|part| normalized.ends_with(part))
}
