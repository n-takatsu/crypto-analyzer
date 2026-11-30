//! 段階の切替・延期と、含み損の期間の集計（#23）。
//!
//! - 段階ごとの成績: 切替の判断時刻で評価額の記録を区切り、区間ごとに入金を除いた時間加重の損益率と損益を求める。
//!   切替の判断時刻の記録は、新しい段階の売買の後の値なので、新しい段階に含める。
//! - 延期: 延期した切替ごとに、回数・延期を始めた時刻・切り替えた時刻（まだなら延期中）と、その間の含み損を示す。
//! - 含み損の日数: JST の日ごとの最後の記録で、保有の含み損益が負だった日の数（戦略によらず数える）。

use rusqlite::Connection;
use rust_decimal::Decimal;

use super::TwrIndex;
use crate::Result;
use crate::domain::time::DAY_MS;
use crate::domain::{Timestamp, parse_dec};

const JST_MS: i64 = 9 * 3_600_000;

/// 段階の区間の成績。
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub index: usize,
    pub strategy: String,
    /// 段階を始めた判断時刻。
    pub from: Timestamp,
    /// 次の段階へ切り替えた判断時刻（最後の段階は `None`）。
    pub to: Option<Timestamp>,
    /// 区間の入金を除いた時間加重の損益率。記録がなければ `None`。
    pub twr: Option<Decimal>,
    /// 区間の入金（区間の始まりの前の記録からの入金の累計の増分）。
    pub deposits_jpy: Decimal,
    /// 区間の損益（終わりの評価額 − 始まりの前の評価額 − 区間の入金）。
    pub pnl_jpy: Decimal,
    /// 区間の最後の評価額。
    pub end_value_jpy: Option<Decimal>,
}

/// 延期した切替。
#[derive(Debug, Clone, PartialEq)]
pub struct Postponement {
    /// 延期した切替の移り先の段階（0 から）。
    pub to_index: usize,
    pub strategy: String,
    pub scheduled_at: Timestamp,
    /// 延期の回数（無期限の延期は延期を始めたときの 1 回）。
    pub count: u32,
    /// 延期を始めた判断時刻。
    pub since: Timestamp,
    /// 切り替えた判断時刻。集計時点でまだ延期中なら `None`。
    pub switched_at: Option<Timestamp>,
    /// 無期限の延期か（最後の延期の記録で判断する）。
    pub indefinite: bool,
    /// 最後の延期の延期先（日時指定の延期）。
    pub until: Option<Timestamp>,
    /// 延期を始めたときの含み損益（評価額 − 取得価額）。
    pub unrealized_at_start_jpy: Decimal,
    /// 延期の記録（延期を始めたとき・延期を重ねたとき）の含み損益のうち最も低い値。
    pub worst_at_postpone_jpy: Decimal,
    /// 延期中に記録した含み損益のうち最も低い値。記録がなければ `None`。
    pub worst_unrealized_jpy: Option<Decimal>,
    /// 延期の期間の終わり（切り替えた時刻か、集計時点の最後の記録）。
    pub end: Timestamp,
}

impl Postponement {
    /// 延期の日数（延期を始めた時刻から、切替か集計時点までの経過）。
    pub fn days(&self) -> Decimal {
        ms_to_days(self.elapsed_ms())
    }

    /// 延期の経過時間（ミリ秒、丸める前）。
    pub fn elapsed_ms(&self) -> i64 {
        self.end.ms() - self.since.ms()
    }
}

/// 期間内に切り替えなかった段階（延期中を除く）。
#[derive(Debug, Clone, PartialEq)]
pub struct Unswitched {
    pub index: usize,
    pub strategy: String,
    pub scheduled_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PhaseReport {
    pub segments: Vec<Segment>,
    pub postponements: Vec<Postponement>,
    pub unswitched: Vec<Unswitched>,
    /// 実行の状態（`runs.status`）。`finished` 以外なら途中までの記録。
    pub status: String,
}

impl PhaseReport {
    pub fn postpone_count(&self) -> u32 {
        self.postponements.iter().map(|p| p.count).sum()
    }

    /// 延期の日数の合計（経過時間を合計してから丸める）。
    pub fn postponed_days(&self) -> Decimal {
        total_days(&self.postponements)
    }
}

fn ms_to_days(ms: i64) -> Decimal {
    (Decimal::from(ms) / Decimal::from(DAY_MS)).round_dp(1)
}

fn total_days(ps: &[Postponement]) -> Decimal {
    ms_to_days(ps.iter().map(Postponement::elapsed_ms).sum())
}

struct EventRow {
    ts: Timestamp,
    kind: String,
    index: usize,
    strategy: String,
    scheduled_at: Option<Timestamp>,
    cost: Decimal,
    value: Decimal,
    until: Option<Timestamp>,
}

struct Snap {
    ts: Timestamp,
    total: Decimal,
    deposited: Decimal,
    pre: Option<Decimal>,
    unrealized: Decimal,
}

fn snapshots(conn: &Connection, run_id: i64, as_of: Option<i64>) -> Result<Vec<Snap>> {
    let mut stmt = conn.prepare(
        "SELECT ts, total_jpy, deposited_jpy, pre_deposit_jpy, unrealized_pnl_jpy FROM equity_snapshots
         WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2) ORDER BY ts",
    )?;
    let rows = stmt.query_map(rusqlite::params![run_id, as_of], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (ts, total, dep, pre, un) = row?;
        out.push(Snap {
            ts: Timestamp(ts),
            total: parse_dec(&total)?,
            deposited: parse_dec(&dep)?,
            pre: pre.as_deref().map(parse_dec).transpose()?,
            unrealized: parse_dec(&un)?,
        });
    }
    Ok(out)
}

/// JST の日ごとの最後の記録で、含み損益が負だった日の数と、記録のある日の数（記録がなければ両方 0）。
pub fn loss_days(conn: &Connection, run_id: i64, as_of: Option<i64>) -> Result<(u64, u64)> {
    let snaps = snapshots(conn, run_id, as_of)?;
    let (mut loss, mut days) = (0u64, 0u64);
    for (i, s) in snaps.iter().enumerate() {
        let day = (s.ts.ms() + JST_MS).div_euclid(DAY_MS);
        let last_of_day = snaps
            .get(i + 1)
            .is_none_or(|n| (n.ts.ms() + JST_MS).div_euclid(DAY_MS) != day);
        if last_of_day {
            days += 1;
            if s.unrealized < Decimal::ZERO {
                loss += 1;
            }
        }
    }
    Ok((loss, days))
}

fn load_events(conn: &Connection, run_id: i64, as_of: Option<i64>) -> Result<Vec<EventRow>> {
    let mut stmt = conn.prepare(
        "SELECT ts, kind, phase_index, strategy, scheduled_at, holdings_cost_jpy, holdings_value_jpy,
                postponed_until
         FROM phase_events WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2)
         ORDER BY ts, phase_event_id",
    )?;
    let rows = stmt.query_map(rusqlite::params![run_id, as_of], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, Option<i64>>(7)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (ts, kind, index, strategy, scheduled, cost, value, until) = row?;
        events.push(EventRow {
            ts: Timestamp(ts),
            kind,
            index: index.max(0) as usize,
            strategy,
            scheduled_at: scheduled.map(Timestamp),
            cost: parse_dec(&cost)?,
            value: parse_dec(&value)?,
            until: until.map(Timestamp),
        });
    }
    Ok(events)
}

/// 延期した切替を移り先の段階ごとにまとめる（延期中の含み損益の最低値はまだ求めない）。
/// `last_ts` は集計対象の最後の評価額の記録の時刻（未切替の延期の終わり）。
fn postponements_of(events: &[EventRow], last_ts: Option<Timestamp>) -> Vec<Postponement> {
    let mut postponements: Vec<Postponement> = Vec::new();
    for e in events.iter().filter(|e| e.kind == "postpone") {
        // 段階への切替は 1 回だけなので、移り先の段階ごとにまとめる
        match postponements.iter_mut().find(|p| p.to_index == e.index) {
            Some(p) => {
                p.count += 1;
                p.worst_at_postpone_jpy = p.worst_at_postpone_jpy.min(e.value - e.cost);
                p.indefinite = e.until.is_none();
                p.until = e.until;
            }
            None => postponements.push(Postponement {
                to_index: e.index,
                strategy: e.strategy.clone(),
                scheduled_at: e.scheduled_at.unwrap_or(e.ts),
                count: 1,
                since: e.ts,
                switched_at: None,
                indefinite: e.until.is_none(),
                until: e.until,
                unrealized_at_start_jpy: e.value - e.cost,
                worst_at_postpone_jpy: e.value - e.cost,
                worst_unrealized_jpy: None,
                end: e.ts,
            }),
        }
    }
    for p in &mut postponements {
        p.switched_at = events
            .iter()
            .find(|x| x.kind == "switch" && x.index == p.to_index && x.ts >= p.since)
            .map(|x| x.ts);
        p.end = p.switched_at.or(last_ts).unwrap_or(p.since).max(p.since);
    }
    postponements
}

/// 延期の回数と日数だけを求める（`risk` 用。段階ごとの成績は求めない）。段階の記録がなければ `None`。
pub fn postpone_totals(
    conn: &Connection,
    run_id: i64,
    as_of: Option<i64>,
) -> Result<Option<(u32, Decimal)>> {
    let events = load_events(conn, run_id, as_of)?;
    if events.is_empty() {
        return Ok(None);
    }
    let last: Option<i64> = conn.query_row(
        "SELECT MAX(ts) FROM equity_snapshots WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2)",
        rusqlite::params![run_id, as_of],
        |r| r.get(0),
    )?;
    let ps = postponements_of(&events, last.map(Timestamp));
    Ok(Some((ps.iter().map(|p| p.count).sum(), total_days(&ps))))
}

/// 段階の切替を持つ実行の集計。段階の記録（`phase_events`）がなければ `None`。
/// `as_of`（UTC ms）を指定すると、その時刻までの記録で集計する。
pub fn phase_report(
    conn: &Connection,
    run_id: i64,
    as_of: Option<i64>,
) -> Result<Option<PhaseReport>> {
    let events = load_events(conn, run_id, as_of)?;
    if events.is_empty() {
        return Ok(None);
    }
    let initial: String = conn.query_row(
        "SELECT initial_jpy FROM runs WHERE run_id = ?1",
        [run_id],
        |r| r.get(0),
    )?;
    let initial = parse_dec(&initial)?;
    let snaps = snapshots(conn, run_id, as_of)?;
    let last_ts = snaps.last().map(|s| s.ts);

    // 段階の区間
    let starts: Vec<&EventRow> = events
        .iter()
        .filter(|e| e.kind == "start" || e.kind == "switch")
        .collect();
    let mut segments = Vec::new();
    for (k, e) in starts.iter().enumerate() {
        let to = starts.get(k + 1).map(|n| n.ts);
        // 区間の始まりの前の記録（なければ元手）を起点にする
        let before = snaps.iter().rev().find(|s| s.ts < e.ts);
        let (start_value, start_dep) =
            before.map_or((initial, initial), |s| (s.total, s.deposited.max(initial)));
        let mut twr = TwrIndex::new(start_value, start_dep);
        let mut end = None::<&Snap>;
        for s in snaps
            .iter()
            .filter(|s| s.ts >= e.ts && to.is_none_or(|t| s.ts < t))
        {
            twr.push(s.total, s.deposited.max(initial), s.pre);
            end = Some(s);
        }
        let (deposits_jpy, pnl_jpy) = end.map_or((Decimal::ZERO, Decimal::ZERO), |s| {
            let dep = (s.deposited.max(initial) - start_dep).max(Decimal::ZERO);
            (dep, s.total - start_value - dep)
        });
        segments.push(Segment {
            index: e.index,
            strategy: e.strategy.clone(),
            from: e.ts,
            to,
            twr: twr.total_return(),
            deposits_jpy,
            pnl_jpy,
            end_value_jpy: end.map(|s| s.total),
        });
    }

    // 延期（移り先の段階ごと）。延期中の最低値は切替の判断時刻の記録（新しい段階の売買の後）を含めない
    let mut postponements = postponements_of(&events, last_ts);
    for p in &mut postponements {
        p.worst_unrealized_jpy = snaps
            .iter()
            .filter(|s| {
                s.ts >= p.since
                    && match p.switched_at {
                        Some(sw) => s.ts < sw,
                        None => s.ts <= p.end,
                    }
            })
            .map(|s| s.unrealized)
            // 延期を始めた・重ねた判断時刻に元の段階が売ると、その後の記録には含み損が残らないため、
            // 延期の記録の時点の値も比べる
            .chain(std::iter::once(p.worst_at_postpone_jpy))
            .min();
    }

    // 期間内に切り替えなかった段階（実行の段階の一覧は params_json の phases から読む）
    let params: String = conn.query_row(
        "SELECT params_json FROM runs WHERE run_id = ?1",
        [run_id],
        |r| r.get(0),
    )?;
    let params: serde_json::Value = serde_json::from_str(&params).unwrap_or_default();
    let reached = starts.iter().map(|e| e.index).max().unwrap_or(0);
    let mut unswitched = Vec::new();
    if let Some(list) = params["phases"].as_array() {
        for (i, p) in list.iter().enumerate().skip(reached + 1) {
            if postponements
                .iter()
                .any(|x| x.to_index == i && x.switched_at.is_none())
            {
                continue;
            }
            unswitched.push(Unswitched {
                index: i,
                strategy: p["strategy"].as_str().unwrap_or("?").to_string(),
                scheduled_at: p["from"].as_str().and_then(|s| Timestamp::parse(s).ok()),
            });
        }
    }
    let status: String =
        conn.query_row("SELECT status FROM runs WHERE run_id = ?1", [run_id], |r| {
            r.get(0)
        })?;
    Ok(Some(PhaseReport {
        segments,
        postponements,
        unswitched,
        status,
    }))
}

fn yen(v: Decimal) -> String {
    format!("{} 円", v.round_dp(0))
}

fn signed_yen(v: Decimal) -> String {
    let v = v.round_dp(0);
    if v >= Decimal::ZERO {
        format!("+{v} 円")
    } else {
        format!("{v} 円")
    }
}

/// 実行要約に載せる段階の切替・延期の説明。
pub fn summary_lines(r: &PhaseReport) -> String {
    let mut s =
        String::from("段階ごとの成績（入金を除いた時間加重の損益率。切替の判断時刻で区切る）:\n");
    if r.status != "finished" {
        s.push_str(&format!(
            "  ※ 実行は {} で終わっています（途中までの記録です。「延期中」「期間内に切り替えなし」は中断した時点までの状態です）\n",
            r.status
        ));
    }
    for g in &r.segments {
        s.push_str(&format!(
            "  段階 {}（{}）: {} から{}  損益率 {}  入金 {}  損益 {}\n",
            g.index + 1,
            g.strategy,
            g.from.to_jst_string(),
            g.to.map(|t| format!(" {} まで", t.to_jst_string()))
                .unwrap_or_default(),
            g.twr.map(super::pct).unwrap_or_else(|| "-".into()),
            yen(g.deposits_jpy),
            signed_yen(g.pnl_jpy)
        ));
    }
    for p in &r.postponements {
        let state = match (p.switched_at, p.indefinite) {
            (Some(t), _) => format!("{} に切替", t.to_jst_string()),
            (None, true) => format!("延期中（無期限、{} 日経過）", p.days()),
            (None, false) => format!(
                "延期中（{} まで、{} 日経過）",
                p.until.map(|t| t.to_jst_string()).unwrap_or_default(),
                p.days()
            ),
        };
        s.push_str(&format!(
            "  段階 {}（{}）への切替の延期: 予定日 {}、延期 {} 回、{} から {} 日、{}。延期を始めたときの含み損益 {}、延期中で最も低い含み損益 {}\n",
            p.to_index + 1,
            p.strategy,
            p.scheduled_at.to_jst_string(),
            p.count,
            p.since.to_jst_string(),
            p.days(),
            state,
            signed_yen(p.unrealized_at_start_jpy),
            p.worst_unrealized_jpy
                .map(signed_yen)
                .unwrap_or_else(|| "-".into())
        ));
    }
    for u in &r.unswitched {
        s.push_str(&format!(
            "  段階 {}（{}）: 予定日 {}、期間内に切り替えなし\n",
            u.index + 1,
            u.strategy,
            u.scheduled_at
                .map(|t| t.to_jst_string())
                .unwrap_or_else(|| "-".into())
        ));
    }
    s.push_str("  ※ 切替の時期・延期の条件は利用者の設定です。延期は含み損の比率だけを見ており、その後の値動きを保証しません。\n");
    s
}
