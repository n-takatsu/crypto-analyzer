//! 市場イベントのルールと切り分けの結合テスト（#14、ネットワークを使わない合成データ）。
//!
//! 取引所 `ex`・手数料・イベントはテスト用の架空の値であり、実在の取引所の条件や実際の日程ではない。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec};
use crypto_analyzer::engine::{
    AnomalyRule, EventRule, EventRuleMode, ExecModel, FeeMode, RunConfig, SweepConfig, run_backtest,
};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report;
use crypto_analyzer::storage::{Db, candles::upsert_candles};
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

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2023-01-01"
fee_qty = "0.00001"

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2023-01-01" },
  { asset = "ETH", added_at = "2023-01-01" },
]
"#;

/// 予定イベント 2 件（日程の公表が早いもの・遅いもの）、予定外のイベント、対象外のカテゴリのイベント。
const EVENTS: &str = r#"
[[market_events]]
ts = "2024-01-10"
schedule_type = "scheduled"
category = "fomc"
title = "A"
known_at = "2024-01-01"
window_from = "2024-01-10"
window_to = "2024-01-11"

[[market_events]]
ts = "2024-01-20"
schedule_type = "scheduled"
category = "fomc"
title = "B"
known_at = "2024-01-20"
window_from = "2024-01-20"
window_to = "2024-01-21"

[[market_events]]
ts = "2024-01-25"
schedule_type = "unscheduled"
category = "fomc"
title = "C"
window_from = "2024-01-25"
window_to = "2024-01-26"

[[market_events]]
ts = "2024-01-30"
schedule_type = "scheduled"
category = "us_cpi"
title = "D"
known_at = "2024-01-01"
window_from = "2024-01-30"
window_to = "2024-01-31"
"#;

fn day(d: &str) -> Timestamp {
    Timestamp::parse(d).unwrap()
}

/// 2024-01-01 から日足を 45 本作る。i 本目の終値は前の終値 × (1 + growth(i))。
fn candles(start: &str, growth: impl Fn(i64) -> Decimal) -> Vec<Candle> {
    let t0 = day("2024-01-01");
    let mut p = dec(start);
    (0..45)
        .map(|i| {
            let open = p;
            let close = (p * (Decimal::ONE + growth(i))).round_dp(4);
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

/// BTC は毎日 +1%（`spike_on` の日に始まる足だけ +10%）、ETH は毎日 −0.5%。
fn setup(extra: &str, spike_on: Option<&str>) -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    if !extra.is_empty() {
        import::import_str(db.conn(), extra).unwrap();
    }
    let spike = spike_on.map(|d| (day(d).ms() - day("2024-01-01").ms()) / DAY);
    let btc = candles("10000000", |i| {
        if Some(i) == spike {
            dec("0.10")
        } else {
            dec("0.01")
        }
    });
    let eth = candles("400000", |_| dec("-0.005"));
    for (pair, cs) in [("btc_jpy", btc), ("eth_jpy", eth)] {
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

fn config(event_rule: Option<EventRule>, anomaly_rule: Option<AnomalyRule>) -> RunConfig {
    RunConfig {
        exchange: "ex".into(),
        interval: Interval::Day1,
        range: TimeRange::new(day("2024-01-08"), day("2024-02-05")).unwrap(),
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
        event_rule,
        anomaly_rule,
        tax: None,
        scenario: None,
        deposits: Vec::new(),
    }
}

fn fomc_rule(pre: u32, post: u32, mode: EventRuleMode) -> EventRule {
    EventRule {
        categories: vec!["fomc".into()],
        pre_hours: pre,
        post_hours: post,
        mode,
    }
}

/// 戦略が呼ばれた判断時刻と、そのとき見えた BTC の足の開始時刻。
type Calls = Vec<(Timestamp, Vec<Timestamp>)>;

/// 指定銘柄を保有し続ける戦略。呼ばれた判断時刻と、BTC の最新 `need` 本の足の開始時刻を記録する。
struct Probe {
    asset: &'static str,
    need: usize,
    seen: Rc<RefCell<Calls>>,
}

impl Strategy for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn params(&self) -> serde_json::Value {
        serde_json::json!({ "asset": self.asset, "need": self.need })
    }
    fn warmup_bars(&self) -> usize {
        self.need
    }
    fn decide(&mut self, m: &MarketView, _h: &HoldingView, _c: &CostView) -> Decision {
        let bars = m
            .recent("BTC", self.need)
            .iter()
            .map(|c| c.open_time)
            .collect();
        self.seen.borrow_mut().push((m.now(), bars));
        Decision {
            target: Target::Hold {
                asset: self.asset.into(),
                use_yield: false,
            },
            scores: serde_json::json!({}),
            reason: "probe".into(),
        }
    }
}

fn run(
    db: &Db,
    catalog: &Catalog,
    asset: &'static str,
    need: usize,
    cfg: &RunConfig,
) -> (i64, Calls) {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut s = Probe {
        asset,
        need,
        seen: seen.clone(),
    };
    let r = run_backtest(db, catalog, &mut s, cfg).unwrap();
    let calls = seen.borrow().clone();
    (r.run_id, calls)
}

/// 指定した action の判断の時刻（古い順）。
fn decision_times(db: &Db, run_id: i64, action: &str) -> Vec<Timestamp> {
    let mut stmt = db
        .conn()
        .prepare("SELECT ts FROM decisions WHERE run_id = ?1 AND action = ?2 ORDER BY ts")
        .unwrap();
    stmt.query_map(rusqlite::params![run_id, action], |r| {
        Ok(Timestamp(r.get(0)?))
    })
    .unwrap()
    .map(|x| x.unwrap())
    .collect()
}

fn count(db: &Db, sql: &str, run_id: i64) -> i64 {
    db.conn().query_row(sql, [run_id], |r| r.get(0)).unwrap()
}

#[test]
fn no_trade_skips_ticks_around_scheduled_events_known_at_the_time() {
    let (db, catalog) = setup(EVENTS, None);
    let cfg = config(Some(fomc_rule(24, 24, EventRuleMode::NoTrade)), None);
    let (run_id, calls) = run(&db, &catalog, "BTC", 1, &cfg);

    // A（日程は事前に公表）: 前後 1 日の 3 回を見送る。
    // B（日程の公表は当日）: 公表前の 1/19 は見送らず、1/20・1/21 を見送る。
    // C（予定外）と D（対象外のカテゴリ）では見送らない。
    let skipped = decision_times(&db, run_id, "skipped_event");
    assert_eq!(
        skipped,
        [
            "2024-01-09",
            "2024-01-10",
            "2024-01-11",
            "2024-01-20",
            "2024-01-21"
        ]
        .map(day)
        .to_vec()
    );
    // 見送った判断時刻では戦略を呼ばない
    let called: Vec<Timestamp> = calls.iter().map(|(t, _)| *t).collect();
    assert!(skipped.iter().all(|t| !called.contains(t)));
    assert!(called.contains(&day("2024-01-19")));
    // 見送った回も残高は記録する（判断時刻ごとに 1 件）
    let ticks = count(
        &db,
        "SELECT COUNT(*) FROM decisions WHERE run_id = ?1",
        run_id,
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM equity_snapshots WHERE run_id = ?1",
            run_id
        ),
        ticks
    );
    // 見送りの理由と、根拠にしたイベントを記録する
    let (scores, reason): (String, String) = db
        .conn()
        .query_row(
            "SELECT scores_json, reason FROM decisions WHERE run_id = ?1 AND ts = ?2",
            rusqlite::params![run_id, day("2024-01-10").ms()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&scores).unwrap();
    assert_eq!(v["events"][0]["title"], "A");
    assert!(reason.contains("見送り"), "{reason}");
    let rule: String = db
        .conn()
        .query_row(
            "SELECT event_rule_json FROM runs WHERE run_id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(rule.contains("\"no_trade\""), "{rule}");

    // ルールがなければ見送らない
    let (base, _) = run(&db, &catalog, "BTC", 1, &config(None, None));
    assert!(decision_times(&db, base, "skipped_event").is_empty());

    // BTC の保有中は、見送った判断時刻でも利確分の移送（注文を伴わない）は行う。注文は出さない
    let sweep = Some(SweepConfig {
        base_capital_jpy: dec("50000"),
        threshold_jpy: dec("100"),
        min_transfer_btc: dec("0.00001"),
        destination: "external_wallet".into(),
        destination_label: "cold".into(),
    });
    let (swept, _) = run(
        &db,
        &catalog,
        "BTC",
        1,
        &RunConfig {
            sweep: sweep.clone(),
            ..cfg.clone()
        },
    );
    let mut stmt = db
        .conn()
        .prepare("SELECT ts FROM transfers WHERE run_id = ?1")
        .unwrap();
    let transfers: Vec<Timestamp> = stmt
        .query_map([swept], |r| Ok(Timestamp(r.get(0)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert!(
        transfers.iter().any(|t| skipped.contains(t)),
        "{transfers:?}"
    );
    let mut stmt = db
        .conn()
        .prepare("SELECT ts FROM fills WHERE run_id = ?1")
        .unwrap();
    let fills: Vec<Timestamp> = stmt
        .query_map([swept], |r| Ok(Timestamp(r.get(0)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert!(fills.iter().all(|t| !skipped.contains(t)), "{fills:?}");
}

#[test]
fn exclude_from_signal_drops_bars_around_events_known_at_the_time() {
    let (db, catalog) = setup(EVENTS, None);
    // A の範囲は [1/8, 1/11]、B の範囲は [1/18, 1/21]（B の日程の公表は 1/20）
    let cfg = config(
        Some(fomc_rule(48, 24, EventRuleMode::ExcludeFromSignal)),
        None,
    );
    let (run_id, calls) = run(&db, &catalog, "BTC", 3, &cfg);
    let seen = |t: &str| -> Vec<Timestamp> {
        calls
            .iter()
            .find(|(x, _)| *x == day(t))
            .map(|(_, b)| b.clone())
            .unwrap()
    };
    // 売買は見送らない
    assert!(decision_times(&db, run_id, "skipped_event").is_empty());
    // 1/12 の判断: 1/8〜1/11 に始まる足を飛ばして 3 本そろえる
    // （範囲は閉区間なので、範囲の上限 1/11 に始まる足も外す）
    assert_eq!(
        seen("2024-01-12"),
        ["2024-01-05", "2024-01-06", "2024-01-07"].map(day).to_vec()
    );
    // 1/19 の判断: B の日程はまだ公表されていないので、1/18 の足も使う
    assert_eq!(
        seen("2024-01-19"),
        ["2024-01-16", "2024-01-17", "2024-01-18"].map(day).to_vec()
    );
    // 1/20 の判断: B の日程が公表され、1/18・1/19 の足を外す
    assert_eq!(
        seen("2024-01-20"),
        ["2024-01-15", "2024-01-16", "2024-01-17"].map(day).to_vec()
    );
    let reason: String = db
        .conn()
        .query_row(
            "SELECT reason FROM decisions WHERE run_id = ?1 AND ts = ?2",
            rusqlite::params![run_id, day("2024-01-12").ms()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(reason.contains("4 本を指標から除外"), "{reason}");

    // 期間の最初の判断（1/12）でも、外した足の分だけ古い足を読み込んで 3 本そろえる
    let late = RunConfig {
        range: TimeRange::new(day("2024-01-12"), day("2024-01-14")).unwrap(),
        ..cfg.clone()
    };
    let (_, calls) = run(&db, &catalog, "BTC", 3, &late);
    assert_eq!(calls[0].0, day("2024-01-12"));
    assert_eq!(
        calls[0].1,
        ["2024-01-05", "2024-01-06", "2024-01-07"].map(day).to_vec()
    );

    // 足が欠けていても（1/5・1/6 がない）、DB にある古い足を遡って 3 本そろえる
    db.conn()
        .execute(
            "DELETE FROM candles WHERE pair = 'btc_jpy' AND open_time IN (?1, ?2)",
            [day("2024-01-05").ms(), day("2024-01-06").ms()],
        )
        .unwrap();
    let (_, calls) = run(&db, &catalog, "BTC", 3, &late);
    assert_eq!(
        calls[0].1,
        ["2024-01-03", "2024-01-04", "2024-01-07"].map(day).to_vec()
    );
}

#[test]
fn anomaly_is_detected_only_from_bars_closed_by_then() {
    // 1/20 に始まる BTC の足（1/21 に確定）だけ +10%
    let (db, catalog) = setup("", Some("2024-01-20"));
    let cfg = config(
        None,
        Some(AnomalyRule {
            lookback: 5,
            multiplier: dec("3"),
        }),
    );
    let (run_id, calls) = run(&db, &catalog, "BTC", 1, &cfg);
    // 急変した足が確定した 1/21 だけ見送る（確定前の 1/20 は見送らない）
    assert_eq!(
        decision_times(&db, run_id, "skipped_anomaly"),
        vec![day("2024-01-21")]
    );
    assert!(!calls.iter().any(|(t, _)| *t == day("2024-01-21")));
    assert!(calls.iter().any(|(t, _)| *t == day("2024-01-20")));
    let scores: String = db
        .conn()
        .query_row(
            "SELECT scores_json FROM decisions WHERE run_id = ?1 AND action = 'skipped_anomaly'",
            [run_id],
            |r| r.get(0),
        )
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&scores).unwrap();
    let change = dec(v["anomalies"]["BTC"]["change"].as_str().unwrap());
    assert_eq!(change.round_dp(4), dec("0.1"));
    assert!(v["anomalies"].get("ETH").is_none());
}

#[test]
fn forced_exit_takes_priority_over_the_event_rule() {
    let delist = r#"
[[instrument_events]]
exchange = "ex"
pair = "eth_jpy"
ts = "2024-01-10"
kind = "delist_announced"
effective_at = "2024-01-25"
"#;
    let (db, catalog) = setup(&format!("{EVENTS}\n{delist}"), None);
    let cfg = config(Some(fomc_rule(24, 24, EventRuleMode::NoTrade)), None);
    let (run_id, _) = run(&db, &catalog, "ETH", 1, &cfg);
    // 1/9 は見送り、廃止発表の 1/10 は見送りより売却を優先する
    assert_eq!(
        decision_times(&db, run_id, "forced_exit"),
        vec![day("2024-01-10")]
    );
    let skipped = decision_times(&db, run_id, "skipped_event");
    assert!(skipped.contains(&day("2024-01-09")));
    assert!(!skipped.contains(&day("2024-01-10")));
    let sold: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fills WHERE run_id = ?1 AND pair = 'eth_jpy' AND side = 'sell' AND ts = ?2",
            rusqlite::params![run_id, day("2024-01-10").ms()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sold, 1);

    // 見送りの範囲にある判断時刻では、廃止に伴う売却をした回も、移送のための BTC の買いを出さない。
    // 範囲外（1/12 以降）では移送のための買いをする
    let (swept, _) = run(
        &db,
        &catalog,
        "ETH",
        1,
        &RunConfig {
            sweep: Some(SweepConfig {
                base_capital_jpy: dec("30000"),
                threshold_jpy: dec("1000"),
                min_transfer_btc: dec("0.0001"),
                destination: "external_wallet".into(),
                destination_label: "cold".into(),
            }),
            ..cfg.clone()
        },
    );
    let btc_buys = |t: &str| -> i64 {
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM fills WHERE run_id = ?1 AND pair = 'btc_jpy' AND side = 'buy' AND ts = ?2",
                rusqlite::params![swept, day(t).ms()],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        decision_times(&db, swept, "forced_exit"),
        vec![day("2024-01-10")]
    );
    assert_eq!(btc_buys("2024-01-10"), 0);
    assert_eq!(btc_buys("2024-01-11"), 0);
    assert_eq!(btc_buys("2024-01-12"), 1);
}

#[test]
fn report_and_compare_show_rules_and_event_split() {
    let (db, catalog) = setup(EVENTS, Some("2024-01-20"));
    let (base, _) = run(&db, &catalog, "BTC", 1, &config(None, None));
    let (with_event, _) = run(
        &db,
        &catalog,
        "BTC",
        1,
        &config(Some(fomc_rule(24, 24, EventRuleMode::NoTrade)), None),
    );
    let (with_anomaly, _) = run(
        &db,
        &catalog,
        "BTC",
        1,
        &config(
            None,
            Some(AnomalyRule {
                lookback: 5,
                multiplier: dec("3"),
            }),
        ),
    );

    // 要約: ルールと見送りの回数、イベント期間との切り分け
    let text = report::summary(db.conn(), with_event).unwrap();
    assert!(text.contains("予定イベントのルール"), "{text}");
    assert!(text.contains("見送り 5 回"), "{text}");
    assert!(text.contains("イベント期間を含む日"), "{text}");
    assert!(!report::summary(db.conn(), base).unwrap().contains("ルール"));

    // 切り分けの日数と損益の合計は、全体の日数・損益と一致する
    let split = report::events::event_split(db.conn(), base)
        .unwrap()
        .unwrap();
    let m = report::metrics(db.conn(), base).unwrap();
    assert_eq!(
        split.event_days.pnl_jpy + split.other_days.pnl_jpy,
        m.final_total_jpy.unwrap() - m.initial_jpy
    );
    let days: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM v_daily_pnl WHERE run_id = ?1",
            [base],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((split.event_days.days + split.other_days.days) as i64, days);
    // ビュー（v_event_pnl_split）と同じ日数に分かれる
    let view_days = |bucket: &str| -> i64 {
        db.conn()
            .query_row(
                "SELECT days FROM v_event_pnl_split WHERE run_id = ?1 AND bucket = ?2",
                rusqlite::params![base, bucket],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(split.event_days.days as i64, view_days("event_days"));
    assert_eq!(split.other_days.days as i64, view_days("other_days"));

    // ルールの有無だけが異なる実行を並べる（取引所の比較には混ぜない）
    let peers = report::rule_peers(db.conn(), base).unwrap();
    assert_eq!(peers, vec![base, with_event, with_anomaly]);
    assert_eq!(report::exchange_peers(db.conn(), base).unwrap(), vec![base]);
    // 足の間隔が違う実行は、どちらの比較にも並べない
    db.conn()
        .execute(
            "UPDATE runs SET interval = '1hour' WHERE run_id = ?1",
            [with_anomaly],
        )
        .unwrap();
    assert_eq!(
        report::rule_peers(db.conn(), base).unwrap(),
        vec![base, with_event]
    );
    db.conn()
        .execute(
            "UPDATE runs SET interval = '1day' WHERE run_id = ?1",
            [with_anomaly],
        )
        .unwrap();
    let table = report::compare_table(db.conn(), &peers, None).unwrap();
    assert!(table.contains("| 予定イベント（no_trade） |"), "{table}");
    assert!(table.contains("| 異常な値動き |"), "{table}");
    let mut csv = Vec::new();
    report::compare_csv(db.conn(), &peers, None, &mut csv).unwrap();
    let csv = String::from_utf8(csv).unwrap();
    assert!(
        csv.lines().next().unwrap().ends_with(
            "event_rule_json,anomaly_rule_json,skipped_event,skipped_anomaly,skipped_data,scenario_json,scenario_loss_jpy,exchange_haircut_skipped"
        )
    );
}

#[test]
fn editing_market_events_later_does_not_change_recorded_runs() {
    let (db, catalog) = setup(EVENTS, None);
    let cfg = config(Some(fomc_rule(24, 24, EventRuleMode::NoTrade)), None);
    let (first, _) = run(&db, &catalog, "BTC", 1, &cfg);

    // 実行の開始時に、市場イベントの写しと要約値を保存する
    let snapshot = |id: i64| -> i64 {
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM run_market_events WHERE run_id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    };
    let digest = |id: i64| -> Option<String> {
        db.conn()
            .query_row(
                "SELECT market_events_digest FROM runs WHERE run_id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(snapshot(first), 4);
    assert!(digest(first).is_some());
    let view = |id: i64| -> Vec<(String, i64)> {
        let mut stmt = db
            .conn()
            .prepare("SELECT bucket, days FROM v_event_pnl_split WHERE run_id = ?1 ORDER BY bucket")
            .unwrap();
        stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    let before = (
        report::summary(db.conn(), first).unwrap(),
        report::events::event_split(db.conn(), first).unwrap(),
        view(first),
    );

    // 後からイベントを直す: A の日程の公表を 1/12 に遅らせ、D を消し、期間を広げる
    db.conn()
        .execute_batch(&format!(
            "UPDATE market_events SET known_at = {}, window_to = {} WHERE title = 'A';
             DELETE FROM market_events WHERE title = 'D';",
            day("2024-01-12").ms(),
            day("2024-01-15").ms()
        ))
        .unwrap();

    // 記録済みの実行は、要約・切り分け・ビュー・写しのどれも変わらない
    let after = (
        report::summary(db.conn(), first).unwrap(),
        report::events::event_split(db.conn(), first).unwrap(),
        view(first),
    );
    assert_eq!(before, after);
    assert_eq!(snapshot(first), 4);

    // 直したイベントで新しく実行すると、新しい写しを使う（A は公表前なので見送らない）
    let catalog = Catalog::load(db.conn()).unwrap();
    let (second, _) = run(&db, &catalog, "BTC", 1, &cfg);
    assert_eq!(snapshot(second), 3);
    assert_ne!(digest(first), digest(second));
    assert!(!decision_times(&db, second, "skipped_event").contains(&day("2024-01-10")));
    assert!(decision_times(&db, first, "skipped_event").contains(&day("2024-01-10")));
    // 使ったイベントの版が違う実行は、ルールの比較に並べない
    assert_eq!(report::rule_peers(db.conn(), first).unwrap(), vec![first]);
}

#[test]
fn benchmarks_ignore_the_event_rule() {
    // 期間全体が予定イベントの前の範囲に入り、指標から外すと本体は判断に使える足が 1 本もない
    let long = r#"
[[market_events]]
ts = "2024-02-04"
schedule_type = "scheduled"
category = "fomc"
title = "L"
known_at = "2023-12-01"
window_from = "2024-02-04"
window_to = "2024-02-05"
"#;
    let (db, catalog) = setup(long, None);
    let cfg = config(
        Some(fomc_rule(24 * 60, 24, EventRuleMode::ExcludeFromSignal)),
        None,
    );
    let (run_id, _) = run(&db, &catalog, "BTC", 3, &cfg);
    // 本体は BTC を購入対象にできず、約定しない
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM fills WHERE run_id = ?1", run_id),
        0
    );
    // 比較基準（BTC の保有）にはルールを当てず、最初の判断時刻に買って値上がりを反映する
    let m = report::metrics(db.conn(), run_id).unwrap();
    let hold_btc = m.benchmark("hold:BTC").unwrap();
    assert!(hold_btc > dec("60000"), "{hold_btc}");
}
