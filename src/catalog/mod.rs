//! 時点ごとの条件参照（docs/architecture.md §4.3）。
//!
//! すべての問い合わせは「時刻 t で有効なもの」を返す。実行開始時に DB から読み込み、
//! tick ごとに DB を引かない。予定外の市場イベントを返す口は設けない（§13）。

pub mod import;

use std::collections::HashMap;

use rusqlite::Connection;
use rust_decimal::Decimal;

use crate::domain::{Asset, ExchangeId, Timestamp, parse_dec};
use crate::{Error, Result};

/// 売買手数料。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeeRate {
    pub maker: Decimal,
    pub taker: Decimal,
    /// 参照した `fee_schedules` の ID。固定料率なら `None`。
    pub schedule_id: Option<i64>,
}

/// 時刻 t における銘柄の上場状態。
#[derive(Debug, Clone, PartialEq)]
pub enum ListingStatus {
    NotListed,
    Active,
    DelistAnnounced { delist_at: Option<Timestamp> },
    Halted,
    Delisted { conversion_price: Option<Decimal> },
}

impl ListingStatus {
    pub fn is_tradable(&self) -> bool {
        matches!(
            self,
            ListingStatus::Active | ListingStatus::DelistAnnounced { .. }
        )
    }
}

/// 取引所の売買ペア。
#[derive(Debug, Clone, PartialEq)]
pub struct InstrumentInfo {
    pub exchange: ExchangeId,
    pub pair: String,
    pub base: Asset,
    pub min_order_qty: Option<Decimal>,
    pub qty_step: Option<Decimal>,
}

#[derive(Debug, Clone)]
struct Period<T> {
    from: Timestamp,
    to: Option<Timestamp>,
    value: T,
}

impl<T> Period<T> {
    fn contains(&self, t: Timestamp) -> bool {
        self.from <= t && self.to.is_none_or(|to| t < to)
    }
}

#[derive(Debug, Clone)]
struct FeeRow {
    pair: Option<String>,
    maker: Decimal,
    taker: Decimal,
    id: i64,
}

/// 送金手数料（数量）と、その `withdrawal_fees` の ID。
type WithdrawalFee = (Decimal, i64);

#[derive(Debug, Clone)]
struct InstrumentEvent {
    ts: Timestamp,
    kind: String,
    effective_at: Option<Timestamp>,
    price: Option<Decimal>,
}

#[derive(Debug, Clone)]
struct WatchMember {
    asset: Asset,
    added_at: Timestamp,
    removed_at: Option<Timestamp>,
}

/// 条件の読み取り口。
#[derive(Debug, Default)]
pub struct Catalog {
    instruments: HashMap<(ExchangeId, Asset), InstrumentInfo>,
    fees: HashMap<ExchangeId, Vec<Period<FeeRow>>>,
    withdrawal_fees: HashMap<(ExchangeId, Asset), Vec<Period<WithdrawalFee>>>,
    events: HashMap<(ExchangeId, String), Vec<InstrumentEvent>>,
    watchlists: HashMap<String, (i64, Vec<WatchMember>)>,
}

fn opt_dec(s: Option<String>) -> Result<Option<Decimal>> {
    s.as_deref().map(parse_dec).transpose()
}

impl Catalog {
    /// DB から条件をすべて読み込む。
    pub fn load(conn: &Connection) -> Result<Self> {
        let mut c = Catalog::default();

        let mut stmt =
            conn.prepare("SELECT exchange, pair, base, min_order_qty, qty_step FROM instruments")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (ex, pair, base, min, step) = row?;
            c.instruments.insert(
                (ex.clone(), base.clone()),
                InstrumentInfo {
                    exchange: ex,
                    pair,
                    base,
                    min_order_qty: opt_dec(min)?,
                    qty_step: opt_dec(step)?,
                },
            );
        }

        let mut stmt = conn.prepare(
            "SELECT fee_schedule_id, exchange, pair, effective_from, effective_to, maker_rate, taker_rate
             FROM fee_schedules ORDER BY effective_from",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        for row in rows {
            let (id, ex, pair, from, to, maker, taker) = row?;
            c.fees.entry(ex).or_default().push(Period {
                from: Timestamp(from),
                to: to.map(Timestamp),
                value: FeeRow {
                    pair,
                    maker: parse_dec(&maker)?,
                    taker: parse_dec(&taker)?,
                    id,
                },
            });
        }

        let mut stmt = conn.prepare(
            "SELECT withdrawal_fee_id, exchange, asset, effective_from, effective_to, fee_qty
             FROM withdrawal_fees ORDER BY effective_from",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        for row in rows {
            let (id, ex, asset, from, to, fee) = row?;
            c.withdrawal_fees
                .entry((ex, asset))
                .or_default()
                .push(Period {
                    from: Timestamp(from),
                    to: to.map(Timestamp),
                    value: (parse_dec(&fee)?, id),
                });
        }

        let mut stmt = conn.prepare(
            "SELECT exchange, pair, ts, kind, effective_at, price FROM instrument_events
             ORDER BY ts, event_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in rows {
            let (ex, pair, t, kind, eff, price) = row?;
            c.events
                .entry((ex, pair))
                .or_default()
                .push(InstrumentEvent {
                    ts: Timestamp(t),
                    kind,
                    effective_at: eff.map(Timestamp),
                    price: opt_dec(price)?,
                });
        }

        let mut stmt = conn.prepare(
            "SELECT w.name, w.watchlist_id, m.asset, m.added_at, m.removed_at
             FROM watchlists w LEFT JOIN watchlist_members m ON m.watchlist_id = w.watchlist_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        for row in rows {
            let (name, id, asset, added, removed) = row?;
            let entry = c.watchlists.entry(name).or_insert((id, Vec::new()));
            if let (Some(asset), Some(added)) = (asset, added) {
                entry.1.push(WatchMember {
                    asset,
                    added_at: Timestamp(added),
                    removed_at: removed.map(Timestamp),
                });
            }
        }
        Ok(c)
    }

    /// 取引所で銘柄を売買する JPY ペア。
    pub fn instrument(&self, exchange: &str, asset: &str) -> Option<&InstrumentInfo> {
        self.instruments
            .get(&(exchange.to_string(), asset.to_string()))
    }

    /// 時刻 t に有効な売買手数料。ペア個別の指定を優先する。見つからなければエラー（0 とみなさない）。
    pub fn fee_at(&self, exchange: &str, pair: &str, t: Timestamp) -> Result<FeeRate> {
        let rows = self.fees.get(exchange).map(Vec::as_slice).unwrap_or(&[]);
        let pick = |want_pair: Option<&str>| {
            rows.iter()
                .filter(|p| p.contains(t) && p.value.pair.as_deref() == want_pair)
                .max_by_key(|p| p.from)
        };
        let row = pick(Some(pair)).or_else(|| pick(None)).ok_or_else(|| {
            Error::NotFound(format!(
                "{exchange} {pair} の {} 時点で有効な手数料（fee_schedules）",
                t.to_jst_string()
            ))
        })?;
        Ok(FeeRate {
            maker: row.value.maker,
            taker: row.value.taker,
            schedule_id: Some(row.value.id),
        })
    }

    /// 時刻 t に有効な送金手数料（数量）と、その `withdrawal_fees` の ID。
    pub fn withdrawal_fee_at(
        &self,
        exchange: &str,
        asset: &str,
        t: Timestamp,
    ) -> Result<(Decimal, i64)> {
        self.withdrawal_fees
            .get(&(exchange.to_string(), asset.to_string()))
            .and_then(|v| v.iter().filter(|p| p.contains(t)).max_by_key(|p| p.from))
            .map(|p| p.value)
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "{exchange} {asset} の {} 時点で有効な送金手数料（withdrawal_fees）",
                    t.to_jst_string()
                ))
            })
    }

    /// 時刻 t における上場状態。事象が登録されていない銘柄は取引可能とみなす。
    /// 判断時刻より後に発表された事象は反映しない。
    pub fn listing_at(&self, exchange: &str, pair: &str, t: Timestamp) -> ListingStatus {
        let Some(events) = self.events.get(&(exchange.to_string(), pair.to_string())) else {
            return ListingStatus::Active;
        };
        let first_listed_later = events.iter().any(|e| e.kind == "listed" && e.ts > t);
        let mut seen_any = false;
        let mut status = ListingStatus::Active;
        let mut announced: Option<Option<Timestamp>> = None;
        for e in events.iter().filter(|e| e.ts <= t) {
            seen_any = true;
            match e.kind.as_str() {
                "listed" => {
                    announced = None;
                    status = ListingStatus::Active;
                }
                "delist_announced" => {
                    announced = Some(e.effective_at);
                    status = ListingStatus::DelistAnnounced {
                        delist_at: e.effective_at,
                    };
                }
                "trading_halted" => status = ListingStatus::Halted,
                "trading_resumed" => {
                    status = match announced {
                        Some(at) => ListingStatus::DelistAnnounced { delist_at: at },
                        None => ListingStatus::Active,
                    }
                }
                "delisted" => {
                    status = ListingStatus::Delisted {
                        conversion_price: None,
                    }
                }
                "forced_conversion" => {
                    status = ListingStatus::Delisted {
                        conversion_price: e.price,
                    }
                }
                _ => {}
            }
        }
        if !seen_any && first_listed_later {
            return ListingStatus::NotListed;
        }
        // 廃止予定日時を過ぎたら、廃止の事象が未登録でも廃止とみなす。取引停止中も同じ
        // （再上場の `listed` は発表を取り消す。強制換金価格が登録済みの `Delisted` は変えない）。
        if let Some(Some(at)) = announced
            && at <= t
            && matches!(
                status,
                ListingStatus::DelistAnnounced { .. } | ListingStatus::Halted
            )
        {
            return ListingStatus::Delisted {
                conversion_price: None,
            };
        }
        status
    }

    pub fn watchlist_id(&self, name: &str) -> Option<i64> {
        self.watchlists.get(name).map(|(id, _)| *id)
    }

    /// 時刻 t に銘柄リストに含まれている銘柄（重複なし、名前順）。
    pub fn watchlist_at(&self, name: &str, t: Timestamp) -> Result<Vec<Asset>> {
        let (_, members) = self
            .watchlists
            .get(name)
            .ok_or_else(|| Error::NotFound(format!("銘柄リスト {name}")))?;
        let mut v: Vec<Asset> = members
            .iter()
            .filter(|m| m.added_at <= t && m.removed_at.is_none_or(|r| t < r))
            .map(|m| m.asset.clone())
            .collect();
        v.sort();
        v.dedup();
        Ok(v)
    }

    /// 期間中に一度でも銘柄リストに含まれた銘柄。
    pub fn watchlist_ever(&self, name: &str, from: Timestamp, to: Timestamp) -> Result<Vec<Asset>> {
        let (_, members) = self
            .watchlists
            .get(name)
            .ok_or_else(|| Error::NotFound(format!("銘柄リスト {name}")))?;
        let mut v: Vec<Asset> = members
            .iter()
            .filter(|m| m.added_at < to && m.removed_at.is_none_or(|r| from < r))
            .map(|m| m.asset.clone())
            .collect();
        v.sort();
        v.dedup();
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;
    use crate::storage::Db;

    const CATALOG: &str = r#"
[[exchanges]]
exchange = "ex"
name = "Example"

[[assets]]
asset = "BTC"
[[assets]]
asset = "ALT"

[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.0001"
qty_step = "0.0001"

[[instruments]]
exchange = "ex"
pair = "alt_jpy"
base = "ALT"

[[fee_schedules]]
exchange = "ex"
effective_from = "2024-01-01"
effective_to = "2024-02-01"
maker_rate = "-0.0002"
taker_rate = "0.0012"

[[fee_schedules]]
exchange = "ex"
effective_from = "2024-02-01"
maker_rate = "0"
taker_rate = "0.001"

[[fee_schedules]]
exchange = "ex"
pair = "alt_jpy"
effective_from = "2024-01-15"
maker_rate = "0"
taker_rate = "0.002"

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2024-01-01"
fee_qty = "0.0006"

[[instrument_events]]
exchange = "ex"
pair = "alt_jpy"
ts = "2024-03-01"
kind = "delist_announced"
effective_at = "2024-03-31"

[[instrument_events]]
exchange = "ex"
pair = "alt_jpy"
ts = "2024-03-31"
kind = "forced_conversion"
price = "123.4"

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2024-01-01" },
  { asset = "ALT", added_at = "2024-01-10", removed_at = "2024-03-01" },
]
"#;

    fn catalog() -> Catalog {
        let db = Db::open_in_memory().unwrap();
        import::import_str(db.conn(), CATALOG).unwrap();
        // 再取り込みしても重複しない
        import::import_str(db.conn(), CATALOG).unwrap();
        let n: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM fee_schedules", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
        Catalog::load(db.conn()).unwrap()
    }

    fn t(s: &str) -> Timestamp {
        Timestamp::parse(s).unwrap()
    }

    #[test]
    fn fee_boundaries() {
        let c = catalog();
        assert!(c.fee_at("ex", "btc_jpy", t("2023-12-31")).is_err());
        assert_eq!(
            c.fee_at("ex", "btc_jpy", t("2024-01-31")).unwrap().taker,
            dec("0.0012")
        );
        // 適用期間は半開区間。2/1 0:00 からは新しい料率。
        assert_eq!(
            c.fee_at("ex", "btc_jpy", t("2024-02-01")).unwrap().taker,
            dec("0.001")
        );
        // ペア個別の指定が優先
        assert_eq!(
            c.fee_at("ex", "alt_jpy", t("2024-01-20")).unwrap().taker,
            dec("0.002")
        );
        assert_eq!(
            c.fee_at("ex", "alt_jpy", t("2024-01-10")).unwrap().taker,
            dec("0.0012")
        );
    }

    #[test]
    fn listing_states() {
        let c = catalog();
        assert_eq!(
            c.listing_at("ex", "btc_jpy", t("2024-03-15")),
            ListingStatus::Active
        );
        assert_eq!(
            c.listing_at("ex", "alt_jpy", t("2024-02-28")),
            ListingStatus::Active
        );
        assert!(matches!(
            c.listing_at("ex", "alt_jpy", t("2024-03-02")),
            ListingStatus::DelistAnnounced { .. }
        ));
        assert_eq!(
            c.listing_at("ex", "alt_jpy", t("2024-04-01")),
            ListingStatus::Delisted {
                conversion_price: Some(dec("123.4"))
            }
        );
    }

    #[test]
    fn delist_deadline_applies_while_halted() {
        let db = Db::open_in_memory().unwrap();
        import::import_str(db.conn(), CATALOG).unwrap();
        import::import_str(
            db.conn(),
            r#"
[[instrument_events]]
exchange = "ex"
pair = "btc_jpy"
ts = "2024-05-01"
kind = "delist_announced"
effective_at = "2024-05-20"

[[instrument_events]]
exchange = "ex"
pair = "btc_jpy"
ts = "2024-05-10"
kind = "trading_halted"
"#,
        )
        .unwrap();
        let c = Catalog::load(db.conn()).unwrap();
        assert_eq!(
            c.listing_at("ex", "btc_jpy", t("2024-05-15")),
            ListingStatus::Halted
        );
        assert_eq!(
            c.listing_at("ex", "btc_jpy", t("2024-05-21")),
            ListingStatus::Delisted {
                conversion_price: None
            }
        );
    }

    #[test]
    fn reimport_updates_period_and_rejects_non_jpy_fee() {
        let db = Db::open_in_memory().unwrap();
        import::import_str(db.conn(), CATALOG).unwrap();
        // ペア個別の手数料を終了させる（effective_to を追記して再取り込み）
        let s = import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "ex"
pair = "alt_jpy"
effective_from = "2024-01-15"
effective_to = "2024-03-01"
maker_rate = "0"
taker_rate = "0.002"
"#,
        )
        .unwrap();
        assert_eq!((s.inserted, s.updated), (0, 1));
        let c = Catalog::load(db.conn()).unwrap();
        assert_eq!(
            c.fee_at("ex", "alt_jpy", t("2024-02-15")).unwrap().taker,
            dec("0.002")
        );
        // 終了後は取引所共通の手数料に戻る
        assert_eq!(
            c.fee_at("ex", "alt_jpy", t("2024-03-15")).unwrap().taker,
            dec("0.001")
        );

        let err = import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "ex"
effective_from = "2025-01-01"
maker_rate = "0"
taker_rate = "0.001"
fee_currency = "BTC"
"#,
        );
        assert!(err.is_err());
        let n: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM fee_schedules", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3, "拒否した取り込みは何も残さない");

        // 有効な行の後に不正な行がある場合も、先行する行を含めて何も残さない
        let err = import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "ex"
effective_from = "2025-06-01"
maker_rate = "0"
taker_rate = "0.0009"

[[fee_schedules]]
exchange = "ex"
effective_from = "2025-07-01"
maker_rate = "0"
taker_rate = "0.001"
fee_currency = "BTC"
"#,
        );
        assert!(err.is_err());
        let n: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM fee_schedules", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3, "先行する有効な行もロールバックされる");
    }

    #[test]
    fn watchlist_by_time() {
        let c = catalog();
        assert_eq!(
            c.watchlist_at("main", t("2024-01-05")).unwrap(),
            vec!["BTC"]
        );
        assert_eq!(
            c.watchlist_at("main", t("2024-02-01")).unwrap(),
            vec!["ALT", "BTC"]
        );
        assert_eq!(
            c.watchlist_at("main", t("2024-03-01")).unwrap(),
            vec!["BTC"]
        );
        assert_eq!(
            c.withdrawal_fee_at("ex", "BTC", t("2024-05-01")).unwrap().0,
            dec("0.0006")
        );
    }
}
