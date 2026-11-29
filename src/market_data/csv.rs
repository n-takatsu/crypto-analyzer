//! CSV からのローソク足の取り込み（オフライン検証用）。
//!
//! 見出し行に `open_time,open,high,low,close,volume` を持つこと。`open_time` は UNIX ミリ秒、
//! RFC 3339、または `YYYY-MM-DD`（JST の 0 時）。

use std::io::Read;

use serde::Deserialize;

use crate::Result;
use crate::domain::{Candle, Timestamp, parse_dec};

#[derive(Deserialize)]
struct Row {
    open_time: String,
    open: String,
    high: String,
    low: String,
    close: String,
    volume: String,
}

pub fn read_candles<R: Read>(reader: R) -> Result<Vec<Candle>> {
    let mut rdr = ::csv::ReaderBuilder::new()
        .trim(::csv::Trim::All)
        .from_reader(reader);
    let mut out = Vec::new();
    for row in rdr.deserialize::<Row>() {
        let r = row?;
        let open_time = match r.open_time.parse::<i64>() {
            Ok(ms) => Timestamp(ms),
            Err(_) => Timestamp::parse(&r.open_time)?,
        };
        out.push(Candle {
            open_time,
            open: parse_dec(&r.open)?,
            high: parse_dec(&r.high)?,
            low: parse_dec(&r.low)?,
            close: parse_dec(&r.close)?,
            volume: parse_dec(&r.volume)?,
        });
    }
    out.sort_by_key(|c| c.open_time);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    #[test]
    fn read_mixed_time_formats() {
        let text = "open_time,open,high,low,close,volume\n2024-01-02,2,3,1,2.5,10\n1704034800000,1,2,0.5,1.5,5\n";
        let c = read_candles(text.as_bytes()).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].open_time, Timestamp::parse("2024-01-01").unwrap());
        assert_eq!(c[1].close, dec("2.5"));
    }
}
