//! ストレスシナリオ（#15、docs/architecture.md §9.6）の結合テスト（ネットワークを使わない合成データ）。
//!
//! 取引所 `ex`・手数料・価格・損失率はテスト用の架空の値であり、実在の条件や推奨値ではない。

use std::collections::HashMap;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::config::GridSpec;
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec, parse_dec};
use crypto_analyzer::engine::grid::run_grid;
use crypto_analyzer::engine::{
    ExchangeHaircut, ExecModel, FeeMode, RunConfig, ScenarioConfig, SweepConfig, run_backtest,
};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report;
use crypto_analyzer::storage::{Db, candles::upsert_candles};
use crypto_analyzer::strategy::StrategyParams;
use crypto_analyzer::strategy::hold::HoldStrategy;
use crypto_analyzer::strategy::momentum::MomentumParams;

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
[[assets]]
asset = "DEL"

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

[[instruments]]
exchange = "ex"
pair = "del_jpy"
base = "DEL"
min_order_qty = "1"
qty_step = "1"

[[fee_schedules]]
exchange = "ex"
effective_from = "2023-01-01"
maker_rate = "0"
taker_rate = "0.0012"

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2023-01-01"
fee_qty = "0.0006"

# ALT: 廃止が発表され、発表後に売却する
[[instrument_events]]
exchange = "ex"
pair = "alt_jpy"
ts = "2024-01-20"
kind = "delist_announced"
effective_at = "2024-02-10"

# DEL: 発表なしで、換金価格 50 円で強制換金される
[[instrument_events]]
exchange = "ex"
pair = "del_jpy"
ts = "2024-01-25"
kind = "forced_conversion"
price = "50"

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2023-01-01" },
  { asset = "ETH", added_at = "2023-01-01" },
  { asset = "ALT", added_at = "2023-01-01" },
  { asset = "DEL", added_at = "2023-01-01" },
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
    for (pair, start, g) in [
        ("btc_jpy", "10000000", "0.01"),
        ("eth_jpy", "400000", "-0.005"),
        ("alt_jpy", "100", "0.002"),
        ("del_jpy", "100", "0"),
    ] {
        upsert_candles(
            db.conn(),
            "ex",
            pair,
            Interval::Day1,
            &candles(start, g),
            "test",
            Timestamp(0),
        )
        .unwrap();
    }
    let catalog = Catalog::load(db.conn()).unwrap();
    (db, catalog)
}

fn config(benchmarks: &[&str]) -> RunConfig {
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
        yield_cfg: None,
        benchmarks: benchmarks.iter().map(|b| b.to_string()).collect(),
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

fn delist(x: &str) -> Option<ScenarioConfig> {
    Some(ScenarioConfig {
        delist_haircut: Some(dec(x)),
        exchange_haircut: None,
    })
}

fn dec_at(db: &Db, sql: &str, p: impl rusqlite::Params) -> Decimal {
    let s: String = db.conn().query_row(sql, p, |r| r.get(0)).unwrap();
    parse_dec(&s).unwrap()
}

fn bench_last(db: &Db, run_id: i64, name: &str) -> Decimal {
    dec_at(
        db,
        "SELECT value_jpy FROM benchmark_snapshots WHERE run_id = ?1 AND benchmark = ?2 ORDER BY ts DESC LIMIT 1",
        rusqlite::params![run_id, name],
    )
}

/// 換金割引: 廃止発表後の売却は、通常の廃止時の売却コストに加えて割引の比率だけ安く売る。
/// 比較基準も同じ割引で売り、安くなった分を scenario_events に記録する。
#[test]
fn delist_haircut_lowers_the_sale_after_announcement() {
    let (db, catalog) = setup();
    let mut s = HoldStrategy::new("ALT");
    let base = run_backtest(&db, &catalog, &mut s, &config(&["hold:ALT"])).unwrap();
    let mut cfg = config(&["hold:ALT"]);
    cfg.scenario = delist("0.3");
    let mut s = HoldStrategy::new("ALT");
    let scn = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    let sale = |run: i64| -> (Decimal, Decimal, Decimal) {
        let (p, q, r): (String, String, String) = db
            .conn()
            .query_row(
                "SELECT price, qty, ref_price FROM fills WHERE run_id = ?1 AND pair = 'alt_jpy' AND side = 'sell'",
                [run],
                |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
            )
            .unwrap();
        (
            parse_dec(&p).unwrap(),
            parse_dec(&q).unwrap(),
            parse_dec(&r).unwrap(),
        )
    };
    let (p0, q0, r0) = sale(base.run_id);
    let (p1, q1, r1) = sale(scn.run_id);
    assert_eq!((q0, r0), (q1, r1), "売る数量と基準価格は同じ");
    // 基準価格 ×（1 − 半スプレッド − 廃止時の滑り）と、さらに換金割引を引いた価格
    assert_eq!(p0, r0 * dec("0.9795"));
    assert_eq!(p1, r0 * dec("0.6795"));

    // 安くなった分（基準価格 × 割引 × 数量）を記録する
    let (kind, asset, qty, lost): (String, String, String, String) = db
        .conn()
        .query_row(
            "SELECT kind, asset, qty_lost, jpy_value_lost FROM scenario_events WHERE run_id = ?1",
            [scn.run_id],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)),
        )
        .unwrap();
    assert_eq!((kind.as_str(), asset.as_str()), ("delist_haircut", "ALT"));
    assert_eq!(parse_dec(&qty).unwrap(), q1);
    assert_eq!(parse_dec(&lost).unwrap(), r0 * dec("0.3") * q1);
    let none: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM scenario_events WHERE run_id = ?1",
            [base.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(none, 0, "シナリオのない実行には記録しない");

    // 比較基準も同じ割引で売る（同じ数量・同じ基準価格なので、売却代金の差は割引の分）
    let b0 = bench_last(&db, base.run_id, "hold:ALT");
    let b1 = bench_last(&db, scn.run_id, "hold:ALT");
    let fee = dec("0.0012");
    assert_eq!(b0 - b1, r0 * dec("0.3") * q0 * (Decimal::ONE - fee));

    // 比較の表に、シナリオと損失の合計が出る
    let table = report::compare_table(db.conn(), &[base.run_id, scn.run_id], None).unwrap();
    assert!(table.contains("換金割引 30%"), "{table}");
    let peers = report::scenario_peers(db.conn(), base.run_id).unwrap();
    assert_eq!(peers, vec![base.run_id, scn.run_id]);
    let summary = report::summary(db.conn(), scn.run_id).unwrap();
    assert!(
        summary.contains("ストレスシナリオ 換金割引 30%"),
        "{summary}"
    );
}

/// 強制換金: 換金価格から割引の比率を引いた価格で換える。比較基準も同じ。
#[test]
fn forced_conversion_is_discounted() {
    let (db, catalog) = setup();
    let mut s = HoldStrategy::new("DEL");
    let base = run_backtest(&db, &catalog, &mut s, &config(&["hold:DEL"])).unwrap();
    let mut cfg = config(&["hold:DEL"]);
    cfg.scenario = delist("0.3");
    let mut s = HoldStrategy::new("DEL");
    let scn = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    let conv = |run: i64| -> (Decimal, Decimal) {
        let (p, q): (String, String) = db
            .conn()
            .query_row(
                "SELECT price, qty FROM fills WHERE run_id = ?1 AND pair = 'del_jpy' AND side = 'sell'",
                [run],
                |x| Ok((x.get(0)?, x.get(1)?)),
            )
            .unwrap();
        (parse_dec(&p).unwrap(), parse_dec(&q).unwrap())
    };
    let (p0, q0) = conv(base.run_id);
    let (p1, q1) = conv(scn.run_id);
    assert_eq!((p0, p1), (dec("50"), dec("35")));
    assert_eq!(q0, q1);
    // 税務記録は強制換金として、割引後の価格で処分する
    let amount = dec_at(
        &db,
        "SELECT jpy_amount FROM cost_basis_events WHERE run_id = ?1 AND kind = 'forced_conversion'",
        [scn.run_id],
    );
    assert_eq!(amount, dec("35") * q1);
    let lost = dec_at(
        &db,
        "SELECT jpy_value_lost FROM scenario_events WHERE run_id = ?1 AND kind = 'delist_haircut'",
        [scn.run_id],
    );
    assert_eq!(lost, dec("15") * q1);
    // 比較基準も 35 円で換える（同じ数量を持つので、差は 15 円 × 数量）
    let b0 = bench_last(&db, base.run_id, "hold:DEL");
    let b1 = bench_last(&db, scn.run_id, "hold:DEL");
    assert_eq!(b0 - b1, dec("15") * q0);
    // 要約のビューにも損失が出る
    let v: f64 = db
        .conn()
        .query_row(
            "SELECT scenario_loss_jpy FROM v_run_summary WHERE run_id = ?1",
            [scn.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(Decimal::try_from(v).unwrap(), lost);
}

/// 取引所内資産の毀損: 指定時刻以後の最初の判断時刻に、取引所内の JPY と保有を失う。移送済み（cold）は
/// 減らない。比較基準も同じ割合で失う。
#[test]
fn exchange_haircut_hits_hot_assets_and_benchmarks_but_not_cold() {
    let (db, catalog) = setup();
    let sweep = SweepConfig {
        base_capital_jpy: dec("50000"),
        threshold_jpy: dec("8000"),
        min_transfer_btc: dec("0.0001"),
        destination: "external_wallet".into(),
        destination_label: "cold-1".into(),
    };
    let mut cfg = config(&["hold:ETH", "cash"]);
    cfg.sweep = Some(sweep.clone());
    let mut s = HoldStrategy::new("BTC");
    let base = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let at = Timestamp::parse("2024-02-10").unwrap();
    cfg.scenario = Some(ScenarioConfig {
        delist_haircut: None,
        exchange_haircut: Some(ExchangeHaircut {
            at,
            rate: dec("0.5"),
            unprotected_rate: dec("1"),
        }),
    });
    let mut s = HoldStrategy::new("BTC");
    let scn = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    type Snap = (i64, Decimal, Decimal, Decimal, Decimal);
    // (ts, jpy, BTC の取引所内の数量, 移送済みの BTC, 取引所内の評価額)
    let snap = |run: i64, sql_ts: &str| -> Snap {
        let (ts, jpy, h, cold, hot): (i64, String, String, String, String) = db
            .conn()
            .query_row(
                &format!(
                    "SELECT ts, jpy_balance, holdings_json, cold_btc, hot_jpy FROM equity_snapshots
                     WHERE run_id = ?1 AND {sql_ts}"
                ),
                rusqlite::params![run, at.ms()],
                |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?, x.get(4)?)),
            )
            .unwrap();
        let h: serde_json::Value = serde_json::from_str(&h).unwrap();
        let btc = h
            .get("BTC")
            .and_then(|v| v.as_str())
            .map(|v| parse_dec(v).unwrap())
            .unwrap_or_default();
        (
            ts,
            parse_dec(&jpy).unwrap(),
            btc,
            parse_dec(&cold).unwrap(),
            parse_dec(&hot).unwrap(),
        )
    };
    let before = "ts < ?2 ORDER BY ts DESC LIMIT 1";
    let after = "ts >= ?2 ORDER BY ts LIMIT 1";
    // 毀損の前までは、シナリオのない実行と同じ
    assert_eq!(snap(base.run_id, before), snap(scn.run_id, before));
    let (_, jpy0, btc0, cold0, _) = snap(scn.run_id, before);
    let (t, jpy1, btc1, cold1, hot1) = snap(scn.run_id, after);
    assert!(cold0 > Decimal::ZERO, "移送済みの BTC がある状態で確かめる");
    assert_eq!(jpy1, jpy0 * dec("0.5"));
    assert_eq!(btc1, btc0 * dec("0.5"));
    assert_eq!(cold1, cold0, "移送済みは減らない");

    // scenario_events に 1 行（全資産）、cost_basis_events に BTC の減少を記録する
    let (ts, kind, asset, lost, sid): (i64, String, Option<String>, String, i64) = db
        .conn()
        .query_row(
            "SELECT ts, kind, asset, jpy_value_lost, scenario_event_id FROM scenario_events WHERE run_id = ?1",
            [scn.run_id],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?, x.get(4)?)),
        )
        .unwrap();
    assert_eq!((ts, kind.as_str(), asset), (t, "exchange_haircut", None));
    // 失った評価額は、残った取引所内の評価額と同じ（損失率 50%）
    assert_eq!(parse_dec(&lost).unwrap(), hot1);
    let (q, linked): (String, i64) = db
        .conn()
        .query_row(
            "SELECT qty_change, scenario_event_id FROM cost_basis_events WHERE run_id = ?1 AND kind = 'loss_writeoff'",
            [scn.run_id],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!(parse_dec(&q).unwrap(), -(btc0 * dec("0.5")));
    assert_eq!(linked, sid);
    let writeoffs: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM cost_basis_events WHERE run_id = ?1 AND kind = 'loss_writeoff'",
            [scn.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(writeoffs, 1, "1 回だけ当てる");

    // 比較基準も同じ割合で失う（その後も保有と現金の比率のまま）
    let last: i64 = db
        .conn()
        .query_row(
            "SELECT MAX(ts) FROM benchmark_snapshots WHERE run_id = ?1",
            [scn.run_id],
            |x| x.get(0),
        )
        .unwrap();
    for b in ["hold:ETH", "cash"] {
        for when in [t, last] {
            let v = |run: i64| {
                dec_at(
                    &db,
                    "SELECT value_jpy FROM benchmark_snapshots WHERE run_id = ?1 AND benchmark = ?2 AND ts = ?3",
                    rusqlite::params![run, b, when],
                )
            };
            assert_eq!(v(scn.run_id), v(base.run_id) * dec("0.5"), "{b} {when}");
        }
    }
}

/// 期間の外の毀損の時刻や、範囲外の損失率は受け付けない（実行を登録しない）。
#[test]
fn invalid_scenarios_are_rejected() {
    let (db, catalog) = setup();
    let bad = [
        ScenarioConfig {
            delist_haircut: None,
            exchange_haircut: Some(ExchangeHaircut {
                at: Timestamp::parse("2024-03-15").unwrap(),
                rate: dec("0.5"),
                unprotected_rate: dec("1"),
            }),
        },
        ScenarioConfig {
            delist_haircut: Some(dec("1")),
            exchange_haircut: None,
        },
        ScenarioConfig::default(),
    ];
    for sc in bad {
        let mut cfg = config(&[]);
        cfg.scenario = Some(sc);
        let mut s = HoldStrategy::new("BTC");
        assert!(run_backtest(&db, &catalog, &mut s, &cfg).is_err());
    }
    let runs: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM runs", [], |x| x.get(0))
        .unwrap();
    assert_eq!(runs, 0);
}

fn exchange(at: &str) -> Option<ScenarioConfig> {
    Some(ScenarioConfig {
        delist_haircut: None,
        exchange_haircut: Some(ExchangeHaircut {
            at: Timestamp::parse(at).unwrap(),
            rate: dec("0.5"),
            unprotected_rate: dec("0.5"),
        }),
    })
}

/// 毀損の時刻が期間の中でも、その後に判断時刻がなければ当てられない。比較の表と要約で
/// 「未適用」と分かるようにする（損失 0 で当てた場合と見分ける）。
#[test]
fn exchange_haircut_after_the_last_decision_is_marked_as_not_applied() {
    let (db, catalog) = setup();
    // 実行の期間の終わり（JST の 0 時）。最後の判断時刻（足の確定時刻、JST の 9 時）より後
    let mut cfg = config(&[]);
    cfg.scenario = exchange("2024-02-28");
    let mut s = HoldStrategy::new("BTC");
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let table = report::compare_table(db.conn(), &[r.run_id], None).unwrap();
    assert!(table.contains("（毀損は未適用）"), "{table}");
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(summary.contains("当てていません"), "{summary}");
    // CSV でも見分けられる
    let mut csv = Vec::new();
    report::compare_csv(db.conn(), &[r.run_id], None, &mut csv).unwrap();
    let csv = String::from_utf8(csv).unwrap();
    assert!(csv.lines().nth(1).unwrap().ends_with(",true"), "{csv}");

    // 当てた実行（損失がある）は未適用と出さない
    let mut cfg = config(&[]);
    cfg.scenario = exchange("2024-02-10");
    let mut s = HoldStrategy::new("BTC");
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let table = report::compare_table(db.conn(), &[r.run_id], None).unwrap();
    assert!(!table.contains("未適用"), "{table}");
}

/// パラメータ総当たりで期間を分けると、毀損の時刻は両方の期間に入らない。子の実行を作る前に拒否する。
#[test]
fn grid_with_split_rejects_an_exchange_haircut_before_running() {
    let (db, catalog) = setup();
    let mut cfg = config(&[]);
    cfg.scenario = exchange("2024-01-10");
    let spec = GridSpec {
        combos: vec![StrategyParams::Momentum(MomentumParams {
            lookback: 3,
            switch_threshold: dec("0.1"),
            min_return: dec("0"),
            cost_aware: true,
        })],
        train: TimeRange::new(
            Timestamp::parse("2024-01-03").unwrap(),
            Timestamp::parse("2024-01-31").unwrap(),
        )
        .unwrap(),
        test: Some(
            TimeRange::new(
                Timestamp::parse("2024-02-01").unwrap(),
                Timestamp::parse("2024-02-28").unwrap(),
            )
            .unwrap(),
        ),
    };
    let e = run_grid(&db, &catalog, &cfg, &spec).unwrap_err();
    assert!(e.to_string().contains("確認用（test）"), "{e}");
    let runs: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM runs", [], |x| x.get(0))
        .unwrap();
    assert_eq!(runs, 0, "親も子も作らない");

    // 換金割引だけなら（時刻がないので）期間を分けても使える。親の実行にもシナリオを記録する
    cfg.scenario = delist("0.3");
    let g = run_grid(&db, &catalog, &cfg, &spec).unwrap();
    let parent: Option<String> = db
        .conn()
        .query_row(
            "SELECT scenario_json FROM runs WHERE run_id = ?1",
            [g.parent_run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(parent.unwrap().contains("delist_haircut"));
}

/// 期間を分けないパラメータ総当たりでは毀損を使える。親の実行は自分では売買しないので、
/// 「未適用」とは出さない（子の実行が当てる）。
#[test]
fn unsplit_grid_applies_the_haircut_in_children_and_parent_is_not_marked() {
    let (db, catalog) = setup();
    let mut cfg = config(&[]);
    cfg.scenario = exchange("2024-02-10");
    let spec = GridSpec {
        combos: vec![StrategyParams::Momentum(MomentumParams {
            lookback: 3,
            switch_threshold: dec("0.1"),
            min_return: dec("0"),
            cost_aware: true,
        })],
        train: cfg.range,
        test: None,
    };
    let g = run_grid(&db, &catalog, &cfg, &spec).unwrap();
    let child = g.rows[0].train_run;
    let applied: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM scenario_events WHERE run_id = ?1 AND kind = 'exchange_haircut'",
            [child],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(applied, 1, "子の実行で当てる");
    let table = report::compare_table(db.conn(), &[g.parent_run_id, child], None).unwrap();
    assert!(!table.contains("未適用"), "{table}");
}
