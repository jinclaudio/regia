//! JSON-RPC 2.0 信封。

use crate::error::ProtocolError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const JSONRPC: &str = "2.0";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Num(i64),
    Str(String),
}

/// 一行上可能出现的任意消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Message {
    Request(Request),
    Response(Response),
    Notification(Notification),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: RequestId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: RequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    /// JSON-RPC 要求的 message 字段，固定为错误码字符串。
    pub message: String,
    pub data: ProtocolError,
}

impl Request {
    pub fn new(id: RequestId, method: &str, params: impl Serialize) -> serde_json::Result<Self> {
        Ok(Self {
            jsonrpc: JSONRPC.into(),
            id,
            method: method.into(),
            params: serde_json::to_value(params)?,
        })
    }
}

impl Notification {
    pub fn new(method: &str, params: impl Serialize) -> serde_json::Result<Self> {
        Ok(Self {
            jsonrpc: JSONRPC.into(),
            method: method.into(),
            params: serde_json::to_value(params)?,
        })
    }
}

impl Response {
    pub fn ok(id: RequestId, result: impl Serialize) -> serde_json::Result<Self> {
        Ok(Self {
            jsonrpc: JSONRPC.into(),
            id,
            result: Some(serde_json::to_value(result)?),
            error: None,
        })
    }

    pub fn err(id: RequestId, error: ProtocolError) -> Self {
        let message = serde_json::to_value(&error)
            .ok()
            .and_then(|v| v.get("kind").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        Self {
            jsonrpc: JSONRPC.into(),
            id,
            result: None,
            error: Some(RpcError {
                code: error.kind.rpc_code(),
                message,
                data: error,
            }),
        }
    }
}

/// 把一行 JSON 解析为消息。
pub fn parse_line(line: &str) -> serde_json::Result<Message> {
    serde_json::from_str(line)
}

/// 序列化为一行（不含换行符）。
pub fn to_line(msg: &impl Serialize) -> serde_json::Result<String> {
    serde_json::to_string(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn response_error_preserves_unknown_kind_in_message_and_data() {
        let error: ProtocolError = serde_json::from_value(json!({"kind": "future_error"})).unwrap();
        let response = Response::err(RequestId::Num(7), error);
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["error"]["message"], "future_error");
        assert_eq!(value["error"]["data"]["kind"], "future_error");
        assert_eq!(serde_json::from_value::<Response>(value).unwrap(), response);
    }
}
