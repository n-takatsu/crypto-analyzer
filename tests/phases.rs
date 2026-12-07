//! 段階の切替・延期・税率の期間の結合テスト（#23、ネットワークを使わない合成データ）。
//!
//! 取引所 `ex`・手数料・価格・税率・切替の日付・延期の条件はテスト用の架空の値であり、
//! 実在の条件でも推奨値でもない。

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::config::RunFile;
use crypto_analyzer::domain::{Candle, Interval, Timestamp, dec, parse_dec};
use crypto_analyzer::engine::set::{Candidate, run_backtest_set};
use crypto_analyzer::engine::{RunResult, run_backtest};
use crypto_analyzer::report;
use crypto_analyzer::report::risk::RiskOptions;
use crypto_analyzer::storage::{Db, candles::upsert_candles};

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

/// 2024-01-01（JST）から日足を作る。足 i の確定時刻（判断時刻）は 1/1 + (i+1) 日。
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

/// BTC は足 14 まで毎日 +1%、足 15〜27 は毎日 −2%（1/29 の判断時刻で積立の保有に含み損）、
/// 足 28 から毎日 +3%。ETH は毎日 +0.1%。
fn setup() -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    let mut btc = vec![dec("10000000")];
    let mut eth = vec![dec("400000")];
    for i in 1..70 {
        let g = match i {
            i if i <= 14 => dec("1.01"),
            i if i <= 27 => dec("0.98"),
            _ => dec("1.03"),
        };
        let b = *btc.last().unwrap() * g;
        btc.push(b.round_dp(2));
        let e = *eth.last().unwrap() * dec("1.001");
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

/// 2024-01-08（月）から `to` まで。最初の段階は BTC の週ごとの積立（元手 0、週 10000 円）。
fn toml(to: &str, extra: &str) -> String {
    format!(
        r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-08"
to = "{to}"
watchlist = "main"
initial_jpy = "0"
benchmarks = ["dca:first_day", "cash"]

[strategy]
name = "accumulate"
period = "weekly"
budget_jpy = "10000"
asset = "BTC"
lookback = 3

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"
{extra}
"#
    )
}

/// 1/29 から ETH を保有する段階（延期の条件は `postpone` に書く）。
fn phase(deposits: &str, postpone: &str) -> String {
    format!(
        r#"
[[phases]]
from = "2024-01-29"
deposits = "{deposits}"
[phases.strategy]
name = "hold"
asset = "ETH"
{postpone}
"#
    )
}

fn run(db: &Db, catalog: &Catalog, text: &str) -> RunResult {
    let file = RunFile::parse(text).unwrap();
    let cfg = file.to_run_config(None).unwrap();
    let mut s = file.build_strategy().unwrap();
    let r = run_backtest(db, catalog, s.as_mut(), &cfg).unwrap();
    assert_eq!(r.status, "finished");
    r
}

/// 段階の記録（判断時刻、種類、段階、延期先、取得価額、評価額）。
type EventRow = (i64, String, i64, Option<i64>, Decimal, Decimal);

fn events(db: &Db, run_id: i64) -> Vec<EventRow> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT ts, kind, phase_index, postponed_until, holdings_cost_jpy, holdings_value_jpy
             FROM phase_events WHERE run_id = ?1 ORDER BY ts, phase_event_id",
        )
        .unwrap();
    stmt.query_map([run_id], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })
    .unwrap()
    .map(|x| {
        let (ts, kind, i, until, cost, value) = x.unwrap();
        (
            ts,
            kind,
            i,
            until,
            parse_dec(&cost).unwrap(),
            parse_dec(&value).unwrap(),
        )
    })
    .collect()
}

fn count(db: &Db, sql: &str, run_id: i64) -> i64 {
    db.conn().query_row(sql, [run_id], |r| r.get(0)).unwrap()
}

fn loss_ratio(cost: Decimal, value: Decimal) -> Decimal {
    (cost - value) / cost
}

#[test]
fn switches_at_the_first_decision_after_the_date_keeping_holdings() {
    let (db, catalog) = setup();
    let r = run(&db, &catalog, &toml("2024-02-20", &phase("stop", "")));
    let ev = events(&db, r.run_id);
    let kinds: Vec<(&str, i64)> = ev.iter().map(|e| (e.1.as_str(), e.2)).collect();
    assert_eq!(kinds, vec![("start", 0), ("switch", 1)]);
    let switch_at = day("2024-01-29").ms();
    assert_eq!(ev[0].0, day("2024-01-08").ms());
    assert_eq!(ev[1].0, switch_at);
    // 切替の時点の保有（積立で買った BTC）は記録したまま引き継ぐ。切替そのもので売るのではなく、
    // 移り先の戦略（ETH の保有）が同じ判断時刻に乗り換える
    assert!(ev[1].4 > Decimal::ZERO);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM fills WHERE run_id = ?1 AND side = 'sell' AND ts < (SELECT ts FROM phase_events WHERE run_id = ?1 AND kind = 'switch')",
            r.run_id
        ),
        0,
        "切替の前は売らない"
    );
    // 切替の前は積立（段階 1）、後は ETH の保有（段階 2）が判断する
    let reasons: Vec<(i64, String, String)> = {
        let mut stmt = db
            .conn()
            .prepare("SELECT ts, action, reason FROM decisions WHERE run_id = ?1 ORDER BY ts, decision_id")
            .unwrap();
        stmt.query_map([r.run_id], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    for (ts, _, reason) in &reasons {
        let want = if *ts < switch_at {
            "段階 1（accumulate）"
        } else {
            "段階 2（hold）"
        };
        assert!(reason.starts_with(want), "{ts} {reason}");
    }
    assert!(
        reasons
            .iter()
            .any(|(ts, a, _)| *ts == switch_at && a == "switch")
    );
    // 入金は切替の判断時刻（月曜、入金を先に記録する）まで。切替の後は入金しない（deposits = "stop"）
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM deposits WHERE run_id = ?1",
            r.run_id
        ),
        4
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT COUNT(*) FROM deposits WHERE run_id = ?1 AND ts > {switch_at}"),
            r.run_id
        ),
        0
    );

    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(summary.contains("段階ごとの成績"), "{summary}");
    assert!(summary.contains("段階 1（accumulate）: "), "{summary}");
    assert!(summary.contains("段階 2（hold）: "), "{summary}");
    assert!(summary.contains("含み損で保有していた日"), "{summary}");
    // 段階ごとの損益の合計は全体の損益（評価額 − 入金の累計）と一致する
    let p = report::phases::phase_report(db.conn(), r.run_id, None)
        .unwrap()
        .unwrap();
    let m = report::metrics(db.conn(), r.run_id).unwrap();
    let total: Decimal = p.segments.iter().map(|g| g.pnl_jpy).sum();
    assert_eq!(
        total,
        m.final_total_jpy.unwrap() - m.final_deposited_jpy.unwrap()
    );
    assert!(p.postponements.is_empty() && p.unswitched.is_empty());
}

#[test]
fn deposits_can_continue_after_the_switch() {
    let (db, catalog) = setup();
    let r = run(&db, &catalog, &toml("2024-02-20", &phase("continue", "")));
    // 1/8・1/15・1/22・1/29・2/5・2/12・2/19 の 7 回
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM deposits WHERE run_id = ?1",
            r.run_id
        ),
        7
    );
}

#[test]
fn postpone_until_a_date_switches_there_without_recheck() {
    let (db, catalog) = setup();
    let pp = "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"until\"\nuntil = \"2024-02-05\"\n";
    let r = run(&db, &catalog, &toml("2024-02-20", &phase("stop", pp)));
    let ev = events(&db, r.run_id);
    let kinds: Vec<&str> = ev.iter().map(|e| e.1.as_str()).collect();
    assert_eq!(kinds, vec!["start", "postpone", "switch"]);
    // 予定日の判断時刻で含み損が条件以上なので延期し、延期先の日時で切り替える
    assert_eq!(ev[1].0, day("2024-01-29").ms());
    assert!(loss_ratio(ev[1].4, ev[1].5) >= dec("0.1"));
    assert_eq!(ev[1].3, Some(day("2024-02-05").ms()));
    assert_eq!(ev[2].0, day("2024-02-05").ms());
    let p = report::phases::phase_report(db.conn(), r.run_id, None)
        .unwrap()
        .unwrap();
    assert_eq!(p.postpone_count(), 1);
    assert_eq!(p.postponed_days(), dec("7"));
    let pp = &p.postponements[0];
    assert!(pp.unrealized_at_start_jpy < Decimal::ZERO);
    assert!(pp.worst_unrealized_jpy.unwrap() <= pp.unrealized_at_start_jpy);
    // 延期を始めた判断時刻の後の記録に含み損が残らない場合（元の段階が売った場合など）も、
    // 延期を始めた時点の含み損益を最低値に含める
    db.conn()
        .execute(
            "UPDATE equity_snapshots SET unrealized_pnl_jpy = '0' WHERE run_id = ?1",
            [r.run_id],
        )
        .unwrap();
    let p2 = report::phases::phase_report(db.conn(), r.run_id, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        p2.postponements[0].worst_unrealized_jpy,
        Some(pp.unrealized_at_start_jpy)
    );
    // 途中で止まった実行は、途中までの記録であることを示す
    db.conn()
        .execute(
            "UPDATE runs SET status = 'aborted' WHERE run_id = ?1",
            [r.run_id],
        )
        .unwrap();
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(
        summary.contains("実行は aborted で終わっています"),
        "{summary}"
    );
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(
        summary
            .contains("段階 2（hold）への切替の延期: 予定日 2024-01-29T00:00:00+09:00、延期 1 回"),
        "{summary}"
    );
    assert!(
        summary.contains("2024-02-05T00:00:00+09:00 に切替"),
        "{summary}"
    );
}

#[test]
fn postpone_with_recheck_extends_by_the_same_length() {
    let (db, catalog) = setup();
    let pp = "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"until\"\nuntil = \"2024-01-30\"\nrecheck = true\n";
    let r = run(&db, &catalog, &toml("2024-02-20", &phase("stop", pp)));
    let ev = events(&db, r.run_id);
    let post: Vec<&EventRow> = ev.iter().filter(|e| e.1 == "postpone").collect();
    assert!(post.len() >= 2, "{ev:?}");
    // 延期先は 1 日ずつ重なり、延期のたびに含み損が条件以上
    for (k, e) in post.iter().enumerate() {
        assert_eq!(e.0, day("2024-01-29").ms() + k as i64 * DAY);
        assert_eq!(e.3, Some(e.0 + DAY));
        assert!(loss_ratio(e.4, e.5) >= dec("0.1"));
    }
    let sw = ev.iter().find(|e| e.1 == "switch").unwrap();
    assert_eq!(sw.0, post.last().unwrap().0 + DAY);
    assert!(loss_ratio(sw.4, sw.5) < dec("0.1"));
    // 延期を重ねた時点の含み損益も最低値に含める（その後の記録に含み損が残らない場合）
    let c = db.conn();
    c.execute(
        "UPDATE equity_snapshots SET unrealized_pnl_jpy = '0' WHERE run_id = ?1",
        [r.run_id],
    )
    .unwrap();
    c.execute(
        "UPDATE phase_events SET holdings_value_jpy = '0' WHERE run_id = ?1 AND kind = 'postpone' AND ts = ?2",
        rusqlite::params![r.run_id, post[1].0],
    )
    .unwrap();
    let p = report::phases::phase_report(c, r.run_id, None)
        .unwrap()
        .unwrap();
    assert_eq!(p.postponements[0].worst_unrealized_jpy, Some(-post[1].4));
}

#[test]
fn indefinite_postpone_switches_once_the_condition_clears() {
    let (db, catalog) = setup();
    let pp = "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"indefinite\"\n";
    let r = run(&db, &catalog, &toml("2024-02-20", &phase("stop", pp)));
    let ev = events(&db, r.run_id);
    let kinds: Vec<&str> = ev.iter().map(|e| e.1.as_str()).collect();
    // 無期限の延期は始めたときだけ記録する
    assert_eq!(kinds, vec!["start", "postpone", "switch"]);
    assert_eq!(ev[1].3, None);
    let sw = &ev[2];
    assert!(sw.0 > day("2024-01-29").ms());
    assert!(loss_ratio(sw.4, sw.5) < dec("0.1"));
    // 切替の前の判断時刻まで含み損の比率が条件以上だった。切替の記録の取得価額は、前の判断時刻の
    // 売買の後の値（切替の判断時刻では売買の前に記録する）なので、前の判断時刻の含み損益と組み合わせる
    let before: String = db
        .conn()
        .query_row(
            "SELECT unrealized_pnl_jpy FROM equity_snapshots WHERE run_id = ?1 AND ts = ?2",
            rusqlite::params![r.run_id, sw.0 - DAY],
            |x| x.get(0),
        )
        .unwrap();
    let un = parse_dec(&before).unwrap();
    assert!(-un / sw.4 >= dec("0.1"), "{un} / {}", sw.4);

    // 期間の終わりまで条件に当たったままなら、延期中として示す
    let (db, catalog) = setup();
    let r = run(&db, &catalog, &toml("2024-01-30", &phase("stop", pp)));
    let p = report::phases::phase_report(db.conn(), r.run_id, None)
        .unwrap()
        .unwrap();
    let last: i64 = db
        .conn()
        .query_row(
            "SELECT MAX(ts) FROM equity_snapshots WHERE run_id = ?1",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(last > day("2024-01-29").ms());
    let days = Decimal::from(last - day("2024-01-29").ms()) / Decimal::from(DAY);
    assert_eq!(p.postponements[0].switched_at, None);
    assert_eq!(p.postponed_days(), days);
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(
        summary.contains(&format!("延期中（無期限、{days} 日経過）")),
        "{summary}"
    );
    let rows = report::risk::risk_rows(db.conn(), &[r.run_id], &RiskOptions::default()).unwrap();
    assert_eq!(rows[0].postpone, Some((1, days)));
    assert!(rows[0].loss_days.is_some_and(|n| n > 0));
    let table = report::risk::risk_table(db.conn(), &[r.run_id], &RiskOptions::default()).unwrap();
    assert!(table.contains(&format!("1 回（{days} 日）")), "{table}");
}

#[test]
fn a_phase_after_the_range_is_shown_as_not_switched() {
    let (db, catalog) = setup();
    let r = run(&db, &catalog, &toml("2024-01-25", &phase("stop", "")));
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(
        summary.contains("段階 2（hold）: 予定日 2024-01-29T00:00:00+09:00、期間内に切り替えなし"),
        "{summary}"
    );
}

#[test]
fn tax_rate_periods_apply_at_each_sale_and_at_the_end() {
    let (db, catalog) = setup();
    let tax = "\n[tax]\nrate = \"0.2\"\n[[tax.periods]]\nfrom = \"2024-01-25\"\nrate = \"0.3\"\n[[tax.periods]]\nfrom = \"2024-02-10\"\nrate = \"0.15\"\n";
    let r = run(
        &db,
        &catalog,
        &toml("2024-02-20", &format!("{}{tax}", phase("stop", ""))),
    );
    let t = report::tax::estimate(db.conn(), r.run_id).unwrap().unwrap();
    // 含み益は最終時点（2/20）の税率
    assert_eq!(t.rate, dec("0.15"));
    // 1/29 の売却（BTC → ETH の乗り換え）の実現損益は 1/25 からの税率の期間に入る
    assert_eq!(t.realized_by_rate.len(), 1);
    let (from, rate, pnl) = t.realized_by_rate[0];
    assert_eq!((from, rate), (Some(day("2024-01-25")), dec("0.3")));
    assert_eq!(pnl, t.realized_pnl_jpy);
    assert_eq!(
        t.tax_on_realized_jpy(),
        (pnl.max(Decimal::ZERO) * dec("0.3")).round_dp(0)
    );
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(
        summary.contains("2024-01-25T00:00:00+09:00 から: 税率 30.0%"),
        "{summary}"
    );

    // 税率の期間は古い順でないとエラー
    let bad = "\n[tax]\nrate = \"0.2\"\n[[tax.periods]]\nfrom = \"2024-02-10\"\nrate = \"0.3\"\n[[tax.periods]]\nfrom = \"2024-01-25\"\nrate = \"0.1\"\n";
    let file = RunFile::parse(&toml("2024-02-20", bad)).unwrap();
    assert!(file.to_run_config(None).is_err());
}

#[test]
fn switch_dates_and_postpone_settings_can_be_compared_as_candidates() {
    let (db, catalog) = setup();
    let trade_from_start = r#"
[[phases]]
from = "2024-01-08"
deposits = "continue"
[phases.strategy]
name = "hold"
asset = "ETH"
"#;
    let texts = [
        ("accumulate_only", toml("2024-02-20", "")),
        ("switch_0129", toml("2024-02-20", &phase("continue", ""))),
        (
            "switch_0129_postpone",
            toml(
                "2024-02-20",
                &phase(
                    "continue",
                    "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"indefinite\"\n",
                ),
            ),
        ),
        ("trade_from_start", toml("2024-02-20", trade_from_start)),
    ];
    let mut cands: Vec<Candidate> = texts
        .iter()
        .map(|(label, text)| {
            let f = RunFile::parse(text).unwrap();
            Candidate {
                label: label.to_string(),
                cfg: f.to_run_config(None).unwrap(),
                strategy: f.build_strategy().unwrap(),
            }
        })
        .collect();
    let r = run_backtest_set(&db, &catalog, &mut cands).unwrap();
    assert!(
        r.candidates.iter().all(|c| c.error.is_none()),
        "{:?}",
        r.candidates
    );
    let ids: Vec<i64> = r.candidates.iter().map(|c| c.run_id.unwrap()).collect();
    // どの候補も同じ入金の流れ（最初の段階の積立の予定を続ける）
    for id in &ids {
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM deposits WHERE run_id = ?1", *id),
            7
        );
    }
    // 最初から売買する候補は、最初の判断時刻で切り替える（積立の買いはしない）
    let ev = events(&db, ids[3]);
    assert_eq!(ev[1].0, day("2024-01-08").ms());
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = 'accumulate'",
            ids[3]
        ),
        0
    );
    let table = report::risk::risk_table(db.conn(), &ids, &RiskOptions::default()).unwrap();
    assert!(table.contains("switch_0129_postpone"), "{table}");
}

#[test]
fn invalid_phase_settings_are_rejected() {
    let build = |extra: &str| -> Result<(), String> {
        let f = RunFile::parse(&toml("2024-02-20", extra)).map_err(|e| e.to_string())?;
        f.to_run_config(None).map_err(|e| e.to_string())?;
        f.build_strategy().map(|_| ()).map_err(|e| e.to_string())
    };
    assert!(build(&phase("stop", "")).is_ok());
    // 延期の仕方は省略できない（無期限を既定にしない）
    let e = build(&phase(
        "stop",
        "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\n",
    ))
    .unwrap_err();
    assert!(e.contains("mode"), "{e}");
    for (pp, want) in [
        (
            "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"indefinite\"\nuntil = \"2024-02-05\"\n",
            "until・recheck は使えません",
        ),
        (
            "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"until\"\n",
            "until が必要",
        ),
        (
            "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"until\"\nuntil = \"2024-01-20\"\n",
            "段階の開始日より後",
        ),
        (
            "[phases.postpone]\nmax_unrealized_loss = \"1.5\"\nmode = \"indefinite\"\n",
            "1 未満",
        ),
        (
            "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"forever\"\n",
            "until か indefinite",
        ),
    ] {
        let e = build(&phase("stop", pp)).unwrap_err();
        assert!(e.contains(want), "{pp}: {e}");
    }
    let e = build(&phase("later", "")).unwrap_err();
    assert!(e.contains("stop か continue"), "{e}");
    // 後の段階に積立は使えない
    let e = build(
        "[[phases]]\nfrom = \"2024-01-29\"\n[phases.strategy]\nname = \"accumulate\"\nperiod = \"weekly\"\nbudget_jpy = \"1\"\nasset = \"BTC\"\nlookback = 1\n",
    )
    .unwrap_err();
    assert!(e.contains("積立は最初の段階だけ"), "{e}");

    // 入金をやめる段階と一括購入の比較基準は組み合わせない
    let (db, catalog) = setup();
    let f = RunFile::parse(&toml("2024-02-20", &phase("stop", "")).replace(
        r#"benchmarks = ["dca:first_day", "cash"]"#,
        r#"benchmarks = ["lump:BTC"]"#,
    ))
    .unwrap();
    let cfg = f.to_run_config(None).unwrap();
    let mut s = f.build_strategy().unwrap();
    let e = run_backtest(&db, &catalog, s.as_mut(), &cfg).unwrap_err();
    assert!(e.to_string().contains("lump:BTC"), "{e}");
    // 入金を続ける段階なら使える
    let f = RunFile::parse(&toml("2024-02-20", &phase("continue", "")).replace(
        r#"benchmarks = ["dca:first_day", "cash"]"#,
        r#"benchmarks = ["lump:BTC"]"#,
    ))
    .unwrap();
    let cfg = f.to_run_config(None).unwrap();
    let mut s = f.build_strategy().unwrap();
    assert!(run_backtest(&db, &catalog, s.as_mut(), &cfg).is_ok());

    // パラメータ総当たりには使えない（grid に対応する戦略でも、段階の切替があれば拒否する）
    let momentum = toml("2024-02-20", "").replace(
        "name = \"accumulate\"\nperiod = \"weekly\"\nbudget_jpy = \"10000\"\nasset = \"BTC\"\nlookback = 3",
        "name = \"momentum_rotation\"\nlookback = 3\nswitch_threshold = \"0.01\"",
    );
    let grid = "\n[grid]\nlookback = [2, 3]\n[split]\ntrain_from = \"2024-01-01\"\ntrain_to = \"2024-02-01\"\n";
    let f = RunFile::parse(&format!("{momentum}{grid}")).unwrap();
    assert!(f.grid_spec().is_ok());
    let f = RunFile::parse(&format!("{momentum}{}{grid}", phase("stop", ""))).unwrap();
    let e = f.grid_spec().unwrap_err().to_string();
    assert!(e.contains("段階の切替"), "{e}");
}

#[test]
fn switch_happens_at_the_first_decision_after_a_time_between_ticks() {
    let (db, catalog) = setup();
    let text = toml("2024-02-20", &phase("stop", "")).replace(
        "from = \"2024-01-29\"\ndeposits",
        "from = \"2024-01-29T12:00:00+09:00\"\ndeposits",
    );
    let r = run(&db, &catalog, &text);
    let ev = events(&db, r.run_id);
    assert_eq!(ev[1].1, "switch");
    assert_eq!(ev[1].0, day("2024-01-30").ms());
}

#[test]
fn a_postpone_date_already_passed_at_the_first_check() {
    // 予定日（1/28 12:00）と延期先（1/28 18:00）の間に判断時刻がない。最初に条件を見るのは 1/29 0:00
    let base = |pp: &str| {
        toml("2024-02-20", &phase("stop", pp)).replace(
            "from = \"2024-01-29\"\ndeposits",
            "from = \"2024-01-28T12:00:00+09:00\"\ndeposits",
        )
    };
    let pp = "[phases.postpone]\nmax_unrealized_loss = \"0.1\"\nmode = \"until\"\nuntil = \"2024-01-28T18:00:00+09:00\"\n";
    // 延期先で条件を見直さない設定では、延期せずにその判断時刻で切り替える
    let (db, catalog) = setup();
    let r = run(&db, &catalog, &base(pp));
    let ev = events(&db, r.run_id);
    let kinds: Vec<&str> = ev.iter().map(|e| e.1.as_str()).collect();
    assert_eq!(kinds, vec!["start", "switch"]);
    assert_eq!(ev[1].0, day("2024-01-29").ms());
    // 延期先を見直す設定では、判断時刻の後になる最初の延期先（6 時間ずつ重ねて 1/29 6:00）まで延期する
    let (db, catalog) = setup();
    let r = run(&db, &catalog, &base(&format!("{pp}recheck = true\n")));
    let ev = events(&db, r.run_id);
    assert_eq!(ev[1].1, "postpone");
    assert_eq!(ev[1].0, day("2024-01-29").ms());
    assert_eq!(
        ev[1].3,
        Some(day("2024-01-29").ms() + 6 * 3_600_000),
        "{ev:?}"
    );
}

#[test]
fn later_phases_do_not_narrow_the_universe_before_the_switch() {
    // 後の段階（逆張り）は 30 本の足を使うが、切替の前の積立は 3 本で判断できる。
    // 1/8 の時点で足は 7 本しかないが、積立は買える
    let (db, catalog) = setup();
    let later = r#"
[[phases]]
from = "2024-02-15"
[phases.strategy]
name = "mean_reversion"
lookback = 30
entry_drop = "0.1"
max_hold_bars = 5
"#;
    let r = run(&db, &catalog, &toml("2024-02-20", later));
    let first_buy: Option<i64> = db
        .conn()
        .query_row(
            "SELECT MIN(ts) FROM decisions WHERE run_id = ?1 AND action = 'accumulate'",
            [r.run_id],
            |x| x.get(0),
        )
        .unwrap();
    assert!(
        first_buy.is_some_and(|t| t < day("2024-01-15").ms()),
        "{first_buy:?}"
    );
}

#[test]
fn realized_gains_use_the_rate_at_the_sale() {
    // 1/16（BTC の高値）に ETH へ乗り換えて売却益を出す。売却は 0.3 の期間、最終時点は 0.15
    let (db, catalog) = setup();
    let tax = "\n[tax]\nrate = \"0.2\"\n[[tax.periods]]\nfrom = \"2024-01-10\"\nrate = \"0.3\"\n[[tax.periods]]\nfrom = \"2024-02-10\"\nrate = \"0.15\"\n";
    let text = toml("2024-02-20", &format!("{}{tax}", phase("stop", ""))).replace(
        "from = \"2024-01-29\"\ndeposits",
        "from = \"2024-01-16\"\ndeposits",
    );
    let r = run(&db, &catalog, &text);
    let t = report::tax::estimate(db.conn(), r.run_id).unwrap().unwrap();
    assert_eq!(t.rate, dec("0.15"));
    assert!(t.realized_pnl_jpy > Decimal::ZERO, "{t:?}");
    assert_eq!(
        t.realized_by_rate,
        vec![(Some(day("2024-01-10")), dec("0.3"), t.realized_pnl_jpy)]
    );
    let at_sale = (t.realized_pnl_jpy * dec("0.3")).round_dp(0);
    assert_eq!(t.tax_on_realized_jpy(), at_sale);
    assert_ne!(at_sale, (t.realized_pnl_jpy * dec("0.15")).round_dp(0));
    // 実現損益が最初の税率の期間（0.2）だけにあり、最終時点の税率（0.3）と違えば、その税率も示す
    let (db, catalog) = setup();
    let tax = "\n[tax]\nrate = \"0.2\"\n[[tax.periods]]\nfrom = \"2024-02-01\"\nrate = \"0.3\"\n";
    let text = toml("2024-02-20", &format!("{}{tax}", phase("stop", ""))).replace(
        "from = \"2024-01-29\"\ndeposits",
        "from = \"2024-01-16\"\ndeposits",
    );
    let r = run(&db, &catalog, &text);
    let summary = report::summary(db.conn(), r.run_id).unwrap();
    assert!(
        summary.contains("最初の税率の期間: 税率 20.0%"),
        "{summary}"
    );
}

#[test]
fn risk_shows_no_loss_days_without_records() {
    let (db, catalog) = setup();
    let r = run(&db, &catalog, &toml("2024-02-20", &phase("stop", "")));
    let opts = RiskOptions {
        as_of: Some(day("2024-01-01")),
        ..RiskOptions::default()
    };
    let rows = report::risk::risk_rows(db.conn(), &[r.run_id], &opts).unwrap();
    assert_eq!(rows[0].loss_days, None);
    let rows = report::risk::risk_rows(db.conn(), &[r.run_id], &RiskOptions::default()).unwrap();
    assert!(rows[0].loss_days.is_some());
}

#[test]
fn deposit_stop_notice_tells_how_to_continue() {
    let n = crypto_analyzer::engine::deposit_stop_notice(1, "hold", day("2024-01-29"));
    assert!(n.contains("段階 2（hold）"), "{n}");
    assert!(n.contains("2024-01-29T00:00:00+09:00"), "{n}");
    assert!(n.contains("deposits = \"continue\""), "{n}");
}

#[test]
fn example_config_parses() {
    let text = std::fs::read_to_string("examples/run.phases.example.toml").unwrap();
    let file = RunFile::parse(&text).unwrap();
    file.to_run_config(None).unwrap();
    let s = file.build_strategy().unwrap();
    assert_eq!(s.name(), "phased");
    assert!(s.deposit_plan().is_some());
    let rule = s.next_switch().unwrap();
    assert_eq!(rule.from, day("2024-07-01"));
    assert!(rule.postpone.is_some());
}
