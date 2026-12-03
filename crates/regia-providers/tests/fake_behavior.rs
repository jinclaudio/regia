//! fake Adapter 的直接行为测试：覆盖契约套件之外的工具/推理/权限/崩溃细节。

use regia_protocol::event::{EventPayload, PermissionDecision, ToolStatus, TurnOutcome};
use regia_protocol::ids::TurnId;
use regia_providers::contract::{DEFAULT_TIMEOUT, collect_turn};
use regia_providers::fake::{FakeAdapter, FakePlan, ScriptStep};
use regia_providers::{Capabilities, Capability, ProviderAdapter, ProviderError, SessionContext};

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

#[tokio::test]
async fn maps_tool_reasoning_usage_and_native_events() {
    let dir = tempdir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::new(vec![
        ScriptStep::Reasoning("think".to_owned()),
        ScriptStep::ToolCall {
            call_id: "c1".to_owned(),
            tool: "Read".to_owned(),
            input: serde_json::json!({"path": "a"}),
        },
        ScriptStep::ToolUpdate {
            call_id: "c1".to_owned(),
            status: ToolStatus::Completed,
            output: Some("content".to_owned()),
        },
        ScriptStep::Usage {
            input_tokens: Some(3),
            output_tokens: Some(7),
            cost_usd: None,
        },
        ScriptStep::Native(serde_json::json!({"type": "weird", "payload": 1})),
        ScriptStep::Text("done".to_owned()),
    ]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "go").await.expect("send");
    let events = collect_turn(&mut session, turn, DEFAULT_TIMEOUT)
        .await
        .expect("collect turn");

    // 会话级事件（原生会话 id 分配）可能排在最前，这里只比较本回合的事件。
    let events: Vec<_> = events.into_iter().filter(|e| e.turn_id == Some(turn)).collect();
    assert!(matches!(events[0].payload(), EventPayload::Reasoning { .. }));
    assert!(matches!(events[1].payload(), EventPayload::ToolCall { .. }));
    assert!(matches!(
        events[2].payload(),
        EventPayload::ToolUpdate {
            status: ToolStatus::Completed,
            ..
        }
    ));
    assert!(matches!(events[3].payload(), EventPayload::Usage { .. }));
    assert!(matches!(events[4].payload(), EventPayload::NativeEvent { .. }));
    assert!(matches!(events.last().unwrap().payload(), EventPayload::TurnEnd { .. }));
}

#[tokio::test]
async fn every_unified_event_keeps_its_native_source() {
    let dir = tempdir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::chunks(["a", "b"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "go").await.expect("send");
    let events = collect_turn(&mut session, turn, DEFAULT_TIMEOUT)
        .await
        .expect("collect turn");
    for event in &events {
        assert!(
            event.native.is_some(),
            "unified event {:?} has no native source",
            event.payload()
        );
    }
}

#[tokio::test]
async fn cancel_is_idempotent_for_the_same_turn_and_session_stays_usable() {
    let dir = tempdir();
    let adapter = FakeAdapter::new()
        .with_step_delay(std::time::Duration::from_millis(20))
        .with_plans([FakePlan::chunks(["1", "2", "3", "4", "5", "6"]), FakePlan::text("next")]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "long").await.expect("send");
    session.cancel_turn(turn).await.expect("cancel turn");
    let events = collect_turn(&mut session, turn, DEFAULT_TIMEOUT)
        .await
        .expect("collect cancelled turn");
    assert!(matches!(
        events.last().unwrap().payload(),
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Cancelled,
            ..
        }
    ));
    // 没有进行中的回合时再次取消返回 NoActiveTurn。
    assert!(matches!(session.cancel().await, Err(ProviderError::NoActiveTurn)));
    let next = TurnId::new();
    session.send(next, "again").await.expect("send after cancel");
    let events = collect_turn(&mut session, next, DEFAULT_TIMEOUT)
        .await
        .expect("collect next turn");
    assert!(matches!(
        events.last().unwrap().payload(),
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Completed,
            ..
        }
    ));
}

#[tokio::test]
async fn permission_denied_still_finishes_the_turn() {
    let dir = tempdir();
    let adapter = FakeAdapter::new().with_plan(
        FakePlan::permission("Write", serde_json::json!({"path": "x"}))
            .with_on_deny(vec![ScriptStep::Text("denied, skipping".to_owned())]),
    );
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "write file").await.expect("send");
    let request_id = {
        let stream = session.subscribe();
        let mut found = None;
        while found.is_none() {
            let event = stream.recv().await.expect("event");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                found = Some(*request_id);
            }
        }
        found.unwrap()
    };
    session
        .respond_permission(request_id, PermissionDecision::Deny)
        .await
        .expect("deny");
    let events = collect_turn(&mut session, turn, DEFAULT_TIMEOUT)
        .await
        .expect("collect turn");
    assert!(events.iter().any(|e| matches!(
        e.payload(),
        EventPayload::PermissionResolved {
            decision: PermissionDecision::Deny,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e.payload(),
        EventPayload::TextDelta { text } if text == "denied, skipping"
    )));
    assert!(matches!(
        events.last().unwrap().payload(),
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Completed,
            ..
        }
    ));
}

#[tokio::test]
async fn steering_capability_queues_input_into_the_running_turn() {
    let dir = tempdir();
    let adapter = FakeAdapter::new()
        .with_capabilities(Capabilities::new([Capability::Cancel, Capability::Steering]))
        .with_step_delay(std::time::Duration::from_millis(30))
        .with_plan(FakePlan::chunks(["a", "b", "c"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "start").await.expect("send");
    match session.send(TurnId::new(), "new turn").await {
        Err(ProviderError::TurnInProgress { .. }) => {}
        other => panic!("send during a turn must return TurnInProgress, got {other:?}"),
    }
    session.steer(turn, "steer").await.expect("steering is accepted");
    let events = collect_turn(&mut session, turn, DEFAULT_TIMEOUT)
        .await
        .expect("collect turn");
    // 输入必须真正被脚本消费：回合输出里出现 steer 的内容。
    assert!(events.iter().any(|e| matches!(
        e.payload(),
        EventPayload::TextDelta { text } if text == "steer"
    )));
}

#[tokio::test]
async fn send_after_crash_reports_provider_unavailable() {
    let dir = tempdir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::crash(0));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "crash").await.expect("send");
    let events = collect_turn(&mut session, turn, DEFAULT_TIMEOUT)
        .await
        .expect("collect crash turn");
    assert!(matches!(
        events.last().unwrap().payload(),
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Failed,
            ..
        }
    ));
    match session.send(TurnId::new(), "again").await {
        Err(ProviderError::Unavailable { .. }) => {}
        other => panic!("expected ProviderError::Unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn resume_requires_native_id_and_respects_capability() {
    let dir = tempdir();
    let with_resume = FakeAdapter::new();
    assert!(with_resume.capabilities().contains(Capability::Resume));
    let err = with_resume
        .resume_session(SessionContext::new(dir.path()))
        .await
        .expect_err("resume without id must fail");
    assert!(matches!(err, ProviderError::Unavailable { .. }));

    // 未知原生会话 id：返回结构化错误，而不是悄悄新建会话。
    match with_resume
        .resume_session(
            SessionContext::new(dir.path()).resume_from(regia_protocol::ids::NativeSessionId("native-42".to_owned())),
        )
        .await
    {
        Err(ProviderError::UnknownSession { native_session_id }) => {
            assert_eq!(native_session_id, "native-42");
        }
        other => panic!("unknown native id must fail with UnknownSession, got {other:?}"),
    }

    // 先跑一轮拿到原生会话 id，再用它恢复同一个会话。
    let mut first = with_resume
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    first.send(turn, "hello").await.expect("send");
    collect_turn(&mut first, turn, DEFAULT_TIMEOUT)
        .await
        .expect("collect first turn");
    let native = first.native_session_id().expect("id assigned after first turn");
    // 独占租约：旧会话还开着时不能并发恢复同一个原生会话。
    match with_resume
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
    {
        Err(ProviderError::SessionBusy { native_session_id }) => assert_eq!(native_session_id, native.0),
        other => panic!("expected SessionBusy while the session is still active, got {other:?}"),
    }
    first.close().await.expect("close first session");
    let resumed = with_resume
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
        .expect("resume with id");
    assert_eq!(resumed.native_session_id(), Some(native));
    assert_eq!(resumed.cwd(), dir.path());

    let without_resume = FakeAdapter::new().with_capabilities(Capabilities::none());
    assert!(matches!(
        without_resume
            .resume_session(
                SessionContext::new(dir.path()).resume_from(regia_protocol::ids::NativeSessionId("x".to_owned()))
            )
            .await,
        Err(ProviderError::Unsupported {
            capability: Capability::Resume
        })
    ));
}

#[tokio::test]
async fn unsupported_errors_map_to_protocol_error_kinds() {
    use regia_protocol::ErrorKind;
    let err = ProviderError::Unsupported {
        capability: Capability::Steering,
    };
    let protocol: regia_protocol::ProtocolError = err.into();
    assert_eq!(protocol.kind, ErrorKind::Unsupported);
    assert_eq!(
        protocol.params.get("capability").and_then(|v| v.as_str()),
        Some("steering")
    );
    assert!(protocol.detail.is_none(), "unsupported errors carry no diagnostic text");

    let already = ProviderError::AlreadyDecided {
        request_id: regia_protocol::ids::PermissionRequestId::new(),
    };
    assert_eq!(already.kind(), ErrorKind::AlreadyDecided);
    let in_progress = ProviderError::TurnInProgress { turn_id: TurnId::new() };
    assert_eq!(in_progress.kind(), ErrorKind::TurnInProgress);
    assert_eq!(ProviderError::NoActiveTurn.kind(), ErrorKind::NoActiveTurn);
}

#[tokio::test]
async fn close_ends_a_running_turn_and_releases_resources() {
    let dir = tempdir();
    let adapter = FakeAdapter::new()
        .with_tail_delay(std::time::Duration::from_millis(50))
        .with_plan(FakePlan::text("slow"));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "long").await.expect("send");

    // 关闭后进行中的回合以 cancelled 收尾，读取端随后结束。
    let mut stream = session.take_stream().expect("stream available once");
    session.close().await.expect("close");
    let mut saw_end = false;
    while let Some(event) = tokio::time::timeout(DEFAULT_TIMEOUT, stream.recv())
        .await
        .expect("timed out waiting for close to end the turn")
    {
        if let EventPayload::TurnEnd { outcome, .. } = event.payload() {
            assert_eq!(*outcome, TurnOutcome::Cancelled);
            saw_end = true;
            break;
        }
    }
    assert!(saw_end, "close must emit a terminal TurnEnd");
}
