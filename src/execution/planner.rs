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
/// - `target_locked`: 目標銘柄を利回りサービス中で保有しているか（売却可能でなくても保有済みとみなす）。
/// - `can_buy_more`: 目標銘柄をすでに保有していても、JPY 残高で最小注文数量以上を買えるか。
pub fn plan(
    target: &Target,
    sellable: &[Asset],
    target_locked: bool,
    can_buy_more: bool,
) -> Vec<PlanStep> {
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
            let already = target_locked || sellable.iter().any(|a| a == asset);
            if !already || can_buy_more || !steps.is_empty() {
                steps.push(PlanStep::BuyWithAllJpy(asset.clone()));
            }
        }
        // 積立は engine が金額を指定して買う（ここでは売買の手順を作らない）
        Target::Accumulate { .. } => {}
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
            plan(&hold("ETH"), &["BTC".into()], false, false),
            vec![
                PlanStep::SellAll("BTC".into()),
                PlanStep::BuyWithAllJpy("ETH".into())
            ]
        );
    }

    #[test]
    fn hold_same_does_nothing_unless_cash_left() {
        assert!(plan(&hold("BTC"), &["BTC".into()], false, false).is_empty());
        assert_eq!(
            plan(&hold("BTC"), &["BTC".into()], false, true),
            vec![PlanStep::BuyWithAllJpy("BTC".into())]
        );
    }

    #[test]
    fn cash_sells_everything_sellable() {
        assert_eq!(plan(&Target::Cash, &[], false, false), vec![]);
        assert_eq!(
            plan(&Target::Cash, &["BTC".into(), "ETH".into()], false, false),
            vec![
                PlanStep::SellAll("BTC".into()),
                PlanStep::SellAll("ETH".into())
            ]
        );
    }

    #[test]
    fn locked_target_counts_as_held() {
        // 目標銘柄を利回りサービス中で保有していれば、買い直さない
        assert!(plan(&hold("ETH"), &[], true, false).is_empty());
        assert_eq!(
            plan(&hold("ETH"), &[], false, false),
            vec![PlanStep::BuyWithAllJpy("ETH".into())]
        );
    }
}
