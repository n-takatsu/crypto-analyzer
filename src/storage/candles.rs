//! ローソク足の保存と読み出し。

use rusqlite::{Connection, params};

use crate::Result;
use crate::domain::{Candle, Interval, TimeRange, Timestamp, fmt_dec, parse_dec};

/// 同じ主キーの行がすでにあるときの扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnConflict {
    /// 常に取得した値で更新する（`fetch`・`import-csv`）。
    Overwrite,
    /// 保存元（`source`）が同じ行と、保存した時点でまだ確定していなかった行
    /// （`fetched_at` が確定時刻より前）だけ更新する。保存元が違う確定済みの行は残す（デモの取り直し）。
    KeepOtherSources,
}

#[allow(clippy::too_many_arguments)] // candles の列にそのまま対応させる
fn write_candles(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    interval: Interval,
    candles: &[Candle],
    source: &str,
    fetched_at: Timestamp,
    on_conflict: OnConflict,
) -> Result<()> {
    let sql = match on_conflict {
        OnConflict::Overwrite => {
            "INSERT INTO candles (exchange, pair, interval, open_time, open, high, low, close, volume, source, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (exchange, pair, interval, open_time) DO UPDATE SET
               open = excluded.open, high = excluded.high, low = excluded.low,
               close = excluded.close, volume = excluded.volume,
               source = excluded.source, fetched_at = excluded.fetched_at"
        }
        OnConflict::KeepOtherSources => {
            "INSERT INTO candles (exchange, pair, interval, open_time, open, high, low, close, volume, source, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (exchange, pair, interval, open_time) DO UPDATE SET
               open = excluded.open, high = excluded.high, low = excluded.low,
               close = excluded.close, volume = excluded.volume,
               source = excluded.source, fetched_at = excluded.fetched_at
             WHERE candles.source = excluded.source OR candles.fetched_at < candles.open_time + ?12"
        }
    };
    let mut stmt = conn.prepare_cached(sql)?;
    for c in candles {
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(exchange.to_string()),
            Box::new(pair.to_string()),
            Box::new(interval.as_str()),
            Box::new(c.open_time.ms()),
            Box::new(fmt_dec(c.open)),
            Box::new(fmt_dec(c.high)),
            Box::new(fmt_dec(c.low)),
            Box::new(fmt_dec(c.close)),
            Box::new(fmt_dec(c.volume)),
            Box::new(source.to_string()),
            Box::new(fetched_at.ms()),
        ];
        if on_conflict == OnConflict::KeepOtherSources {
            values.push(Box::new(interval.duration_ms()));
        }
        stmt.execute(rusqlite::params_from_iter(values.iter()))?;
    }
    Ok(())
}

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
    write_candles(
        &tx,
        exchange,
        pair,
        interval,
        candles,
        source,
        fetched_at,
        OnConflict::Overwrite,
    )?;
    tx.commit()?;
    Ok(candles.len())
}

/// デモの取り直しで取得した足を、全ペアまとめて 1 つのトランザクションで保存する。
///
/// 保存元が同じ行と、保存した時点で形成中だった行（CSV の末尾など）だけ更新し、
/// 保存元が違う確定済みの行（`import-csv` で取り込んだ足など）は残す。
pub fn store_refreshed_candles(
    conn: &Connection,
    exchange: &str,
    interval: Interval,
    batch: &[(String, Vec<Candle>)],
    source: &str,
    fetched_at: Timestamp,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    for (pair, candles) in batch {
        write_candles(
            &tx,
            exchange,
            pair,
            interval,
            candles,
            source,
            fetched_at,
            OnConflict::KeepOtherSources,
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// 開始時刻が `before` より前の足を、新しい順に最大 `limit` 本読み出す（足りない履歴を遡って探すため）。
pub fn load_candles_before(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    interval: Interval,
    before: Timestamp,
    limit: usize,
) -> Result<Vec<Candle>> {
    let mut stmt = conn.prepare(
        "SELECT open_time, open, high, low, close, volume FROM candles
         WHERE exchange = ?1 AND pair = ?2 AND interval = ?3 AND open_time < ?4
         ORDER BY open_time DESC LIMIT ?5",
    )?;
    let rows = stmt.query_map(
        params![exchange, pair, interval.as_str(), before.ms(), limit as i64],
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
