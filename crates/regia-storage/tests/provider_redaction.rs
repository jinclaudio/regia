//! 跨 crate：fake Adapter 的原生帧必须保持结构化 JSON，存储层才能按字段名脱敏。
//!
//! 这里把 fake 产出的事件（含带 `api_key` 的工具调用）经 `Store` 写入，再读回来断言
//! 统一事件与原生帧里都不再出现密钥原文，并确认 `api_key` 字段被整体替换、
//! 工具输入的其它字段仍然是 JSON 对象（没有被拼成字符串）。

use regia_protocol::event::EventPayload;
use regia_protocol::ids::{ThreadId, TurnId};
use regia_protocol::methods::{ThreadInfo, ThreadStatus};
use regia_providers::fake::{FakeAdapter, FakePlan, ScriptStep};
use regia_providers::{ProviderAdapter, SessionContext};
use regia_storage::{MASK, NewEvent, NewNativeEvent, Store, StoreOptions};
use serde_json::json;
use std::time::Duration;

const SECRET: &str = "sk-live-2f8c1d4e6a9b7c3f5d2e0a1b";
const NOW: i64 = 1_767_000_000_000;

async fn run_fake_turn() -> Vec<regia_providers::AdapterEvent> {
    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = FakeAdapter::new().with_plan(FakePlan::new(vec![
        ScriptStep::tool_call(
            "call_1",
            "Http",
            json!({"url": "https://api.example.com", "api_key": SECRET}),
        ),
        ScriptStep::permission("Http", json!({"api_key": SECRET, "scope": "read"})),
        ScriptStep::Text("done".to_owned()),
    ]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session.send(turn, "make the request").await.expect("send");
    let mut events = Vec::new();
    // 权限请求会等待回应：先收集到请求，再允许，然后收完本回合。
    let stream = session.take_stream().expect("stream");
    let mut stream = stream;
    let mut allowed = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), stream.recv())
            .await
            .expect("timed out")
            .expect("stream closed");
        let is_end = matches!(event.payload(), EventPayload::TurnEnd { .. });
        if let EventPayload::PermissionRequest { request_id, .. } = event.payload()
            && !allowed
        {
            allowed = true;
            session
                .respond_permission(*request_id, regia_protocol::event::PermissionDecision::Allow)
                .await
                .expect("allow");
        }
        events.push(event);
        if is_end {
            break;
        }
    }
    events
}

#[tokio::test]
async fn fake_native_frames_stay_structured_and_are_redacted_by_storage() {
    let events = run_fake_turn().await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.payload(), EventPayload::ToolCall { .. })),
        "test plan must produce a tool call"
    );

    // 写入存储：注入同一个密钥作为已知秘密。
    let mut store = Store::open_in_memory_with_options(StoreOptions::new().without_env_secrets().secret(SECRET))
        .expect("open store");
    let thread = ThreadId::new();
    let turn = TurnId::new();
    store
        .create_thread(&ThreadInfo {
            workspace_id: None,
            model: None,
            effort: None,
            permission_mode: None,
            thread_id: thread,
            provider: "fake".into(),
            cwd: "/tmp/project".into(),
            title: None,
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: NOW,
            last_activity_ms: NOW,
            last_thread_seq: 0,
        })
        .expect("create thread");
    store.start_turn(thread, turn, NOW).expect("start turn");

    // 统一事件与原生帧都走存储的脱敏路径。
    let mut batch = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let ts_ms = NOW + index as i64;
        match event.payload() {
            EventPayload::PermissionRequest { .. } => {}
            _ => batch.push(NewEvent::new(
                thread,
                Some(turn),
                ts_ms,
                regia_protocol::event::Event::from(event.payload().clone()),
            )),
        }
        if let Some(native) = &event.native {
            store
                .append_native(NewNativeEvent {
                    thread_id: thread,
                    turn_id: Some(turn),
                    provider: native.provider.clone(),
                    ts_ms,
                    raw: native.raw.clone(),
                })
                .expect("append native");
        }
    }
    // 一个真正属于本回合的事件（权限请求）也写进去，确保覆盖审批输入。
    for event in &events {
        if let EventPayload::PermissionRequest {
            request_id,
            tool,
            input,
        } = event.payload()
        {
            batch.push(NewEvent::new(
                thread,
                Some(turn),
                NOW,
                regia_protocol::event::Event::from(EventPayload::PermissionRequest {
                    request_id: *request_id,
                    tool: tool.clone(),
                    input: input.clone(),
                }),
            ));
        }
    }
    let stored = store.append(batch).expect("append events");
    assert!(!stored.is_empty(), "storage must have persisted events");

    // 1) 返回给调用方的统一事件已不含密钥原文。
    for envelope in &stored {
        let json = serde_json::to_string(&envelope.event).expect("serialize");
        assert!(
            !json.contains(SECRET),
            "redacted unified event still contains the secret: {json}"
        );
    }
    // 2) 原生帧里字段名驱动的脱敏生效，且结构化内容仍是 JSON 对象。
    let natives = store.native_events_for_thread(thread).expect("native events");
    assert!(!natives.is_empty(), "native frames must be persisted");
    let mut saw_secret_field = false;
    for record in &natives {
        let text = serde_json::to_string(&record.raw).expect("serialize native");
        assert!(!text.contains(SECRET), "native frame still contains the secret: {text}");
        // 工具输入/审批输入保持对象结构，而不是被 format!("{step:?}") 拼成字符串。
        if let Some(input) = record.raw.get("input") {
            assert!(
                input.is_object(),
                "native tool/permission input must stay a JSON object, got {input}"
            );
            if input.get("api_key").is_some() {
                saw_secret_field = true;
                assert_eq!(input.get("api_key"), Some(&json!(MASK)));
            }
        }
    }
    assert!(
        saw_secret_field,
        "test did not exercise a native frame carrying an api_key field: {natives:?}"
    );

    // 3) 持久化到磁盘的字节同样不含密钥（含 WAL 与 shm）。
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("regia.sqlite3");
    {
        let mut store = Store::open_with_options(&path, StoreOptions::new().without_env_secrets().secret(SECRET))
            .expect("open store");
        let thread = ThreadId::new();
        let turn = TurnId::new();
        store
            .create_thread(&ThreadInfo {
                workspace_id: None,
                model: None,
                effort: None,
                permission_mode: None,
                thread_id: thread,
                provider: "fake".into(),
                cwd: "/tmp/project".into(),
                title: None,
                status: ThreadStatus::Idle,
                active_turn: None,
                created_ms: NOW,
                last_activity_ms: NOW,
                last_thread_seq: 0,
            })
            .expect("create thread");
        store.start_turn(thread, turn, NOW).expect("start turn");
        for event in &events {
            if let Some(native) = &event.native {
                store
                    .append_native(NewNativeEvent {
                        thread_id: thread,
                        turn_id: Some(turn),
                        provider: native.provider.clone(),
                        ts_ms: NOW,
                        raw: native.raw.clone(),
                    })
                    .expect("append native");
            }
        }
        store
            .append(vec![NewEvent::new(
                thread,
                Some(turn),
                NOW,
                regia_protocol::event::Event::from(EventPayload::ToolCall {
                    call_id: "call_1".into(),
                    tool: "Http".into(),
                    input: json!({"api_key": SECRET}),
                }),
            )])
            .expect("append");
        let mut bytes = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let file = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            if file.exists() {
                bytes.extend(std::fs::read(file).expect("read db file"));
            }
        }
        assert!(
            !bytes.windows(SECRET.len()).any(|window| window == SECRET.as_bytes()),
            "secret leaked into the database files"
        );
        // 也用存储读回确认（读连接与写连接独立）。
        let natives = store.native_events_for_thread(thread).expect("native events");
        for record in &natives {
            let text = serde_json::to_string(&record.raw).expect("serialize");
            assert!(!text.contains(SECRET));
        }
    }
}
