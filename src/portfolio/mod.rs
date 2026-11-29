//! 保有状態と、移動平均法による取得単価・実現損益（docs/architecture.md §9.1、§9.2）。

use std::collections::{BTreeMap, HashMap};

use rust_decimal::Decimal;

use crate::domain::Asset;
use crate::{Error, Result};

/// 1 銘柄の保有。取得単価は取引所内（`qty`）と移送済み（`cold_qty`）で共通の移動平均とする。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Position {
    /// 取引所内で売却可能な数量（端数を含む）。
    pub qty: Decimal,
    /// 外部ウォレットへ移送済みの数量（売買しない）。
    pub cold_qty: Decimal,
    /// 移動平均法の 1 単位あたり取得単価（JPY）。
    pub avg_cost: Decimal,
}

impl Position {
    pub fn total_qty(&self) -> Decimal {
        self.qty + self.cold_qty
    }
}

/// `cost_basis_events` に記録する変化。
#[derive(Debug, Clone, PartialEq)]
pub struct CostBasisChange {
    pub asset: Asset,
    pub kind: &'static str,
    pub qty_change: Decimal,
    pub jpy_amount: Decimal,
    pub qty_after: Decimal,
    pub avg_cost_after: Decimal,
    pub realized_pnl_jpy: Decimal,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Portfolio {
    pub jpy: Decimal,
    pub positions: BTreeMap<Asset, Position>,
}

impl Portfolio {
    pub fn new(jpy: Decimal) -> Self {
        Portfolio {
            jpy,
            positions: BTreeMap::new(),
        }
    }

    pub fn qty(&self, asset: &str) -> Decimal {
        self.positions.get(asset).map(|p| p.qty).unwrap_or_default()
    }

    pub fn cold_qty(&self, asset: &str) -> Decimal {
        self.positions
            .get(asset)
            .map(|p| p.cold_qty)
            .unwrap_or_default()
    }

    /// 買い: 平均単価 = (保有数量 × 平均単価 + 約定代金 + 手数料) ÷ (保有数量 + 買い数量)。
    pub fn apply_buy(
        &mut self,
        asset: &str,
        qty: Decimal,
        price: Decimal,
        fee_jpy: Decimal,
    ) -> Result<CostBasisChange> {
        let cost = price * qty + fee_jpy;
        if cost > self.jpy {
            return Err(Error::Invalid(format!(
                "JPY 残高 {} を超える買いです（{cost}）",
                self.jpy
            )));
        }
        self.jpy -= cost;
        let p = self.positions.entry(asset.to_string()).or_default();
        let total = p.total_qty();
        p.avg_cost = (total * p.avg_cost + cost) / (total + qty);
        p.qty += qty;
        Ok(CostBasisChange {
            asset: asset.to_string(),
            kind: "buy",
            qty_change: qty,
            jpy_amount: cost,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: Decimal::ZERO,
        })
    }

    /// 売り: 実現損益 = (約定代金 − 手数料) − 平均単価 × 売り数量。平均単価は変わらない。
    /// `kind` は `sell` または `forced_conversion`。
    pub fn apply_sell(
        &mut self,
        asset: &str,
        qty: Decimal,
        price: Decimal,
        fee_jpy: Decimal,
        kind: &'static str,
    ) -> Result<CostBasisChange> {
        let p = self
            .positions
            .get_mut(asset)
            .ok_or_else(|| Error::Invalid(format!("{asset} を保有していません")))?;
        if qty > p.qty {
            return Err(Error::Invalid(format!(
                "{asset} の保有 {} を超える売りです（{qty}）",
                p.qty
            )));
        }
        let proceeds = price * qty - fee_jpy;
        let realized = proceeds - p.avg_cost * qty;
        p.qty -= qty;
        let change = CostBasisChange {
            asset: asset.to_string(),
            kind,
            qty_change: -qty,
            jpy_amount: proceeds,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: realized,
        };
        if p.total_qty().is_zero() {
            self.positions.remove(asset);
        }
        self.jpy += proceeds;
        Ok(change)
    }

    /// 外部ウォレットへの移送。移送分は処分ではないため取得単価を変えない。
    /// 送金手数料（数量）は減少として記録する（税務上の扱いは要確認）。
    pub fn apply_withdrawal(
        &mut self,
        asset: &str,
        qty: Decimal,
        fee_qty: Decimal,
    ) -> Result<CostBasisChange> {
        let p = self
            .positions
            .get_mut(asset)
            .ok_or_else(|| Error::Invalid(format!("{asset} を保有していません")))?;
        if qty + fee_qty > p.qty {
            return Err(Error::Invalid(format!(
                "{asset} の保有 {} を超える移送です（{qty} + 手数料 {fee_qty}）",
                p.qty
            )));
        }
        p.qty -= qty + fee_qty;
        p.cold_qty += qty;
        Ok(CostBasisChange {
            asset: asset.to_string(),
            kind: "transfer_fee",
            qty_change: -fee_qty,
            jpy_amount: Decimal::ZERO,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: Decimal::ZERO,
        })
    }

    /// 取引所内の評価額（JPY ＋ 売却可能な保有）。
    pub fn hot_value(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        self.jpy
            + self
                .positions
                .iter()
                .map(|(a, p)| p.qty * prices.get(a).copied().unwrap_or_default())
                .sum::<Decimal>()
    }

    /// 移送済みの評価額。
    pub fn cold_value(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        self.positions
            .iter()
            .map(|(a, p)| p.cold_qty * prices.get(a).copied().unwrap_or_default())
            .sum()
    }

    /// 取引所内で最大の 1 銘柄が占める比率（集中度）。
    pub fn max_weight(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        let hot = self.hot_value(prices);
        if hot <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        self.positions
            .iter()
            .map(|(a, p)| p.qty * prices.get(a).copied().unwrap_or_default())
            .max()
            .unwrap_or_default()
            / hot
    }

    /// 売却可能な（端数でない）保有を評価額の大きい順に返す。
    /// `min_qty` は銘柄ごとの最小注文数量（未登録なら 0 を超えれば端数ではない）。
    pub fn sellable(
        &self,
        prices: &HashMap<Asset, Decimal>,
        min_qty: impl Fn(&str) -> Option<Decimal>,
    ) -> Vec<Asset> {
        let mut v: Vec<(Decimal, Asset)> = self
            .positions
            .iter()
            .filter(|(a, p)| p.qty > Decimal::ZERO && min_qty(a).is_none_or(|m| p.qty >= m))
            .map(|(a, p)| {
                (
                    p.qty * prices.get(a).copied().unwrap_or_default(),
                    a.clone(),
                )
            })
            .collect();
        v.sort_by(|x, y| y.0.cmp(&x.0).then_with(|| x.1.cmp(&y.1)));
        v.into_iter().map(|(_, a)| a).collect()
    }

    /// 取引所内の保有（端数を含む）を `{"BTC": "0.01"}` 形式で返す。
    pub fn holdings_json(&self) -> serde_json::Value {
        let m: serde_json::Map<String, serde_json::Value> = self
            .positions
            .iter()
            .filter(|(_, p)| !p.qty.is_zero())
            .map(|(a, p)| {
                (
                    a.clone(),
                    serde_json::Value::String(crate::domain::fmt_dec(p.qty)),
                )
            })
            .collect();
        serde_json::Value::Object(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    #[test]
    fn moving_average_and_realized_pnl() {
        let mut p = Portfolio::new(dec("100000"));
        p.apply_buy("BTC", dec("0.01"), dec("1000000"), dec("10"))
            .unwrap();
        // 平均単価 = (10000 + 10) / 0.01 = 1,001,000
        assert_eq!(p.positions["BTC"].avg_cost, dec("1001000"));
        p.apply_buy("BTC", dec("0.01"), dec("2000000"), dec("20"))
            .unwrap();
        // (0.01 × 1,001,000 + 20,020) / 0.02 = 1,501,500
        assert_eq!(p.positions["BTC"].avg_cost, dec("1501500"));
        let c = p
            .apply_sell("BTC", dec("0.01"), dec("3000000"), dec("30"), "sell")
            .unwrap();
        // (30000 - 30) - 1,501,500 × 0.01 = 14,955
        assert_eq!(c.realized_pnl_jpy, dec("14955"));
        assert_eq!(c.avg_cost_after, dec("1501500"));
        assert_eq!(
            p.jpy,
            dec("100000") - dec("10010") - dec("20020") + dec("29970")
        );
    }

    #[test]
    fn withdrawal_keeps_cost_basis_and_counts_cold() {
        let mut p = Portfolio::new(dec("100000"));
        p.apply_buy("BTC", dec("0.01"), dec("1000000"), dec("0"))
            .unwrap();
        let c = p
            .apply_withdrawal("BTC", dec("0.004"), dec("0.0006"))
            .unwrap();
        assert_eq!(c.kind, "transfer_fee");
        assert_eq!(p.qty("BTC"), dec("0.0054"));
        assert_eq!(p.cold_qty("BTC"), dec("0.004"));
        assert_eq!(p.positions["BTC"].avg_cost, dec("1000000"));
        // 後の買いは移送済み分も含めた移動平均になる: (0.0094 × 1,000,000 + 1,200) / 0.01
        p.apply_buy("BTC", dec("0.0006"), dec("2000000"), dec("0"))
            .unwrap();
        assert_eq!(p.positions["BTC"].avg_cost, dec("1060000"));
        assert!(p.apply_withdrawal("BTC", dec("1"), dec("0")).is_err());
    }

    #[test]
    fn dust_is_not_sellable_but_is_valued() {
        let mut p = Portfolio::new(dec("0"));
        p.positions.insert(
            "BTC".into(),
            Position {
                qty: dec("0.00005"),
                cold_qty: dec("0"),
                avg_cost: dec("1"),
            },
        );
        p.positions.insert(
            "ETH".into(),
            Position {
                qty: dec("1"),
                cold_qty: dec("0"),
                avg_cost: dec("1"),
            },
        );
        let prices: HashMap<Asset, Decimal> = [
            ("BTC".to_string(), dec("10000000")),
            ("ETH".to_string(), dec("400000")),
        ]
        .into();
        let min = |a: &str| {
            if a == "BTC" {
                Some(dec("0.0001"))
            } else {
                Some(dec("0.001"))
            }
        };
        assert_eq!(p.sellable(&prices, min), vec!["ETH".to_string()]);
        assert_eq!(p.hot_value(&prices), dec("400500"));
    }
}
