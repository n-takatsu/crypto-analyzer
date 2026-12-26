//! 複数パターンの並行実行（#19）。
//!
//! 売買タイミングの違う複数の候補（戦略・パラメータ）を、同じ相場で同時に動かし、損益とリスクを並べて
//! 比べるための実行。比較は参考として見るだけで、**動いている候補の設定を自動で切り替えることはしない**
//! （採用する候補は、利用者が実行設定を書き換えて決める）。
//!
//! - 候補ごとに別の実行として記録し、親の実行（`strategy = 'set:candidates'`）に `parent_run_id` で結び付ける。
//! - デモでは、足と板の取得を全候補で共有する（候補を増やしても取引所への問い合わせを増やさない）。
//!   各候補は同じ板でそれぞれ約定を模擬する（候補どうしの約定は板に影響しない仮定）。
//! - 1 つの候補が失敗しても、ほかの候補は続ける。失敗した候補は `failed` として記録する。
//!   成功した候補が 1 つもなければ、親の実行も `failed` にする。
//! - デモでは、判断に必要な足が揃ったかを候補ごとに判定する。揃わない候補だけがその判断時刻を見送り
//!   （単独の実行と同じ扱い）、揃った候補は処理を進める（廃止に伴う売却などを他の候補の不足で遅らせない）。
//! - デモの中断の合図は、全候補の板を取得し終えるまでに受けた場合だけ、その判断時刻を全候補で処理せずに終える。
//!   板を取得し終えたら、全候補の処理を済ませてから終える（候補ごとに観測した判断時刻がずれないようにする）。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use serde_json::json;

use super::{
    PaperOptions, Progress, RunConfig, Runner, history_from, is_retryable, lock_backtest_run,
    run_backtest_with_progress, sleep_unless_stopped, validate,
};
use crate::catalog::Catalog;
use crate::domain::{Candle, Interval, TimeRange, Timestamp};
use crate::execution::paper::PaperExecutor;
use crate::market_data::CandleSource;
use crate::market_data::book::{BookSource, OrderBook};
use crate::recorder::{self, RunRecord};
use crate::storage::Db;
use crate::strategy::Strategy;
use crate::{Error, Result};

/// 複数パターンの比較の親に残すメモ（画面の一覧には出さない）。
pub const PARENT_NOTE: &str = "複数パターンの比較の親。各候補は parent_run_id で紐づく（比較は参考。設定は自動で切り替えない）";

/// 比べる候補の 1 つ。
pub struct Candidate {
    /// 候補の名前（設定ファイルの名前など）。各実行の `note` に記録する。
    pub label: String,
    pub strategy: Box<dyn Strategy>,
    pub cfg: RunConfig,
}

/// 候補ごとの結果。
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateResult {
    pub label: String,
    /// 実行を登録できなければ `None`（準備の段階で失敗した場合）。
    pub run_id: Option<i64>,
    pub status: String,
    pub ticks: usize,
    /// この候補が、判断に必要な足が揃わず見送った判断時刻の数（デモのみ）。
    pub skipped: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetResult {
    pub parent_run_id: i64,
    pub candidates: Vec<CandidateResult>,
    /// どの候補も足が揃わず、全候補で見送った判断時刻の数（デモのみ）。
    pub skipped: usize,
}

impl SetResult {
    /// すべての候補が失敗したか（成功した候補が 1 つもない）。
    pub fn all_failed(&self) -> bool {
        self.candidates.iter().all(|c| c.error.is_some())
    }
}

/// 候補どうしを比べられるように、条件をそろえているか確かめる。
fn validate_candidates(candidates: &[Candidate]) -> Result<()> {
    let Some(first) = candidates.first() else {
        return Err(Error::Invalid("比べる候補がありません".into()));
    };
    let mut labels = std::collections::HashSet::new();
    for c in candidates {
        validate(&c.cfg)?;
        // 名前は表示・表・CSV に出すので、空や制御文字・表の区切り（|）を含む名前は認めない
        if c.label.trim().is_empty() || c.label.chars().any(|ch| ch.is_control() || ch == '|') {
            return Err(Error::Invalid(format!(
                "候補の名前に使えない文字が含まれています（空・制御文字・| は使えません）: {:?}",
                c.label
            )));
        }
        if !labels.insert(c.label.as_str()) {
            return Err(Error::Invalid(format!(
                "候補の名前が重複しています: {}",
                c.label
            )));
        }
        if c.cfg.split_role.is_some() || c.cfg.parent_run_id.is_some() {
            return Err(Error::Invalid(
                "複数パターンの比較では探索用・確認用の区別やパラメータ総当たりは使えません".into(),
            ));
        }
        // 違う項目を、両方の値とともに示す（どこを直せばよいか分かるように）
        let (a, b) = (&c.cfg, &first.cfg);
        let mut diffs = Vec::new();
        if a.exchange != b.exchange {
            diffs.push(format!("取引所 {} と {}", a.exchange, b.exchange));
        }
        if a.interval != b.interval {
            diffs.push(format!(
                "足の間隔 {} と {}",
                a.interval.as_str(),
                b.interval.as_str()
            ));
        }
        if a.range != b.range {
            let period =
                |r: &TimeRange| format!("{}〜{}", r.from.to_jst_string(), r.to.to_jst_string());
            diffs.push(format!("期間 {} と {}", period(&a.range), period(&b.range)));
        }
        if a.initial_jpy != b.initial_jpy {
            diffs.push(format!("元手 {} 円と {} 円", a.initial_jpy, b.initial_jpy));
        }
        if !diffs.is_empty() {
            return Err(Error::Invalid(format!(
                "候補 {} と候補 {} の条件が違います: {}（比べる候補は、取引所・足の間隔・期間・元手をそろえてください）",
                c.label,
                first.label,
                diffs.join("、")
            )));
        }
        // 入金の流れ（積立の期間と予算）もそろえる。入金のある候補とない候補は混ぜない（#22）
        let flow = |x: &Candidate| {
            x.strategy
                .deposit_plan()
                .map(|p| (p.period, p.amount, p.first_period))
        };
        if flow(c) != flow(first) {
            return Err(Error::Invalid(format!(
                "候補 {} の入金の流れ（積立の期間・予算）が、候補 {} と違います（比べる候補はそろえてください）",
                c.label, first.label
            )));
        }
    }
    Ok(())
}

/// 親の実行を登録する。
fn insert_parent(db: &Db, catalog: &Catalog, candidates: &[Candidate], mode: &str) -> Result<i64> {
    let first = &candidates[0].cfg;
    let list: Vec<serde_json::Value> = candidates
        .iter()
        .map(|c| {
            json!({
                "label": c.label,
                "strategy": c.strategy.name(),
                "params": c.strategy.params(),
            })
        })
        .collect();
    recorder::insert_run(
        db.conn(),
        &RunRecord {
            mode,
            exchange: &first.exchange,
            watchlist_id: catalog.watchlist_id(&first.watchlist),
            strategy: "set:candidates",
            params_json: json!({ "candidates": list }).to_string(),
            fee_mode: match first.fee {
                super::FeeMode::Historical { .. } => "historical",
                super::FeeMode::Fixed { .. } => "fixed",
            },
            fee_exchange: None,
            fee_override_json: None,
            exec_model_json: first.exec_model.to_json().to_string(),
            sweep_json: None,
            yield_json: None,
            event_rule_json: None,
            anomaly_rule_json: None,
            market_events_digest: None,
            tax_json: None,
            scenario_json: None,
            deposits_json: None,
            conditions_digest: None,
            initial_jpy: first.initial_jpy,
            code_version: first.code_version.as_deref(),
            data_from: first.range.from,
            data_to: first.range.to,
            interval: first.interval.as_str(),
            split_role: None,
            parent_run_id: None,
            note: Some(PARENT_NOTE),
        },
    )
}

/// 候補の実行設定（親に結び付け、候補の名前を `note` に残す）。
fn child_cfg(c: &Candidate, parent: i64) -> RunConfig {
    let mut cfg = c.cfg.clone();
    cfg.parent_run_id = Some(parent);
    cfg.note = Some(match &c.cfg.note {
        Some(n) => format!("候補 {}: {n}", c.label),
        None => format!("候補 {}", c.label),
    });
    cfg
}

/// 同じ候補をバックテストで並べて実行する。
pub fn run_backtest_set(
    db: &Db,
    catalog: &Catalog,
    candidates: &mut [Candidate],
) -> Result<SetResult> {
    run_backtest_set_with_progress(db, catalog, candidates, None)
}

/// 同じ候補をバックテストで並べて実行し、進み具合を `progress` に知らせる（操作画面、#57）。
/// 親の実行（親の ID・終えた候補の数・候補の数）と、各候補の実行（判断時刻の数）の両方を知らせる。
pub fn run_backtest_set_with_progress(
    db: &Db,
    catalog: &Catalog,
    candidates: &mut [Candidate],
    progress: Option<Progress<'_>>,
) -> Result<SetResult> {
    validate_candidates(candidates)?;
    let parent = insert_parent(db, catalog, candidates, "backtest")?;
    // 親も、候補を動かし終えるまで実行のロックを持つ（中断した実行と見分ける、#57）
    let _lock = lock_backtest_run(db.conn(), parent)?;
    let n = candidates.len();
    if let Some(p) = progress {
        p(parent, 0, n);
    }
    let mut results = Vec::with_capacity(n);
    for (i, c) in candidates.iter_mut().enumerate() {
        let cfg = child_cfg(c, parent);
        let r = match run_backtest_with_progress(db, catalog, c.strategy.as_mut(), &cfg, progress) {
            Ok(r) => CandidateResult {
                label: c.label.clone(),
                run_id: Some(r.run_id),
                status: r.status.to_string(),
                ticks: r.ticks,
                skipped: 0,
                error: None,
            },
            // 1 つの候補の失敗で、ほかの候補を止めない
            Err(e) => CandidateResult {
                label: c.label.clone(),
                run_id: None,
                status: "failed".into(),
                ticks: 0,
                skipped: 0,
                error: Some(e.to_string()),
            },
        };
        results.push(r);
        if let Some(p) = progress {
            p(parent, i + 1, n);
        }
    }
    // 成功した候補が 1 つもなければ、比較は成り立たないので親も failed にする
    let status = if results.iter().any(|r| r.error.is_none()) {
        "finished"
    } else {
        "failed"
    };
    recorder::finish_run(db.conn(), parent, status)?;
    Ok(SetResult {
        parent_run_id: parent,
        candidates: results,
        skipped: 0,
    })
}

/// 取得済みの足の鍵（ペア・間隔・範囲の終わり）。
type CandleKey = (String, Interval, Timestamp);

/// 判断時刻ごとの足の取得を、全候補で共有する取得元。
///
/// 同じペア・間隔・終わりの時刻の要求には、すでに取得した足（要求された範囲を含むもの）から返す。
/// 判断時刻ごとに `clear` して取り直す。
pub struct SharedCandles<'s> {
    inner: &'s dyn CandleSource,
    cache: RefCell<HashMap<CandleKey, (Timestamp, Vec<Candle>)>>,
}

impl<'s> SharedCandles<'s> {
    pub fn new(inner: &'s dyn CandleSource) -> Self {
        SharedCandles {
            inner,
            cache: RefCell::new(HashMap::new()),
        }
    }

    pub fn clear(&self) {
        self.cache.borrow_mut().clear();
    }
}

impl CandleSource for SharedCandles<'_> {
    fn exchange(&self) -> &str {
        self.inner.exchange()
    }

    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
        let key = (pair.to_string(), interval, range.to);
        if let Some((from, candles)) = self.cache.borrow().get(&key)
            && *from <= range.from
        {
            return Ok(candles
                .iter()
                .filter(|c| range.contains(c.open_time))
                .cloned()
                .collect());
        }
        let candles = self.inner.fetch(pair, interval, range)?;
        self.cache
            .borrow_mut()
            .insert(key, (range.from, candles.clone()));
        Ok(candles)
    }
}

/// 判断時刻ごとの板の取得を、全候補で共有する取得元。判断時刻ごとに `clear` して取り直す。
pub struct SharedBooks {
    inner: Box<dyn BookSource>,
    cache: RefCell<HashMap<String, std::result::Result<OrderBook, String>>>,
}

impl SharedBooks {
    pub fn new(inner: Box<dyn BookSource>) -> Rc<Self> {
        Rc::new(SharedBooks {
            inner,
            cache: RefCell::new(HashMap::new()),
        })
    }

    pub fn clear(&self) {
        self.cache.borrow_mut().clear();
    }
}

/// 候補ごとの `PaperExecutor` に渡す、共有の板の取得元への参照。
struct SharedBookHandle(Rc<SharedBooks>);

impl BookSource for SharedBookHandle {
    fn exchange(&self) -> &str {
        self.0.inner.exchange()
    }

    fn order_book(&self, pair: &str) -> Result<OrderBook> {
        if let Some(r) = self.0.cache.borrow().get(pair) {
            return r.clone().map_err(Error::Fetch);
        }
        let r = self.0.inner.order_book(pair).map_err(|e| e.to_string());
        self.0
            .cache
            .borrow_mut()
            .insert(pair.to_string(), r.clone());
        r.map_err(Error::Fetch)
    }
}

/// 複数の候補を、1 つのデモ（paper モード）で同時に動かす。
///
/// 時刻源は 1 つで、判断時刻ごとに足を（全候補で共有して）取り直し、そろったら各候補の判断を
/// 順に処理する。足がそろわなければ、その判断時刻は全候補で見送る。
/// `db_path` を渡すと、親と開始した各候補の実行の実行のロック（`<DB>.run-<ID>.lock`）を取り、
/// 終わるまで持つ（動いている間に `runs delete` などで消されないように、#32）。
pub fn run_paper_set(
    db: &Db,
    catalog: &Catalog,
    candidates: &mut [Candidate],
    mut opts: PaperOptions<'_>,
    db_path: Option<&std::path::Path>,
) -> Result<SetResult> {
    validate_candidates(candidates)?;
    for c in candidates.iter() {
        super::reject_scenario_in_paper(&c.cfg)?;
    }
    let first = &candidates[0].cfg;
    for (what, ex) in [
        ("ローソク足", opts.candles.exchange()),
        ("板", opts.books.exchange()),
    ] {
        if ex != first.exchange {
            return Err(Error::Invalid(format!(
                "{what}の取得元の取引所 {ex} が実行設定の取引所 {} と一致しません",
                first.exchange
            )));
        }
    }
    if opts.max_ticks == Some(0) {
        return Err(Error::Invalid(
            "判断時刻の上限（max_ticks）は 1 以上にしてください".into(),
        ));
    }
    if opts.snapshot_levels == 0 {
        return Err(Error::Invalid(
            "記録する板の段数（snapshot_levels）は 1 以上にしてください".into(),
        ));
    }
    let range_to = first.range.to;
    let parent = insert_parent(db, catalog, candidates, "paper")?;
    // 実行のロック（親と、開始した候補）。この関数の終わりまで持つ
    let mut run_locks = Vec::new();
    if let Some(p) = db_path {
        match crate::daemon::lock_new_run(db.conn(), p, parent) {
            Ok(l) => run_locks.push(l),
            Err(e) => {
                recorder::finish_run(db.conn(), parent, "failed")?;
                return Err(e);
            }
        }
    }
    let cfgs: Vec<RunConfig> = candidates.iter().map(|c| child_cfg(c, parent)).collect();
    let labels: Vec<String> = candidates.iter().map(|c| c.label.clone()).collect();

    let shared_candles = SharedCandles::new(opts.candles);
    let books = std::mem::replace(&mut opts.books, Box::new(super::NoBooks));
    let shared_books = SharedBooks::new(books);

    let mut results: Vec<CandidateResult> = labels
        .iter()
        .map(|l| CandidateResult {
            label: l.clone(),
            run_id: None,
            status: "failed".into(),
            ticks: 0,
            skipped: 0,
            error: None,
        })
        .collect();

    // 準備（DB から足を読む）。準備で失敗した候補は実行を登録せず、ほかの候補で続ける
    let mut runners: Vec<(usize, Runner<'_>)> = Vec::new();
    for (i, (c, cfg)) in candidates.iter_mut().zip(cfgs.iter()).enumerate() {
        match Runner::prepare(db.conn(), catalog, c.strategy.as_mut(), cfg, false) {
            Ok(mut r) => {
                let mut ex = PaperExecutor::new(Box::new(SharedBookHandle(shared_books.clone())));
                ex.snapshot_levels = opts.snapshot_levels;
                r.executor = Box::new(ex);
                runners.push((i, r));
            }
            Err(e) => results[i].error = Some(e.to_string()),
        }
    }
    if runners.is_empty() {
        recorder::finish_run(db.conn(), parent, "failed")?;
        return Err(Error::Invalid("準備できた候補がありません".into()));
    }
    // 必要な足が最も多い候補が先に取得する（後の候補は取得済みの足から読む）
    let now = Timestamp(chrono::Utc::now().timestamp_millis());
    runners.sort_by_key(|(_, r)| {
        history_from(r.cfg, r.catalog, r.strategy.warmup_bars(), now, now, 2)
    });

    // 時刻源（最初の候補の起動時の取得から決める）
    let candles_ref: &dyn CandleSource = &shared_candles;
    let mut lead_opts = PaperOptions {
        candles: candles_ref,
        books: Box::new(super::NoBooks),
        clock: opts.clock.take(),
        stop: opts.stop.clone(),
        settle: opts.settle,
        retries: opts.retries,
        retry_wait: opts.retry_wait,
        max_ticks: opts.max_ticks,
        snapshot_levels: opts.snapshot_levels,
        on_started: None,
    };
    let mut clock = match runners[0].1.make_clock(&mut lead_opts) {
        Ok(c) => c,
        Err(e) => {
            recorder::finish_run(db.conn(), parent, "failed")?;
            return Err(e);
        }
    };
    // 実行を登録する。登録できなかった候補は、実行を残さずに外す
    let mut active: Vec<bool> = vec![true; runners.len()];
    for (k, (i, r)) in runners.iter_mut().enumerate() {
        let started = r.start(true).and_then(|()| match db_path {
            Some(p) => match crate::daemon::lock_new_run(db.conn(), p, r.run_id) {
                Ok(l) => {
                    run_locks.push(l);
                    Ok(())
                }
                Err(e) => {
                    // 登録した実行は、動かさないので failed にして残す
                    recorder::finish_run(db.conn(), r.run_id, "failed")?;
                    Err(e)
                }
            },
            None => Ok(()),
        });
        match started {
            Ok(()) => results[*i].run_id = Some(r.run_id),
            Err(e) => {
                results[*i].error = Some(e.to_string());
                active[k] = false;
            }
        }
    }
    if !active.iter().any(|a| *a) {
        recorder::finish_run(db.conn(), parent, "failed")?;
        return Err(Error::Invalid("実行を登録できた候補がありません".into()));
    }

    let stop = opts.stop.clone();
    let (mut ticks, mut skipped) = (0usize, 0usize);
    let mut deposit_origin: Option<Timestamp> = None;
    'ticks: while let Some(t) = clock.next_tick() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if t > range_to {
            tracing::info!(
                "{} は設定の期間（{} まで）より後のため、ここで終えます",
                t.to_jst_string(),
                range_to.to_jst_string()
            );
            break;
        }
        shared_books.clear();
        // 足を取り直し、全候補の判断に必要な足がそろうまで再試行する（再試行は全候補で 1 回ずつ）。
        // 最後までそろわなければ、そろった候補だけで進める
        let mut stopped_waiting = false;
        for attempt in 0..=opts.retries {
            if attempt > 0 && !sleep_unless_stopped(opts.retry_wait, &stop) {
                stopped_waiting = true;
                break;
            }
            if stop.load(Ordering::SeqCst) {
                stopped_waiting = true;
                break;
            }
            shared_candles.clear();
            let mut retry = false;
            for (k, (i, r)) in runners.iter_mut().enumerate() {
                if !active[k] {
                    continue;
                }
                match r.refresh(&shared_candles, t) {
                    Ok(()) => {}
                    Err(e) if is_retryable(&e) => {
                        tracing::warn!(
                            "{} の足の取得に失敗しました（{e}）。再試行します",
                            t.to_jst_string()
                        );
                        // 残りの候補の取得はこの回のうちに試す（取得できた足は共有され、次の回にも使える）
                        retry = true;
                    }
                    Err(e) => {
                        let e = r.fail(t, e);
                        results[*i].error = Some(e.to_string());
                        active[k] = false;
                    }
                }
            }
            if !active.iter().any(|a| *a) {
                break 'ticks;
            }
            if !retry
                && runners
                    .iter()
                    .zip(&active)
                    .filter(|(_, a)| **a)
                    .all(|((_, r), _)| r.data_ready(t))
            {
                break;
            }
        }
        // 中断の合図で待つのをやめた回は、見送りに数えず中断に進む
        if stopped_waiting {
            break;
        }
        // 足がそろった候補だけが、この判断時刻を処理する（そろわない候補は単独の実行と同じく見送る）
        let mut ready = Vec::new();
        for (k, (i, r)) in runners.iter().enumerate() {
            if !active[k] {
                continue;
            }
            if r.data_ready(t) {
                ready.push(k);
            } else {
                results[*i].skipped += 1;
                tracing::warn!(
                    "{} の足が揃わないため、候補 {} はこの判断時刻を見送ります",
                    t.to_jst_string(),
                    results[*i].label
                );
            }
        }
        if ready.is_empty() {
            skipped += 1;
            continue;
        }
        // 積立の入金の起点は、全候補で最初に処理する判断時刻にそろえる（判断に必要な足の本数が違い、
        // 最初に処理できる時刻が候補ごとにずれても、入金の時期と合計を同じにする）
        if deposit_origin.is_none() {
            deposit_origin = Some(t);
            for (_, r) in runners.iter_mut() {
                r.deposit_origin = Some(t);
            }
        }
        // 先に全候補の板を取得する（板は共有するので、取引所への問い合わせは増えない）。
        // ここまでに中断の合図があれば、この判断時刻はどの候補も処理せずに終える
        for &k in &ready {
            if !runners[k].1.prefetch_books(t, &stop) {
                break 'ticks;
            }
        }
        for &k in &ready {
            let (i, r) = &mut runners[k];
            match r.commit_tick(t) {
                Ok(()) => results[*i].ticks += 1,
                // 1 つの候補の失敗で、ほかの候補を止めない
                Err(e) => {
                    let e = r.fail(t, e);
                    tracing::warn!("候補 {} が失敗しました（{e}）", results[*i].label);
                    results[*i].error = Some(e.to_string());
                    active[k] = false;
                }
            }
        }
        if !active.iter().any(|a| *a) {
            break;
        }
        ticks += 1;
        if opts.max_ticks.is_some_and(|m| ticks >= m) {
            break;
        }
    }
    let status = if stop.load(Ordering::SeqCst) {
        "aborted"
    } else {
        "finished"
    };
    // 1 つの更新が失敗しても、残りの候補と親の状態は更新する（最初のエラーを返す）
    let mut first_err: Option<Error> = None;
    for (k, (i, r)) in runners.iter().enumerate() {
        if active[k] {
            match recorder::finish_run(db.conn(), r.run_id, status) {
                Ok(()) => results[*i].status = status.to_string(),
                Err(e) => {
                    results[*i].error = Some(e.to_string());
                    first_err.get_or_insert(e);
                }
            }
        } else if results[*i].run_id.is_some() {
            // 途中で失敗した候補は、失敗の時点で failed を書けなかった場合に備えてもう一度書く
            // （running のまま残っているものだけ）。書けなければ親も failed にする
            if let Err(e) = recorder::fail_if_running(db.conn(), r.run_id) {
                first_err.get_or_insert(e);
            }
        }
    }
    // 動き続けた候補が 1 つもない（全候補が失敗した）か、候補の状態を更新できなかったなら、
    // 親も failed にする（親だけが終わった状態に見えないようにする）
    let parent_status = if active.iter().any(|a| *a) && first_err.is_none() {
        status
    } else {
        "failed"
    };
    if let Err(e) = recorder::finish_run(db.conn(), parent, parent_status) {
        first_err.get_or_insert(e);
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(SetResult {
        parent_run_id: parent,
        candidates: results,
        skipped,
    })
}
