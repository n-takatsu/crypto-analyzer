//! 実行ループの結合テスト（ネットワークを使わない合成データ）。
//!
//! 取引所 `ex` と手数料はテスト用の架空の値であり、実在の取引所の条件ではない。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rust_decimal::Decimal;
use serde_json::json;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec, parse_dec};
use crypto_analyzer::engine::{ExecModel, FeeMode, RunConfig, SweepConfig, run_backtest};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::storage::{Db, candles::upsert_candles};
use crypto_analyzer::strategy::hold::HoldStrategy;
use crypto_analyzer::strategy::{CostView, Decision, HoldingView, MarketView, Strategy, Target};

const DAY: i64 = 86_400_000;

const CATALOG: &str = r#"
[[exchanges]]
exchange = "ex"
name = "Test exchange"

[[assets]]
asset = "BTC"
[[assets]]
asset = "ETH"
[[assets]]
asset = "ALT"

[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.0001"
qty_step = "0.0001"

[[instruments]]
exchange = "ex"
pair = "eth_jpy"
base = "ETH"
min_order_qty = "0.001"
qty_step = "0.001"

[[instruments]]
exchange = "ex"
pair = "alt_jpy"
base = "ALT"
min_order_qty = "1"
qty_step = "1"

[[fee_schedules]]
exchange = "ex"
effective_from = "2023-01-01"
effective_to = "2024-02-01"
maker_rate = "0"
taker_rate = "0.0012"

[[fee_schedules]]
exchange = "ex"
effective_from = "2024-02-01"
maker_rate = "0"
taker_rate = "0.0005"

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2023-01-01"
fee_qty = "0.0006"

[[instrument_events]]
exchange = "ex"
pair = "alt_jpy"
ts = "2024-01-20"
kind = "delist_announced"
effective_at = "2024-02-10"

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2023-01-01" },
  { asset = "ETH", added_at = "2023-01-01" },
  { asset = "ALT", added_at = "2023-01-01" },
]
"#;

/// 2024-01-01T00:00Z から日足を 60 本作る。価格は start × (1 + growth)^i。
fn candles(start: &str, growth: &str) -> Vec<Candle> {
    let t0 = Timestamp::parse("2024-01-01T00:00:00Z").unwrap();
    let mut p = dec(start);
    let g = Decimal::ONE + dec(growth);
    (0..60)
        .map(|i| {
            let open = p;
            let close = (p * g).round_dp(2);
            p = close;
            Candle {
                open_time: t0.plus_ms(i * DAY),
                open,
                high: open.max(close),
                low: open.min(close),
                close,
                volume: dec("1"),
            }
        })
        .collect()
}

fn setup() -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    let now = Timestamp(0);
    for (pair, start, g) in [
        ("btc_jpy", "10000000", "0.01"),
        ("eth_jpy", "400000", "-0.005"),
        ("alt_jpy", "100", "0.002"),
    ] {
        upsert_candles(
            db.conn(),
            "ex",
            pair,
            Interval::Day1,
            &candles(start, g),
            "test",
            now,
        )
        .unwrap();
    }
    let catalog = Catalog::load(db.conn()).unwrap();
    (db, catalog)
}

fn config() -> RunConfig {
    RunConfig {
        exchange: "ex".into(),
        interval: Interval::Day1,
        range: TimeRange::new(
            Timestamp::parse("2024-01-03").unwrap(),
            Timestamp::parse("2024-02-28").unwrap(),
        )
        .unwrap(),
        watchlist: "main".into(),
        initial_jpy: dec("50000"),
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
        benchmarks: vec!["hold:ETH".into(), "cash".into()],
        split_role: None,
        note: None,
        code_version: None,
        unsupported: vec![],
    }
}

fn query_dec(db: &Db, sql: &str, run_id: i64) -> Decimal {
    let s: String = db.conn().query_row(sql, [run_id], |r| r.get(0)).unwrap();
    parse_dec(&s).unwrap()
}

#[test]
fn hold_btc_matches_benchmark_every_tick() {
    let (db, catalog) = setup();
    let mut s = HoldStrategy::new("BTC");
    let r = run_backtest(&db, &catalog, &mut s, &config()).unwrap();
    assert!(r.ticks > 50);

    let mut stmt = db
        .conn()
        .prepare(
            "SELECT e.total_jpy, b.value_jpy FROM equity_snapshots e
             JOIN benchmark_snapshots b ON b.run_id = e.run_id AND b.ts = e.ts AND b.benchmark = 'hold:BTC'
             WHERE e.run_id = ?1",
        )
        .unwrap();
    let rows: Vec<(String, String)> = stmt
        .query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert_eq!(rows.len(), r.ticks);
    for (a, b) in rows {
        assert_eq!(parse_dec(&a).unwrap(), parse_dec(&b).unwrap());
    }
    let fills: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fills WHERE run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(fills, 1);
    let status: String = db
        .conn()
        .query_row(
            "SELECT status FROM runs WHERE run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(status, "finished");
    // 現金の比較基準は元手のまま
    assert_eq!(
        query_dec(
            &db,
            "SELECT value_jpy FROM benchmark_snapshots WHERE run_id = ?1 AND benchmark = 'cash' ORDER BY ts DESC LIMIT 1",
            r.run_id
        ),
        dec("50000")
    );
}

/// 毎 tick で BTC と ETH を入れ替え、見えている足が判断時刻以前かを検査する戦略。
struct Alternate {
    flip: bool,
    violations: Rc<RefCell<Vec<String>>>,
}

impl Strategy for Alternate {
    fn name(&self) -> &str {
        "alternate"
    }
    fn params(&self) -> serde_json::Value {
        json!({})
    }
    fn decide(&mut self, m: &MarketView, _h: &HoldingView, c: &CostView) -> Decision {
        for a in ["BTC", "ETH", "ALT"] {
            for candle in m.recent(a, 1000) {
                if candle.close_time(Interval::Day1) > m.now() {
                    self.violations
                        .borrow_mut()
                        .push(format!("{a} {:?}", candle.open_time));
                }
            }
        }
        for a in m.universe() {
            assert!(c.fees.contains_key(a));
        }
        self.flip = !self.flip;
        let asset = if self.flip { "BTC" } else { "ETH" };
        Decision {
            target: Target::Hold {
                asset: asset.into(),
                use_yield: false,
            },
            scores: json!({ "flip": self.flip }),
            reason: "テスト用の入れ替え".into(),
        }
    }
}

#[test]
fn no_lookahead_and_fee_change_is_applied() {
    let (db, catalog) = setup();
    let violations = Rc::new(RefCell::new(Vec::new()));
    let mut s = Alternate {
        flip: false,
        violations: violations.clone(),
    };
    let r = run_backtest(&db, &catalog, &mut s, &config()).unwrap();
    assert!(violations.borrow().is_empty(), "{:?}", violations.borrow());

    // 手数料の改定日（2024-02-01 JST）の前後で別の料率・別の fee_schedule_id が使われる
    let change = Timestamp::parse("2024-02-01").unwrap().ms();
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT DISTINCT fee_rate, fee_schedule_id FROM fills WHERE run_id = ?1 AND ts < ?2",
        )
        .unwrap();
    let before: Vec<(String, i64)> = stmt
        .query_map([r.run_id, change], |x| Ok((x.get(0)?, x.get(1)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT DISTINCT fee_rate, fee_schedule_id FROM fills WHERE run_id = ?1 AND ts >= ?2",
        )
        .unwrap();
    let after: Vec<(String, i64)> = stmt
        .query_map([r.run_id, change], |x| Ok((x.get(0)?, x.get(1)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert_eq!(before.len(), 1);
    assert_eq!(after.len(), 1);
    assert_eq!(parse_dec(&before[0].0).unwrap(), dec("0.0012"));
    assert_eq!(parse_dec(&after[0].0).unwrap(), dec("0.0005"));
    assert_ne!(before[0].1, after[0].1);

    // 乗り換えは「売り → 買い」の 2 取引
    let switches: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'switch'",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(switches > 20);
    // 実行の取引所と異なる記録はない（DB の制約でも保証）
    let realized = query_dec(
        &db,
        "SELECT CAST(SUM(CAST(realized_pnl_jpy AS REAL)) AS TEXT) FROM cost_basis_events WHERE run_id = ?1",
        r.run_id,
    );
    assert!(
        realized < Decimal::ZERO,
        "毎日の乗り換えでは手数料と滑りで損失になるはず: {realized}"
    );
}

#[test]
fn delist_announcement_forces_exit_and_removes_from_universe() {
    let (db, catalog) = setup();
    let mut s = HoldStrategy::new("ALT");
    let mut cfg = config();
    cfg.benchmarks = vec!["hold:ALT".into()];
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    let announced = Timestamp::parse("2024-01-20").unwrap().ms();
    // 発表前は ALT を保有
    let before: String = db
        .conn()
        .query_row(
            "SELECT holdings_json FROM equity_snapshots WHERE run_id = ?1 AND ts < ?2 ORDER BY ts DESC LIMIT 1",
            [r.run_id, announced],
            |x| x.get(0),
        )
        .unwrap();
    assert!(before.contains("ALT"), "{before}");
    // 発表後最初の tick で forced_exit
    let (ts, action): (i64, String) = db
        .conn()
        .query_row(
            "SELECT ts, action FROM decisions WHERE run_id = ?1 AND ts >= ?2 ORDER BY ts, decision_id LIMIT 1",
            [r.run_id, announced],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!(action, "forced_exit");
    assert!(ts >= announced);
    // 以後の判断では ALT は対象外で、JPY 待機
    let later: Vec<String> = db
        .conn()
        .prepare("SELECT universe_json FROM decisions WHERE run_id = ?1 AND ts > ?2 AND action <> 'forced_exit'")
        .unwrap()
        .query_map([r.run_id, ts], |x| x.get(0))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert!(!later.is_empty());
    assert!(later.iter().all(|u| !u.contains("ALT")));
    let last: String = db
        .conn()
        .query_row(
            "SELECT holdings_json FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts DESC LIMIT 1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(last, "{}");
    // 比較基準も同じ規則で売却され、JPY になっている
    let bench_last = query_dec(
        &db,
        "SELECT value_jpy FROM benchmark_snapshots WHERE run_id = ?1 AND benchmark = 'hold:ALT' ORDER BY ts DESC LIMIT 1",
        r.run_id,
    );
    let bench_prev = query_dec(
        &db,
        "SELECT value_jpy FROM benchmark_snapshots WHERE run_id = ?1 AND benchmark = 'hold:ALT' ORDER BY ts DESC LIMIT 1 OFFSET 1",
        r.run_id,
    );
    assert_eq!(bench_last, bench_prev);
}

#[test]
fn sweep_moves_profit_to_cold_wallet() {
    let (db, catalog) = setup();
    let mut s = HoldStrategy::new("BTC");
    let mut cfg = config();
    cfg.sweep = Some(SweepConfig {
        base_capital_jpy: dec("50000"),
        threshold_jpy: dec("8000"),
        min_transfer_btc: dec("0.0001"),
        destination: "external_wallet".into(),
        destination_label: "cold-1".into(),
    });
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let n: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM transfers WHERE run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(n >= 1);
    let fee_events: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM cost_basis_events WHERE run_id = ?1 AND kind = 'transfer_fee'",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(fee_events, n);
    let (hot, cold, total): (String, String, String) = db
        .conn()
        .query_row(
            "SELECT hot_jpy, cold_btc, total_jpy FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts DESC LIMIT 1",
            [r.run_id],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
        )
        .unwrap();
    let cold = parse_dec(&cold).unwrap();
    assert!(cold > Decimal::ZERO);
    assert!(parse_dec(&total).unwrap() > parse_dec(&hot).unwrap());
    // 移送後の取引所内評価額は元手付近まで下がっている
    assert!(parse_dec(&hot).unwrap() < dec("50000") + dec("8000") + dec("5000"));
}

#[test]
fn fixed_fee_mode_records_no_schedule() {
    let (db, catalog) = setup();
    let mut s = HoldStrategy::new("BTC");
    let mut cfg = config();
    cfg.fee = FeeMode::Fixed {
        maker: dec("0"),
        taker: dec("0.003"),
    };
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let (rate, id): (String, Option<i64>) = db
        .conn()
        .query_row(
            "SELECT fee_rate, fee_schedule_id FROM fills WHERE run_id = ?1",
            [r.run_id],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!(parse_dec(&rate).unwrap(), dec("0.003"));
    assert_eq!(id, None);
}

#[test]
fn unsupported_settings_are_rejected() {
    let (db, catalog) = setup();
    let mut s = HoldStrategy::new("BTC");
    let mut cfg = config();
    cfg.unsupported = vec!["yield".into()];
    assert!(run_backtest(&db, &catalog, &mut s, &cfg).is_err());
    let mut cfg = config();
    cfg.sweep = Some(SweepConfig {
        base_capital_jpy: dec("50000"),
        threshold_jpy: dec("1"),
        min_transfer_btc: dec("0.0001"),
        destination: "lending".into(),
        destination_label: "x".into(),
    });
    assert!(run_backtest(&db, &catalog, &mut s, &cfg).is_err());
    let runs: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM runs", [], |x| x.get(0))
        .unwrap();
    assert_eq!(runs, 0);
}

#[test]
fn missing_fee_schedule_fails_run_without_partial_tick() {
    let db = Db::open_in_memory().unwrap();
    // 手数料を登録しない
    let catalog_text = CATALOG
        .split("[[fee_schedules]]")
        .next()
        .unwrap()
        .to_string()
        + &CATALOG[CATALOG.find("[[withdrawal_fees]]").unwrap()..];
    import::import_str(db.conn(), &catalog_text).unwrap();
    upsert_candles(
        db.conn(),
        "ex",
        "btc_jpy",
        Interval::Day1,
        &candles("10000000", "0.01"),
        "test",
        Timestamp(0),
    )
    .unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    let mut s = HoldStrategy::new("BTC");
    let mut cfg = config();
    cfg.benchmarks = vec![];
    assert!(run_backtest(&db, &catalog, &mut s, &cfg).is_err());
    let status: String = db
        .conn()
        .query_row("SELECT status FROM runs", [], |x| x.get(0))
        .unwrap();
    assert_eq!(status, "failed");
    let decisions: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM decisions", [], |x| x.get(0))
        .unwrap();
    assert_eq!(decisions, 0, "失敗した tick の記録は残らない");
}
