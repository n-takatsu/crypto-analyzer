//! デモの中断した区間と稼働率（#17）。
//!
//! 中断した区間の中は戦略が判断していない（保有をそのまま持っていた）ため、その区間の値動きは
//! 戦略の判断の結果ではない。分析の信頼性は Low として示す。評価額・損益は区間を含めた実際の値のまま。
//! 統計に区間を含めるか除くかの選択と、除いた後の実績の下限は #20（評価分析）で扱う。

use rusqlite::Connection;
use rust_decimal::Decimal;

use crate::Result;
use crate::domain::time::DAY_MS;
use crate::domain::{Interval, Timestamp};

/// 中断した区間。
#[derive(Debug, Clone, PartialEq)]
pub struct Gap {
    /// 中断する前の最後の判断時刻。
    pub from: Timestamp,
    /// 再開して最初に処理した判断時刻。
    pub to: Timestamp,
    /// 処理しなかった判断時刻の数。
    pub missed: u64,
    /// 中断中に期限を迎えたもの（積立の期間・段階の切替の予定日）の説明。
    pub notes: Vec<String>,
}

/// 再開の履歴（`run_resumes`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Resume {
    pub resumed_at: Timestamp,
    pub checkpoint_ts: Timestamp,
    pub prev_status: String,
    pub prev_failure_reason: Option<String>,
    pub warnings: Vec<String>,
}

/// 実行の再開の履歴（古い順）。
pub fn resumes(conn: &Connection, run_id: i64) -> Result<Vec<Resume>> {
    let mut stmt = conn.prepare(
        "SELECT resumed_at, checkpoint_ts, prev_status, prev_failure_reason, warnings_json
         FROM run_resumes WHERE run_id = ?1 ORDER BY resumed_at, resume_id",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (at, cp, prev, reason, warnings) = row?;
        out.push(Resume {
            resumed_at: Timestamp(at),
            checkpoint_ts: Timestamp(cp),
            prev_status: prev,
            prev_failure_reason: reason,
            warnings: serde_json::from_str(&warnings).unwrap_or_default(),
        });
    }
    Ok(out)
}

/// 実行要約に載せる、失敗の理由と再開の履歴（なければ空）。
pub fn resume_lines(conn: &Connection, run_id: i64) -> Result<String> {
    let mut s = String::new();
    let (status, reason): (String, Option<String>) = conn.query_row(
        "SELECT status, failure_reason FROM runs WHERE run_id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if status == "failed"
        && let Some(r) = reason
    {
        s.push_str(&format!("失敗の理由: {r}\n"));
    }
    let list = resumes(conn, run_id)?;
    if !list.is_empty() {
        s.push_str(&format!("再開 {} 回:\n", list.len()));
        for r in &list {
            s.push_str(&format!(
                "  {} に再開（{} の状態の写しから、前の状態 {}{}）\n",
                r.resumed_at.to_jst_string(),
                r.checkpoint_ts.to_jst_string(),
                r.prev_status,
                r.prev_failure_reason
                    .as_deref()
                    .map(|x| format!("、失敗の理由: {x}"))
                    .unwrap_or_default()
            ));
            for w in &r.warnings {
                s.push_str(&format!("    ※ {w}\n"));
            }
        }
    }
    Ok(s)
}

#[derive(Debug, Clone, PartialEq)]
pub struct GapSummary {
    pub gaps: Vec<Gap>,
    /// 処理した判断時刻の数（残高の記録の数）。
    pub processed: u64,
    /// 判断時刻の間隔（ミリ秒）。
    pub interval_ms: i64,
}

impl GapSummary {
    pub fn missed(&self) -> u64 {
        self.gaps.iter().map(|g| g.missed).sum()
    }

    /// 稼働率（処理した判断時刻 ÷（処理した ＋ 処理しなかった判断時刻））。判断時刻がなければ `None`。
    pub fn uptime(&self) -> Option<Decimal> {
        let total = self.processed + self.missed();
        (total > 0).then(|| Decimal::from(self.processed) / Decimal::from(total))
    }

    /// 処理しなかった判断時刻の合計を日数にしたもの（小数第 1 位）。
    pub fn missed_days(&self) -> Decimal {
        (Decimal::from(self.missed() as i64 * self.interval_ms) / Decimal::from(DAY_MS)).round_dp(1)
    }
}

/// 実行の中断した区間と稼働率。`as_of`（UTC ms）を指定すると、その時刻までの記録で集計する
/// （区間は再開して最初に処理した判断時刻が `as_of` 以前のものだけ）。
pub fn gap_summary(conn: &Connection, run_id: i64, as_of: Option<i64>) -> Result<GapSummary> {
    let interval: String = conn.query_row(
        "SELECT interval FROM runs WHERE run_id = ?1",
        [run_id],
        |r| r.get(0),
    )?;
    let interval_ms = Interval::parse(&interval)?.duration_ms();
    let processed: i64 = conn.query_row(
        "SELECT COUNT(*) FROM equity_snapshots WHERE run_id = ?1 AND (?2 IS NULL OR ts <= ?2)",
        rusqlite::params![run_id, as_of],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT gap_from, gap_to, missed, notes_json FROM run_gaps
         WHERE run_id = ?1 AND (?2 IS NULL OR gap_to <= ?2) ORDER BY gap_from",
    )?;
    let gaps = stmt
        .query_map(rusqlite::params![run_id, as_of], |r| {
            Ok(Gap {
                from: Timestamp(r.get(0)?),
                to: Timestamp(r.get(1)?),
                missed: r.get::<_, i64>(2)?.max(0) as u64,
                notes: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(GapSummary {
        gaps,
        processed: processed.max(0) as u64,
        interval_ms,
    })
}

/// 実行要約に載せる中断の説明（中断がなければ空）。
pub fn summary_lines(g: &GapSummary) -> String {
    if g.gaps.is_empty() {
        return String::new();
    }
    let mut s = format!(
        "中断 {} 回（処理しなかった判断時刻 {} 回、約 {} 日）  稼働率 {}\n",
        g.gaps.len(),
        g.missed(),
        g.missed_days(),
        g.uptime().map(super::pct).unwrap_or_else(|| "-".into())
    );
    for x in &g.gaps {
        s.push_str(&format!(
            "  信頼性 Low の区間: {} 〜 {}（判断時刻 {} 回を処理せず、保有をそのまま持っていた扱い）\n",
            x.from.to_jst_string(),
            x.to.to_jst_string(),
            x.missed
        ));
        for n in &x.notes {
            s.push_str(&format!("    ※ {n}\n"));
        }
    }
    s.push_str("  ※ 中断した区間の値動きは戦略の判断の結果ではありません。評価額・損益・損益率はこの区間を含めた値です（統計から区間を除く選択は評価分析で扱います）。\n");
    s
}
