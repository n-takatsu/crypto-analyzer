//! 執行（docs/architecture.md §5.4、§5.5、§8.2）。

pub mod backtest;
pub mod paper;
pub mod planner;

use rust_decimal::Decimal;

use crate::Result;
use crate::catalog::FeeRate;
use crate::domain::{ExecOutcome, OrderRequest, Timestamp};

/// 約定価格モデル（ローソク足ベース）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PriceModel {
    pub half_spread_rate: Decimal,
    pub slippage_rate: Decimal,
}

impl PriceModel {
    pub fn cost_rate(&self) -> Decimal {
        self.half_spread_rate + self.slippage_rate
    }
}

/// 1 件の注文の執行に必要な情報。条件は engine が catalog から引いて渡す。
#[derive(Debug, Clone)]
pub struct ExecContext {
    /// 約定時刻（バックテストでは次の足の開始時刻）。
    pub fill_ts: Timestamp,
    /// 約定価格の基準（次の足の始値）。取得できなければ約定させない。
    pub ref_price: Option<Decimal>,
    pub fee: FeeRate,
    pub price_model: PriceModel,
    pub qty_step: Option<Decimal>,
    pub min_order_qty: Option<Decimal>,
}

pub trait Executor {
    fn submit(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<ExecOutcome>;

    /// 直前の `submit` で約定価格の根拠にした板（上位の段）。板を使わない執行では `None`。
    /// engine が `book_snapshots` に記録する。
    fn take_book_snapshot(&mut self) -> Option<crate::market_data::book::OrderBook> {
        None
    }
}
