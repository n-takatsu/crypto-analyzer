//! 閲覧ツール（Datasette、#16）の画面のクエリ（viewer/queries/*.sql）の確認。
//!
//! - すべてのクエリが、今のスキーマで通る（テーブル・列・ビューの名前が合っている）。
//! - 板の画面（14_book.sql）が、`book-stats`（report::book::book_stats）と同じ値を出す。

use std::path::PathBuf;

use crypto_analyzer::report;
use crypto_analyzer::storage::Db;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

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
