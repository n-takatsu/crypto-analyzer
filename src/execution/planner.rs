//! 目標の保有状態から、売買の手順を組み立てる（docs/architecture.md §5.5）。
//!
//! 買いの金額は直前の売却の約定結果が確定してから決めるため、ここでは手順だけを返す。

use crate::domain::Asset;
use crate::strategy::Target;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanStep {
    /// 売却可能な全量を売る（刻みに切り捨て）。
    SellAll(Asset),
    /// その時点の JPY 残高を予算として買う。
    BuyWithAllJpy(Asset),
}

/// 手順を作る。
///
/// - `sellable`: 端数を除いた、売却可能な保有銘柄（評価額の大きい順）。
/// - `can_buy_more`: 目標銘柄をすでに保有していても、JPY 残高で最小注文数量以上を買えるか。
pub fn plan(target: &Target, sellable: &[Asset], can_buy_more: bool) -> Vec<PlanStep> {
    let mut steps = Vec::new();
    match target {
        Target::Cash => {
            steps.extend(sellable.iter().cloned().map(PlanStep::SellAll));
        }
        Target::Hold { asset, .. } => {
            steps.extend(
                sellable
                    .iter()
                    .filter(|a| *a != asset)
                    .cloned()
                    .map(PlanStep::SellAll),
            );
            let already = sellable.iter().any(|a| a == asset);
            if !already || can_buy_more || !steps.is_empty() {
                steps.push(PlanStep::BuyWithAllJpy(asset.clone()));
            }
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(a: &str) -> Target {
        Target::Hold {
            asset: a.into(),
            use_yield: false,
        }
    }

    #[test]
    fn switch_sells_then_buys() {
        assert_eq!(
            plan(&hold("ETH"), &["BTC".into()], false),
            vec![
                PlanStep::SellAll("BTC".into()),
                PlanStep::BuyWithAllJpy("ETH".into())
            ]
        );
    }

    #[test]
    fn hold_same_does_nothing_unless_cash_left() {
        assert!(plan(&hold("BTC"), &["BTC".into()], false).is_empty());
        assert_eq!(
            plan(&hold("BTC"), &["BTC".into()], true),
            vec![PlanStep::BuyWithAllJpy("BTC".into())]
        );
    }

    #[test]
    fn cash_sells_everything_sellable() {
        assert_eq!(plan(&Target::Cash, &[], false), vec![]);
        assert_eq!(
            plan(&Target::Cash, &["BTC".into(), "ETH".into()], false),
            vec![
                PlanStep::SellAll("BTC".into()),
                PlanStep::SellAll("ETH".into())
            ]
        );
    }
}
