CREATE TABLE meta (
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

CREATE TABLE native_sessions (
    thread_id         TEXT NOT NULL REFERENCES threads(thread_id),
    provider          TEXT NOT NULL,
    native_session_id TEXT NOT NULL,
    created_ms        INTEGER NOT NULL,
    PRIMARY KEY (thread_id, native_session_id)
);

CREATE TABLE turns (
    turn_id    TEXT PRIMARY KEY,
    thread_id  TEXT NOT NULL REFERENCES threads(thread_id),
    status     TEXT NOT NULL,           -- running | completed | cancelled | failed | interrupted
    reason     TEXT,
    started_ms INTEGER NOT NULL,
    ended_ms   INTEGER
);
CREATE INDEX turns_by_thread ON turns(thread_id, started_ms);

CREATE TABLE native_events (
    native_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id  TEXT NOT NULL,
    turn_id    TEXT,
    provider   TEXT NOT NULL,
    ts_ms      INTEGER NOT NULL,
    raw_json   TEXT NOT NULL
);
CREATE INDEX native_events_by_turn ON native_events(turn_id, native_seq);

CREATE TABLE events (
    host_seq   INTEGER PRIMARY KEY,
    thread_id  TEXT NOT NULL REFERENCES threads(thread_id),
    thread_seq INTEGER NOT NULL,
    turn_id    TEXT,
    ts_ms      INTEGER NOT NULL,
    event_json TEXT NOT NULL,
    UNIQUE (thread_id, thread_seq)
);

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
    decision   TEXT,
    decided_ms INTEGER
);
