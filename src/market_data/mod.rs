//! 市場データの取得・取り込み。

pub mod bitbank;
pub mod csv;

use crate::Result;
use crate::domain::{Candle, Interval, TimeRange};

/// ローソク足の取得元。他の取引所はこの trait の実装を追加する。
pub trait CandleSource {
    fn exchange(&self) -> &str;
    /// 開始時刻が `range` に入るローソク足を古い順に返す。
    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>>;
}
