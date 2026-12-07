//! 手入力の条件ファイル（TOML）の取り込み。
//!
//! 取引所・銘柄・手数料・送金手数料・上場状態の変化・利回りサービス・銘柄リスト・市場イベントを登録する。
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
    pub yield_programs: Vec<YieldProgramEntry>,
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

/// 利回りサービス（ステーキング・貸出）の条件（docs/architecture.md §9.3）。
/// 識別キーは（取引所, 銘柄, 種類, 名前, 適用開始）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YieldProgramEntry {
    pub exchange: String,
    pub asset: String,
    /// `staking` または `lending`
    pub kind: String,
    pub name: Option<String>,
    pub effective_from: String,
    pub effective_to: Option<String>,
    /// 年率（取引所の手数料控除後の受取ベース）
    pub annual_rate: String,
    #[serde(default)]
    pub lock_days: u32,
    #[serde(default)]
    pub unbonding_days: u32,
    /// `none` / `allowed` / `with_fee`（省略時は `none`）
    pub early_exit: Option<String>,
    pub early_exit_fee_rate: Option<String>,
    /// 報酬・貸借料の付与間隔（日）。省略時は 1
    pub payout_interval_days: Option<u32>,
    pub min_qty: Option<String>,
    /// 取引所破綻時に分別管理で保全されるか（必須。不明なら false として扱うこと）
    pub protected_on_default: bool,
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
    /// 新しく追加した行。
    pub inserted: usize,
    /// 同じ識別キーの既存行を更新した行（内容が同じでも数える）。
    pub updated: usize,
    /// 取引所・銘柄・ペア・銘柄リストの登録件数（追加・更新の合計）。
    pub masters: usize,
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
    // 識別キーが同じ行があれば更新し、なければ追加する（再取り込みで重複させない）。
    let mut upsert = |update: &dyn Fn() -> rusqlite::Result<usize>,
                      insert: &dyn Fn() -> rusqlite::Result<usize>|
     -> Result<()> {
        if update()? > 0 {
            s.updated += 1;
        } else {
            insert()?;
            s.inserted += 1;
        }
        Ok(())
    };
    // 取引所・銘柄・ペア・銘柄リストの登録（追加または更新）件数
    let mut masters = 0usize;

    for e in &f.exchanges {
        let n = tx.execute(
            "INSERT INTO exchanges (exchange, name, note) VALUES (?1, ?2, ?3)
             ON CONFLICT (exchange) DO UPDATE SET name = excluded.name, note = excluded.note",
            params![e.exchange, e.name, e.note],
        )?;
        masters += n;
    }
    for a in &f.assets {
        let n = tx.execute(
            "INSERT INTO assets (asset, name, note) VALUES (?1, ?2, ?3)
             ON CONFLICT (asset) DO UPDATE SET name = excluded.name, note = excluded.note",
            params![a.asset.to_uppercase(), a.name, a.note],
        )?;
        masters += n;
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
        masters += n;
    }
    for fe in &f.fee_schedules {
        let from = ts(&fe.effective_from)?;
        let to = opt_ts(&fe.effective_to)?;
        let maker = dec_text(&fe.maker_rate)?;
        let taker = dec_text(&fe.taker_rate)?;
        let currency = fe.fee_currency.clone().unwrap_or_else(|| "JPY".into());
        // 当面は JPY 建ての手数料のみ扱う（docs/architecture.md §8.3）。通貨情報を失ったまま
        // JPY として計算しないよう、取り込み時に拒否する。
        if currency != "JPY" {
            return Err(Error::Invalid(format!(
                "fee_schedules.fee_currency は現在 \"JPY\" のみ対応です（{} {:?} {}: {currency:?}）",
                fe.exchange, fe.pair, fe.effective_from
            )));
        }
        upsert(
            &|| {
                tx.execute(
                    "UPDATE fee_schedules SET effective_to = ?4, maker_rate = ?5, taker_rate = ?6,
                       fee_currency = ?7, source_url = ?8, note = ?9
                     WHERE exchange = ?1 AND pair IS ?2 AND effective_from = ?3",
                    params![
                        fe.exchange,
                        fe.pair,
                        from,
                        to,
                        maker,
                        taker,
                        currency,
                        fe.source_url,
                        fe.note
                    ],
                )
            },
            &|| {
                tx.execute(
                    "INSERT INTO fee_schedules (exchange, pair, effective_from, effective_to, maker_rate, taker_rate,
                                                fee_currency, source_url, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![fe.exchange, fe.pair, from, to, maker, taker, currency, fe.source_url, fe.note],
                )
            },
        )?;
    }
    for w in &f.withdrawal_fees {
        let asset = w.asset.to_uppercase();
        let from = ts(&w.effective_from)?;
        let to = opt_ts(&w.effective_to)?;
        let fee = dec_text(&w.fee_qty)?;
        upsert(
            &|| {
                tx.execute(
                    "UPDATE withdrawal_fees SET effective_to = ?4, fee_qty = ?5, source_url = ?6, note = ?7
                     WHERE exchange = ?1 AND asset = ?2 AND effective_from = ?3",
                    params![w.exchange, asset, from, to, fee, w.source_url, w.note],
                )
            },
            &|| {
                tx.execute(
                    "INSERT INTO withdrawal_fees (exchange, asset, effective_from, effective_to, fee_qty, source_url, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![w.exchange, asset, from, to, fee, w.source_url, w.note],
                )
            },
        )?;
    }
    for ev in &f.instrument_events {
        let t = ts(&ev.ts)?;
        let eff = opt_ts(&ev.effective_at)?;
        let price = opt_dec_text(&ev.price)?;
        upsert(
            &|| {
                tx.execute(
                    "UPDATE instrument_events SET effective_at = ?5, price = ?6, source_url = ?7, note = ?8
                     WHERE exchange = ?1 AND pair = ?2 AND ts = ?3 AND kind = ?4",
                    params![ev.exchange, ev.pair, t, ev.kind, eff, price, ev.source_url, ev.note],
                )
            },
            &|| {
                tx.execute(
                    "INSERT INTO instrument_events (exchange, pair, ts, kind, effective_at, price, source_url, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![ev.exchange, ev.pair, t, ev.kind, eff, price, ev.source_url, ev.note],
                )
            },
        )?;
    }
    for y in &f.yield_programs {
        let asset = y.asset.to_uppercase();
        let from = ts(&y.effective_from)?;
        let to = opt_ts(&y.effective_to)?;
        let label = || {
            format!(
                "{} {asset} {} {:?} {}",
                y.exchange, y.kind, y.name, y.effective_from
            )
        };
        if !matches!(y.kind.as_str(), "staking" | "lending") {
            return Err(Error::Invalid(format!(
                "yield_programs.kind は \"staking\" か \"lending\" です（{}）",
                label()
            )));
        }
        let rate = parse_dec(&y.annual_rate)?;
        if rate < rust_decimal::Decimal::ZERO {
            return Err(Error::Invalid(format!(
                "yield_programs.annual_rate は 0 以上にしてください（{}）",
                label()
            )));
        }
        let early = y.early_exit.clone().unwrap_or_else(|| "none".into());
        if !matches!(early.as_str(), "none" | "allowed" | "with_fee") {
            return Err(Error::Invalid(format!(
                "yield_programs.early_exit は none / allowed / with_fee のいずれかです（{}）",
                label()
            )));
        }
        let fee_rate = y
            .early_exit_fee_rate
            .as_deref()
            .map(parse_dec)
            .transpose()?;
        match (early.as_str(), fee_rate) {
            ("with_fee", None) => {
                return Err(Error::Invalid(format!(
                    "early_exit = \"with_fee\" には early_exit_fee_rate が必要です（{}）",
                    label()
                )));
            }
            (_, Some(r)) if r < rust_decimal::Decimal::ZERO || r > rust_decimal::Decimal::ONE => {
                return Err(Error::Invalid(format!(
                    "yield_programs.early_exit_fee_rate は 0 以上 1 以下にしてください（{}）",
                    label()
                )));
            }
            _ => {}
        }
        let payout = y.payout_interval_days.unwrap_or(1);
        if payout == 0 {
            return Err(Error::Invalid(format!(
                "yield_programs.payout_interval_days は 1 以上にしてください（{}）",
                label()
            )));
        }
        let min_qty = opt_dec_text(&y.min_qty)?;
        let (rate, fee_rate) = (fmt_dec(rate), fee_rate.map(fmt_dec));
        let protected = i64::from(y.protected_on_default);
        upsert(
            &|| {
                tx.execute(
                    "UPDATE yield_programs SET effective_to = ?6, annual_rate = ?7, lock_days = ?8,
                       unbonding_days = ?9, early_exit = ?10, early_exit_fee_rate = ?11,
                       payout_interval_days = ?12, min_qty = ?13, protected_on_default = ?14,
                       source_url = ?15, note = ?16
                     WHERE exchange = ?1 AND asset = ?2 AND kind = ?3 AND name IS ?4 AND effective_from = ?5",
                    params![
                        y.exchange, asset, y.kind, y.name, from, to, rate, y.lock_days,
                        y.unbonding_days, early, fee_rate, payout, min_qty, protected,
                        y.source_url, y.note
                    ],
                )
            },
            &|| {
                tx.execute(
                    "INSERT INTO yield_programs (exchange, asset, kind, name, effective_from, effective_to,
                       annual_rate, lock_days, unbonding_days, early_exit, early_exit_fee_rate,
                       payout_interval_days, min_qty, protected_on_default, source_url, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                    params![
                        y.exchange, asset, y.kind, y.name, from, to, rate, y.lock_days,
                        y.unbonding_days, early, fee_rate, payout, min_qty, protected,
                        y.source_url, y.note
                    ],
                )
            },
        )?;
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
        masters += 1;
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
            masters += n;
        }
    }
    for me in &f.market_events {
        let t = ts(&me.ts)?;
        let known = opt_ts(&me.known_at)?;
        let (wf, wt) = (ts(&me.window_from)?, ts(&me.window_to)?);
        upsert(
            &|| {
                tx.execute(
                    "UPDATE market_events SET schedule_type = ?2, region = ?5, known_at = ?6, window_from = ?7,
                       window_to = ?8, source_url = ?9, note = ?10
                     WHERE ts = ?1 AND category = ?3 AND title = ?4",
                    params![t, me.schedule_type, me.category, me.title, me.region, known, wf, wt, me.source_url, me.note],
                )
            },
            &|| {
                tx.execute(
                    "INSERT INTO market_events (ts, schedule_type, category, title, region, known_at, window_from,
                                                window_to, source_url, note)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![t, me.schedule_type, me.category, me.title, me.region, known, wf, wt, me.source_url, me.note],
                )
            },
        )?;
    }
    tx.commit()?;
    s.masters = masters;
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
