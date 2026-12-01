//! スキーマの移行（#28、docs/architecture.md §10.1）。
//!
//! - `schema.sql` は常に最新のスキーマ全体で、新しいデータベースはこれで作る。
//! - 既存のデータベースは、記録されたバージョンから順に移行 SQL を当てて最新にする。
//! - 移行は 1 つずつ 1 つのトランザクションで行い、`schema_version` への記録は最後に行う。
//!   失敗したらロールバックし、そのバージョンのまま止める（途中まで当たった状態を残さない）。
//! - 移行の前に、データベースのファイルを複製しておく（`Db::open`。失敗しても元に戻せるように）。

use rusqlite::Connection;

use crate::{Error, Result};

/// 移行 1 つ（`version` は当てた後のバージョン）。
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// v1 から順の移行 SQL（`migrations/000N_*.sql`）。スキーマを変えたらここに足す（migrations/README.md）。
pub const MIGRATIONS: &[Migration] = &[];

/// 移行の起点（v1）の凍結した写し。移行のテストだけに使う。
#[cfg(test)]
pub const V1_SQL: &str = include_str!("../../migrations/0001_v1.sql");

/// `from` のデータベースに、それより新しい移行を順に当てる。当てた移行の数を返す。
pub fn migrate(conn: &Connection, from: i64, migrations: &[Migration]) -> Result<usize> {
    let mut applied = 0;
    let mut current = from;
    for m in migrations.iter().filter(|m| m.version > from) {
        if m.version != current + 1 {
            return Err(Error::Invalid(format!(
                "移行のバージョンが連続していません（v{current} の次が v{}）",
                m.version
            )));
        }
        apply_one(conn, m)?;
        tracing::info!("スキーマを v{} に移行しました（{}）", m.version, m.name);
        current = m.version;
        applied += 1;
    }
    Ok(applied)
}

/// 移行 1 つを 1 つのトランザクションで当てる。外部キーの確認は、テーブルの作り直しに備えて
/// 移行の間だけ止め、確定の前に `foreign_key_check` で違反がないことを確かめる。
fn apply_one(conn: &Connection, m: &Migration) -> Result<()> {
    // PRAGMA foreign_keys はトランザクションの中では変えられないため、外で止める
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let result = (|| -> Result<()> {
        conn.execute_batch("BEGIN")?;
        conn.execute_batch(m.sql)?;
        let violations: i64 =
            conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })?;
        if violations > 0 {
            return Err(Error::Invalid(format!(
                "移行 v{}（{}）の後に外部キーの違反が {violations} 件あります",
                m.version, m.name
            )));
        }
        conn.execute(
            "INSERT INTO schema_version (version, applied_at) VALUES (?1, ?2)",
            rusqlite::params![m.version, chrono::Utc::now().timestamp_millis()],
        )?;
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();
    if result.is_err() && !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    result.map_err(|e| {
        Error::Invalid(format!(
            "スキーマの移行 v{}（{}）に失敗しました（データベースは v{} のままです）: {e}",
            m.version,
            m.name,
            m.version - 1
        ))
    })
}

/// テーブル・列・索引・ビューの形（比較用）。列は名前の順、ほかは名前の順に並べる。
#[cfg(test)]
pub fn shape(conn: &Connection) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT type, name, tbl_name FROM sqlite_master
         WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )?;
    let objs: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for (ty, name, tbl) in objs {
        match ty.as_str() {
            "table" => {
                let mut cols: Vec<String> = conn
                    .prepare(&format!("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('{name}')"))?
                    .query_map([], |r| {
                        Ok(format!(
                            "{}:{}:{}:{:?}:{}",
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, i64>(4)?
                        ))
                    })?
                    .collect::<std::result::Result<_, _>>()?;
                cols.sort();
                out.push(format!("table {name} [{}]", cols.join(", ")));
            }
            "index" => {
                let cols: Vec<String> = conn
                    .prepare(&format!(
                        "SELECT name FROM pragma_index_info('{name}') ORDER BY seqno"
                    ))?
                    .query_map([], |r| {
                        r.get::<_, Option<String>>(0).map(|n| n.unwrap_or_default())
                    })?
                    .collect::<std::result::Result<_, _>>()?;
                out.push(format!("index {name} on {tbl} ({})", cols.join(", ")));
            }
            other => out.push(format!("{other} {name}")),
        }
    }
    Ok(out)
}
