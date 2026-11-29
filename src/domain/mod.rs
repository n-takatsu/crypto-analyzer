//! 他のどのモジュールにも依存しない基本型。

pub mod candle;
pub mod money;
pub mod order;
pub mod time;

pub use candle::Candle;
pub use money::{dec, fmt_dec, parse_dec};
pub use order::{ExecOutcome, Fill, Liquidity, OrderRequest, OrderSize, Side};
pub use time::{Interval, TimeRange, Timestamp};

/// 取引所の識別子（例: `bitbank`）。
pub type ExchangeId = String;
/// 銘柄（例: `BTC`）。大文字で扱う。
pub type Asset = String;
