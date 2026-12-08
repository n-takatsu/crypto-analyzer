//! SQLite の接続、PRAGMA、スキーマの適用。

pub mod backup;
pub mod candles;
pub mod migrations;
pub mod runs;

use crate::files::ShowPath as _;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Result};

/// 新規作成用のスキーマ（`schema.sql`。常に最新のスキーマ全体）。
pub const SCHEMA_SQL: &str = include_str!("../../schema.sql");
/// このコードが想定するスキーマのバージョン（`schema.sql` が記録するバージョン。移行の最後のバージョン）。
pub const SCHEMA_VERSION: i64 = 6;

/// スキーマの SQL が作るテーブルと列（テーブル名 → 列名）。SQL を空のメモリ上のデータベースに当てて調べる。
fn tables_of(sql: &str) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
    let conn = Connection::open_in_memory()?;
    apply_sql(&conn, sql)?;
    let mut stmt = conn.prepare(
        "SELECT m.name, c.name FROM sqlite_master AS m, pragma_table_info(m.name) AS c
         WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%' ORDER BY m.name, c.cid",
    )?;
    let mut out: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (t, c) = row?;
        out.entry(t).or_default().push(c);
    }
    Ok(out)
}

/// 移行の起点（v1）と最新のスキーマが作るテーブルと列（一度だけ調べる）。
fn required_shape(
    latest: bool,
) -> Result<&'static std::collections::BTreeMap<String, Vec<String>>> {
    type Shape = std::collections::BTreeMap<String, Vec<String>>;
    static V1: std::sync::OnceLock<Shape> = std::sync::OnceLock::new();
    static LATEST: std::sync::OnceLock<Shape> = std::sync::OnceLock::new();
    let (cell, sql) = if latest {
        (&LATEST, SCHEMA_SQL)
    } else {
        (&V1, migrations::V1_SQL)
    };
    if let Some(s) = cell.get() {
        return Ok(s);
    }
    let shape = tables_of(sql)?;
    Ok(cell.get_or_init(|| shape))
}

/// `conn` のデータベースに、`shape` のテーブルと列がすべてあるか確かめる（余分な列・テーブルはあってよい）。
/// 欠けていれば、欠けたものを並べたエラーにする（#34。後の report などで失敗する前に、開くときに止める）。
fn check_shape(
    conn: &Connection,
    shape: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let mut missing_tables = Vec::new();
    let mut missing_columns = Vec::new();
    for (t, cols) in shape {
        // テーブルであること（同じ名前のビューでは足りない）
        let is_table: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [t],
            |r| r.get(0),
        )?;
        if !is_table {
            missing_tables.push(t.clone());
            continue;
        }
        let have: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")?
            .query_map([t], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if have.is_empty() {
            missing_tables.push(t.clone());
            continue;
        }
        for c in cols {
            if !have.contains(c) {
                missing_columns.push(format!("{t}.{c}"));
            }
        }
    }
    if missing_tables.is_empty() && missing_columns.is_empty() {
        return Ok(());
    }
    let mut parts = Vec::new();
    if !missing_tables.is_empty() {
        parts.push(format!("欠けているテーブル: {}", missing_tables.join(", ")));
    }
    if !missing_columns.is_empty() {
        parts.push(format!("欠けている列: {}", missing_columns.join(", ")));
    }
    Err(Error::Invalid(format!(
        "スキーマが不完全です。{}（古い版か、壊れたデータベースです。データベースを作り直してください。写しなら、正しい写しから復元してください）",
        parts.join("。")
    )))
}

/// 移行しない開き方（[`Db::open_without_migration`]）で、版が合わなかった理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaMismatch {
    /// 古い（移行できる版）。`db init` で移行すれば開ける
    Old { found: i64, latest: i64 },
    /// このプログラムより新しい（プログラムが古い）
    TooNew { found: i64, latest: i64 },
    /// 移行の起点（v1）より古い。移行できないので作り直す
    BeforeBaseline { found: i64 },
}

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
        let conn = Connection::open_with_flags(file_path(path), open_flags())?;
        let mut db = Db { conn };
        db.init(Some(path), migrations::MIGRATIONS)?;
        // スキーマを確かめてから（開けないデータベースの形を変えないように）、WAL にして -wal・-shm を残す
        ensure_wal(&db.conn)?;
        persist_wal(&db.conn)?;
        Ok(db)
    }

    /// ファイルを、移行せずに開く（操作画面用、#55）。なければ新規作成として `schema.sql` で作る
    /// （移行ではない）。版がこのプログラムの版と違えば、何も変えずに `Ok(Err(..))` を返す。
    pub fn open_without_migration(
        path: impl AsRef<Path>,
    ) -> Result<std::result::Result<Self, SchemaMismatch>> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open_with_flags(file_path(path), open_flags())?;
        let latest = migrations::MIGRATIONS.last().map_or(1, |m| m.version);
        match schema_version(&conn)? {
            None => {}
            Some(v) if v == latest => {}
            Some(v) if v > latest => return Ok(Err(SchemaMismatch::TooNew { found: v, latest })),
            Some(v) if v < 1 => return Ok(Err(SchemaMismatch::BeforeBaseline { found: v })),
            Some(1) if verify_v1(&conn).is_err() => {
                return Ok(Err(SchemaMismatch::BeforeBaseline { found: 1 }));
            }
            Some(v) => return Ok(Err(SchemaMismatch::Old { found: v, latest })),
        }
        // ここからは、新規作成か、版が合うデータベースの確認だけ（確かめた後に別の処理が移行して
        // いても、移行後の版はこのプログラムの版なので、移行は起きない）
        let mut db = Db { conn };
        db.init(Some(path), migrations::MIGRATIONS)?;
        ensure_wal(&db.conn)?;
        persist_wal(&db.conn)?;
        Ok(Ok(db))
    }

    /// 写しの一時ファイルを、起動時と同じ確認・移行にかけて開く（移行前の複製は作らない。
    /// 一時ファイルそのものが写しなので）。復元で、置き換える前に開けることを確かめるのに使う。
    pub(crate) fn open_copy(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(file_path(path), open_flags())?;
        let mut db = Db { conn };
        db.init(None, migrations::MIGRATIONS)?;
        // 写し（VACUUM INTO）は WAL でない形で作られるので、復元で置き換える前に WAL にしておく
        ensure_wal(&db.conn)?;
        Ok(db)
    }

    /// メモリ上のデータベース（テストと、操作画面の記録しない試算で使う）。
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut db = Db { conn };
        db.init(None, migrations::MIGRATIONS)?;
        Ok(db)
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// データベースの識別子（#42）。作成時（移行時）に決めたランダムな値。写し・復元したデータベースも
    /// 元と同じ値を持つ。
    pub fn identity(&self) -> Result<String> {
        identity(&self.conn)
    }

    /// 現在のスキーマのバージョン。未作成なら `None`。
    pub fn schema_version(&self) -> Result<Option<i64>> {
        schema_version(&self.conn)
    }

    fn init(&mut self, path: Option<&Path>, migrations: &[migrations::Migration]) -> Result<()> {
        let latest = migrations.last().map_or(1, |m| m.version);
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        match schema_version(&self.conn)? {
            None => apply_schema(&self.conn)?,
            Some(v) if v == latest => {}
            Some(v) if v > latest => {
                return Err(Error::Invalid(format!(
                    "データベースのスキーマ（v{v}）がこのプログラム（v{latest}）より新しいため開けません"
                )));
            }
            Some(v) if v < 1 => {
                return Err(Error::Invalid(format!(
                    "データベースのスキーマ（v{v}）は移行できない古い版です。データベースを作り直してください"
                )));
            }
            Some(v) => {
                // 移行の起点（v1）の形を確かめる。v1 より古い形（#17 より前）は移行できない
                if v == 1 {
                    verify_v1(&self.conn)?;
                }
                let mut snapshot = None;
                if let Some(p) = path {
                    // 基準は複製の前に読む（読んだ後の書き込みは、移行の始めの確認で見つかる）
                    snapshot = Some(
                        self.conn
                            .query_row("PRAGMA data_version", [], |r| r.get(0))?,
                    );
                    let backup = backup_before_migration(&self.conn, p, v)?;
                    tracing::info!(
                        "スキーマを v{v} から v{latest} に移行します（移行前の複製: {}）",
                        backup.shown()
                    );
                }
                migrations::migrate_after_snapshot(
                    &self.conn,
                    v,
                    migrations,
                    &verify_tables,
                    snapshot,
                )?;
            }
        }
        verify_tables(&self.conn)
    }
}

/// データベースを WAL モードにする（既に WAL なら何もしない）。新しく作るときは `schema.sql` で
/// WAL にするが、`VACUUM INTO` で作った写し（バックアップ）は WAL でない形になる。そのため、写しを
/// 復元したデータベースが WAL でないまま残り、閲覧ツールの読み取りがデモの書き込みを待たせることが
/// あった（#43 で見つけた）。開くたびに確かめて WAL にする。
fn ensure_wal(conn: &Connection) -> Result<()> {
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::Invalid(format!(
            "データベースを WAL モードにできません（今のモード: {mode}）"
        )));
    }
    Ok(())
}

/// 最後の接続を閉じても `-wal`・`-shm` を消さずに残す（`SQLITE_FCNTL_PERSIST_WAL`、#43）。
///
/// 閲覧専用のアカウント（データの置き場に書き込めない）で閲覧ツールを動かすため。WAL モードの
/// データベースを読むには `-shm` が要り、読み取りだけのアカウントは `-shm` を作れない。残しておけば、
/// デモなどが止まっている間も、閲覧ツールは読み取りだけで開ける（`-shm` は書けなくても読める、
/// SQLite 3.22 以上）。`-wal` は閉じるときにデータベースへ書き戻してから残すので、中身は増えない。
fn persist_wal(conn: &Connection) -> Result<()> {
    let mut on: std::os::raw::c_int = 1;
    // SAFETY: `conn.handle()` は `conn` が生きている間有効な接続を指す。`SQLITE_FCNTL_PERSIST_WAL` は
    // 4 番目の引数を int へのポインタとして読み書きするだけで、呼び出しの後には残さない
    let rc = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&mut on as *mut std::os::raw::c_int).cast(),
        )
    };
    match rc {
        rusqlite::ffi::SQLITE_OK => Ok(()),
        // ファイルを持たない（メモリ上の）データベースや、この操作のない VFS では何もしない
        rusqlite::ffi::SQLITE_NOTFOUND => Ok(()),
        rc => Err(Error::Invalid(format!(
            "データベースの WAL を残す設定ができません（SQLite のエラー {rc}）"
        ))),
    }
}

/// データベースの識別子（`db_identity`、#42）。
pub fn identity(conn: &Connection) -> Result<String> {
    conn.query_row(
        "SELECT db_id FROM db_identity WHERE singleton = 1",
        [],
        |r| r.get(0),
    )
    .map_err(|e| Error::Invalid(format!("データベースの識別子を読めません: {e}")))
}

/// SQLite のファイル（写しなど）を読み取り専用で開き、データベースの識別子を読む。識別子の
/// テーブルがない（v4 より前の版が作った）ファイルなら `Ok(None)`。開けない・読めない、
/// またはテーブルはあるのに識別子がないファイルはエラー（旧形式と区別する、#42）。
pub fn identity_of_file(path: &Path) -> Result<Option<String>> {
    let conn = Connection::open_with_flags(
        file_path(path),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let has_table: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'db_identity'",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    identity(&conn).map(Some)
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

/// 移行の前に、データベースのファイルを `<ファイル名>.v<旧バージョン>-<時刻>.bak` に複製する（#28）。
/// `VACUUM INTO` で、書き込み中の WAL も含めた一貫した写しを作る。
///
/// 写しはまず `<名前>.partial` に作り、書き終えて同期し、中身の版が `from` であることを確かめてから
/// 最終の名前に付け替える（#34）。途中で止まっても、不完全なファイルを `.bak` の名前で残さない。
/// 複製を作る前に別の処理が先に移行していた（中身が新しい版）なら、古い版の名前で残さずに消して
/// エラーにする（開き直せば、移行済みのデータベースとして開ける）。
fn backup_before_migration(
    conn: &Connection,
    path: &Path,
    from: i64,
) -> Result<std::path::PathBuf> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ");
    let name = format!(
        "{}.v{from}-{stamp}.bak",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "db".into())
    );
    let backup = path.with_file_name(name);
    let mut partial = backup.as_os_str().to_owned();
    partial.push(".partial");
    let partial = std::path::PathBuf::from(partial);
    // 複製は、作った時点から持ち主だけが読み書きできる空のファイルとして作り、そこへ書き込む
    create_private_file(&partial)?;
    let made = (|| -> Result<()> {
        conn.execute("VACUUM INTO ?1", [partial.to_string_lossy().to_string()])?;
        let copied: Option<i64> = Connection::open_with_flags(
            file_path(&partial),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))?;
        if copied != Some(from) {
            return Err(Error::Invalid(format!(
                "移行前の複製を作る間に、別の処理がスキーマを移行しました（v{from} → v{}）。開き直してください",
                copied.map_or("なし".into(), |v| v.to_string())
            )));
        }
        crate::daemon::sync_file(&partial)?;
        // 同じ名前があれば置き換えない（ハードリンクは同じ名前があれば失敗する）
        std::fs::hard_link(&partial, &backup)
            .or_else(|_| {
                if backup.exists() {
                    Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
                } else {
                    // ハードリンクを使えない場所では付け替える
                    std::fs::rename(&partial, &backup)
                }
            })
            .map_err(|e| Error::Invalid(format!("{} を作れません: {e}", backup.shown())))?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&partial);
    made?;
    // 名前を残すためにディレクトリも同期する（親が空の名前なら今のディレクトリ）
    let dir = backup
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    crate::daemon::sync_dir(dir)?;
    Ok(backup)
}

/// データベースを開くときのフラグ。名前を URI として読まない。
pub(crate) fn open_flags() -> rusqlite::OpenFlags {
    rusqlite::OpenFlags::default() & !rusqlite::OpenFlags::SQLITE_OPEN_URI
}

/// SQLite に渡すファイルの名前。同梱の SQLite は URI を既定で読む（`SQLITE_USE_URI`）ため、
/// フラグを外しても `file:` で始まる名前は URI として読まれる。相対パスで `file:` で始まる名前は
/// `./` を付けて、その名前のファイル（ロックの名前と同じファイル）を開くようにする。
pub(crate) fn file_path(path: &Path) -> std::path::PathBuf {
    let uri_like = path
        .as_os_str()
        .to_str()
        .is_some_and(|s| s.starts_with("file:"));
    if uri_like && path.is_relative() {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// 持ち主だけが読み書きできる空のファイルを新しく作る（Unix では作った時点から 0600）。
/// 元のファイルの権限は写さない（持ち主・グループが違うと、同じ権限でも読める人が変わるため）。
pub(crate) fn create_private_file(path: &Path) -> Result<()> {
    try_create_private_file(path)
        .map_err(|e| Error::Invalid(format!("{} を作れません: {e}", path.shown())))
}

/// 持ち主だけが読み書きできる空のファイルを新しく作る（同じ名前があれば `AlreadyExists` のまま返す）。
pub(crate) fn try_create_private_file(path: &Path) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map(|_| ())
}

/// このコードが必要とする形（最新のスキーマ）か確かめる。最新の版と記録されたデータベースは、
/// `schema.sql` のテーブルと列がすべてあるかを確かめる（#34）。それより前の版と記録されたもの（移行の
/// テストで偽の移行を当てたものなど）は、移行の起点（v1）の形を確かめる。
fn verify_tables(conn: &Connection) -> Result<()> {
    verify_v1(conn)?;
    let version: Option<i64> =
        conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))?;
    if version.is_some_and(|v| v >= SCHEMA_VERSION) {
        check_shape(conn, required_shape(true)?)?;
    }
    Ok(())
}

/// 移行の起点（v1、#17 の時点の形）か確かめる。これより古い v1 は移行できないので作り直しを求める。
fn verify_v1(conn: &Connection) -> Result<()> {
    // v1 のテーブルと列がすべてあるか（#34。一部の列だけでなく、必要な列をすべて確かめる）
    check_shape(conn, required_shape(false)?)?;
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
    fn file_names_are_not_read_as_uri() {
        // 相対パスで file: で始まる名前は ./ を付けて、その名前のファイルとして開く
        assert_eq!(file_path(Path::new("file:m.db")), Path::new("./file:m.db"));
        assert_eq!(file_path(Path::new("m.db")), Path::new("m.db"));
        assert_eq!(
            file_path(Path::new("/x/file:m.db")),
            Path::new("/x/file:m.db")
        );
    }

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
        // 閉じた後も -wal・-shm を残す（閲覧専用のアカウントが読み取りだけで開けるように、#43）
        for ext in ["-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(ext);
            assert!(Path::new(&p).exists(), "{ext} が残っていない");
        }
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

    /// 必要な列が 1 つでも欠けたデータベースは、開くときに止める（#34。後の report などで失敗させない）。
    /// v1 からあるテーブルの列も、v3 で足したテーブルの列も確かめる。
    #[test]
    fn database_missing_a_required_column_is_rejected() {
        for (table, column) in [("run_gaps", "notes_json"), ("deleted_runs", "status")] {
            let dir =
                std::env::temp_dir().join(format!("ca-test-cols-{table}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("cols.db");
            Db::open(&path).unwrap();
            {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
                    .unwrap();
            }
            let e = Db::open(&path).err().unwrap().to_string();
            assert!(e.contains(&format!("{table}.{column}")), "{e}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 移行前の複製は、書き終えて中身の版を確かめてから `.bak` の名前にする（#34）。中身が別の版
    /// （作る間に別の処理が移行した）なら残さず、作りかけ（`.partial`）も残さない。
    #[test]
    fn migration_backup_is_published_only_when_complete() {
        let dir = std::env::temp_dir().join(format!("ca-test-migbak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("m.db");
        let db = Db::open(&path).unwrap();
        let files = || -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.contains(".v"))
                .collect();
            v.sort();
            v
        };
        // 中身の版（SCHEMA_VERSION）と違う版の複製として作ろうとすると、残さずにエラー
        let e = backup_before_migration(db.conn(), &path, 1).unwrap_err();
        assert!(
            e.to_string().contains("別の処理がスキーマを移行しました"),
            "{e}"
        );
        assert!(files().is_empty(), "{:?}", files());
        // 中身の版と同じなら、.bak だけが残る
        let b = backup_before_migration(db.conn(), &path, SCHEMA_VERSION).unwrap();
        assert!(b.exists());
        assert_eq!(files().len(), 1, "{:?}", files());
        assert!(files()[0].ends_with(".bak"));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同じ名前のビューはテーブルの代わりにならない（#34）。
    #[test]
    fn a_view_in_place_of_a_table_is_rejected() {
        let dir = std::env::temp_dir().join(format!("ca-test-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("v.db");
        Db::open(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP TABLE run_gaps;
                 CREATE VIEW run_gaps AS SELECT 1 AS gap_id, 1 AS run_id, 0 AS gap_from,
                   0 AS gap_to, 1 AS missed, '[]' AS notes_json;",
            )
            .unwrap();
        }
        let e = Db::open(&path).err().unwrap().to_string();
        assert!(e.contains("欠けているテーブル: run_gaps"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 移行は版を記録してから確定の前に最新の形を確かめる（#34）。足すはずのテーブルが別の形で
    /// 先にあって移行 SQL（IF NOT EXISTS）が作り直さなければ、最後の移行を確定せずに止める。
    #[test]
    fn migration_is_verified_against_the_latest_shape_before_commit() {
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, V1_SQL).unwrap();
        migrations::migrate(&conn, 1, &MIGRATIONS[..1], &verify_v1).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), Some(2));
        conn.execute_batch("CREATE TABLE deleted_runs (run_id INTEGER PRIMARY KEY)")
            .unwrap();
        let e = migrations::migrate(&conn, 2, MIGRATIONS, &verify_tables)
            .unwrap_err()
            .to_string();
        assert!(e.contains("deleted_runs."), "{e}");
        // 最後の移行（v4）は確定しない（途中の v3 は確かめずに確定する。形は最後の移行で確かめる）
        assert_eq!(schema_version(&conn).unwrap(), Some(SCHEMA_VERSION - 1));
    }

    /// データベースは作成時（移行時）に識別子を持ち、写しは同じ識別子を持つ。別のデータベースは
    /// 別の識別子になる（#42）。
    #[test]
    fn databases_have_an_identity_kept_by_copies() {
        let a = Db::open_in_memory().unwrap();
        let b = Db::open_in_memory().unwrap();
        let ia = a.identity().unwrap();
        assert_eq!(ia.len(), 32);
        assert!(ia.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(ia, b.identity().unwrap());
        // 移行で足したデータベースも識別子を持つ
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, V1_SQL).unwrap();
        migrations::migrate(&conn, 1, MIGRATIONS, &verify_tables).unwrap();
        assert_eq!(identity(&conn).unwrap().len(), 32);
        // 写し（VACUUM INTO）は同じ識別子
        let dir = std::env::temp_dir().join(format!("ca-test-ident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("copy.db");
        a.conn()
            .execute("VACUUM INTO ?1", [copy.to_string_lossy().to_string()])
            .unwrap();
        assert_eq!(identity_of_file(&copy).unwrap(), Some(ia));
        // 開けないファイルは、識別子のない旧形式（None）と区別してエラーにする
        assert!(identity_of_file(&dir.join("none.db")).is_err());
        // 識別子のテーブルがない（v4 より前の）ファイルは None
        let old = dir.join("v1.db");
        let c = Connection::open(&old).unwrap();
        apply_sql(&c, V1_SQL).unwrap();
        drop(c);
        assert_eq!(identity_of_file(&old).unwrap(), None);
        // テーブルはあるのに識別子の行がないファイルはエラー
        let c = Connection::open(&copy).unwrap();
        c.execute("DELETE FROM db_identity", []).unwrap();
        drop(c);
        assert!(identity_of_file(&copy).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    use migrations::{MIGRATIONS, Migration, V1_SQL, shape};

    /// 形の比較に加え、テーブル・ビューの定義に現れる文字列の定数（CHECK の候補など）も比べる。
    /// pragma_table_info には CHECK 制約が出ないため（'accumulate' の追加漏れなどを見つける）。
    fn shape_with_literals(conn: &Connection) -> Vec<String> {
        let mut out = shape(conn).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT type, name, sql FROM sqlite_master
                 WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name",
            )
            .unwrap();
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        for (ty, name, sql) in rows {
            let mut lits = migrations::sql_literals(&sql);
            lits.sort_unstable();
            out.push(format!("{ty} {name} literals {lits:?}"));
        }
        out
    }

    /// `schema.sql`（最新）で作った形と、v1 に移行 SQL を順に当てた形が一致する。
    /// スキーマを変えて移行 SQL を書き忘れた（または食い違った）ときに失敗する（#28）。
    #[test]
    fn schema_sql_matches_v1_plus_migrations() {
        let latest = Connection::open_in_memory().unwrap();
        apply_sql(&latest, SCHEMA_SQL).unwrap();
        let migrated = Connection::open_in_memory().unwrap();
        apply_sql(&migrated, V1_SQL).unwrap();
        migrations::migrate(&migrated, 1, MIGRATIONS, &verify_tables).unwrap();
        assert_eq!(shape_with_literals(&latest), shape_with_literals(&migrated));
        assert_eq!(schema_version(&latest).unwrap(), Some(SCHEMA_VERSION));
        assert_eq!(schema_version(&migrated).unwrap(), Some(SCHEMA_VERSION));
        assert_eq!(MIGRATIONS.last().map_or(1, |m| m.version), SCHEMA_VERSION);
    }

    /// 比較が食い違いを見つけられること（列・CHECK の候補の違い）。
    #[test]
    fn shape_comparison_detects_differences() {
        let base = Connection::open_in_memory().unwrap();
        apply_sql(&base, SCHEMA_SQL).unwrap();
        let col = Connection::open_in_memory().unwrap();
        apply_sql(&col, SCHEMA_SQL).unwrap();
        col.execute_batch("ALTER TABLE runs ADD COLUMN extra TEXT")
            .unwrap();
        assert_ne!(shape_with_literals(&base), shape_with_literals(&col));
        let lit = Connection::open_in_memory().unwrap();
        apply_sql(
            &lit,
            &SCHEMA_SQL.replace(
                "'skipped_data',         -- デモで判断に必要な足が足りないため見送り\n                        'accumulate'            -- 積立の購入（#22）",
                "'skipped_data'",
            ),
        )
        .unwrap();
        assert_ne!(shape_with_literals(&base), shape_with_literals(&lit));
        // 書き換えた SQL で作った形が base と違うことを確かめる
        let differs = |from: &str, to: &str| {
            let changed = SCHEMA_SQL.replace(from, to);
            assert_ne!(changed, SCHEMA_SQL, "置き換えの対象が見つかる: {from}");
            let c = Connection::open_in_memory().unwrap();
            apply_sql(&c, &changed).unwrap();
            shape_with_literals(&base) != shape_with_literals(&c)
        };
        // ビューの式だけの違い
        assert!(differs(
            "ELSE l.total_jpy / CAST(r.initial_jpy AS REAL) - 1 END AS total_return",
            "ELSE l.total_jpy / CAST(r.initial_jpy AS REAL) + 1 END AS total_return"
        ));
        // UNIQUE 制約（自動索引）だけの違い
        assert!(differs(
            "name            TEXT NOT NULL UNIQUE,",
            "name            TEXT NOT NULL,"
        ));
        // UNIQUE の照合順序だけの違い
        assert!(differs(
            "name            TEXT NOT NULL UNIQUE,",
            "name            TEXT NOT NULL COLLATE NOCASE UNIQUE,"
        ));
        // 外部キーだけの違い
        assert!(differs(
            "exchange            TEXT NOT NULL REFERENCES exchanges(exchange), -- 価格データと執行の取引所",
            "exchange            TEXT NOT NULL, -- 価格データと執行の取引所"
        ));
        // 式の索引の、式だけの違い（構成列・一意性・照合順序は同じ）
        let with_index = |expr: &str| {
            let c = Connection::open_in_memory().unwrap();
            apply_sql(&c, SCHEMA_SQL).unwrap();
            c.execute_batch(&format!(
                "CREATE UNIQUE INDEX test_name ON exchanges({expr}(name));"
            ))
            .unwrap();
            shape_with_literals(&c)
        };
        assert_ne!(with_index("lower"), with_index("length"));
        // 注釈・空白だけの違いは同じとみなす
        assert!(!differs(
            "ELSE l.total_jpy / CAST(r.initial_jpy AS REAL) - 1 END AS total_return",
            "ELSE l.total_jpy / CAST(r.initial_jpy AS REAL)   -   1 -- 注釈\n   END AS total_return"
        ));
    }

    /// 最後の移行の後に必要な形でなければ（必要な列を消すなど）、確定せず元のバージョンのまま止める。
    #[test]
    fn migration_breaking_required_shape_is_rolled_back() {
        let (dir, path) = temp_db("shape");
        open_v1(&path);
        let bad = Migration {
            version: 2,
            name: "test_rename",
            sql: "ALTER TABLE runs RENAME COLUMN conditions_digest TO conditions_hash;",
        };
        let e = open_with(&path, &[bad]).err().unwrap();
        assert!(e.to_string().contains("v1 のままです"), "{e}");
        let db = open_v1(&path);
        assert_eq!(db.schema_version().unwrap(), Some(1));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 並びの途中に飛びがあれば、1 つも当てずに止める。
    #[test]
    fn gap_after_first_step_applies_nothing() {
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, V1_SQL).unwrap();
        let v4 = Migration {
            version: 4,
            name: "test_v4",
            sql: "CREATE TABLE test_v4 (id INTEGER PRIMARY KEY);",
        };
        let e = migrations::migrate(&conn, 1, &[FAKE_V2, v4], &verify_tables)
            .err()
            .unwrap();
        assert!(e.to_string().contains("連続していません"), "{e}");
        assert_eq!(schema_version(&conn).unwrap(), Some(1));
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'test_extra'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "v2 も当てない");
    }

    /// 移行 SQL がトランザクションを終えたら失敗にする。
    #[test]
    fn migration_that_commits_is_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, V1_SQL).unwrap();
        let bad = Migration {
            version: 2,
            name: "test_commit",
            sql: "CREATE TABLE test_c (id INTEGER PRIMARY KEY); COMMIT;",
        };
        let e = migrations::migrate(&conn, 1, &[bad], &verify_tables)
            .err()
            .unwrap();
        assert!(e.to_string().contains("COMMIT があります"), "{e}");
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'test_c'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "COMMIT の前の文も確定しない");
        assert_eq!(schema_version(&conn).unwrap(), Some(1));
    }

    /// 記録されたバージョンが前提と違えば（別の処理が先に移行したなど）当てない。
    #[test]
    fn migration_rechecks_version_under_lock() {
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, V1_SQL).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, applied_at) VALUES (2, 0)",
            [],
        )
        .unwrap();
        // 呼び出し側は古い v1 を読んだつもりで移行を始める
        let e = migrations::migrate(&conn, 1, &[FAKE_V2], &verify_tables)
            .err()
            .unwrap();
        assert!(e.to_string().contains("前提"), "{e}");
    }

    /// 移行前の複製の後に別の処理が書き込んでいれば、移行しない。
    #[test]
    fn migration_after_foreign_write_is_rejected() {
        let (dir, path) = temp_db("dv");
        open_v1(&path);
        let a = Connection::open(&path).unwrap();
        let dv: i64 = a
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap();
        {
            let b = Connection::open(&path).unwrap();
            b.execute(
                "INSERT INTO exchanges (exchange, name) VALUES ('test_ex', 'x')",
                [],
            )
            .unwrap();
        }
        let e = migrations::migrate_after_snapshot(&a, 1, &[FAKE_V2], &verify_tables, Some(dv))
            .err()
            .unwrap();
        assert!(e.to_string().contains("別の処理"), "{e}");
        assert_eq!(schema_version(&a).unwrap(), Some(1));
        // 書き込みがなければ移行する
        let dv: i64 = a
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap();
        migrations::migrate_after_snapshot(&a, 1, &[FAKE_V2], &verify_tables, Some(dv)).unwrap();
        assert_eq!(schema_version(&a).unwrap(), Some(2));
        drop(a);
        // 移行が 2 つ続いても、自分の書き込みでは止まらない（2 つ目の前でも同じ基準で確かめる）
        let (dir2, path2) = temp_db("dv2");
        open_v1(&path2);
        let c = Connection::open(&path2).unwrap();
        let v3 = Migration {
            version: 3,
            name: "test_v3",
            sql: "CREATE TABLE test_v3 (id INTEGER PRIMARY KEY);",
        };
        let dv: i64 = c
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap();
        // 偽の v3 は最新の形を作らないので、ここでは v1 の形だけを確かめる（確かめたいのは書き込みの検出）
        migrations::migrate_after_snapshot(&c, 1, &[FAKE_V2, v3], &verify_v1, Some(dv)).unwrap();
        assert_eq!(schema_version(&c).unwrap(), Some(3));
        drop(c);
        let _ = std::fs::remove_dir_all(&dir2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 移行前の複製は、作った時点から持ち主だけが読み書きできる（元のファイルより広くしない）。
    #[cfg(unix)]
    #[test]
    fn backup_is_private_from_creation() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path) = temp_db("perm");
        open_v1(&path);
        // 作った直後（書き込む前）の権限
        let probe = dir.join("probe.bak");
        create_private_file(&probe).unwrap();
        let mode = std::fs::metadata(&probe).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(create_private_file(&probe).is_err(), "既にあれば作らない");
        std::fs::remove_file(&probe).unwrap();
        // 元が広く読めても、複製は持ち主だけ
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        open_with(&path, &[FAKE_V2]).unwrap();
        let bak = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .unwrap();
        let mode = bak.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v1 より前（v0 など）は移行せず、複製も作らずに作り直しを求める。
    #[test]
    fn version_below_baseline_is_rejected() {
        let (dir, path) = temp_db("v0");
        open_v1(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("UPDATE schema_version SET version = 0")
                .unwrap();
        }
        let e = open_with(&path, &[FAKE_V2]).err().unwrap();
        assert!(e.to_string().contains("作り直して"), "{e}");
        let has_backup = std::fs::read_dir(&dir)
            .unwrap()
            .any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".bak")));
        assert!(!has_backup);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 呼び出し側のトランザクションの中では移行しない（そのトランザクションを戻さない）。
    #[test]
    fn migrate_inside_transaction_is_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, V1_SQL).unwrap();
        conn.execute_batch(
            "BEGIN; INSERT INTO exchanges (exchange, name) VALUES ('test_ex', 'x');",
        )
        .unwrap();
        let e = migrations::migrate(&conn, 1, &[FAKE_V2], &verify_tables)
            .err()
            .unwrap();
        assert!(e.to_string().contains("トランザクションの中"), "{e}");
        assert!(!conn.is_autocommit(), "呼び出し側のトランザクションは残る");
        conn.execute_batch("COMMIT").unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM exchanges WHERE exchange = 'test_ex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    const FAKE_V2: Migration = Migration {
        version: 2,
        name: "test_add_column",
        sql: "ALTER TABLE exchanges ADD COLUMN test_note TEXT;
              CREATE TABLE test_extra (id INTEGER PRIMARY KEY, exchange TEXT NOT NULL REFERENCES exchanges(exchange));",
    };

    fn temp_db(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ca-test-mig-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (dir.clone(), dir.join("m.db"))
    }

    /// 移行の起点（v1）のデータベースを開く（なければ v1 の形で作る）。本物の移行は当てない
    /// （偽の移行 v2 などを当てる確認は、今のスキーマのバージョンによらず v1 から行う）。
    fn open_v1(path: &Path) -> Db {
        if !path.exists() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            apply_sql(&Connection::open(path).unwrap(), V1_SQL).unwrap();
        }
        open_with(path, &[]).unwrap()
    }

    fn open_with(path: &Path, migs: &[Migration]) -> Result<Db> {
        let conn = Connection::open(path)?;
        let mut db = Db { conn };
        db.init(Some(path), migs)?;
        Ok(db)
    }

    /// 既存の記録の代わりに行を 1 つ入れる。
    fn insert_row(db: &Db) -> &'static str {
        db.conn()
            .execute(
                "INSERT INTO exchanges (exchange, name) VALUES ('test_ex', 'テスト')",
                [],
            )
            .unwrap();
        "test_ex"
    }

    /// 移行しない開き方（#55）: なければ作り、版が違えば何も変えずに理由を返す（複製も作らない）。
    #[test]
    fn open_without_migration_refuses_other_versions() {
        let (dir, path) = temp_db("nomig");
        // なければ新規作成
        let db = Db::open_without_migration(&path).unwrap().unwrap();
        assert_eq!(db.schema_version().unwrap(), Some(SCHEMA_VERSION));
        drop(db);
        // 新しすぎる版
        Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (?1, 0)",
                [SCHEMA_VERSION + 1],
            )
            .unwrap();
        assert_eq!(
            Db::open_without_migration(&path).unwrap().err(),
            Some(SchemaMismatch::TooNew {
                found: SCHEMA_VERSION + 1,
                latest: SCHEMA_VERSION
            })
        );
        std::fs::remove_dir_all(&dir).unwrap();
        // 古い版（v1）: 移行せず、移行前の複製も作らない
        drop(open_v1(&path));
        assert_eq!(
            Db::open_without_migration(&path).unwrap().err(),
            Some(SchemaMismatch::Old {
                found: 1,
                latest: SCHEMA_VERSION
            })
        );
        assert_eq!(
            schema_version(&Connection::open(&path).unwrap()).unwrap(),
            Some(1)
        );
        assert!(
            !std::fs::read_dir(&dir).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".bak")),
            "移行前の複製を作らない"
        );
        // 移行の起点より古い版
        Connection::open(&path)
            .unwrap()
            .execute_batch("UPDATE schema_version SET version = 0")
            .unwrap();
        assert_eq!(
            Db::open_without_migration(&path).unwrap().err(),
            Some(SchemaMismatch::BeforeBaseline { found: 0 })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 移行すると既存の行を残したままバージョンが上がり、移行前の複製が作られる。
    #[test]
    fn migration_keeps_records_and_makes_backup() {
        let (dir, path) = temp_db("ok");
        let id = insert_row(&open_v1(&path));
        let db = open_with(&path, &[FAKE_V2]).unwrap();
        assert_eq!(db.schema_version().unwrap(), Some(2));
        let (n, note): (i64, Option<String>) = db
            .conn()
            .query_row(
                "SELECT COUNT(*), MAX(test_note) FROM exchanges WHERE exchange = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((n, note), (1, None));
        let fk: i64 = db
            .conn()
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1, "移行の後は外部キーの確認を戻す");
        // 移行前の複製（v1 のまま、行も残っている）
        let backups: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("m.db.v1-") && n.ends_with(".bak"))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        let bak = Connection::open(dir.join(&backups[0])).unwrap();
        assert_eq!(schema_version(&bak).unwrap(), Some(1));
        let n: i64 = bak
            .query_row(
                "SELECT COUNT(*) FROM exchanges WHERE exchange = 'test_ex'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        // もう一度開いても移行しない（複製も増えない）
        drop(db);
        open_with(&path, &[FAKE_V2]).unwrap();
        let count = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            })
            .count();
        assert_eq!(count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 移行の SQL が途中で失敗したら、何も変えずに元のバージョンのまま止める。
    #[test]
    fn failed_migration_leaves_database_unchanged() {
        let (dir, path) = temp_db("fail");
        insert_row(&open_v1(&path));
        let bad = Migration {
            version: 2,
            name: "test_broken",
            sql: "ALTER TABLE exchanges ADD COLUMN test_note TEXT; CREATE TABLE broken (;",
        };
        let e = open_with(&path, &[bad]).err().unwrap();
        assert!(e.to_string().contains("v1 のままです"), "{e}");
        let db = open_v1(&path);
        assert_eq!(db.schema_version().unwrap(), Some(1));
        let has: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('exchanges') WHERE name = 'test_note'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 0, "途中まで当たった列が残らない");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 移行の後に外部キーの違反があれば確定しない。
    #[test]
    fn migration_with_foreign_key_violation_is_rolled_back() {
        let (dir, path) = temp_db("fk");
        open_v1(&path);
        let bad = Migration {
            version: 2,
            name: "test_fk",
            sql: "CREATE TABLE test_extra (id INTEGER PRIMARY KEY, exchange TEXT NOT NULL REFERENCES exchanges(exchange));
                  INSERT INTO test_extra (exchange) VALUES ('no_such_exchange');",
        };
        let e = open_with(&path, &[bad]).err().unwrap();
        assert!(e.to_string().contains("外部キーの違反"), "{e}");
        let db = open_v1(&path);
        assert_eq!(db.schema_version().unwrap(), Some(1));
        let n: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'test_extra'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// バージョンが連続しない移行の並びは受け付けない。
    #[test]
    fn non_contiguous_migrations_are_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        apply_sql(&conn, V1_SQL).unwrap();
        let v3 = Migration {
            version: 3,
            ..FAKE_V2
        };
        let e = migrations::migrate(&conn, 1, &[v3], &verify_tables)
            .err()
            .unwrap();
        assert!(e.to_string().contains("連続していません"), "{e}");
        assert_eq!(schema_version(&conn).unwrap(), Some(1));
    }

    /// #17 より前の v1（移行の起点より古い形）は移行せず、作り直しを求める。
    #[test]
    fn pre_baseline_v1_is_not_migrated() {
        let (dir, path) = temp_db("old");
        open_v1(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("DROP TABLE run_resumes").unwrap();
        }
        let e = open_with(&path, &[FAKE_V2]).err().unwrap();
        assert!(e.to_string().contains("作り直して"), "{e}");
        let has_backup = std::fs::read_dir(&dir)
            .unwrap()
            .any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".bak")));
        assert!(!has_backup, "移行しない場合は複製も作らない");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
