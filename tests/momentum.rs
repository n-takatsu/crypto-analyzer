//! モメンタム・ローテーションとパラメータ総当たりの結合テスト（合成データ、ネットワークなし）。
//! 取引所 `ex` と手数料はテスト用の架空の値。

use std::collections::HashMap;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::config::RunFile;
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec};
use crypto_analyzer::engine::grid::run_grid;
use crypto_analyzer::engine::{ExecModel, FeeMode, RunConfig, run_backtest};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report;
use crypto_analyzer::storage::{Db, candles::upsert_candles};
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

/// 前半と後半で日次の変化率が変わる日足を 120 本作る。
fn candles(start: &str, first: &str, second: &str) -> Vec<Candle> {
    let t0 = Timestamp::parse("2024-01-01T00:00:00Z").unwrap();
    let mut p = dec(start);
    (0..120)
        .map(|i| {
            let g = Decimal::ONE + dec(if i < 60 { first } else { second });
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

/// 前半は ETH が上昇・BTC が横ばい、後半は BTC が上昇・ETH が下落。
fn setup() -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    upsert_candles(
        db.conn(),
        "ex",
        "btc_jpy",
        Interval::Day1,
        &candles("10000000", "0", "0.01"),
        "test",
        Timestamp(0),
    )
    .unwrap();
    upsert_candles(
        db.conn(),
        "ex",
        "eth_jpy",
        Interval::Day1,
        &candles("400000", "0.01", "-0.01"),
        "test",
        Timestamp(0),
    )
    .unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    (db, catalog)
}

fn config() -> RunConfig {
    RunConfig {
        exchange: "ex".into(),
        interval: Interval::Day1,
        range: TimeRange::new(
            Timestamp::parse("2024-01-15").unwrap(),
            Timestamp::parse("2024-04-25").unwrap(),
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
        benchmarks: vec!["hold:ETH".into()],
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

fn params(lookback: usize, th: &str) -> MomentumParams {
    MomentumParams {
        lookback,
        switch_threshold: dec(th),
        min_return: dec("0"),
        cost_aware: true,
    }
}

#[test]
fn follows_the_trend_and_records_scores() {
    let (db, catalog) = setup();
    let mut s = MomentumRotation::new(params(7, "0.05")).unwrap();
    let r = run_backtest(&db, &catalog, &mut s, &config()).unwrap();

    // 前半は ETH を保有
    let early: String = db
        .conn()
        .query_row(
            "SELECT holdings_json FROM equity_snapshots WHERE run_id = ?1 AND ts < ?2 ORDER BY ts DESC LIMIT 1",
            rusqlite::params![r.run_id, Timestamp::parse("2024-02-20").unwrap().ms()],
            |x| x.get(0),
        )
        .unwrap();
    assert!(early.contains("ETH"), "{early}");
    // 後半で BTC に乗り換える
    let switched: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'switch' AND target_asset = 'BTC'",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(switched >= 1);
    let last: String = db
        .conn()
        .query_row(
            "SELECT holdings_json FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts DESC LIMIT 1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(last.contains("BTC") && !last.contains("ETH"), "{last}");
    // 各判断に銘柄ごとの騰落率が記録される
    let scores: String = db
        .conn()
        .query_row(
            "SELECT scores_json FROM decisions WHERE run_id = ?1 AND action <> 'forced_exit' ORDER BY ts DESC LIMIT 1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&scores).unwrap();
    assert!(v.get("BTC").is_some() && v.get("ETH").is_some(), "{scores}");
    // 保有を続けるだけの ETH よりも良い結果になる（このデータでは）
    let m = report::metrics(db.conn(), r.run_id).unwrap();
    assert!(m.diff_vs("hold:ETH").unwrap() > Decimal::ZERO);
}

#[test]
fn grid_runs_train_and_test_under_a_parent() {
    let (db, catalog) = setup();
    let text = r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-15"
to = "2024-04-25"
watchlist = "main"
initial_jpy = "50000"

[strategy]
name = "momentum_rotation"
min_return = "0"
cost_aware = true

[grid]
lookback = [5, 10]
switch_threshold = ["0.05", "0.1"]

[split]
train_from = "2024-01-15"
train_to = "2024-03-01"
test_from = "2024-03-01"
test_to = "2024-04-25"

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"
"#;
    let file = RunFile::parse(text).unwrap();
    let spec = file.grid_spec().unwrap();
    assert_eq!(spec.combos.len(), 4);
    let cfg = file.to_run_config(None).unwrap();
    let g = run_grid(&db, &catalog, &cfg, &spec).unwrap();
    assert_eq!(g.rows.len(), 4);

    let children: Vec<(String, i64)> = db
        .conn()
        .prepare("SELECT split_role, data_from FROM runs WHERE parent_run_id = ?1")
        .unwrap()
        .query_map([g.parent_run_id], |x| Ok((x.get(0)?, x.get(1)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert_eq!(children.len(), 8);
    let train_from = Timestamp::parse("2024-01-15").unwrap().ms();
    let test_from = Timestamp::parse("2024-03-01").unwrap().ms();
    assert!(
        children
            .iter()
            .filter(|(r, _)| r == "train")
            .all(|(_, f)| *f == train_from)
    );
    assert!(
        children
            .iter()
            .filter(|(r, _)| r == "test")
            .all(|(_, f)| *f == test_from)
    );
    let status: String = db
        .conn()
        .query_row(
            "SELECT status FROM runs WHERE run_id = ?1",
            [g.parent_run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(status, "finished");

    let rows = report::grid_rows(db.conn(), g.parent_run_id).unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r.test.is_some()));
    // 探索用の最終評価額の高い順
    assert!(
        rows.windows(2)
            .all(|w| w[0].train.final_total_jpy >= w[1].train.final_total_jpy)
    );
    let table = report::grid_table(db.conn(), g.parent_run_id).unwrap();
    assert!(table.contains("試した組み合わせ 4 件"), "{table}");
    let mut csv = Vec::new();
    assert_eq!(
        report::grid_csv(db.conn(), g.parent_run_id, &mut csv).unwrap(),
        4
    );
    assert_eq!(String::from_utf8(csv).unwrap().lines().count(), 5);
    assert_eq!(
        report::grid_unfinished_count(db.conn(), g.parent_run_id).unwrap(),
        0
    );
    assert!(
        table.contains("最終評価額") && table.contains("手数料"),
        "{table}"
    );
    assert!(!table.contains("正常に終わらなかった"), "{table}");

    // 探索用の実行が 1 件失敗した場合: その組み合わせは順位から除き、件数を別に示す
    let failed_train = rows[0].train.run_id;
    db.conn()
        .execute(
            "UPDATE runs SET status = 'failed' WHERE run_id = ?1",
            [failed_train],
        )
        .unwrap();
    let rows = report::grid_rows(db.conn(), g.parent_run_id).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.train.run_id != failed_train));
    assert_eq!(
        report::grid_unfinished_count(db.conn(), g.parent_run_id).unwrap(),
        1
    );
    let table = report::grid_table(db.conn(), g.parent_run_id).unwrap();
    assert!(table.contains("試した組み合わせ 3 件"), "{table}");
    assert!(table.contains("正常に終わらなかった実行が 1 件"), "{table}");

    // 確認用の実行が失敗した場合: 探索用の成績は残し、確認用は空欄にする
    let failed_test = rows[0].test.as_ref().unwrap().run_id;
    db.conn()
        .execute(
            "UPDATE runs SET status = 'failed' WHERE run_id = ?1",
            [failed_test],
        )
        .unwrap();
    let rows = report::grid_rows(db.conn(), g.parent_run_id).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows.iter().filter(|r| r.test.is_none()).count(), 1);
}

#[test]
fn grid_spec_rejects_overlapping_split_and_bad_params() {
    let base = r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-15"
to = "2024-04-25"
watchlist = "main"
initial_jpy = "50000"

[strategy]
name = "momentum_rotation"
switch_threshold = "0.05"

[grid]
lookback = [5]

[split]
train_from = "2024-01-15"
train_to = "2024-03-01"
test_from = "2024-02-15"
test_to = "2024-04-25"

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"
"#;
    assert!(
        RunFile::parse(base).unwrap().grid_spec().is_err(),
        "確認用が探索用と重なる"
    );
    let zero = base
        .replace("lookback = [5]", "lookback = [0]")
        .replace("2024-02-15", "2024-03-01");
    assert!(
        RunFile::parse(&zero).unwrap().grid_spec().is_err(),
        "lookback = 0"
    );
    let ok = base.replace("2024-02-15", "2024-03-01");
    assert_eq!(
        RunFile::parse(&ok)
            .unwrap()
            .grid_spec()
            .unwrap()
            .combos
            .len(),
        1
    );
}
