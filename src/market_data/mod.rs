//! 市場データの取得・取り込み。

pub mod bitbank;
pub mod book;
pub mod csv;
pub mod gmo;

use crate::Result;
use crate::domain::{Candle, Interval, TimeRange};

/// 売買ペアが登録されているか確かめる（ローソク足の外部キーの前に、分かりやすい案内で止める）。
pub fn ensure_instrument(conn: &rusqlite::Connection, exchange: &str, pair: &str) -> Result<()> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM instruments WHERE exchange = ?1 AND pair = ?2",
        [exchange, pair],
        |r| r.get(0),
    )?;
    if n == 0 {
        return Err(crate::Error::NotFound(format!(
            "{exchange} の {pair} が登録されていません。先に `catalog sync` か `catalog import` で売買ペアを登録してください"
        )));
    }
    Ok(())
}

/// 公開 API からローソク足を取得して保存する（`fetch`・操作画面で同じ処理）。保存した本数を返す。
pub fn fetch_and_store(
    conn: &rusqlite::Connection,
    src: &dyn CandleSource,
    pair: &str,
    interval: Interval,
    range: TimeRange,
    now: crate::domain::Timestamp,
) -> Result<usize> {
    let exchange = src.exchange().to_string();
    ensure_instrument(conn, &exchange, pair)?;
    let candles = src.fetch(pair, interval, range)?;
    crate::storage::candles::upsert_candles(
        conn,
        &exchange,
        pair,
        interval,
        &candles,
        &format!("{exchange}_public"),
        now,
    )
}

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

/// 取引所の識別子から、公開 API の板情報の取得元を作る。
pub fn public_book_source(exchange: &str) -> Result<Box<dyn book::BookSource>> {
    match exchange {
        "bitbank" => Ok(Box::new(bitbank::BitbankPublic::new()?)),
        gmo::EXCHANGE_ID => Ok(Box::new(gmo::GmoCoinPublic::new()?)),
        other => Err(crate::Error::Unsupported(format!(
            "取引所 {other} の板情報の取得（対応: bitbank, {}）",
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
