//! SQLite 事件存储。
//!
//! 设计要点（见 `openspec/changes/s0-local-foundation/design.md` D3）：
//!
//! - WAL 模式；`host_seq` 与 `thread_seq` 在写事务内分配，严格递增。
//!   `host_seq` 取自持久化高水位（`meta.host_seq_high_water`），删除 Thread 后也不回退。
//! - [`Store`] 是单写者 API：所有写方法取 `&mut self`，且不实现 `Clone`/`Sync`。
//!   专用的写线程由 core 拥有（任务 6.1），本层只保证不会有并发写者共享一个连接。
//! - 事件写入成功后才返回信封；调用方只能在拿到信封后广播，因此推送过的事件一定可再查询。
//! - 所有持久化路径（事件、原生事件、命令结果、标题与原因）在落库前经过 [`Redactor`]，
//!   凭据不进入数据库。调用方的秘密应在打开时通过 [`StoreOptions`] 注入。
//! - 写事务内校验 `turn_id` 与 `native_ref` 的归属；非法引用使整批写入失败。

mod error;
mod migrate;
mod redact;

pub use error::{Result, StorageError};
pub use migrate::SCHEMA_VERSION;
pub use redact::{MASK, Redactor, is_secret_key};

use regia_protocol::event::{Event, EventEnvelope, EventPayload, TurnOutcome};
use regia_protocol::ids::{HostId, NativeSessionId, PermissionRequestId, ThreadId, TurnId, WorkspaceId};
use regia_protocol::methods::{EventsPage, ThreadInfo, ThreadStatus, WorkspaceInfo};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// 待写入的规范化事件（尚无序号）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewEvent {
    pub thread_id: ThreadId,
    pub turn_id: Option<TurnId>,
    pub ts_ms: i64,
    pub event: Event,
}

impl NewEvent {
    pub fn new(thread_id: ThreadId, turn_id: Option<TurnId>, ts_ms: i64, event: impl Into<Event>) -> Self {
        Self {
            thread_id,
            turn_id,
            ts_ms,
            event: event.into(),
        }
    }
}

/// 待写入的 Provider 原生事件。
#[derive(Debug, Clone, PartialEq)]
pub struct NewNativeEvent {
    pub thread_id: ThreadId,
    pub turn_id: Option<TurnId>,
    pub provider: String,
    pub ts_ms: i64,
    pub raw: Value,
}

/// 已存储的原生事件。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NativeEventRecord {
    /// 即 [`Event::native_ref`] 引用的编号。
    pub native_seq: u64,
    pub thread_id: ThreadId,
    pub turn_id: Option<TurnId>,
    pub provider: String,
    pub ts_ms: i64,
    pub raw: Value,
}

/// 回合状态。终态与 [`TurnOutcome`] 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    Running,
    Completed,
    Cancelled,
    Failed,
    Interrupted,
}

impl TurnState {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnState::Running => "running",
            TurnState::Completed => "completed",
            TurnState::Cancelled => "cancelled",
            TurnState::Failed => "failed",
            TurnState::Interrupted => "interrupted",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "running" => TurnState::Running,
            "cancelled" => TurnState::Cancelled,
            "failed" => TurnState::Failed,
            "interrupted" => TurnState::Interrupted,
            _ => TurnState::Completed,
        }
    }

    pub fn from_outcome(outcome: TurnOutcome) -> Self {
        match outcome {
            TurnOutcome::Completed => TurnState::Completed,
            TurnOutcome::Cancelled => TurnState::Cancelled,
            TurnOutcome::Failed => TurnState::Failed,
            TurnOutcome::Interrupted => TurnState::Interrupted,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnRecord {
    pub turn_id: TurnId,
    pub thread_id: ThreadId,
    pub state: TurnState,
    pub reason: Option<String>,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
}

/// 启动恢复时被标记为 interrupted 的回合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptedTurn {
    pub thread_id: ThreadId,
    pub turn_id: TurnId,
}

/// [`Store::recover_interrupted`] 的结果：受影响的回合与同一事务内写入的终止事件。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecoveryReport {
    pub interrupted: Vec<InterruptedTurn>,
    /// 已提交的 `turn_end` 信封，按写入顺序。
    pub events: Vec<EventEnvelope>,
}

/// 按 `thread_seq` 分页读取所用的 SQL。
///
/// 命中 `events(thread_id, thread_seq)` 唯一索引，因此任意一页只读取窗口附近的行，
/// 与整个 Thread 的事件总数无关。
pub const THREAD_EVENTS_SQL: &str = "SELECT host_seq, thread_id, thread_seq, turn_id, ts_ms, event_json FROM events
     WHERE thread_id = ?1 AND thread_seq >= ?2 ORDER BY thread_seq LIMIT ?3";

/// 幂等命令的执行结果。
#[derive(Debug, Clone, PartialEq)]
pub struct CommandOutcome<T> {
    pub value: T,
    /// true 表示该 `command_id` 之前已执行过，本次直接返回首次结果。
    pub replayed: bool,
}

/// A durable command reservation prevents an external side effect from being replayed.
#[derive(Debug, Clone, PartialEq)]
pub enum CommandReservation {
    Reserved,
    Pending,
    Completed(Value),
}

const COMMAND_PENDING: &str = "{\"__regia_internal_pending__\":true}";

/// 权限请求的决议结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecisionOutcome {
    /// 本次写入生效。
    Recorded,
    /// 之前已有决议，本次未改变任何状态。
    AlreadyDecided,
}

fn status_str(status: ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Idle => "idle",
        ThreadStatus::Running => "running",
        ThreadStatus::WaitingPermission => "waiting_permission",
        ThreadStatus::Interrupted => "interrupted",
        ThreadStatus::Failed => "failed",
    }
}

fn parse_status(value: &str) -> ThreadStatus {
    match value {
        "running" => ThreadStatus::Running,
        "waiting_permission" => ThreadStatus::WaitingPermission,
        "interrupted" => ThreadStatus::Interrupted,
        "failed" => ThreadStatus::Failed,
        _ => ThreadStatus::Idle,
    }
}

fn parse_uuid<T: From<uuid::Uuid>>(value: &str) -> rusqlite::Result<T> {
    uuid::Uuid::parse_str(value)
        .map(T::from)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
}

fn from_sql_json(index: usize, value: String) -> rusqlite::Result<Value> {
    serde_json::from_str(&value)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e)))
}

fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceInfo> {
    Ok(WorkspaceInfo {
        workspace_id: parse_uuid(&row.get::<_, String>(0)?)?,
        name: row.get(1)?,
        path: row.get(2)?,
        created_ms: row.get(3)?,
    })
}

fn row_to_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadInfo> {
    Ok(ThreadInfo {
        workspace_id: row.get::<_, Option<String>>(9)?.map(|s| parse_uuid(&s)).transpose()?,
        model: row.get(10)?,
        effort: row.get(11)?,
        permission_mode: row.get(12)?,
        thread_id: parse_uuid(&row.get::<_, String>(0)?)?,
        provider: row.get(1)?,
        cwd: row.get(2)?,
        title: row.get(3)?,
        status: parse_status(&row.get::<_, String>(4)?),
        created_ms: row.get(5)?,
        last_activity_ms: row.get(6)?,
        last_thread_seq: row.get(7)?,
        active_turn: row.get::<_, Option<String>>(8)?.map(|s| parse_uuid(&s)).transpose()?,
    })
}

const THREAD_COLUMNS: &str = "t.thread_id, t.provider, t.cwd, t.title, t.status, t.created_ms, \
     t.last_activity_ms, t.last_thread_seq, \
     (SELECT turn_id FROM turns \
       WHERE turns.thread_id = t.thread_id AND turns.status = 'running' \
       ORDER BY turns.started_ms DESC LIMIT 1), t.workspace_id, t.model, t.effort, t.permission_mode";

fn row_to_envelope(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventEnvelope> {
    let event_json: String = row.get(5)?;
    let event: Event = serde_json::from_str(&event_json)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e)))?;
    Ok(EventEnvelope {
        host_seq: row.get(0)?,
        thread_id: parse_uuid(&row.get::<_, String>(1)?)?,
        thread_seq: row.get(2)?,
        turn_id: row.get::<_, Option<String>>(3)?.map(|s| parse_uuid(&s)).transpose()?,
        ts_ms: row.get(4)?,
        event,
    })
}

/// `meta` 中保存 `host_seq` 持久化高水位的键。
///
/// 序号不从 `MAX(events.host_seq)` 推导：删除 Thread 会级联删除事件，用最大值会回退并导致
/// 重连客户端漏事件。高水位在同一写事务内推进，从不回退。
pub const HOST_SEQ_HIGH_WATER_KEY: &str = "host_seq_high_water";

/// SQLite 的 `INTEGER` 是有符号 64 位；序号与游标都不能超过该上界。
pub const SQLITE_MAX_SEQ: u64 = i64::MAX as u64;

fn limit_event(event: &mut Event) -> Result<()> {
    let limit = std::env::var("REGIA_MAX_EVENT_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(4 * 1024 * 1024)
        .clamp(1024, 16 * 1024 * 1024);
    limit_event_to(event, limit)
}

fn shrink_payload(payload: &mut EventPayload, budget: usize, native_type: &mut Option<String>) -> bool {
    let truncate = |text: &mut String| {
        let mut end = budget.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    };
    let summarize = |value: &mut Value| {
        *value = Value::String(if budget == 0 { "".into() } else { "[truncated]".into() });
    };
    match payload {
        EventPayload::UserMessage { text } | EventPayload::TextDelta { text } | EventPayload::Reasoning { text } => {
            truncate(text)
        }
        EventPayload::TurnStarted => {}
        EventPayload::ToolCall { input, .. } | EventPayload::PermissionRequest { input, .. } => summarize(input),
        EventPayload::ToolUpdate { output, .. } => {
            if let Some(text) = output {
                truncate(text);
            }
        }
        EventPayload::PermissionResolved { .. } => {}
        EventPayload::FileChange { .. } => {}
        EventPayload::Usage { .. } => {}
        EventPayload::TurnEnd { reason, .. } => {
            if let Some(text) = reason {
                truncate(text);
            }
        }
        EventPayload::Error { detail, .. } => {
            if let Some(text) = detail {
                truncate(text);
            }
        }
        EventPayload::NativeEvent { raw, .. } => {
            if !raw.is_null() {
                *native_type = Some(raw.get("type").and_then(Value::as_str).unwrap_or("unknown").to_owned());
            }
            *raw = Value::Null;
            return true;
        }
        EventPayload::ThreadUpdated { title, .. } => {
            if let Some(text) = title {
                truncate(text);
            }
        }
        EventPayload::NativeSessionAssigned { .. } => {}
        EventPayload::Unknown { raw, .. } => {
            raw.clear();
            return true;
        }
    }
    false
}

fn limit_event_to(event: &mut Event, limit: usize) -> Result<()> {
    let original = serde_json::to_vec(event)?.len();
    if original <= limit {
        return Ok(());
    }
    event.truncated = Some(true);
    event.original_bytes = Some(original as u64);
    let replaceable = shrink_payload(
        &mut event.payload,
        limit.saturating_sub(512) / 6,
        &mut event.native_type,
    );
    if serde_json::to_vec(event)?.len() > limit {
        shrink_payload(&mut event.payload, 0, &mut event.native_type);
        if !replaceable {
            event.native_type = None;
        }
        if replaceable && serde_json::to_vec(event)?.len() > limit {
            event.native_type = None;
            event.payload = EventPayload::Error {
                code: "event_too_large".into(),
                detail: None,
            };
        }
    }
    Ok(())
}

/// 把游标转换为可绑定的 `i64`；超出上界返回 `None`（调用方按空页处理）。
fn bindable_seq(value: u64) -> Option<i64> {
    i64::try_from(value).ok()
}

fn host_seq_high_water(tx: &Transaction<'_>) -> Result<u64> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [HOST_SEQ_HIGH_WATER_KEY],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        // 高水位缺失时取事件表的最大值作为起点：既不回退，也不会与新事件冲突。
        None => Ok(tx.query_row("SELECT COALESCE(MAX(host_seq), 0) FROM events", [], |row| row.get(0))?),
        Some(value) => value
            .parse::<u64>()
            .map_err(|e| StorageError::Corrupt(format!("meta.{HOST_SEQ_HIGH_WATER_KEY} = {value:?}: {e}"))),
    }
}

/// 在给定事务内追加一批事件并分配序号。
///
/// 供 [`Store::append`] 与需要把事件写入与副作用放在同一事务的幂等命令使用。
///
/// 每一批都在事务内：
/// 1. 校验 `turn_id` 属于该 Thread、`native_ref` 存在且归属一致；
/// 2. 从持久化高水位推进 `host_seq`；
/// 3. 递增 Thread 的 `thread_seq`。
pub fn append_in_tx(tx: &Transaction<'_>, redactor: &Redactor, batch: Vec<NewEvent>) -> Result<Vec<EventEnvelope>> {
    if batch.is_empty() {
        return Ok(Vec::new());
    }

    let mut host_seq = host_seq_high_water(tx)?;

    let mut out = Vec::with_capacity(batch.len());
    {
        let mut next_thread_seq = tx.prepare_cached(
            "UPDATE threads SET last_thread_seq = last_thread_seq + 1,
                                last_activity_ms = MAX(last_activity_ms, ?2)
             WHERE thread_id = ?1
             RETURNING last_thread_seq",
        )?;
        let mut insert = tx.prepare_cached(
            "INSERT INTO events (host_seq, thread_id, thread_seq, turn_id, ts_ms, kind, native_ref, event_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for mut item in batch {
            redactor.redact_event(&mut item.event);
            limit_event(&mut item.event)?;
            // 先校验引用，再分配序号：失败批次不消耗任何编号。
            validate_turn_ref(tx, item.thread_id, item.turn_id)?;
            if let Some(native_ref) = item.event.native_ref {
                validate_native_ref(tx, item.thread_id, item.turn_id, native_ref)?;
            }
            let thread_seq: u64 = next_thread_seq
                .query_row(params![item.thread_id.to_string(), item.ts_ms], |row| row.get(0))
                .optional()?
                .ok_or(StorageError::ThreadNotFound(item.thread_id))?;

            host_seq += 1;
            let kind = item.event.payload.kind();
            let native_ref = item.event.native_ref.map(|n| n as i64);
            let event_json = serde_json::to_string(&item.event)?;
            insert.execute(params![
                host_seq,
                item.thread_id.to_string(),
                thread_seq,
                item.turn_id.map(|t| t.to_string()),
                item.ts_ms,
                kind,
                native_ref,
                event_json
            ])?;

            out.push(EventEnvelope {
                host_seq,
                thread_id: item.thread_id,
                thread_seq,
                turn_id: item.turn_id,
                ts_ms: item.ts_ms,
                event: item.event,
            });
        }

        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![HOST_SEQ_HIGH_WATER_KEY, host_seq.to_string()],
        )?;
    }
    Ok(out)
}

/// 校验事件的 `turn_id` 存在且属于同一 Thread。`None` 表示事件不属于任何回合。
fn validate_turn_ref(tx: &Transaction<'_>, thread_id: ThreadId, turn_id: Option<TurnId>) -> Result<()> {
    let Some(turn_id) = turn_id else {
        return Ok(());
    };
    let owner: Option<String> = tx
        .query_row(
            "SELECT thread_id FROM turns WHERE turn_id = ?1",
            [turn_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match owner {
        None => Err(StorageError::TurnNotFound(turn_id)),
        Some(owner) if owner != thread_id.to_string() => Err(StorageError::TurnNotInThread { turn_id, thread_id }),
        Some(_) => Ok(()),
    }
}

/// 校验 `native_ref` 指向的原生事件存在，且 Thread 与回合归属一致。
fn validate_native_ref(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    turn_id: Option<TurnId>,
    native_ref: u64,
) -> Result<()> {
    let stored = tx
        .query_row(
            "SELECT thread_id, turn_id FROM native_events WHERE native_seq = ?1",
            [native_ref as i64],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
        .ok_or(StorageError::NativeRefNotFound(native_ref))?;

    if stored.0 != thread_id.to_string() {
        return Err(StorageError::NativeRefNotInThread { native_ref, thread_id });
    }
    if stored.1.as_deref() != turn_id.map(|t| t.to_string()).as_deref() {
        return Err(StorageError::NativeRefNotInTurn(native_ref));
    }
    Ok(())
}

/// 打开 [`Store`] 时注入的设置。
///
/// `secrets` 必须包含实际传给 Provider 的凭据（API key、OAuth token 等）。存储层把它们
/// 与进程环境中识别出的秘密合并，覆盖所有持久化路径：事件负载、原生事件 JSON 的键与值、
/// 幂等命令结果。凭据一旦进入数据库就无法撤回，因此注入应发生在任何写入之前。
#[derive(Debug, Default, Clone)]
pub struct StoreOptions {
    /// 调用方持有、并且确实会交给 Provider 的秘密值。
    pub secrets: Vec<String>,
    /// 是否同时收集进程环境变量中的秘密值；默认开启。
    pub include_env_secrets: bool,
}

impl StoreOptions {
    /// 默认设置：只收集环境变量中的秘密值。
    pub fn new() -> Self {
        Self {
            secrets: Vec::new(),
            include_env_secrets: true,
        }
    }

    /// 追加显式秘密值（例如即将传给 Provider 的 API key）。
    pub fn with_secrets(secrets: impl IntoIterator<Item = String>) -> Self {
        Self {
            secrets: secrets.into_iter().collect(),
            include_env_secrets: true,
        }
    }

    /// 不读取环境变量，只用显式注入的秘密值（测试常用）。
    pub fn without_env_secrets(mut self) -> Self {
        self.include_env_secrets = false;
        self
    }

    pub fn secret(mut self, secret: impl Into<String>) -> Self {
        self.secrets.push(secret.into());
        self
    }

    fn build_redactor(&self) -> Redactor {
        let mut secrets = self.secrets.clone();
        if self.include_env_secrets {
            secrets.extend(Redactor::from_env().secrets().iter().cloned());
        }
        Redactor::with_secrets(secrets)
    }
}

/// SQLite 事件存储。单写者：写方法需要 `&mut self`。
pub struct Store {
    conn: Connection,
    redactor: Redactor,
    path: Option<PathBuf>,
}

/// Read-only query view over an existing SQLite connection.
/// The caller controls connection opening and pooling; this view never writes.
pub struct ReadStore<'a> {
    conn: &'a Connection,
}

impl<'a> ReadStore<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    pub fn workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT workspace_id, name, path, created_ms FROM workspaces ORDER BY name, path")?;
        let rows = stmt.query_map([], row_to_workspace)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn workspace(&self, id: WorkspaceId) -> Result<Option<WorkspaceInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT workspace_id, name, path, created_ms FROM workspaces WHERE workspace_id = ?1",
                [id.to_string()],
                row_to_workspace,
            )
            .optional()?)
    }

    pub fn thread(&self, thread_id: ThreadId) -> Result<Option<ThreadInfo>> {
        let sql = format!("SELECT {THREAD_COLUMNS} FROM threads t WHERE t.thread_id = ?1");
        Ok(self
            .conn
            .query_row(&sql, [thread_id.to_string()], row_to_thread)
            .optional()?)
    }

    pub fn threads(&self) -> Result<Vec<ThreadInfo>> {
        self.threads_including_archived(false)
    }

    pub fn threads_including_archived(&self, include_archived: bool) -> Result<Vec<ThreadInfo>> {
        let sql = format!(
            "SELECT {THREAD_COLUMNS} FROM threads t WHERE (?1 OR t.archived = 0) ORDER BY t.last_activity_ms DESC, t.created_ms DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([include_archived], row_to_thread)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn last_host_seq(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [HOST_SEQ_HIGH_WATER_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|raw| {
                raw.parse::<u64>()
                    .map_err(|e| StorageError::Corrupt(format!("meta.{HOST_SEQ_HIGH_WATER_KEY} = {raw:?}: {e}")))
            })
            .transpose()?
            .unwrap_or(0))
    }

    pub fn events_after(&self, after_host_seq: u64, limit: u32) -> Result<Vec<EventEnvelope>> {
        let Some(cursor) = bindable_seq(after_host_seq) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT host_seq, thread_id, thread_seq, turn_id, ts_ms, event_json FROM events
             WHERE host_seq > ?1 ORDER BY host_seq LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![cursor, i64::from(limit)], row_to_envelope)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn thread_events(&self, thread_id: ThreadId, from_seq: u64, limit: u32) -> Result<EventsPage> {
        let Some(cursor) = bindable_seq(from_seq) else {
            return Ok(EventsPage {
                events: Vec::new(),
                has_more: false,
            });
        };
        let mut stmt = self.conn.prepare_cached(THREAD_EVENTS_SQL)?;
        let rows = stmt.query_map(
            params![thread_id.to_string(), cursor, i64::from(limit).saturating_add(1)],
            row_to_envelope,
        )?;
        let mut events = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = events.len() > limit as usize;
        events.truncate(limit as usize);
        Ok(EventsPage { events, has_more })
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .field("schema_version", &migrate::SCHEMA_VERSION)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// 打开（或创建）数据库并执行迁移。父目录不存在时会创建。
    ///
    /// 使用默认设置：只从环境变量收集秘密值（保留既有行为）。需要注入 Provider 凭据时用
    /// [`Store::open_with_options`]。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(path, StoreOptions::new())
    }

    /// 打开（或创建）数据库，并在打开时注入秘密集合。
    pub fn open_with_options(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn, Some(path.to_owned()), options)
    }

    /// 内存数据库，用于测试。
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, None, StoreOptions::new())
    }

    /// 内存数据库，并注入秘密集合。
    pub fn open_in_memory_with_options(options: StoreOptions) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, None, options)
    }

    fn init(mut conn: Connection, path: Option<PathBuf>, options: StoreOptions) -> Result<Self> {
        // `journal_mode` 是查询型 pragma；内存库会返回 "memory"，WAL 不可用但不是错误。
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        migrate::run(&mut conn)?;
        Ok(Self {
            conn,
            redactor: options.build_redactor(),
            path,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 替换写入前使用的脱敏器。新增秘密应通过 [`StoreOptions`] 在打开时注入；
    /// 该方法仅用于测试或启动后追加已知值。
    pub fn set_redactor(&mut self, redactor: Redactor) {
        self.redactor = redactor;
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    /// 对可选自由文本脱敏；标题与原因同样不得携带凭据。
    fn redacted_opt(&self, value: Option<&str>) -> Option<String> {
        value.map(|text| {
            let mut text = text.to_owned();
            self.redactor.redact_str(&mut text);
            text
        })
    }

    pub fn schema_version(&self) -> Result<u32> {
        migrate::current_version(&self.conn)
    }

    // ---- meta ----

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0))
            .optional()?)
    }

    pub fn meta_set(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// 返回持久化的 Host id，不存在时用 `generate` 生成并保存。
    ///
    /// 读取与初始化在同一个 `IMMEDIATE` 写事务内完成，且只做「尝试插入，再读回」：
    /// 并发的首次打开不会各自覆盖写入一个不同的 id，先返回的 id 不会随后失效。
    pub fn ensure_host_id(&mut self, generate: impl FnOnce() -> HostId) -> Result<HostId> {
        const KEY: &str = "host_id";
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key = ?1", [KEY], |row| row.get(0))
            .optional()?;
        if let Some(raw) = existing {
            tx.commit()?;
            return parse_host_id(&raw);
        }
        // `INSERT OR IGNORE` 后再读回：即使有其他写入者在检查与插入之间提交，
        // 最终返回的也是表中实际存在的那一个 id。
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
            params![KEY, generate().to_string()],
        )?;
        let raw: String = tx.query_row("SELECT value FROM meta WHERE key = ?1", [KEY], |row| row.get(0))?;
        tx.commit()?;
        parse_host_id(&raw)
    }

    // ---- workspaces ----

    pub fn create_workspace(&mut self, workspace: &WorkspaceInfo) -> Result<WorkspaceInfo> {
        let name = self.redacted_opt(Some(&workspace.name)).unwrap_or_default();
        self.conn.execute(
            "INSERT INTO workspaces (workspace_id, name, path, created_ms) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(path) DO NOTHING",
            params![workspace.workspace_id.to_string(), name, workspace.path, workspace.created_ms],
        )?;
        Ok(self.conn.query_row(
            "SELECT workspace_id, name, path, created_ms FROM workspaces WHERE path = ?1",
            [&workspace.path],
            row_to_workspace,
        )?)
    }

    pub fn rename_workspace(&mut self, id: WorkspaceId, name: &str) -> Result<bool> {
        let name = self.redacted_opt(Some(name)).unwrap_or_default();
        Ok(self.conn.execute(
            "UPDATE workspaces SET name = ?2 WHERE workspace_id = ?1",
            params![id.to_string(), name],
        )? != 0)
    }

    /// Removes only empty workspaces; existing threads and their history are never deleted.
    pub fn remove_workspace(&mut self, id: WorkspaceId) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM workspaces WHERE workspace_id = ?1 AND NOT EXISTS (SELECT 1 FROM threads WHERE workspace_id = ?1)", [id.to_string()])? != 0)
    }

    // ---- threads ----

    /// 新建 Thread。
    ///
    /// `thread_seq` 计数器由存储初始化为 0：`info.last_thread_seq` 不会被采用，
    /// 首条事件的序号一定是 1。Thread 历史只能由写入事件产生，不接受外部传入的计数。
    pub fn create_thread(&mut self, info: &ThreadInfo) -> Result<()> {
        let title = self.redacted_opt(info.title.as_deref());
        self.conn.execute(
            "INSERT INTO threads
                (thread_id, provider, cwd, title, status, created_ms, last_activity_ms, last_thread_seq, model, effort, permission_mode)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10)",
            params![
                info.thread_id.to_string(),
                info.provider,
                info.cwd,
                title,
                status_str(info.status),
                info.created_ms,
                info.last_activity_ms,
                self.redacted_opt(info.model.as_deref()),
                self.redacted_opt(info.effort.as_deref()),
                self.redacted_opt(info.permission_mode.as_deref())
            ],
        )?;
        if info.title.as_deref().is_some_and(|title| !title.trim().is_empty()) {
            self.conn.execute(
                "UPDATE threads SET title_source = 'user' WHERE thread_id = ?1",
                [info.thread_id.to_string()],
            )?;
        }
        Ok(())
    }

    pub fn set_thread_agent_options(
        &mut self,
        thread_id: ThreadId,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        let model = self.redacted_opt(model);
        let effort = self.redacted_opt(effort);
        self.conn.execute(
            "UPDATE threads SET model = COALESCE(?2, model), effort = COALESCE(?3, effort) WHERE thread_id = ?1",
            params![thread_id.to_string(), model, effort],
        )?;
        Ok(())
    }

    pub fn set_thread_permission_mode(&mut self, thread_id: ThreadId, mode: Option<&str>) -> Result<()> {
        let mode = self.redacted_opt(mode);
        self.conn.execute(
            "UPDATE threads SET permission_mode = COALESCE(?2, permission_mode) WHERE thread_id = ?1",
            params![thread_id.to_string(), mode],
        )?;
        Ok(())
    }

    pub fn set_thread_status(&mut self, thread_id: ThreadId, status: ThreadStatus) -> Result<()> {
        let updated = self.conn.execute(
            "UPDATE threads SET status = ?2 WHERE thread_id = ?1",
            params![thread_id.to_string(), status_str(status)],
        )?;
        if updated == 0 {
            return Err(StorageError::ThreadNotFound(thread_id));
        }
        Ok(())
    }

    pub fn auto_title_enabled(&self) -> Result<bool> {
        let value: Option<String> = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'auto_title_enabled'", [], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(value.as_deref() != Some("false"))
    }

    pub fn set_auto_title_enabled(&mut self, enabled: bool) -> Result<()> {
        self.conn.execute("INSERT INTO meta(key, value) VALUES ('auto_title_enabled', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value", [if enabled { "true" } else { "false" }])?;
        Ok(())
    }

    pub fn claim_auto_title(&mut self, thread_id: ThreadId, turn_id: TurnId) -> Result<Option<(String, String)>> {
        if !self.auto_title_enabled()? {
            return Ok(None);
        }
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let claimed = tx.execute("UPDATE threads SET auto_title_attempted = 1 WHERE thread_id = ?1 AND title_source = 'auto' AND auto_title_attempted = 0 AND ?2 = (SELECT turn_id FROM turns WHERE thread_id = ?1 ORDER BY started_ms, rowid LIMIT 1) AND EXISTS (SELECT 1 FROM turns WHERE turn_id = ?2 AND status = 'completed')", params![thread_id.to_string(), turn_id.to_string()])?;
        if claimed == 0 {
            return Ok(None);
        }
        let mut user = String::new();
        let mut reply = String::new();
        {
            let mut query =
                tx.prepare("SELECT event_json FROM events WHERE thread_id = ?1 AND turn_id = ?2 ORDER BY thread_seq")?;
            let rows = query.query_map(params![thread_id.to_string(), turn_id.to_string()], |row| {
                row.get::<_, String>(0)
            })?;
            for row in rows {
                let event: Event = serde_json::from_str(&row?)?;
                match event.payload {
                    EventPayload::UserMessage { text } if user.is_empty() => user = text,
                    EventPayload::TextDelta { text } if reply.chars().count() < 1000 => {
                        let remaining = 1000 - reply.chars().count();
                        reply.extend(text.chars().take(remaining));
                    }
                    _ => {}
                }
            }
        }
        tx.commit()?;
        Ok((!user.trim().is_empty()).then_some((user, reply)))
    }

    pub fn apply_auto_title(&mut self, thread_id: ThreadId, title: String, now: i64) -> Result<Option<EventEnvelope>> {
        let mut title = title;
        self.redactor.redact_str(&mut title);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE threads SET title = ?2 WHERE thread_id = ?1 AND title_source = 'auto' AND auto_title_attempted = 1",
            params![thread_id.to_string(), title],
        )? == 0
        {
            return Ok(None);
        }
        let archived: bool = tx.query_row(
            "SELECT archived FROM threads WHERE thread_id = ?1",
            [thread_id.to_string()],
            |row| row.get(0),
        )?;
        let event = append_in_tx(
            &tx,
            &self.redactor,
            vec![NewEvent::new(
                thread_id,
                None,
                now,
                EventPayload::ThreadUpdated {
                    title: Some(title),
                    archived,
                },
            )],
        )?
        .remove(0);
        tx.commit()?;
        Ok(Some(event))
    }

    pub fn update_thread_command(
        &mut self,
        command_id: regia_protocol::ids::CommandId,
        thread_id: ThreadId,
        title: Option<String>,
        archive: bool,
        now: i64,
    ) -> Result<CommandOutcome<EventEnvelope>> {
        let method = if archive { "thread.archive" } else { "thread.rename" };
        self.run_command(command_id, method, now, move |tx, redactor| {
            let mut title = title;
            if let Some(value) = title.as_mut() {
                redactor.redact_str(value);
            }
            let updated = if archive {
                tx.execute(
                    "UPDATE threads SET archived = 1 WHERE thread_id = ?1",
                    [thread_id.to_string()],
                )?
            } else {
                tx.execute(
                    "UPDATE threads SET title = ?2, title_source = 'user' WHERE thread_id = ?1",
                    params![thread_id.to_string(), title],
                )?
            };
            if updated == 0 {
                return Err(StorageError::ThreadNotFound(thread_id));
            }
            let (title, archived): (Option<String>, bool) = tx.query_row(
                "SELECT title, archived FROM threads WHERE thread_id = ?1",
                [thread_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let event = NewEvent::new(thread_id, None, now, EventPayload::ThreadUpdated { title, archived });
            Ok(append_in_tx(tx, redactor, vec![event])?.remove(0))
        })
    }

    pub fn set_thread_title(&mut self, thread_id: ThreadId, title: Option<&str>) -> Result<()> {
        let title = self.redacted_opt(title);
        let updated = self.conn.execute(
            "UPDATE threads SET title = ?2 WHERE thread_id = ?1",
            params![thread_id.to_string(), title],
        )?;
        if updated == 0 {
            return Err(StorageError::ThreadNotFound(thread_id));
        }
        Ok(())
    }

    pub fn thread(&self, thread_id: ThreadId) -> Result<Option<ThreadInfo>> {
        ReadStore::new(&self.conn).thread(thread_id)
    }

    pub fn threads(&self) -> Result<Vec<ThreadInfo>> {
        ReadStore::new(&self.conn).threads()
    }

    pub fn delete_thread(&mut self, thread_id: ThreadId) -> Result<()> {
        let deleted = self
            .conn
            .execute("DELETE FROM threads WHERE thread_id = ?1", [thread_id.to_string()])?;
        if deleted == 0 {
            return Err(StorageError::ThreadNotFound(thread_id));
        }
        Ok(())
    }

    // ---- native sessions ----

    pub fn set_native_session(
        &mut self,
        thread_id: ThreadId,
        provider: &str,
        session: &NativeSessionId,
        created_ms: i64,
    ) -> Result<()> {
        let mut session_id = session.0.clone();
        self.redactor.redact_str(&mut session_id);
        self.conn.execute(
            "INSERT INTO native_sessions (thread_id, provider, native_session_id, created_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(thread_id, native_session_id) DO NOTHING",
            params![thread_id.to_string(), provider, session_id, created_ms],
        )?;
        Ok(())
    }

    pub fn native_session(&self, thread_id: ThreadId) -> Result<Option<NativeSessionId>> {
        Ok(self
            .conn
            .query_row(
                "SELECT native_session_id FROM native_sessions
                 WHERE thread_id = ?1 ORDER BY created_ms DESC LIMIT 1",
                [thread_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(NativeSessionId))
    }

    // ---- turns ----

    /// 开始一个回合。同一 Thread 已有运行中的回合时返回 [`StorageError::TurnInProgress`]。
    pub fn start_turn(&mut self, thread_id: ThreadId, turn_id: TurnId, now_ms: i64) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM threads WHERE thread_id = ?1",
                [thread_id.to_string()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Err(StorageError::ThreadNotFound(thread_id));
        }
        let running = tx
            .query_row(
                "SELECT 1 FROM turns WHERE thread_id = ?1 AND status = 'running' LIMIT 1",
                [thread_id.to_string()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if running {
            return Err(StorageError::TurnInProgress(thread_id));
        }
        tx.execute(
            "INSERT INTO turns (turn_id, thread_id, status, started_ms) VALUES (?1, ?2, 'running', ?3)",
            params![turn_id.to_string(), thread_id.to_string(), now_ms],
        )?;
        tx.execute(
            "UPDATE threads SET status = 'running', last_activity_ms = MAX(last_activity_ms, ?2) WHERE thread_id = ?1",
            params![thread_id.to_string(), now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Begin a turn and commit its initial events in the same transaction.
    pub fn start_turn_with_events(
        &mut self,
        thread_id: ThreadId,
        turn_id: TurnId,
        now_ms: i64,
        events: Vec<NewEvent>,
    ) -> Result<Vec<EventEnvelope>> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM threads WHERE thread_id = ?1",
                [thread_id.to_string()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Err(StorageError::ThreadNotFound(thread_id));
        }
        let running = tx
            .query_row(
                "SELECT 1 FROM turns WHERE thread_id = ?1 AND status = 'running' LIMIT 1",
                [thread_id.to_string()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if running {
            return Err(StorageError::TurnInProgress(thread_id));
        }
        tx.execute(
            "INSERT INTO turns (turn_id, thread_id, status, started_ms) VALUES (?1, ?2, 'running', ?3)",
            params![turn_id.to_string(), thread_id.to_string(), now_ms],
        )?;
        tx.execute(
            "UPDATE threads SET status = 'running', last_activity_ms = MAX(last_activity_ms, ?2) WHERE thread_id = ?1",
            params![thread_id.to_string(), now_ms],
        )?;
        let envelopes = append_in_tx(&tx, &self.redactor, events)?;
        tx.commit()?;
        Ok(envelopes)
    }

    /// 结束一个回合，并把 Thread 状态置为 idle。
    /// 结束一个回合。只有 `running` 的回合可以转入终态。
    ///
    /// 迟到的结束（回合已被其他路径结束）返回 [`StorageError::TurnNotRunning`]，
    /// 且不修改任何 Thread 状态：正在执行新回合的 Thread 不会被旧结果覆盖成 `idle`。
    pub fn finish_turn(
        &mut self,
        turn_id: TurnId,
        outcome: TurnOutcome,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        let reason = self.redacted_opt(reason);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let thread_id: String = tx
            .query_row(
                "SELECT thread_id FROM turns WHERE turn_id = ?1",
                [turn_id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StorageError::TurnNotFound(turn_id))?;
        // 状态转换必须成功（影响行数为 1）才继续；否则整笔事务因返回错误而回滚。
        let updated = tx.execute(
            "UPDATE turns SET status = ?2, reason = ?3, ended_ms = ?4
             WHERE turn_id = ?1 AND status = 'running'",
            params![
                turn_id.to_string(),
                TurnState::from_outcome(outcome).as_str(),
                reason,
                now_ms
            ],
        )?;
        if updated == 0 {
            return Err(StorageError::TurnNotRunning(turn_id));
        }
        tx.execute(
            "UPDATE threads SET status = 'idle', last_activity_ms = MAX(last_activity_ms, ?2)
             WHERE thread_id = ?1",
            params![thread_id, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn turn(&self, turn_id: TurnId) -> Result<Option<TurnRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT turn_id, thread_id, status, reason, started_ms, ended_ms FROM turns WHERE turn_id = ?1",
                [turn_id.to_string()],
                row_to_turn,
            )
            .optional()?)
    }

    pub fn running_turn(&self, thread_id: ThreadId) -> Result<Option<TurnRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT turn_id, thread_id, status, reason, started_ms, ended_ms
                 FROM turns WHERE thread_id = ?1 AND status = 'running'
                 ORDER BY started_ms DESC LIMIT 1",
                [thread_id.to_string()],
                row_to_turn,
            )
            .optional()?)
    }

    pub fn turns_for_thread(&self, thread_id: ThreadId) -> Result<Vec<TurnRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT turn_id, thread_id, status, reason, started_ms, ended_ms
             FROM turns WHERE thread_id = ?1 ORDER BY started_ms",
        )?;
        let rows = stmt.query_map([thread_id.to_string()], row_to_turn)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// 启动恢复：把上次处于 running 的回合标记为 interrupted，并写入唯一的终止事件。
    ///
    /// 状态更新、Thread 状态与 `TurnEnd { outcome: interrupted }` 事件在同一个事务内完成，
    /// 因此不存在「已标记 interrupted 但终止事件尚未追加」的中间状态：中途崩溃只会让整笔
    /// 事务回滚，下次启动仍会看到 `running` 并重做一次。重复调用不会再产生事件。
    pub fn recover_interrupted(&mut self, now_ms: i64, reason: &str) -> Result<RecoveryReport> {
        let mut reason = reason.to_owned();
        self.redactor.redact_str(&mut reason);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let affected = {
            let mut stmt = tx.prepare(
                "SELECT thread_id, turn_id FROM turns WHERE status = 'running' ORDER BY started_ms, turn_id",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(InterruptedTurn {
                    thread_id: parse_uuid(&row.get::<_, String>(0)?)?,
                    turn_id: parse_uuid(&row.get::<_, String>(1)?)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if affected.is_empty() {
            tx.rollback()?;
            return Ok(RecoveryReport::default());
        }

        tx.execute(
            "UPDATE turns SET status = 'interrupted', reason = ?2, ended_ms = ?1 WHERE status = 'running'",
            params![now_ms, reason],
        )?;
        tx.execute(
            "UPDATE threads SET status = 'interrupted' WHERE status IN ('running', 'waiting_permission')",
            [],
        )?;

        let batch: Vec<NewEvent> = affected
            .iter()
            .map(|turn| {
                NewEvent::new(
                    turn.thread_id,
                    Some(turn.turn_id),
                    now_ms,
                    EventPayload::TurnEnd {
                        outcome: TurnOutcome::Interrupted,
                        reason: Some(reason.to_owned()),
                    },
                )
            })
            .collect();
        let events = append_in_tx(&tx, &self.redactor, batch)?;
        tx.commit()?;

        // 恢复事件已提交，调用方拿到信封后可直接广播；它们同样能按游标补发。
        Ok(RecoveryReport {
            interrupted: affected,
            events,
        })
    }

    // ---- events ----

    /// 在一个事务内追加一批事件，返回已分配序号的信封（顺序与输入一致）。
    pub fn append(&mut self, batch: Vec<NewEvent>) -> Result<Vec<EventEnvelope>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let envelopes = append_in_tx(&tx, &self.redactor, batch)?;
        tx.commit()?;
        Ok(envelopes)
    }

    /// Persist a provider event and all associated state changes in one transaction.
    pub fn append_provider_event(
        &mut self,
        provider: &str,
        mut item: NewEvent,
        native: Option<NewNativeEvent>,
    ) -> Result<EventEnvelope> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_turn_ref(&tx, item.thread_id, item.turn_id)?;
        self.redactor.redact_event(&mut item.event);
        if let Some(record) = native {
            if record.thread_id != item.thread_id || record.turn_id != item.turn_id {
                return Err(StorageError::Corrupt("provider event native ownership mismatch".into()));
            }
            let mut raw = record.raw;
            self.redactor.redact_json(&mut raw);
            tx.execute(
                "INSERT INTO native_events (thread_id, turn_id, provider, ts_ms, raw_json) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    record.thread_id.to_string(),
                    record.turn_id.map(|t| t.to_string()),
                    record.provider,
                    record.ts_ms,
                    serde_json::to_string(&raw)?
                ],
            )?;
            item.event.native_ref = Some(tx.last_insert_rowid() as u64);
        }
        match &item.event.payload {
            EventPayload::NativeSessionAssigned { native_session_id } => {
                tx.execute("INSERT INTO native_sessions (thread_id, provider, native_session_id, created_ms) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(thread_id, native_session_id) DO NOTHING", params![item.thread_id.to_string(), provider, native_session_id.0, item.ts_ms])?;
            }
            EventPayload::PermissionRequest { request_id, tool, .. } => {
                let turn_id = item
                    .turn_id
                    .ok_or_else(|| StorageError::Corrupt("permission request without turn".into()))?;
                tx.execute("INSERT INTO permission_requests (request_id, thread_id, turn_id, tool, created_ms) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(request_id) DO NOTHING", params![request_id.to_string(), item.thread_id.to_string(), turn_id.to_string(), tool, item.ts_ms])?;
                tx.execute(
                    "UPDATE threads SET status = 'waiting_permission' WHERE thread_id = ?1",
                    [item.thread_id.to_string()],
                )?;
            }
            EventPayload::PermissionResolved { request_id, decision } => {
                let turn = item
                    .turn_id
                    .ok_or_else(|| StorageError::Corrupt("permission resolution without turn".into()))?;
                let decision = match decision {
                    regia_protocol::event::PermissionDecision::Allow => "allow",
                    regia_protocol::event::PermissionDecision::AllowForSession => "allow_for_session",
                    regia_protocol::event::PermissionDecision::Deny => "deny",
                };
                let changed = tx.execute("UPDATE permission_requests SET decision = ?2, decided_ms = ?3 WHERE request_id = ?1 AND thread_id = ?4 AND turn_id = ?5 AND decision IS NULL", params![request_id.to_string(), decision, item.ts_ms, item.thread_id.to_string(), turn.to_string()])?;
                if changed == 0 {
                    let existing: Option<Option<String>> = tx.query_row("SELECT decision FROM permission_requests WHERE request_id = ?1 AND thread_id = ?2 AND turn_id = ?3", params![request_id.to_string(), item.thread_id.to_string(), turn.to_string()], |row| row.get(0)).optional()?;
                    if existing.flatten().as_deref() != Some(decision) {
                        return Err(StorageError::PermissionRequestNotFound(*request_id));
                    }
                }
                tx.execute("UPDATE threads SET status = 'running' WHERE thread_id = ?1 AND status = 'waiting_permission' AND NOT EXISTS (SELECT 1 FROM permission_requests p JOIN turns t ON t.turn_id = p.turn_id WHERE p.thread_id = ?1 AND p.decision IS NULL AND t.status = 'running')", [item.thread_id.to_string()])?;
            }
            EventPayload::TurnEnd { outcome, reason } => {
                let turn = item
                    .turn_id
                    .ok_or_else(|| StorageError::Corrupt("turn end without turn".into()))?;
                let updated = tx.execute("UPDATE turns SET status = ?2, reason = ?3, ended_ms = ?4 WHERE turn_id = ?1 AND status = 'running'", params![turn.to_string(), TurnState::from_outcome(*outcome).as_str(), reason, item.ts_ms])?;
                if updated == 0 {
                    return Err(StorageError::TurnNotRunning(turn));
                }
                let status = if *outcome == TurnOutcome::Interrupted {
                    "interrupted"
                } else {
                    "idle"
                };
                tx.execute(
                    "UPDATE threads SET status = ?3, last_activity_ms = MAX(last_activity_ms, ?2) WHERE thread_id = ?1",
                    params![item.thread_id.to_string(), item.ts_ms, status],
                )?;
            }
            _ => {}
        }
        let envelope = append_in_tx(&tx, &self.redactor, vec![item])?.remove(0);
        tx.commit()?;
        Ok(envelope)
    }

    /// Atomically persist an error and fail its running turn, in that order.
    pub fn fail_turn_with_error(
        &mut self,
        thread: ThreadId,
        turn: TurnId,
        ts_ms: i64,
        code: &str,
    ) -> Result<Vec<EventEnvelope>> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_turn_ref(&tx, thread, Some(turn))?;
        let updated = tx.execute(
            "UPDATE turns SET status = 'failed', reason = ?2, ended_ms = ?3 WHERE turn_id = ?1 AND status = 'running'",
            params![turn.to_string(), code, ts_ms],
        )?;
        if updated == 0 {
            return Err(StorageError::TurnNotRunning(turn));
        }
        tx.execute(
            "UPDATE threads SET status = 'idle', last_activity_ms = MAX(last_activity_ms, ?2) WHERE thread_id = ?1",
            params![thread.to_string(), ts_ms],
        )?;
        let events = append_in_tx(
            &tx,
            &self.redactor,
            vec![
                NewEvent::new(
                    thread,
                    Some(turn),
                    ts_ms,
                    EventPayload::Error {
                        code: code.into(),
                        detail: None,
                    },
                ),
                NewEvent::new(
                    thread,
                    Some(turn),
                    ts_ms,
                    EventPayload::TurnEnd {
                        outcome: TurnOutcome::Failed,
                        reason: Some(code.into()),
                    },
                ),
            ],
        )?;
        tx.commit()?;
        Ok(events)
    }

    /// 已分配的最大 `host_seq`。取持久化高水位而非事件表的最大值：
    /// 删除 Thread 后游标仍不回退，重连客户端不会漏事件。
    pub fn last_host_seq(&self) -> Result<u64> {
        ReadStore::new(&self.conn).last_host_seq()
    }

    /// 分页查询的 SQLite 执行计划，用于确认走索引区间而非全表扫描。
    pub fn paging_query_plan(&self) -> Result<Vec<String>> {
        // 参数化语句不能直接 EXPLAIN，这里内联字面量（仅用于计划检查）。
        let probe = THREAD_EVENTS_SQL
            .replace("?1", "'00000000-0000-0000-0000-000000000000'")
            .replace("?2", "1")
            .replace("?3", "101");
        let mut stmt = self.conn.prepare(&format!("EXPLAIN QUERY PLAN {probe}"))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(3))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// 直接读取 `events` 表的原始列：`(thread_seq, kind 列, event_json.type)`。
    ///
    /// 用于验证 `kind` 列与 JSON 中的 `type` 一致，而不必反序列化 payload。
    pub fn stored_event_kinds(&self, thread_id: ThreadId) -> Result<Vec<(u64, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_seq, kind, json_extract(event_json, '$.type') FROM events
             WHERE thread_id = ?1 ORDER BY thread_seq",
        )?;
        let rows = stmt.query_map([thread_id.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// 按 host_seq 游标读取：返回严格大于 `after_host_seq` 的事件，按 host_seq 升序。
    ///
    /// 游标超出存储可表示范围（> [`SQLITE_MAX_SEQ`]）时视为已到末尾，返回空页，
    /// 而不是让 SQLite 参数绑定失败。
    pub fn events_after(&self, after_host_seq: u64, limit: u32) -> Result<Vec<EventEnvelope>> {
        ReadStore::new(&self.conn).events_after(after_host_seq, limit)
    }

    /// 按 `thread_seq >= from_seq` 分页读取某个 Thread 的事件。只读取请求的窗口。
    ///
    /// 游标超出存储可表示范围（> [`SQLITE_MAX_SEQ`]）时返回空页且 `has_more = false`。
    pub fn thread_events(&self, thread_id: ThreadId, from_seq: u64, limit: u32) -> Result<EventsPage> {
        ReadStore::new(&self.conn).thread_events(thread_id, from_seq, limit)
    }

    // ---- native events ----

    /// 保存 Provider 原生事件（写入前脱敏），返回 `native_seq`。
    ///
    /// `turn_id` 必须属于 `thread_id`（或为 `None`，表示不属于任何回合），
    /// 与规范化事件的引用规则一致，保证诊断查询不会指向不存在的归属。
    pub fn append_native(&mut self, record: NewNativeEvent) -> Result<u64> {
        let mut raw = record.raw;
        self.redactor.redact_json(&mut raw);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_turn_ref(&tx, record.thread_id, record.turn_id)?;
        tx.execute(
            "INSERT INTO native_events (thread_id, turn_id, provider, ts_ms, raw_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                record.thread_id.to_string(),
                record.turn_id.map(|t| t.to_string()),
                record.provider,
                record.ts_ms,
                serde_json::to_string(&raw)?
            ],
        )?;
        let native_seq = tx.last_insert_rowid() as u64;
        tx.commit()?;
        Ok(native_seq)
    }

    /// 某个回合的原生事件，保持接收顺序。
    pub fn native_events_for_turn(&self, turn_id: TurnId) -> Result<Vec<NativeEventRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT native_seq, thread_id, turn_id, provider, ts_ms, raw_json
             FROM native_events WHERE turn_id = ?1 ORDER BY native_seq",
        )?;
        let rows = stmt.query_map([turn_id.to_string()], row_to_native_event)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn native_events_for_thread(&self, thread_id: ThreadId) -> Result<Vec<NativeEventRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT native_seq, thread_id, turn_id, provider, ts_ms, raw_json
             FROM native_events WHERE thread_id = ?1 ORDER BY native_seq",
        )?;
        let rows = stmt.query_map([thread_id.to_string()], row_to_native_event)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- 幂等命令 ----

    /// Reserve before any external side effect. A pending entry is never retried automatically.
    pub fn reserve_command(&mut self, command_id: &str, method: &str, now_ms: i64) -> Result<CommandReservation> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored: Option<(String, String)> = tx
            .query_row(
                "SELECT method, result_json FROM commands WHERE command_id = ?1",
                [command_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((stored_method, raw)) = stored {
            if stored_method != method {
                return Err(StorageError::CommandIdConflict {
                    command_id: command_id.to_owned(),
                    requested: method.to_owned(),
                    stored: stored_method,
                });
            }
            if raw == COMMAND_PENDING {
                return Ok(CommandReservation::Pending);
            }
            return Ok(CommandReservation::Completed(serde_json::from_str(&raw)?));
        }
        tx.execute(
            "INSERT INTO commands (command_id, method, result_json, created_ms) VALUES (?1, ?2, ?3, ?4)",
            params![command_id, method, COMMAND_PENDING, now_ms],
        )?;
        tx.commit()?;
        Ok(CommandReservation::Reserved)
    }

    /// Atomically reserve a create command and record its thread identifier.
    pub fn reserve_create(&mut self, command_id: &str, thread_id: ThreadId, now_ms: i64) -> Result<CommandReservation> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored: Option<(String, String)> = tx
            .query_row(
                "SELECT method, result_json FROM commands WHERE command_id = ?1",
                [command_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((method, raw)) = stored {
            if method != "thread.create" {
                return Err(StorageError::CommandIdConflict {
                    command_id: command_id.to_owned(),
                    requested: "thread.create".to_owned(),
                    stored: method,
                });
            }
            return if raw == COMMAND_PENDING {
                Ok(CommandReservation::Pending)
            } else {
                Ok(CommandReservation::Completed(serde_json::from_str(&raw)?))
            };
        }
        tx.execute(
            "INSERT INTO commands (command_id, method, result_json, created_ms) VALUES (?1, 'thread.create', ?2, ?3)",
            params![command_id, COMMAND_PENDING, now_ms],
        )?;
        tx.execute(
            "INSERT INTO create_reservations (command_id, thread_id) VALUES (?1, ?2)",
            params![command_id, thread_id.to_string()],
        )?;
        tx.commit()?;
        Ok(CommandReservation::Reserved)
    }

    /// Commit the thread and the replayable result together.
    pub fn create_thread_and_complete(&mut self, command_id: &str, info: &ThreadInfo) -> Result<Value> {
        let title = self.redacted_opt(info.title.as_deref());
        let mut stored_info = info.clone();
        stored_info.title = title.clone();
        stored_info.model = self.redacted_opt(info.model.as_deref());
        stored_info.effort = self.redacted_opt(info.effort.as_deref());
        stored_info.permission_mode = self.redacted_opt(info.permission_mode.as_deref());
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO threads (thread_id, provider, cwd, title, status, created_ms, last_activity_ms, last_thread_seq, model, effort, permission_mode) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10)", params![info.thread_id.to_string(), info.provider, info.cwd, title, status_str(info.status), info.created_ms, info.last_activity_ms, stored_info.model, stored_info.effort, stored_info.permission_mode])?;
        if info.title.as_deref().is_some_and(|title| !title.trim().is_empty()) {
            tx.execute(
                "UPDATE threads SET title_source = 'user' WHERE thread_id = ?1",
                [info.thread_id.to_string()],
            )?;
        }
        let raw: String = tx.query_row(
            "SELECT workspace_id FROM threads WHERE thread_id = ?1",
            [info.thread_id.to_string()],
            |row| row.get(0),
        )?;
        stored_info.workspace_id = Some(parse_uuid(&raw)?);
        let mut value = serde_json::to_value(regia_protocol::methods::ThreadCreateResult { thread: stored_info })?;
        self.redactor.redact_json(&mut value);
        let changed = tx.execute("UPDATE commands SET result_json = ?2 WHERE command_id = ?1 AND method = 'thread.create' AND result_json = ?3 AND EXISTS (SELECT 1 FROM create_reservations WHERE command_id = ?1 AND thread_id = ?4)", params![command_id, value.to_string(), COMMAND_PENDING, info.thread_id.to_string()])?;
        if changed != 1 {
            return Err(StorageError::Corrupt(
                "create reservation missing or already completed".into(),
            ));
        }
        tx.commit()?;
        Ok(value)
    }

    /// Resolve reservations left behind by a previous daemon process.
    pub fn recover_pending_creates(&mut self) -> Result<()> {
        let pending: Vec<(String, Option<String>)> = {
            let mut statement = self.conn.prepare("SELECT c.command_id, r.thread_id FROM commands c LEFT JOIN create_reservations r ON r.command_id = c.command_id WHERE c.method = 'thread.create' AND c.result_json = ?1")?;
            let rows = statement.query_map([COMMAND_PENDING], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (command_id, thread_id) in pending {
            let thread = if let Some(thread_id) = thread_id {
                let thread_id: ThreadId = serde_json::from_value(Value::String(thread_id))?;
                self.thread(thread_id)?
            } else {
                // Older databases did not record the create-to-thread link. If any
                // threads exist we cannot prove whether one belongs to this command.
                let count: i64 = self
                    .conn
                    .query_row("SELECT count(*) FROM threads", [], |row| row.get(0))?;
                if count != 0 {
                    continue;
                }
                None
            };
            let value = if let Some(thread) = thread {
                serde_json::to_value(regia_protocol::methods::ThreadCreateResult { thread })?
            } else {
                serde_json::json!({"__regia_command_error": regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::Internal).param("reason", "create_interrupted_before_commit")})
            };
            self.complete_command(&command_id, "thread.create", &value)?;
        }
        Ok(())
    }

    /// Complete a reservation and return the actual redacted value that will be replayed.
    pub fn complete_command(&mut self, command_id: &str, method: &str, result: &Value) -> Result<Value> {
        let mut value = result.clone();
        self.redactor.redact_json(&mut value);
        if value == serde_json::from_str::<Value>(COMMAND_PENDING)? {
            return Err(StorageError::Corrupt("reserved command result".into()));
        }
        let changed = self.conn.execute(
            "UPDATE commands SET result_json = ?3 WHERE command_id = ?1 AND method = ?2 AND result_json = ?4",
            params![command_id, method, value.to_string(), COMMAND_PENDING],
        )?;
        if changed != 1 {
            return Err(StorageError::Corrupt(
                "command reservation missing or already completed".into(),
            ));
        }
        Ok(value)
    }

    /// Release only after the caller has proved that no side effect occurred.
    pub fn release_command(&mut self, command_id: &str, method: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM commands WHERE command_id = ?1 AND method = ?2 AND result_json = ?3",
            params![command_id, method, COMMAND_PENDING],
        )?;
        Ok(())
    }

    /// 已记录的首次结果。
    pub fn command_result(&self, command_id: &str) -> Result<Option<Value>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT result_json FROM commands WHERE command_id = ?1",
                [command_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|json| {
            serde_json::from_str(&json).map_err(|e| StorageError::Corrupt(format!("commands.result_json: {e}")))
        })
        .transpose()
    }

    /// 记录一次命令结果。`command_id` 已存在时不覆盖首次结果。
    ///
    /// 结果中的已知秘密与凭据字段在落库前脱敏；同一个 `command_id` 用于另一个方法时返回
    /// [`StorageError::CommandIdConflict`]。
    pub fn record_command(&mut self, command_id: &str, method: &str, result: &Value, now_ms: i64) -> Result<()> {
        let mut result = result.clone();
        self.redactor.redact_json(&mut result);

        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(stored) = tx
            .query_row(
                "SELECT method FROM commands WHERE command_id = ?1",
                [command_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            tx.rollback()?;
            if stored != method {
                return Err(StorageError::CommandIdConflict {
                    command_id: command_id.to_owned(),
                    requested: method.to_owned(),
                    stored,
                });
            }
            return Ok(());
        }
        tx.execute(
            "INSERT INTO commands (command_id, method, result_json, created_ms) VALUES (?1, ?2, ?3, ?4)",
            params![command_id, method, result.to_string(), now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 以 `command_id` 为键幂等执行命令：副作用与结果记录在同一事务内。
    ///
    /// 重复的 `command_id` 直接返回首次结果且不调用 `body`，因此副作用只发生一次。
    pub fn run_command<T, F>(
        &mut self,
        command_id: regia_protocol::ids::CommandId,
        method: &str,
        now_ms: i64,
        body: F,
    ) -> Result<CommandOutcome<T>>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(&Transaction<'_>, &Redactor) -> Result<T>,
    {
        let key = command_id.to_string();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some((stored_method, raw)) = tx
            .query_row(
                "SELECT method, result_json FROM commands WHERE command_id = ?1",
                [&key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
        {
            // 解码前先比对方法：同一个 command_id 不能把另一个方法的结果解码成当前类型。
            if stored_method != method {
                return Err(StorageError::CommandIdConflict {
                    command_id: key,
                    requested: method.to_owned(),
                    stored: stored_method,
                });
            }
            let value = serde_json::from_str(&raw)
                .map_err(|e| StorageError::Corrupt(format!("commands.result_json for {key}: {e}")))?;
            // 只读，直接结束事务（drop 时隐式回滚，无写入）。
            tx.rollback()?;
            return Ok(CommandOutcome { value, replayed: true });
        }

        let value = body(&tx, &self.redactor)?;
        // 结果同样可能携带凭据：落库前脱敏，库中不得出现调用方注入的秘密。
        let original = serde_json::to_value(&value)?;
        let mut stored = original.clone();
        self.redactor.redact_json(&mut stored);
        // 首次响应就是库里保存的值，重放才会与首次一致。脱敏后无法再表示成 `T` 时
        // 在提交前失败，整笔命令回滚，而不是泄漏原值或留下无法重放的结果。
        let value = if stored == original {
            value
        } else {
            serde_json::from_value(stored.clone())
                .map_err(|e| StorageError::Corrupt(format!("commands.result_json for {key} after redaction: {e}")))?
        };
        tx.execute(
            "INSERT INTO commands (command_id, method, result_json, created_ms) VALUES (?1, ?2, ?3, ?4)",
            params![key, method, serde_json::to_string(&stored)?, now_ms],
        )?;
        tx.commit()?;
        Ok(CommandOutcome { value, replayed: false })
    }

    // ---- 权限请求 ----

    /// 记录权限请求。重复的 `request_id` 保持首次记录。
    pub fn record_permission_request(
        &mut self,
        request_id: PermissionRequestId,
        thread_id: ThreadId,
        turn_id: TurnId,
        tool: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO permission_requests (request_id, thread_id, turn_id, tool, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(request_id) DO NOTHING",
            params![
                request_id.to_string(),
                thread_id.to_string(),
                turn_id.to_string(),
                tool,
                now_ms
            ],
        )?;
        Ok(())
    }

    /// 写入决议。只有首个决议生效；后续返回 [`PermissionDecisionOutcome::AlreadyDecided`]。
    pub fn decide_permission(
        &mut self,
        request_id: PermissionRequestId,
        decision: &str,
        now_ms: i64,
    ) -> Result<PermissionDecisionOutcome> {
        let updated = self.conn.execute(
            "UPDATE permission_requests SET decision = ?2, decided_ms = ?3
             WHERE request_id = ?1 AND decision IS NULL",
            params![request_id.to_string(), decision, now_ms],
        )?;
        if updated == 0 {
            // 区分“不存在”和“已决议”。
            let exists: Option<Option<String>> = self
                .conn
                .query_row(
                    "SELECT decision FROM permission_requests WHERE request_id = ?1",
                    [request_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            return match exists {
                Some(_) => Ok(PermissionDecisionOutcome::AlreadyDecided),
                None => Err(StorageError::PermissionRequestNotFound(request_id)),
            };
        }
        Ok(PermissionDecisionOutcome::Recorded)
    }

    pub fn permission_decision(&self, request_id: PermissionRequestId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT decision FROM permission_requests WHERE request_id = ?1",
                [request_id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }
}

fn parse_host_id(raw: &str) -> Result<HostId> {
    uuid::Uuid::parse_str(raw)
        .map(HostId::from)
        .map_err(|e| StorageError::Corrupt(format!("meta.host_id = {raw:?}: {e}")))
}

fn row_to_turn(row: &rusqlite::Row<'_>) -> rusqlite::Result<TurnRecord> {
    Ok(TurnRecord {
        turn_id: parse_uuid(&row.get::<_, String>(0)?)?,
        thread_id: parse_uuid(&row.get::<_, String>(1)?)?,
        state: TurnState::parse(&row.get::<_, String>(2)?),
        reason: row.get(3)?,
        started_ms: row.get(4)?,
        ended_ms: row.get(5)?,
    })
}

fn row_to_native_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<NativeEventRecord> {
    let raw = from_sql_json(5, row.get::<_, String>(5)?)?;
    Ok(NativeEventRecord {
        native_seq: row.get(0)?,
        thread_id: parse_uuid(&row.get::<_, String>(1)?)?,
        turn_id: row.get::<_, Option<String>>(2)?.map(|s| parse_uuid(&s)).transpose()?,
        provider: row.get(3)?,
        ts_ms: row.get(4)?,
        raw,
    })
}

#[cfg(test)]
mod truncation_tests {
    use super::*;
    use regia_protocol::event::PermissionDecision;
    use serde_json::json;

    #[test]
    fn all_control_payloads_preserve_types_and_identity() {
        let request_id = PermissionRequestId::new();
        let large = "x".repeat(2048);
        let cases = vec![
            EventPayload::TurnStarted,
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Interrupted,
                reason: Some(large.clone()),
            },
            EventPayload::PermissionRequest {
                request_id,
                tool: "shell".into(),
                input: json!({"data": large}),
            },
            EventPayload::PermissionResolved {
                request_id,
                decision: PermissionDecision::Allow,
            },
            EventPayload::UserMessage { text: "x".repeat(2048) },
            EventPayload::NativeSessionAssigned {
                native_session_id: NativeSessionId("session-1".into()),
            },
            EventPayload::ToolCall {
                call_id: "call-1".into(),
                tool: "shell".into(),
                input: json!({"data": "x".repeat(2048)}),
            },
        ];
        for payload in cases {
            let before = serde_json::to_value(&payload).unwrap();
            let mut event = Event::from(payload);
            event.native_type = Some("x".repeat(2048));
            limit_event_to(&mut event, 1024).unwrap();
            let after = serde_json::to_value(&event.payload).unwrap();
            assert_eq!(before["type"], after["type"]);
            for field in [
                "request_id",
                "tool",
                "call_id",
                "outcome",
                "decision",
                "native_session_id",
            ] {
                assert_eq!(before.get(field), after.get(field), "field {field}");
            }
            assert_eq!(event.truncated, Some(true));
            assert!(event.original_bytes.unwrap() > 1024);
            assert!(serde_json::to_vec(&event).unwrap().len() <= 1024);
        }
    }

    #[test]
    fn oversized_identity_is_preserved_even_if_it_exceeds_limit() {
        let id = "i".repeat(2048);
        let mut event = Event::from(EventPayload::ToolCall {
            call_id: id.clone(),
            tool: "tool".into(),
            input: json!({"data": "x".repeat(2048)}),
        });
        limit_event_to(&mut event, 1024).unwrap();
        assert!(
            matches!(event.payload, EventPayload::ToolCall { call_id, input: Value::String(ref value), .. } if call_id == id && value.is_empty())
        );
    }
}
