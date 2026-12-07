//! デモの常駐運用（#31）: 実行・データベースのロックと、続ける実行を覚える状態ファイル。
//!
//! - ロックは OS のファイルロック（`File::try_lock`）で取る。プロセスが終われば（強制終了・停電でも）
//!   OS が外すので、ロックが取れれば「ほかのプロセスでは動いていない」と確かめられる。
//! - 実行のロック（`<DB>.run-<実行ID>.lock`）: 同じ実行を 2 つのプロセスで動かさない。
//! - データベースのロック（`<DB>.lock`）: 使うプロセスは共有で持ち、復元（`restore`）だけが占有で取る。
//! - 状態ファイル: `paper --state-file` で、始めた実行の ID を書き、次の起動時に続ける実行を決める。
//!
//! ロックファイルと状態ファイルには実行 ID 以外を書かない（秘密情報を置かない）。

use crate::files::ShowPath as _;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Result};

/// 取ったロック。手放すと（drop）外れる。
#[derive(Debug)]
pub struct FileLock {
    _file: File,
    path: PathBuf,
}

impl FileLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// ロックのファイルの権限（作るとき。さらに umask で狭まる）。ロックのファイルは空で、中身を持たない。
/// 実行・状態ファイル・バックアップの置き場のロックは、持ち主だけ（0600）。
const PRIVATE_LOCK_MODE: u32 = 0o600;
/// データベースのロック（`<DB>.lock`）だけは 0640 で作る。閲覧専用のアカウントを同じグループに
/// しておけば、閲覧ツールが読み取りだけで開いて共有のロックを持てる（#43。flock は読み取りだけで
/// 開いたファイルでも取れる）。グループの人はこのロックを持てるので、復元やデモの開始を待たせることは
/// できるが、データベースは書き換えられない。実行のロックなどはグループに開かない（取られると、実行の
/// 開始や再開を妨げられるため）。
const DB_LOCK_MODE: u32 = 0o640;

/// ロックのファイルを開く（なければ `mode` で作る）。
fn open_lock_file(path: &Path, mode: u32) -> Result<File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(opts.open(path)?)
}

fn try_exclusive(path: &Path, mode: u32) -> Result<Option<FileLock>> {
    let file = open_lock_file(path, mode)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(FileLock {
            _file: file,
            path: path.to_path_buf(),
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn try_shared(path: &Path, mode: u32) -> Result<Option<FileLock>> {
    let file = open_lock_file(path, mode)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(FileLock {
            _file: file,
            path: path.to_path_buf(),
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// 占有のロックを取る。ほかが持っていれば `None`。
pub fn try_lock_exclusive(path: &Path) -> Result<Option<FileLock>> {
    try_exclusive(path, PRIVATE_LOCK_MODE)
}

/// 占有のロックを、取れるまで待って取る。
pub fn lock_exclusive_wait(path: &Path) -> Result<FileLock> {
    let file = open_lock_file(path, PRIVATE_LOCK_MODE)?;
    file.lock()?;
    Ok(FileLock {
        _file: file,
        path: path.to_path_buf(),
    })
}

/// 共有のロックを取る。ほかが占有で持っていれば `None`。
pub fn try_lock_shared(path: &Path) -> Result<Option<FileLock>> {
    try_shared(path, PRIVATE_LOCK_MODE)
}

/// データベースのロック（`db_lock_path` の場所）を占有で取る。ほかが持っていれば `None`。
/// ファイルがなければ、閲覧のグループが読める権限（[`DB_LOCK_MODE`]）で作る。
pub fn try_lock_db_exclusive(lock_path: &Path) -> Result<Option<FileLock>> {
    try_exclusive(lock_path, DB_LOCK_MODE)
}

/// データベースのロック（`db_lock_path` の場所）を共有で取る。ほかが占有で持っていれば `None`。
/// ファイルがなければ、閲覧のグループが読める権限（[`DB_LOCK_MODE`]）で作る。
pub fn try_lock_db_shared(lock_path: &Path) -> Result<Option<FileLock>> {
    try_shared(lock_path, DB_LOCK_MODE)
}

fn with_suffix(db: &Path, suffix: &str) -> PathBuf {
    // 元の名前（UTF-8 でなくてもそのまま）に接尾辞を足す
    let mut s = db.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// ロックの名前を決めるための、ファイルの正規の場所（シンボリックリンクや `..` の違いをそろえる）。
/// ファイルがあればそのものを、なければ親ディレクトリ（なければ作る）を正規化してファイル名を付ける。
pub fn canonical_path(path: &Path) -> Result<PathBuf> {
    canonical_path_inner(path, 0)
}

fn canonical_path_inner(path: &Path, depth: usize) -> Result<PathBuf> {
    if path.exists() {
        return Ok(std::fs::canonicalize(path)?);
    }
    // リンク先がまだないシンボリックリンクは、リンク先をたどって決める（後でリンク先が作られても
    // 同じロックになるように）
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        if depth >= 40 {
            return Err(Error::Invalid(format!(
                "シンボリックリンクをたどりきれません: {}",
                path.shown()
            )));
        }
        let target = std::fs::read_link(path)?;
        let target = match path.parent() {
            Some(d) if target.is_relative() => d.join(target),
            _ => target,
        };
        return canonical_path_inner(&target, depth + 1);
    }
    let parent = match path.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(d) => {
            // 作ったディレクトリは親ごと同期する（後で書く状態ファイルなどが停電で消えないように）
            create_dir_all_synced(d)?;
            std::fs::canonicalize(d)?
        }
        None => std::env::current_dir()?,
    };
    let name = path
        .file_name()
        .ok_or_else(|| Error::Invalid(format!("ファイル名がありません: {}", path.shown())))?;
    Ok(parent.join(name))
}

/// データベースのロックファイル（`<DB>.lock`）。`db` は `canonical_path` で正規化した場所を渡す。
pub fn db_lock_path(db: &Path) -> PathBuf {
    with_suffix(db, ".lock")
}

/// 実行のロックファイル（`<DB>.run-<実行ID>.lock`）。`db` は正規化した場所を渡す。
pub fn run_lock_path(db: &Path, run_id: i64) -> PathBuf {
    with_suffix(db, &format!(".run-{run_id}.lock"))
}

/// 実行のロックを取る。取れなければ（ほかのプロセスで動いている）エラー。
pub fn lock_run(db: &Path, run_id: i64) -> Result<FileLock> {
    let path = run_lock_path(&canonical_path(db)?, run_id);
    try_lock_exclusive(&path)?.ok_or_else(|| {
        Error::Invalid(format!(
            "実行 {run_id} は別のプロセスで動いています（{} がロックされています）",
            path.shown()
        ))
    })
}

/// 実行のロックを、ほかのプロセスが持っているか（動いているか）。`db` は正規化した場所。
/// 確かめるためにロックを取ったら、すぐに手放す（デモの起動・再開を妨げないように）。
pub fn run_is_locked(db: &Path, run_id: i64) -> Result<bool> {
    Ok(try_lock_exclusive(&run_lock_path(db, run_id))?.is_none())
}

/// 登録したばかりの実行のロックを取り、その実行がまだ `running` で残っていることを確かめる（#32）。
///
/// 実行の登録（COMMIT）からロックを取るまでの間に、`runs delete` がその実行を消していることがある。
/// `runs delete` は実行のロックを取れたときだけ消し、消し終えるまで持つので、ロックを取った後に
/// 実行が残っていれば、それ以降は消されない。残っていなければ（消された）エラーにする。
pub fn lock_new_run(conn: &Connection, db: &Path, run_id: i64) -> Result<FileLock> {
    let lock = lock_run(db, run_id)?;
    let status: Option<String> = conn
        .query_row("SELECT status FROM runs WHERE run_id = ?1", [run_id], |r| {
            r.get(0)
        })
        .optional()?;
    match status.as_deref() {
        Some("running") => Ok(lock),
        Some(s) => Err(Error::Invalid(format!(
            "実行 {run_id} は始めた直後に {s} になっていました（ほかの操作と重なったため、続けません）"
        ))),
        None => Err(Error::Invalid(format!(
            "実行 {run_id} は始めた直後に消されていました（runs delete と重なったため、続けません）"
        ))),
    }
}

/// 続ける実行の ID を覚えるファイル（`paper --state-file`）。
///
/// ロック（[`StateFile::lock`]）を取ると、そのときに解決した実際の場所を固定し、以降の読み書き・削除は
/// そこに対して行う（運用中にシンボリックリンクを付け替えても、ロックと書き込み先がずれないように、#34）。
/// 複製（`clone`）は固定した場所を共有する。
///
/// データベースの識別子（[`StateFile::for_db`]、#42）を結び付けると、書くときに実行 ID と一緒に
/// `db=<識別子>` を記録し、読むときに記録された識別子が違えば（別のデータベースの実行を指していれば）
/// エラーにする。識別子のない（#42 より前の書式の）状態ファイルは、実行 ID だけを読む。
#[derive(Debug, Clone)]
pub struct StateFile {
    path: PathBuf,
    fixed: std::sync::Arc<std::sync::OnceLock<PathBuf>>,
    db_id: Option<String>,
}

/// 状態ファイル・`<写し>.state` の中身（1 行目が実行 ID、`db=<識別子>` の行があればデータベースの識別子）。
pub fn parse_state(text: &str) -> Option<(i64, Option<String>)> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let id = lines.next()?.parse::<i64>().ok()?;
    let mut db = None;
    for l in lines {
        if let Some(v) = l.strip_prefix("db=") {
            db = Some(v.to_string());
        }
    }
    Some((id, db))
}

/// 状態ファイル・`<写し>.state` に書く中身。
pub fn format_state(run_id: i64, db_id: Option<&str>) -> String {
    match db_id {
        Some(d) => format!("{run_id}\ndb={d}\n"),
        None => format!("{run_id}\n"),
    }
}

impl StateFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        StateFile {
            path: path.into(),
            fixed: Default::default(),
            db_id: None,
        }
    }

    /// このデータベース（識別子）の状態ファイルとして扱う（#42）。
    pub fn for_db(mut self, db_id: impl Into<String>) -> Self {
        self.db_id = Some(db_id.into());
        self
    }

    /// 結び付けたデータベースの識別子。
    pub fn db_id(&self) -> Option<&str> {
        self.db_id.as_deref()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 読み書きする実際の場所（シンボリックリンクならリンク先）。ロックの名前と同じ正規の場所から
    /// 決めるので、別名のリンクで指しても、読み書きとロックが同じファイルになる。
    /// ロックを取った後は、そのときに固定した場所。
    fn target(&self) -> Result<PathBuf> {
        match self.fixed.get() {
            Some(p) => Ok(p.clone()),
            None => canonical_path(&self.path),
        }
    }

    /// 読む・消すときの実際の場所。ファイル（またはリンク）がなければ `None`（ディレクトリは作らない）。
    /// 「ない」以外の理由（リンク先のディレクトリに権限がないなど）で調べられなければエラーにする
    /// （読めない状態ファイルを「ない」と扱って、新しい実行を始めないように、#34）。
    fn existing_target(&self) -> Result<Option<PathBuf>> {
        let not_found = |e: &std::io::Error| {
            matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
        };
        if let Some(p) = self.fixed.get() {
            return match std::fs::metadata(p) {
                Ok(_) => Ok(Some(p.clone())),
                Err(e) if not_found(&e) => Ok(None),
                Err(e) => Err(e.into()),
            };
        }
        match std::fs::symlink_metadata(&self.path) {
            Ok(_) => match std::fs::canonicalize(&self.path) {
                Ok(p) => Ok(Some(p)),
                // リンク先がまだないシンボリックリンク
                Err(e) if not_found(&e) => Ok(None),
                Err(e) => Err(e.into()),
            },
            Err(e) if not_found(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 覚えている実行 ID。ファイルがなければ `None`。データベースの識別子を結び付けていて、
    /// 記録された識別子が違えば（別のデータベースの実行を指していれば）エラー（#42）。
    pub fn read(&self) -> Result<Option<i64>> {
        let Some((id, recorded)) = self.read_entry()? else {
            return Ok(None);
        };
        if let (Some(mine), Some(theirs)) = (&self.db_id, &recorded)
            && mine != theirs
        {
            return Err(Error::Invalid(format!(
                "状態ファイル {} は別のデータベース（識別子 {theirs}）の実行 {id} を指しています。このデータベースの識別子は {mine} です（--db と --state-file の組み合わせを確かめてください）",
                self.path.shown()
            )));
        }
        Ok(Some(id))
    }

    /// 覚えている実行 ID と、記録されたデータベースの識別子（なければ `None`）。ファイルがなければ `None`。
    pub fn read_entry(&self) -> Result<Option<(i64, Option<String>)>> {
        let Some(target) = self.existing_target()? else {
            return Ok(None);
        };
        match std::fs::read_to_string(target) {
            Ok(s) => parse_state(&s).map(Some).ok_or_else(|| {
                Error::Invalid(format!(
                    "状態ファイル {} の内容（実行 ID）を読めません",
                    self.path.shown()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 状態ファイルのロック（`<状態ファイル>.lock`）を取る。同じ状態ファイルで 2 つのプロセスが
    /// 起動しないように、起動時の判断の前に取り、終わるまで持つ。取れなければエラー。
    ///
    /// 取れたら、そのときに解決した実際の場所を固定する（以降の読み書き・削除はそこに対して行う）。
    pub fn lock(&self) -> Result<FileLock> {
        let target = self.target()?;
        let path = with_suffix(&target, ".lock");
        let lock = try_lock_exclusive(&path)?.ok_or_else(|| {
            Error::Invalid(format!(
                "状態ファイル {} は別のプロセスが使っています（{} がロックされています）",
                self.path.shown(),
                path.shown()
            ))
        })?;
        // 複製が別のスレッドで先に別の場所に固定していたら、ロックと書き込み先がずれるので渡さない
        let fixed = self.fixed.get_or_init(|| target.clone());
        if *fixed != target {
            return Err(Error::Invalid(format!(
                "状態ファイル {} は別の場所（{}）に固定されています（ロックの間にリンクが付け替えられた可能性があります）",
                self.path.shown(),
                fixed.shown()
            )));
        }
        Ok(lock)
    }

    /// 実行 ID を書く（一時ファイルに書いてディスクに同期してから置き換え、置き換えも同期する。
    /// 停電でも、書いたと返した ID が失われないように）。
    pub fn write(&self, run_id: i64) -> Result<()> {
        use std::io::Write;
        // リンク自体ではなくリンク先を置き換える（ロックと同じファイルを書く）
        let target = self.target()?;
        let dir = target
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(Path::to_path_buf);
        if let Some(d) = &dir {
            create_dir_all_synced(d)?;
        }
        // 一時ファイルは排他的に作る（同じ名前のファイル、たとえば別の用途のファイルを切り詰めない）。
        // 名前が使われていれば次の名前にし、失敗したら自分で作った一時ファイルだけを消す
        let (tmp, mut f) = {
            let mut i = 0;
            loop {
                let tmp = if i == 0 {
                    with_suffix(&target, ".tmp")
                } else {
                    with_suffix(&target, &format!(".{i}.tmp"))
                };
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)
                {
                    Ok(f) => break (tmp, f),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && i < 1000 => i += 1,
                    Err(e) => return Err(e.into()),
                }
            }
        };
        let written = (|| -> Result<()> {
            f.write_all(format_state(run_id, self.db_id.as_deref()).as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &target)?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        sync_dir(dir.as_deref().unwrap_or(Path::new(".")))?;
        Ok(())
    }

    /// 消す（なければ何もしない）。
    pub fn remove(&self) -> Result<()> {
        let Some(target) = self.existing_target()? else {
            return Ok(());
        };
        match std::fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// ディレクトリを（なければ上の階層ごと）作り、新しく作った各ディレクトリの親を同期する
/// （停電で、作ったディレクトリごと失われないように）。
pub fn create_dir_all_synced(dir: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut cur = Some(dir);
    while let Some(d) = cur.filter(|d| !d.as_os_str().is_empty() && !d.exists()) {
        missing.push(d.to_path_buf());
        cur = d.parent();
    }
    std::fs::create_dir_all(dir)?;
    // 上の階層から順に、作ったディレクトリの親を同期する
    for d in missing.iter().rev() {
        let parent = d
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        sync_dir(parent)?;
    }
    Ok(())
}

/// 書き終えたファイルの中身をディスクに同期する。
/// Windows では、書き込みの権限で開かないと同期（FlushFileBuffers）がアクセス拒否になるため、書き込みで開く
/// （中身は変えない）。Unix では読み取りで開く（読み取り専用のファイルも同期できる）。
pub fn sync_file(path: &Path) -> Result<()> {
    #[cfg(windows)]
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    #[cfg(not(windows))]
    let f = File::open(path)?;
    f.sync_all()?;
    Ok(())
}

/// ディレクトリの内容（名前の付け替え）をディスクに同期する（Unix。ほかでは何もしない）。
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// 起動時にどうするか。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartPlan {
    /// 新しい実行を始める。
    New,
    /// 覚えている実行を続ける。`running` のまま残っていた（強制終了・停電など）なら `stale_running`。
    Resume { run_id: i64, stale_running: bool },
    /// 覚えている実行は、最初の判断時刻の前に止まった（状態の写しがない）ので続けられない。
    /// 呼び出し側は実行のロックを取ってから `abandon` で aborted にし、新しく始める。
    Abandon { run_id: i64, stale_running: bool },
}

/// 最初の判断時刻の前に止まった実行が running のまま残っていれば aborted にする。
/// 実行のロックを取ってから呼ぶ。
pub fn abandon(conn: &Connection, run_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE runs SET status = 'aborted' WHERE run_id = ?1 AND status = 'running'",
        [run_id],
    )?;
    Ok(())
}

/// 状態ファイルから、起動時にどうするかを決める。
///
/// - ファイルがない: 新しく始める。
/// - 実行が `finished`（期間の終わりまで終えた）: ファイルを消して新しく始める。
/// - `aborted`・`failed`: 続ける。
/// - `running`: 続ける（`stale_running`）。呼び出し側が実行のロックを取ってから再開する
///   （取れれば、ほかのプロセスでは動いていない）。
/// - 実行が見つからない・デモでない: エラー（別のデータベースのファイルを指している可能性がある）。
pub fn plan_start(conn: &Connection, state: &StateFile) -> Result<StartPlan> {
    let Some(run_id) = state.read()? else {
        return Ok(StartPlan::New);
    };
    let row: Option<(String, String, bool)> = conn
        .query_row(
            "SELECT mode, status,
                    parent_run_id IS NOT NULL
                    OR EXISTS (SELECT 1 FROM runs c WHERE c.parent_run_id = runs.run_id)
             FROM runs WHERE run_id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((mode, status, in_set)) = row else {
        return Err(Error::Invalid(format!(
            "状態ファイル {} の実行 {run_id} がデータベースにありません（別のデータベースを指していないか確かめ、不要なら状態ファイルを消してください）",
            state.path().shown()
        )));
    };
    if mode != "paper" {
        return Err(Error::Invalid(format!(
            "状態ファイル {} の実行 {run_id} はデモの実行ではありません",
            state.path().shown()
        )));
    }
    // 複数候補・総当たりの親や候補の実行は、その束ねる処理が動かすもので、状態ファイルでは扱わない
    // （まだ判断を記録していない候補を、止まった実行と見なして aborted にしないように）
    if in_set {
        return Err(Error::Invalid(format!(
            "状態ファイル {} の実行 {run_id} は複数候補（または総当たり）の親か候補の実行のため、状態ファイルでは扱えません（状態ファイルを消してから起動してください）",
            state.path().shown()
        )));
    }
    if status == "finished" {
        state.remove()?;
        return Ok(StartPlan::New);
    }
    let stale_running = status == "running";
    let has_checkpoint: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM run_checkpoints WHERE run_id = ?1",
        [run_id],
        |r| r.get(0),
    )?;
    if has_checkpoint {
        return Ok(StartPlan::Resume {
            run_id,
            stale_running,
        });
    }
    // 写しがないのは、最初の判断時刻の前に止まった実行か、写しを保存しない版（#17 より前）で
    // 判断した実行。判断・残高の記録が 1 つもないときだけ、判断していないとして新しく始める
    let recorded: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM decisions WHERE run_id = ?1)
             OR EXISTS (SELECT 1 FROM equity_snapshots WHERE run_id = ?1)",
        [run_id],
        |r| r.get(0),
    )?;
    if recorded {
        return Err(Error::Invalid(format!(
            "状態ファイル {} の実行 {run_id} は判断を記録していますが、再開に使う状態の写しがありません（写しを保存しない版で記録した実行の可能性があります）。続けられないため、新しく始めるなら状態ファイルを消してから起動してください",
            state.path().shown()
        )));
    }
    Ok(StartPlan::Abandon {
        run_id,
        stale_running,
    })
}

/// `Abandon` と決めた実行について、実行のロックを取った後に判断を確かめ直す。
///
/// ロックを取る前に読んだ状態の写し・判断の有無は、その間に別のプロセス（別の状態ファイルや
/// 手で再開したもの）が記録して終えていれば古くなる。まだ捨ててよければ、今 `running` かを返す。
/// 変わっていればエラー（捨てずに止まる。もう一度起動すれば、改めて判断する）。
pub fn confirm_abandon(conn: &Connection, state: &StateFile, run_id: i64) -> Result<bool> {
    match plan_start(conn, state)? {
        StartPlan::Abandon {
            run_id: again,
            stale_running,
        } if again == run_id => Ok(stale_running),
        _ => Err(Error::Invalid(format!(
            "実行 {run_id} の状態が起動の判断の間に変わりました（別のプロセスが記録した可能性があります）。もう一度起動してください"
        ))),
    }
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
        let d = std::env::temp_dir().join(format!("ca-daemon-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }

    #[test]
    fn locks_exclude_each_other_and_release_on_drop() {
        let d = temp_dir("lock");
        let db = d.join("x.db");
        let a = lock_run(&db, 7).unwrap();
        assert!(lock_run(&db, 7).is_err(), "同じ実行は 2 つ目を取れない");
        assert!(lock_run(&db, 8).is_ok(), "別の実行は取れる");
        drop(a);
        assert!(lock_run(&db, 7).is_ok(), "手放せば取れる");
        // 共有どうしは両立し、占有とは両立しない
        let p = db_lock_path(&db);
        let s1 = try_lock_db_shared(&p).unwrap().unwrap();
        let s2 = try_lock_db_shared(&p).unwrap().unwrap();
        assert!(try_lock_db_exclusive(&p).unwrap().is_none());
        drop((s1, s2));
        let x = try_lock_db_exclusive(&p).unwrap().unwrap();
        assert!(try_lock_db_shared(&p).unwrap().is_none());
        drop(x);
        // データベースのロックはグループが読めても書けない権限、実行のロックは持ち主だけの権限で作る（#43）
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            let m = mode_of(&p);
            assert_eq!(m & 0o137, 0, "{m:o}");
            let m = mode_of(&run_lock_path(&canonical_path(&db).unwrap(), 7));
            assert_eq!(m & 0o077, 0, "{m:o}");
        }
        // 読み取りだけで開いたファイルでも共有のロックを取れる（閲覧専用のアカウントの閲覧ツール）
        let ro = std::fs::File::open(&p).unwrap();
        ro.try_lock_shared().unwrap();
        assert!(
            try_lock_db_exclusive(&p).unwrap().is_none(),
            "読み取りだけのロックも復元を止める"
        );
        drop(ro);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 同じデータベース・状態ファイルを別の表記（シンボリックリンク・`..`）で指しても、同じロックになる。
    #[cfg(unix)]
    #[test]
    fn locks_follow_the_canonical_path() {
        let d = temp_dir("canon");
        let db = d.join("main.db");
        std::fs::write(&db, "").unwrap();
        let alias = d.join("alias.db");
        std::os::unix::fs::symlink(&db, &alias).unwrap();
        let _a = lock_run(&db, 1).unwrap();
        assert!(
            lock_run(&alias, 1).is_err(),
            "シンボリックリンクでも同じ実行のロック"
        );
        let dotted = d.join("sub/../main.db");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        assert!(lock_run(&dotted, 1).is_err(), "`..` を含む表記でも同じ");
        assert_eq!(
            db_lock_path(&canonical_path(&alias).unwrap()),
            db_lock_path(&canonical_path(&db).unwrap())
        );
        // まだないファイルも、親ディレクトリを正規化して決める
        assert_eq!(
            canonical_path(&d.join("sub/../new.db")).unwrap(),
            canonical_path(&d).unwrap().join("new.db")
        );
        // 状態ファイルのロックも同じ
        let s1 = StateFile::new(d.join("p.state"));
        let s2 = StateFile::new(d.join("sub/../p.state"));
        let _l = s1.lock().unwrap();
        assert!(
            s2.lock().is_err(),
            "同じ状態ファイルで 2 つ目の起動はできない"
        );
        assert!(
            StateFile::new(d.join("q.state")).lock().is_ok(),
            "別の状態ファイルは並べて動かせる"
        );
        // リンク先がまだないシンボリックリンクも、リンク先と同じロックになる
        let future = d.join("future.db");
        let dangling = d.join("dangling.db");
        std::os::unix::fs::symlink("future.db", &dangling).unwrap();
        assert_eq!(
            canonical_path(&dangling).unwrap(),
            canonical_path(&future).unwrap()
        );
        let _f = lock_run(&dangling, 2).unwrap();
        std::fs::write(&future, "").unwrap();
        assert!(
            lock_run(&future, 2).is_err(),
            "リンク先が作られた後も同じロック"
        );
        // 使っている間（共有のロック）は、リンク先の名前での占有のロックを取れない
        let _shared = try_lock_shared(&db_lock_path(&canonical_path(&dangling).unwrap()))
            .unwrap()
            .unwrap();
        assert!(
            try_lock_exclusive(&db_lock_path(&canonical_path(&future).unwrap()))
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn creates_nested_directories() {
        let d = temp_dir("mkdir");
        let deep = d.join("a/b/c");
        create_dir_all_synced(&deep).unwrap();
        assert!(deep.is_dir());
        create_dir_all_synced(&deep).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn state_file_round_trips() {
        let d = temp_dir("state");
        let s = StateFile::new(d.join("sub/paper.state"));
        assert_eq!(s.read().unwrap(), None);
        s.write(42).unwrap();
        assert_eq!(s.read().unwrap(), Some(42));
        std::fs::write(s.path(), "abc").unwrap();
        assert!(s.read().is_err());
        s.remove().unwrap();
        s.remove().unwrap();
        assert_eq!(s.read().unwrap(), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 読む・消すときは、ディレクトリを作らない。書くときの一時ファイルは、同じ名前のファイルを
    /// 切り詰めない（別の名前にする）。
    #[test]
    fn state_file_does_not_create_dirs_or_truncate_files() {
        let d = temp_dir("state-nocreate");
        let s = StateFile::new(d.join("missing/sub/paper.state"));
        assert_eq!(s.read().unwrap(), None);
        s.remove().unwrap();
        assert!(
            !d.join("missing").exists(),
            "読む・消すだけではディレクトリを作らない"
        );
        let s = StateFile::new(d.join("paper.state"));
        std::fs::write(d.join("paper.state.tmp"), "keep me").unwrap();
        s.write(5).unwrap();
        assert_eq!(s.read().unwrap(), Some(5));
        assert_eq!(
            std::fs::read_to_string(d.join("paper.state.tmp")).unwrap(),
            "keep me",
            "同じ名前のファイルを切り詰めない"
        );
        assert!(
            !d.join("paper.state.1.tmp").exists(),
            "一時ファイルは残さない"
        );
    }

    /// 状態ファイルを別名のシンボリックリンクで指しても、読み書きはリンク先に対して行い、
    /// ロックも同じになる（リンク自体を置き換えて、別のロックで書けるようにならない）。
    #[cfg(unix)]
    #[test]
    fn state_file_writes_through_a_symlink() {
        let d = temp_dir("state-link");
        let real = StateFile::new(d.join("paper.state"));
        let alias = StateFile::new(d.join("alias.state"));
        std::os::unix::fs::symlink(d.join("paper.state"), d.join("alias.state")).unwrap();
        let held = real.lock().unwrap();
        assert!(alias.lock().is_err(), "別名でも同じロック");
        drop(held);
        alias.write(7).unwrap();
        assert!(
            std::fs::symlink_metadata(d.join("alias.state"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "リンクを置き換えない"
        );
        assert_eq!(real.read().unwrap(), Some(7));
        alias.remove().unwrap();
        assert_eq!(real.read().unwrap(), None);
    }

    /// データベースの識別子を結び付けた状態ファイルは、識別子と一緒に書き、別のデータベースの記録を
    /// 読むとエラーにする。識別子のない（#42 より前の）書式は実行 ID だけを読む（#42）。
    #[test]
    fn state_file_is_bound_to_a_database() {
        let d = temp_dir("state-db");
        let a = StateFile::new(d.join("p.state")).for_db("aaa");
        a.write(5).unwrap();
        assert_eq!(
            parse_state(&std::fs::read_to_string(d.join("p.state")).unwrap()),
            Some((5, Some("aaa".into())))
        );
        assert_eq!(a.read().unwrap(), Some(5));
        let b = StateFile::new(d.join("p.state")).for_db("bbb");
        let e = b.read().unwrap_err().to_string();
        assert!(e.contains("別のデータベース"), "{e}");
        // 結び付けなければ実行 ID だけを読む
        assert_eq!(StateFile::new(d.join("p.state")).read().unwrap(), Some(5));
        // 識別子のない書式は、どのデータベースでも読める（書き直すと識別子が付く）
        std::fs::write(d.join("p.state"), "6\n").unwrap();
        assert_eq!(b.read().unwrap(), Some(6));
        b.write(6).unwrap();
        assert!(a.read().is_err());
    }

    /// ロックを取った後にシンボリックリンクを付け替えても、読み書き・削除はロックを取ったときの
    /// 場所に対して行う（ロックと書き込み先がずれない、#34）。複製も同じ場所を使う。
    #[cfg(unix)]
    #[test]
    fn state_file_target_is_fixed_when_locked() {
        let d = temp_dir("state-fixed");
        std::fs::write(d.join("a.state"), "1\n").unwrap();
        std::fs::write(d.join("b.state"), "2\n").unwrap();
        std::os::unix::fs::symlink(d.join("a.state"), d.join("link.state")).unwrap();
        let s = StateFile::new(d.join("link.state"));
        let _held = s.lock().unwrap();
        let copy = s.clone();
        // 付け替える
        std::fs::remove_file(d.join("link.state")).unwrap();
        std::os::unix::fs::symlink(d.join("b.state"), d.join("link.state")).unwrap();
        assert_eq!(s.read().unwrap(), Some(1));
        copy.write(9).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.join("a.state")).unwrap().trim(),
            "9"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("b.state")).unwrap().trim(),
            "2"
        );
        s.remove().unwrap();
        assert!(!d.join("a.state").exists());
        assert!(d.join("b.state").exists());
    }

    /// 状態ファイルを調べられない（リンク先のディレクトリに権限がないなど）ときは「ない」と扱わず、
    /// エラーにする（#34）。
    #[cfg(unix)]
    #[test]
    fn unreadable_state_file_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp_dir("state-perm");
        let sub = d.join("locked");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("paper.state"), "3\n").unwrap();
        std::os::unix::fs::symlink(sub.join("paper.state"), d.join("link.state")).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let s = StateFile::new(d.join("link.state"));
        let r = s.read();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        // root では権限に関わらず読めるので、そのときは確かめない
        if std::fs::metadata(sub.join("paper.state")).is_ok()
            && r.as_ref().is_ok_and(|v| v.is_some())
        {
            return;
        }
        assert!(r.is_err(), "{r:?}");
    }
}
