//! 统一事件与 Thread/Turn 方法参数的 JSON 快照。
//!
//! 用固定 UUID 与时间戳，保证快照稳定。快照文件在 `tests/snapshots/` 下，
//! 任何线格式变化都会让对应快照失败，需要显式 `cargo insta accept` 或更新文件。

use insta::assert_json_snapshot;
use regia_protocol::event::{Event, EventEnvelope, EventPayload};
use regia_protocol::methods::*;
use regia_protocol::*;
use serde_json::json;
use uuid::Uuid;

fn thread() -> ThreadId {
    ThreadId::from(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001))
}

fn turn() -> TurnId {
    TurnId::from(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0002))
}

fn command() -> CommandId {
    CommandId::from(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0003))
}

fn permission() -> PermissionRequestId {
    PermissionRequestId::from(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0004))
}

const TS: i64 = 1_767_000_000_000;

#[test]
fn cancel_target_round_trips_and_legacy_request_omits_it() {
    let targeted = TurnCancelParams {
        command_id: command(),
        thread_id: thread(),
        expected_turn_id: Some(turn()),
    };
    let value = serde_json::to_value(&targeted).unwrap();
    assert_eq!(value["expected_turn_id"], turn().to_string());
    assert_eq!(serde_json::from_value::<TurnCancelParams>(value).unwrap(), targeted);
    let legacy = json!({"command_id": command(), "thread_id": thread()});
    let decoded: TurnCancelParams = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(decoded.expected_turn_id, None);
    assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);
}

fn payload_snapshots() {
    let cases: Vec<(&str, EventPayload)> = vec![
        ("user_message", EventPayload::UserMessage { text: "hello".into() }),
        ("turn_started", EventPayload::TurnStarted),
        ("text_delta", EventPayload::TextDelta { text: "hi".into() }),
        (
            "reasoning",
            EventPayload::Reasoning {
                text: "thinking".into(),
            },
        ),
        (
            "tool_call",
            EventPayload::ToolCall {
                call_id: "call_1".into(),
                tool: "Read".into(),
                input: json!({"path": "src/lib.rs"}),
            },
        ),
        (
            "tool_update_running",
            EventPayload::ToolUpdate {
                call_id: "call_1".into(),
                status: regia_protocol::event::ToolStatus::Running,
                output: None,
            },
        ),
        (
            "tool_update_completed",
            EventPayload::ToolUpdate {
                call_id: "call_1".into(),
                status: regia_protocol::event::ToolStatus::Completed,
                output: Some("ok".into()),
            },
        ),
        (
            "permission_request",
            EventPayload::PermissionRequest {
                request_id: permission(),
                tool: "Bash".into(),
                input: json!({"command": "ls"}),
            },
        ),
        (
            "permission_resolved",
            EventPayload::PermissionResolved {
                request_id: permission(),
                decision: regia_protocol::event::PermissionDecision::AllowForSession,
            },
        ),
        (
            "file_change",
            EventPayload::FileChange {
                path: "src/lib.rs".into(),
                kind: regia_protocol::event::FileChangeKind::Modify,
            },
        ),
        (
            "usage",
            EventPayload::Usage {
                input_tokens: Some(10),
                output_tokens: Some(20),
                cost_usd: Some(0.0012),
            },
        ),
        (
            "turn_end",
            EventPayload::TurnEnd {
                outcome: regia_protocol::event::TurnOutcome::Completed,
                reason: None,
            },
        ),
        (
            "error",
            EventPayload::Error {
                code: "provider_unavailable".into(),
                detail: Some("diagnostic only".into()),
            },
        ),
        (
            "native_event",
            EventPayload::NativeEvent {
                provider: "claude-code".into(),
                raw: json!({"subtype": "init", "type": "system"}),
            },
        ),
        (
            "native_session_assigned",
            EventPayload::NativeSessionAssigned {
                native_session_id: regia_protocol::ids::NativeSessionId("6f1c2d9e-1f0b-4a3e-9b7a-0d1c2b3a4e5f".into()),
            },
        ),
        (
            "unknown",
            EventPayload::unknown(
                "future_type",
                serde_json::json!({"field": 1, "nested": {"a": [true]}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        ),
    ];

    for (name, payload) in cases {
        if name == "unknown" {
            let mut value = serde_json::to_value(&payload).unwrap();
            value.sort_all_objects();
            assert_json_snapshot!(format!("payload__{name}"), value);
        } else {
            assert_json_snapshot!(format!("payload__{name}"), payload);
        }
        // 往返：快照里的 JSON 必须能读回同一个值。
        let value = serde_json::to_value(&payload).unwrap();
        let back: EventPayload = serde_json::from_value(value).unwrap();
        assert_eq!(back, payload);
    }
}

fn envelope_snapshot() {
    let envelope = EventEnvelope {
        host_seq: 42,
        thread_id: thread(),
        thread_seq: 7,
        turn_id: Some(turn()),
        ts_ms: TS,
        event: Event::from(EventPayload::TextDelta { text: "chunk".into() }),
    };
    assert_json_snapshot!("event_envelope", envelope);

    let with_native = Event {
        payload: EventPayload::TextDelta { text: "x".into() },
        native_ref: Some(3),
        truncated: None,
        original_bytes: None,
        native_type: None,
    };
    assert_json_snapshot!("event_with_native_ref", with_native);
    let mut truncated = Event::from(EventPayload::TextDelta { text: "partial".into() });
    truncated.truncated = Some(true);
    truncated.original_bytes = Some(4096);
    assert_json_snapshot!("event_truncated", truncated);
}

fn method_param_snapshots() {
    assert_json_snapshot!(
        "params__hello",
        HelloParams {
            protocol: ProtocolVersion::CURRENT,
            client_name: "regia-cli".into(),
            client_version: "0.0.1".into(),
        }
    );
    assert_json_snapshot!(
        "result__hello",
        HelloResult {
            protocol: ProtocolVersion::CURRENT,
            daemon_version: "0.0.1".into(),
            host_id: HostId::from(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0005)),
            capabilities: vec!["events.page".into(), "thread.send".into()],
        }
    );
    assert_json_snapshot!(
        "params__thread_create",
        ThreadCreateParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: command(),
            provider: "claude-code".into(),
            cwd: "/home/user/project".into(),
            title: Some("demo".into()),
        }
    );
    assert_json_snapshot!(
        "params__thread_create_minimal",
        ThreadCreateParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: command(),
            provider: "codex".into(),
            cwd: "/tmp".into(),
            title: None,
        }
    );
    assert_json_snapshot!(
        "params__thread_send",
        ThreadSendParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: command(),
            thread_id: thread(),
            text: "run the tests".into(),
        }
    );
    assert_json_snapshot!(
        "result__thread_send",
        ThreadSendResult {
            turn_id: turn(),
            steered: false
        }
    );
    assert_json_snapshot!(
        "params__turn_cancel",
        TurnCancelParams {
            command_id: command(),
            thread_id: thread(),
            expected_turn_id: None,
        }
    );
    assert_json_snapshot!(
        "params__turn_cancel_targeted",
        TurnCancelParams {
            command_id: command(),
            thread_id: thread(),
            expected_turn_id: Some(turn()),
        }
    );
    assert_json_snapshot!(
        "params__permission_respond",
        PermissionRespondParams {
            thread_id: None,
            command_id: command(),
            request_id: permission(),
            decision: regia_protocol::event::PermissionDecision::Deny,
        }
    );
    assert_json_snapshot!(
        "params__events_subscribe",
        EventsSubscribeParams {
            after_host_seq: Some(41)
        }
    );
    assert_json_snapshot!(
        "params__events_subscribe_live_only",
        EventsSubscribeParams { after_host_seq: None }
    );
    assert_json_snapshot!(
        "result__events_subscribe_generation",
        EventsSubscribeResult {
            after_host_seq: 42,
            replayed: 1,
            subscription_id: 7
        }
    );
    assert_json_snapshot!(
        "params__permission_respond_thread",
        PermissionRespondParams {
            command_id: command(),
            thread_id: Some(thread()),
            request_id: permission(),
            decision: regia_protocol::event::PermissionDecision::Deny
        }
    );
    assert_json_snapshot!(
        "params__events_page",
        EventsPageParams {
            thread_id: thread(),
            from_seq: 5000,
            limit: 101,
        }
    );
    assert_json_snapshot!(
        "result__events_page_empty",
        EventsPage {
            events: Vec::new(),
            has_more: false,
        }
    );
    assert_json_snapshot!(
        "thread_info",
        ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id: thread(),
            provider: "claude-code".into(),
            cwd: "/home/user/project".into(),
            title: Some("demo".into()),
            status: ThreadStatus::WaitingPermission,
            active_turn: Some(turn()),
            created_ms: TS,
            last_activity_ms: TS,
            last_thread_seq: 7,
        }
    );
    assert_json_snapshot!(
        "provider_info",
        ProviderInfo {
            permission_modes: Vec::new(),
            models: Vec::new(),
            id: "claude-code".into(),
            available: true,
            version: Some("2.1.335".into()),
            capabilities: vec!["resume".into(), "permissions".into()],
            unavailable_reason: None,
        }
    );
    assert_json_snapshot!(
        "daemon_status",
        DaemonStatus {
            host_id: HostId::from(Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0005)),
            daemon_version: "0.0.1".into(),
            pid: 4242,
            started_ms: TS,
            last_host_seq: 42,
            running_threads: 1,
            active_subscriptions: 0,
        }
    );
    assert_json_snapshot!(
        "notification__lagged",
        LaggedParams {
            missed: 128,
            subscription_id: 7
        }
    );
}

#[test]
fn event_payloads_match_snapshots() {
    payload_snapshots();
}

#[test]
fn event_envelopes_match_snapshots() {
    envelope_snapshot();
}

#[test]
fn method_params_match_snapshots() {
    method_param_snapshots();
}

/// 协议中不得出现面向用户的自然语言文案：错误结构只有 `kind`、`params`、`detail` 三类字段。
#[test]
fn error_shape_is_machine_readable() {
    let err = ProtocolError::new(ErrorKind::InvalidParams).param("field", "text");
    assert_json_snapshot!("protocol_error", err);
    let value = serde_json::to_value(&err).unwrap();
    let obj = value.as_object().unwrap();
    let mut keys: Vec<&String> = obj.keys().collect();
    keys.sort();
    assert_eq!(keys, ["kind", "params"]);
}
