//! 登録済みの条件を、条件ファイル（`catalog import` で取り込める TOML）に書き出す（#56）。
//!
//! 画面で登録した条件を、git などで履歴を残せるようにする。書き出した文書を取り込み直すと、
//! 同じ行になる（識別キーが同じ行を更新する）。公開 API で確かめた記録（`fee_checks`）と、
//! 確かめられていない期間（`fee_unverified_periods`）は条件ファイルの項目にないので書き出さない。

use chrono::{FixedOffset, SecondsFormat, TimeZone};
use rusqlite::Connection;
use toml::{Table, Value};

use crate::Result;
use crate::domain::Timestamp;

/// 時刻を、取り込みで読める形（JST の RFC 3339。ミリ秒は 0 でなければ付ける）にする。
pub fn ts_text(ms: i64) -> String {
    let jst = FixedOffset::east_opt(9 * 3600).expect("JST");
    match jst.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::AutoSi, false),
        None => Timestamp(ms).to_jst_string(),
    }
}

fn put(t: &mut Table, key: &str, v: Option<Value>) {
    if let Some(v) = v {
        t.insert(key.into(), v);
    }
}

fn s(v: String) -> Option<Value> {
    Some(Value::String(v))
}

fn os(v: Option<String>) -> Option<Value> {
    v.map(Value::String)
}

fn ots(v: Option<i64>) -> Option<Value> {
    v.map(|t| Value::String(ts_text(t)))
}

/// `sql` の結果の行ごとに、`row` で表を作る。
fn rows(
    conn: &Connection,
    sql: &str,
    row: impl Fn(&rusqlite::Row) -> rusqlite::Result<Table>,
) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let out = stmt
        .query_map([], |r| row(r).map(Value::Table))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(out)
}

/// 登録済みの条件を、条件ファイルの文書にする。`now` は先頭の注釈に書く時刻。
pub fn export_toml(conn: &Connection, now: Timestamp) -> Result<String> {
    // 書き出す間に変わらないよう、1 つの読み取りのトランザクションで読む
    let tx = conn.unchecked_transaction()?;
    let mut doc = Table::new();
    let mut section = |name: &str, v: Vec<Value>| {
        if !v.is_empty() {
            doc.insert(name.into(), Value::Array(v));
        }
    };
    section(
        "exchanges",
        rows(
            &tx,
            "SELECT exchange, name, note FROM exchanges ORDER BY exchange",
            |r| {
                let mut t = Table::new();
                put(&mut t, "exchange", s(r.get(0)?));
                put(&mut t, "name", s(r.get(1)?));
                put(&mut t, "note", os(r.get(2)?));
                Ok(t)
            },
        )?,
    );
    section(
        "assets",
        rows(
            &tx,
            "SELECT asset, name, note FROM assets ORDER BY asset",
            |r| {
                let mut t = Table::new();
                put(&mut t, "asset", s(r.get(0)?));
                put(&mut t, "name", os(r.get(1)?));
                put(&mut t, "note", os(r.get(2)?));
                Ok(t)
            },
        )?,
    );
    section(
        "instruments",
        rows(
            &tx,
            "SELECT exchange, pair, base, min_order_qty, qty_step, price_step, note FROM instruments
             ORDER BY exchange, pair",
            |r| {
                let mut t = Table::new();
                put(&mut t, "exchange", s(r.get(0)?));
                put(&mut t, "pair", s(r.get(1)?));
                put(&mut t, "base", s(r.get(2)?));
                put(&mut t, "min_order_qty", os(r.get(3)?));
                put(&mut t, "qty_step", os(r.get(4)?));
                put(&mut t, "price_step", os(r.get(5)?));
                put(&mut t, "note", os(r.get(6)?));
                Ok(t)
            },
        )?,
    );
    section(
        "fee_schedules",
        rows(
            &tx,
            "SELECT exchange, pair, effective_from, effective_to, maker_rate, taker_rate, fee_currency,
                    source_url, note
             FROM fee_schedules ORDER BY exchange, pair IS NOT NULL, pair, effective_from, fee_schedule_id",
            |r| {
                let mut t = Table::new();
                put(&mut t, "exchange", s(r.get(0)?));
                put(&mut t, "pair", os(r.get(1)?));
                put(&mut t, "effective_from", ots(Some(r.get(2)?)));
                put(&mut t, "effective_to", ots(r.get(3)?));
                put(&mut t, "maker_rate", s(r.get(4)?));
                put(&mut t, "taker_rate", s(r.get(5)?));
                put(&mut t, "fee_currency", s(r.get(6)?));
                put(&mut t, "source_url", os(r.get(7)?));
                put(&mut t, "note", os(r.get(8)?));
                Ok(t)
            },
        )?,
    );
    section(
        "withdrawal_fees",
        rows(
            &tx,
            "SELECT exchange, asset, effective_from, effective_to, fee_qty, source_url, note
             FROM withdrawal_fees ORDER BY exchange, asset, effective_from",
            |r| {
                let mut t = Table::new();
                put(&mut t, "exchange", s(r.get(0)?));
                put(&mut t, "asset", s(r.get(1)?));
                put(&mut t, "effective_from", ots(Some(r.get(2)?)));
                put(&mut t, "effective_to", ots(r.get(3)?));
                put(&mut t, "fee_qty", s(r.get(4)?));
                put(&mut t, "source_url", os(r.get(5)?));
                put(&mut t, "note", os(r.get(6)?));
                Ok(t)
            },
        )?,
    );
    section(
        "instrument_events",
        rows(
            &tx,
            "SELECT exchange, pair, ts, kind, effective_at, price, source_url, note
             FROM instrument_events ORDER BY exchange, pair, ts, kind",
            |r| {
                let mut t = Table::new();
                put(&mut t, "exchange", s(r.get(0)?));
                put(&mut t, "pair", s(r.get(1)?));
                put(&mut t, "ts", ots(Some(r.get(2)?)));
                put(&mut t, "kind", s(r.get(3)?));
                put(&mut t, "effective_at", ots(r.get(4)?));
                put(&mut t, "price", os(r.get(5)?));
                put(&mut t, "source_url", os(r.get(6)?));
                put(&mut t, "note", os(r.get(7)?));
                Ok(t)
            },
        )?,
    );
    section(
        "yield_programs",
        rows(
            &tx,
            "SELECT exchange, asset, kind, name, effective_from, effective_to, annual_rate, lock_days,
                    unbonding_days, early_exit, early_exit_fee_rate, payout_interval_days, min_qty,
                    protected_on_default, source_url, note
             FROM yield_programs ORDER BY exchange, asset, kind, name, effective_from",
            |r| {
                let mut t = Table::new();
                put(&mut t, "exchange", s(r.get(0)?));
                put(&mut t, "asset", s(r.get(1)?));
                put(&mut t, "kind", s(r.get(2)?));
                put(&mut t, "name", os(r.get(3)?));
                put(&mut t, "effective_from", ots(Some(r.get(4)?)));
                put(&mut t, "effective_to", ots(r.get(5)?));
                put(&mut t, "annual_rate", s(r.get(6)?));
                put(&mut t, "lock_days", Some(Value::Integer(r.get(7)?)));
                put(&mut t, "unbonding_days", Some(Value::Integer(r.get(8)?)));
                put(&mut t, "early_exit", s(r.get(9)?));
                put(&mut t, "early_exit_fee_rate", os(r.get(10)?));
                put(&mut t, "payout_interval_days", Some(Value::Integer(r.get(11)?)));
                put(&mut t, "min_qty", os(r.get(12)?));
                put(
                    &mut t,
                    "protected_on_default",
                    Some(Value::Boolean(r.get::<_, i64>(13)? != 0)),
                );
                put(&mut t, "source_url", os(r.get(14)?));
                put(&mut t, "note", os(r.get(15)?));
                Ok(t)
            },
        )?,
    );
    let mut watchlists = rows(
        &tx,
        "SELECT name, note, watchlist_id FROM watchlists ORDER BY name",
        |r| {
            let mut t = Table::new();
            put(&mut t, "name", s(r.get(0)?));
            put(&mut t, "note", os(r.get(1)?));
            put(&mut t, "_id", Some(Value::Integer(r.get(2)?)));
            Ok(t)
        },
    )?;
    for w in &mut watchlists {
        let t = w.as_table_mut().expect("table");
        let id = t.remove("_id").and_then(|v| v.as_integer()).unwrap_or(0);
        let mut stmt = tx.prepare(
            "SELECT asset, added_at, removed_at, reason FROM watchlist_members
             WHERE watchlist_id = ?1 ORDER BY asset, added_at",
        )?;
        let members = stmt
            .query_map([id], |r| {
                let mut m = Table::new();
                put(&mut m, "asset", s(r.get(0)?));
                put(&mut m, "added_at", ots(Some(r.get(1)?)));
                put(&mut m, "removed_at", ots(r.get(2)?));
                put(&mut m, "reason", os(r.get(3)?));
                Ok(Value::Table(m))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !members.is_empty() {
            t.insert("members".into(), Value::Array(members));
        }
    }
    section("watchlists", watchlists);
    section(
        "market_events",
        rows(
            &tx,
            "SELECT ts, schedule_type, category, title, region, known_at, window_from, window_to,
                    source_url, note
             FROM market_events ORDER BY ts, category, title",
            |r| {
                let mut t = Table::new();
                put(&mut t, "ts", ots(Some(r.get(0)?)));
                put(&mut t, "schedule_type", s(r.get(1)?));
                put(&mut t, "category", s(r.get(2)?));
                put(&mut t, "title", s(r.get(3)?));
                put(&mut t, "region", os(r.get(4)?));
                put(&mut t, "known_at", ots(r.get(5)?));
                put(&mut t, "window_from", ots(Some(r.get(6)?)));
                put(&mut t, "window_to", ots(Some(r.get(7)?)));
                put(&mut t, "source_url", os(r.get(8)?));
                put(&mut t, "note", os(r.get(9)?));
                Ok(t)
            },
        )?,
    );
    // 改定日が分からない期間（バックテストを止める期間）は条件ファイルに入らないので、注釈で知らせる
    // （このファイルだけで作り直したデータベースでは、止める仕組みが働かないため）
    let catalog = super::Catalog::load(&tx)?;
    let blocking: Vec<String> = catalog
        .unverified_fee_periods(None, None, Timestamp(i64::MIN), Timestamp(i64::MAX))
        .into_iter()
        .filter(|u| u.blocks())
        .map(|u| format!("#   {} {}: {}\n", u.exchange, u.pair, u.describe()))
        .collect();
    drop(tx);
    let body = toml::to_string(&doc)
        .map_err(|e| crate::Error::Invalid(format!("条件ファイルを作れません: {e}")))?;
    let warning = if blocking.is_empty() {
        String::new()
    } else {
        format!(
            "#\n# 注意: 次の期間は、データベースではバックテストを止める期間です。このファイルには入らないので、\n\
             # このファイルだけで作り直したデータベースでは止まりません。改定日からの手数料の行を足してください。\n{}",
            blocking.concat()
        )
    };
    Ok(format!(
        "# crypto-analyzer の条件ファイル（{} にデータベースから書き出したもの。`catalog import` で取り込めます）\n\
         # 公開 API で確かめた記録と、確かめられていない期間は含みません（データベースにだけ残ります）。\n\
         # 画面で直した行は、この後に古い条件ファイルを取り込み直すと、古い値に戻ります（docs/usage.md）。\n{warning}\n{body}",
        ts_text(now.ms())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::import::import_str;
    use crate::storage::Db;

    const SAMPLE: &str = r#"
[[exchanges]]
exchange = "ex"
name = "取引所"
note = "メモ \"引用\""

[[assets]]
asset = "BTC"
name = "Bitcoin"

[[assets]]
asset = "ETH"

[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.0001"

[[instruments]]
exchange = "ex"
pair = "eth_jpy"
base = "ETH"

[[fee_schedules]]
exchange = "ex"
effective_from = "2024-01-01"
effective_to = "2024-06-01T12:30:00.250+09:00"
maker_rate = "-0.0002"
taker_rate = "0.0012"
source_url = "https://example.com/fee"

[[fee_schedules]]
exchange = "ex"
pair = "btc_jpy"
effective_from = "2024-06-01T12:30:00.250+09:00"
maker_rate = "0"
taker_rate = "0.001"

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2024-01-01"
fee_qty = "0.0006"

[[instrument_events]]
exchange = "ex"
pair = "eth_jpy"
ts = "2024-03-01"
kind = "delist_announced"
effective_at = "2024-04-01"

[[yield_programs]]
exchange = "ex"
asset = "ETH"
kind = "staking"
effective_from = "2024-01-01"
annual_rate = "0.03"
lock_days = 7
early_exit = "with_fee"
early_exit_fee_rate = "0.01"
protected_on_default = false

[[watchlists]]
name = "main"
note = "主な銘柄"

[[watchlists.members]]
asset = "BTC"
added_at = "2024-01-01"

[[watchlists.members]]
asset = "ETH"
added_at = "2024-01-01"
removed_at = "2024-04-01"
reason = "廃止"

[[market_events]]
ts = "2024-03-20T03:00:00Z"
schedule_type = "scheduled"
category = "fomc"
title = "FOMC"
window_from = "2024-03-19"
window_to = "2024-03-21"
"#;

    /// 登録済みの条件をすべての表について比べるための写し。
    fn dump(conn: &Connection) -> Vec<String> {
        let mut out = Vec::new();
        for (t, cols) in [
            ("exchanges", "exchange, name, note"),
            ("assets", "asset, name, note"),
            (
                "instruments",
                "exchange, pair, base, quote, min_order_qty, qty_step, price_step, note",
            ),
            (
                "fee_schedules",
                "exchange, pair, effective_from, effective_to, maker_rate, taker_rate, fee_currency, source_url, note",
            ),
            (
                "withdrawal_fees",
                "exchange, asset, effective_from, effective_to, fee_qty, source_url, note",
            ),
            (
                "instrument_events",
                "exchange, pair, ts, kind, effective_at, price, source_url, note",
            ),
            (
                "yield_programs",
                "exchange, asset, kind, name, effective_from, effective_to, annual_rate, lock_days, unbonding_days, early_exit, early_exit_fee_rate, payout_interval_days, min_qty, protected_on_default, source_url, note",
            ),
            ("watchlists", "name, note"),
            (
                "watchlist_members",
                "(SELECT name FROM watchlists w WHERE w.watchlist_id = m.watchlist_id), asset, added_at, removed_at, reason",
            ),
            (
                "market_events",
                "ts, schedule_type, category, title, region, known_at, window_from, window_to, source_url, note",
            ),
        ] {
            let alias = if t == "watchlist_members" { " m" } else { "" };
            let sql = format!("SELECT quote(json_array({cols})) FROM {t}{alias} ORDER BY 1");
            let mut stmt = conn.prepare(&sql).unwrap();
            for r in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
                out.push(format!("{t}: {}", r.unwrap()));
            }
        }
        out
    }

    #[test]
    fn export_round_trips_through_import() {
        let a = Db::open_in_memory().unwrap();
        import_str(a.conn(), SAMPLE).unwrap();
        let text = export_toml(a.conn(), Timestamp(0)).unwrap();
        let b = Db::open_in_memory().unwrap();
        import_str(b.conn(), &text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(dump(a.conn()), dump(b.conn()), "{text}");
        assert!(dump(a.conn()).len() >= 13);
        // 書き出した文書は、もう一度書き出しても同じ
        assert_eq!(text, export_toml(b.conn(), Timestamp(0)).unwrap());
        // 取り込み直しても行は増えない
        let before = dump(b.conn());
        import_str(b.conn(), &text).unwrap();
        assert_eq!(before, dump(b.conn()));
    }

    /// 改定日が分からない期間（止める期間）は、注釈で知らせる。
    #[test]
    fn warns_about_blocking_periods() {
        let a = Db::open_in_memory().unwrap();
        import_str(a.conn(), SAMPLE).unwrap();
        assert!(
            !export_toml(a.conn(), Timestamp(0))
                .unwrap()
                .contains("注意")
        );
        a.conn()
            .execute(
                "INSERT INTO fee_unverified_periods (exchange, pair, kind, period_from, period_to, detected_at,
                   old_maker_rate, old_taker_rate, new_maker_rate, new_taker_rate, max_fee_schedule_id,
                   start_maker_rate, start_taker_rate)
                 VALUES ('ex', 'eth_jpy', 'changed', 1717200000000, 1717210000000, 1717210000000,
                   '-0.0002', '0.0012', '0', '0.002', (SELECT MAX(fee_schedule_id) FROM fee_schedules),
                   '-0.0002', '0.0012')",
                [],
            )
            .unwrap();
        let text = export_toml(a.conn(), Timestamp(0)).unwrap();
        assert!(
            text.contains("注意") && text.contains("ex eth_jpy: 改定日が分からない期間"),
            "{text}"
        );
        // 注釈があっても取り込める
        import_str(Db::open_in_memory().unwrap().conn(), &text).unwrap();
    }

    #[test]
    fn timestamps_keep_milliseconds() {
        assert_eq!(ts_text(0), "1970-01-01T09:00:00+09:00");
        assert_eq!(ts_text(250), "1970-01-01T09:00:00.250+09:00");
        assert_eq!(
            Timestamp::parse(&ts_text(1_717_212_600_250)).unwrap().ms(),
            1_717_212_600_250
        );
    }
}
