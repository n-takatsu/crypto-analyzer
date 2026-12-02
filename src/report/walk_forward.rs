//! 評価分析（ウォークフォワード、#20）の結果。記録した実行から計算し直す（`report --run <親>`）。
//!
//! - 各窓で、探索用の期間の成績だけから評価の基準で係数を選び、その係数の確認用の期間の成績を並べる。
//! - 確認用の期間をつないだ損益率（選んだ係数で順に運用した場合。選べなかった窓は 0）を出す。
//!   ずらす幅が確認用の期間より長いときの確認用の期間の間の日は、JPY で待機した扱い（0%）とする。
//!   評価分析が途中で終わった（親の実行が finished でない、予定した子の実行がそろっていない）ときは出さない。
//! - 組み合わせごとに、確認用の期間の成績のばらつき（平均・最小・最大）と選ばれた回数を出す。
//! - 直近の探索用の期間で選んだ係数を、現時点の提案として示す。根拠（確認用の期間の成績・選ばれる係数の
//!   安定性）と過剰適合の目安（試した組み合わせの数、探索用と確認用の成績の差）を添える。
//!
//! 提案は利用者の検証データから計算した推定値であり、将来の成績を保証せず、投資助言でもない。

use std::collections::HashMap;
use std::io::Write;

use rusqlite::Connection;
use rust_decimal::Decimal;

use super::{metrics, pct};
use crate::domain::{TimeRange, Timestamp, parse_dec};
use crate::engine::walk_forward::{Criterion, select};
use crate::{Error, Result};

/// 1 つの窓の結果。
#[derive(Debug, Clone, PartialEq)]
pub struct WindowResult {
    pub train: TimeRange,
    pub test: Option<TimeRange>,
    /// 探索用の期間の成績で選んだ組み合わせの番号（選べなければ `None`）。
    pub selected: Option<usize>,
    /// 選んだ組み合わせの探索用・確認用の成績（損益率・最大ドローダウン）。
    pub train_score: Option<(Option<Decimal>, Decimal)>,
    pub test_score: Option<(Option<Decimal>, Decimal)>,
}

/// 組み合わせごとの、確認用の期間をまたいだ成績。
#[derive(Debug, Clone, PartialEq)]
pub struct ComboStats {
    pub params_json: String,
    pub test_returns: Vec<Decimal>,
    pub test_drawdowns: Vec<Decimal>,
    /// 窓（確認用の期間のあるもの）で選ばれた回数。
    pub selected: usize,
}

impl ComboStats {
    pub fn mean_return(&self) -> Option<Decimal> {
        mean(&self.test_returns)
    }
    pub fn min_return(&self) -> Option<Decimal> {
        self.test_returns.iter().copied().min()
    }
    pub fn max_return(&self) -> Option<Decimal> {
        self.test_returns.iter().copied().max()
    }
    pub fn mean_drawdown(&self) -> Option<Decimal> {
        mean(&self.test_drawdowns)
    }
    pub fn worst_drawdown(&self) -> Option<Decimal> {
        self.test_drawdowns.iter().copied().max()
    }
}

fn mean(v: &[Decimal]) -> Option<Decimal> {
    (!v.is_empty()).then(|| v.iter().copied().sum::<Decimal>() / Decimal::from(v.len()))
}

/// 評価分析の結果。
#[derive(Debug, Clone, PartialEq)]
pub struct WalkForwardReport {
    pub parent_run_id: i64,
    pub strategy: String,
    pub range: TimeRange,
    pub train_days: i64,
    pub test_days: i64,
    pub step_days: i64,
    pub criterion: Criterion,
    pub max_drawdown: Option<Decimal>,
    /// 組み合わせ（親に記録した順）の `params_json`。
    pub params: Vec<serde_json::Value>,
    /// 確認用の期間のある窓。
    pub windows: Vec<WindowResult>,
    /// 直近の探索用の期間（提案）。
    pub proposal: WindowResult,
    pub combos: Vec<ComboStats>,
    /// 正常に終わらなかった子の実行の数（成績に含めない）。
    pub unfinished: usize,
    /// 親の実行の状態（`finished` 以外なら評価分析が途中で終わっている）。
    pub parent_status: String,
    /// 予定した（窓 × 役割 × 組み合わせ）のうち、正常に終わった記録がないものの数。
    pub missing: usize,
}

impl WalkForwardReport {
    /// 評価分析が最後まで終わり、予定した実行がすべてそろっているか。
    pub fn is_complete(&self) -> bool {
        self.parent_status == "finished" && self.missing == 0
    }

    /// 確認用の期間をつないだ損益率（選んだ係数で順に運用した場合。選べなかった窓は JPY で待機して 0）。
    /// ずらす幅が確認用の期間より長いときの、確認用の期間の間の日も JPY で待機した扱い（0%）とする。
    /// 窓が重なる（ずらす幅が確認用の期間より短い）と同じ期間を二重に数えるので、また評価分析が途中で
    /// 終わっていると選べなかった窓と区別できないので `None`。
    pub fn chained_test_return(&self) -> Option<Decimal> {
        if self.step_days < self.test_days || !self.is_complete() {
            return None;
        }
        let mut idx = Decimal::ONE;
        for w in &self.windows {
            if let Some((Some(r), _)) = w.test_score {
                idx *= Decimal::ONE + r;
            }
        }
        Some(idx - Decimal::ONE)
    }

    /// 選ばれた係数が前の窓から変わった回数。
    pub fn selection_changes(&self) -> usize {
        self.windows
            .windows(2)
            .filter(|p| p[0].selected != p[1].selected)
            .count()
    }

    /// 提案の係数が、確認用の期間のある窓で選ばれた回数。
    pub fn proposal_support(&self) -> usize {
        self.windows
            .iter()
            .filter(|w| w.selected.is_some() && w.selected == self.proposal.selected)
            .count()
    }

    /// 探索用と確認用の損益率の差（選んだ係数の、探索 − 確認）の平均。過剰適合の目安。
    pub fn mean_train_test_gap(&self) -> Option<Decimal> {
        let gaps: Vec<Decimal> = self
            .windows
            .iter()
            .filter_map(|w| match (w.train_score, w.test_score) {
                (Some((Some(a), _)), Some((Some(b), _))) => Some(a - b),
                _ => None,
            })
            .collect();
        mean(&gaps)
    }

    pub fn params_of(&self, i: Option<usize>) -> String {
        i.and_then(|i| self.params.get(i))
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-（条件に合う組み合わせなし）".into())
    }
}

/// 評価分析の親の実行から結果を計算する。
pub fn walk_forward_report(conn: &Connection, parent: i64) -> Result<WalkForwardReport> {
    conn.execute_batch("SAVEPOINT report_walk_forward")?;
    let result = report_inner(conn, parent);
    conn.execute_batch("RELEASE report_walk_forward")?;
    result
}

fn report_inner(conn: &Connection, parent: i64) -> Result<WalkForwardReport> {
    let (strategy, params_json, parent_status): (String, String, String) = conn.query_row(
        "SELECT strategy, params_json, status FROM runs WHERE run_id = ?1",
        [parent],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if !strategy.starts_with("wf:") {
        return Err(Error::Invalid(format!(
            "実行 {parent} は評価分析の親の実行ではありません"
        )));
    }
    let spec: serde_json::Value = serde_json::from_str(&params_json)?;
    let bad = |what: &str| Error::Invalid(format!("評価分析の条件に {what} がありません"));
    let range_of = |v: &serde_json::Value| -> Result<TimeRange> {
        let a = v.as_array().ok_or_else(|| bad("期間"))?;
        TimeRange::new(
            Timestamp(
                a.first()
                    .and_then(|x| x.as_i64())
                    .ok_or_else(|| bad("期間"))?,
            ),
            Timestamp(
                a.get(1)
                    .and_then(|x| x.as_i64())
                    .ok_or_else(|| bad("期間"))?,
            ),
        )
    };
    let criterion = Criterion::parse(spec["criterion"].as_str().ok_or_else(|| bad("criterion"))?)?;
    let max_drawdown = spec["max_drawdown"].as_str().map(parse_dec).transpose()?;
    let params: Vec<serde_json::Value> = spec["params"]
        .as_array()
        .ok_or_else(|| bad("params"))?
        .clone();
    let mut windows: Vec<(TimeRange, Option<TimeRange>)> = Vec::new();
    for w in spec["windows"].as_array().ok_or_else(|| bad("windows"))? {
        let test = if w["test"].is_null() {
            None
        } else {
            Some(range_of(&w["test"])?)
        };
        windows.push((range_of(&w["train"])?, test));
    }

    // 子の実行の成績（正常に終わった実行だけ）。(役割, 期間, 組み合わせの番号) → (損益率, 最大DD)
    let mut stmt = conn.prepare(
        "SELECT run_id, params_json, data_from, data_to, split_role, status FROM runs
         WHERE parent_run_id = ?1 ORDER BY run_id",
    )?;
    let children = stmt
        .query_map([parent], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // 組み合わせの番号を引く表（同じ値が重なっていれば最初のもの）
    let mut index: HashMap<String, usize> = HashMap::new();
    for (i, p) in params.iter().enumerate() {
        index.entry(p.to_string()).or_insert(i);
    }
    // (役割, 期間の始め, 終わり, 組み合わせの番号) → (損益率, 最大DD)。同じ鍵が重なれば最初の記録
    type Key = (String, i64, i64, usize);
    let mut scores: HashMap<Key, (Option<Decimal>, Decimal)> = HashMap::new();
    let mut unfinished = 0;
    for (id, p, from, to, role, status) in children {
        let p: serde_json::Value = serde_json::from_str(&p)?;
        let Some(&i) = index.get(&p.to_string()) else {
            continue;
        };
        if status != "finished" {
            unfinished += 1;
            continue;
        }
        let key = (role.unwrap_or_default(), from, to, i);
        if scores.contains_key(&key) {
            continue;
        }
        let m = metrics(conn, id)?;
        scores.insert(key, (m.total_return, m.max_drawdown));
    }
    let score_of = |role: &str, r: &TimeRange, i: usize| {
        scores
            .get(&(role.to_string(), r.from.ms(), r.to.ms(), i))
            .copied()
    };
    // 予定した実行のうち、正常に終わった記録がないもの
    let missing = windows
        .iter()
        .flat_map(|(train, test)| {
            std::iter::once(("train", *train)).chain(test.map(|t| ("test", t)))
        })
        .map(|(role, r)| {
            (0..params.len())
                .filter(|&i| score_of(role, &r, i).is_none())
                .count()
        })
        .sum();
    let mut combos: Vec<ComboStats> = params
        .iter()
        .map(|p| ComboStats {
            params_json: p.to_string(),
            test_returns: Vec::new(),
            test_drawdowns: Vec::new(),
            selected: 0,
        })
        .collect();
    let mut results = Vec::new();
    for (train, test) in &windows {
        let train_scores: Vec<(usize, Option<Decimal>, Decimal)> = (0..params.len())
            .filter_map(|i| score_of("train", train, i).map(|(r, dd)| (i, r, dd)))
            .collect();
        let selected = select(&train_scores, criterion, max_drawdown);
        if let Some(t) = test {
            for (i, c) in combos.iter_mut().enumerate() {
                if let Some((Some(r), dd)) = score_of("test", t, i) {
                    c.test_returns.push(r);
                    c.test_drawdowns.push(dd);
                }
            }
            if let Some(i) = selected {
                combos[i].selected += 1;
            }
        }
        results.push(WindowResult {
            train: *train,
            test: *test,
            selected,
            train_score: selected.and_then(|i| score_of("train", train, i)),
            test_score: match (selected, test) {
                (Some(i), Some(t)) => score_of("test", t, i),
                _ => None,
            },
        });
    }
    let proposal = results
        .pop()
        .filter(|w| w.test.is_none())
        .ok_or_else(|| bad("提案の窓"))?;
    Ok(WalkForwardReport {
        parent_run_id: parent,
        strategy: strategy.trim_start_matches("wf:").to_string(),
        range: range_of(&spec["range"])?,
        train_days: spec["train_days"]
            .as_i64()
            .ok_or_else(|| bad("train_days"))?,
        test_days: spec["test_days"].as_i64().ok_or_else(|| bad("test_days"))?,
        step_days: spec["step_days"].as_i64().ok_or_else(|| bad("step_days"))?,
        criterion,
        max_drawdown,
        params,
        windows: results,
        proposal,
        combos,
        unfinished,
        parent_status,
        missing,
    })
}

fn opt_pct(v: Option<Decimal>) -> String {
    v.map(pct).unwrap_or_else(|| "-".into())
}

/// 日本時間の日付。0 時ちょうどでなければ時刻も付ける（分まで。秒・ミリ秒があればそれも）。
fn date(t: Timestamp) -> String {
    let s = t.to_jst_string();
    // RFC 3339（例: 2024-01-01T12:30:45.123+09:00）の日付と、時差を除いた時刻
    let (Some(d), Some(time)) = (s.get(..10), s.get(11..s.len().saturating_sub(6))) else {
        return s;
    };
    let ms = (t.ms() + 9 * 3_600_000).rem_euclid(crate::domain::time::DAY_MS);
    if ms == 0 {
        d.to_string()
    } else if ms % 60_000 == 0 {
        format!("{d} {}", &time[..5])
    } else {
        format!("{d} {time}")
    }
}

fn span(r: &TimeRange) -> String {
    format!("{} 〜 {}", date(r.from), date(r.to))
}

fn score(s: Option<(Option<Decimal>, Decimal)>) -> String {
    match s {
        Some((r, dd)) => format!("{} / DD {}", opt_pct(r), pct(dd)),
        None => "-".into(),
    }
}

/// 評価分析の結果の表。
pub fn walk_forward_table(conn: &Connection, parent: i64) -> Result<String> {
    let r = walk_forward_report(conn, parent)?;
    let mut s = format!(
        "評価分析（ウォークフォワード、親の実行 {}）: 戦略 {}、期間 {}、探索用 {} 日・確認用 {} 日・{} 日ずつずらす、組み合わせ {} 件、窓 {} 件\n",
        r.parent_run_id,
        r.strategy,
        span(&r.range),
        r.train_days,
        r.test_days,
        r.step_days,
        r.params.len(),
        r.windows.len()
    );
    s.push_str(&format!(
        "評価の基準: {}{}\n",
        r.criterion.label(),
        r.max_drawdown
            .map(|d| format!("（最大ドローダウン {} 以内）", pct(d)))
            .unwrap_or_default()
    ));
    if r.unfinished > 0 {
        s.push_str(&format!(
            "※ 正常に終わらなかった実行が {} 件あります。これらは成績に含めていません。\n",
            r.unfinished
        ));
    }
    if !r.is_complete() {
        s.push_str(&format!(
            "※ 評価分析が最後まで終わっていません（親の実行の状態 {}、予定した実行のうち成績のないもの {} 件）。結果は途中までの参考値で、確認用の期間をつないだ損益率は出しません。\n",
            r.parent_status, r.missing
        ));
    }
    s.push_str("\n窓 | 探索用の期間 | 確認用の期間 | 選んだ係数 | 探索用: 損益率 / 最大DD | 確認用: 損益率 / 最大DD\n");
    for (i, w) in r.windows.iter().enumerate() {
        s.push_str(&format!(
            "{} | {} | {} | {} | {} | {}\n",
            i + 1,
            span(&w.train),
            w.test.as_ref().map(span).unwrap_or_default(),
            r.params_of(w.selected),
            score(w.train_score),
            score(w.test_score)
        ));
    }
    match r.chained_test_return() {
        Some(x) => {
            s.push_str(&format!(
                "確認用の期間をつないだ損益率（各窓で選んだ係数で順に運用した場合。選べなかった窓は 0）: {}\n",
                pct(x)
            ));
            if r.step_days > r.test_days {
                s.push_str(&format!(
                    "※ ずらす幅（{} 日）が確認用の期間（{} 日）より長いため、確認用の期間の間の日は含めていません（JPY で待機した扱い、0%）。\n",
                    r.step_days, r.test_days
                ));
            }
        }
        None if r.step_days < r.test_days => s.push_str(
            "※ ずらす幅が確認用の期間より短く窓が重なるため、確認用の期間をつないだ損益率は出しません。\n",
        ),
        None => {}
    }
    s.push_str("\n組み合わせ | 確認用の損益率: 平均 / 最小 / 最大 | 確認用の最大DD: 平均 / 最悪 | 選ばれた回数\n");
    for c in &r.combos {
        s.push_str(&format!(
            "{} | {} / {} / {} | {} / {} | {}\n",
            c.params_json,
            opt_pct(c.mean_return()),
            opt_pct(c.min_return()),
            opt_pct(c.max_return()),
            opt_pct(c.mean_drawdown()),
            opt_pct(c.worst_drawdown()),
            c.selected
        ));
    }
    s.push_str(&format!(
        "\n現時点の係数の推定（直近の探索用の期間 {} で、評価の基準に合う組み合わせ）: {}\n",
        span(&r.proposal.train),
        r.params_of(r.proposal.selected)
    ));
    s.push_str(&format!(
        "  その期間の成績: {}\n",
        score(r.proposal.train_score)
    ));
    if r.proposal.selected.is_some() {
        s.push_str(&format!(
            "  安定性: 確認用の期間のある窓 {} 件のうち、この係数が選ばれたのは {} 件。選ばれる係数が前の窓から変わった回数 {} 回\n",
            r.windows.len(),
            r.proposal_support(),
            r.selection_changes()
        ));
    }
    s.push_str(&format!(
        "  過剰適合の目安: 試した組み合わせ {} 件。選んだ係数の探索用と確認用の損益率の差（探索 − 確認）の平均 {}\n",
        r.params.len(),
        opt_pct(r.mean_train_test_gap())
    ));
    s.push_str("※ 推定は過去のデータから計算した値で、将来の成績を保証しません。試す組み合わせが多いほど、探索用の期間で偶然よく見える係数が選ばれやすくなります。\n");
    s.push_str("※ 本ツールは投資助言を行いません。係数を使うかどうかは利用者が判断してください。動いているデモの設定は自動では変えません。\n");
    Ok(s)
}

/// 評価分析の窓ごとの結果を CSV で書き出す。書いた行数（見出しを除く）を返す。
pub fn walk_forward_csv<W: Write>(conn: &Connection, parent: i64, out: W) -> Result<usize> {
    let r = walk_forward_report(conn, parent)?;
    let mut w = csv::Writer::from_writer(out);
    w.write_record([
        "window",
        "train_from",
        "train_to",
        "test_from",
        "test_to",
        "selected_params_json",
        "train_return",
        "train_max_drawdown",
        "test_return",
        "test_max_drawdown",
    ])?;
    let d = |v: Option<Decimal>| v.map(|x| x.normalize().to_string()).unwrap_or_default();
    let mut n = 0;
    for (i, x) in r
        .windows
        .iter()
        .chain(std::iter::once(&r.proposal))
        .enumerate()
    {
        let label = if x.test.is_none() {
            "proposal".to_string()
        } else {
            (i + 1).to_string()
        };
        w.write_record([
            label,
            x.train.from.to_jst_string(),
            x.train.to.to_jst_string(),
            x.test.map(|t| t.from.to_jst_string()).unwrap_or_default(),
            x.test.map(|t| t.to.to_jst_string()).unwrap_or_default(),
            x.selected
                .and_then(|i| r.params.get(i))
                .map(|p| p.to_string())
                .unwrap_or_default(),
            d(x.train_score.and_then(|s| s.0)),
            d(x.train_score.map(|s| s.1)),
            d(x.test_score.and_then(|s| s.0)),
            d(x.test_score.map(|s| s.1)),
        ])?;
        n += 1;
    }
    w.flush()?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_shows_the_time_only_when_not_midnight_in_jst() {
        let d = |x: &str| date(Timestamp::parse(x).unwrap());
        assert_eq!(d("2024-01-01"), "2024-01-01");
        assert_eq!(d("2024-01-01T12:30:00+09:00"), "2024-01-01 12:30");
        assert_eq!(d("2024-01-01T12:30:45+09:00"), "2024-01-01 12:30:45");
        assert_eq!(
            d("2024-01-01T00:00:00.123+09:00"),
            "2024-01-01 00:00:00.123"
        );
        // UTC 0 時は JST 9 時
        assert_eq!(d("2024-01-01T00:00:00Z"), "2024-01-01 09:00");
    }
}
