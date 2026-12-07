//! 不要になった実行の記録の整理（#32）: 実行の一覧と大きさ、指定した実行の記録の削除、容量の回収。
//!
//! - 消すのは実行ごとの記録（`runs` と、`run_id` を持つテーブル）だけ。ローソク足・取引所の条件・
//!   銘柄リスト・市場イベントなどの共有のデータは消さない。
//! - 親の実行（総当たり・評価分析・複数パターンの比較）を消すときは、紐づく子の実行もまとめて消す
//!   （外部キーの整合を保つため、子を残して親だけを消すことはしない）。
//! - 1 つのトランザクションで消す。既定では消す対象を示すだけで、明示したときだけ消す（呼び出し側）。
//! - 守る実行（消さない）:
//!   - 本番（`live`）の実行。税務記録の元になるため、このコマンドでは消さない。
//!   - デモ（`paper`）の実行は、明示（`include_paper`）しない限り消さない（再開できる・税の見込みの元）。
//!   - 別のプロセスで動いているデモ（実行のロックが取れない）は、明示しても消さない。
//!   - `running` の実行は、明示（`include_running`）しない限り消さない。
//!
//!   守る実行がある親の実行も消さない（子を残して親だけを消せないため）。
//! - 容量は、消した後の `VACUUM`（[`vacuum`]）で戻る。VACUUM はデータベースを使うほかのプロセスが
//!   いない間だけ行う（呼び出し側でデータベースのロックを占有で取る）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::daemon::{FileLock, run_lock_path, try_lock_exclusive};
use crate::domain::Timestamp;
use crate::{Error, Result};

/// `run_id` を持つテーブル。消すときはこの順（参照する側から）に消し、最後に `runs` を消す。
pub const RUN_TABLES: &[&str] = &[
    "cost_basis_events",
    "fills",
    "orders",
    "yield_events",
    "income_events",
    "transfers",
    "scenario_events",
    "decisions",
    "benchmark_snapshots",
    "benchmarks",
    "equity_snapshots",
    "deposits",
    "phase_events",
    "run_checkpoints",
    "run_gaps",
    "run_resumes",
    "run_market_events",
];

/// 1 つの実行の概要と大きさ。
#[derive(Debug, Clone, PartialEq)]
pub struct RunInfo {
    pub run_id: i64,
    pub mode: String,
    pub strategy: String,
    pub status: String,
    pub parent_run_id: Option<i64>,
    pub started_at: i64,
    pub note: Option<String>,
    /// この実行の記録の行数（`runs` の行を除く）。
    pub rows: u64,
    /// 記録のおおよその大きさ（バイト）。テーブルごとの大きさを行数で按分した目安。
    pub approx_bytes: u64,
}

/// データベース全体の大きさ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbSize {
    /// ファイルの大きさ（ページ数 × ページの大きさ）。
    pub total_bytes: u64,
    /// 空いているページ（消した後、VACUUM で戻せる分）の大きさ。
    pub free_bytes: u64,
}

pub fn db_size(conn: &Connection) -> Result<DbSize> {
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    Ok(DbSize {
        total_bytes: (pages * page_size) as u64,
        free_bytes: (free * page_size) as u64,
    })
}

/// テーブルごとの (行数, 大きさ（索引を含む）)。
fn table_sizes(conn: &Connection) -> Result<HashMap<String, (u64, u64)>> {
    let mut bytes: HashMap<String, u64> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT m.tbl_name, SUM(s.pgsize) FROM dbstat AS s
         JOIN sqlite_master AS m ON m.name = s.name
         WHERE s.aggregate = TRUE GROUP BY m.tbl_name",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (t, b) = row?;
        bytes.insert(t, b as u64);
    }
    let mut out = HashMap::new();
    for t in RUN_TABLES {
        let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))?;
        out.insert(
            t.to_string(),
            (n as u64, bytes.get(*t).copied().unwrap_or(0)),
        );
    }
    Ok(out)
}

/// 実行ごとの (行数, おおよその大きさ)。
fn run_sizes(conn: &Connection) -> Result<HashMap<i64, (u64, u64)>> {
    let sizes = table_sizes(conn)?;
    let mut out: HashMap<i64, (f64, f64)> = HashMap::new();
    for t in RUN_TABLES {
        let (total_rows, total_bytes) = sizes[*t];
        if total_rows == 0 {
            continue;
        }
        // 大きさの按分（表示用の目安。金額ではないので f64 でよい）
        let per_row = total_bytes as f64 / total_rows as f64;
        let mut stmt =
            conn.prepare(&format!("SELECT run_id, COUNT(*) FROM {t} GROUP BY run_id"))?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (id, n) = row?;
            let e = out.entry(id).or_default();
            e.0 += n as f64;
            e.1 += n as f64 * per_row;
        }
    }
    Ok(out
        .into_iter()
        .map(|(k, (r, b))| (k, (r as u64, b.round() as u64)))
        .collect())
}

/// すべての実行。`with_sizes` なら行数・大きさの目安も入れる（全テーブルを読むので重い）。
fn all_runs(conn: &Connection, with_sizes: bool) -> Result<Vec<RunInfo>> {
    let sizes = if with_sizes {
        run_sizes(conn)?
    } else {
        HashMap::new()
    };
    let mut stmt = conn.prepare(
        "SELECT run_id, mode, strategy, status, parent_run_id, started_at, note
         FROM runs ORDER BY run_id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(RunInfo {
                run_id: r.get(0)?,
                mode: r.get(1)?,
                strategy: r.get(2)?,
                status: r.get(3)?,
                parent_run_id: r.get(4)?,
                started_at: r.get(5)?,
                note: r.get(6)?,
                rows: 0,
                approx_bytes: 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|mut x| {
            if let Some(&(n, b)) = sizes.get(&x.run_id) {
                x.rows = n;
                x.approx_bytes = b;
            }
            x
        })
        .collect())
}

/// 子の実行の一覧（親 → 子）。
fn children_map(runs: &[RunInfo]) -> HashMap<i64, Vec<i64>> {
    let mut m: HashMap<i64, Vec<i64>> = HashMap::new();
    for r in runs {
        if let Some(p) = r.parent_run_id {
            m.entry(p).or_default().push(r.run_id);
        }
    }
    m
}

/// `id` と、その子孫の実行。
fn with_descendants(id: i64, children: &HashMap<i64, Vec<i64>>, out: &mut BTreeSet<i64>) {
    let mut stack = vec![id];
    while let Some(x) = stack.pop() {
        if out.insert(x)
            && let Some(cs) = children.get(&x)
        {
            stack.extend(cs.iter().copied());
        }
    }
}

/// 一覧の 1 行: 実行と、子孫を含めた数・大きさ。
#[derive(Debug, Clone, PartialEq)]
pub struct ListRow {
    pub run: RunInfo,
    /// 子孫の実行の数。
    pub descendants: usize,
    /// 子孫を含めた行数・おおよその大きさ。
    pub total_rows: u64,
    pub total_bytes: u64,
}

/// 一覧の条件。
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    /// この親の子の実行を並べる。`None` なら親を持たない実行（子孫の分を合算して示す）。
    pub parent: Option<i64>,
    /// すべての実行を 1 行ずつ並べる（`parent` より優先）。
    pub all: bool,
    pub mode: Option<String>,
    pub status: Option<String>,
}

/// 実行の一覧と大きさ。
pub fn list_runs(conn: &Connection, filter: &ListFilter) -> Result<Vec<ListRow>> {
    let runs = all_runs(conn, true)?;
    let children = children_map(&runs);
    let by_id: HashMap<i64, &RunInfo> = runs.iter().map(|r| (r.run_id, r)).collect();
    // --all は --parent より優先する（--all のときは親を確かめない）
    if !filter.all
        && let Some(p) = filter.parent
        && !by_id.contains_key(&p)
    {
        return Err(Error::NotFound(format!("実行 {p}")));
    }
    let mut out = Vec::new();
    for r in &runs {
        let shown = if filter.all {
            true
        } else {
            r.parent_run_id == filter.parent
        };
        if !shown
            || filter.mode.as_deref().is_some_and(|m| m != r.mode)
            || filter.status.as_deref().is_some_and(|s| s != r.status)
        {
            continue;
        }
        let mut set = BTreeSet::new();
        with_descendants(r.run_id, &children, &mut set);
        let (mut rows, mut bytes) = (0, 0);
        for id in &set {
            rows += by_id[id].rows;
            bytes += by_id[id].approx_bytes;
        }
        out.push(ListRow {
            run: r.clone(),
            descendants: set.len() - 1,
            total_rows: rows,
            total_bytes: bytes,
        });
    }
    Ok(out)
}

/// 消す実行の選び方。`runs` を指定すればその実行、指定しなければ条件に合うすべての実行
/// （`mode`・`status`・`started_*` は AND。`runs` を指定したときは、さらに絞り込む）。
/// 選んだ実行の子孫もまとめて対象にする。
#[derive(Debug, Clone, Default)]
pub struct Selection {
    pub runs: Vec<i64>,
    pub mode: Option<String>,
    pub status: Option<String>,
    /// この時刻より前に始めた実行（UTC ms）。
    pub started_before: Option<i64>,
    /// この時刻以降に始めた実行（UTC ms）。
    pub started_after: Option<i64>,
}

impl Selection {
    fn is_empty(&self) -> bool {
        self.runs.is_empty()
            && self.mode.is_none()
            && self.status.is_none()
            && self.started_before.is_none()
            && self.started_after.is_none()
    }

    fn matches(&self, r: &RunInfo) -> bool {
        (self.runs.is_empty() || self.runs.contains(&r.run_id))
            && self.mode.as_deref().is_none_or(|m| m == r.mode)
            && self.status.as_deref().is_none_or(|s| s == r.status)
            && self.started_before.is_none_or(|t| r.started_at < t)
            && self.started_after.is_none_or(|t| r.started_at >= t)
    }
}

/// 守る実行を消す明示。
#[derive(Debug, Clone, Copy, Default)]
pub struct DeleteOptions {
    /// デモ（paper）の実行も消す。
    pub include_paper: bool,
    /// `running` の実行も消す（別のプロセスで動いているデモ・バックテストは、これでも消さない）。
    pub include_running: bool,
}

/// 消さない実行と、その理由。
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    pub run: RunInfo,
    pub reason: String,
}

/// 削除の計画（または結果）。
#[derive(Debug, Clone, PartialEq)]
pub struct DeletePlan {
    /// 消す実行（子孫を含む、実行 ID 順）。
    pub delete: Vec<RunInfo>,
    /// 選んだが消さない実行。
    pub kept: Vec<Kept>,
    /// 消す実行の親のうち、消さずに残る親（一部の子だけを消す。親の結果は欠けて表示される）。
    pub partial_parents: Vec<i64>,
    /// テーブルごとの消す行数（消す実行の `runs` の行を除く）。
    pub rows_by_table: BTreeMap<String, u64>,
    /// 実際に消したか（`false` なら確認だけ）。
    pub applied: bool,
}

impl DeletePlan {
    pub fn rows(&self) -> u64 {
        self.rows_by_table.values().sum()
    }
    pub fn approx_bytes(&self) -> u64 {
        self.delete.iter().map(|r| r.approx_bytes).sum()
    }
}

/// 中断したバックテストを試すまでの猶予（ミリ秒）。登録してからロックを取るまでの実行を中断とみなさない。
const INTERRUPT_GRACE_MS: i64 = 60_000;

/// 中断したバックテスト（#57）の実行 ID: `running` のまま残り、実行のロックが取れるもの
/// （動かしていたプロセスが止まった）。始めてから 1 分以内の実行は含めない（登録からロックを取るまでの間）。
///
/// `db` は正規化したデータベースの場所。ロックのファイルがなければ（古い版で動かした実行など）ロックは
/// 取らずに中断とみなす。ロックのファイルを開けない実行は、判定できないので含めない。ロックを確かめた後に
/// 状態を読み直し、その間に終えた実行は含めない。
/// 試したロックはすぐに手放す。
pub fn interrupted_backtests(conn: &Connection, db: &Path, now: Timestamp) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT run_id FROM runs WHERE mode = 'backtest' AND status = 'running' AND started_at <= ?1
         ORDER BY run_id",
    )?;
    let ids: Vec<i64> = stmt
        .query_map([now.ms() - INTERRUPT_GRACE_MS], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut out = Vec::new();
    for id in ids {
        let path = run_lock_path(db, id);
        let _lock = if path.exists() {
            match try_lock_exclusive(&path) {
                Ok(Some(l)) => Some(l),
                // 動いている
                Ok(None) => continue,
                // ロックのファイルを開けない（ほかのアカウントのファイルなど）実行は、判定できないので含めない
                Err(e) => {
                    tracing::warn!(run_id = id, "実行のロックを確かめられません: {e}");
                    continue;
                }
            }
        } else {
            None
        };
        let still: Option<String> = conn
            .query_row("SELECT status FROM runs WHERE run_id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        if still.as_deref() == Some("running") {
            out.push(id);
        }
    }
    Ok(out)
}

/// 指定した実行の記録を消す（`apply` が `false` なら、消す対象を示すだけで何も変えない）。
///
/// - 確認だけ（`apply = false`）は読み取りのトランザクションで行い、書き込みを止めない。行数に加えて
///   大きさの目安も出す（全テーブルを読む）。
/// - 消す（`apply = true`）ときは、1 つのトランザクション（`BEGIN IMMEDIATE`）の中で、選び・確かめ・
///   消す。この間は書き込みを止めるので、全体の大きさの集計はせず、選んだ実行の行数だけを数える。
///   消した実行は `deleted_runs` に残し、その ID を使い回さない（`recorder::insert_run`）。
/// - `db_path` を渡すと、デモの実行と `running` の実行の実行のロック（`<DB>.run-<ID>.lock`）を試して、
///   別のプロセスで動いている（再開中を含む）デモとバックテスト（#57）を守る。消すときは、取ったロックを確定（COMMIT）または取り消し（ROLLBACK）の後まで
///   持つ。確認だけのときは、試したロックをすぐに手放す（確認の間に、デモの起動・再開を妨げない）。
pub fn delete_runs(
    conn: &Connection,
    db_path: Option<&Path>,
    sel: &Selection,
    opts: DeleteOptions,
    apply: bool,
) -> Result<DeletePlan> {
    if sel.is_empty() {
        return Err(Error::Invalid(
            "消す実行を指定してください（実行 ID、またはモード・状態・始めた時刻の条件）".into(),
        ));
    }
    // ロックはトランザクションより長く持つ（先に宣言し、後で手放す）
    let mut locks: Vec<(i64, FileLock)> = Vec::new();
    let behavior = if apply {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    // 手放すと（確定しなかったとき・確定に失敗したときも）取り消す
    let tx = Transaction::new_unchecked(conn, behavior)?;
    let mut plan = plan_inner(&tx, db_path, sel, opts, !apply, apply, &mut locks)?;
    if apply && !plan.delete.is_empty() {
        delete_inner(&tx, &plan)?;
        tx.commit()?;
        plan.applied = true;
        // 消した実行のロックのファイルは、持っている間に消す（実行 ID は使い回さないので、もう使わない）
        let deleted: BTreeSet<i64> = plan.delete.iter().map(|r| r.run_id).collect();
        for (id, l) in &locks {
            if deleted.contains(id) {
                let _ = std::fs::remove_file(l.path());
            }
        }
    } else {
        drop(tx);
    }
    drop(locks);
    Ok(plan)
}

fn plan_inner(
    conn: &Connection,
    db_path: Option<&Path>,
    sel: &Selection,
    opts: DeleteOptions,
    with_sizes: bool,
    hold_locks: bool,
    locks: &mut Vec<(i64, FileLock)>,
) -> Result<DeletePlan> {
    let runs = all_runs(conn, with_sizes)?;
    let by_id: HashMap<i64, &RunInfo> = runs.iter().map(|r| (r.run_id, r)).collect();
    for id in &sel.runs {
        if !by_id.contains_key(id) {
            return Err(Error::NotFound(format!("実行 {id}")));
        }
    }
    let children = children_map(&runs);
    let mut set = BTreeSet::new();
    for r in runs.iter().filter(|r| sel.matches(r)) {
        with_descendants(r.run_id, &children, &mut set);
    }

    // 守る実行と、その理由
    let mut protected: BTreeMap<i64, String> = BTreeMap::new();
    for id in &set {
        let r = by_id[id];
        let reason = if r.mode == "live" {
            Some("本番の実行（税務記録の元）は、このコマンドでは消しません".to_string())
        } else if r.mode == "paper" && !opts.include_paper {
            Some("デモの実行は --include-paper を付けたときだけ消します".to_string())
        } else if r.status == "running" && !opts.include_running {
            Some("running の実行は --include-running を付けたときだけ消します".to_string())
        } else {
            None
        };
        if let Some(reason) = reason {
            protected.insert(*id, reason);
            continue;
        }
        // デモと running のバックテスト（#57）は、別のプロセスで動いていない（実行のロックが取れる）ことを
        // 確かめる。消すときは消し終えるまで持つ。確認だけのときはすぐに手放す（確認の間に、デモの起動・
        // 再開を妨げないように）
        if (r.mode == "paper" || r.status == "running")
            && let Some(db) = db_path
        {
            match try_lock_exclusive(&run_lock_path(db, *id))? {
                Some(l) if hold_locks => locks.push((*id, l)),
                Some(_) => {}
                None => {
                    protected.insert(
                        *id,
                        if r.mode == "paper" {
                            "別のプロセスで動いているデモ（実行のロックが取れない）は消しません"
                                .into()
                        } else {
                            "別のプロセスで動いている実行（実行のロックが取れない）は消しません"
                                .into()
                        },
                    );
                }
            }
        }
    }
    // 守る実行の祖先も消さない（子を残して親だけを消せない）
    let mut kept_ancestors: BTreeMap<i64, i64> = BTreeMap::new();
    for id in protected.keys() {
        let mut p = by_id[id].parent_run_id;
        while let Some(x) = p {
            if set.contains(&x) && !protected.contains_key(&x) {
                kept_ancestors.entry(x).or_insert(*id);
            }
            p = by_id.get(&x).and_then(|r| r.parent_run_id);
        }
    }
    let mut kept: Vec<Kept> = protected
        .iter()
        .map(|(id, reason)| Kept {
            run: by_id[id].clone(),
            reason: reason.clone(),
        })
        .collect();
    for (id, child) in &kept_ancestors {
        kept.push(Kept {
            run: by_id[id].clone(),
            reason: format!("消さない子の実行（{child}）があるため、親の実行も消しません"),
        });
    }
    kept.sort_by_key(|k| k.run.run_id);

    let delete: Vec<RunInfo> = set
        .iter()
        .filter(|id| !protected.contains_key(id) && !kept_ancestors.contains_key(id))
        .map(|id| by_id[id].clone())
        .collect();
    let delete_ids: BTreeSet<i64> = delete.iter().map(|r| r.run_id).collect();
    let partial_parents: Vec<i64> = delete
        .iter()
        .filter_map(|r| r.parent_run_id)
        .filter(|p| !delete_ids.contains(p))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    // テーブルごとの消す行数
    fill_ids(conn, &delete_ids)?;
    let mut rows_by_table = BTreeMap::new();
    for t in RUN_TABLES {
        let n: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM {t} WHERE run_id IN (SELECT run_id FROM temp.prune_runs)"
            ),
            [],
            |r| r.get(0),
        )?;
        if n > 0 {
            rows_by_table.insert(t.to_string(), n as u64);
        }
    }
    Ok(DeletePlan {
        delete,
        kept,
        partial_parents,
        rows_by_table,
        applied: false,
    })
}

/// 消す実行 ID を一時テーブル `temp.prune_runs` に入れる。
fn fill_ids(conn: &Connection, ids: &BTreeSet<i64>) -> Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS prune_runs (run_id INTEGER PRIMARY KEY);
         DELETE FROM temp.prune_runs;",
    )?;
    let mut stmt = conn.prepare("INSERT INTO temp.prune_runs (run_id) VALUES (?1)")?;
    for id in ids {
        stmt.execute([id])?;
    }
    Ok(())
}

fn delete_inner(conn: &Connection, plan: &DeletePlan) -> Result<()> {
    // 消した実行を残す（ID を使い回さないように。recorder::insert_run）
    let now = chrono::Utc::now().timestamp_millis();
    conn.execute(
        "INSERT OR REPLACE INTO deleted_runs (run_id, mode, strategy, parent_run_id, status, started_at, deleted_at)
         SELECT run_id, mode, strategy, parent_run_id, status, started_at, ?1 FROM runs
         WHERE run_id IN (SELECT run_id FROM temp.prune_runs)",
        [now],
    )?;
    for t in RUN_TABLES {
        conn.execute(
            &format!("DELETE FROM {t} WHERE run_id IN (SELECT run_id FROM temp.prune_runs)"),
            [],
        )?;
    }
    // 親子を 1 つの文で消す（外部キーは文の終わりで確かめられる）
    let n = conn.execute(
        "DELETE FROM runs WHERE run_id IN (SELECT run_id FROM temp.prune_runs)",
        [],
    )?;
    if n != plan.delete.len() {
        return Err(Error::Invalid(format!(
            "消した実行の数（{n}）が計画（{}）と合いません",
            plan.delete.len()
        )));
    }
    conn.execute_batch("DROP TABLE temp.prune_runs")?;
    Ok(())
}

/// VACUUM の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumResult {
    pub before: DbSize,
    pub after: DbSize,
    /// WAL を本体に書き戻して切り詰められたか。`false` なら、ほかの接続が読み取り中などで
    /// WAL ファイルが残っている（VACUUM 自体は済んでいる）。
    pub wal_truncated: bool,
}

/// 空いたページを戻す（`VACUUM`）。呼び出し側で、データベースを使うほかのプロセスがいないこと
/// （データベースのロックを占有で取れたこと）を確かめてから呼ぶ。
pub fn vacuum(conn: &Connection) -> Result<VacuumResult> {
    let before = db_size(conn)?;
    conn.execute_batch("VACUUM")?;
    // WAL に残った分も本体に書き戻して、WAL ファイルを切り詰める。先頭の列が 1 なら、ほかの接続が
    // 使っていて書き戻し・切り詰めが終わっていない（WAL でなければ行は返らない）
    let busy: Option<i64> = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .optional()?;
    let after = db_size(conn)?;
    Ok(VacuumResult {
        before,
        after,
        wal_truncated: busy != Some(1),
    })
}

/// 大きさの表示（KB・MB・GB）。
pub fn human_bytes(b: u64) -> String {
    const K: f64 = 1024.0;
    let x = b as f64;
    if x >= K * K * K {
        format!("{:.2} GB", x / (K * K * K))
    } else if x >= K * K {
        format!("{:.1} MB", x / (K * K))
    } else if x >= K {
        format!("{:.0} KB", x / K)
    } else {
        format!("{b} B")
    }
}

/// 一覧の表。
pub fn list_table(conn: &Connection, filter: &ListFilter) -> Result<String> {
    // 一覧と大きさを同じ時点の値にする（読み取りのトランザクション。手放すと終わる）
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let rows = list_runs(&tx, filter)?;
    let size = db_size(&tx)?;
    drop(tx);
    let mut s = String::new();
    s.push_str(&format!(
        "データベースの大きさ: {}（うち空き {}。空きは db vacuum で戻せます）\n",
        human_bytes(size.total_bytes),
        human_bytes(size.free_bytes)
    ));
    if filter.all {
        s.push_str("すべての実行の一覧（行数・大きさは各実行自身の分。子孫の数だけ示す）\n");
    } else {
        s.push_str(match filter.parent {
            Some(_) => "子の実行の一覧（子孫の分を含めた行数・大きさ）\n",
            None => "親を持たない実行の一覧（子孫の分を含めた行数・大きさ。子の実行は --parent <ID> か --all で並べます）\n",
        });
    }
    s.push_str(
        "実行 | モード | 戦略 | 状態 | 親 | 子孫 | 始めた時刻 | 行数 | 大きさの目安 | メモ\n",
    );
    for r in &rows {
        s.push_str(&format!(
            "{} | {} | {} | {} | {} | {} | {} | {} | {} | {}\n",
            r.run.run_id,
            r.run.mode,
            r.run.strategy,
            r.run.status,
            r.run
                .parent_run_id
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".into()),
            r.descendants,
            Timestamp(r.run.started_at).to_jst_string(),
            // --all は各実行自身の分、それ以外は子孫を含めた分
            if filter.all { r.run.rows } else { r.total_rows },
            human_bytes(if filter.all {
                r.run.approx_bytes
            } else {
                r.total_bytes
            }),
            r.run.note.as_deref().unwrap_or("")
        ));
    }
    s.push_str(&format!("{} 件\n", rows.len()));
    s.push_str("※ 大きさはテーブルごとの大きさを行数で按分した目安です。消した後、容量は db vacuum（または runs delete --vacuum）で戻ります。\n");
    Ok(s)
}

/// 削除の計画（結果）の表示。
pub fn plan_text(p: &DeletePlan) -> String {
    let mut s = String::new();
    if p.delete.is_empty() {
        s.push_str("消す実行はありません。\n");
    } else {
        // 大きさの目安は確認のときだけ出す（消すときは書き込みを止める間に全体を数えない）
        let size = if p.applied {
            String::new()
        } else {
            format!("、大きさの目安 {}", human_bytes(p.approx_bytes()))
        };
        s.push_str(&format!(
            "{}実行 {} 件（記録 {} 行{size}）:\n",
            if p.applied { "消した" } else { "消す" },
            p.delete.len(),
            p.rows(),
        ));
        for r in &p.delete {
            s.push_str(&format!(
                "  {} | {} | {} | {} | 親 {} | {}\n",
                r.run_id,
                r.mode,
                r.strategy,
                r.status,
                r.parent_run_id
                    .map(|x| x.to_string())
                    .unwrap_or_else(|| "-".into()),
                Timestamp(r.started_at).to_jst_string()
            ));
        }
        s.push_str("  テーブルごとの行数: ");
        s.push_str(
            &p.rows_by_table
                .iter()
                .map(|(t, n)| format!("{t} {n}"))
                .collect::<Vec<_>>()
                .join("、"),
        );
        s.push('\n');
    }
    if !p.kept.is_empty() {
        s.push_str(&format!("消さない実行 {} 件:\n", p.kept.len()));
        for k in &p.kept {
            s.push_str(&format!(
                "  {} | {} | {} | {}: {}\n",
                k.run.run_id, k.run.mode, k.run.strategy, k.run.status, k.reason
            ));
        }
    }
    if !p.partial_parents.is_empty() {
        s.push_str(&format!(
            "※ 親の実行 {} の子の一部だけを消します。親の実行は残り、その結果（report など）は消した分が欠けて表示されます。\n",
            p.partial_parents
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    if !p.applied && !p.delete.is_empty() {
        s.push_str("確認だけで、何も消していません。消すには --yes を付けてください。\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `run_id` を持つテーブルはすべて RUN_TABLES に入っている（スキーマに足したテーブルの消し漏れを防ぐ）。
    #[test]
    fn run_tables_cover_every_table_with_run_id() {
        let db = crate::storage::Db::open_in_memory().unwrap();
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT m.name FROM sqlite_master AS m, pragma_table_info(m.name) AS c
                 WHERE m.type = 'table' AND c.name = 'run_id' AND m.name NOT IN ('runs', 'deleted_runs')",
            )
            .unwrap();
        let tables: BTreeSet<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let listed: BTreeSet<String> = RUN_TABLES.iter().map(|s| s.to_string()).collect();
        assert_eq!(tables, listed);
    }

    #[test]
    fn human_bytes_uses_units() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2 KB");
        assert_eq!(human_bytes(27 * 1024 * 1024), "27.0 MB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.00 GB");
    }
}
