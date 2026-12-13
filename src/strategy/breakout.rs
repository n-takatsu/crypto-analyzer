//! 高値の更新（ブレイクアウト、順張り、#130）。
//!
//! 最新の終値が、その前の `entry_window` 本の高値の最大を超えたら買う条件、その前の `exit_window` 本の
//! 安値の最小を割ったら売る条件とする（最新の足は比べる範囲に入れない）。銘柄を比べる指標は
//! 「終値 ÷ 直前の最高値 − 1」（大きいほど強く抜けた）。保有の決め方は [`super::signal`]。
//! 本ツールは投資助言を行わない。

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signal::{self, Prefer, Signal, num, pct};
use super::{CostView, Decision, HoldingView, MarketView, Strategy};
use crate::{Error, Result};

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct BreakoutParams {
    /// 買う条件の、直前の高値を見る本数 N。
    pub entry_window: usize,
    /// 売る条件の、直前の安値を見る本数 M。
    pub exit_window: usize,
}

impl BreakoutParams {
    pub fn validate(&self) -> Result<()> {
        if self.entry_window == 0 || self.exit_window == 0 {
            return Err(Error::Invalid(format!(
                "strategy.entry_window と exit_window は 1 以上にしてください（{} と {}）",
                self.entry_window, self.exit_window
            )));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "entry_window": self.entry_window,
            "exit_window": self.exit_window,
        })
    }
}

pub struct Breakout {
    p: BreakoutParams,
}

impl Breakout {
    pub fn new(p: BreakoutParams) -> Result<Self> {
        p.validate()?;
        Ok(Breakout { p })
    }

    fn signal(&self, market: &MarketView, asset: &str) -> Option<Signal> {
        let need = self.p.entry_window.max(self.p.exit_window) + 1;
        let c = market.recent(asset, need);
        if c.len() < need {
            return None;
        }
        let (last, before) = c.split_last()?;
        let high = before[before.len() - self.p.entry_window..]
            .iter()
            .map(|x| x.high)
            .max()?;
        let low = before[before.len() - self.p.exit_window..]
            .iter()
            .map(|x| x.low)
            .min()?;
        if high <= Decimal::ZERO {
            return None;
        }
        let score = last.close / high - Decimal::ONE;
        Some(Signal {
            score,
            enter: last.close > high,
            exit: last.close < low,
            note: format!(
                "終値 {}、直前 {} 本の最高値 {}（差 {}）・直前 {} 本の最安値 {}",
                num(last.close),
                self.p.entry_window,
                num(high),
                pct(score),
                self.p.exit_window,
                num(low)
            ),
        })
    }
}

impl Strategy for Breakout {
    fn name(&self) -> &str {
        "breakout"
    }

    fn params(&self) -> Value {
        self.p.to_json()
    }

    fn warmup_bars(&self) -> usize {
        self.p.entry_window.max(self.p.exit_window) + 1
    }

    fn decide(&mut self, market: &MarketView, holding: &HoldingView, _: &CostView) -> Decision {
        let signals = market
            .universe()
            .iter()
            .filter_map(|a| self.signal(market, a).map(|s| (a.clone(), s)))
            .collect();
        signal::decide(signals, holding, Prefer::High, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;
    use crate::strategy::signal::tests::{run, series, target};

    fn s(entry: usize, exit: usize) -> Breakout {
        Breakout::new(BreakoutParams {
            entry_window: entry,
            exit_window: exit,
        })
        .unwrap()
    }

    #[test]
    fn buys_new_highs_and_sells_new_lows() {
        let mut st = s(3, 2);
        assert_eq!(st.warmup_bars(), 4);
        // 直前 3 本の最高値 110 を 121 で抜けた
        let up = series(&["100", "110", "105", "121"]);
        let d = run(&mut st, &[("A", &up)], None);
        assert_eq!(target(&d), Some("A"));
        assert_eq!(d.scores["A"], "0.1");
        // 抜けていなければ買わない（同じ値は抜けていない）
        let flat = series(&["100", "110", "105", "110"]);
        assert_eq!(target(&run(&mut st, &[("A", &flat)], None)), None);
        // 保有中は、直前 2 本の最安値 105 を割るまで持つ
        assert_eq!(target(&run(&mut st, &[("A", &flat)], Some("A"))), Some("A"));
        let down = series(&["100", "110", "105", "104"]);
        assert_eq!(target(&run(&mut st, &[("A", &down)], Some("A"))), None);
    }

    #[test]
    fn uses_highs_and_lows_of_the_bars_before() {
        let mut st = s(2, 2);
        let mut c = series(&["100", "100", "100", "108"]);
        c[2].high = dec("110"); // ひげの高値は抜けていない
        assert_eq!(target(&run(&mut st, &[("A", &c)], None)), None);
        c[2].high = dec("105");
        assert_eq!(target(&run(&mut st, &[("A", &c)], None)), Some("A"));
        assert!(
            Breakout::new(BreakoutParams {
                entry_window: 0,
                exit_window: 1
            })
            .is_err()
        );
    }
}
