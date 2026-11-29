//! ローソク足ベースのバックテスト執行。
//!
//! 約定価格 = 次の足の始値 × (1 ± (半スプレッド率 + 滑り率))。成行は taker とする。
//! 買いは JPY 予算で受け、約定価格が決まった時点で手数料込みで予算に収まる数量を計算する。

use rust_decimal::Decimal;

use super::{ExecContext, Executor};
use crate::Result;
use crate::domain::money::floor_to_step;
use crate::domain::{ExecOutcome, Fill, Liquidity, OrderRequest, OrderSize, Side};

#[derive(Debug, Default)]
pub struct BacktestExecutor;

impl Executor for BacktestExecutor {
    fn submit(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<ExecOutcome> {
        let Some(ref_price) = ctx.ref_price else {
            return Ok(ExecOutcome::Rejected(
                "約定の基準となる次の足がありません".into(),
            ));
        };
        if ref_price <= Decimal::ZERO {
            return Ok(ExecOutcome::Rejected("基準価格が 0 以下です".into()));
        }
        let cost = ctx.price_model.cost_rate();
        let fee_rate = ctx.fee.taker;
        let (price, qty) = match (order.side, order.size) {
            (Side::Buy, OrderSize::QuoteBudget(budget)) => {
                let price = ref_price * (Decimal::ONE + cost);
                let unit = price * (Decimal::ONE + fee_rate);
                if budget <= Decimal::ZERO || unit <= Decimal::ZERO {
                    return Ok(ExecOutcome::Rejected("予算が 0 以下です".into()));
                }
                (price, floor_to_step(budget / unit, ctx.qty_step))
            }
            (Side::Sell, OrderSize::BaseQty(q)) => {
                let price = ref_price * (Decimal::ONE - cost);
                (price, floor_to_step(q, ctx.qty_step))
            }
            (side, size) => {
                return Ok(ExecOutcome::Rejected(format!(
                    "未対応の注文指定です: {} {size:?}",
                    side.as_str()
                )));
            }
        };
        if qty <= Decimal::ZERO {
            return Ok(ExecOutcome::Rejected("数量が 0 です".into()));
        }
        if let Some(min) = ctx.min_order_qty
            && qty < min
        {
            return Ok(ExecOutcome::Rejected(format!(
                "最小注文数量 {min} 未満です（{qty}）"
            )));
        }
        let notional = price * qty;
        Ok(ExecOutcome::Filled(Fill {
            ts: ctx.fill_ts,
            price,
            qty,
            fee_jpy: notional * fee_rate,
            fee_rate,
            fee_schedule_id: ctx.fee.schedule_id,
            liquidity: Liquidity::Taker,
            ref_price: Some(ref_price),
            slippage_jpy: (price - ref_price).abs() * qty,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FeeRate;
    use crate::domain::{Timestamp, dec};
    use crate::execution::PriceModel;

    fn ctx(ref_price: &str) -> ExecContext {
        ExecContext {
            fill_ts: Timestamp(0),
            ref_price: Some(dec(ref_price)),
            fee: FeeRate {
                maker: dec("0"),
                taker: dec("0.001"),
                schedule_id: Some(1),
            },
            price_model: PriceModel {
                half_spread_rate: dec("0.0005"),
                slippage_rate: dec("0.0005"),
            },
            qty_step: Some(dec("0.0001")),
            min_order_qty: Some(dec("0.0001")),
        }
    }

    fn buy(budget: &str) -> OrderRequest {
        OrderRequest {
            asset: "BTC".into(),
            pair: "btc_jpy".into(),
            side: Side::Buy,
            size: OrderSize::QuoteBudget(dec(budget)),
        }
    }

    #[test]
    fn buy_stays_within_budget_even_if_price_rises() {
        // 判断時の終値が 1,000 万円でも、次の始値が 1,100 万円なら数量は自動的に減る。
        let mut ex = BacktestExecutor;
        let ExecOutcome::Filled(f) = ex.submit(&buy("50000"), &ctx("11000000")).unwrap() else {
            panic!("should fill");
        };
        let spent = f.price * f.qty + f.fee_jpy;
        assert!(spent <= dec("50000"), "spent {spent}");
        assert_eq!(f.qty, dec("0.0045"));
        assert_eq!(f.price, dec("11011000"));
        assert_eq!(f.slippage_jpy, dec("49.5"));
    }

    #[test]
    fn buy_without_qty_step_never_exceeds_budget() {
        // 刻みが未登録でも、割り算の端数で予算を超えない（回帰テスト）
        let mut ex = BacktestExecutor;
        for p in ["6000000", "6123457", "333333.33", "7"] {
            let mut c = ctx(p);
            c.qty_step = None;
            c.min_order_qty = None;
            let ExecOutcome::Filled(f) = ex.submit(&buy("50000"), &c).unwrap() else {
                panic!("should fill");
            };
            assert!(f.price * f.qty + f.fee_jpy <= dec("50000"), "price {p}");
        }
    }

    #[test]
    fn rejects_below_min_and_without_next_candle() {
        let mut ex = BacktestExecutor;
        assert!(matches!(
            ex.submit(&buy("500"), &ctx("10000000")).unwrap(),
            ExecOutcome::Rejected(_)
        ));
        let mut c = ctx("10000000");
        c.ref_price = None;
        assert!(matches!(
            ex.submit(&buy("50000"), &c).unwrap(),
            ExecOutcome::Rejected(_)
        ));
    }

    #[test]
    fn sell_floors_to_step() {
        let mut ex = BacktestExecutor;
        let order = OrderRequest {
            asset: "BTC".into(),
            pair: "btc_jpy".into(),
            side: Side::Sell,
            size: OrderSize::BaseQty(dec("0.00456789")),
        };
        let ExecOutcome::Filled(f) = ex.submit(&order, &ctx("10000000")).unwrap() else {
            panic!("should fill");
        };
        assert_eq!(f.qty, dec("0.0045"));
        assert_eq!(f.price, dec("9990000"));
    }
}
