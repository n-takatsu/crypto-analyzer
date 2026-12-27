//! 時刻（UTC の UNIX ミリ秒）とローソク足の間隔。

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, TimeZone, Utc};

use crate::{Error, Result};

pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;
const JST_OFFSET_SECS: i32 = 9 * 3600;

/// UTC の UNIX ミリ秒。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Timestamp(pub i64);

impl Timestamp {
    pub fn ms(self) -> i64 {
        self.0
    }

    pub fn plus_ms(self, ms: i64) -> Self {
        Timestamp(self.0 + ms)
    }

    /// RFC 3339（例: `2024-01-01T00:00:00+09:00`）または日付（`2024-01-01`、JST の 0 時）を解釈する。
    pub fn parse(s: &str) -> Result<Self> {
        let t = s.trim();
        if let Ok(dt) = DateTime::parse_from_rfc3339(t) {
            return Ok(Timestamp(dt.timestamp_millis()));
        }
        if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
            let jst = jst();
            let dt = jst
                .from_local_datetime(&d.and_hms_opt(0, 0, 0).expect("valid time"))
                .single()
                .ok_or_else(|| Error::Parse(format!("日付を解釈できません: {t}")))?;
            return Ok(Timestamp(dt.timestamp_millis()));
        }
        Err(Error::Parse(format!(
            "時刻を解釈できません（RFC 3339 か YYYY-MM-DD で指定）: {t}"
        )))
    }

    /// JST の RFC 3339 表記。
    pub fn to_jst_string(self) -> String {
        match Utc.timestamp_millis_opt(self.0).single() {
            Some(dt) => dt.with_timezone(&jst()).to_rfc3339(),
            None => format!("{}ms", self.0),
        }
    }

    /// 画面の一覧に出す短い JST の表記（`12/05 21:06`）。`now` と年が違うときは年も付ける
    /// （`2025/12/05 21:06`）。
    pub fn to_jst_short(self, now: Timestamp) -> String {
        let (Some(t), Some(n)) = (self.to_utc(), now.to_utc()) else {
            return self.to_jst_string();
        };
        let (t, n) = (t.with_timezone(&jst()), n.with_timezone(&jst()));
        let fmt = if t.year() == n.year() {
            "%m/%d %H:%M"
        } else {
            "%Y/%m/%d %H:%M"
        };
        t.format(fmt).to_string()
    }

    /// 画面に出す分までの JST の表記（`2026/12/05 21:06`）。
    pub fn to_jst_minute(self) -> String {
        match self.to_utc() {
            Some(t) => t.with_timezone(&jst()).format("%Y/%m/%d %H:%M").to_string(),
            None => self.to_jst_string(),
        }
    }

    pub fn to_utc(self) -> Option<DateTime<Utc>> {
        Utc.timestamp_millis_opt(self.0).single()
    }

    /// その時刻を含む JST の日の 0 時。
    pub fn jst_day_start(self) -> Self {
        let offset = i64::from(JST_OFFSET_SECS) * 1000;
        Timestamp((self.0 + offset).div_euclid(DAY_MS) * DAY_MS - offset)
    }

    /// JST の日付（`YYYY-MM-DD`。`parse` で同じ日の 0 時に戻る）。
    pub fn to_jst_date(self) -> String {
        match Utc.timestamp_millis_opt(self.0).single() {
            Some(dt) => dt.with_timezone(&jst()).format("%Y-%m-%d").to_string(),
            None => format!("{}ms", self.0),
        }
    }
}

fn jst() -> FixedOffset {
    FixedOffset::east_opt(JST_OFFSET_SECS).expect("valid offset")
}

/// 半開区間 `[from, to)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    pub from: Timestamp,
    pub to: Timestamp,
}

impl TimeRange {
    pub fn new(from: Timestamp, to: Timestamp) -> Result<Self> {
        if to <= from {
            return Err(Error::Invalid(
                "期間の終了は開始より後にしてください".into(),
            ));
        }
        Ok(TimeRange { from, to })
    }

    pub fn contains(&self, t: Timestamp) -> bool {
        self.from <= t && t < self.to
    }
}

/// ローソク足の間隔。長さが一定のものだけを扱う。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Interval {
    Min1,
    Min5,
    Min15,
    Min30,
    Hour1,
    Hour4,
    Hour8,
    Hour12,
    Day1,
}

impl Interval {
    pub const ALL: [Interval; 9] = [
        Interval::Min1,
        Interval::Min5,
        Interval::Min15,
        Interval::Min30,
        Interval::Hour1,
        Interval::Hour4,
        Interval::Hour8,
        Interval::Hour12,
        Interval::Day1,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Interval::Min1 => "1min",
            Interval::Min5 => "5min",
            Interval::Min15 => "15min",
            Interval::Min30 => "30min",
            Interval::Hour1 => "1hour",
            Interval::Hour4 => "4hour",
            Interval::Hour8 => "8hour",
            Interval::Hour12 => "12hour",
            Interval::Day1 => "1day",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Interval::ALL
            .iter()
            .copied()
            .find(|i| i.as_str() == s)
            .ok_or_else(|| Error::Parse(format!("未対応の間隔です: {s}")))
    }

    pub fn duration_ms(self) -> i64 {
        match self {
            Interval::Min1 => MINUTE_MS,
            Interval::Min5 => 5 * MINUTE_MS,
            Interval::Min15 => 15 * MINUTE_MS,
            Interval::Min30 => 30 * MINUTE_MS,
            Interval::Hour1 => HOUR_MS,
            Interval::Hour4 => 4 * HOUR_MS,
            Interval::Hour8 => 8 * HOUR_MS,
            Interval::Hour12 => 12 * HOUR_MS,
            Interval::Day1 => DAY_MS,
        }
    }

    /// 1 時間足以下か（bitbank 公開 API では日単位 `YYYYMMDD` で取得する間隔）。
    /// 4 時間足以上は年単位 `YYYY` で取得する。
    pub fn is_hourly_or_shorter(self) -> bool {
        self.duration_ms() <= HOUR_MS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_date_as_jst_midnight() {
        let t = Timestamp::parse("2024-01-01").unwrap();
        // 2023-12-31T15:00:00Z
        assert_eq!(t.ms(), 1_704_034_800_000);
        assert_eq!(Timestamp::parse("2024-01-01T00:00:00+09:00").unwrap(), t);
    }

    #[test]
    fn short_jst_label() {
        let t = Timestamp::parse("2026-12-05T21:06:13.270+09:00").unwrap();
        let now = Timestamp::parse("2026-12-26").unwrap();
        assert_eq!(t.to_jst_short(now), "12/05 21:06");
        assert_eq!(t.to_jst_minute(), "2026/12/05 21:06");
        // 年が変わったら年も付ける（JST で見る。UTC ではまだ 2026 年の時刻）
        let next = Timestamp::parse("2027-01-01T00:30:00+09:00").unwrap();
        assert_eq!(t.to_jst_short(next), "2026/12/05 21:06");
        assert_eq!(next.to_jst_short(next), "01/01 00:30");
    }

    #[test]
    fn interval_round_trip() {
        for i in Interval::ALL {
            assert_eq!(Interval::parse(i.as_str()).unwrap(), i);
        }
        assert!(Interval::parse("1week").is_err());
    }
}
