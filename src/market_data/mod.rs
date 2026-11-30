//! 市場データの取得・取り込み。

pub mod bitbank;
pub mod csv;
pub mod gmo;

use crate::Result;
use crate::domain::{Candle, Interval, TimeRange};

/// 取引所の識別子から、公開 API のローソク足の取得元を作る。
pub fn public_source(exchange: &str) -> Result<Box<dyn CandleSource>> {
    match exchange {
        "bitbank" => Ok(Box::new(bitbank::BitbankPublic::new()?)),
        gmo::EXCHANGE_ID => Ok(Box::new(gmo::GmoCoinPublic::new()?)),
        other => Err(crate::Error::Unsupported(format!(
            "取引所 {other} のローソク足取得（対応: bitbank, {}）",
            gmo::EXCHANGE_ID
        ))),
    }
}

/// ローソク足の取得元。他の取引所はこの trait の実装を追加する。
pub trait CandleSource {
    fn exchange(&self) -> &str;
    /// 開始時刻が `range` に入るローソク足を古い順に返す。
    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>>;
}
