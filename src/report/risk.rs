//! リスク指標（#19）。複数のパターンを、損益とリスクで並べて比べるための値。
//!
//! 日次の損益率は、JST の日付ごとにその日最後の評価額（`equity_snapshots.total_jpy`）の前日に対する比
//! （初日は元手に対する比）とする（`v_daily_pnl` と同じ区切り）。集計時点 `as_of` を指定すると、
//! その時刻までの記録だけを使う（集計時点より後のデータを参照しない）。
//! 金額・比率は `Decimal` で計算し、平方根も `rust_decimal` の数学関数で求める（f64 を使わない）。

use rusqlite::{Connection, OptionalExtension};
use rust_decimal::{Decimal, MathematicalOps};

use super::TwrIndex;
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
    /// 最大ドローダウン（比率）。JST の日ごとの最後の評価額（日次終値）で求める。期間全体では元手を、
    /// 直近の期間ではその直前の日の評価額を起点にする。対象の日に評価額の記録がなければ `None`（欠測）。
    pub max_drawdown: Option<Decimal>,
    /// 最悪の日の損益率と損益（円。入金を除く）。
    pub worst_day_return: Option<Decimal>,
    pub worst_day_jpy: Option<Decimal>,
    /// 期間の損益率（入金を考えた時間加重。入金のない実行では評価額 ÷ 起点 − 1）。記録がなければ `None`。
    pub total_return: Option<Decimal>,
}

/// 1 回の実行のリスク指標。
#[derive(Debug, Clone, PartialEq)]
pub struct RunRisk {
    pub run_id: i64,
    /// 期間全体。
    pub all: RiskStats,
    /// 直近 `window_days` 日（JST の暦日。指定したときだけ）。
    pub recent: Option<RiskStats>,
    pub window_days: Option<usize>,
    /// デモの中断した区間（`run_gaps`）を除いた期間全体の指標（除くよう指定したときだけ、#20）。
    /// 中断をまたぐ日の損益率を数えず、残りの日の損益率をつないで求める。`days` は残った日数。
    pub excluding_gaps: Option<RiskStats>,
}

/// JST の日付（UNIX 時刻を JST に換算した日の通し番号）。
fn jst_day(t: Timestamp) -> i64 {
    (t.ms() + JST_OFFSET_MS).div_euclid(DAY_MS)
}

/// 日ごとの点（JST の日付ごとに、その日最後の記録）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct DayPoint {
    day: i64,
    /// その日最後の記録の時刻（UTC ms）。中断した区間との重なりを見るのに使う。
    ts: i64,
    /// その日最後の評価額と、元手と入金の累計。
    value: Decimal,
    deposited: Decimal,
    /// 入金を考えた時間加重の指数（実行の起点を 1 とする）。記録した時点ごとに積み上げた値。
    index: Decimal,
}

impl DayPoint {
    /// 実行の起点（元手）。
    fn start(initial: Decimal) -> Self {
        DayPoint {
            day: i64::MIN,
            ts: i64::MIN,
            value: initial,
            deposited: initial,
            index: Decimal::ONE,
        }
    }
}

/// 日ごとの点を返す。時間加重の指数は、記録した時点ごと（入金直前の評価額を含む）に積み上げてから
/// 日ごとに区切る（日の途中の入金でも、入金前の値動きを取りこぼさない）。
/// 入金の累計が元手より小さい行（列の既定値のまま）は元手として扱う。
fn daily_totals(
    conn: &Connection,
    run_id: i64,
    as_of: Option<Timestamp>,
    initial: Decimal,
) -> Result<Vec<DayPoint>> {
    let mut stmt = conn.prepare(
        "SELECT ts, total_jpy, deposited_jpy, pre_deposit_jpy FROM equity_snapshots
         WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2) ORDER BY ts",
    )?;
    let rows = stmt.query_map(rusqlite::params![run_id, as_of.map(|t| t.ms())], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut twr = TwrIndex::new(initial, initial);
    let mut daily: Vec<DayPoint> = Vec::new();
    for row in rows {
        let (ts, total, deposited, pre) = row?;
        let day = jst_day(Timestamp(ts));
        let value = parse_dec(&total)?;
        let deposited = parse_dec(&deposited)?.max(initial);
        twr.push(value, deposited, pre.as_deref().map(parse_dec).transpose()?);
        let p = DayPoint {
            day,
            ts,
            value,
            deposited,
            index: twr.index(),
        };
        match daily.last_mut() {
            Some(last) if last.day == day => *last = p,
            _ => daily.push(p),
        }
    }
    Ok(daily)
}

/// 日ごとの点（`start` は起点）から指標を求める。日次の損益率は時間加重の指数の前日比
/// （入金のない実行では評価額の前日比と同じ）、日次の損益は「評価額 − 入金の累計」の前日差。
fn stats(start: DayPoint, points: &[DayPoint]) -> RiskStats {
    let mut s = RiskStats {
        days: points.len(),
        max_drawdown: (!points.is_empty()).then_some(Decimal::ZERO),
        ..Default::default()
    };
    let mut returns = Vec::with_capacity(points.len());
    let mut prev = start;
    let mut peak = start.index;
    for &p in points {
        if prev.index > Decimal::ZERO {
            let r = p.index / prev.index - Decimal::ONE;
            let pnl = (p.value - p.deposited) - (prev.value - prev.deposited);
            returns.push(r);
            if s.worst_day_return.is_none_or(|w| r < w) {
                s.worst_day_return = Some(r);
                s.worst_day_jpy = Some(pnl);
            }
        }
        peak = peak.max(p.index);
        if peak > Decimal::ZERO
            && let Some(dd) = s.max_drawdown.as_mut()
        {
            *dd = (*dd).max((peak - p.index) / peak);
        }
        prev = p;
    }
    if let Some(last) = points.last()
        && start.index > Decimal::ZERO
    {
        s.total_return = Some(last.index / start.index - Decimal::ONE);
    }
    dispersion(&mut s, &returns);
    s
}

/// 日次の損益率の標準偏差（標本）と下方偏差を `s` に入れる。
fn dispersion(s: &mut RiskStats, returns: &[Decimal]) {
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
}

/// デモの中断した区間（`(中断前の最後の判断時刻, 再開して最初の判断時刻)`、UTC ms）を除いた指標。
/// 前の日の最後の記録からその日の最後の記録までの間が区間と重なる日の損益率は数えず、残りの日の
/// 損益率をつないで損益率・最大ドローダウンを求める（中断中の値動きを戦略の成績に数えない）。
/// `days` は数えた日の数。
fn stats_excluding_gaps(start: DayPoint, points: &[DayPoint], gaps: &[(i64, i64)]) -> RiskStats {
    let mut s = RiskStats {
        max_drawdown: (!points.is_empty()).then_some(Decimal::ZERO),
        ..Default::default()
    };
    let mut returns = Vec::with_capacity(points.len());
    let mut prev = start;
    let (mut idx, mut peak) = (Decimal::ONE, Decimal::ONE);
    for &p in points {
        let overlaps = gaps.iter().any(|&(f, t)| f < p.ts && t > prev.ts);
        if !overlaps && prev.index > Decimal::ZERO {
            let r = p.index / prev.index - Decimal::ONE;
            let pnl = (p.value - p.deposited) - (prev.value - prev.deposited);
            returns.push(r);
            if s.worst_day_return.is_none_or(|w| r < w) {
                s.worst_day_return = Some(r);
                s.worst_day_jpy = Some(pnl);
            }
            idx *= Decimal::ONE + r;
            peak = peak.max(idx);
            if let Some(dd) = s.max_drawdown.as_mut() {
                *dd = (*dd).max((peak - idx) / peak);
            }
        }
        prev = p;
    }
    s.days = returns.len();
    if returns.is_empty() {
        // 数えた日がなければ、損益率・最大ドローダウンは出さない（0% と区別する）
        s.max_drawdown = None;
    } else {
        s.total_return = Some(idx - Decimal::ONE);
    }
    dispersion(&mut s, &returns);
    s
}

/// `end` の日を含む直近 `n` 暦日の指標。起点はその期間より前の最後の日（なければ実行の起点）。
fn window_stats(initial: Decimal, daily: &[DayPoint], end: Option<i64>, n: usize) -> RiskStats {
    let k = end.map_or(daily.len(), |e| {
        let from = e - n as i64 + 1;
        daily.partition_point(|p| p.day < from)
    });
    let start = if k == 0 {
        DayPoint::start(initial)
    } else {
        daily[k - 1]
    };
    stats(start, &daily[k..])
}

/// 実行のリスク指標を求める。`window_days` を指定すると、直近その日数分（JST の暦日）の指標も求める。
/// 直近の期間は、集計時点（`as_of`、なければ最後の記録）の日を含む N 日で、起点はその期間より前の
/// 最後の日の評価額（なければ元手）。記録のない日は数えない。`as_of` を指定すると、その時刻までの記録だけを使う。
pub fn run_risk(
    conn: &Connection,
    run_id: i64,
    as_of: Option<Timestamp>,
    window_days: Option<usize>,
    exclude_gaps: bool,
) -> Result<RunRisk> {
    let initial: Option<String> = conn
        .query_row(
            "SELECT initial_jpy FROM runs WHERE run_id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .optional()?;
    let initial = parse_dec(&initial.ok_or_else(|| Error::NotFound(format!("実行 {run_id}")))?)?;
    let daily = daily_totals(conn, run_id, as_of, initial)?;
    let all = stats(DayPoint::start(initial), &daily);
    let recent = window_days.filter(|n| *n > 0).map(|n| {
        // 集計時点の日（なければ最後の記録の日）を含む直近 n 暦日
        let end = as_of.map(jst_day).or_else(|| daily.last().map(|p| p.day));
        window_stats(initial, &daily, end, n)
    });
    let excluding_gaps = if exclude_gaps {
        let gaps = super::gaps::gap_summary(conn, run_id, as_of.map(|t| t.ms()))?;
        let ranges: Vec<(i64, i64)> = gaps.gaps.iter().map(|g| (g.from.ms(), g.to.ms())).collect();
        Some(stats_excluding_gaps(
            DayPoint::start(initial),
            &daily,
            &ranges,
        ))
    } else {
        None
    };
    Ok(RunRisk {
        run_id,
        all,
        recent,
        window_days: window_days.filter(|n| *n > 0),
        excluding_gaps,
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
            RiskMeasure::MaxDrawdown => s.max_drawdown,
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
    /// デモの中断した区間を除いた指標も出すか（#20）。最終評価額・損益（円）は区間を含めた実際の値のまま。
    pub exclude_gaps: bool,
    /// 実績の下限（日数）。指標に使った日数（中断を除くなら除いた後の日数）がこれに足りなければ
    /// 「実績不足」と示す。下限は利用者が決める（既定値は持たない）。
    pub min_days: Option<usize>,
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
    /// 集計時点の評価額と損益率（入金のある実行では入金を考えた時間加重）。
    pub total_jpy: Option<Decimal>,
    pub total_return: Option<Decimal>,
    /// 集計時点の元手と入金の累計（#22）と、損益（評価額 − 入金の累計）。
    pub deposited_jpy: Option<Decimal>,
    pub pnl_jpy: Option<Decimal>,
    /// 集計時点の BTC 保有（比較基準）との差。
    pub diff_vs_hold_btc: Option<Decimal>,
    /// 段階の切替の延期の回数と日数（#23。段階の切替のない実行では `None`）。
    pub postpone: Option<(u32, Decimal)>,
    /// 含み損で保有していた日の数（JST の日ごとの最後の記録、#23）。記録がなければ `None`。
    pub loss_days: Option<u64>,
    /// デモの中断（回数・処理しなかった判断時刻の日数・稼働率、#17）。
    pub gaps: super::gaps::GapSummary,
    pub risk: RunRisk,
    pub bucket: Option<String>,
}

impl RiskRow {
    /// 実績の判定に使う日数（中断を除くなら除いた後の日数）。
    pub fn record_days(&self) -> usize {
        self.risk
            .excluding_gaps
            .as_ref()
            .map_or(self.risk.all.days, |x| x.days)
    }

    /// 実績が下限に足りないか（下限を指定したときだけ）。
    pub fn insufficient(&self, min_days: Option<usize>) -> Option<bool> {
        min_days.map(|m| self.record_days() < m)
    }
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
        // 記録がない（行がない）ときだけ欠測にし、DB のエラーは呼び出し元に返す
        let last = |sql: &str| -> Result<Option<Decimal>> {
            let v: Option<String> = conn
                .query_row(sql, rusqlite::params![id, as_of], |r| r.get(0))
                .optional()?;
            v.as_deref().map(parse_dec).transpose()
        };
        let total_jpy = last(
            "SELECT total_jpy FROM equity_snapshots WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2)
             ORDER BY ts DESC LIMIT 1",
        )?;
        let deposited = last(
            "SELECT deposited_jpy FROM equity_snapshots WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2)
             ORDER BY ts DESC LIMIT 1",
        )?
        .map(|d| d.max(initial_jpy));
        let hold_btc = last(
            "SELECT value_jpy FROM benchmark_snapshots
             WHERE run_id = ?1 AND benchmark = 'hold:BTC' AND (?2 IS NULL OR ts <= ?2)
             ORDER BY ts DESC LIMIT 1",
        )?;
        let risk = run_risk(conn, id, opts.as_of, opts.window_days, opts.exclude_gaps)?;
        let postpone = super::phases::postpone_totals(conn, id, as_of)?;
        let (loss, observed) = super::phases::loss_days(conn, id, as_of)?;
        let loss_days = (observed > 0).then_some(loss);
        let gaps = super::gaps::gap_summary(conn, id, as_of)?;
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
            total_return: risk.all.total_return,
            deposited_jpy: deposited,
            pnl_jpy: total_jpy.zip(deposited).map(|(v, d)| v - d),
            diff_vs_hold_btc: total_jpy.zip(hold_btc).map(|(v, b)| v - b),
            postpone,
            loss_days,
            gaps,
            risk,
            bucket,
        });
    }
    // 並べ替え（同じ値なら実行 ID の順）。値がない行は後ろに置く
    let key = |r: &RiskRow| -> Option<Decimal> {
        match opts.sort {
            RiskSort::RunId => None,
            RiskSort::Return => r.total_return.map(|v| -v),
            RiskSort::MaxDrawdown => r.risk.all.max_drawdown,
            RiskSort::Volatility => r.risk.all.volatility,
        }
    };
    if opts.sort == RiskSort::RunId {
        rows.sort_by_key(|r| r.run_id);
    } else {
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

fn worst_day(s: &RiskStats) -> String {
    match (s.worst_day_return, s.worst_day_jpy) {
        (Some(p), Some(y)) => format!("{}（{} 円）", pct(p), y.round_dp(0)),
        _ => "-".into(),
    }
}

/// 表計算ソフトで数式として解釈されないよう、`=`・`+`・`-`・`@` などで始まる文字列の先頭に `'` を付ける。
fn csv_text(v: &str) -> String {
    if v.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{v}")
    } else {
        v.to_string()
    }
}

/// 表のセルに入れる文字列。制御文字は空白に、表の区切り `|` は `\|` にする。
fn cell(v: &str) -> String {
    v.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .replace('|', "\\|")
}

fn opt_yen(v: Option<Decimal>) -> String {
    v.map(|x| format!("{} 円", x.round_dp(0)))
        .unwrap_or_else(|| "-".into())
}

/// リスクの比較表（Markdown の表）。
pub fn risk_table(conn: &Connection, run_ids: &[i64], opts: &RiskOptions) -> Result<String> {
    let rows = risk_rows(conn, run_ids, opts)?;
    let mut s = String::from(
        "実行 | 候補 | 状態 | 戦略 | パラメータ | 入金の累計 | 評価額 | 損益 | 損益率 | BTC保有との差 | 最大DD（日次） | 日次の変動 | 下方偏差 | 最悪の日 | 含み損の日数 | 切替の延期 | 中断（稼働率）",
    );
    if let Some(n) = opts.window_days {
        s.push_str(&format!(
            " | 直近{n}日の変動 | 直近{n}日の下方偏差 | 直近{n}日の最大DD（日次） | 直近{n}日の最悪の日"
        ));
    }
    if !opts.levels.is_empty() {
        s.push_str(&format!(" | 区分（{}）", opts.bucket_by.label()));
    }
    if opts.exclude_gaps {
        s.push_str(" | 中断を除く: 日数・判断時刻 | 中断を除く: 損益率 | 中断を除く: 最大DD（日次） | 中断を除く: 日次の変動 | 中断を除く: 下方偏差 | 中断を除く: 最悪の日");
    }
    if let Some(m) = opts.min_days {
        s.push_str(&format!(" | 実績（下限 {m} 日）"));
    }
    s.push('\n');
    for r in &rows {
        let a = &r.risk.all;
        s.push_str(&format!(
            "{} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}",
            r.run_id,
            r.label.as_deref().map(cell).unwrap_or_else(|| "-".into()),
            cell(&r.status),
            cell(&r.strategy),
            cell(&r.params_json),
            opt_yen(r.deposited_jpy),
            opt_yen(r.total_jpy),
            opt_yen(r.pnl_jpy),
            opt_pct(r.total_return),
            opt_yen(r.diff_vs_hold_btc),
            opt_pct(a.max_drawdown),
            opt_pct(a.volatility),
            opt_pct(a.downside_deviation),
            worst_day(a),
            r.loss_days
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".into()),
            r.postpone
                .map(|(n, d)| format!("{n} 回（{d} 日）"))
                .unwrap_or_else(|| "-".into()),
            if r.gaps.gaps.is_empty() {
                "-".to_string()
            } else {
                format!(
                    "{} 回・約 {} 日（{}）",
                    r.gaps.gaps.len(),
                    r.gaps.missed_days(),
                    r.gaps.uptime().map(pct).unwrap_or_else(|| "-".into())
                )
            },
        ));
        if opts.window_days.is_some() {
            let rec = r.risk.recent.as_ref();
            s.push_str(&format!(
                " | {} | {} | {} | {}",
                opt_pct(rec.and_then(|x| x.volatility)),
                opt_pct(rec.and_then(|x| x.downside_deviation)),
                opt_pct(rec.and_then(|x| x.max_drawdown)),
                rec.map(worst_day).unwrap_or_else(|| "-".into()),
            ));
        }
        if !opts.levels.is_empty() {
            s.push_str(&format!(" | {}", r.bucket.as_deref().unwrap_or("-")));
        }
        if let Some(x) = r.risk.excluding_gaps.as_ref() {
            s.push_str(&format!(
                " | {} 日・{} 回 | {} | {} | {} | {} | {}",
                x.days,
                r.gaps.processed,
                opt_pct(x.total_return),
                opt_pct(x.max_drawdown),
                opt_pct(x.volatility),
                opt_pct(x.downside_deviation),
                worst_day(x),
            ));
        }
        if let Some(insufficient) = r.insufficient(opts.min_days) {
            s.push_str(&format!(
                " | {}",
                if insufficient {
                    format!("実績不足（{} 日）", r.record_days())
                } else {
                    format!("{} 日", r.record_days())
                }
            ));
        }
        s.push('\n');
    }
    s.push_str("※ 日次の変動・下方偏差・最悪の日は JST の日ごとの損益率から求めた値です。\n");
    if rows
        .iter()
        .any(|r| r.deposited_jpy.is_some_and(|d| d > r.initial_jpy))
    {
        s.push_str("※ 入金のある実行（積立）の損益率・日次の損益率・最大DDは、入金を利益と取り違えないよう入金を除いた時間加重で求めています。損益は評価額 − 入金の累計です（入金の多い時期の成績が損益に大きく効くため、損益と損益率の符号が違うことがあります）。\n");
    }
    s.push_str("※ 最大DD（日次）は JST の日ごとの最後の評価額で求め、元手を起点にした値です。日中の下落は含みません（compare の最大DDは記録した時点ごとの評価額で求めるため、値が異なることがあります）。\n");
    if let Some(n) = opts.window_days {
        s.push_str(&format!(
            "※ 直近{n}日は、集計時点（指定がなければ最後の記録）の日を含む JST の {n} 暦日です。起点はその前の日の評価額です。\n"
        ));
    }
    s.push_str("※ 含み損の日数は、JST の日ごとの最後の記録で保有の評価額が取得価額を下回った日の数です。切替の延期は段階の切替のある実行だけに示します（延期の回数と日数。日数は延期を始めてから、切り替えた判断時刻まで。まだ延期中なら集計対象の最後の記録まで）。\n");
    if rows.iter().any(|r| !r.gaps.gaps.is_empty()) {
        s.push_str("※ 中断は、デモを止めていた間に処理しなかった判断時刻です（回数・日数・稼働率＝処理した判断時刻の割合）。中断した区間は戦略が判断していないため、分析の信頼性は Low です。損益率・日次の指標はこの区間を含めた値です。\n");
    }
    if opts.exclude_gaps {
        s.push_str("※ 中断を除く指標は、中断した区間（デモを止めていた間）をまたぐ日の損益率を数えず、残りの日の損益率をつないで求めた値です。日数は数えた日、判断時刻は処理した判断時刻の数です。評価額・損益（円）は区間を含めた実際の値のままです。\n");
    }
    if let Some(m) = opts.min_days {
        s.push_str(&format!(
            "※ 実績は、指標に使った日数（中断を除くなら除いた後の日数）が、利用者が決めた下限 {m} 日に足りるかです。足りなければ「実績不足」と示します。\n"
        ));
    }
    s.push_str("※ 「-」は記録がなく求められない値です。\n");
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
        "deposited_jpy",
        "total_jpy",
        "pnl_jpy",
        "total_return",
        "diff_vs_hold_btc_jpy",
        "days",
        "max_drawdown_daily",
        "volatility",
        "downside_deviation",
        "worst_day_return",
        "worst_day_jpy",
        "loss_days",
        "postpone_count",
        "postponed_days",
        "gap_count",
        "missed_ticks",
        "missed_days",
        "uptime",
        "window_days",
        "recent_volatility",
        "recent_downside_deviation",
        "recent_max_drawdown_daily",
        "recent_worst_day_return",
        "recent_worst_day_jpy",
        "bucket",
        "excl_gaps_days",
        "excl_gaps_total_return",
        "excl_gaps_max_drawdown_daily",
        "excl_gaps_volatility",
        "excl_gaps_downside_deviation",
        "excl_gaps_worst_day_return",
        "processed_ticks",
        "insufficient",
    ])?;
    let d = |v: Option<Decimal>| v.map(|x| x.normalize().to_string()).unwrap_or_default();
    for r in &rows {
        let a = &r.risk.all;
        let rec = r.risk.recent.as_ref();
        w.write_record([
            r.run_id.to_string(),
            csv_text(r.label.as_deref().unwrap_or_default()),
            csv_text(&r.status),
            csv_text(&r.strategy),
            csv_text(&r.params_json),
            d(Some(r.initial_jpy)),
            d(r.deposited_jpy),
            d(r.total_jpy),
            d(r.pnl_jpy),
            d(r.total_return),
            d(r.diff_vs_hold_btc),
            a.days.to_string(),
            d(a.max_drawdown),
            d(a.volatility),
            d(a.downside_deviation),
            d(a.worst_day_return),
            d(a.worst_day_jpy),
            r.loss_days.map(|n| n.to_string()).unwrap_or_default(),
            r.postpone.map(|(n, _)| n.to_string()).unwrap_or_default(),
            d(r.postpone.map(|(_, d)| d)),
            r.gaps.gaps.len().to_string(),
            r.gaps.missed().to_string(),
            d(Some(r.gaps.missed_days())),
            d(r.gaps.uptime()),
            r.risk
                .window_days
                .map(|n| n.to_string())
                .unwrap_or_default(),
            d(rec.and_then(|x| x.volatility)),
            d(rec.and_then(|x| x.downside_deviation)),
            d(rec.and_then(|x| x.max_drawdown)),
            d(rec.and_then(|x| x.worst_day_return)),
            d(rec.and_then(|x| x.worst_day_jpy)),
            r.bucket.clone().unwrap_or_default(),
            r.risk
                .excluding_gaps
                .as_ref()
                .map(|x| x.days.to_string())
                .unwrap_or_default(),
            d(r.risk.excluding_gaps.as_ref().and_then(|x| x.total_return)),
            d(r.risk.excluding_gaps.as_ref().and_then(|x| x.max_drawdown)),
            d(r.risk.excluding_gaps.as_ref().and_then(|x| x.volatility)),
            d(r.risk
                .excluding_gaps
                .as_ref()
                .and_then(|x| x.downside_deviation)),
            d(r.risk
                .excluding_gaps
                .as_ref()
                .and_then(|x| x.worst_day_return)),
            r.gaps.processed.to_string(),
            r.insufficient(opts.min_days)
                .map(|b| b.to_string())
                .unwrap_or_default(),
        ])?;
    }
    w.flush()?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    /// 記録した時点の列（評価額、入金の累計、入金直前の評価額）を 1 日 1 点の列にする（日付は 1 から）。
    fn points(
        initial: Decimal,
        rows: &[(Decimal, Decimal, Option<Decimal>)],
        days: Option<&[i64]>,
    ) -> Vec<DayPoint> {
        let mut twr = TwrIndex::new(initial, initial);
        rows.iter()
            .enumerate()
            .map(|(i, &(v, d, pre))| {
                twr.push(v, d, pre);
                let day = days.map_or(i as i64 + 1, |x| x[i]);
                DayPoint {
                    day,
                    ts: day * DAY_MS,
                    value: v,
                    deposited: d,
                    index: twr.index(),
                }
            })
            .collect()
    }

    /// 入金のない列（入金の累計は元手の 100 のまま）。
    fn plain(vals: &[&str]) -> Vec<DayPoint> {
        let rows: Vec<_> = vals.iter().map(|v| (dec(v), dec("100"), None)).collect();
        points(dec("100"), &rows, None)
    }

    fn start() -> DayPoint {
        DayPoint::start(dec("100"))
    }

    /// 中断した区間をまたぐ日の損益率を数えず、残りの日でつなぐ（#20）。
    #[test]
    fn stats_excluding_gaps_skip_the_days_across_a_gap() {
        // 元手 100 → 110（+10%）→ 99（−10%、1 日目から 2 日目まで中断）→ 108.9（+10%）
        let pts = plain(&["110", "99", "108.9"]);
        let gap = [(DAY_MS, 2 * DAY_MS)];
        let s = stats_excluding_gaps(start(), &pts, &gap);
        assert_eq!(s.days, 2);
        assert_eq!(s.total_return, Some(dec("0.21")));
        assert_eq!(s.max_drawdown, Some(Decimal::ZERO));
        assert_eq!(s.worst_day_return, Some(dec("0.1")));
        // 区間がなければ、通常の指標と同じ値
        let all = stats(start(), &pts);
        let none = stats_excluding_gaps(start(), &pts, &[]);
        assert_eq!(none.days, all.days);
        assert_eq!(
            none.total_return.unwrap().round_dp(12),
            all.total_return.unwrap().round_dp(12)
        );
        assert_eq!(
            none.max_drawdown.unwrap().round_dp(12),
            all.max_drawdown.unwrap().round_dp(12)
        );
        assert_eq!(none.volatility, all.volatility);
        // すべての日が中断をまたぐなら、損益率・最大ドローダウンは出さない（0% と区別する）
        let all_gap = stats_excluding_gaps(start(), &pts, &[(0, 4 * DAY_MS)]);
        assert_eq!(all_gap.days, 0);
        assert_eq!(all_gap.total_return, None);
        assert_eq!(all_gap.max_drawdown, None);
        // 値動きのない日（中断なし）は 0% として数える
        let flat = stats_excluding_gaps(start(), &plain(&["100", "100"]), &[]);
        assert_eq!(flat.days, 2);
        assert_eq!(flat.total_return, Some(Decimal::ZERO));
        assert_eq!(flat.max_drawdown, Some(Decimal::ZERO));
    }

    #[test]
    fn stats_from_a_known_series() {
        // 元手 100 → 110（+10%）→ 99（−10%）→ 108.9（+10%）
        let s = stats(start(), &plain(&["110", "99", "108.9"]));
        assert_eq!(s.days, 3);
        // 損益率 0.1, −0.1, 0.1 の平均 1/30、標本分散 (2×(1/15)²+(2/15)²)/2 = 0.01333…、標準偏差 ≈ 0.11547
        assert_eq!(s.volatility.unwrap().round_dp(5), dec("0.11547"));
        // 下方偏差: (0 + 0.01 + 0) / 3 の平方根 ≈ 0.05774
        assert_eq!(s.downside_deviation.unwrap().round_dp(5), dec("0.05774"));
        // 最大ドローダウン: 110 → 99 の 10%
        assert_eq!(s.max_drawdown.unwrap().round_dp(10), dec("0.1"));
        assert_eq!(s.worst_day_return.unwrap().round_dp(6), dec("-0.1"));
        assert_eq!(s.worst_day_jpy, Some(dec("-11")));
        // 入金がなければ、損益率は評価額 ÷ 元手 − 1 と同じ
        assert_eq!(s.total_return.unwrap().round_dp(10), dec("0.089"));
        // 1 日だけなら標準偏差は求めない
        assert_eq!(stats(start(), &plain(&["101"])).volatility, None);
    }

    #[test]
    fn deposits_are_not_counted_as_profit() {
        // 元手 0。1 日目に 1000 円を入金して 990 円（−1%）、2 日目に 1000 円を入金して 2100 円
        let rows = [
            (dec("990"), dec("1000"), None),
            (dec("2100"), dec("2000"), None),
        ];
        let s = stats(DayPoint::start(dec("0")), &points(dec("0"), &rows, None));
        // 2 日目の損益率は 2100 ÷（990 + 1000）− 1。入金の 1000 円は利益にしない
        let r2 = dec("2100") / dec("1990") - Decimal::ONE;
        assert_eq!(s.worst_day_return, Some(dec("-0.01")));
        assert_eq!(s.worst_day_jpy, Some(dec("-10")));
        assert_eq!(
            s.total_return.unwrap().round_dp(10),
            (dec("0.99") * (Decimal::ONE + r2) - Decimal::ONE).round_dp(10)
        );
        // 入金で評価額が増えても、1 日目の 1% の下落はドローダウンとして残る
        assert_eq!(s.max_drawdown, Some(dec("0.01")));
    }

    #[test]
    fn price_moves_before_a_deposit_count_fully() {
        // 元手 100 が 200 に値上がりした後に 100 を入金し、評価額 300（入金後は値動きなし）
        let rows = [(dec("300"), dec("200"), Some(dec("200")))];
        let s = stats(start(), &points(dec("100"), &rows, None));
        // 入金前の 100% の値上がりをそのまま数える（入金で薄めない）
        assert_eq!(s.total_return, Some(dec("1")));
        assert_eq!(s.worst_day_jpy, Some(dec("100")));
        // 入金直前の評価額が分からなければ、入金を区間の初めに加えたものとして扱う（50%）
        let rows = [(dec("300"), dec("200"), None)];
        let s = stats(start(), &points(dec("100"), &rows, None));
        assert_eq!(s.total_return, Some(dec("0.5")));
    }

    #[test]
    fn window_is_calendar_days_from_the_value_before_it() {
        // 1 日 100、2 日 60、10 日 90。10 日時点の直近 2 日（9〜10 日）は 10 日だけで、起点は 2 日の 60
        let h = dec("100");
        let rows = [
            (dec("100"), h, None),
            (dec("60"), h, None),
            (dec("90"), h, None),
        ];
        let daily = points(h, &rows, Some(&[1, 2, 10]));
        let w = window_stats(h, &daily, Some(10), 2);
        assert_eq!(w.days, 1);
        assert_eq!(w.max_drawdown, Some(dec("0")));
        assert_eq!(w.worst_day_return.unwrap().round_dp(10), dec("0.5"));
        // 3 日以上さかのぼれば 2 日の下落を含む（起点は 1 日の 100）
        let w = window_stats(h, &daily, Some(10), 9);
        assert_eq!(w.days, 2);
        assert_eq!(w.max_drawdown.unwrap().round_dp(10), dec("0.4"));
        // 期間に記録がなければ欠測（0% ではない）
        let w = window_stats(h, &daily, Some(20), 3);
        assert_eq!((w.days, w.max_drawdown, w.volatility), (0, None, None));
        assert_eq!(stats(start(), &[]).max_drawdown, None);
        // 評価額が変わらなかった日は 0% として扱う
        assert_eq!(
            stats(start(), &plain(&["100"])).max_drawdown,
            Some(dec("0"))
        );
    }

    #[test]
    fn csv_text_neutralizes_formulas() {
        assert_eq!(csv_text("=HYPERLINK(1)"), "'=HYPERLINK(1)");
        assert_eq!(csv_text("-1+2"), "'-1+2");
        assert_eq!(csv_text("momentum"), "momentum");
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
