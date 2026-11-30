//! 板を使ったデモ執行（docs/architecture.md §5.4、§5.5）。
//!
//! 公開 API の板を取得し、成行注文を反対側の最良気配から順に消化して約定させる。成行は taker とする。
//! - 買い: JPY 予算（約定代金 ＋ 手数料）に収まる範囲で消化し、数量の刻みに切り捨てる。
//! - 売り: 数量を刻みに切り捨て、買い気配から順に消化する。
//! - 板の厚みが足りない分は約定させない（約定した分だけを記録する）。
//! - 約定価格は消化した段の加重平均。`ref_price` は最良気配、`slippage_jpy` は最良気配との差 × 数量。
//! - 約定の根拠にした板の上位 `snapshot_levels` 段を `take_book_snapshot` で engine に渡す。
//! - engine は判断時刻ごとに、書き込みトランザクションの前に `prefetch_books` で板を取得させる。
//!   その後の `submit`・`preview` は取得済みの板だけを使い、通信しない（取得できなかったペアの注文は約定させない）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use rust_decimal::Decimal;

use super::{ExecContext, Executor};
use crate::Result;
use crate::domain::money::floor_to_step;
use crate::domain::{ExecOutcome, Fill, Liquidity, OrderRequest, OrderSize, Side};
use crate::market_data::book::{BookSource, OrderBook, walk_budget, walk_qty};

pub struct PaperExecutor {
    books: Box<dyn BookSource>,
    pub snapshot_levels: usize,
    last: Option<OrderBook>,
    /// `preview` で取得した板。直後の同じペアの `submit` で使う（`prefetch_books` を使わない場合）。
    cached: Option<OrderBook>,
    /// `prefetch_books` で取得した板（ペアごと。取得に失敗したペアはその理由）。
    prefetched: Option<HashMap<String, std::result::Result<OrderBook, String>>>,
}

impl PaperExecutor {
    pub fn new(books: Box<dyn BookSource>) -> Self {
        PaperExecutor {
            books,
            snapshot_levels: 50,
            last: None,
            cached: None,
            prefetched: None,
        }
    }

    /// 取得済みの板。`prefetch_books` を使っていなければ `None`（その都度取得する）。
    /// 取得できなかったペアは、注文を約定させない理由を返す。
    fn prefetched_book(&self, pair: &str) -> Option<std::result::Result<OrderBook, String>> {
        let books = self.prefetched.as_ref()?;
        Some(match books.get(pair) {
            Some(Ok(b)) => Ok(b.clone()),
            Some(Err(e)) => Err(format!("{pair} の板を取得できませんでした（{e}）")),
            None => Err(format!("{pair} の板をこの判断時刻に取得していません")),
        })
    }
}

/// 板で約定させる（ネットワークを使わないテストのため分離）。
pub fn fill_on_book(book: &OrderBook, order: &OrderRequest, ctx: &ExecContext) -> ExecOutcome {
    let fee_rate = ctx.fee.taker;
    let (levels, best, qty) = match (order.side, order.size) {
        (Side::Buy, OrderSize::QuoteBudget(budget)) => {
            if budget <= Decimal::ZERO {
                return ExecOutcome::Rejected("予算が 0 以下です".into());
            }
            let w = walk_budget(&book.asks, budget, fee_rate);
            (
                &book.asks,
                book.best_ask(),
                floor_to_step(w.qty, ctx.qty_step),
            )
        }
        (Side::Sell, OrderSize::BaseQty(q)) => {
            let w = walk_qty(&book.bids, floor_to_step(q, ctx.qty_step));
            (
                &book.bids,
                book.best_bid(),
                floor_to_step(w.qty, ctx.qty_step),
            )
        }
        (side, size) => {
            return ExecOutcome::Rejected(format!(
                "未対応の注文指定です: {} {size:?}",
                side.as_str()
            ));
        }
    };
    let Some(best) = best else {
        return ExecOutcome::Rejected("板に反対側の気配がありません".into());
    };
    if qty <= Decimal::ZERO {
        return ExecOutcome::Rejected("板で約定できる数量が 0 です".into());
    }
    if let Some(min) = ctx.min_order_qty
        && qty < min
    {
        return ExecOutcome::Rejected(format!("最小注文数量 {min} 未満です（{qty}）"));
    }
    // 刻みに切り捨てた数量で、改めて最良気配から消化して代金を求める（予算を超えない）
    let w = walk_qty(levels, qty);
    // 平均価格は 0 方向に丸める（価格 × 数量が実際の代金を超えず、予算からはみ出さない）
    let Some(price) = w
        .avg_price()
        .map(|p| p.round_dp_with_strategy(12, rust_decimal::RoundingStrategy::ToZero))
    else {
        return ExecOutcome::Rejected("板で約定できる数量が 0 です".into());
    };
    ExecOutcome::Filled(Fill {
        ts: book.ts,
        price,
        qty: w.qty,
        fee_jpy: w.notional * fee_rate,
        fee_rate,
        fee_schedule_id: ctx.fee.schedule_id,
        liquidity: Liquidity::Taker,
        ref_price: Some(best),
        slippage_jpy: (w.notional - best * w.qty).abs(),
    })
}

impl Executor for PaperExecutor {
    fn submit(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<ExecOutcome> {
        // 取得に失敗したときに前の注文の板を返さないよう、先に空にする
        self.last = None;
        let book = match self.prefetched_book(&order.pair) {
            Some(Ok(b)) => b,
            Some(Err(reason)) => return Ok(ExecOutcome::Rejected(reason)),
            None => match self.cached.take() {
                Some(b) if b.pair == order.pair => b,
                _ => self.books.order_book(&order.pair)?,
            },
        };
        let outcome = fill_on_book(&book, order, ctx);
        self.last = Some(book.top(self.snapshot_levels));
        Ok(outcome)
    }

    fn preview(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<ExecOutcome> {
        // 取得済みの板があれば、それで見積もる（直後の submit も同じ板を使う）
        match self.prefetched_book(&order.pair) {
            Some(Ok(b)) => return Ok(fill_on_book(&b, order, ctx)),
            Some(Err(reason)) => return Ok(ExecOutcome::Rejected(reason)),
            None => {}
        }
        self.cached = None;
        let book = self.books.order_book(&order.pair)?;
        let outcome = fill_on_book(&book, order, ctx);
        self.cached = Some(book);
        Ok(outcome)
    }

    fn prefetch_books(&mut self, pairs: &[String], stop: &AtomicBool) -> bool {
        self.cached = None;
        self.prefetched = None;
        let mut books = HashMap::new();
        for pair in pairs {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            let book = self.books.order_book(pair).map_err(|e| {
                tracing::warn!(
                    "{pair} の板の取得に失敗しました（{e}）。この判断時刻では約定させません"
                );
                e.to_string()
            });
            books.insert(pair.clone(), book);
        }
        self.prefetched = Some(books);
        true
    }

    fn take_book_snapshot(&mut self) -> Option<OrderBook> {
        self.last.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FeeRate;
    use crate::domain::{Timestamp, dec};
    use crate::execution::PriceModel;
    use crate::market_data::book::BookLevel;

    fn lv(p: &str, q: &str) -> BookLevel {
        BookLevel {
            price: dec(p),
            qty: dec(q),
        }
    }

    fn book() -> OrderBook {
        OrderBook::new(
            "ex",
            "btc_jpy",
            Timestamp(5),
            vec![
                lv("10000000", "0.001"),
                lv("10010000", "0.002"),
                lv("10100000", "0.01"),
            ],
            vec![lv("9990000", "0.001"), lv("9980000", "0.002")],
        )
        .unwrap()
    }

    fn ctx() -> ExecContext {
        ExecContext {
            fill_ts: Timestamp(0),
            ref_price: None,
            fee: FeeRate {
                maker: dec("0"),
                taker: dec("0.001"),
                schedule_id: Some(7),
            },
            price_model: PriceModel {
                half_spread_rate: dec("0"),
                slippage_rate: dec("0"),
            },
            qty_step: Some(dec("0.0001")),
            min_order_qty: Some(dec("0.0001")),
        }
    }

    fn order(side: Side, size: OrderSize) -> OrderRequest {
        OrderRequest {
            asset: "BTC".into(),
            pair: "btc_jpy".into(),
            side,
            size,
        }
    }

    #[test]
    fn buy_walks_the_asks_within_budget() {
        // 予算 40,000 円: 0.001 BTC を 1,000 万円、0.002 BTC を 1,001 万円、残りを 1,010 万円で買う
        let o = order(Side::Buy, OrderSize::QuoteBudget(dec("40000")));
        let ExecOutcome::Filled(f) = fill_on_book(&book(), &o, &ctx()) else {
            panic!("should fill");
        };
        assert_eq!(f.qty, dec("0.0039"));
        let notional = dec("10000") + dec("20020") + dec("0.0009") * dec("10100000");
        assert_eq!((f.price * f.qty).round_dp(6), notional);
        assert!(f.price * f.qty <= notional);
        assert_eq!(f.fee_jpy, notional * dec("0.001"));
        assert!(f.price * f.qty + f.fee_jpy <= dec("40000"));
        assert_eq!(f.ref_price, Some(dec("10000000")));
        // 最良気配で買えた場合との差: 39,110 − 39,000
        assert_eq!(f.slippage_jpy, dec("110"));
        assert_eq!((f.ts, f.fee_schedule_id), (Timestamp(5), Some(7)));
    }

    #[test]
    fn sell_fills_only_what_the_bids_can_absorb() {
        let o = order(Side::Sell, OrderSize::BaseQty(dec("0.01")));
        let ExecOutcome::Filled(f) = fill_on_book(&book(), &o, &ctx()) else {
            panic!("should fill");
        };
        assert_eq!(f.qty, dec("0.003"));
        assert_eq!((f.price * f.qty).round_dp(6), dec("9990") + dec("19960"));
        let o = order(Side::Sell, OrderSize::BaseQty(dec("0.00005")));
        assert!(matches!(
            fill_on_book(&book(), &o, &ctx()),
            ExecOutcome::Rejected(_)
        ));
    }

    #[test]
    fn rejects_small_budget_and_empty_side() {
        let o = order(Side::Buy, OrderSize::QuoteBudget(dec("500")));
        assert!(matches!(
            fill_on_book(&book(), &o, &ctx()),
            ExecOutcome::Rejected(_)
        ));
        let empty =
            OrderBook::new("ex", "btc_jpy", Timestamp(0), vec![], vec![lv("1", "1")]).unwrap();
        let o = order(Side::Buy, OrderSize::QuoteBudget(dec("40000")));
        assert!(matches!(
            fill_on_book(&empty, &o, &ctx()),
            ExecOutcome::Rejected(_)
        ));
    }

    /// 呼ばれた回数を数え、`fail` が立っていれば失敗する板の取得元。
    struct Counting {
        calls: std::rc::Rc<std::cell::Cell<usize>>,
        fail: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl BookSource for Counting {
        fn exchange(&self) -> &str {
            "ex"
        }
        fn order_book(&self, _pair: &str) -> Result<OrderBook> {
            self.calls.set(self.calls.get() + 1);
            if self.fail.get() {
                return Err(crate::Error::Fetch("テスト".into()));
            }
            Ok(book())
        }
    }

    #[test]
    fn preview_reuses_the_book_and_failed_fetch_leaves_no_snapshot() {
        use std::cell::Cell;
        use std::rc::Rc;
        let (calls, fail) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(false)));
        let mut ex = PaperExecutor::new(Box::new(Counting {
            calls: calls.clone(),
            fail: fail.clone(),
        }));
        let o = order(Side::Buy, OrderSize::QuoteBudget(dec("40000")));
        let p = ex.preview(&o, &ctx()).unwrap();
        assert!(ex.take_book_snapshot().is_none());
        let s = ex.submit(&o, &ctx()).unwrap();
        // 見積もりに使った板で約定させる（取得は 1 回）
        assert_eq!(calls.get(), 1);
        assert_eq!(p, s);
        // 板を回収しないまま次の注文の取得に失敗しても、前の注文の板は返さない
        fail.set(true);
        assert!(ex.submit(&o, &ctx()).is_err());
        assert!(ex.take_book_snapshot().is_none());
    }
}
