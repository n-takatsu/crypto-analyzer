//! 入金のある実行で、ビュー（`v_run_summary`・`v_daily_pnl`・`v_event_pnl_split`）と report の
//! イベント切り分けが入金を損益に数えないこと（#36）と、入金のない実行の値が変わらないことの確認。
//!
//! 金額はテスト用の架空の値。

use crypto_analyzer::report;
use crypto_analyzer::storage::Db;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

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

fn summary(db: &Db) -> (Option<f64>, Option<f64>, f64, f64) {
    db.conn()
        .query_row(
            "SELECT total_return, max_drawdown, final_deposited_jpy, pnl_jpy FROM v_run_summary WHERE run_id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
}

fn daily(db: &Db) -> Vec<(f64, f64)> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT total_pnl_jpy, deposit_jpy FROM v_daily_pnl WHERE run_id = 1 ORDER BY jst_date",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect()
}

fn close(a: f64, b: Decimal, what: &str) {
    let b = b.to_f64().unwrap();
    assert!((a - b).abs() < 1e-9, "{what}: ビュー {a} / report {b}");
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
        vec![(10000.0, 0.0), (-11000.0, 50000.0), (11000.0, 0.0)]
    );

    // 損益率は report と同じ時間加重。1.1 × 0.9 × (160000 / 149000) − 1
    let m = report::metrics(db.conn(), 1).unwrap();
    let (ret, dd, dep, pnl) = summary(&db);
    close(ret.unwrap(), m.total_return.unwrap(), "損益率");
    let expected = 1.1 * 0.9 * (160000.0 / 149000.0) - 1.0;
    assert!((ret.unwrap() - expected).abs() < 1e-12, "{ret:?}");
    // 最大ドローダウン: 入金直前の 9.9 万円（指数 0.99）は高値 1.1 から 10% の下落。入金で隠れない
    assert!((dd.unwrap() - 0.1).abs() < 1e-12, "{dd:?}");
    close(dd.unwrap(), m.max_drawdown, "最大ドローダウン");
    assert_eq!((dep, pnl), (150000.0, 10000.0));

    // イベントの切り分け: ビューと report のどちらも、イベントの日は −11000、それ以外は 21000
    let mut stmt = db
        .conn()
        .prepare("SELECT bucket, pnl_jpy FROM v_event_pnl_split WHERE run_id = 1 ORDER BY bucket")
        .unwrap();
    let split: Vec<(String, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert_eq!(
        split,
        vec![
            ("event_days".into(), -11000.0),
            ("other_days".into(), 21000.0)
        ]
    );
    let s = report::events::event_split(db.conn(), 1).unwrap().unwrap();
    assert_eq!(
        (s.event_days.pnl_jpy, s.other_days.pnl_jpy),
        (Decimal::from(-11000), Decimal::from(21000))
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
        assert_eq!(ret, Some(105000.0 / 100000.0 - 1.0), "{dep}");
        assert_eq!(dd, Some((120000.0 - 90000.0) / 120000.0), "{dep}");
        assert_eq!((fdep, pnl), (100000.0, 5000.0), "{dep}");
        assert_eq!(
            daily(&db),
            vec![
                (-2000.0, 0.0),
                (22000.0, 0.0),
                (-30000.0, 0.0),
                (15000.0, 0.0)
            ],
            "{dep}"
        );
        let m = report::metrics(db.conn(), 1).unwrap();
        close(ret.unwrap(), m.total_return.unwrap(), "損益率");
    }
}
