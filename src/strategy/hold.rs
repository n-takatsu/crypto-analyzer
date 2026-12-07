//! 指定した銘柄を保有し続ける戦略（動作確認・比較基準用）。

use serde_json::json;

use super::{CostView, Decision, HoldingView, MarketView, Strategy, Target};
use crate::domain::Asset;

pub struct HoldStrategy {
    asset: Asset,
}

impl HoldStrategy {
    pub fn new(asset: impl Into<Asset>) -> Self {
        HoldStrategy {
            asset: asset.into().to_uppercase(),
        }
    }
}

impl Strategy for HoldStrategy {
    fn name(&self) -> &str {
        "hold"
    }

    fn params(&self) -> serde_json::Value {
        json!({ "asset": self.asset })
    }

    fn decide(
        &mut self,
        market: &MarketView,
        _holding: &HoldingView,
        _costs: &CostView,
    ) -> Decision {
        if market.universe().contains(&self.asset) {
            Decision {
                target: Target::Hold {
                    asset: self.asset.clone(),
                    use_yield: true, // 使うかは実行設定 [yield] で決める
                },
                scores: json!({}),
                reason: format!("{} を保有し続ける", self.asset),
            }
        } else {
            Decision {
                target: Target::Cash,
                scores: json!({}),
                reason: format!("{} が購入対象にないため JPY で待機", self.asset),
            }
        }
    }
}
