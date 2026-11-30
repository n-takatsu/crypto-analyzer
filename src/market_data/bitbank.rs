//! bitbank 公開 API（API キー不要）からのローソク足取得。
//!
//! 想定している仕様（実装時点で公式ドキュメントでの確認が必要。docs/architecture.md §15）:
//! - `GET {base}/{pair}/candlestick/{type}/{YYYY}`（4 時間足以上）または `/{YYYYMMDD}`（1 時間足以下）
//! - 応答 `{"success":1,"data":{"candlestick":[{"type":"1day","ohlcv":[["始値","高値","安値","終値","出来高",開始時刻ms],...]}]}}`
//! - 取得単位（年・日）の区切りは UTC。期間と重なる単位だけを要求し、未来の単位は要求しない。

use std::thread::sleep;
use std::time::Duration;

use chrono::Datelike;
use serde::Deserialize;

use super::CandleSource;
use super::book::{BookLevel, BookSource, OrderBook};
use crate::domain::{Candle, Interval, TimeRange, Timestamp, parse_dec};
use crate::{Error, Result};

pub const DEFAULT_BASE_URL: &str = "https://public.bitbank.cc";

pub struct BitbankPublic {
    base_url: String,
    client: reqwest::blocking::Client,
    /// 連続リクエストの間隔（レート制限への配慮）。
    pub request_interval: Duration,
}

impl BitbankPublic {
    pub fn new() -> Result<Self> {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    pub fn with_base_url(base_url: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("crypto-analyzer")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::Fetch(e.to_string()))?;
        Ok(BitbankPublic {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
            request_interval: Duration::from_millis(500),
        })
    }

    fn get(&self, url: &str) -> Result<String> {
        let resp = self
            .client
            .get(url)
            .send()
            .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
        if !status.is_success() {
            return Err(Error::Fetch(format!("{url}: HTTP {status}")));
        }
        Ok(body)
    }
}

/// 取得単位（UTC の年または日）の文字列を列挙する。
///
/// 半開区間 `[from, to)` と重なる単位だけを返し、`now` より後の単位は含めない
/// （未来の日付を要求するとエラーになるため）。
pub fn period_keys(interval: Interval, range: TimeRange, now: Timestamp) -> Result<Vec<String>> {
    let to_excl = range.to.min(now.plus_ms(1));
    if to_excl <= range.from {
        return Ok(Vec::new());
    }
    let from = range
        .from
        .to_utc()
        .ok_or_else(|| Error::Invalid("開始時刻が範囲外です".into()))?;
    // 終了は含まないので、最後の単位は (to - 1ms) が属する単位
    let last = to_excl
        .plus_ms(-1)
        .to_utc()
        .ok_or_else(|| Error::Invalid("終了時刻が範囲外です".into()))?;
    let mut keys = Vec::new();
    if interval.is_hourly_or_shorter() {
        let mut d = from.date_naive();
        let end = last.date_naive();
        while d <= end {
            keys.push(d.format("%Y%m%d").to_string());
            d = d
                .succ_opt()
                .ok_or_else(|| Error::Invalid("日付が範囲外です".into()))?;
        }
    } else {
        for y in from.year()..=last.year() {
            keys.push(format!("{y:04}"));
        }
    }
    Ok(keys)
}

#[derive(Deserialize)]
struct Envelope {
    success: i64,
    data: serde_json::Value,
}

#[derive(Deserialize)]
struct CandleData {
    candlestick: Vec<CandleBlock>,
}

#[derive(Deserialize)]
struct CandleBlock {
    #[serde(rename = "type")]
    kind: String,
    ohlcv: Vec<(String, String, String, String, String, i64)>,
}

/// 応答 JSON を解釈する（ネットワークを使わないテストのため分離）。
pub fn parse_candlestick(body: &str, interval: Interval) -> Result<Vec<Candle>> {
    let env: Envelope = serde_json::from_str(body)?;
    if env.success != 1 {
        let code = env
            .data
            .get("code")
            .map(|c| c.to_string())
            .unwrap_or_default();
        return Err(Error::Fetch(format!(
            "bitbank がエラーを返しました（code {code}）"
        )));
    }
    let data: CandleData = serde_json::from_value(env.data)?;
    let mut out = Vec::new();
    for block in data.candlestick {
        if block.kind != interval.as_str() {
            return Err(Error::Parse(format!(
                "要求した間隔 {} と応答の間隔 {} が一致しません",
                interval.as_str(),
                block.kind
            )));
        }
        for (o, h, l, c, v, t) in block.ohlcv {
            out.push(Candle {
                open_time: Timestamp(t),
                open: parse_dec(&o)?,
                high: parse_dec(&h)?,
                low: parse_dec(&l)?,
                close: parse_dec(&c)?,
                volume: parse_dec(&v)?,
            });
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct DepthData {
    asks: Vec<(String, String)>,
    bids: Vec<(String, String)>,
}

/// 板の応答 JSON を解釈する（ネットワークを使わないテストのため分離）。
///
/// 応答 `{"success":1,"data":{"asks":[["価格","数量"],...],"bids":[...],"timestamp":..,...}}`
/// （実際の応答で確認。2026-11-30、上位 200 段）。`asks_over` などの集計値は使わない。
pub fn parse_depth(body: &str, pair: &str, ts: Timestamp) -> Result<OrderBook> {
    let env: Envelope = serde_json::from_str(body)?;
    if env.success != 1 {
        let code = env
            .data
            .get("code")
            .map(|c| c.to_string())
            .unwrap_or_default();
        return Err(Error::Fetch(format!(
            "bitbank がエラーを返しました（code {code}）"
        )));
    }
    let d: DepthData = serde_json::from_value(env.data)?;
    let conv = |v: Vec<(String, String)>| -> Result<Vec<BookLevel>> {
        v.into_iter()
            .map(|(p, q)| {
                Ok(BookLevel {
                    price: parse_dec(&p)?,
                    qty: parse_dec(&q)?,
                })
            })
            .collect()
    };
    OrderBook::new("bitbank", pair, ts, conv(d.asks)?, conv(d.bids)?)
}

impl BookSource for BitbankPublic {
    fn exchange(&self) -> &str {
        "bitbank"
    }

    fn order_book(&self, pair: &str) -> Result<OrderBook> {
        check_pair(pair)?;
        let body = self.get(&format!("{}/{pair}/depth", self.base_url))?;
        parse_depth(
            &body,
            pair,
            Timestamp(chrono::Utc::now().timestamp_millis()),
        )
    }
}

fn check_pair(pair: &str) -> Result<()> {
    if pair.is_empty()
        || !pair
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(Error::Invalid(format!("ペアの表記が不正です: {pair}")));
    }
    Ok(())
}

impl CandleSource for BitbankPublic {
    fn exchange(&self) -> &str {
        "bitbank"
    }

    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
        check_pair(pair)?;
        let mut all = Vec::new();
        let now = Timestamp(chrono::Utc::now().timestamp_millis());
        for (i, key) in period_keys(interval, range, now)?.iter().enumerate() {
            if i > 0 {
                sleep(self.request_interval);
            }
            let url = format!(
                "{}/{}/candlestick/{}/{}",
                self.base_url,
                pair,
                interval.as_str(),
                key
            );
            let body = self.get(&url)?;
            all.extend(parse_candlestick(&body, interval)?);
        }
        all.retain(|c| range.contains(c.open_time));
        all.sort_by_key(|c| c.open_time);
        all.dedup_by_key(|c| c.open_time);
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    #[test]
    fn parse_fixture() {
        let body = include_str!("../../tests/fixtures/bitbank_candlestick_1day.json");
        let candles = parse_candlestick(body, Interval::Day1).unwrap();
        assert_eq!(candles.len(), 3);
        assert_eq!(candles[0].open, dec("6000000"));
        assert_eq!(candles[2].close, dec("6150000"));
        assert!(parse_candlestick(body, Interval::Hour1).is_err());
    }

    #[test]
    fn parse_recorded_depth() {
        // 実際の応答（2026-11-30 取得、上位 8 段に切り詰め）
        let body = include_str!("../../tests/fixtures/bitbank_depth_btc_jpy.json");
        let b = parse_depth(body, "btc_jpy", Timestamp(1)).unwrap();
        assert_eq!((b.asks.len(), b.bids.len()), (8, 8));
        assert_eq!(b.best_ask(), Some(dec("9633108")));
        assert_eq!(b.best_bid(), Some(dec("9633107")));
        assert!(b.asks.windows(2).all(|w| w[0].price < w[1].price));
        assert!(b.bids.windows(2).all(|w| w[0].price > w[1].price));
        assert_eq!(b.ts, Timestamp(1));
        assert!(
            parse_depth(
                r#"{"success":0,"data":{"code":10000}}"#,
                "btc_jpy",
                Timestamp(1)
            )
            .is_err()
        );
    }

    #[test]
    fn parse_error_response() {
        let body = r#"{"success":0,"data":{"code":10000}}"#;
        assert!(matches!(
            parse_candlestick(body, Interval::Day1),
            Err(Error::Fetch(_))
        ));
    }

    #[test]
    fn keys() {
        let t = |s: &str| Timestamp::parse(s).unwrap();
        let now = t("2026-11-29T12:00:00Z");
        let r = TimeRange::new(t("2023-12-31T00:00:00Z"), t("2024-01-02T00:00:00Z")).unwrap();
        assert_eq!(
            period_keys(Interval::Day1, r, now).unwrap(),
            vec!["2023", "2024"]
        );
        // 4 時間足以上は年単位
        assert_eq!(
            period_keys(Interval::Hour4, r, now).unwrap(),
            vec!["2023", "2024"]
        );
        // 1 時間足以下は日単位。終了（UTC の日付境界）の日は含めない
        assert_eq!(
            period_keys(Interval::Hour1, r, now).unwrap(),
            vec!["20231231", "20240101"]
        );
        // 未来の日付は要求しない
        let r = TimeRange::new(t("2026-11-29T00:00:00Z"), t("2026-12-02T00:00:00Z")).unwrap();
        assert_eq!(
            period_keys(Interval::Min5, r, now).unwrap(),
            vec!["20261129"]
        );
        let r = TimeRange::new(t("2026-12-01T00:00:00Z"), t("2026-12-02T00:00:00Z")).unwrap();
        assert!(period_keys(Interval::Min5, r, now).unwrap().is_empty());
    }
}
