//! ボリンジャーバンドの逆張り（#130）。
//!
//! 直近 `lookback` 本の終値の平均と標準偏差（母標準偏差）を求め、最新の終値が
//! 「平均 − `band_width` × 標準偏差」以下なら買う条件、平均以上なら売る条件とする。銘柄を比べる指標は
//! 「(終値 − 平均) ÷ 標準偏差」（小さいほど平均から下に離れた）。値動きがなく標準偏差が 0 の銘柄は
//! 買わない。保有の決め方は [`super::signal`]。本ツールは投資助言を行わない。

use rust_decimal::{Decimal, MathematicalOps};
use serde_json::{Value, json};

use super::signal::{self, Prefer, Signal, mean_close, num};
use super::{CostView, Decision, HoldingView, MarketView, Strategy};
use crate::domain::fmt_dec;
use crate::{Error, Result};

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct BollingerParams {
    /// 平均と標準偏差を求める終値の本数 N（最新の足を含む。2 以上）。
    pub lookback: usize,
    /// バンドの幅（標準偏差の何倍か。例: 2）。
    pub band_width: Decimal,
}

impl BollingerParams {
    pub fn validate(&self) -> Result<()> {
        if self.lookback < 2 {
            return Err(Error::Invalid(
                "strategy.lookback は 2 以上にしてください（標準偏差を求めるため）".into(),
            ));
        }
        if self.band_width <= Decimal::ZERO {
            return Err(Error::Invalid(format!(
                "strategy.band_width は 0 より大きくしてください（{}）",
                self.band_width
            )));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "lookback": self.lookback,
            "band_width": fmt_dec(self.band_width),
        })
    }
}

pub struct BollingerReversion {
    p: BollingerParams,
}

impl BollingerReversion {
    pub fn new(p: BollingerParams) -> Result<Self> {
        p.validate()?;
        Ok(BollingerReversion { p })
    }

    fn signal(&self, market: &MarketView, asset: &str) -> Option<Signal> {
        let c = market.recent(asset, self.p.lookback);
        if c.len() < self.p.lookback {
            return None;
        }
        let mean = mean_close(c)?;
        let var = c
            .iter()
            .map(|x| (x.close - mean) * (x.close - mean))
            .sum::<Decimal>()
            / Decimal::from(c.len());
        let sd = var.sqrt()?;
        let last = c[c.len() - 1].close;
        let lower = mean - self.p.band_width * sd;
        let score = if sd > Decimal::ZERO {
            (last - mean) / sd
        } else {
            Decimal::ZERO
        };
        Some(Signal {
            score,
            enter: sd > Decimal::ZERO && last <= lower,
            exit: last >= mean,
            note: format!(
                "終値 {}、平均 {}・下のバンド {}（平均から標準偏差の {} 倍）",
                num(last),
                num(mean),
                num(lower),
                num(score)
            ),
        })
    }
}

impl Strategy for BollingerReversion {
    fn name(&self) -> &str {
        "bollinger_reversion"
    }

    fn params(&self) -> Value {
        self.p.to_json()
    }

    fn warmup_bars(&self) -> usize {
        self.p.lookback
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

    fn s(width: &str) -> BollingerReversion {
        BollingerReversion::new(BollingerParams {
            lookback: 4,
            band_width: dec(width),
        })
        .unwrap()
    }

    #[test]
    fn buys_below_the_band_and_sells_at_the_mean() {
        let mut st = s("1");
        assert_eq!(st.warmup_bars(), 4);
        // 終値 102, 102, 98, 98 → 平均 100、標準偏差 2。最新 98 は 平均 − 1×2 = 98 以下
        let a = series(&["102", "102", "98", "98"]);
        let d = run(&mut st, &[("A", &a)], None);
        assert_eq!(target(&d), Some("A"));
        assert_eq!(d.scores["A"], "-1");
        // 幅 1.5 なら下のバンドは 97 で、98 は届かない
        let mut wide = s("1.5");
        assert_eq!(target(&run(&mut wide, &[("A", &a)], None)), None);
        // 保有中は平均に戻るまで持ち、戻ったら売る
        assert_eq!(target(&run(&mut st, &[("A", &a)], Some("A"))), Some("A"));
        let back = series(&["98", "98", "102", "102"]);
        assert_eq!(target(&run(&mut st, &[("A", &back)], Some("A"))), None);
    }

    #[test]
    fn flat_prices_are_not_bought() {
        let mut st = s("1");
        let flat = series(&["100", "100", "100", "100"]);
        assert_eq!(target(&run(&mut st, &[("A", &flat)], None)), None);
        for (n, w) in [(1, "2"), (4, "0")] {
            assert!(
                BollingerReversion::new(BollingerParams {
                    lookback: n,
                    band_width: dec(w)
                })
                .is_err()
            );
        }
    }
}
