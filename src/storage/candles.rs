//! ローソク足の保存と読み出し。

use rusqlite::{Connection, params};

use crate::Result;
use crate::domain::{Candle, Interval, TimeRange, Timestamp, fmt_dec, parse_dec};

/// ローソク足を保存する。同じ主キーの足は値を更新する（取得し直しても重複しない）。
pub fn upsert_candles(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    interval: Interval,
    candles: &[Candle],
    source: &str,
    fetched_at: Timestamp,
) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO candles (exchange, pair, interval, open_time, open, high, low, close, volume, source, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (exchange, pair, interval, open_time) DO UPDATE SET
               open = excluded.open, high = excluded.high, low = excluded.low,
               close = excluded.close, volume = excluded.volume,
               source = excluded.source, fetched_at = excluded.fetched_at",
        )?;
        for c in candles {
            stmt.execute(params![
                exchange,
                pair,
                interval.as_str(),
                c.open_time.ms(),
                fmt_dec(c.open),
                fmt_dec(c.high),
                fmt_dec(c.low),
                fmt_dec(c.close),
                fmt_dec(c.volume),
                source,
                fetched_at.ms(),
            ])?;
        }
    }
    tx.commit()?;
    Ok(candles.len())
}

/// 期間内（開始時刻が `[from, to)`）のローソク足を古い順に読み出す。
pub fn load_candles(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    interval: Interval,
    range: TimeRange,
) -> Result<Vec<Candle>> {
    let mut stmt = conn.prepare(
        "SELECT open_time, open, high, low, close, volume FROM candles
         WHERE exchange = ?1 AND pair = ?2 AND interval = ?3 AND open_time >= ?4 AND open_time < ?5
         ORDER BY open_time",
    )?;
    let rows = stmt.query_map(
        params![
            exchange,
            pair,
            interval.as_str(),
            range.from.ms(),
            range.to.ms()
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (t, o, h, l, c, v) = row?;
        out.push(Candle {
            open_time: Timestamp(t),
            open: parse_dec(&o)?,
            high: parse_dec(&h)?,
            low: parse_dec(&l)?,
            close: parse_dec(&c)?,
            volume: parse_dec(&v)?,
        });
    }
    Ok(out)
}
