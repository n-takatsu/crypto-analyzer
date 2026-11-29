use rust_decimal::Decimal;

use super::Asset;
use super::time::Timestamp;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Buy => "buy",
            Side::Sell => "sell",
        }
    }
}

/// 注文の大きさ。判断時点では約定価格が分からないため、買いは JPY 予算で指定する。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OrderSize {
    /// 買い: この JPY 予算（手数料込み）を超えない範囲で買う。数量は執行側が約定価格から決める。
    QuoteBudget(Decimal),
    /// 売り: この数量を売る（執行側で刻みに切り捨てる）。
    BaseQty(Decimal),
}

/// 成行注文の依頼。
#[derive(Debug, Clone, PartialEq)]
pub struct OrderRequest {
    pub asset: Asset,
    pub pair: String,
    pub side: Side,
    pub size: OrderSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liquidity {
    Maker,
    Taker,
}

impl Liquidity {
    pub fn as_str(self) -> &'static str {
        match self {
            Liquidity::Maker => "maker",
            Liquidity::Taker => "taker",
        }
    }
}

/// 約定。
#[derive(Debug, Clone, PartialEq)]
pub struct Fill {
    pub ts: Timestamp,
    pub price: Decimal,
    pub qty: Decimal,
    pub fee_jpy: Decimal,
    pub fee_rate: Decimal,
    pub fee_schedule_id: Option<i64>,
    pub liquidity: Liquidity,
    /// 滑りの基準価格（次の足の始値、または判断時の最良気配）。
    pub ref_price: Option<Decimal>,
    pub slippage_jpy: Decimal,
}

/// 注文の結果。
#[derive(Debug, Clone, PartialEq)]
pub enum ExecOutcome {
    Filled(Fill),
    Rejected(String),
}
