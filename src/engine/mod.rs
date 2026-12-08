//! 実行ループ（docs/architecture.md §6）。
//!
//! 1 tick の経路は 1 つで、優先順位は「強制売却 → 見送りルール → 通常の判断」。
//! 判断は足の確定時、約定は次の足の始値を基準にする（未来データの遮断、§8.1）。

pub mod clock;
pub mod config;
pub mod grid;
pub mod rules;
pub mod set;
pub mod walk_forward;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use rust_decimal::Decimal;
use serde_json::json;

use crate::catalog::{Catalog, EarlyExit, FeeRate, ListingStatus, YieldKind, YieldProgram};
use crate::domain::time::DAY_MS;
use crate::domain::{
    Asset, Candle, ExecOutcome, Fill, Liquidity, OrderRequest, OrderSize, Side, TimeRange,
    Timestamp, fmt_dec,
};
use crate::execution::backtest::BacktestExecutor;
use crate::execution::paper::PaperExecutor;
use crate::execution::planner::{PlanStep, plan};
use crate::execution::{ExecContext, Executor, PriceModel};
use crate::market_data::CandleSource;
use crate::market_data::book::BookSource;
use crate::portfolio::{LotPurpose, Portfolio, YieldLot};
use crate::recorder::{
    self, CostRefs, DecisionRecord, EquityRecord, PhaseEventRecord, RunRecord, YieldEventRecord,
};
use crate::storage::{
    Db,
    candles::{load_candles, load_candles_before, store_refreshed_candles},
};
use crate::strategy::accumulate::DepositPlan;
use crate::strategy::phased::{DepositsAfter, PostponeMode, SwitchRule};
use crate::strategy::{CostView, HoldingView, MarketView, Strategy, Target};
use crate::{Error, Result};

pub use clock::{Clock, HistoricalClock, RealtimeClock};
pub use config::{
    AnomalyRule, EventRule, EventRuleMode, ExchangeHaircut, ExecModel, FeeMode, OnExit, RunConfig,
    ScenarioConfig, ScheduledDeposit, SweepConfig, TaxConfig, YieldConfig,
};

const BTC: &str = "BTC";

/// 暗号資産の数量を 8 桁で切り捨てる。
/// 入金をやめる切替の知らせ（#23）。起動時（`main`）と、デモで予定日が近づいたときに出す。
pub fn deposit_stop_notice(to_index: usize, strategy: &str, from: Timestamp) -> String {
    format!(
        "お知らせ: 段階 {}（{strategy}）への切替の予定日は {} です。切替の後は入金をやめます（deposits = \"stop\"）。入金を続ける場合は、[[phases]] に deposits = \"continue\" を書いてください（デモの途中で変えるには、止めて設定を直してから起動し直します。新しい実行になります）",
        to_index + 1,
        from.to_jst_string()
    )
}

/// 保有の含み損の比率（含み損 ÷ 取得価額）。含み益や保有なしなら 0（#23）。
fn unrealized_loss_ratio(cost: Decimal, value: Decimal) -> Decimal {
    if cost <= Decimal::ZERO || value >= cost {
        Decimal::ZERO
    } else {
        (cost - value) / cost
    }
}

fn floor8(d: Decimal) -> Decimal {
    d.round_dp_with_strategy(8, rust_decimal::RoundingStrategy::ToZero)
}

/// 実行結果。
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub run_id: i64,
    /// 処理した判断時刻の数。
    pub ticks: usize,
    /// 判断に使う足が揃わず見送った判断時刻の数（デモのみ）。
    pub skipped: usize,
    /// 実行の最終状態（`finished` または `aborted`）。
    pub status: &'static str,
    /// 再開した実行で、中断していた間に処理しなかった判断時刻の数（後から埋めない、#17）。
    pub missed: usize,
}

/// 中断したデモの実行の再開（#17）。
#[derive(Debug, Clone, Copy)]
pub struct ResumeOptions {
    pub run_id: i64,
    /// `running` のまま残った実行（停電・強制終了など）も再開する。二重に動かしていないことは利用者が確かめる。
    pub force_running: bool,
}

/// 実行の状態の写し（`run_checkpoints.state_json`、#17）。
#[derive(serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    ts: Timestamp,
    portfolio: Portfolio,
    benches: Vec<BenchCheckpoint>,
    /// 入金の予定が有効か（積立で、切替で入金をやめていない）。
    deposit_active: bool,
    deposited_through: Option<i64>,
    deposited_jpy: Decimal,
    /// 日付と額を指定した入金（#109）のうち、入金した数（前から順）。#109 より前の写しにはないので 0。
    #[serde(default)]
    scheduled_done: usize,
    phase: PhaseState,
    strategy: serde_json::Value,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BenchCheckpoint {
    name: String,
    pending: Vec<(Asset, Decimal)>,
    resolve: Option<(String, Decimal)>,
    portfolio: Portfolio,
}

/// デモ執行（paper モード）の設定（docs/architecture.md §6）。
pub struct PaperOptions<'a> {
    /// ローソク足の取得元（公開 API）。判断時刻ごとに直近の足を取り直す。
    pub candles: &'a dyn CandleSource,
    /// 板情報の取得元（公開 API）。約定価格の根拠に使う。
    pub books: Box<dyn BookSource>,
    /// 時刻源。`None` なら、取得済みの最新の足から `RealtimeClock` を作る。
    pub clock: Option<Box<dyn Clock + 'a>>,
    /// 中断の合図（Ctrl+C など）。立つと、その時点で実行を `aborted` にして終える。
    pub stop: Arc<AtomicBool>,
    /// 足の確定時刻から、取得を始めるまでに待つ時間（`RealtimeClock` を作る場合）。
    pub settle: Duration,
    /// 判断に使う足が揃わないときの再試行回数と間隔。
    pub retries: u32,
    pub retry_wait: Duration,
    /// 処理する判断時刻の上限（見送りは数えない）。
    pub max_ticks: Option<usize>,
    /// `book_snapshots` に保存する板の段数。
    pub snapshot_levels: usize,
    /// 実行を登録した（再開では running に戻した）直後、最初の判断時刻の前に呼ぶ（#31）。
    /// 実行のロックを取り、状態ファイルに実行 ID を書くのに使う。エラーなら実行を failed にして止める。
    pub on_started: Option<Box<dyn FnMut(i64) -> Result<()> + 'a>>,
}

struct Series {
    pair: String,
    candles: Vec<Candle>,
    /// 各足の確定時刻（`candles` と同じ順）。
    close_times: Vec<Timestamp>,
}

impl Series {
    /// 時刻 t までに確定した足の本数。
    fn visible(&self, t: Timestamp) -> usize {
        self.close_times.partition_point(|c| *c <= t)
    }

    /// 時刻 t に始まる足の始値（約定の基準）。
    fn open_at(&self, t: Timestamp) -> Option<Decimal> {
        self.candles
            .binary_search_by_key(&t, |c| c.open_time)
            .ok()
            .map(|i| self.candles[i].open)
    }
}

/// 比較基準の種類。
#[derive(Debug, Clone, PartialEq)]
enum BenchKind {
    /// `hold:<銘柄>`: 元手（と入金）でその銘柄を買って持ち続ける。
    Hold(Asset),
    /// `equal_weight:<銘柄リスト>`: 元手（と入金）を銘柄リストの銘柄に均等に配分する。
    EqualWeight(String),
    /// `cash`: JPY のまま持つ。
    Cash,
    /// `dca:first_day`（#22）: 入金のたびに、積立と同じ銘柄・配分ですぐ買う（期間の最初の判断時刻に買う単純な積立）。
    Dca(Vec<(Asset, Decimal)>),
    /// `lump:<銘柄>`（#22）: 元手と期間中の入金の合計を、最初の判断時刻にまとめてその銘柄で買う。
    Lump(Asset),
}

struct BenchState {
    name: String,
    kind: BenchKind,
    /// 買う予定の銘柄と金額（未購入のもの）。
    pending: Vec<(Asset, Decimal)>,
    /// 銘柄リストの銘柄に均等に配分する予定の金額。銘柄はその判断時刻の銘柄リストで決める。
    resolve: Option<(String, Decimal)>,
    portfolio: Portfolio,
}

impl BenchState {
    /// 入金を受け取り、種類に応じて買う予定に加える（一括購入は最初に入金の合計を持つので受け取らない）。
    fn deposit(&mut self, amount: Decimal) {
        match &self.kind {
            BenchKind::Lump(_) => return,
            BenchKind::Hold(a) => self.pending.push((a.clone(), amount)),
            BenchKind::EqualWeight(w) => {
                let prev = self.resolve.take().map(|(_, v)| v).unwrap_or_default();
                self.resolve = Some((w.clone(), prev + amount));
            }
            BenchKind::Dca(targets) => {
                for (a, w) in targets {
                    self.pending.push((a.clone(), amount * *w));
                }
            }
            BenchKind::Cash => {}
        }
        self.portfolio.jpy += amount;
    }
}

/// バックテストの進み具合を受け取る関数（#57）。引数は、実行 ID・処理した判断時刻の数・判断時刻の数。
/// 複数パターンの比較の親では、親の実行 ID・終えた候補の数・候補の数。
pub type Progress<'p> = &'p (dyn Fn(i64, usize, usize) + 'p);

/// バックテストの実行のロック（`<DB>.run-<ID>.lock`、#57）。手放すときにロックのファイルも消す。
///
/// バックテストは再開しないので、終えた実行のロックのファイルは残さない（総当たりでは数が多くなるため）。
/// 実行の状態を `running` 以外にしてから手放すので、消した後にロックを取ったプロセスは、状態を読み直せば
/// 終わったと分かる（[`crate::storage::runs::interrupted_backtests`]）。
pub struct BacktestLock(Option<crate::daemon::FileLock>);

impl Drop for BacktestLock {
    fn drop(&mut self) {
        if let Some(l) = self.0.take() {
            let _ = std::fs::remove_file(l.path());
        }
    }
}

/// 登録したばかりのバックテストの実行のロックを取る（#57）。
///
/// 動いている実行と、プロセスが止まって `running` のまま残った実行（中断）を見分けるのに使う。
/// データベースがファイルでなければ（メモリー上のデータベース）取らない。取れなければ（`runs delete` と
/// 重なって消された場合など）実行を failed にしてエラーにする。
pub fn lock_backtest_run(conn: &Connection, run_id: i64) -> Result<BacktestLock> {
    let Some(path) = conn.path().filter(|p| !p.is_empty()) else {
        return Ok(BacktestLock(None));
    };
    match crate::daemon::lock_new_run(conn, std::path::Path::new(path), run_id) {
        Ok(l) => Ok(BacktestLock(Some(l))),
        Err(e) => {
            let _ = recorder::fail_run(conn, run_id, &e.to_string());
            Err(e)
        }
    }
}

/// バックテストを 1 回実行し、結果を DB に記録する。
pub fn run_backtest(
    db: &Db,
    catalog: &Catalog,
    strategy: &mut dyn Strategy,
    cfg: &RunConfig,
) -> Result<RunResult> {
    run_backtest_with_progress(db, catalog, strategy, cfg, None)
}

/// バックテストを 1 回実行し、判断時刻を処理するたびに `progress` に知らせる（操作画面、#57）。
pub fn run_backtest_with_progress(
    db: &Db,
    catalog: &Catalog,
    strategy: &mut dyn Strategy,
    cfg: &RunConfig,
    progress: Option<Progress<'_>>,
) -> Result<RunResult> {
    validate(cfg)?;
    let mut runner = Runner::prepare(db.conn(), catalog, strategy, cfg, true)?;
    runner.progress = progress;
    runner.run(None)
}

/// デモ執行（paper モード）で実行し、結果を DB に記録する。
///
/// バックテストと同じ実行ループで、時刻源・執行・データの取り直しだけを差し替える。
/// 約定は公開 API の板で模擬し（`PaperExecutor`）、約定の瞬間の板を `book_snapshots` に記録する。
/// 比較基準は仮想の保有なので、最新の終値に約定モデルを当てて評価する。
/// 中断したデモの実行を、同じ実行 ID のまま続ける（#17）。状態は判断時刻ごとに保存した写しから戻す。
/// 中断していた間の判断時刻は後から埋めない（`RunResult::missed` に数を返す）。
pub fn resume_paper(
    db: &Db,
    catalog: &Catalog,
    strategy: &mut dyn Strategy,
    cfg: &RunConfig,
    opts: PaperOptions<'_>,
    resume: ResumeOptions,
) -> Result<RunResult> {
    paper_inner(db, catalog, strategy, cfg, opts, Some(resume))
}

pub fn run_paper(
    db: &Db,
    catalog: &Catalog,
    strategy: &mut dyn Strategy,
    cfg: &RunConfig,
    opts: PaperOptions<'_>,
) -> Result<RunResult> {
    paper_inner(db, catalog, strategy, cfg, opts, None)
}

fn paper_inner(
    db: &Db,
    catalog: &Catalog,
    strategy: &mut dyn Strategy,
    cfg: &RunConfig,
    mut opts: PaperOptions<'_>,
    resume: Option<ResumeOptions>,
) -> Result<RunResult> {
    validate(cfg)?;
    reject_scenario_in_paper(cfg)?;
    if cfg.split_role.is_some() || cfg.parent_run_id.is_some() {
        return Err(Error::Invalid(
            "デモ執行では探索用・確認用の区別やパラメータ総当たりは使えません".into(),
        ));
    }
    // 別の取引所の足・板で、この取引所の行を上書きしたり約定させたりしない
    for (what, ex) in [
        ("ローソク足", opts.candles.exchange()),
        ("板", opts.books.exchange()),
    ] {
        if ex != cfg.exchange {
            return Err(Error::Invalid(format!(
                "{what}の取得元の取引所 {ex} が実行設定の取引所 {} と一致しません",
                cfg.exchange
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
    let books = std::mem::replace(&mut opts.books, Box::new(NoBooks));
    let mut executor = PaperExecutor::new(books);
    executor.snapshot_levels = opts.snapshot_levels;
    let mut runner = Runner::prepare(db.conn(), catalog, strategy, cfg, false)?;
    runner.executor = Box::new(executor);
    if let Some(r) = resume {
        runner.restore(r)?;
    }
    runner.run(Some(opts))
}

/// `PaperOptions` から板の取得元を取り出した後の置き場所（呼ばれない）。
struct NoBooks;

impl BookSource for NoBooks {
    fn exchange(&self) -> &str {
        ""
    }
    fn order_book(&self, pair: &str) -> Result<crate::market_data::book::OrderBook> {
        Err(Error::Invalid(format!("{pair} の板の取得元がありません")))
    }
}

/// 判断時刻 t の判断に使う足を、どの時刻から読み込むか（開始時刻）。
///
/// 戦略が必要とする本数（`warmup_bars`）と、異常な値動きの検出に必要な本数（`lookback + 2`）の多い方に、
/// `margin` 本の余裕を足す。`exclude_from_signal` なら、`known_at` までに日程が分かる予定イベントの前後の足を
/// 除いても戦略の必要本数がそろう時刻まで遡る（§13）。ルールがなければ従来どおり `warmup_bars + margin` 本。
fn history_from(
    cfg: &RunConfig,
    catalog: &Catalog,
    warmup: usize,
    t: Timestamp,
    known_at: Timestamp,
    margin: i64,
) -> Timestamp {
    let iv = cfg.interval;
    let warmup = warmup.max(1);
    let mut need = warmup;
    if let Some(a) = &cfg.anomaly_rule {
        need = need.max(a.lookback + 2);
    }
    let mut from = t.plus_ms(-(need as i64 + margin) * iv.duration_ms());
    if let Some(r) = &cfg.event_rule
        && r.mode == EventRuleMode::ExcludeFromSignal
    {
        let windows = rules::exclusion_windows(catalog, r, known_at);
        let start = rules::history_start(t, iv, &windows, warmup);
        from = from.min(start.plus_ms(-margin * iv.duration_ms()));
    }
    from
}

/// 判断に必要な足の本数を数えるときに外す範囲（`exclude_from_signal` のときだけ）。
/// `known_at` までに日程が分かる予定イベントの前後。
fn signal_windows(
    cfg: &RunConfig,
    catalog: &Catalog,
    known_at: Timestamp,
) -> Vec<(Timestamp, Timestamp)> {
    match &cfg.event_rule {
        Some(r) if r.mode == EventRuleMode::ExcludeFromSignal => {
            rules::exclusion_windows(catalog, r, known_at)
        }
        _ => Vec::new(),
    }
}

/// 判断に必要な足の本数: 範囲で外さずに数える本数（戦略の必要本数と異常な値動きの検出の `lookback + 2`
/// の多い方）と、範囲に重ならない足の本数（戦略の必要本数）。
fn history_need<'w>(
    cfg: &RunConfig,
    warmup: usize,
    windows: &'w [(Timestamp, Timestamp)],
) -> rules::HistoryNeed<'w> {
    let warmup = warmup.max(1);
    let anomaly = cfg.anomaly_rule.as_ref().map_or(0, |a| a.lookback + 2);
    rules::HistoryNeed {
        plain: warmup.max(anomaly),
        kept: warmup,
        windows,
    }
}

/// 足の欠けを補うために遡って読む古い足の上限（本数）。
const MAX_EXTRA_BARS: usize = 100_000;

/// ルールで判断を見送るときに記録する内容。
struct RuleSkip {
    action: &'static str,
    scores: serde_json::Value,
    reason: String,
}

/// 判断時刻を 1 回処理した結果。
enum TickOutcome {
    Done,
    /// 中断の合図で、処理せずにやめた。
    Stopped,
}

/// デモで判断時刻の足を待った結果。
enum DataStatus {
    Ready,
    Missing,
    Stopped,
}

/// 再試行すれば直る見込みのあるエラー（通信・応答の解析）か。DB のエラーなどは再試行しない。
fn is_retryable(e: &Error) -> bool {
    matches!(e, Error::Fetch(_) | Error::Parse(_))
}

/// 売却できる最小の保有量（これ未満は端数）。
///
/// 執行は数量を `qty_step` に切り捨ててから `min_order_qty` と比べるので、
/// `min_order_qty` を刻みに切り上げた値と 1 刻みの大きい方になる。保有量がこれ以上なら、
/// 切り捨てた数量も最小注文数量以上になる。どちらも未登録なら `None`（0 を超えれば売却できる）。
fn sell_threshold_of(min_order_qty: Option<Decimal>, qty_step: Option<Decimal>) -> Option<Decimal> {
    let Some(step) = qty_step.filter(|s| *s > Decimal::ZERO) else {
        return min_order_qty;
    };
    let min = min_order_qty.unwrap_or_default();
    // 割り算の丸めで 1 刻み多く切り上がった場合は戻す（「min 以上の最小の step の倍数」）
    let mut r = (min / step).ceil() * step;
    while r - step >= min {
        r -= step;
    }
    while r < min {
        r += step;
    }
    Some(step.max(r))
}

/// `wait` だけ待つ。中断の合図があれば途中でやめて false を返す。
fn sleep_unless_stopped(wait: Duration, stop: &AtomicBool) -> bool {
    let end = std::time::Instant::now() + wait;
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(Duration::from_millis(200)));
    }
}

/// 実行設定を確かめる（バックテストを始めるときと同じ確かめ。操作画面で実行設定ファイルを作るときに使う）。
pub fn validate_config(cfg: &RunConfig) -> Result<()> {
    validate(cfg)
}

fn validate(cfg: &RunConfig) -> Result<()> {
    if let Some(t) = &cfg.tax {
        t.validate()?;
    }
    if let Some(sc) = &cfg.scenario {
        sc.validate(&cfg.exec_model, &cfg.range)?;
    }
    if !cfg.unsupported.is_empty() {
        return Err(Error::Unsupported(format!(
            "次の設定はまだ実装されていません: {}",
            cfg.unsupported.join(", ")
        )));
    }
    if let Some(s) = &cfg.sweep
        && !matches!(s.destination.as_str(), "external_wallet" | "lending")
    {
        return Err(Error::Invalid(format!(
            "移し先は external_wallet か lending です: {}",
            s.destination
        )));
    }
    // 元手 0 は積立（入金で始める）だけで認める（戦略を見て Runner::prepare で確かめる）
    if cfg.initial_jpy < Decimal::ZERO {
        return Err(Error::Invalid("元手は 0 以上にしてください".into()));
    }
    Ok(())
}

/// デモではストレスシナリオを受け付けない（実時間の運用に仮定の損失を混ぜない、#15）。
pub(crate) fn reject_scenario_in_paper(cfg: &RunConfig) -> Result<()> {
    if cfg.scenario.is_some() {
        return Err(Error::Invalid(
            "ストレスシナリオ（scenario）はバックテストでだけ使えます。デモでは指定しないでください".into(),
        ));
    }
    Ok(())
}

/// 戦略の入金の予定と実行設定の組み合わせを確かめる。
fn validate_with_deposits(cfg: &RunConfig, plan: Option<&DepositPlan>) -> Result<()> {
    // 日付と額を指定した入金（#109）。積立と同じく、元手を基準にする移送・保有の乗り換えを前提にする
    // 利回りサービスとは組み合わせない。一括購入の比較基準は最初に入金の合計を持つので組み合わせない
    if !cfg.deposits.is_empty() {
        ScheduledDeposit::validate_all(&cfg.deposits, &cfg.range)?;
        if cfg.sweep.is_some() {
            return Err(Error::Invalid(
                "入金の予定（[[run.deposits]]）と利確分の移送（[sweep]）は組み合わせられません"
                    .into(),
            ));
        }
        if cfg.yield_cfg.is_some() {
            return Err(Error::Invalid(
                "入金の予定（[[run.deposits]]）と利回りサービス（[yield]）は組み合わせられません"
                    .into(),
            ));
        }
        if let Some(b) = cfg.benchmarks.iter().find(|b| b.starts_with("lump:")) {
            return Err(Error::Invalid(format!(
                "比較基準 {b} は入金の予定（[[run.deposits]]）と組み合わせられません（一括購入は最初に入金の合計を持つため）"
            )));
        }
    }
    match plan {
        None => {
            if cfg.initial_jpy <= Decimal::ZERO {
                return Err(Error::Invalid("元手は 0 より大きくしてください".into()));
            }
            if let Some(b) = cfg
                .benchmarks
                .iter()
                .find(|b| b.starts_with("dca:") || b.starts_with("lump:"))
            {
                return Err(Error::Invalid(format!(
                    "比較基準 {b} は積立（入金のある実行）でだけ使えます"
                )));
            }
        }
        Some(_) => {
            // 利確分の移送は元手を基準にし、利回りサービスは保有の乗り換えを前提にするため、積立とは組み合わせない
            if cfg.sweep.is_some() {
                return Err(Error::Invalid(
                    "積立では利確分の移送（[sweep]）は使えません".into(),
                ));
            }
            if cfg.yield_cfg.is_some() {
                return Err(Error::Invalid(
                    "積立では利回りサービス（[yield]）は使えません".into(),
                ));
            }
            if let Some(b) = cfg
                .benchmarks
                .iter()
                .find(|b| b.starts_with("dca:") && b.as_str() != "dca:first_day")
            {
                return Err(Error::Invalid(format!(
                    "未対応の比較基準です: {b}（dca:first_day だけに対応しています）"
                )));
            }
        }
    }
    Ok(())
}

struct Runner<'a> {
    conn: &'a Connection,
    catalog: &'a Catalog,
    strategy: &'a mut dyn Strategy,
    cfg: &'a RunConfig,
    watchlist_id: i64,
    series: HashMap<Asset, Series>,
    ticks: Vec<Timestamp>,
    executor: Box<dyn Executor + 'a>,
    /// デモ執行か（約定の基準価格に最新の終値を使い、足を取り直す）。
    paper: bool,
    portfolio: Portfolio,
    benches: Vec<BenchState>,
    run_id: i64,
    /// 積立の入金の予定（#22）。入金のない実行では `None`。
    deposit: Option<DepositPlan>,
    /// 入金を記録した最後の期間の番号。最初の判断時刻で入金の起点を決めるまでは `None`。
    deposited_through: Option<i64>,
    /// この判断時刻に入金した場合の、入金直前の評価額（時間加重の損益率の区間の終わり、#22）。
    pre_deposit_jpy: Option<Decimal>,
    /// 元手と入金の累計。
    deposited_jpy: Decimal,
    /// 日付と額を指定した入金（`cfg.deposits`、#109）のうち、入金した数（前から順）。
    scheduled_done: usize,
    /// 入金の起点を外から決める場合の時刻（複数候補のデモで全候補にそろえる）。`None` なら
    /// バックテストは実行の期間の開始時刻、デモはその実行の最初の判断時刻。
    deposit_origin: Option<Timestamp>,
    /// 段階の切替（#23）の状態。
    phase: PhaseState,
    /// 再開した実行（#17）なら、状態の写しを取った判断時刻。
    resumed_from: Option<Timestamp>,
    /// 再開で `running` のまま残った実行も受け付けるか（`--force-running`）。
    resume_force: bool,
    /// 再開して最初に処理する判断時刻で記録する、中断した区間（写しの時刻・処理しなかった判断時刻の数・説明）。
    pending_gap: Option<(Timestamp, usize, Vec<String>)>,
    /// 直前に処理した判断時刻（足の欠けで判断時刻が抜けたかを見る。#27）。
    last_tick: Option<Timestamp>,
    /// 実行の条件（手数料・送金手数料・利回りサービス・銘柄と上場廃止の記録・銘柄リスト）の要約値（#17）。
    conditions_digest: Option<String>,
    /// 再開の履歴に残す内容（前の状態・失敗の理由・元の実行との違いの警告）。
    resume_note: Option<(String, Option<String>, Vec<String>)>,
    /// ストレスシナリオの取引所内資産の毀損（#15）を当てたか（1 回だけ当てる）。
    exchange_haircut_done: bool,
    /// バックテストの進み具合を知らせる先（#57）。
    progress: Option<Progress<'a>>,
}

/// 比較基準の名前（BTC の保有を先頭に、重ねて指定したものは 1 つにする）。
fn benchmark_names(cfg: &RunConfig) -> Vec<String> {
    let mut benchmarks: Vec<String> = vec![format!("hold:{BTC}")];
    for b in &cfg.benchmarks {
        if !benchmarks.contains(b) {
            benchmarks.push(b.clone());
        }
    }
    benchmarks
}

/// 実行で読む銘柄: 期間中に銘柄リストに入ったもの ＋ BTC ＋ 比較基準の銘柄。
fn run_assets(
    catalog: &Catalog,
    cfg: &RunConfig,
    benchmarks: &[String],
    deposit: Option<&DepositPlan>,
) -> Result<BTreeSet<Asset>> {
    let mut assets: BTreeSet<Asset> = catalog
        .watchlist_ever(&cfg.watchlist, cfg.range.from, cfg.range.to.plus_ms(1))?
        .into_iter()
        .collect();
    assets.insert(BTC.to_string());
    for b in benchmarks {
        if let Some(a) = b.strip_prefix("hold:") {
            assets.insert(a.to_uppercase());
        } else if let Some(w) = b.strip_prefix("equal_weight:") {
            assets.extend(catalog.watchlist_ever(w, cfg.range.from, cfg.range.to.plus_ms(1))?);
        } else if let Some(a) = b.strip_prefix("lump:") {
            assets.insert(a.to_uppercase());
        } else if b == "dca:first_day" {
            if let Some(p) = deposit {
                assets.extend(p.targets.iter().map(|(a, _)| a.clone()));
            }
        } else if b != "cash" {
            return Err(Error::Invalid(format!("未対応の比較基準です: {b}")));
        }
    }
    Ok(assets)
}

/// バックテストの前に、使う手数料の行がない期間と、確かめられていない期間を並べる（#47）。
///
/// 実行の期間と、実行で読む銘柄の売買ペアについて調べる（手数料を `fee_exchange` の体系で当てる
/// 設定なら、その取引所のペア）。固定の料率で当てる実行や、比較基準の指定の誤りなど実行の準備で
/// 止まる設定では何も返さない（準備のエラーをそのまま出すため）。並べた期間のうち、行がない期間と
/// 改定日が分からない期間は、その時点の手数料を使えば実行が止まる。確かめていないだけの期間は
/// 知らせるだけ。
pub fn fee_warnings(catalog: &Catalog, cfg: &RunConfig, strategy: &dyn Strategy) -> Vec<String> {
    let FeeMode::Historical { fee_exchange } = &cfg.fee else {
        return Vec::new();
    };
    let deposit = strategy.deposit_plan();
    let Ok(assets) = run_assets(catalog, cfg, &benchmark_names(cfg), deposit.as_ref()) else {
        return Vec::new();
    };
    let ex = fee_exchange.as_deref().unwrap_or(&cfg.exchange);
    // 期間の終わり（判断時刻を含む）までを調べる。表示は、終わりまで続く期間なら期間の終わりの時刻にする
    let (from, to) = (cfg.range.from, cfg.range.to.plus_ms(1));
    let span = |a: Timestamp, b: Timestamp| {
        let end = if b >= to { cfg.range.to } else { b };
        format!("{}〜{}", a.to_jst_string(), end.to_jst_string())
    };
    let mut out = Vec::new();
    for asset in &assets {
        // その取引所で扱っていない銘柄は売買しない
        if catalog.instrument(&cfg.exchange, asset).is_none() {
            continue;
        }
        let Some(inst) = catalog.instrument(ex, asset) else {
            continue;
        };
        for (a, b) in catalog.missing_fee_periods(ex, &inst.pair, from, to) {
            out.push(format!(
                "{ex} {}: 手数料の行がない期間 {}",
                inst.pair,
                span(a, b)
            ));
        }
        for u in catalog.unverified_fee_periods(Some(ex), Some(&inst.pair), from, to) {
            if u.blocks() {
                out.push(format!(
                    "{ex} {}: 改定日が分からない期間 {}（公開 API で改定を見つけました。改定日からの行を足すまで、この期間の手数料は使えません）",
                    inst.pair,
                    span(u.from, u.to)
                ));
            } else if !u.changed {
                out.push(format!(
                    "{ex} {}: 手数料を確かめていない期間 {}（この間に改定されていても検出できません。改定されて元に戻った場合も含みます）",
                    inst.pair,
                    span(u.from, u.to)
                ));
            }
        }
    }
    out
}

/// 実行の条件（手数料・送金手数料・利回りサービス・銘柄と上場廃止の記録・銘柄リスト）の要約値（#17）。
/// 再開したときに、元の実行から条件が変わったかを知らせるために使う（市場イベントは `market_events_digest`）。
fn conditions_digest(
    conn: &Connection,
    exchange: &str,
    fee_exchange: Option<&str>,
    watchlist_id: i64,
) -> Result<String> {
    let queries: [(&str, bool); 6] = [
        (
            "SELECT * FROM fee_schedules WHERE exchange = ?1 ORDER BY 1",
            true,
        ),
        (
            "SELECT * FROM withdrawal_fees WHERE exchange = ?1 ORDER BY 1",
            true,
        ),
        (
            "SELECT * FROM yield_programs WHERE exchange = ?1 ORDER BY 1",
            true,
        ),
        (
            "SELECT * FROM instruments WHERE exchange = ?1 ORDER BY 1, 2",
            true,
        ),
        (
            "SELECT * FROM instrument_events WHERE exchange = ?1 ORDER BY 1",
            true,
        ),
        (
            "SELECT * FROM watchlist_members WHERE watchlist_id = ?1 ORDER BY 1, 2, 3",
            false,
        ),
    ];
    let mut text = String::new();
    for (sql, by_exchange) in queries {
        let mut stmt = conn.prepare(sql)?;
        let cols = stmt.column_count();
        let mut rows = if by_exchange {
            stmt.query([exchange])?
        } else {
            stmt.query([watchlist_id])?
        };
        while let Some(row) = rows.next()? {
            for i in 0..cols {
                text.push_str(&format!("{:?}|", row.get_ref(i)?));
            }
            text.push('\n');
        }
        text.push_str("--\n");
    }
    // 手数料を別の取引所の履歴で当てる設定なら、その取引所の手数料の履歴も含める
    if let Some(fx) = fee_exchange.filter(|f| *f != exchange) {
        let mut stmt =
            conn.prepare("SELECT * FROM fee_schedules WHERE exchange = ?1 ORDER BY 1")?;
        let cols = stmt.column_count();
        let mut rows = stmt.query([fx])?;
        while let Some(row) = rows.next()? {
            for k in 0..cols {
                text.push_str(&format!("{:?}|", row.get_ref(k)?));
            }
            text.push('\n');
        }
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(format!("{h:016x}"))
}

/// 段階の切替の進み具合（#23）。切り替えるたびに初めに戻す（`started` を除く）。
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct PhaseState {
    /// 最初の段階の始まりを記録したか。
    started: bool,
    /// 延期中なら、次に条件を見る日時（日時指定の延期）。`None` なら予定日（無期限の延期は毎回見る）。
    due: Option<Timestamp>,
    /// 延期を始めた判断時刻。延期していなければ `None`。
    postponed_since: Option<Timestamp>,
    /// この切替の延期の回数。
    postponed_count: u32,
    /// 入金をやめる切替の予定日が近いことを知らせた段階（デモ、#23）。
    stop_notified: Option<usize>,
}

/// 入金をやめる切替の予定日の何日前から知らせるか（デモ）。
const STOP_NOTICE_DAYS: i64 = 7;

impl<'a> Runner<'a> {
    fn prepare(
        conn: &'a Connection,
        catalog: &'a Catalog,
        strategy: &'a mut dyn Strategy,
        cfg: &'a RunConfig,
        require_data: bool,
    ) -> Result<Self> {
        let watchlist_id = catalog
            .watchlist_id(&cfg.watchlist)
            .ok_or_else(|| Error::NotFound(format!("銘柄リスト {}", cfg.watchlist)))?;

        let deposit = strategy.deposit_plan();
        validate_with_deposits(cfg, deposit.as_ref())?;
        if strategy.deposits_may_stop()
            && let Some(b) = cfg.benchmarks.iter().find(|b| b.starts_with("lump:"))
        {
            return Err(Error::Invalid(format!(
                "比較基準 {b} は、段階の切替で入金をやめる実行では使えません（一括購入は入金の予定の全額で始めるため。dca:first_day と比べてください）"
            )));
        }
        let benchmarks = benchmark_names(cfg);
        let assets = run_assets(catalog, cfg, &benchmarks, deposit.as_ref())?;

        let iv = cfg.interval;
        // 期間の最初の判断に必要な足から読む。範囲を除外する予定イベントは、期間の終わりまでに
        // 日程が分かるものを使う（多めに読むだけで、判断には各時点で分かっていたものだけを使う）
        let load_range = TimeRange::new(
            history_from(
                cfg,
                catalog,
                strategy.warmup_bars(),
                cfg.range.from,
                cfg.range.to,
                1,
            ),
            cfg.range.to.plus_ms(1),
        )?;
        let windows = signal_windows(cfg, catalog, cfg.range.to);
        let need = history_need(cfg, strategy.warmup_bars(), &windows);
        let mut series = HashMap::new();
        for a in &assets {
            let Some(inst) = catalog.instrument(&cfg.exchange, a) else {
                if a == BTC {
                    return Err(Error::NotFound(format!(
                        "{} の BTC の売買ペア",
                        cfg.exchange
                    )));
                }
                continue; // その取引所で扱っていない銘柄は対象外
            };
            let mut candles = load_candles(conn, &cfg.exchange, &inst.pair, iv, load_range)?;
            // 足の欠けなどで期間の最初の判断に必要な本数がそろわなければ、DB にある古い足を遡って足す
            // （時刻から求めた読み込み範囲は、足が欠けなく並ぶことを前提にしているため）
            let (plain, kept) = need.deficits(&candles, iv, cfg.range.from);
            if plain > 0 || kept > 0 {
                let older = load_candles_before(
                    conn,
                    &cfg.exchange,
                    &inst.pair,
                    iv,
                    load_range.from,
                    MAX_EXTRA_BARS,
                )?;
                let mut extra = need.fill_from(&candles, iv, cfg.range.from, older);
                extra.append(&mut candles);
                candles = extra;
            }
            let close_times = candles.iter().map(|c| c.close_time(iv)).collect();
            series.insert(
                a.clone(),
                Series {
                    pair: inst.pair.clone(),
                    candles,
                    close_times,
                },
            );
        }
        if require_data && series.get(BTC).is_none_or(|s| s.candles.is_empty()) {
            return Err(Error::NotFound(format!(
                "{} の BTC のローソク足（{}）。先に fetch か import-csv で取り込んでください",
                cfg.exchange,
                iv.as_str()
            )));
        }
        let mut ticks: Vec<Timestamp> = series
            .values()
            .flat_map(|s| s.close_times.iter().copied())
            .filter(|t| cfg.range.from <= *t && *t <= cfg.range.to)
            .collect();
        ticks.sort();
        ticks.dedup();
        if require_data && ticks.is_empty() {
            return Err(Error::NotFound(
                "期間内に確定したローソク足がありません".into(),
            ));
        }

        // 一括購入の比較基準は、元手に加えて期間中の入金の合計を最初の判断時刻に持つ
        // （入金の起点が決まる最初の判断時刻に加える。`credit_deposits`）
        let planned_total = cfg.initial_jpy;
        let benches = benchmarks
            .iter()
            .map(|name| {
                let initial = cfg.initial_jpy;
                let (kind, pending, resolve, jpy) = if let Some(a) = name.strip_prefix("hold:") {
                    let a = a.to_uppercase();
                    (
                        BenchKind::Hold(a.clone()),
                        vec![(a, initial)],
                        None,
                        initial,
                    )
                } else if let Some(w) = name.strip_prefix("equal_weight:") {
                    (
                        BenchKind::EqualWeight(w.to_string()),
                        Vec::new(),
                        Some((w.to_string(), initial)),
                        initial,
                    )
                } else if let Some(a) = name.strip_prefix("lump:") {
                    let a = a.to_uppercase();
                    (
                        BenchKind::Lump(a.clone()),
                        vec![(a, planned_total)],
                        None,
                        planned_total,
                    )
                } else if name == "dca:first_day" {
                    let targets = deposit
                        .as_ref()
                        .map(|p| p.targets.clone())
                        .unwrap_or_default();
                    let pending = targets
                        .iter()
                        .map(|(a, w)| (a.clone(), initial * *w))
                        .collect();
                    (BenchKind::Dca(targets), pending, None, initial)
                } else {
                    (BenchKind::Cash, Vec::new(), None, initial)
                };
                BenchState {
                    name: name.clone(),
                    kind,
                    pending,
                    resolve,
                    portfolio: Portfolio::new(jpy),
                }
            })
            .collect();

        Ok(Runner {
            conn,
            catalog,
            strategy,
            cfg,
            watchlist_id,
            series,
            ticks,
            executor: Box::new(BacktestExecutor),
            paper: !require_data,
            portfolio: Portfolio::new(cfg.initial_jpy),
            benches,
            run_id: 0,
            deposit,
            deposited_through: None,
            pre_deposit_jpy: None,
            deposited_jpy: cfg.initial_jpy,
            scheduled_done: 0,
            deposit_origin: None,
            phase: PhaseState::default(),
            resumed_from: None,
            resume_force: false,
            pending_gap: None,
            last_tick: None,
            conditions_digest: Some(conditions_digest(
                conn,
                &cfg.exchange,
                match &cfg.fee {
                    FeeMode::Historical { fee_exchange } => fee_exchange.as_deref(),
                    FeeMode::Fixed { .. } => None,
                },
                watchlist_id,
            )?),
            resume_note: None,
            exchange_haircut_done: false,
            progress: None,
        })
    }

    fn run(&mut self, mut paper: Option<PaperOptions<'a>>) -> Result<RunResult> {
        // デモでは、実行を登録する前に直近の足を取得して、最初の判断時刻を決める
        let mut clock: Box<dyn Clock + 'a> = match paper.as_mut() {
            None => Box::new(HistoricalClock::new(self.ticks.clone())),
            Some(opts) => self.make_clock(opts)?,
        };
        match self.resumed_from {
            None => self.start(paper.is_some())?,
            Some(_) => {
                // 状態の確認と running への切り替えを 1 回の更新で行う（同じ実行の二重の再開を防ぐ）。
                // 再開の履歴の記録と同じトランザクションにし、片方だけが残らないようにする
                let tx = self.conn.unchecked_transaction()?;
                if !recorder::resume_run(
                    self.conn,
                    self.run_id,
                    self.cfg.range.to,
                    self.resume_force,
                    self.resumed_from.unwrap_or(Timestamp(i64::MIN)),
                )? {
                    return Err(Error::Invalid(format!(
                        "実行 {} の状態が変わったため再開できません（別のプロセスが先に再開した可能性があります）",
                        self.run_id
                    )));
                }
                if let Some((prev_status, prev_failure, warnings)) = self.resume_note.take() {
                    for w in &warnings {
                        tracing::warn!(run_id = self.run_id, "{w}");
                    }
                    recorder::insert_resume(
                        self.conn,
                        self.run_id,
                        &recorder::ResumeRecord {
                            checkpoint_ts: self.resumed_from.unwrap_or(Timestamp(0)),
                            prev_status: &prev_status,
                            prev_failure_reason: prev_failure.as_deref(),
                            code_version: self.cfg.code_version.as_deref(),
                            conditions_digest: self.conditions_digest.as_deref(),
                            warnings: &warnings,
                        },
                    )?;
                }
                tx.commit()?;
            }
        }

        if let Some(f) = paper.as_mut().and_then(|o| o.on_started.as_mut())
            && let Err(e) = f(self.run_id)
        {
            let _ = recorder::fail_run(self.conn, self.run_id, &e.to_string());
            return Err(e);
        }
        // バックテストは、登録した直後に実行のロックを取り、終えるまで持つ（#57。中断した実行と見分ける）
        let _backtest_lock = if paper.is_none() && self.resumed_from.is_none() {
            Some(lock_backtest_run(self.conn, self.run_id)?)
        } else {
            None
        };
        let total = self.ticks.len();
        if let Some(p) = self.progress {
            p(self.run_id, 0, total);
        }
        let conn = self.conn;
        let (mut ticks, mut skipped, mut missed) = (0usize, 0usize, 0usize);
        let mut first = true;
        let stopped = |p: &Option<PaperOptions<'a>>| {
            p.as_ref().is_some_and(|o| o.stop.load(Ordering::SeqCst))
        };
        while let Some(t) = clock.next_tick() {
            if stopped(&paper) {
                break;
            }
            // 再開した実行: 写しを取った判断時刻以前は処理しない（記録済みの判断を繰り返さない）
            if self.resumed_from.is_some_and(|from| t <= from) {
                continue;
            }
            // 設定の期間より後の判断時刻は扱わない（期間内の銘柄しか準備していないため）。
            // 実時間の時刻源はこの時刻を返さない。外から渡された時刻源でも同じ扱いにする
            if paper.is_some() && t > self.cfg.range.to {
                tracing::info!(
                    "{} は設定の期間（{} まで）より後のため、ここで終えます",
                    t.to_jst_string(),
                    self.cfg.range.to.to_jst_string()
                );
                break;
            }
            if let Some(opts) = paper.as_ref() {
                match self.wait_for_data(opts, t) {
                    Ok(DataStatus::Ready) => {}
                    // 中断の合図で待つのをやめた回は、見送りに数えず中断に進む
                    Ok(DataStatus::Stopped) => break,
                    Ok(DataStatus::Missing) => {
                        skipped += 1;
                        tracing::warn!(
                            "{} の足が揃わないため、この判断時刻を見送ります",
                            t.to_jst_string()
                        );
                        continue;
                    }
                    Err(e) => return Err(self.fail(t, e)),
                }
                if stopped(&paper) {
                    break;
                }
            }
            // 中断していた間の判断時刻は後から埋めず、数だけ示す（#17）。足が揃って実際に処理する
            // 最初の判断時刻で確定する（足が揃わず見送った判断時刻も、処理しなかった数に含める）
            if std::mem::take(&mut first)
                && let Some(from) = self.resumed_from
            {
                let iv = self.cfg.interval.duration_ms();
                missed = usize::try_from(((t.ms() - from.ms()) / iv - 1).max(0)).unwrap_or(0);
                // 中断した区間は、その判断時刻の処理と同じトランザクションで記録する
                if missed > 0 {
                    let mut notes = self.skip_gap_periods(from, t);
                    notes.extend(self.gap_notes(from, t));
                    for n in &notes {
                        tracing::warn!(run_id = self.run_id, "{n}");
                    }
                    self.pending_gap = Some((from, missed, notes));
                }
                tracing::info!(
                    run_id = self.run_id,
                    "実行 {} を {} から再開します（中断していた間の判断時刻 {} 回は処理しません）",
                    self.run_id,
                    t.to_jst_string(),
                    missed
                );
            }
            match self.process_tick(t, paper.as_ref().map(|o| o.stop.as_ref())) {
                Ok(TickOutcome::Done) => {}
                Ok(TickOutcome::Stopped) => break,
                Err(e) => return Err(self.fail(t, e)),
            }
            ticks += 1;
            if let Some(p) = self.progress {
                p(self.run_id, ticks, total);
            }
            if paper
                .as_ref()
                .and_then(|o| o.max_ticks)
                .is_some_and(|m| ticks >= m)
            {
                break;
            }
        }
        let status = if stopped(&paper) {
            "aborted"
        } else {
            "finished"
        };
        // 毀損の時刻より後に判断時刻がなく当てられなかったら知らせる（黙ってシナリオのない結果にしない）
        if let Some(h) = self
            .cfg
            .scenario
            .as_ref()
            .and_then(|s| s.exchange_haircut.as_ref())
            && !self.exchange_haircut_done
        {
            tracing::warn!(
                run_id = self.run_id,
                "取引所内資産の毀損の時刻 {} 以後に判断時刻がなかったため、毀損を当てていません",
                h.at.to_jst_string()
            );
        }
        recorder::finish_run(conn, self.run_id, status)?;
        Ok(RunResult {
            run_id: self.run_id,
            ticks,
            skipped,
            status,
            missed,
        })
    }

    /// デモの時刻源を決める。渡されていなければ、直近の足を取得して最新の確定時刻の次から始める
    /// `RealtimeClock` を作る（実行を登録する前に行う）。
    fn make_clock<'c>(&mut self, opts: &mut PaperOptions<'c>) -> Result<Box<dyn Clock + 'c>> {
        let now = Timestamp(chrono::Utc::now().timestamp_millis());
        Ok(match opts.clock.take() {
            Some(c) => c,
            None => {
                // 起動時の取得も、通信の失敗は再試行する
                let mut attempt = 0;
                loop {
                    // 取得を始める前にも中断の合図を確かめる（起動前に中断された場合は取得しない）
                    if opts.stop.load(Ordering::SeqCst) {
                        return Err(Error::Invalid("起動中に中断しました".into()));
                    }
                    match self.refresh(opts.candles, now) {
                        Ok(()) => break,
                        Err(e) if is_retryable(&e) && attempt < opts.retries => {
                            tracing::warn!("起動時の足の取得に失敗しました（{e}）。再試行します");
                            attempt += 1;
                            if !sleep_unless_stopped(opts.retry_wait, &opts.stop) {
                                return Err(Error::Invalid("起動中に中断しました".into()));
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                let last = self
                    .series
                    .get(BTC)
                    .and_then(|s| s.close_times.last().copied())
                    .ok_or_else(|| {
                        Error::NotFound(format!(
                            "{} の BTC の確定済みのローソク足（{}）",
                            self.cfg.exchange,
                            self.cfg.interval.as_str()
                        ))
                    })?;
                Box::new(RealtimeClock::new(
                    self.cfg.interval,
                    last.plus_ms(self.cfg.interval.duration_ms()),
                    Some(self.cfg.range.to),
                    opts.settle,
                    opts.stop.clone(),
                ))
            }
        })
    }

    /// 実行の記録（`runs` の 1 行）を設定から作る。新しく登録するときと、再開の照合（#17）で使う。
    fn run_record(&self, paper: bool) -> RunRecord<'_> {
        let (fee_mode, fee_exchange, fee_override) = match &self.cfg.fee {
            FeeMode::Historical { fee_exchange } => ("historical", fee_exchange.as_deref(), None),
            FeeMode::Fixed { maker, taker } => (
                "fixed",
                None,
                Some(
                    json!({ "maker_rate": fmt_dec(*maker), "taker_rate": fmt_dec(*taker) })
                        .to_string(),
                ),
            ),
        };
        RunRecord {
            mode: if paper { "paper" } else { "backtest" },
            exchange: &self.cfg.exchange,
            watchlist_id: Some(self.watchlist_id),
            strategy: self.strategy.name(),
            params_json: self.strategy.params().to_string(),
            fee_mode,
            fee_exchange,
            fee_override_json: fee_override,
            exec_model_json: self.cfg.exec_model.to_json().to_string(),
            sweep_json: self.cfg.sweep.as_ref().map(|s| s.to_json().to_string()),
            yield_json: self.cfg.yield_cfg.as_ref().map(|y| y.to_json().to_string()),
            event_rule_json: self
                .cfg
                .event_rule
                .as_ref()
                .map(|r| r.to_json().to_string()),
            anomaly_rule_json: self
                .cfg
                .anomaly_rule
                .as_ref()
                .map(|r| r.to_json().to_string()),
            market_events_digest: crate::catalog::market_events_digest(
                self.catalog.market_events(),
            ),
            tax_json: self.cfg.tax.as_ref().map(|x| x.to_json().to_string()),
            scenario_json: self.cfg.scenario.as_ref().map(|x| x.to_json().to_string()),
            deposits_json: ScheduledDeposit::to_json(&self.cfg.deposits),
            conditions_digest: self.conditions_digest.clone(),
            initial_jpy: self.cfg.initial_jpy,
            code_version: self.cfg.code_version.as_deref(),
            data_from: self.cfg.range.from,
            data_to: self.cfg.range.to,
            interval: self.cfg.interval.as_str(),
            split_role: self.cfg.split_role.as_deref(),
            parent_run_id: self.cfg.parent_run_id,
            note: self.cfg.note.as_deref(),
        }
    }

    /// 実行を登録する（`runs`・比較基準・市場イベントの写し）。
    fn start(&mut self, paper: bool) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.run_id = recorder::insert_run(&tx, &self.run_record(paper))?;
        for b in &self.benches {
            recorder::insert_benchmark(&tx, self.run_id, &b.name, &json!({ "spec": b.name }))?;
        }
        // 判断と切り分けに使う市場イベントの写し（後から market_events を直しても、この実行は変わらない）
        recorder::insert_run_market_events(&tx, self.run_id, self.catalog.market_events())?;
        tx.commit()?;
        Ok(())
    }

    /// 判断時刻 t を 1 回処理する（デモでは板を先に取得してから、書き込みトランザクションで処理する）。
    /// `stop` はデモの中断の合図。板の取得の途中や取得後に合図があれば、処理せずに `Stopped` を返す。
    fn process_tick(&mut self, t: Timestamp, stop: Option<&AtomicBool>) -> Result<TickOutcome> {
        if let Some(stop) = stop
            && !self.prefetch_books(t, stop)
        {
            return Ok(TickOutcome::Stopped);
        }
        self.commit_tick(t)?;
        Ok(TickOutcome::Done)
    }

    /// デモで、売買しうるペアの板を書き込みトランザクションの外で先に取得しておく
    /// （取引所の応答を待つ間、DB の書き込みロックを持たない。docs/architecture.md §6.1）。
    /// 取得の途中や取得後に中断の合図があれば `false`。
    fn prefetch_books(&mut self, t: Timestamp, stop: &AtomicBool) -> bool {
        let pairs = self.book_pairs(t);
        self.executor.prefetch_books(&pairs, stop) && !stop.load(Ordering::SeqCst)
    }

    /// 判断時刻 t を 1 つの書き込みトランザクションで処理する。
    /// 開始・処理・コミットのどれが失敗しても呼び出し元の失敗処理に進む。
    /// トランザクションはこの中で解放（失敗時はロールバック）される
    fn commit_tick(&mut self, t: Timestamp) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.tick(t)?;
        tx.commit()?;
        Ok(())
    }

    /// tick の失敗を記録し、返すエラーを作る。
    fn fail(&self, t: Timestamp, e: Error) -> Error {
        match recorder::fail_run(self.conn, self.run_id, &e.to_string()) {
            Ok(()) => e,
            Err(update) => Error::Invalid(format!(
                "実行 {} の tick {} が失敗しました（{e}）。さらに状態を failed に更新できませんでした（{update}）",
                self.run_id,
                t.to_jst_string()
            )),
        }
    }

    // ---- デモ: 足の取り直し ----

    /// 時刻 t に足が必要な銘柄: BTC、その時点の銘柄リスト、保有中（利回りサービス中を含む）の銘柄、
    /// 比較基準が保有中・購入予定の銘柄。銘柄リストから外れても、保有中なら取得を続ける。
    fn needed_assets(&self, t: Timestamp) -> BTreeSet<Asset> {
        let mut need: BTreeSet<Asset> = BTreeSet::new();
        need.insert(BTC.to_string());
        if let Ok(w) = self.catalog.watchlist_at(&self.cfg.watchlist, t) {
            need.extend(w);
        }
        need.extend(self.portfolio.positions.keys().cloned());
        need.extend(self.portfolio.lots.iter().map(|l| l.asset.clone()));
        for b in &self.benches {
            need.extend(b.portfolio.positions.keys().cloned());
            need.extend(b.pending.iter().map(|(a, _)| a.clone()));
            if let Some((w, _)) = &b.resolve
                && let Ok(a) = self.catalog.watchlist_at(w, t)
            {
                need.extend(a);
            }
        }
        need.retain(|a| self.series.contains_key(a));
        need
    }

    /// 判断時刻 t に確定した足を取得して保存し、読み込み直す。確定前の足（形成中）は保存しない。
    ///
    /// 取得するのは、その時点で足が必要な銘柄だけ（`needed_assets`）。BTC 以外の取得の失敗は
    /// 警告にとどめ、その銘柄は古い足のまま（最新の足がないので購入対象にならない）とする。
    /// BTC の取得の失敗と、DB の保存・読込のエラーは呼び出し元に返す。
    ///
    /// 全銘柄を取得し終えてから、1 つのトランザクションでまとめて保存する（途中で失敗すれば何も保存しない）。
    /// 保存元が違う確定済みの行（`import-csv` で取り込んだ足など）は上書きしない
    /// （`store_refreshed_candles`、docs/architecture.md §6.1）。
    fn refresh(&mut self, src: &dyn CandleSource, t: Timestamp) -> Result<()> {
        let iv = self.cfg.interval;
        let from = history_from(self.cfg, self.catalog, self.strategy.warmup_bars(), t, t, 2);
        let windows = signal_windows(self.cfg, self.catalog, t);
        let need = history_need(self.cfg, self.strategy.warmup_bars(), &windows);
        let fetched_at = Timestamp(chrono::Utc::now().timestamp_millis());
        // `fetch` コマンド（`<取引所>_public`）とは別の保存元にし、`fetch` で保存した確定足を上書きしない
        let source = format!("{}_paper", self.cfg.exchange);
        let pairs: Vec<(Asset, String)> = self
            .needed_assets(t)
            .into_iter()
            .filter_map(|a| self.series.get(&a).map(|s| (a, s.pair.clone())))
            .collect();
        let mut fetched: Vec<(Asset, String, Vec<Candle>, Timestamp)> = Vec::new();
        for (asset, pair) in pairs {
            let mut from = from;
            let mut candles = match src.fetch(&pair, iv, TimeRange::new(from, t.plus_ms(1))?) {
                Ok(c) => c,
                Err(e) if asset != BTC && is_retryable(&e) => {
                    tracing::warn!(
                        "{asset} の足の取得に失敗しました（{e}）。この判断時刻では古い足のまま扱います"
                    );
                    continue;
                }
                Err(e) => return Err(e),
            };
            candles.retain(|c| c.close_time(iv) <= t);
            // 足の欠けなどで必要な本数がそろわなければ、取得する範囲を倍ずつ広げて取り直す（3 回まで）。
            // 広げても古い足が増えなければ、それ以上の履歴はないものとしてやめる
            for _ in 0..3 {
                let (plain, kept) = need.deficits(&candles, iv, t);
                if plain == 0 && kept == 0 {
                    break;
                }
                let wider = t.plus_ms(-2 * (t.ms() - from.ms()));
                let mut more = match src.fetch(&pair, iv, TimeRange::new(wider, t.plus_ms(1))?) {
                    Ok(c) => c,
                    Err(e) if is_retryable(&e) => {
                        tracing::warn!(
                            "{asset} の古い足の取得に失敗しました（{e}）。取得できた分で判断します"
                        );
                        break;
                    }
                    Err(e) => return Err(e),
                };
                more.retain(|c| c.close_time(iv) <= t);
                if more.len() <= candles.len() {
                    break;
                }
                candles = more;
                from = wider;
            }
            fetched.push((asset, pair, candles, from));
        }
        let batch: Vec<(String, Vec<Candle>)> = fetched
            .iter()
            .map(|(_, pair, candles, _)| (pair.clone(), candles.clone()))
            .collect();
        store_refreshed_candles(
            self.conn,
            &self.cfg.exchange,
            iv,
            &batch,
            &source,
            fetched_at,
        )?;
        for (asset, pair, _, from) in fetched {
            // DB に以前から形成中の足（CSV の末尾など）があっても、判断時刻より後に確定する足は使わない
            // 保存済みの値を解釈できないのは取得元の問題ではないので、再試行しないエラーにする
            let range = TimeRange::new(from, t.plus_ms(1))?;
            let mut candles = load_candles(self.conn, &self.cfg.exchange, &pair, iv, range)
                .map_err(|e| match e {
                    Error::Parse(m) => {
                        Error::Invalid(format!("保存済みの {pair} の足を解釈できません（{m}）"))
                    }
                    other => other,
                })?;
            candles.retain(|c| c.close_time(iv) <= t);
            let close_times = candles.iter().map(|c| c.close_time(iv)).collect();
            if let Some(s) = self.series.get_mut(&asset) {
                s.candles = candles;
                s.close_times = close_times;
            }
        }
        Ok(())
    }

    /// 判断時刻 t に売買しうる銘柄のペア（板を事前に取得する対象）: BTC（利確分の移送）、
    /// その時点の銘柄リスト、保有中（利回りサービス中を含む）の銘柄。
    fn book_pairs(&self, t: Timestamp) -> Vec<String> {
        let mut assets: BTreeSet<Asset> = BTreeSet::new();
        assets.insert(BTC.to_string());
        if let Ok(w) = self.catalog.watchlist_at(&self.cfg.watchlist, t) {
            assets.extend(w);
        }
        assets.extend(self.portfolio.positions.keys().cloned());
        assets.extend(self.portfolio.lots.iter().map(|l| l.asset.clone()));
        assets
            .into_iter()
            .filter_map(|a| self.series.get(&a).map(|s| s.pair.clone()))
            .collect()
    }

    /// 判断時刻 t に確定する BTC の足と、戦略が判断に必要とする本数が揃うまで取り直す。
    /// 通信の失敗も再試行し、最後まで揃わなければ `Missing`（見送り）。DB のエラーは呼び出し元に返す。
    /// 待っている間に中断の合図があれば `Stopped`。
    fn wait_for_data(&mut self, opts: &PaperOptions<'a>, t: Timestamp) -> Result<DataStatus> {
        for attempt in 0..=opts.retries {
            if attempt > 0 && !sleep_unless_stopped(opts.retry_wait, &opts.stop) {
                return Ok(DataStatus::Stopped);
            }
            if opts.stop.load(Ordering::SeqCst) {
                return Ok(DataStatus::Stopped);
            }
            match self.refresh(opts.candles, t) {
                Ok(()) => {
                    if self.data_ready(t) {
                        return Ok(DataStatus::Ready);
                    }
                }
                Err(e) if is_retryable(&e) => tracing::warn!(
                    "{} の足の取得に失敗しました（{e}）。再試行します",
                    t.to_jst_string()
                ),
                Err(e) => return Err(e),
            }
        }
        Ok(DataStatus::Missing)
    }

    /// 判断時刻 t の BTC の足と、戦略の必要本数の足が届いているか。指標から外す足を除いた本数や
    /// 異常な値動きの検出の本数が足りないだけなら判断時刻の処理は進め、通常の判断だけを
    /// 見送る（廃止に伴う売却は行う。`rule_skip` の skipped_data）。
    fn data_ready(&self, t: Timestamp) -> bool {
        let need = self.strategy.decision_bars().max(1);
        self.series
            .get(BTC)
            .is_some_and(|s| s.close_times.last() == Some(&t) && s.candles.len() >= need)
    }

    // ---- 参照 ----

    fn prices(&self, t: Timestamp) -> HashMap<Asset, Decimal> {
        self.series
            .iter()
            .filter_map(|(a, s)| {
                let n = s.visible(t);
                (n > 0).then(|| (a.clone(), s.candles[n - 1].close))
            })
            .collect()
    }

    fn pair(&self, asset: &str) -> Result<&str> {
        self.series
            .get(asset)
            .map(|s| s.pair.as_str())
            .ok_or_else(|| Error::NotFound(format!("{asset} の売買ペアまたはローソク足")))
    }

    fn min_qty(&self, asset: &str) -> Option<Decimal> {
        self.catalog
            .instrument(&self.cfg.exchange, asset)
            .and_then(|i| i.min_order_qty)
    }

    /// 売却できる最小の保有量（これ未満は端数）。`sell_threshold_of` を参照。
    fn sell_threshold(&self, asset: &str) -> Option<Decimal> {
        let inst = self.catalog.instrument(&self.cfg.exchange, asset)?;
        sell_threshold_of(inst.min_order_qty, inst.qty_step)
    }

    fn fee_for(&self, asset: &str, t: Timestamp) -> Result<FeeRate> {
        match &self.cfg.fee {
            FeeMode::Fixed { maker, taker } => Ok(FeeRate {
                maker: *maker,
                taker: *taker,
                schedule_id: None,
            }),
            FeeMode::Historical { fee_exchange } => {
                let ex = fee_exchange.as_deref().unwrap_or(&self.cfg.exchange);
                let inst = self.catalog.instrument(ex, asset).ok_or_else(|| {
                    Error::NotFound(format!(
                        "手数料の参照先 {ex} に {asset} の売買ペアがありません"
                    ))
                })?;
                self.catalog.fee_at(ex, &inst.pair, t)
            }
        }
    }

    fn listing(&self, asset: &str, t: Timestamp) -> ListingStatus {
        match self.series.get(asset) {
            Some(s) => self.catalog.listing_at(&self.cfg.exchange, &s.pair, t),
            None => ListingStatus::NotListed,
        }
    }

    /// 時刻 t に購入対象にできる銘柄（docs/architecture.md §7.1）。
    fn universe(&self, t: Timestamp) -> Result<Vec<Asset>> {
        Ok(self
            .catalog
            .watchlist_at(&self.cfg.watchlist, t)?
            .into_iter()
            .filter(|a| self.tradable(a, t))
            .collect())
    }

    /// 判断時刻 t に、その銘柄の足が何本足りないか（範囲で外さずに数える本数、範囲に重ならない足の本数）。
    fn bar_deficits(&self, s: &Series, t: Timestamp) -> (usize, usize) {
        let windows = signal_windows(self.cfg, self.catalog, t);
        // 判断に必要な本数はいまの段階のもの（読み込む範囲は全段階の最大、#23）
        let need = history_need(self.cfg, self.strategy.decision_bars(), &windows);
        // t までに確定した足だけを渡す（バックテストでは期間の終わりまでの足を持っているため）
        need.deficits(&s.candles[..s.visible(t)], self.cfg.interval, t)
    }

    /// 銘柄リスト以外の購入可否の条件（本体と比較基準で共通）: ローソク足があり、
    /// 判断に必要な本数が確定済みで、上場状態が取引可能（廃止発表・停止・廃止でない）。
    ///
    /// 本体は、戦略の必要本数を指標から外す足を除いた本数で数える（市場イベントのルール）。
    /// 比較基準にはルールを当てないので、確定済みの本数で数える（`tradable_for_benchmark`）。
    fn tradable(&self, asset: &str, t: Timestamp) -> bool {
        self.tradable_with(asset, t, true)
    }

    fn tradable_for_benchmark(&self, asset: &str, t: Timestamp) -> bool {
        self.tradable_with(asset, t, false)
    }

    fn tradable_with(&self, asset: &str, t: Timestamp, apply_rules: bool) -> bool {
        self.series.get(asset).is_some_and(|s| {
            let enough = if apply_rules {
                self.bar_deficits(s, t).1 == 0
            } else {
                s.visible(t) >= self.strategy.decision_bars().max(1)
            };
            // デモでは、判断時刻に確定した最新の足がない（取得に失敗した）銘柄は古い足で判断しない
            enough && (!self.paper || s.close_times.last() == Some(&t))
        }) && self.listing(asset, t) == ListingStatus::Active
    }

    fn exec_ctx(&self, asset: &str, t: Timestamp, model: PriceModel) -> Result<ExecContext> {
        let s = self
            .series
            .get(asset)
            .ok_or_else(|| Error::NotFound(format!("{asset} のローソク足")))?;
        let inst = self.catalog.instrument(&self.cfg.exchange, asset);
        // バックテストは次の足の始値、デモは最新の終値（板で約定させる本体以外の見積もり・比較基準に使う）
        let ref_price = if self.paper {
            let n = s.visible(t);
            (n > 0).then(|| s.candles[n - 1].close)
        } else {
            s.open_at(t)
        };
        Ok(ExecContext {
            fill_ts: t,
            ref_price,
            fee: self.fee_for(asset, t)?,
            price_model: model,
            qty_step: inst.and_then(|i| i.qty_step),
            min_order_qty: inst.and_then(|i| i.min_order_qty),
        })
    }

    // ---- 本体の売買 ----

    /// 注文を執行し、記録してポートフォリオに反映する。約定した数量を返す。
    fn execute(
        &mut self,
        t: Timestamp,
        decision_id: i64,
        asset: &str,
        side: Side,
        size: OrderSize,
        model: PriceModel,
    ) -> Result<Option<Decimal>> {
        Ok(self
            .execute_fill(t, decision_id, asset, side, size, model)?
            .map(|f| f.qty))
    }

    /// [`Runner::execute`] と同じ。約定を返す。
    fn execute_fill(
        &mut self,
        t: Timestamp,
        decision_id: i64,
        asset: &str,
        side: Side,
        size: OrderSize,
        model: PriceModel,
    ) -> Result<Option<Fill>> {
        let ctx = self.exec_ctx(asset, t, model)?;
        let order = OrderRequest {
            asset: asset.to_string(),
            pair: self.pair(asset)?.to_string(),
            side,
            size,
        };
        let outcome = self.executor.submit(&order, &ctx)?;
        // 板は約定した注文の分だけ記録する（約定に結び付かない板を book-stats の集計に混ぜない）
        let snapshot_id = match self.executor.take_book_snapshot() {
            Some(book) if matches!(outcome, ExecOutcome::Filled(_)) => {
                Some(recorder::insert_book_snapshot(self.conn, &book)?)
            }
            _ => None,
        };
        let fill_id = recorder::insert_order_and_fill(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            Some(decision_id),
            t,
            &order,
            &outcome,
        )?;
        if let (Some(fid), Some(sid)) = (fill_id, snapshot_id) {
            recorder::link_fill_book_snapshot(self.conn, fid, sid)?;
        }
        let ExecOutcome::Filled(f) = outcome else {
            return Ok(None);
        };
        let change = match side {
            Side::Buy => self.portfolio.apply_buy(asset, f.qty, f.price, f.fee_jpy)?,
            Side::Sell => self
                .portfolio
                .apply_sell(asset, f.qty, f.price, f.fee_jpy, "sell")?,
        };
        recorder::insert_cost_basis(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            t,
            &change,
            CostRefs {
                fill_id,
                ..Default::default()
            },
        )?;
        Ok(Some(f))
    }

    #[allow(clippy::too_many_arguments)] // decisions の列にそのまま対応させる
    fn decision(
        &self,
        t: Timestamp,
        held: Option<&str>,
        universe: &[Asset],
        scores: &serde_json::Value,
        action: &str,
        target: Option<&str>,
        reason: &str,
    ) -> Result<i64> {
        recorder::insert_decision(
            self.conn,
            self.run_id,
            &DecisionRecord {
                ts: t,
                held_asset: held,
                universe,
                scores,
                action,
                target_asset: target,
                reason,
            },
        )
    }

    fn tick(&mut self, t: Timestamp) -> Result<()> {
        // 足の欠け（バックテスト）や足が揃わず見送った判断時刻（デモ）で、積立の期間をまたいで判断時刻が
        // 抜けていれば、デモの再開（#17）と同じく再開した期間の 1 回分だけ入金・購入し、残りは見送る（#27）。
        // デモの再開では、ここに来る前に同じ処理を済ませている（2 回目は何もしない）
        if let Some(prev) = self.last_tick.replace(t)
            && t.ms() - prev.ms() > self.cfg.interval.duration_ms()
        {
            for n in self.skip_gap_periods(prev, t) {
                tracing::warn!(
                    run_id = self.run_id,
                    "{} の判断時刻で: {n}",
                    t.to_jst_string()
                );
            }
        }
        // 積立の入金（#22）。期間に入った最初の判断時刻に、その期間の分を入金する
        self.credit_deposits(t)?;
        // 日付と額を指定した入金（#109）
        self.credit_scheduled(t)?;
        // 段階の切替（#23）。予定日の後の最初の判断時刻に、延期の条件を見てから切り替える（売買はしない）
        self.update_phase(t)?;
        // ストレスシナリオの取引所内資産の毀損（#15）。指定時刻以後の最初の判断時刻に 1 回だけ当てる
        self.apply_exchange_haircut(t)?;
        let prices = self.prices(t);

        // 0. 利回りサービス: 報酬・貸借料の付与、満期返還、解除完了。
        self.process_yield(t, &prices)?;

        // 1. 廃止済みの保有（端数・利回りサービス中を含む）は強制換金する。
        let held: Vec<Asset> = self
            .portfolio
            .positions
            .iter()
            .filter(|(_, p)| p.qty + p.locked_qty > Decimal::ZERO)
            .map(|(a, _)| a.clone())
            .collect();
        for a in &held {
            if let ListingStatus::Delisted { conversion_price } = self.listing(a, t) {
                let price = conversion_price
                    .or_else(|| prices.get(a).copied())
                    .ok_or_else(|| Error::NotFound(format!("{a} の強制換金価格")))?;
                let did = self.decision(
                    t,
                    Some(a),
                    &[],
                    &json!({}),
                    "forced_exit",
                    Some(a),
                    "取扱廃止のため強制換金",
                )?;
                // 利回りサービス中の分は取引所が返還したものとして売却可能に戻してから換金する
                for id in self.lot_ids(|l| l.asset == *a) {
                    self.release(t, Some(did), id)?;
                }
                self.forced_conversion(t, did, a, price)?;
            }
        }

        let sellable = self.portfolio.sellable(&prices, |a| self.sell_threshold(a));
        let (primary, _) = self.holding_primary(t, &sellable);
        // 予定イベント・異常な値動きのルールに該当するか。どの経路でも、該当する判断時刻には
        // 移送のための買い（注文）を出さない（廃止に伴う売却だけはルールより優先して行う、§6・§13）。
        let mut rule_skip = self.rule_skip(t, &sellable)?;
        let allow_sweep_order = rule_skip.is_none();

        // 2. 廃止発表済みの保有は売却する（見送りルール・通常の判断より優先）。
        //    利回りサービス中なら、途中解約できれば途中解約し、できなければ解除を申請する。
        let mut announced: Vec<Asset> = sellable
            .iter()
            .chain(self.portfolio.lots.iter().map(|l| &l.asset))
            .filter(|a| matches!(self.listing(a, t), ListingStatus::DelistAnnounced { .. }))
            .cloned()
            .collect();
        announced.sort();
        announced.dedup();
        if !announced.is_empty() {
            for a in &announced {
                // 解除待ちの口しかなく売れる分もなければ、手続きを待つだけなので blocked として記録する
                // 手続きできる口（ロック期間後、または途中解約できる）があるか
                let actionable = self.lot_ids(|l| {
                    l.asset == *a
                        && !l.exit_requested()
                        && (t >= l.lock_until || l.program.early_exit != EarlyExit::None)
                });
                if actionable.is_empty() && !sellable.contains(a) {
                    self.decision(
                        t,
                        primary.as_deref(),
                        &[],
                        &json!({}),
                        "blocked",
                        Some(a),
                        "取扱廃止の発表済みだが利回りサービスのロック期間中・解除待ちのため売却できない",
                    )?;
                    continue;
                }
                let did = self.decision(
                    t,
                    primary.as_deref(),
                    &[],
                    &json!({}),
                    "forced_exit",
                    Some(a),
                    "取扱廃止の発表により売却",
                )?;
                for id in self.lot_ids(|l| l.asset == *a && !l.exit_requested()) {
                    self.exit_lot(t, Some(did), id, true)?;
                }
                let sellable = self.portfolio.sellable(&prices, |x| self.sell_threshold(x));
                if sellable.contains(a) {
                    let model = self.delist_model(a)?;
                    let qty = self.portfolio.qty(a);
                    let fill =
                        self.execute_fill(t, did, a, Side::Sell, OrderSize::BaseQty(qty), model)?;
                    if let (Some(f), Some(x)) = (fill, self.delist_haircut()) {
                        // 換金割引で安くなった分（基準価格 × 割引率 × 数量）を記録する
                        let base = f.ref_price.unwrap_or(f.price);
                        self.record_delist_haircut(
                            t,
                            a,
                            f.qty,
                            base * x * f.qty,
                            "廃止発表後の売却に換金割引を当てた",
                        )?;
                    }
                }
            }
        } else if let Some(p) = primary
            .as_deref()
            .filter(|p| self.listing(p, t) == ListingStatus::Halted)
        {
            // 3. 取引停止中の銘柄を保有していれば動けない。
            let p = p.to_string();
            self.decision(
                t,
                Some(&p),
                &[],
                &json!({}),
                "blocked",
                None,
                "保有銘柄が取引停止中",
            )?;
        } else if let Some(skip) = rule_skip.take() {
            // 4a. 予定イベント・異常な値動きのルールで見送る（戦略も注文の組み立ても呼ばない、§13）。
            self.decision(
                t,
                primary.as_deref(),
                &[],
                &skip.scores,
                skip.action,
                None,
                &skip.reason,
            )?;
        } else {
            // 4. 通常の判断。
            self.normal_decision(t, &prices, &sellable)?;
        }

        // 5. 利確分の移送。ルールに該当する判断時刻は、保有中の BTC の移送だけを行い、
        //    移送のための買い（注文）は出さない（廃止に伴う売却をした回も同じ、§6、§13）。
        if self.cfg.sweep.is_some() {
            self.sweep(t, allow_sweep_order)?;
        }

        // 6. 比較基準。
        self.update_benchmarks(t)?;

        // 7. 残高の記録。
        let prices = self.prices(t);
        let hot = self.portfolio.hot_value(&prices);
        let cold = self.portfolio.cold_value(&prices);
        recorder::insert_equity(
            self.conn,
            self.run_id,
            &EquityRecord {
                ts: t,
                jpy_balance: self.portfolio.jpy,
                holdings_json: self.portfolio.holdings_json(),
                locked_json: self.portfolio.locked_json(),
                hot_jpy: hot,
                unprotected_jpy: self.portfolio.unprotected_value(&prices),
                cold_btc: self.portfolio.cold_qty(BTC),
                total_jpy: hot + cold,
                max_weight: self.portfolio.max_weight(&prices),
                deposited_jpy: self.deposited_jpy,
                pre_deposit_jpy: self.pre_deposit_jpy.take(),
                unrealized_pnl_jpy: {
                    let (cost, value) = self.portfolio.holdings_cost_value(&prices);
                    value - cost
                },
            },
        )?;
        for b in &self.benches {
            recorder::insert_benchmark_snapshot(
                self.conn,
                self.run_id,
                &b.name,
                t,
                b.portfolio.hot_value(&prices),
            )?;
        }
        // 8. デモでは、再開に使う状態の写しを同じトランザクションで保存する（#17）。
        //    再開して最初に処理した判断時刻なら、中断した区間も記録する
        if let Some((from, missed, notes)) = self.pending_gap.take() {
            recorder::insert_gap(self.conn, self.run_id, from, t, missed, &notes)?;
        }
        if self.paper {
            let state = serde_json::to_string(&self.checkpoint(t))
                .map_err(|e| Error::Invalid(format!("状態の写しを作れません: {e}")))?;
            recorder::upsert_checkpoint(self.conn, self.run_id, t, &state)?;
        }
        Ok(())
    }

    /// 判断時刻が抜けた区間（デモの中断、#17。足の欠け・見送った判断時刻、#27）の後で、
    /// その間に始まった積立の期間の分をまとめて入金・購入しない。
    /// 入金と購入は再開した判断時刻の期間の 1 回分だけにし、それより前のまだの期間は見送る
    /// （比較基準にも入金しない）。見送った期間があれば、その説明を返す。
    fn skip_gap_periods(&mut self, from: Timestamp, t: Timestamp) -> Vec<String> {
        let (Some(plan), Some(through)) = (&self.deposit, self.deposited_through) else {
            return Vec::new();
        };
        let cur = plan.period.index(t);
        // 中断が同じ期間の中で終わっていれば、見送るものはない
        if cur <= plan.period.index(from) {
            return Vec::new();
        }
        let skipped = cur - 1 - through;
        // 購入は、期限を過ぎて買えていない期間も含めて、再開した期間より前を見送る
        self.strategy.skip_periods_before(cur);
        if skipped <= 0 {
            return Vec::new();
        }
        self.deposited_through = Some(cur - 1);
        vec![format!(
            "中断中に始まった積立の期間 {} 回のうち、入金と購入は再開した期間の 1 回分だけ行い、残り {skipped} 回分は見送りました（まとめて入金・購入しない）",
            skipped + 1
        )]
    }

    /// 中断した区間（`from` の後から `t` まで）に期限を迎えたものの説明（#17）。
    fn gap_notes(&self, from: Timestamp, t: Timestamp) -> Vec<String> {
        let mut notes = Vec::new();
        if let Some(rule) = self.strategy.next_switch()
            && rule.from > from
            && rule.from <= t
        {
            notes.push(format!(
                "中断中に段階 {}（{}）への切替の予定日 {} が来ました。再開した判断時刻で延期の条件を見て切り替えます",
                rule.to_index + 1,
                self.phase_name(rule.to_index),
                rule.from.to_jst_string()
            ));
        }
        notes
    }

    fn checkpoint(&self, t: Timestamp) -> Checkpoint {
        Checkpoint {
            ts: t,
            portfolio: self.portfolio.clone(),
            benches: self
                .benches
                .iter()
                .map(|b| BenchCheckpoint {
                    name: b.name.clone(),
                    pending: b.pending.clone(),
                    resolve: b.resolve.clone(),
                    portfolio: b.portfolio.clone(),
                })
                .collect(),
            deposit_active: self.deposit.is_some(),
            deposited_through: self.deposited_through,
            deposited_jpy: self.deposited_jpy,
            scheduled_done: self.scheduled_done,
            phase: self.phase_copy(),
            strategy: self.strategy.state(),
        }
    }

    fn phase_copy(&self) -> PhaseState {
        PhaseState {
            started: self.phase.started,
            due: self.phase.due,
            postponed_since: self.phase.postponed_since,
            postponed_count: self.phase.postponed_count,
            stop_notified: self.phase.stop_notified,
        }
    }

    /// 中断した実行の状態を写しから戻す（#17）。実行の設定が元の実行と同じこと、写しが最後の残高の記録と
    /// 一致することを確かめる。実行の状態は `run` で `running` に戻す。
    fn restore(&mut self, opts: ResumeOptions) -> Result<()> {
        let id = opts.run_id;
        let row = self.conn.query_row(
            "SELECT mode, status, parent_run_id, exchange, watchlist_id, strategy, params_json, fee_mode,
                    fee_exchange, fee_override_json, exec_model_json, sweep_json, yield_json, event_rule_json,
                    anomaly_rule_json, market_events_digest, tax_json, initial_jpy, interval, data_to
             FROM runs WHERE run_id = ?1",
            [id],
            |r| {
                Ok((
                    [r.get::<_, String>(0)?, r.get::<_, String>(1)?],
                    r.get::<_, Option<i64>>(2)?,
                    (
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, String>(10)?,
                    ),
                    [
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, Option<String>>(12)?,
                        r.get::<_, Option<String>>(13)?,
                        r.get::<_, Option<String>>(14)?,
                        r.get::<_, Option<String>>(15)?,
                        r.get::<_, Option<String>>(16)?,
                    ],
                    r.get::<_, String>(17)?,
                    (r.get::<_, String>(18)?, r.get::<_, Option<i64>>(19)?),
                ))
            },
        );
        let ([mode, status], parent, head, opt, initial, (interval, data_to)) = match row {
            Ok(r) => r,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(Error::NotFound(format!("実行 {id}")));
            }
            Err(e) => return Err(e.into()),
        };
        if mode != "paper" {
            return Err(Error::Invalid(format!(
                "実行 {id} はデモの実行ではありません（{mode}）。再開できるのはデモの実行だけです"
            )));
        }
        if parent.is_some() {
            return Err(Error::Unsupported(format!(
                "実行 {id} は複数パターンの比較の候補です（候補の再開には対応していません）"
            )));
        }
        match status.as_str() {
            "aborted" | "failed" => {}
            "running" if opts.force_running => {}
            "running" => {
                return Err(Error::Invalid(format!(
                    "実行 {id} は running のままです。別のプロセスで動いていないことを確かめたうえで、--force-running を付けてください"
                )));
            }
            other => {
                return Err(Error::Invalid(format!(
                    "実行 {id} は {other} です。再開できるのは aborted・failed の実行です"
                )));
            }
        }

        // 写しを読み、戦略の状態を戻してから、設定を照合する（N 日ごとの期間の起点などがパラメータに入るため）
        let (ts, state): (i64, String) = self
            .conn
            .query_row(
                "SELECT ts, state_json FROM run_checkpoints WHERE run_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "実行 {id} には状態の写しがありません（判断時刻を 1 回も処理していないか、写しを保存しない版で記録した実行です）"
                ))
            })?;
        let cp: Checkpoint = serde_json::from_str(&state)
            .map_err(|e| Error::Invalid(format!("実行 {id} の状態の写しを読めません: {e}")))?;
        if cp.ts.ms() != ts {
            return Err(Error::Invalid(format!(
                "実行 {id} の状態の写しの時刻が合いません"
            )));
        }
        self.strategy.restore_state(&cp.strategy)?;

        let want = self.run_record(true);
        let mut diffs = Vec::new();
        let (
            exchange,
            watchlist,
            strategy,
            params,
            fee_mode,
            fee_exchange,
            fee_override,
            exec_model,
        ) = head;
        let mut check = |name: &str, same: bool| {
            if !same {
                diffs.push(name.to_string());
            }
        };
        check("取引所", exchange == want.exchange);
        check("銘柄リスト", watchlist == want.watchlist_id);
        check("戦略", strategy == want.strategy);
        check("戦略のパラメータ", params == want.params_json);
        check(
            "手数料の当て方",
            fee_mode == want.fee_mode
                && fee_exchange.as_deref() == want.fee_exchange
                && fee_override == want.fee_override_json,
        );
        check("約定モデル", exec_model == want.exec_model_json);
        let [sweep, yld, event, anomaly, digest, tax] = opt;
        check("利確分の移送", sweep == want.sweep_json);
        check("利回りサービス", yld == want.yield_json);
        check("予定イベントのルール", event == want.event_rule_json);
        check("異常な値動きのルール", anomaly == want.anomaly_rule_json);
        check("市場イベント", digest == want.market_events_digest);
        check("税率", tax == want.tax_json);
        check(
            "元手",
            crate::domain::parse_dec(&initial).ok() == Some(want.initial_jpy),
        );
        check("足の間隔", interval == want.interval);
        let stored: BTreeSet<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT benchmark FROM benchmarks WHERE run_id = ?1")?;
            stmt.query_map([id], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        let names: BTreeSet<String> = self.benches.iter().map(|b| b.name.clone()).collect();
        check("比較基準", stored == names);
        // 一括購入の比較基準は、元の期間の終わりまでの入金の予定で始めているため、期間の終わりを変えない
        if names.iter().any(|b| b.starts_with("lump:")) && data_to != Some(self.cfg.range.to.ms()) {
            diffs.push(
                "期間の終わり（比較基準 lump: は元の期間の入金の予定で始めているため、--until を変えて再開できません）"
                    .to_string(),
            );
        }
        if !diffs.is_empty() {
            return Err(Error::Invalid(format!(
                "実行 {id} と設定が違うため再開できません（違う項目: {}）",
                diffs.join("、")
            )));
        }

        // 写しが最後の残高の記録と一致するか
        type Last = (i64, String, String, String, String, String);
        let last: Option<Last> = self
            .conn
            .query_row(
                "SELECT ts, jpy_balance, holdings_json, locked_json, cold_btc, deposited_jpy
                 FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts DESC LIMIT 1",
                [id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;
        let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).ok();
        let dec = |s: &str| crate::domain::parse_dec(s).ok();
        let matches = last
            .as_ref()
            .is_some_and(|(lts, jpy, holdings, locked, cold, deposited)| {
                *lts == ts
                    && dec(jpy) == Some(cp.portfolio.jpy)
                    && parse(holdings) == Some(cp.portfolio.holdings_json())
                    && parse(locked) == Some(cp.portfolio.locked_json())
                    && dec(cold) == Some(cp.portfolio.cold_qty(BTC))
                    && dec(deposited) == Some(cp.deposited_jpy)
            });
        if !matches {
            return Err(Error::Invalid(format!(
                "実行 {id} の状態の写しが、最後の残高の記録と一致しません（再開できません）"
            )));
        }
        let mut by_name: HashMap<String, BenchCheckpoint> = cp
            .benches
            .into_iter()
            .map(|b| (b.name.clone(), b))
            .collect();
        for b in &mut self.benches {
            let c = by_name.remove(&b.name).ok_or_else(|| {
                Error::Invalid(format!("比較基準 {} の状態の写しがありません", b.name))
            })?;
            b.pending = c.pending;
            b.resolve = c.resolve;
            b.portfolio = c.portfolio;
        }
        self.portfolio = cp.portfolio;
        self.deposit = if cp.deposit_active {
            self.strategy.deposit_plan()
        } else {
            None
        };
        self.deposited_through = cp.deposited_through;
        self.deposited_jpy = cp.deposited_jpy;
        self.scheduled_done = cp.scheduled_done;
        self.phase = cp.phase;
        self.last_tick = Some(cp.ts);
        // 元の実行との違い（プログラムの版・条件）は拒否せず、警告として再開の履歴に残す
        let (stored_code, stored_conditions, failure): (
            Option<String>,
            Option<String>,
            Option<String>,
        ) = self.conn.query_row(
            "SELECT code_version, conditions_digest, failure_reason FROM runs WHERE run_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let mut warnings = Vec::new();
        if stored_code != self.cfg.code_version {
            warnings.push(format!(
                "プログラムの版が元の実行と違います（元: {}、今回: {}）。判断の規則が変わっている可能性があります",
                stored_code.as_deref().unwrap_or("不明"),
                self.cfg.code_version.as_deref().unwrap_or("不明")
            ));
        }
        if stored_conditions != self.conditions_digest {
            warnings.push(
                "元の実行の開始時から、条件（手数料・送金手数料・利回りサービス・銘柄と上場廃止の記録・銘柄リスト）が変わっています。再開後は今の条件で判断します"
                    .to_string(),
            );
        }
        self.resume_note = Some((status.clone(), failure, warnings));
        self.run_id = id;
        self.resumed_from = Some(cp.ts);
        self.resume_force = opts.force_running;
        Ok(())
    }

    /// 積立の入金（#22）。判断時刻 `t` の期間までの、まだ入金していない期間の分を入金する。
    /// 判断時刻が抜けた期間の分は、先に `skip_gap_periods` で見送り済みにしている（#27）。比較基準にも同じ額を入金する。
    fn credit_deposits(&mut self, t: Timestamp) -> Result<()> {
        if self.deposit.is_none() {
            return Ok(());
        }
        let through = match self.deposited_through {
            Some(x) => x,
            None => {
                let through = self.start_deposits(t)?;
                // バックテストで、入金の起点（期間の開始）から最初に処理する判断時刻までに、足がなく
                // 判断時刻のない期間があれば、途中で抜けた場合と同じく見送る（まとめて入金・購入しない。#27）
                // デモでは入金の起点を最初に処理する判断時刻（複数候補では最初の候補のもの）にしており、
                // 後から処理を始めた候補は入金の合計をそろえるため追いつかせる（#19・#22）ので対象外
                let cur = self.deposit.as_ref().map_or(through, |p| p.period.index(t));
                if !self.paper && cur - 1 > through {
                    self.deposited_through = Some(cur - 1);
                    self.strategy.skip_periods_before(cur);
                    tracing::warn!(
                        run_id = self.run_id,
                        "最初の判断時刻 {} より前に判断時刻のない積立の期間が {} 回あったため、その分の入金と購入は見送りました",
                        t.to_jst_string(),
                        cur - 1 - through
                    );
                    cur - 1
                } else {
                    through
                }
            }
        };
        let Some(plan) = &self.deposit else {
            return Ok(());
        };
        let cur = plan.period.index(t);
        if cur <= through {
            return Ok(());
        }
        let periods = cur - through;
        let amount = plan.amount * Decimal::from(periods);
        self.deposited_through = Some(cur);
        self.apply_deposit(t, amount, periods, "periodic")
    }

    /// 日付と額を指定した入金（#109）。`at` が判断時刻 `t` 以前で、まだ入金していないものを入金する
    /// （判断時刻のない日の予定や、デモの中断中の予定は、次の判断時刻に入金する）。比較基準にも同じ額を入金する。
    /// 入金したお金は、この判断時刻の判断から戦略の目標に沿って使う（目標の銘柄を持っていれば買い増す）。
    fn credit_scheduled(&mut self, t: Timestamp) -> Result<()> {
        while let Some(d) = self.cfg.deposits.get(self.scheduled_done) {
            if d.at > t {
                break;
            }
            let amount = d.jpy;
            self.scheduled_done += 1;
            self.apply_deposit(t, amount, 1, "scheduled")?;
        }
        Ok(())
    }

    /// 入金を口座と比較基準に加えて記録する（積立 #22・予定 #109 の共通）。
    fn apply_deposit(
        &mut self,
        t: Timestamp,
        amount: Decimal,
        periods: i64,
        kind: &str,
    ) -> Result<()> {
        // 入金直前の評価額（この判断時刻の価格）を区間の終わりとして残す
        // （同じ判断時刻に積立と予定の入金が重なれば、最初の入金の前の値）
        if self.pre_deposit_jpy.is_none() {
            let prices = self.prices(t);
            self.pre_deposit_jpy =
                Some(self.portfolio.hot_value(&prices) + self.portfolio.cold_value(&prices));
        }
        self.portfolio.jpy += amount;
        self.deposited_jpy += amount;
        recorder::insert_deposit(
            self.conn,
            self.run_id,
            t,
            amount,
            periods,
            self.deposited_jpy,
            kind,
        )?;
        for b in &mut self.benches {
            b.deposit(amount);
        }
        Ok(())
    }

    /// 段階の切替（#23）。次の段階の予定日（延期中は延期先）を過ぎていれば、延期の条件を見て
    /// 切り替えるか延期する。後の段階の予定日も過ぎていれば、続けて同じように判断する。
    fn update_phase(&mut self, t: Timestamp) -> Result<()> {
        let Some((cur, name)) = self.strategy.current_phase() else {
            return Ok(());
        };
        let prices = self.prices(t);
        let (cost, value) = self.portfolio.holdings_cost_value(&prices);
        if !self.phase.started {
            self.phase.started = true;
            recorder::insert_phase_event(
                self.conn,
                self.run_id,
                &PhaseEventRecord {
                    ts: t,
                    kind: "start",
                    phase_index: cur,
                    strategy: &name,
                    scheduled_at: None,
                    holdings_cost_jpy: cost,
                    holdings_value_jpy: value,
                    postponed_until: None,
                    reason: "最初の段階で開始",
                },
            )?;
        }
        self.notice_deposit_stop(t);
        while let Some(rule) = self.strategy.next_switch() {
            let due = self.phase.due.unwrap_or(rule.from);
            if t < due {
                break;
            }
            let ratio = unrealized_loss_ratio(cost, value);
            if let Some(next) = self.postpone_until(&rule, t, ratio) {
                self.record_postpone(t, &rule, cost, value, ratio, next)?;
                break;
            }
            self.strategy.switch_phase();
            let (to, to_name) = self
                .strategy
                .current_phase()
                .ok_or_else(|| Error::Invalid("段階を切り替えられません".into()))?;
            let reason = match self.phase.postponed_since {
                None => format!(
                    "予定日 {} の後の判断時刻で切替（含み損の比率 {}）",
                    rule.from.to_jst_string(),
                    fmt_dec(ratio.round_dp(4))
                ),
                Some(since) => format!(
                    "延期の後に切替（予定日 {}、延期 {} 回、{} から延期、含み損の比率 {}）",
                    rule.from.to_jst_string(),
                    self.phase.postponed_count,
                    since.to_jst_string(),
                    fmt_dec(ratio.round_dp(4))
                ),
            };
            recorder::insert_phase_event(
                self.conn,
                self.run_id,
                &PhaseEventRecord {
                    ts: t,
                    kind: "switch",
                    phase_index: to,
                    strategy: &to_name,
                    scheduled_at: Some(rule.from),
                    holdings_cost_jpy: cost,
                    holdings_value_jpy: value,
                    postponed_until: None,
                    reason: &reason,
                },
            )?;
            if rule.deposits == DepositsAfter::Stop {
                // 入金をやめる（入金の累計と記録は残す）
                self.deposit = None;
            }
            let (started, stop_notified) = (self.phase.started, self.phase.stop_notified);
            self.phase = PhaseState {
                started,
                stop_notified,
                ..PhaseState::default()
            };
        }
        Ok(())
    }

    /// デモで、入金をやめる切替の予定日が近づいたら 1 回だけ知らせる（入金を続けるなら設定を変えて起動し直す）。
    fn notice_deposit_stop(&mut self, t: Timestamp) {
        if !self.paper || self.deposit.is_none() {
            return;
        }
        let Some(rule) = self.strategy.next_switch() else {
            return;
        };
        if rule.deposits != DepositsAfter::Stop
            || self.phase.stop_notified == Some(rule.to_index)
            || t.plus_ms(STOP_NOTICE_DAYS * DAY_MS) < rule.from
        {
            return;
        }
        self.phase.stop_notified = Some(rule.to_index);
        tracing::warn!(
            "{}",
            deposit_stop_notice(rule.to_index, &self.phase_name(rule.to_index), rule.from)
        );
    }

    /// 延期するなら、次に条件を見る日時（無期限の延期は `t` のまま）を返す。延期しないなら `None`。
    fn postpone_until(&self, rule: &SwitchRule, t: Timestamp, ratio: Decimal) -> Option<Timestamp> {
        let p = rule.postpone?;
        if ratio < p.max_unrealized_loss {
            return None;
        }
        match p.mode {
            PostponeMode::Indefinite => Some(t),
            PostponeMode::Until { until, recheck } => {
                if self.phase.postponed_since.is_none() && t < until {
                    return Some(until);
                }
                if !recheck {
                    // 延期先で条件を見直さない設定では、延期先（最初の判断時刻で延期先を過ぎていればその時点）で切り替える
                    return None;
                }
                // 同じ長さだけ延期を重ねる（判断時刻がなく延期先を過ぎていれば、t の後になる最初の延期先まで一度に進める）
                let len = until.ms() - rule.from.ms();
                let next = self.phase.due.unwrap_or(until);
                if next > t {
                    return Some(next);
                }
                let steps = (t.ms() - next.ms()) / len + 1;
                Some(next.plus_ms(steps * len))
            }
        }
    }

    fn record_postpone(
        &mut self,
        t: Timestamp,
        rule: &SwitchRule,
        cost: Decimal,
        value: Decimal,
        ratio: Decimal,
        next: Timestamp,
    ) -> Result<()> {
        let Some(p) = rule.postpone else {
            return Ok(());
        };
        let indefinite = p.mode == PostponeMode::Indefinite;
        // 無期限の延期は、延期を始めたときだけ記録する（条件に当たっている間の判断時刻ごとには記録しない。
        // 含み損の推移は equity_snapshots.unrealized_pnl_jpy に残る）
        if indefinite && self.phase.postponed_since.is_some() {
            return Ok(());
        }
        self.phase.postponed_since.get_or_insert(t);
        self.phase.postponed_count += 1;
        self.phase.due = (!indefinite).then_some(next);
        let name = self.phase_name(rule.to_index);
        let reason = format!(
            "含み損の比率 {} が延期の条件 {} 以上のため延期（{}）",
            fmt_dec(ratio.round_dp(4)),
            fmt_dec(p.max_unrealized_loss),
            if indefinite {
                "無期限。条件から外れた最初の判断時刻で切り替える".to_string()
            } else {
                format!("{} まで", next.to_jst_string())
            }
        );
        recorder::insert_phase_event(
            self.conn,
            self.run_id,
            &PhaseEventRecord {
                ts: t,
                kind: "postpone",
                phase_index: rule.to_index,
                strategy: &name,
                scheduled_at: Some(rule.from),
                holdings_cost_jpy: cost,
                holdings_value_jpy: value,
                postponed_until: (!indefinite).then_some(next),
                reason: &reason,
            },
        )
    }

    /// 段階の戦略の名前（params の phases から引く）。
    fn phase_name(&self, index: usize) -> String {
        self.strategy.params()["phases"][index]["strategy"]
            .as_str()
            .unwrap_or("?")
            .to_string()
    }

    /// 入金の起点を決める（最初の判断時刻で 1 回だけ）。バックテストは実行の期間の開始時刻、
    /// デモは起動後の最初の判断時刻（`[run]` の `from` より前の期間の分は入金しない）。
    /// 一括購入の比較基準には、起点から期間の終わり（バックテストは最後の判断時刻、デモは `to`）までの
    /// 入金の合計をここで持たせる。戻り値は入金済みとみなす最後の期間の番号。
    fn start_deposits(&mut self, t: Timestamp) -> Result<i64> {
        let origin = match self.deposit_origin {
            Some(o) => o,
            None if self.paper => t,
            None => self.cfg.range.from,
        };
        self.strategy.set_deposit_origin(origin);
        let plan = self
            .strategy
            .deposit_plan()
            .ok_or_else(|| Error::Invalid("積立の入金の予定がありません".into()))?;
        let end = if self.paper {
            self.cfg.range.to
        } else {
            self.ticks.last().copied().unwrap_or(self.cfg.range.to)
        };
        // 一括購入の比較基準は、本体が入金する期間の分だけを最初に持つ。バックテストでは判断時刻の
        // 一覧（足のある時刻）が決まっているので、判断時刻のない期間（見送る期間。#27）を除いて数える。
        // デモでは先の判断時刻が分からないため、期間の終わりまでの予定の全期間で数える
        let periods = if self.paper {
            plan.periods_until(end)
        } else {
            let last = plan.period.index(end);
            let set: BTreeSet<i64> = self
                .ticks
                .iter()
                .map(|x| plan.period.index(*x))
                .filter(|p| *p >= plan.first_period && *p <= last)
                .collect();
            i64::try_from(set.len()).unwrap_or(i64::MAX)
        };
        let planned = plan.amount * Decimal::from(periods);
        for b in &mut self.benches {
            if let BenchKind::Lump(a) = &b.kind {
                b.portfolio.jpy += planned;
                let a = a.clone();
                match b.pending.iter_mut().find(|(x, _)| *x == a) {
                    Some((_, v)) => *v += planned,
                    None => b.pending.push((a, planned)),
                }
                // 一括購入が最初に持った金額（元手と予定の入金の合計）を記録し、本体の入金の累計と比べられるようにする
                recorder::update_benchmark_definition(
                    self.conn,
                    self.run_id,
                    &b.name,
                    &json!({ "spec": b.name, "funded_jpy": fmt_dec(self.cfg.initial_jpy + planned) }),
                )?;
            }
        }
        // 起点を決め直した戦略のパラメータ（N 日ごとの期間の起点など）で記録を更新する
        recorder::update_run_params(self.conn, self.run_id, &self.strategy.params().to_string())?;
        let through = plan.first_period - 1;
        self.deposit = Some(plan);
        self.deposited_through = Some(through);
        Ok(through)
    }

    // ---- 利回りサービス（docs/architecture.md §9.3） ----

    fn lot_ids(&self, f: impl Fn(&YieldLot) -> bool) -> Vec<u64> {
        self.portfolio
            .lots
            .iter()
            .filter(|l| f(l))
            .map(|l| l.lot_id)
            .collect()
    }

    /// 戦略に見せる保有銘柄と、売れるようになる時刻。
    /// 銘柄ごとに、売却可能な保有（端数を除く）と保有目的で利回りサービス中の口の評価額を合算し、
    /// 最大の銘柄を選ぶ。利確分の移し先として貸し出している口は含めない。
    fn holding_primary(
        &self,
        t: Timestamp,
        sellable: &[Asset],
    ) -> (Option<Asset>, Option<Timestamp>) {
        let prices = self.prices(t);
        let price = |a: &str| prices.get(a).copied().unwrap_or_default();
        let mut by: HashMap<&str, Decimal> = HashMap::new();
        for a in sellable {
            *by.entry(a.as_str()).or_default() += self.portfolio.qty(a) * price(a);
        }
        for l in self
            .portfolio
            .lots
            .iter()
            .filter(|l| l.purpose == LotPurpose::Holding)
        {
            *by.entry(l.asset.as_str()).or_default() += l.qty * price(&l.asset);
        }
        let primary = by
            .into_iter()
            .max_by(|x, y| x.1.cmp(&y.1).then_with(|| y.0.cmp(x.0)))
            .map(|(a, _)| a.to_string());
        let until = primary.as_deref().and_then(|a| {
            self.portfolio
                .lots
                .iter()
                .filter(|l| l.purpose == LotPurpose::Holding && l.asset == a)
                .map(|l| l.earliest_available(t))
                .max()
        });
        (primary, until)
    }

    fn yield_event(
        &self,
        t: Timestamp,
        decision_id: Option<i64>,
        lot: &YieldLot,
        kind: &str,
        qty: Decimal,
        fee_qty: Decimal,
    ) -> Result<i64> {
        recorder::insert_yield_event(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            &YieldEventRecord {
                decision_id,
                ts: t,
                asset: &lot.asset,
                yield_program_id: lot.program.id,
                kind,
                qty,
                fee_qty,
                available_at: lot.available_at,
            },
        )
    }

    /// 口を閉じて売却可能に戻し、`exit_complete` を記録する。
    fn release(&mut self, t: Timestamp, decision_id: Option<i64>, lot_id: u64) -> Result<YieldLot> {
        let lot = self.portfolio.release_lot(lot_id)?;
        self.yield_event(
            t,
            decision_id,
            &lot,
            "exit_complete",
            lot.qty,
            Decimal::ZERO,
        )?;
        Ok(lot)
    }

    /// 利回りサービスを開始する。数量が条件の最小数量に満たなければ開始せず `None` を返す。
    fn start_lot(
        &mut self,
        t: Timestamp,
        decision_id: Option<i64>,
        program: &YieldProgram,
        qty: Decimal,
        purpose: LotPurpose,
    ) -> Result<Option<u64>> {
        if qty <= Decimal::ZERO || program.min_qty.is_some_and(|m| qty < m) {
            return Ok(None);
        }
        let id = self.portfolio.start_lot(program, qty, purpose, t)?;
        let lot = self
            .portfolio
            .lot(id)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("利回りサービスの口 {id}")))?;
        self.yield_event(t, decision_id, &lot, "start", qty, Decimal::ZERO)?;
        Ok(Some(id))
    }

    /// 解除申請、または途中解約を試みる。手続きをしたら true（ロック期間中で途中解約できなければ false）。
    /// 売却可能に戻る時刻が今以前なら、その場で解除完了まで進める。
    fn exit_lot(
        &mut self,
        t: Timestamp,
        decision_id: Option<i64>,
        lot_id: u64,
        prefer_early: bool,
    ) -> Result<bool> {
        let Some(lot) = self.portfolio.lot(lot_id).cloned() else {
            return Ok(false);
        };
        if lot.exit_requested() {
            return Ok(false);
        }
        let unbond = i64::from(lot.program.unbonding_days) * DAY_MS;
        let (kind, fee_qty) = if t >= lot.lock_until {
            ("exit_request", Decimal::ZERO)
        } else {
            match (prefer_early, lot.program.early_exit) {
                (true, EarlyExit::Allowed) => ("early_exit", Decimal::ZERO),
                (true, EarlyExit::WithFee(rate)) => ("early_exit", floor8(lot.qty * rate)),
                _ => return Ok(false),
            }
        };
        let available_at = t.plus_ms(unbond);
        let change = self.portfolio.request_exit(lot_id, available_at, fee_qty)?;
        let lot = self
            .portfolio
            .lot(lot_id)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("利回りサービスの口 {lot_id}")))?;
        let yid = self.yield_event(t, decision_id, &lot, kind, lot.qty, fee_qty)?;
        if let Some(change) = change {
            recorder::insert_cost_basis(
                self.conn,
                self.run_id,
                &self.cfg.exchange,
                t,
                &change,
                CostRefs {
                    yield_event_id: Some(yid),
                    ..Default::default()
                },
            )?;
        }
        if available_at <= t {
            self.release(t, decision_id, lot_id)?;
        }
        Ok(true)
    }

    /// 報酬・貸借料の付与、満期返還、解除完了を処理する。
    ///
    /// - 報酬は付与予定時刻ごとに `数量 × 年率 × 経過日数 ÷ 365` を 8 桁で切り捨てて付与する。
    ///   時価はその tick の終値（受取を記録した時点の価格）とする。
    /// - 満期のある貸出は満期で返還する（満期までの端数の期間も付与する）。
    ///   利確分の移し先として貸し出している口は、返還後に同じ条件で貸し直す。
    fn process_yield(&mut self, t: Timestamp, prices: &HashMap<Asset, Decimal>) -> Result<()> {
        let year_ms = Decimal::from(365 * DAY_MS);
        for id in self.lot_ids(|_| true) {
            while let Some(lot) = self.portfolio.lot(id).cloned() {
                let Some(due) = lot.next_payout.filter(|d| *d <= t) else {
                    break;
                };
                let elapsed = Decimal::from(due.ms() - lot.last_payout.ms());
                let reward = floor8(lot.qty * lot.program.annual_rate * elapsed / year_ms);
                if reward > Decimal::ZERO {
                    let price = prices.get(&lot.asset).copied().ok_or_else(|| {
                        Error::NotFound(format!("{} の報酬の時価（ローソク足）", lot.asset))
                    })?;
                    let kind = lot.program.kind;
                    let income_id = recorder::insert_income(
                        self.conn,
                        self.run_id,
                        &self.cfg.exchange,
                        t,
                        &lot.asset,
                        kind.income_kind(),
                        reward,
                        price,
                        lot.program.id,
                    )?;
                    let change = self
                        .portfolio
                        .apply_income(&lot.asset, reward, price, kind)?;
                    recorder::insert_cost_basis(
                        self.conn,
                        self.run_id,
                        &self.cfg.exchange,
                        t,
                        &change,
                        CostRefs {
                            income_event_id: Some(income_id),
                            ..Default::default()
                        },
                    )?;
                }
                let interval = i64::from(lot.program.payout_interval_days) * DAY_MS;
                let mut next = due.plus_ms(interval);
                let matures = lot.matures();
                if matures && next > lot.lock_until {
                    next = lot.lock_until;
                }
                let l = self.portfolio.lot_mut(id)?;
                l.last_payout = due;
                l.next_payout = (!(matures && due >= lot.lock_until)).then_some(next);
            }
            let Some(lot) = self.portfolio.lot(id).cloned() else {
                continue;
            };
            if lot.matures() && !lot.exit_requested() && lot.lock_until <= t {
                // 満期返還
                self.portfolio.lot_mut(id)?.available_at = Some(lot.lock_until);
                let returned = self.release(t, None, id)?;
                if returned.purpose == LotPurpose::Sweep {
                    // 返還された口と同じ名前・種類の条件で貸し直す。その時点で一意に決まらなければ
                    // （条件がない、または名前なしで複数ある）貸し直さず、売却可能な BTC に戻す。
                    let renewal = self
                        .catalog
                        .yield_program_at(
                            &self.cfg.exchange,
                            &returned.asset,
                            YieldKind::Lending,
                            returned.program.name.as_deref(),
                            t,
                        )
                        .ok()
                        .flatten()
                        .cloned();
                    if let Some(p) = renewal {
                        // 初回の移送と同じく、条件の最小数量（なければ最小注文数量）に満たなければ貸し直さない
                        let floor = p.min_qty.or(self.min_qty(&returned.asset));
                        if floor.is_none_or(|m| returned.qty >= m) {
                            self.start_lot(t, None, &p, returned.qty, LotPurpose::Sweep)?;
                        }
                    }
                }
            } else if lot.available_at.is_some_and(|a| a <= t) {
                self.release(t, None, id)?;
            }
        }
        Ok(())
    }

    /// 戦略の目標銘柄を保有していれば、売却可能な分を利回りサービスに入れる。
    fn start_holding_yield(&mut self, t: Timestamp, asset: &str) -> Result<()> {
        let Some(y) = self.cfg.yield_cfg.clone() else {
            return Ok(());
        };
        let Some(kind) = y.holding_kind else {
            return Ok(());
        };
        let qty = self.portfolio.qty(asset);
        if qty <= Decimal::ZERO {
            return Ok(());
        }
        let Some(program) = self
            .catalog
            .yield_program_at(
                &self.cfg.exchange,
                asset,
                kind,
                y.holding_program.as_deref(),
                t,
            )?
            .cloned()
        else {
            return Ok(());
        };
        // 条件の最小数量（なければ最小注文数量）に満たない端数は入れない
        if program
            .min_qty
            .or(self.min_qty(asset))
            .is_some_and(|m| qty < m)
        {
            return Ok(());
        }
        let did = self.decision(
            t,
            Some(asset),
            &[],
            &json!({}),
            "yield_start",
            Some(asset),
            &format!("保有中の {asset} を {} に入れる", kind.as_str()),
        )?;
        self.start_lot(t, Some(did), &program, qty, LotPurpose::Holding)?;
        Ok(())
    }

    fn forced_conversion(
        &mut self,
        t: Timestamp,
        decision_id: i64,
        asset: &str,
        price: Decimal,
    ) -> Result<()> {
        let qty = self.portfolio.qty(asset);
        // ストレスシナリオの換金割引（#15）。換金価格からその比率だけ引く
        let base = price;
        let price = match self.delist_haircut() {
            Some(x) => base * (Decimal::ONE - x),
            None => base,
        };
        let order = OrderRequest {
            asset: asset.to_string(),
            pair: self.pair(asset)?.to_string(),
            side: Side::Sell,
            size: OrderSize::BaseQty(qty),
        };
        let outcome = ExecOutcome::Filled(Fill {
            ts: t,
            price,
            qty,
            fee_jpy: Decimal::ZERO,
            fee_rate: Decimal::ZERO,
            fee_schedule_id: None,
            liquidity: Liquidity::Taker,
            ref_price: Some(price),
            slippage_jpy: Decimal::ZERO,
        });
        let fill_id = recorder::insert_order_and_fill(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            Some(decision_id),
            t,
            &order,
            &outcome,
        )?;
        let change =
            self.portfolio
                .apply_sell(asset, qty, price, Decimal::ZERO, "forced_conversion")?;
        recorder::insert_cost_basis(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            t,
            &change,
            CostRefs {
                fill_id,
                ..Default::default()
            },
        )?;
        if let Some(x) = self.delist_haircut()
            && qty > Decimal::ZERO
        {
            self.record_delist_haircut(
                t,
                asset,
                qty,
                base * x * qty,
                "強制換金に換金割引を当てた",
            )?;
        }
        Ok(())
    }

    // ---- ストレスシナリオ（#15、§9.6） ----

    /// 廃止時の換金割引の比率（シナリオがなければ `None`）。
    fn delist_haircut(&self) -> Option<Decimal> {
        self.cfg.scenario.as_ref().and_then(|s| s.delist_haircut)
    }

    /// 廃止発表後の売却に使う約定モデル。換金割引があれば、廃止時の滑り率に加える。
    fn delist_model(&self, asset: &str) -> Result<PriceModel> {
        let mut m = self.cfg.exec_model.for_delist(self.pair(asset)?);
        if let Some(x) = self.delist_haircut() {
            m.slippage_rate += x;
        }
        Ok(m)
    }

    fn record_delist_haircut(
        &self,
        t: Timestamp,
        asset: &str,
        qty: Decimal,
        jpy_lost: Decimal,
        note: &str,
    ) -> Result<()> {
        recorder::insert_scenario_event(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            &recorder::ScenarioEventRecord {
                ts: t,
                kind: "delist_haircut",
                asset: Some(asset),
                qty_lost: Some(qty),
                jpy_value_lost: jpy_lost,
                note: Some(note),
            },
        )?;
        Ok(())
    }

    /// 取引所内資産の毀損。指定時刻以後の最初の判断時刻に、本体と比較基準の取引所内の資産を
    /// 失ったものとする（移送済みは減らさない）。損失は `scenario_events` に 1 行（銘柄は全資産を表す NULL、
    /// 内訳は note）と、銘柄ごとの `cost_basis_events`（`loss_writeoff`）に記録する。
    fn apply_exchange_haircut(&mut self, t: Timestamp) -> Result<()> {
        let Some(h) = self
            .cfg
            .scenario
            .as_ref()
            .and_then(|s| s.exchange_haircut.as_ref())
        else {
            return Ok(());
        };
        if self.exchange_haircut_done || t < h.at {
            return Ok(());
        }
        self.exchange_haircut_done = true;
        let prices = self.prices(t);
        let (jpy_lost, changes) = self
            .portfolio
            .apply_exchange_loss(h.rate, h.unprotected_rate)?;
        let mut total = jpy_lost;
        let mut parts = vec![format!("JPY {} 円", jpy_lost.round_dp(0))];
        for c in &changes {
            let q = -c.qty_change;
            let v = q * prices.get(&c.asset).copied().unwrap_or_default();
            total += v;
            parts.push(format!(
                "{} {}（{} 円）",
                c.asset,
                fmt_dec(q),
                v.round_dp(0)
            ));
        }
        let note = format!(
            "取引所内資産の毀損（損失率 {}、保全されない資産 {}）: {}",
            fmt_dec(h.rate),
            fmt_dec(h.unprotected_rate),
            parts.join("、")
        );
        let sid = recorder::insert_scenario_event(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            &recorder::ScenarioEventRecord {
                ts: t,
                kind: "exchange_haircut",
                asset: None,
                qty_lost: None,
                jpy_value_lost: total,
                note: Some(&note),
            },
        )?;
        for c in &changes {
            recorder::insert_cost_basis(
                self.conn,
                self.run_id,
                &self.cfg.exchange,
                t,
                c,
                CostRefs {
                    scenario_event_id: Some(sid),
                    ..Default::default()
                },
            )?;
        }
        tracing::info!(
            run_id = self.run_id,
            "{} の判断時刻で {note}",
            t.to_jst_string()
        );
        // 比較基準にも同じ毀損を当てる（条件をそろえる）。買う予定の金額も同じ割合で減らす
        let keep = Decimal::ONE - h.rate;
        for b in self.benches.iter_mut() {
            b.portfolio
                .apply_exchange_loss(h.rate, h.unprotected_rate)?;
            for (_, v) in b.pending.iter_mut() {
                *v *= keep;
            }
            if let Some((_, amount)) = b.resolve.as_mut() {
                *amount *= keep;
            }
        }
        Ok(())
    }

    /// 予定イベント（`no_trade`）・異常な値動きのルールで、この判断時刻の売買を見送るか（§13.2、§13.3）。
    /// デモで判断に必要な足が足りない場合も見送る（`skipped_data`）。
    /// 予定イベント、足の不足、異常な値動きの順に調べる。見送るなら、記録する action・指標・理由を返す。
    fn rule_skip(&self, t: Timestamp, sellable: &[Asset]) -> Result<Option<RuleSkip>> {
        if let Some(r) = &self.cfg.event_rule
            && r.mode == EventRuleMode::NoTrade
        {
            let hits = rules::events_around(self.catalog, r, t);
            if !hits.is_empty() {
                let events: Vec<serde_json::Value> = hits
                    .iter()
                    .map(|e| {
                        json!({
                            "market_event_id": e.id,
                            "category": e.category,
                            "title": e.title,
                            "ts": e.ts.ms(),
                        })
                    })
                    .collect();
                let names: Vec<String> = hits
                    .iter()
                    .map(|e| format!("{}（{}）", e.title, e.ts.to_jst_string()))
                    .collect();
                return Ok(Some(RuleSkip {
                    action: "skipped_event",
                    scores: json!({ "events": events }),
                    reason: format!(
                        "予定イベント {} の前 {} 時間〜後 {} 時間のため見送り",
                        names.join("、"),
                        r.pre_hours,
                        r.post_hours
                    ),
                }));
            }
        }
        // デモで、取得を広げても判断に必要な足が足りない（長い欠けなど）なら、足りないまま判断せずに見送る
        if self.paper
            && let Some(s) = self.series.get(BTC)
        {
            let (plain, kept) = self.bar_deficits(s, t);
            if plain > 0 || kept > 0 {
                return Ok(Some(RuleSkip {
                    action: "skipped_data",
                    scores: json!({ "missing_bars": plain.max(kept) }),
                    reason: format!(
                        "判断に必要な BTC の足が {} 本足りないため見送り（足の欠けなど）",
                        plain.max(kept)
                    ),
                }));
            }
        }
        if let Some(r) = &self.cfg.anomaly_rule {
            // 購入対象の銘柄と、売却可能な保有銘柄の値動きを調べる（銘柄名順）
            let mut assets: BTreeSet<Asset> = self.universe(t)?.into_iter().collect();
            assets.extend(sellable.iter().cloned());
            let mut found = serde_json::Map::new();
            for a in &assets {
                let Some(s) = self.series.get(a) else {
                    continue;
                };
                // デモで判断時刻の足を取得できなかった銘柄（古い足のまま）は、古い値動きで見送らない
                if self.paper && s.close_times.last() != Some(&t) {
                    continue;
                }
                if let Some(x) = rules::detect_anomaly(&s.candles[..s.visible(t)], r) {
                    found.insert(
                        a.clone(),
                        json!({
                            "change": fmt_dec(x.change.round_dp(8)),
                            "avg_abs_change": fmt_dec(x.avg_abs_change.round_dp(8)),
                        }),
                    );
                }
            }
            if !found.is_empty() {
                let names: Vec<&str> = found.keys().map(|k| k.as_str()).collect();
                let reason = format!(
                    "{} の直前の足の変化率が、過去 {} 本の平均の {} 倍を超えたため見送り",
                    names.join("、"),
                    r.lookback,
                    r.multiplier
                );
                return Ok(Some(RuleSkip {
                    action: "skipped_anomaly",
                    scores: json!({ "anomalies": found }),
                    reason,
                }));
            }
        }
        Ok(None)
    }

    fn normal_decision(
        &mut self,
        t: Timestamp,
        prices: &HashMap<Asset, Decimal>,
        sellable: &[Asset],
    ) -> Result<()> {
        let universe = self.universe(t)?;
        let mut fees = HashMap::new();
        let mut spreads = HashMap::new();
        let mut yields = HashMap::new();
        let holding_yield = self
            .cfg
            .yield_cfg
            .as_ref()
            .and_then(|y| y.holding_kind.map(|k| (k, y.holding_program.clone())));
        for a in &universe {
            fees.insert(a.clone(), self.fee_for(a, t)?);
            spreads.insert(
                a.clone(),
                self.cfg.exec_model.for_pair(self.pair(a)?).cost_rate(),
            );
            if let Some((kind, name)) = &holding_yield
                && let Some(p) = self.catalog.yield_program_at(
                    &self.cfg.exchange,
                    a,
                    *kind,
                    name.as_deref(),
                    t,
                )?
            {
                yields.insert(a.clone(), p.clone());
            }
        }
        let costs = CostView {
            fees,
            spread_rates: spreads,
            yields,
        };
        let (primary, locked_until) = self.holding_primary(t, sellable);
        let holding = HoldingView {
            asset: primary.clone(),
            locked_until,
        };
        // 予定イベントの前後に重なる足を指標の計算から外す（exclude_from_signal、§13.2）。
        // 戦略が使うのは最新の warmup_bars 本までなので、範囲外の足がその本数そろうまでを渡す。
        let windows = match &self.cfg.event_rule {
            Some(r) if r.mode == EventRuleMode::ExcludeFromSignal => {
                rules::exclusion_windows(self.catalog, r, t)
            }
            _ => Vec::new(),
        };
        let need = self.strategy.warmup_bars().max(1);
        let iv = self.cfg.interval;
        let filtered: HashMap<&str, (Vec<Candle>, usize)> = if windows.is_empty() {
            HashMap::new()
        } else {
            self.series
                .iter()
                .map(|(a, s)| {
                    (
                        a.as_str(),
                        rules::signal_tail(&s.candles[..s.visible(t)], iv, &windows, need),
                    )
                })
                .collect()
        };
        let visible: HashMap<&str, &[Candle]> = if windows.is_empty() {
            self.series
                .iter()
                .map(|(a, s)| (a.as_str(), &s.candles[..s.visible(t)]))
                .collect()
        } else {
            filtered
                .iter()
                .map(|(a, (c, _))| (*a, c.as_slice()))
                .collect()
        };
        let excluded_bars = filtered.get(BTC).map(|(_, n)| *n).unwrap_or_default();
        let view = MarketView::new(t, &universe, visible);
        let mut decision = self.strategy.decide(&view, &holding, &costs);
        if excluded_bars > 0 {
            decision.reason = format!(
                "{}（予定イベントの前後に重なる足 {excluded_bars} 本を指標から除外）",
                decision.reason
            );
        }

        // 積立（#22）: 指定した金額だけ買い増し、売らない。
        if let Target::Accumulate { buys } = &decision.target {
            // 購入対象にない銘柄は買わない（戦略の誤りから守る）
            type Buys = Vec<(Asset, Decimal)>;
            let (buys, dropped): (Buys, Buys) = buys
                .iter()
                .cloned()
                .partition(|(a, v)| universe.contains(a) && *v > Decimal::ZERO);
            for (a, _) in &dropped {
                self.strategy.on_buy_result(a, Decimal::ZERO);
            }
            let action = if buys.is_empty() {
                "hold"
            } else {
                "accumulate"
            };
            let target_asset = buys.first().map(|(a, _)| a.clone());
            let did = self.decision(
                t,
                primary.as_deref(),
                &universe,
                &decision.scores,
                action,
                target_asset.as_deref(),
                &decision.reason,
            )?;
            for (a, amount) in buys {
                let budget = amount.min(self.portfolio.jpy);
                let before = self.portfolio.jpy;
                if budget > Decimal::ZERO {
                    let model = self.cfg.exec_model.for_pair(self.pair(&a)?);
                    self.execute(t, did, &a, Side::Buy, OrderSize::QuoteBudget(budget), model)?;
                }
                // 使った金額（手数料込み）を知らせる。約定しなければ戦略はその期間を未購入に戻し、
                // 一部だけ約定すれば残りを次の購入に上乗せする
                let spent = (before - self.portfolio.jpy).max(Decimal::ZERO);
                self.strategy.on_buy_result(&a, spent);
            }
            return Ok(());
        }

        // 購入対象にない銘柄は買わない（戦略の誤りから守る）。
        let target = match &decision.target {
            Target::Hold { asset, .. } if !universe.contains(asset) => Target::Cash,
            other => other.clone(),
        };
        let primary = primary.as_deref();
        let (action, target_asset) = match &target {
            Target::Cash => (if primary.is_none() { "hold" } else { "to_cash" }, None),
            Target::Accumulate { .. } => ("hold", None), // 上で処理済み
            Target::Hold { asset, .. } => match primary {
                None => ("enter", Some(asset.as_str())),
                Some(p) if p == asset => ("hold", Some(asset.as_str())),
                Some(_) => ("switch", Some(asset.as_str())),
            },
        };
        let reason = if target != decision.target {
            format!("{}（対象外の銘柄のため JPY で待機）", decision.reason)
        } else {
            decision.reason.clone()
        };
        let target_name = match &target {
            Target::Hold { asset, .. } => Some(asset.clone()),
            Target::Cash | Target::Accumulate { .. } => None,
        };

        // 目標以外の銘柄を利回りサービス中で保有していれば、先に解除の手続きをする（§9.3）。
        let to_exit = self.lot_ids(|l| {
            l.purpose == LotPurpose::Holding && Some(&l.asset) != target_name.as_ref()
        });
        if !to_exit.is_empty() {
            let prefer_early = self
                .cfg
                .yield_cfg
                .as_ref()
                .is_some_and(|y| y.on_exit == OnExit::EarlyExit);
            let mut exit_did = None;
            for id in to_exit {
                let Some(lot) = self.portfolio.lot(id).cloned() else {
                    continue;
                };
                if lot.exit_requested() {
                    continue;
                }
                // 手続きできるかを先に確かめ、できる場合だけ yield_exit の判断を記録する
                let can = t >= lot.lock_until
                    || (prefer_early && lot.program.early_exit != EarlyExit::None);
                if !can {
                    continue;
                }
                let did = match exit_did {
                    Some(d) => d,
                    None => {
                        let d = self.decision(
                            t,
                            primary,
                            &universe,
                            &decision.scores,
                            "yield_exit",
                            target_asset,
                            &format!("{reason}（利回りサービスの解除）"),
                        )?;
                        exit_did = Some(d);
                        d
                    }
                };
                self.exit_lot(t, Some(did), id, prefer_early)?;
            }
            let still: Vec<YieldLot> = self
                .portfolio
                .lots
                .iter()
                .filter(|l| {
                    l.purpose == LotPurpose::Holding && Some(&l.asset) != target_name.as_ref()
                })
                .cloned()
                .collect();
            if let Some(until) = still.iter().map(|l| l.earliest_available(t)).max() {
                let assets: BTreeSet<&str> = still.iter().map(|l| l.asset.as_str()).collect();
                let waiting = still.iter().all(|l| l.exit_requested());
                let why = if waiting {
                    "解除待ち"
                } else {
                    "ロック期間中"
                };
                self.decision(
                    t,
                    primary,
                    &universe,
                    &decision.scores,
                    "blocked",
                    target_asset,
                    &format!(
                        "{reason}（{} が{why}のため売却できない。売却可能になる見込み: {}）",
                        assets.into_iter().collect::<Vec<_>>().join(", "),
                        until.to_jst_string()
                    ),
                )?;
                return Ok(());
            }
        }
        // 解除で売却可能に戻った分を含めて計画する
        let sellable = self.portfolio.sellable(prices, |a| self.sell_threshold(a));
        // 保有目的の口だけを保有済みとみなす（利確分の貸出は取引資金の保有ではない）
        let target_locked = target_name.as_ref().is_some_and(|a| {
            self.portfolio
                .lots
                .iter()
                .any(|l| l.purpose == LotPurpose::Holding && l.asset == *a)
        });
        let can_buy_more = match &target {
            Target::Hold { asset, .. } => self.can_buy_more(asset, prices),
            Target::Cash | Target::Accumulate { .. } => false,
        };
        let did = self.decision(
            t,
            primary,
            &universe,
            &decision.scores,
            action,
            target_asset,
            &reason,
        )?;
        for step in plan(&target, &sellable, target_locked, can_buy_more) {
            match step {
                PlanStep::SellAll(a) => {
                    let model = self.cfg.exec_model.for_pair(self.pair(&a)?);
                    let qty = self.portfolio.qty(&a);
                    let filled =
                        self.execute(t, did, &a, Side::Sell, OrderSize::BaseQty(qty), model)?;
                    // 売却が約定しない、または一部しか約定せず売却可能な量が残る（板の厚み不足）なら、
                    // この tick の残りの手順（買い）は行わない。買いの金額は売却が済んでから決める前提のため。
                    // 売却できない端数だけが残る場合は買いに進む。
                    let still_sellable = self
                        .portfolio
                        .sellable(&self.prices(t), |x| self.sell_threshold(x))
                        .contains(&a);
                    if filled.is_none() || still_sellable {
                        break;
                    }
                }
                PlanStep::BuyWithAllJpy(a) => {
                    let budget = self.portfolio.jpy;
                    if budget > Decimal::ZERO {
                        let model = self.cfg.exec_model.for_pair(self.pair(&a)?);
                        self.execute(t, did, &a, Side::Buy, OrderSize::QuoteBudget(budget), model)?;
                    }
                }
            }
        }
        // 目標銘柄を保有していれば、設定に従って利回りサービスに入れる
        if let Target::Hold {
            asset,
            use_yield: true,
        } = &target
        {
            self.start_holding_yield(t, asset)?;
        }
        Ok(())
    }

    /// 目標銘柄を保有済みでも、残った JPY で最小注文数量以上を買い増せるか。
    /// 端数の JPY で毎回注文を出さないよう、取引所内評価額の 1% 以上の残高があることも条件にする。
    fn can_buy_more(&self, asset: &str, prices: &HashMap<Asset, Decimal>) -> bool {
        let Some(price) = prices.get(asset) else {
            return false;
        };
        let hot = self.portfolio.hot_value(prices);
        let min_qty = self.min_qty(asset).unwrap_or_default();
        self.portfolio.jpy >= hot / Decimal::from(100)
            && self.portfolio.jpy > *price * min_qty * Decimal::new(11, 1)
    }

    /// 利確分の BTC 移送（docs/architecture.md §9.4）。
    ///
    /// 移送数量と送金手数料の合計が超過分の BTC 換算を超えないようにする（元手を減らさない）。
    /// JPY 待機中に移送のための BTC を買う場合は、買う前に移送できる数量を見積もり、
    /// 最小移送数量に届かなければ買わない。
    ///
    /// 移し先が `lending` の場合は送金せず、BTC の貸出に回す（送金手数料なし）。貸し出した分は
    /// 取引所内の評価額に含めるが、元手との比較からは外す（次の移送の判定で二重に数えない）。
    /// その時点で使える BTC の貸出の条件がなければ見送る。
    /// `allow_order` が false なら、注文を伴う経路（JPY 待機中に BTC を買って移送する）は行わない。
    fn sweep(&mut self, t: Timestamp, allow_order: bool) -> Result<()> {
        let Some(cfg) = self.cfg.sweep.clone() else {
            return Ok(());
        };
        let lending = cfg.destination == "lending";
        let prices = self.prices(t);
        let Some(btc_price) = prices.get(BTC).copied().filter(|p| *p > Decimal::ZERO) else {
            return Ok(());
        };
        let trading = |p: &Portfolio| p.hot_value(&prices) - p.sweep_lot_value(&prices);
        let excess = trading(&self.portfolio) - cfg.base_capital_jpy;
        if excess < cfg.threshold_jpy || excess <= Decimal::ZERO {
            return Ok(());
        }
        let sellable = self.portfolio.sellable(&prices, |a| self.sell_threshold(a));
        // BTC 以外を保有していれば（利回りサービス中を含む）、移送のためだけの売却はしない。
        if sellable.iter().any(|a| a != BTC)
            || self
                .portfolio
                .lots
                .iter()
                .any(|l| l.purpose == LotPurpose::Holding && l.asset != BTC)
        {
            return Ok(());
        }
        let (fee_qty, fee_id, program) = if lending {
            let name = self
                .cfg
                .yield_cfg
                .as_ref()
                .and_then(|y| y.sweep_program.clone());
            let Some(p) = self.catalog.yield_program_at(
                &self.cfg.exchange,
                BTC,
                YieldKind::Lending,
                name.as_deref(),
                t,
            )?
            else {
                return Ok(());
            };
            (Decimal::ZERO, None, Some(p.clone()))
        } else {
            let (q, id) = self.catalog.withdrawal_fee_at(&self.cfg.exchange, BTC, t)?;
            (q, Some(id), None)
        };
        // 貸出の場合は、条件の最小数量（なければ最小注文数量）にも届く必要がある
        let min_transfer = match &program {
            Some(p) => cfg
                .min_transfer_btc
                .max(p.min_qty.or(self.min_qty(BTC)).unwrap_or_default()),
            None => cfg.min_transfer_btc,
        };
        // 超過分の上限（送金手数料込み）
        let cap_by_excess = excess / btc_price - fee_qty;
        let (reason_buy, reason_hold) = if lending {
            ("利確分を BTC にして貸出に回す", "利確分の BTC を貸出に回す")
        } else {
            ("利確分を BTC にして移送", "利確分の BTC を移送")
        };

        let did = if sellable.is_empty() {
            // JPY 待機中: 超過分で BTC を買ってから移送する。買う前に移送できる数量を見積もる。
            if !allow_order {
                return Ok(());
            }
            let budget = excess.min(self.portfolio.jpy);
            let model = self.cfg.exec_model.for_pair(self.pair(BTC)?);
            let ctx = self.exec_ctx(BTC, t, model)?;
            let Some(ref_price) = ctx.ref_price else {
                return Ok(());
            };
            // 単価が 0 以下（始値 0、手数料率 -100% など）なら見積もれないので見送る（0 除算を避ける）
            let unit =
                ref_price * (Decimal::ONE + model.cost_rate()) * (Decimal::ONE + ctx.fee.taker);
            if ref_price <= Decimal::ZERO || unit <= Decimal::ZERO {
                return Ok(());
            }
            let est_bought = if self.paper {
                // デモでは板で見積もる（見積もりに使った板で、直後の買いも約定させる）
                let order = OrderRequest {
                    asset: BTC.to_string(),
                    pair: self.pair(BTC)?.to_string(),
                    side: Side::Buy,
                    size: OrderSize::QuoteBudget(budget),
                };
                match self.executor.preview(&order, &ctx)? {
                    ExecOutcome::Filled(f) => f.qty,
                    ExecOutcome::Rejected(_) => return Ok(()),
                }
            } else {
                crate::domain::money::floor_to_step(budget / unit, ctx.qty_step)
            };
            let est_transfer = floor8((est_bought - fee_qty).min(cap_by_excess));
            if est_transfer < min_transfer || est_transfer <= Decimal::ZERO {
                return Ok(());
            }
            let did = self.decision(t, None, &[], &json!({}), "sweep", Some(BTC), reason_buy)?;
            if self
                .execute(
                    t,
                    did,
                    BTC,
                    Side::Buy,
                    OrderSize::QuoteBudget(budget),
                    model,
                )?
                .is_none()
            {
                return Ok(());
            }
            did
        } else {
            let est = floor8(cap_by_excess.min(self.portfolio.qty(BTC) - fee_qty));
            if est < min_transfer || est <= Decimal::ZERO {
                return Ok(());
            }
            self.decision(
                t,
                Some(BTC),
                &[],
                &json!({}),
                "sweep",
                Some(BTC),
                reason_hold,
            )?
        };
        // 移送用の買いのコスト（スプレッド・手数料）で評価額が下がるため、上限は買った後の評価額で計算し直す
        let excess_now = trading(&self.portfolio) - cfg.base_capital_jpy;
        let cap_now = (excess_now / btc_price - fee_qty).min(cap_by_excess);
        let free = self.portfolio.qty(BTC);
        let want = floor8(cap_now.min(free - fee_qty));
        if want < min_transfer || want <= Decimal::ZERO {
            return Ok(());
        }
        if let Some(program) = program {
            self.start_lot(t, Some(did), &program, want, LotPurpose::Sweep)?;
            return Ok(());
        }
        let transfer_id = recorder::insert_transfer(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            Some(did),
            t,
            BTC,
            want,
            fee_qty,
            fee_id,
            &cfg.destination_label,
        )?;
        let change = self.portfolio.apply_withdrawal(BTC, want, fee_qty)?;
        recorder::insert_cost_basis(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            t,
            &change,
            CostRefs {
                transfer_id: Some(transfer_id),
                ..Default::default()
            },
        )
    }

    /// 比較基準の更新。本体と同じ約定価格モデル・手数料・廃止の規則を使う（記録はしない）。
    fn update_benchmarks(&mut self, t: Timestamp) -> Result<()> {
        let prices = self.prices(t);
        let mut benches = std::mem::take(&mut self.benches);
        let result = (|| -> Result<()> {
            for b in benches.iter_mut() {
                if let Some((w, amount)) = b.resolve.take() {
                    let assets: Vec<Asset> = self
                        .catalog
                        .watchlist_at(&w, t)?
                        .into_iter()
                        .filter(|a| self.series.contains_key(a))
                        .collect();
                    let each = amount / Decimal::from(assets.len().max(1));
                    b.pending.extend(assets.into_iter().map(|a| (a, each)));
                }
                // 廃止の扱い
                let held: Vec<Asset> = b.portfolio.positions.keys().cloned().collect();
                for a in held {
                    match self.listing(&a, t) {
                        ListingStatus::Delisted { conversion_price } => {
                            if let Some(price) =
                                conversion_price.or_else(|| prices.get(&a).copied())
                            {
                                let q = b.portfolio.qty(&a);
                                // 換金割引（#15）も本体と同じく当てる
                                let price = match self.delist_haircut() {
                                    Some(x) => price * (Decimal::ONE - x),
                                    None => price,
                                };
                                b.portfolio.apply_sell(
                                    &a,
                                    q,
                                    price,
                                    Decimal::ZERO,
                                    "forced_conversion",
                                )?;
                            }
                        }
                        ListingStatus::DelistAnnounced { .. } => {
                            let q = b.portfolio.qty(&a);
                            let model = self.delist_model(&a)?;
                            let ctx = self.exec_ctx(&a, t, model)?;
                            let order = OrderRequest {
                                asset: a.clone(),
                                pair: self.pair(&a)?.to_string(),
                                side: Side::Sell,
                                size: OrderSize::BaseQty(q),
                            };
                            if let ExecOutcome::Filled(f) = BacktestExecutor.submit(&order, &ctx)? {
                                b.portfolio
                                    .apply_sell(&a, f.qty, f.price, f.fee_jpy, "sell")?;
                            }
                        }
                        _ => {}
                    }
                }
                // 未購入の銘柄を買う（次の足がなければ次の tick に持ち越す）
                // 同じ銘柄の買う予定は合算する（最小注文数量に届かない予算も、後の入金と合わせて買えるように）
                let mut pending: Vec<(Asset, Decimal)> = Vec::new();
                for (a, v) in std::mem::take(&mut b.pending) {
                    match pending.iter_mut().find(|(x, _)| *x == a) {
                        Some((_, total)) => *total += v,
                        None => pending.push((a, v)),
                    }
                }
                for (a, budget) in pending {
                    if budget <= Decimal::ZERO {
                        continue;
                    }
                    if !self.series.contains_key(&a) {
                        continue; // その取引所で扱っていない銘柄は対象外
                    }
                    match self.listing(&a, t) {
                        // 廃止発表済み・廃止なら恒久的に除外
                        ListingStatus::DelistAnnounced { .. } | ListingStatus::Delisted { .. } => {
                            continue;
                        }
                        _ => {}
                    }
                    // 本体と同じ購入可否の判定（市場イベントのルールは当てない）。一時的に買えない
                    // （停止中・上場前・足が足りない）なら次の tick に持ち越す。
                    if !self.tradable_for_benchmark(&a, t) {
                        b.pending.push((a, budget));
                        continue;
                    }
                    let model = self.cfg.exec_model.for_pair(self.pair(&a)?);
                    let ctx = self.exec_ctx(&a, t, model)?;
                    let budget = budget.min(b.portfolio.jpy);
                    if budget <= Decimal::ZERO {
                        continue;
                    }
                    let order = OrderRequest {
                        asset: a.clone(),
                        pair: self.pair(&a)?.to_string(),
                        side: Side::Buy,
                        size: OrderSize::QuoteBudget(budget),
                    };
                    match BacktestExecutor.submit(&order, &ctx)? {
                        ExecOutcome::Filled(f) => {
                            let before = b.portfolio.jpy;
                            b.portfolio.apply_buy(&a, f.qty, f.price, f.fee_jpy)?;
                            // 数量の刻みに切り捨てて使い切れなかった予算は、次の買いに持ち越す
                            // （本体の積立と同じく予算を捨てない）
                            let left = budget - (before - b.portfolio.jpy);
                            if left > Decimal::ZERO {
                                b.pending.push((a, left));
                            }
                        }
                        // 約定しなかった予算は捨てずに次の判断時刻へ持ち越す（入金のたびに合算して買い直す）
                        ExecOutcome::Rejected(_) => b.pending.push((a, budget)),
                    }
                }
            }
            Ok(())
        })();
        self.benches = benches;
        result
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::catalog::import;
    use crate::domain::{Interval, dec};
    use crate::execution::PriceModel;
    use crate::portfolio::Position;
    use crate::storage::candles::upsert_candles;
    use crate::strategy::hold::HoldStrategy;

    /// デモではストレスシナリオを受け付けない（#15）。
    #[test]
    fn scenario_is_rejected_in_paper() {
        let mut cfg = RunConfig {
            exchange: "ex".into(),
            interval: Interval::Day1,
            range: TimeRange::new(Timestamp(0), Timestamp(Interval::Day1.duration_ms())).unwrap(),
            watchlist: "main".into(),
            initial_jpy: dec("20000"),
            fee: FeeMode::Historical { fee_exchange: None },
            exec_model: ExecModel {
                default: PriceModel {
                    half_spread_rate: dec("0"),
                    slippage_rate: dec("0"),
                },
                per_pair: HashMap::new(),
                delist_slippage_rate: dec("0"),
            },
            sweep: None,
            yield_cfg: None,
            benchmarks: vec![],
            split_role: None,
            note: None,
            code_version: None,
            unsupported: vec![],
            parent_run_id: None,
            event_rule: None,
            anomaly_rule: None,
            tax: None,
            scenario: None,
            deposits: Vec::new(),
        };
        assert!(reject_scenario_in_paper(&cfg).is_ok());
        cfg.scenario = Some(ScenarioConfig {
            delist_haircut: Some(dec("0.1")),
            exchange_haircut: None,
        });
        let e = reject_scenario_in_paper(&cfg).unwrap_err();
        assert!(e.to_string().contains("バックテストでだけ"), "{e}");
    }

    const CATALOG: &str = r#"
[[exchanges]]
exchange = "ex"
name = "Test exchange"

[[assets]]
asset = "BTC"

[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.0001"
qty_step = "0.0001"

[[fee_schedules]]
exchange = "ex"
effective_from = "2023-01-01"
maker_rate = "0"
taker_rate = "0.001"

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2023-01-01"
fee_qty = "0.0006"

[[watchlists]]
name = "main"
members = [{ asset = "BTC", added_at = "2023-01-01" }]
"#;

    /// 端数の BTC を持った JPY 待機中の状態から移送しても、評価額は元手を下回らない。
    #[test]
    fn sweep_with_dust_keeps_base_capital() {
        let db = Db::open_in_memory().unwrap();
        import::import_str(db.conn(), CATALOG).unwrap();
        let t0 = Timestamp::parse("2024-01-01T00:00:00Z").unwrap();
        let candles: Vec<Candle> = (0..10)
            .map(|i| Candle {
                open_time: t0.plus_ms(i * Interval::Day1.duration_ms()),
                open: dec("10000000"),
                high: dec("10000000"),
                low: dec("10000000"),
                close: dec("10000000"),
                volume: dec("1"),
            })
            .collect();
        upsert_candles(
            db.conn(),
            "ex",
            "btc_jpy",
            Interval::Day1,
            &candles,
            "test",
            Timestamp(0),
        )
        .unwrap();
        let catalog = Catalog::load(db.conn()).unwrap();
        let cfg = RunConfig {
            exchange: "ex".into(),
            interval: Interval::Day1,
            range: TimeRange::new(
                t0.plus_ms(Interval::Day1.duration_ms()),
                t0.plus_ms(9 * Interval::Day1.duration_ms()),
            )
            .unwrap(),
            watchlist: "main".into(),
            initial_jpy: dec("20000"),
            fee: FeeMode::Historical { fee_exchange: None },
            exec_model: ExecModel {
                default: PriceModel {
                    half_spread_rate: dec("0.0005"),
                    slippage_rate: dec("0.0005"),
                },
                per_pair: HashMap::new(),
                delist_slippage_rate: dec("0.02"),
            },
            sweep: Some(SweepConfig {
                base_capital_jpy: dec("10000"),
                threshold_jpy: dec("1000"),
                min_transfer_btc: dec("0.0001"),
                destination: "external_wallet".into(),
                destination_label: "cold".into(),
            }),
            yield_cfg: None,
            benchmarks: vec![],
            split_role: None,
            note: None,
            code_version: None,
            unsupported: vec![],
            parent_run_id: None,
            event_rule: None,
            anomaly_rule: None,
            tax: None,
            scenario: None,
            deposits: Vec::new(),
        };
        let mut strategy = HoldStrategy::new("NONE");
        let mut runner = Runner::prepare(db.conn(), &catalog, &mut strategy, &cfg, true).unwrap();
        runner.run_id = recorder::insert_run(
            db.conn(),
            &RunRecord {
                mode: "backtest",
                exchange: "ex",
                watchlist_id: None,
                strategy: "test",
                params_json: "{}".into(),
                fee_mode: "historical",
                fee_exchange: None,
                fee_override_json: None,
                exec_model_json: "{}".into(),
                sweep_json: None,
                yield_json: None,
                event_rule_json: None,
                anomaly_rule_json: None,
                market_events_digest: None,
                tax_json: None,
                scenario_json: None,
                deposits_json: None,
                conditions_digest: None,
                initial_jpy: dec("20000"),
                code_version: None,
                data_from: cfg.range.from,
                data_to: cfg.range.to,
                interval: cfg.interval.as_str(),
                split_role: None,
                parent_run_id: None,
                note: None,
            },
        )
        .unwrap();
        // JPY 20,000 と、最小注文数量未満の端数 0.00005 BTC（500 円相当）
        runner.portfolio.jpy = dec("20000");
        runner.portfolio.positions.insert(
            BTC.to_string(),
            Position {
                qty: dec("0.00005"),
                avg_cost: dec("10000000"),
                ..Default::default()
            },
        );
        let t = t0.plus_ms(2 * Interval::Day1.duration_ms());
        let prices = runner.prices(t);
        assert!(
            runner
                .portfolio
                .sellable(&prices, |a| runner.sell_threshold(a))
                .is_empty(),
            "端数は売却対象外"
        );

        // ルールで見送った判断時刻（注文を出さない）では、買ってから移送する経路は使わない
        runner.sweep(t, false).unwrap();
        let count = |sql: &str| -> i64 { db.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT COUNT(*) FROM transfers"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM orders"), 0);

        runner.sweep(t, true).unwrap();

        let transfers: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM transfers", [], |r| r.get(0))
            .unwrap();
        assert_eq!(transfers, 1, "移送が行われる");
        let hot = runner.portfolio.hot_value(&runner.prices(t));
        assert!(hot >= dec("10000"), "移送後の評価額 {hot} が元手を下回った");
    }

    /// 乗り換えの売りで、刻み未満（最小注文数量以上）の端数が残っても、同じ判断時刻に買いへ進む。
    #[test]
    fn sub_step_remainder_does_not_block_the_switch_buy() {
        const CAT: &str = r#"
[[exchanges]]
exchange = "ex"
name = "Test exchange"

[[assets]]
asset = "BTC"
[[assets]]
asset = "ETH"

[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.0001"
qty_step = "0.0001"

# 刻みが最小注文数量より大きい
[[instruments]]
exchange = "ex"
pair = "eth_jpy"
base = "ETH"
min_order_qty = "0.0001"
qty_step = "0.001"

[[fee_schedules]]
exchange = "ex"
effective_from = "2023-01-01"
maker_rate = "0"
taker_rate = "0.001"

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2023-01-01" },
  { asset = "ETH", added_at = "2023-01-01" },
]
"#;
        let db = Db::open_in_memory().unwrap();
        import::import_str(db.conn(), CAT).unwrap();
        let day = Interval::Day1.duration_ms();
        let t0 = Timestamp::parse("2024-01-01T00:00:00Z").unwrap();
        for (pair, price) in [("btc_jpy", "10000000"), ("eth_jpy", "500000")] {
            let candles: Vec<Candle> = (0..10)
                .map(|i| Candle {
                    open_time: t0.plus_ms(i * day),
                    open: dec(price),
                    high: dec(price),
                    low: dec(price),
                    close: dec(price),
                    volume: dec("1"),
                })
                .collect();
            upsert_candles(
                db.conn(),
                "ex",
                pair,
                Interval::Day1,
                &candles,
                "test",
                Timestamp(0),
            )
            .unwrap();
        }
        let catalog = Catalog::load(db.conn()).unwrap();
        let cfg = RunConfig {
            exchange: "ex".into(),
            interval: Interval::Day1,
            range: TimeRange::new(t0.plus_ms(day), t0.plus_ms(9 * day)).unwrap(),
            watchlist: "main".into(),
            initial_jpy: dec("10000"),
            fee: FeeMode::Historical { fee_exchange: None },
            exec_model: ExecModel {
                default: PriceModel {
                    half_spread_rate: dec("0"),
                    slippage_rate: dec("0"),
                },
                per_pair: HashMap::new(),
                delist_slippage_rate: dec("0"),
            },
            sweep: None,
            yield_cfg: None,
            benchmarks: vec![],
            split_role: None,
            note: None,
            code_version: None,
            unsupported: vec![],
            parent_run_id: None,
            event_rule: None,
            anomaly_rule: None,
            tax: None,
            scenario: None,
            deposits: Vec::new(),
        };
        let mut strategy = HoldStrategy::new("BTC");
        let mut runner = Runner::prepare(db.conn(), &catalog, &mut strategy, &cfg, true).unwrap();
        runner.run_id = recorder::insert_run(
            db.conn(),
            &RunRecord {
                mode: "backtest",
                exchange: "ex",
                watchlist_id: Some(runner.watchlist_id),
                strategy: "test",
                params_json: "{}".into(),
                fee_mode: "historical",
                fee_exchange: None,
                fee_override_json: None,
                exec_model_json: "{}".into(),
                sweep_json: None,
                yield_json: None,
                event_rule_json: None,
                anomaly_rule_json: None,
                market_events_digest: None,
                tax_json: None,
                scenario_json: None,
                deposits_json: None,
                conditions_digest: None,
                initial_jpy: dec("10000"),
                code_version: None,
                data_from: cfg.range.from,
                data_to: cfg.range.to,
                interval: cfg.interval.as_str(),
                split_role: None,
                parent_run_id: None,
                note: None,
            },
        )
        .unwrap();
        for b in &runner.benches {
            recorder::insert_benchmark(db.conn(), runner.run_id, &b.name, &serde_json::json!({}))
                .unwrap();
        }
        // ETH 0.0105: 売りは刻み 0.001 に切り捨てて 0.010、0.0005 が残る（最小注文数量以上・刻み未満）
        runner.portfolio.jpy = Decimal::ZERO;
        runner.portfolio.positions.insert(
            "ETH".to_string(),
            Position {
                qty: dec("0.0105"),
                avg_cost: dec("500000"),
                ..Default::default()
            },
        );
        runner.tick(t0.plus_ms(2 * day)).unwrap();
        assert_eq!(runner.portfolio.qty("ETH"), dec("0.0005"));
        assert!(
            runner.portfolio.qty(BTC) > Decimal::ZERO,
            "売りの後、同じ判断時刻に BTC を買う"
        );
    }

    #[test]
    fn sell_threshold_accounts_for_qty_step() {
        use super::sell_threshold_of as th;
        let d = |x: &str| Some(dec(x));
        // 刻みが最小注文数量より大きい: 1 刻み未満は売れない
        assert_eq!(th(d("0.0001"), d("0.001")), d("0.001"));
        // 最小注文数量が刻みの倍数でない: 切り上げた刻みの倍数
        assert_eq!(th(d("0.00015"), d("0.0001")), d("0.0002"));
        // 最小注文数量が刻みの倍数
        assert_eq!(th(d("0.0003"), d("0.0001")), d("0.0003"));
        // 最小注文数量が未登録でも、1 刻み未満は売れない
        assert_eq!(th(None, d("0.0001")), d("0.0001"));
        // 刻みが未登録なら最小注文数量のまま
        assert_eq!(th(d("0.0001"), None), d("0.0001"));
        assert_eq!(th(None, None), None);
    }
}
