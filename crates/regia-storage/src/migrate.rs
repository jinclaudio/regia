//! 迁移框架：内嵌 SQL 文件，版本记录在 `meta.schema_version`。
//!
//! 迁移只能追加。每个迁移在自己的 `IMMEDIATE` 事务内执行并在同一事务内更新版本号：
//!
//! - 重复启动幂等：版本已是最新时不做任何写入。
//! - 并发打开安全：写锁先于版本检查获取，因此第二个进程不会重复执行迁移。
//! - 版本高于本构建时拒绝打开（[`StorageError::SchemaTooNew`]）。

use crate::error::{Result, StorageError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_create_reservations.sql"),
    include_str!("../migrations/0003_workspaces.sql"),
    include_str!("../migrations/0004_permission_mode.sql"),
    include_str!("../migrations/0005_thread_metadata.sql"),
];

/// 本构建支持的 schema 版本。
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

const SCHEMA_VERSION_KEY: &str = "schema_version";

/// 读取数据库记录的 schema 版本；`meta` 表不存在时为 0。
pub fn current_version(conn: &Connection) -> Result<u32> {
    let has_meta = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_meta {
        return Ok(0);
    }

    let raw: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [SCHEMA_VERSION_KEY], |row| {
            row.get(0)
        })
        .optional()?;
    match raw {
        None => Ok(0),
        Some(value) => value
            .parse::<u32>()
            .map_err(|e| StorageError::Corrupt(format!("meta.{SCHEMA_VERSION_KEY} = {value:?}: {e}"))),
    }
}

fn ensure_not_from_the_future(found: u32) -> Result<()> {
    if found > SCHEMA_VERSION {
        return Err(StorageError::SchemaTooNew {
            found,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(())
}

/// 把数据库迁移到 [`SCHEMA_VERSION`]，返回迁移后的版本。
pub fn run(conn: &mut Connection) -> Result<u32> {
    loop {
        let current = current_version(conn)?;
        ensure_not_from_the_future(current)?;
        if current == SCHEMA_VERSION {
            return Ok(current);
        }

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // 拿到写锁后重新读取，避免与并发打开的进程重复迁移。
        let current = current_version(&tx)?;
        ensure_not_from_the_future(current)?;
        if current == SCHEMA_VERSION {
            tx.commit()?;
            return Ok(current);
        }

        let tx = {
            tx.execute_batch(MIGRATIONS[current as usize])?;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![SCHEMA_VERSION_KEY, (current + 1).to_string()],
            )?;
            tx
        };
        tx.commit()?;
    }
}

#[cfg(test)]
mod workspace_tests {
    use super::*;

    #[test]
    fn legacy_threads_are_grouped_by_cwd_without_losing_data() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(MIGRATIONS[1]).unwrap();
        conn.execute("INSERT INTO meta (key, value) VALUES ('schema_version', '2')", [])
            .unwrap();
        conn.execute_batch(
            "INSERT INTO threads (thread_id, provider, cwd, title, status, created_ms, last_activity_ms) VALUES
            ('a', 'fake', '/old/path', 'first', 'idle', 10, 10),
            ('b', 'fake', '/old/path', 'second', 'idle', 20, 20),
            ('c', 'fake', '/other/path', NULL, 'idle', 30, 30);",
        )
        .unwrap();
        run(&mut conn).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM workspaces", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
        let grouped: i64 = conn
            .query_row(
                "SELECT count(DISTINCT workspace_id) FROM threads WHERE cwd = '/old/path'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(grouped, 1);
        let preserved: i64 = conn
            .query_row(
                "SELECT count(*) FROM threads WHERE title IN ('first', 'second') AND workspace_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 2);
        conn.execute("INSERT INTO threads (thread_id, provider, cwd, status, created_ms, last_activity_ms) VALUES ('d', 'fake', '/old/path', 'idle', 40, 40)", []).unwrap();
        let grouped: i64 = conn
            .query_row(
                "SELECT count(DISTINCT workspace_id) FROM threads WHERE cwd = '/old/path'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(grouped, 1);
        run(&mut conn).unwrap();
    }
}
