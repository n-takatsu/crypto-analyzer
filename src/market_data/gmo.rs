//! GMOコイン 公開 API（API キー不要）からのローソク足取得。
//!
//! 想定している仕様（実装時点で公式ドキュメントでの確認が必要。docs/architecture.md §15）:
//! - `GET {base}/public/v1/klines?symbol={SYMBOL}&interval={間隔}&date={YYYYMMDD または YYYY}`
//! - 現物の銘柄は `BTC`・`ETH` のように基軸通貨の記号で指定する（`BTC_JPY` はレバレッジ取引）。
//!   本ツールのペア表記 `btc_jpy` から `BTC` に変換する。
//! - 1 時間足以下は日単位（`YYYYMMDD`）、4 時間足以上は年単位（`YYYY`）で取得する。
//!   日単位の区切りが UTC か JST（朝 6 時区切りの可能性もある）かは未確認のため、
//!   期間の前後 1 単位を余分に要求し、取得後に期間で絞り込む。未来の単位は要求しない。
//! - 応答 `{"status":0,"data":[{"openTime":"開始時刻ms","open":"..","high":"..","low":"..","close":"..","volume":".."}],"responsetime":".."}`
//!   エラー時は `status` が 0 以外で、`messages` に `message_code` と `message_string` が入る。

use std::thread::sleep;
use std::time::Duration;

use chrono::{Datelike, Duration as ChronoDuration};
use serde::Deserialize;

use super::CandleSource;
use crate::domain::{Candle, Interval, TimeRange, Timestamp, parse_dec};
use crate::{Error, Result};

pub const DEFAULT_BASE_URL: &str = "https://api.coin.z.com";
/// 本ツールでの取引所の識別子（`exchanges.exchange`）。
pub const EXCHANGE_ID: &str = "gmocoin";

pub struct GmoCoinPublic {
    base_url: String,
    client: reqwest::blocking::Client,
    /// 連続リクエストの間隔（レート制限への配慮）。
    pub request_interval: Duration,
}

impl GmoCoinPublic {
    pub fn new() -> Result<Self> {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    pub fn with_base_url(base_url: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("crypto-analyzer")
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::Fetch(e.to_string()))?;
        Ok(GmoCoinPublic {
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

/// 本ツールのペア表記（`btc_jpy`）を GMOコインの現物の銘柄（`BTC`）に変換する。
pub fn symbol_for_pair(pair: &str) -> Result<String> {
    let base = pair
        .strip_suffix("_jpy")
        .filter(|b| {
            !b.is_empty()
                && b.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
        .ok_or_else(|| {
            Error::Invalid(format!(
                "GMOコインの現物は「銘柄_jpy」の形で指定してください: {pair}"
            ))
        })?;
    Ok(base.to_uppercase())
}

/// 取得単位の文字列を列挙する。日付の区切りが未確認のため、期間の前後 1 単位を含める。
/// 現在の日付（JST）より後の単位は含めない。
pub fn period_keys(interval: Interval, range: TimeRange, now: Timestamp) -> Result<Vec<String>> {
    let to_excl = range.to.min(now.plus_ms(1));
    if to_excl <= range.from {
        return Ok(Vec::new());
    }
    let jst = |t: Timestamp| {
        t.plus_ms(9 * 3_600_000)
            .to_utc()
            .map(|d| d.date_naive())
            .ok_or_else(|| Error::Invalid("時刻が範囲外です".into()))
    };
    let today = jst(now)?;
    let first = jst(range.from)? - ChronoDuration::days(1);
    let last = (jst(to_excl.plus_ms(-1))? + ChronoDuration::days(1)).min(today);
    let mut keys = Vec::new();
    if interval.is_hourly_or_shorter() {
        let mut d = first;
        while d <= last {
            keys.push(d.format("%Y%m%d").to_string());
            d = d
                .succ_opt()
                .ok_or_else(|| Error::Invalid("日付が範囲外です".into()))?;
        }
    } else {
        for y in first.year()..=last.year() {
            keys.push(format!("{y:04}"));
        }
    }
    Ok(keys)
}

#[derive(Deserialize)]
struct Envelope {
    status: i64,
    #[serde(default)]
    data: Option<Vec<Kline>>,
    #[serde(default)]
    messages: Vec<Message>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Kline {
    open_time: String,
    open: String,
    high: String,
    low: String,
    close: String,
    volume: String,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    message_code: String,
    #[serde(default)]
    message_string: String,
}

/// 応答 JSON を解釈する（ネットワークを使わないテストのため分離）。
pub fn parse_klines(body: &str) -> Result<Vec<Candle>> {
    let env: Envelope = serde_json::from_str(body)?;
    if env.status != 0 {
        let msg = env
            .messages
            .iter()
            .map(|m| format!("{} {}", m.message_code, m.message_string))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::Fetch(format!(
            "GMOコインがエラーを返しました（status {}: {msg}）",
            env.status
        )));
    }
    let mut out = Vec::new();
    for k in env.data.unwrap_or_default() {
        let t: i64 = k
            .open_time
            .parse()
            .map_err(|_| Error::Parse(format!("openTime が数値ではありません: {}", k.open_time)))?;
        out.push(Candle {
            open_time: Timestamp(t),
            open: parse_dec(&k.open)?,
            high: parse_dec(&k.high)?,
            low: parse_dec(&k.low)?,
            close: parse_dec(&k.close)?,
            volume: parse_dec(&k.volume)?,
        });
    }
    Ok(out)
}

/// 足の開始時刻が間隔の倍数か（応答が要求した間隔のものかを確かめる）。
/// 4 時間足以上の区切りは取引所の時間帯（JST など）に依存するため、1 時間足以下だけを確かめる。
fn aligned(c: &Candle, interval: Interval) -> bool {
    !interval.is_hourly_or_shorter() || c.open_time.ms() % interval.duration_ms() == 0
}

impl CandleSource for GmoCoinPublic {
    fn exchange(&self) -> &str {
        EXCHANGE_ID
    }

    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
        let symbol = symbol_for_pair(pair)?;
        let mut all = Vec::new();
        let now = Timestamp(chrono::Utc::now().timestamp_millis());
        for (i, key) in period_keys(interval, range, now)?.iter().enumerate() {
            if i > 0 {
                sleep(self.request_interval);
            }
            let url = format!(
                "{}/public/v1/klines?symbol={symbol}&interval={}&date={key}",
                self.base_url,
                interval.as_str()
            );
            let body = self.get(&url)?;
            let candles = parse_klines(&body)?;
            if let Some(c) = candles.iter().find(|c| !aligned(c, interval)) {
                return Err(Error::Parse(format!(
                    "要求した間隔 {} に合わない開始時刻の足が返りました（{}）",
                    interval.as_str(),
                    c.open_time.to_jst_string()
                )));
            }
            all.extend(candles);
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
        let body = include_str!("../../tests/fixtures/gmocoin_klines_1day.json");
        let candles = parse_klines(body).unwrap();
        assert_eq!(candles.len(), 3);
        assert_eq!(candles[0].open_time, Timestamp(1_704_034_800_000));
        assert_eq!(candles[0].open, dec("6010000"));
        assert_eq!(candles[2].close, dec("6160000"));
        assert_eq!(candles[1].volume, dec("75.1234"));
    }

    #[test]
    fn parse_error_response() {
        let body = r#"{"status":5,"messages":[{"message_code":"ERR-5201","message_string":"MAINTENANCE."}],"responsetime":"2024-01-01T00:00:00.000Z"}"#;
        let e = parse_klines(body).unwrap_err();
        assert!(matches!(e, Error::Fetch(_)));
        assert!(e.to_string().contains("ERR-5201"), "{e}");
        assert!(parse_klines(r#"{"status":0,"data":[{"openTime":"x","open":"1","high":"1","low":"1","close":"1","volume":"1"}]}"#).is_err());
    }

    #[test]
    fn symbols() {
        assert_eq!(symbol_for_pair("btc_jpy").unwrap(), "BTC");
        assert_eq!(symbol_for_pair("eth_jpy").unwrap(), "ETH");
        for bad in ["BTC_JPY", "btc", "_jpy", "btc_usd", "b&c_jpy"] {
            assert!(symbol_for_pair(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keys_cover_one_unit_before_and_after() {
        let t = |s: &str| Timestamp::parse(s).unwrap();
        let now = t("2026-11-29T12:00:00Z");
        let r = TimeRange::new(t("2024-01-01"), t("2024-01-03")).unwrap();
        // JST の 1/1〜1/2 を含む期間。前後 1 日を足す
        assert_eq!(
            period_keys(Interval::Hour1, r, now).unwrap(),
            vec!["20231231", "20240101", "20240102", "20240103"]
        );
        assert_eq!(
            period_keys(Interval::Day1, r, now).unwrap(),
            vec!["2023", "2024"]
        );
        // 未来の日付は要求しない（今日の JST の日付まで）
        let r = TimeRange::new(t("2026-11-29"), t("2026-12-05")).unwrap();
        assert_eq!(
            period_keys(Interval::Min5, r, now).unwrap(),
            vec!["20261128", "20261129"]
        );
        let r = TimeRange::new(t("2026-12-01"), t("2026-12-02")).unwrap();
        assert!(period_keys(Interval::Min5, r, now).unwrap().is_empty());
    }
}

#[cfg(test)]
mod align_tests {
    use super::*;
    use crate::domain::dec;

    #[test]
    fn alignment_is_checked_only_for_hourly_or_shorter() {
        let c = |ms: i64| Candle {
            open_time: Timestamp(ms),
            open: dec("1"),
            high: dec("1"),
            low: dec("1"),
            close: dec("1"),
            volume: dec("1"),
        };
        let hour = 3_600_000;
        assert!(aligned(&c(15 * hour), Interval::Hour1));
        assert!(!aligned(&c(15 * hour + 60_000), Interval::Hour1));
        // JST 0 時（UTC 15 時）始まりの 4 時間足・日足は確かめない
        assert!(aligned(&c(15 * hour), Interval::Hour4));
        assert!(aligned(&c(15 * hour), Interval::Day1));
    }
}
