//! 手入力の条件ファイル（TOML）の取り込み。
//!
//! 取引所・銘柄・手数料・送金手数料・上場状態の変化・銘柄リスト・市場イベントを登録する。
//! 値は公式情報で確認したものを記入すること（本ツールは既定値を持たない）。

use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

use crate::domain::{Timestamp, fmt_dec, parse_dec};
use crate::{Error, Result};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogFile {
    #[serde(default)]
    pub exchanges: Vec<ExchangeEntry>,
    #[serde(default)]
    pub assets: Vec<AssetEntry>,
    #[serde(default)]
    pub instruments: Vec<InstrumentEntry>,
    #[serde(default)]
    pub fee_schedules: Vec<FeeEntry>,
    #[serde(default)]
    pub withdrawal_fees: Vec<WithdrawalFeeEntry>,
    #[serde(default)]
    pub instrument_events: Vec<InstrumentEventEntry>,
    #[serde(default)]
    pub watchlists: Vec<WatchlistEntry>,
    #[serde(default)]
    pub market_events: Vec<MarketEventEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeEntry {
    pub exchange: String,
    pub name: String,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetEntry {
    pub asset: String,
    pub name: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstrumentEntry {
    pub exchange: String,
    pub pair: String,
    pub base: String,
    pub min_order_qty: Option<String>,
    pub qty_step: Option<String>,
    pub price_step: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeeEntry {
    pub exchange: String,
    pub pair: Option<String>,
    pub effective_from: String,
    pub effective_to: Option<String>,
    pub maker_rate: String,
    pub taker_rate: String,
    pub fee_currency: Option<String>,
    pub source_url: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawalFeeEntry {
    pub exchange: String,
    pub asset: String,
    pub effective_from: String,
    pub effective_to: Option<String>,
    pub fee_qty: String,
    pub source_url: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstrumentEventEntry {
    pub exchange: String,
    pub pair: String,
    pub ts: String,
    pub kind: String,
    pub effective_at: Option<String>,
    pub price: Option<String>,
    pub source_url: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchlistEntry {
    pub name: String,
    pub note: Option<String>,
    #[serde(default)]
    pub members: Vec<WatchlistMemberEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchlistMemberEntry {
    pub asset: String,
    pub added_at: String,
    pub removed_at: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketEventEntry {
    pub ts: String,
    pub schedule_type: String,
    pub category: String,
    pub title: String,
    pub region: Option<String>,
    pub known_at: Option<String>,
    pub window_from: String,
    pub window_to: String,
    pub source_url: Option<String>,
    pub note: Option<String>,
}

/// 取り込み件数。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub inserted: usize,
    pub skipped: usize,
}

fn ts(s: &str) -> Result<i64> {
    Ok(Timestamp::parse(s)?.ms())
}

fn opt_ts(s: &Option<String>) -> Result<Option<i64>> {
    s.as_deref().map(ts).transpose()
}

fn dec_text(s: &str) -> Result<String> {
    Ok(fmt_dec(parse_dec(s)?))
}

fn opt_dec_text(s: &Option<String>) -> Result<Option<String>> {
    s.as_deref().map(dec_text).transpose()
}

/// TOML 文字列を解釈して取り込む。全体を 1 つのトランザクションで行い、失敗したら何も残さない。
pub fn import_str(conn: &Connection, text: &str) -> Result<ImportSummary> {
    let file: CatalogFile = toml::from_str(text)?;
    import(conn, &file)
}

pub fn import(conn: &Connection, f: &CatalogFile) -> Result<ImportSummary> {
    let tx = conn.unchecked_transaction()?;
    let mut s = ImportSummary::default();
    let mut count = |n: usize| {
        if n > 0 {
            s.inserted += 1;
        } else {
            s.skipped += 1;
        }
    };

    for e in &f.exchanges {
        let n = tx.execute(
            "INSERT INTO exchanges (exchange, name, note) VALUES (?1, ?2, ?3)
             ON CONFLICT (exchange) DO UPDATE SET name = excluded.name, note = excluded.note",
            params![e.exchange, e.name, e.note],
        )?;
        count(n);
    }
    for a in &f.assets {
        let n = tx.execute(
            "INSERT INTO assets (asset, name, note) VALUES (?1, ?2, ?3)
             ON CONFLICT (asset) DO UPDATE SET name = excluded.name, note = excluded.note",
            params![a.asset.to_uppercase(), a.name, a.note],
        )?;
        count(n);
    }
    for i in &f.instruments {
        let n = tx.execute(
            "INSERT INTO instruments (exchange, pair, base, min_order_qty, qty_step, price_step, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (exchange, pair) DO UPDATE SET base = excluded.base,
               min_order_qty = excluded.min_order_qty, qty_step = excluded.qty_step,
               price_step = excluded.price_step, note = excluded.note",
            params![
                i.exchange,
                i.pair,
                i.base.to_uppercase(),
                opt_dec_text(&i.min_order_qty)?,
                opt_dec_text(&i.qty_step)?,
                opt_dec_text(&i.price_step)?,
                i.note
            ],
        )?;
        count(n);
    }
    for fe in &f.fee_schedules {
        let from = ts(&fe.effective_from)?;
        let n = tx.execute(
            "INSERT INTO fee_schedules (exchange, pair, effective_from, effective_to, maker_rate, taker_rate, fee_currency, source_url, note)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9
             WHERE NOT EXISTS (SELECT 1 FROM fee_schedules
                               WHERE exchange = ?1 AND pair IS ?2 AND effective_from = ?3)",
            params![
                fe.exchange,
                fe.pair,
                from,
                opt_ts(&fe.effective_to)?,
                dec_text(&fe.maker_rate)?,
                dec_text(&fe.taker_rate)?,
                fe.fee_currency.clone().unwrap_or_else(|| "JPY".into()),
                fe.source_url,
                fe.note
            ],
        )?;
        count(n);
    }
    for w in &f.withdrawal_fees {
        let n = tx.execute(
            "INSERT INTO withdrawal_fees (exchange, asset, effective_from, effective_to, fee_qty, source_url, note)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
             WHERE NOT EXISTS (SELECT 1 FROM withdrawal_fees
                               WHERE exchange = ?1 AND asset = ?2 AND effective_from = ?3)",
            params![
                w.exchange,
                w.asset.to_uppercase(),
                ts(&w.effective_from)?,
                opt_ts(&w.effective_to)?,
                dec_text(&w.fee_qty)?,
                w.source_url,
                w.note
            ],
        )?;
        count(n);
    }
    for ev in &f.instrument_events {
        let n = tx.execute(
            "INSERT INTO instrument_events (exchange, pair, ts, kind, effective_at, price, source_url, note)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
             WHERE NOT EXISTS (SELECT 1 FROM instrument_events
                               WHERE exchange = ?1 AND pair = ?2 AND ts = ?3 AND kind = ?4)",
            params![
                ev.exchange,
                ev.pair,
                ts(&ev.ts)?,
                ev.kind,
                opt_ts(&ev.effective_at)?,
                opt_dec_text(&ev.price)?,
                ev.source_url,
                ev.note
            ],
        )?;
        count(n);
    }
    for wl in &f.watchlists {
        let now = chrono::Utc::now().timestamp_millis();
        tx.execute(
            "INSERT INTO watchlists (name, note, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (name) DO UPDATE SET note = excluded.note",
            params![wl.name, wl.note, now],
        )?;
        let id: i64 = tx.query_row(
            "SELECT watchlist_id FROM watchlists WHERE name = ?1",
            [&wl.name],
            |r| r.get(0),
        )?;
        count(1);
        for m in &wl.members {
            let n = tx.execute(
                "INSERT INTO watchlist_members (watchlist_id, asset, added_at, removed_at, reason)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (watchlist_id, asset, added_at) DO UPDATE SET
                   removed_at = excluded.removed_at, reason = excluded.reason",
                params![
                    id,
                    m.asset.to_uppercase(),
                    ts(&m.added_at)?,
                    opt_ts(&m.removed_at)?,
                    m.reason
                ],
            )?;
            count(n);
        }
    }
    for me in &f.market_events {
        let t = ts(&me.ts)?;
        let n = tx.execute(
            "INSERT INTO market_events (ts, schedule_type, category, title, region, known_at, window_from, window_to, source_url, note)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
             WHERE NOT EXISTS (SELECT 1 FROM market_events WHERE ts = ?1 AND category = ?3 AND title = ?4)",
            params![
                t,
                me.schedule_type,
                me.category,
                me.title,
                me.region,
                opt_ts(&me.known_at)?,
                ts(&me.window_from)?,
                ts(&me.window_to)?,
                me.source_url,
                me.note
            ],
        )?;
        count(n);
    }
    tx.commit()?;
    Ok(s)
}

/// 銘柄リストの ID を名前から引く。
pub fn watchlist_id(conn: &Connection, name: &str) -> Result<i64> {
    conn.query_row(
        "SELECT watchlist_id FROM watchlists WHERE name = ?1",
        [name],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(format!("銘柄リスト {name}")))
}
