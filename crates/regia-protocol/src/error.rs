use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 稳定的机器可读错误码。客户端据此本地化；新增变体只能追加。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    ProtocolIncompatible,
    HandshakeRequired,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    NotFound,
    WorkspaceNotFound,
    ProviderUnavailable,
    Unsupported,
    TurnInProgress,
    NoActiveTurn,
    AlreadyDecided,
    /// 同一个 `command_id` 已被用于另一个方法。
    CommandIdConflict,
    /// steering 的目标回合与当前回合不一致。
    TurnMismatch,
    /// 想追加输入的回合已不在运行（已结束或从未开始）。
    TurnNotRunning,
    /// 目标原生会话已被另一个活跃会话独占。
    SessionBusy,
    Lagged,
    ShuttingDown,
    Internal,
    /// 未来版本新增、本端不认识的错误码。
    #[serde(other)]
    Unknown,
}

impl ErrorKind {
    /// JSON-RPC `error.code`。语义以 `kind` 为准，code 只做粗分类。
    pub fn rpc_code(self) -> i64 {
        match self {
            ErrorKind::InvalidRequest => -32600,
            ErrorKind::MethodNotFound => -32601,
            ErrorKind::InvalidParams => -32602,
            ErrorKind::Internal => -32603,
            _ => -32000,
        }
    }
}

/// 放在 JSON-RPC `error.data` 中的结构化错误。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{kind:?}")]
pub struct ProtocolError {
    pub kind: ErrorKind,
    /// 未知错误码的原始字符串，已知错误码为 None。
    pub raw_kind: Option<Box<str>>,
    pub params: Map<String, Value>,
    /// 仅供诊断的英文信息；客户端不得依赖其内容。
    pub detail: Option<String>,
}

impl Serialize for ProtocolError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct(
            "ProtocolError",
            1 + usize::from(!self.params.is_empty()) + usize::from(self.detail.is_some()),
        )?;
        match (&self.kind, &self.raw_kind) {
            (ErrorKind::Unknown, Some(raw)) => state.serialize_field("kind", raw)?,
            _ => state.serialize_field("kind", &self.kind)?,
        }
        if !self.params.is_empty() {
            state.serialize_field("params", &self.params)?;
        }
        if let Some(detail) = &self.detail {
            state.serialize_field("detail", detail)?;
        }
        state.end()
    }
}

impl<'de> Deserialize<'de> for ProtocolError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireError {
            kind: String,
            #[serde(default)]
            params: Map<String, Value>,
            #[serde(default)]
            detail: Option<String>,
        }
        let wire = WireError::deserialize(deserializer)?;
        let kind: ErrorKind =
            serde::Deserialize::deserialize(serde::de::value::StrDeserializer::<D::Error>::new(&wire.kind))?;
        Ok(Self {
            kind,
            raw_kind: (kind == ErrorKind::Unknown && wire.kind != "unknown").then(|| wire.kind.into_boxed_str()),
            params: wire.params,
            detail: wire.detail,
        })
    }
}

impl ProtocolError {
    pub fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            raw_kind: None,
            params: Map::new(),
            detail: None,
        }
    }

    pub fn param(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.params.insert(key.to_owned(), value.into());
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn not_found(resource: &str, id: impl ToString) -> Self {
        Self::new(ErrorKind::NotFound)
            .param("resource", resource)
            .param("id", id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_kind_round_trips_without_changing_wire_fields() {
        for (wire, expected, raw) in [
            (json!({"kind":"not_found"}), ErrorKind::NotFound, None),
            (
                json!({"kind":"future_error","params":{"id":42},"detail":"diagnostic"}),
                ErrorKind::Unknown,
                Some("future_error"),
            ),
            (json!({"kind":"unknown"}), ErrorKind::Unknown, None),
        ] {
            let error: ProtocolError = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(error.kind, expected);
            assert_eq!(error.raw_kind.as_deref(), raw);
            assert_eq!(serde_json::to_value(error).unwrap(), wire);
        }
        assert_eq!(
            serde_json::to_value(ProtocolError::new(ErrorKind::InvalidParams)).unwrap(),
            json!({"kind":"invalid_params"})
        );
        let unknown = ProtocolError::new(ErrorKind::Unknown);
        assert_eq!(
            serde_json::from_value::<ProtocolError>(serde_json::to_value(&unknown).unwrap()).unwrap(),
            unknown
        );
        assert!(serde_json::from_value::<ProtocolError>(json!({"kind": 42})).is_err());
    }
}
