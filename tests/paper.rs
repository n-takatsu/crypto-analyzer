//! デモ執行（paper モード）の結合テスト（ネットワークを使わない）。
//!
//! 架空の時刻源・ローソク足の取得元・板の取得元を使う。取引所 `ex` と手数料はテスト用の架空の値。

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec, parse_dec};
use crypto_analyzer::engine::{Clock, ExecModel, FeeMode, PaperOptions, RunConfig, run_paper};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::market_data::CandleSource;
use crypto_analyzer::market_data::book::{BookLevel, BookSource, OrderBook};
use crypto_analyzer::report;
use crypto_analyzer::storage::Db;
use crypto_analyzer::strategy::hold::HoldStrategy;
use crypto_analyzer::{Error, Result};

const HOUR: i64 = 3_600_000;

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

[[watchlists]]
name = "main"
members = [{ asset = "BTC", added_at = "2023-01-01" }]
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
}

impl CandleSource for FakeCandles {
    fn exchange(&self) -> &str {
        "ex"
    }
    fn fetch(&self, _pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
        if self.fails.get() > 0 {
            self.fails.set(self.fails.get() - 1);
            return Err(Error::Fetch("一時的な通信の失敗（テスト）".into()));
        }
        // 確定済みの足に加えて、現在の判断時刻に始まる形成中の足も返す（engine が捨てるはず）
        let last_open = self.available.get();
        let forming = self.now.get();
        Ok((-48..=0)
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

/// 最良売り気配 1,000 万円から 1 万円刻みで 0.002 BTC ずつ並ぶ板。
struct FakeBooks {
    calls: Rc<Cell<usize>>,
}

impl BookSource for FakeBooks {
    fn exchange(&self) -> &str {
        "ex"
    }
    fn order_book(&self, pair: &str) -> Result<OrderBook> {
        self.calls.set(self.calls.get() + 1);
        let lv = |p: i64| BookLevel {
            price: Decimal::from(p),
            qty: dec("0.002"),
        };
        OrderBook::new(
            "ex",
            pair,
            Timestamp(1_717_200_000_000 + self.calls.get() as i64),
            (0..10).map(|i| lv(10_000_000 + i * 10_000)).collect(),
            (0..10).map(|i| lv(9_990_000 - i * 10_000)).collect(),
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
    }
}

struct Fixture {
    db: Db,
    catalog: Catalog,
    available: Rc<Cell<Timestamp>>,
    now: Rc<Cell<Timestamp>>,
    fails: Rc<Cell<u32>>,
    calls: Rc<Cell<usize>>,
    stop: Arc<AtomicBool>,
}

fn fixture() -> Fixture {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    Fixture {
        db,
        catalog,
        available: Rc::new(Cell::new(tick(0))),
        now: Rc::new(Cell::new(tick(0))),
        fails: Rc::new(Cell::new(0)),
        calls: Rc::new(Cell::new(0)),
        stop: Arc::new(AtomicBool::new(false)),
    }
}

fn run(
    f: &Fixture,
    ticks: Vec<Timestamp>,
    hide: Option<Timestamp>,
    stop_after: Option<usize>,
    retries: u32,
) -> crypto_analyzer::engine::RunResult {
    let candles = FakeCandles {
        available: f.available.clone(),
        now: f.now.clone(),
        fails: f.fails.clone(),
    };
    let clock = ScriptClock {
        ticks,
        pos: 0,
        available: f.available.clone(),
        now: f.now.clone(),
        hide,
        stop: f.stop.clone(),
        stop_after,
    };
    let mut s = HoldStrategy::new("BTC");
    run_paper(
        &f.db,
        &f.catalog,
        &mut s,
        &config(),
        PaperOptions {
            candles: &candles,
            books: Box::new(FakeBooks {
                calls: f.calls.clone(),
            }),
            clock: Some(Box::new(clock)),
            stop: f.stop.clone(),
            settle: Duration::ZERO,
            retries,
            retry_wait: Duration::ZERO,
            max_ticks: None,
            snapshot_levels: 5,
        },
    )
    .unwrap()
}

fn count(db: &Db, sql: &str) -> i64 {
    db.conn().query_row(sql, [], |r| r.get(0)).unwrap()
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
    assert_eq!(f.calls.get(), 1);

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
