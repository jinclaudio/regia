use regia_core::Core;
use regia_protocol::event::{EventPayload, PermissionDecision};
use regia_protocol::ids::CommandId;
use regia_protocol::methods::{PermissionRespondParams, ThreadCreateParams, ThreadSendParams};
use regia_providers::fake::{FakeAdapter, FakeConfig, FakePlan};
use std::sync::Arc;

#[tokio::test]
async fn command_id_replays_known_failures_after_environment_changes() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let cwd = dir.path().join("missing");
    let params = ThreadCreateParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        provider: "fake".into(),
        cwd: cwd.to_string_lossy().into(),
        title: None,
    };
    let first = core.create_command(params.clone()).await.unwrap_err();
    std::fs::create_dir(&cwd).unwrap();
    let second = core.create_command(params).await.unwrap_err();
    assert_eq!(
        serde_json::to_value(first.downcast_ref::<regia_protocol::ProtocolError>().unwrap()).unwrap(),
        serde_json::to_value(second.downcast_ref::<regia_protocol::ProtocolError>().unwrap()).unwrap()
    );
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancel_wrong_turn_is_replayed_without_cancelling_active_turn() {
    use regia_protocol::methods::TurnCancelParams;
    use regia_protocol::{ErrorKind, ProtocolError};
    let dir = tempfile::tempdir().unwrap();
    let config = FakeConfig {
        plans: vec![
            FakePlan::text("finished"),
            FakePlan::permission("shell", serde_json::json!({})),
        ],
        ..Default::default()
    };
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::with_config(config))])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    let old = core.send(thread.thread_id, "first".into()).await.unwrap();
    loop {
        let event = events.recv().await.unwrap();
        if event.turn_id == Some(old) && matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    let active = core.send(thread.thread_id, "second".into()).await.unwrap();
    loop {
        if matches!(
            events.recv().await.unwrap().event.payload,
            EventPayload::PermissionRequest { .. }
        ) {
            break;
        }
    }
    let params = TurnCancelParams {
        command_id: CommandId::new(),
        thread_id: thread.thread_id,
        expected_turn_id: Some(old),
    };
    let first = core.cancel_command(params.clone()).await.unwrap_err();
    let first: ProtocolError = first
        .downcast_ref::<regia_providers::ProviderError>()
        .unwrap()
        .clone()
        .into();
    assert_eq!(first.kind, ErrorKind::TurnNotRunning);
    let second = core.cancel_command(params).await.unwrap_err();
    assert_eq!(second.downcast_ref::<ProtocolError>().unwrap(), &first);
    let result = core
        .cancel_command(TurnCancelParams {
            command_id: CommandId::new(),
            thread_id: thread.thread_id,
            expected_turn_id: Some(active),
        })
        .await
        .unwrap();
    assert!(result.cancelled);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn unavailable_provider_error_replays_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let params = ThreadCreateParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        provider: "fake".into(),
        cwd: dir.path().to_string_lossy().into(),
        title: None,
    };
    let core = Core::open(db.clone(), vec![]).await.unwrap();
    let first = core.create_command(params.clone()).await.unwrap_err();
    let first = first.downcast_ref::<regia_protocol::ProtocolError>().unwrap().clone();
    core.shutdown().await.unwrap();
    drop(core);
    let core = Core::open(db, vec![Arc::new(FakeAdapter::new())]).await.unwrap();
    let second = core.create_command(params).await.unwrap_err();
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        serde_json::to_value(second.downcast_ref::<regia_protocol::ProtocolError>().unwrap()).unwrap()
    );
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn persisted_before_broadcast_and_read_connection_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    core.send(thread.thread_id, "hello".into()).await.unwrap();
    loop {
        let event = events.recv().await.unwrap();
        let seq = event.host_seq;
        let persisted = core.store().execute(move |s| s.events_after(seq - 1, 1)).await.unwrap();
        assert_eq!(persisted[0], event);
        if matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    let write = core
        .readers()
        .execute(|c| {
            c.execute("CREATE TABLE forbidden (x)", [])?;
            Ok(())
        })
        .await;
    assert!(write.is_err());
    core.shutdown().await.unwrap();
}

#[tokio::test]
// Scenario: 回合进行中发送
async fn turn_in_progress_and_permission_already_decided() {
    let dir = tempfile::tempdir().unwrap();
    let config = FakeConfig {
        plans: vec![FakePlan::permission("shell", serde_json::json!({}))],
        ..Default::default()
    };
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::with_config(config))])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    core.send(thread.thread_id, "hello".into()).await.unwrap();
    let request_id = loop {
        let event = events.recv().await.unwrap();
        if let EventPayload::PermissionRequest { request_id, .. } = event.event.payload {
            break request_id;
        }
    };
    let err = core.send(thread.thread_id, "again".into()).await.unwrap_err();
    assert!(matches!(
        err.downcast_ref::<regia_storage::StorageError>(),
        Some(regia_storage::StorageError::TurnInProgress(_))
    ));
    let wrong = PermissionRespondParams {
        thread_id: Some(regia_protocol::ids::ThreadId::new()),
        command_id: CommandId::new(),
        request_id,
        decision: PermissionDecision::Deny,
    };
    let err = core.permission_command(wrong).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<regia_protocol::ProtocolError>().unwrap().kind,
        regia_protocol::ErrorKind::NotFound
    );
    let params = PermissionRespondParams {
        thread_id: Some(thread.thread_id),
        command_id: CommandId::new(),
        request_id,
        decision: PermissionDecision::Allow,
    };
    core.permission_command(params).await.unwrap();
    let duplicate = PermissionRespondParams {
        thread_id: None,
        command_id: CommandId::new(),
        request_id,
        decision: PermissionDecision::Deny,
    };
    let err = core.permission_command(duplicate).await.unwrap_err();
    assert!(matches!(
        err.downcast_ref::<regia_providers::ProviderError>(),
        Some(regia_providers::ProviderError::AlreadyDecided { .. })
    ));
    core.shutdown().await.unwrap();
}

#[tokio::test]
// Scenario: 网络重试（重复提交同一 command_id）
async fn command_id_replays_success_without_duplicate_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let create = ThreadCreateParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        provider: "fake".into(),
        cwd: dir.path().to_string_lossy().into(),
        title: None,
    };
    let first = core.create_command(create.clone()).await.unwrap();
    let second = core.create_command(create).await.unwrap();
    assert_eq!(first, second);
    let send = ThreadSendParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: first.thread.thread_id,
        text: "hello".into(),
    };
    let first = core.send_command(send.clone()).await.unwrap();
    let second = core.send_command(send).await.unwrap();
    assert_eq!(first, second);
    core.shutdown().await.unwrap();
}

#[tokio::test]
// Scenario: 停止时有运行中回合
async fn shutdown_interrupts_running_turn_and_startup_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let config = FakeConfig {
        plans: vec![FakePlan::permission("shell", serde_json::json!({}))],
        ..Default::default()
    };
    let core = Core::open(path.clone(), vec![Arc::new(FakeAdapter::with_config(config))])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    let turn = core.send(thread.thread_id, "hello".into()).await.unwrap();
    loop {
        if matches!(
            events.recv().await.unwrap().event.payload,
            EventPayload::PermissionRequest { .. }
        ) {
            break;
        }
    }
    core.shutdown().await.unwrap();
    let row = core
        .store()
        .execute(move |store| store.turn(turn))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, regia_storage::TurnState::Interrupted);
    let orphan = regia_protocol::ids::TurnId::new();
    core.store()
        .execute(move |store| store.start_turn(thread.thread_id, orphan, 1))
        .await
        .unwrap();
    let host = core.host_id();
    drop(core);
    let restarted = Core::open(path, vec![Arc::new(FakeAdapter::new())]).await.unwrap();
    assert_eq!(restarted.host_id(), host);
    let row = restarted
        .store()
        .execute(move |store| store.turn(orphan))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, regia_storage::TurnState::Interrupted);
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
// Scenario: 两个客户端同时回应
async fn concurrent_permission_responses_accept_only_one() {
    let dir = tempfile::tempdir().unwrap();
    let config = FakeConfig {
        plans: vec![FakePlan::permission("shell", serde_json::json!({}))],
        ..Default::default()
    };
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::with_config(config))])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    core.send(thread.thread_id, "hello".into()).await.unwrap();
    let request_id = loop {
        if let EventPayload::PermissionRequest { request_id, .. } = events.recv().await.unwrap().event.payload {
            break request_id;
        }
    };
    let one = PermissionRespondParams {
        thread_id: None,
        command_id: CommandId::new(),
        request_id,
        decision: PermissionDecision::Allow,
    };
    let two = PermissionRespondParams {
        thread_id: None,
        command_id: CommandId::new(),
        request_id,
        decision: PermissionDecision::Deny,
    };
    let (a, b) = tokio::join!(core.permission_command(one), core.permission_command(two));
    assert_ne!(a.is_ok(), b.is_ok());
    let error = if let Err(error) = a { error } else { b.unwrap_err() };
    assert!(matches!(
        error.downcast_ref::<regia_providers::ProviderError>(),
        Some(regia_providers::ProviderError::AlreadyDecided { .. })
    ));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_thread_is_a_structured_storage_error() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let id = regia_protocol::ids::ThreadId::new();
    let error = core.send(id, "hello".into()).await.unwrap_err();
    assert!(
        matches!(error.downcast_ref::<regia_storage::StorageError>(), Some(regia_storage::StorageError::ThreadNotFound(found)) if *found == id)
    );
    core.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_reaps_scripted_claude_that_never_acknowledges_cancel() {
    use regia_protocol::event::TurnOutcome;
    use regia_providers::claude::ClaudeAdapter;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let script = "import json,os,signal,sys\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\nprint(json.dumps({'type':'system','subtype':'init','session_id':str(os.getpid())}),flush=True)\nwhile True: signal.pause()";
    let adapter = ClaudeAdapter::with_program("python3").with_args(["-c".to_owned(), script.to_owned()]);
    let core = Core::open(dir.path().join("db"), vec![Arc::new(adapter)])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core
        .create_thread("claude-code", dir.path().to_owned(), None)
        .await
        .unwrap();
    let pid = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        if let EventPayload::NativeSessionAssigned { native_session_id } = event.event.payload {
            break native_session_id.0.parse::<u32>().unwrap();
        }
    };
    let turn = core.send(thread.thread_id, "hold".into()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), core.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "child was not reaped"
    );
    let row = core
        .store()
        .execute(move |store| store.turn(turn))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, regia_storage::TurnState::Interrupted);
    let history = core
        .store()
        .execute(move |store| store.events_after(0, 100))
        .await
        .unwrap();
    assert!(history.iter().any(|e| matches!(
        e.event.payload,
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Interrupted,
            ..
        }
    )));
}

// Scenario: 副作用完成后、结果持久化前崩溃，重试不能再次执行。
#[tokio::test]
async fn pending_command_after_side_effect_is_not_replayed_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let core = Core::open(path.clone(), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    let params = ThreadSendParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread.thread_id,
        text: "once".into(),
    };
    let key = params.command_id.to_string();
    let reserved = key.clone();
    core.store()
        .execute(move |store| store.reserve_command(&reserved, "thread.send", 1))
        .await
        .unwrap();
    let turn = core.send(thread.thread_id, "once".into()).await.unwrap();
    loop {
        if matches!(events.recv().await.unwrap().event.payload, EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    core.shutdown().await.unwrap();
    drop(core);
    let restarted = Core::open(path, vec![Arc::new(FakeAdapter::new())]).await.unwrap();
    let error = restarted.send_command(params).await.unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<regia_core::CommandOutcomeUnknown>()
            .unwrap()
            .command_id,
        key
    );
    let turns = restarted
        .store()
        .execute(move |store| store.turns_for_thread(thread.thread_id))
        .await
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn_id, turn);
    restarted.shutdown().await.unwrap();
}

// Scenario: 并发重试相同 command_id 只执行一次并返回同一个结果。
#[tokio::test]
async fn concurrent_identical_commands_replay_the_same_result() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let params = ThreadCreateParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        provider: "fake".into(),
        cwd: dir.path().to_string_lossy().into(),
        title: None,
    };
    let (a, b) = tokio::join!(core.create_command(params.clone()), core.create_command(params));
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(core.store().execute(|s| s.threads()).await.unwrap().len(), 1);
    core.shutdown().await.unwrap();
}

// Scenario: 可证明未执行的失败也必须重放首次结果。
#[tokio::test]
async fn known_pre_execution_failure_replays_original_error() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let mut params = ThreadCreateParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        provider: "fake".into(),
        cwd: dir.path().join("missing").to_string_lossy().into(),
        title: None,
    };
    assert!(core.create_command(params.clone()).await.is_err());
    params.cwd = dir.path().to_string_lossy().into();
    assert!(core.create_command(params).await.is_err());
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_before_create_commit_replays_failure_without_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let id = CommandId::new();
    let params = ThreadCreateParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: id,
        provider: "fake".into(),
        cwd: dir.path().display().to_string(),
        title: None,
    };
    {
        let mut store = regia_storage::Store::open(&path).unwrap();
        store
            .reserve_create(&id.to_string(), regia_protocol::ThreadId::new(), 0)
            .unwrap();
    }
    let core = Core::open(path.clone(), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let first = core.create_command(params.clone()).await.unwrap_err();
    let second = core.create_command(params).await.unwrap_err();
    assert_eq!(
        first.downcast_ref::<regia_protocol::ProtocolError>(),
        second.downcast_ref::<regia_protocol::ProtocolError>()
    );
    assert!(regia_storage::Store::open(&path).unwrap().threads().unwrap().is_empty());
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_after_create_commit_replays_same_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let id = CommandId::new();
    let thread_id = regia_protocol::ThreadId::new();
    let params = ThreadCreateParams {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: id,
        provider: "fake".into(),
        cwd: dir.path().display().to_string(),
        title: None,
    };
    {
        let mut store = regia_storage::Store::open(&path).unwrap();
        store.reserve_create(&id.to_string(), thread_id, 0).unwrap();
        let info = regia_protocol::methods::ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id,
            provider: "fake".into(),
            cwd: params.cwd.clone(),
            title: None,
            status: regia_protocol::methods::ThreadStatus::Idle,
            active_turn: None,
            created_ms: 0,
            last_activity_ms: 0,
            last_thread_seq: 0,
        };
        store.create_thread_and_complete(&id.to_string(), &info).unwrap();
    }
    let core = Core::open(path.clone(), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    assert_eq!(
        core.create_command(params.clone()).await.unwrap().thread.thread_id,
        thread_id
    );
    assert_eq!(core.create_command(params).await.unwrap().thread.thread_id, thread_id);
    assert_eq!(regia_storage::Store::open(&path).unwrap().threads().unwrap().len(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn claude_selection_restarts_and_resumes_with_requested_flags() {
    use regia_providers::{TurnInput, claude::ClaudeAdapter};
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    let log = dir.path().join("argv.log");
    std::fs::write(&script, r#"[{"match":"one","frames":[{"$init":true},{"$delta":"ok"}]},{"match":"two","frames":[{"$init":true},{"$delta":"ok"}]}]"#).unwrap();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../regia-providers/tests/fixtures/claude/scripted_cli.py");
    let adapter = ClaudeAdapter::with_program("/bin/sh").with_args([
        "-c".to_owned(),
        "log=$1; script=$2; fixture=$3; shift 3; printf '%s\\n' START \"$@\" >> \"$log\"; exec python3 \"$fixture\" --script \"$script\" \"$@\"".to_owned(),
        "regia".to_owned(), log.display().to_string(), script.display().to_string(), fixture.display().to_string(),
    ]);
    let core = Core::open(dir.path().join("db"), vec![Arc::new(adapter)])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let thread = core
        .create_thread("claude-code", dir.path().to_owned(), None)
        .await
        .unwrap();
    for (text, model, effort) in [("one", "sonnet", "low"), ("two", "opus", "high")] {
        let input = TurnInput {
            text: text.into(),
            model: Some(model.into()),
            effort: Some(effort.into()),
            permission_mode: None,
        };
        let turn = core.send(thread.thread_id, input).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.turn_id == Some(turn) && matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }
    let args = std::fs::read_to_string(log).unwrap();
    assert!(args.contains("--model\nsonnet\n--effort\nlow"), "{args}");
    assert!(args.contains("--model\nopus\n--effort\nhigh\n--resume\n"), "{args}");
    let id = thread.thread_id;
    let saved = core
        .readers()
        .execute(move |conn| Ok(regia_storage::ReadStore::new(conn).thread(id)?))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.model.as_deref(), Some("opus"));
    assert_eq!(saved.effort.as_deref(), Some("high"));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_permission_mode_failure_is_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    let params = ThreadSendParams {
        command_id: CommandId::new(),
        thread_id: thread.thread_id,
        text: "hello".into(),
        model: None,
        effort: None,
        permission_mode: Some("invalid".into()),
    };
    let first = core.send_command(params.clone()).await.unwrap_err();
    let second = core.send_command(params).await.unwrap_err();
    assert_eq!(
        first.downcast_ref::<regia_protocol::ProtocolError>(),
        second.downcast_ref::<regia_protocol::ProtocolError>()
    );
    assert_eq!(
        first.downcast_ref::<regia_protocol::ProtocolError>().unwrap().kind,
        regia_protocol::ErrorKind::InvalidParams
    );
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn thread_rename_and_archive_broadcast_to_all_subscribers_once() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    let mut first = core.subscribe();
    let mut second = core.subscribe();
    let command = CommandId::new();
    core.update_thread(command, thread.thread_id, Some("New name".into()), false)
        .await
        .unwrap();
    let a = first.recv().await.unwrap();
    let b = second.recv().await.unwrap();
    assert_eq!(a, b);
    assert!(
        matches!(a.event.payload, EventPayload::ThreadUpdated { title: Some(ref title), archived:false } if title == "New name")
    );
    core.update_thread(command, thread.thread_id, Some("Ignored".into()), false)
        .await
        .unwrap();
    assert!(first.try_recv().is_err());
    core.update_thread(CommandId::new(), thread.thread_id, None, true)
        .await
        .unwrap();
    assert!(matches!(
        first.recv().await.unwrap().event.payload,
        EventPayload::ThreadUpdated { archived: true, .. }
    ));
    assert!(matches!(
        second.recv().await.unwrap().event.payload,
        EventPayload::ThreadUpdated { archived: true, .. }
    ));
    core.shutdown().await.unwrap();
}
