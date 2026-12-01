//! 段階ごとに戦略を切り替える（#23）。例: 開始時から積立 → 予定日から逆張り。
//!
//! - 段階は開始日の順に並べる。各判断時刻では、その時点で有効な段階の戦略だけが判断する。
//! - 切替は予定日の後の最初の判断時刻に engine が行う（`Strategy::next_switch` と `switch_phase`）。
//!   延期の条件（含み損）も engine が判断する。保有と取得価額は engine がそのまま引き継ぐ（切替のために売らない）。
//! - 入金の予定は最初の段階のもの（積立）を使う。切替の後も入金を続けるかは段階ごとに決める（`deposits`）。
//!
//! 切替の時期・移り先の戦略・延期の条件は利用者が決める。本ツールは推奨の時期を持たない。

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::accumulate::DepositPlan;
use super::{CostView, Decision, HoldingView, MarketView, Strategy};
use crate::domain::{Timestamp, fmt_dec};
use crate::{Error, Result};

/// 延期の仕方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostponeMode {
    /// 指定した日時まで延期し、その時点で切り替える。`recheck` なら延期先でもう一度条件を見て、
    /// まだ当たれば同じ長さだけ延期を重ねる。
    Until { until: Timestamp, recheck: bool },
    /// 条件に当たっている間は延期を続け、条件から外れた最初の判断時刻で切り替える。
    Indefinite,
}

/// 切替の延期の条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Postpone {
    /// 予定日の時点で、保有の含み損の比率（含み損 ÷ 取得価額）がこの値以上なら延期する。
    pub max_unrealized_loss: Decimal,
    pub mode: PostponeMode,
}

/// 切替の後の入金の扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepositsAfter {
    /// 最初の段階の入金の予定を続ける。
    Continue,
    /// 入金をやめる（入金の累計は記録したまま）。
    Stop,
}

/// 次の段階への切替の予定。
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchRule {
    /// 何番目の段階へ切り替えるか（0 が最初の段階）。
    pub to_index: usize,
    /// 予定日（この時刻以降の最初の判断時刻で切り替える）。
    pub from: Timestamp,
    pub postpone: Option<Postpone>,
    pub deposits: DepositsAfter,
}

/// 段階。
pub struct Phase {
    /// 開始日（最初の段階は `None`）。
    pub from: Option<Timestamp>,
    pub strategy: Box<dyn Strategy>,
    pub postpone: Option<Postpone>,
    pub deposits: DepositsAfter,
}

pub struct Phased {
    phases: Vec<Phase>,
    current: usize,
}

impl Phased {
    pub fn new(phases: Vec<Phase>) -> Result<Self> {
        if phases.len() < 2 {
            return Err(Error::Invalid(
                "段階は 2 つ以上必要です（[strategy] と [[phases]] を 1 つ以上）".into(),
            ));
        }
        if phases[0].from.is_some() || phases[0].postpone.is_some() {
            return Err(Error::Invalid(
                "最初の段階には開始日・延期の条件を指定できません".into(),
            ));
        }
        let mut prev: Option<Timestamp> = None;
        for (i, p) in phases.iter().enumerate().skip(1) {
            let Some(from) = p.from else {
                return Err(Error::Invalid(format!(
                    "{} 番目の段階に開始日（from）がありません",
                    i + 1
                )));
            };
            if prev.is_some_and(|x| from <= x) {
                return Err(Error::Invalid(
                    "段階の開始日は古い順に、重ならないように並べてください".into(),
                ));
            }
            prev = Some(from);
            // 入金をやめた後に「続ける」段階を置いても、入金の予定は戻らない（やめた時点で捨てる）
            if p.deposits == DepositsAfter::Continue
                && phases[1..i]
                    .iter()
                    .any(|q| q.deposits == DepositsAfter::Stop)
            {
                return Err(Error::Invalid(format!(
                    "{} 番目の段階に deposits = \"continue\" は使えません（前の段階で入金をやめています。続ける場合は前の段階も continue にしてください）",
                    i + 1
                )));
            }
            if p.strategy.deposit_plan().is_some() {
                return Err(Error::Invalid(format!(
                    "{} 番目の段階に積立は使えません（積立は最初の段階だけ）",
                    i + 1
                )));
            }
            if let Some(pp) = &p.postpone {
                if pp.max_unrealized_loss <= Decimal::ZERO || pp.max_unrealized_loss >= Decimal::ONE
                {
                    return Err(Error::Invalid(
                        "延期の条件 max_unrealized_loss は 0 より大きく 1 未満の比率で指定してください"
                            .into(),
                    ));
                }
                if let PostponeMode::Until { until, .. } = pp.mode
                    && until <= from
                {
                    return Err(Error::Invalid(
                        "延期先の日時（until）は段階の開始日より後にしてください".into(),
                    ));
                }
            }
        }
        Ok(Phased { phases, current: 0 })
    }

    fn cur(&mut self) -> &mut dyn Strategy {
        self.phases[self.current].strategy.as_mut()
    }
}

fn postpone_json(p: &Postpone) -> Value {
    match p.mode {
        PostponeMode::Until { until, recheck } => json!({
            "max_unrealized_loss": fmt_dec(p.max_unrealized_loss),
            "mode": "until",
            "until": until.to_jst_string(),
            "recheck": recheck,
        }),
        PostponeMode::Indefinite => json!({
            "max_unrealized_loss": fmt_dec(p.max_unrealized_loss),
            "mode": "indefinite",
        }),
    }
}

impl Strategy for Phased {
    fn name(&self) -> &str {
        "phased"
    }

    fn params(&self) -> Value {
        let phases: Vec<Value> = self
            .phases
            .iter()
            .map(|p| {
                json!({
                    "from": p.from.map(|t| t.to_jst_string()),
                    "strategy": p.strategy.name(),
                    "params": p.strategy.params(),
                    "postpone": p.postpone.as_ref().map(postpone_json),
                    "deposits": match p.deposits {
                        DepositsAfter::Continue => "continue",
                        DepositsAfter::Stop => "stop",
                    },
                })
            })
            .collect();
        json!({ "phases": phases })
    }

    fn warmup_bars(&self) -> usize {
        self.phases
            .iter()
            .map(|p| p.strategy.warmup_bars())
            .max()
            .unwrap_or(1)
    }

    /// 読み込む足の範囲は全段階の最大（切替の後の段階の判断にも足りるように）。
    fn decision_bars(&self) -> usize {
        self.phases[self.current].strategy.decision_bars()
    }

    fn deposit_plan(&self) -> Option<DepositPlan> {
        self.phases[0].strategy.deposit_plan()
    }

    fn set_deposit_origin(&mut self, origin: Timestamp) {
        // 入金の起点を決め直すのは実行の始め。段階も最初からにする
        self.current = 0;
        self.phases[0].strategy.set_deposit_origin(origin);
    }

    fn skip_periods_before(&mut self, period: i64) {
        // 入金の予定（積立）は最初の段階だけが持つ
        self.phases[0].strategy.skip_periods_before(period);
    }

    fn on_buy_result(&mut self, asset: &str, spent_jpy: Decimal) {
        self.cur().on_buy_result(asset, spent_jpy);
    }

    fn state(&self) -> Value {
        json!({
            "current": self.current,
            "phases": self.phases.iter().map(|p| p.strategy.state()).collect::<Vec<_>>(),
        })
    }

    fn restore_state(&mut self, v: &Value) -> Result<()> {
        let current = v["current"]
            .as_u64()
            .map(|c| c as usize)
            .filter(|c| *c < self.phases.len())
            .ok_or_else(|| Error::Invalid("段階の状態（current）を読めません".into()))?;
        let states = v["phases"]
            .as_array()
            .filter(|a| a.len() == self.phases.len())
            .ok_or_else(|| Error::Invalid("段階の数が、保存した状態と合いません".into()))?;
        for (p, s) in self.phases.iter_mut().zip(states) {
            p.strategy.restore_state(s)?;
        }
        self.current = current;
        Ok(())
    }

    fn current_phase(&self) -> Option<(usize, String)> {
        Some((
            self.current,
            self.phases[self.current].strategy.name().to_string(),
        ))
    }

    fn next_switch(&self) -> Option<SwitchRule> {
        let i = self.current + 1;
        let p = self.phases.get(i)?;
        Some(SwitchRule {
            to_index: i,
            from: p.from?,
            postpone: p.postpone,
            deposits: p.deposits,
        })
    }

    fn deposits_may_stop(&self) -> bool {
        self.deposit_plan().is_some()
            && self.phases[1..]
                .iter()
                .any(|p| p.deposits == DepositsAfter::Stop)
    }

    fn switch_phase(&mut self) {
        if self.current + 1 < self.phases.len() {
            self.current += 1;
        }
    }

    fn decide(&mut self, market: &MarketView, holding: &HoldingView, costs: &CostView) -> Decision {
        let (i, name) = (
            self.current,
            self.phases[self.current].strategy.name().to_string(),
        );
        let mut d = self.cur().decide(market, holding, costs);
        d.reason = format!("段階 {}（{name}）: {}", i + 1, d.reason);
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::hold::HoldStrategy;

    fn phase(from: Option<&str>) -> Phase {
        Phase {
            from: from.map(|d| Timestamp::parse(d).unwrap()),
            strategy: Box::new(HoldStrategy::new("BTC")),
            postpone: None,
            deposits: DepositsAfter::Stop,
        }
    }

    #[test]
    fn phases_are_validated_and_switch_in_order() {
        assert!(Phased::new(vec![phase(None)]).is_err());
        assert!(Phased::new(vec![phase(Some("2024-01-01")), phase(Some("2024-02-01"))]).is_err());
        assert!(
            Phased::new(vec![
                phase(None),
                phase(Some("2024-02-01")),
                phase(Some("2024-01-01"))
            ])
            .is_err()
        );
        let mut bad = phase(Some("2024-02-01"));
        bad.postpone = Some(Postpone {
            max_unrealized_loss: Decimal::new(1, 1),
            mode: PostponeMode::Until {
                until: Timestamp::parse("2024-01-15").unwrap(),
                recheck: false,
            },
        });
        assert!(Phased::new(vec![phase(None), bad]).is_err());
        // 入金をやめた後に続ける段階は置けない（続けてからやめるのはよい）
        let with = |d: DepositsAfter, from: &str| Phase {
            deposits: d,
            ..phase(Some(from))
        };
        let e = Phased::new(vec![
            phase(None),
            with(DepositsAfter::Stop, "2024-02-01"),
            with(DepositsAfter::Continue, "2024-03-01"),
        ])
        .err()
        .unwrap();
        assert!(e.to_string().contains("\"continue\" は使えません"), "{e}");
        assert!(
            Phased::new(vec![
                phase(None),
                with(DepositsAfter::Continue, "2024-02-01"),
                with(DepositsAfter::Stop, "2024-03-01"),
            ])
            .is_ok()
        );

        let mut p = Phased::new(vec![
            phase(None),
            phase(Some("2024-02-01")),
            phase(Some("2024-03-01")),
        ])
        .unwrap();
        assert_eq!(p.current_phase().unwrap().0, 0);
        let r = p.next_switch().unwrap();
        assert_eq!(
            (r.to_index, r.from),
            (1, Timestamp::parse("2024-02-01").unwrap())
        );
        p.switch_phase();
        assert_eq!(p.next_switch().unwrap().to_index, 2);
        p.switch_phase();
        assert!(p.next_switch().is_none());
        // 入金の起点を決め直すと段階も最初から
        p.set_deposit_origin(Timestamp(0));
        assert_eq!(p.current_phase().unwrap().0, 0);
    }
}
