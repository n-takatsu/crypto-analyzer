//! 時点ごとの条件参照（docs/architecture.md §4.3）。
//!
//! すべての問い合わせは「時刻 t で有効なもの」を返す。実行開始時に DB から読み込み、
//! tick ごとに DB を引かない。予定外の市場イベントを返す口は設けない（§13）。

pub mod export;
pub mod gaps;
pub mod import;
pub mod sync;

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

/// 利回りサービスの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum YieldKind {
    Staking,
    Lending,
}

impl YieldKind {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "staking" => Ok(YieldKind::Staking),
            "lending" => Ok(YieldKind::Lending),
            other => Err(Error::Invalid(format!(
                "利回りサービスの種類は staking か lending です: {other}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            YieldKind::Staking => "staking",
            YieldKind::Lending => "lending",
        }
    }

    /// `income_events.kind` / `cost_basis_events.kind`。
    pub fn income_kind(self) -> &'static str {
        match self {
            YieldKind::Staking => "staking_reward",
            YieldKind::Lending => "lending_fee",
        }
    }
}

/// 期間中の途中解約の条件。
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum EarlyExit {
    None,
    Allowed,
    /// 数量に対する手数料率。
    WithFee(Decimal),
}

/// 利回りサービスの条件（`yield_programs` の 1 行）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct YieldProgram {
    pub id: i64,
    pub exchange: ExchangeId,
    pub asset: Asset,
    pub kind: YieldKind,
    pub name: Option<String>,
    pub annual_rate: Decimal,
    pub lock_days: u32,
    pub unbonding_days: u32,
    pub early_exit: EarlyExit,
    pub payout_interval_days: u32,
    pub min_qty: Option<Decimal>,
    pub protected_on_default: bool,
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

/// 手数料を確かめられていない期間（`fee_unverified_periods`、#47）。
#[derive(Debug, Clone, PartialEq)]
pub struct UnverifiedFeePeriod {
    pub exchange: ExchangeId,
    pub pair: String,
    /// 公開 API の値が登録済みの行と違った（`changed`）なら true。しきい値より長く確かめて
    /// いなかっただけ（`unchecked`）なら false。
    pub changed: bool,
    /// 期間 `[from, to)`。`to` は今回確かめた時刻。
    pub from: Timestamp,
    pub to: Timestamp,
    pub detected_at: Timestamp,
    /// `changed` のときの、登録済みの値と公開 API の値（maker, taker）。
    pub old: Option<(Decimal, Decimal)>,
    pub new: Option<(Decimal, Decimal)>,
    /// `changed` の期間の中に適用開始のある行が足され、改定日を補ったとみなせるか。
    pub resolved: bool,
}

impl UnverifiedFeePeriod {
    /// 利用者に示す説明（`catalog gaps`・`catalog sync`・操作画面で同じ文を使う）。
    pub fn describe(&self) -> String {
        let span = format!("{}〜{}", self.from.to_jst_string(), self.to.to_jst_string());
        if !self.changed {
            return format!(
                "手数料を確かめていない期間 {span}（この間に改定されていても検出できません。改定されて元に戻った場合も含みます）"
            );
        }
        let values = match (self.old, self.new) {
            (Some((om, ot)), Some((nm, nt))) => format!(
                "maker {} / taker {} → maker {} / taker {}",
                crate::domain::fmt_dec(om),
                crate::domain::fmt_dec(ot),
                crate::domain::fmt_dec(nm),
                crate::domain::fmt_dec(nt)
            ),
            _ => "値の記録なし".to_string(),
        };
        if self.resolved {
            format!("改定日を補った期間 {span}（{values}）")
        } else {
            format!(
                "改定日が分からない期間 {span}（{values}。この期間にかかるバックテストは止まります。改定日からの行を条件ファイルに足してください）"
            )
        }
    }

    /// この期間のせいでバックテストを止めるか（改定日を補っていない `changed`）。
    pub fn blocks(&self) -> bool {
        self.changed && !self.resolved
    }

    fn overlaps(&self, from: Timestamp, to: Timestamp) -> bool {
        self.from < to && from < self.to
    }
}

/// 条件の読み取り口。
/// 市場イベント（`market_events`）のうち、売買ルールに使う項目。
#[derive(Debug, Clone, PartialEq)]
pub struct MarketEvent {
    pub id: i64,
    /// 発表・発生時刻。
    pub ts: Timestamp,
    /// 予定イベントなら true。
    pub scheduled: bool,
    pub category: String,
    pub title: String,
    /// 日程が公表された時刻（予定イベントのみ）。
    pub known_at: Option<Timestamp>,
    /// 分析で「イベント期間」とみなす範囲 `[window_from, window_to)`。
    pub window_from: Timestamp,
    pub window_to: Timestamp,
}

/// 市場イベントの写しの要約値（`runs.market_events_digest`）。イベントがなければ `None`。
///
/// 全項目を決まった順（ID 順）に JSON の配列にした文字列の FNV-1a（64 ビット）。JSON にすることで、
/// 文字列に区切り文字が含まれても項目の境界が一意に決まる。改ざんの検出ではなく、
/// 実行どうしで同じ版のイベントを使ったかを比べるためのもの。
pub fn market_events_digest(events: &[MarketEvent]) -> Option<String> {
    if events.is_empty() {
        return None;
    }
    let mut sorted: Vec<&MarketEvent> = events.iter().collect();
    sorted.sort_by_key(|e| e.id);
    let rows: Vec<serde_json::Value> = sorted
        .iter()
        .map(|e| {
            serde_json::json!([
                e.id,
                e.ts.ms(),
                e.scheduled,
                e.category,
                e.title,
                e.known_at.map(|k| k.ms()),
                e.window_from.ms(),
                e.window_to.ms()
            ])
        })
        .collect();
    let text = serde_json::Value::Array(rows).to_string();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Some(format!("{h:016x}"))
}

#[derive(Debug, Default)]
pub struct Catalog {
    market_events: Vec<MarketEvent>,
    instruments: HashMap<(ExchangeId, Asset), InstrumentInfo>,
    fees: HashMap<ExchangeId, Vec<Period<FeeRow>>>,
    withdrawal_fees: HashMap<(ExchangeId, Asset), Vec<Period<WithdrawalFee>>>,
    events: HashMap<(ExchangeId, String), Vec<InstrumentEvent>>,
    yield_programs: Vec<Period<YieldProgram>>,
    watchlists: HashMap<String, (i64, Vec<WatchMember>)>,
    unverified_fees: Vec<UnverifiedFeePeriod>,
}

fn opt_dec(s: Option<String>) -> Result<Option<Decimal>> {
    s.as_deref().map(parse_dec).transpose()
}

/// 時刻 t に `pair` に当てる手数料の行（ペア個別の指定を優先し、なければ取引所の全ペアへの指定。
/// それぞれ適用開始が最も新しいもの）。`Catalog::fee_at` と、改定日を補ったかの判定で同じ選び方を使う。
fn select_fee<'a>(
    rows: &'a [Period<FeeRow>],
    pair: &str,
    t: Timestamp,
) -> Option<&'a Period<FeeRow>> {
    let pick = |want_pair: Option<&str>| {
        rows.iter()
            .filter(|p| p.contains(t) && p.value.pair.as_deref() == want_pair)
            .max_by_key(|p| p.from)
    };
    pick(Some(pair)).or_else(|| pick(None))
}

/// 手数料の行のうち、ペア `pair` に当たるもの（ペア個別の指定と、取引所の全ペアへの指定）。
fn fee_rows_for<'a>(
    rows: &'a [Period<FeeRow>],
    pair: &'a str,
) -> impl Iterator<Item = &'a Period<FeeRow>> {
    rows.iter()
        .filter(move |p| p.value.pair.as_deref().is_none_or(|q| q == pair))
}

/// 確かめられていない期間を読み、`changed` の期間が補われたかを決める。
///
/// 補ったとみなすのは、次のどちらかのとき（PR #52 のレビュー）。
/// - 期間を記録した後に足された行（ID が記録した時点の最大値より大きい行）のうち、適用開始が期間の中に
///   あり、その時刻に `fee_at` が実際に選ぶ行があるとき（ペア個別の行に覆われた取引所全体の行や、
///   記録した時点ですでにあった行では補わない）
/// - 期間の始まりに `fee_at` が選ぶ行の料率が、記録した時点で期間の始まりに選んでいた行の料率と違うとき
///   （期間の始まりから改定後だったとして、その行を直したか、同じ時刻から始まる行を足した。記録した時点で
///   すでにあった料率の差では補わない）
fn load_unverified_fees(
    conn: &Connection,
    fees: &HashMap<ExchangeId, Vec<Period<FeeRow>>>,
) -> Result<Vec<UnverifiedFeePeriod>> {
    let mut stmt = conn.prepare(
        "SELECT exchange, pair, kind, period_from, period_to, detected_at,
                old_maker_rate, old_taker_rate, new_maker_rate, new_taker_rate, max_fee_schedule_id,
                start_maker_rate, start_taker_rate
         FROM fee_unverified_periods ORDER BY exchange, pair, period_from, period_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            [
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
            ],
            r.get::<_, i64>(10)?,
            [
                r.get::<_, Option<String>>(11)?,
                r.get::<_, Option<String>>(12)?,
            ],
        ))
    })?;
    let pair_of = |a: Option<String>, b: Option<String>| -> Result<Option<(Decimal, Decimal)>> {
        Ok(match (opt_dec(a)?, opt_dec(b)?) {
            (Some(m), Some(t)) => Some((m, t)),
            _ => None,
        })
    };
    let mut out = Vec::new();
    for row in rows {
        let (exchange, pair, kind, from, to, detected, [om, ot, nm, nt], max_id, [sm, st]) = row?;
        let (from, to) = (Timestamp(from), Timestamp(to));
        let changed = kind == "changed";
        let (old, new, start) = (pair_of(om, ot)?, pair_of(nm, nt)?, pair_of(sm, st)?);
        let rows = fees.get(&exchange).map(Vec::as_slice).unwrap_or(&[]);
        let resolved = changed
            && fee_rows_for(rows, &pair).any(|p| {
                p.value.id > max_id
                    && from < p.from
                    && p.from < to
                    && select_fee(rows, &pair, p.from).map(|s| s.value.id) == Some(p.value.id)
            })
            || changed
                && select_fee(rows, &pair, from).map(|s| (s.value.maker, s.value.taker)) != start;
        out.push(UnverifiedFeePeriod {
            exchange,
            pair,
            changed,
            from,
            to,
            detected_at: Timestamp(detected),
            old,
            new,
            resolved,
        });
    }
    Ok(out)
}

impl Catalog {
    /// DB から条件をすべて読み込む。すべての表を 1 つの読み取りのスナップショットで読む（途中で
    /// `catalog sync` が書き込んでも、改定期間と新しい行の片方だけを読まないように。PR #52 のレビュー）。
    /// 呼び出し側のトランザクションの中でも使えるように、セーブポイントにする。
    pub fn load(conn: &Connection) -> Result<Self> {
        conn.execute_batch("SAVEPOINT catalog_load")?;
        let result = Self::load_tables(conn);
        // 読むだけなので、成否にかかわらず解放する
        conn.execute_batch("RELEASE catalog_load")?;
        result
    }

    fn load_tables(conn: &Connection) -> Result<Self> {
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
        c.unverified_fees = load_unverified_fees(conn, &c.fees)?;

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
            "SELECT yield_program_id, exchange, asset, kind, name, effective_from, effective_to,
                    annual_rate, lock_days, unbonding_days, early_exit, early_exit_fee_rate,
                    payout_interval_days, min_qty, protected_on_default
             FROM yield_programs ORDER BY effective_from, yield_program_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                (
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ),
                (r.get::<_, i64>(5)?, r.get::<_, Option<i64>>(6)?),
                (
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, i64>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, i64>(14)?,
                ),
            ))
        })?;
        for row in rows {
            let ((id, ex, asset, kind, name), (from, to), terms) = row?;
            let (rate, lock, unbond, early, fee_rate, payout, min_qty, protected) = terms;
            let early_exit = match early.as_str() {
                "allowed" => EarlyExit::Allowed,
                "with_fee" => EarlyExit::WithFee(opt_dec(fee_rate)?.ok_or_else(|| {
                    Error::Invalid(format!("yield_programs {id} の early_exit_fee_rate"))
                })?),
                _ => EarlyExit::None,
            };
            let days = |v: i64, what: &str| {
                u32::try_from(v)
                    .map_err(|_| Error::Invalid(format!("yield_programs {id} の {what}: {v}")))
            };
            c.yield_programs.push(Period {
                from: Timestamp(from),
                to: to.map(Timestamp),
                value: YieldProgram {
                    id,
                    exchange: ex,
                    asset,
                    kind: YieldKind::parse(&kind)?,
                    name,
                    annual_rate: parse_dec(&rate)?,
                    lock_days: days(lock, "lock_days")?,
                    unbonding_days: days(unbond, "unbonding_days")?,
                    early_exit,
                    payout_interval_days: days(payout, "payout_interval_days")?.max(1),
                    min_qty: opt_dec(min_qty)?,
                    protected_on_default: protected != 0,
                },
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
        let mut stmt = conn.prepare(
            "SELECT market_event_id, ts, schedule_type, category, title, known_at, window_from, window_to
             FROM market_events ORDER BY ts, market_event_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(MarketEvent {
                id: r.get(0)?,
                ts: Timestamp(r.get(1)?),
                scheduled: r.get::<_, String>(2)? == "scheduled",
                category: r.get(3)?,
                title: r.get(4)?,
                known_at: r.get::<_, Option<i64>>(5)?.map(Timestamp),
                window_from: Timestamp(r.get(6)?),
                window_to: Timestamp(r.get(7)?),
            })
        })?;
        for row in rows {
            c.market_events.push(row?);
        }

        Ok(c)
    }

    /// 取引所で銘柄を売買する JPY ペア。
    pub fn instrument(&self, exchange: &str, asset: &str) -> Option<&InstrumentInfo> {
        self.instruments
            .get(&(exchange.to_string(), asset.to_string()))
    }

    /// 時刻 t に有効な売買手数料。ペア個別の指定を優先する。見つからなければエラー（0 とみなさない）。
    ///
    /// 公開 API で改定を見つけたが改定日が分からない期間（#47）にかかる時刻は、登録済みの行があっても
    /// エラーにする（その期間のどこかで料率が変わっており、どちらの値かを決められないため）。
    pub fn fee_at(&self, exchange: &str, pair: &str, t: Timestamp) -> Result<FeeRate> {
        if let Some(u) = self.unverified_fees.iter().find(|u| {
            u.blocks() && u.exchange == exchange && u.pair == pair && u.from <= t && t < u.to
        }) {
            return Err(Error::Invalid(format!(
                "{exchange} {pair} の手数料は、{}〜{} のどこかで{}変わっています（公開 API で {} に見つけました）。\
                 改定日を公式のお知らせで確かめ、その日からの行を、ペア（pair = \"{pair}\"）を書いて条件ファイルに足し、取り込んでください\
                 （確かめられていない期間は `catalog gaps` で一覧できます）",
                u.from.to_jst_string(),
                u.to.to_jst_string(),
                match (u.old, u.new) {
                    (Some((om, ot)), Some((nm, nt))) => format!(
                        " maker {} / taker {} から maker {} / taker {} に",
                        crate::domain::fmt_dec(om),
                        crate::domain::fmt_dec(ot),
                        crate::domain::fmt_dec(nm),
                        crate::domain::fmt_dec(nt)
                    ),
                    _ => String::new(),
                },
                u.detected_at.to_jst_string()
            )));
        }
        let rows = self.fees.get(exchange).map(Vec::as_slice).unwrap_or(&[]);
        let row = select_fee(rows, pair, t).ok_or_else(|| {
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

    /// `[from, to)` のうち、`exchange` `pair` に有効な手数料の行がない期間（#47）。古い順。
    pub fn missing_fee_periods(
        &self,
        exchange: &str,
        pair: &str,
        from: Timestamp,
        to: Timestamp,
    ) -> Vec<(Timestamp, Timestamp)> {
        let rows = self.fees.get(exchange).map(Vec::as_slice).unwrap_or(&[]);
        let mut spans: Vec<(Timestamp, Timestamp)> = fee_rows_for(rows, pair)
            .map(|p| (p.from, p.to.unwrap_or(Timestamp(i64::MAX))))
            .collect();
        spans.sort();
        let mut out = Vec::new();
        let mut cur = from;
        for (a, b) in spans {
            if cur >= to {
                break;
            }
            if b <= cur {
                continue;
            }
            if a > cur {
                out.push((cur, a.min(to)));
            }
            cur = cur.max(b);
        }
        if cur < to {
            out.push((cur, to));
        }
        out
    }

    /// `[from, to)` と重なる、手数料を確かめられていない期間（#47）。`exchange` `pair` が `None` なら絞らない。
    pub fn unverified_fee_periods(
        &self,
        exchange: Option<&str>,
        pair: Option<&str>,
        from: Timestamp,
        to: Timestamp,
    ) -> Vec<&UnverifiedFeePeriod> {
        self.unverified_fees
            .iter()
            .filter(|u| {
                exchange.is_none_or(|e| u.exchange == e)
                    && pair.is_none_or(|p| u.pair == p)
                    && u.overlaps(from, to)
            })
            .collect()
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

    /// 時刻 t に開始できる利回りサービスの条件。`name` を指定すればその名前のものに限る。
    /// 該当がなければ `None`、名前を指定せずに複数が該当すればエラー（どれを使うか決められないため）。
    pub fn yield_program_at(
        &self,
        exchange: &str,
        asset: &str,
        kind: YieldKind,
        name: Option<&str>,
        t: Timestamp,
    ) -> Result<Option<&YieldProgram>> {
        let found: Vec<&YieldProgram> = self
            .yield_programs
            .iter()
            .filter(|p| {
                p.contains(t)
                    && p.value.exchange == exchange
                    && p.value.asset == asset
                    && p.value.kind == kind
                    && name.is_none_or(|n| p.value.name.as_deref() == Some(n))
            })
            .map(|p| &p.value)
            .collect();
        match found.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            many => Err(Error::Invalid(format!(
                "{exchange} {asset} の {} 時点で有効な {} の条件が {} 件あります。実行設定で name を指定してください（{}）",
                t.to_jst_string(),
                kind.as_str(),
                many.len(),
                many.iter()
                    .map(|p| p.name.clone().unwrap_or_else(|| "(名前なし)".into()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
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

    /// 読み込んだ市場イベントすべて（実行の開始時に `run_market_events` へ写す）。
    pub fn market_events(&self) -> &[MarketEvent] {
        &self.market_events
    }

    /// 判断時刻 t の売買ルールに使える市場イベント: 予定イベント（`scheduled`）のうち、
    /// 日程が t までに公表されたもの（`known_at <= t`）。予定外のイベントと、日程の公表時刻が
    /// 未登録のイベントは含めない（判断時点より後の情報を使わないため、docs/architecture.md §13.2）。
    pub fn scheduled_events_known_at(&self, t: Timestamp) -> impl Iterator<Item = &MarketEvent> {
        self.market_events
            .iter()
            .filter(move |e| e.scheduled && e.known_at.is_some_and(|k| k <= t))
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
    fn yield_program_import_validation_and_reimport() {
        let db = Db::open_in_memory().unwrap();
        import::import_str(db.conn(), CATALOG).unwrap();
        let base = |extra: &str| {
            format!(
                "[[yield_programs]]\nexchange = \"ex\"\nasset = \"btc\"\nkind = \"lending\"\nname = \"p\"\neffective_from = \"2024-01-01\"\nannual_rate = \"0.01\"\nprotected_on_default = false\n{extra}"
            )
        };
        import::import_str(db.conn(), &base("lock_days = 30\n")).unwrap();
        // 同じ識別キーなら更新する
        let s = import::import_str(db.conn(), &base("lock_days = 60\n")).unwrap();
        assert_eq!((s.inserted, s.updated), (0, 1));
        let c = Catalog::load(db.conn()).unwrap();
        let p = c
            .yield_program_at("ex", "BTC", YieldKind::Lending, None, t("2024-02-01"))
            .unwrap()
            .unwrap();
        assert_eq!((p.lock_days, p.protected_on_default), (60, false));
        assert!(
            c.yield_program_at("ex", "BTC", YieldKind::Lending, None, t("2023-12-31"))
                .unwrap()
                .is_none()
        );
        assert!(
            c.yield_program_at("ex", "BTC", YieldKind::Staking, None, t("2024-02-01"))
                .unwrap()
                .is_none()
        );

        for bad in [
            base("early_exit = \"with_fee\"\n"),
            base("early_exit = \"sometimes\"\n"),
            base("early_exit = \"with_fee\"\nearly_exit_fee_rate = \"1.5\"\n"),
            base("payout_interval_days = 0\n"),
            base("").replace("\"0.01\"", "\"-0.01\""),
            base("").replace("\"lending\"", "\"mining\""),
            base("").replace("\"0.01\"", "\"要確認\""),
        ] {
            assert!(import::import_str(db.conn(), &bad).is_err(), "{bad}");
        }
        // 破綻時の保全は必須（不明のまま取り込まない）
        let no_protect = base("").replace("protected_on_default = false\n", "");
        assert!(import::import_str(db.conn(), &no_protect).is_err());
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

    #[test]
    fn digest_keeps_field_boundaries() {
        let ev = |category: &str, title: &str| MarketEvent {
            id: 1,
            ts: Timestamp(0),
            scheduled: true,
            category: category.into(),
            title: title.into(),
            known_at: None,
            window_from: Timestamp(0),
            window_to: Timestamp(1),
        };
        // 区切り文字を含む値でも、項目が違えば要約値も違う
        assert_ne!(
            market_events_digest(&[ev("fomc", "x|y")]),
            market_events_digest(&[ev("fomc|x", "y")])
        );
        assert_eq!(
            market_events_digest(&[ev("fomc", "x")]),
            market_events_digest(&[ev("fomc", "x")])
        );
        assert_eq!(market_events_digest(&[]), None);
    }
}
