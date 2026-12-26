//! 手数料の行がない期間と、確かめられていない期間の一覧（`catalog gaps`・操作画面で同じ処理）。

use rusqlite::Connection;

use super::{Catalog, UnverifiedFeePeriod};
use crate::domain::Timestamp;
use crate::{Error, Result};

/// ペアごとの見つかった期間。
#[derive(Debug, Clone, PartialEq)]
pub struct PairGaps {
    pub exchange: String,
    pub pair: String,
    /// 手数料の行がない期間 `[from, to)`。
    pub missing: Vec<(Timestamp, Timestamp)>,
    /// 確かめられていない期間。
    pub unverified: Vec<UnverifiedFeePeriod>,
    /// 上の 2 つの説明の文。
    pub lines: Vec<String>,
}

/// 一覧の結果。
#[derive(Debug, Clone, PartialEq)]
pub struct GapsReport {
    /// 調べた売買ペアの数（0 なら、登録済みのペアがない）。
    pub pairs: usize,
    /// 期間が見つかったペアだけ。
    pub found: Vec<PairGaps>,
}

/// 登録済みの売買ペア（`exchange`・`pair` で絞り込む）について、`from`（省略するとそのペアの最も古い
/// ローソク足。足がなければ行がない期間は調べない）から `to`（含まない）までを調べる。
pub fn fee_gaps(
    conn: &Connection,
    catalog: &Catalog,
    exchange: Option<&str>,
    pair: Option<&str>,
    from: Option<Timestamp>,
    to: Timestamp,
) -> Result<GapsReport> {
    if let Some(f) = from
        && f >= to
    {
        return Err(Error::Invalid(
            "調べる期間の開始には、終わり（省略時は現在）より前の時刻を指定してください".into(),
        ));
    }
    let pairs: Vec<(String, String)> = conn
        .prepare(
            "SELECT exchange, pair FROM instruments
             WHERE (?1 IS NULL OR exchange = ?1) AND (?2 IS NULL OR pair = ?2)
             ORDER BY exchange, pair",
        )?
        .query_map(rusqlite::params![exchange, pair], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut found = Vec::new();
    for (ex, p) in &pairs {
        let start = match from {
            Some(f) => Some(f),
            None => conn
                .query_row(
                    "SELECT MIN(open_time) FROM candles WHERE exchange = ?1 AND pair = ?2",
                    [ex, p],
                    |r| r.get::<_, Option<i64>>(0),
                )?
                .map(Timestamp),
        };
        let mut lines = Vec::new();
        let missing = start
            .filter(|s| *s < to)
            .map(|s| catalog.missing_fee_periods(ex, p, s, to))
            .unwrap_or_default();
        for (a, b) in &missing {
            lines.push(format!(
                "手数料の行がない期間 {}〜{}",
                a.to_jst_string(),
                b.to_jst_string()
            ));
        }
        let unverified: Vec<UnverifiedFeePeriod> = catalog
            .unverified_fee_periods(Some(ex), Some(p), start.unwrap_or(Timestamp(i64::MIN)), to)
            .into_iter()
            .cloned()
            .collect();
        lines.extend(unverified.iter().map(|u| u.describe()));
        if !lines.is_empty() {
            found.push(PairGaps {
                exchange: ex.clone(),
                pair: p.clone(),
                missing,
                unverified,
                lines,
            });
        }
    }
    Ok(GapsReport {
        pairs: pairs.len(),
        found,
    })
}
