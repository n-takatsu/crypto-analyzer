//! 銘柄ごとの買い・売りの合図で動く戦略の共通部分（#130）。
//!
//! 移動平均のクロス・高値の更新・時系列モメンタム・RSI の逆張り・ボリンジャーバンドの逆張りは、
//! どれも銘柄ごとに「買う条件」「売る条件」と、銘柄を比べる指標を求める。保有の決め方は共通で:
//!
//! - 保有中は、その銘柄が売る条件に当たるまで持ち続ける（ほかの銘柄に乗り換えない）。
//! - 円で待っているとき（または売る条件に当たったとき）は、買う条件に当たる銘柄のうち指標が最も
//!   強い銘柄（順張りは大きい方、逆張りは小さい方）を買う。なければ円で待つ。
//!
//! 状態を持たない（保有と確定済みの足だけで決まる）。本ツールは投資助言を行わない。

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use super::{Decision, HoldingView, Target};
use crate::domain::{Asset, Candle, fmt_dec};

/// 1 銘柄の合図。
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    /// 銘柄を比べる指標（`decisions.scores_json` に保存する）。
    pub score: Decimal,
    /// 買う条件に当たるか。
    pub enter: bool,
    /// 売る条件に当たるか。
    pub exit: bool,
    /// 判断の理由に添える説明（指標の値など）。
    pub note: String,
}

/// 買う銘柄の選び方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefer {
    /// 指標が大きい銘柄（順張り）。
    High,
    /// 指標が小さい銘柄（逆張り）。
    Low,
}

/// 合図から目標の保有を決める。`signals` は指標を求められた銘柄だけ（足が足りない銘柄は入れない）。
pub fn decide(
    mut signals: Vec<(Asset, Signal)>,
    holding: &HoldingView,
    prefer: Prefer,
    use_yield: bool,
) -> Decision {
    // 銘柄名順で決定的に
    signals.sort_by(|a, b| a.0.cmp(&b.0));
    let mut scores = Map::new();
    for (a, s) in &signals {
        scores.insert(a.clone(), Value::String(fmt_dec(s.score.round_dp(8))));
    }
    let scores = Value::Object(scores);
    let hold = |asset: &str, reason: String| Decision {
        target: Target::Hold {
            asset: asset.to_string(),
            use_yield,
        },
        scores: scores.clone(),
        reason,
    };

    // 保有中の銘柄が売る条件に当たらなければ持ち続ける
    let held = holding.asset.as_deref();
    let held_signal = held.and_then(|h| signals.iter().find(|(a, _)| a == h));
    let sold = match (held, held_signal) {
        (Some(h), Some((_, s))) if !s.exit => {
            return hold(
                h,
                format!("保有中の {h}（{}）は売る条件に当たらないため継続", s.note),
            );
        }
        (Some(h), Some((_, s))) => Some(format!("{h} が売る条件に当たったため売る（{}）", s.note)),
        (Some(h), None) => Some(format!("保有中の {h} は指標を求められないため売る")),
        (None, _) => None,
    };

    // 買う条件に当たる銘柄のうち、指標が最も強い銘柄（同じなら銘柄名順で先のもの）
    let better = |x: Decimal, y: Decimal| match prefer {
        Prefer::High => x > y,
        Prefer::Low => x < y,
    };
    let best = signals
        .iter()
        .filter(|(a, s)| s.enter && Some(a.as_str()) != held)
        .fold(None::<&(Asset, Signal)>, |acc, x| match acc {
            Some(b) if !better(x.1.score, b.1.score) => Some(b),
            _ => Some(x),
        });
    let lead = sold.map(|s| format!("{s}。")).unwrap_or_default();
    match best {
        Some((a, s)) => hold(
            a,
            format!("{lead}{a}（{}）が買う条件に当たったため保有", s.note),
        ),
        None => Decision {
            target: Target::Cash,
            scores,
            reason: format!("{lead}買う条件に当たる銘柄がないため JPY で待機"),
        },
    }
}

/// 終値の単純平均。空なら None。
pub fn mean_close(c: &[Candle]) -> Option<Decimal> {
    (!c.is_empty()).then(|| c.iter().map(|x| x.close).sum::<Decimal>() / Decimal::from(c.len()))
}

/// 比率を百分率の文字列にする（小数第 2 位まで）。
pub fn pct(v: Decimal) -> String {
    format!("{}%", (v * Decimal::ONE_HUNDRED).round_dp(2))
}

/// 価格などを小数第 2 位までの文字列にする。
pub fn num(v: Decimal) -> String {
    fmt_dec(v.round_dp(2))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::domain::{Timestamp, dec};
    use crate::strategy::{CostView, MarketView, Strategy};

    /// 終値（と高値・安値）が同じ足の並び。
    pub fn series(closes: &[&str]) -> Vec<Candle> {
        closes
            .iter()
            .enumerate()
            .map(|(i, c)| Candle {
                open_time: Timestamp(i as i64),
                open: dec(c),
                high: dec(c),
                low: dec(c),
                close: dec(c),
                volume: dec("1"),
            })
            .collect()
    }

    /// 銘柄ごとの足 `data` と保有 `held` で 1 回判断する（銘柄リストは `data` の銘柄）。
    pub fn run(st: &mut dyn Strategy, data: &[(&str, &[Candle])], held: Option<&str>) -> Decision {
        let universe: Vec<Asset> = data.iter().map(|(a, _)| a.to_string()).collect();
        let candles: HashMap<&str, &[Candle]> = data.iter().copied().collect();
        let view = MarketView::new(Timestamp(1_000), &universe, candles);
        let costs = CostView {
            fees: HashMap::new(),
            spread_rates: HashMap::new(),
            yields: HashMap::new(),
        };
        st.decide(&view, &holding(held), &costs)
    }

    /// 保有先（円なら None）。
    pub fn target(d: &Decision) -> Option<&str> {
        match &d.target {
            Target::Cash | Target::Accumulate { .. } => None,
            Target::Hold { asset, .. } => Some(asset),
        }
    }

    fn sig(score: &str, enter: bool, exit: bool) -> Signal {
        Signal {
            score: dec(score),
            enter,
            exit,
            note: score.into(),
        }
    }

    fn holding(a: Option<&str>) -> HoldingView {
        HoldingView {
            asset: a.map(str::to_string),
            locked_until: None,
        }
    }

    #[test]
    fn keeps_holding_until_exit_then_picks_the_strongest() {
        let s = || {
            vec![
                ("B".to_string(), sig("0.3", true, false)),
                ("A".to_string(), sig("0.1", false, false)),
                ("C".to_string(), sig("0.2", true, false)),
            ]
        };
        // 保有中の A は売る条件に当たらない → 継続（B の方が強くても乗り換えない）
        let d = decide(s(), &holding(Some("A")), Prefer::High, true);
        assert_eq!(target(&d), Some("A"));
        assert_eq!(d.scores["B"], "0.3");
        // 円で待っているときは、順張りは指標が大きい B、逆張りは小さい C
        assert_eq!(
            target(&decide(s(), &holding(None), Prefer::High, true)),
            Some("B")
        );
        assert_eq!(
            target(&decide(s(), &holding(None), Prefer::Low, false)),
            Some("C")
        );
        // 保有中の A が売る条件に当たれば、買う条件の銘柄に移る
        let mut v = s();
        v[1].1.exit = true;
        let d = decide(v, &holding(Some("A")), Prefer::High, true);
        assert_eq!(target(&d), Some("B"));
        assert!(
            d.reason.contains("A が売る条件に当たったため売る"),
            "{}",
            d.reason
        );
    }

    #[test]
    fn waits_in_cash_when_nothing_enters() {
        let v = vec![("A".to_string(), sig("0.1", false, true))];
        let d = decide(v.clone(), &holding(Some("A")), Prefer::High, true);
        assert_eq!(target(&d), None);
        assert!(d.reason.contains("JPY で待機"), "{}", d.reason);
        // 売った銘柄は、同じ判断で買い直さない（買う条件にも当たる書き方でも）
        let v = vec![("A".to_string(), sig("0.1", true, true))];
        assert_eq!(
            target(&decide(v, &holding(Some("A")), Prefer::High, true)),
            None
        );
        // 保有中の銘柄の指標を求められなければ売る
        let d = decide(vec![], &holding(Some("A")), Prefer::High, true);
        assert_eq!(target(&d), None);
        assert!(d.reason.contains("指標を求められない"), "{}", d.reason);
    }

    #[test]
    fn ties_go_to_the_first_name() {
        let v = vec![
            ("B".to_string(), sig("0.2", true, false)),
            ("A".to_string(), sig("0.2", true, false)),
        ];
        assert_eq!(
            target(&decide(v, &holding(None), Prefer::High, true)),
            Some("A")
        );
    }
}
