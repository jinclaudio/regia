//! 评审要求的关键语义测试：回合归属、关闭语义、审批、恢复、steering、流式时序。
//!
//! 所有等待都走 `tokio::time::timeout`，避免契约/并发相关的回归把测试挂死。

use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
use regia_protocol::ids::{PermissionRequestId, TurnId};
use regia_providers::contract::{collect_turn, collect_turn_stream};
use regia_providers::fake::{FakeAdapter, FakePlan, ScriptStep};
use regia_providers::{Capabilities, Capability, ProviderAdapter, ProviderError, SessionContext};
use std::collections::HashSet;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

/// A 回合结束的瞬间立刻发送 B：事件必须按回合正确归属且顺序正确。
#[tokio::test]
async fn back_to_back_turns_keep_their_events_separate() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plans([
        FakePlan::chunks(["a1", "a2", "a3"]),
        FakePlan::chunks(["b1", "b2", "b3"]),
    ]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let mut stream = session.take_stream().expect("stream");

    let a = TurnId::new();
    session.send(a, "A").await.expect("send A");
    // 一旦看到 A 的 TurnEnd，立刻开始 B（与 A 的终止事件同一时刻）。
    let mut a_events = Vec::new();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out waiting for A")
            .expect("stream closed early");
        let is_end = matches!(event.payload(), EventPayload::TurnEnd { .. });
        a_events.push(event);
        if is_end {
            break;
        }
    }
    let b = TurnId::new();
    session.send(b, "B").await.expect("send B immediately after A ends");

    let mut b_events = Vec::new();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out waiting for B")
            .expect("stream closed early");
        let is_end = matches!(event.payload(), EventPayload::TurnEnd { .. });
        b_events.push(event);
        if is_end {
            break;
        }
    }

    // A 的事件里不得夹带 B 的事件，反之亦然。
    for event in &a_events {
        assert!(
            event.turn_id == Some(a) || event.turn_id.is_none(),
            "A collection contained an event for {:?}",
            event.turn_id
        );
    }
    for event in &b_events {
        assert!(
            event.turn_id == Some(b) || event.turn_id.is_none(),
            "B collection contained an event for {:?}",
            event.turn_id
        );
    }
    // 每回合恰好一个终止事件，且分别属于自己。
    let a_ends = a_events
        .iter()
        .filter(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }))
        .count();
    let b_ends = b_events
        .iter()
        .filter(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }))
        .count();
    assert_eq!((a_ends, b_ends), (1, 1), "each turn must end exactly once");
    assert_eq!(
        a_events.last().expect("A end").turn_id,
        Some(a),
        "A must end with A's own TurnEnd"
    );
    assert_eq!(
        b_events.last().expect("B end").turn_id,
        Some(b),
        "B must end with B's own TurnEnd"
    );
    // 输出内容也证明没有串味。
    let a_text: String = a_events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let b_text: String = b_events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(a_text, "a1a2a3");
    assert_eq!(b_text, "b1b2b3");
}

/// `close()` 必须先发出终止事件，再结束事件流；之后 `recv()` 立即返回 `None`。
#[tokio::test]
async fn close_emits_terminal_event_then_ends_the_stream() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_step_delay(Duration::from_millis(20))
        .with_plan(FakePlan::chunks(["x", "y", "z", "w"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "long").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    session.close().await.expect("close");

    let mut ends = 0;
    loop {
        let next = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("close must not hang the reader");
        let Some(event) = next else {
            break;
        };
        if let EventPayload::TurnEnd { outcome, .. } = event.payload() {
            assert_eq!(*outcome, TurnOutcome::Cancelled);
            ends += 1;
        }
    }
    assert_eq!(ends, 1, "close must emit exactly one terminal TurnEnd");
    // 流真的结束了：再次 recv 立刻返回 None。
    assert!(
        tokio::time::timeout(Duration::from_millis(100), stream.recv())
            .await
            .expect("recv after close must return immediately")
            .is_none()
    );
}

/// 后台任务在等审批时，接收端被丢弃必须让它感知并退出（不能永久挂起）。
#[tokio::test]
async fn dropping_the_reader_unblocks_a_task_waiting_for_approval() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"})));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    session.send(TurnId::new(), "needs approval").await.expect("send");
    {
        let mut stream = session.take_stream().expect("stream");
        // 等到审批请求真的发出来。
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("timed out waiting for the approval request")
                .expect("stream closed early");
            if matches!(event.payload(), EventPayload::PermissionRequest { .. }) {
                break;
            }
        }
        // 直接丢弃接收端：后台任务不应再等下去。
    }
    // 关闭必须立刻完成（后台任务已被唤醒），而不是超时。
    tokio::time::timeout(WAIT, session.close())
        .await
        .expect("close hung: background task did not notice the dropped reader")
        .expect("close");
}

/// `AllowForSession` 必须原样回传给 Agent，不得降级为 `Allow`。
#[tokio::test]
async fn allow_for_session_is_delivered_verbatim() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plan(
        FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"}))
            .with_on_allow(vec![ScriptStep::Text("allowed".to_owned())]),
    );
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "approve").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    let request_id = loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
            break *request_id;
        }
    };
    session
        .respond_permission(request_id, PermissionDecision::AllowForSession)
        .await
        .expect("allow for session");
    let events = collect_turn_stream(&mut stream, turn, WAIT)
        .await
        .expect("collect turn");
    let decided: Vec<_> = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::PermissionResolved { decision, .. } => Some(*decision),
            _ => None,
        })
        .collect();
    assert_eq!(
        decided,
        vec![PermissionDecision::AllowForSession],
        "AllowForSession must reach the agent unchanged (no downgrade to Allow)"
    );
}

/// 每次审批请求都有全局唯一 id，即使同一个脚本在多个会话里复用。
#[tokio::test]
async fn permission_request_ids_are_globally_unique_across_sessions() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plans([
        FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"})),
        FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"})),
    ]);
    let mut seen = HashSet::new();
    for _ in 0..2 {
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start session");
        let turn = TurnId::new();
        session.send(turn, "ask").await.expect("send");
        let mut stream = session.take_stream().expect("stream");
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("timed out")
                .expect("stream closed");
            match event.payload() {
                EventPayload::PermissionRequest { request_id, .. } => {
                    assert!(
                        seen.insert(*request_id),
                        "duplicate permission request id {request_id:?}"
                    );
                    session
                        .respond_permission(*request_id, PermissionDecision::Deny)
                        .await
                        .expect("deny");
                    break;
                }
                EventPayload::TurnEnd { .. } => panic!("turn ended before the request"),
                _ => {}
            }
        }
        session.close().await.expect("close");
    }
}

/// 回合终止后审批请求立刻失效，回应返回结构化错误。
#[tokio::test]
async fn pending_approval_expires_when_the_turn_ends() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"})));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "ask").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    let request_id = loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
            break *request_id;
        }
    };
    // 取消回合，请求随之失效。
    session.cancel().await.expect("cancel");
    let events = collect_turn_stream(&mut stream, turn, WAIT).await.expect("collect");
    assert!(matches!(
        events.last().expect("end").payload(),
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Cancelled,
            ..
        }
    ));
    match session.respond_permission(request_id, PermissionDecision::Allow).await {
        Err(ProviderError::AlreadyDecided { request_id: id }) if id == request_id => {}
        other => panic!("expected AlreadyDecided after turn end, got {other:?}"),
    }
    assert_eq!(
        ProviderError::AlreadyDecided { request_id }.kind(),
        regia_protocol::ErrorKind::AlreadyDecided
    );
}

/// 未知原生会话 id 恢复必须返回结构化错误；同一 id 恢复后继续后续脚本。
#[tokio::test]
async fn resume_continues_the_script_from_the_saved_progress() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plans([
        FakePlan::text("first"),
        FakePlan::text("second"),
        FakePlan::text("third"),
    ]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "one").await.expect("send");
    collect_turn(&mut session, turn, WAIT).await.expect("first turn");
    let native = session.native_session_id().expect("id after first turn");
    session.close().await.expect("close");

    let mut resumed = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
        .expect("resume");
    assert_eq!(resumed.native_session_id(), Some(native));
    let turn = TurnId::new();
    resumed.send(turn, "two").await.expect("send after resume");
    let events = collect_turn(&mut resumed, turn, WAIT).await.expect("turn");
    let text: String = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text, "second",
        "resumed session must continue the script, not restart it"
    );
}

/// 恢复时原生会话 id 缺失/未知都是结构化错误，绝不退化成新建会话。
#[tokio::test]
async fn resume_errors_are_structured() {
    let dir = dir();
    let adapter = FakeAdapter::new();
    let missing = adapter
        .resume_session(SessionContext::new(dir.path()))
        .await
        .expect_err("missing id");
    assert_eq!(missing.kind(), regia_protocol::ErrorKind::ProviderUnavailable);

    let unknown = adapter
        .resume_session(
            SessionContext::new(dir.path()).resume_from(regia_protocol::ids::NativeSessionId("nope".to_owned())),
        )
        .await
        .expect_err("unknown id");
    assert_eq!(unknown.kind(), regia_protocol::ErrorKind::NotFound);
    let protocol: regia_protocol::ProtocolError = unknown.into();
    assert_eq!(
        protocol.params.get("resource").and_then(|v| v.as_str()),
        Some("native_session")
    );
    assert_eq!(protocol.params.get("id").and_then(|v| v.as_str()), Some("nope"));
}

/// steering 的输入必须真正被消费；回合不匹配与已结束回合返回不同错误。
#[tokio::test]
async fn steering_requires_the_matching_running_turn() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_capabilities(Capabilities::new([
            Capability::Cancel,
            Capability::Steering,
            Capability::Resume,
        ]))
        .with_step_delay(Duration::from_millis(20))
        .with_plan(FakePlan::chunks(["a", "b", "c", "d", "e", "f", "g", "h"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "start").await.expect("send");

    let other = TurnId::new();
    match session.steer(other, "wrong").await {
        Err(ProviderError::TurnMismatch { expected, active }) => {
            assert_eq!((expected, active), (other, turn));
        }
        other => panic!("expected TurnMismatch, got {other:?}"),
    }
    assert_eq!(
        ProviderError::TurnMismatch {
            expected: other,
            active: turn
        }
        .kind(),
        regia_protocol::ErrorKind::TurnMismatch
    );

    session.steer(turn, "inserted").await.expect("steer");
    let events = collect_turn(&mut session, turn, WAIT).await.expect("turn");
    assert!(
        events
            .iter()
            .any(|e| matches!(e.payload(), EventPayload::TextDelta { text } if text == "inserted")),
        "steered text must appear in the turn output"
    );

    match session.steer(turn, "late").await {
        Err(ProviderError::TurnNotRunning { turn_id }) => assert_eq!(turn_id, turn),
        other => panic!("expected TurnNotRunning, got {other:?}"),
    }
    assert_eq!(
        ProviderError::TurnNotRunning { turn_id: turn }.kind(),
        regia_protocol::ErrorKind::TurnNotRunning
    );
}

/// 未声明 steering 时仍然是 Unsupported，不会伪装成成功。
#[tokio::test]
async fn steering_without_capability_is_unsupported() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::text("x"));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "start").await.expect("send");
    match session.steer(turn, "nope").await {
        Err(ProviderError::Unsupported {
            capability: Capability::Steering,
        }) => {}
        other => panic!("expected Unsupported(steering), got {other:?}"),
    }
    session.cancel().await.expect("cancel");
    let _ = collect_turn(&mut session, turn, WAIT).await;
}

/// 流式增量必须在 TurnEnd 之前到达（不是等回合结束才一次性给出）。
#[tokio::test]
async fn deltas_arrive_before_the_turn_ends() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_step_delay(Duration::from_millis(40))
        .with_plan(FakePlan::chunks(["one", "two", "three"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "stream").await.expect("send");
    let mut stream = session.take_stream().expect("stream");

    let started = std::time::Instant::now();
    let first = loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if matches!(event.payload(), EventPayload::TextDelta { .. }) {
            break event;
        }
        assert!(
            !matches!(event.payload(), EventPayload::TurnEnd { .. }),
            "TurnEnd arrived before any delta"
        );
    };
    assert_eq!(first.turn_id, Some(turn));
    // 还有后续输出未发出：说明这条增量是流式的，不是整块。
    let remaining = collect_turn_stream(&mut stream, turn, WAIT).await.expect("rest");
    assert!(
        remaining
            .iter()
            .any(|e| matches!(e.payload(), EventPayload::TextDelta { text } if text == "two")),
        "expected further deltas after the first one"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(40),
        "test did not exercise the delay"
    );
}

/// 首轮后才分配原生会话 id：会话级事件 + `Session::native_session_id()` 立即可用。
#[tokio::test]
async fn native_session_id_is_assigned_after_the_first_turn() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::text("hello"));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    assert!(
        session.native_session_id().is_none(),
        "Claude Code assigns the id only after the first output"
    );
    let turn = TurnId::new();
    session.send(turn, "hi").await.expect("send");
    let events = collect_turn(&mut session, turn, WAIT).await.expect("turn");
    let assigned: Vec<_> = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::NativeSessionAssigned { native_session_id } => {
                assert!(e.turn_id.is_none(), "assignment must be a session-level event");
                assert!(e.native.is_some(), "assignment must keep its native source");
                Some(native_session_id.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(assigned.len(), 1, "exactly one assignment event");
    assert_eq!(session.native_session_id().as_ref(), Some(&assigned[0]));
}

/// 提前给出 id 的 Adapter（Codex 风格）也能工作：不依赖延迟分配。
#[tokio::test]
async fn immediate_native_session_id_is_supported() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_immediate_native_id()
        .with_plan(FakePlan::text("x"));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    assert!(session.native_session_id().is_some());
    let turn = TurnId::new();
    session.send(turn, "hi").await.expect("send");
    let events = collect_turn(&mut session, turn, WAIT).await.expect("turn");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload(), EventPayload::NativeSessionAssigned { .. })),
        "must not re-announce an id that was already known"
    );
}

/// 崩溃以 failed 结束（不是 interrupted），且 Error 事件先于 TurnEnd。
#[tokio::test]
async fn crash_ends_as_failed_not_interrupted() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::crash(1));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "crash").await.expect("send");
    let events = collect_turn(&mut session, turn, WAIT).await.expect("turn");
    let error_pos = events
        .iter()
        .position(|e| matches!(e.payload(), EventPayload::Error { .. }))
        .expect("Error event");
    let end_pos = events
        .iter()
        .position(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }))
        .expect("TurnEnd");
    assert!(error_pos < end_pos, "Error must precede TurnEnd");
    match events[end_pos].payload() {
        EventPayload::TurnEnd { outcome, .. } => assert_eq!(*outcome, TurnOutcome::Failed),
        other => panic!("unexpected end {other:?}"),
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }))
            .count(),
        1
    );
}

/// 未知原生帧的来源必须是原始帧本身，而不是 Adapter 的包装元数据。
#[tokio::test]
async fn unknown_frames_keep_their_raw_source() {
    let dir = dir();
    let raw = serde_json::json!({"type": "future", "payload": {"k": 1}});
    let adapter = FakeAdapter::new().with_plan(FakePlan::new(vec![ScriptStep::Native(raw.clone())]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "x").await.expect("send");
    let events = collect_turn(&mut session, turn, WAIT).await.expect("turn");
    let event = events
        .iter()
        .find(|e| matches!(e.payload(), EventPayload::NativeEvent { .. }))
        .expect("native event");
    let native = event.native.as_ref().expect("native source");
    assert_eq!(native.raw, raw, "native source must be the raw frame itself");
    match event.payload() {
        EventPayload::NativeEvent { raw: payload_raw, .. } => assert_eq!(payload_raw, &raw),
        other => panic!("unexpected payload {other:?}"),
    }
    assert_eq!(event.turn_id, Some(turn), "unknown frames still belong to the turn");
}

/// 取消产生的输出、审批结果与审批分支输出都必须带原生来源。
#[tokio::test]
async fn cancel_and_permission_paths_keep_native_sources() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_plans([
            FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"}))
                .with_on_allow(vec![ScriptStep::Text("allowed".to_owned())]),
            FakePlan::chunks(["a", "b", "c", "d", "e", "f", "g", "h"]),
        ])
        .with_step_delay(Duration::from_millis(15));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");

    // 审批路径。
    let turn = TurnId::new();
    session.send(turn, "approve").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    let request_id = loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        assert!(event.native.is_some(), "every event needs a native source");
        if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
            break *request_id;
        }
    };
    session
        .respond_permission(request_id, PermissionDecision::Allow)
        .await
        .expect("allow");
    let events = collect_turn_stream(&mut stream, turn, WAIT).await.expect("turn");
    for event in &events {
        assert!(
            event.native.is_some(),
            "event {:?} on the approval path has no native source",
            event.payload()
        );
    }

    // 取消路径。
    let turn = TurnId::new();
    session.send(turn, "long").await.expect("send");
    tokio::time::sleep(Duration::from_millis(30)).await;
    session.cancel().await.expect("cancel");
    let events = collect_turn_stream(&mut stream, turn, WAIT)
        .await
        .expect("cancelled turn");
    for event in &events {
        assert!(
            event.native.is_some(),
            "event {:?} on the cancel path has no native source",
            event.payload()
        );
    }
    assert!(matches!(
        events.last().expect("end").payload(),
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Cancelled,
            ..
        }
    ));
}

/// 会话级事件不占用回合归属；不属于任何回合的事件只能出现在会话级。
#[tokio::test]
async fn session_level_events_are_not_attributed_to_turns() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plans([FakePlan::text("a"), FakePlan::text("b")]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let mut stream = session.take_stream().expect("stream");
    let mut session_level = Vec::new();
    for text in ["one", "two"] {
        let turn = TurnId::new();
        session.send(turn, text).await.expect("send");
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("timed out")
                .expect("stream closed");
            if event.turn_id.is_none() {
                session_level.push(event.payload().clone());
            }
            if matches!(event.payload(), EventPayload::TurnEnd { .. }) {
                break;
            }
        }
    }
    // 会话级事件只应该是原生会话 id 分配（且只出现一次）。
    assert_eq!(
        session_level.len(),
        1,
        "expected one session-level event: {session_level:?}"
    );
    assert!(matches!(session_level[0], EventPayload::NativeSessionAssigned { .. }));
}

/// 每回合的 TurnEnd 只来自该回合：A 结束后不会再有属于 A 的事件。
#[tokio::test]
async fn no_events_for_a_turn_after_its_turn_end() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_step_delay(Duration::from_millis(10))
        .with_plans([FakePlan::chunks(["a", "b"]), FakePlan::chunks(["c", "d"])]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let mut stream = session.take_stream().expect("stream");
    let a = TurnId::new();
    session.send(a, "A").await.expect("send");
    let mut closed_a = false;
    let b = TurnId::new();
    let mut sent_b = false;
    let mut b_ended = false;
    while !b_ended {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if closed_a && event.turn_id == Some(a) {
            panic!("event for turn A arrived after A's TurnEnd: {:?}", event.payload());
        }
        if matches!(event.payload(), EventPayload::TurnEnd { .. }) && event.turn_id == Some(a) {
            closed_a = true;
            if !sent_b {
                session.send(b, "B").await.expect("send B");
                sent_b = true;
            }
            continue;
        }
        if matches!(event.payload(), EventPayload::TurnEnd { .. }) && event.turn_id == Some(b) {
            b_ended = true;
        }
    }
    assert!(sent_b, "test did not exercise the back-to-back case");
}

#[allow(dead_code)]
fn unused(_id: PermissionRequestId) {}
