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
    /// 約定価格の基準。執行方式で意味が異なる。
    /// - `BacktestExecutor`: 次の足の始値。`None` なら約定させない（次の足がない）。
    /// - デモ（paper）: 最新の確定済みの終値。`PaperExecutor` は板で約定させるので使わない
    ///   （`None` でも約定する）。比較基準の評価や移送の見積もりに使う。
    pub ref_price: Option<Decimal>,
    pub fee: FeeRate,
    pub price_model: PriceModel,
    pub qty_step: Option<Decimal>,
    pub min_order_qty: Option<Decimal>,
}

use std::sync::atomic::AtomicBool;

pub trait Executor {
    fn submit(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<ExecOutcome>;

    /// 約定させずに、いま `submit` したらどう約定するかを見積もる。
    /// 板を使う執行では、見積もりに使った板を直後の同じペアの `submit` でも使う（見積もりと約定を一致させる）。
    /// 既定は `submit` と同じ（`BacktestExecutor` のように副作用のない執行向け）。
    fn preview(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<ExecOutcome> {
        self.submit(order, ctx)
    }

    /// 判断時刻の処理（書き込みトランザクション）を始める前に、売買しうるペアの板を取得しておく。
    /// 板を使う執行は、次にこれが呼ばれるまで、`submit`・`preview` でこの板だけを使う。
    /// 各ペアの取得の前に `stop` を確かめ、中断の合図があれば残りを取得せずに false を返す。
    /// 既定は何もしない（板を使わない執行向け）。
    fn prefetch_books(&mut self, _pairs: &[String], _stop: &AtomicBool) -> bool {
        true
    }

    /// 直前の `submit` で約定価格の根拠にした板（上位の段）。板を使わない執行では `None`。
    /// engine が `book_snapshots` に記録する。
    fn take_book_snapshot(&mut self) -> Option<crate::market_data::book::OrderBook> {
        None
    }
}
