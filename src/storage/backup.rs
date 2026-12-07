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

use super::{Db, SCHEMA_VERSION, create_private_file, file_path, try_create_private_file};
use crate::daemon::{
    FileLock, StateFile, canonical_path, create_dir_all_synced, db_lock_path, lock_exclusive_wait,
    sync_dir, try_lock_db_exclusive,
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
    /// `keep` で古い写しを消さなかった理由（作った順を決められないとき、#34）。
    pub prune_skipped: Option<String>,
    /// 写しの隣（`<写し>.state`）に残した状態ファイルの実行 ID。
    pub state_recorded: Option<i64>,
    /// 状態ファイルの実行 ID を残さなかった理由（写しにデモの実行として見つからない・
    /// 写しを作る間に状態ファイルが変わった）。復元した写しで再開できない ID を残さないため。
    pub state_skipped: Option<String>,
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
/// `state` を渡すと、状態ファイル（`paper --state-file`）の実行 ID を写しの前後で読み、
/// 同じ ID で、写しにデモの実行として含まれるときだけ写しの隣の `<写し>.state` に残す（復元の
/// ときに状態ファイルを合わせる）。前後で変わった（写しの間に実行が替わった）・写しに含まれない
/// （状態ファイルが DB にない実行を指している）ときは残さず、`state_skipped` で理由を知らせる。
pub fn backup(
    db: &Db,
    db_path: &Path,
    dir: &Path,
    keep: Option<usize>,
    state: Option<&StateFile>,
) -> Result<BackupResult> {
    if keep == Some(0) {
        return Err(Error::Invalid(
            "--keep は 1 以上にしてください（今作った写しまで消さないため）".into(),
        ));
    }
    create_dir_all_synced(dir)?;
    // 絶対パスにしておく（VACUUM INTO に渡す名前が `file:` で始まって URI として読まれないように）
    let dir = &std::fs::canonicalize(dir)?;
    // 同じ置き場所の同じ DB のバックアップは、写しの作成から古い写しの削除まで順に行う
    // （並べて動かしても、互いの写しを消し合わず、遅れて公開した古い写しが新しい写しを消さない
    //   ように。名前の時刻もロックの中で決めるので、作った順と名前の順がそろう）
    let lock_path = dir.join(format!("{}lock", backup_prefix(db_path)));
    let _dir_lock = dir_lock_for(lock_exclusive_wait(&lock_path), keep)?;
    // 名前には作った順の番号（n<12 桁>）・時刻・プロセス ID を入れる。番号は置き場所のロックの中で、
    // 今ある写しの最大の番号の次にする（--keep は番号で作った順を決める。時計が戻っても、同じミリ秒に
    // 別のプロセスが作っても、順がずれない、#34）。時刻とプロセス ID は人が見分けるためと、ロックを
    // 使えない場所で同じ番号になっても互いの写しを置き換えないため
    // 置き場所を一覧できない場所では、--keep がなければ番号なしの名前で作る（一覧できなくても
    // 作れていた写しを作れなくしないように。--keep は一覧が要るので止める）
    let base = match (next_seq(dir, db_path), keep) {
        (Ok(seq), _) => format!(
            "{}n{seq:012}-{}-{}",
            backup_prefix(db_path),
            stamp(),
            std::process::id()
        ),
        // 番号を決められなかった写しは `u-` を付けて、#34 より前の番号のない写しと区別する
        // （作った順が分からないので、--keep はこれがある間は古い写しを消さない）
        (Err(_), None) => format!(
            "{}u-{}-{}",
            backup_prefix(db_path),
            stamp(),
            std::process::id()
        ),
        (Err(e), Some(_)) => return Err(e),
    };
    let db_id = db.identity()?;
    // 状態ファイルが別のデータベース（識別子が違う）の実行を指していれば、写しは作り、記録は残さずに
    // 知らせる（#42）。照合はこの DB の識別子で行う（状態ファイルの結び付けに頼らない）。識別子のない
    // 古い形式の状態ファイルはこれまでどおり受け付ける。読めない・中身が壊れているときは、これまで
    // どおりエラーで止める
    let read_state = |st: &StateFile| -> Result<std::result::Result<Option<i64>, String>> {
        Ok(match st.read_entry()? {
            None => Ok(None),
            Some((id, Some(rec))) if rec != db_id => Err(format!(
                "状態ファイル {} は別のデータベース（識別子 {rec}）の実行 {id} を指しているため、記録を残しませんでした。このデータベースの識別子は {db_id} です（--db と --state-file の組み合わせを確かめてください）",
                st.path().display()
            )),
            Some((id, _)) => Ok(Some(id)),
        })
    };
    let (state_before, state_mismatch) = match state.map(read_state).transpose()? {
        Some(Ok(v)) => (v, None),
        Some(Err(why)) => (None, Some(why)),
        None => (None, None),
    };
    // 作っている間は保持の対象にならない名前（.partial）にし、確かめてから .bak に付け替える
    // （途中で止まった不完全な写しを世代に数えて、正常な写しを消さないように）。同じ名前の
    // .partial があれば（同じミリ秒・同じプロセス ID の別の作業）、次の名前にする
    let (name, partial) = {
        let mut i = 0;
        loop {
            let name = if i == 0 {
                base.clone()
            } else {
                format!("{base}-{i}")
            };
            let partial = dir.join(format!("{name}.partial"));
            sqlite_path(&partial)?;
            match try_create_private_file(&partial) {
                Ok(()) => break (name, partial),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && i < 1000 => i += 1,
                Err(e) => return Err(e.into()),
            }
        }
    };
    // 公開するまでのどこで失敗しても、DB の写しを含む .partial を残さない（消せなければ場所を示す）
    let prepared = (|| -> Result<_> {
        let partial_name = sqlite_path(&partial)?;
        db.conn().execute("VACUUM INTO ?1", [partial_name])?;
        let check = verify(&partial)?;
        check_restorable(&check, &partial)
            .map_err(|e| Error::Invalid(format!("作った写しの確認で問題が見つかりました: {e}")))?;
        let state_after = match state.map(read_state) {
            Some(Ok(r)) => r,
            Some(Err(e)) => Err(e.to_string()),
            None => Ok(None),
        };
        let (state_recorded, state_skipped) = match &state_mismatch {
            Some(why) => (None, Some(why.clone())),
            None => judge_state(state_before, state_after, |id| has_paper_run(&partial, id))?,
        };
        crate::daemon::sync_file(&partial)?;
        let path = publish(&partial, dir, &name)?;
        Ok((check, state_recorded, state_skipped, path))
    })();
    let (check, state_recorded, state_skipped, path) = match prepared {
        Ok(v) => v,
        Err(e) => return Err(discard_partial(&partial, e)),
    };
    if let Some(id) = state_recorded {
        // 一時ファイルに書いて同期してから最終の名前にする（途中で止まっても空の記録を残さない）
        let companion = state_companion(&path);
        let tmp = suffixed(&companion, ".tmp");
        remove_if_exists(&tmp)?;
        create_private_file(&tmp)?;
        // データベースの識別子も記録する（復元するとき、写しと記録の組み合わせを確かめる、#42）
        std::fs::write(&tmp, crate::daemon::format_state(id, Some(&db_id)))?;
        crate::daemon::sync_file(&tmp)?;
        std::fs::rename(&tmp, &companion)?;
    }
    sync_dir(dir)?;
    let mut removed = Vec::new();
    let mut prune_skipped = None;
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
        // 作った順の番号の順（番号のない古い名前は番号付きより前、その中では名前の時刻の順）。
        // 同じ番号なら `.bak` を除いた名前で比べる（同じ名前を避けた `<名前>-1.bak` が後）。
        // 今作った写しは消さない
        found.retain(|p| p != &path);
        // 別のデータベース（識別子が違う）の写しは、同じファイル名でも数えず、消さない（#42）。
        // 識別子のない写し（v4 より前の版が作ったもの）は、これまでどおりこの DB の写しとして数える。
        // 識別子を読めない写しは、どの DB のものか分からないので、古い写しを消さずに知らせる
        let mut unreadable: Option<String> = None;
        found.retain(|p| match super::identity_of_file(p) {
            Ok(None) => true,
            Ok(Some(i)) => i == db_id,
            Err(e) => {
                unreadable.get_or_insert_with(|| format!("{}（{e}）", p.display()));
                true
            }
        });
        if let Some(which) = unreadable {
            prune_skipped = Some(format!(
                "写し {which} の識別子を読めず、同じデータベースの写しか分からないため、--keep で古い写しを消しませんでした。読めるようにするか、不要な写しを手で消してください"
            ));
            found.clear();
        }
        // 番号のない写し（#34 より前の版、または置き場所を一覧できずに番号なしで作ったもの）が、
        // 番号付きの写しのうち最も古いものより後の時刻なら、作った順を決められないので消さない
        // （新しい写しを古い世代として消さないように）
        let stamp_of = |p: &Path, numbered: bool| -> Option<String> {
            let n = p.file_name()?.to_string_lossy().to_string();
            let rest = n.strip_prefix(&prefix)?;
            let rest = if numbered { rest.get(14..)? } else { rest };
            rest.get(..19).map(str::to_string)
        };
        let oldest_numbered = found
            .iter()
            .filter(|p| backup_order_key(p, &prefix).0 > 0)
            .filter_map(|p| stamp_of(p, true))
            .min();
        // 番号を決められずに作った写し（`u-`）は、時計が戻った後に作られたこともあるので、
        // 時刻に関わらず順を決められないものとして扱う
        let unordered = found.iter().find(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .and_then(|n| n.strip_prefix(&prefix).map(|r| r.starts_with("u-")))
                .unwrap_or(false)
        });
        let ambiguous = unordered.or_else(|| {
            oldest_numbered.and_then(|oldest| {
                found
                    .iter()
                    .filter(|p| backup_order_key(p, &prefix).0 == 0)
                    .find(|p| stamp_of(p, false).is_none_or(|t| t >= oldest))
            })
        });
        if let Some(newer) = ambiguous {
            prune_skipped = Some(format!(
                "番号のない写し {} が番号付きの写しより後に作られているため、作った順を決められず、--keep で古い写しを消しませんでした。不要な写しを手で消すか、番号のない写しを別の場所へ移してください",
                newer.display()
            ));
            found.clear();
        }
        found.sort_by_key(|p| backup_order_key(p, &prefix));
        let excess = if prune_skipped.is_some() {
            0
        } else {
            (found.len() + 1).saturating_sub(keep)
        };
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
        prune_skipped,
        state_recorded,
        state_skipped,
    })
}

/// 写しで復元できるか（壊れていない・このプログラムが開けるスキーマのバージョン）。
pub fn check_restorable(check: &Check, path: &Path) -> Result<()> {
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
/// 写しの名前の作った順の番号（`<DB>.backup-n<12 桁>-...`）。番号のない（#34 より前の）名前は `None`。
fn backup_seq(name: &str, prefix: &str) -> Option<u64> {
    let rest = name.strip_prefix(prefix)?.strip_prefix('n')?;
    let digits = rest.get(..12)?;
    (rest.as_bytes().get(12) == Some(&b'-') && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// 次の写しの番号（置き場所にある同じ DB の写し・作りかけの最大の番号の次）。
fn next_seq(dir: &Path, db_path: &Path) -> Result<u64> {
    let prefix = backup_prefix(db_path);
    let mut max = 0;
    for e in std::fs::read_dir(dir)? {
        let name = e?.file_name().to_string_lossy().to_string();
        if let Some(n) = backup_seq(&name, &prefix) {
            max = max.max(n);
        }
    }
    Ok(max + 1)
}

/// 写しを作った順に並べるための鍵（作った順の番号、`.bak` を除いた名前）。番号のない古い名前は
/// 番号 0（番号付きより前）として名前の時刻の順。`<名前>-1.bak` は `<名前>.bak` の後。
/// `prefix` は `<DB のファイル名>.backup-`（DB のファイル名に `.backup-` が入っていても、番号を正しく読む）。
fn backup_order_key(path: &Path, prefix: &str) -> (u64, String) {
    let n = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let n = n.strip_suffix(".bak").map(str::to_string).unwrap_or(n);
    let seq = backup_seq(&n, prefix).unwrap_or(0);
    (seq, n)
}

/// 確かめた写し（`.partial`）を `<name>.bak` として公開する。同じ名前の写し（またはその記録）が
/// すでにあれば置き換えず、`<name>-1.bak`・`<name>-2.bak`… と別の名前にする（別のコンテナで
/// プロセス ID が同じになり、同じミリ秒に作った場合など）。
///
/// どちらの公開の仕方でも、先に `<name>.bak.reserve` を排他的に作って名前を確保する（確保は
/// プロセスどうしで排他になる）。そのうえで、ハードリンク（同じ名前があれば失敗する）で公開して
/// から `.partial` を消す。ハードリンクを使えない場所（exFAT の外付けドライブなど）では、`.bak` が
/// ないことを確かめてから付け替える。途中で止まっても残るのは `.reserve` だけで、未完成の `.bak` は残さない
/// （`--keep` は `.bak` だけを数える）。
fn publish(partial: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
    publish_with(partial, dir, name, true)
}

fn publish_with(partial: &Path, dir: &Path, name: &str, hard_link: bool) -> Result<PathBuf> {
    let mut hard_link = hard_link;
    for i in 0..1000 {
        let path = if i == 0 {
            dir.join(format!("{name}.bak"))
        } else {
            dir.join(format!("{name}-{i}.bak"))
        };
        if state_companion(&path).exists() {
            continue;
        }
        // どちらの公開の仕方でも、先に `<写し>.reserve` を排他的に作って名前を確保する
        // （ハードリンクで公開するプロセスと、付け替えで公開するプロセスが同じ名前を取り合わないように）
        let reserve = suffixed(&path, ".reserve");
        match try_create_private_file(&reserve) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
        let published = (|| -> Result<bool> {
            if hard_link {
                match std::fs::hard_link(partial, &path) {
                    Ok(()) => {
                        std::fs::remove_file(partial)?;
                        return Ok(true);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
                    // ハードリンクを使えない場所: 付け替えで公開する
                    Err(_) => hard_link = false,
                }
            }
            if path.exists() {
                return Ok(false);
            }
            std::fs::rename(partial, &path)?;
            Ok(true)
        })();
        let _ = std::fs::remove_file(&reserve);
        if published? {
            return Ok(path);
        }
    }
    Err(Error::Invalid(format!(
        "{} に写しの名前を決められませんでした（{name}.bak などがすでにあります）",
        dir.display()
    )))
}

/// 公開できなかった写し（`.partial`）を消して、元のエラーを返す。消せなければ、その場所も示す
/// （DB の写しを、知らないうちに残さないように）。
fn discard_partial(partial: &Path, e: Error) -> Error {
    match remove_if_exists(partial) {
        Ok(()) => e,
        Err(r) => Error::Invalid(format!(
            "{e}（作りかけの写し {} を消せませんでした: {r}。手で消してください）",
            partial.display()
        )),
    }
}

/// 置き場所のロックを取った結果から、続けてよいかを決める。ロックを使えない場所（一部の
/// ネットワークドライブ）では、`--keep` がなければロックなしで続ける（公開は名前の確保で
/// 置き換えを防ぐので安全）。`--keep` があれば、並べて動かしたバックアップが互いの写しを
/// 消し合わないよう、公開の前に止める。
fn dir_lock_for(lock: Result<FileLock>, keep: Option<usize>) -> Result<Option<FileLock>> {
    match lock {
        Ok(l) => Ok(Some(l)),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::Unsupported => match keep {
            None => Ok(None),
            Some(_) => Err(Error::Invalid(format!(
                "写しの置き場所でファイルのロックを使えないため、--keep で古い写しを消せません（{e}）。--keep を付けずに作るか、ロックを使える場所を指定してください"
            ))),
        },
        Err(e) => Err(e),
    }
}

/// 状態ファイルの実行 ID を写しの隣に残すか決める。`before`・`after` は写しの前後で読んだ ID、
/// `has_run` はその ID のデモの実行が写しにあるか。残す ID と、残さない理由を返す。
fn judge_state(
    before: Option<i64>,
    after: std::result::Result<Option<i64>, String>,
    has_run: impl FnOnce(i64) -> Result<bool>,
) -> Result<(Option<i64>, Option<String>)> {
    Ok(match (before, after) {
        (None, Ok(None)) => (None, None),
        (_, Err(e)) => (
            None,
            Some(format!("写しの後に状態ファイルを読めませんでした: {e}")),
        ),
        (Some(id), Ok(Some(after))) if id == after => match has_run(id)? {
            true => (Some(id), None),
            false => (
                None,
                Some(format!(
                    "状態ファイルの実行 {id} がデータベースにデモの実行として見つかりません"
                )),
            ),
        },
        (before, Ok(after)) => (
            None,
            Some(format!(
                "写しを作る間に状態ファイルが変わりました（{} → {}）",
                before.map_or("なし".into(), |i| i.to_string()),
                after.map_or("なし".into(), |i| i.to_string())
            )),
        ),
    })
}

/// 写しに、その ID の（状態ファイルで続けられる）デモの実行があるか。複数候補・総当たりの親や
/// 候補の実行は、状態ファイルでは扱わないので含めない（`daemon::plan_start` と同じ条件）。
pub fn has_paper_run(path: &Path, run_id: i64) -> Result<bool> {
    let conn = Connection::open_with_flags(
        file_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(conn.query_row(
        "SELECT COUNT(*) > 0 FROM runs
         WHERE run_id = ?1 AND mode = 'paper' AND parent_run_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM runs c WHERE c.parent_run_id = runs.run_id)",
        [run_id],
        |r| r.get(0),
    )?)
}

pub fn verify(path: &Path) -> Result<Check> {
    if !path.is_file() {
        return Err(Error::NotFound(format!("写し {}", path.display())));
    }
    let conn = match Connection::open_with_flags(
        file_path(path),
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

/// 写し `from` を SQLite で読んで（隣の `-wal` の内容も含めて）`tmp` に一貫した形で写し、
/// 壊れていないこと・このプログラムで開ける（起動時と同じ確認・移行を通る）ことを確かめる。
/// `tmp` は、まだないファイルの名前（ASCII だけ・絶対パス）を渡す。
fn prepare_copy(from: &Path, tmp: &Path) -> Result<()> {
    let tmp_name = sqlite_path(tmp)?;
    create_private_file(tmp)?;
    let src = Connection::open_with_flags(
        file_path(from),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    src.execute("VACUUM INTO ?1", [tmp_name])?;
    drop(src);
    // 一時ファイルそのものを確かめる
    let c = verify(tmp)?;
    check_restorable(&c, from)?;
    // 起動時と同じ確認（必要なテーブル・列、古い版なら移行）を通ること。写しそのもの（from）は変えない
    drop(Db::open_copy(tmp)?);
    crate::daemon::sync_file(tmp)?;
    Ok(())
}

/// 置き換えに使う一時ファイル（持ち主だけが読める権限で作る）に、今のデータベースのグループの
/// 読み取りの権限を引き継ぐ（#43。閲覧専用のアカウントが、復元した後もグループで読めるように）。
/// 一時ファイルと今のデータベースのグループが同じときだけ引き継ぐ（別のグループに読ませないように）。
/// 引き継ぐのはグループの読み取りだけで、書き込み・ほかの人の権限は付けない。今のデータベースが
/// なければ、置き場が setgid（グループを決めている）ときだけグループに読ませ、そうでなければ持ち主
/// だけのままにする。
fn match_group_read(tmp: &Path, live: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tmp_meta = std::fs::metadata(tmp)?;
        let share = match std::fs::metadata(live) {
            Ok(m) => m.gid() == tmp_meta.gid() && m.mode() & 0o040 != 0,
            // 今のデータベースがなければ（初めての復元）、置き場が setgid でグループを決めているときだけ
            // （docs/viewer.md の閲覧専用のアカウントの置き場）、そのグループに読ませる
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let dir = live.parent().unwrap_or(Path::new("."));
                let d = std::fs::metadata(dir)?;
                d.mode() & 0o2000 != 0 && d.gid() == tmp_meta.gid()
            }
            Err(e) => return Err(e.into()),
        };
        if share {
            std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o640))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (tmp, live);
    Ok(())
}

/// 置き換えに使う一時ファイルの識別子を読み、記録（あれば）と照合する（[`restore_checked`]）。
fn check_staged(tmp: &Path, expected: Option<ExpectedState<'_>>) -> Result<()> {
    let id = super::identity_of_file(tmp).map_err(|e| {
        Error::Invalid(format!(
            "写しのデータベースの識別子を確かめられないため復元しません: {e}"
        ))
    })?;
    let Some(exp) = expected else {
        return Ok(());
    };
    if let Some(rec) = exp.db_id
        && id.as_deref() != Some(rec)
    {
        return Err(Error::Invalid(format!(
            "写しのデータベースの識別子が、写しの隣の記録の識別子 {rec} と違うため復元しません（確かめた後に写しが替わった可能性があります）"
        )));
    }
    if !has_paper_run(tmp, exp.run_id)? {
        return Err(Error::Invalid(format!(
            "写しに、記録の実行 {} がデモの実行として見つからないため復元しません（確かめた後に写しが替わった可能性があります）",
            exp.run_id
        )));
    }
    Ok(())
}

/// 復元する前の確認（`--yes` なし）: 写しを、復元するデータベースと同じ場所の一時ファイルに写して、
/// 実際の復元と同じ確認（壊れていない・開ける・移行できる）を行い、一時ファイルを消す。
pub fn check_openable(db_path: &Path, from: &Path) -> Result<()> {
    let db_path = canonical_path(db_path)?;
    let dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let tmp = dir.join(format!(".restoring-{}-{}.tmp", stamp(), std::process::id()));
    let r = prepare_copy(from, &tmp).and_then(|()| check_staged(&tmp, None));
    for ext in std::iter::once("").chain(SIDECARS) {
        let _ = std::fs::remove_file(suffixed(&tmp, ext));
    }
    r
}

/// 復元の結果。
#[derive(Debug)]
pub struct Restored {
    /// 置き換える前のデータベースを残した場所（なければ `None`）。
    pub kept: Option<PathBuf>,
    /// 置き換える前の組のうち、持ち主だけの権限（0600）にできなかったファイルと理由（#43）。
    /// 復元そのものは終えているので、呼び出し側が知らせて、手で直してもらう。
    pub not_private: Vec<(PathBuf, String)>,
    /// データベースのロック（占有）。状態ファイルを合わせ終わるまで持っておき、その間に
    /// デモなどが古い状態ファイルで始まらないようにする。
    pub lock: FileLock,
    /// 復元の途中を示す印（[`pending_restore_path`]）。[`Restored::finish`] で消す。
    pending: PathBuf,
}

impl Restored {
    /// 復元を終える（状態ファイルを合わせ終えた後に呼ぶ）。復元の途中を示す印を消してから、
    /// データベースのロックを手放す。呼ばずに終わると印が残り、次の起動は止まる（#34）。
    pub fn finish(self) -> Result<()> {
        remove_if_exists(&self.pending)?;
        if let Some(dir) = self.pending.parent() {
            sync_dir(dir)?;
        }
        drop(self.lock);
        Ok(())
    }
}

/// 復元の途中を示す印のファイル（`<DB>.restore-pending`）。`db_path` は正規化した場所を渡す。
///
/// 復元は、今の `-wal` などを消して写しに付け替える前にこの印を作り、状態ファイルを合わせ終えて
/// から消す（#34）。途中で止まると印が残り、次に使うプロセスは止まる（置き換えの途中のデータベースや、
/// 復元したデータベースと古い状態ファイルの組で動き出さないように）。
pub fn pending_restore_path(db_path: &Path) -> PathBuf {
    suffixed(db_path, ".restore-pending")
}

/// 前の復元が途中で止まっていない（印がない）ことを確かめる。印があればエラーにする。
pub fn check_no_pending_restore(db_path: &Path) -> Result<()> {
    let marker = pending_restore_path(&canonical_path(db_path)?);
    match std::fs::read_to_string(&marker) {
        Ok(detail) => Err(Error::Invalid(format!(
            "前回の復元（db restore）が途中で止まっています（印: {}）。同じ写しでもう一度 db restore --yes を行うか、docs/operations.md の「復元が途中で止まったとき」の手順でデータベースと状態ファイルを確かめてから印を消してください。印の内容: {}",
            marker.display(),
            detail.trim().replace('\n', "、")
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// 今のデータベースのファイルを、中身を読まずに別名で残す（ハードリンク。できなければ写す）。
fn keep_file(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    create_private_file(dst)?;
    let copied = (|| -> Result<()> {
        std::fs::copy(src, dst)?;
        crate::daemon::sync_file(dst)?;
        Ok(())
    })();
    if copied.is_err() {
        let _ = std::fs::remove_file(dst);
    }
    copied
}

/// `VACUUM INTO` に渡す名前。SQLite には名前を文字列で渡すので、UTF-8 にできない場所
/// （名前が UTF-8 でないディレクトリなど）では、別の場所に書かないよう、作る前に止める。
///
/// 名前は絶対パスに限る（`file:` で始まる名前は URI として読まれ、別の場所に書かれうるため）。
fn sqlite_path(path: &Path) -> Result<&str> {
    let s = path.to_str().ok_or_else(|| {
        Error::Invalid(format!(
            "{} は名前が UTF-8 でないため、写しを作れません（UTF-8 の名前の場所を使ってください）",
            path.display()
        ))
    })?;
    if !path.is_absolute() || s.starts_with("file:") {
        return Err(Error::Invalid(format!(
            "{} は絶対パスでないため、写しを作れません",
            path.display()
        )));
    }
    Ok(s)
}

/// SQLite がデータベースの隣に作るファイル。
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// パスの末尾（ファイル名）に接尾辞を足す（UTF-8 でない名前もそのまま保つ）。
fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// ファイルを消す（なければ何もしない）。
fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// 写し `from` でデータベース `db_path` を置き換える。
///
/// - 写しが壊れている・このプログラムで開けないスキーマなら拒否する（置き換える前に確かめる）。
/// - データベースを使うプロセス（デモ・バックテストなど）があれば拒否する（データベースのロック）。
/// - 写しは SQLite で読んで（隣に `-wal` があればその内容も含めて）同じ場所の一時ファイルに
///   `VACUUM INTO` し、確かめてから使う。
/// - 今のデータベースとその `-wal`・`-shm`・`-journal` は、中身を読まずに
///   `<DB>.before-restore-<時刻>.bak`（隣のファイルは `.bak-wal`・`.bak-shm`・`.bak-journal`）として
///   残す（ハードリンク。できなければ写す）。今のデータベースが壊れていても残せる。
/// - 置き換えは一時ファイルの名前の付け替え 1 回で行うので、途中で止まってもデータベースの場所が
///   空になることはない（今の `-wal`・`-journal` があれば、付け替えの直前に消す。そこで止まれば、
///   残した組から戻せる）。
/// - 置き換えた後に開けなければ、残した組を写して元に戻し、戻し終えてから残した組を消す。
///   戻しきれなければ、その旨と残した組の場所を返す（残した組は消さない）。
pub fn restore(db_path: &Path, from: &Path) -> Result<Restored> {
    restore_with_state(db_path, from, None)
}

/// [`restore`] と同じ。`state` は、この復元の後に合わせる状態ファイルの正規の場所（印に記録する）。
/// 前の復元の印が状態ファイルを記録していれば、同じ状態ファイルでのやり直しでなければ拒否する
/// （別の呼び出しが、前の復元の状態ファイルの更新を済ませないまま印を消さないように、#34）。
pub fn restore_with_state(db_path: &Path, from: &Path, state: Option<&Path>) -> Result<Restored> {
    restore_checked(db_path, from, state, None)
}

/// 写しの隣の記録（`<写し>.state`）に合わせて状態ファイルを書き直す復元で、記録が指すもの。
#[derive(Debug, Clone, Copy)]
pub struct ExpectedState<'a> {
    /// 記録の実行 ID（写しに、状態ファイルで続けられるデモの実行として含まれること）。
    pub run_id: i64,
    /// 記録のデータベースの識別子（あれば、写しの識別子と同じこと）。
    pub db_id: Option<&'a str>,
}

/// [`restore_with_state`] と同じ。`expected` を渡すと、置き換えに使う一時ファイル（写しを読んで
/// 作ったもの）が記録の識別子・実行を持つことを、今のデータベースを別名に残す前に確かめる
/// （写しのパスで確かめてから一時ファイルに写すまでの間に写しが替わっても、記録と違うデータベースを
/// 復元しないように、#42）。どちらでも、一時ファイルの識別子が読めること（識別子のテーブルがあれば
/// 行もあること）を確かめる。
pub fn restore_checked(
    db_path: &Path,
    from: &Path,
    state: Option<&Path>,
    expected: Option<ExpectedState<'_>>,
) -> Result<Restored> {
    let check = verify(from)?;
    check_restorable(&check, from)?;
    let db_path = canonical_path(db_path)?;
    let lock = try_lock_db_exclusive(&db_lock_path(&db_path))?.ok_or_else(|| {
        Error::Invalid(
            "データベースを使っているプロセス（デモ・バックテスト・閲覧ツールなど）があるため復元できません。止めてから行ってください"
                .into(),
        )
    })?;
    let stamp = stamp();
    let dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // 名前は元のファイル名（UTF-8 でなくてもそのまま）に接尾辞を足して作る
    let live = |ext: &str| suffixed(&db_path, ext);
    // 1. 写しを SQLite で読み、同じ場所の一時ファイルに一貫した形で写して確かめる（ここで失敗しても何も変えない）
    // 一時ファイルの名前は ASCII だけにする（VACUUM INTO には名前を文字列で渡すため）
    let tmp = dir.join(format!(".restoring-{stamp}-{}.tmp", std::process::id()));
    let staged = prepare_copy(from, &tmp).and_then(|()| check_staged(&tmp, expected));
    if let Err(e) = staged {
        for ext in std::iter::once("").chain(SIDECARS) {
            let _ = std::fs::remove_file(suffixed(&tmp, ext));
        }
        return Err(e);
    }
    // 2. 今のデータベースと -wal・-shm・-journal を、組のまま別名で残す（今の場所には残したまま）
    let kept = suffixed(&db_path, &format!(".before-restore-{stamp}.bak"));
    let kept_of = |ext: &str| suffixed(&kept, ext);
    let exts: Vec<&str> = std::iter::once("")
        .chain(SIDECARS)
        .filter(|ext| live(ext).exists())
        .collect();
    let mut linked: Vec<PathBuf> = Vec::new();
    let kept_all = (|| -> Result<()> {
        for ext in &exts {
            keep_file(&live(ext), &kept_of(ext)).map_err(|e| {
                Error::Invalid(format!(
                    "今のデータベースを残せないため復元しません（{}: {e}）",
                    live(ext).display()
                ))
            })?;
            linked.push(kept_of(ext));
        }
        sync_dir(&dir)
    })();
    if let Err(e) = kept_all {
        for p in &linked {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // 元に戻す: 置き換えた分の -wal・-shm・-journal を消し、残した組を今の場所に写して戻す。
    // 残した組は、戻し終えて同期するまで消さない（戻しきれなければ、その場所を示せるように）
    let undo = || -> std::result::Result<(), String> {
        let mut errs = Vec::new();
        for ext in SIDECARS {
            if let Err(e) = remove_if_exists(&live(ext)) {
                errs.push(format!("{}: {e}", live(ext).display()));
            }
        }
        // 置き換えた分の -wal などを消せなければ、元の本体と組み合わさらないよう、ここで止める
        if !errs.is_empty() {
            return Err(errs.join("; "));
        }
        // 本体を先に戻す（写しの本体に元の WAL が当たらないように）。残した名前は使い切らず、
        // 別の一時名に写してから付け替える
        if exts.contains(&"") {
            let back = suffixed(&db_path, &format!(".undo-{stamp}.tmp"));
            let r = keep_file(&kept, &back)
                .and_then(|()| std::fs::rename(&back, &db_path).map_err(Error::from));
            if let Err(e) = r {
                let _ = std::fs::remove_file(&back);
                // 本体を戻せなければ、元の -wal などは戻さない（写しの本体と組み合わさらないように）
                return Err(format!("{}: {e}", db_path.display()));
            }
        } else if let Err(e) = remove_if_exists(&db_path) {
            // 置き換えた DB を消せなければ、元の -wal などは戻さない（組み合わさらないように）
            return Err(format!("{}: {e}", db_path.display()));
        }
        for ext in exts.iter().filter(|e| !e.is_empty()) {
            if let Err(e) = keep_file(&kept_of(ext), &live(ext)) {
                errs.push(format!("{}: {e}", live(ext).display()));
            }
        }
        if let Err(e) = sync_dir(&dir) {
            errs.push(format!("{}: {e}", dir.display()));
        }
        if !errs.is_empty() {
            return Err(errs.join("; "));
        }
        // 元に戻せたので、残した組は要らない
        for ext in &exts {
            let _ = std::fs::remove_file(kept_of(ext));
        }
        let _ = sync_dir(&dir);
        Ok(())
    };
    let undo_message = |what: String, undo: std::result::Result<(), String>| match undo {
        Ok(()) => Error::Invalid(format!("{what}。元に戻しました")),
        Err(u) => Error::Invalid(format!(
            "{what}。元に戻しきれませんでした（{u}）。置き換える前のデータベースは {}（と同じ名前に -wal・-shm・-journal を付けたもの）に残っています",
            kept.display()
        )),
    };
    // 印を作ってから置き換える（途中で止まったことを、次に使うプロセスが分かるように、#34）。
    // 前の復元の印が残っていれば（やり直し）書き直す
    // 前の復元の印が残っていれば（やり直し）、その内容（最初に残した組の場所など）を消さずに残し、
    // やり直しの分を書き足す。印は一時ファイルに書いて同期してから付け替える（書き換えの途中で
    // 印がなくなる時間を作らない）。やり直しの途中で失敗しても、前の印は消さない（#34）
    let pending = pending_restore_path(&db_path);
    let previous = match std::fs::read_to_string(&pending) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            for p in &linked {
                let _ = std::fs::remove_file(p);
            }
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
    };
    let state_line = state.map(|p| format!("状態ファイル={}", p.display()));
    if let Some(prev) = &previous {
        let required: Vec<&str> = prev
            .lines()
            .filter(|l| l.starts_with("状態ファイル="))
            .collect();
        if let Some(req) = required.first()
            && state_line.as_deref() != Some(*req)
        {
            for p in &linked {
                let _ = std::fs::remove_file(p);
            }
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Invalid(format!(
                "前回の復元は状態ファイルを合わせる途中で止まっています（{req}）。同じ --state-file を付けてやり直してください"
            )));
        }
    }
    let pending_tmp = suffixed(&pending, &format!(".{stamp}.tmp"));
    let marked = (|| -> Result<()> {
        create_private_file(&pending_tmp)?;
        let mut entry = format!(
            "写し={}\n置き換える前のデータベース={}\n始めた時刻={stamp}\n",
            from.display(),
            kept.display()
        );
        if let Some(l) = &state_line {
            entry.push_str(l);
            entry.push('\n');
        }
        let body = match &previous {
            Some(p) => format!("{}\nやり直し:\n{entry}", p.trim_end()),
            None => entry,
        };
        std::fs::write(&pending_tmp, body)?;
        crate::daemon::sync_file(&pending_tmp)?;
        std::fs::rename(&pending_tmp, &pending)?;
        sync_dir(&dir)
    })();
    if let Err(e) = marked {
        let _ = std::fs::remove_file(&pending_tmp);
        // 付け替えた後に失敗したかもしれないので、印を始める前の状態に戻す（なかったなら消し、
        // あったなら前の内容に戻す。今のデータベースはまだ置き換えていない）
        match &previous {
            None => {
                let _ = std::fs::remove_file(&pending);
            }
            Some(p) => {
                let _ = std::fs::write(&pending, p);
            }
        }
        for p in &linked {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(format!(
            "復元の途中を示す印 {} を作れないため復元しません: {e}",
            pending.display()
        )));
    }
    // 元に戻せたら印を消す（戻しきれなければ残す）。やり直しのときは消さない（戻したのは今回
    // 見つけた状態までで、前の復元が残した不整合は解消していないため）
    let clear_pending = |u: &std::result::Result<(), String>| {
        if u.is_ok() && previous.is_none() {
            let _ = std::fs::remove_file(&pending);
            let _ = sync_dir(&dir);
        }
    };
    // 3. 今の -wal・-shm・-journal を消してから（写しに古い WAL・ジャーナルが当たらないように）、
    //    一時ファイルを付け替える
    let mut removed: Vec<&str> = Vec::new();
    let before_replace = (|| -> Result<()> {
        for ext in SIDECARS {
            if live(ext).exists() {
                remove_if_exists(&live(ext))?;
                removed.push(ext);
            }
        }
        // グループの読み取りの権限は、印を書いた後、付け替える直前に引き継ぐ（置き換えに至らない写しを、
        // 閲覧のグループに読ませないように、#43）
        match_group_read(&tmp, &db_path)?;
        std::fs::rename(&tmp, &db_path)?;
        Ok(())
    })();
    if let Err(e) = before_replace {
        // 本体を置き換える前に失敗した: 元の本体はそのまま。消した分の -wal などだけを、残した組から
        // 戻す（残っている分には触らない。元の本体と、その確定した更新を読めるように）
        let _ = std::fs::remove_file(&tmp);
        let mut errs = Vec::new();
        for ext in &removed {
            if let Err(r) = keep_file(&kept_of(ext), &live(ext)) {
                errs.push(format!("{}: {r}", live(ext).display()));
            }
        }
        if let Err(r) = sync_dir(&dir) {
            errs.push(format!("{}: {r}", dir.display()));
        }
        let u = if errs.is_empty() {
            for ext in &exts {
                let _ = std::fs::remove_file(kept_of(ext));
            }
            Ok(())
        } else {
            Err(errs.join("; "))
        };
        clear_pending(&u);
        return Err(undo_message(
            format!("写しで置き換えられませんでした: {e}"),
            u,
        ));
    }
    if let Err(e) = sync_dir(&dir) {
        let u = undo();
        clear_pending(&u);
        return Err(undo_message(
            format!("写しで置き換えられませんでした: {e}"),
            u,
        ));
    }
    // 4. 開けること（古いスキーマなら移行すること）を確かめる。開けなければ元に戻す
    if let Err(e) = Db::open(&db_path) {
        let u = undo();
        clear_pending(&u);
        return Err(undo_message(
            format!("写しで置き換えたデータベースを開けません: {e}"),
            u,
        ));
    }
    // 5. 置き換える前のデータベースを残した組は、持ち主だけが読める権限にする（#43。閲覧のグループが、
    //    もう閲覧ツールに出ない記録を読み続けないように）。ここでは今の場所はすでに置き換わっており、
    //    残した組は今のファイルと別のファイル（ハードリンクの相手はもうない）なので、今のデータベースの
    //    権限は変わらない。変えられなくても復元は終え（読めるのは置き換える前に読めた記録。印と
    //    状態ファイルの整合を崩さないため）、変えられなかったファイルを返して知らせる
    //    やり直しのときは、前の復元が残した組（印に書いてある）も同じようにする
    #[allow(unused_mut)]
    let mut not_private = Vec::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut targets: Vec<PathBuf> = exts.iter().map(|ext| kept_of(ext)).collect();
        for earlier in previous
            .iter()
            .flat_map(|p| p.lines())
            .filter_map(|l| l.strip_prefix("置き換える前のデータベース="))
            .map(PathBuf::from)
            .filter(|k| k != &kept)
        {
            for ext in std::iter::once("").chain(SIDECARS) {
                let k = suffixed(&earlier, ext);
                if k.exists() && !targets.contains(&k) {
                    targets.push(k);
                }
            }
        }
        for k in targets {
            if let Err(e) = std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o600)) {
                not_private.push((k, e.to_string()));
            }
        }
    }
    Ok(Restored {
        not_private,
        kept: (!exts.is_empty()).then_some(kept),
        lock,
        pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テスト用の一時ディレクトリ。スコープを抜けるとき（テストが失敗したときも）消す。
    struct TempDir(PathBuf);
    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("ca-backup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        TempDir(d)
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

    /// `-wal` を見ずに、本体だけを写して確かめる。
    fn has_exchange_main_only(path: &Path, ex: &str) -> bool {
        let tmp = path.with_extension("mainonly");
        let _ = std::fs::remove_file(&tmp);
        std::fs::copy(path, &tmp).unwrap();
        let r = has_exchange(&tmp, ex);
        let _ = std::fs::remove_file(&tmp);
        r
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
        let st = StateFile::new(d.join("p.state"));
        st.write(7).unwrap();
        let r = backup(&db, &path, &bk, None, Some(&st)).unwrap();
        assert_eq!(
            (r.state_recorded, r.state_skipped.as_deref()),
            (Some(7), None)
        );
        let a = r.path;
        // 実行 ID とデータベースの識別子を記録する（#42）
        assert_eq!(
            crate::daemon::parse_state(&std::fs::read_to_string(state_companion(&a)).unwrap()),
            Some((7, Some(db.identity().unwrap())))
        );
        assert!(
            !suffixed(&state_companion(&a), ".tmp").exists(),
            "記録は一時ファイルに書いてから名前を付ける"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = backup(&db, &path, &bk, Some(1), None).unwrap();
        assert_eq!(b.removed, vec![a.clone()]);
        assert!(!state_companion(&a).exists(), "消した写しの記録も消す");
        assert!(!state_companion(&b.path).exists(), "指定しなければ残さない");
        // 状態ファイルが写しにない実行（古い写しを復元した後など）やデモでない実行を指すときは残さない
        for id in [99, 8] {
            st.write(id).unwrap();
            let c = backup(&db, &path, &bk, None, Some(&st)).unwrap();
            assert_eq!(c.state_recorded, None);
            assert!(c.state_skipped.unwrap().contains("見つかりません"));
            assert!(c.path.exists(), "写しそのものは作る");
            assert!(
                !state_companion(&c.path).exists(),
                "再開できない ID は残さない"
            );
        }
        // 複数候補・総当たりの親や候補の実行も、状態ファイルでは扱わないので残さない
        insert_run(db.conn(), 10, "paper");
        insert_run(db.conn(), 11, "paper");
        db.conn()
            .execute("UPDATE runs SET parent_run_id = 10 WHERE run_id = 11", [])
            .unwrap();
        for id in [10, 11] {
            st.write(id).unwrap();
            let c = backup(&db, &path, &bk, None, Some(&st)).unwrap();
            assert_eq!(c.state_recorded, None, "{id}");
            assert!(!state_companion(&c.path).exists());
        }
        // 状態ファイルがなければ何も残さず、知らせることもない
        st.remove().unwrap();
        let c = backup(&db, &path, &bk, None, Some(&st)).unwrap();
        assert_eq!((c.state_recorded, c.state_skipped), (None, None));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 同じ名前の写し（またはその記録）があれば、置き換えずに別の名前で公開する。
    #[test]
    fn publish_never_replaces_an_existing_backup() {
        let d = temp_dir("publish");
        std::fs::write(d.join("m.db.backup-x.bak"), "first").unwrap();
        std::fs::write(d.join("m.db.backup-x-1.bak.state"), "7\n").unwrap();
        std::fs::write(d.join("a.partial"), "second").unwrap();
        let p = publish(&d.join("a.partial"), &d, "m.db.backup-x").unwrap();
        assert_eq!(p, d.join("m.db.backup-x-2.bak"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "second");
        assert_eq!(
            std::fs::read_to_string(d.join("m.db.backup-x.bak")).unwrap(),
            "first",
            "先の写しはそのまま"
        );
        assert!(!d.join("a.partial").exists());
        // ハードリンクで公開するときも、確保（.reserve）されている名前は使わない
        std::fs::write(d.join("m.db.backup-y.bak.reserve"), "").unwrap();
        std::fs::write(d.join("c.partial"), "y").unwrap();
        let p = publish(&d.join("c.partial"), &d, "m.db.backup-y").unwrap();
        assert_eq!(p, d.join("m.db.backup-y-1.bak"));
        assert!(!d.join("m.db.backup-y.bak").exists());
        assert!(
            !d.join("m.db.backup-y-1.bak.reserve").exists(),
            "確保は後で消す"
        );
        // ハードリンクを使えない場所: 名前の確保（.reserve）でも置き換えず、途中で止まって残った
        // 確保（.reserve）の名前も避ける。未完成の .bak は残さない
        std::fs::write(d.join("m.db.backup-x-3.bak.reserve"), "").unwrap();
        std::fs::write(d.join("b.partial"), "third").unwrap();
        let p = publish_with(&d.join("b.partial"), &d, "m.db.backup-x", false).unwrap();
        assert_eq!(p, d.join("m.db.backup-x-4.bak"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "third");
        assert_eq!(
            std::fs::read_to_string(d.join("m.db.backup-x.bak")).unwrap(),
            "first"
        );
        assert!(
            !d.join("m.db.backup-x-3.bak").exists(),
            "未完成の .bak を作らない"
        );
        assert!(
            !d.join("m.db.backup-x-4.bak.reserve").exists(),
            "確保は後で消す"
        );
        // 名前を避けた写しは、元の名前の写しより新しいものとして数える
        let mut names: Vec<PathBuf> = ["x-2", "x", "w", "x-1"]
            .iter()
            .map(|n| d.join(format!("m.db.backup-{n}.bak")))
            .collect();
        names.sort_by_key(|p| backup_order_key(p, "m.db.backup-"));
        let names: Vec<String> = names
            .iter()
            .map(|p| backup_order_key(p, "m.db.backup-").1)
            .collect();
        assert_eq!(
            names,
            [
                "m.db.backup-w",
                "m.db.backup-x",
                "m.db.backup-x-1",
                "m.db.backup-x-2"
            ]
        );
    }

    /// --keep の世代は、名前の時刻ではなく作った順の番号で数える（時計が戻った・同じミリ秒に
    /// 別のプロセスが作った場合でも、間に作った写しを消さない、#34）。番号のない古い名前は番号付きより前。
    #[test]
    fn keep_counts_generations_by_sequence_number() {
        let d = temp_dir("seq");
        let name = |n: &str| d.join(format!("m.db.backup-{n}.bak"));
        // 番号 2 は時刻が番号 1 より前（時計が戻った）
        let mut names = vec![
            name("n000000000002-20260101T000000000Z-1"),
            name("20251231T000000000Z-9"),
            name("n000000000001-20260102T000000000Z-1"),
            name("n000000000010-20250101T000000000Z-1"),
        ];
        names.sort_by_key(|p| backup_order_key(p, "m.db.backup-"));
        let order: Vec<u64> = names
            .iter()
            .map(|p| backup_order_key(p, "m.db.backup-").0)
            .collect();
        assert_eq!(order, [0, 1, 2, 10]);
        // DB のファイル名に .backup- が入っていても番号を読む
        let odd = Path::new("x.backup-y.db.backup-n000000000003-t-1.bak");
        assert_eq!(backup_order_key(odd, "x.backup-y.db.backup-").0, 3);
        // 次の番号は、置き場所の最大の番号の次（作りかけ .partial も数える）
        for p in &names {
            std::fs::write(p, "").unwrap();
        }
        std::fs::write(d.join("m.db.backup-n000000000011-x-1.partial"), "").unwrap();
        // 別の DB（名前が違う）の番号は数えない
        std::fs::write(d.join("other.db.backup-n000000000099-x-1.bak"), "").unwrap();
        assert_eq!(next_seq(&d, Path::new("/x/m.db")).unwrap(), 12);
    }

    /// 番号のない写しが番号付きの写しより後の時刻にあれば、作った順を決められないので --keep で
    /// 消さない（#34）。番号のない写しがすべて番号付きより前なら、古いものとして消す。
    #[test]
    fn keep_does_not_prune_when_order_is_ambiguous() {
        let d = temp_dir("keep-ambiguous");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        let bk = d.join("bk");
        std::fs::create_dir_all(&bk).unwrap();
        // 番号のない古い写し（番号付きより前の時刻）
        std::fs::write(bk.join("m.db.backup-20000101T000000000Z-1.bak"), "").unwrap();
        let a = backup(&db, &path, &bk, Some(2), None).unwrap();
        assert!(a.prune_skipped.is_none());
        let b = backup(&db, &path, &bk, Some(2), None).unwrap();
        assert!(b.prune_skipped.is_none());
        assert_eq!(b.removed.len(), 1, "番号のない古い写しを消す");
        // 番号付きより後の時刻の番号のない写し（一覧できずに番号なしで作った、古い版が作ったなど）
        let newer = bk.join("m.db.backup-29991231T000000000Z-1.bak");
        std::fs::write(&newer, "").unwrap();
        let c = backup(&db, &path, &bk, Some(2), None).unwrap();
        assert!(c.prune_skipped.is_some());
        assert!(c.removed.is_empty());
        assert!(newer.exists() && a.path.exists() && b.path.exists());
        // 番号を決められずに作った写し（u-）は、時刻が番号付きより前（時計が戻った後）でも消さない
        std::fs::remove_file(&newer).unwrap();
        let fallback = bk.join("m.db.backup-u-20000102T000000000Z-1.bak");
        std::fs::write(&fallback, "").unwrap();
        let e = backup(&db, &path, &bk, Some(2), None).unwrap();
        assert!(e.prune_skipped.is_some(), "{:?}", e.removed);
        assert!(e.removed.is_empty());
        assert!(fallback.exists());
        drop(db);
    }

    /// --keep は、同じファイル名でも別のデータベース（識別子が違う）の写しを数えず、消さない。
    /// 状態ファイルが別のデータベースの実行を指していれば、写しは作り、記録は残さずに知らせる（#42）。
    #[test]
    fn keep_and_state_records_are_per_database() {
        let d = temp_dir("keep-ident");
        let bk = d.join("bk");
        std::fs::create_dir_all(&bk).unwrap();
        // 同じファイル名の 2 つのデータベース
        let pa = d.join("a").join("m.db");
        let pb = d.join("b").join("m.db");
        let a = Db::open(&pa).unwrap();
        let b = Db::open(&pb).unwrap();
        let b1 = backup(&b, &pb, &bk, None, None).unwrap().path;
        let b2 = backup(&b, &pb, &bk, None, None).unwrap().path;
        backup(&a, &pa, &bk, Some(1), None).unwrap();
        let r = backup(&a, &pa, &bk, Some(1), None).unwrap();
        assert_eq!(r.removed.len(), 1, "a の古い写しだけを消す");
        assert!(b1.exists() && b2.exists(), "b の写しは消さない");
        // 状態ファイルが別のデータベース（b）の実行を指していれば、記録を残さない
        let st_path = d.join("p.state");
        StateFile::new(&st_path)
            .for_db(b.identity().unwrap())
            .write(1)
            .unwrap();
        let st = StateFile::new(&st_path).for_db(a.identity().unwrap());
        let c = backup(&a, &pa, &bk, None, Some(&st)).unwrap();
        assert_eq!(c.state_recorded, None);
        assert!(c.state_skipped.unwrap().contains("別のデータベース"));
        assert!(!state_companion(&c.path).exists());
        // 結び付けていない状態ファイルでも、backup 自身がこの DB の識別子で照合する
        insert_exchange(a.conn(), "x");
        insert_run(a.conn(), 1, "paper");
        let unbound = StateFile::new(&st_path);
        let c = backup(&a, &pa, &bk, None, Some(&unbound)).unwrap();
        assert_eq!(c.state_recorded, None);
        assert!(c.state_skipped.unwrap().contains("別のデータベース"));
        assert!(!state_companion(&c.path).exists());
        // 識別子のない古い形式は、これまでどおり記録する
        std::fs::write(&st_path, "1\n").unwrap();
        let c = backup(&a, &pa, &bk, None, Some(&unbound)).unwrap();
        assert_eq!(c.state_recorded, Some(1));
        // 中身が壊れた状態ファイルは、これまでどおりエラーで止める（警告だけで続けない）
        std::fs::write(&st_path, "xyz\n").unwrap();
        assert!(backup(&a, &pa, &bk, Some(1), Some(&unbound)).is_err());
    }

    /// 識別子を読めない写しがあれば、どの DB のものか分からないので --keep で古い写しを消さない（#42）。
    #[test]
    fn keep_skips_pruning_when_an_identity_is_unreadable() {
        let d = temp_dir("keep-unreadable");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        let first = backup(&db, &path, &d, None, None).unwrap().path;
        // 同じ名前の形の、SQLite として読めないファイル
        let junk = d.join(format!("{}n000000000000-junk.bak", backup_prefix(&path)));
        std::fs::write(&junk, b"not a database").unwrap();
        let r = backup(&db, &path, &d, Some(1), None).unwrap();
        assert!(r.removed.is_empty());
        assert!(r.prune_skipped.unwrap().contains("識別子を読めず"));
        assert!(first.exists() && junk.exists());
        std::fs::remove_file(&junk).unwrap();
        let r = backup(&db, &path, &d, Some(1), None).unwrap();
        assert_eq!(r.removed.len(), 2, "読めるようになれば消す");
    }

    /// 置き換えに使う一時ファイルが記録の識別子・実行を持たなければ、今のデータベースを置き換えない。
    /// 識別子のテーブルがあって行がない写しも置き換える前に止める（#42）。
    #[test]
    fn restore_checks_the_staged_copy() {
        let d = temp_dir("restore-staged");
        let path = d.join("m.db");
        let live = Db::open(&path).unwrap();
        let live_id = live.identity().unwrap();
        drop(live);
        let bak = d.join("copy.bak");
        let copy = Db::open(&bak).unwrap();
        insert_exchange(copy.conn(), "x");
        insert_run(copy.conn(), 7, "paper");
        let copy_id = copy.identity().unwrap();
        drop(copy);
        let state = d.join("p.state");
        let exp = |run_id, db_id| Some(ExpectedState { run_id, db_id });
        let no_change = |what: &str| {
            assert_eq!(
                crate::storage::identity_of_file(&path).unwrap(),
                Some(live_id.clone()),
                "{what}: 置き換えない"
            );
            assert!(check_no_pending_restore(&path).is_ok(), "{what}");
        };
        let e = restore_checked(&path, &bak, Some(&state), exp(7, Some("other")))
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("識別子"), "{e}");
        no_change("識別子が違う");
        assert!(restore_checked(&path, &bak, Some(&state), exp(8, Some(&copy_id))).is_err());
        no_change("実行がない");
        // 識別子の行がない写し
        let broken = d.join("broken.bak");
        std::fs::copy(&bak, &broken).unwrap();
        Connection::open(&broken)
            .unwrap()
            .execute("DELETE FROM db_identity", [])
            .unwrap();
        assert!(check_openable(&path, &broken).is_err());
        assert!(restore_checked(&path, &broken, Some(&state), exp(7, None)).is_err());
        no_change("識別子の行がない");
        // 合っていれば復元する。今のデータベースのグループの読み取りの権限は、復元した後も残す（#43）
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        restore_checked(&path, &bak, Some(&state), exp(7, Some(&copy_id)))
            .unwrap()
            .finish()
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640, "{mode:o}");
            // 写し（VACUUM INTO で WAL でない形）を復元しても、データベースは WAL になる
            let jm: String = Connection::open(&path)
                .unwrap()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(jm, "wal");
            // 持ち主だけの権限のデータベースを復元すれば、持ち主だけのまま
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            restore_checked(&path, &bak, Some(&state), exp(7, Some(&copy_id)))
                .unwrap()
                .finish()
                .unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{mode:o}");
        }
        assert_eq!(
            crate::storage::identity_of_file(&path).unwrap(),
            Some(copy_id)
        );
    }

    /// やり直しで復元を終えたときは、前の（途中で止まった）復元が残した組も持ち主だけの権限にする（#43）。
    #[cfg(unix)]
    #[test]
    fn retry_makes_earlier_kept_sets_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp_dir("restore-retry-private");
        let path = d.join("m.db");
        drop(Db::open(&path).unwrap());
        let bak = d.join("copy.bak");
        drop(Db::open(&bak).unwrap());
        // 前の復元が残した組（グループが読める権限）と、それを書いた印
        let earlier = d.join("m.db.before-restore-20000101T000000000Z.bak");
        for ext in ["", "-wal"] {
            let p = suffixed(&earlier, ext);
            std::fs::write(&p, b"x").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let canon = canonical_path(&path).unwrap();
        std::fs::write(
            pending_restore_path(&canon),
            format!(
                "写し={}\n置き換える前のデータベース={}\n始めた時刻=x\n",
                bak.display(),
                earlier.display()
            ),
        )
        .unwrap();
        let r = restore(&path, &bak).unwrap();
        assert!(r.not_private.is_empty(), "{:?}", r.not_private);
        r.finish().unwrap();
        for ext in ["", "-wal"] {
            let m = std::fs::metadata(suffixed(&earlier, ext))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(m, 0o600, "{ext}");
        }
    }

    /// 前の復元の印が状態ファイルを記録していれば、同じ状態ファイルでのやり直しでなければ拒否する（#34）。
    #[test]
    fn retry_must_use_the_same_state_file() {
        let d = temp_dir("restore-state");
        let path = d.join("m.db");
        drop(Db::open(&path).unwrap());
        let bak = d.join("copy.bak");
        drop(Db::open(&bak).unwrap());
        let state = d.join("paper.state");
        drop(restore_with_state(&path, &bak, Some(&state)).unwrap());
        let e = restore(&path, &bak).err().unwrap().to_string();
        assert!(e.contains("同じ --state-file"), "{e}");
        let other = d.join("other.state");
        assert!(restore_with_state(&path, &bak, Some(&other)).is_err());
        restore_with_state(&path, &bak, Some(&state))
            .unwrap()
            .finish()
            .unwrap();
        assert!(check_no_pending_restore(&path).is_ok());
    }

    /// バックアップの写し（VACUUM INTO で WAL でない形）を復元しても、データベースは WAL になる
    /// （閲覧ツールの読み取りがデモの書き込みを待たせないように、#43 で見つけた）。
    #[test]
    fn restored_backup_is_in_wal_mode() {
        let d = temp_dir("restore-wal-mode");
        let path = d.join("m.db");
        let bak = backup(&Db::open(&path).unwrap(), &path, &d, None, None)
            .unwrap()
            .path;
        let mode_of = |p: &Path| -> String {
            Connection::open(p)
                .unwrap()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap()
        };
        assert_ne!(mode_of(&bak), "wal", "写しは WAL でない（前提）");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        // -journal も残した組に入ることを確かめるため、空のジャーナル（SQLite は無視する）を置く
        std::fs::write(suffixed(&path, "-journal"), b"").unwrap();
        let r = restore(&path, &bak).unwrap();
        let kept = r.kept.clone().unwrap();
        assert!(r.not_private.is_empty(), "{:?}", r.not_private);
        r.finish().unwrap();
        assert_eq!(mode_of(&path), "wal");
        assert!(kept.exists(), "置き換える前のデータベースを残す");
        // 置き換える前の組は持ち主だけの権限にし、今のデータベースはグループが読めるまま（#43）
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(perm(&kept), 0o600);
            assert_eq!(perm(&path), 0o640);
            // 今のデータベースは -wal・-shm を残している（#43）ので、残した組にも必ずある
            for ext in ["-wal", "-shm", "-journal"] {
                let k = suffixed(&kept, ext);
                assert!(k.exists(), "{ext} が残した組にない");
                assert_eq!(perm(&k), 0o600, "{ext}");
            }
        }
    }

    /// 復元前の確認は、壊れていなくても必要なテーブルがない写しを拒否する（置き換える前に止める）。
    #[test]
    fn check_openable_rejects_copies_without_the_tables() {
        let d = temp_dir("openable");
        let path = d.join("m.db");
        drop(Db::open(&path).unwrap());
        let ok = backup(&Db::open(&path).unwrap(), &path, &d, None, None)
            .unwrap()
            .path;
        check_openable(&path, &ok).unwrap();
        let bad = d.join("bad.db");
        {
            let c = Connection::open(&bad).unwrap();
            c.execute_batch(&format!(
                "CREATE TABLE schema_version (version INTEGER NOT NULL); INSERT INTO schema_version VALUES ({SCHEMA_VERSION});"
            ))
            .unwrap();
        }
        assert!(check_openable(&path, &bad).is_err());
        assert!(restore(&path, &bad).is_err(), "復元も置き換える前に止める");
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("restoring") || n.contains("before-restore"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// 同じ置き場所の同じ DB のバックアップを並べて `--keep 1` で動かしても、互いの写しを消し合って
    /// 写しが 1 つも残らない、ということがない（公開・削除を順に行う）。
    #[test]
    fn concurrent_backups_with_keep_leave_a_backup() {
        let d = temp_dir("keep-concurrent");
        let path = d.join("m.db");
        drop(Db::open(&path).unwrap());
        let bk = d.join("bk");
        for _ in 0..5 {
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let (path, bk, barrier) = (path.clone(), bk.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        let db = Db::open(&path).unwrap();
                        barrier.wait();
                        backup(&db, &path, &bk, Some(1), None).unwrap().path
                    })
                })
                .collect();
            let made: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let left: Vec<_> = std::fs::read_dir(&bk)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|x| x == "bak"))
                .collect();
            assert_eq!(left.len(), 1, "{left:?}");
            // 作った写しの場所は正規化した形（Windows では `\\?\` で始まる）なので、ファイル名で比べる
            assert!(
                made.iter().any(|m| m.file_name() == left[0].file_name()),
                "残るのは今作った写しのどちらか"
            );
        }
    }

    /// 公開する前に失敗したら、作りかけの写し（.partial）を残さない。
    #[test]
    fn failed_backup_leaves_no_partial() {
        let d = temp_dir("partial-left");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        // スキーマのバージョンの記録を消すと、作った写しの確認で止まる
        db.conn().execute("DELETE FROM schema_version", []).unwrap();
        let bk = d.join("bk");
        assert!(backup(&db, &path, &bk, None, None).is_err());
        let left: Vec<_> = std::fs::read_dir(&bk)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != "m.db.backup-lock")
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let gone = discard_partial(&bk.join("none.partial"), Error::Invalid("x".into()));
        assert_eq!(gone.to_string(), Error::Invalid("x".into()).to_string());
    }

    /// 置き場所のロックを使えない場所では、`--keep` がなければロックなしで続け、あれば止める。
    #[test]
    fn keep_needs_the_directory_lock() {
        let unsupported = || {
            Err(Error::Io(std::io::Error::from(
                std::io::ErrorKind::Unsupported,
            )))
        };
        assert!(dir_lock_for(unsupported(), None).unwrap().is_none());
        let e = dir_lock_for(unsupported(), Some(3)).err().unwrap();
        assert!(e.to_string().contains("--keep"), "{e}");
        let other = Err(Error::Io(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        )));
        assert!(dir_lock_for(other, None).is_err(), "ほかのエラーは止める");
    }

    /// VACUUM INTO に渡す名前は、絶対パスで `file:` で始まらないものに限る（URI として読まれないように）。
    #[test]
    fn sqlite_path_rejects_names_read_as_uri() {
        assert!(sqlite_path(Path::new("file:x/m.partial")).is_err());
        assert!(sqlite_path(Path::new("relative/m.partial")).is_err());
        #[cfg(unix)]
        assert_eq!(
            sqlite_path(Path::new("/tmp/file:x/m.partial")).unwrap(),
            "/tmp/file:x/m.partial"
        );
    }

    /// `--keep` は、今作った写しを（名前の並びにかかわらず）消さない。
    #[test]
    fn keep_never_removes_the_backup_just_made() {
        let d = temp_dir("keep-new");
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        // 名前の時刻が今より後の写し（時計の戻りなど）があっても、今作った写しを残す
        let future = d.join("m.db.backup-29990101T000000000Z.bak");
        // 識別子のない写し（前の版が作ったもの）は、この DB の写しとして数える。中身が SQLite でないと
        // 識別子を読めず、古い写しを消さない（keep_skips_pruning_when_an_identity_is_unreadable）ので、
        // SQLite のファイルにする
        Connection::open(&future)
            .unwrap()
            .execute_batch("CREATE TABLE t (x)")
            .unwrap();
        let r = backup(&db, &path, &d, Some(1), None).unwrap();
        assert!(r.path.exists(), "今作った写しは残す");
        // 写しの置き場所は正規化した形（Windows では `\\?\` で始まる）で返るので、ファイル名で比べる
        let names = |ps: &[PathBuf]| -> Vec<std::ffi::OsString> {
            ps.iter()
                .filter_map(|p| p.file_name().map(ToOwned::to_owned))
                .collect()
        };
        assert_eq!(names(&r.removed), names(std::slice::from_ref(&future)));
        assert!(!future.exists());
        // 公開の途中で止まって残った確保（.reserve）は世代に数えず、正常な写しを消さない
        let stale = d.join("m.db.backup-30000101T000000000Z.bak.reserve");
        std::fs::write(&stale, "").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let r2 = backup(&db, &path, &d, Some(2), None).unwrap();
        assert!(r2.removed.is_empty(), "{:?}", r2.removed);
        assert!(r.path.exists() && r2.path.exists() && stale.exists());
    }

    /// 写しの前後で状態ファイルの実行 ID が変わった（写しの間に実行が替わった）ら残さない。
    #[test]
    fn state_changed_during_backup_is_not_recorded() {
        let yes = |_| Ok(true);
        assert_eq!(
            judge_state(Some(7), Ok(Some(7)), yes).unwrap(),
            (Some(7), None)
        );
        assert_eq!(judge_state(None, Ok(None), yes).unwrap(), (None, None));
        for (before, after) in [(Some(7), Some(8)), (None, Some(8)), (Some(7), None)] {
            let (id, why) = judge_state(before, Ok(after), |_| panic!("確かめない")).unwrap();
            assert_eq!(id, None);
            assert!(why.unwrap().contains("変わりました"));
        }
        let (id, why) = judge_state(Some(7), Err("x".into()), yes).unwrap();
        assert_eq!(id, None);
        assert!(why.unwrap().contains("読めません"));
    }

    /// 退避した DB（`-wal` が隣にある写し）から復元しても、WAL にだけある更新を取り込む。
    #[test]
    fn restore_includes_the_wal_next_to_the_backup() {
        let d = temp_dir("restore-wal");
        let src = d.join("src.db");
        drop(Db::open(&src).unwrap());
        let conn = Connection::open(&src).unwrap();
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        insert_exchange(&conn, "in_wal");
        // 接続を開いたまま（WAL を本体に戻す前に）、本体と -wal を組で写す
        let bak = d.join("kept.bak");
        std::fs::copy(&src, &bak).unwrap();
        std::fs::copy(d.join("src.db-wal"), d.join("kept.bak-wal")).unwrap();
        assert!(
            !has_exchange_main_only(&bak, "in_wal"),
            "本体だけには入っていない"
        );
        // 置き換えられる側も、WAL にだけ更新がある組にしておく
        let path = d.join("m.db");
        std::fs::copy(&src, &path).unwrap();
        std::fs::copy(d.join("src.db-wal"), d.join("m.db-wal")).unwrap();
        drop(conn);
        let kept = restore(&path, &bak).unwrap().kept.unwrap();
        assert!(has_exchange(&path, "in_wal"), "WAL にだけある更新も戻る");
        assert!(
            has_exchange(&kept, "in_wal"),
            "置き換える前の組も WAL ごと残す"
        );
        // 写しから戻した DB に、置き換える前の WAL が当たっていない（開けて、確かめられる）
        assert!(Db::open(&path).is_ok());
        assert_eq!(verify(&path).unwrap().detail, "ok");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 復元は置き換える前に「途中」の印を作り、finish で消す。終える前に止まると印が残り、
    /// 次に使うプロセスは止まる。同じ写しでやり直せば、印を書き直して終えられる（#34）。
    /// 置き換える前に止めた復元（開けない写し）では印を残さない。
    #[test]
    fn interrupted_restore_leaves_a_pending_marker() {
        let d = temp_dir("restore-pending");
        let path = d.join("m.db");
        drop(Db::open(&path).unwrap());
        let bak = d.join("copy.bak");
        drop(Db::open(&bak).unwrap());
        assert!(check_no_pending_restore(&path).is_ok());
        // 状態ファイルを合わせる前に止まった（finish を呼ばずに終わった）
        let r = restore(&path, &bak).unwrap();
        let marker = pending_restore_path(&canonical_path(&path).unwrap());
        assert!(marker.exists());
        drop(r);
        let e = check_no_pending_restore(&path).unwrap_err().to_string();
        assert!(e.contains("途中で止まっています"), "{e}");
        assert!(e.contains("copy.bak"), "{e}");
        // やり直して終える
        restore(&path, &bak).unwrap().finish().unwrap();
        assert!(!marker.exists());
        assert!(check_no_pending_restore(&path).is_ok());
        // 置き換える前に止めた復元は印を残さない
        let bad = d.join("bad.bak");
        std::fs::write(&bad, "not a database").unwrap();
        assert!(restore(&path, &bad).is_err());
        assert!(!marker.exists());
        // やり直しは前の印の内容（最初に残した組の場所）を残して書き足す。やり直しが失敗しても
        // 前の印は消さない
        drop(restore(&path, &bak).unwrap());
        let first = std::fs::read_to_string(&marker).unwrap();
        assert!(restore(&path, &bad).is_err());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), first);
        let r = restore(&path, &bak).unwrap();
        let both = std::fs::read_to_string(&marker).unwrap();
        assert!(both.starts_with(first.trim_end()), "{both}");
        assert!(both.contains("やり直し"), "{both}");
        r.finish().unwrap();
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 今のデータベースの隣に残ったロールバックジャーナル（-journal）は、組として残し、写しには当てない。
    #[test]
    fn restore_keeps_a_hot_journal_away_from_the_backup() {
        let d = temp_dir("restore-journal");
        let path = d.join("m.db");
        let bak = {
            let db = Db::open(&path).unwrap();
            insert_exchange(db.conn(), "old");
            backup(&db, &path, &d, None, None).unwrap().path
        };
        std::fs::write(d.join("m.db-journal"), b"not a real journal").unwrap();
        let kept = restore(&path, &bak).unwrap().kept.unwrap();
        assert!(
            !d.join("m.db-journal").exists(),
            "今の場所のジャーナルは消す"
        );
        assert_eq!(
            std::fs::read(suffixed(&kept, "-journal")).unwrap(),
            b"not a real journal",
            "組として残す"
        );
        assert!(has_exchange(&path, "old"));
        assert_eq!(verify(&path).unwrap().detail, "ok");
    }

    /// UTF-8 でない名前のデータベースも、その名前のまま残して置き換える。
    #[cfg(unix)]
    #[test]
    fn restore_keeps_a_db_whose_name_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let d = temp_dir("restore-nonutf8");
        let path = d.join(std::ffi::OsStr::from_bytes(b"m\xff.db"));
        let bak = {
            let db = Db::open(&path).unwrap();
            insert_exchange(db.conn(), "old");
            backup(&db, &path, &d, None, None).unwrap().path
        };
        {
            let db = Db::open(&path).unwrap();
            insert_exchange(db.conn(), "new");
        }
        let kept = restore(&path, &bak)
            .unwrap()
            .kept
            .expect("今のデータベースを残す");
        assert!(has_exchange(&kept, "new"), "置き換える前の中身を残す");
        assert!(has_exchange(&path, "old") && !has_exchange(&path, "new"));
    }

    /// 名前が UTF-8 でないディレクトリには写しを作らない（置き換え文字の名前の別の場所に
    /// 書かないように）。復元も、置き換える前に止める。
    #[cfg(unix)]
    #[test]
    fn copies_are_not_written_through_a_non_utf8_directory() {
        use std::os::unix::ffi::OsStrExt;
        let d = temp_dir("nonutf8-dir");
        let raw = d.join(std::ffi::OsStr::from_bytes(b"raw-\xff"));
        let lossy = d.join("raw-\u{fffd}");
        std::fs::create_dir_all(&raw).unwrap();
        std::fs::create_dir_all(&lossy).unwrap();
        let path = d.join("m.db");
        let db = Db::open(&path).unwrap();
        insert_exchange(db.conn(), "old");
        let e = backup(&db, &path, &raw, None, None).err().unwrap();
        assert!(e.to_string().contains("UTF-8"), "{e}");
        let bak = backup(&db, &path, &d, None, None).unwrap().path;
        drop(db);
        let target = raw.join("t.db");
        {
            let t = Db::open(&target).unwrap();
            insert_exchange(t.conn(), "current");
        }
        let e = restore(&target, &bak).err().unwrap();
        assert!(e.to_string().contains("UTF-8"), "{e}");
        assert!(has_exchange(&target, "current"), "置き換えない");
        assert_eq!(
            std::fs::read_dir(&lossy).unwrap().count(),
            0,
            "別の場所に書かない"
        );
        let left: Vec<_> = std::fs::read_dir(&raw)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != "t.db" && n != "t.db.lock" && n != "m.db.backup-lock")
            .collect();
        assert!(left.is_empty(), "一時ファイルも残さない: {left:?}");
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
        assert!(restore(&link, &bak).unwrap().kept.is_some());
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
        let kept = restore(&path, &bak).unwrap().kept.unwrap();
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
        let kept = restore(&path, &bak).unwrap().kept.unwrap();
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
