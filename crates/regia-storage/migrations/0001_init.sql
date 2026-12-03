-- schema v1
--
-- `meta.schema_version` 由迁移器写入，此处不写。
-- 事件序号：events.host_seq 全局唯一；events.thread_seq 按 thread 连续，由写事务分配。
-- 原生事件与规范化事件通过 turn_id 关联，native_events.native_seq 即 Event.native_ref。
-- host_seq 由 meta.host_seq_high_water 持久化高水位分配：删除 Thread（级联删除事件）
-- 之后序号不得回退，否则重连的客户端会漏事件。

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE threads (
    thread_id        TEXT PRIMARY KEY,
    provider         TEXT NOT NULL,
    cwd              TEXT NOT NULL,
    title            TEXT,
    status           TEXT NOT NULL,
    created_ms       INTEGER NOT NULL,
    last_activity_ms INTEGER NOT NULL,
    last_thread_seq  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX threads_by_activity ON threads(last_activity_ms DESC);

CREATE TABLE native_sessions (
    thread_id         TEXT NOT NULL REFERENCES threads(thread_id) ON DELETE CASCADE,
    provider          TEXT NOT NULL,
    native_session_id TEXT NOT NULL,
    created_ms        INTEGER NOT NULL,
    PRIMARY KEY (thread_id, native_session_id)
);

CREATE TABLE turns (
    turn_id    TEXT PRIMARY KEY,
    thread_id  TEXT NOT NULL REFERENCES threads(thread_id) ON DELETE CASCADE,
    status     TEXT NOT NULL,           -- running | completed | cancelled | failed | interrupted
    reason     TEXT,
    started_ms INTEGER NOT NULL,
    ended_ms   INTEGER
);
CREATE INDEX turns_by_thread ON turns(thread_id, started_ms);
CREATE UNIQUE INDEX turns_one_running_per_thread ON turns(thread_id) WHERE status = 'running';

-- Provider 原生事件，原样保留顺序；写入前脱敏。
CREATE TABLE native_events (
    native_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id  TEXT NOT NULL REFERENCES threads(thread_id) ON DELETE CASCADE,
    turn_id    TEXT REFERENCES turns(turn_id) ON DELETE CASCADE,
    provider   TEXT NOT NULL,
    ts_ms      INTEGER NOT NULL,
    raw_json   TEXT NOT NULL
);
CREATE INDEX native_events_by_turn ON native_events(turn_id, native_seq);
CREATE INDEX native_events_by_thread ON native_events(thread_id, native_seq);

CREATE TABLE events (
    host_seq   INTEGER PRIMARY KEY,
    thread_id  TEXT NOT NULL REFERENCES threads(thread_id) ON DELETE CASCADE,
    thread_seq INTEGER NOT NULL,
    turn_id    TEXT REFERENCES turns(turn_id) ON DELETE CASCADE,
    ts_ms      INTEGER NOT NULL,
    kind       TEXT NOT NULL,           -- 与 event_json.type 一致，便于不解析 JSON 的查询
    native_ref INTEGER,                 -- native_events.native_seq
    event_json TEXT NOT NULL,
    UNIQUE (thread_id, thread_seq)
);

-- 幂等命令：command_id 首次结果。
CREATE TABLE commands (
    command_id  TEXT PRIMARY KEY,
    method      TEXT NOT NULL,
    result_json TEXT NOT NULL,
    created_ms  INTEGER NOT NULL
);

CREATE TABLE permission_requests (
    request_id TEXT PRIMARY KEY,
    thread_id  TEXT NOT NULL,
    turn_id    TEXT NOT NULL,
    tool       TEXT NOT NULL,
    decision   TEXT,                    -- allow | allow_for_session | deny
    created_ms INTEGER NOT NULL,
    decided_ms INTEGER
);
CREATE INDEX permission_requests_by_thread ON permission_requests(thread_id);
