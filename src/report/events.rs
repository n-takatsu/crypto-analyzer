//! イベント期間との切り分け（docs/architecture.md §13.1）。
//!
//! `v_event_pnl_split` と同じ定義で、日次損益を「イベント期間を含む日」と「含まない日」に分けて集計する。
//! ビューは REAL で集計するため、`report` では保存した 10 進文字列を `Decimal` で読み直してここで計算する。
//! - 日次損益: JST の日付ごとに、その日最後の評価額（`equity_snapshots.total_jpy`）の前日との差から、
//!   その間の入金（入金の累計 `deposited_jpy` の増分）を差し引いたもの。初日は元手との差（#36。入金を利益に数えない）。
//!   入金の累計は元手を含み、元手より小さい行（列の既定値のままの行）は元手だけとして扱う。
//! - イベント期間を含む日: その日（JST の 0 時から 24 時間）と、いずれかのイベントの
//!   `[window_from, window_to)` が重なる日。予定・予定外の両方を使う（分析用。売買判断には使わない）。
//! - イベントは、実行の開始時に保存した写し（`run_market_events`）を使う。後から `market_events` を
//!   直しても、記録済みの実行の切り分けは変わらない。

use rusqlite::Connection;
use rust_decimal::Decimal;

use crate::Result;
use crate::domain::parse_dec;

const DAY_MS: i64 = 86_400_000;
const JST_OFFSET_MS: i64 = 9 * 3_600_000;

/// 日の集まりの損益。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DayBucket {
    pub days: u64,
    pub pnl_jpy: Decimal,
    pub worst_day_jpy: Option<Decimal>,
    pub best_day_jpy: Option<Decimal>,
}

impl DayBucket {
    fn add(&mut self, pnl: Decimal) {
        self.days += 1;
        self.pnl_jpy += pnl;
        self.worst_day_jpy = Some(self.worst_day_jpy.map_or(pnl, |w| w.min(pnl)));
        self.best_day_jpy = Some(self.best_day_jpy.map_or(pnl, |b| b.max(pnl)));
    }

    /// 1 日平均の損益。
    pub fn avg_jpy(&self) -> Option<Decimal> {
        (self.days > 0).then(|| self.pnl_jpy / Decimal::from(self.days))
    }
}

/// イベント期間を含む日と含まない日の損益。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EventSplit {
    pub event_days: DayBucket,
    pub other_days: DayBucket,
}

/// 実行の損益をイベント期間で切り分ける。その実行の写しに市場イベントが 1 件もなければ `None`。
pub fn event_split(conn: &Connection, run_id: i64) -> Result<Option<EventSplit>> {
    let mut stmt =
        conn.prepare("SELECT window_from, window_to FROM run_market_events WHERE run_id = ?1")?;
    let windows = stmt
        .query_map([run_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, i64)>>>()?;
    if windows.is_empty() {
        return Ok(None);
    }
    let initial: String = conn.query_row(
        "SELECT initial_jpy FROM runs WHERE run_id = ?1",
        [run_id],
        |r| r.get(0),
    )?;
    let initial = parse_dec(&initial)?;
    let (mut prev, mut prev_deposited) = (initial, initial);

    // JST の日付ごとに、その日最後の評価額と入金の累計（入金の累計は減らない前提で、それまでの最大を使う）
    let mut stmt = conn.prepare(
        "SELECT ts, total_jpy, deposited_jpy FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut daily: Vec<(i64, Decimal, Decimal)> = Vec::new();
    let mut deposited = initial;
    for row in rows {
        let (ts, total, dep) = row?;
        let day = (ts + JST_OFFSET_MS).div_euclid(DAY_MS);
        let total = parse_dec(&total)?;
        deposited = deposited.max(parse_dec(&dep)?);
        match daily.last_mut() {
            Some((d, v, dp)) if *d == day => {
                *v = total;
                *dp = deposited;
            }
            _ => daily.push((day, total, deposited)),
        }
    }

    let mut split = EventSplit::default();
    for (day, total, deposited) in daily {
        let pnl = total - prev - (deposited - prev_deposited);
        prev = total;
        prev_deposited = deposited;
        let from = day * DAY_MS - JST_OFFSET_MS;
        let to = from + DAY_MS;
        if windows.iter().any(|(wf, wt)| *wf < to && *wt > from) {
            split.event_days.add(pnl);
        } else {
            split.other_days.add(pnl);
        }
    }
    Ok(Some(split))
}
