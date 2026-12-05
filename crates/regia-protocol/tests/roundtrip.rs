use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
use regia_protocol::rpc::{Message, Request, RequestId, Response, parse_line, to_line};
use regia_protocol::*;
use serde_json::json;

#[test]
fn error_kind_is_snake_case_and_tolerates_unknown() {
    assert_eq!(
        serde_json::to_value(ErrorKind::TurnInProgress).unwrap(),
        json!("turn_in_progress")
    );
    let k: ErrorKind = serde_json::from_value(json!("something_from_the_future")).unwrap();
    assert_eq!(k, ErrorKind::Unknown);
    // 新增的错误码也在线格式里稳定出现。
    assert_eq!(
        serde_json::to_value(ErrorKind::SessionBusy).unwrap(),
        json!("session_busy")
    );
    assert_eq!(
        serde_json::to_value(ErrorKind::TurnNotRunning).unwrap(),
        json!("turn_not_running")
    );
}

#[test]
fn error_response_carries_structured_data() {
    let tid = ThreadId::new();
    let resp = Response::err(RequestId::Num(7), ProtocolError::not_found("thread", tid));
    let line = to_line(&resp).unwrap();
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["error"]["message"], "not_found");
    assert_eq!(v["error"]["data"]["kind"], "not_found");
    assert_eq!(v["error"]["data"]["params"]["resource"], "thread");
    assert_eq!(v["error"]["data"]["params"]["id"], tid.to_string());
}

#[test]
fn messages_roundtrip_through_a_line() {
    let req = Request::new(
        RequestId::Num(1),
        methods::HELLO,
        methods::HelloParams {
            protocol: ProtocolVersion::CURRENT,
            client_name: "test".into(),
            client_version: "0".into(),
        },
    )
    .unwrap();
    let line = to_line(&req).unwrap();
    assert!(!line.contains('\n'));
    match parse_line(&line).unwrap() {
        Message::Request(r) => assert_eq!(r, req),
        other => panic!("expected request, got {other:?}"),
    }
}

#[test]
fn event_payload_is_tagged() {
    let ev: Event = EventPayload::TurnEnd {
        outcome: TurnOutcome::Cancelled,
        reason: None,
    }
    .into();
    assert_eq!(
        serde_json::to_value(&ev).unwrap(),
        json!({"type": "turn_end", "outcome": "cancelled"})
    );
    let p: EventPayload = serde_json::from_value(json!({
        "type": "permission_resolved",
        "request_id": PermissionRequestId::new(),
        "decision": "allow_for_session"
    }))
    .unwrap();
    assert!(matches!(
        p,
        EventPayload::PermissionResolved {
            decision: PermissionDecision::AllowForSession,
            ..
        }
    ));
}

#[test]
fn version_compatibility_is_by_major() {
    let a = ProtocolVersion { major: 0, minor: 1 };
    assert!(a.is_compatible_with(ProtocolVersion { major: 0, minor: 9 }));
    assert!(!a.is_compatible_with(ProtocolVersion { major: 1, minor: 1 }));
}

/// 会话级事件：`turn_id` 缺失（省略字段），而不是显式 `null`；文档与序列化一致。
#[test]
fn session_level_envelope_omits_turn_id() {
    let envelope = regia_protocol::event::EventEnvelope {
        host_seq: 1,
        thread_id: ThreadId::from(uuid::Uuid::from_u128(1)),
        thread_seq: 1,
        turn_id: None,
        ts_ms: 0,
        event: regia_protocol::event::Event::from(regia_protocol::event::EventPayload::NativeSessionAssigned {
            native_session_id: regia_protocol::ids::NativeSessionId("native-1".to_owned()),
        }),
    };
    let value = serde_json::to_value(&envelope).unwrap();
    assert!(
        value.get("turn_id").is_none(),
        "session-level envelopes must omit turn_id, got {value}"
    );
    // 文档：会话级事件不得写成 turn_id: null。
    let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/protocol.md"))
        .unwrap();
    assert!(
        !text.contains("turn_id` 为 `null`"),
        "protocol.md must describe omission, not an explicit null turn_id"
    );
    assert!(
        text.contains("turn_id` 字段（不是输出 `null`）"),
        "protocol.md must document that session-level events omit turn_id"
    );
}

#[test]
fn permission_mode_roundtrips_and_legacy_requests_omit_it() {
    let input = methods::ThreadSendParams {
        command_id: CommandId::new(),
        thread_id: ThreadId::new(),
        text: "hello".into(),
        model: None,
        effort: None,
        permission_mode: Some("read-only".into()),
    };
    let mut wire = serde_json::to_value(&input).unwrap();
    assert_eq!(wire["permission_mode"], "read-only");
    assert_eq!(
        serde_json::from_value::<methods::ThreadSendParams>(wire.clone()).unwrap(),
        input
    );
    wire.as_object_mut().unwrap().remove("permission_mode");
    assert!(
        serde_json::from_value::<methods::ThreadSendParams>(wire)
            .unwrap()
            .permission_mode
            .is_none()
    );
}

#[test]
fn thread_metadata_roundtrip_preserves_command_and_update() {
    let command = regia_protocol::methods::ThreadRenameParams {
        command_id: regia_protocol::CommandId::new(),
        thread_id: regia_protocol::ThreadId::new(),
        title: "A title".into(),
    };
    assert_eq!(
        serde_json::from_value::<regia_protocol::methods::ThreadRenameParams>(serde_json::to_value(&command).unwrap())
            .unwrap(),
        command
    );
    let event = regia_protocol::EventPayload::ThreadUpdated {
        title: Some("A title".into()),
        archived: true,
    };
    assert_eq!(
        serde_json::from_value::<regia_protocol::EventPayload>(serde_json::to_value(&event).unwrap()).unwrap(),
        event
    );
    assert!(
        !serde_json::from_str::<regia_protocol::methods::ThreadListParams>("{}")
            .unwrap()
            .include_archived
    );
}
