//! 年別の損益集計（総平均法）。移動平均法は `v_tax_yearly_moving_avg` を使う。
//!
//! 総平均法: 年間の（年初の保有の取得額 ＋ その年の取得額）÷（年初の保有数量 ＋ その年の取得数量）を
//! その年の 1 単位あたり取得単価とし、売却の実現損益を計算する。税務上の最終的な判断は利用者が行うこと。

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension};
use rust_decimal::Decimal;

use crate::domain::{Timestamp, parse_dec};
use crate::engine::TaxConfig;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct YearlyTotalAverage {
    pub year: i32,
    pub asset: String,
    pub unit_cost: Decimal,
    pub realized_pnl_jpy: Decimal,
}

fn jst_year(t: Timestamp) -> i32 {
    use chrono::Datelike;
    t.plus_ms(9 * 3_600_000)
        .to_utc()
        .map(|d| d.year())
        .unwrap_or(0)
}

/// 実行の取得・処分記録から総平均法の年別損益を計算する。
pub fn total_average(conn: &Connection, run_id: i64) -> Result<Vec<YearlyTotalAverage>> {
    let mut stmt = conn.prepare(
        "SELECT ts, asset, kind, qty_change, jpy_amount FROM cost_basis_events
         WHERE run_id = ?1 ORDER BY ts, event_id",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    // (asset, year) -> [取得数量, 取得額, 売却数量, 売却額, その他の減少数量]
    let mut by: BTreeMap<(String, i32), [Decimal; 5]> = BTreeMap::new();
    for row in rows {
        let (ts, asset, kind, q, amt) = row?;
        let (q, amt) = (parse_dec(&q)?, parse_dec(&amt)?);
        let e = by.entry((asset, jst_year(Timestamp(ts)))).or_default();
        match kind.as_str() {
            "buy" | "staking_reward" | "lending_fee" => {
                e[0] += q;
                e[1] += amt;
            }
            "sell" | "forced_conversion" => {
                e[2] += -q;
                e[3] += amt;
            }
            // 送金手数料・途中解約手数料・毀損は数量の減少のみ（損益には含めない。税務上の扱いは要確認）
            _ => e[4] += -q,
        }
    }
    let mut out = Vec::new();
    // 銘柄ごとに年をまたいで繰り越す
    let mut carry: BTreeMap<String, (Decimal, Decimal)> = BTreeMap::new(); // 数量, 取得額
    for ((asset, year), [bq, bamt, sq, samt, oq]) in by {
        let (cq, camt) = carry.get(&asset).copied().unwrap_or_default();
        let total_q = cq + bq;
        let unit = if total_q > Decimal::ZERO {
            (camt + bamt) / total_q
        } else {
            Decimal::ZERO
        };
        let realized = samt - unit * sq;
        let end_q = total_q - sq - oq;
        carry.insert(asset.clone(), (end_q, unit * end_q));
        out.push(YearlyTotalAverage {
            year,
            asset,
            unit_cost: unit,
            realized_pnl_jpy: realized,
        });
    }
    Ok(out)
}

/// 年別の所得（ステーキング報酬・貸借料。受取時の時価）。
#[derive(Debug, Clone, PartialEq)]
pub struct YearlyIncome {
    pub year: i32,
    pub asset: String,
    /// `staking_reward` または `lending_fee`
    pub kind: String,
    pub qty: Decimal,
    pub jpy: Decimal,
}

/// 実行の報酬・貸借料を JST の暦年・銘柄・種類ごとに集計する。
pub fn yearly_income(conn: &Connection, run_id: i64) -> Result<Vec<YearlyIncome>> {
    let mut stmt = conn.prepare(
        "SELECT ts, asset, kind, qty, jpy_value FROM income_events WHERE run_id = ?1 ORDER BY ts",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    let mut by: BTreeMap<(i32, String, String), (Decimal, Decimal)> = BTreeMap::new();
    for row in rows {
        let (ts, asset, kind, q, v) = row?;
        let e = by
            .entry((jst_year(Timestamp(ts)), asset, kind))
            .or_default();
        e.0 += parse_dec(&q)?;
        e.1 += parse_dec(&v)?;
    }
    Ok(by
        .into_iter()
        .map(|((year, asset, kind), (qty, jpy))| YearlyIncome {
            year,
            asset,
            kind,
            qty,
            jpy,
        })
        .collect())
}

/// 税額の見込み（#22）。税率は実行設定の `[tax]`（`runs.tax_json`）で利用者が決めたもの。
/// 税率の期間（#23）があれば、実現損益は売却の時点の税率、含み益は最終時点の税率で見込む。
#[derive(Debug, Clone, PartialEq)]
pub struct TaxEstimate {
    /// 最終時点（含み益の見込みに使う）の税率。
    pub rate: Decimal,
    /// 売却済みの実現損益の合計（移動平均法、`cost_basis_events.realized_pnl_jpy`）。
    pub realized_pnl_jpy: Decimal,
    /// 税率の期間ごとの実現損益（期間の開始時刻。最初の期間より前は `None`、税率、実現損益）。
    /// 実現損益のある期間だけを古い順に並べる。
    pub realized_by_rate: Vec<(Option<Timestamp>, Decimal, Decimal)>,
    /// 最終時点の保有の評価額（JPY を除く）。
    pub holdings_value_jpy: Decimal,
    /// 最終時点の保有の取得価額（移動平均法）。
    pub holdings_cost_jpy: Decimal,
}

impl TaxEstimate {
    /// 含み益（評価額 − 取得価額）。売らない間は実現しない。
    pub fn unrealized_pnl_jpy(&self) -> Decimal {
        self.holdings_value_jpy - self.holdings_cost_jpy
    }

    /// 実現損益にかかる税額の見込み。税率の期間ごとに損益を合計し、利益の期間にその税率を当てる
    /// （期間をまたぐ損益の通算はしない）。
    pub fn tax_on_realized_jpy(&self) -> Decimal {
        self.realized_by_rate
            .iter()
            .map(|(_, rate, pnl)| (*pnl).max(Decimal::ZERO) * *rate)
            .sum::<Decimal>()
            .round_dp(0)
    }

    /// いま全部売った場合に含み益にかかる税額の見込み（含み損なら 0）。
    pub fn tax_on_unrealized_jpy(&self) -> Decimal {
        (self.unrealized_pnl_jpy().max(Decimal::ZERO) * self.rate).round_dp(0)
    }
}

/// 実行の税額の見込みを求める。税率の設定がない実行、評価額の記録がない実行では `None`。
pub fn estimate(conn: &Connection, run_id: i64) -> Result<Option<TaxEstimate>> {
    let tax_json: Option<String> = conn
        .query_row(
            "SELECT tax_json FROM runs WHERE run_id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(tax_json) = tax_json else {
        return Ok(None);
    };
    let v: serde_json::Value = serde_json::from_str(&tax_json)
        .map_err(|e| Error::Invalid(format!("runs.tax_json を読めません: {e}")))?;
    let cfg = TaxConfig::from_json(&v)?;
    let last: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT ts, total_jpy, jpy_balance FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts DESC LIMIT 1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((last_ts, total, jpy)) = last else {
        return Ok(None);
    };
    let mut realized = Decimal::ZERO;
    // 税率の期間の番号（0 は最初の期間より前）ごとの実現損益
    let mut by: BTreeMap<usize, Decimal> = BTreeMap::new();
    let mut stmt =
        conn.prepare("SELECT ts, realized_pnl_jpy FROM cost_basis_events WHERE run_id = ?1")?;
    for r in stmt.query_map([run_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })? {
        let (ts, pnl) = r?;
        let pnl = parse_dec(&pnl)?;
        realized += pnl;
        if pnl.is_zero() {
            continue;
        }
        let k = cfg
            .periods
            .iter()
            .take_while(|(from, _)| *from <= Timestamp(ts))
            .count();
        *by.entry(k).or_default() += pnl;
    }
    let realized_by_rate = by
        .into_iter()
        .map(|(k, pnl)| match k {
            0 => (None, cfg.rate, pnl),
            k => (Some(cfg.periods[k - 1].0), cfg.periods[k - 1].1, pnl),
        })
        .collect();
    // 銘柄ごとの最後の記録の数量 × 移動平均の取得単価
    let mut stmt = conn.prepare(
        "SELECT qty_after, avg_cost_after FROM cost_basis_events e
         WHERE run_id = ?1 AND event_id = (
             SELECT event_id FROM cost_basis_events x
             WHERE x.run_id = e.run_id AND x.asset = e.asset ORDER BY x.ts DESC, x.event_id DESC LIMIT 1)",
    )?;
    let mut cost = Decimal::ZERO;
    for r in stmt.query_map([run_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (q, c) = r?;
        cost += parse_dec(&q)? * parse_dec(&c)?;
    }
    Ok(Some(TaxEstimate {
        rate: cfg.rate_at(Timestamp(last_ts)),
        realized_pnl_jpy: realized,
        realized_by_rate,
        holdings_value_jpy: parse_dec(&total)? - parse_dec(&jpy)?,
        holdings_cost_jpy: cost.round_dp(0),
    }))
}
