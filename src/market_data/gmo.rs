//! GMOコイン 公開 API（API キー不要）からのローソク足取得。
//!
//! 公式の API ドキュメント（KLine情報の取得）で確認した仕様:
//! - `GET https://api.coin.z.com/public/v1/klines?symbol={SYMBOL}&interval={間隔}&date={YYYYMMDD または YYYY}`
//! - 現物の銘柄は `BTC`・`ETH` のように基軸通貨の記号で指定する（`BTC_JPY` はレバレッジ取引）。
//!   本ツールのペア表記 `btc_jpy` から `BTC` に変換する。
//! - `YYYYMMDD` で指定できるのは 1min・5min・10min・15min・30min・1hour で、20210415 以降。
//!   日付は日本時間の朝 6 時に切り替わる。
//! - `YYYY` で指定できるのは 4hour・8hour・12hour・1day・1week・1month で、取扱開始年以降。
//! - 応答 `{"status":0,"data":[{"openTime":"開始時刻ms","open":"..","high":"..","low":"..","close":"..","volume":".."}],"responsetime":".."}`
//!   （開始時刻の昇順）。エラー時は `status` が 0 以外で、`messages` に `message_code` と `message_string` が入る。
//!   `symbol`・`interval`・`date` が不正なら `ERR-5207`、メンテナンス中は `ERR-5201`・`ERR-5202`。
//!
//! 実際の応答で確認した点（2026-11-30）:
//! - `interval=1hour&date=20240101` は 2024-01-01 06:00 JST 〜 01-02 05:00 JST の 24 本（朝 6 時切り替え）。
//!   ドキュメントの応答例（`date=20210417` に 01:00 JST 始まりの足）はこれと合わないが、実際の応答に従う。
//! - `interval=1day&date=2024` の最初の足は 2024-01-01 06:00 JST 始まり。日足は朝 6 時（JST）始まりで、
//!   年単位も朝 6 時切り替えの日付で区切られる。
//! - 土曜午前の定期メンテナンス中などは足が欠ける（例: 2024-06-01 09:00・10:00 JST の 1 時間足）。
//!
//! 扱い:
//! - 区切りの変更に備えて前後 1 単位を余分に要求し、取得後に期間で絞り込む。余分に要求した単位の
//!   `ERR-5207`（取扱開始前など）は無視する。
//! - Public API（REST）の呼び出し上限は記載がないため、リクエストの間隔を空ける（`request_interval`）。

use std::thread::sleep;
use std::time::Duration;

use chrono::{Datelike, Duration as ChronoDuration};
use serde::Deserialize;

use super::CandleSource;
use super::book::{BookLevel, BookSource, OrderBook};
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

/// `YYYYMMDD` で指定できる最初の日付（公式ドキュメント: 20210415 以降）。
pub const FIRST_DAILY_KEY: &str = "20210415";

/// 取得単位。`margin` は区切りの不確かさに備えて余分に要求する単位（取扱開始前などのエラーは無視する）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeriodKey {
    pub key: String,
    pub margin: bool,
}

/// 取得単位を列挙する。
///
/// - 日単位: 朝 6 時（JST）切り替えの日付（UTC の時刻に 3 時間を足した日付）で期間を覆い、前後 1 日を余分に加える。
///   20210415 より前と、現在の日付より後は含めない。
/// - 年単位: 朝 6 時（JST）切り替えの日付の年で期間を覆い、前後 1 日がまたぐ年も余分に加える。
///   現在の年より後は含めない。
pub fn period_keys(interval: Interval, range: TimeRange, now: Timestamp) -> Result<Vec<PeriodKey>> {
    let to_excl = range.to.min(now.plus_ms(1));
    if to_excl <= range.from {
        return Ok(Vec::new());
    }
    let shifted = |t: Timestamp, hours: i64| {
        t.plus_ms(hours * 3_600_000)
            .to_utc()
            .map(|d| d.date_naive())
            .ok_or_else(|| Error::Invalid("時刻が範囲外です".into()))
    };
    let last_ms = to_excl.plus_ms(-1);
    let mut keys = Vec::new();
    if interval.is_hourly_or_shorter() {
        // 朝 6 時（JST = UTC+9）切り替えの日付 = UTC + 3 時間の日付
        let (first, last, today) = (
            shifted(range.from, 3)?,
            shifted(last_ms, 3)?,
            shifted(now, 3)?,
        );
        let min_day = chrono::NaiveDate::parse_from_str(FIRST_DAILY_KEY, "%Y%m%d")
            .map_err(|e| Error::Invalid(e.to_string()))?;
        if last < min_day {
            return Err(Error::Invalid(format!(
                "GMOコインの {} 足は {FIRST_DAILY_KEY} 以降の日付しか取得できません",
                interval.as_str()
            )));
        }
        let mut d = (first - ChronoDuration::days(1)).max(min_day);
        let end = (last + ChronoDuration::days(1)).min(today);
        while d <= end {
            keys.push(PeriodKey {
                key: d.format("%Y%m%d").to_string(),
                margin: d < first || d > last,
            });
            d = d
                .succ_opt()
                .ok_or_else(|| Error::Invalid("日付が範囲外です".into()))?;
        }
    } else {
        // 年も朝 6 時（JST）切り替えの日付で区切られる（2024 年の日足は 2024-01-01 06:00 JST 始まり）
        let (first, last) = (shifted(range.from, 3)?.year(), shifted(last_ms, 3)?.year());
        let lo = (shifted(range.from, 3)? - ChronoDuration::days(1)).year();
        let hi = (shifted(last_ms, 3)? + ChronoDuration::days(1))
            .year()
            .min(shifted(now, 3)?.year());
        for y in lo..=hi {
            keys.push(PeriodKey {
                key: format!("{y:04}"),
                margin: y < first || y > last,
            });
        }
    }
    Ok(keys)
}

/// 応答が `symbol`・`interval`・`date` の不正（`ERR-5207`）を示すエラーか。
fn is_invalid_date_error(e: &Error) -> bool {
    matches!(e, Error::Fetch(m) if m.contains("ERR-5207"))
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

#[derive(Deserialize)]
struct BookEnvelope {
    status: i64,
    #[serde(default)]
    data: Option<BookData>,
    #[serde(default)]
    messages: Vec<Message>,
}

#[derive(Deserialize)]
struct BookData {
    asks: Vec<BookEntry>,
    bids: Vec<BookEntry>,
}

#[derive(Deserialize)]
struct BookEntry {
    price: String,
    size: String,
}

/// 板情報（`GET /public/v1/orderbooks?symbol=BTC`）の応答を解釈する。
///
/// 応答 `{"status":0,"data":{"asks":[{"price":"..","size":".."}],"bids":[..],"symbol":"BTC"},"responsetime":".."}`
/// （公式ドキュメントと実際の応答で確認。2026-11-30、上位 500 段）。
pub fn parse_orderbooks(body: &str, pair: &str, ts: Timestamp) -> Result<OrderBook> {
    let env: BookEnvelope = serde_json::from_str(body)?;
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
    let d = env
        .data
        .ok_or_else(|| Error::Parse("GMOコインの板の応答に data がありません".into()))?;
    let conv = |v: Vec<BookEntry>| -> Result<Vec<BookLevel>> {
        v.into_iter()
            .map(|e| {
                Ok(BookLevel {
                    price: parse_dec(&e.price)?,
                    qty: parse_dec(&e.size)?,
                })
            })
            .collect()
    };
    OrderBook::new(EXCHANGE_ID, pair, ts, conv(d.asks)?, conv(d.bids)?)
}

impl BookSource for GmoCoinPublic {
    fn exchange(&self) -> &str {
        EXCHANGE_ID
    }

    fn order_book(&self, pair: &str) -> Result<OrderBook> {
        let symbol = symbol_for_pair(pair)?;
        let body = self.get(&format!(
            "{}/public/v1/orderbooks?symbol={symbol}",
            self.base_url
        ))?;
        parse_orderbooks(
            &body,
            pair,
            Timestamp(chrono::Utc::now().timestamp_millis()),
        )
    }
}

impl CandleSource for GmoCoinPublic {
    fn exchange(&self) -> &str {
        EXCHANGE_ID
    }

    fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
        let symbol = symbol_for_pair(pair)?;
        let mut all = Vec::new();
        let now = Timestamp(chrono::Utc::now().timestamp_millis());
        for (i, pk) in period_keys(interval, range, now)?.iter().enumerate() {
            if i > 0 {
                sleep(self.request_interval);
            }
            let url = format!(
                "{}/public/v1/klines?symbol={symbol}&interval={}&date={}",
                self.base_url,
                interval.as_str(),
                pk.key
            );
            let body = self.get(&url)?;
            let candles = match parse_klines(&body) {
                Ok(c) => c,
                // 余分に要求した単位が取扱開始前などで指定できない場合は飛ばす
                Err(e) if pk.margin && is_invalid_date_error(&e) => continue,
                Err(e) => return Err(e),
            };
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
    fn parse_recorded_orderbooks() {
        // 実際の応答（2026-11-30 取得、上位 8 段に切り詰め）
        let body = include_str!("../../tests/fixtures/gmocoin_orderbooks_btc.json");
        let b = parse_orderbooks(body, "btc_jpy", Timestamp(1)).unwrap();
        assert_eq!((b.asks.len(), b.bids.len()), (8, 8));
        assert_eq!(b.best_ask(), Some(dec("9627520")));
        assert_eq!(b.best_bid(), Some(dec("9627519")));
        assert_eq!(b.exchange, EXCHANGE_ID);
        assert!(parse_orderbooks(r#"{"status":5,"messages":[{"message_code":"ERR-5201","message_string":"MAINTENANCE."}]}"#, "btc_jpy", Timestamp(1)).is_err());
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
    fn parse_documented_example() {
        // 公式ドキュメントの応答例（1 分足）をそのまま記録したもの
        let body = include_str!("../../tests/fixtures/gmocoin_klines_1min_doc.json");
        let candles = parse_klines(body).unwrap();
        assert_eq!(candles.len(), 2);
        assert_eq!(candles[0].open_time, Timestamp(1_618_588_800_000));
        assert_eq!(
            candles[1].open_time.ms() - candles[0].open_time.ms(),
            60_000
        );
        assert_eq!(candles[0].close, dec("6418253"));
        assert_eq!(candles[1].volume, dec("0.0001"));
        assert!(candles.iter().all(|c| aligned(c, Interval::Min1)));
    }

    #[test]
    fn parse_recorded_hourly_response() {
        // 実際の応答（interval=1hour&date=20240101、2026-11-30 取得）。朝 6 時（JST）から 24 本
        let body = include_str!("../../tests/fixtures/gmocoin_klines_1hour_20240101.json");
        let candles = parse_klines(body).unwrap();
        assert_eq!(candles.len(), 24);
        assert_eq!(
            candles[0].open_time,
            Timestamp::parse("2024-01-01T06:00:00+09:00").unwrap()
        );
        assert_eq!(
            candles[23].open_time,
            Timestamp::parse("2024-01-02T05:00:00+09:00").unwrap()
        );
        assert!(
            candles
                .windows(2)
                .all(|w| w[1].open_time.ms() - w[0].open_time.ms() == 3_600_000)
        );
        assert!(candles.iter().all(|c| aligned(c, Interval::Hour1)));
        assert!(candles.iter().all(|c| c.low <= c.open && c.open <= c.high));
    }

    #[test]
    fn invalid_date_error_is_recognized() {
        let body = r#"{"status":1,"messages":[{"message_code":"ERR-5207","message_string":"The symbol, interval, or date is invalid."}],"responsetime":"2024-01-01T00:00:00.000Z"}"#;
        assert!(is_invalid_date_error(&parse_klines(body).unwrap_err()));
        let other = r#"{"status":5,"messages":[{"message_code":"ERR-5201","message_string":"MAINTENANCE."}]}"#;
        assert!(!is_invalid_date_error(&parse_klines(other).unwrap_err()));
    }

    fn keys(v: Vec<PeriodKey>) -> Vec<(String, bool)> {
        v.into_iter().map(|k| (k.key, k.margin)).collect()
    }

    #[test]
    fn daily_keys_follow_the_6am_jst_switch_with_margins() {
        let t = |s: &str| Timestamp::parse(s).unwrap();
        let now = t("2026-11-29T12:00:00Z");
        // JST 2024-01-01 00:00 〜 01-03 00:00。朝 6 時切り替えでは 12/31・1/1・1/2 にまたがる
        let r = TimeRange::new(t("2024-01-01"), t("2024-01-03")).unwrap();
        assert_eq!(
            keys(period_keys(Interval::Hour1, r, now).unwrap()),
            vec![
                ("20231230".to_string(), true),
                ("20231231".to_string(), false),
                ("20240101".to_string(), false),
                ("20240102".to_string(), false),
                ("20240103".to_string(), true),
            ]
        );
        // 朝 6 時（JST）ちょうどからの 1 日は、その日付だけで覆える
        let r = TimeRange::new(
            t("2024-01-01T06:00:00+09:00"),
            t("2024-01-02T06:00:00+09:00"),
        )
        .unwrap();
        assert_eq!(
            keys(period_keys(Interval::Min5, r, now).unwrap()),
            vec![
                ("20231231".to_string(), true),
                ("20240101".to_string(), false),
                ("20240102".to_string(), true),
            ]
        );
        // 20210415 より前は要求しない。期間がすべて前ならエラー
        let r = TimeRange::new(
            t("2021-04-15T06:00:00+09:00"),
            t("2021-04-16T06:00:00+09:00"),
        )
        .unwrap();
        assert_eq!(
            keys(period_keys(Interval::Min1, r, now).unwrap()),
            vec![
                ("20210415".to_string(), false),
                ("20210416".to_string(), true)
            ]
        );
        let r = TimeRange::new(t("2020-01-01"), t("2020-02-01")).unwrap();
        assert!(period_keys(Interval::Min1, r, now).is_err());
        // 現在の日付より後は要求しない
        let r = TimeRange::new(t("2026-11-29"), t("2026-12-05")).unwrap();
        assert_eq!(
            keys(period_keys(Interval::Min5, r, now).unwrap()),
            vec![
                ("20261127".to_string(), true),
                ("20261128".to_string(), false),
                ("20261129".to_string(), false),
            ]
        );
        let r = TimeRange::new(t("2026-12-01"), t("2026-12-02")).unwrap();
        assert!(period_keys(Interval::Min5, r, now).unwrap().is_empty());
    }

    #[test]
    fn yearly_keys_add_neighbouring_years_only_near_the_boundary() {
        let t = |s: &str| Timestamp::parse(s).unwrap();
        let now = t("2026-11-29T12:00:00Z");
        // JST 2024-01-01 00:00 〜 06:00 の足は 2023 年の単位に入る（朝 6 時切り替え）
        let r = TimeRange::new(t("2024-01-01"), t("2025-01-01")).unwrap();
        assert_eq!(
            keys(period_keys(Interval::Day1, r, now).unwrap()),
            vec![
                ("2023".to_string(), false),
                ("2024".to_string(), false),
                ("2025".to_string(), true),
            ]
        );
        let r = TimeRange::new(
            t("2024-01-01T06:00:00+09:00"),
            t("2025-01-01T06:00:00+09:00"),
        )
        .unwrap();
        assert_eq!(
            keys(period_keys(Interval::Day1, r, now).unwrap()),
            vec![
                ("2023".to_string(), true),
                ("2024".to_string(), false),
                ("2025".to_string(), true),
            ]
        );
        let r = TimeRange::new(t("2024-03-01"), t("2024-06-01")).unwrap();
        assert_eq!(
            keys(period_keys(Interval::Hour4, r, now).unwrap()),
            vec![("2024".to_string(), false)]
        );
        // 現在の年より後は要求しない
        let r = TimeRange::new(t("2026-12-01"), t("2027-01-05")).unwrap();
        assert!(period_keys(Interval::Day1, r, now).unwrap().is_empty());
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
