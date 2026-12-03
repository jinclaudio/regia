use regia_protocol::event::{Event, EventPayload};
use serde_json::Value;

const MASK: &str = "[REDACTED]";

/// 写入前脱敏：替换已知秘密值，以及看起来像秘密的 JSON 字段。
#[derive(Debug, Default, Clone)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    /// 从环境变量收集秘密值（名称包含 KEY / TOKEN / SECRET / PASSWORD，且值足够长）。
    pub fn from_env() -> Self {
        let secrets = std::env::vars()
            .filter(|(k, v)| {
                let k = k.to_ascii_uppercase();
                v.len() >= 12 && ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|n| k.contains(n))
            })
            .map(|(_, v)| v)
            .collect();
        Self { secrets }
    }

    pub fn with_secrets(secrets: impl IntoIterator<Item = String>) -> Self {
        Self { secrets: secrets.into_iter().filter(|s| !s.is_empty()).collect() }
    }

    pub fn redact_str(&self, s: &mut String) {
        for secret in &self.secrets {
            if s.contains(secret.as_str()) {
                *s = s.replace(secret.as_str(), MASK);
            }
        }
    }

    pub fn redact_value(&self, v: &mut Value) {
        match v {
            Value::String(s) => self.redact_str(s),
            Value::Array(a) => a.iter_mut().for_each(|x| self.redact_value(x)),
            Value::Object(o) => {
                for (k, x) in o.iter_mut() {
                    let k = k.to_ascii_lowercase();
                    if ["api_key", "apikey", "access_token", "refresh_token", "password", "secret"].contains(&k.as_str()) {
                        *x = Value::String(MASK.into());
                    } else {
                        self.redact_value(x);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn redact_event(&self, ev: &mut Event) {
        match &mut ev.payload {
            EventPayload::UserMessage { text } | EventPayload::TextDelta { text } | EventPayload::Reasoning { text } => {
                self.redact_str(text)
            }
            EventPayload::ToolCall { input, .. } | EventPayload::PermissionRequest { input, .. } => {
                self.redact_value(input)
            }
            EventPayload::ToolUpdate { output: Some(o), .. } => self.redact_str(o),
            EventPayload::Error { detail: Some(d), .. } => self.redact_str(d),
            EventPayload::NativeEvent { raw, .. } => self.redact_value(raw),
            _ => {}
        }
    }
}
