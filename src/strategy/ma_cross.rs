//! 移動平均のクロス（順張り、#130）。
//!
//! 直近 `short_window` 本の終値の平均（短期）が、直近 `long_window` 本の終値の平均（長期）より上なら
//! 買う条件、以下なら売る条件とする。銘柄を比べる指標は「短期 ÷ 長期 − 1」（大きいほど強い）。
//! 保有の決め方は [`super::signal`]。本ツールは投資助言を行わない。

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signal::{self, Prefer, Signal, mean_close, num, pct};
use super::{CostView, Decision, HoldingView, MarketView, Strategy};
use crate::{Error, Result};

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct MaCrossParams {
    /// 短期の移動平均の本数。
    pub short_window: usize,
    /// 長期の移動平均の本数（`short_window` より大きい）。
    pub long_window: usize,
}

impl MaCrossParams {
    pub fn validate(&self) -> Result<()> {
        if self.short_window == 0 || self.short_window >= self.long_window {
            return Err(Error::Invalid(format!(
                "strategy.short_window は 1 以上で、long_window より小さくしてください（{} と {}）",
                self.short_window, self.long_window
            )));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "short_window": self.short_window,
            "long_window": self.long_window,
        })
    }
}

pub struct MaCross {
    p: MaCrossParams,
}

impl MaCross {
    pub fn new(p: MaCrossParams) -> Result<Self> {
        p.validate()?;
        Ok(MaCross { p })
    }

    fn signal(&self, market: &MarketView, asset: &str) -> Option<Signal> {
        let c = market.recent(asset, self.p.long_window);
        if c.len() < self.p.long_window {
            return None;
        }
        let long = mean_close(c)?;
        let short = mean_close(&c[c.len() - self.p.short_window..])?;
        if long <= Decimal::ZERO {
            return None;
        }
        let score = short / long - Decimal::ONE;
        Some(Signal {
            score,
            enter: score > Decimal::ZERO,
            exit: score <= Decimal::ZERO,
            note: format!(
                "短期の平均 {}・長期の平均 {}、差 {}",
                num(short),
                num(long),
                pct(score)
            ),
        })
    }
}

impl Strategy for MaCross {
    fn name(&self) -> &str {
        "ma_cross"
    }

    fn params(&self) -> Value {
        self.p.to_json()
    }

    fn warmup_bars(&self) -> usize {
        self.p.long_window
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
    use crate::strategy::signal::tests::{run, series, target};

    fn s(short: usize, long: usize) -> MaCross {
        MaCross::new(MaCrossParams {
            short_window: short,
            long_window: long,
        })
        .unwrap()
    }

    #[test]
    fn holds_while_short_average_is_above_long() {
        let mut st = s(2, 4);
        assert_eq!(st.warmup_bars(), 4);
        // 上げ基調: 短期 (130+140)/2 = 135 > 長期 (110+120+130+140)/4 = 125
        let up = series(&["110", "120", "130", "140"]);
        let d = run(&mut st, &[("A", &up)], None);
        assert_eq!(target(&d), Some("A"));
        assert_eq!(d.scores["A"], "0.08");
        // 下げ基調なら売る
        let down = series(&["140", "130", "120", "110"]);
        assert_eq!(target(&run(&mut st, &[("A", &down)], Some("A"))), None);
        // 足が足りなければ買わない
        let short = series(&["110", "120", "130"]);
        assert_eq!(target(&run(&mut st, &[("A", &short)], None)), None);
    }

    #[test]
    fn needs_short_below_long() {
        for (short, long) in [(0, 3), (3, 3), (4, 3)] {
            assert!(
                MaCross::new(MaCrossParams {
                    short_window: short,
                    long_window: long
                })
                .is_err()
            );
        }
    }
}
