//! 積立専用モデルの結合テスト（#22、ネットワークを使わない合成データ）。
//!
//! 取引所 `ex`・手数料・価格・税率はテスト用の架空の値であり、実在の条件ではない。
//! パラメータは動作確認用の値で、推奨値ではない。

use std::collections::HashMap;

use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::config::RunFile;
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec, parse_dec};
use crypto_analyzer::engine::set::{Candidate, run_backtest_set};
use crypto_analyzer::engine::{ExecModel, FeeMode, RunConfig, TaxConfig, run_backtest};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report;
use crypto_analyzer::report::risk::RiskOptions;
use crypto_analyzer::storage::{Db, candles::upsert_candles};
use crypto_analyzer::strategy::accumulate::{Accumulate, AccumulateParams, Period};
use crypto_analyzer::strategy::hold::HoldStrategy;

const DAY: i64 = 86_400_000;

fn catalog(extra: &str) -> String {
    format!(
        r#"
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
  {{ asset = "BTC", added_at = "2023-01-01" }},
  {{ asset = "ETH", added_at = "2023-01-01" }},
]
{extra}
"#
    )
}

fn day(d: &str) -> Timestamp {
    Timestamp::parse(d).unwrap()
}

/// 2024-01-01（JST）から日足を作る（終値の列から）。足 i の確定時刻は 1/1 + (i+1) 日。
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

/// BTC は毎日 +0.5%（急騰でも平均割れでもない）。ETH は 1/1〜1/10 は横ばい、その後 5 日 −5%、以降は毎日 +3%。
/// `eth_change_from` 以降の ETH の足だけを差し替えられる（先読みしないことの確認用）。
fn setup(extra_catalog: &str, eth_change_from: Option<usize>) -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), &catalog(extra_catalog)).unwrap();
    let mut btc = vec![dec("10000000")];
    let mut eth = vec![dec("400000")];
    for i in 1..45 {
        let b = *btc.last().unwrap() * dec("1.005");
        btc.push(b.round_dp(2));
        let g = match (eth_change_from, i) {
            (Some(k), i) if i >= k => dec("0.9"),
            (_, i) if i < 10 => dec("1"),
            (_, i) if i < 15 => dec("0.95"),
            _ => dec("1.03"),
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

/// 2024-01-08（月）〜 2024-02-04（日）の 4 週間。元手 0 で、入金だけで積み立てる。
fn config() -> RunConfig {
    RunConfig {
        exchange: "ex".into(),
        interval: Interval::Day1,
        range: TimeRange::new(day("2024-01-08"), day("2024-02-04")).unwrap(),
        watchlist: "main".into(),
        initial_jpy: dec("0"),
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
        benchmarks: vec!["dca:first_day".into(), "lump:BTC".into(), "cash".into()],
        split_role: None,
        note: None,
        code_version: None,
        unsupported: vec![],
        parent_run_id: None,
        event_rule: None,
        anomaly_rule: None,
        tax: Some(TaxConfig::flat(dec("0.2"))),
        scenario: None,
        deposits: Vec::new(),
    }
}

fn params() -> AccumulateParams {
    AccumulateParams {
        period: Period::Weekly,
        budget_jpy: dec("10000"),
        targets: vec![("BTC".into(), dec("0.6")), ("ETH".into(), dec("0.4"))],
        lookback: 3,
        delay_rise: Some(dec("0.1")),
        buy_below_mean: true,
    }
}

fn strategy(cfg: &RunConfig) -> Accumulate {
    Accumulate::new(params(), cfg.interval, cfg.range.from).unwrap()
}

/// 実行の約定（時刻、ペア、売買、手数料込みの支出）。
fn fills(db: &Db, run_id: i64) -> Vec<(i64, String, String, Decimal)> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT ts, pair, side, price, qty, fee_jpy FROM fills WHERE run_id = ?1 ORDER BY ts, fill_id",
        )
        .unwrap();
    stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })
    .unwrap()
    .map(|x| {
        let (ts, pair, side, p, q, fee) = x.unwrap();
        let fee = parse_dec(&fee).unwrap();
        // 手数料が予算から差し引かれていることを確かめるため、手数料込みで数える
        assert!(fee > Decimal::ZERO, "手数料が記録されている");
        (
            ts,
            pair,
            side,
            parse_dec(&p).unwrap() * parse_dec(&q).unwrap() + fee,
        )
    })
    .collect()
}

fn week_of(ts: i64) -> i64 {
    Period::Weekly.index(Timestamp(ts))
}

#[test]
fn buys_each_asset_once_per_week_never_sells_and_records_deposits() {
    let (db, catalog) = setup("", None);
    let cfg = config();
    let mut s = strategy(&cfg);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let c = db.conn();

    // 入金は週ごとに 1 回、予算の額（元手とは分けて記録）
    let deposits: Vec<(i64, String, i64)> = {
        let mut stmt = c
            .prepare("SELECT ts, amount_jpy, periods FROM deposits WHERE run_id = ?1 ORDER BY ts")
            .unwrap();
        stmt.query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(deposits.len(), 4);
    assert!(deposits.iter().all(|(_, a, p)| a == "10000" && *p == 1));
    // 入金は各週の最初の判断時刻（月曜）
    assert_eq!(deposits[0].0, day("2024-01-08").ms());
    assert_eq!(deposits[1].0, day("2024-01-15").ms());

    // 売らない。銘柄ごとに各週 1 回だけ、配分どおりの金額を買う
    let f = fills(&db, r.run_id);
    assert!(f.iter().all(|(_, _, side, _)| side == "buy"), "{f:?}");
    for pair in ["btc_jpy", "eth_jpy"] {
        let weeks: Vec<i64> = f
            .iter()
            .filter(|(_, p, _, _)| p == pair)
            .map(|(ts, _, _, _)| week_of(*ts))
            .collect();
        let first = week_of(day("2024-01-08").ms());
        assert_eq!(weeks, (first..first + 4).collect::<Vec<_>>(), "{pair}");
    }
    // BTC は急騰も平均割れもないので、各週の期限（日曜）に買う
    for (ts, pair, _, _) in f.iter().filter(|x| x.1 == "btc_jpy") {
        let next = Timestamp(*ts).plus_ms(DAY);
        assert_ne!(week_of(next.ms()), week_of(*ts), "{pair} は期限に買う");
    }
    // ETH は 1 週目に平均を下回った日に前倒しで買う（期限より前）
    let eth1 = f.iter().find(|x| x.1 == "eth_jpy").unwrap();
    assert!(eth1.0 < day("2024-01-14").ms(), "{eth1:?}");
    // 支出（約定代金 ＋ 手数料）の合計は、銘柄ごとに予算 × 配分 × 4 週以内。数量の刻みに切り捨てて
    // 使い切れなかった分は次の購入に上乗せするので、残りは最後の 1 回の刻み 1 つ分より少ない
    for (pair, share, step_jpy) in [
        ("btc_jpy", dec("6000"), dec("1200")),
        ("eth_jpy", dec("4000"), dec("500")),
    ] {
        let spent: Decimal = f.iter().filter(|x| x.1 == pair).map(|x| x.3).sum();
        let budget = share * dec("4");
        assert!(
            spent <= budget && budget - spent < step_jpy,
            "{pair}: {spent}"
        );
        // 1 回の支出は、その回の予算（前の回の残りを含む）以内
        let first = f.iter().find(|x| x.1 == pair).unwrap().3;
        assert!(first <= share, "{pair}: {first}");
    }

    // 入金した判断時刻には、入金直前の評価額も記録する（最初の入金は保有がないので 0）
    let pre: Vec<Option<String>> = {
        let mut stmt = c
            .prepare(
                "SELECT e.pre_deposit_jpy FROM equity_snapshots e JOIN deposits d
                   ON d.run_id = e.run_id AND d.ts = e.ts WHERE e.run_id = ?1 ORDER BY e.ts",
            )
            .unwrap();
        stmt.query_map([r.run_id], |x| x.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(pre.len(), 4);
    assert_eq!(pre[0].as_deref(), Some("0"));
    assert!(
        pre[1..]
            .iter()
            .all(|p| p.as_deref().is_some_and(|v| v != "0"))
    );
    let others: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM equity_snapshots WHERE run_id = ?1 AND pre_deposit_jpy IS NOT NULL",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(others, 4, "入金のない判断時刻には記録しない");

    // 入金の累計・評価額・損益を分けて記録する
    let m = report::metrics(c, r.run_id).unwrap();
    assert_eq!(m.deposits, 4);
    assert_eq!(m.deposits_jpy, dec("40000"));
    assert_eq!(m.final_deposited_jpy, Some(dec("40000")));
    let fin = m.final_total_jpy.unwrap();
    // 損益率は入金を考えた時間加重。入金を利益として数えない（単純な 評価額 ÷ 元手 にはならない）
    let tr = m.total_return.unwrap();
    assert!(tr > Decimal::ZERO && tr < dec("0.5"), "{tr}");
    let summary = report::summary(c, r.run_id).unwrap();
    assert!(summary.contains("入金の累計 40000 円"), "{summary}");
    assert!(summary.contains("時間加重の損益率"), "{summary}");

    // 比較基準: 現金は入金の累計のまま、一括購入は最初に入金の合計を持つ
    assert_eq!(m.benchmark("cash"), Some(dec("40000")));
    let lump = m.benchmark("lump:BTC").unwrap();
    let dca = m.benchmark("dca:first_day").unwrap();
    assert!(lump > dec("40000") && dca > dec("39000"), "{lump} {dca}");
    let names: Vec<&str> = m.benchmarks.iter().map(|(b, _)| b.as_str()).collect();
    assert_eq!(names, vec!["cash", "dca:first_day", "hold:BTC", "lump:BTC"]);

    // 税額の見込み: 売らないので実現損益は 0、含み益に設定の税率を当てる
    let t = report::tax::estimate(c, r.run_id).unwrap().unwrap();
    assert_eq!(t.realized_pnl_jpy, Decimal::ZERO);
    let jpy: String = c
        .query_row(
            "SELECT jpy_balance FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts DESC LIMIT 1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(t.holdings_value_jpy, fin - parse_dec(&jpy).unwrap());
    assert!(t.unrealized_pnl_jpy() > Decimal::ZERO);
    assert_eq!(
        t.tax_on_unrealized_jpy(),
        (t.unrealized_pnl_jpy() * dec("0.2")).round_dp(0)
    );
    assert!(
        summary.contains("税額の見込み（設定の税率 20.0%"),
        "{summary}"
    );

    // リスクの比較表も入金を考える（損益 = 評価額 − 入金の累計）
    let rows = report::risk::risk_rows(c, &[r.run_id], &RiskOptions::default()).unwrap();
    assert_eq!(rows[0].deposited_jpy, Some(dec("40000")));
    assert_eq!(rows[0].pnl_jpy, Some(fin - dec("40000")));
    assert!(rows[0].total_return.unwrap() < dec("0.5"));

    // ビューも入金を損益に数えない（#36）。損益率は report の時間加重と同じ、日次損益の合計は 評価額 − 入金の累計
    // （ビューは REAL で計算するので、金額は受け取ったところで Decimal にし、1 円未満の差を許す）
    let (v_ret, v_dep, v_pnl): (f64, f64, f64) = c
        .query_row(
            "SELECT total_return, final_deposited_jpy, pnl_jpy FROM v_run_summary WHERE run_id = ?1",
            [r.run_id],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
        )
        .unwrap();
    let daily_sum: f64 = c
        .query_row(
            "SELECT SUM(total_pnl_jpy) FROM v_daily_pnl WHERE run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    let jpy = |v: f64| Decimal::from_f64(v).unwrap();
    let (v_dep, v_pnl, daily_sum) = (jpy(v_dep), jpy(v_pnl), jpy(daily_sum));
    let tol = dec("0.000001");
    assert!((v_dep - dec("40000")).abs() < tol, "{v_dep}");
    assert!((v_pnl - (fin - dec("40000"))).abs() < tol, "{v_pnl}");
    assert!((daily_sum - v_pnl).abs() < tol, "{daily_sum} / {v_pnl}");
    // 損益率（比率）は f64 で近似の比較
    assert!(
        (v_ret - tr.to_f64().unwrap()).abs() < 1e-9,
        "{v_ret} / {tr}"
    );
}

#[test]
fn decisions_do_not_use_bars_after_the_decision_time() {
    // 1/20（足 19）以降の ETH の値動きだけを変えても、それより前の購入は同じ
    let run = |change: Option<usize>| {
        let (db, catalog) = setup("", change);
        let cfg = config();
        let mut s = strategy(&cfg);
        let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
        fills(&db, r.run_id)
    };
    // 最初に変わる足（1/20 に始まる足）が確定する 1/21 より前の判断は同じ（1/20 の判断も含む）
    let cut = day("2024-01-21").ms();
    let before = |f: Vec<(i64, String, String, Decimal)>| -> Vec<_> {
        f.into_iter().filter(|x| x.0 < cut).collect()
    };
    let base = run(None);
    let changed = run(Some(19));
    assert_eq!(before(base.clone()), before(changed.clone()));
    assert_ne!(base, changed, "変えた後の判断は変わる");
}

#[test]
fn delisting_is_the_only_sale() {
    // ETH の取扱廃止が発表されると、保有分は売却される（積立でも廃止に伴う売却は行う）
    let extra = r#"
[[instrument_events]]
exchange = "ex"
pair = "eth_jpy"
ts = "2024-01-24"
kind = "delist_announced"
effective_at = "2024-02-20"
"#;
    let (db, catalog) = setup(extra, None);
    let cfg = config();
    let mut s = strategy(&cfg);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let f = fills(&db, r.run_id);
    let sells: Vec<_> = f.iter().filter(|x| x.2 == "sell").collect();
    assert_eq!(sells.len(), 1, "{f:?}");
    assert_eq!(sells[0].1, "eth_jpy");
    // 廃止発表後は ETH を買わない（その分の予算は JPY のまま）
    assert!(
        f.iter()
            .filter(|x| x.1 == "eth_jpy" && x.2 == "buy")
            .all(|x| x.0 < day("2024-01-24").ms())
    );
    let actions: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'forced_exit'",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(actions >= 1);
}

#[test]
fn config_file_builds_the_accumulate_strategy() {
    let text = r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-08"
to = "2024-02-04"
watchlist = "main"
initial_jpy = "0"
benchmarks = ["dca:first_day", "lump:BTC", "cash"]

[strategy]
name = "accumulate"
period = "days"
period_days = 10
budget_jpy = "5000"
asset = "BTC"
lookback = 3
delay_rise = "0.1"
buy_below_mean = true

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"

[tax]
rate = "0.2"
"#;
    let file = RunFile::parse(text).unwrap();
    let cfg = file.to_run_config(None).unwrap();
    assert_eq!(cfg.tax, Some(TaxConfig::flat(dec("0.2"))));
    let mut s = file.build_strategy().unwrap();
    assert_eq!(s.name(), "accumulate");
    let (db, catalog) = setup("", None);
    let r = run_backtest(&db, &catalog, s.as_mut(), &cfg).unwrap();
    // 10 日ごと（1/8 から数える）: 1/8、1/18、1/28 の 3 回入金する
    let m = report::metrics(db.conn(), r.run_id).unwrap();
    assert_eq!((m.deposits, m.deposits_jpy), (3, dec("15000")));

    // 使えない組み合わせ: 配分の合計が 1 でない、積立以外での dca: の比較基準
    let bad = text.replace(
        "asset = \"BTC\"",
        "targets = [{ asset = \"BTC\", weight = \"0.5\" }]",
    );
    assert!(RunFile::parse(&bad).unwrap().build_strategy().is_err());
    let mut cfg2 = config();
    cfg2.initial_jpy = dec("50000");
    let mut hold = HoldStrategy::new("BTC");
    assert!(run_backtest(&db, &catalog, &mut hold, &cfg2).is_err());
    // 元手 0 は積立だけで認める
    cfg2.benchmarks.clear();
    cfg2.initial_jpy = dec("0");
    assert!(run_backtest(&db, &catalog, &mut hold, &cfg2).is_err());
}

#[test]
fn accumulate_candidates_compare_with_the_same_deposit_flow() {
    let (db, catalog) = setup("", None);
    let cfg = config();
    let simple = AccumulateParams {
        delay_rise: None,
        buy_below_mean: false,
        ..params()
    };
    let mut cs = vec![
        Candidate {
            label: "timed".into(),
            strategy: Box::new(strategy(&cfg)),
            cfg: cfg.clone(),
        },
        Candidate {
            label: "deadline_only".into(),
            strategy: Box::new(Accumulate::new(simple, cfg.interval, cfg.range.from).unwrap()),
            cfg: cfg.clone(),
        },
    ];
    let r = run_backtest_set(&db, &catalog, &mut cs).unwrap();
    assert!(r.candidates.iter().all(|c| c.status == "finished"));
    let children = report::children_of(db.conn(), r.parent_run_id).unwrap();
    let rows = report::risk::risk_rows(db.conn(), &children, &RiskOptions::default()).unwrap();
    assert!(rows.iter().all(|x| x.deposited_jpy == Some(dec("40000"))));

    // 入金の流れが違う候補（予算が違う・入金なし）は比べられない
    let mut other = params();
    other.budget_jpy = dec("20000");
    let mut cs = vec![
        Candidate {
            label: "a".into(),
            strategy: Box::new(strategy(&cfg)),
            cfg: cfg.clone(),
        },
        Candidate {
            label: "b".into(),
            strategy: Box::new(Accumulate::new(other, cfg.interval, cfg.range.from).unwrap()),
            cfg: cfg.clone(),
        },
    ];
    assert!(run_backtest_set(&db, &catalog, &mut cs).is_err());
    let mut cs = vec![
        Candidate {
            label: "a".into(),
            strategy: Box::new(strategy(&cfg)),
            cfg: cfg.clone(),
        },
        Candidate {
            label: "hold".into(),
            strategy: Box::new(HoldStrategy::new("BTC")),
            cfg: cfg.clone(),
        },
    ];
    assert!(run_backtest_set(&db, &catalog, &mut cs).is_err());
}

#[test]
fn example_config_parses() {
    let text = std::fs::read_to_string("examples/run.accumulate.example.toml").unwrap();
    let file = RunFile::parse(&text).unwrap();
    let cfg = file.to_run_config(None).unwrap();
    assert_eq!(cfg.initial_jpy, dec("0"));
    assert!(cfg.tax.is_some());
    let s = file.build_strategy().unwrap();
    let plan = s.deposit_plan().unwrap();
    assert_eq!(plan.amount, dec("10000"));
    assert_eq!(plan.targets.len(), 2);
}

#[test]
fn rejected_buys_are_retried_until_they_fill() {
    // 週 600 円の BTC は最小注文数量（0.0001 BTC ≒ 1,000 円）に届かず拒否される。
    // 拒否された期間は未購入のまま残り、2 週目の期限に 2 週分（1,200 円）をまとめて買う
    let (db, catalog) = setup("", None);
    let mut cfg = config();
    cfg.benchmarks = vec!["dca:first_day".into(), "cash".into()];
    let p = AccumulateParams {
        budget_jpy: dec("600"),
        targets: vec![("BTC".into(), Decimal::ONE)],
        delay_rise: None,
        buy_below_mean: false,
        ..params()
    };
    let mut s = Accumulate::new(p, cfg.interval, cfg.range.from).unwrap();
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let f = fills(&db, r.run_id);
    let first = week_of(day("2024-01-08").ms());
    assert_eq!(f.len(), 2, "{f:?}");
    assert_eq!(week_of(f[0].0), first + 1);
    assert!(f[0].3 > dec("1000") && f[0].3 <= dec("1200"), "{f:?}");
    let rejected: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM orders WHERE run_id = ?1 AND status = 'rejected'",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(rejected >= 1);
    // 比較基準の単純な積立も、拒否された予算を捨てずに次の入金と合わせて買う（現金のままにならない）
    let m = report::metrics(db.conn(), r.run_id).unwrap();
    assert_ne!(m.benchmark("dca:first_day"), m.benchmark("cash"));
}

#[test]
fn reusing_a_strategy_starts_a_fresh_purchase_record() {
    // 同じ戦略の値を 2 回の実行に使っても、前の実行の購入の進み具合を持ち越さない
    let (db, catalog) = setup("", None);
    let cfg = config();
    let mut s = strategy(&cfg);
    let a = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let b = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let strip = |f: Vec<(i64, String, String, Decimal)>| -> Vec<(i64, String)> {
        f.into_iter().map(|x| (x.0, x.1)).collect()
    };
    assert_eq!(strip(fills(&db, a.run_id)), strip(fills(&db, b.run_id)));
}

/// 足の欠けで 1 週間まるごと判断時刻がないとき、デモの再開（#17）と同じく、再開した週の
/// 1 回分だけ入金・購入し、欠けた週の分は見送る（まとめて入金・購入しない。#27）。
#[test]
fn missing_week_is_skipped_like_a_paper_resume() {
    let (db, catalog) = setup("", None);
    // 2 週目（1/15〜1/21 に確定する足 = 1/14〜1/20 に始まる足）を両方の銘柄で消す
    db.conn()
        .execute(
            "DELETE FROM candles WHERE open_time >= ?1 AND open_time < ?2",
            [day("2024-01-14").ms(), day("2024-01-21").ms()],
        )
        .unwrap();
    let cfg = config();
    let mut s = strategy(&cfg);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let deposits: Vec<(i64, i64, String)> = db
        .conn()
        .prepare("SELECT ts, periods, amount_jpy FROM deposits WHERE run_id = ?1 ORDER BY ts")
        .unwrap()
        .query_map([r.run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    let weeks: Vec<i64> = deposits.iter().map(|d| week_of(d.0)).collect();
    let w1 = week_of(day("2024-01-08").ms());
    // 4 週間のうち、欠けた 2 週目の入金はない。どの入金も 1 期間分
    assert_eq!(weeks, vec![w1, w1 + 2, w1 + 3], "{deposits:?}");
    assert!(deposits.iter().all(|d| d.1 == 1), "{deposits:?}");
    // 購入も、欠けた後の週に 2 期間分をまとめて買わない（各週の支出は予算 1 回分まで）
    let mut spent: HashMap<i64, Decimal> = HashMap::new();
    for (ts, _, side, jpy) in fills(&db, r.run_id) {
        assert_eq!(side, "buy");
        *spent.entry(week_of(ts)).or_default() += jpy;
    }
    assert!(!spent.contains_key(&(w1 + 1)), "欠けた週は買わない");
    for (w, jpy) in &spent {
        assert!(
            *jpy <= dec("10000"),
            "週 {w} の支出 {jpy} が 1 回分の予算を超えない"
        );
    }
    assert!(spent.contains_key(&(w1 + 2)), "欠けた後の週は 1 回分を買う");
    // 一括購入の比較基準も、本体が入金する 3 週分だけを最初に持つ（見送った週の分を持たない）
    assert_eq!(lump_funded(&db, r.run_id), dec("30000"));
}

/// 一括購入の比較基準（lump:BTC）が最初に持った金額。
fn lump_funded(db: &Db, run_id: i64) -> Decimal {
    let def: String = db
        .conn()
        .query_row(
            "SELECT definition_json FROM benchmarks WHERE run_id = ?1 AND benchmark = 'lump:BTC'",
            [run_id],
            |r| r.get(0),
        )
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&def).unwrap();
    parse_dec(v["funded_jpy"].as_str().unwrap()).unwrap()
}

/// 期間の開始から足がなく、最初の判断時刻が 2 週目になるときも、1 週目の分をまとめて入金・購入しない（#27）。
#[test]
fn missing_first_week_is_not_deposited_at_the_first_tick() {
    let (db, catalog) = setup("", None);
    // 1 週目（1/8〜1/14 に確定する足 = 1/7〜1/13 に始まる足）を消す
    db.conn()
        .execute(
            "DELETE FROM candles WHERE open_time >= ?1 AND open_time < ?2",
            [day("2024-01-07").ms(), day("2024-01-14").ms()],
        )
        .unwrap();
    let cfg = config();
    let mut s = strategy(&cfg);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let deposits: Vec<(i64, i64)> = db
        .conn()
        .prepare("SELECT ts, periods FROM deposits WHERE run_id = ?1 ORDER BY ts")
        .unwrap()
        .query_map([r.run_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    let w1 = week_of(day("2024-01-08").ms());
    let weeks: Vec<i64> = deposits.iter().map(|d| week_of(d.0)).collect();
    assert_eq!(weeks, vec![w1 + 1, w1 + 2, w1 + 3], "{deposits:?}");
    assert!(deposits.iter().all(|d| d.1 == 1), "{deposits:?}");
    for (ts, _, _, jpy) in fills(&db, r.run_id) {
        assert!(
            jpy <= dec("10000"),
            "{ts} の購入 {jpy} が 1 回分の予算を超えない"
        );
    }
    assert_eq!(lump_funded(&db, r.run_id), dec("30000"));
}

/// 欠けがなければ、一括購入の比較基準は従来どおり全期間（4 週分）を最初に持つ。
#[test]
fn lump_is_funded_for_all_weeks_without_gaps() {
    let (db, catalog) = setup("", None);
    let cfg = config();
    let mut s = strategy(&cfg);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    assert_eq!(lump_funded(&db, r.run_id), dec("40000"));
}

/// 日付と額を指定した入金（#109）。積立以外の戦略でも、指定日以後の最初の判断時刻に入金し、
/// 戦略の目標に沿って使う（保有し続けるなら買い増す）。比較基準にも同じ額を入金し、損益に入金を数えない。
#[test]
fn scheduled_deposits_work_with_any_strategy() {
    use crypto_analyzer::engine::ScheduledDeposit;

    let (db, catalog) = setup("", None);
    let mut cfg = config();
    cfg.initial_jpy = dec("100000");
    cfg.benchmarks = vec!["cash".into()];
    cfg.tax = None;
    cfg.deposits = vec![
        ScheduledDeposit {
            at: day("2024-01-20"),
            jpy: dec("50000"),
        },
        ScheduledDeposit {
            at: day("2024-01-27T12:00:00+09:00"),
            jpy: dec("30000"),
        },
    ];
    let mut hold = HoldStrategy::new("BTC");
    let r = run_backtest(&db, &catalog, &mut hold, &cfg).unwrap();
    let c = db.conn();

    // 入金は指定日以後の最初の判断時刻に、予定（scheduled）として 1 回ずつ記録する
    let deposits: Vec<(i64, String, String, String)> = {
        let mut stmt = c
            .prepare(
                "SELECT ts, amount_jpy, deposited_after, kind FROM deposits WHERE run_id = ?1 ORDER BY ts",
            )
            .unwrap();
        stmt.query_map([r.run_id], |x| {
            Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?))
        })
        .unwrap()
        .map(|x| x.unwrap())
        .collect()
    };
    assert_eq!(
        deposits,
        vec![
            (
                day("2024-01-20").ms(),
                "50000".into(),
                "150000".into(),
                "scheduled".into()
            ),
            // 12 時の予定は、その後の最初の判断時刻（日足なので翌日 0 時）
            (
                day("2024-01-28").ms(),
                "30000".into(),
                "180000".into(),
                "scheduled".into()
            ),
        ]
    );
    // 実行の記録に入金の予定を残す
    let json: Option<String> = c
        .query_row(
            "SELECT deposits_json FROM runs WHERE run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(json, ScheduledDeposit::to_json(&cfg.deposits));

    // 入金したお金で買い増す（最初の買いのほかに、入金の日に BTC を買う）
    let f = fills(&db, r.run_id);
    let buy_days: Vec<i64> = f.iter().map(|x| x.0).collect();
    assert!(buy_days.contains(&day("2024-01-20").ms()), "{f:?}");
    assert!(buy_days.contains(&day("2024-01-28").ms()), "{f:?}");
    let jpy: String = c
        .query_row(
            "SELECT jpy_balance FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts DESC LIMIT 1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(parse_dec(&jpy).unwrap() < dec("1000"), "使い切る: {jpy}");

    // 入金を損益に数えない。現金の比較基準は入金の累計のまま
    let m = report::metrics(c, r.run_id).unwrap();
    assert_eq!((m.deposits, m.deposits_jpy), (2, dec("80000")));
    assert_eq!(m.final_deposited_jpy, Some(dec("180000")));
    assert_eq!(m.benchmark("cash"), Some(dec("180000")));
    let fin = m.final_total_jpy.unwrap();
    // BTC は毎日 +0.5% なので、損益は正で、入金の累計の 2 割より小さい
    assert!(
        fin > dec("180000") && fin < dec("216000"),
        "最終評価額 {fin}"
    );
    let tr = m.total_return.unwrap();
    assert!(tr > Decimal::ZERO && tr < dec("0.2"), "{tr}");
}

/// 入金の予定の書き方と、使えない組み合わせ（#109）。
#[test]
fn scheduled_deposits_are_validated() {
    let text = |deposits: &str, benchmarks: &str| {
        format!(
            r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-08"
to = "2024-02-04"
watchlist = "main"
initial_jpy = "100000"
benchmarks = [{benchmarks}]
{deposits}

[strategy]
name = "hold"
asset = "BTC"

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"
"#
        )
    };
    let ok = text(
        "[[run.deposits]]\nat = \"2024-01-20\"\njpy = \"50000\"\n[[run.deposits]]\nat = \"2024-01-27\"\njpy = \"1000\"",
        "\"cash\"",
    );
    let cfg = RunFile::parse(&ok).unwrap().to_run_config(None).unwrap();
    assert_eq!(cfg.deposits.len(), 2);
    assert_eq!(cfg.deposits[0].jpy, dec("50000"));
    for (deposits, why) in [
        (
            "[[run.deposits]]\nat = \"2024-01-08\"\njpy = \"1\"",
            "期間の開始",
        ),
        (
            "[[run.deposits]]\nat = \"2024-03-01\"\njpy = \"1\"",
            "期間の終わりの後",
        ),
        (
            "[[run.deposits]]\nat = \"2024-01-20\"\njpy = \"0\"",
            "額が 0",
        ),
        (
            "[[run.deposits]]\nat = \"2024-01-27\"\njpy = \"1\"\n[[run.deposits]]\nat = \"2024-01-20\"\njpy = \"1\"",
            "日時の順でない",
        ),
        (
            "[[run.deposits]]\nat = \"2024-01-20\"\njpy = \"1\"\nx = 1",
            "知らない項目",
        ),
    ] {
        let t = text(deposits, "\"cash\"");
        let r = RunFile::parse(&t).and_then(|f| f.to_run_config(None));
        assert!(r.is_err(), "{why}");
    }
    // 一括購入の比較基準とは組み合わせない
    let lump = text(
        "[[run.deposits]]\nat = \"2024-01-20\"\njpy = \"50000\"",
        "\"lump:BTC\"",
    );
    let file = RunFile::parse(&lump).unwrap();
    let cfg = file.to_run_config(None).unwrap();
    let (db, catalog) = setup("", None);
    let mut s = file.build_strategy().unwrap();
    let e = run_backtest(&db, &catalog, s.as_mut(), &cfg).err().unwrap();
    assert!(e.to_string().contains("lump:BTC"), "{e}");
}
