//! 板情報（docs/architecture.md §5.4）。デモ執行（`PaperExecutor`）が約定価格の根拠に使う。

use rust_decimal::Decimal;
use serde_json::json;

use crate::domain::{Timestamp, fmt_dec};
use crate::{Error, Result};

/// 板の 1 段（価格と数量）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BookLevel {
    pub price: Decimal,
    pub qty: Decimal,
}

/// 板のスナップショット。`asks` は価格の昇順、`bids` は価格の降順（どちらも最良気配が先頭）。
#[derive(Debug, Clone, PartialEq)]
pub struct OrderBook {
    pub exchange: String,
    pub pair: String,
    /// 取得した時刻（本ツールの時計）。
    pub ts: Timestamp,
    pub asks: Vec<BookLevel>,
    pub bids: Vec<BookLevel>,
}

impl OrderBook {
    /// 段を整列し、価格・数量が正でない段を捨てる。売りと買いの最良気配が交差していればエラー。
    pub fn new(
        exchange: &str,
        pair: &str,
        ts: Timestamp,
        mut asks: Vec<BookLevel>,
        mut bids: Vec<BookLevel>,
    ) -> Result<Self> {
        let valid = |l: &BookLevel| l.price > Decimal::ZERO && l.qty > Decimal::ZERO;
        asks.retain(valid);
        bids.retain(valid);
        asks.sort_by_key(|l| l.price);
        bids.sort_by_key(|l| std::cmp::Reverse(l.price));
        if let (Some(a), Some(b)) = (asks.first(), bids.first())
            && a.price <= b.price
        {
            return Err(Error::Parse(format!(
                "{exchange} {pair} の板で売りの最良気配 {} が買いの最良気配 {} 以下です",
                a.price, b.price
            )));
        }
        Ok(OrderBook {
            exchange: exchange.to_string(),
            pair: pair.to_string(),
            ts,
            asks,
            bids,
        })
    }

    pub fn best_ask(&self) -> Option<Decimal> {
        self.asks.first().map(|l| l.price)
    }

    pub fn best_bid(&self) -> Option<Decimal> {
        self.bids.first().map(|l| l.price)
    }

    /// 仲値（最良売り気配と最良買い気配の平均）。
    pub fn mid(&self) -> Option<Decimal> {
        Some((self.best_ask()? + self.best_bid()?) / Decimal::TWO)
    }

    /// 上位 `n` 段だけを残した板（`book_snapshots` に保存する分）。
    pub fn top(&self, n: usize) -> OrderBook {
        OrderBook {
            asks: self.asks.iter().take(n).copied().collect(),
            bids: self.bids.iter().take(n).copied().collect(),
            ..self.clone()
        }
    }

    /// `[[価格, 数量], ...]` の JSON（`book_snapshots.asks_json` / `bids_json`）。
    pub fn levels_json(levels: &[BookLevel]) -> serde_json::Value {
        json!(
            levels
                .iter()
                .map(|l| json!([fmt_dec(l.price), fmt_dec(l.qty)]))
                .collect::<Vec<_>>()
        )
    }

    /// `levels_json` の逆。
    pub fn levels_from_json(text: &str) -> Result<Vec<BookLevel>> {
        let raw: Vec<(String, String)> = serde_json::from_str(text)?;
        raw.into_iter()
            .map(|(p, q)| {
                Ok(BookLevel {
                    price: crate::domain::parse_dec(&p)?,
                    qty: crate::domain::parse_dec(&q)?,
                })
            })
            .collect()
    }
}

/// 板情報の取得元（公開 API、API キー不要）。
pub trait BookSource {
    fn exchange(&self) -> &str;
    fn order_book(&self, pair: &str) -> Result<OrderBook>;
}

/// 板の片側を最良気配から順に消化した結果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walk {
    pub qty: Decimal,
    /// 約定代金の合計（手数料を含まない）。
    pub notional: Decimal,
}

impl Walk {
    pub fn avg_price(&self) -> Option<Decimal> {
        (self.qty > Decimal::ZERO).then(|| self.notional / self.qty)
    }
}

/// 数量 `qty` を最良気配から順に消化する。板の厚みが足りなければ、ある分だけ消化する。
pub fn walk_qty(levels: &[BookLevel], qty: Decimal) -> Walk {
    let mut left = qty;
    let mut w = Walk {
        qty: Decimal::ZERO,
        notional: Decimal::ZERO,
    };
    for l in levels {
        if left <= Decimal::ZERO {
            break;
        }
        let take = left.min(l.qty);
        w.qty += take;
        w.notional += take * l.price;
        left -= take;
    }
    w
}

/// 手数料込みの予算 `budget`（約定代金 × (1 + `fee_rate`) の上限）で、最良気配から順に買える数量。
pub fn walk_budget(levels: &[BookLevel], budget: Decimal, fee_rate: Decimal) -> Walk {
    let mut left = budget;
    let mut w = Walk {
        qty: Decimal::ZERO,
        notional: Decimal::ZERO,
    };
    let factor = Decimal::ONE + fee_rate;
    if factor <= Decimal::ZERO {
        return w;
    }
    for l in levels {
        let unit = l.price * factor;
        if left <= Decimal::ZERO || unit <= Decimal::ZERO {
            break;
        }
        let affordable = left / unit;
        let take = affordable.min(l.qty);
        w.qty += take;
        w.notional += take * l.price;
        left -= take * unit;
        if take < l.qty {
            break;
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    fn lv(p: &str, q: &str) -> BookLevel {
        BookLevel {
            price: dec(p),
            qty: dec(q),
        }
    }

    #[test]
    fn book_is_sorted_and_validated() {
        let b = OrderBook::new(
            "ex",
            "btc_jpy",
            Timestamp(0),
            vec![lv("102", "1"), lv("101", "2"), lv("0", "1")],
            vec![lv("99", "1"), lv("100", "3"), lv("98", "0")],
        )
        .unwrap();
        assert_eq!(b.best_ask(), Some(dec("101")));
        assert_eq!(b.best_bid(), Some(dec("100")));
        assert_eq!(b.mid(), Some(dec("100.5")));
        assert_eq!(b.asks.len(), 2);
        assert_eq!(b.bids.len(), 2);
        assert_eq!(b.top(1).asks, vec![lv("101", "2")]);
        // 交差した板は受け付けない
        assert!(
            OrderBook::new(
                "ex",
                "p",
                Timestamp(0),
                vec![lv("100", "1")],
                vec![lv("100", "1")]
            )
            .is_err()
        );
        let j = OrderBook::levels_json(&b.asks).to_string();
        assert_eq!(j, r#"[["101","2"],["102","1"]]"#);
        assert_eq!(OrderBook::levels_from_json(&j).unwrap(), b.asks);
    }

    #[test]
    fn walking_qty_and_budget() {
        let asks = vec![lv("100", "1"), lv("110", "1"), lv("120", "1")];
        let w = walk_qty(&asks, dec("1.5"));
        assert_eq!((w.qty, w.notional), (dec("1.5"), dec("155")));
        assert_eq!(w.avg_price(), Some(dec("155") / dec("1.5")));
        // 厚みが足りなければある分だけ
        assert_eq!(walk_qty(&asks, dec("5")).qty, dec("3"));
        // 予算 210 円・手数料 0: 100 円で 1、110 円で 1 → 210 円で 2
        let w = walk_budget(&asks, dec("210"), dec("0"));
        assert_eq!((w.qty, w.notional), (dec("2"), dec("210")));
        // 手数料込みで予算を超えない
        let w = walk_budget(&asks, dec("210"), dec("0.01"));
        assert!(w.notional * dec("1.01") <= dec("210"));
        assert!(w.qty < dec("2"));
    }
}
