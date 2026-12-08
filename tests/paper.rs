//! デモ執行（paper モード）の結合テスト（ネットワークを使わない）。
//!
//! 架空の時刻源・ローソク足の取得元・板の取得元を使う。取引所 `ex` と手数料はテスト用の架空の値。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec, parse_dec};
use crypto_analyzer::engine::{
    AnomalyRule, Clock, EventRule, EventRuleMode, ExecModel, FeeMode, PaperOptions, RunConfig,
    run_paper,
};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::market_data::CandleSource;
use crypto_analyzer::market_data::book::{BookLevel, BookSource, OrderBook};
use crypto_analyzer::report;
use crypto_analyzer::storage::Db;
use crypto_analyzer::strategy::hold::HoldStrategy;
use crypto_analyzer::strategy::{CostView, Decision, HoldingView, MarketView, Strategy, Target};
use crypto_analyzer::{Error, Result};

const HOUR: i64 = 3_600_000;

const CATALOG: &str = r#"
[[exchanges]]
exchange = "ex"
name = "Test exchange"

[[assets]]
asset = "BTC"
[[assets]]
asset = "ETH"

[[instruments]]
exchange = "ex"
pair = "eth_jpy"
base = "ETH"
min_order_qty = "0.0001"
qty_step = "0.0001"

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

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2023-01-01" },
  { asset = "ETH", added_at = "2023-01-01" },
]
"#;

fn t0() -> Timestamp {
    Timestamp::parse("2024-06-01T00:00:00Z").unwrap()
}

/// 判断時刻 k（k 本目の 1 時間足の確定時刻）。
fn tick(k: i64) -> Timestamp {
    t0().plus_ms(k * HOUR)
}

/// 1 時間足を、確定済みとして見える分だけ返す取得元。`available` は見えている最後の確定時刻。
struct FakeCandles {
    available: Rc<Cell<Timestamp>>,
    /// 現在の判断時刻（この時刻に始まる形成中の足も返す）。
    now: Rc<Cell<Timestamp>>,
    fails: Rc<Cell<u32>>,
    /// このペアの取得は常に失敗させる。
    fail_pair: Rc<RefCell<Option<String>>>,
    /// 取得の回数。`stop_on_fetch` 回目の取得で中断の合図を立てる。
    fetches: Rc<Cell<usize>>,
    stop_on_fetch: Option<(usize, Arc<AtomicBool>)>,
    /// 返さない足（足の欠けを再現する）の、最新の確定済みの足から数えた位置（0 が最新）。
    gaps: Vec<i64>,
    /// `gaps` を当てる最初の判断時刻（None なら常に当てる）。
    gaps_from: Option<Timestamp>,
}

impl CandleSource for FakeCandles {
    fn exchange(&self) -> &str {
        "ex"
    }
    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
        self.fetches.set(self.fetches.get() + 1);
        if let Some((n, stop)) = &self.stop_on_fetch
            && self.fetches.get() >= *n
        {
            stop.store(true, Ordering::SeqCst);
        }
        if self.fail_pair.borrow().as_deref() == Some(pair) {
            return Err(Error::Fetch(format!("{pair} の取得の失敗（テスト）")));
        }
        if self.fails.get() > 0 {
            self.fails.set(self.fails.get() - 1);
            return Err(Error::Fetch("一時的な通信の失敗（テスト）".into()));
        }
        // 確定済みの足に加えて、現在の判断時刻に始まる形成中の足も返す（engine が捨てるはず）
        let last_open = self.available.get();
        let forming = self.now.get();
        Ok((-48..=0)
            .filter(|i| {
                self.gaps_from.is_some_and(|g| self.now.get() < g) || !self.gaps.contains(&-i)
            })
            .map(|i| last_open.plus_ms(i * HOUR))
            .chain(std::iter::once(forming))
            .map(|open_time| {
                let i = (open_time.ms() - last_open.ms()) / HOUR;
                let p = dec("10000000") + Decimal::from(i * 1000);
                Candle {
                    open_time,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: dec("1"),
                }
            })
            .filter(|c| range.contains(c.open_time) && interval == Interval::Hour1)
            .collect())
    }
}

/// 最良売り気配 1,000 万円から 1 万円刻みで 0.002 ずつ並ぶ板。買い気配の各段の数量は `bid_qty`。
struct FakeBooks {
    calls: Rc<Cell<usize>>,
    bid_qty: Rc<Cell<Decimal>>,
    /// 板の取得を失敗させる。
    fail: Rc<Cell<bool>>,
    /// 同じ DB ファイルへの別の接続。取得のたびに書き込みを始められるか（ロックがないか）を確かめる。
    probe: Rc<RefCell<Option<rusqlite::Connection>>>,
    /// 取得中に DB の書き込みロックが取られていた回数。
    locked: Rc<Cell<usize>>,
    /// 実行のロックを確かめる DB のファイル（#32）。取得のたびに、running のデモの実行のロックを試す。
    lock_db: Rc<RefCell<Option<std::path::PathBuf>>>,
    /// (確かめた実行の数, ロックが取れてしまった（守られていない）実行の数)
    unlocked: Rc<Cell<(usize, usize)>>,
    /// この回数目の取得で中断の合図を立てる。
    stop_on_book: Option<(usize, Arc<AtomicBool>)>,
}

impl BookSource for FakeBooks {
    fn exchange(&self) -> &str {
        "ex"
    }
    fn order_book(&self, pair: &str) -> Result<OrderBook> {
        self.calls.set(self.calls.get() + 1);
        if let Some((n, stop)) = &self.stop_on_book
            && self.calls.get() >= *n
        {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(c) = self.probe.borrow().as_ref()
            && c.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_err()
        {
            self.locked.set(self.locked.get() + 1);
        }
        if let Some(db) = self.lock_db.borrow().as_ref() {
            let conn = rusqlite::Connection::open(db).unwrap();
            let mut stmt = conn
                .prepare("SELECT run_id FROM runs WHERE mode = 'paper' AND status = 'running'")
                .unwrap();
            let ids: Vec<i64> = stmt
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let canonical = crypto_analyzer::daemon::canonical_path(db).unwrap();
            let (mut checked, mut free) = self.unlocked.get();
            for id in ids {
                checked += 1;
                let path = crypto_analyzer::daemon::run_lock_path(&canonical, id);
                if crypto_analyzer::daemon::try_lock_exclusive(&path)
                    .unwrap()
                    .is_some()
                {
                    free += 1;
                }
            }
            self.unlocked.set((checked, free));
        }
        if self.fail.get() {
            return Err(Error::Fetch(format!("{pair} の板の取得の失敗（テスト）")));
        }
        let lv = |p: i64, q: Decimal| BookLevel {
            price: Decimal::from(p),
            qty: q,
        };
        let bid = self.bid_qty.get();
        OrderBook::new(
            "ex",
            pair,
            Timestamp(1_717_200_000_000 + self.calls.get() as i64),
            (0..10)
                .map(|i| lv(10_000_000 + i * 10_000, dec("0.002")))
                .collect(),
            (0..10).map(|i| lv(9_990_000 - i * 10_000, bid)).collect(),
        )
    }
}

/// 決めた判断時刻を順に返す時刻源。返すたびに、その時刻の足が見えるようにする（`hide` の時刻は見せない）。
/// `stop_after` 回返したら中断の合図を立てる。
struct ScriptClock {
    ticks: Vec<Timestamp>,
    pos: usize,
    available: Rc<Cell<Timestamp>>,
    now: Rc<Cell<Timestamp>>,
    hide: Option<Timestamp>,
    stop: Arc<AtomicBool>,
    stop_after: Option<usize>,
}

impl Clock for ScriptClock {
    fn next_tick(&mut self) -> Option<Timestamp> {
        if self.stop_after.is_some_and(|n| self.pos >= n) {
            self.stop.store(true, Ordering::SeqCst);
        }
        let t = *self.ticks.get(self.pos)?;
        self.pos += 1;
        self.now.set(t);
        if self.hide != Some(t) {
            // 確定時刻 t の足（開始時刻 t − 1 時間）まで見えるようにする
            self.available.set(t.plus_ms(-HOUR));
        }
        Some(t)
    }
}

fn config() -> RunConfig {
    RunConfig {
        exchange: "ex".into(),
        interval: Interval::Hour1,
        range: TimeRange::new(tick(0), tick(100)).unwrap(),
        watchlist: "main".into(),
        initial_jpy: dec("40000"),
        fee: FeeMode::Historical { fee_exchange: None },
        exec_model: ExecModel {
            default: PriceModel {
                half_spread_rate: dec("0.0005"),
                slippage_rate: dec("0.0005"),
            },
            per_pair: HashMap::new(),
            delist_slippage_rate: dec("0.02"),
        },
        sweep: None,
        yield_cfg: None,
        benchmarks: vec!["cash".into()],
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
    }
}

struct Fixture {
    db: Db,
    catalog: Catalog,
    available: Rc<Cell<Timestamp>>,
    now: Rc<Cell<Timestamp>>,
    fails: Rc<Cell<u32>>,
    fail_pair: Rc<RefCell<Option<String>>>,
    calls: Rc<Cell<usize>>,
    bid_qty: Rc<Cell<Decimal>>,
    fail_books: Rc<Cell<bool>>,
    /// ローソク足の取得の回数（取得元への問い合わせ）。
    fetches: Rc<Cell<usize>>,
    probe: Rc<RefCell<Option<rusqlite::Connection>>>,
    locked: Rc<Cell<usize>>,
    lock_db: Rc<RefCell<Option<std::path::PathBuf>>>,
    unlocked: Rc<Cell<(usize, usize)>>,
    stop: Arc<AtomicBool>,
}

fn fixture() -> Fixture {
    fixture_with(Db::open_in_memory().unwrap())
}

fn fixture_with(db: Db) -> Fixture {
    import::import_str(db.conn(), CATALOG).unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    Fixture {
        db,
        catalog,
        available: Rc::new(Cell::new(tick(0))),
        now: Rc::new(Cell::new(tick(0))),
        fails: Rc::new(Cell::new(0)),
        fail_pair: Rc::new(RefCell::new(None)),
        calls: Rc::new(Cell::new(0)),
        bid_qty: Rc::new(Cell::new(dec("0.002"))),
        fail_books: Rc::new(Cell::new(false)),
        fetches: Rc::new(Cell::new(0)),
        probe: Rc::new(RefCell::new(None)),
        locked: Rc::new(Cell::new(0)),
        lock_db: Rc::new(RefCell::new(None)),
        unlocked: Rc::new(Cell::new((0, 0))),
        stop: Arc::new(AtomicBool::new(false)),
    }
}

/// テストごとに変える実行の条件。
struct Opts {
    ticks: Vec<Timestamp>,
    hide: Option<Timestamp>,
    stop_after: Option<usize>,
    stop_on_fetch: Option<usize>,
    stop_on_book: Option<usize>,
    retries: u32,
    max_ticks: Option<usize>,
    snapshot_levels: usize,
    books_exchange: &'static str,
    /// 時刻源を渡さず、実時間の時刻源を使う（起動時の取得を通す）。
    realtime: bool,
    /// 異常な値動きの検出ルール。
    anomaly: Option<AnomalyRule>,
    /// 予定イベントのルール。
    event_rule: Option<EventRule>,
    /// 取得元が返さない足（`FakeCandles::gaps`）と、それを当てる最初の判断時刻。
    gaps: Vec<i64>,
    gaps_from: Option<Timestamp>,
    /// 比較基準と期間の終わりを置き換える（再開のテスト用）。
    benchmarks: Option<Vec<String>>,
    range_to: Option<Timestamp>,
    /// 実行の登録の直後に呼ぶ（#31。ロックと状態ファイル）。
    on_started: Option<Box<dyn FnMut(i64) -> Result<()>>>,
}

impl Opts {
    fn new(ticks: Vec<Timestamp>) -> Self {
        Opts {
            ticks,
            hide: None,
            stop_after: None,
            stop_on_fetch: None,
            stop_on_book: None,
            retries: 0,
            max_ticks: None,
            snapshot_levels: 5,
            books_exchange: "ex",
            realtime: false,
            anomaly: None,
            event_rule: None,
            gaps: vec![],
            gaps_from: None,
            benchmarks: None,
            range_to: None,
            on_started: None,
        }
    }
}

/// 取引所の名前を差し替えた板の取得元（取引所の照合のテスト用）。
struct Renamed(&'static str, FakeBooks);

impl BookSource for Renamed {
    fn exchange(&self) -> &str {
        self.0
    }
    fn order_book(&self, pair: &str) -> Result<OrderBook> {
        self.1.order_book(pair)
    }
}

fn try_run_with(
    f: &Fixture,
    strategy: &mut dyn Strategy,
    o: Opts,
) -> Result<crypto_analyzer::engine::RunResult> {
    try_run_inner(f, strategy, o, None)
}

/// 中断した実行を再開する（#17）。
fn try_resume_with(
    f: &Fixture,
    strategy: &mut dyn Strategy,
    o: Opts,
    run_id: i64,
    force_running: bool,
) -> Result<crypto_analyzer::engine::RunResult> {
    try_run_inner(
        f,
        strategy,
        o,
        Some(crypto_analyzer::engine::ResumeOptions {
            run_id,
            force_running,
        }),
    )
}

fn try_run_inner(
    f: &Fixture,
    strategy: &mut dyn Strategy,
    o: Opts,
    resume: Option<crypto_analyzer::engine::ResumeOptions>,
) -> Result<crypto_analyzer::engine::RunResult> {
    let candles = FakeCandles {
        available: f.available.clone(),
        now: f.now.clone(),
        fails: f.fails.clone(),
        fail_pair: f.fail_pair.clone(),
        fetches: f.fetches.clone(),
        stop_on_fetch: o.stop_on_fetch.map(|n| (n, f.stop.clone())),
        gaps: o.gaps.clone(),
        gaps_from: o.gaps_from,
    };
    let clock = ScriptClock {
        ticks: o.ticks,
        pos: 0,
        available: f.available.clone(),
        now: f.now.clone(),
        hide: o.hide,
        stop: f.stop.clone(),
        stop_after: o.stop_after,
    };
    let books = FakeBooks {
        calls: f.calls.clone(),
        bid_qty: f.bid_qty.clone(),
        fail: f.fail_books.clone(),
        probe: f.probe.clone(),
        locked: f.locked.clone(),
        lock_db: f.lock_db.clone(),
        unlocked: f.unlocked.clone(),
        stop_on_book: o.stop_on_book.map(|n| (n, f.stop.clone())),
    };
    let base = config();
    let cfg = RunConfig {
        anomaly_rule: o.anomaly.clone(),
        event_rule: o.event_rule.clone(),
        benchmarks: o.benchmarks.clone().unwrap_or(base.benchmarks.clone()),
        range: TimeRange::new(base.range.from, o.range_to.unwrap_or(base.range.to)).unwrap(),
        ..base
    };
    let opts = PaperOptions {
        candles: &candles,
        books: Box::new(Renamed(o.books_exchange, books)),
        clock: if o.realtime {
            None
        } else {
            Some(Box::new(clock))
        },
        stop: f.stop.clone(),
        settle: Duration::ZERO,
        retries: o.retries,
        retry_wait: Duration::ZERO,
        max_ticks: o.max_ticks,
        snapshot_levels: o.snapshot_levels,
        on_started: o.on_started,
    };
    match resume {
        None => run_paper(&f.db, &f.catalog, strategy, &cfg, opts),
        Some(r) => {
            crypto_analyzer::engine::resume_paper(&f.db, &f.catalog, strategy, &cfg, opts, r)
        }
    }
}

fn run(
    f: &Fixture,
    ticks: Vec<Timestamp>,
    hide: Option<Timestamp>,
    stop_after: Option<usize>,
    retries: u32,
) -> crypto_analyzer::engine::RunResult {
    let mut s = HoldStrategy::new("BTC");
    try_run_with(
        f,
        &mut s,
        Opts {
            hide,
            stop_after,
            retries,
            ..Opts::new(ticks)
        },
    )
    .unwrap()
}

/// `switch_at` より前は BTC、以降は ETH を保有したがる戦略。
struct Switch {
    switch_at: Timestamp,
}

impl Strategy for Switch {
    fn name(&self) -> &str {
        "switch"
    }
    fn params(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    fn decide(&mut self, m: &MarketView, _h: &HoldingView, _c: &CostView) -> Decision {
        let a = if m.now() < self.switch_at {
            "BTC"
        } else {
            "ETH"
        };
        Decision {
            target: Target::Hold {
                asset: a.into(),
                use_yield: false,
            },
            scores: serde_json::json!({}),
            reason: "switch".into(),
        }
    }
}

fn count(db: &Db, sql: &str) -> i64 {
    db.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// テスト用の一時ファイル・ディレクトリを、スコープを抜けるとき（テストが失敗したときも）消す。
struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = std::fs::remove_dir_all(&self.0);
        } else {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[test]
fn paper_run_fills_on_the_book_and_records_snapshots() {
    let f = fixture();
    let r = run(&f, vec![tick(1), tick(2), tick(3)], None, None, 0);
    assert_eq!((r.ticks, r.skipped, r.status), (3, 0, "finished"));

    let (mode, status): (String, String) =
        f.db.conn()
            .query_row(
                "SELECT mode, status FROM runs WHERE run_id = ?1",
                [r.run_id],
                |x| Ok((x.get(0)?, x.get(1)?)),
            )
            .unwrap();
    assert_eq!((mode.as_str(), status.as_str()), ("paper", "finished"));

    // 最初の判断で 1 回だけ買う。板の 1 段目 0.002 BTC（1,000 万円）と 2 段目 0.0019 BTC（1,001 万円）
    let (qty, price, ref_price, fee): (String, String, String, String) =
        f.db.conn()
            .query_row(
                "SELECT qty, price, ref_price, fee_jpy FROM fills",
                [],
                |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)),
            )
            .unwrap();
    let (qty, price) = (parse_dec(&qty).unwrap(), parse_dec(&price).unwrap());
    assert_eq!(qty, dec("0.0039"));
    assert_eq!(parse_dec(&ref_price).unwrap(), dec("10000000"));
    let notional = dec("20000") + dec("0.0019") * dec("10010000");
    assert_eq!((price * qty).round_dp(6), notional);
    assert!(price * qty + parse_dec(&fee).unwrap() <= dec("40000"));

    // 約定 1 件に板 1 件（上位 5 段）
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM book_snapshots"), 1);
    let asks: String =
        f.db.conn()
            .query_row("SELECT asks_json FROM book_snapshots", [], |x| x.get(0))
            .unwrap();
    assert_eq!(OrderBook::levels_from_json(&asks).unwrap().len(), 5);
    // 板は判断時刻ごとに、売買しうるペア（BTC・ETH）の分を先に取得する: 3 回 × 2 ペア
    assert_eq!(f.calls.get(), 6);

    // 判断時刻ごとに残高を記録し、形成中の足は保存しない
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM equity_snapshots"), 3);
    let max_open: i64 =
        f.db.conn()
            .query_row("SELECT MAX(open_time) FROM candles", [], |x| x.get(0))
            .unwrap();
    assert_eq!(max_open, tick(2).ms());

    // 記録した板の集計
    let st = report::book::book_stats(f.db.conn(), "ex", "btc_jpy", dec("20000")).unwrap();
    assert_eq!(st.snapshots, 1);
    let hs = st.half_spread.unwrap();
    assert_eq!(hs.median, dec("5000") / dec("9995000"));
    // 2 万円の買いは 1 段目 0.002 BTC でちょうど消化できるので滑りは 0
    assert_eq!(st.buy_slippage.unwrap().median, Decimal::ZERO);
    let text = report::book::book_stats_text(&st);
    assert!(text.contains("ex btc_jpy の板: 1 件"), "{text}");
}

#[test]
fn missing_candles_skip_the_tick_after_retries() {
    let f = fixture();
    // 2 回目の判断時刻の足がいつまでも出ない
    let r = run(&f, vec![tick(1), tick(2), tick(3)], Some(tick(2)), None, 2);
    assert_eq!((r.ticks, r.skipped), (2, 1));
    let ts: Vec<i64> = {
        let mut stmt =
            f.db.conn()
                .prepare("SELECT ts FROM equity_snapshots ORDER BY ts")
                .unwrap();
        stmt.query_map([], |x| x.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(ts, vec![tick(1).ms(), tick(3).ms()]);
}

#[test]
fn transient_fetch_errors_are_retried() {
    let f = fixture();
    f.fails.set(2);
    let r = run(&f, vec![tick(1)], None, None, 3);
    assert_eq!((r.ticks, r.skipped), (1, 0));
}

#[test]
fn stop_signal_aborts_the_run() {
    let f = fixture();
    let r = run(&f, vec![tick(1), tick(2), tick(3)], None, Some(1), 0);
    assert_eq!((r.ticks, r.status), (1, "aborted"));
    let status: String =
        f.db.conn()
            .query_row(
                "SELECT status FROM runs WHERE run_id = ?1",
                [r.run_id],
                |x| x.get(0),
            )
            .unwrap();
    assert_eq!(status, "aborted");
}

#[test]
fn partial_sell_defers_the_switch_buy() {
    let f = fixture();
    // 買い気配は各段 0.0001 しかない（10 段で 0.001）ので、0.0039 BTC の売りは一部しか約定しない
    f.bid_qty.set(dec("0.0001"));
    let mut s = Switch { switch_at: tick(2) };
    let r = try_run_with(&f, &mut s, Opts::new(vec![tick(1), tick(2)])).unwrap();
    assert_eq!(r.ticks, 2);
    let sides: Vec<(String, String, String)> = {
        let mut stmt =
            f.db.conn()
                .prepare("SELECT pair, side, qty FROM fills ORDER BY fill_id")
                .unwrap();
        stmt.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    // 1 回目に BTC を買い、2 回目は 0.001 BTC だけ売れて ETH は買わない
    assert_eq!(sides.len(), 2, "{sides:?}");
    assert_eq!(
        (sides[1].0.as_str(), sides[1].1.as_str()),
        ("btc_jpy", "sell")
    );
    assert_eq!(parse_dec(&sides[1].2).unwrap(), dec("0.001"));
    // 約定には根拠にした板が結び付く
    assert_eq!(
        count(
            &f.db,
            "SELECT COUNT(*) FROM fills f JOIN book_snapshots b ON b.snapshot_id = f.book_snapshot_id"
        ),
        2
    );
}

#[test]
fn failed_fetch_of_another_asset_does_not_block_the_tick() {
    let f = fixture();
    *f.fail_pair.borrow_mut() = Some("eth_jpy".into());
    // ETH の足が取れなくても、BTC が揃えば判断する（ETH は購入対象にしない）
    let mut s = Switch { switch_at: tick(1) };
    let r = try_run_with(&f, &mut s, Opts::new(vec![tick(1)])).unwrap();
    assert_eq!((r.ticks, r.skipped), (1, 0));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM fills"), 0);
    let universe: String =
        f.db.conn()
            .query_row("SELECT universe_json FROM decisions", [], |x| x.get(0))
            .unwrap();
    assert_eq!(universe, r#"["BTC"]"#);
}

#[test]
fn stored_forming_candle_does_not_hide_the_tick() {
    use crypto_analyzer::storage::candles::upsert_candles;
    let f = fixture();
    // CSV の末尾などで、判断時刻 tick(1) に始まる形成中の足が DB に入っている
    let forming = Candle {
        open_time: tick(1),
        open: dec("1"),
        high: dec("1"),
        low: dec("1"),
        close: dec("1"),
        volume: dec("1"),
    };
    upsert_candles(
        f.db.conn(),
        "ex",
        "btc_jpy",
        Interval::Hour1,
        &[forming],
        "csv",
        Timestamp(0),
    )
    .unwrap();
    let r = run(&f, vec![tick(1)], None, None, 0);
    assert_eq!((r.ticks, r.skipped), (1, 0));
}

#[test]
fn stop_while_waiting_for_data_is_not_counted_as_skipped() {
    let f = fixture();
    let mut s = HoldStrategy::new("BTC");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            // tick(2) の足が出ないまま待っている間（3 回目の取得）に中断の合図
            hide: Some(tick(2)),
            retries: 5,
            stop_on_fetch: Some(3),
            ..Opts::new(vec![tick(1), tick(2), tick(3)])
        },
    )
    .unwrap();
    assert_eq!((r.ticks, r.skipped, r.status), (1, 0, "aborted"));
}

#[test]
fn invalid_options_are_rejected() {
    let f = fixture();
    let mut s = HoldStrategy::new("BTC");
    let e = try_run_with(
        &f,
        &mut s,
        Opts {
            books_exchange: "other",
            ..Opts::new(vec![tick(1)])
        },
    )
    .unwrap_err();
    assert!(e.to_string().contains("一致しません"), "{e}");
    for o in [
        Opts {
            max_ticks: Some(0),
            ..Opts::new(vec![tick(1)])
        },
        Opts {
            snapshot_levels: 0,
            ..Opts::new(vec![tick(1)])
        },
    ] {
        assert!(try_run_with(&f, &mut s, o).is_err());
    }
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM runs"), 0);
}

#[test]
fn stop_before_startup_fetch_does_not_fetch() {
    let f = fixture();
    f.stop.store(true, Ordering::SeqCst);
    let mut s = HoldStrategy::new("BTC");
    let e = try_run_with(
        &f,
        &mut s,
        Opts {
            realtime: true,
            retries: 3,
            ..Opts::new(vec![])
        },
    )
    .unwrap_err();
    assert!(e.to_string().contains("中断"), "{e}");
    // 取得していないので足は保存されず、実行も登録されない
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM candles"), 0);
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM runs"), 0);
}

#[test]
fn unreadable_stored_candle_fails_the_run_instead_of_skipping() {
    let f = fixture();
    // 解釈できない値の行。実行の準備は期間の開始の 2 本前から読み、判断時刻 tick(0) の取り直しは
    // 3 本前から読むので、開始時刻 tick(-3) の行は取り直しでだけ読む。
    // （準備で必要な 1 本は tick(-1) の正常な行でそろうので、準備では古い足を遡って読まない）
    // どちらも保存元が違う確定済みの行（確定後に保存）なので、取得した足で上書きされない
    f.db.conn()
        .execute_batch(&format!(
            "INSERT INTO candles (exchange, pair, interval, open_time, open, high, low, close, volume, source, fetched_at)
             VALUES ('ex', 'btc_jpy', '1hour', {bad}, 'x', 'x', 'x', 'x', 'x', 'test', {at}),
                    ('ex', 'btc_jpy', '1hour', {ok}, '1', '1', '1', '1', '1', 'test', {at});",
            bad = tick(-3).ms(),
            ok = tick(-1).ms(),
            at = tick(50).ms()
        ))
        .unwrap();
    let mut s = HoldStrategy::new("BTC");
    let e = try_run_with(
        &f,
        &mut s,
        Opts {
            retries: 3,
            ..Opts::new(vec![tick(0)])
        },
    )
    .unwrap_err();
    assert!(e.to_string().contains("解釈できません"), "{e}");
    let status: String =
        f.db.conn()
            .query_row("SELECT status FROM runs", [], |x| x.get(0))
            .unwrap();
    assert_eq!(status, "failed");
    // 失敗の理由を記録し、report に示す（#17）
    let reason: Option<String> =
        f.db.conn()
            .query_row("SELECT failure_reason FROM runs", [], |x| x.get(0))
            .unwrap();
    assert!(reason.is_some_and(|r| !r.is_empty()));
}

fn candle_at(open_time: Timestamp, price: &str) -> Candle {
    Candle {
        open_time,
        open: dec(price),
        high: dec(price),
        low: dec(price),
        close: dec(price),
        volume: dec("1"),
    }
}

fn stored(db: &Db, pair: &str, open_time: Timestamp) -> (String, String) {
    db.conn()
        .query_row(
            "SELECT close, source FROM candles WHERE pair = ?1 AND open_time = ?2",
            rusqlite::params![pair, open_time.ms()],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap()
}

#[test]
fn refresh_keeps_imported_closed_candles_but_replaces_forming_ones() {
    use crypto_analyzer::storage::candles::upsert_candles;
    let f = fixture();
    // BTC: 確定後に CSV で取り込んだ足（tick(1) に確定、取り込みは tick(5)）
    upsert_candles(
        f.db.conn(),
        "ex",
        "btc_jpy",
        Interval::Hour1,
        &[candle_at(tick(0), "12345")],
        "csv",
        tick(5),
    )
    .unwrap();
    // ETH: 形成中に CSV で取り込んだ足（tick(1) に確定、取り込みは確定前）
    upsert_candles(
        f.db.conn(),
        "ex",
        "eth_jpy",
        Interval::Hour1,
        &[candle_at(tick(0), "1")],
        "csv",
        tick(0).plus_ms(HOUR / 2),
    )
    .unwrap();
    let r = run(&f, vec![tick(1)], None, None, 0);
    assert_eq!((r.ticks, r.skipped), (1, 0));
    // 確定済みの取り込み値は残し、形成中だった値は取引所の確定値で置き換える
    assert_eq!(
        stored(&f.db, "btc_jpy", tick(0)),
        ("12345".into(), "csv".into())
    );
    assert_eq!(
        stored(&f.db, "eth_jpy", tick(0)),
        ("10000000".into(), "ex_paper".into())
    );
}

#[test]
fn books_are_fetched_outside_the_write_transaction() {
    let path = std::env::temp_dir().join(format!(
        "crypto-analyzer-paper-lock-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let _cleanup = [
        RemoveOnDrop(path.clone()),
        RemoveOnDrop(path.with_extension("sqlite-wal")),
        RemoveOnDrop(path.with_extension("sqlite-shm")),
    ];
    let f = fixture_with(Db::open(&path).unwrap());
    let probe = rusqlite::Connection::open(&path).unwrap();
    probe.busy_timeout(Duration::ZERO).unwrap();
    *f.probe.borrow_mut() = Some(probe);
    let r = run(&f, vec![tick(1), tick(2)], None, None, 0);
    assert_eq!((r.ticks, r.status), (2, "finished"));
    assert!(f.calls.get() > 0);
    // 板の取得中に、DB の書き込みロックを持っていない
    assert_eq!(f.locked.get(), 0);
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM fills"), 1);
    f.probe.borrow_mut().take();
    drop(f);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn failed_book_fetch_rejects_the_order_without_failing_the_run() {
    let f = fixture();
    f.fail_books.set(true);
    let r = run(&f, vec![tick(1)], None, None, 0);
    assert_eq!((r.ticks, r.status), (1, "finished"));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM fills"), 0);
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM book_snapshots"), 0);
    let reason: String =
        f.db.conn()
            .query_row("SELECT reject_reason FROM orders", [], |x| x.get(0))
            .unwrap();
    assert!(reason.contains("板を取得できませんでした"), "{reason}");
}

#[test]
fn ticks_after_the_configured_range_end_the_run() {
    let f = fixture();
    // 設定の期間は tick(100) まで。外から渡した時刻源が期間外の判断時刻を返しても扱わない
    let r = run(&f, vec![tick(1), tick(101), tick(102)], None, None, 0);
    assert_eq!((r.ticks, r.skipped, r.status), (1, 0, "finished"));
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM decisions"), 1);
}

#[test]
fn refresh_does_not_overwrite_candles_saved_by_fetch() {
    use crypto_analyzer::storage::candles::upsert_candles;
    let f = fixture();
    // `fetch` コマンドで保存した確定済みの足（保存元 ex_public、確定後に保存）
    upsert_candles(
        f.db.conn(),
        "ex",
        "btc_jpy",
        Interval::Hour1,
        &[candle_at(tick(0), "12345")],
        "ex_public",
        tick(5),
    )
    .unwrap();
    let r = run(&f, vec![tick(1)], None, None, 0);
    assert_eq!(r.ticks, 1);
    assert_eq!(
        stored(&f.db, "btc_jpy", tick(0)),
        ("12345".into(), "ex_public".into())
    );
    // デモが保存した足は別の保存元になる
    assert_eq!(stored(&f.db, "btc_jpy", tick(-1)).1, "ex_paper".to_string());
}

#[test]
fn only_books_of_filled_orders_are_recorded_and_counted() {
    let f = fixture();
    // 買い気配がない: 1 回目の BTC の買いは約定し、2 回目の乗り換えの売りは約定しない
    f.bid_qty.set(Decimal::ZERO);
    let mut s = Switch { switch_at: tick(2) };
    let r = try_run_with(&f, &mut s, Opts::new(vec![tick(1), tick(2)])).unwrap();
    assert_eq!(r.ticks, 2);
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM orders"), 2);
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM fills"), 1);
    // 約定しなかった売りの板は記録しない
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM book_snapshots"), 1);

    // 約定に結び付かない板（以前の実行で記録されたものなど）は集計に含めない
    let book = OrderBook::new(
        "ex",
        "btc_jpy",
        Timestamp(0),
        vec![BookLevel {
            price: dec("20000000"),
            qty: dec("1"),
        }],
        vec![BookLevel {
            price: dec("1"),
            qty: dec("1"),
        }],
    )
    .unwrap();
    crypto_analyzer::recorder::insert_book_snapshot(f.db.conn(), &book).unwrap();
    let st = report::book::book_stats(f.db.conn(), "ex", "btc_jpy", dec("20000")).unwrap();
    assert_eq!(st.snapshots, 1);
}

#[test]
fn stop_during_book_prefetch_does_not_process_the_tick() {
    let f = fixture();
    let mut s = HoldStrategy::new("BTC");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            // 最初の板の取得中に中断の合図。残りのペアは取得せず、この判断時刻は処理しない
            stop_on_book: Some(1),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .unwrap();
    assert_eq!((r.ticks, r.status), (0, "aborted"));
    assert_eq!(f.calls.get(), 1);
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM decisions"), 0);
}

#[test]
fn refresh_fetches_enough_history_for_the_anomaly_rule() {
    let f = fixture();
    let mut s = HoldStrategy::new("BTC");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            anomaly: Some(AnomalyRule {
                lookback: 30,
                multiplier: dec("3"),
            }),
            ..Opts::new(vec![tick(1)])
        },
    )
    .unwrap();
    assert_eq!(r.ticks, 1);
    // 異常な値動きの判定には直近 lookback + 2 = 32 本が要る。戦略（必要 1 本）の分だけでなく、
    // その本数を取得して保存し、判断に使えるようにする
    let n = count(
        &f.db,
        "SELECT COUNT(*) FROM candles WHERE pair = 'btc_jpy' AND source = 'ex_paper'",
    );
    assert!(n >= 32, "{n}");
}

#[test]
fn refresh_widens_the_fetch_when_bars_are_missing() {
    let f = fixture();
    let mut s = HoldStrategy::new("BTC");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            anomaly: Some(AnomalyRule {
                lookback: 30,
                multiplier: dec("3"),
            }),
            // 直近の 34 本のうち 5 本が欠けている（時刻だけで決めた取得範囲では 32 本に届かない）
            gaps: vec![3, 4, 10, 11, 20],
            ..Opts::new(vec![tick(1)])
        },
    )
    .unwrap();
    assert_eq!(r.ticks, 1);
    let n = count(
        &f.db,
        "SELECT COUNT(*) FROM candles WHERE pair = 'btc_jpy' AND source = 'ex_paper'",
    );
    assert!(n >= 32, "{n}");
}

#[test]
fn too_few_bars_after_widening_skip_only_the_normal_decision() {
    let f = fixture();
    let mut s = HoldStrategy::new("BTC");
    let anomaly = Some(AnomalyRule {
        lookback: 30,
        multiplier: dec("3"),
    });
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            anomaly: anomaly.clone(),
            // 最新の 5 本の前に長い欠けがあり、その先に 8 本だけある（広げて取り直しても 32 本に届かない）
            gaps: (5..=40).collect(),
            ..Opts::new(vec![tick(1)])
        },
    )
    .unwrap();
    // 判断時刻の処理は進め、足りないまま戦略に判断させず skipped_data として記録する（残高は記録、注文は出さない）
    assert_eq!((r.ticks, r.skipped, r.status), (1, 0, "finished"));
    let (action, reason): (String, String) =
        f.db.conn()
            .query_row("SELECT action, reason FROM decisions", [], |x| {
                Ok((x.get(0)?, x.get(1)?))
            })
            .unwrap();
    assert_eq!(action, "skipped_data");
    assert!(reason.contains("足りない"), "{reason}");
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM equity_snapshots"), 1);
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM fills"), 0);
    let text = report::summary(f.db.conn(), r.run_id).unwrap();
    assert!(text.contains("足りず見送った判断 1 回"), "{text}");

    // 欠けがなく必要な本数がそろえば、通常どおり判断する
    let f = fixture();
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            anomaly,
            ..Opts::new(vec![tick(1)])
        },
    )
    .unwrap();
    assert_eq!((r.ticks, r.skipped), (1, 0));
    let action: String =
        f.db.conn()
            .query_row("SELECT action FROM decisions", [], |x| x.get(0))
            .unwrap();
    assert_eq!(action, "enter");
}

#[test]
fn forced_exit_runs_even_when_bars_for_the_decision_are_short() {
    let mut f = fixture();
    // tick(2) に ETH の取扱廃止が発表される。同じ tick(2) に日程が公表される予定イベントの前 100 時間に、
    // 取得元が返すすべての足（48 時間分）が重なる（指標から外すと、判断に使える足が 1 本もない）
    import::import_str(
        f.db.conn(),
        &format!(
            "[[instrument_events]]\nexchange = \"ex\"\npair = \"eth_jpy\"\nts = \"{t2}\"\nkind = \"delist_announced\"\neffective_at = \"{t50}\"\n\n\
             [[market_events]]\nts = \"{t2}\"\nschedule_type = \"scheduled\"\ncategory = \"fomc\"\ntitle = \"E\"\nknown_at = \"{t2}\"\nwindow_from = \"{t2}\"\nwindow_to = \"{t3}\"\n",
            t2 = tick(2).to_utc().unwrap().to_rfc3339(),
            t3 = tick(3).to_utc().unwrap().to_rfc3339(),
            t50 = tick(50).to_utc().unwrap().to_rfc3339()
        ),
    )
    .unwrap();
    f.catalog = Catalog::load(f.db.conn()).unwrap();
    let mut s = HoldStrategy::new("ETH");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            event_rule: Some(EventRule {
                categories: vec!["fomc".into()],
                pre_hours: 100,
                post_hours: 1,
                mode: EventRuleMode::ExcludeFromSignal,
            }),
            ..Opts::new(vec![tick(1), tick(2), tick(3)])
        },
    )
    .unwrap();
    assert_eq!(r.ticks, 3);
    let action_at = |t: Timestamp| -> String {
        f.db.conn()
            .query_row(
                "SELECT action FROM decisions WHERE ts = ?1",
                [t.ms()],
                |x| x.get(0),
            )
            .unwrap()
    };
    // tick(1) は足がそろって ETH を買う。tick(2) は指標から外した後の足が足りないが、廃止発表による売却は行う
    assert_eq!(action_at(tick(1)), "enter");
    assert_eq!(action_at(tick(2)), "forced_exit");
    // tick(3) は売却するものがなく、足りないまま判断せずに見送る
    assert_eq!(action_at(tick(3)), "skipped_data");
    // 売却の約定は、forced_exit の判断に結び付く（約定時刻は板の取得時刻）
    assert_eq!(
        count(
            &f.db,
            "SELECT COUNT(*) FROM fills f JOIN orders o ON o.order_id = f.order_id
             JOIN decisions d ON d.decision_id = o.decision_id
             WHERE f.pair = 'eth_jpy' AND f.side = 'sell' AND d.action = 'forced_exit'"
        ),
        1
    );
}

/// 複数の候補を 1 つのデモで動かす（架空の時刻源・足・板）。
fn run_set(
    f: &Fixture,
    candidates: &mut [crypto_analyzer::engine::set::Candidate],
    ticks: Vec<Timestamp>,
) -> crypto_analyzer::engine::set::SetResult {
    let candles = FakeCandles {
        available: f.available.clone(),
        now: f.now.clone(),
        fails: f.fails.clone(),
        fail_pair: f.fail_pair.clone(),
        fetches: f.fetches.clone(),
        stop_on_fetch: None,
        gaps: vec![],
        gaps_from: None,
    };
    let clock = ScriptClock {
        ticks,
        pos: 0,
        available: f.available.clone(),
        now: f.now.clone(),
        hide: None,
        stop: f.stop.clone(),
        stop_after: None,
    };
    let books = FakeBooks {
        calls: f.calls.clone(),
        bid_qty: f.bid_qty.clone(),
        fail: f.fail_books.clone(),
        probe: f.probe.clone(),
        locked: f.locked.clone(),
        lock_db: f.lock_db.clone(),
        unlocked: f.unlocked.clone(),
        stop_on_book: None,
    };
    crypto_analyzer::engine::set::run_paper_set(
        &f.db,
        &f.catalog,
        candidates,
        PaperOptions {
            candles: &candles,
            books: Box::new(books),
            clock: Some(Box::new(clock)),
            stop: f.stop.clone(),
            settle: Duration::ZERO,
            retries: 0,
            retry_wait: Duration::ZERO,
            max_ticks: None,
            snapshot_levels: 5,
            on_started: None,
        },
        f.lock_db.borrow().as_deref(),
    )
    .unwrap()
}

fn candidate(label: &str, s: Box<dyn Strategy>) -> crypto_analyzer::engine::set::Candidate {
    crypto_analyzer::engine::set::Candidate {
        label: label.into(),
        strategy: s,
        cfg: config(),
    }
}

/// 判断に `bars` 本の足を必要とし、BTC を保有したがる戦略。
struct NeedsBars(usize);

impl Strategy for NeedsBars {
    fn name(&self) -> &str {
        "needs_bars"
    }
    fn params(&self) -> serde_json::Value {
        serde_json::json!({ "bars": self.0 })
    }
    fn warmup_bars(&self) -> usize {
        self.0
    }
    fn decide(&mut self, _m: &MarketView, _h: &HoldingView, _c: &CostView) -> Decision {
        Decision {
            target: Target::Hold {
                asset: "BTC".into(),
                use_yield: false,
            },
            scores: serde_json::json!({}),
            reason: "BTC を保有".into(),
        }
    }
}

/// 候補ごとに違う手数料・約定モデル（実行中に変わらないことを確かめる）。
fn candidate_with(
    label: &str,
    s: Box<dyn Strategy>,
    taker: &str,
    half_spread: &str,
) -> crypto_analyzer::engine::set::Candidate {
    let mut c = candidate(label, s);
    c.cfg.fee = FeeMode::Fixed {
        maker: dec(taker),
        taker: dec(taker),
    };
    c.cfg.exec_model.default.half_spread_rate = dec(half_spread);
    c
}

/// 複数候補のデモは、動いている間、親と各候補の実行のロックを持つ（runs delete で消されないように、#32）。
#[test]
fn paper_set_holds_run_locks_while_running() {
    let dir = std::env::temp_dir().join(format!("ca-paper-set-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.sqlite");
    let f = fixture_with(Db::open(&path).unwrap());
    *f.lock_db.borrow_mut() = Some(path.clone());
    let mut cs = vec![
        candidate("hold", Box::new(HoldStrategy::new("BTC"))),
        candidate("eth", Box::new(HoldStrategy::new("ETH"))),
    ];
    let r = run_set(&f, &mut cs, vec![tick(1), tick(2)]);
    assert!(r.candidates.iter().all(|c| c.run_id.is_some()));
    let (checked, free) = f.unlocked.get();
    // 板の取得のたびに、running の親と候補（3 件）のロックを試し、どれも取れない
    assert!(checked >= 3, "{checked}");
    assert_eq!(free, 0);
    // 終わった後は外れている
    let canonical = crypto_analyzer::daemon::canonical_path(&path).unwrap();
    for id in std::iter::once(r.parent_run_id).chain(r.candidates.iter().filter_map(|c| c.run_id)) {
        let p = crypto_analyzer::daemon::run_lock_path(&canonical, id);
        assert!(
            crypto_analyzer::daemon::try_lock_exclusive(&p)
                .unwrap()
                .is_some()
        );
    }
    *f.lock_db.borrow_mut() = None;
    drop(f);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn paper_set_shares_candles_and_books_across_candidates() {
    // 候補 1 つの場合の取得の回数
    let one = fixture();
    let mut cs = vec![candidate("hold", Box::new(HoldStrategy::new("BTC")))];
    let r = run_set(&one, &mut cs, vec![tick(1), tick(2), tick(3)]);
    assert_eq!(r.candidates[0].ticks, 3);
    let (fetches, books) = (one.fetches.get(), one.calls.get());
    assert!(fetches > 0 && books > 0);

    // 候補 3 つでも、足・板の取得の回数は増えない。候補ごとに手数料・約定モデルを変える
    let f = fixture();
    let mut cs = vec![
        candidate_with(
            "hold",
            Box::new(HoldStrategy::new("BTC")),
            "0.001",
            "0.0005",
        ),
        candidate_with(
            "switch",
            Box::new(Switch { switch_at: tick(2) }),
            "0.002",
            "0.001",
        ),
        candidate_with("eth", Box::new(HoldStrategy::new("ETH")), "0.003", "0.002"),
    ];
    let before: Vec<_> = cs.iter().map(|c| c.cfg.clone()).collect();
    let r = run_set(&f, &mut cs, vec![tick(1), tick(2), tick(3)]);
    assert_eq!(f.fetches.get(), fetches);
    assert_eq!(f.calls.get(), books);
    // 候補の設定は実行の後も変わらない
    assert_eq!(cs.iter().map(|c| c.cfg.clone()).collect::<Vec<_>>(), before);
    // 各候補の約定は、その候補の手数料率で計算される（手数料 = 約定代金 × 料率）
    for (c, rate) in r.candidates.iter().zip(["0.001", "0.002", "0.003"]) {
        let id = c.run_id.unwrap();
        let mut stmt =
            f.db.conn()
                .prepare("SELECT price, qty, fee_jpy, fee_rate FROM fills WHERE run_id = ?1")
                .unwrap();
        let fills: Vec<(String, String, String, String)> = stmt
            .query_map([id], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        assert!(!fills.is_empty(), "{}", c.label);
        for (price, qty, fee, fee_rate) in fills {
            assert_eq!(parse_dec(&fee_rate).unwrap(), dec(rate), "{}", c.label);
            let expect = parse_dec(&price).unwrap() * parse_dec(&qty).unwrap() * dec(rate);
            let diff = (parse_dec(&fee).unwrap() - expect).abs();
            assert!(diff <= dec("1"), "{}: {fee} と {expect}", c.label);
        }
    }
    // 記録された設定も候補ごとのまま（約定モデルの半スプレッド率）
    for (c, half) in r.candidates.iter().zip(["0.0005", "0.001", "0.002"]) {
        let json: String =
            f.db.conn()
                .query_row(
                    "SELECT exec_model_json FROM runs WHERE run_id = ?1",
                    [c.run_id.unwrap()],
                    |x| x.get(0),
                )
                .unwrap();
        assert!(json.contains(&format!("\"{half}\"")), "{}: {json}", c.label);
    }
    // 候補ごとに別の実行として記録し、親に結び付ける
    assert!(
        r.candidates
            .iter()
            .all(|c| c.status == "finished" && c.ticks == 3)
    );
    let children = report::children_of(f.db.conn(), r.parent_run_id).unwrap();
    assert_eq!(children.len(), 3);
    for (id, expect) in children.iter().zip(["hold", "switch", "hold"]) {
        let (mode, strategy, note): (String, String, String) =
            f.db.conn()
                .query_row(
                    "SELECT mode, strategy, note FROM runs WHERE run_id = ?1",
                    [id],
                    |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
                )
                .unwrap();
        assert_eq!((mode.as_str(), strategy.as_str()), ("paper", expect));
        assert!(note.starts_with("候補 "), "{note}");
        assert_eq!(
            count(
                &f.db,
                &format!("SELECT COUNT(*) FROM equity_snapshots WHERE run_id = {id}")
            ),
            3
        );
    }
    // 各候補は同じ板でそれぞれ約定を模擬する（BTC を買う候補と ETH を買う候補がある）
    let pairs: Vec<String> = {
        let mut stmt =
            f.db.conn()
                .prepare("SELECT DISTINCT pair FROM fills ORDER BY pair")
                .unwrap();
        stmt.query_map([], |x| x.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(pairs, vec!["btc_jpy".to_string(), "eth_jpy".to_string()]);
    // tick(1) に BTC を買った 2 つの候補は同じ板を記録するが、板の集計では 1 件として数える。
    // もう 1 件は、switch が tick(2) に BTC を売ったときの板（記録は BTC の約定 3 件分）
    assert_eq!(
        count(
            &f.db,
            "SELECT COUNT(*) FROM book_snapshots WHERE pair = 'btc_jpy'"
        ),
        3
    );
    let st = report::book::book_stats(f.db.conn(), "ex", "btc_jpy", dec("20000")).unwrap();
    assert_eq!(st.snapshots, 2);
}

#[test]
fn failure_of_one_candidate_does_not_stop_the_others() {
    let mut f = fixture();
    // 手数料の参照先に、売買ペアのない取引所を指定した候補は判断のたびに失敗する
    import::import_str(
        f.db.conn(),
        "[[exchanges]]\nexchange = \"ex2\"\nname = \"Other\"\n",
    )
    .unwrap();
    f.catalog = Catalog::load(f.db.conn()).unwrap();
    let mut broken = candidate("broken", Box::new(HoldStrategy::new("BTC")));
    broken.cfg.fee = FeeMode::Historical {
        fee_exchange: Some("ex2".into()),
    };
    let mut cs = vec![
        candidate("hold", Box::new(HoldStrategy::new("BTC"))),
        broken,
        candidate("eth", Box::new(HoldStrategy::new("ETH"))),
    ];
    let r = run_set(&f, &mut cs, vec![tick(1), tick(2)]);
    let by = |l: &str| r.candidates.iter().find(|c| c.label == l).unwrap();
    assert_eq!(by("broken").status, "failed");
    assert!(by("broken").error.is_some());
    assert_eq!(
        (by("hold").status.as_str(), by("hold").ticks),
        ("finished", 2)
    );
    assert_eq!(
        (by("eth").status.as_str(), by("eth").ticks),
        ("finished", 2)
    );
    let status: String =
        f.db.conn()
            .query_row(
                "SELECT status FROM runs WHERE run_id = ?1",
                [by("broken").run_id.unwrap()],
                |x| x.get(0),
            )
            .unwrap();
    assert_eq!(status, "failed");
}

#[test]
fn a_candidate_short_of_history_does_not_hold_back_the_others() {
    // needy は判断に必要な足がいつまでも揃わない。hold はその影響を受けずに判断を進める
    let f = fixture();
    let mut cs = vec![
        candidate("hold", Box::new(HoldStrategy::new("BTC"))),
        candidate("needy", Box::new(NeedsBars(10_000))),
    ];
    let r = run_set(&f, &mut cs, vec![tick(1), tick(2), tick(3)]);
    let by = |l: &str| r.candidates.iter().find(|c| c.label == l).unwrap();
    assert_eq!(
        (
            by("hold").ticks,
            by("hold").skipped,
            by("hold").status.as_str()
        ),
        (3, 0, "finished")
    );
    assert_eq!(
        (
            by("needy").ticks,
            by("needy").skipped,
            by("needy").status.as_str()
        ),
        (0, 3, "finished")
    );
    // どの候補も揃わなかった判断時刻はない
    assert_eq!(r.skipped, 0);
    let id = by("hold").run_id.unwrap();
    assert_eq!(
        count(
            &f.db,
            &format!("SELECT COUNT(*) FROM equity_snapshots WHERE run_id = {id}")
        ),
        3
    );
}

#[test]
fn set_parent_fails_when_every_candidate_fails() {
    let mut f = fixture();
    import::import_str(
        f.db.conn(),
        "[[exchanges]]\nexchange = \"ex2\"\nname = \"Other\"\n",
    )
    .unwrap();
    f.catalog = Catalog::load(f.db.conn()).unwrap();
    let broken = |l: &str| {
        let mut c = candidate(l, Box::new(HoldStrategy::new("BTC")));
        c.cfg.fee = FeeMode::Historical {
            fee_exchange: Some("ex2".into()),
        };
        c
    };
    let mut cs = vec![broken("a"), broken("b")];
    let r = run_set(&f, &mut cs, vec![tick(1), tick(2)]);
    assert!(r.candidates.iter().all(|c| c.status == "failed"));
    let status: String =
        f.db.conn()
            .query_row(
                "SELECT status FROM runs WHERE run_id = ?1",
                [r.parent_run_id],
                |x| x.get(0),
            )
            .unwrap();
    assert_eq!(status, "failed");
}

#[test]
fn accumulate_deposits_and_buys_in_paper_mode() {
    use crypto_analyzer::strategy::accumulate::{Accumulate, AccumulateParams, Period};
    // 1 日ごとの期間（JST の日付で区切る）。tick(15) が JST の 6/2 0 時なので、tick(14) が 6/1 の期限
    let f = fixture();
    let mut s = Accumulate::new(
        AccumulateParams {
            period: Period::Days {
                days: 1,
                anchor_day: 0,
            },
            budget_jpy: dec("20000"),
            targets: vec![("BTC".into(), Decimal::ONE)],
            lookback: 2,
            delay_rise: None,
            buy_below_mean: false,
        },
        Interval::Hour1,
        config().range.from,
    )
    .unwrap();
    let r = try_run_with(&f, &mut s, Opts::new(vec![tick(1), tick(14), tick(15)])).unwrap();
    assert_eq!((r.ticks, r.status), (3, "finished"));
    // 入金は期間ごとに 1 回（6/1 と 6/2）。元手とは分けて記録する
    assert_eq!(
        count(
            &f.db,
            &format!("SELECT COUNT(*) FROM deposits WHERE run_id = {}", r.run_id)
        ),
        2
    );
    // 期限の tick(14) にだけ、板で約定を模擬して買う（約定の時刻は板の時刻）。売らない
    let bought: Vec<i64> = {
        let mut stmt =
            f.db.conn()
                .prepare("SELECT ts FROM decisions WHERE run_id = ?1 AND action = 'accumulate'")
                .unwrap();
        stmt.query_map([r.run_id], |x| x.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(bought, vec![tick(14).ms()]);
    let sides = |side: &str| {
        count(
            &f.db,
            &format!(
                "SELECT COUNT(*) FROM fills WHERE run_id = {} AND side = '{side}'",
                r.run_id
            ),
        )
    };
    assert_eq!((sides("buy"), sides("sell")), (1, 0));
    let m = report::metrics(f.db.conn(), r.run_id).unwrap();
    assert_eq!(
        m.final_deposited_jpy,
        Some(config().initial_jpy + dec("40000"))
    );
}

#[test]
fn paper_accumulate_counts_deposits_from_the_first_decision() {
    use crypto_analyzer::strategy::accumulate::{Accumulate, AccumulateParams, Period};
    // 設定の from（6/1）より 2 日後に起動しても、それまでの期間の分は入金しない
    let f = fixture();
    let mut s = Accumulate::new(
        AccumulateParams {
            period: Period::Days {
                days: 1,
                anchor_day: 0,
            },
            budget_jpy: dec("20000"),
            targets: vec![("BTC".into(), Decimal::ONE)],
            lookback: 2,
            delay_rise: None,
            buy_below_mean: false,
        },
        Interval::Hour1,
        config().range.from,
    )
    .unwrap();
    let r = try_run_with(&f, &mut s, Opts::new(vec![tick(50)])).unwrap();
    assert_eq!(r.ticks, 1);
    let rows: Vec<(String, i64)> = {
        let mut stmt =
            f.db.conn()
                .prepare("SELECT amount_jpy, periods FROM deposits WHERE run_id = ?1")
                .unwrap();
        stmt.query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(rows, vec![("20000".to_string(), 1)]);
    // 記録したパラメータの期間の起点も、実際の起点（起動後の最初の判断時刻の JST の日付）になる
    let params: String =
        f.db.conn()
            .query_row(
                "SELECT params_json FROM runs WHERE run_id = ?1",
                [r.run_id],
                |x| x.get(0),
            )
            .unwrap();
    let start = Timestamp::parse(&tick(50).to_jst_string()[..10]).unwrap();
    assert!(
        params.contains(&start.to_jst_string()),
        "{params} に {} がない",
        start.to_jst_string()
    );
}

#[test]
fn paper_set_aligns_deposit_origin_and_notes_lump_funding() {
    use crypto_analyzer::strategy::accumulate::{Accumulate, AccumulateParams, Period};
    // 判断に必要な足の本数が違う 2 つの積立。late は最初の判断時刻には足が足りず、後から処理を始める
    let acc = |lookback: usize| {
        Accumulate::new(
            AccumulateParams {
                period: Period::Days {
                    days: 1,
                    anchor_day: 0,
                },
                budget_jpy: dec("20000"),
                targets: vec![("BTC".into(), Decimal::ONE)],
                lookback,
                delay_rise: None,
                buy_below_mean: false,
            },
            Interval::Hour1,
            config().range.from,
        )
        .unwrap()
    };
    let f = fixture();
    let mut early = candidate("early", Box::new(acc(2)));
    early.cfg.benchmarks = vec!["lump:BTC".into()];
    let mut late = candidate("late", Box::new(acc(60)));
    late.cfg.benchmarks = vec!["lump:BTC".into()];
    let mut cs = vec![early, late];
    // tick(1) は JST の 6/1、tick(30) は 6/2
    let r = run_set(&f, &mut cs, vec![tick(1), tick(30)]);
    let by = |l: &str| r.candidates.iter().find(|c| c.label == l).unwrap().clone();
    assert_eq!((by("early").ticks, by("late").ticks), (2, 1), "{r:?}");
    // late も最初の判断時刻（tick(1)）を起点に入金を数え、2 期間分を入金する（入金の合計がそろう）
    let total = |id: i64| -> i64 {
        count(
            &f.db,
            &format!("SELECT COALESCE(SUM(periods), 0) FROM deposits WHERE run_id = {id}"),
        )
    };
    assert_eq!(total(by("early").run_id.unwrap()), 2);
    assert_eq!(total(by("late").run_id.unwrap()), 2);
    // デモの一括購入は設定の to までの入金を最初に持つ。途中で終えると、要約でその違いを知らせる
    let s = report::summary(f.db.conn(), by("early").run_id.unwrap()).unwrap();
    assert!(s.contains("※ lump:BTC は元手と予定の入金の合計"), "{s}");
}

#[test]
fn paper_switches_phases_at_the_scheduled_decision() {
    use crypto_analyzer::strategy::accumulate::{Accumulate, AccumulateParams, Period};
    use crypto_analyzer::strategy::phased::{DepositsAfter, Phase, Phased};
    // 段階の切替（#23）: 積立（1 日ごと）から、予定日時 tick(14) 以降の最初の判断時刻で ETH の保有へ
    let f = fixture();
    let acc = Accumulate::new(
        AccumulateParams {
            period: Period::Days {
                days: 1,
                anchor_day: 0,
            },
            budget_jpy: dec("20000"),
            targets: vec![("BTC".into(), Decimal::ONE)],
            lookback: 2,
            delay_rise: None,
            buy_below_mean: false,
        },
        Interval::Hour1,
        config().range.from,
    )
    .unwrap();
    let mut s = Phased::new(vec![
        Phase {
            from: None,
            strategy: Box::new(acc),
            postpone: None,
            deposits: DepositsAfter::Stop,
        },
        Phase {
            from: Some(tick(13).plus_ms(1)),
            strategy: Box::new(HoldStrategy::new("ETH")),
            postpone: None,
            deposits: DepositsAfter::Continue,
        },
    ])
    .unwrap();
    let r = try_run_with(&f, &mut s, Opts::new(vec![tick(1), tick(14), tick(15)])).unwrap();
    assert_eq!((r.ticks, r.status), (3, "finished"));
    let ev: Vec<(i64, String)> = {
        let mut stmt =
            f.db.conn()
                .prepare("SELECT ts, kind FROM phase_events WHERE run_id = ?1 ORDER BY ts")
                .unwrap();
        stmt.query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(
        ev,
        vec![
            (tick(1).ms(), "start".to_string()),
            (tick(14).ms(), "switch".to_string())
        ]
    );
    // 切替の判断時刻から ETH の保有が判断する（積立の買いはしない）
    assert_eq!(
        count(
            &f.db,
            &format!(
                "SELECT COUNT(*) FROM decisions WHERE run_id = {} AND action = 'accumulate'",
                r.run_id
            )
        ),
        0
    );
    assert_eq!(
        count(
            &f.db,
            &format!(
                "SELECT COUNT(*) FROM fills WHERE run_id = {} AND pair = 'eth_jpy' AND side = 'buy'",
                r.run_id
            )
        ),
        2,
        "切替の判断時刻と、入金を続けた tick(15) に買う"
    );
    // 入金は続ける（6/1 と 6/2 の 2 回）
    assert_eq!(
        count(
            &f.db,
            &format!("SELECT COUNT(*) FROM deposits WHERE run_id = {}", r.run_id)
        ),
        2
    );
}

/// 再開のテスト用の積立（1 日ごとに 20000 円で BTC を買う）。
fn resume_acc(budget: &str) -> crypto_analyzer::strategy::accumulate::Accumulate {
    use crypto_analyzer::strategy::accumulate::{Accumulate, AccumulateParams, Period};
    Accumulate::new(
        AccumulateParams {
            period: Period::Days {
                days: 1,
                anchor_day: 0,
            },
            budget_jpy: dec(budget),
            targets: vec![("BTC".into(), Decimal::ONE)],
            lookback: 2,
            delay_rise: None,
            buy_below_mean: false,
        },
        Interval::Hour1,
        config().range.from,
    )
    .unwrap()
}

fn rows(db: &Db, sql: &str, run_id: i64) -> Vec<i64> {
    let mut stmt = db.conn().prepare(sql).unwrap();
    stmt.query_map([run_id], |x| x.get(0))
        .unwrap()
        .map(|x| x.unwrap())
        .collect()
}

#[test]
fn resumed_run_continues_with_the_same_id_and_state() {
    // tick(14) で 6/1 の分を買った後に中断し、tick(15)（JST 6/2 0 時）から再開する
    let f = fixture();
    let mut s = resume_acc("20000");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            stop_after: Some(2),
            ..Opts::new(vec![tick(1), tick(14), tick(15)])
        },
    )
    .unwrap();
    assert_eq!((r.ticks, r.status), (2, "aborted"));
    let state: (i64, String) =
        f.db.conn()
            .query_row(
                "SELECT ts, state_json FROM run_checkpoints WHERE run_id = ?1",
                [r.run_id],
                |x| Ok((x.get(0)?, x.get(1)?)),
            )
            .unwrap();
    assert_eq!(state.0, tick(14).ms());

    // 再開は新しく作った戦略で行う（購入の進み具合は写しから戻る）
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut s = resume_acc("20000");
    let r2 = try_resume_with(
        &f,
        &mut s,
        Opts::new(vec![tick(15), tick(18)]),
        r.run_id,
        false,
    )
    .unwrap();
    assert_eq!((r2.run_id, r2.status, r2.ticks), (r.run_id, "finished", 2));
    // tick(15) は中断の直後なので、処理しなかった判断時刻はない（tick(16)・tick(17) は時刻源が返さない）
    assert_eq!(r2.missed, 0);
    // 比較基準の保有も引き継ぐ（cash は元手と 2 回の入金をそのまま持つ）
    let cash: String = f
        .db
        .conn()
        .query_row(
            "SELECT value_jpy FROM benchmark_snapshots WHERE run_id = ?1 AND benchmark = 'cash' AND ts = ?2",
            rusqlite::params![r.run_id, tick(15).ms()],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(
        crypto_analyzer::domain::parse_dec(&cash).unwrap(),
        config().initial_jpy + dec("40000")
    );
    assert_eq!(
        rows(
            &f.db,
            "SELECT ts FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts",
            r.run_id
        ),
        vec![tick(1).ms(), tick(14).ms(), tick(15).ms(), tick(18).ms()]
    );
    // 6/1 の分は買い直さない（購入済みの期間が戻っている）。入金は 6/1 と 6/2 の 1 回ずつ
    assert_eq!(
        rows(
            &f.db,
            "SELECT ts FROM decisions WHERE run_id = ?1 AND action = 'accumulate'",
            r.run_id
        ),
        vec![tick(14).ms()]
    );
    assert_eq!(
        rows(
            &f.db,
            "SELECT ts FROM deposits WHERE run_id = ?1 ORDER BY ts",
            r.run_id
        ),
        vec![tick(1).ms(), tick(15).ms()]
    );
    // 保有と取得単価は引き継がれている（再開の最初の残高の記録で BTC を持っている）
    let held: String =
        f.db.conn()
            .query_row(
                "SELECT holdings_json FROM equity_snapshots WHERE run_id = ?1 AND ts = ?2",
                rusqlite::params![r.run_id, tick(15).ms()],
                |x| x.get(0),
            )
            .unwrap();
    assert!(held.contains("BTC"), "{held}");
    let status: String =
        f.db.conn()
            .query_row(
                "SELECT status FROM runs WHERE run_id = ?1",
                [r.run_id],
                |x| x.get(0),
            )
            .unwrap();
    assert_eq!(status, "finished");
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM runs"), 1);
    // 処理しなかった判断時刻がなければ、中断した区間として記録しない
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM run_gaps"), 0);
}

#[test]
fn resume_counts_missed_ticks_and_keeps_the_phase_state() {
    use crypto_analyzer::strategy::phased::{DepositsAfter, Phase, Phased};
    let phased = || {
        Phased::new(vec![
            Phase {
                from: None,
                strategy: Box::new(resume_acc("20000")),
                postpone: None,
                deposits: DepositsAfter::Stop,
            },
            Phase {
                from: Some(tick(13).plus_ms(1)),
                strategy: Box::new(HoldStrategy::new("ETH")),
                postpone: None,
                deposits: DepositsAfter::Continue,
            },
        ])
        .unwrap()
    };
    let f = fixture();
    let mut s = phased();
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            stop_after: Some(1),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .unwrap();
    assert_eq!(r.status, "aborted");
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut s = phased();
    let r2 = try_resume_with(
        &f,
        &mut s,
        Opts::new(vec![tick(14), tick(15)]),
        r.run_id,
        false,
    )
    .unwrap();
    // tick(2)〜tick(13) の 12 回は処理しない
    assert_eq!((r2.run_id, r2.missed, r2.ticks), (r.run_id, 12, 2));
    // 中断した区間を記録し、稼働率（処理した 3 回 ÷ 15 回）と信頼性 Low の区間を示す
    let g = report::gaps::gap_summary(f.db.conn(), r.run_id, None).unwrap();
    assert_eq!(
        g.gaps,
        vec![report::gaps::Gap {
            from: tick(1),
            to: tick(14),
            missed: 12,
            notes: vec![format!(
                "中断中に段階 2（hold）への切替の予定日 {} が来ました。再開した判断時刻で延期の条件を見て切り替えます",
                tick(13).plus_ms(1).to_jst_string()
            )]
        }]
    );
    assert_eq!(g.uptime(), Some(dec("3") / dec("15")));
    assert_eq!(g.missed_days(), dec("0.5"));
    let summary = report::summary(f.db.conn(), r.run_id).unwrap();
    assert!(
        summary.contains("中断 1 回（処理しなかった判断時刻 12 回"),
        "{summary}"
    );
    assert!(summary.contains("信頼性 Low の区間"), "{summary}");
    let table = report::risk::risk_table(
        f.db.conn(),
        &[r.run_id],
        &report::risk::RiskOptions::default(),
    )
    .unwrap();
    assert!(table.contains("1 回・約 0.5 日（20.00%）"), "{table}");
    // 集計時点が再開より前なら、中断はまだない
    let g = report::gaps::gap_summary(f.db.conn(), r.run_id, Some(tick(13).ms())).unwrap();
    assert!(g.gaps.is_empty());
    // 入金は 6/1（tick(1)）と 6/2（tick(15)）の 1 回ずつ。再開した tick(14) は 6/1 のうちなので入金しない
    assert_eq!(
        rows(
            &f.db,
            "SELECT ts FROM deposits WHERE run_id = ?1 ORDER BY ts",
            r.run_id
        ),
        vec![tick(1).ms(), tick(15).ms()]
    );
    // 最初の段階の開始は 1 回だけ記録し、予定日時の後の最初の判断時刻（tick(14)）で切り替える
    let kinds: Vec<(i64, String)> = {
        let mut stmt =
            f.db.conn()
                .prepare("SELECT ts, kind FROM phase_events WHERE run_id = ?1 ORDER BY ts")
                .unwrap();
        stmt.query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(
        kinds,
        vec![
            (tick(1).ms(), "start".to_string()),
            (tick(14).ms(), "switch".to_string())
        ]
    );
}

#[test]
fn resume_is_rejected_when_the_setting_or_state_does_not_match() {
    let f = fixture();
    let mut s = resume_acc("20000");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            stop_after: Some(2),
            ..Opts::new(vec![tick(1), tick(14), tick(15)])
        },
    )
    .unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let resume = |s: &mut dyn Strategy, force: bool| {
        try_resume_with(&f, s, Opts::new(vec![tick(15)]), r.run_id, force)
            .err()
            .map(|e| e.to_string())
    };
    // 設定（積立の予算）が違う
    let e = resume(&mut resume_acc("30000"), false).unwrap();
    assert!(e.contains("違う項目: 戦略のパラメータ"), "{e}");
    // running のまま残った実行は、明示の指定がなければ再開しない
    let set_status = |st: &str| {
        f.db.conn()
            .execute(
                "UPDATE runs SET status = ?2 WHERE run_id = ?1",
                rusqlite::params![r.run_id, st],
            )
            .unwrap();
    };
    set_status("running");
    let e = resume(&mut resume_acc("20000"), false).unwrap();
    assert!(e.contains("--force-running"), "{e}");
    // 終わった実行は再開しない
    set_status("finished");
    let e = resume(&mut resume_acc("20000"), false).unwrap();
    assert!(e.contains("aborted・failed"), "{e}");
    // 写しが最後の残高の記録と一致しない
    set_status("aborted");
    f.db.conn()
        .execute(
            "UPDATE equity_snapshots SET jpy_balance = '1' WHERE run_id = ?1 AND ts = ?2",
            rusqlite::params![r.run_id, tick(14).ms()],
        )
        .unwrap();
    let e = resume(&mut resume_acc("20000"), false).unwrap();
    assert!(e.contains("一致しません"), "{e}");
    // 存在しない実行
    let e = try_resume_with(
        &f,
        &mut resume_acc("20000"),
        Opts::new(vec![tick(15)]),
        999,
        false,
    )
    .err()
    .unwrap()
    .to_string();
    assert!(e.contains("999"), "{e}");
}

#[test]
fn running_run_is_resumed_with_force() {
    let f = fixture();
    let mut s = resume_acc("20000");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            stop_after: Some(2),
            ..Opts::new(vec![tick(1), tick(14), tick(15)])
        },
    )
    .unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    // 停電などで running のまま残った場合
    f.db.conn()
        .execute(
            "UPDATE runs SET status = 'running', finished_at = NULL WHERE run_id = ?1",
            [r.run_id],
        )
        .unwrap();
    let r2 = try_resume_with(
        &f,
        &mut resume_acc("20000"),
        Opts::new(vec![tick(15)]),
        r.run_id,
        true,
    )
    .unwrap();
    assert_eq!((r2.run_id, r2.status), (r.run_id, "finished"));
}

/// 同じ実行を 2 つのプロセスがほぼ同時に再開しようとしても、running に切り替えられるのは先の 1 つだけ（#17）。
#[test]
fn only_one_process_can_claim_a_resume() {
    use crypto_analyzer::recorder::resume_run;
    let f = fixture();
    let mut s = resume_acc("20000");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            stop_after: Some(2),
            ..Opts::new(vec![tick(1), tick(14), tick(15)])
        },
    )
    .unwrap();
    assert_eq!(r.status, "aborted");
    let c = f.db.conn();
    // 読んだ後に写しが書き換わっていれば（別のプロセスが先に再開して進めた）、切り替えない
    assert!(!resume_run(c, r.run_id, tick(100), false, tick(1)).unwrap());
    // 1 つ目が切り替えると、2 つ目（running を受け付けない）は切り替えられない
    assert!(resume_run(c, r.run_id, tick(100), false, tick(14)).unwrap());
    assert!(!resume_run(c, r.run_id, tick(100), false, tick(14)).unwrap());
    // running を受け付ける指定なら切り替えられる（利用者が二重に動いていないことを確かめた場合）
    assert!(resume_run(c, r.run_id, tick(100), true, tick(14)).unwrap());
    // 終わった実行は切り替えない
    c.execute(
        "UPDATE runs SET status = 'finished' WHERE run_id = ?1",
        [r.run_id],
    )
    .unwrap();
    assert!(!resume_run(c, r.run_id, tick(100), true, tick(14)).unwrap());
}

/// 再開した実行は、写しを取った判断時刻以前の時刻を処理しない（記録済みの判断を繰り返さない、#17）。
#[test]
fn resume_skips_ticks_up_to_the_checkpoint() {
    let f = fixture();
    let r = try_run_with(
        &f,
        &mut resume_acc("20000"),
        Opts {
            stop_after: Some(2),
            ..Opts::new(vec![tick(1), tick(14), tick(15)])
        },
    )
    .unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    // 時刻源が写しの時刻（tick(14)）とそれより前を返しても処理しない
    let r2 = try_resume_with(
        &f,
        &mut resume_acc("20000"),
        Opts::new(vec![tick(1), tick(14), tick(15)]),
        r.run_id,
        false,
    )
    .unwrap();
    assert_eq!((r2.ticks, r2.missed), (1, 0));
    // tick(14) の判断は 1 回だけ（再開で繰り返さない）
    assert_eq!(
        count(
            &f.db,
            &format!(
                "SELECT COUNT(*) FROM decisions WHERE run_id = {} AND ts = {}",
                r.run_id,
                tick(14).ms()
            )
        ),
        1
    );
    assert_eq!(
        rows(
            &f.db,
            "SELECT ts FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts",
            r.run_id
        ),
        vec![tick(1).ms(), tick(14).ms(), tick(15).ms()]
    );
}

/// 移送済みの BTC・入金の累計が最後の残高の記録と違えば再開しない。lump: のある実行は期間の終わりを変えて再開しない。
#[test]
fn resume_checks_deposits_and_the_range_end_for_lump() {
    let f = fixture();
    let lump = Some(vec!["cash".to_string(), "lump:BTC".to_string()]);
    let r = try_run_with(
        &f,
        &mut resume_acc("20000"),
        Opts {
            stop_after: Some(2),
            benchmarks: lump.clone(),
            ..Opts::new(vec![tick(1), tick(14), tick(15)])
        },
    )
    .unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let resume = |o: Opts| {
        try_resume_with(&f, &mut resume_acc("20000"), o, r.run_id, false)
            .err()
            .map(|e| e.to_string())
    };
    // 期間の終わりを変えると拒否する
    let e = resume(Opts {
        benchmarks: lump.clone(),
        range_to: Some(tick(200)),
        ..Opts::new(vec![tick(15)])
    })
    .unwrap();
    assert!(e.contains("期間の終わり"), "{e}");
    // 入金の累計が記録と違う
    for (col, val) in [("deposited_jpy", "1"), ("cold_btc", "0.5")] {
        let before: String =
            f.db.conn()
                .query_row(
                    &format!("SELECT {col} FROM equity_snapshots WHERE run_id = ?1 AND ts = ?2"),
                    rusqlite::params![r.run_id, tick(14).ms()],
                    |x| x.get(0),
                )
                .unwrap();
        let set = |v: &str| {
            f.db.conn()
                .execute(
                    &format!(
                        "UPDATE equity_snapshots SET {col} = ?3 WHERE run_id = ?1 AND ts = ?2"
                    ),
                    rusqlite::params![r.run_id, tick(14).ms(), v],
                )
                .unwrap();
        };
        set(val);
        let e = resume(Opts {
            benchmarks: lump.clone(),
            ..Opts::new(vec![tick(15)])
        })
        .unwrap();
        assert!(e.contains("一致しません"), "{col}: {e}");
        set(&before);
    }
    // 元の期間の終わりのままなら再開できる
    let r2 = try_resume_with(
        &f,
        &mut resume_acc("20000"),
        Opts {
            benchmarks: lump,
            ..Opts::new(vec![tick(15)])
        },
        r.run_id,
        false,
    )
    .unwrap();
    assert_eq!(r2.status, "finished");
}

/// 中断中に積立の期間がいくつ始まっていても、再開時の入金と購入は再開した期間の 1 回分だけ（#17）。
#[test]
fn resume_does_not_lump_missed_accumulate_periods() {
    let f = fixture();
    // 6/1 の tick(1) で入金した後に中断し、6/4 の tick(73) で再開する（6/2・6/3 の期間は中断中に始まった）
    let r = try_run_with(
        &f,
        &mut resume_acc("20000"),
        Opts {
            stop_after: Some(1),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let r2 = try_resume_with(
        &f,
        &mut resume_acc("20000"),
        Opts::new(vec![tick(73)]),
        r.run_id,
        false,
    )
    .unwrap();
    assert_eq!(r2.status, "finished");
    // 入金は 6/1 と、再開した 6/4 の 1 回分だけ（6/2・6/3 の分は見送る）
    let deposits: Vec<(i64, String, i64)> = {
        let mut stmt = f
            .db
            .conn()
            .prepare("SELECT ts, amount_jpy, periods FROM deposits WHERE run_id = ?1 ORDER BY ts")
            .unwrap();
        stmt.query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(
        deposits
            .iter()
            .map(|(t, a, p)| (*t, crypto_analyzer::domain::parse_dec(a).unwrap(), *p))
            .collect::<Vec<_>>(),
        vec![
            (tick(1).ms(), dec("20000"), 1),
            (tick(73).ms(), dec("20000"), 1)
        ]
    );
    // 期限を過ぎた 6/1〜6/3 の分をまとめて買わない（6/4 は期限前なので待つ）
    assert_eq!(
        count(
            &f.db,
            &format!(
                "SELECT COUNT(*) FROM decisions WHERE run_id = {} AND action = 'accumulate'",
                r.run_id
            )
        ),
        0
    );
    let g = report::gaps::gap_summary(f.db.conn(), r.run_id, None).unwrap();
    assert!(
        g.gaps[0].notes[0].contains("残り 2 回分は見送りました"),
        "{:?}",
        g.gaps
    );
}

/// 再開の履歴に、前の状態・失敗の理由と、元の実行との違い（プログラムの版・条件）の警告を残す（#17）。
#[test]
fn resume_records_history_and_warnings() {
    let f = fixture();
    let r = try_run_with(
        &f,
        &mut resume_acc("20000"),
        Opts {
            stop_after: Some(2),
            ..Opts::new(vec![tick(1), tick(14), tick(15)])
        },
    )
    .unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let c = f.db.conn();
    // 失敗した実行として、版と条件（手数料）を変えてから再開する
    c.execute(
        "UPDATE runs SET status = 'failed', failure_reason = '取得に失敗', code_version = 'old' WHERE run_id = ?1",
        [r.run_id],
    )
    .unwrap();
    c.execute(
        "UPDATE fee_schedules SET taker_rate = '0.002' WHERE exchange = 'ex'",
        [],
    )
    .unwrap();
    try_resume_with(
        &f,
        &mut resume_acc("20000"),
        Opts::new(vec![tick(15)]),
        r.run_id,
        false,
    )
    .unwrap();
    let h = report::gaps::resumes(c, r.run_id).unwrap();
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].prev_status, "failed");
    assert_eq!(h[0].prev_failure_reason.as_deref(), Some("取得に失敗"));
    assert_eq!(h[0].checkpoint_ts, tick(14));
    assert_eq!(h[0].warnings.len(), 2, "{:?}", h[0].warnings);
    assert!(h[0].warnings[0].contains("プログラムの版"));
    assert!(h[0].warnings[1].contains("条件"));
    // 再開すると失敗の理由は runs から消える（履歴に残る）
    let reason: Option<String> = c
        .query_row(
            "SELECT failure_reason FROM runs WHERE run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(reason, None);
    let summary = report::summary(c, r.run_id).unwrap();
    assert!(summary.contains("再開 1 回"), "{summary}");
    assert!(summary.contains("失敗の理由: 取得に失敗"), "{summary}");
}

/// 再開して最初の判断時刻の足が揃わず見送った場合は、実際に処理した判断時刻で中断と見送りを確定する（#17）。
#[test]
fn resume_settles_the_gap_at_the_first_processed_tick() {
    let f = fixture();
    let r = try_run_with(
        &f,
        &mut resume_acc("20000"),
        Opts {
            stop_after: Some(1),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    // 6/4 の tick(73) は足が揃わず見送り、6/5 の tick(97) で初めて処理する
    let r2 = try_resume_with(
        &f,
        &mut resume_acc("20000"),
        Opts {
            hide: Some(tick(73)),
            ..Opts::new(vec![tick(73), tick(97)])
        },
        r.run_id,
        false,
    )
    .unwrap();
    assert_eq!((r2.ticks, r2.skipped), (1, 1));
    // 入金は 6/1 と、処理した 6/5 の 1 回分だけ
    assert_eq!(
        rows(
            &f.db,
            "SELECT periods FROM deposits WHERE run_id = ?1 ORDER BY ts",
            r.run_id
        ),
        vec![1, 1]
    );
    let g = report::gaps::gap_summary(f.db.conn(), r.run_id, None).unwrap();
    assert_eq!((g.gaps[0].to, g.gaps[0].missed), (tick(97), 95));
}

/// 常駐運用（#31）: 状態ファイルに始めた実行を書き、次の起動では続ける実行を決める。
/// running のまま残った実行は、実行のロックが取れれば（ほかのプロセスで動いていなければ）再開する。
#[test]
fn state_file_resumes_the_run_and_locks_prevent_double_runs() {
    use crypto_analyzer::daemon::{self, StartPlan, StateFile};
    let dir = std::env::temp_dir().join(format!("ca-paper-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = RemoveOnDrop(dir.clone());
    let db_path = dir.join("p.db");
    let f = fixture_with(Db::open(&db_path).unwrap());
    let state = StateFile::new(dir.join("paper.state"));
    assert_eq!(
        daemon::plan_start(f.db.conn(), &state).unwrap(),
        StartPlan::New
    );

    // 新しく始めた実行: 登録の直後にロックを取り、状態ファイルに ID を書く
    let held: std::rc::Rc<std::cell::RefCell<Option<daemon::FileLock>>> = Default::default();
    let hook = {
        let (st, held, db_path) = (state.clone(), held.clone(), db_path.clone());
        Box::new(move |id: i64| -> Result<()> {
            *held.borrow_mut() = Some(daemon::lock_run(&db_path, id)?);
            st.write(id)
        }) as Box<dyn FnMut(i64) -> Result<()>>
    };
    let mut s = resume_acc("20000");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            stop_after: Some(1),
            on_started: Some(hook),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .unwrap();
    assert_eq!(r.status, "aborted");
    assert_eq!(state.read().unwrap(), Some(r.run_id));
    // 動いている間（ロックを持っている間）は、同じ実行のロックを取れない
    assert!(daemon::lock_run(&db_path, r.run_id).is_err());
    held.borrow_mut().take();

    // 中断した実行は続ける
    assert_eq!(
        daemon::plan_start(f.db.conn(), &state).unwrap(),
        StartPlan::Resume {
            run_id: r.run_id,
            stale_running: false
        }
    );
    // 強制終了で running のまま残った実行も、ロックが取れれば続ける（running の再開を許す）
    f.db.conn()
        .execute(
            "UPDATE runs SET status = 'running' WHERE run_id = ?1",
            [r.run_id],
        )
        .unwrap();
    let plan = daemon::plan_start(f.db.conn(), &state).unwrap();
    assert_eq!(
        plan,
        StartPlan::Resume {
            run_id: r.run_id,
            stale_running: true
        }
    );
    let _lock = daemon::lock_run(&db_path, r.run_id).unwrap();
    f.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut s = resume_acc("20000");
    let r2 = try_resume_with(
        &f,
        &mut s,
        Opts::new(vec![tick(2), tick(3)]),
        r.run_id,
        true,
    )
    .unwrap();
    assert_eq!((r2.run_id, r2.status), (r.run_id, "finished"));

    // 期間の終わりまで終えた実行は続けず、状態ファイルを消して新しく始める
    assert_eq!(
        daemon::plan_start(f.db.conn(), &state).unwrap(),
        StartPlan::New
    );
    assert_eq!(state.read().unwrap(), None);
    // 別のデータベースの実行を指している（見つからない）ときは、新しく始めずに止める
    state.write(9999).unwrap();
    assert!(daemon::plan_start(f.db.conn(), &state).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// 登録の直後の処理（ロック・状態ファイル）が失敗したら、判断を始めずに実行を failed にして止める。
#[test]
fn failure_right_after_start_fails_the_run_before_any_tick() {
    let f = fixture();
    let mut s = resume_acc("20000");
    let e = try_run_with(
        &f,
        &mut s,
        Opts {
            on_started: Some(Box::new(|_| {
                Err(Error::Invalid("ロックを取れません（テスト）".into()))
            })),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .err()
    .unwrap();
    assert!(e.to_string().contains("ロックを取れません"), "{e}");
    let status: String =
        f.db.conn()
            .query_row("SELECT status FROM runs", [], |x| x.get(0))
            .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(count(&f.db, "SELECT COUNT(*) FROM decisions"), 0);
}

/// 最初の判断時刻の前に止まった実行（状態の写しがない）は続けられないので、再開せずに新しく始める（#31）。
#[test]
fn run_stopped_before_the_first_tick_is_abandoned() {
    use crypto_analyzer::daemon::{self, StartPlan, StateFile};
    let dir = std::env::temp_dir().join(format!("ca-paper-abandon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = RemoveOnDrop(dir.clone());
    let f = fixture_with(Db::open(dir.join("p.db")).unwrap());
    let state = StateFile::new(dir.join("paper.state"));
    // 登録の直後に中断の合図が来た（最初の判断時刻の前に止まる）
    let hook = {
        let (st, stop) = (state.clone(), f.stop.clone());
        Box::new(move |id: i64| -> Result<()> {
            st.write(id)?;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }) as Box<dyn FnMut(i64) -> Result<()>>
    };
    let mut s = resume_acc("20000");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            on_started: Some(hook),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .unwrap();
    assert_eq!((r.status, r.ticks), ("aborted", 0));
    assert_eq!(
        daemon::plan_start(f.db.conn(), &state).unwrap(),
        StartPlan::Abandon {
            run_id: r.run_id,
            stale_running: false
        }
    );
    // running のまま残っていた場合は、aborted にしてから新しく始める
    f.db.conn()
        .execute(
            "UPDATE runs SET status = 'running' WHERE run_id = ?1",
            [r.run_id],
        )
        .unwrap();
    assert_eq!(
        daemon::plan_start(f.db.conn(), &state).unwrap(),
        StartPlan::Abandon {
            run_id: r.run_id,
            stale_running: true
        }
    );
    // 実行のロックを取った後に確かめ直す: まだ捨ててよければ、今 running かを返す
    assert!(daemon::confirm_abandon(f.db.conn(), &state, r.run_id).unwrap());
    // ロックを取る前に読んだ後で、別のプロセスが状態の写しを記録していたら、捨てずに止まる
    f.db.conn()
        .execute(
            "INSERT INTO run_checkpoints (run_id, ts, state_json) VALUES (?1, 1, '{}')",
            [r.run_id],
        )
        .unwrap();
    let e = daemon::confirm_abandon(f.db.conn(), &state, r.run_id)
        .err()
        .unwrap();
    assert!(e.to_string().contains("変わりました"), "{e}");
    f.db.conn()
        .execute("DELETE FROM run_checkpoints WHERE run_id = ?1", [r.run_id])
        .unwrap();
    daemon::abandon(f.db.conn(), r.run_id).unwrap();
    let status: String =
        f.db.conn()
            .query_row(
                "SELECT status FROM runs WHERE run_id = ?1",
                [r.run_id],
                |x| x.get(0),
            )
            .unwrap();
    assert_eq!(status, "aborted");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 状態の写しがなくても、判断を記録している実行（写しを保存しない版で記録したなど）は、
/// 新しく始めずに止まる（保有を引き継がずに始めないように。#31）。
#[test]
fn run_with_decisions_but_no_checkpoint_is_not_replaced() {
    use crypto_analyzer::daemon::{self, StateFile};
    let dir = std::env::temp_dir().join(format!("ca-paper-nockpt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = RemoveOnDrop(dir.clone());
    let f = fixture_with(Db::open(dir.join("p.db")).unwrap());
    let state = StateFile::new(dir.join("paper.state"));
    let mut s = resume_acc("20000");
    let r = try_run_with(
        &f,
        &mut s,
        Opts {
            stop_after: Some(1),
            ..Opts::new(vec![tick(1), tick(2)])
        },
    )
    .unwrap();
    state.write(r.run_id).unwrap();
    // 写しを保存しない版で記録した実行を再現する
    f.db.conn()
        .execute("DELETE FROM run_checkpoints WHERE run_id = ?1", [r.run_id])
        .unwrap();
    let e = daemon::plan_start(f.db.conn(), &state).err().unwrap();
    assert!(e.to_string().contains("状態の写しがありません"), "{e}");
    assert_eq!(
        state.read().unwrap(),
        Some(r.run_id),
        "状態ファイルは消さない"
    );
    // 複数候補・総当たりの親や候補の実行は、状態ファイルでは扱わない（止まった実行と見なして
    // aborted にしない）
    let (status, n): (String, i64) = (
        f.db.conn()
            .query_row(
                "SELECT status FROM runs WHERE run_id = ?1",
                [r.run_id],
                |x| x.get(0),
            )
            .unwrap(),
        f.db.conn()
            .query_row("SELECT COUNT(*) FROM runs", [], |x| x.get(0))
            .unwrap(),
    );
    f.db.conn()
        .execute(
            "INSERT INTO runs (mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at, parent_run_id)
             SELECT mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at, ?1 FROM runs WHERE run_id = ?1",
            [r.run_id],
        )
        .unwrap();
    let child: i64 = f.db.conn().last_insert_rowid();
    assert_eq!(
        n + 1,
        f.db.conn()
            .query_row("SELECT COUNT(*) FROM runs", [], |x| x.get::<_, i64>(0))
            .unwrap()
    );
    for id in [r.run_id, child] {
        state.write(id).unwrap();
        let e = daemon::plan_start(f.db.conn(), &state).err().unwrap();
        assert!(e.to_string().contains("候補の実行"), "{e}");
    }
    let after: String =
        f.db.conn()
            .query_row(
                "SELECT status FROM runs WHERE run_id = ?1",
                [r.run_id],
                |x| x.get(0),
            )
            .unwrap();
    assert_eq!(after, status, "状態を変えない");
    let _ = std::fs::remove_dir_all(&dir);
}
