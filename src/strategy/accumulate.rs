//! 積立（#22）。期間ごとに決まった額を入金し、期間内の判断時刻のどこで買うかを相場を見て決める。売らない。
//!
//! - 期間は「週（JST の月曜 0 時で区切る）」または「N 日（期間の開始日から数える）」。どの期間に入るかは
//!   判断時刻（足の確定時刻）の JST の日付で決める。
//! - 期間ごとの予算は、その期間に入った最初の判断時刻に入金として記録する（engine が行う。実行の元手とは分ける）。
//! - 判断は足ごとに行う。まだ買っていない期間の分は、次の順で決める（判断に使うのは確定した足だけ）。
//!   1. 期限: 期間の最後の判断時刻（次の判断時刻が次の期間に入る）なら必ず買う。
//!   2. 急騰後は遅らせる: 直近 N 本で `delay_rise` 以上上がっていれば、その判断時刻は見送る。
//!   3. 前倒し: 最新の終値が直近 N 本の終値の平均を下回れば買う（`buy_below_mean`）。
//!   4. どれにも当たらなければ待つ。
//! - 足の欠けなどで期限の判断時刻を過ぎた期間の分は、次の判断時刻ですぐ買う（予算を繰り越さない）。
//! - 期間内の購入は銘柄ごとに 1 回にまとめる。複数銘柄は配分比率で予算を分け、銘柄ごとに上の規則で判断する。
//! - 売らない。売るのは廃止に伴う強制換金（engine が行う）だけ。
//!
//! 規則の値は利用者が決める。本ツールは推奨値を持たない。

use std::collections::HashMap;

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::{CostView, Decision, HoldingView, MarketView, Strategy, Target};
use crate::domain::time::DAY_MS;
use crate::domain::{Asset, Interval, Timestamp, fmt_dec};
use crate::{Error, Result};

const JST_OFFSET_MS: i64 = 9 * 3_600_000;

/// JST の日付の通し番号（1970-01-01 が 0）。
fn jst_day(t: Timestamp) -> i64 {
    (t.ms() + JST_OFFSET_MS).div_euclid(DAY_MS)
}

/// 積立の期間の区切り方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    /// 週ごと（JST の月曜 0 時で区切る）。
    Weekly,
    /// N 日ごと（`anchor_day` の JST の日付から数える）。
    Days { days: u32, anchor_day: i64 },
}

impl Period {
    /// 判断時刻 `t` が入る期間の番号。
    pub fn index(&self, t: Timestamp) -> i64 {
        let d = jst_day(t);
        match self {
            // 1970-01-05（通し番号 4）が月曜
            Period::Weekly => (d - 4).div_euclid(7),
            Period::Days { days, anchor_day } => (d - anchor_day).div_euclid(i64::from(*days)),
        }
    }

    fn to_json(self) -> Value {
        match self {
            Period::Weekly => json!({ "kind": "weekly" }),
            Period::Days { days, anchor_day } => json!({
                "kind": "days",
                "days": days,
                "from": Timestamp(anchor_day * DAY_MS - JST_OFFSET_MS).to_jst_string(),
            }),
        }
    }
}

/// 入金の予定。engine はこれに従って、期間ごとに `amount` を入金として記録する。
#[derive(Debug, Clone, PartialEq)]
pub struct DepositPlan {
    pub period: Period,
    /// 期間ごとの入金額（円）。
    pub amount: Decimal,
    /// 最初の期間（実行の期間の開始時刻が入る期間）の番号。
    pub first_period: i64,
    /// 買う銘柄と配分比率（比較基準の「単純な積立」が同じ配分で買う）。
    pub targets: Vec<(Asset, Decimal)>,
}

impl DepositPlan {
    /// `[from, to]` の判断時刻に対して入金される期間の数（期間の最初から最後まで）。
    pub fn periods_until(&self, to: Timestamp) -> i64 {
        (self.period.index(to) - self.first_period + 1).max(0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccumulateParams {
    pub period: Period,
    /// 期間ごとの予算（円）。
    pub budget_jpy: Decimal,
    /// 買う銘柄と配分比率（合計 1）。
    pub targets: Vec<(Asset, Decimal)>,
    /// 急騰・平均の判定に使う足の本数。
    pub lookback: usize,
    /// 直近 `lookback` 本でこの比率以上上がっていれば、その判断時刻は見送る。`None` なら使わない。
    pub delay_rise: Option<Decimal>,
    /// 最新の終値が直近 `lookback` 本の平均を下回れば前倒しで買う。
    pub buy_below_mean: bool,
}

impl AccumulateParams {
    pub fn validate(&self) -> Result<()> {
        if self.budget_jpy <= Decimal::ZERO {
            return Err(Error::Invalid(
                "積立の予算（budget_jpy）は 0 より大きくしてください".into(),
            ));
        }
        if let Period::Days { days: 0, .. } = self.period {
            return Err(Error::Invalid(
                "積立の期間の日数（period_days）は 1 以上にしてください".into(),
            ));
        }
        if self.targets.is_empty() {
            return Err(Error::Invalid(
                "積立で買う銘柄（asset または targets）を指定してください".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for (a, w) in &self.targets {
            if !seen.insert(a.as_str()) {
                return Err(Error::Invalid(format!("積立の銘柄が重複しています: {a}")));
            }
            if *w <= Decimal::ZERO {
                return Err(Error::Invalid(format!(
                    "積立の配分比率は 0 より大きくしてください: {a}"
                )));
            }
        }
        let sum: Decimal = self.targets.iter().map(|(_, w)| *w).sum();
        if sum != Decimal::ONE {
            return Err(Error::Invalid(format!(
                "積立の配分比率の合計は 1 にしてください（いまは {sum}）"
            )));
        }
        if self.lookback == 0 {
            return Err(Error::Invalid(
                "積立の lookback は 1 以上にしてください".into(),
            ));
        }
        if self.delay_rise.is_some_and(|r| r <= Decimal::ZERO) {
            return Err(Error::Invalid(
                "積立の delay_rise は 0 より大きくしてください".into(),
            ));
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "period": self.period.to_json(),
            "budget_jpy": fmt_dec(self.budget_jpy),
            "targets": self.targets.iter().map(|(a, w)| json!({ "asset": a, "weight": fmt_dec(*w) })).collect::<Vec<_>>(),
            "lookback": self.lookback,
            "delay_rise": self.delay_rise.map(fmt_dec),
            "buy_below_mean": self.buy_below_mean,
        })
    }
}

pub struct Accumulate {
    p: AccumulateParams,
    interval: Interval,
    first_period: i64,
    /// 銘柄ごとに、購入済みの最後の期間の番号。
    paid_through: HashMap<Asset, i64>,
    /// 直前の判断で買うことにした銘柄と、その前の `paid_through`・注文した金額・その前の繰り越し
    /// （約定しなければ戻し、一部だけ約定すれば残りを繰り越す）。
    pending: HashMap<Asset, Pending>,
    /// 銘柄ごとに、前の購入で使い切れなかった予算（一部だけ約定・数量の刻みへの切り捨てなど）。
    /// 次にその銘柄を買うときに上乗せする（予算を捨てない）。
    carry: HashMap<Asset, Decimal>,
}

/// 結果を待っている購入。
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Pending {
    prev_paid: i64,
    amount: Decimal,
    prev_carry: Decimal,
}

impl Accumulate {
    /// `start` は実行の期間の開始時刻（N 日ごとの期間はこの日から数える）。
    pub fn new(p: AccumulateParams, interval: Interval, start: Timestamp) -> Result<Self> {
        p.validate()?;
        let mut s = Accumulate {
            p,
            interval,
            first_period: 0,
            paid_through: HashMap::new(),
            pending: HashMap::new(),
            carry: HashMap::new(),
        };
        s.reset(start);
        Ok(s)
    }

    /// 入金を数え始める時刻を決め、購入の進み具合を初めからにする。
    fn reset(&mut self, start: Timestamp) {
        if let Period::Days { anchor_day, .. } = &mut self.p.period {
            *anchor_day = jst_day(start);
        }
        self.first_period = self.p.period.index(start);
        self.paid_through = self
            .p
            .targets
            .iter()
            .map(|(a, _)| (a.clone(), self.first_period - 1))
            .collect();
        self.pending.clear();
        self.carry.clear();
    }

    /// 直近 N 本での騰落率と、直近 N 本の終値の平均・最新の終値。足が足りなければ None。
    fn signals(
        &self,
        market: &MarketView,
        asset: &str,
    ) -> (Option<Decimal>, Option<(Decimal, Decimal)>) {
        let n = self.p.lookback;
        let c = market.recent(asset, n + 1);
        let rise = (c.len() == n + 1 && c[0].close > Decimal::ZERO)
            .then(|| c[n].close / c[0].close - Decimal::ONE);
        let c = market.recent(asset, n);
        let mean = (c.len() == n).then(|| {
            let sum: Decimal = c.iter().map(|x| x.close).sum();
            (sum / Decimal::from(n), c[n - 1].close)
        });
        (rise, mean)
    }
}

fn pct(v: Decimal) -> String {
    format!("{}%", (v * Decimal::from(100)).round_dp(2))
}

impl Strategy for Accumulate {
    fn name(&self) -> &str {
        "accumulate"
    }

    fn params(&self) -> Value {
        self.p.to_json()
    }

    fn warmup_bars(&self) -> usize {
        self.p.lookback + 1
    }

    fn deposit_plan(&self) -> Option<DepositPlan> {
        Some(DepositPlan {
            period: self.p.period,
            amount: self.p.budget_jpy,
            first_period: self.first_period,
            targets: self.p.targets.clone(),
        })
    }

    fn set_deposit_origin(&mut self, origin: Timestamp) {
        self.reset(origin);
    }

    fn skip_periods_before(&mut self, period: i64) {
        for paid in self.paid_through.values_mut() {
            *paid = (*paid).max(period - 1);
        }
        // 見送った期間の持ち越し（一部だけ約定した残り）も、まとめて買わないように捨てる
        self.carry.clear();
        self.pending.clear();
    }

    fn state(&self) -> serde_json::Value {
        let anchor_day = match self.p.period {
            Period::Days { anchor_day, .. } => Some(anchor_day),
            Period::Weekly => None,
        };
        json!({
            "first_period": self.first_period,
            "anchor_day": anchor_day,
            "paid_through": self.paid_through,
            "pending": self.pending,
            "carry": self.carry,
        })
    }

    fn restore_state(&mut self, v: &serde_json::Value) -> Result<()> {
        #[derive(serde::Deserialize)]
        struct S {
            first_period: i64,
            anchor_day: Option<i64>,
            paid_through: HashMap<Asset, i64>,
            pending: HashMap<Asset, Pending>,
            carry: HashMap<Asset, Decimal>,
        }
        let s: S = serde_json::from_value(v.clone())
            .map_err(|e| Error::Invalid(format!("積立の状態を読めません: {e}")))?;
        match (&mut self.p.period, s.anchor_day) {
            (Period::Days { anchor_day, .. }, Some(a)) => *anchor_day = a,
            (Period::Weekly, None) => {}
            _ => {
                return Err(Error::Invalid(
                    "積立の期間の設定が、保存した状態と合いません".into(),
                ));
            }
        }
        self.first_period = s.first_period;
        self.paid_through = s.paid_through;
        self.pending = s.pending;
        self.carry = s.carry;
        Ok(())
    }

    fn on_buy_result(&mut self, asset: &str, spent_jpy: Decimal) {
        let Some(p) = self.pending.remove(asset) else {
            return;
        };
        if spent_jpy <= Decimal::ZERO {
            // 約定しなかった（拒否された・買えなかった）: その期間を未購入に戻して次の判断で買い直す
            self.paid_through.insert(asset.to_string(), p.prev_paid);
            self.carry.insert(asset.to_string(), p.prev_carry);
        } else {
            // 一部だけ約定した・刻みに切り捨てた分は、次にこの銘柄を買うときに上乗せする
            let left = (p.amount - spent_jpy).max(Decimal::ZERO);
            self.carry.insert(asset.to_string(), left);
        }
    }

    fn decide(
        &mut self,
        market: &MarketView,
        _holding: &HoldingView,
        _costs: &CostView,
    ) -> Decision {
        let now = market.now();
        let cur = self.p.period.index(now);
        // 結果の知らせがなかった前回の購入は、約定したものとして扱う
        self.pending.clear();
        // 次の判断時刻が次の期間に入るなら、いまが期間の最後の判断時刻（期限）
        let deadline = self
            .p
            .period
            .index(now.plus_ms(self.interval.duration_ms()))
            != cur;
        let mut buys = Vec::new();
        let mut reasons = Vec::new();
        let mut scores = Map::new();
        for (asset, weight) in self.p.targets.clone() {
            let (rise, mean) = self.signals(market, &asset);
            scores.insert(
                asset.clone(),
                json!({
                    "rise": rise.map(|r| fmt_dec(r.round_dp(8))),
                    "mean": mean.map(|(m, _)| fmt_dec(m.round_dp(8))),
                    "last": mean.map(|(_, l)| fmt_dec(l)),
                }),
            );
            let paid = self.paid_through[&asset];
            if paid >= cur {
                reasons.push(format!("{asset} はこの期間の分を購入済み"));
                continue;
            }
            if !market.universe().contains(&asset) {
                reasons.push(format!(
                    "{asset} が購入対象にないため見送る（予算は JPY のまま）"
                ));
                continue;
            }
            let share = self.p.budget_jpy * weight;
            // 期限を過ぎた期間の分（足の欠けなどで期限の判断時刻がなかった）は、いますぐ買う
            let overdue = (cur - 1 - paid).max(0);
            let (buy_now, why) = if deadline {
                (true, "期間の最後の判断時刻のため買う".to_string())
            } else if let (Some(limit), Some(r)) = (self.p.delay_rise, rise)
                && r >= limit
            {
                (
                    false,
                    format!(
                        "直近 {} 本で {} 上がり、条件の {} 以上のため見送る",
                        self.p.lookback,
                        pct(r),
                        pct(limit)
                    ),
                )
            } else if let (true, Some((m, last))) = (self.p.buy_below_mean, mean)
                && last < m
            {
                (
                    true,
                    format!(
                        "終値 {last} が直近 {} 本の平均 {} を下回ったため前倒しで買う",
                        self.p.lookback,
                        m.round_dp(2)
                    ),
                )
            } else {
                (false, "期限まで待つ".to_string())
            };
            let periods = overdue + i64::from(buy_now);
            if periods == 0 {
                reasons.push(format!("{asset}: {why}"));
                continue;
            }
            let prev_carry = self.carry.get(&asset).copied().unwrap_or_default();
            let amount = share * Decimal::from(periods) + prev_carry;
            let mut why = why;
            if overdue > 0 {
                why = format!("期限を過ぎた {overdue} 期間分を買う。この期間は: {why}");
            }
            if prev_carry > Decimal::ZERO {
                why = format!(
                    "{why}。前の購入で使い切れなかった {} 円を上乗せ",
                    prev_carry.round_dp(0)
                );
            }
            reasons.push(format!("{asset}: {why}（{} 円）", amount.round_dp(0)));
            self.pending.insert(
                asset.clone(),
                Pending {
                    prev_paid: paid,
                    amount,
                    prev_carry,
                },
            );
            self.carry.insert(asset.clone(), Decimal::ZERO);
            self.paid_through
                .insert(asset.clone(), if buy_now { cur } else { cur - 1 });
            buys.push((asset, amount));
        }
        Decision {
            target: Target::Accumulate { buys },
            scores: Value::Object(scores),
            reason: reasons.join("。"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Candle, dec};

    /// 再開（#17）: 保存した状態を新しく作った戦略に戻すと、期間の起点・購入済みの期間・持ち越しが一致する。
    #[test]
    fn state_round_trips_into_a_new_instance() {
        let p = AccumulateParams {
            period: Period::Days {
                days: 3,
                anchor_day: 0,
            },
            budget_jpy: dec("9000"),
            targets: vec![("BTC".into(), dec("0.5")), ("ETH".into(), dec("0.5"))],
            lookback: 2,
            delay_rise: None,
            buy_below_mean: false,
        };
        let from = Timestamp::parse("2024-01-01").unwrap();
        let mut a = Accumulate::new(p.clone(), Interval::Day1, from).unwrap();
        a.set_deposit_origin(Timestamp::parse("2024-02-10").unwrap());
        a.paid_through.insert("BTC".into(), a.first_period + 2);
        a.carry.insert("ETH".into(), dec("12.5"));
        a.pending.insert(
            "ETH".into(),
            Pending {
                prev_paid: a.first_period,
                amount: dec("4500"),
                prev_carry: dec("1"),
            },
        );
        let state = a.state();
        let mut b = Accumulate::new(p, Interval::Day1, from).unwrap();
        assert_ne!(b.params(), a.params(), "起点の違う新しい戦略");
        b.restore_state(&state).unwrap();
        assert_eq!(b.params(), a.params());
        assert_eq!(b.state(), state);
        assert_eq!(b.deposit_plan(), a.deposit_plan());
        // 期間の種類が違う状態は戻せない
        let mut w = Accumulate::new(
            AccumulateParams {
                period: Period::Weekly,
                ..a.p.clone()
            },
            Interval::Day1,
            from,
        )
        .unwrap();
        assert!(w.restore_state(&state).is_err());
    }

    #[test]
    fn weekly_periods_start_on_jst_monday() {
        let p = Period::Weekly;
        // 2024-01-01 は月曜。JST の 0 時（UTC の前日 15 時）で区切る
        let mon = Timestamp::parse("2024-01-01").unwrap();
        let sun_end = mon.plus_ms(-1);
        assert_eq!(p.index(mon), p.index(sun_end) + 1);
        assert_eq!(p.index(mon.plus_ms(6 * DAY_MS)), p.index(mon));
        assert_eq!(p.index(mon.plus_ms(7 * DAY_MS)), p.index(mon) + 1);
    }

    #[test]
    fn day_periods_count_from_the_start() {
        let start = Timestamp::parse("2024-01-03").unwrap();
        let s = Accumulate::new(
            AccumulateParams {
                period: Period::Days {
                    days: 3,
                    anchor_day: 0,
                },
                budget_jpy: dec("1000"),
                targets: vec![("BTC".into(), Decimal::ONE)],
                lookback: 2,
                delay_rise: None,
                buy_below_mean: false,
            },
            Interval::Day1,
            start,
        )
        .unwrap();
        let plan = s.deposit_plan().unwrap();
        assert_eq!(plan.period.index(start), plan.first_period);
        assert_eq!(
            plan.period.index(start.plus_ms(2 * DAY_MS)),
            plan.first_period
        );
        assert_eq!(
            plan.period.index(start.plus_ms(3 * DAY_MS)),
            plan.first_period + 1
        );
        assert_eq!(plan.periods_until(start.plus_ms(8 * DAY_MS)), 3);
    }

    #[test]
    fn params_are_validated() {
        let ok = AccumulateParams {
            period: Period::Weekly,
            budget_jpy: dec("10000"),
            targets: vec![("BTC".into(), dec("0.7")), ("ETH".into(), dec("0.3"))],
            lookback: 7,
            delay_rise: Some(dec("0.1")),
            buy_below_mean: true,
        };
        assert!(ok.validate().is_ok());
        for bad in [
            AccumulateParams {
                budget_jpy: dec("0"),
                ..ok.clone()
            },
            AccumulateParams {
                targets: vec![("BTC".into(), dec("0.5"))],
                ..ok.clone()
            },
            AccumulateParams {
                targets: vec![("BTC".into(), dec("0.5")), ("BTC".into(), dec("0.5"))],
                ..ok.clone()
            },
            AccumulateParams {
                lookback: 0,
                ..ok.clone()
            },
            AccumulateParams {
                delay_rise: Some(dec("0")),
                ..ok.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    fn bars(closes: &[&str], last_close: Timestamp) -> Vec<Candle> {
        let n = closes.len() as i64;
        closes
            .iter()
            .enumerate()
            .map(|(i, c)| Candle {
                open_time: last_close.plus_ms((i as i64 - n) * DAY_MS),
                open: dec(c),
                high: dec(c),
                low: dec(c),
                close: dec(c),
                volume: dec("1"),
            })
            .collect()
    }

    fn decide_at(s: &mut Accumulate, t: Timestamp, closes: &[&str]) -> Vec<(Asset, Decimal)> {
        let universe = vec!["BTC".to_string()];
        let c = bars(closes, t);
        let candles = [("BTC", c.as_slice())].into_iter().collect();
        let view = MarketView::new(t, &universe, candles);
        let holding = HoldingView {
            asset: None,
            locked_until: None,
        };
        let costs = CostView {
            fees: HashMap::new(),
            spread_rates: HashMap::new(),
            yields: HashMap::new(),
        };
        match s.decide(&view, &holding, &costs).target {
            Target::Accumulate { buys } => buys,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn delays_after_a_surge_buys_below_mean_and_always_by_the_deadline() {
        let mon = Timestamp::parse("2024-01-01").unwrap();
        let mut s = Accumulate::new(
            AccumulateParams {
                period: Period::Weekly,
                budget_jpy: dec("7000"),
                targets: vec![("BTC".into(), Decimal::ONE)],
                lookback: 3,
                delay_rise: Some(dec("0.1")),
                buy_below_mean: true,
            },
            Interval::Day1,
            mon,
        )
        .unwrap();
        // 月曜: 直近 3 本で 20% 上昇 → 見送り
        assert!(decide_at(&mut s, mon, &["100", "105", "110", "120"]).is_empty());
        // 火曜: 上昇は条件未満、平均（約 116.7）を上回る → 待つ
        assert!(decide_at(&mut s, mon.plus_ms(DAY_MS), &["105", "110", "120", "120"]).is_empty());
        // 水曜: 平均を下回った → 前倒しで買う
        let b = decide_at(
            &mut s,
            mon.plus_ms(2 * DAY_MS),
            &["110", "120", "120", "100"],
        );
        assert_eq!(b, vec![("BTC".to_string(), dec("7000"))]);
        // 同じ期間ではもう買わない
        assert!(
            decide_at(
                &mut s,
                mon.plus_ms(3 * DAY_MS),
                &["120", "120", "100", "90"]
            )
            .is_empty()
        );
        // 次の週: 条件に当たらなければ、日曜（期間の最後の判断時刻）に必ず買う
        let next = mon.plus_ms(7 * DAY_MS);
        for d in 0..6 {
            let t = next.plus_ms(d * DAY_MS);
            assert!(
                decide_at(&mut s, t, &["100", "100", "100", "100"]).is_empty(),
                "{d}"
            );
        }
        let b = decide_at(
            &mut s,
            next.plus_ms(6 * DAY_MS),
            &["100", "100", "100", "100"],
        );
        assert_eq!(b, vec![("BTC".to_string(), dec("7000"))]);
    }

    #[test]
    fn unfilled_buys_stay_due_and_origin_resets_progress() {
        let mon = Timestamp::parse("2024-01-01").unwrap();
        let mut s = Accumulate::new(
            AccumulateParams {
                period: Period::Weekly,
                budget_jpy: dec("1000"),
                targets: vec![("BTC".into(), Decimal::ONE)],
                lookback: 3,
                delay_rise: None,
                buy_below_mean: true,
            },
            Interval::Day1,
            mon,
        )
        .unwrap();
        let low = ["100", "100", "100", "90"];
        assert_eq!(
            decide_at(&mut s, mon, &low),
            vec![("BTC".to_string(), dec("1000"))]
        );
        // 約定しなかった: 次の判断でもまだこの期間の分を買う
        s.on_buy_result("BTC", Decimal::ZERO);
        assert_eq!(
            decide_at(&mut s, mon.plus_ms(DAY_MS), &low),
            vec![("BTC".to_string(), dec("1000"))]
        );
        // 約定した: 同じ期間ではもう買わない
        s.on_buy_result("BTC", dec("1000"));
        assert!(decide_at(&mut s, mon.plus_ms(2 * DAY_MS), &low).is_empty());
        // 一部だけ約定した: 残り（400 円）は次の期間の購入に上乗せする
        let next = mon.plus_ms(7 * DAY_MS);
        assert_eq!(
            decide_at(&mut s, next, &low),
            vec![("BTC".to_string(), dec("1000"))]
        );
        s.on_buy_result("BTC", dec("600"));
        assert!(decide_at(&mut s, next.plus_ms(DAY_MS), &low).is_empty());
        assert_eq!(
            decide_at(&mut s, next.plus_ms(7 * DAY_MS), &low),
            vec![("BTC".to_string(), dec("1400"))]
        );
        s.on_buy_result("BTC", dec("1400"));
        // 入金の起点を決め直すと、購入の進み具合も初めからになる（再利用しても前の実行を持ち越さない）
        s.set_deposit_origin(mon);
        assert_eq!(
            decide_at(&mut s, mon.plus_ms(3 * DAY_MS), &low),
            vec![("BTC".to_string(), dec("1000"))]
        );
        // 起点を後ろにずらせば、それより前の期間の分は買わない
        let later = mon.plus_ms(14 * DAY_MS);
        s.set_deposit_origin(later);
        assert_eq!(
            decide_at(&mut s, later, &low),
            vec![("BTC".to_string(), dec("1000"))]
        );
    }

    #[test]
    fn overdue_periods_are_bought_at_the_next_decision() {
        let mon = Timestamp::parse("2024-01-01").unwrap();
        let mut s = Accumulate::new(
            AccumulateParams {
                period: Period::Weekly,
                budget_jpy: dec("1000"),
                targets: vec![("BTC".into(), Decimal::ONE)],
                lookback: 3,
                delay_rise: None,
                buy_below_mean: false,
            },
            Interval::Day1,
            mon,
        )
        .unwrap();
        assert!(decide_at(&mut s, mon, &["100", "100", "100", "100"]).is_empty());
        // 足が欠けて 2 週間後の水曜まで判断時刻がなかった: 過ぎた 2 期間分をすぐ買う（この週の分は待つ）
        let b = decide_at(
            &mut s,
            mon.plus_ms(16 * DAY_MS),
            &["100", "100", "100", "100"],
        );
        assert_eq!(b, vec![("BTC".to_string(), dec("2000"))]);
    }
}
