use regia_core::Core;
use regia_protocol::event::EventPayload;
use regia_protocol::ids::CommandId;
use regia_protocol::methods::ThreadSendParams;
use regia_providers::{
    ProviderAdapter,
    claude::ClaudeAdapter,
    codex::{CodexAdapter, CodexConfig},
};
use std::{path::PathBuf, sync::Arc, time::Duration};

async fn exercise(adapter: Arc<dyn ProviderAdapter>, dir: &std::path::Path, provider: &str, rejected: bool) {
    let core = Arc::new(Core::open(dir.join("db"), vec![adapter]).await.unwrap());
    let mut events = core.subscribe();
    let thread = core.create_thread(provider, dir.to_owned(), None).await.unwrap();
    let first = core.send(thread.thread_id, "race".into()).await.unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .unwrap()
            .unwrap();
        if event.turn_id == Some(first) && matches!(event.event.payload, EventPayload::TextDelta { .. }) {
            break;
        }
    }
    let cancelling = {
        let core = core.clone();
        tokio::spawn(async move { core.cancel(thread.thread_id).await })
    };
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .unwrap()
            .unwrap();
        if event.turn_id == Some(first) && matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    let before = core.store().execute(|s| s.events_after(0, 1000)).await.unwrap();
    let params = ThreadSendParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread.thread_id,
        text: "next".into(),
    };
    if rejected {
        let first_error = core.send_command(params.clone()).await.unwrap_err();
        let protocol: regia_protocol::ProtocolError = first_error
            .downcast_ref::<regia_providers::ProviderError>()
            .unwrap()
            .clone()
            .into();
        assert_eq!(protocol.kind, regia_protocol::ErrorKind::TurnInProgress);
        let after = core.store().execute(|s| s.events_after(0, 1000)).await.unwrap();
        assert_eq!(before, after);
        let _ = cancelling.await;
        let retry = core.send_command(params).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(protocol).unwrap(),
            serde_json::to_value(retry.downcast_ref::<regia_protocol::ProtocolError>().unwrap()).unwrap()
        );
    } else {
        let result = core.send_command(params.clone()).await.unwrap();
        assert_eq!(result, core.send_command(params).await.unwrap());
        let _ = cancelling.await;
        let after = core.store().execute(|s| s.events_after(0, 1000)).await.unwrap();
        let turn_events: Vec<_> = after.iter().filter(|e| e.turn_id == Some(result.turn_id)).collect();
        assert!(matches!(turn_events[0].event.payload, EventPayload::UserMessage { .. }));
        assert!(matches!(turn_events[1].event.payload, EventPayload::TurnStarted));
        assert_eq!(
            turn_events
                .iter()
                .filter(|e| matches!(e.event.payload, EventPayload::UserMessage { .. }))
                .count(),
            1
        );
    }
    core.shutdown().await.unwrap();
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../regia-providers/tests/fixtures")
        .join(name)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_rejects_pending_cancel_without_persisting_turn() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(&script, serde_json::json!([{"match":"race", "interrupt_control":{"ack":false,"end":false,"echo":false,"subtype":"success","is_error":false,"hold_receipt_ms":1500},"frame_interrupts":true,"frames":[{"$delta":"a"},{"$sleep":100},{"$delta":"b"},{"$sleep":100},{"$delta":"c"}]}]).to_string()).unwrap();
    let adapter = ClaudeAdapter::with_program("/bin/sh").with_args([
        "-c".into(),
        format!(
            "exec python3 '{}' --script '{}' \"$@\"",
            fixture("claude/scripted_cli.py").display(),
            script.display()
        ),
        "regia".into(),
    ]);
    exercise(Arc::new(adapter), dir.path(), "claude-code", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_acceptance_after_natural_completion_is_ordered_and_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(&script, serde_json::json!({"turns":[{"match":"race","interrupt":{"respond":true,"end":false,"delay_ms":1500},"frames":[{"delta":"a"},{"sleep":3000}]}]}).to_string()).unwrap();
    let source = std::fs::read_to_string(fixture("codex/scripted_app_server.py")).unwrap();
    let source = source.replace("        if delay:\n            deadline = time.time() + delay / 1000.0", "        if delay:\n            self.finish_turn(turn, self.current_turn_id())\n            self.active_turn_id = None\n            deadline = time.time() + delay / 1000.0");
    let cli = dir.path().join("server.py");
    std::fs::write(&cli, source).unwrap();
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "exec python3 '{}' --script '{}' \"$@\"",
                cli.display(),
                script.display()
            ),
            "regia".into(),
        ],
        request_timeout: Duration::from_secs(10),
        cancel_confirm_timeout: Duration::from_secs(10),
        ..Default::default()
    });
    exercise(Arc::new(adapter), dir.path(), "codex", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_start_rejection_is_persisted_without_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(&script, serde_json::json!({"turns":[{"match":"reject", "start_error":{"code":-32600,"message":"turn already in progress"}}]}).to_string()).unwrap();
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "exec python3 '{}' --script '{}' \"$@\"",
                fixture("codex/scripted_app_server.py").display(),
                script.display()
            ),
            "regia".into(),
        ],
        request_timeout: Duration::from_secs(10),
        ..Default::default()
    });
    let core = Core::open(dir.path().join("db"), vec![Arc::new(adapter)])
        .await
        .unwrap();
    let thread = core.create_thread("codex", dir.path().to_owned(), None).await.unwrap();
    let params = ThreadSendParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread.thread_id,
        text: "reject".into(),
    };
    let first = core.send_command(params.clone()).await.unwrap_err();
    let first =
        regia_protocol::ProtocolError::from(first.downcast_ref::<regia_providers::ProviderError>().unwrap().clone());
    assert_eq!(first.kind, regia_protocol::ErrorKind::TurnInProgress);
    let retry = core.send_command(params).await.unwrap_err();
    assert_eq!(&first, retry.downcast_ref::<regia_protocol::ProtocolError>().unwrap());
    assert!(
        core.store()
            .execute(|s| s.events_after(0, 1000))
            .await
            .unwrap()
            .iter()
            .all(|event| event.turn_id.is_none())
    );
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scripted_codex_overflow_fails_only_the_flooding_thread() {
    use regia_core::EventBufferLimits;
    use regia_protocol::event::TurnOutcome;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    let log = dir.path().join("frames.jsonl");
    let mut frames = vec![serde_json::json!({"delta":"flood"}); 6000];
    frames.push(serde_json::json!({"sleep":2000}));
    std::fs::write(&script, serde_json::json!({"turns":[{"match":"flood", "before_start_response":frames},{"match":"normal", "frames":[{"delta":"ok"}]}]}).to_string()).unwrap();
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "exec python3 '{}' --script '{}' --log '{}' \"$@\"",
                fixture("codex/scripted_app_server.py").display(),
                script.display(),
                log.display()
            ),
            "regia".into(),
        ],
        request_timeout: Duration::from_secs(10),
        ..Default::default()
    });
    let core = Core::open_with_event_buffer_limits(
        dir.path().join("db"),
        vec![Arc::new(adapter)],
        EventBufferLimits { items: 4, bytes: 2048 },
    )
    .await
    .unwrap();
    let thread = core.create_thread("codex", dir.path().to_owned(), None).await.unwrap();
    let other = core.create_thread("codex", dir.path().to_owned(), None).await.unwrap();
    let params = ThreadSendParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread.thread_id,
        text: "flood".into(),
    };
    let result = tokio::time::timeout(Duration::from_secs(10), core.send_command(params.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, core.send_command(params).await.unwrap());
    let events = core.store().execute(|s| s.events_after(0, 1000)).await.unwrap();
    let payloads: Vec<_> = events
        .iter()
        .filter(|e| e.turn_id == Some(result.turn_id))
        .map(|e| &e.event.payload)
        .collect();
    assert!(
        matches!(payloads.as_slice(), [EventPayload::UserMessage { .. }, EventPayload::TurnStarted, EventPayload::Error { code, .. }, EventPayload::TurnEnd { outcome: TurnOutcome::Failed, .. }] if code == "event_buffer_overflow")
    );
    assert!(core.send(other.thread_id, "normal".into()).await.is_ok());
    let native = core
        .store()
        .execute(move |store| store.native_session(thread.thread_id))
        .await
        .unwrap()
        .unwrap();
    let retry = ThreadSendParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread.thread_id,
        text: "normal".into(),
    };
    let recovered = tokio::time::timeout(Duration::from_secs(10), core.send_command(retry.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(core.send_command(retry).await.unwrap(), recovered);
    let records = std::fs::read_to_string(log).unwrap();
    assert!(
        records.lines().any(|line| {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            entry["dir"] == "in"
                && entry["frame"]["method"] == "thread/resume"
                && entry["frame"]["params"]["threadId"] == native.0
        }),
        "original thread must resume its native session"
    );
    core.shutdown().await.unwrap();
}
