//! データベースのバックアップと復元（#31）。
//!
//! - バックアップ: `VACUUM INTO` で、デモが動いていても一貫した写しを作る（書き込み中の WAL も含む）。
//!   写しは作った時点から持ち主だけが読み書きできるファイルにする。`keep` を指定したときだけ、
//!   同じ場所の古い写しを消す（指定しなければ消さない）。
//! - 写しの確認: `integrity_check` と、記録されたスキーマのバージョンを確かめる。
//! - 復元: データベースを使うプロセスがない（データベースのロックを占有で取れる）ときだけ行う。
//!   今のデータベースを別名で残してから、写しと置き換える。写しが古いスキーマなら、次に開いたときに
//!   移行する（#28）。

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::{Db, create_private_file};
use crate::daemon::{db_lock_path, try_lock_exclusive};
use crate::{Error, Result};

/// 写しの確認の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// `integrity_check` が ok か。
    pub ok: bool,
    /// 問題の内容（ok なら "ok"）。
    pub detail: String,
    /// 記録されたスキーマのバージョン。
    pub schema_version: Option<i64>,
}

/// バックアップの結果。
#[derive(Debug)]
pub struct BackupResult {
    pub path: PathBuf,
    pub check: Check,
    /// `keep` で消した古い写し。
    pub removed: Vec<PathBuf>,
}

fn file_name(db_path: &Path) -> String {
    db_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "db".into())
}

fn stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ").to_string()
}

/// バックアップの写しの名前の頭（`<DB のファイル名>.backup-`）。
fn backup_prefix(db_path: &Path) -> String {
    format!("{}.backup-", file_name(db_path))
}

/// データベースの一貫した写しを `dir` に作る。`keep` を指定すれば、同じ DB の写しを新しい順に
/// その数だけ残して古いものを消す（このコマンドで作った名前の写しだけが対象）。
pub fn backup(db: &Db, db_path: &Path, dir: &Path, keep: Option<usize>) -> Result<BackupResult> {
    if keep == Some(0) {
        return Err(Error::Invalid(
            "--keep は 1 以上にしてください（今作った写しまで消さないため）".into(),
        ));
    }
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}{}.bak", backup_prefix(db_path), stamp()));
    create_private_file(&path)?;
    if let Err(e) = db
        .conn()
        .execute("VACUUM INTO ?1", [path.to_string_lossy().to_string()])
    {
        let _ = std::fs::remove_file(&path);
        return Err(e.into());
    }
    let check = verify(&path)?;
    let mut removed = Vec::new();
    if let Some(keep) = keep {
        let prefix = backup_prefix(db_path);
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy())
                    .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".bak"))
            })
            .collect();
        // 名前の時刻（UTC、ミリ秒まで）の順が作った順
        found.sort();
        let excess = found.len().saturating_sub(keep);
        for p in found.into_iter().take(excess) {
            std::fs::remove_file(&p)?;
            removed.push(p);
        }
    }
    Ok(BackupResult {
        path,
        check,
        removed,
    })
}

/// 写しを読み取り専用で開き、`integrity_check` とスキーマのバージョンを確かめる。
/// SQLite のデータベースとして開けない場合も、`ok = false` として返す。
pub fn verify(path: &Path) -> Result<Check> {
    if !path.is_file() {
        return Err(Error::NotFound(format!("写し {}", path.display())));
    }
    let conn = match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(e) => {
            return Ok(Check {
                ok: false,
                detail: format!("開けません: {e}"),
                schema_version: None,
            });
        }
    };
    let rows: std::result::Result<Vec<String>, rusqlite::Error> =
        conn.prepare("PRAGMA integrity_check").and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()
        });
    let (ok, detail) = match rows {
        Ok(r) if r == ["ok"] => (true, "ok".to_string()),
        Ok(r) => (false, r.join("; ")),
        Err(e) => (false, e.to_string()),
    };
    let schema_version = if ok {
        conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
            .ok()
            .flatten()
    } else {
        None
    };
    Ok(Check {
        ok,
        detail,
        schema_version,
    })
}

/// 写し `from` でデータベース `db_path` を置き換える。置き換える前のデータベースを残した場所を返す。
///
/// - データベースを使うプロセス（デモ・バックテストなど）があれば拒否する（データベースのロック）。
/// - 写しが壊れていれば拒否する。
/// - 今のデータベースは、WAL を書き戻してから `<DB>.before-restore-<時刻>.bak` に写して残し、
///   `-wal`・`-shm` を消してから、写しを一時ファイル経由で置き換える。
pub fn restore(db_path: &Path, from: &Path) -> Result<Option<PathBuf>> {
    let check = verify(from)?;
    if !check.ok {
        return Err(Error::Invalid(format!(
            "写し {} が壊れているため復元しません（{}）",
            from.display(),
            check.detail
        )));
    }
    let _lock = try_lock_exclusive(&db_lock_path(db_path))?.ok_or_else(|| {
        Error::Invalid(
            "データベースを使っているプロセス（デモ・バックテストなど）があるため復元できません。止めてから行ってください"
                .into(),
        )
    })?;
    let stamp = stamp();
    let name = file_name(db_path);
    let mut kept = None;
    if db_path.exists() {
        let conn = Connection::open(db_path)?;
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        let keep_path = db_path.with_file_name(format!("{name}.before-restore-{stamp}.bak"));
        create_private_file(&keep_path)?;
        if let Err(e) = conn.execute("VACUUM INTO ?1", [keep_path.to_string_lossy().to_string()]) {
            let _ = std::fs::remove_file(&keep_path);
            return Err(e.into());
        }
        drop(conn);
        kept = Some(keep_path);
    } else if let Some(dir) = db_path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    // 写しを同じ場所の一時ファイルに写してから置き換える（途中で止まっても元のデータベースが残る）
    let tmp = db_path.with_file_name(format!("{name}.restoring-{stamp}.tmp"));
    create_private_file(&tmp)?;
    let copied = (|| -> Result<()> {
        std::fs::copy(from, &tmp)?;
        std::fs::File::open(&tmp)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    for ext in ["-wal", "-shm"] {
        let p = db_path.with_file_name(format!("{name}{ext}"));
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    std::fs::rename(&tmp, db_path)?;
    // 開けること（古いスキーマなら移行すること）を確かめる
    Db::open(db_path)?;
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ca-backup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn insert_exchange(conn: &Connection, ex: &str) {
        conn.execute(
            "INSERT INTO exchanges (exchange, name) VALUES (?1, 'テスト')",
            [ex],
        )
        .unwrap();
    }

    fn has_exchange(path: &Path, ex: &str) -> bool {
        let c = Connection::open(path).unwrap();
        c.query_row(
            "SELECT COUNT(*) > 0 FROM exchanges WHERE exchange = ?1",
            [ex],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// 書き込み中（確定前のトランザクションがある）でも、確定した分だけの一貫した写しを作る。
    #[test]
    fn backup_is_consistent_while_writing() {
        let d = temp_dir("consistent");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        insert_exchange(db.conn(), "committed");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        insert_exchange(&writer, "uncommitted");
        let r = backup(&db, &path, &d.join("bk"), None).unwrap();
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(r.check.ok, "{:?}", r.check);
        assert_eq!(r.check.schema_version, Some(super::super::SCHEMA_VERSION));
        assert!(has_exchange(&r.path, "committed"));
        assert!(!has_exchange(&r.path, "uncommitted"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&r.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `keep` を指定したときだけ古い写しを消し、ほかのファイルは消さない。
    #[test]
    fn keep_removes_only_old_backups_of_the_same_db() {
        let d = temp_dir("keep");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        let bk = d.join("bk");
        std::fs::create_dir_all(&bk).unwrap();
        // 別の DB の写しと、関係ないファイル
        std::fs::write(bk.join("other.db.backup-20000101T000000000Z.bak"), "x").unwrap();
        std::fs::write(bk.join("note.txt"), "x").unwrap();
        let mut made = Vec::new();
        for _ in 0..3 {
            made.push(backup(&db, &path, &bk, None).unwrap().path);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let r = backup(&db, &path, &bk, Some(2)).unwrap();
        assert_eq!(r.removed, vec![made[0].clone(), made[1].clone()]);
        assert!(made[2].exists() && r.path.exists());
        assert!(bk.join("other.db.backup-20000101T000000000Z.bak").exists());
        assert!(bk.join("note.txt").exists());
        assert!(backup(&db, &path, &bk, Some(0)).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 壊れた写し・データベースでないファイルを見つける。
    #[test]
    fn verify_detects_broken_files() {
        let d = temp_dir("verify");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        let r = backup(&db, &path, &d, None).unwrap();
        // 中ほどのページを壊す
        let mut bytes = std::fs::read(&r.path).unwrap();
        let mid = bytes.len() / 2;
        for b in &mut bytes[mid..mid + 4096] {
            *b = 0xAB;
        }
        let broken = d.join("broken.bak");
        std::fs::write(&broken, &bytes).unwrap();
        assert!(!verify(&broken).unwrap().ok);
        let text = d.join("text.bak");
        std::fs::write(&text, "not a database").unwrap();
        assert!(!verify(&text).unwrap().ok);
        assert!(verify(&d.join("missing.bak")).is_err());
        assert!(restore(&path, &broken).is_err(), "壊れた写しでは復元しない");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 復元は、使っているプロセスがあれば拒否し、なければ元を残して置き換える。
    #[test]
    fn restore_keeps_the_current_db_and_refuses_while_in_use() {
        let d = temp_dir("restore");
        let path = d.join("m.db");
        let bak = {
            let db = Db::open(&path).unwrap();
            insert_exchange(db.conn(), "old");
            backup(&db, &path, &d, None).unwrap().path
        };
        {
            let db = Db::open(&path).unwrap();
            insert_exchange(db.conn(), "new");
        }
        // 使っているプロセスがある（共有のロック）間は拒否する
        let in_use = crate::daemon::try_lock_shared(&db_lock_path(&path))
            .unwrap()
            .unwrap();
        let e = restore(&path, &bak).err().unwrap();
        assert!(e.to_string().contains("復元できません"), "{e}");
        assert!(has_exchange(&path, "new"), "拒否したら何も変えない");
        drop(in_use);
        let kept = restore(&path, &bak).unwrap().unwrap();
        assert!(has_exchange(&path, "old"));
        assert!(!has_exchange(&path, "new"), "写しの時点に戻る");
        assert!(
            has_exchange(&kept, "new"),
            "置き換える前のデータベースを残す"
        );
        assert!(verify(&kept).unwrap().ok);
        let _ = std::fs::remove_dir_all(&d);
    }
}
