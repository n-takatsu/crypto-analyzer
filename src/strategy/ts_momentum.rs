//! 時系列モメンタム（順張り、#130）。
//!
//! `lookback` 本前の終値に対する最新の終値の騰落率が `min_return` より上なら買う条件、以下なら売る条件と
//! する。モメンタム・ローテーション（`momentum_rotation`）と違い、保有中はほかの銘柄が強くなっても
//! 乗り換えず、その銘柄の騰落率が基準以下になるまで持つ。保有の決め方は [`super::signal`]。
//! 本ツールは投資助言を行わない。

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signal::{self, Prefer, Signal, pct};
use super::{CostView, Decision, HoldingView, MarketView, Strategy};
use crate::domain::fmt_dec;
use crate::{Error, Result};

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct TsMomentumParams {
    /// 騰落率を測る足の本数 N。
    pub lookback: usize,
    /// 騰落率がこの値より上なら持ち、以下なら円で待つ（例: 0）。
    pub min_return: Decimal,
}

impl TsMomentumParams {
    pub fn validate(&self) -> Result<()> {
        if self.lookback == 0 {
            return Err(Error::Invalid(
                "strategy.lookback は 1 以上にしてください".into(),
            ));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "lookback": self.lookback,
            "min_return": fmt_dec(self.min_return),
        })
    }
}

pub struct TsMomentum {
    p: TsMomentumParams,
}

impl TsMomentum {
    pub fn new(p: TsMomentumParams) -> Result<Self> {
        p.validate()?;
        Ok(TsMomentum { p })
    }

    fn signal(&self, market: &MarketView, asset: &str) -> Option<Signal> {
        let c = market.recent(asset, self.p.lookback + 1);
        if c.len() < self.p.lookback + 1 {
            return None;
        }
        let (base, last) = (c[0].close, c[c.len() - 1].close);
        if base <= Decimal::ZERO {
            return None;
        }
        let score = last / base - Decimal::ONE;
        Some(Signal {
            score,
            enter: score > self.p.min_return,
            exit: score <= self.p.min_return,
            note: format!("騰落率 {}、基準 {}", pct(score), pct(self.p.min_return)),
        })
    }
}

impl Strategy for TsMomentum {
    fn name(&self) -> &str {
        "ts_momentum"
    }

    fn params(&self) -> Value {
        self.p.to_json()
    }

    fn warmup_bars(&self) -> usize {
        self.p.lookback + 1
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

    fn s(min: &str) -> TsMomentum {
        TsMomentum::new(TsMomentumParams {
            lookback: 2,
            min_return: dec(min),
        })
        .unwrap()
    }

    #[test]
    fn holds_while_return_is_above_the_base_without_rotating() {
        let mut st = s("0");
        assert_eq!(st.warmup_bars(), 3);
        let a = series(&["100", "105", "110"]); // +10%
        let b = series(&["100", "120", "130"]); // +30%
        // 円からは強い B を買う
        let d = run(&mut st, &[("A", &a), ("B", &b)], None);
        assert_eq!(target(&d), Some("B"));
        assert_eq!(d.scores["A"], "0.1");
        // A を保有中なら、B が強くても乗り換えない
        assert_eq!(
            target(&run(&mut st, &[("A", &a), ("B", &b)], Some("A"))),
            Some("A")
        );
        // A が基準以下になったら売り、B に移る
        let a_down = series(&["100", "100", "100"]);
        assert_eq!(
            target(&run(&mut st, &[("A", &a_down), ("B", &b)], Some("A"))),
            Some("B")
        );
        // 基準を上げると、+10% では買わない
        let mut st = s("0.1");
        assert_eq!(target(&run(&mut st, &[("A", &a)], None)), None);
        assert!(
            TsMomentum::new(TsMomentumParams {
                lookback: 0,
                min_return: dec("0")
            })
            .is_err()
        );
    }
}
