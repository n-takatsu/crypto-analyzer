//! RSI の逆張り（#130）。
//!
//! 直近 `lookback` 本の終値の変化から RSI（0〜100）を求め、`entry_level` 以下なら買う条件、
//! `exit_level` 以上なら売る条件とする。RSI は、値上がり幅と値下がり幅の単純平均から
//! 「100 − 100 ÷ (1 + 平均の値上がり幅 ÷ 平均の値下がり幅)」で求める（Cutler 型。指数平滑の
//! Wilder 型と違い、見る範囲より前の足に左右されない）。銘柄を比べる指標は RSI（小さいほど売られた）。
//! 保有の決め方は [`super::signal`]。本ツールは投資助言を行わない。

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::signal::{self, Prefer, Signal, num};
use super::{CostView, Decision, HoldingView, MarketView, Strategy};
use crate::domain::{Candle, fmt_dec};
use crate::{Error, Result};

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct RsiParams {
    /// RSI を求める変化の本数 N（N + 1 本の終値を使う）。
    pub lookback: usize,
    /// RSI がこの値以下なら買う（例: 30）。
    pub entry_level: Decimal,
    /// RSI がこの値以上なら売る（例: 60。`entry_level` より大きい）。
    pub exit_level: Decimal,
}

impl RsiParams {
    pub fn validate(&self) -> Result<()> {
        if self.lookback == 0 {
            return Err(Error::Invalid(
                "strategy.lookback は 1 以上にしてください".into(),
            ));
        }
        let hundred = Decimal::ONE_HUNDRED;
        if self.entry_level <= Decimal::ZERO
            || self.entry_level >= self.exit_level
            || self.exit_level >= hundred
        {
            return Err(Error::Invalid(format!(
                "strategy.entry_level と exit_level は 0 < entry_level < exit_level < 100 にしてください（{} と {}）",
                self.entry_level, self.exit_level
            )));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "lookback": self.lookback,
            "entry_level": fmt_dec(self.entry_level),
            "exit_level": fmt_dec(self.exit_level),
        })
    }
}

/// 終値の並びの RSI（Cutler 型）。変化がなければ 50、値下がりがなければ 100。
pub fn rsi(c: &[Candle]) -> Option<Decimal> {
    if c.len() < 2 {
        return None;
    }
    let (mut up, mut down) = (Decimal::ZERO, Decimal::ZERO);
    for w in c.windows(2) {
        let d = w[1].close - w[0].close;
        if d > Decimal::ZERO {
            up += d;
        } else {
            down -= d;
        }
    }
    let hundred = Decimal::ONE_HUNDRED;
    Some(match (up.is_zero(), down.is_zero()) {
        (true, true) => hundred / Decimal::TWO,
        (_, true) => hundred,
        // 平均の比は合計の比と同じ
        _ => hundred - hundred / (Decimal::ONE + up / down),
    })
}

pub struct RsiReversion {
    p: RsiParams,
}

impl RsiReversion {
    pub fn new(p: RsiParams) -> Result<Self> {
        p.validate()?;
        Ok(RsiReversion { p })
    }

    fn signal(&self, market: &MarketView, asset: &str) -> Option<Signal> {
        let c = market.recent(asset, self.p.lookback + 1);
        if c.len() < self.p.lookback + 1 {
            return None;
        }
        let v = rsi(c)?;
        Some(Signal {
            score: v,
            enter: v <= self.p.entry_level,
            exit: v >= self.p.exit_level,
            note: format!(
                "RSI {}、買いの水準 {}・売りの水準 {}",
                num(v),
                fmt_dec(self.p.entry_level),
                fmt_dec(self.p.exit_level)
            ),
        })
    }
}

impl Strategy for RsiReversion {
    fn name(&self) -> &str {
        "rsi_reversion"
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
        signal::decide(signals, holding, Prefer::Low, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;
    use crate::strategy::signal::tests::{run, series, target};

    fn s() -> RsiReversion {
        RsiReversion::new(RsiParams {
            lookback: 4,
            entry_level: dec("30"),
            exit_level: dec("60"),
        })
        .unwrap()
    }

    #[test]
    fn computes_cutler_rsi() {
        // 値上がり 10 + 10、値下がり 20 + 20 → 100 − 100 ÷ (1 + 20/40) = 33.33…
        let c = series(&["100", "110", "90", "100", "80"]);
        assert_eq!(rsi(&c).unwrap().round_dp(2), dec("33.33"));
        assert_eq!(rsi(&series(&["100", "100"])).unwrap(), dec("50"));
        assert_eq!(rsi(&series(&["100", "101"])).unwrap(), dec("100"));
        assert_eq!(rsi(&series(&["101", "100"])).unwrap(), dec("0"));
        assert!(rsi(&series(&["100"])).is_none());
    }

    #[test]
    fn buys_oversold_and_sells_on_recovery() {
        let mut st = s();
        assert_eq!(st.warmup_bars(), 5);
        // 下げ続け（RSI 0）→ 買う。B（RSI 33.33）より売られた A を選ぶ
        let a = series(&["100", "95", "90", "85", "80"]);
        let b = series(&["100", "110", "90", "100", "80"]);
        let d = run(&mut st, &[("A", &a), ("B", &b)], None);
        assert_eq!(target(&d), Some("A"));
        assert_eq!(d.scores["A"], "0");
        // 保有中は、RSI が売りの水準に届くまで持つ
        assert_eq!(target(&run(&mut st, &[("A", &b)], Some("A"))), Some("A"));
        let up = series(&["80", "85", "90", "85", "95"]);
        assert_eq!(target(&run(&mut st, &[("A", &up)], Some("A"))), None);
    }

    #[test]
    fn levels_must_be_ordered() {
        for (e, x) in [("0", "60"), ("60", "60"), ("30", "100"), ("70", "60")] {
            assert!(
                RsiReversion::new(RsiParams {
                    lookback: 4,
                    entry_level: dec(e),
                    exit_level: dec(x)
                })
                .is_err(),
                "{e} {x}"
            );
        }
    }
}
