//! 逆張り（平均回帰）戦略（#19）。
//!
//! JPY で待機中は、対象銘柄の過去 N 本の騰落率を調べ、`entry_drop` 以上下げた銘柄のうち
//! 最も下げた銘柄を買う。保有中は、最新の終値が直近 N 本の終値の平均に戻ったら売って JPY に戻る。
//! 保有が `max_hold_bars` に達しても戻らなければ売る（0 なら上限なし）。
//! 上限は既定では時間（買うと決めた判断時刻からの足の本数）で数え、デモの中断中や足の欠けの間も
//! 保有の期間に含める。`hold_basis = "decisions"` なら、戦略が判断した回数で数える（#27）。
//! 本ツールは投資助言を行わない。パラメータの良し悪しはバックテストの結果から利用者が判断する。

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::{CostView, Decision, HoldingView, MarketView, Strategy, Target};
use crate::domain::{Asset, Interval, Timestamp, fmt_dec};
use crate::{Error, Result};

/// 保有の上限（`max_hold_bars`）の数え方（#27）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldBasis {
    /// 時間（保有を始めた判断時刻からの足の本数）。中断・足の欠けの間も数える。
    Bars,
    /// 戦略が判断した回数。中断・足の欠けの間は数えない。
    Decisions,
}

impl HoldBasis {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "bars" => Ok(HoldBasis::Bars),
            "decisions" => Ok(HoldBasis::Decisions),
            other => Err(Error::Invalid(format!(
                "strategy.hold_basis は \"bars\" か \"decisions\" にしてください（{other}）"
            ))),
        }
    }
}

/// パラメータ。
#[derive(Debug, Clone, PartialEq)]
pub struct MeanReversionParams {
    /// 下落を測る足の本数 N（N 本前の終値と最新の終値を比べる）。平均もこの本数で求める。
    pub lookback: usize,
    /// 買う条件の下落率（例: 0.10 = 10% 以上下げた銘柄を買う）。正の値で指定する。
    pub entry_drop: Decimal,
    /// 保有の上限。平均に戻らなくてもここに達したら売る。0 なら上限なし。数え方は `hold_basis`。
    pub max_hold_bars: usize,
    /// 保有の上限の数え方（既定は時間）。
    pub hold_basis: HoldBasis,
    /// 足の間隔（時間で数えるときに使う。実行の設定の値）。
    pub interval: Interval,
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
        let mut v = json!({
            "lookback": self.lookback,
            "entry_drop": fmt_dec(self.entry_drop),
            "max_hold_bars": self.max_hold_bars,
        });
        // 判断の回数で数える（#27 より前と同じ）ときは書かない。#27 より前の実行の
        // パラメータと一致させ、`hold_basis = "decisions"` で再開できるようにする
        if self.hold_basis == HoldBasis::Bars {
            v["hold_basis"] = json!("bars");
        }
        v
    }
}

pub struct MeanReversion {
    p: MeanReversionParams,
    /// 保有中の銘柄と、保有を始めた判断時刻から数えた判断の回数。
    held: Option<(Asset, usize)>,
    /// 保有を始めた判断時刻（時間で数えるときに使う）。
    since: Option<Timestamp>,
    /// 買うと決めた銘柄と判断時刻（約定したかは次の判断で保有を見て確かめる）。
    entry: Option<(Asset, Timestamp)>,
}

impl MeanReversion {
    pub fn new(p: MeanReversionParams) -> Result<Self> {
        p.validate()?;
        Ok(MeanReversion {
            p,
            held: None,
            since: None,
            entry: None,
        })
    }

    /// 保有の回数（上限と比べる値）。時間で数えるときは、保有を始めた判断時刻からの足の本数 + 1。
    fn hold_count(&self, decisions: usize, now: Timestamp) -> usize {
        match (self.p.hold_basis, self.since) {
            (HoldBasis::Bars, Some(since)) => {
                let bars = (now.ms() - since.ms()) / self.p.interval.duration_ms();
                usize::try_from(bars.max(0))
                    .unwrap_or(usize::MAX)
                    .saturating_add(1)
            }
            _ => decisions,
        }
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
        json!({
            "held": self.held,
            "since": self.since.map(|t| t.ms()),
            "entry": self.entry.as_ref().map(|(a, t)| (a, t.ms())),
        })
    }

    fn restore_state(&mut self, v: &Value) -> Result<()> {
        self.held = serde_json::from_value(v["held"].clone())
            .map_err(|e| Error::Invalid(format!("逆張りの状態を読めません: {e}")))?;
        // #27 より前の写しには `since` がない（判断の回数から次の判断時刻で補う）
        self.since = match &v["since"] {
            Value::Null => None,
            x => Some(Timestamp(x.as_i64().ok_or_else(|| {
                Error::Invalid("逆張りの状態（since）を読めません".into())
            })?)),
        };
        self.entry = serde_json::from_value::<Option<(Asset, i64)>>(v["entry"].clone())
            .map_err(|e| Error::Invalid(format!("逆張りの状態（entry）を読めません: {e}")))?
            .map(|(a, t)| (a, Timestamp(t)));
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
            let now = market.now();
            let decisions = match &self.held {
                Some((a, n)) if *a == h => n + 1,
                _ => {
                    // 買うと決めた判断時刻（下の待機中の分岐で覚えた時刻）から数える。買った直後に
                    // 判断時刻が抜けても、その間を保有の期間に含めるため（#27）。覚えていなければいまから
                    if !matches!(&self.entry, Some((a, _)) if *a == h) {
                        self.entry = Some((h.clone(), now));
                    }
                    self.since = self.entry.as_ref().map(|(_, t)| *t);
                    1
                }
            };
            self.entry = None;
            // 保有を始めた時刻がない（#27 より前の写しから再開した）ときは、判断の回数から補う
            if self.since.is_none() {
                let back =
                    i64::try_from(decisions - 1).unwrap_or(0) * self.p.interval.duration_ms();
                self.since = Some(Timestamp(now.ms() - back));
            }
            self.held = Some((h.clone(), decisions));
            let count = self.hold_count(decisions, now);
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
                let unit = match self.p.hold_basis {
                    HoldBasis::Bars => "本（足の本数）",
                    HoldBasis::Decisions => "回（判断の回数）",
                };
                return cash(format!(
                    "{h} の保有が上限の {}{unit}に達したため売る",
                    self.p.max_hold_bars
                ));
            }
            return hold(&h, format!("{h} が平均に戻るまで保有を続ける"));
        }
        self.held = None;
        self.since = None;
        // 前の判断で買うと決めたが約定しなかった（いまも JPY）なら、その時刻は保有の始まりにしない
        self.entry = None;

        // JPY で待機中: 最も下げた銘柄（同率なら銘柄名順で先のもの）が下落の条件を満たせば買う
        let worst = scored
            .iter()
            .fold(None::<&(Asset, Decimal)>, |acc, x| match acc {
                Some(b) if b.1 <= x.1 => Some(b),
                _ => Some(x),
            })
            .cloned();
        match worst {
            Some((a, ch)) if ch <= -self.p.entry_drop => {
                // 約定すれば、この判断時刻を保有の始まりにする（次に保有を見た判断時刻で確定する）
                self.entry = Some((a.clone(), market.now()));
                hold(
                    &a,
                    format!(
                        "{a} が直近 {} 本で {} 下げ、条件の {} 以上の下落のため買う",
                        self.p.lookback,
                        pct(-ch),
                        pct(self.p.entry_drop)
                    ),
                )
            }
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
            hold_basis: HoldBasis::Bars,
            interval: Interval::Day1,
        };
        let mut a = MeanReversion::new(p.clone()).unwrap();
        a.held = Some(("ETH".into(), 3));
        a.since = Some(Timestamp(12_345));
        let mut b = MeanReversion::new(p).unwrap();
        b.restore_state(&a.state()).unwrap();
        assert_eq!(b.held, Some(("ETH".into(), 3)));
        assert_eq!(
            b.since,
            Some(Timestamp(12_345)),
            "保有を始めた時刻も戻る（#27）"
        );
    }

    /// 保有の上限を時間で数えると、判断のなかった間（中断・足の欠け）も数える。
    /// 判断の回数で数えると、その間は増えない（#27）。
    #[test]
    fn hold_limit_counts_time_or_decisions() {
        let day = Interval::Day1.duration_ms();
        let run = |basis: HoldBasis| {
            let mut s = MeanReversion::new(MeanReversionParams {
                lookback: 3,
                entry_drop: dec("0.10"),
                max_hold_bars: 3,
                hold_basis: basis,
                interval: Interval::Day1,
            })
            .unwrap();
            // 平均（100）を下回ったまま保有を続ける
            let data = bars(&["100", "100", "100", "80"]);
            let mut out = Vec::new();
            // 1 日目に保有を始め、2 日目の後に 4 日中断して 7 日目に再開する
            for d in [1, 2, 7] {
                let universe = vec!["ETH".to_string()];
                let candles = [("ETH", data.as_slice())].into_iter().collect();
                let view = MarketView::new(Timestamp(d * day), &universe, candles);
                let holding = HoldingView {
                    asset: Some("ETH".into()),
                    locked_until: None,
                };
                out.push(s.decide(&view, &holding, &costs()).target == Target::Cash);
            }
            (out, s)
        };
        // 時間: 7 日目は保有を始めてから 7 本目（上限 3 を超える）なので売る
        let (sold, s) = run(HoldBasis::Bars);
        assert_eq!(sold, vec![false, false, true]);
        assert_eq!(s.since, Some(Timestamp(day)));
        // 判断の回数: 7 日目はまだ 3 回目なので、ちょうど上限で売る（中断の間は数えない）
        let (sold, _) = run(HoldBasis::Decisions);
        assert_eq!(sold, vec![false, false, true]);
        // 判断の回数で 2 回目までなら、時間では上限を超えていても売らない
        let mut s = MeanReversion::new(MeanReversionParams {
            lookback: 3,
            entry_drop: dec("0.10"),
            max_hold_bars: 3,
            hold_basis: HoldBasis::Decisions,
            interval: Interval::Day1,
        })
        .unwrap();
        let data = bars(&["100", "100", "100", "80"]);
        let mut last = None;
        for d in [1, 9] {
            let universe = vec!["ETH".to_string()];
            let candles = [("ETH", data.as_slice())].into_iter().collect();
            let view = MarketView::new(Timestamp(d * day), &universe, candles);
            let holding = HoldingView {
                asset: Some("ETH".into()),
                locked_until: None,
            };
            last = Some(s.decide(&view, &holding, &costs()).target);
        }
        assert_ne!(
            last,
            Some(Target::Cash),
            "判断は 2 回目なので上限に達しない"
        );
        // 同じ間隔を時間で数えると 9 本目なので売る
        let mut s = MeanReversion::new(MeanReversionParams {
            lookback: 3,
            entry_drop: dec("0.10"),
            max_hold_bars: 3,
            hold_basis: HoldBasis::Bars,
            interval: Interval::Day1,
        })
        .unwrap();
        for d in [1, 9] {
            let universe = vec!["ETH".to_string()];
            let candles = [("ETH", data.as_slice())].into_iter().collect();
            let view = MarketView::new(Timestamp(d * day), &universe, candles);
            let holding = HoldingView {
                asset: Some("ETH".into()),
                locked_until: None,
            };
            last = Some(s.decide(&view, &holding, &costs()).target);
        }
        assert_eq!(last, Some(Target::Cash));
    }

    /// 買った直後に判断時刻が抜けても、買うと決めた判断時刻から数える。約定しなかった買いの
    /// 時刻は保有の始まりにしない（#27）。
    #[test]
    fn hold_limit_counts_from_the_buy_decision() {
        let day = Interval::Day1.duration_ms();
        let p = MeanReversionParams {
            lookback: 3,
            entry_drop: dec("0.10"),
            max_hold_bars: 3,
            hold_basis: HoldBasis::Bars,
            interval: Interval::Day1,
        };
        // 20% 下げた足（買う条件）と、平均を下回ったままの足
        let drop = bars(&["100", "90", "85", "80"]);
        let at = |s: &mut MeanReversion, d: i64, held: Option<&str>| {
            let universe = vec!["ETH".to_string()];
            let candles = [("ETH", drop.as_slice())].into_iter().collect();
            let view = MarketView::new(Timestamp(d * day), &universe, candles);
            let holding = HoldingView {
                asset: held.map(str::to_string),
                locked_until: None,
            };
            s.decide(&view, &holding, &costs()).target
        };
        // 1 日目に買い、2〜8 日目は判断時刻がなく、9 日目に初めて保有を見る（写しを経由しても同じ）
        let mut s = MeanReversion::new(p.clone()).unwrap();
        assert_ne!(at(&mut s, 1, None), Target::Cash);
        let mut s2 = MeanReversion::new(p.clone()).unwrap();
        s2.restore_state(&s.state()).unwrap();
        assert_eq!(
            at(&mut s2, 9, Some("ETH")),
            Target::Cash,
            "9 本目なので上限 3 で売る"
        );
        assert_eq!(s2.since, Some(Timestamp(day)));
        // 1 日目の買いが約定せず（2 日目も JPY）、3 日目に買い直したなら、3 日目から数える
        let mut s = MeanReversion::new(p).unwrap();
        at(&mut s, 1, None);
        at(&mut s, 2, None);
        assert_eq!(s.entry.as_ref().map(|(_, t)| *t), Some(Timestamp(2 * day)));
        at(&mut s, 3, None);
        assert_ne!(
            at(&mut s, 4, Some("ETH")),
            Target::Cash,
            "3 日目から 2 本目"
        );
        assert_eq!(s.since, Some(Timestamp(3 * day)));
    }

    /// #27 より前の写し（保有を始めた時刻がない）から再開すると、判断の回数から補う。
    #[test]
    fn restore_without_since_estimates_from_decisions() {
        let day = Interval::Day1.duration_ms();
        let mut s = MeanReversion::new(MeanReversionParams {
            lookback: 3,
            entry_drop: dec("0.10"),
            max_hold_bars: 0,
            hold_basis: HoldBasis::Bars,
            interval: Interval::Day1,
        })
        .unwrap();
        s.restore_state(&json!({ "held": ["ETH", 2] })).unwrap();
        assert_eq!(s.since, None);
        let data = bars(&["100", "100", "100", "80"]);
        let universe = vec!["ETH".to_string()];
        let candles = [("ETH", data.as_slice())].into_iter().collect();
        let view = MarketView::new(Timestamp(10 * day), &universe, candles);
        let holding = HoldingView {
            asset: Some("ETH".into()),
            locked_until: None,
        };
        s.decide(&view, &holding, &costs());
        // 3 回目の判断なので、2 本前から保有していたとみなす
        assert_eq!(s.since, Some(Timestamp(8 * day)));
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
            hold_basis: HoldBasis::Decisions,
            interval: Interval::Day1,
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
