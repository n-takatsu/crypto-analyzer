//! 年別の損益集計（総平均法）。移動平均法は `v_tax_yearly_moving_avg` を使う。
//!
//! 総平均法: 年間の（年初の保有の取得額 ＋ その年の取得額）÷（年初の保有数量 ＋ その年の取得数量）を
//! その年の 1 単位あたり取得単価とし、売却の実現損益を計算する。税務上の最終的な判断は利用者が行うこと。

use std::collections::BTreeMap;

use rusqlite::Connection;
use rust_decimal::Decimal;

use crate::Result;
use crate::domain::{Timestamp, parse_dec};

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
