//! 入金のある実行で、ビュー（`v_run_summary`・`v_daily_pnl`・`v_event_pnl_split`）と report の
//! イベント切り分けが入金を損益に数えないこと（#36）と、入金のない実行の値が変わらないことの確認。
//!
//! 金額はテスト用の架空の値。

use crypto_analyzer::report;
use crypto_analyzer::storage::Db;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

const DAY: i64 = 86_400_000;

fn exec(db: &Db, sql: &str) {
    db.conn().execute_batch(sql).unwrap();
}

/// 実行 1 つと、(評価額, 入金の累計, 入金直前の評価額) の日ごとのスナップショット（JST の 9 時）を入れる。
fn run_with(db: &Db, initial: &str, snaps: &[(&str, &str, Option<&str>)]) {
    exec(
        db,
        "INSERT INTO exchanges (exchange, name) VALUES ('ex', 'テスト');",
    );
    db.conn()
        .execute(
            "INSERT INTO runs (run_id, mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at)
             VALUES (1, 'backtest', 'ex', 's', '{}', '{}', ?1, '1day', 0)",
            [initial],
        )
        .unwrap();
    for (i, (total, dep, pre)) in snaps.iter().enumerate() {
        db.conn()
            .execute(
                "INSERT INTO equity_snapshots (run_id, ts, jpy_balance, holdings_json, hot_jpy, cold_btc, total_jpy, max_weight, deposited_jpy, pre_deposit_jpy)
                 VALUES (1, ?1, '0', '{}', ?2, '0', ?2, '1', ?3, ?4)",
                rusqlite::params![i as i64 * DAY, total, dep, pre],
            )
            .unwrap();
    }
}

/// ビューが REAL で返す円の金額を、比べるために Decimal にする（円未満 6 桁で丸める）。
fn jpy(v: f64) -> Decimal {
    Decimal::from_f64(v).unwrap().round_dp(6).normalize()
}

/// 整数の円の金額。
fn yen(v: i64) -> Decimal {
    Decimal::from(v)
}

/// 損益率・最大ドローダウン（比率。金額ではないので f64 のまま近似で比べる）と、
/// 最後の時点の入金の累計・損益（金額）。
fn summary(db: &Db) -> (Option<f64>, Option<f64>, Decimal, Decimal) {
    let (ret, dd, dep, pnl): (Option<f64>, Option<f64>, f64, f64) = db
        .conn()
        .query_row(
            "SELECT total_return, max_drawdown, final_deposited_jpy, pnl_jpy FROM v_run_summary WHERE run_id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    (ret, dd, jpy(dep), jpy(pnl))
}

/// 日ごとの（損益, 入金）。
fn daily(db: &Db) -> Vec<(Decimal, Decimal)> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT total_pnl_jpy, deposit_jpy FROM v_daily_pnl WHERE run_id = 1 ORDER BY jst_date",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?)))
        .unwrap()
        .map(|x| {
            let (p, d) = x.unwrap();
            (jpy(p), jpy(d))
        })
        .collect()
}

/// 比率の近似の比較（ビューは REAL で計算する）。期待値は Decimal で求めて渡す。
fn close(a: f64, b: Decimal, what: &str) {
    let b = b.to_f64().unwrap();
    assert!((a - b).abs() < 1e-12, "{what}: ビュー {a} / 期待 {b}");
}

/// 元手 10 万円。1 日目に 11 万円。2 日目は値下がりで 9.9 万円になった直後に 5 万円を入金し 14.9 万円。
/// 3 日目に 16 万円。
#[test]
fn views_exclude_deposits_like_report() {
    let db = Db::open_in_memory().unwrap();
    run_with(
        &db,
        "100000",
        &[
            ("110000", "100000", None),
            ("149000", "150000", Some("99000")),
            ("160000", "150000", None),
        ],
    );
    // 2 日目（JST）だけにかかる市場イベント
    db.conn()
        .execute(
            "INSERT INTO run_market_events (run_id, market_event_id, ts, schedule_type, category, title, window_from, window_to)
             VALUES (1, 1, ?1, 'scheduled', 'macro', 'テスト', ?1, ?2)",
            [DAY, DAY + 3_600_000],
        )
        .unwrap();

    // 日次損益: 入金の日は 149000 − 110000 − 50000 = −11000（入金を利益にしない）
    assert_eq!(
        daily(&db),
        vec![
            (yen(10000), yen(0)),
            (yen(-11000), yen(50000)),
            (yen(11000), yen(0))
        ]
    );

    // 損益率は report と同じ時間加重。1.1 × 0.9 × (160000 / 149000) − 1
    let m = report::metrics(db.conn(), 1).unwrap();
    let (ret, dd, dep, pnl) = summary(&db);
    close(ret.unwrap(), m.total_return.unwrap(), "損益率（report）");
    let expected =
        Decimal::new(11, 1) * Decimal::new(9, 1) * yen(160000) / yen(149000) - Decimal::ONE;
    close(ret.unwrap(), expected, "損益率");
    // 最大ドローダウン: 入金直前の 9.9 万円（指数 0.99）は高値 1.1 から 10% の下落。入金で隠れない
    close(dd.unwrap(), Decimal::new(1, 1), "最大ドローダウン");
    close(dd.unwrap(), m.max_drawdown, "最大ドローダウン（report）");
    assert_eq!((dep, pnl), (yen(150000), yen(10000)));

    // イベントの切り分け: ビューと report のどちらも、イベントの日は −11000、それ以外は 21000
    let mut stmt = db
        .conn()
        .prepare("SELECT bucket, pnl_jpy FROM v_event_pnl_split WHERE run_id = 1 ORDER BY bucket")
        .unwrap();
    let split: Vec<(String, Decimal)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
        .unwrap()
        .map(|x| {
            let (bucket, pnl) = x.unwrap();
            (bucket, jpy(pnl))
        })
        .collect();
    assert_eq!(
        split,
        vec![
            ("event_days".into(), yen(-11000)),
            ("other_days".into(), yen(21000))
        ]
    );
    let s = report::events::event_split(db.conn(), 1).unwrap().unwrap();
    assert_eq!(
        (s.event_days.pnl_jpy, s.other_days.pnl_jpy),
        (yen(-11000), yen(21000))
    );
}

/// 入金直前の評価額がない入金（記録の前の版など）は、区間を分けずに「評価額 ÷（前の評価額 ＋ 入金）」とする。
#[test]
fn deposit_without_pre_deposit_value_matches_report() {
    let db = Db::open_in_memory().unwrap();
    run_with(
        &db,
        "100000",
        &[
            ("110000", "100000", None),
            ("149000", "150000", None),
            ("160000", "150000", None),
        ],
    );
    let m = report::metrics(db.conn(), 1).unwrap();
    let (ret, dd, _, _) = summary(&db);
    close(ret.unwrap(), m.total_return.unwrap(), "損益率");
    let expected = 1.1 * (149000.0 / 160000.0) * (160000.0 / 149000.0) - 1.0;
    assert!((ret.unwrap() - expected).abs() < 1e-12, "{ret:?}");
    // 指数 1.1 → 1.0244 → 1.1 なので、下落は 149000 / 160000 の分
    assert!(
        (dd.unwrap() - (1.0 - 149000.0 / 160000.0)).abs() < 1e-12,
        "{dd:?}"
    );
}

/// 入金のない実行の値は、作り直す前のビューの式（最終評価額 ÷ 元手 − 1、評価額の最大ドローダウン）と同じ。
/// 入金の累計の列が既定値（'0'）のままの行は、元手だけとして扱う。
#[test]
fn runs_without_deposits_keep_their_values() {
    for dep in ["100000", "0"] {
        let db = Db::open_in_memory().unwrap();
        run_with(
            &db,
            "100000",
            &[
                ("98000", dep, None),
                ("120000", dep, None),
                ("90000", dep, None),
                ("105000", dep, None),
            ],
        );
        let (ret, dd, fdep, pnl) = summary(&db);
        // 作り直す前の式を REAL で計算した値と、ビットまで同じ
        assert_eq!(ret, Some(105000.0 / 100000.0 - 1.0), "{dep}");
        assert_eq!(dd, Some((120000.0 - 90000.0) / 120000.0), "{dep}");
        assert_eq!((fdep, pnl), (yen(100000), yen(5000)), "{dep}");
        assert_eq!(
            daily(&db),
            vec![
                (yen(-2000), yen(0)),
                (yen(22000), yen(0)),
                (yen(-30000), yen(0)),
                (yen(15000), yen(0))
            ],
            "{dep}"
        );
        let m = report::metrics(db.conn(), 1).unwrap();
        close(ret.unwrap(), m.total_return.unwrap(), "損益率");
    }
}

/// 元手 0 で始め、最初の記録で入金する実行（積立など）。入金直前の評価額は 0 なので、元手の時点
/// （指数 1）を高値にせず、最初の買いのコストによる下落を最大ドローダウンに含めない。
#[test]
fn first_deposit_from_zero_initial_is_not_a_peak() {
    let db = Db::open_in_memory().unwrap();
    run_with(
        &db,
        "0",
        &[("9900", "10000", Some("0")), ("9900", "10000", None)],
    );
    let (ret, dd, dep, pnl) = summary(&db);
    close(dd.unwrap(), Decimal::ZERO, "最大ドローダウン");
    close(ret.unwrap(), Decimal::new(-1, 2), "損益率");
    assert_eq!((dep, pnl), (yen(10000), yen(-100)));
    // report は元手（指数 1）を起点にするので、最初の買いのコストの 1% を含む
    let m = report::metrics(db.conn(), 1).unwrap();
    close(ret.unwrap(), m.total_return.unwrap(), "損益率（report）");
    assert_eq!(m.max_drawdown, Decimal::new(1, 2));
}
