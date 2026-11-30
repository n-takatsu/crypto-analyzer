//! モメンタム・ローテーション戦略（#4）。
//!
//! 対象銘柄の過去 N 本の騰落率で順位付けし、最上位が保有銘柄を閾値以上上回ったら乗り換える。
//! 最上位の騰落率が下限以下（全銘柄が下落基調）なら JPY で待機する。
//! 本ツールは投資助言を行わない。パラメータの良し悪しはバックテストの結果から利用者が判断する。

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::{CostView, Decision, HoldingView, MarketView, Strategy, Target};
use crate::domain::{Asset, fmt_dec};
use crate::{Error, Result};

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct MomentumParams {
    /// 騰落率を測る足の本数 N（N 本前の終値と最新の終値を比べる）。
    pub lookback: usize,
    /// 乗り換えに必要な騰落率の差（例: 0.10 = 10 ポイント）。
    pub switch_threshold: Decimal,
    /// 最上位の騰落率がこの値以下なら JPY で待機する（例: 0 = 下落基調なら待機）。
    pub min_return: Decimal,
    /// true なら、乗り換えの往復コスト（手数料・スプレッド・滑り）を閾値に上乗せする。
    pub cost_aware: bool,
}

impl MomentumParams {
    pub fn validate(&self) -> Result<()> {
        if self.lookback == 0 {
            return Err(Error::Invalid(
                "strategy.lookback は 1 以上にしてください".into(),
            ));
        }
        if self.switch_threshold < Decimal::ZERO {
            return Err(Error::Invalid(format!(
                "strategy.switch_threshold は 0 以上にしてください（{}）",
                self.switch_threshold
            )));
        }
        Ok(())
    }
}

pub struct MomentumRotation {
    p: MomentumParams,
}

impl MomentumRotation {
    pub fn new(p: MomentumParams) -> Result<Self> {
        p.validate()?;
        Ok(MomentumRotation { p })
    }

    /// N 本前の終値に対する最新の終値の騰落率。足が足りない、または基準価格が 0 以下なら None。
    fn momentum(&self, market: &MarketView, asset: &str) -> Option<Decimal> {
        let c = market.recent(asset, self.p.lookback + 1);
        if c.len() < self.p.lookback + 1 {
            return None;
        }
        let (base, last) = (c[0].close, c[c.len() - 1].close);
        (base > Decimal::ZERO).then(|| last / base - Decimal::ONE)
    }

    /// 銘柄を売って別の銘柄を買う往復のコスト率（概算）。
    fn round_trip_cost(costs: &CostView, from: &str, to: &str) -> Decimal {
        let leg = |a: &str| {
            costs.fees.get(a).map(|f| f.taker).unwrap_or_default()
                + costs.spread_rates.get(a).copied().unwrap_or_default()
        };
        leg(from) + leg(to)
    }
}

impl Strategy for MomentumRotation {
    fn name(&self) -> &str {
        "momentum_rotation"
    }

    fn params(&self) -> Value {
        json!({
            "lookback": self.p.lookback,
            "switch_threshold": fmt_dec(self.p.switch_threshold),
            "min_return": fmt_dec(self.p.min_return),
            "cost_aware": self.p.cost_aware,
        })
    }

    fn warmup_bars(&self) -> usize {
        self.p.lookback + 1
    }

    fn decide(&mut self, market: &MarketView, holding: &HoldingView, costs: &CostView) -> Decision {
        // 各銘柄の騰落率（銘柄名順で決定的に）
        let mut scored: Vec<(Asset, Decimal)> = market
            .universe()
            .iter()
            .filter_map(|a| self.momentum(market, a).map(|m| (a.clone(), m)))
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0));
        let mut scores = Map::new();
        for (a, m) in &scored {
            scores.insert(a.clone(), Value::String(fmt_dec(m.round_dp(8))));
        }
        let scores = Value::Object(scores);

        // 最上位（同率なら銘柄名順で先のもの）
        let best = scored
            .iter()
            .fold(None::<&(Asset, Decimal)>, |acc, x| match acc {
                Some(b) if b.1 >= x.1 => Some(b),
                _ => Some(x),
            })
            .cloned();
        let Some((best, best_ret)) = best else {
            return Decision {
                target: Target::Cash,
                scores,
                reason: "騰落率を計算できる銘柄がないため JPY で待機".into(),
            };
        };
        if best_ret <= self.p.min_return {
            return Decision {
                target: Target::Cash,
                scores,
                reason: format!(
                    "最上位 {best} の騰落率 {} が下限 {} 以下のため JPY で待機",
                    pct(best_ret),
                    pct(self.p.min_return)
                ),
            };
        }
        let hold = |a: &str, reason: String| Decision {
            target: Target::Hold {
                asset: a.to_string(),
                use_yield: true, // 使うかは実行設定 [yield] で決める
            },
            scores: scores.clone(),
            reason,
        };
        let current = holding
            .asset
            .as_ref()
            .and_then(|h| scored.iter().find(|(a, _)| a == h).cloned());
        match current {
            None => hold(
                &best,
                format!("最上位 {best}（騰落率 {}）を保有", pct(best_ret)),
            ),
            Some((h, h_ret)) if h == best => hold(
                &h,
                format!("保有中の {h} が最上位（騰落率 {}）のため継続", pct(h_ret)),
            ),
            Some((h, h_ret)) => {
                let extra = if self.p.cost_aware {
                    Self::round_trip_cost(costs, &h, &best)
                } else {
                    Decimal::ZERO
                };
                let need = self.p.switch_threshold + extra;
                let gap = best_ret - h_ret;
                if gap >= need {
                    hold(
                        &best,
                        format!(
                            "{best}（{}）が保有中の {h}（{}）を {} 上回り、必要な差 {} 以上のため乗り換え",
                            pct(best_ret),
                            pct(h_ret),
                            pct(gap),
                            pct(need)
                        ),
                    )
                } else {
                    hold(
                        &h,
                        format!(
                            "最上位 {best} との差 {} が必要な差 {} 未満のため {h} を継続",
                            pct(gap),
                            pct(need)
                        ),
                    )
                }
            }
        }
    }
}

fn pct(d: Decimal) -> String {
    format!("{}%", (d * Decimal::ONE_HUNDRED).round_dp(2))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::catalog::FeeRate;
    use crate::domain::{Candle, Timestamp, dec};

    fn series(closes: &[&str]) -> Vec<Candle> {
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

    fn params(th: &str) -> MomentumParams {
        MomentumParams {
            lookback: 2,
            switch_threshold: dec(th),
            min_return: dec("0"),
            cost_aware: false,
        }
    }

    fn costs() -> CostView {
        let fee = FeeRate {
            maker: dec("0"),
            taker: dec("0.01"),
            schedule_id: None,
        };
        CostView {
            fees: [("A".to_string(), fee), ("B".to_string(), fee)].into(),
            spread_rates: [
                ("A".to_string(), dec("0.01")),
                ("B".to_string(), dec("0.01")),
            ]
            .into(),
            yields: Default::default(),
        }
    }

    fn decide(s: &mut MomentumRotation, a: &[&str], b: &[&str], held: Option<&str>) -> Decision {
        let ca = series(a);
        let cb = series(b);
        let universe = vec!["A".to_string(), "B".to_string()];
        let candles: HashMap<&str, &[Candle]> = [("A", ca.as_slice()), ("B", cb.as_slice())].into();
        let view = MarketView::new(Timestamp(100), &universe, candles);
        let h = HoldingView {
            asset: held.map(str::to_string),
            locked_until: None,
        };
        s.decide(&view, &h, &costs())
    }

    fn target(d: &Decision) -> Option<&str> {
        match &d.target {
            Target::Cash | Target::Accumulate { .. } => None,
            Target::Hold { asset, .. } => Some(asset),
        }
    }

    #[test]
    fn enters_best_and_waits_when_all_fall() {
        let mut s = MomentumRotation::new(params("0.1")).unwrap();
        // A: +10%、B: +30%
        let d = decide(&mut s, &["100", "105", "110"], &["100", "110", "130"], None);
        assert_eq!(target(&d), Some("B"));
        assert_eq!(d.scores["B"], "0.3");
        // 全銘柄が下落
        let d = decide(
            &mut s,
            &["100", "95", "90"],
            &["100", "99", "98"],
            Some("B"),
        );
        assert_eq!(target(&d), None);
    }

    #[test]
    fn switches_only_above_threshold() {
        let mut s = MomentumRotation::new(params("0.1")).unwrap();
        // 保有 A +10%、B +15% → 差 5 ポイント < 10 → 継続
        let d = decide(
            &mut s,
            &["100", "105", "110"],
            &["100", "110", "115"],
            Some("A"),
        );
        assert_eq!(target(&d), Some("A"));
        // B +25% → 差 15 ポイント ≥ 10 → 乗り換え
        let d = decide(
            &mut s,
            &["100", "105", "110"],
            &["100", "110", "125"],
            Some("A"),
        );
        assert_eq!(target(&d), Some("B"));
    }

    #[test]
    fn cost_aware_raises_the_bar() {
        // 往復コスト = (0.01 + 0.01) × 2 = 4 ポイント。差 12 ポイントは 10 + 4 に届かない
        let mut p = params("0.1");
        p.cost_aware = true;
        let mut s = MomentumRotation::new(p).unwrap();
        let d = decide(
            &mut s,
            &["100", "105", "110"],
            &["100", "110", "122"],
            Some("A"),
        );
        assert_eq!(target(&d), Some("A"));
        let d = decide(
            &mut s,
            &["100", "105", "110"],
            &["100", "110", "125"],
            Some("A"),
        );
        assert_eq!(target(&d), Some("B"));
    }

    #[test]
    fn needs_enough_bars_and_valid_params() {
        let mut s = MomentumRotation::new(params("0")).unwrap();
        assert_eq!(s.warmup_bars(), 3);
        let d = decide(&mut s, &["100", "110"], &["100", "120"], None);
        assert_eq!(target(&d), None, "足が足りなければ待機");
        assert!(
            MomentumRotation::new(MomentumParams {
                lookback: 0,
                ..params("0")
            })
            .is_err()
        );
        assert!(MomentumRotation::new(params("-0.1")).is_err());
    }
}
