//! 逆張り戦略と、複数パターンのリスク別比較の結合テスト（#19、ネットワークを使わない合成データ）。
//!
//! 取引所 `ex`・手数料・価格はテスト用の架空の値であり、実在の取引所の条件ではない。
//! パラメータは動作確認用の値で、推奨値ではない。

use std::collections::HashMap;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::config::RunFile;
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec};
use crypto_analyzer::engine::grid::run_grid;
use crypto_analyzer::engine::set::{Candidate, run_backtest_set};
use crypto_analyzer::engine::{ExecModel, FeeMode, RunConfig, run_backtest};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report;
use crypto_analyzer::report::risk::{RiskMeasure, RiskOptions, RiskSort};
use crypto_analyzer::storage::{Db, candles::upsert_candles};
use crypto_analyzer::strategy::hold::HoldStrategy;
use crypto_analyzer::strategy::mean_reversion::{HoldBasis, MeanReversion, MeanReversionParams};
use crypto_analyzer::strategy::momentum::{MomentumParams, MomentumRotation};

const DAY: i64 = 86_400_000;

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

fn day(d: &str) -> Timestamp {
    Timestamp::parse(d).unwrap()
}

/// 2024-01-01 から日足を作る（終値の列から）。
fn candles(closes: &[Decimal]) -> Vec<Candle> {
    let t0 = day("2024-01-01");
    let mut prev = closes[0];
    closes
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            let open = prev;
            prev = c;
            Candle {
                open_time: t0.plus_ms(i as i64 * DAY),
                open,
                high: open.max(c),
                low: open.min(c),
                close: c,
                volume: dec("1"),
            }
        })
        .collect()
}

/// BTC は毎日 +0.5%。ETH は 1/1〜1/10 は横ばい、1/11〜1/15 に毎日 −5%、その後毎日 +3%。
fn setup() -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    let mut btc = vec![dec("10000000")];
    let mut eth = vec![dec("400000")];
    for i in 1..45 {
        let b = *btc.last().unwrap() * dec("1.005");
        btc.push(b.round_dp(2));
        let g = if i < 10 {
            dec("1")
        } else if i < 15 {
            dec("0.95")
        } else {
            dec("1.03")
        };
        let e = *eth.last().unwrap() * g;
        eth.push(e.round_dp(2));
    }
    for (pair, cs) in [("btc_jpy", candles(&btc)), ("eth_jpy", candles(&eth))] {
        upsert_candles(
            db.conn(),
            "ex",
            pair,
            Interval::Day1,
            &cs,
            "test",
            Timestamp(0),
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
        range: TimeRange::new(day("2024-01-06"), day("2024-02-10")).unwrap(),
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

fn mr_params() -> MeanReversionParams {
    MeanReversionParams {
        lookback: 3,
        entry_drop: dec("0.10"),
        max_hold_bars: 0,
        hold_basis: HoldBasis::Bars,
        interval: Interval::Day1,
    }
}

fn actions(db: &Db, run_id: i64) -> Vec<(Timestamp, String, Option<String>)> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT ts, action, target_asset FROM decisions WHERE run_id = ?1 AND action != 'hold' ORDER BY ts",
        )
        .unwrap();
    stmt.query_map([run_id], |r| {
        Ok((Timestamp(r.get(0)?), r.get(1)?, r.get(2)?))
    })
    .unwrap()
    .map(|x| x.unwrap())
    .collect()
}

#[test]
fn mean_reversion_buys_after_a_drop_and_sells_back_at_the_mean() {
    let (db, catalog) = setup();
    let mut s = MeanReversion::new(mr_params()).unwrap();
    let r = run_backtest(&db, &catalog, &mut s, &config()).unwrap();
    let acts = actions(&db, r.run_id);
    // ETH が 3 日で 10% 以上下げたところで買い、平均に戻ったところで売って JPY に戻る
    let enter = acts
        .iter()
        .find(|(_, a, _)| a == "enter")
        .expect("買いがある");
    assert_eq!(enter.2.as_deref(), Some("ETH"));
    assert!(
        enter.0 >= day("2024-01-14") && enter.0 <= day("2024-01-16"),
        "{acts:?}"
    );
    let exit = acts
        .iter()
        .find(|(t, a, _)| a == "to_cash" && *t > enter.0)
        .expect("売りがある");
    assert!(exit.0 <= day("2024-01-25"), "{acts:?}");
    // 戦略名とパラメータを記録する
    let (name, params): (String, String) = db
        .conn()
        .query_row(
            "SELECT strategy, params_json FROM runs WHERE run_id = ?1",
            [r.run_id],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!(name, "mean_reversion");
    assert!(params.contains("\"entry_drop\":\"0.1"), "{params}");
}

#[test]
fn mean_reversion_runs_in_the_parameter_grid() {
    let (db, catalog) = setup();
    let toml = r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-06"
to = "2024-02-10"
watchlist = "main"
initial_jpy = "50000"

[strategy]
name = "mean_reversion"
lookback = 3
entry_drop = "0.10"

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"

[grid]
entry_drop = ["0.05", "0.10"]
max_hold_bars = [0, 5]

[split]
train_from = "2024-01-06"
train_to = "2024-01-25"
test_from = "2024-01-25"
test_to = "2024-02-10"
"#;
    let file = RunFile::parse(toml).unwrap();
    let spec = file.grid_spec().unwrap();
    assert_eq!(spec.combos.len(), 4);
    let g = run_grid(&db, &catalog, &file.to_run_config(None).unwrap(), &spec).unwrap();
    assert_eq!(g.rows.len(), 4);
    let parent: String = db
        .conn()
        .query_row(
            "SELECT strategy FROM runs WHERE run_id = ?1",
            [g.parent_run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(parent, "grid:mean_reversion");
    assert_eq!(
        report::children_of(db.conn(), g.parent_run_id)
            .unwrap()
            .len(),
        8
    );
}

fn candidates() -> Vec<Candidate> {
    vec![
        Candidate {
            label: "hold".into(),
            strategy: Box::new(HoldStrategy::new("BTC")),
            cfg: config(),
        },
        Candidate {
            label: "momentum".into(),
            strategy: Box::new(
                MomentumRotation::new(MomentumParams {
                    lookback: 3,
                    switch_threshold: dec("0.05"),
                    min_return: dec("0"),
                    cost_aware: true,
                })
                .unwrap(),
            ),
            cfg: config(),
        },
        Candidate {
            label: "reversion".into(),
            strategy: Box::new(MeanReversion::new(mr_params()).unwrap()),
            cfg: config(),
        },
    ]
}

#[test]
fn backtest_set_records_each_candidate_and_compares_risk() {
    let (db, catalog) = setup();
    let mut cs = candidates();
    let r = run_backtest_set(&db, &catalog, &mut cs).unwrap();
    assert_eq!(r.candidates.len(), 3);
    assert!(
        r.candidates
            .iter()
            .all(|c| c.status == "finished" && c.error.is_none())
    );
    let children = report::children_of(db.conn(), r.parent_run_id).unwrap();
    assert_eq!(children.len(), 3);
    // 親の実行は比較の対象（取引所の比較など）に混ぜない
    assert!(
        !report::exchange_peers(db.conn(), children[0])
            .unwrap()
            .contains(&r.parent_run_id)
    );
    // 各候補は自分の設定のまま記録される（実行中に設定を切り替えない）
    let strategies: Vec<String> = children
        .iter()
        .map(|id| {
            db.conn()
                .query_row("SELECT strategy FROM runs WHERE run_id = ?1", [id], |x| {
                    x.get(0)
                })
                .unwrap()
        })
        .collect();
    assert_eq!(
        strategies,
        vec!["hold", "momentum_rotation", "mean_reversion"]
    );

    // リスクの比較表: 候補の名前、区分、並べ替え
    let opts = RiskOptions {
        window_days: Some(7),
        bucket_by: RiskMeasure::MaxDrawdown,
        levels: vec![dec("0.01"), dec("0.05")],
        sort: RiskSort::MaxDrawdown,
        ..Default::default()
    };
    let rows = report::risk::risk_rows(db.conn(), &children, &opts).unwrap();
    assert_eq!(rows.len(), 3);
    let labels: Vec<&str> = rows.iter().filter_map(|r| r.label.as_deref()).collect();
    assert_eq!(labels.len(), 3);
    assert!(
        rows.windows(2)
            .all(|w| w[0].risk.all.max_drawdown <= w[1].risk.all.max_drawdown)
    );
    // BTC の保有は毎日上がるので、ドローダウンは売買コストの分だけ
    let hold = rows
        .iter()
        .find(|r| r.label.as_deref() == Some("hold"))
        .unwrap();
    assert_eq!(hold.bucket.as_deref(), Some("低"));
    assert!(hold.risk.recent.as_ref().unwrap().days == 7);
    let table = report::risk::risk_table(db.conn(), &children, &opts).unwrap();
    assert!(table.contains("| reversion |"), "{table}");
    assert!(table.contains("区分（最大ドローダウン）"), "{table}");
    assert!(
        !table.contains("おすすめ") && !table.contains("最良"),
        "{table}"
    );
    let mut csv = Vec::new();
    assert_eq!(
        report::risk::risk_csv(db.conn(), &children, &opts, &mut csv).unwrap(),
        3
    );
    let csv = String::from_utf8(csv).unwrap();
    assert!(
        csv.lines()
            .next()
            .unwrap()
            .starts_with("run_id,label,status,")
    );

    // 集計時点より後の記録は使わない
    let early = RiskOptions {
        as_of: Some(day("2024-01-10")),
        ..Default::default()
    };
    let rows = report::risk::risk_rows(db.conn(), &children[..1], &early).unwrap();
    assert!(rows[0].risk.all.days <= 5, "{:?}", rows[0].risk.all);

    // 最初の記録より前の集計時点では、最大DDは欠測（0% にしない）で、区分も付けない
    let none = RiskOptions {
        as_of: Some(day("2000-01-01")),
        levels: vec![dec("0.1"), dec("0.25")],
        window_days: Some(7),
        ..Default::default()
    };
    let rows = report::risk::risk_rows(db.conn(), &children[..1], &none).unwrap();
    assert_eq!(rows[0].risk.all.max_drawdown, None);
    assert_eq!(rows[0].risk.recent.as_ref().unwrap().max_drawdown, None);
    assert_eq!(rows[0].bucket, None);

    // --sort run は、指定の順によらず実行 ID の昇順
    let reversed: Vec<i64> = children.iter().rev().copied().collect();
    let rows = report::risk::risk_rows(db.conn(), &reversed, &RiskOptions::default()).unwrap();
    let mut ids: Vec<i64> = rows.iter().map(|r| r.run_id).collect();
    let sorted = {
        let mut v = ids.clone();
        v.sort();
        v
    };
    assert_eq!(ids, sorted);
    ids.dedup();
    assert_eq!(ids.len(), children.len());
}

#[test]
fn backtest_set_parent_fails_when_every_candidate_fails() {
    let (db, catalog) = setup();
    let mut cs = candidates();
    for c in &mut cs {
        c.cfg.watchlist = "nope".into();
    }
    let r = run_backtest_set(&db, &catalog, &mut cs).unwrap();
    assert!(r.candidates.iter().all(|c| c.status == "failed"));
    let status: String = db
        .conn()
        .query_row(
            "SELECT status FROM runs WHERE run_id = ?1",
            [r.parent_run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
}

#[test]
fn failed_candidate_does_not_stop_the_others_and_conditions_must_match() {
    let (db, catalog) = setup();
    let mut cs = candidates();
    // 存在しない銘柄リスト: 準備で失敗する
    cs[1].cfg.watchlist = "nope".into();
    let r = run_backtest_set(&db, &catalog, &mut cs).unwrap();
    assert_eq!(r.candidates[1].status, "failed");
    assert!(r.candidates[1].error.is_some());
    assert_eq!(r.candidates[0].status, "finished");
    assert_eq!(r.candidates[2].status, "finished");
    assert_eq!(
        report::children_of(db.conn(), r.parent_run_id)
            .unwrap()
            .len(),
        2
    );

    // 期間・元手などが違う候補は比べられない。名前の重複も認めない
    let mut cs = candidates();
    cs[2].cfg.initial_jpy = dec("10000");
    let e = run_backtest_set(&db, &catalog, &mut cs)
        .unwrap_err()
        .to_string();
    // 違う項目を、両方の値とともに示す
    assert!(e.contains("元手 10000 円と 50000 円"), "{e}");
    assert!(!e.contains("期間 "), "{e}");
    let mut cs = candidates();
    cs[2].label = "hold".into();
    assert!(run_backtest_set(&db, &catalog, &mut cs).is_err());
    // 表の区切りや制御文字を含む名前は認めない
    for bad in ["a|b", "a\nb", " "] {
        let mut cs = candidates();
        cs[2].label = bad.into();
        assert!(run_backtest_set(&db, &catalog, &mut cs).is_err(), "{bad:?}");
    }
}
