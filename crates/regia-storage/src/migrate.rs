use anyhow::Result;
use rusqlite::Connection;

/// 迁移列表：只能追加。
const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_init.sql")];

pub fn current_version(conn: &Connection) -> Result<u32> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

pub fn run(conn: &mut Connection) -> Result<()> {
    let current = current_version(conn)? as usize;
    if current > MIGRATIONS.len() {
        anyhow::bail!("database schema {current} is newer than this build ({})", MIGRATIONS.len());
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as u32)?;
        tx.commit()?;
    }
    Ok(())
}
