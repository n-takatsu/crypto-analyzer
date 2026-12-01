//! 逆張り（平均回帰）戦略（#19）。
//!
//! JPY で待機中は、対象銘柄の過去 N 本の騰落率を調べ、`entry_drop` 以上下げた銘柄のうち
//! 最も下げた銘柄を買う。保有中は、最新の終値が直近 N 本の終値の平均に戻ったら売って JPY に戻る。
//! 保有が `max_hold_bars` 本に達しても戻らなければ売る（0 なら上限なし）。
//! 本ツールは投資助言を行わない。パラメータの良し悪しはバックテストの結果から利用者が判断する。

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::{CostView, Decision, HoldingView, MarketView, Strategy, Target};
use crate::domain::{Asset, fmt_dec};
use crate::{Error, Result};

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct MeanReversionParams {
    /// 下落を測る足の本数 N（N 本前の終値と最新の終値を比べる）。平均もこの本数で求める。
    pub lookback: usize,
    /// 買う条件の下落率（例: 0.10 = 10% 以上下げた銘柄を買う）。正の値で指定する。
    pub entry_drop: Decimal,
    /// 保有の上限（判断時刻の回数）。平均に戻らなくてもこの回数で売る。0 なら上限なし。
    pub max_hold_bars: usize,
}

impl MeanReversionParams {
    pub fn validate(&self) -> Result<()> {
        if self.lookback == 0 {
            return Err(Error::Invalid(
                "strategy.lookback は 1 以上にしてください".into(),
            ));
        }
        if self.entry_drop <= Decimal::ZERO || self.entry_drop >= Decimal::ONE {
            return Err(Error::Invalid(format!(
                "strategy.entry_drop は 0 より大きく 1 より小さくしてください（{}）",
                self.entry_drop
            )));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "lookback": self.lookback,
            "entry_drop": fmt_dec(self.entry_drop),
            "max_hold_bars": self.max_hold_bars,
        })
    }
}

pub struct MeanReversion {
    p: MeanReversionParams,
    /// 保有中の銘柄と、保有を始めた判断時刻から数えた判断の回数。
    held: Option<(Asset, usize)>,
}

impl MeanReversion {
    pub fn new(p: MeanReversionParams) -> Result<Self> {
        p.validate()?;
        Ok(MeanReversion { p, held: None })
    }

    /// N 本前の終値に対する最新の終値の騰落率。足が足りない、または基準価格が 0 以下なら None。
    fn change(&self, market: &MarketView, asset: &str) -> Option<Decimal> {
        let c = market.recent(asset, self.p.lookback + 1);
        if c.len() < self.p.lookback + 1 {
            return None;
        }
        let (base, last) = (c[0].close, c[c.len() - 1].close);
        (base > Decimal::ZERO).then(|| last / base - Decimal::ONE)
    }

    /// 直近 N 本の終値の平均と、最新の終値。足が足りなければ None。
    fn mean_and_last(&self, market: &MarketView, asset: &str) -> Option<(Decimal, Decimal)> {
        let c = market.recent(asset, self.p.lookback);
        if c.len() < self.p.lookback {
            return None;
        }
        let sum: Decimal = c.iter().map(|x| x.close).sum();
        Some((sum / Decimal::from(c.len()), c[c.len() - 1].close))
    }
}

fn pct(v: Decimal) -> String {
    format!("{}%", (v * Decimal::from(100)).round_dp(2))
}

impl Strategy for MeanReversion {
    fn name(&self) -> &str {
        "mean_reversion"
    }

    fn params(&self) -> Value {
        self.p.to_json()
    }

    fn warmup_bars(&self) -> usize {
        self.p.lookback + 1
    }

    fn state(&self) -> Value {
        json!({ "held": self.held })
    }

    fn restore_state(&mut self, v: &Value) -> Result<()> {
        self.held = serde_json::from_value(v["held"].clone())
            .map_err(|e| Error::Invalid(format!("逆張りの状態を読めません: {e}")))?;
        Ok(())
    }

    fn decide(
        &mut self,
        market: &MarketView,
        holding: &HoldingView,
        _costs: &CostView,
    ) -> Decision {
        // 各銘柄の騰落率（銘柄名順で決定的に）
        let mut scored: Vec<(Asset, Decimal)> = market
            .universe()
            .iter()
            .filter_map(|a| self.change(market, a).map(|m| (a.clone(), m)))
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0));
        let mut scores = Map::new();
        for (a, m) in &scored {
            scores.insert(a.clone(), Value::String(fmt_dec(m.round_dp(8))));
        }
        let scores = Value::Object(scores);
        let cash = |reason: String| Decision {
            target: Target::Cash,
            scores: scores.clone(),
            reason,
        };
        let hold = |a: &str, reason: String| Decision {
            target: Target::Hold {
                asset: a.to_string(),
                use_yield: false,
            },
            scores: scores.clone(),
            reason,
        };

        // 保有中: 平均に戻ったか、保有の上限に達したら売る
        if let Some(h) = holding.asset.clone() {
            let count = match &self.held {
                Some((a, n)) if *a == h => n + 1,
                _ => 1,
            };
            self.held = Some((h.clone(), count));
            // 売る判断でも保有回数は消さない。売れずに保有が残れば、次の判断でも同じ理由で売る
            // （売れて JPY になれば、待機中の分岐で消す）
            if !market.universe().contains(&h) {
                return cash(format!("保有中の {h} が購入対象から外れたため JPY に戻す"));
            }
            match self.mean_and_last(market, &h) {
                Some((mean, last)) if last >= mean => {
                    return cash(format!(
                        "{h} の終値 {last} が直近 {} 本の平均 {} に戻ったため売る",
                        self.p.lookback,
                        mean.round_dp(2)
                    ));
                }
                _ => {}
            }
            if self.p.max_hold_bars > 0 && count >= self.p.max_hold_bars {
                return cash(format!(
                    "{h} の保有が上限の {} 回に達したため売る",
                    self.p.max_hold_bars
                ));
            }
            return hold(&h, format!("{h} が平均に戻るまで保有を続ける"));
        }
        self.held = None;

        // JPY で待機中: 最も下げた銘柄（同率なら銘柄名順で先のもの）が下落の条件を満たせば買う
        let worst = scored
            .iter()
            .fold(None::<&(Asset, Decimal)>, |acc, x| match acc {
                Some(b) if b.1 <= x.1 => Some(b),
                _ => Some(x),
            })
            .cloned();
        match worst {
            Some((a, ch)) if ch <= -self.p.entry_drop => hold(
                &a,
                format!(
                    "{a} が直近 {} 本で {} 下げ、条件の {} 以上の下落のため買う",
                    self.p.lookback,
                    pct(-ch),
                    pct(self.p.entry_drop)
                ),
            ),
            Some((a, ch)) => cash(format!(
                "最も下げた {a} の騰落率 {} が条件の −{} に届かないため JPY で待機",
                pct(ch),
                pct(self.p.entry_drop)
            )),
            None => cash("騰落率を計算できる銘柄がないため JPY で待機".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::domain::{Candle, Timestamp, dec};

    #[test]
    fn held_count_round_trips() {
        let p = MeanReversionParams {
            lookback: 3,
            entry_drop: dec("0.1"),
            max_hold_bars: 5,
        };
        let mut a = MeanReversion::new(p.clone()).unwrap();
        a.held = Some(("ETH".into(), 3));
        let mut b = MeanReversion::new(p).unwrap();
        b.restore_state(&a.state()).unwrap();
        assert_eq!(b.held, Some(("ETH".into(), 3)));
    }

    fn bars(closes: &[&str]) -> Vec<Candle> {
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

    fn costs() -> CostView {
        CostView {
            fees: HashMap::new(),
            spread_rates: HashMap::new(),
            yields: HashMap::new(),
        }
    }

    fn decide(s: &mut MeanReversion, data: &[(&str, Vec<Candle>)], held: Option<&str>) -> Decision {
        let universe: Vec<Asset> = data.iter().map(|(a, _)| a.to_string()).collect();
        let candles = data.iter().map(|(a, c)| (*a, c.as_slice())).collect();
        let view = MarketView::new(Timestamp(100), &universe, candles);
        let holding = HoldingView {
            asset: held.map(str::to_string),
            locked_until: None,
        };
        s.decide(&view, &holding, &costs())
    }

    fn params(max_hold: usize) -> MeanReversionParams {
        MeanReversionParams {
            lookback: 3,
            entry_drop: dec("0.10"),
            max_hold_bars: max_hold,
        }
    }

    #[test]
    fn buys_the_biggest_drop_beyond_the_threshold() {
        let mut s = MeanReversion::new(params(0)).unwrap();
        // ETH は 3 本前から 20% 下げ、ALT は 12% 下げ、BTC は上げている
        let d = decide(
            &mut s,
            &[
                ("ALT", bars(&["100", "95", "90", "88"])),
                ("BTC", bars(&["100", "101", "102", "103"])),
                ("ETH", bars(&["100", "90", "85", "80"])),
            ],
            None,
        );
        assert_eq!(
            d.target,
            Target::Hold {
                asset: "ETH".into(),
                use_yield: false
            }
        );
        // 下落が条件に届かなければ待機
        let d = decide(&mut s, &[("BTC", bars(&["100", "98", "96", "95"]))], None);
        assert_eq!(d.target, Target::Cash);
        // 足が足りなければ待機
        let d = decide(&mut s, &[("BTC", bars(&["100", "80"]))], None);
        assert_eq!(d.target, Target::Cash);
    }

    #[test]
    fn sells_when_back_to_the_mean_or_after_the_holding_limit() {
        let mut s = MeanReversion::new(params(0)).unwrap();
        // 直近 3 本の平均 90 を最新の終値 95 が上回る → 売る
        let d = decide(
            &mut s,
            &[("ETH", bars(&["80", "85", "90", "95"]))],
            Some("ETH"),
        );
        assert_eq!(d.target, Target::Cash);
        // 平均（約 83.3）に届かなければ保有を続ける
        let d = decide(
            &mut s,
            &[("ETH", bars(&["90", "85", "85", "80"]))],
            Some("ETH"),
        );
        assert!(matches!(d.target, Target::Hold { .. }));

        // 保有の上限 2 回: 2 回目の判断で売る
        let mut s = MeanReversion::new(params(2)).unwrap();
        let down = || vec![("ETH", bars(&["90", "85", "85", "80"]))];
        assert!(matches!(
            decide(&mut s, &down(), Some("ETH")).target,
            Target::Hold { .. }
        ));
        assert_eq!(decide(&mut s, &down(), Some("ETH")).target, Target::Cash);
        // 売れずに保有が残った（約定しなかった）なら、次の判断でもすぐ売る
        assert_eq!(decide(&mut s, &down(), Some("ETH")).target, Target::Cash);
        // 売れて JPY に戻れば数え直す
        decide(&mut s, &down(), None);
        assert!(matches!(
            decide(&mut s, &down(), Some("ETH")).target,
            Target::Hold { .. }
        ));
    }

    #[test]
    fn params_are_validated() {
        for p in [
            MeanReversionParams {
                lookback: 0,
                ..params(0)
            },
            MeanReversionParams {
                entry_drop: dec("0"),
                ..params(0)
            },
            MeanReversionParams {
                entry_drop: dec("1"),
                ..params(0)
            },
        ] {
            assert!(MeanReversion::new(p).is_err());
        }
    }
}
