//! 閲覧ツール（Datasette、#16）の画面のクエリ（viewer/queries/*.sql）の確認。
//!
//! - すべてのクエリが、今のスキーマで通る（テーブル・列・ビューの名前が合っている）。
//! - 板の画面（14_book.sql）が、`book-stats`（report::book::book_stats）と同じ値を出す。

use std::path::PathBuf;

use crypto_analyzer::report;
use crypto_analyzer::storage::Db;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

fn queries() -> Vec<(PathBuf, String)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("viewer/queries");
    let mut v: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "sql"))
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            (p, text)
        })
        .collect();
    v.sort();
    v
}

/// クエリの本文（`-- title:`・`-- description:` の行を除く）。
fn body(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with("-- title:") && !l.starts_with("-- description:"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_query_compiles_against_the_current_schema() {
    let db = Db::open_in_memory().unwrap();
    let qs = queries();
    assert!(qs.len() >= 10, "クエリが見つかりません");
    for (path, text) in qs {
        assert!(
            text.lines().any(|l| l.starts_with("-- title:")),
            "{} に -- title: がありません",
            path.display()
        );
        db.conn()
            .prepare(&body(&text))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
}

fn exec(db: &Db, sql: &str) {
    db.conn().execute_batch(sql).unwrap();
}

#[test]
fn book_query_matches_book_stats() {
    let db = Db::open_in_memory().unwrap();
    exec(
        &db,
        "INSERT INTO exchanges (exchange, name) VALUES ('ex', 'テスト');
         INSERT INTO assets (asset, name) VALUES ('BTC', 'Bitcoin');
         INSERT INTO instruments (exchange, pair, base) VALUES ('ex', 'btc_jpy', 'BTC');
         INSERT INTO runs (run_id, mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at)
           VALUES (1, 'paper', 'ex', 's', '{}', '{}', '100000', '1hour', 0);
         INSERT INTO orders (order_id, run_id, ts, exchange, pair, side, order_type, status)
           VALUES (1, 1, 0, 'ex', 'btc_jpy', 'buy', 'market', 'filled');",
    );
    // 板 3 件: 1 段で足りる板、2 段にまたがる板、厚みが足りない板。約定に結び付かない板は数えない
    let books = [
        (
            1,
            1000,
            r#"[["9990000","0.01"],["9980000","0.02"]]"#,
            r#"[["10000000","0.01"],["10010000","0.02"]]"#,
            true,
        ),
        (
            2,
            2000,
            r#"[["9990000","0.001"],["9970000","0.05"]]"#,
            r#"[["10000000","0.001"],["10020000","0.05"]]"#,
            true,
        ),
        (
            3,
            3000,
            r#"[["9990000","0.0001"]]"#,
            r#"[["10000000","0.0001"]]"#,
            true,
        ),
        (4, 4000, r#"[["1","1"]]"#, r#"[["2","1"]]"#, false),
    ];
    for (id, ts, bids, asks, filled) in books {
        db.conn()
            .execute(
                "INSERT INTO book_snapshots (snapshot_id, exchange, pair, ts, bids_json, asks_json)
                 VALUES (?1, 'ex', 'btc_jpy', ?2, ?3, ?4)",
                rusqlite::params![id, ts, bids, asks],
            )
            .unwrap();
        if filled {
            db.conn()
                .execute(
                    "INSERT INTO fills (order_id, run_id, ts, exchange, pair, side, price, qty, fee_jpy, fee_rate, liquidity, book_snapshot_id)
                     VALUES (1, 1, ?1, 'ex', 'btc_jpy', 'buy', '1', '1', '0', '0', 'taker', ?2)",
                    rusqlite::params![ts, id],
                )
                .unwrap();
        }
    }
    let notional = Decimal::from(50_000);
    let st = report::book::book_stats(db.conn(), "ex", "btc_jpy", notional).unwrap();
    assert_eq!(st.snapshots, 3);

    let text = queries()
        .into_iter()
        .find(|(p, _)| p.ends_with("14_book.sql"))
        .unwrap()
        .1;
    let sql = format!(
        "SELECT COUNT(*), AVG(half_spread), MAX(half_spread),
                COUNT(buy_slippage), AVG(buy_slippage), MAX(buy_slippage),
                COUNT(sell_slippage), AVG(sell_slippage), MAX(sell_slippage)
         FROM ({})",
        body(&text)
    );
    let mut stmt = db.conn().prepare(&sql).unwrap();
    let row: [Option<f64>; 9] = stmt
        .query_row(
            rusqlite::named_params! {":exchange": "ex", ":pair": "btc_jpy", ":notional": 50000},
            |r| {
                Ok([
                    r.get::<_, i64>(0).ok().map(|v| v as f64),
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, i64>(3).ok().map(|v| v as f64),
                    r.get(4)?,
                    r.get(5)?,
                    r.get::<_, i64>(6).ok().map(|v| v as f64),
                    r.get(7)?,
                    r.get(8)?,
                ])
            },
        )
        .unwrap();
    let close = |a: Option<f64>, b: Decimal, what: &str| {
        let (a, b) = (a.unwrap(), b.to_f64().unwrap());
        assert!((a - b).abs() < 1e-9, "{what}: クエリ {a} / book-stats {b}");
    };
    let hs = st.half_spread.unwrap();
    let buy = st.buy_slippage.unwrap();
    let sell = st.sell_slippage.unwrap();
    close(row[0], Decimal::from(st.snapshots), "板の数");
    close(row[1], hs.mean, "半スプレッド（平均）");
    close(row[2], hs.max, "半スプレッド（最大）");
    close(row[3], Decimal::from(buy.count), "買いの滑りを出せた板の数");
    close(row[4], buy.mean, "買いの滑り（平均）");
    close(row[5], buy.max, "買いの滑り（最大）");
    close(
        row[6],
        Decimal::from(sell.count),
        "売りの滑りを出せた板の数",
    );
    close(row[7], sell.mean, "売りの滑り（平均）");
    close(row[8], sell.max, "売りの滑り（最大）");
    // 厚みの足りない板は、滑りを出さずに数える
    assert_eq!((st.insufficient_buy, st.insufficient_sell), (1, 1));
    assert!(buy.max > Decimal::ZERO, "2 段にまたがる板で滑りが出る");
}

fn query_text(name: &str) -> String {
    body(
        &queries()
            .into_iter()
            .find(|(p, _)| p.ends_with(name))
            .unwrap()
            .1,
    )
}

fn base_run(db: &Db) {
    exec(
        db,
        "INSERT INTO exchanges (exchange, name) VALUES ('ex', 'テスト');
         INSERT INTO assets (asset, name) VALUES ('BTC', 'Bitcoin');
         INSERT INTO instruments (exchange, pair, base) VALUES ('ex', 'btc_jpy', 'BTC');
         INSERT INTO runs (run_id, mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at)
           VALUES (1, 'backtest', 'ex', 's', '{}', '{}', '100000', '1day', 0);",
    );
}

/// クエリが REAL で返す円の金額を、比べるために Decimal にする（円未満 6 桁で丸める）。
fn jpy(v: f64) -> Decimal {
    Decimal::from_f64(v).unwrap().round_dp(6).normalize()
}

/// 日次損益と一覧の損益は、入金を除く（入金のあった日に入金額を利益として出さない）。
#[test]
fn daily_pnl_and_run_list_exclude_deposits() {
    let db = Db::open_in_memory().unwrap();
    base_run(&db);
    // JST の 1 日目: 元手 10 万円で評価額 10.2 万円。2 日目: 5 万円を入金し、評価額 15.1 万円（運用で −1 千円）
    let day = 86_400_000_i64;
    for (ts, total, dep) in [(0, "102000", "100000"), (day, "151000", "150000")] {
        db.conn()
            .execute(
                "INSERT INTO equity_snapshots (run_id, ts, jpy_balance, holdings_json, hot_jpy, cold_btc, total_jpy, max_weight, deposited_jpy)
                 VALUES (1, ?1, '0', '{}', ?2, '0', ?2, '1', ?3)",
                rusqlite::params![ts, total, dep],
            )
            .unwrap();
    }
    exec(
        &db,
        "INSERT INTO deposits (run_id, ts, amount_jpy, periods, deposited_after) VALUES (1, 86400000, '50000', 1, '150000');",
    );
    let mut stmt = db.conn().prepare(&query_text("05_daily_pnl.sql")).unwrap();
    let pnl: Vec<Decimal> = stmt
        .query_map(rusqlite::named_params! {":run_id": 1}, |r| {
            r.get::<_, f64>("total_pnl_jpy")
        })
        .unwrap()
        .map(|x| jpy(x.unwrap()))
        .collect();
    assert_eq!(pnl, vec![Decimal::from(2000), Decimal::from(-1000)]);

    let (dep, pnl, ret): (f64, f64, Option<f64>) = db
        .conn()
        .query_row(&query_text("01_runs.sql"), [], |r| {
            Ok((
                r.get("deposited_jpy")?,
                r.get("pnl_jpy")?,
                r.get("total_return")?,
            ))
        })
        .unwrap();
    assert_eq!(
        (jpy(dep), jpy(pnl)),
        (Decimal::from(150_000), Decimal::from(1000))
    );
    assert_eq!(ret, None, "入金のある実行の損益率は出さない");
}

/// 売りの数量がちょうど足りる板は、浮動小数の誤差で「足りない」としない。
#[test]
fn book_query_tolerates_rounding_in_sell_quantity() {
    let db = Db::open_in_memory().unwrap();
    base_run(&db);
    exec(
        &db,
        r#"INSERT INTO orders (order_id, run_id, ts, exchange, pair, side, order_type, status)
             VALUES (1, 1, 0, 'ex', 'btc_jpy', 'sell', 'market', 'filled');
           INSERT INTO book_snapshots (snapshot_id, exchange, pair, ts, bids_json, asks_json)
             VALUES (1, 'ex', 'btc_jpy', 0, '[["10000","0.1"],["9000","0.7"]]', '[["15000","1"]]');
           INSERT INTO fills (order_id, run_id, ts, exchange, pair, side, price, qty, fee_jpy, fee_rate, liquidity, book_snapshot_id)
             VALUES (1, 1, 0, 'ex', 'btc_jpy', 'sell', '1', '1', '0', '0', 'taker', 1);"#,
    );
    let st = report::book::book_stats(db.conn(), "ex", "btc_jpy", Decimal::from(10_000)).unwrap();
    let expected = st.sell_slippage.unwrap().mean.to_f64().unwrap();
    let got: Option<f64> = db
        .conn()
        .query_row(
            &query_text("14_book.sql"),
            rusqlite::named_params! {":exchange": "ex", ":pair": "btc_jpy", ":notional": 10000},
            |r| r.get("sell_slippage"),
        )
        .unwrap();
    let got = got.expect("数量が足りる板の滑りを出す");
    assert!((got - expected).abs() < 1e-9, "{got} / {expected}");
}

/// 売りの数量が実際に足りない板は、誤差の許す幅に入るほど小さい不足でも、book-stats と同じく滑りを出さない。
#[test]
fn book_query_rejects_slightly_insufficient_sell_quantity() {
    // (notional, 買い板, 売り板)。いずれも数量が目標にわずかに足りない
    let cases = [
        // 目標 0.8 に対し合計 0.7999999995（相対 6e-10 の不足）
        (
            10_000,
            r#"[["10000","0.1"],["9000","0.6999999995"]]"#,
            r#"[["15000","1"]]"#,
        ),
        // 目標 100000 に対し 99999.99999999（相対 1e-13 の不足）
        (125_000, r#"[["1","99999.99999999"]]"#, r#"[["1.5","1"]]"#),
    ];
    for (notional, bids, asks) in cases {
        let db = Db::open_in_memory().unwrap();
        base_run(&db);
        exec(
            &db,
            "INSERT INTO orders (order_id, run_id, ts, exchange, pair, side, order_type, status)
               VALUES (1, 1, 0, 'ex', 'btc_jpy', 'sell', 'market', 'filled');",
        );
        db.conn()
            .execute(
                "INSERT INTO book_snapshots (snapshot_id, exchange, pair, ts, bids_json, asks_json)
                 VALUES (1, 'ex', 'btc_jpy', 0, ?1, ?2)",
                rusqlite::params![bids, asks],
            )
            .unwrap();
        exec(
            &db,
            "INSERT INTO fills (order_id, run_id, ts, exchange, pair, side, price, qty, fee_jpy, fee_rate, liquidity, book_snapshot_id)
               VALUES (1, 1, 0, 'ex', 'btc_jpy', 'sell', '1', '1', '0', '0', 'taker', 1);",
        );
        let st =
            report::book::book_stats(db.conn(), "ex", "btc_jpy", Decimal::from(notional)).unwrap();
        assert_eq!(st.insufficient_sell, 1, "{bids}");
        let got: Option<f64> = db
            .conn()
            .query_row(
                &query_text("14_book.sql"),
                rusqlite::named_params! {":exchange": "ex", ":pair": "btc_jpy", ":notional": notional},
                |r| r.get("sell_slippage"),
            )
            .unwrap();
        assert_eq!(got, None, "売りの数量が足りない板の滑りは空: {bids}");
    }
}
