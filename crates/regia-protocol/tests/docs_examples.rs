//! 校验 `docs/protocol.md` 中每个 `json` 代码块都能被协议类型反序列化。
//!
//! 文档就是线格式的契约：示例一旦与类型漂移，这里就会失败。

use regia_protocol::event::{EventEnvelope, EventPayload};
use regia_protocol::methods::*;
use regia_protocol::rpc::JSONRPC;
use regia_protocol::rpc::{Message, RequestId, Response};
use regia_protocol::{ErrorKind, ProtocolError};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

const DOC_PATH: &str = "../../docs/protocol.md";

fn doc_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(DOC_PATH)
}

/// 按出现顺序返回 `(起始行号, 内容)` 的 json 代码块。
fn json_blocks() -> Vec<(usize, String)> {
    let text = std::fs::read_to_string(doc_path()).expect("docs/protocol.md must exist");
    let mut blocks = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        match &mut current {
            None => {
                if line.trim() == "```json" {
                    current = Some((line_no, String::new()));
                }
            }
            Some((_, body)) => {
                if line.trim() == "```" {
                    blocks.push(current.take().expect("checked above"));
                } else {
                    body.push_str(line);
                    body.push('\n');
                }
            }
        }
    }
    assert!(current.is_none(), "unterminated json code block in protocol.md");
    assert!(!blocks.is_empty(), "protocol.md must contain json examples");
    blocks
}

fn decode<T: DeserializeOwned>(what: &str, value: &Value) -> T {
    serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("cannot decode {what}: {e}\nvalue: {value}"))
}

/// 请求中携带 `command_id` 的方法：这些方法的示例必须各用不同的 id。
fn command_id_of(method: &str, params: &Value) -> Option<String> {
    matches!(method, THREAD_CREATE | THREAD_SEND | TURN_CANCEL | PERMISSION_RESPOND)
        .then(|| params["command_id"].as_str().map(str::to_owned))
        .flatten()
}

fn decode_request_params(method: &str, params: &Value) {
    if params.is_null() {
        assert!(
            matches!(method, THREAD_LIST | PROVIDER_LIST | DAEMON_STATUS | DAEMON_SHUTDOWN),
            "{method} must carry params in docs"
        );
        return;
    }
    match method {
        HELLO => _ = decode::<HelloParams>("HelloParams", params),
        THREAD_CREATE => _ = decode::<ThreadCreateParams>("ThreadCreateParams", params),
        THREAD_GET => _ = decode::<ThreadRef>("ThreadRef", params),
        THREAD_SEND => _ = decode::<ThreadSendParams>("ThreadSendParams", params),
        TURN_CANCEL => _ = decode::<TurnCancelParams>("TurnCancelParams", params),
        PERMISSION_RESPOND => _ = decode::<PermissionRespondParams>("PermissionRespondParams", params),
        EVENTS_SUBSCRIBE => _ = decode::<EventsSubscribeParams>("EventsSubscribeParams", params),
        EVENTS_UNSUBSCRIBE => _ = decode::<EventsUnsubscribeParams>("EventsUnsubscribeParams", params),
        EVENTS_PAGE => _ = decode::<EventsPageParams>("EventsPageParams", params),
        THREAD_LIST | PROVIDER_LIST | DAEMON_STATUS | DAEMON_SHUTDOWN => {
            panic!("{method} must not carry params in docs");
        }
        other => panic!("docs use method {other} which is not declared in methods.rs"),
    }
}

fn decode_result(method: &str, result: &Value) {
    match method {
        HELLO => _ = decode::<HelloResult>("HelloResult", result),
        THREAD_CREATE => _ = decode::<ThreadCreateResult>("ThreadCreateResult", result),
        THREAD_LIST => _ = decode::<ThreadListResult>("ThreadListResult", result),
        THREAD_GET => _ = decode::<ThreadInfo>("ThreadInfo", result),
        THREAD_SEND => _ = decode::<ThreadSendResult>("ThreadSendResult", result),
        TURN_CANCEL => _ = decode::<TurnCancelResult>("TurnCancelResult", result),
        PERMISSION_RESPOND => _ = decode::<PermissionRespondResult>("PermissionRespondResult", result),
        EVENTS_SUBSCRIBE => _ = decode::<EventsSubscribeResult>("EventsSubscribeResult", result),
        EVENTS_PAGE => _ = decode::<EventsPage>("EventsPage", result),
        PROVIDER_LIST => _ = decode::<ProviderListResult>("ProviderListResult", result),
        DAEMON_STATUS => _ = decode::<DaemonStatus>("DaemonStatus", result),
        DAEMON_SHUTDOWN => assert_eq!(result, &serde_json::json!({}), "daemon.shutdown result must be empty"),
        other => panic!("docs show a result for undeclared method {other}"),
    }
}

fn decode_notification_params(method: &str, params: &Value) {
    match method {
        NOTIFY_EVENT => _ = decode::<EventEnvelope>("EventEnvelope", params),
        NOTIFY_LAGGED => _ = decode::<LaggedParams>("LaggedParams", params),
        other => panic!("docs use notification {other} which is not declared in methods.rs"),
    }
}

#[test]
fn every_documented_json_example_deserializes() {
    let blocks = json_blocks();
    // 请求 id → 方法名，用于把响应绑定到正确的结果类型。
    let mut request_methods: HashMap<RequestId, String> = HashMap::new();

    // command_id 在同一文档内全局唯一：副作用命令的示例顺序执行时不会互相污染。
    let mut command_ids: HashMap<String, String> = HashMap::new();

    for (line_no, block) in &blocks {
        assert!(!block.trim().is_empty(), "empty json block at line {line_no}");
        let value: Value = serde_json::from_str(block)
            .unwrap_or_else(|e| panic!("invalid JSON at protocol.md line {line_no}: {e}\n{block}"));
        let message: Message = serde_json::from_value(value.clone())
            .unwrap_or_else(|e| panic!("not a JSON-RPC message at protocol.md line {line_no}: {e}\n{block}"));

        match message {
            Message::Request(req) => {
                assert_eq!(req.jsonrpc, JSONRPC, "line {line_no}");
                decode_request_params(&req.method, &req.params);
                if let Some(command_id) = command_id_of(&req.method, &req.params)
                    && let Some(previous) = command_ids.insert(command_id.clone(), req.method.clone())
                {
                    assert_eq!(
                        previous, req.method,
                        "command_id {command_id} is reused by {previous} and {} at line {line_no}",
                        req.method
                    );
                }
                request_methods.insert(req.id, req.method);
            }
            Message::Notification(note) => {
                assert_eq!(note.jsonrpc, JSONRPC, "line {line_no}");
                decode_notification_params(&note.method, &note.params);
            }
            Message::Response(Response {
                jsonrpc,
                id,
                result,
                error,
            }) => {
                assert_eq!(jsonrpc, JSONRPC, "response at line {line_no} must be JSON-RPC 2.0");
                // 响应必须与文档中的某个请求关联。
                let method = request_methods
                    .get(&id)
                    .unwrap_or_else(|| panic!("response at line {line_no} has no matching request"))
                    .clone();
                // result 与 error 恰好有一个。
                match (result, error) {
                    (Some(result), None) => decode_result(&method, &result),
                    (None, Some(err)) => {
                        // `message` 固定为 `error.data.kind` 的线格式字符串，且 code 与 kind 一致。
                        let kind_value = serde_json::to_value(err.data.kind).unwrap();
                        assert_eq!(Value::String(err.message.clone()), kind_value, "line {line_no}");
                        assert_eq!(err.code, err.data.kind.rpc_code(), "line {line_no}");
                        let _: ProtocolError = err.data;
                    }
                    (Some(_), Some(_)) => panic!("response at line {line_no} has both result and error"),
                    (None, None) => panic!("response at line {line_no} has neither result nor error"),
                }
            }
        }
    }
}

/// 分页示例的返回范围必须与请求起点一致：首个 thread_seq 等于 `from_seq`，
/// 且不超过 `limit` 条。
#[test]
fn documented_paging_examples_match_their_request() {
    let blocks = json_blocks();
    let mut requests: HashMap<RequestId, EventsPageParams> = HashMap::new();
    let mut checked = 0usize;

    for (line_no, block) in &blocks {
        let message: Message = serde_json::from_str(block).expect("json block");
        match message {
            Message::Request(req) if req.method == EVENTS_PAGE => {
                let params: EventsPageParams = decode("EventsPageParams", &req.params);
                requests.insert(req.id, params);
            }
            Message::Response(Response {
                id,
                result: Some(result),
                error: None,
                ..
            }) => {
                let Some(params) = requests.get(&id) else {
                    continue;
                };
                let page: EventsPage = decode("EventsPage", &result);
                assert!(
                    page.events.len() <= params.limit as usize,
                    "line {line_no}: returned {} events for limit {}",
                    page.events.len(),
                    params.limit
                );
                if let Some(first) = page.events.first() {
                    assert_eq!(
                        first.thread_seq, params.from_seq,
                        "line {line_no}: first event must start at the requested from_seq"
                    );
                    assert!(
                        page.events.windows(2).all(|w| w[0].thread_seq + 1 == w[1].thread_seq),
                        "line {line_no}: page must be a contiguous thread_seq window"
                    );
                    assert_eq!(first.thread_id, params.thread_id);
                }
                checked += 1;
            }
            _ => {}
        }
    }
    assert!(checked > 0, "docs must contain a matched events.page example");
}

/// 文档必须说明未知事件类型的兼容规则，并且解码器实际保留原始类型与负载。
#[test]
fn unknown_event_types_are_forward_compatible() {
    let text = std::fs::read_to_string(doc_path()).unwrap();
    assert!(
        text.contains("不认识的 `event.type`"),
        "protocol.md must document unknown event type handling"
    );

    let future = serde_json::json!({
        "host_seq": 99,
        "thread_id": "01930000-0000-7000-8000-000000000001",
        "thread_seq": 12,
        "ts_ms": 1_767_000_000_000i64,
        "event": {"type": "from_minor_two", "payload": {"nested": [1, 2, 3]}, "flag": true}
    });
    let envelope: EventEnvelope = decode("forward-compatible EventEnvelope", &future);
    assert_eq!(envelope.host_seq, 99);
    match &envelope.event.payload {
        EventPayload::Unknown { type_name, raw } => {
            assert_eq!(type_name, "from_minor_two");
            assert_eq!(raw["flag"], Value::Bool(true));
            assert_eq!(raw["payload"]["nested"], serde_json::json!([1, 2, 3]));
        }
        other => panic!("unknown type must decode as Unknown, got {other:?}"),
    }
    assert_eq!(envelope.event.payload.kind(), "from_minor_two");
    // 重新编码保留原始类型与整段 JSON。
    assert_eq!(serde_json::to_value(&envelope.event.payload).unwrap(), future["event"]);
}

/// 已知事件类型的畸形负载必须报错，不能被静默降级成未知事件。
#[test]
fn malformed_known_events_are_rejected() {
    for bad in [
        r#"{"type":"turn_end","outcome":"bogus"}"#,
        r#"{"type":"text_delta"}"#,
        r#"{"type":"text_delta","text":5}"#,
        r#"{"type":"tool_update","call_id":"c"}"#,
        r#"{"type":5}"#,
        r#"{"text":"no type"}"#,
    ] {
        assert!(
            serde_json::from_str::<EventEnvelope>(&format!(
                r#"{{"host_seq":1,"thread_id":"01930000-0000-7000-8000-000000000001","thread_seq":1,"ts_ms":1,"event":{bad}}}"#
            ))
            .is_err(),
            "malformed known event must fail to decode: {bad}"
        );
    }
    // 未知类型即使形状陌生也能解析。
    let ok = r#"{"host_seq":1,"thread_id":"01930000-0000-7000-8000-000000000001","thread_seq":1,"ts_ms":1,"event":{"type":"future","anything":[1]}}"#;
    assert!(serde_json::from_str::<EventEnvelope>(ok).is_ok());
}

#[test]
fn documented_error_kinds_are_known() {
    let text = std::fs::read_to_string(doc_path()).unwrap();
    let table_start = text.find("## 错误码").expect("protocol.md must document error codes");
    let rest = &text[table_start + "## 错误码".len()..];
    let section_end = rest.find("\n## ").unwrap_or(rest.len());
    let section = &rest[..section_end];

    let mut documented = Vec::new();
    for line in section.lines() {
        let Some(rest) = line.strip_prefix("| `") else {
            continue;
        };
        let Some(end) = rest.find('`') else { continue };
        documented.push(&rest[..end]);
    }
    assert!(documented.len() >= 10, "error table looks truncated: {documented:?}");
    for kind in documented {
        let parsed: ErrorKind = serde_json::from_value(Value::String(kind.to_owned()))
            .unwrap_or_else(|e| panic!("{kind} is not a valid ErrorKind: {e}"));
        assert_ne!(
            parsed,
            ErrorKind::Unknown,
            "documented error kind {kind} does not exist"
        );
    }
}

#[test]
fn documented_methods_exist_in_method_table() {
    let text = std::fs::read_to_string(doc_path()).unwrap();
    for name in [
        HELLO,
        THREAD_CREATE,
        THREAD_LIST,
        THREAD_GET,
        THREAD_SEND,
        TURN_CANCEL,
        PERMISSION_RESPOND,
        EVENTS_SUBSCRIBE,
        EVENTS_PAGE,
        PROVIDER_LIST,
        DAEMON_STATUS,
        DAEMON_SHUTDOWN,
    ] {
        assert!(
            text.contains(&format!("`{name}`")),
            "method {name} is missing from protocol.md"
        );
    }
}
