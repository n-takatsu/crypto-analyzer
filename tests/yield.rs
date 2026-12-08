//! 利回りサービス（ステーキング・貸出）の結合テスト（合成データ、ネットワークなし）。
//!
//! 取引所 `ex`、利回りサービスの条件、手数料はテスト用の架空の値であり、実在のサービスの条件ではない。
//! 計算を確かめやすくするため、価格は一定、売買手数料・スプレッド・滑りは 0 にしている。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rust_decimal::Decimal;
use serde_json::json;

use crypto_analyzer::catalog::{Catalog, YieldKind, import};
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec, parse_dec};
use crypto_analyzer::engine::{
    ExecModel, FeeMode, OnExit, RunConfig, SweepConfig, YieldConfig, run_backtest,
};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report::{self, FailureHaircut};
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
min_order_qty = "0.01"
qty_step = "0.0001"

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2023-01-01"
fee_qty = "0.0006"

# 年率 3.65%、ロック 10 日、解除待ち 3 日、途中解約は数量の 1%、毎日付与、破綻時に保全される
[[yield_programs]]
exchange = "ex"
asset = "ETH"
kind = "staking"
name = "eth-stake"
effective_from = "2023-01-01"
annual_rate = "0.0365"
lock_days = 10
unbonding_days = 3
early_exit = "with_fee"
early_exit_fee_rate = "0.01"
payout_interval_days = 1
protected_on_default = true

# 年率 3.65%、7 日満期で満期一括、途中解約不可、破綻時に保全されない
[[yield_programs]]
exchange = "ex"
asset = "ETH"
kind = "lending"
name = "eth-lend"
effective_from = "2023-01-01"
annual_rate = "0.0365"
lock_days = 7
payout_interval_days = 7
protected_on_default = false

# 年率 3.65%、30 日満期で満期一括、途中解約不可、破綻時に保全されない
[[yield_programs]]
exchange = "ex"
asset = "BTC"
kind = "lending"
name = "btc-lend"
effective_from = "2023-01-01"
annual_rate = "0.0365"
lock_days = 30
payout_interval_days = 30
min_qty = "0.001"
protected_on_default = false

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2023-01-01" },
  { asset = "ETH", added_at = "2023-01-01" },
]
"#;

fn t0() -> Timestamp {
    Timestamp::parse("2024-01-01T00:00:00Z").unwrap()
}

/// 最初の判断時刻（2024-01-01 の日足の確定時刻）から n 日後。
fn day(n: i64) -> Timestamp {
    t0().plus_ms((n + 1) * DAY)
}

/// 一定価格の日足を 60 本作る。
fn flat(price: &str) -> Vec<Candle> {
    (0..60)
        .map(|i| Candle {
            open_time: t0().plus_ms(i * DAY),
            open: dec(price),
            high: dec(price),
            low: dec(price),
            close: dec(price),
            volume: dec("1"),
        })
        .collect()
}

fn setup() -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    for (pair, price) in [("btc_jpy", "10000000"), ("eth_jpy", "400000")] {
        upsert_candles(
            db.conn(),
            "ex",
            pair,
            Interval::Day1,
            &flat(price),
            "test",
            Timestamp(0),
        )
        .unwrap();
    }
    let catalog = Catalog::load(db.conn()).unwrap();
    (db, catalog)
}

fn config(initial: &str, to_day: i64) -> RunConfig {
    RunConfig {
        exchange: "ex".into(),
        interval: Interval::Day1,
        range: TimeRange::new(day(0), day(to_day)).unwrap(),
        watchlist: "main".into(),
        initial_jpy: dec(initial),
        fee: FeeMode::Fixed {
            maker: Decimal::ZERO,
            taker: Decimal::ZERO,
        },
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

fn holding_yield(kind: YieldKind, on_exit: OnExit) -> Option<YieldConfig> {
    Some(YieldConfig {
        holding_kind: Some(kind),
        holding_program: None,
        on_exit,
        sweep_program: None,
    })
}

type Seen = Rc<RefCell<Vec<(Timestamp, Option<String>, Option<Timestamp>)>>>;

/// `switch_at` より前は `first`、以降は `second` を保有したがる戦略。戦略に見えた保有状態を記録する。
struct Script {
    first: &'static str,
    second: &'static str,
    switch_at: Timestamp,
    seen: Seen,
}

impl Strategy for Script {
    fn name(&self) -> &str {
        "script"
    }
    fn params(&self) -> serde_json::Value {
        json!({})
    }
    fn decide(&mut self, m: &MarketView, h: &HoldingView, _c: &CostView) -> Decision {
        self.seen
            .borrow_mut()
            .push((m.now(), h.asset.clone(), h.locked_until));
        let a = if m.now() < self.switch_at {
            self.first
        } else {
            self.second
        };
        Decision {
            target: Target::Hold {
                asset: a.into(),
                use_yield: true,
            },
            scores: json!({}),
            reason: "script".into(),
        }
    }
}

fn script(switch_day: i64) -> (Script, Seen) {
    let seen: Seen = Rc::default();
    (
        Script {
            first: "ETH",
            second: "BTC",
            switch_at: day(switch_day),
            seen: seen.clone(),
        },
        seen,
    )
}

fn count(db: &Db, sql: &str, run_id: i64) -> i64 {
    db.conn().query_row(sql, [run_id], |r| r.get(0)).unwrap()
}

fn text(db: &Db, sql: &str, run_id: i64) -> String {
    db.conn().query_row(sql, [run_id], |r| r.get(0)).unwrap()
}

fn sum_dec(db: &Db, sql: &str, run_id: i64) -> Decimal {
    let mut stmt = db.conn().prepare(sql).unwrap();
    stmt.query_map([run_id], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|v| parse_dec(&v.unwrap()).unwrap())
        .sum()
}

fn yield_events(db: &Db, run_id: i64) -> Vec<(i64, String, String, String, Option<i64>)> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT ts, kind, qty, fee_qty, available_at FROM yield_events
             WHERE run_id = ?1 ORDER BY yield_event_id",
        )
        .unwrap();
    stmt.query_map([run_id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

/// 売却の約定（時刻, 数量）。
fn sells(db: &Db, run_id: i64, pair: &str) -> Vec<(i64, Decimal)> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT ts, qty FROM fills WHERE run_id = ?1 AND side = 'sell' AND pair = ?2 ORDER BY ts",
        )
        .unwrap();
    stmt.query_map(rusqlite::params![run_id, pair], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })
    .unwrap()
    .map(|r| {
        let (t, q) = r.unwrap();
        (t, parse_dec(&q).unwrap())
    })
    .collect()
}

#[test]
fn staking_rewards_lock_and_unbonding_before_sale() {
    let (db, catalog) = setup();
    let mut cfg = config("400000", 20);
    cfg.yield_cfg = holding_yield(YieldKind::Staking, OnExit::Request);
    let (mut s, seen) = script(5);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    // 1 ETH を買って開始時にステーキング。ロック 10 日、解除待ち 3 日。
    let ev = yield_events(&db, r.run_id);
    assert_eq!(
        ev.iter().map(|e| e.1.as_str()).collect::<Vec<_>>(),
        vec!["start", "exit_request", "exit_complete"]
    );
    assert_eq!(
        (ev[0].0, parse_dec(&ev[0].2).unwrap()),
        (day(0).ms(), dec("1"))
    );
    // ロック期間が終わった時点で解除を申請し、3 日後に売却可能に戻る
    assert_eq!(ev[1].0, day(10).ms());
    assert_eq!(ev[1].4, Some(day(13).ms()));
    assert_eq!(ev[2].0, day(13).ms());

    // 報酬: 1 ETH × 3.65% ÷ 365 = 0.0001 ETH/日を、解除申請までの 10 日分（受取時の時価 40 円）
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM income_events WHERE run_id = ?1 AND kind = 'staking_reward'",
            r.run_id
        ),
        10
    );
    assert_eq!(
        sum_dec(
            &db,
            "SELECT qty FROM income_events WHERE run_id = ?1",
            r.run_id
        ),
        dec("0.001")
    );
    assert_eq!(
        sum_dec(
            &db,
            "SELECT jpy_value FROM income_events WHERE run_id = ?1",
            r.run_id
        ),
        dec("400")
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM cost_basis_events WHERE run_id = ?1 AND kind = 'staking_reward'
               AND income_event_id IS NOT NULL",
            r.run_id
        ),
        10
    );

    // 乗り換えを判断した 5 日目から売却可能になる前日まで（5〜12 日目の 8 回）は動けない
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'blocked'",
            r.run_id
        ),
        8
    );
    // 売却は解除完了の時点で、元本と報酬の全量
    assert_eq!(
        sells(&db, r.run_id, "eth_jpy"),
        vec![(day(13).ms(), dec("1.001"))]
    );

    // 戦略には、ロック中の保有銘柄と売却可能になる見込みの時刻が見える
    let seen = seen.borrow();
    let at = |d: i64| seen.iter().find(|x| x.0 == day(d)).cloned().unwrap();
    assert_eq!(at(5).1.as_deref(), Some("ETH"));
    assert_eq!(at(5).2, Some(day(13)));
    assert_eq!(at(11).2, Some(day(13)));
    assert_eq!(at(14).1.as_deref(), Some("BTC"));
    assert_eq!(at(14).2, None);

    // ロック中の保有は locked_json に入り、評価額に含まれる（保全されるので unprotected は 0）
    let locked = text(
        &db,
        &format!(
            "SELECT locked_json FROM equity_snapshots WHERE run_id = ?1 AND ts = {}",
            day(5).ms()
        ),
        r.run_id,
    );
    assert_eq!(locked, r#"{"ETH":{"staking":"1"}}"#);
    let (hot, unprotected): (String, String) = db
        .conn()
        .query_row(
            "SELECT hot_jpy, unprotected_jpy FROM equity_snapshots WHERE run_id = ?1 AND ts = ?2",
            [r.run_id, day(5).ms()],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!(parse_dec(&hot).unwrap(), dec("400200")); // 1.0005 ETH
    assert_eq!(parse_dec(&unprotected).unwrap(), Decimal::ZERO);

    // 年別の所得に報酬が入る
    let inc = report::tax::yearly_income(db.conn(), r.run_id).unwrap();
    assert_eq!(inc.len(), 1);
    assert_eq!(
        (inc[0].year, inc[0].kind.as_str(), inc[0].jpy),
        (2024, "staking_reward", dec("400"))
    );
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(summary.contains("ステーキング報酬 400 円"), "{summary}");
    assert!(summary.contains("動けなかった判断 8 回"), "{summary}");
}

#[test]
fn early_exit_pays_fee_in_quantity() {
    let (db, catalog) = setup();
    let mut cfg = config("400000", 20);
    cfg.yield_cfg = holding_yield(YieldKind::Staking, OnExit::EarlyExit);
    let (mut s, _) = script(5);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    // 5 日目に途中解約: 手数料 1 ETH × 1% = 0.01 ETH、3 日後（8 日目）に売却可能
    let ev = yield_events(&db, r.run_id);
    assert_eq!(
        ev.iter().map(|e| e.1.as_str()).collect::<Vec<_>>(),
        vec!["start", "early_exit", "exit_complete"]
    );
    assert_eq!(ev[1].0, day(5).ms());
    assert_eq!(parse_dec(&ev[1].2).unwrap(), dec("0.99"));
    assert_eq!(parse_dec(&ev[1].3).unwrap(), dec("0.01"));
    assert_eq!(ev[1].4, Some(day(8).ms()));
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'yield_exit'",
            r.run_id
        ),
        1
    );

    // 手数料は数量の減少として記録し、平均単価は変えない
    let (q, avg, yid): (String, String, Option<i64>) = db
        .conn()
        .query_row(
            "SELECT qty_change, avg_cost_after, yield_event_id FROM cost_basis_events
             WHERE run_id = ?1 AND kind = 'yield_exit_fee'",
            [r.run_id],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
        )
        .unwrap();
    assert_eq!(parse_dec(&q).unwrap(), dec("-0.01"));
    assert_eq!(parse_dec(&avg).unwrap(), dec("400000"));
    assert!(yid.is_some());

    // 報酬は途中解約までの 5 日分。売却は 0.99 ＋ 0.0005 ETH
    assert_eq!(
        sum_dec(
            &db,
            "SELECT qty FROM income_events WHERE run_id = ?1",
            r.run_id
        ),
        dec("0.0005")
    );
    assert_eq!(
        sells(&db, r.run_id, "eth_jpy"),
        vec![(day(8).ms(), dec("0.9905"))]
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'blocked'",
            r.run_id
        ),
        3
    );
}

#[test]
fn lending_matures_then_can_be_sold() {
    let (db, catalog) = setup();
    let mut cfg = config("400000", 12);
    cfg.yield_cfg = holding_yield(YieldKind::Lending, OnExit::EarlyExit);
    let (mut s, _) = script(2);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    // 7 日満期・途中解約不可: 途中解約を選んでいても満期まで売れない。
    // 満期で返還された ETH を売って BTC を買い、その BTC も設定どおり貸出に入る。
    let ev = yield_events(&db, r.run_id);
    assert_eq!(
        ev.iter().map(|e| e.1.as_str()).collect::<Vec<_>>(),
        vec!["start", "exit_complete", "start"]
    );
    assert_eq!(ev[1].0, day(7).ms());
    let assets: Vec<String> = {
        let mut stmt = db
            .conn()
            .prepare("SELECT asset FROM yield_events WHERE run_id = ?1 ORDER BY yield_event_id")
            .unwrap();
        stmt.query_map([r.run_id], |x| x.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(assets, vec!["ETH", "ETH", "BTC"]);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'blocked'",
            r.run_id
        ),
        5
    );
    // 貸借料は満期一括: 1 ETH × 3.65% × 7 ÷ 365 = 0.0007 ETH
    let (kind, qty): (String, String) = db
        .conn()
        .query_row(
            "SELECT kind, qty FROM income_events WHERE run_id = ?1",
            [r.run_id],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!(kind, "lending_fee");
    assert_eq!(parse_dec(&qty).unwrap(), dec("0.0007"));
    assert_eq!(
        sells(&db, r.run_id, "eth_jpy"),
        vec![(day(7).ms(), dec("1.0007"))]
    );
    // 貸出中は保全されない
    let u = text(
        &db,
        &format!(
            "SELECT unprotected_jpy FROM equity_snapshots WHERE run_id = ?1 AND ts = {}",
            day(3).ms()
        ),
        r.run_id,
    );
    assert_eq!(parse_dec(&u).unwrap(), dec("400000"));
    let m = report::metrics(db.conn(), r.run_id).unwrap();
    assert_eq!(m.lending_income_jpy, dec("280"));
}

fn sweep_cfg(destination: &str) -> RunConfig {
    let mut cfg = config("100000", 45);
    cfg.sweep = Some(SweepConfig {
        base_capital_jpy: dec("50000"),
        threshold_jpy: dec("1000"),
        min_transfer_btc: dec("0.0001"),
        destination: destination.into(),
        destination_label: "test".into(),
    });
    cfg
}

#[test]
fn sweep_destinations_can_be_compared() {
    let (db, catalog) = setup();

    // 外部ウォレット: (100,000 − 50,000) ÷ 10,000,000 − 送金手数料 0.0006 = 0.0044 BTC を移送
    let mut s = HoldStrategy::new("BTC");
    let wallet = run_backtest(&db, &catalog, &mut s, &sweep_cfg("external_wallet")).unwrap();
    assert_eq!(
        sum_dec(
            &db,
            "SELECT qty FROM transfers WHERE run_id = ?1",
            wallet.run_id
        ),
        dec("0.0044")
    );

    // 貸出: 送金せず 0.005 BTC を貸出に回す。30 日満期で返還され、同じ条件で貸し直す
    let mut s = HoldStrategy::new("BTC");
    let lend = run_backtest(&db, &catalog, &mut s, &sweep_cfg("lending")).unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM transfers WHERE run_id = ?1",
            lend.run_id
        ),
        0
    );
    let ev = yield_events(&db, lend.run_id);
    assert_eq!(
        ev.iter()
            .map(|e| (e.0, e.1.as_str(), parse_dec(&e.2).unwrap()))
            .collect::<Vec<_>>(),
        vec![
            (day(0).ms(), "start", dec("0.005")),
            (day(30).ms(), "exit_complete", dec("0.005")),
            (day(30).ms(), "start", dec("0.005")),
        ]
    );
    // 貸し出した分は元手との比較から外すので、移送の判断は 1 回だけ
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'sweep'",
            lend.run_id
        ),
        1
    );
    // 貸借料 0.005 × 3.65% × 30 ÷ 365 = 0.000015 BTC（150 円）
    let m = report::metrics(db.conn(), lend.run_id).unwrap();
    assert_eq!(m.lending_income_jpy, dec("150"));
    assert_eq!(m.final_total_jpy, Some(dec("100150")));
    assert_eq!(m.final_unprotected_jpy, Some(dec("50000")));
    assert_eq!(m.sweep_destination.as_deref(), Some("lending"));

    // 並べて比較: 破綻時に保全される分は損失なし、保全されない分は全損と仮定
    let h = FailureHaircut {
        protected: Decimal::ZERO,
        unprotected: Decimal::ONE,
    };
    let mw = report::metrics(db.conn(), wallet.run_id).unwrap();
    assert_eq!(mw.final_total_jpy, Some(dec("94000")));
    assert_eq!(
        report::value_after_exchange_failure(&mw, h.protected, h.unprotected),
        Some(dec("94000"))
    );
    assert_eq!(
        report::value_after_exchange_failure(&m, h.protected, h.unprotected),
        Some(dec("50150"))
    );
    let table = report::compare_table(db.conn(), &[wallet.run_id, lend.run_id], Some(h)).unwrap();
    assert!(table.contains("external_wallet"), "{table}");
    assert!(table.contains("lending"), "{table}");
    assert!(table.contains("50150 円"), "{table}");
}

#[test]
fn ambiguous_program_requires_a_name() {
    let (db, _) = setup();
    import::import_str(
        db.conn(),
        r#"
[[yield_programs]]
exchange = "ex"
asset = "ETH"
kind = "staking"
name = "eth-stake-2"
effective_from = "2023-06-01"
annual_rate = "0.05"
protected_on_default = true
"#,
    )
    .unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    let mut cfg = config("400000", 3);
    cfg.yield_cfg = holding_yield(YieldKind::Staking, OnExit::Request);
    let (mut s, _) = script(100);
    let e = run_backtest(&db, &catalog, &mut s, &cfg).unwrap_err();
    assert!(e.to_string().contains("name を指定"), "{e}");

    cfg.yield_cfg.as_mut().unwrap().holding_program = Some("eth-stake-2".into());
    let (mut s, _) = script(100);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();
    let rate: String = db
        .conn()
        .query_row(
            "SELECT p.annual_rate FROM yield_events e
             JOIN yield_programs p ON p.yield_program_id = e.yield_program_id
             WHERE e.run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(rate, "0.05");
}

#[test]
fn delist_announcement_exits_lots_early_then_sells() {
    let (db, _) = setup();
    import::import_str(
        db.conn(),
        r#"
[[instrument_events]]
exchange = "ex"
pair = "eth_jpy"
ts = "2024-01-06T12:00:00Z"
kind = "delist_announced"
effective_at = "2024-03-31"
"#,
    )
    .unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    let mut cfg = config("400000", 12);
    // 実行設定は解除申請だが、廃止発表時は途中解約できるなら途中解約する
    cfg.yield_cfg = holding_yield(YieldKind::Staking, OnExit::Request);
    let (mut s, _) = script(100);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    let ev = yield_events(&db, r.run_id);
    assert_eq!(
        ev.iter().map(|e| (e.0, e.1.as_str())).collect::<Vec<_>>(),
        vec![
            (day(0).ms(), "start"),
            (day(5).ms(), "early_exit"),
            (day(8).ms(), "exit_complete"),
        ]
    );
    // 途中解約の手続きは廃止発表による forced_exit の判断に結びつく
    let action: String = db
        .conn()
        .query_row(
            "SELECT d.action FROM yield_events e JOIN decisions d ON d.decision_id = e.decision_id
             WHERE e.run_id = ?1 AND e.kind = 'early_exit'",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(action, "forced_exit");
    // 解除待ちの 6・7 日目は売れないので blocked
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'blocked'",
            r.run_id
        ),
        2
    );
    // 売却可能に戻った時点で全量を売る（0.99 ＋ 報酬 5 日分 0.0005）
    assert_eq!(
        sells(&db, r.run_id, "eth_jpy"),
        vec![(day(8).ms(), dec("0.9905"))]
    );
}

#[test]
fn delist_announcement_during_lock_without_early_exit_is_blocked() {
    let (db, _) = setup();
    import::import_str(
        db.conn(),
        r#"
[[instrument_events]]
exchange = "ex"
pair = "eth_jpy"
ts = "2024-01-03T12:00:00Z"
kind = "delist_announced"
effective_at = "2024-03-31"
"#,
    )
    .unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    let mut cfg = config("400000", 10);
    // 7 日満期・途中解約不可の貸出
    cfg.yield_cfg = holding_yield(YieldKind::Lending, OnExit::EarlyExit);
    let (mut s, _) = script(100);
    let r = run_backtest(&db, &catalog, &mut s, &cfg).unwrap();

    // 発表（2 日目）から満期の前日（6 日目）までは手続きも売却もできないので blocked、
    // 満期で返還された 7 日目に forced_exit として売却する
    let actions: Vec<(i64, String)> = {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT ts, action FROM decisions WHERE run_id = ?1
                   AND action IN ('blocked', 'forced_exit') ORDER BY decision_id",
            )
            .unwrap();
        stmt.query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    let expected: Vec<(i64, String)> = (2..7)
        .map(|d| (day(d).ms(), "blocked".to_string()))
        .chain([(day(7).ms(), "forced_exit".to_string())])
        .collect();
    assert_eq!(actions, expected);
    assert_eq!(
        sells(&db, r.run_id, "eth_jpy"),
        vec![(day(7).ms(), dec("1.0007"))]
    );
}

#[test]
fn sweep_renewal_uses_the_same_program_even_if_others_appear() {
    let (db, _) = setup();
    // 満期（30 日目）の時点では、別名の BTC 貸出も有効になっている
    import::import_str(
        db.conn(),
        r#"
[[yield_programs]]
exchange = "ex"
asset = "BTC"
kind = "lending"
name = "btc-lend-2"
effective_from = "2024-01-10"
annual_rate = "0.1"
lock_days = 365
payout_interval_days = 365
protected_on_default = false
"#,
    )
    .unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    let mut s = HoldStrategy::new("BTC");
    let r = run_backtest(&db, &catalog, &mut s, &sweep_cfg("lending")).unwrap();
    // 名前の指定がなくても、返還された口と同じ条件（btc-lend）で貸し直す
    let names: Vec<String> = {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT p.name FROM yield_events e
                 JOIN yield_programs p ON p.yield_program_id = e.yield_program_id
                 WHERE e.run_id = ?1 AND e.kind = 'start' ORDER BY e.yield_event_id",
            )
            .unwrap();
        stmt.query_map([r.run_id], |x| x.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    assert_eq!(names, vec!["btc-lend", "btc-lend"]);
}

#[test]
fn sweep_renewal_respects_the_minimum_quantity_at_maturity() {
    let (db, _) = setup();
    // 20 日目に btc-lend の条件が改定され、最小数量の記載がなくなる。
    // 代わりに使う最小注文数量（0.006 BTC）は、貸出中の 0.005 BTC を上回る
    import::import_str(
        db.conn(),
        r#"
[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.006"
qty_step = "0.0001"

[[yield_programs]]
exchange = "ex"
asset = "BTC"
kind = "lending"
name = "btc-lend"
effective_from = "2023-01-01"
effective_to = "2024-01-20"
annual_rate = "0.0365"
lock_days = 30
payout_interval_days = 30
min_qty = "0.001"
protected_on_default = false

[[yield_programs]]
exchange = "ex"
asset = "BTC"
kind = "lending"
name = "btc-lend"
effective_from = "2024-01-20"
annual_rate = "0.0365"
lock_days = 30
payout_interval_days = 30
protected_on_default = false
"#,
    )
    .unwrap();
    let catalog = Catalog::load(db.conn()).unwrap();
    let mut s = HoldStrategy::new("BTC");
    let r = run_backtest(&db, &catalog, &mut s, &sweep_cfg("lending")).unwrap();
    // 満期で返還された BTC は貸し直さず、売却可能な保有に戻る
    let ev = yield_events(&db, r.run_id);
    assert_eq!(
        ev.iter().map(|e| (e.0, e.1.as_str())).collect::<Vec<_>>(),
        vec![(day(0).ms(), "start"), (day(30).ms(), "exit_complete")]
    );
    let m = report::metrics(db.conn(), r.run_id).unwrap();
    assert_eq!(m.final_unprotected_jpy, Some(Decimal::ZERO));
    let table = report::compare_table(db.conn(), &[r.run_id], None).unwrap();
    assert!(table.contains("| finished |"), "{table}");
}
