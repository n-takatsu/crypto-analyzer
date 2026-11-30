//! リスク指標（#19）。複数のパターンを、損益とリスクで並べて比べるための値。
//!
//! 日次の損益率は、JST の日付ごとにその日最後の評価額（`equity_snapshots.total_jpy`）の前日に対する比
//! （初日は元手に対する比）とする（`v_daily_pnl` と同じ区切り）。集計時点 `as_of` を指定すると、
//! その時刻までの記録だけを使う（集計時点より後のデータを参照しない）。
//! 金額・比率は `Decimal` で計算し、平方根も `rust_decimal` の数学関数で求める（f64 を使わない）。

use rusqlite::Connection;
use rust_decimal::{Decimal, MathematicalOps};

use crate::domain::{Timestamp, parse_dec};
use crate::{Error, Result};

const DAY_MS: i64 = 86_400_000;
const JST_OFFSET_MS: i64 = 9 * 3_600_000;

/// 期間全体、または直近の何日かのリスク指標。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RiskStats {
    /// 日次の損益率の本数（日数）。
    pub days: usize,
    /// 日次の損益率の標準偏差（標本）。2 日未満なら `None`。
    pub volatility: Option<Decimal>,
    /// 下方偏差（損失の日だけの二乗平均の平方根。利益の日は 0 として数える）。日がなければ `None`。
    pub downside_deviation: Option<Decimal>,
    /// 最大ドローダウン（比率）。期間全体では元手を起点にする。
    pub max_drawdown: Decimal,
    /// 最悪の日の損益率と損益（円）。
    pub worst_day_return: Option<Decimal>,
    pub worst_day_jpy: Option<Decimal>,
}

/// 1 回の実行のリスク指標。
#[derive(Debug, Clone, PartialEq)]
pub struct RunRisk {
    pub run_id: i64,
    /// 期間全体。
    pub all: RiskStats,
    /// 直近 `window_days` 日（指定したときだけ）。
    pub recent: Option<RiskStats>,
    pub window_days: Option<usize>,
}

/// 日次の評価額（JST の日付ごとに、その日最後の評価額）。
fn daily_totals(conn: &Connection, run_id: i64, as_of: Option<Timestamp>) -> Result<Vec<Decimal>> {
    let mut stmt = conn.prepare(
        "SELECT ts, total_jpy FROM equity_snapshots
         WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2) ORDER BY ts",
    )?;
    let rows = stmt.query_map(rusqlite::params![run_id, as_of.map(|t| t.ms())], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut daily: Vec<(i64, Decimal)> = Vec::new();
    for row in rows {
        let (ts, total) = row?;
        let day = (ts + JST_OFFSET_MS).div_euclid(DAY_MS);
        let total = parse_dec(&total)?;
        match daily.last_mut() {
            Some((d, v)) if *d == day => *v = total,
            _ => daily.push((day, total)),
        }
    }
    Ok(daily.into_iter().map(|(_, v)| v).collect())
}

/// 評価額の列（`start` は起点の評価額）から指標を求める。
fn stats(start: Decimal, totals: &[Decimal]) -> RiskStats {
    let mut s = RiskStats {
        days: totals.len(),
        ..Default::default()
    };
    let mut returns = Vec::with_capacity(totals.len());
    let (mut prev, mut peak) = (start, start);
    for &v in totals {
        if prev > Decimal::ZERO {
            let r = v / prev - Decimal::ONE;
            returns.push(r);
            let pnl = v - prev;
            if s.worst_day_return.is_none_or(|w| r < w) {
                s.worst_day_return = Some(r);
                s.worst_day_jpy = Some(pnl);
            }
        }
        peak = peak.max(v);
        if peak > Decimal::ZERO {
            s.max_drawdown = s.max_drawdown.max((peak - v) / peak);
        }
        prev = v;
    }
    let n = Decimal::from(returns.len());
    if returns.len() >= 2 {
        let mean = returns.iter().sum::<Decimal>() / n;
        let var = returns
            .iter()
            .map(|r| (r - mean) * (r - mean))
            .sum::<Decimal>()
            / Decimal::from(returns.len() - 1);
        s.volatility = var.sqrt();
    }
    if !returns.is_empty() {
        let down = returns
            .iter()
            .map(|r| (*r).min(Decimal::ZERO))
            .map(|r| r * r)
            .sum::<Decimal>()
            / n;
        s.downside_deviation = down.sqrt();
    }
    s
}

/// 実行のリスク指標を求める。`window_days` を指定すると、直近その日数分の指標も求める
/// （起点はその直前の日の評価額）。`as_of` を指定すると、その時刻までの記録だけを使う。
pub fn run_risk(
    conn: &Connection,
    run_id: i64,
    as_of: Option<Timestamp>,
    window_days: Option<usize>,
) -> Result<RunRisk> {
    let initial: Option<String> = conn
        .query_row(
            "SELECT initial_jpy FROM runs WHERE run_id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .ok();
    let initial = parse_dec(&initial.ok_or_else(|| Error::NotFound(format!("実行 {run_id}")))?)?;
    let totals = daily_totals(conn, run_id, as_of)?;
    let all = stats(initial, &totals);
    let recent = window_days.filter(|n| *n > 0).map(|n| {
        let k = totals.len().saturating_sub(n);
        let start = if k == 0 { initial } else { totals[k - 1] };
        stats(start, &totals[k..])
    });
    Ok(RunRisk {
        run_id,
        all,
        recent,
        window_days: window_days.filter(|n| *n > 0),
    })
}

/// 利用者が決める閾値でのリスク区分。`thresholds` は昇順で、値が `thresholds[i]` 以下なら区分 i。
/// どれも超えれば最後の区分。区分の名前は閾値が 2 つなら「低・中・高」、それ以外は「区分 1」から。
pub fn risk_bucket(value: Decimal, thresholds: &[Decimal]) -> String {
    let i = thresholds
        .iter()
        .position(|t| value <= *t)
        .unwrap_or(thresholds.len());
    if thresholds.len() == 2 {
        ["低", "中", "高"][i].to_string()
    } else {
        format!("区分 {}", i + 1)
    }
}

/// リスク区分に使う指標。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RiskMeasure {
    #[default]
    MaxDrawdown,
    Volatility,
    DownsideDeviation,
}

impl RiskMeasure {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "max_drawdown" => Ok(RiskMeasure::MaxDrawdown),
            "volatility" => Ok(RiskMeasure::Volatility),
            "downside_deviation" => Ok(RiskMeasure::DownsideDeviation),
            other => Err(Error::Invalid(format!(
                "リスク区分の指標は max_drawdown・volatility・downside_deviation のいずれかです: {other}"
            ))),
        }
    }

    fn label(self) -> &'static str {
        match self {
            RiskMeasure::MaxDrawdown => "最大ドローダウン",
            RiskMeasure::Volatility => "日次の変動",
            RiskMeasure::DownsideDeviation => "下方偏差",
        }
    }

    fn value(self, s: &RiskStats) -> Option<Decimal> {
        match self {
            RiskMeasure::MaxDrawdown => Some(s.max_drawdown),
            RiskMeasure::Volatility => s.volatility,
            RiskMeasure::DownsideDeviation => s.downside_deviation,
        }
    }
}

/// 並べる順。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RiskSort {
    #[default]
    RunId,
    /// 損益率の高い順。
    Return,
    /// 最大ドローダウンの小さい順。
    MaxDrawdown,
    /// 日次の変動の小さい順。
    Volatility,
}

impl RiskSort {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "run" => Ok(RiskSort::RunId),
            "return" => Ok(RiskSort::Return),
            "max_drawdown" => Ok(RiskSort::MaxDrawdown),
            "volatility" => Ok(RiskSort::Volatility),
            other => Err(Error::Invalid(format!(
                "並べる順は run・return・max_drawdown・volatility のいずれかです: {other}"
            ))),
        }
    }
}

/// リスクの比較表の条件。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RiskOptions {
    /// 集計時点。この時刻までの記録だけを使う。`None` なら記録の最後まで。
    pub as_of: Option<Timestamp>,
    /// 直近の何日分の指標も出すか。
    pub window_days: Option<usize>,
    /// リスク区分に使う指標と閾値（昇順）。閾値がなければ区分を出さない。
    pub bucket_by: RiskMeasure,
    pub levels: Vec<Decimal>,
    pub sort: RiskSort,
}

/// 比較表の 1 行。
#[derive(Debug, Clone, PartialEq)]
pub struct RiskRow {
    pub run_id: i64,
    /// 複数パターンの比較の候補の名前（`note` の「候補 …」）。
    pub label: Option<String>,
    pub status: String,
    pub strategy: String,
    pub params_json: String,
    pub initial_jpy: Decimal,
    /// 集計時点の評価額と損益率。
    pub total_jpy: Option<Decimal>,
    pub total_return: Option<Decimal>,
    /// 集計時点の BTC 保有（比較基準）との差。
    pub diff_vs_hold_btc: Option<Decimal>,
    pub risk: RunRisk,
    pub bucket: Option<String>,
}

fn label_from_note(note: Option<&str>) -> Option<String> {
    let rest = note?.strip_prefix("候補 ")?;
    Some(rest.split(':').next().unwrap_or(rest).trim().to_string())
}

/// 実行ごとのリスクの比較表の行を求める。
pub fn risk_rows(conn: &Connection, run_ids: &[i64], opts: &RiskOptions) -> Result<Vec<RiskRow>> {
    // 集計の途中で書き込まれても食い違わないよう、1 つの読み取りスナップショットで読む
    conn.execute_batch("SAVEPOINT report_risk")?;
    let result = risk_rows_inner(conn, run_ids, opts);
    conn.execute_batch("RELEASE report_risk")?;
    result
}

fn risk_rows_inner(conn: &Connection, run_ids: &[i64], opts: &RiskOptions) -> Result<Vec<RiskRow>> {
    let as_of = opts.as_of.map(|t| t.ms());
    let mut rows = Vec::with_capacity(run_ids.len());
    for &id in run_ids {
        let row = conn.query_row(
            "SELECT status, strategy, params_json, initial_jpy, note FROM runs WHERE run_id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        );
        let (status, strategy, params_json, initial, note) = match row {
            Ok(r) => r,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(Error::NotFound(format!("実行 {id}")));
            }
            Err(e) => return Err(e.into()),
        };
        let initial_jpy = parse_dec(&initial)?;
        let last = |sql: &str| -> Result<Option<Decimal>> {
            let v: Option<String> = conn
                .query_row(sql, rusqlite::params![id, as_of], |r| r.get(0))
                .ok();
            v.as_deref().map(parse_dec).transpose()
        };
        let total_jpy = last(
            "SELECT total_jpy FROM equity_snapshots WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2)
             ORDER BY ts DESC LIMIT 1",
        )?;
        let hold_btc = last(
            "SELECT value_jpy FROM benchmark_snapshots
             WHERE run_id = ?1 AND benchmark = 'hold:BTC' AND (?2 IS NULL OR ts <= ?2)
             ORDER BY ts DESC LIMIT 1",
        )?;
        let risk = run_risk(conn, id, opts.as_of, opts.window_days)?;
        let bucket = (!opts.levels.is_empty())
            .then(|| opts.bucket_by.value(&risk.all))
            .flatten()
            .map(|v| risk_bucket(v, &opts.levels));
        rows.push(RiskRow {
            run_id: id,
            label: label_from_note(note.as_deref()),
            status,
            strategy,
            params_json,
            initial_jpy,
            total_jpy,
            total_return: total_jpy
                .filter(|_| initial_jpy > Decimal::ZERO)
                .map(|v| v / initial_jpy - Decimal::ONE),
            diff_vs_hold_btc: total_jpy.zip(hold_btc).map(|(v, b)| v - b),
            risk,
            bucket,
        });
    }
    // 並べ替え（同じ値なら実行 ID の順）。値がない行は後ろに置く
    let key = |r: &RiskRow| -> Option<Decimal> {
        match opts.sort {
            RiskSort::RunId => None,
            RiskSort::Return => r.total_return.map(|v| -v),
            RiskSort::MaxDrawdown => Some(r.risk.all.max_drawdown),
            RiskSort::Volatility => r.risk.all.volatility,
        }
    };
    if opts.sort != RiskSort::RunId {
        rows.sort_by(|a, b| match (key(a), key(b)) {
            (Some(x), Some(y)) => x.cmp(&y).then(a.run_id.cmp(&b.run_id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.run_id.cmp(&b.run_id),
        });
    }
    Ok(rows)
}

fn pct(v: Decimal) -> String {
    // 0 でも小数 2 桁で表示し、列の見た目をそろえる
    format!("{:.2}%", (v * Decimal::from(100)).round_dp(2))
}

fn opt_pct(v: Option<Decimal>) -> String {
    v.map(pct).unwrap_or_else(|| "-".into())
}

fn opt_yen(v: Option<Decimal>) -> String {
    v.map(|x| format!("{} 円", x.round_dp(0)))
        .unwrap_or_else(|| "-".into())
}

/// リスクの比較表（Markdown の表）。
pub fn risk_table(conn: &Connection, run_ids: &[i64], opts: &RiskOptions) -> Result<String> {
    let rows = risk_rows(conn, run_ids, opts)?;
    let mut s = String::from(
        "実行 | 候補 | 状態 | 戦略 | パラメータ | 評価額 | 損益率 | BTC保有との差 | 最大DD | 日次の変動 | 下方偏差 | 最悪の日",
    );
    if let Some(n) = opts.window_days {
        s.push_str(&format!(" | 直近{n}日の変動 | 直近{n}日の最大DD"));
    }
    if !opts.levels.is_empty() {
        s.push_str(&format!(" | 区分（{}）", opts.bucket_by.label()));
    }
    s.push('\n');
    for r in &rows {
        let a = &r.risk.all;
        s.push_str(&format!(
            "{} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}",
            r.run_id,
            r.label.as_deref().unwrap_or("-"),
            r.status,
            r.strategy,
            r.params_json,
            opt_yen(r.total_jpy),
            opt_pct(r.total_return),
            opt_yen(r.diff_vs_hold_btc),
            pct(a.max_drawdown),
            opt_pct(a.volatility),
            opt_pct(a.downside_deviation),
            match (a.worst_day_return, a.worst_day_jpy) {
                (Some(p), Some(y)) => format!("{}（{} 円）", pct(p), y.round_dp(0)),
                _ => "-".into(),
            }
        ));
        if opts.window_days.is_some() {
            let rec = r.risk.recent.as_ref();
            s.push_str(&format!(
                " | {} | {}",
                opt_pct(rec.and_then(|x| x.volatility)),
                rec.map(|x| pct(x.max_drawdown))
                    .unwrap_or_else(|| "-".into())
            ));
        }
        if !opts.levels.is_empty() {
            s.push_str(&format!(" | {}", r.bucket.as_deref().unwrap_or("-")));
        }
        s.push('\n');
    }
    s.push_str("※ 日次の変動・下方偏差は JST の日ごとの損益率から求めた値です。最大DDは元手を起点にした値です。\n");
    if let Some(t) = opts.as_of {
        s.push_str(&format!(
            "※ {} までの記録で集計しています。\n",
            t.to_jst_string()
        ));
    }
    if !opts.levels.is_empty() {
        s.push_str(&format!(
            "※ 区分は{}を閾値 {} で分けたもので、利用者が決めた区切りです。\n",
            opts.bucket_by.label(),
            opts.levels
                .iter()
                .map(|v| pct(*v))
                .collect::<Vec<_>>()
                .join("・")
        ));
    }
    s.push_str("※ 比較は参考です。良し悪しの判断や推奨は行いません。動いている候補の設定を自動で切り替えることもしません。\n");
    s.push_str("※ 本ツールは投資助言を行いません。結果は検証用の参考値です。\n");
    Ok(s)
}

/// リスクの比較表を CSV で書き出す。書いた行数（見出しを除く）を返す。
pub fn risk_csv<W: std::io::Write>(
    conn: &Connection,
    run_ids: &[i64],
    opts: &RiskOptions,
    out: W,
) -> Result<usize> {
    let rows = risk_rows(conn, run_ids, opts)?;
    let mut w = csv::Writer::from_writer(out);
    w.write_record([
        "run_id",
        "label",
        "status",
        "strategy",
        "params_json",
        "initial_jpy",
        "total_jpy",
        "total_return",
        "diff_vs_hold_btc_jpy",
        "days",
        "max_drawdown",
        "volatility",
        "downside_deviation",
        "worst_day_return",
        "worst_day_jpy",
        "window_days",
        "recent_volatility",
        "recent_max_drawdown",
        "bucket",
    ])?;
    let d = |v: Option<Decimal>| v.map(|x| x.normalize().to_string()).unwrap_or_default();
    for r in &rows {
        let a = &r.risk.all;
        let rec = r.risk.recent.as_ref();
        w.write_record([
            r.run_id.to_string(),
            r.label.clone().unwrap_or_default(),
            r.status.clone(),
            r.strategy.clone(),
            r.params_json.clone(),
            d(Some(r.initial_jpy)),
            d(r.total_jpy),
            d(r.total_return),
            d(r.diff_vs_hold_btc),
            a.days.to_string(),
            d(Some(a.max_drawdown)),
            d(a.volatility),
            d(a.downside_deviation),
            d(a.worst_day_return),
            d(a.worst_day_jpy),
            r.risk
                .window_days
                .map(|n| n.to_string())
                .unwrap_or_default(),
            d(rec.and_then(|x| x.volatility)),
            d(rec.map(|x| x.max_drawdown)),
            r.bucket.clone().unwrap_or_default(),
        ])?;
    }
    w.flush()?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    #[test]
    fn stats_from_a_known_series() {
        // 元手 100 → 110（+10%）→ 99（−10%）→ 108.9（+10%）
        let s = stats(dec("100"), &[dec("110"), dec("99"), dec("108.9")]);
        assert_eq!(s.days, 3);
        // 損益率 0.1, −0.1, 0.1 の平均 1/30、標本分散 (2×(1/15)²+(2/15)²)/2 = 0.01333…、標準偏差 ≈ 0.11547
        assert_eq!(s.volatility.unwrap().round_dp(5), dec("0.11547"));
        // 下方偏差: (0 + 0.01 + 0) / 3 の平方根 ≈ 0.05774
        assert_eq!(s.downside_deviation.unwrap().round_dp(5), dec("0.05774"));
        // 最大ドローダウン: 110 → 99 の 10%
        assert_eq!(s.max_drawdown, dec("0.1"));
        assert_eq!(s.worst_day_return.unwrap().round_dp(6), dec("-0.1"));
        assert_eq!(s.worst_day_jpy, Some(dec("-11")));
        // 1 日だけなら標準偏差は求めない
        assert_eq!(stats(dec("100"), &[dec("101")]).volatility, None);
    }

    #[test]
    fn buckets_by_thresholds() {
        let th = [dec("0.1"), dec("0.25")];
        assert_eq!(risk_bucket(dec("0.05"), &th), "低");
        assert_eq!(risk_bucket(dec("0.1"), &th), "低");
        assert_eq!(risk_bucket(dec("0.2"), &th), "中");
        assert_eq!(risk_bucket(dec("0.3"), &th), "高");
        assert_eq!(risk_bucket(dec("0.3"), &[dec("0.1")]), "区分 2");
    }
}
