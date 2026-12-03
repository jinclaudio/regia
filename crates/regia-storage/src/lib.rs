//! SQLite 事件存储。
//!
//! - WAL 模式；`host_seq` / `thread_seq` 在写事务内分配，保证严格递增、无空洞。
//! - 调用方保证单写者（daemon 中由专用写线程持有 [`Store`]）；读可另开连接。
//! - 事件写入成功后才允许广播（由 core 负责）。

mod migrate;
mod redact;

use anyhow::{Context, Result, bail};
use regia_protocol::event::{Event, EventEnvelope};
use regia_protocol::ids::{ThreadId, TurnId};
use regia_protocol::methods::{ThreadInfo, ThreadStatus};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub use redact::Redactor;

pub struct Store {
    conn: Connection,
    redactor: Redactor,
}

/// 待写入的事件。
pub struct NewEvent {
    pub thread_id: ThreadId,
    pub turn_id: Option<TurnId>,
    pub ts_ms: i64,
    pub event: Event,
}

fn status_str(s: ThreadStatus) -> &'static str {
    match s {
        ThreadStatus::Idle => "idle",
        ThreadStatus::Running => "running",
        ThreadStatus::WaitingPermission => "waiting_permission",
        ThreadStatus::Interrupted => "interrupted",
        ThreadStatus::Failed => "failed",
    }
}

fn parse_status(s: &str) -> ThreadStatus {
    match s {
        "running" => ThreadStatus::Running,
        "waiting_permission" => ThreadStatus::WaitingPermission,
        "interrupted" => ThreadStatus::Interrupted,
        "failed" => ThreadStatus::Failed,
        _ => ThreadStatus::Idle,
    }
}

fn parse_id<T: From<uuid_shim::Uuid>>(s: &str) -> rusqlite::Result<T> {
    uuid_shim::parse(s).map(T::from)
}

mod uuid_shim {
    pub use regia_protocol::ids::Uuid;
    pub fn parse(s: &str) -> rusqlite::Result<Uuid> {
        Uuid::parse_str(s).map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
    }
}

impl Store {
    /// 打开（或创建）数据库并执行迁移。
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        Self::init(conn)
    }

    /// 内存数据库，用于测试。
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate::run(&mut conn)?;
        Ok(Self { conn, redactor: Redactor::default() })
    }

    pub fn set_redactor(&mut self, redactor: Redactor) {
        self.redactor = redactor;
    }

    pub fn schema_version(&self) -> Result<u32> {
        migrate::current_version(&self.conn)
    }

    pub fn create_thread(&mut self, info: &ThreadInfo) -> Result<()> {
        self.conn.execute(
            "INSERT INTO threads (thread_id, provider, cwd, title, status, created_ms, last_activity_ms, last_thread_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![
                info.thread_id.to_string(),
                info.provider,
                info.cwd,
                info.title,
                status_str(info.status),
                info.created_ms,
                info.last_activity_ms
            ],
        )?;
        Ok(())
    }

    pub fn set_thread_status(&mut self, thread_id: ThreadId, status: ThreadStatus) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE threads SET status = ?2 WHERE thread_id = ?1",
            params![thread_id.to_string(), status_str(status)],
        )?;
        if n == 0 {
            bail!("thread {thread_id} not found");
        }
        Ok(())
    }

    pub fn thread(&self, thread_id: ThreadId) -> Result<Option<ThreadInfo>> {
        Ok(self
            .conn
            .query_row(
                "SELECT thread_id, provider, cwd, title, status, created_ms, last_activity_ms, last_thread_seq
                 FROM threads WHERE thread_id = ?1",
                [thread_id.to_string()],
                row_to_thread,
            )
            .optional()?)
    }

    pub fn threads(&self) -> Result<Vec<ThreadInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, provider, cwd, title, status, created_ms, last_activity_ms, last_thread_seq
             FROM threads ORDER BY last_activity_ms DESC",
        )?;
        let rows = stmt.query_map([], row_to_thread)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// 在一个事务内追加一批事件，分配 host_seq 与 thread_seq。
    pub fn append(&mut self, batch: Vec<NewEvent>) -> Result<Vec<EventEnvelope>> {
        let tx = self.conn.transaction()?;
        let mut host_seq: u64 = tx.query_row("SELECT COALESCE(MAX(host_seq), 0) FROM events", [], |r| r.get(0))?;
        let mut out = Vec::with_capacity(batch.len());
        {
            let mut next_thread_seq = tx.prepare_cached(
                "UPDATE threads SET last_thread_seq = last_thread_seq + 1, last_activity_ms = MAX(last_activity_ms, ?2)
                 WHERE thread_id = ?1 RETURNING last_thread_seq",
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO events (host_seq, thread_id, thread_seq, turn_id, ts_ms, event_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for mut ev in batch {
                self.redactor.redact_event(&mut ev.event);
                let thread_seq: u64 = next_thread_seq
                    .query_row(params![ev.thread_id.to_string(), ev.ts_ms], |r| r.get(0))
                    .optional()?
                    .with_context(|| format!("thread {} not found", ev.thread_id))?;
                host_seq += 1;
                insert.execute(params![
                    host_seq,
                    ev.thread_id.to_string(),
                    thread_seq,
                    ev.turn_id.map(|t| t.to_string()),
                    ev.ts_ms,
                    serde_json::to_string(&ev.event)?
                ])?;
                out.push(EventEnvelope {
                    host_seq,
                    thread_id: ev.thread_id,
                    thread_seq,
                    turn_id: ev.turn_id,
                    ts_ms: ev.ts_ms,
                    event: ev.event,
                });
            }
        }
        tx.commit()?;
        Ok(out)
    }

    pub fn last_host_seq(&self) -> Result<u64> {
        Ok(self.conn.query_row("SELECT COALESCE(MAX(host_seq), 0) FROM events", [], |r| r.get(0))?)
    }

    /// 按 host_seq 游标读取（用于订阅补发）。
    pub fn events_after(&self, after_host_seq: u64, limit: u32) -> Result<Vec<EventEnvelope>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT host_seq, thread_id, thread_seq, turn_id, ts_ms, event_json FROM events
             WHERE host_seq > ?1 ORDER BY host_seq LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after_host_seq, limit], row_to_envelope)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// 按 thread_seq 分页读取某个 Thread 的事件（闭区间起点）。
    pub fn thread_events(&self, thread_id: ThreadId, from_seq: u64, limit: u32) -> Result<Vec<EventEnvelope>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT host_seq, thread_id, thread_seq, turn_id, ts_ms, event_json FROM events
             WHERE thread_id = ?1 AND thread_seq >= ?2 ORDER BY thread_seq LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![thread_id.to_string(), from_seq, limit], row_to_envelope)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// 查询已执行命令的结果（幂等）。
    pub fn command_result(&self, command_id: &str) -> Result<Option<serde_json::Value>> {
        let s: Option<String> = self
            .conn
            .query_row("SELECT result_json FROM commands WHERE command_id = ?1", [command_id], |r| r.get(0))
            .optional()?;
        Ok(s.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    pub fn record_command(&mut self, command_id: &str, method: &str, result: &serde_json::Value, now_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO commands (command_id, method, result_json, created_ms) VALUES (?1, ?2, ?3, ?4)",
            params![command_id, method, result.to_string(), now_ms],
        )?;
        Ok(())
    }

    /// 启动恢复：把上次运行中的回合标记为 interrupted，返回受影响的 (thread, turn)。
    /// 调用方随后为每个回合追加 TurnEnd(interrupted) 事件。
    pub fn mark_running_turns_interrupted(&mut self, now_ms: i64, reason: &str) -> Result<Vec<(ThreadId, TurnId)>> {
        let tx = self.conn.transaction()?;
        let affected = {
            let mut stmt = tx.prepare("SELECT thread_id, turn_id FROM turns WHERE status = 'running'")?;
            let rows = stmt.query_map([], |r| {
                Ok((parse_id::<ThreadId>(&r.get::<_, String>(0)?)?, parse_id::<TurnId>(&r.get::<_, String>(1)?)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute(
            "UPDATE turns SET status = 'interrupted', reason = ?2, ended_ms = ?1 WHERE status = 'running'",
            params![now_ms, reason],
        )?;
        tx.execute(
            "UPDATE threads SET status = 'interrupted' WHERE status IN ('running', 'waiting_permission')",
            [],
        )?;
        tx.commit()?;
        Ok(affected)
    }

    pub fn start_turn(&mut self, thread_id: ThreadId, turn_id: TurnId, now_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO turns (turn_id, thread_id, status, started_ms) VALUES (?1, ?2, 'running', ?3)",
            params![turn_id.to_string(), thread_id.to_string(), now_ms],
        )?;
        Ok(())
    }

    pub fn end_turn(&mut self, turn_id: TurnId, status: &str, reason: Option<&str>, now_ms: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE turns SET status = ?2, reason = ?3, ended_ms = ?4 WHERE turn_id = ?1",
            params![turn_id.to_string(), status, reason, now_ms],
        )?;
        Ok(())
    }
}

fn row_to_thread(r: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadInfo> {
    Ok(ThreadInfo {
        thread_id: parse_id(&r.get::<_, String>(0)?)?,
        provider: r.get(1)?,
        cwd: r.get(2)?,
        title: r.get(3)?,
        status: parse_status(&r.get::<_, String>(4)?),
        active_turn: None,
        created_ms: r.get(5)?,
        last_activity_ms: r.get(6)?,
        last_thread_seq: r.get(7)?,
    })
}

fn row_to_envelope(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventEnvelope> {
    let event_json: String = r.get(5)?;
    let event: Event = serde_json::from_str(&event_json)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e)))?;
    Ok(EventEnvelope {
        host_seq: r.get(0)?,
        thread_id: parse_id(&r.get::<_, String>(1)?)?,
        thread_seq: r.get(2)?,
        turn_id: r.get::<_, Option<String>>(3)?.map(|s| parse_id(&s)).transpose()?,
        ts_ms: r.get(4)?,
        event,
    })
}
