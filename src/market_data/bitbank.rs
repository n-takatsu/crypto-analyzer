//! bitbank 公開 API（API キー不要）からのローソク足取得。
//!
//! 想定している仕様（実装時点で公式ドキュメントでの確認が必要。docs/architecture.md §15）:
//! - `GET {base}/{pair}/candlestick/{type}/{YYYY}`（日足）または `/{YYYYMMDD}`（日足未満）
//! - 応答 `{"success":1,"data":{"candlestick":[{"type":"1day","ohlcv":[["始値","高値","安値","終値","出来高",開始時刻ms],...]}]}}`
//! - 日付の区切りが UTC か JST かは未確認のため、前後 1 日分を余分に取得して期間で絞り込む。

use std::thread::sleep;
use std::time::Duration;

use chrono::{Datelike, Duration as ChronoDuration};
use serde::Deserialize;

use super::CandleSource;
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

/// 取得単位（年または日）の文字列を列挙する。
pub fn period_keys(interval: Interval, range: TimeRange) -> Result<Vec<String>> {
    let margin = ChronoDuration::days(1);
    let from = range
        .from
        .to_utc()
        .ok_or_else(|| Error::Invalid("開始時刻が範囲外です".into()))?
        - margin;
    let to = range
        .to
        .to_utc()
        .ok_or_else(|| Error::Invalid("終了時刻が範囲外です".into()))?
        + margin;
    let mut keys = Vec::new();
    if interval.is_daily_or_longer() {
        for y in from.year()..=to.year() {
            keys.push(format!("{y:04}"));
        }
    } else {
        let mut d = from.date_naive();
        let end = to.date_naive();
        while d <= end {
            keys.push(d.format("%Y%m%d").to_string());
            d = d
                .succ_opt()
                .ok_or_else(|| Error::Invalid("日付が範囲外です".into()))?;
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

impl CandleSource for BitbankPublic {
    fn exchange(&self) -> &str {
        "bitbank"
    }

    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
        if !pair
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(Error::Invalid(format!("ペアの表記が不正です: {pair}")));
        }
        let mut all = Vec::new();
        for (i, key) in period_keys(interval, range)?.iter().enumerate() {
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
    fn parse_error_response() {
        let body = r#"{"success":0,"data":{"code":10000}}"#;
        assert!(matches!(
            parse_candlestick(body, Interval::Day1),
            Err(Error::Fetch(_))
        ));
    }

    #[test]
    fn keys() {
        let r = TimeRange::new(
            Timestamp::parse("2023-12-31").unwrap(),
            Timestamp::parse("2024-01-02").unwrap(),
        )
        .unwrap();
        assert_eq!(
            period_keys(Interval::Day1, r).unwrap(),
            vec!["2023", "2024"]
        );
        let hourly = period_keys(Interval::Hour1, r).unwrap();
        assert_eq!(hourly.first().unwrap(), "20231229");
        assert_eq!(hourly.last().unwrap(), "20240102");
    }
}
