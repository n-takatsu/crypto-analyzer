//! SQLite の接続、PRAGMA、スキーマの適用。

pub mod candles;

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Result};

/// 新規作成用のスキーマ（`schema.sql`）。
pub const SCHEMA_SQL: &str = include_str!("../../schema.sql");
/// このコードが想定するスキーマのバージョン。
pub const SCHEMA_VERSION: i64 = 1;

/// このバージョンのコードが必要とするテーブル。初期化後に存在を確認する。
const REQUIRED_TABLES: &[&str] = &[
    "schema_version",
    "exchanges",
    "assets",
    "instruments",
    "instrument_events",
    "fee_schedules",
    "withdrawal_fees",
    "yield_programs",
    "market_events",
    "run_market_events",
    "deposits",
    "phase_events",
    "run_checkpoints",
    "run_gaps",
    "run_resumes",
    "watchlists",
    "watchlist_members",
    "candles",
    "book_snapshots",
    "runs",
    "benchmarks",
    "decisions",
    "orders",
    "fills",
    "yield_events",
    "income_events",
    "transfers",
    "scenario_events",
    "cost_basis_events",
    "equity_snapshots",
    "benchmark_snapshots",
];

/// データベース接続。
pub struct Db {
    conn: Connection,
}

impl Db {
    /// ファイルを開き（なければ作成し）、スキーマを確認・適用する。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let mut db = Db { conn };
        db.init()?;
        Ok(db)
    }

    /// テスト用のメモリ上のデータベース。
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut db = Db { conn };
        db.init()?;
        Ok(db)
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// 現在のスキーマのバージョン。未作成なら `None`。
    pub fn schema_version(&self) -> Result<Option<i64>> {
        schema_version(&self.conn)
    }

    fn init(&mut self) -> Result<()> {
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        match schema_version(&self.conn)? {
            None => apply_schema(&self.conn)?,
            Some(v) if v == SCHEMA_VERSION => {}
            Some(v) if v > SCHEMA_VERSION => {
                return Err(Error::Invalid(format!(
                    "データベースのスキーマ（v{v}）がこのプログラム（v{SCHEMA_VERSION}）より新しいため開けません"
                )));
            }
            Some(v) => {
                return Err(Error::Unsupported(format!(
                    "スキーマ v{v} から v{SCHEMA_VERSION} への移行（migrations/）"
                )));
            }
        }
        verify_tables(&self.conn)
    }
}

fn schema_version(conn: &Connection) -> Result<Option<i64>> {
    let exists: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let v: Option<i64> = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(v)
}

/// `schema.sql` を適用する。最初のエラーで中断し、開いたトランザクションはロールバックする
/// （docs/architecture.md §10.1）。
fn apply_schema(conn: &Connection) -> Result<()> {
    apply_sql(conn, SCHEMA_SQL)
}

/// SQL を適用する。最初のエラーで中断し、開いたトランザクションはロールバックする。
fn apply_sql(conn: &Connection, sql: &str) -> Result<()> {
    if let Err(e) = conn.execute_batch(sql) {
        if !conn.is_autocommit() {
            // 失敗した場合は COMMIT せず、途中までの変更を残さない。
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(Error::Db(e));
    }
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
        return Err(Error::Invalid(
            "スキーマの適用後にトランザクションが閉じていません".into(),
        ));
    }
    Ok(())
}

fn verify_tables(conn: &Connection) -> Result<()> {
    let mut missing = Vec::new();
    for t in REQUIRED_TABLES {
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [t],
            |r| r.get(0),
        )?;
        if !exists {
            missing.push(*t);
        }
    }
    if !missing.is_empty() {
        return Err(Error::Invalid(format!(
            "スキーマが不完全です。欠けているテーブル: {}（古い版のデータベースです。データベースを作り直してください）",
            missing.join(", ")
        )));
    }
    // v1 に後から加えた列（#14 で runs.interval・market_events_digest、#22 で runs.tax_json・
    // equity_snapshots.deposited_jpy・pre_deposit_jpy、#23 で equity_snapshots.unrealized_pnl_jpy を追加。
    // 移行は用意しない、§10.1）
    let added: i64 = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM pragma_table_info('runs')
                  WHERE name IN ('interval', 'market_events_digest', 'tax_json', 'conditions_digest', 'failure_reason'))
              + (SELECT COUNT(*) FROM pragma_table_info('equity_snapshots')
                  WHERE name IN ('deposited_jpy', 'pre_deposit_jpy', 'unrealized_pnl_jpy'))",
        [],
        |r| r.get(0),
    )?;
    // decisions.action に積立の 'accumulate' を含む版か（列だけ足した古い定義を受け付けない）
    let decisions_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'decisions'",
        [],
        |r| r.get(0),
    )?;
    if added == 8 && decisions_sql.contains("'accumulate'") {
        Ok(())
    } else {
        Err(Error::Invalid(
            "データベースのスキーマが古い版です（runs.interval などがありません）。データベースを作り直してください".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_in_memory() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), Some(SCHEMA_VERSION));
    }

    #[test]
    fn reopen_file_and_wal() {
        let dir = std::env::temp_dir().join(format!("ca-test-{}", std::process::id()));
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        {
            let db = Db::open(&path).unwrap();
            let mode: String = db
                .conn()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
        }
        let db = Db::open(&path).unwrap();
        let n: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_schema_leaves_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        let broken = SCHEMA_SQL.replace(
            "CREATE VIEW IF NOT EXISTS v_run_summary AS",
            "CREATE TABLE broken (;\nCREATE VIEW IF NOT EXISTS v_run_summary AS",
        );
        // 本番と同じ適用処理（失敗時のロールバックを含む）を通す
        assert!(apply_sql(&conn, &broken).is_err());
        assert!(conn.is_autocommit(), "トランザクションが残っていない");
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        assert_eq!(schema_version(&conn).unwrap(), None);
    }

    /// 列を足しても decisions.action に 'accumulate' がない古い定義は、作り直しを求めるエラーにする。
    #[test]
    fn decisions_without_accumulate_action_is_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        let old = SCHEMA_SQL.replace(
            "'skipped_data',         -- デモで判断に必要な足が足りないため見送り\n                        'accumulate'            -- 積立の購入（#22）",
            "'skipped_data'",
        );
        assert_ne!(old, SCHEMA_SQL, "置き換えの対象が見つかる");
        apply_sql(&conn, &old).unwrap();
        let e = verify_tables(&conn).err().unwrap();
        assert!(e.to_string().contains("作り直して"), "{e}");
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, SCHEMA_SQL).unwrap();
        assert!(verify_tables(&conn).is_ok());
    }

    /// runs.interval のない（#14 より前の）v1 のデータベースは、作り直しを求めるエラーにする。
    #[test]
    fn old_v1_without_runs_interval_is_rejected() {
        let dir = std::env::temp_dir().join(format!("ca-test-old-{}", std::process::id()));
        let path = dir.join("old.db");
        let _ = std::fs::remove_file(&path);
        Db::open(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("ALTER TABLE runs DROP COLUMN interval")
                .unwrap();
        }
        let e = Db::open(&path).err().unwrap();
        assert!(e.to_string().contains("作り直して"), "{e}");
        let _ = std::fs::remove_file(&path);
    }
}
