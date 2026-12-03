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
