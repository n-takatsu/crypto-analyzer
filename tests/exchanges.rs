//! 取引所間の比較の結合テスト（合成データ、ネットワークなし）。
//!
//! 取引所 `ex_a`・`ex_b` と手数料はテスト用の架空の値であり、実在の取引所の条件ではない。

use std::collections::HashMap;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec};
use crypto_analyzer::engine::{ExecModel, FeeMode, RunConfig, run_backtest};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report;
use crypto_analyzer::storage::{Db, candles::upsert_candles};
use crypto_analyzer::strategy::hold::HoldStrategy;

const DAY: i64 = 86_400_000;

const CATALOG: &str = r#"
[[exchanges]]
exchange = "ex_a"
name = "Exchange A"
[[exchanges]]
exchange = "ex_b"
name = "Exchange B"

[[assets]]
asset = "BTC"

[[instruments]]
exchange = "ex_a"
pair = "btc_jpy"
base = "BTC"
qty_step = "0.00000001"

[[instruments]]
exchange = "ex_b"
pair = "btc_jpy"
base = "BTC"
qty_step = "0.00000001"

# A はテイカー 0.1%
[[fee_schedules]]
exchange = "ex_a"
effective_from = "2023-01-01"
maker_rate = "0"
taker_rate = "0.001"

# B はテイカー 0.5%
[[fee_schedules]]
exchange = "ex_b"
effective_from = "2023-01-01"
maker_rate = "0"
taker_rate = "0.005"

[[watchlists]]
name = "main"
members = [{ asset = "BTC", added_at = "2023-01-01" }]
"#;

fn t0() -> Timestamp {
    Timestamp::parse("2024-01-01T00:00:00Z").unwrap()
}

fn candles() -> Vec<Candle> {
    (0..20)
        .map(|i| {
            let p = dec("10000000") + Decimal::from(i * 10000);
            Candle {
                open_time: t0().plus_ms(i * DAY),
                open: p,
                high: p,
                low: p,
                close: p,
                volume: dec("1"),
            }
        })
        .collect()
}

fn setup() -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    for ex in ["ex_a", "ex_b"] {
        upsert_candles(
            db.conn(),
            ex,
            "btc_jpy",
            Interval::Day1,
            &candles(),
            "test",
            Timestamp(0),
        )
        .unwrap();
    }
    let catalog = Catalog::load(db.conn()).unwrap();
    (db, catalog)
}

fn config(exchange: &str, fee: FeeMode, initial: &str) -> RunConfig {
    RunConfig {
        exchange: exchange.into(),
        interval: Interval::Day1,
        range: TimeRange::new(t0().plus_ms(DAY), t0().plus_ms(15 * DAY)).unwrap(),
        watchlist: "main".into(),
        initial_jpy: dec(initial),
        fee,
        exec_model: ExecModel {
            default: PriceModel {
                half_spread_rate: Decimal::ZERO,
                slippage_rate: Decimal::ZERO,
            },
            per_pair: HashMap::new(),
            delist_slippage_rate: Decimal::ZERO,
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
    }
}

fn historical(fee_exchange: Option<&str>) -> FeeMode {
    FeeMode::Historical {
        fee_exchange: fee_exchange.map(str::to_string),
    }
}

fn run(db: &Db, catalog: &Catalog, cfg: &RunConfig) -> i64 {
    let mut s = HoldStrategy::new("BTC");
    run_backtest(db, catalog, &mut s, cfg).unwrap().run_id
}

#[test]
fn runs_that_differ_only_by_exchange_or_fee_schedule_are_compared() {
    let (db, catalog) = setup();
    let a = run(&db, &catalog, &config("ex_a", historical(None), "100000"));
    let b = run(&db, &catalog, &config("ex_b", historical(None), "100000"));
    // A の価格で B の手数料体系を当てた仮定比較
    let a_with_b_fee = run(
        &db,
        &catalog,
        &config("ex_a", historical(Some("ex_b")), "100000"),
    );
    // 元手が違う実行は比較の対象にしない
    let other = run(&db, &catalog, &config("ex_b", historical(None), "50000"));

    let peers = report::exchange_peers(db.conn(), a).unwrap();
    assert_eq!(peers, vec![a, b, a_with_b_fee]);
    assert!(!peers.contains(&other));
    assert_eq!(report::exchange_peers(db.conn(), b).unwrap(), peers);
    // 足の間隔が違う実行は並べない
    db.conn()
        .execute("UPDATE runs SET interval = '1hour' WHERE run_id = ?1", [b])
        .unwrap();
    assert!(!report::exchange_peers(db.conn(), a).unwrap().contains(&b));
    db.conn()
        .execute("UPDATE runs SET interval = '1day' WHERE run_id = ?1", [b])
        .unwrap();
    assert!(report::exchange_peers(db.conn(), 9999).is_err());

    let rows = report::compare_rows(db.conn(), &peers, None).unwrap();
    let fee = |id: i64| rows.iter().find(|r| r.metrics.run_id == id).unwrap();
    // 買いの手数料: 100,000 円の予算に対し A は 0.1%、B は 0.5% の水準
    assert!(fee(a).metrics.fee_jpy < fee(b).metrics.fee_jpy);
    // 価格が同じなので、B の手数料体系を当てた A は B と同じ手数料・評価額になる
    assert_eq!(fee(a_with_b_fee).metrics.fee_jpy, fee(b).metrics.fee_jpy);
    assert_eq!(
        fee(a_with_b_fee).metrics.final_total_jpy,
        fee(b).metrics.final_total_jpy
    );
    assert_eq!(fee(a).fee_label(), "履歴");
    assert_eq!(fee(a_with_b_fee).fee_label(), "ex_b の体系");

    let table = report::compare_table(db.conn(), &peers, None).unwrap();
    assert!(table.contains("| ex_a | 履歴 |"), "{table}");
    assert!(table.contains("| ex_b | 履歴 |"), "{table}");
    assert!(table.contains("| ex_a | ex_b の体系 |"), "{table}");

    let mut csv = Vec::new();
    assert_eq!(
        report::compare_csv(db.conn(), &peers, None, &mut csv).unwrap(),
        3
    );
    let text = String::from_utf8(csv).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].starts_with("run_id,status,exchange,fee_mode,fee_exchange,"));
    assert!(lines[3].starts_with(&format!("{a_with_b_fee},finished,ex_a,historical,ex_b,")));
}
