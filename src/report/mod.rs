//! 実行結果の要約と CSV 出力。

pub mod tax;

use std::io::Write;

use rusqlite::Connection;
use rusqlite::types::ValueRef;

use rust_decimal::Decimal;

use crate::domain::parse_dec;
use crate::{Error, Result};

/// CSV に出力できるテーブル・ビュー（実行 ID で絞り込む）。
pub const EXPORTABLE: &[&str] = &[
    "decisions",
    "orders",
    "fills",
    "cost_basis_events",
    "transfers",
    "equity_snapshots",
    "benchmark_snapshots",
    "v_daily_pnl",
    "v_vs_benchmark",
    "v_benchmark_final",
    "v_event_pnl_split",
    "v_tax_yearly_moving_avg",
];

fn value_to_string(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(_) => "<blob>".into(),
    }
}

/// 実行 ID で絞り込んだテーブル・ビューを CSV で書き出す。
pub fn export_csv<W: Write>(conn: &Connection, run_id: i64, table: &str, out: W) -> Result<usize> {
    if !EXPORTABLE.contains(&table) {
        return Err(Error::Invalid(format!(
            "出力できないテーブルです: {table}（対象: {}）",
            EXPORTABLE.join(", ")
        )));
    }
    // テーブル名は上の一覧で検証済み
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table} WHERE run_id = ?1"))?;
    let cols: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
    let mut w = csv::Writer::from_writer(out);
    w.write_record(&cols)?;
    let mut rows = stmt.query([run_id])?;
    let mut n = 0;
    while let Some(row) = rows.next()? {
        let rec: Vec<String> = (0..cols.len())
            .map(|i| row.get_ref(i).map(value_to_string))
            .collect::<std::result::Result<_, _>>()?;
        w.write_record(&rec)?;
        n += 1;
    }
    w.flush()?;
    Ok(n)
}

/// 実行要約を文字列で返す。
///
/// 金額は保存した 10 進文字列を `Decimal` で読み、集計から表示まで f64 を使わない。
/// （`v_run_summary` などのビューは閲覧ツール向けの表示用で、REAL に変換している。）
pub fn summary(conn: &Connection, run_id: i64) -> Result<String> {
    let row = conn.query_row(
        "SELECT mode, exchange, strategy, params_json, fee_mode, COALESCE(fee_exchange, exchange), initial_jpy
         FROM runs WHERE run_id = ?1",
        [run_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        },
    );
    let (mode, ex, strat, params, fee_mode, fee_ex, init) = match row {
        Ok(r) => r,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(Error::NotFound(format!("実行 {run_id}")));
        }
        Err(e) => return Err(e.into()),
    };
    let init = parse_dec(&init)?;

    // 評価額の推移から最終評価額・最大ドローダウン・平均集中度を求める
    let mut stmt = conn.prepare(
        "SELECT total_jpy, max_weight FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let (mut last, mut peak, mut max_dd) = (None::<Decimal>, Decimal::ZERO, Decimal::ZERO);
    let (mut weight_sum, mut n) = (Decimal::ZERO, 0u32);
    for row in rows {
        let (total, w) = row?;
        let total = parse_dec(&total)?;
        peak = peak.max(total);
        if peak > Decimal::ZERO {
            max_dd = max_dd.max((peak - total) / peak);
        }
        weight_sum += parse_dec(&w)?;
        n += 1;
        last = Some(total);
    }

    // 約定・手数料・滑り
    let mut stmt = conn.prepare("SELECT fee_jpy, slippage_jpy FROM fills WHERE run_id = ?1")?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let (mut fills, mut fee, mut slip) = (0u64, Decimal::ZERO, Decimal::ZERO);
    for row in rows {
        let (f, s) = row?;
        fee += parse_dec(&f)?;
        slip += parse_dec(&s)?;
        fills += 1;
    }

    let pct = |v: Decimal| format!("{}%", (v * Decimal::ONE_HUNDRED).round_dp(2));
    let yen = |v: Decimal| format!("{} 円", v.round_dp(0));
    let mut s = String::new();
    s.push_str(&format!(
        "実行 {run_id}（{mode}） 取引所 {ex} 戦略 {strat} {params}\n"
    ));
    s.push_str(&format!("手数料: {fee_mode}（参照先 {fee_ex}）\n"));
    match last {
        Some(fin) => s.push_str(&format!(
            "元手 {} → 最終評価額 {}（{}）\n",
            yen(init),
            yen(fin),
            if init > Decimal::ZERO {
                pct(fin / init - Decimal::ONE)
            } else {
                "-".into()
            }
        )),
        None => s.push_str(&format!("元手 {} → 評価額の記録なし\n", yen(init))),
    }
    let avg_w = if n > 0 {
        pct(weight_sum / Decimal::from(n))
    } else {
        "-".into()
    };
    s.push_str(&format!(
        "最大ドローダウン {}  平均集中度 {avg_w}\n",
        pct(max_dd)
    ));
    s.push_str(&format!(
        "約定 {fills} 件  手数料 {}  滑り {}\n",
        yen(fee),
        yen(slip)
    ));

    s.push_str("比較基準との差（最終評価額 − 比較基準）:\n");
    let mut stmt = conn.prepare(
        "SELECT b.benchmark,
                (SELECT value_jpy FROM benchmark_snapshots x
                  WHERE x.run_id = b.run_id AND x.benchmark = b.benchmark ORDER BY x.ts DESC LIMIT 1)
         FROM benchmarks b WHERE b.run_id = ?1 ORDER BY b.benchmark",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (b, v) = row?;
        match (v, last) {
            (Some(v), Some(fin)) => {
                let v = parse_dec(&v)?;
                let diff = (fin - v).round_dp(0);
                let sign = if diff >= Decimal::ZERO { "+" } else { "" };
                s.push_str(&format!("  {b}: {}（差 {sign}{diff} 円）\n", yen(v)));
            }
            _ => s.push_str(&format!("  {b}: 記録なし\n")),
        }
    }
    s.push_str("※ 本ツールは投資助言を行いません。結果は検証用の参考値です。\n");
    Ok(s)
}
