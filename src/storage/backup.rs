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

use super::{Db, SCHEMA_VERSION, create_private_file};
use crate::daemon::{
    canonical_path, create_dir_all_synced, db_lock_path, sync_dir, try_lock_exclusive,
};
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
    /// 写しの隣（`<写し>.state`）に残した状態ファイルの実行 ID。
    pub state_recorded: Option<i64>,
    /// 状態ファイルの実行 ID が写しにデモの実行として見つからず、残さなかったときのその ID
    /// （復元した写しで再開できない ID を残さないため）。
    pub state_not_in_backup: Option<i64>,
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

/// 写しに添える、状態ファイル（`paper --state-file`）の実行 ID のファイル（`<写し>.state`）。
pub fn state_companion(backup: &Path) -> PathBuf {
    let mut s = backup.as_os_str().to_owned();
    s.push(".state");
    PathBuf::from(s)
}

/// データベースの一貫した写しを `dir` に作る。`keep` を指定すれば、同じ DB の写しを新しい順に
/// その数だけ残して古いものを消す（このコマンドで作った名前の写しだけが対象）。
///
/// `state_id` は、写しを作る前に読んだ状態ファイルの実行 ID。写しにデモの実行として含まれる
/// ときだけ、写しの隣の `<写し>.state` に残す（復元のときに状態ファイルを合わせる）。含まれない
/// （状態ファイルが DB にない実行を指している）ときは残さず、`state_not_in_backup` で知らせる。
pub fn backup(
    db: &Db,
    db_path: &Path,
    dir: &Path,
    keep: Option<usize>,
    state_id: Option<i64>,
) -> Result<BackupResult> {
    if keep == Some(0) {
        return Err(Error::Invalid(
            "--keep は 1 以上にしてください（今作った写しまで消さないため）".into(),
        ));
    }
    create_dir_all_synced(dir)?;
    let name = format!("{}{}", backup_prefix(db_path), stamp());
    // 作っている間は保持の対象にならない名前（.partial）にし、確かめてから .bak に付け替える
    // （途中で止まった不完全な写しを世代に数えて、正常な写しを消さないように）
    let partial = dir.join(format!("{name}.partial"));
    let path = dir.join(format!("{name}.bak"));
    create_private_file(&partial)?;
    if let Err(e) = db
        .conn()
        .execute("VACUUM INTO ?1", [partial.to_string_lossy().to_string()])
    {
        let _ = std::fs::remove_file(&partial);
        return Err(e.into());
    }
    let check = verify(&partial)?;
    if let Err(e) = check_restorable(&check, &partial) {
        let _ = std::fs::remove_file(&partial);
        return Err(Error::Invalid(format!(
            "作った写しの確認で問題が見つかりました: {e}"
        )));
    }
    let (state_recorded, state_not_in_backup) = match state_id {
        Some(id) => match has_paper_run(&partial, id) {
            Ok(true) => (Some(id), None),
            Ok(false) => (None, Some(id)),
            Err(e) => {
                let _ = std::fs::remove_file(&partial);
                return Err(e);
            }
        },
        None => (None, None),
    };
    std::fs::File::open(&partial)?.sync_all()?;
    std::fs::rename(&partial, &path)?;
    if let Some(id) = state_recorded {
        let companion = state_companion(&path);
        create_private_file(&companion)?;
        std::fs::write(&companion, format!("{id}\n"))?;
        std::fs::File::open(&companion)?.sync_all()?;
    }
    sync_dir(dir)?;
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
            match std::fs::remove_file(state_companion(&p)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            removed.push(p);
        }
    }
    Ok(BackupResult {
        path,
        check,
        removed,
        state_recorded,
        state_not_in_backup,
    })
}

/// 写しで復元できるか（壊れていない・このプログラムが開けるスキーマのバージョン）。
fn check_restorable(check: &Check, path: &Path) -> Result<()> {
    if !check.ok {
        return Err(Error::Invalid(format!(
            "写し {} が壊れています（{}）",
            path.display(),
            check.detail
        )));
    }
    match check.schema_version {
        Some(v) if (1..=SCHEMA_VERSION).contains(&v) => Ok(()),
        Some(v) => Err(Error::Invalid(format!(
            "写し {} のスキーマ（v{v}）はこのプログラム（v{SCHEMA_VERSION}）で開けません",
            path.display()
        ))),
        None => Err(Error::Invalid(format!(
            "写し {} にスキーマのバージョンの記録がありません（このツールのデータベースではありません）",
            path.display()
        ))),
    }
}

/// 写しを読み取り専用で開き、`integrity_check` とスキーマのバージョンを確かめる。
/// SQLite のデータベースとして開けない場合も、`ok = false` として返す。
/// 写しに、その ID のデモの実行があるか。
fn has_paper_run(path: &Path, run_id: i64) -> Result<bool> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(conn.query_row(
        "SELECT COUNT(*) > 0 FROM runs WHERE run_id = ?1 AND mode = 'paper'",
        [run_id],
        |r| r.get(0),
    )?)
}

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
/// - 写しが壊れている・このプログラムで開けないスキーマなら拒否する（置き換える前に確かめる）。
/// - データベースを使うプロセス（デモ・バックテストなど）があれば拒否する（データベースのロック）。
/// - 写しを同じ場所の一時ファイルに写してから、今のデータベースとその `-wal`・`-shm` をそのまま
///   `<DB>.before-restore-<時刻>.bak`（`-wal`・`-shm` は `.bak-wal`・`.bak-shm`）に名前を付け替えて残し、
///   一時ファイルを置き換える。中身を読まずに付け替えるので、今のデータベースが壊れていても残せる。
/// - 置き換えた後に開けなければ、置き換えを取り消して元に戻す。
pub fn restore(db_path: &Path, from: &Path) -> Result<Option<PathBuf>> {
    let check = verify(from)?;
    check_restorable(&check, from)?;
    let db_path = canonical_path(db_path)?;
    let _lock = try_lock_exclusive(&db_lock_path(&db_path))?.ok_or_else(|| {
        Error::Invalid(
            "データベースを使っているプロセス（デモ・バックテストなど）があるため復元できません。止めてから行ってください"
                .into(),
        )
    })?;
    let stamp = stamp();
    let name = file_name(&db_path);
    let dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // 1. 写しを同じ場所の一時ファイルに写す（ここで失敗しても何も変えない）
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
    // 2. 今のデータベースと -wal・-shm を、組のまま別名に付け替えて残す
    let kept = db_path.with_file_name(format!("{name}.before-restore-{stamp}.bak"));
    let pairs: Vec<(PathBuf, PathBuf)> = ["", "-wal", "-shm"]
        .iter()
        .map(|ext| {
            (
                db_path.with_file_name(format!("{name}{ext}")),
                kept.with_file_name(format!("{name}.before-restore-{stamp}.bak{ext}")),
            )
        })
        .filter(|(from, _)| from.exists())
        .collect();
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (src, dst) in &pairs {
        if let Err(e) = std::fs::rename(src, dst) {
            // 付け替えの途中で失敗したら、付け替えた分を戻して何も変えない
            for (s, d) in moved.iter().rev() {
                let _ = std::fs::rename(d, s);
            }
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Invalid(format!(
                "今のデータベースを残せないため復元しません（{}: {e}）",
                src.display()
            )));
        }
        moved.push((src.clone(), dst.clone()));
    }
    // 3. 写しを置き換える
    let undo = |moved: &[(PathBuf, PathBuf)]| {
        let _ = std::fs::remove_file(&db_path);
        for (s, d) in moved.iter().rev() {
            let _ = std::fs::rename(d, s);
        }
    };
    if let Err(e) = std::fs::rename(&tmp, &db_path) {
        undo(&moved);
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    sync_dir(&dir)?;
    // 4. 開けること（古いスキーマなら移行すること）を確かめる。開けなければ元に戻す
    if let Err(e) = Db::open(&db_path) {
        for ext in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(db_path.with_file_name(format!("{name}{ext}")));
        }
        undo(&moved);
        return Err(Error::Invalid(format!(
            "写しで置き換えたデータベースを開けないため、元に戻しました: {e}"
        )));
    }
    Ok((!moved.is_empty()).then_some(kept))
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

    fn insert_run(conn: &Connection, run_id: i64, mode: &str) {
        conn.execute(
            "INSERT INTO runs (run_id, mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at)
             VALUES (?1, ?2, 'x', 's', '{}', '{}', '0', '1h', 0)",
            rusqlite::params![run_id, mode],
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
        let r = backup(&db, &path, &d.join("bk"), None, None).unwrap();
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
            made.push(backup(&db, &path, &bk, None, None).unwrap().path);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let r = backup(&db, &path, &bk, Some(2), None).unwrap();
        assert_eq!(r.removed, vec![made[0].clone(), made[1].clone()]);
        assert!(made[2].exists() && r.path.exists());
        assert!(bk.join("other.db.backup-20000101T000000000Z.bak").exists());
        assert!(bk.join("note.txt").exists());
        assert!(backup(&db, &path, &bk, Some(0), None).is_err());
        // 途中で止まった写し（.partial）は世代に数えず、正常な写しを消さない
        std::fs::write(bk.join("m.db.backup-29990101T000000000Z.partial"), "x").unwrap();
        let r2 = backup(&db, &path, &bk, Some(2), None).unwrap();
        assert_eq!(r2.removed, vec![made[2].clone()]);
        assert!(r.path.exists() && r2.path.exists());
        assert!(bk.join("m.db.backup-29990101T000000000Z.partial").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 状態ファイルの実行 ID を写しの隣に残し、古い写しを消すときは一緒に消す。
    #[test]
    fn state_companion_follows_the_backup() {
        let d = temp_dir("companion");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        let bk = d.join("new/nested/bk");
        insert_exchange(db.conn(), "x");
        insert_run(db.conn(), 7, "paper");
        insert_run(db.conn(), 8, "backtest");
        let r = backup(&db, &path, &bk, None, Some(7)).unwrap();
        assert_eq!((r.state_recorded, r.state_not_in_backup), (Some(7), None));
        let a = r.path;
        assert_eq!(
            std::fs::read_to_string(state_companion(&a)).unwrap().trim(),
            "7"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = backup(&db, &path, &bk, Some(1), None).unwrap();
        assert_eq!(b.removed, vec![a.clone()]);
        assert!(!state_companion(&a).exists(), "消した写しの記録も消す");
        assert!(!state_companion(&b.path).exists(), "指定しなければ残さない");
        // 状態ファイルが写しにない実行（古い写しを復元した後など）やデモでない実行を指すときは残さない
        for id in [99, 8] {
            let c = backup(&db, &path, &bk, None, Some(id)).unwrap();
            assert_eq!((c.state_recorded, c.state_not_in_backup), (None, Some(id)));
            assert!(c.path.exists(), "写しそのものは作る");
            assert!(
                !state_companion(&c.path).exists(),
                "再開できない ID は残さない"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// リンク先がまだない DB へのシンボリックリンクで共有のロックを取った後にリンク先が
    /// 作られても、復元は同じロックを見て拒否する。
    #[cfg(unix)]
    #[test]
    fn restore_refuses_through_a_symlink_whose_target_appeared_later() {
        let d = temp_dir("restore-link");
        let real = d.join("real/m.db");
        let link = d.join("link.db");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // 使う側: リンク先がないうちに共有のロックを取る
        let in_use = crate::daemon::try_lock_shared(&db_lock_path(&canonical_path(&link).unwrap()))
            .unwrap()
            .unwrap();
        // その後でリンク先の DB ができる
        let bak = {
            let db = Db::open(&link).unwrap();
            insert_exchange(db.conn(), "old");
            backup(&db, &link, &d, None, None).unwrap().path
        };
        assert!(real.exists());
        let e = restore(&link, &bak).err().unwrap();
        assert!(e.to_string().contains("復元できません"), "{e}");
        let e = restore(&real, &bak).err().unwrap();
        assert!(e.to_string().contains("復元できません"), "{e}");
        drop(in_use);
        assert!(restore(&link, &bak).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// スキーマのバージョンの記録がない・新しすぎる写しでは復元しない（置き換える前に止める）。
    #[test]
    fn restore_rejects_files_this_program_cannot_open() {
        let d = temp_dir("schema");
        let path = d.join("m.db");
        {
            let db = Db::open(&path).unwrap();
            insert_exchange(db.conn(), "keep");
        }
        // 別の用途の SQLite ファイル
        let other = d.join("other.bak");
        Connection::open(&other)
            .unwrap()
            .execute_batch("CREATE TABLE t (x INTEGER)")
            .unwrap();
        assert!(verify(&other).unwrap().ok, "物理的には壊れていない");
        let e = restore(&path, &other).err().unwrap();
        assert!(
            e.to_string()
                .contains("スキーマのバージョンの記録がありません"),
            "{e}"
        );
        // このプログラムより新しいスキーマ
        let newer = d.join("newer.bak");
        {
            let db = Db::open(&newer).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_version (version, applied_at) VALUES (99, 0)",
                    [],
                )
                .unwrap();
        }
        let e = restore(&path, &newer).err().unwrap();
        assert!(e.to_string().contains("v99"), "{e}");
        assert!(has_exchange(&path, "keep"), "拒否したら何も変えない");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 今のデータベースが壊れていても、中身を読まずに残してから復元する。
    #[test]
    fn restore_keeps_a_broken_current_db() {
        let d = temp_dir("broken-current");
        let path = d.join("m.db");
        let bak = {
            let db = Db::open(&path).unwrap();
            insert_exchange(db.conn(), "good");
            backup(&db, &path, &d, None, None).unwrap().path
        };
        std::fs::write(&path, "broken database").unwrap();
        let kept = restore(&path, &bak).unwrap().unwrap();
        assert!(has_exchange(&path, "good"));
        assert_eq!(std::fs::read(&kept).unwrap(), b"broken database");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 壊れた写し・データベースでないファイルを見つける。
    #[test]
    fn verify_detects_broken_files() {
        let d = temp_dir("verify");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        let r = backup(&db, &path, &d, None, None).unwrap();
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
            backup(&db, &path, &d, None, None).unwrap().path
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
