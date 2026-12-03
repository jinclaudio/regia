//! 第二轮复审问题的回归测试：EOF 语义、取消竞态、steering 尾部丢弃、恢复独占、
//! 嵌套审批、流式闸门。
//!
//! 并发窗口全部用确定性手段制造（`StreamGate`、`Notify`、Barrier、锁内状态），
//! 不靠 sleep 碰运气；所有等待都包在 `tokio::time::timeout` 里，回归不会挂死。

use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
use regia_protocol::ids::TurnId;
use regia_providers::contract::{collect_turn, collect_turn_stream, drain_to_eof};
use regia_providers::fake::{FakeAdapter, FakePlan, ScriptStep, StreamGate};
use regia_providers::{Capabilities, Capability, ProviderAdapter, ProviderError, SessionContext};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn steering_adapter(plan: FakePlan) -> FakeAdapter {
    FakeAdapter::new()
        .with_capabilities(Capabilities::new([
            Capability::Resume,
            Capability::Cancel,
            Capability::Steering,
            Capability::PermissionRequests,
        ]))
        .with_plan(plan)
}

// ---- 2. EOF 语义 ----

/// 丢弃 Session 后，已取走的消费者必须先收到终止事件，然后才 EOF；EOF 之后不再有事件。
#[tokio::test]
async fn dropping_session_lets_consumer_see_terminal_event_before_eof() {
    let dir = dir();
    // 用闸门保证会话在「首段已发出、回合尚未结束」时被丢弃，而不是碰运气。
    let gate = StreamGate::new();
    let adapter = FakeAdapter::new()
        .with_stream_gate(gate.clone())
        .with_plan(FakePlan::chunks(["a", "b", "c"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "long").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    // 读到首段文本，证明 worker 已经在跑（会话级 NativeSessionAssigned 可能先到）。
    let mut first_delta = None;
    while first_delta.is_none() {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if matches!(event.payload(), EventPayload::TextDelta { .. }) {
            first_delta = Some(event);
        }
    }
    drop(session);
    gate.release();

    let mut saw_end = false;
    let mut events = Vec::new();
    loop {
        let next = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("dropping the session must not hang the reader");
        let Some(event) = next else {
            break;
        };
        assert!(
            !saw_end,
            "event appeared after the terminal TurnEnd: {:?}",
            event.payload()
        );
        if let EventPayload::TurnEnd { .. } = event.payload() {
            saw_end = true;
        }
        events.push(event);
    }
    assert!(
        saw_end,
        "the consumer must receive the terminal TurnEnd before EOF, got {events:?}"
    );
    // EOF 是终态：再次 recv 立即 None。
    assert!(
        tokio::time::timeout(Duration::from_millis(100), stream.recv())
            .await
            .expect("recv after EOF must return immediately")
            .is_none()
    );
}

/// 显式 close 之后，同一回合不会再有事件，且 TurnEnd 恰好一个。
#[tokio::test]
async fn close_keeps_single_terminal_event_and_ends_stream() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_step_delay(Duration::from_millis(5))
        .with_plan(FakePlan::chunks(["a", "b", "c", "d"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let mut stream = session.take_stream().expect("stream");
    let turn = TurnId::new();
    session.send(turn, "go").await.expect("send");
    session.close().await.expect("close");
    let events = drain_to_eof(&mut stream, WAIT).await.expect("drain");
    let ends = events
        .iter()
        .filter(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }))
        .count();
    assert_eq!(ends, 1, "close must emit exactly one terminal TurnEnd: {events:?}");
    assert!(matches!(
        events.last().expect("end").payload(),
        EventPayload::TurnEnd { .. }
    ));
}

// ---- 3. 取消竞态 ----

/// 取消与「回合自然完成」在同一把锁内决定：cancel_turn 返回 Ok 则 TurnEnd 必为 Cancelled；
/// 回合已提交终止则 cancel_turn 返回 TurnNotRunning。用多轮竞争覆盖两种结果。
#[tokio::test]
async fn cancel_and_completion_race_is_decided_under_one_lock() {
    let dir = dir();
    for _ in 0..20 {
        let adapter = FakeAdapter::new().with_plan(FakePlan::text("quick"));
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start session");
        let turn = TurnId::new();
        session.send(turn, "go").await.expect("send");
        let cancel = session.cancel_turn(turn).await;
        let events = collect_turn(&mut session, turn, WAIT).await.expect("turn");
        let outcome = events.iter().find_map(|e| match e.payload() {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        });
        match cancel {
            Ok(()) => assert_eq!(
                outcome,
                Some(TurnOutcome::Cancelled),
                "cancel_turn returned Ok but the turn ended as {outcome:?}"
            ),
            Err(ProviderError::TurnNotRunning { turn_id }) => {
                assert_eq!(turn_id, turn);
                assert_eq!(
                    outcome,
                    Some(TurnOutcome::Completed),
                    "cancel_turn said the turn was not running but it ended as {outcome:?}"
                );
            }
            Err(ProviderError::NoActiveTurn) => assert_eq!(
                outcome,
                Some(TurnOutcome::Completed),
                "NoActiveTurn but the turn ended as {outcome:?}"
            ),
            Err(other) => panic!("unexpected cancel error {other:?}"),
        }
    }
}

/// 并发调用 cancel 与回合完成：所有返回 Ok 的取消都必须对应 Cancelled 终态。
#[tokio::test]
async fn concurrent_cancel_calls_never_disagree_with_the_terminal_outcome() {
    let dir = dir();
    let adapter = FakeAdapter::new()
        .with_step_delay(Duration::from_millis(3))
        .with_plans((0..8).map(|_| FakePlan::chunks(["a", "b", "c"])));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");

    for _ in 0..8 {
        let turn = TurnId::new();
        session.send(turn, "go").await.expect("send");
        // 两个取消者与回合执行并发进入：无论谁先拿到锁，结果都必须一致。
        let (left, right) = tokio::join!(session.cancel_turn(turn), session.cancel_turn(turn));
        let mut accepted = false;
        for result in [left, right] {
            match result {
                Ok(()) => accepted = true,
                Err(ProviderError::TurnNotRunning { .. } | ProviderError::NoActiveTurn) => {}
                Err(other) => panic!("unexpected cancel error {other:?}"),
            }
        }
        let events = collect_turn(&mut session, turn, WAIT).await.expect("turn");
        let outcome = events.iter().find_map(|e| match e.payload() {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        });
        if accepted {
            assert_eq!(outcome, Some(TurnOutcome::Cancelled));
        }
    }
}

/// 回合已结束后再取消：返回 TurnNotRunning（而不是 Ok）。
#[tokio::test]
async fn cancel_after_turn_finished_returns_turn_not_running() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plan(FakePlan::text("done"));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "go").await.expect("send");
    collect_turn(&mut session, turn, WAIT).await.expect("turn");
    match session.cancel_turn(turn).await {
        Err(ProviderError::TurnNotRunning { turn_id }) => assert_eq!(turn_id, turn),
        other => panic!("expected TurnNotRunning after the turn finished, got {other:?}"),
    }
}

// ---- 4. steering 尾部丢弃 ----

/// steer 返回 Ok 的输入必须出现在输出里；回合一进入收尾，steer 即返回 TurnNotRunning。
#[tokio::test]
async fn accepted_steering_is_never_dropped_at_the_tail() {
    let dir = dir();
    // 回合在首段后被闸门卡住，此时反复 steer 全部成功，随后必须全部出现。
    let gate = StreamGate::new();
    let adapter = steering_adapter(FakePlan::chunks(["head"])).with_stream_gate(gate.clone());
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "go").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    // 等到首段到达（worker 已停在闸门前）。
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if let EventPayload::TextDelta { .. } = event.payload() {
            break;
        }
    }
    let mut accepted = Vec::new();
    for index in 0..64 {
        let text = format!("tail-{index}");
        match session.steer(turn, text.clone()).await {
            Ok(()) => accepted.push(text),
            Err(ProviderError::TurnNotRunning { .. }) => break,
            Err(other) => panic!("unexpected steer error {other:?}"),
        }
    }
    assert!(!accepted.is_empty(), "test must accept at least one steer");
    gate.release();
    let events = collect_turn_stream(&mut stream, turn, WAIT).await.expect("turn");
    let text: String = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    for expected in &accepted {
        assert!(
            text.contains(expected.as_str()),
            "accepted steer {expected} was dropped from the output: {text}"
        );
    }
    // 回合结束后再 steer：TurnNotRunning（接收已关闭）。
    match session.steer(turn, "too late").await {
        Err(ProviderError::TurnNotRunning { turn_id }) => assert_eq!(turn_id, turn),
        other => panic!("expected TurnNotRunning after the turn, got {other:?}"),
    }
}

// ---- 5. 恢复独占 ----

/// 同一原生会话 id 同时只能有一个活跃 worker：第二个 resume 返回 SessionBusy；
/// 关闭后释放租约，可再次恢复；旧 worker 的迟到进度不覆盖新会话。
#[tokio::test]
async fn resume_is_exclusive_until_the_previous_session_closes() {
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
    collect_turn(&mut session, turn, WAIT).await.expect("turn");
    let native = session.native_session_id().expect("native id");

    // 并发两次 resume：都必须在旧会话仍活跃时被拒绝。
    let first = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await;
    let second = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await;
    for attempt in [first, second] {
        match attempt {
            Err(ProviderError::SessionBusy { native_session_id }) => {
                assert_eq!(native_session_id, native.0);
                let protocol: regia_protocol::ProtocolError = ProviderError::SessionBusy { native_session_id }.into();
                assert_eq!(protocol.kind, regia_protocol::ErrorKind::SessionBusy);
                assert_eq!(
                    protocol.params.get("resource").and_then(|v| v.as_str()),
                    Some("native_session")
                );
            }
            other => panic!("expected SessionBusy while the session is active, got {other:?}"),
        }
    }

    session.close().await.expect("close");
    let mut resumed = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
        .expect("resume after close");
    let turn = TurnId::new();
    resumed.send(turn, "two").await.expect("send");
    let events = collect_turn(&mut resumed, turn, WAIT).await.expect("turn");
    let text: String = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "second", "resume must continue the script, not restart it");
}

/// 关闭后重复恢复都成功（租约确实释放），且只能有一个新会话在跑。
#[tokio::test]
async fn lease_is_released_after_close_and_reusable() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plans([FakePlan::text("one"), FakePlan::text("two")]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "a").await.expect("send");
    collect_turn(&mut session, turn, WAIT).await.expect("turn");
    let native = session.native_session_id().expect("native id");
    session.close().await.expect("close");

    let mut resumed = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
        .expect("first resume");
    match adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
    {
        Err(ProviderError::SessionBusy { .. }) => {}
        other => panic!("second concurrent resume must be busy, got {other:?}"),
    }
    resumed.close().await.expect("close resumed");
    adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native))
        .await
        .expect("resume after resumed session closed");
}

/// 旧 worker 的迟到进度写入不得覆盖新会话保存的进度。
#[tokio::test]
async fn stale_worker_cannot_overwrite_progress() {
    let dir = dir();
    let adapter = FakeAdapter::new().with_plans([
        FakePlan::text("one"),
        FakePlan::text("two"),
        FakePlan::text("three"),
        FakePlan::text("four"),
    ]);
    let mut first = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    first.send(turn, "a").await.expect("send");
    collect_turn(&mut first, turn, WAIT).await.expect("turn");
    let native = first.native_session_id().expect("native id");
    first.close().await.expect("close first");

    // 新会话推进到第二段脚本。
    let mut second = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
        .expect("resume");
    let turn = TurnId::new();
    second.send(turn, "b").await.expect("send");
    let events = collect_turn(&mut second, turn, WAIT).await.expect("turn");
    let text: String = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "two");

    // 第二会话仍活跃：第三个 resume 必须被拒绝（独占仍生效）。
    match adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
    {
        Err(ProviderError::SessionBusy { .. }) => {}
        other => panic!("concurrent resume must be busy, got {other:?}"),
    }

    // 旧会话早已释放租约；丢弃它不得改动新会话的进度。
    drop(first);
    second.close().await.expect("close second");

    let mut third = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native))
        .await
        .expect("resume third");
    let turn = TurnId::new();
    third.send(turn, "c").await.expect("send");
    let events = collect_turn(&mut third, turn, WAIT).await.expect("turn");
    let text: String = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "three", "progress must not be lost or rewound");
}

// ---- 6. 嵌套审批 ----

/// on_allow / on_deny 里的权限请求走与顶层相同的等待逻辑：逐层回应后才继续。
#[tokio::test]
async fn nested_permission_requests_are_awaited_in_branches() {
    let dir = dir();
    let inner = ScriptStep::permission_with(
        "Write",
        serde_json::json!({"path": "inner"}),
        vec![ScriptStep::Text("inner-allowed".to_owned())],
        vec![ScriptStep::Text("inner-denied".to_owned())],
    );
    let outer = ScriptStep::permission_with(
        "Bash",
        serde_json::json!({"cmd": "ls"}),
        vec![inner, ScriptStep::Text("outer-allowed".to_owned())],
        vec![ScriptStep::Text("outer-denied".to_owned())],
    );
    let adapter = FakeAdapter::new().with_plan(FakePlan::new(vec![outer]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "nested").await.expect("send");
    let mut stream = session.take_stream().expect("stream");

    // 边收集事件边回应两层审批，直到本回合结束。
    let mut events = Vec::new();
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out waiting for a permission request")
            .expect("stream closed");
        let is_end = matches!(event.payload(), EventPayload::TurnEnd { .. });
        if let EventPayload::PermissionRequest { request_id, tool, .. } = event.payload()
            && seen.len() < 2
        {
            seen.push(tool.clone());
            let request_id = *request_id;
            events.push(event);
            session
                .respond_permission(request_id, PermissionDecision::Allow)
                .await
                .expect("allow");
            continue;
        }
        events.push(event);
        if is_end {
            break;
        }
    }
    assert_eq!(seen, vec!["Bash".to_owned(), "Write".to_owned()]);
    let text: String = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("inner-allowed"), "nested branch output missing: {text}");
    assert!(text.contains("outer-allowed"), "outer branch output missing: {text}");
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.payload(), EventPayload::PermissionResolved { .. }))
            .count(),
        2,
        "both approvals must be resolved in order"
    );
}

/// 嵌套审批也可以全部拒绝，分支按拒绝方向展开。
#[tokio::test]
async fn nested_permission_deny_branches_run() {
    let dir = dir();
    let inner = ScriptStep::permission_with(
        "Write",
        serde_json::json!({"path": "inner"}),
        vec![],
        vec![ScriptStep::Text("inner-denied".to_owned())],
    );
    let outer = ScriptStep::permission_with(
        "Bash",
        serde_json::json!({"cmd": "ls"}),
        vec![inner],
        vec![ScriptStep::Text("outer-denied".to_owned())],
    );
    let adapter = FakeAdapter::new().with_plan(FakePlan::new(vec![outer]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "nested deny").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    // 第一层拒绝：分支里不会再请求审批。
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
        .respond_permission(request_id, PermissionDecision::Deny)
        .await
        .expect("deny");
    let events = collect_turn_stream(&mut stream, turn, WAIT).await.expect("turn");
    assert!(events.iter().any(|e| matches!(
        e.payload(),
        EventPayload::TextDelta { text } if text == "outer-denied"
    )));
    assert!(!events.iter().any(|e| matches!(
        e.payload(),
        EventPayload::TextDelta { text } if text == "inner-denied"
    )));
}

// ---- 7. 流式闸门 ----

/// 生产端闸门关着时回合不能结束：证明增量不是批量缓冲。
#[tokio::test]
async fn stream_gate_proves_increments_are_not_buffered() {
    let dir = dir();
    let gate = StreamGate::new();
    let adapter = FakeAdapter::new()
        .with_stream_gate(gate.clone())
        .with_plan(FakePlan::chunks(["first", "second"]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "stream").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if let EventPayload::TextDelta { .. } = event.payload() {
            break;
        }
    }
    // 闸门未放行：既不会有第二批增量，也不会有 TurnEnd。
    let blocked = tokio::time::timeout(Duration::from_millis(60), stream.recv()).await;
    assert!(
        blocked.is_err(),
        "producer must stay blocked at the gate, but produced {blocked:?}"
    );
    gate.release();
    let events = collect_turn_stream(&mut stream, turn, WAIT).await.expect("turn");
    assert!(events.iter().any(|e| matches!(
        e.payload(),
        EventPayload::TextDelta { text } if text == "second"
    )));
}

// ---- 4b. 取消路径上已接受的 steering 也不能丢 ----

/// worker 在审批等待中被取消：已接受（steer 返回 Ok）的输入仍必须出现在输出里。
#[tokio::test]
async fn accepted_steering_survives_cancellation() {
    let dir = dir();
    let adapter = steering_adapter(FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"})));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "wait for approval").await.expect("send");
    let mut stream = session.take_stream().expect("stream");
    // 等审批请求到达：worker 此时停在等待逻辑里。
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        if matches!(event.payload(), EventPayload::PermissionRequest { .. }) {
            break;
        }
    }
    session
        .steer(turn, "steer-before-cancel")
        .await
        .expect("steer accepted while waiting for approval");
    session.cancel_turn(turn).await.expect("cancel accepted");
    let events = collect_turn_stream(&mut stream, turn, WAIT).await.expect("turn");
    let text: String = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("steer-before-cancel"),
        "accepted steer was dropped on the cancel path: {text}"
    );
    assert!(matches!(
        events.last().expect("end").payload(),
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Cancelled,
            ..
        }
    ));
}
