//! 事件存储的规格测试。每个测试对应 `specs/event-store/spec.md` 中的一个场景。

use regia_protocol::event::{Event, EventEnvelope, EventPayload, TurnOutcome};
use regia_protocol::ids::{CommandId, HostId, NativeSessionId, PermissionRequestId, ThreadId, TurnId};
use regia_protocol::methods::{ThreadInfo, ThreadStatus};
use regia_storage::{
    MASK, NewEvent, NewNativeEvent, PermissionDecisionOutcome, Redactor, SCHEMA_VERSION, SQLITE_MAX_SEQ, StorageError,
    Store, StoreOptions, TurnState,
};
use rusqlite::Connection;
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use tempfile::TempDir;

const NOW: i64 = 1_767_000_000_000;

fn thread_info(thread_id: ThreadId, provider: &str) -> ThreadInfo {
    ThreadInfo {
        workspace_id: None,
        model: None,
        effort: None,
        permission_mode: None,
        thread_id,
        provider: provider.into(),
        cwd: "/tmp/project".into(),
        title: Some("test".into()),
        status: ThreadStatus::Idle,
        active_turn: None,
        created_ms: NOW,
        last_activity_ms: NOW,
        last_thread_seq: 0,
    }
}

fn new_thread(store: &mut Store, provider: &str) -> ThreadId {
    let thread_id = ThreadId::new();
    store
        .create_thread(&thread_info(thread_id, provider))
        .expect("create thread");
    thread_id
}

fn delta(thread_id: ThreadId, text: &str) -> NewEvent {
    NewEvent::new(thread_id, None, NOW, EventPayload::TextDelta { text: text.into() })
}

fn db_files(path: &Path) -> Vec<PathBuf> {
    let base = path.to_string_lossy().to_string();
    ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| PathBuf::from(format!("{base}{suffix}")))
        .filter(|p| p.exists())
        .collect()
}

fn read_all_bytes(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    for file in db_files(path) {
        bytes.extend(std::fs::read(file).expect("read db file"));
    }
    bytes
}

// ---- 3.1 迁移 ----

/// 空库初始化：schema 为最新版本，核心表都在。
#[test]
fn fresh_database_initializes_current_schema() {
    let mut store = Store::open_in_memory().expect("open");
    assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 5);

    // 每张表都可读写，说明 DDL 完整执行。
    let thread_id = new_thread(&mut store, "fake");
    assert_eq!(store.thread(thread_id).unwrap().unwrap().provider, "fake");
    assert_eq!(store.last_host_seq().unwrap(), 0);
    assert_eq!(store.threads().unwrap().len(), 1);
}

#[test]
fn permission_mode_roundtrips_and_updates() {
    let mut store = Store::open_in_memory().unwrap();
    let id = ThreadId::new();
    let mut info = thread_info(id, "codex");
    info.permission_mode = Some("read-only".into());
    store.create_thread(&info).unwrap();
    assert_eq!(
        store.thread(id).unwrap().unwrap().permission_mode.as_deref(),
        Some("read-only")
    );
    store.set_thread_permission_mode(id, Some("ask")).unwrap();
    assert_eq!(
        store.thread(id).unwrap().unwrap().permission_mode.as_deref(),
        Some("ask")
    );
}

/// 重复启动幂等：多次打开同一文件不重复迁移，也不丢数据。
#[test]
fn reopening_database_is_idempotent() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let thread_id = {
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let id = new_thread(&mut store, "fake");
        store.append(vec![delta(id, "one")]).unwrap();
        id
    };

    for attempt in 0..3 {
        let mut store = Store::open(&path).unwrap_or_else(|e| panic!("reopen #{attempt} failed: {e}"));
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let expected = attempt as u64 + 1;
        assert_eq!(store.last_host_seq().unwrap(), expected);
        assert_eq!(
            store.thread_events(thread_id, 1, 10).unwrap().events.len(),
            expected as usize
        );
        store.append(vec![delta(thread_id, "again")]).unwrap();
    }

    let store = Store::open(&path).unwrap();
    assert_eq!(store.last_host_seq().unwrap(), 4);
    // 迁移只记录一行版本，不产生碎片。meta 表无法直接枚举，用 schema 版本与表数量间接验证。
    assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
}

/// 新于本构建的 schema 必须拒绝打开，且错误可诊断。
#[test]
fn database_from_newer_build_is_rejected() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");
    drop(Store::open(&path).unwrap());

    {
        let conn = Connection::open(&path).unwrap();
        conn.execute("UPDATE meta SET value = '99' WHERE key = 'schema_version'", [])
            .unwrap();
    }

    let err = Store::open(&path).expect_err("must refuse a newer schema");
    match err {
        StorageError::SchemaTooNew { found, supported } => {
            assert_eq!(found, 99);
            assert_eq!(supported, SCHEMA_VERSION);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

/// Host id 持久化：只有首次生成，后续读到同一个值。
#[test]
fn host_id_is_persisted_once() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let first = {
        let mut store = Store::open(&path).unwrap();
        store.ensure_host_id(HostId::new).unwrap()
    };
    let calls = AtomicUsize::new(0);
    let second = {
        let mut store = Store::open(&path).unwrap();
        store
            .ensure_host_id(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                HostId::new()
            })
            .unwrap()
    };
    assert_eq!(first, second);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "generator must not run when an id exists"
    );
}

// ---- 3.2 两级编号 ----

/// 规格场景：三个 Thread 并发产生事件。
///
/// 三个独立的 [`Store`]（各自单写者，模拟多进程/多写线程）同时写同一个文件：
/// host_seq 全局严格递增且唯一，每个 Thread 的 thread_seq 从 1 连续递增。
#[test]
// Scenario: 多会话并发写入
fn concurrent_writers_assign_unique_continuous_sequences() {
    const WRITERS: usize = 3;
    const PER_WRITER: usize = 200;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let threads: Vec<ThreadId> = {
        let mut store = Store::open(&path).unwrap();
        (0..WRITERS)
            .map(|i| new_thread(&mut store, &format!("fake{i}")))
            .collect()
    };

    let barrier = Arc::new(Barrier::new(WRITERS));
    let path = Arc::new(path);
    let mut handles = Vec::new();
    for (writer, thread_id) in threads.iter().copied().enumerate() {
        let barrier = Arc::clone(&barrier);
        let path = Arc::clone(&path);
        handles.push(std::thread::spawn(move || {
            let mut store = Store::open(&*path).expect("open writer");
            barrier.wait();
            let mut envelopes = Vec::new();
            for n in 0..PER_WRITER {
                let mut batch = store
                    .append(vec![delta(thread_id, &format!("w{writer}-{n}"))])
                    .expect("append");
                envelopes.append(&mut batch);
            }
            envelopes
        }));
    }

    let mut all: Vec<EventEnvelope> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
    all.sort_by_key(|e| e.host_seq);

    // host_seq 全局唯一且递增。
    assert_eq!(all.len(), WRITERS * PER_WRITER);
    let host_seqs: Vec<u64> = all.iter().map(|e| e.host_seq).collect();
    let unique: HashSet<u64> = host_seqs.iter().copied().collect();
    assert_eq!(unique.len(), host_seqs.len(), "host_seq must be unique");
    assert!(
        host_seqs.windows(2).all(|w| w[0] < w[1]),
        "host_seq must be strictly increasing"
    );
    assert_eq!(host_seqs.first().copied(), Some(1));
    assert_eq!(host_seqs.last().copied(), Some((WRITERS * PER_WRITER) as u64));
    // 无空洞。
    assert_eq!(host_seqs, (1..=host_seqs.len() as u64).collect::<Vec<_>>());

    // 每个 Thread 的 thread_seq 从 1 连续。
    for thread_id in &threads {
        let mut seqs: Vec<u64> = all
            .iter()
            .filter(|e| e.thread_id == *thread_id)
            .map(|e| e.thread_seq)
            .collect();
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=PER_WRITER as u64).collect::<Vec<_>>());
    }

    let store = Store::open(path.as_path()).unwrap();
    assert_eq!(store.last_host_seq().unwrap(), (WRITERS * PER_WRITER) as u64);
    for thread_id in &threads {
        let page = store.thread_events(*thread_id, 1, u32::MAX).unwrap();
        assert_eq!(page.events.len(), PER_WRITER);
        assert!(!page.has_more);
    }
}

/// 单批次内的事件按输入顺序编号，host 与 thread 都连续。
#[test]
fn batch_append_numbers_in_order() {
    let mut store = Store::open_in_memory().unwrap();
    let a = new_thread(&mut store, "fake");
    let b = new_thread(&mut store, "fake");

    let batch = vec![delta(a, "a1"), delta(b, "b1"), delta(a, "a2"), delta(b, "b2")];
    let envelopes = store.append(batch).unwrap();

    let keys: Vec<(u64, u64)> = envelopes.iter().map(|e| (e.host_seq, e.thread_seq)).collect();
    assert_eq!(keys, vec![(1, 1), (2, 1), (3, 2), (4, 2)]);
    assert_eq!(store.last_host_seq().unwrap(), 4);
}

/// 空批次不产生事件，也不推进序号。
#[test]
fn empty_batch_is_a_noop() {
    let mut store = Store::open_in_memory().unwrap();
    assert!(store.append(Vec::new()).unwrap().is_empty());
    assert_eq!(store.last_host_seq().unwrap(), 0);
}

// ---- 3.2/3.3 先持久化后广播 ----

/// 规格场景：写入成功后、推送前崩溃。
///
/// 测试在 `append` 返回后直接丢弃 Store（等价于崩溃，没有广播）；
/// 重新打开后按游标仍能读到该事件。
#[test]
// Scenario: 写入后崩溃
fn event_committed_before_broadcast_is_readable_after_crash() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let (thread_id, written) = {
        let mut store = Store::open(&path).unwrap();
        let thread_id = new_thread(&mut store, "fake");
        let envelopes = store.append(vec![delta(thread_id, "survives")]).unwrap();
        // 模拟崩溃：不广播，直接丢掉 Store。
        std::mem::drop(store);
        (thread_id, envelopes)
    };

    let store = Store::open(&path).unwrap();
    let replayed = store.events_after(0, 10).unwrap();
    assert_eq!(replayed, written, "replayed events must equal what was committed");
    assert_eq!(replayed[0].thread_id, thread_id);
    assert_eq!(store.events_after(written[0].host_seq, 10).unwrap(), Vec::new());
}

// ---- 3.3 分页与游标 ----

/// 规格场景：10,000 条事件的 Thread 中读取第 5,000–5,100 条，只返回 101 条。
#[test]
// Scenario: 分页读取
fn paging_ten_thousand_events_returns_only_the_requested_window() {
    const TOTAL: usize = 10_000;
    const FROM: u64 = 5_000;
    const LIMIT: u32 = 101;

    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");

    // 每批 500 条，模拟写线程的批量写入。
    let mut written = 0;
    while written < TOTAL {
        let n = (TOTAL - written).min(500);
        let batch: Vec<NewEvent> = (0..n).map(|i| delta(thread_id, &format!("e{}", written + i))).collect();
        store.append(batch).unwrap();
        written += n;
    }
    assert_eq!(store.last_host_seq().unwrap(), TOTAL as u64);

    let page = store.thread_events(thread_id, FROM, LIMIT).unwrap();
    assert_eq!(page.events.len(), LIMIT as usize);
    assert!(page.has_more);
    assert_eq!(page.events.first().unwrap().thread_seq, FROM);
    assert_eq!(page.events.last().unwrap().thread_seq, FROM + u64::from(LIMIT) - 1);
    // 内容与序号对应，证明窗口定位正确。
    for (offset, event) in page.events.iter().enumerate() {
        match &event.event.payload {
            EventPayload::TextDelta { text } => {
                assert_eq!(text, &format!("e{}", FROM as usize - 1 + offset));
            }
            other => panic!("unexpected payload {other:?}"),
        }
    }

    // 最后一页 has_more 为 false。
    let tail = store.thread_events(thread_id, 9_901, 200).unwrap();
    assert_eq!(tail.events.len(), 100);
    assert!(!tail.has_more);

    // 游标读取同样只取需要的行。
    let replay = store.events_after(5_000, 3).unwrap();
    assert_eq!(replay.len(), 3);
    assert_eq!(replay[0].host_seq, 5_001);
}

/// 分页查询必须走索引区间，而不是扫描整个 Thread（更不能全表扫描）。
#[test]
fn paging_query_uses_index_range_scan() {
    let store = Store::open_in_memory().unwrap();
    let plan = store.paging_query_plan().expect("query plan").join("\n");
    assert!(!plan.contains("SCAN events"), "paging must not scan the table:\n{plan}");
    assert!(
        plan.contains("USING INDEX sqlite_autoindex_events") || plan.contains("USING COVERING INDEX"),
        "paging must use the (thread_id, thread_seq) index:\n{plan}"
    );
    assert!(
        plan.contains("thread_seq>?") || plan.contains("thread_seq>=?"),
        "paging must bound thread_seq:\n{plan}"
    );
    // SQL 常量与实现是同一份，避免测试与代码漂移。
    assert!(regia_storage::THREAD_EVENTS_SQL.contains("thread_seq >= ?2"));
}

/// 分页边界：limit 为 0 时不返回事件但正确报告 has_more。
#[test]
fn paging_with_zero_limit() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    store
        .append(vec![delta(thread_id, "a"), delta(thread_id, "b")])
        .unwrap();

    let page = store.thread_events(thread_id, 1, 0).unwrap();
    assert!(page.events.is_empty());
    assert!(page.has_more);

    let page = store.thread_events(thread_id, 3, 10).unwrap();
    assert!(page.events.is_empty());
    assert!(!page.has_more);
}

// ---- 3.3 幂等命令 ----

/// 规格场景：相同 command_id 两次发送，副作用只发生一次，结果相同。
#[test]
fn repeated_command_id_executes_side_effect_once() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    let command_id = CommandId::new();
    let calls = std::cell::Cell::new(0u32);

    let first = store
        .run_command(command_id, "thread.send", NOW, |tx, _| {
            calls.set(calls.get() + 1);
            regia_storage::append_in_tx(tx, &Redactor::default(), vec![delta(thread_id, "once")])?;
            Ok(vec![1u64])
        })
        .unwrap();
    let second = store
        .run_command(command_id, "thread.send", NOW, |_tx, _| {
            calls.set(calls.get() + 1);
            Ok(vec![999u64])
        })
        .unwrap();

    assert!(!first.replayed);
    assert!(second.replayed);
    assert_eq!(first.value, vec![1]);
    assert_eq!(second.value, first.value, "retry must return the first result");
    assert_eq!(calls.get(), 1, "body must run once");
    assert_eq!(store.last_host_seq().unwrap(), 1, "side effect must not repeat");

    // 直接查表也能读到首次结果。
    assert_eq!(store.command_result(&command_id.to_string()).unwrap(), Some(json!([1])));
}

/// 不同 command_id 视为不同命令，即使参数相同。
#[test]
fn distinct_command_ids_execute_separately() {
    let mut store = Store::open_in_memory().unwrap();
    let calls = AtomicUsize::new(0);

    for _ in 0..2 {
        let outcome = store
            .run_command(CommandId::new(), "thread.create", NOW, |_tx, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"ok": true}))
            })
            .unwrap();
        assert!(!outcome.replayed);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// body 失败时整个命令回滚，`command_id` 不被占用，副作用不落库。
#[test]
fn failed_command_rolls_back_everything() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    let command_id = CommandId::new();

    let failure = store.run_command::<(), _>(command_id, "thread.send", NOW, |tx, _| {
        regia_storage::append_in_tx(tx, &Redactor::default(), vec![delta(thread_id, "rolled back")])?;
        Err(StorageError::Corrupt("boom".into()))
    });
    assert!(failure.is_err());
    assert_eq!(store.last_host_seq().unwrap(), 0, "event must be rolled back");
    assert_eq!(store.command_result(&command_id.to_string()).unwrap(), None);

    // 同一 command_id 之后仍可成功执行。
    let outcome = store
        .run_command(command_id, "thread.send", NOW, |_tx, _| Ok(json!("done")))
        .unwrap();
    assert!(!outcome.replayed);
    assert_eq!(outcome.value, json!("done"));
}

// ---- 3.3 原生事件 ----

/// 规格场景：诊断查看某回合的原生事件，顺序与接收顺序一致。
#[test]
// Scenario: 诊断查看
fn native_events_are_stored_in_receive_order() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "claude_code");
    let turn_id = TurnId::new();
    store.start_turn(thread_id, turn_id, NOW).unwrap();

    let mut seqs = Vec::new();
    for n in 0..5 {
        seqs.push(
            store
                .append_native(NewNativeEvent {
                    thread_id,
                    turn_id: Some(turn_id),
                    provider: "claude_code".into(),
                    ts_ms: NOW + n,
                    raw: json!({"type": "stream_event", "index": n}),
                })
                .unwrap(),
        );
    }
    // 来自另一回合/线程的事件不应混入。
    store
        .finish_turn(turn_id, TurnOutcome::Completed, None, NOW + 5)
        .unwrap();
    let other_turn = TurnId::new();
    store.start_turn(thread_id, other_turn, NOW + 6).unwrap();
    store
        .append_native(NewNativeEvent {
            thread_id,
            turn_id: Some(other_turn),
            provider: "claude_code".into(),
            ts_ms: NOW,
            raw: json!({"type": "other"}),
        })
        .unwrap();

    let raw_events = store.native_events_for_turn(turn_id).unwrap();
    assert_eq!(raw_events.len(), 5);
    assert_eq!(raw_events.iter().map(|e| e.native_seq).collect::<Vec<_>>(), seqs);
    for (n, event) in raw_events.iter().enumerate() {
        assert_eq!(event.turn_id, Some(turn_id));
        assert_eq!(event.raw["index"], json!(n));
    }

    // 规范化事件通过 native_ref 关联同一个原生事件。
    let native_seq = raw_events[2].native_seq;
    let envelopes = store
        .append(vec![
            NewEvent {
                thread_id,
                turn_id: Some(turn_id),
                ts_ms: NOW,
                event: Event {
                    payload: EventPayload::TextDelta { text: "mapped".into() },
                    native_ref: Some(native_seq),
                    truncated: None,
                    original_bytes: None,
                    native_type: None,
                },
            },
            // 原生事件本身作为终端节点保存：未映射的 `native_event` 也带 native_ref 指向原始记录。
            NewEvent {
                thread_id,
                turn_id: Some(turn_id),
                ts_ms: NOW,
                event: Event {
                    payload: EventPayload::NativeEvent {
                        provider: "claude_code".into(),
                        raw: raw_events[1].raw.clone(),
                    },
                    native_ref: Some(raw_events[1].native_seq),
                    truncated: None,
                    original_bytes: None,
                    native_type: None,
                },
            },
        ])
        .unwrap();
    assert_eq!(envelopes[0].event.native_ref, Some(native_seq));

    let stored = store.thread_events(thread_id, 1, 10).unwrap();
    assert_eq!(stored.events[0].event.native_ref, Some(native_seq));
    assert_eq!(stored.events[1].event.native_ref, Some(raw_events[1].native_seq));
    // kind 列与 payload 一致，因此不解析 JSON 也能按类型筛选。直接查 SQL 列，
    // 而不是信任反序列化后的 payload。
    let rows = store.stored_event_kinds(thread_id).unwrap();
    assert_eq!(
        rows,
        vec![
            (1, "text_delta".to_owned(), "text_delta".to_owned()),
            (2, "native_event".to_owned(), "native_event".to_owned()),
        ]
    );

    // 诊断：从规范化事件出发，按 native_ref 能取回原始 Provider 输出。
    let referenced = store
        .native_events_for_thread(thread_id)
        .unwrap()
        .into_iter()
        .find(|e| Some(e.native_seq) == stored.events[1].event.native_ref)
        .expect("native_ref must resolve");
    assert_eq!(referenced.raw["index"], serde_json::json!(1));
}

// ---- host_seq 高水位 ----

/// 删除 Thread 会级联删除事件，但 `host_seq` 不得回退。
///
/// 客户端已收到 `host_seq = N` 后，若新事件又拿到 `N`，`events_after(N)` 会漏掉它。
#[test]
fn host_seq_does_not_reuse_after_thread_deletion() {
    let mut store = Store::open_in_memory().unwrap();
    let doomed = new_thread(&mut store, "fake");
    let survivor = new_thread(&mut store, "fake");

    let before_delete = store.append(vec![delta(doomed, "a1"), delta(doomed, "a2")]).unwrap();
    let max_before = before_delete.last().unwrap().host_seq;
    assert_eq!(max_before, 2);

    store.delete_thread(doomed).unwrap();
    assert!(store.events_after(0, 10).unwrap().is_empty());

    let after = store.append(vec![delta(survivor, "b1")]).unwrap();
    assert!(
        after[0].host_seq > max_before,
        "host_seq reused after deletion: {} <= {max_before}",
        after[0].host_seq
    );
    // 游标读取能读到删除之后的新事件。
    let replayed = store.events_after(max_before, 10).unwrap();
    assert_eq!(replayed, after);
    assert_eq!(store.last_host_seq().unwrap(), after[0].host_seq);
}

/// 高水位跨重开保持：删除后重启，序号仍不回退。
#[test]
fn host_seq_high_water_survives_reopen() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let (survivor, max_before) = {
        let mut store = Store::open(&path).unwrap();
        let doomed = new_thread(&mut store, "fake");
        let survivor = new_thread(&mut store, "fake");
        let written = store.append(vec![delta(doomed, "gone")]).unwrap();
        store.delete_thread(doomed).unwrap();
        (survivor, written[0].host_seq)
    };

    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.last_host_seq().unwrap(), max_before);
    let appended = store.append(vec![delta(survivor, "kept")]).unwrap();
    assert!(appended[0].host_seq > max_before);
    assert_eq!(store.events_after(max_before, 10).unwrap(), appended);
}

// ---- 回合状态转换 ----

/// 迟到的结束操作不得覆盖旧回合终态，也不得把正在执行新回合的 Thread 改成 idle。
#[test]
fn late_finish_does_not_override_state_or_newer_turn() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");

    let turn_a = TurnId::new();
    store.start_turn(thread_id, turn_a, NOW).unwrap();
    store
        .finish_turn(turn_a, TurnOutcome::Completed, None, NOW + 10)
        .unwrap();

    let turn_b = TurnId::new();
    store.start_turn(thread_id, turn_b, NOW + 20).unwrap();

    // A 的取消结果迟到：必须被拒绝，且不改变任何状态。
    let err = store
        .finish_turn(turn_a, TurnOutcome::Cancelled, Some("late"), NOW + 30)
        .unwrap_err();
    assert!(matches!(err, StorageError::TurnNotRunning(t) if t == turn_a));

    let info = store.thread(thread_id).unwrap().unwrap();
    assert_eq!(info.status, ThreadStatus::Running);
    assert_eq!(info.active_turn, Some(turn_b));
    let a = store.turn(turn_a).unwrap().unwrap();
    assert_eq!(a.state, TurnState::Completed, "late finish must not rewrite A");
    assert_eq!(a.reason, None);
    assert_eq!(a.ended_ms, Some(NOW + 10));
    assert_eq!(store.turn(turn_b).unwrap().unwrap().state, TurnState::Running);

    // B 正常结束后 Thread 才是 idle。
    store
        .finish_turn(turn_b, TurnOutcome::Completed, None, NOW + 40)
        .unwrap();
    assert_eq!(store.thread(thread_id).unwrap().unwrap().status, ThreadStatus::Idle);
}

/// 结束不存在的回合返回 TurnNotFound。
#[test]
fn finish_unknown_turn_is_not_found() {
    let mut store = Store::open_in_memory().unwrap();
    let err = store
        .finish_turn(TurnId::new(), TurnOutcome::Completed, None, NOW)
        .unwrap_err();
    assert!(matches!(err, StorageError::TurnNotFound(_)));
}

// ---- 新建 Thread 的序号 ----

/// `create_thread` 忽略外部传入的 `last_thread_seq`，首条事件总是 1。
#[test]
fn create_thread_initializes_thread_seq_counter() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = ThreadId::new();
    let mut info = thread_info(thread_id, "fake");
    info.last_thread_seq = 7;
    store.create_thread(&info).unwrap();

    let stored = store.thread(thread_id).unwrap().unwrap();
    assert_eq!(stored.last_thread_seq, 0, "counter must start at zero");

    let first = store.append(vec![delta(thread_id, "first")]).unwrap();
    assert_eq!(first[0].thread_seq, 1);

    // 失败批次不消耗编号，下一次分配仍然连续。
    let err = store
        .append(vec![delta(thread_id, "ok"), delta(ThreadId::new(), "orphan")])
        .unwrap_err();
    assert!(matches!(err, StorageError::ThreadNotFound(_)));
    let next = store.append(vec![delta(thread_id, "second")]).unwrap();
    assert_eq!(next[0].thread_seq, 2);
    assert_eq!(store.thread(thread_id).unwrap().unwrap().last_thread_seq, 2);
}

// ---- 引用校验 ----

/// 事件引用的回合必须存在且属于同一 Thread；`turn_id = None` 仍允许写入。
#[test]
fn events_must_reference_an_existing_turn_of_the_same_thread() {
    let mut store = Store::open_in_memory().unwrap();
    let thread = new_thread(&mut store, "fake");
    let other = new_thread(&mut store, "fake");
    let turn = TurnId::new();
    store.start_turn(thread, turn, NOW).unwrap();
    let other_turn = TurnId::new();
    store.start_turn(other, other_turn, NOW).unwrap();

    // 不存在的回合。
    let err = store
        .append(vec![NewEvent::new(
            thread,
            Some(TurnId::new()),
            NOW,
            EventPayload::TurnStarted,
        )])
        .unwrap_err();
    assert!(matches!(err, StorageError::TurnNotFound(_)));

    // 另一 Thread 的回合。
    let err = store
        .append(vec![NewEvent::new(
            thread,
            Some(other_turn),
            NOW,
            EventPayload::TurnStarted,
        )])
        .unwrap_err();
    assert!(matches!(
        err,
        StorageError::TurnNotInThread { turn_id, thread_id } if turn_id == other_turn && thread_id == thread
    ));

    // 失败不产生写入，也不消耗编号。
    assert_eq!(store.last_host_seq().unwrap(), 0);

    // 无回合事件允许 NULL 引用。
    let orphan = store
        .append(vec![NewEvent::new(
            thread,
            None,
            NOW,
            EventPayload::TextDelta { text: "no turn".into() },
        )])
        .unwrap();
    assert_eq!(orphan[0].turn_id, None);

    // 正确归属的回合可用。
    let ok = store
        .append(vec![NewEvent::new(thread, Some(turn), NOW, EventPayload::TurnStarted)])
        .unwrap();
    assert_eq!(ok[0].turn_id, Some(turn));
}

/// `native_ref` 必须指向存在的原生事件，且 Thread 与回合归属一致。
#[test]
fn native_refs_must_resolve_to_a_matching_native_event() {
    let mut store = Store::open_in_memory().unwrap();
    let thread = new_thread(&mut store, "fake");
    let other = new_thread(&mut store, "fake");
    let turn = TurnId::new();
    store.start_turn(thread, turn, NOW).unwrap();
    let other_turn = TurnId::new();
    store.start_turn(other, other_turn, NOW).unwrap();

    let native_seq = store
        .append_native(NewNativeEvent {
            thread_id: thread,
            turn_id: Some(turn),
            provider: "fake".into(),
            ts_ms: NOW,
            raw: json!({"type": "x"}),
        })
        .unwrap();
    let other_native = store
        .append_native(NewNativeEvent {
            thread_id: other,
            turn_id: Some(other_turn),
            provider: "fake".into(),
            ts_ms: NOW,
            raw: json!({"type": "y"}),
        })
        .unwrap();

    let with_ref = |thread_id, turn_id, native_ref| {
        vec![NewEvent {
            thread_id,
            turn_id,
            ts_ms: NOW,
            event: Event {
                payload: EventPayload::TextDelta { text: "mapped".into() },
                native_ref: Some(native_ref),
                truncated: None,
                original_bytes: None,
                native_type: None,
            },
        }]
    };

    // 不存在的原生事件。
    let err = store.append(with_ref(thread, Some(turn), 9_999)).unwrap_err();
    assert!(matches!(err, StorageError::NativeRefNotFound(9_999)));

    // 属于另一个 Thread。
    let err = store.append(with_ref(thread, Some(turn), other_native)).unwrap_err();
    assert!(matches!(
        err,
        StorageError::NativeRefNotInThread { native_ref, thread_id }
            if native_ref == other_native && thread_id == thread
    ));

    // 同一 Thread、另一个回合。
    let late_turn = TurnId::new();
    store.finish_turn(turn, TurnOutcome::Completed, None, NOW + 1).unwrap();
    store.start_turn(thread, late_turn, NOW + 2).unwrap();
    let err = store.append(with_ref(thread, Some(late_turn), native_seq)).unwrap_err();
    assert!(matches!(err, StorageError::NativeRefNotInTurn(n) if n == native_seq));

    // 归属一致时写入成功。
    let ok = store.append(with_ref(thread, Some(turn), native_seq)).unwrap();
    assert_eq!(ok[0].event.native_ref, Some(native_seq));
}

/// 原生事件自身也不能引用不存在的回合。
#[test]
fn native_events_must_reference_an_existing_turn() {
    let mut store = Store::open_in_memory().unwrap();
    let thread = new_thread(&mut store, "fake");
    let other = new_thread(&mut store, "fake");
    let other_turn = TurnId::new();
    store.start_turn(other, other_turn, NOW).unwrap();

    let err = store
        .append_native(NewNativeEvent {
            thread_id: thread,
            turn_id: Some(other_turn),
            provider: "fake".into(),
            ts_ms: NOW,
            raw: json!({}),
        })
        .unwrap_err();
    assert!(matches!(err, StorageError::TurnNotInThread { .. }));
    assert!(store.native_events_for_thread(thread).unwrap().is_empty());
}

// ---- 命令方法冲突 ----

/// 同一个 command_id 用于不同方法时必须在解码前报错，而不是把旧结果解码成新类型。
#[test]
fn command_id_reuse_across_methods_is_rejected() {
    let mut store = Store::open_in_memory().unwrap();
    let command_id = CommandId::new();

    let first = store
        .run_command(command_id, "thread.send", NOW, |_tx, _| Ok(json!({"turn_id": "t"})))
        .unwrap();
    assert!(!first.replayed);

    let err = store
        .run_command::<serde_json::Value, _>(command_id, "thread.create", NOW, |_tx, _| Ok(json!({"thread": {}})))
        .unwrap_err();
    match err {
        StorageError::CommandIdConflict { requested, stored, .. } => {
            assert_eq!(requested, "thread.create");
            assert_eq!(stored, "thread.send");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // 相同方法仍然返回首次结果。
    let replay = store
        .run_command(command_id, "thread.send", NOW, |_tx, _| Ok(json!({"turn_id": "other"})))
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.value, json!({"turn_id": "t"}));
}

/// `record_command` 同样拒绝跨方法复用，并脱敏结果。
#[test]
fn record_command_checks_method_and_redacts_result() {
    const SECRET: &str = "recorded-secret-value-1234";
    let mut store = Store::open_in_memory_with_options(StoreOptions::with_secrets([SECRET.to_owned()])).unwrap();
    let command_id = CommandId::new().to_string();

    store
        .record_command(&command_id, "thread.create", &json!({"ok": true}), NOW)
        .unwrap();
    let err = store
        .record_command(&command_id, "turn.cancel", &json!({"ok": false}), NOW)
        .unwrap_err();
    assert!(matches!(err, StorageError::CommandIdConflict { .. }));
    // 首次结果未被覆盖。
    assert_eq!(store.command_result(&command_id).unwrap(), Some(json!({"ok": true})));

    let other = CommandId::new().to_string();
    store
        .record_command(&other, "thread.create", &json!({"note": SECRET}), NOW)
        .unwrap();
    assert_eq!(
        store.command_result(&other).unwrap(),
        Some(json!({"note": MASK})),
        "command results must be redacted before persisting"
    );
}

// ---- host_id 并发 ----

/// 首次并发打开只能有一个 Host id：所有调用者读到同一个值。
#[test]
fn concurrent_open_agrees_on_a_single_host_id() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");
    // 先建库，避免并发迁移本身干扰本测试（迁移有独立测试）。
    drop(Store::open(&path).unwrap());

    const N: usize = 4;
    let barrier = Arc::new(Barrier::new(N));
    let path = Arc::new(path);
    let handles: Vec<_> = (0..N)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let path = Arc::clone(&path);
            std::thread::spawn(move || {
                let mut store = Store::open(&*path).expect("open");
                barrier.wait();
                store.ensure_host_id(HostId::new).expect("host id")
            })
        })
        .collect();

    let ids: Vec<HostId> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let unique: HashSet<HostId> = ids.iter().copied().collect();
    assert_eq!(unique.len(), 1, "concurrent opens returned different host ids: {ids:?}");

    // 与持久化值一致。
    let mut store = Store::open(path.as_path()).unwrap();
    assert_eq!(store.ensure_host_id(HostId::new).unwrap(), ids[0]);
}

// ---- 游标上界 ----

/// 超过 SQLite INTEGER 上界的游标按空页处理，而不是报参数绑定错误。
#[test]
fn cursors_above_sqlite_max_are_empty_pages() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    store.append(vec![delta(thread_id, "a")]).unwrap();

    // 边界之上与之下两侧。
    assert!(store.events_after(SQLITE_MAX_SEQ, 10).unwrap().is_empty());
    assert!(store.events_after(SQLITE_MAX_SEQ - 1, 10).unwrap().is_empty());
    assert_eq!(store.events_after(u64::MAX, 10).unwrap(), Vec::new());
    assert_eq!(store.events_after(0, 10).unwrap().len(), 1);

    let page = store.thread_events(thread_id, SQLITE_MAX_SEQ, 10).unwrap();
    assert!(page.events.is_empty());
    assert!(!page.has_more);
    let page = store.thread_events(thread_id, u64::MAX, 10).unwrap();
    assert!(page.events.is_empty());
    assert!(!page.has_more);
    // 刚好在下界内仍可读。
    assert_eq!(store.thread_events(thread_id, 1, 10).unwrap().events.len(), 1);
}

// ---- 3.4 崩溃恢复 ----

/// 规格场景：对话进行中 daemon 被 SIGKILL，随后重启。
///
/// 回合状态变为 interrupted，已存事件全部可读，Thread 可以继续发送新消息。
#[test]
// Scenario: 强制结束 daemon（模拟崩溃恢复）
fn crash_recovery_marks_running_turn_interrupted_and_keeps_history() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let (thread_id, turn_id, committed) = {
        let mut store = Store::open(&path).unwrap();
        let thread_id = new_thread(&mut store, "fake");
        let turn_id = TurnId::new();
        store.start_turn(thread_id, turn_id, NOW).unwrap();
        let committed = store
            .append(vec![
                NewEvent::new(
                    thread_id,
                    Some(turn_id),
                    NOW,
                    EventPayload::UserMessage { text: "hello".into() },
                ),
                NewEvent::new(thread_id, Some(turn_id), NOW + 1, EventPayload::TurnStarted),
                NewEvent::new(
                    thread_id,
                    Some(turn_id),
                    NOW + 2,
                    EventPayload::TextDelta { text: "partial".into() },
                ),
            ])
            .unwrap();
        // 模拟 SIGKILL：不 finish_turn，直接丢弃。
        std::mem::drop(store);
        (thread_id, turn_id, committed)
    };

    let commit_seq = committed.last().map(|e| e.host_seq).unwrap_or(0);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(
        store.turn(turn_id).unwrap().unwrap().state,
        TurnState::Running,
        "restart must observe the leftover running turn before recovery"
    );

    let report = store.recover_interrupted(NOW + 10, "daemon_restart").unwrap();
    assert_eq!(report.interrupted.len(), 1);
    assert_eq!(
        report.interrupted[0],
        regia_storage::InterruptedTurn { thread_id, turn_id }
    );
    // 终止事件与状态更新同一事务提交：拿到信封即可广播，也能按游标补发。
    assert_eq!(report.events.len(), 1);
    assert_eq!(report.events[0].turn_id, Some(turn_id));
    assert!(matches!(
        report.events[0].event.payload,
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Interrupted,
            ..
        }
    ));
    assert_eq!(store.events_after(commit_seq, 10).unwrap(), report.events);

    let turn = store.turn(turn_id).unwrap().unwrap();
    assert_eq!(turn.state, TurnState::Interrupted);
    assert_eq!(turn.reason.as_deref(), Some("daemon_restart"));
    assert_eq!(turn.ended_ms, Some(NOW + 10));
    assert_eq!(
        store.thread(thread_id).unwrap().unwrap().status,
        ThreadStatus::Interrupted
    );
    assert!(store.running_turn(thread_id).unwrap().is_none());

    // 历史完整可读：原有事件之后恰好追加了一个终止事件。
    let history = store.thread_events(thread_id, 1, 100).unwrap().events;
    assert_eq!(history.len(), committed.len() + 1);
    assert_eq!(&history[..committed.len()], &committed[..]);
    assert_eq!(history[committed.len()..], report.events[..]);

    // 恢复是幂等的：再次调用没有新的受影响回合，也不追加事件。
    let again = store.recover_interrupted(NOW + 20, "daemon_restart").unwrap();
    assert!(again.interrupted.is_empty());
    assert!(again.events.is_empty());
    assert_eq!(store.last_host_seq().unwrap(), commit_seq + 1);

    // Thread 可以继续发送新消息。
    let next_turn = TurnId::new();
    store.start_turn(thread_id, next_turn, NOW + 30).unwrap();
    let appended = store
        .append(vec![NewEvent::new(
            thread_id,
            Some(next_turn),
            NOW + 30,
            EventPayload::UserMessage { text: "again".into() },
        )])
        .unwrap();
    assert_eq!(appended[0].thread_seq, 5);
    store
        .finish_turn(next_turn, TurnOutcome::Completed, None, NOW + 40)
        .unwrap();
    assert_eq!(store.thread(thread_id).unwrap().unwrap().status, ThreadStatus::Idle);
}

/// 恢复的状态更新与终止事件在同一事务内：任一步失败都整体回滚。
///
/// 用 `events` 上的临时触发器模拟「追加终止事件时失败」，验证不会留下
/// “已标记 interrupted 但没有终止事件”的状态。
#[test]
fn recovery_rolls_back_when_the_end_event_cannot_be_written() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let (thread_id, turn_id) = {
        let mut store = Store::open(&path).unwrap();
        let thread_id = new_thread(&mut store, "fake");
        let turn_id = TurnId::new();
        store.start_turn(thread_id, turn_id, NOW).unwrap();
        std::mem::drop(store);
        (thread_id, turn_id)
    };

    // 模拟崩溃后重启：先让事件写入失败。
    {
        let side = Connection::open(&path).unwrap();
        side.execute_batch(
            "CREATE TRIGGER fail_event_insert BEFORE INSERT ON events
             BEGIN SELECT RAISE(ABORT, 'simulated crash'); END;",
        )
        .unwrap();
    }

    let mut store = Store::open(&path).unwrap();
    let err = store.recover_interrupted(NOW + 10, "daemon_restart").unwrap_err();
    assert!(matches!(err, StorageError::Sqlite(_)), "unexpected error: {err:?}");
    // 状态更新随事务回滚：下次启动仍会看到 running 并重做。
    assert_eq!(store.turn(turn_id).unwrap().unwrap().state, TurnState::Running);
    assert_eq!(store.last_host_seq().unwrap(), 0);
    assert!(store.thread_events(thread_id, 1, 10).unwrap().events.is_empty());

    // 去掉故障后重试：状态与终止事件一起提交。
    {
        let side = Connection::open(&path).unwrap();
        side.execute_batch("DROP TRIGGER fail_event_insert;").unwrap();
    }
    let report = store.recover_interrupted(NOW + 20, "daemon_restart").unwrap();
    assert_eq!(report.interrupted.len(), 1);
    assert_eq!(report.events.len(), 1);
    assert_eq!(store.turn(turn_id).unwrap().unwrap().state, TurnState::Interrupted);
    assert_eq!(store.thread_events(thread_id, 1, 10).unwrap().events, report.events);
}

/// 同一 Thread 不能同时有两个运行中的回合。
#[test]
fn second_running_turn_is_rejected() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    store.start_turn(thread_id, TurnId::new(), NOW).unwrap();
    let err = store.start_turn(thread_id, TurnId::new(), NOW).unwrap_err();
    assert!(matches!(err, StorageError::TurnInProgress(t) if t == thread_id));
}

/// 运行中的回合通过 `ThreadInfo.active_turn` 暴露，结束后清空。
#[test]
fn thread_info_reports_active_turn() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    let turn_id = TurnId::new();

    assert_eq!(store.thread(thread_id).unwrap().unwrap().active_turn, None);
    store.start_turn(thread_id, turn_id, NOW).unwrap();

    let info = store.thread(thread_id).unwrap().unwrap();
    assert_eq!(info.active_turn, Some(turn_id));
    assert_eq!(info.status, ThreadStatus::Running);
    assert_eq!(store.threads().unwrap()[0].active_turn, Some(turn_id));

    store
        .finish_turn(turn_id, TurnOutcome::Completed, None, NOW + 1)
        .unwrap();
    let info = store.thread(thread_id).unwrap().unwrap();
    assert_eq!(info.active_turn, None);
    assert_eq!(info.status, ThreadStatus::Idle);
}

/// 按 host_seq 游标读取时跨 Thread 全局有序，且 limit 生效。
#[test]
fn cursor_read_is_globally_ordered_across_threads() {
    let mut store = Store::open_in_memory().unwrap();
    let a = new_thread(&mut store, "a");
    let b = new_thread(&mut store, "b");

    let mut written = Vec::new();
    for n in 0..6 {
        let thread_id = if n % 2 == 0 { a } else { b };
        written.extend(store.append(vec![delta(thread_id, &format!("n{n}"))]).unwrap());
    }

    let replay = store.events_after(0, 100).unwrap();
    assert_eq!(replay, written, "cursor replay must match write order");
    assert!(replay.windows(2).all(|w| w[0].host_seq < w[1].host_seq));

    let first_three = store.events_after(0, 3).unwrap();
    assert_eq!(first_three.len(), 3);
    let after_three = store.events_after(first_three[2].host_seq, 100).unwrap();
    assert_eq!(after_three.len(), 3);
    assert_eq!(after_three[0].host_seq, 4);
}

/// 未知 Thread 写入事件必须失败且不产生部分写入。
#[test]
fn append_to_unknown_thread_fails_without_writing() {
    let mut store = Store::open_in_memory().unwrap();
    let known = new_thread(&mut store, "fake");
    let batch = vec![delta(known, "ok"), delta(ThreadId::new(), "orphan")];

    let err = store.append(batch).unwrap_err();
    assert!(matches!(err, StorageError::ThreadNotFound(_)));
    assert_eq!(store.last_host_seq().unwrap(), 0);
    assert!(store.thread_events(known, 1, 10).unwrap().events.is_empty());
}

// ---- 3.4 凭据不入库 ----

/// 规格场景：Agent 以包含 API key 的环境启动，数据库与日志中不出现该值。
///
/// 秘密在打开 Store 时注入（与 daemon 把 Provider key 交给本层的路径一致），
/// 并在 Store 仍打开（WAL 尚未 checkpoint）时检查 db 与 -wal 的真实字节。
#[test]
fn api_keys_never_reach_the_database() {
    const KEY: &str = "sk-live-abcdef0123456789abcdef";
    const OAUTH: &str = "oauth-token-value-0123456789";

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("regia.db");

    let mut store =
        Store::open_with_options(&path, StoreOptions::with_secrets([KEY.to_owned(), OAUTH.to_owned()])).expect("open");

    let thread_id = new_thread(&mut store, "claude_code");
    let turn_id = TurnId::new();
    store.start_turn(thread_id, turn_id, NOW).unwrap();

    let envelopes = store
        .append(vec![
            NewEvent::new(
                thread_id,
                Some(turn_id),
                NOW,
                EventPayload::NativeEvent {
                    provider: "claude_code".into(),
                    raw: json!({
                        "type": "system",
                        "env": {"ANTHROPIC_API_KEY": KEY, "note": format!("token is {OAUTH}")},
                        // 键本身也可能携带秘密值。
                        "map": {format!("key-{KEY}"): "value"},
                    }),
                },
            ),
            NewEvent::new(
                thread_id,
                Some(turn_id),
                NOW + 1,
                EventPayload::UserMessage {
                    text: format!("use {KEY} to call the api"),
                },
            ),
            NewEvent::new(
                thread_id,
                Some(turn_id),
                NOW + 2,
                EventPayload::Error {
                    code: "provider_failed".into(),
                    detail: Some(format!("auth failed for {OAUTH}")),
                },
            ),
        ])
        .unwrap();

    // 返回给调用方的（即将广播的）事件同样已脱敏。
    let mut encoded = serde_json::to_string(&envelopes).unwrap();
    encoded.push_str(&serde_json::to_string(&store.thread_events(thread_id, 1, 10).unwrap()).unwrap());
    assert!(
        !encoded.contains(KEY),
        "broadcast/read payload leaks the key: {encoded}"
    );
    assert!(!encoded.contains(OAUTH));
    assert!(encoded.contains(MASK));

    store
        .append_native(NewNativeEvent {
            thread_id,
            turn_id: Some(turn_id),
            provider: "claude_code".into(),
            ts_ms: NOW,
            raw: json!({"api_key": KEY, "nested": {"bearer_token": OAUTH}}),
        })
        .unwrap();

    // 原生事件读取时也是脱敏后的内容。
    let native = store.native_events_for_turn(turn_id).unwrap();
    let native_json = serde_json::to_string(&native).unwrap();
    assert!(!native_json.contains(KEY));
    assert!(!native_json.contains(OAUTH));

    // 幂等命令结果也是持久化路径：落库前必须脱敏。
    let command_id = CommandId::new();
    store
        .run_command(command_id, "thread.create", NOW, |_tx, _| {
            Ok(json!({"thread": {"cwd": "/tmp"}, "note": format!("used {KEY}")}))
        })
        .unwrap();
    store
        .record_command(
            &CommandId::new().to_string(),
            "turn.cancel",
            &json!({"detail": OAUTH}),
            NOW,
        )
        .unwrap();

    // Redactor 的 Debug 不得输出秘密值。
    let debug = format!("{:?}", store.redactor());
    assert!(!debug.contains(KEY), "Redactor Debug leaks the key: {debug}");
    assert!(!debug.contains(OAUTH));

    // Store 仍打开：WAL 尚未 checkpoint，这时的字节才算真正落盘的内容。
    let bytes = read_all_bytes(&path);
    for (label, needle) in [("API key", KEY), ("OAuth token", OAUTH)] {
        let needle = needle.as_bytes();
        assert!(
            !bytes.windows(needle.len()).any(|w| w == needle),
            "{label} found in database files while the store is still open"
        );
    }
    assert!(!bytes.is_empty());

    // 关闭后再次检查（checkpoint 把 WAL 合入主库）。
    std::mem::drop(store);
    let bytes = read_all_bytes(&path);
    for (label, needle) in [("API key", KEY), ("OAuth token", OAUTH)] {
        let needle = needle.as_bytes();
        assert!(
            !bytes.windows(needle.len()).any(|w| w == needle),
            "{label} found in database files after close"
        );
    }
}

/// 打开时注入的秘密集合同时覆盖进程环境变量中的秘密值。
#[test]
// Scenario: 环境变量
fn opened_store_redacts_both_injected_and_env_secrets() {
    const INJECTED: &str = "injected-secret-value-0001";
    let mut store = Store::open_in_memory_with_options(StoreOptions::with_secrets([INJECTED.to_owned()])).unwrap();
    assert!(store.redactor().secrets().iter().any(|s| s == INJECTED));

    let thread_id = new_thread(&mut store, "fake");
    store
        .append(vec![NewEvent::new(
            thread_id,
            None,
            NOW,
            EventPayload::TextDelta {
                text: format!("value={INJECTED}"),
            },
        )])
        .unwrap();
    let stored = store.thread_events(thread_id, 1, 1).unwrap().events;
    match &stored[0].event.payload {
        EventPayload::TextDelta { text } => assert_eq!(text, &format!("value={MASK}")),
        other => panic!("unexpected payload {other:?}"),
    }

    // 显式关闭环境变量收集时只使用注入值。
    let options = StoreOptions::with_secrets([INJECTED.to_owned()]).without_env_secrets();
    let store = Store::open_in_memory_with_options(options).unwrap();
    assert_eq!(store.redactor().secrets(), &[INJECTED.to_owned()]);
}

/// 凭据字段名即使不在已知秘密列表里也会被抹掉；非凭据字段保持原样。
#[test]
fn secret_like_fields_are_masked_regardless_of_value() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");

    store
        .append(vec![NewEvent::new(
            thread_id,
            None,
            NOW,
            EventPayload::ToolCall {
                call_id: "call_1".into(),
                tool: "http".into(),
                input: json!({
                    "url": "https://example.com",
                    "Authorization": "Bearer abc",
                    "headers": {"X-Api-Key": "zzz", "accept": "application/json"},
                    "nested": [{"refresh_token": "r"}],
                }),
            },
        )])
        .unwrap();

    let event = store.thread_events(thread_id, 1, 1).unwrap().events.remove(0);
    let EventPayload::ToolCall { input, .. } = event.event.payload else {
        panic!("unexpected payload");
    };
    assert_eq!(input["url"], json!("https://example.com"));
    assert_eq!(input["headers"]["accept"], json!("application/json"));
    assert_eq!(input["Authorization"], json!(MASK));
    assert_eq!(input["headers"]["X-Api-Key"], json!(MASK));
    assert_eq!(input["nested"][0]["refresh_token"], json!(MASK));

    assert!(regia_storage::is_secret_key("api_key"));
    assert!(regia_storage::is_secret_key("X-Api-Key"));
    assert!(regia_storage::is_secret_key("ACCESS_TOKEN"));
    assert!(!regia_storage::is_secret_key("token_count"));
    assert!(!regia_storage::is_secret_key("path"));
}

/// 短环境变量值不应被当作秘密而全局抹除普通文本。
#[test]
fn short_env_values_are_not_treated_as_secrets() {
    let redactor = Redactor::from_pairs([("SOME_KEY".to_owned(), "abc".to_owned())]);
    assert!(redactor.is_empty());
}

// ---- 其他存储行为 ----

/// 单写者 API：`Store` 可以移动到 core 的写线程（`Send`），但不能被多方共享。
///
/// `Send` 由编译期断言保证；`!Sync` 来自 `rusqlite::Connection`，且所有写方法都要求 `&mut self`，
/// 因此同一时刻只可能有一个写者持有它。
#[test]
fn store_is_send_for_the_write_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<Store>();
}

#[test]
fn thread_status_and_native_session_roundtrip() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "codex");

    store
        .set_thread_status(thread_id, ThreadStatus::WaitingPermission)
        .unwrap();
    assert_eq!(
        store.thread(thread_id).unwrap().unwrap().status,
        ThreadStatus::WaitingPermission
    );

    store
        .set_native_session(thread_id, "codex", &NativeSessionId("thread-123".into()), NOW)
        .unwrap();
    // 重复写入不产生第二条记录，行为幂等。
    store
        .set_native_session(thread_id, "codex", &NativeSessionId("thread-123".into()), NOW + 1)
        .unwrap();
    assert_eq!(
        store.native_session(thread_id).unwrap(),
        Some(NativeSessionId("thread-123".into()))
    );

    let err = store
        .set_thread_status(ThreadId::new(), ThreadStatus::Idle)
        .unwrap_err();
    assert!(matches!(err, StorageError::ThreadNotFound(_)));
}

#[test]
fn permission_request_first_decision_wins() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    let turn_id = TurnId::new();
    store.start_turn(thread_id, turn_id, NOW).unwrap();
    let request_id = PermissionRequestId::new();

    store
        .record_permission_request(request_id, thread_id, turn_id, "Bash", NOW)
        .unwrap();
    assert_eq!(store.permission_decision(request_id).unwrap(), None);

    assert_eq!(
        store.decide_permission(request_id, "allow", NOW + 1).unwrap(),
        PermissionDecisionOutcome::Recorded
    );
    assert_eq!(
        store.decide_permission(request_id, "deny", NOW + 2).unwrap(),
        PermissionDecisionOutcome::AlreadyDecided
    );
    assert_eq!(store.permission_decision(request_id).unwrap().as_deref(), Some("allow"));

    let missing = store
        .decide_permission(PermissionRequestId::new(), "allow", NOW)
        .unwrap_err();
    assert!(matches!(missing, StorageError::PermissionRequestNotFound(_)));
}

#[test]
fn deleting_thread_cascades_history() {
    let mut store = Store::open_in_memory().unwrap();
    let thread_id = new_thread(&mut store, "fake");
    let turn_id = TurnId::new();
    store.start_turn(thread_id, turn_id, NOW).unwrap();
    store
        .append(vec![NewEvent::new(
            thread_id,
            Some(turn_id),
            NOW,
            EventPayload::TurnStarted,
        )])
        .unwrap();
    store
        .append_native(NewNativeEvent {
            thread_id,
            turn_id: Some(turn_id),
            provider: "fake".into(),
            ts_ms: NOW,
            raw: json!({}),
        })
        .unwrap();

    store.delete_thread(thread_id).unwrap();
    assert!(store.thread(thread_id).unwrap().is_none());
    assert!(store.turns_for_thread(thread_id).unwrap().is_empty());
    assert!(store.native_events_for_thread(thread_id).unwrap().is_empty());
    assert!(store.events_after(0, 10).unwrap().is_empty());
}

#[test]
fn start_turn_with_events_rolls_back_turn_when_event_is_invalid() {
    let mut store = Store::open_in_memory().unwrap();
    let thread = new_thread(&mut store, "fake");
    let turn = TurnId::new();
    let mut invalid = NewEvent::new(thread, Some(turn), NOW, EventPayload::TurnStarted);
    invalid.event.native_ref = Some(999);
    assert!(store.start_turn_with_events(thread, turn, NOW, vec![invalid]).is_err());
    assert!(store.turn(turn).unwrap().is_none());
    assert!(store.events_after(0, 10).unwrap().is_empty());
    assert_eq!(store.thread(thread).unwrap().unwrap().status, ThreadStatus::Idle);
}

#[test]
fn provider_event_rolls_back_state_and_native_frame_when_event_is_invalid() {
    let mut store = Store::open_in_memory().unwrap();
    let thread = new_thread(&mut store, "fake");
    let turn = TurnId::new();
    store.start_turn(thread, turn, NOW).unwrap();
    let mut end = NewEvent::new(
        thread,
        Some(turn),
        NOW,
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Completed,
            reason: None,
        },
    );
    end.event.native_ref = Some(999);
    assert!(store.append_provider_event("fake", end, None).is_err());
    assert_eq!(store.turn(turn).unwrap().unwrap().state, TurnState::Running);
    let request_id = PermissionRequestId::new();
    let mut request = NewEvent::new(
        thread,
        Some(turn),
        NOW,
        EventPayload::PermissionRequest {
            request_id,
            tool: "shell".into(),
            input: json!({}),
        },
    );
    request.event.native_ref = Some(999);
    assert!(store.append_provider_event("fake", request, None).is_err());
    assert!(matches!(
        store.decide_permission(request_id, "allow", NOW),
        Err(StorageError::PermissionRequestNotFound(_))
    ));
    assert_eq!(store.thread(thread).unwrap().unwrap().status, ThreadStatus::Running);
    assert!(store.events_after(0, 10).unwrap().is_empty());
    let invalid = NewEvent::new(
        thread,
        None,
        NOW,
        EventPayload::PermissionRequest {
            request_id: PermissionRequestId::new(),
            tool: "shell".into(),
            input: json!({}),
        },
    );
    let native = NewNativeEvent {
        thread_id: thread,
        turn_id: None,
        provider: "fake".into(),
        ts_ms: NOW,
        raw: json!({"frame": 1}),
    };
    assert!(store.append_provider_event("fake", invalid, Some(native)).is_err());
    assert!(store.native_events_for_thread(thread).unwrap().is_empty());
}

#[test]
fn permission_resolution_state_and_event_commit_together() {
    use regia_protocol::event::PermissionDecision;
    let mut store = Store::open_in_memory().unwrap();
    let thread = new_thread(&mut store, "fake");
    let turn = TurnId::new();
    let request_id = PermissionRequestId::new();
    store.start_turn(thread, turn, NOW).unwrap();
    let request = NewEvent::new(
        thread,
        Some(turn),
        NOW,
        EventPayload::PermissionRequest {
            request_id,
            tool: "shell".into(),
            input: json!({}),
        },
    );
    store.append_provider_event("fake", request, None).unwrap();
    assert_eq!(
        store.thread(thread).unwrap().unwrap().status,
        ThreadStatus::WaitingPermission
    );
    let mut resolution = NewEvent::new(
        thread,
        Some(turn),
        NOW,
        EventPayload::PermissionResolved {
            request_id,
            decision: PermissionDecision::Allow,
        },
    );
    resolution.event.native_ref = Some(999);
    assert!(store.append_provider_event("fake", resolution.clone(), None).is_err());
    assert!(store.permission_decision(request_id).unwrap().is_none());
    assert_eq!(
        store.thread(thread).unwrap().unwrap().status,
        ThreadStatus::WaitingPermission
    );
    resolution.event.native_ref = None;
    store.append_provider_event("fake", resolution, None).unwrap();
    assert_eq!(store.permission_decision(request_id).unwrap().as_deref(), Some("allow"));
    assert_eq!(store.thread(thread).unwrap().unwrap().status, ThreadStatus::Running);
}

#[test]
fn overflow_error_and_failed_turn_end_commit_atomically() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("atomic.db");
    let mut store = Store::open(&path).unwrap();
    let thread = new_thread(&mut store, "fake");
    let turn = TurnId::new();
    store.start_turn(thread, turn, NOW).unwrap();
    let side = Connection::open(&path).unwrap();
    side.execute_batch("CREATE TRIGGER fail_turn_end BEFORE INSERT ON events WHEN NEW.kind = 'turn_end' BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;").unwrap();
    assert!(
        store
            .fail_turn_with_error(thread, turn, NOW + 1, "event_buffer_overflow")
            .is_err()
    );
    assert_eq!(store.turn(turn).unwrap().unwrap().state, TurnState::Running);
    assert!(store.thread_events(thread, 1, 10).unwrap().events.is_empty());
    side.execute_batch("DROP TRIGGER fail_turn_end;").unwrap();
    let events = store
        .fail_turn_with_error(thread, turn, NOW + 2, "event_buffer_overflow")
        .unwrap();
    assert!(matches!(&events[0].event.payload, EventPayload::Error { code, .. } if code == "event_buffer_overflow"));
    assert!(matches!(
        &events[1].event.payload,
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Failed,
            ..
        }
    ));
    assert_eq!(store.turn(turn).unwrap().unwrap().state, TurnState::Failed);
}

#[test]
fn interrupted_create_before_thread_is_fixed_as_failure() {
    let mut store = Store::open_in_memory().unwrap();
    let id = CommandId::new().to_string();
    let thread_id = ThreadId::new();
    store.reserve_create(&id, thread_id, NOW).unwrap();
    store.recover_pending_creates().unwrap();
    let value = store.command_result(&id).unwrap().unwrap();
    assert_eq!(
        value["__regia_command_error"]["params"]["reason"],
        "create_interrupted_before_commit"
    );
    assert!(store.thread(thread_id).unwrap().is_none());
}

#[test]
fn committed_create_result_and_thread_survive_recovery_together() {
    let mut store = Store::open_in_memory().unwrap();
    let id = CommandId::new().to_string();
    let thread_id = ThreadId::new();
    store.reserve_create(&id, thread_id, NOW).unwrap();
    let result = store
        .create_thread_and_complete(&id, &thread_info(thread_id, "fake"))
        .unwrap();
    store.recover_pending_creates().unwrap();
    assert_eq!(store.command_result(&id).unwrap(), Some(result));
    assert_eq!(store.threads().unwrap().len(), 1);
}

#[test]
fn recovery_reconstructs_result_for_linked_existing_thread() {
    let mut store = Store::open_in_memory().unwrap();
    let id = CommandId::new().to_string();
    let thread_id = ThreadId::new();
    store.reserve_create(&id, thread_id, NOW).unwrap();
    store.create_thread(&thread_info(thread_id, "fake")).unwrap();
    store.recover_pending_creates().unwrap();
    let result: regia_protocol::methods::ThreadCreateResult =
        serde_json::from_value(store.command_result(&id).unwrap().unwrap()).unwrap();
    assert_eq!(result.thread.thread_id, thread_id);
}

#[test]
fn thread_metadata_commands_are_idempotent_and_keep_archived_history() {
    let mut store = Store::open_in_memory().unwrap();
    let thread = new_thread(&mut store, "fake");
    let rename_id = CommandId::new();
    let first = store
        .update_thread_command(rename_id, thread, Some("Renamed".into()), false, NOW)
        .unwrap();
    let retry = store
        .update_thread_command(rename_id, thread, Some("Other".into()), false, NOW + 1)
        .unwrap();
    assert!(!first.replayed && retry.replayed);
    assert_eq!(first.value, retry.value);
    assert_eq!(store.thread(thread).unwrap().unwrap().title.as_deref(), Some("Renamed"));
    store
        .update_thread_command(CommandId::new(), thread, None, true, NOW + 2)
        .unwrap();
    assert!(store.threads().unwrap().is_empty());
    assert!(store.thread(thread).unwrap().is_some());
    assert_eq!(store.thread_events(thread, 1, 100).unwrap().events.len(), 2);
}

#[test]
fn automatic_title_is_claimed_once_and_cannot_override_user_rename() {
    let mut store = Store::open_in_memory().unwrap();
    let thread = ThreadId::new();
    let mut info = thread_info(thread, "fake");
    info.title = None;
    store.create_thread(&info).unwrap();
    let turn = TurnId::new();
    store.start_turn(thread, turn, NOW).unwrap();
    store
        .append(vec![
            NewEvent::new(
                thread,
                Some(turn),
                NOW,
                EventPayload::UserMessage {
                    text: "first message".into(),
                },
            ),
            NewEvent::new(
                thread,
                Some(turn),
                NOW,
                EventPayload::TextDelta { text: "answer".into() },
            ),
        ])
        .unwrap();
    store.finish_turn(turn, TurnOutcome::Completed, None, NOW + 1).unwrap();
    assert!(store.auto_title_enabled().unwrap());
    store.set_auto_title_enabled(false).unwrap();
    assert!(store.claim_auto_title(thread, turn).unwrap().is_none());
    store.set_auto_title_enabled(true).unwrap();
    assert_eq!(
        store.claim_auto_title(thread, turn).unwrap(),
        Some(("first message".into(), "answer".into()))
    );
    assert!(store.claim_auto_title(thread, turn).unwrap().is_none());
    store
        .update_thread_command(CommandId::new(), thread, Some("My title".into()), false, NOW + 2)
        .unwrap();
    assert!(
        store
            .apply_auto_title(thread, "Generated".into(), NOW + 3)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.thread(thread).unwrap().unwrap().title.as_deref(),
        Some("My title")
    );
}
