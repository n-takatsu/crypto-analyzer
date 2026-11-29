//! 実行結果の要約と CSV 出力。

pub mod tax;

use std::io::Write;

use rusqlite::Connection;
use rusqlite::types::ValueRef;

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

/// 実行要約（v_run_summary、v_benchmark_final）を文字列で返す。
pub fn summary(conn: &Connection, run_id: i64) -> Result<String> {
    let mut s = String::new();
    let row = conn.query_row(
        "SELECT mode, exchange, strategy, params_json, fee_mode, fee_exchange, initial_jpy, final_total_jpy,
                total_return, max_drawdown, avg_max_weight, fill_count, fee_total_jpy, slippage_total_jpy
         FROM v_run_summary WHERE run_id = ?1",
        [run_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, f64>(6)?,
                r.get::<_, Option<f64>>(7)?,
                r.get::<_, Option<f64>>(8)?,
                r.get::<_, Option<f64>>(9)?,
                r.get::<_, Option<f64>>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, Option<f64>>(12)?,
                r.get::<_, Option<f64>>(13)?,
            ))
        },
    );
    let (mode, ex, strat, params, fee_mode, fee_ex, init, fin, ret, dd, w, fills, fee, slip) =
        match row {
            Ok(r) => r,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(Error::NotFound(format!("実行 {run_id}")));
            }
            Err(e) => return Err(e.into()),
        };
    let pct = |v: Option<f64>| {
        v.map(|x| format!("{:.2}%", x * 100.0))
            .unwrap_or_else(|| "-".into())
    };
    let yen = |v: Option<f64>| {
        v.map(|x| format!("{x:.0} 円"))
            .unwrap_or_else(|| "-".into())
    };
    s.push_str(&format!(
        "実行 {run_id}（{mode}） 取引所 {ex} 戦略 {strat} {params}\n"
    ));
    s.push_str(&format!("手数料: {fee_mode}（参照先 {fee_ex}）\n"));
    s.push_str(&format!(
        "元手 {init:.0} 円 → 最終評価額 {}（{}）\n",
        yen(fin),
        pct(ret)
    ));
    s.push_str(&format!(
        "最大ドローダウン {}  平均集中度 {}\n",
        pct(dd),
        pct(w)
    ));
    s.push_str(&format!(
        "約定 {} 件  手数料 {}  滑り {}\n",
        fills.unwrap_or(0),
        yen(fee),
        yen(slip)
    ));
    s.push_str("比較基準との差（最終評価額 − 比較基準）:\n");
    let mut stmt = conn.prepare(
        "SELECT benchmark, final_benchmark_jpy, diff_jpy FROM v_benchmark_final WHERE run_id = ?1 ORDER BY benchmark",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, f64>(1)?,
            r.get::<_, f64>(2)?,
        ))
    })?;
    for row in rows {
        let (b, v, diff) = row?;
        s.push_str(&format!("  {b}: {v:.0} 円（差 {diff:+.0} 円）\n"));
    }
    s.push_str("※ 本ツールは投資助言を行いません。結果は検証用の参考値です。\n");
    Ok(s)
}
