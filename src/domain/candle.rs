use rust_decimal::Decimal;

use super::time::{Interval, Timestamp};

/// ローソク足。`open_time` は開始時刻、確定時刻は `open_time + interval`。
#[derive(Debug, Clone, PartialEq)]
pub struct Candle {
    pub open_time: Timestamp,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
}

impl Candle {
    pub fn close_time(&self, interval: Interval) -> Timestamp {
        self.open_time.plus_ms(interval.duration_ms())
    }
}
