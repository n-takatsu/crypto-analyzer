//! 市場イベントと異常な値動きのルール（docs/architecture.md §13.2、§13.3）。
//!
//! どの関数も、判断時刻 t までに分かっている情報だけを使う。
//! - 予定イベントは、日程が t までに公表されたものだけ（`Catalog::scheduled_events_known_at`）。
//! - 足は、t までに確定したものだけ（呼び出し側が渡す）。

use rust_decimal::Decimal;

use super::config::{AnomalyRule, EventRule};
use crate::catalog::{Catalog, MarketEvent};
use crate::domain::{Candle, Interval, Timestamp};

const HOUR_MS: i64 = 3_600_000;

/// 予定イベントの前後の範囲 `[ts − pre_hours, ts + post_hours]`。
fn window(rule: &EventRule, e: &MarketEvent) -> (Timestamp, Timestamp) {
    (
        e.ts.plus_ms(-(rule.pre_hours as i64) * HOUR_MS),
        e.ts.plus_ms(rule.post_hours as i64 * HOUR_MS),
    )
}

/// ルールの対象になる予定イベント（対象のカテゴリで、日程が t までに公表されたもの）。
fn rule_events<'c>(
    catalog: &'c Catalog,
    rule: &'c EventRule,
    t: Timestamp,
) -> impl Iterator<Item = &'c MarketEvent> {
    catalog
        .scheduled_events_known_at(t)
        .filter(move |e| rule.categories.contains(&e.category))
}

/// 判断時刻 t が前後の範囲に入る予定イベント（`no_trade` で見送る理由）。
pub fn events_around<'c>(
    catalog: &'c Catalog,
    rule: &'c EventRule,
    t: Timestamp,
) -> Vec<&'c MarketEvent> {
    rule_events(catalog, rule, t)
        .filter(|e| {
            let (from, to) = window(rule, e);
            from <= t && t <= to
        })
        .collect()
}

/// 指標の計算から外す範囲（`exclude_from_signal`）。t までに日程が分かっている予定イベントの前後。
pub fn exclusion_windows(
    catalog: &Catalog,
    rule: &EventRule,
    t: Timestamp,
) -> Vec<(Timestamp, Timestamp)> {
    rule_events(catalog, rule, t)
        .map(|e| window(rule, e))
        .collect()
}

/// 足 `[開始, 確定)` が、いずれかの範囲（閉区間 `[from, to]`）と重なるか。
/// 開始時刻が範囲の上限と同じ足は重なり、確定時刻が範囲の下限と同じ足は重ならない。
fn overlaps(c: &Candle, iv: Interval, windows: &[(Timestamp, Timestamp)]) -> bool {
    let (open, close) = (c.open_time, c.close_time(iv));
    windows
        .iter()
        .any(|(from, to)| open <= *to && close > *from)
}

/// 範囲に重なる足を除いた、末尾の足（古い順）と、そのために飛ばした足の本数。
///
/// 戦略が使うのは最新の `need` 本までなので、末尾から数えて範囲外の足が `need` 本そろうまでだけ見る
/// （長い履歴を毎回すべて調べない）。足りなければ、ある分だけ返す。
pub fn signal_tail(
    candles: &[Candle],
    iv: Interval,
    windows: &[(Timestamp, Timestamp)],
    need: usize,
) -> (Vec<Candle>, usize) {
    let mut kept = Vec::with_capacity(need);
    let mut skipped = 0;
    for c in candles.iter().rev() {
        if kept.len() >= need {
            break;
        }
        if overlaps(c, iv, windows) {
            skipped += 1;
        } else {
            kept.push(c.clone());
        }
    }
    kept.reverse();
    (kept, skipped)
}

/// 判断時刻 t に、範囲に重なる足を除いて `need` 本の足をそろえるために必要な、最も古い足の開始時刻。
///
/// 足は間隔 `iv` で、t に確定する足（開始 t − iv）から順に過去へ並ぶものとして、時刻だけで数える
/// （データを読まずに読み込み範囲を決めるため）。範囲が長く続いても止まるよう、遡る本数に上限を置く。
pub fn history_start(
    t: Timestamp,
    iv: Interval,
    windows: &[(Timestamp, Timestamp)],
    need: usize,
) -> Timestamp {
    const MAX_BARS: i64 = 100_000;
    let step = iv.duration_ms();
    let mut kept = 0;
    let mut k = 1;
    loop {
        let open = t.plus_ms(-k * step);
        let bar = Candle {
            open_time: open,
            open: Decimal::ZERO,
            high: Decimal::ZERO,
            low: Decimal::ZERO,
            close: Decimal::ZERO,
            volume: Decimal::ZERO,
        };
        if !overlaps(&bar, iv, windows) {
            kept += 1;
        }
        if kept >= need || k >= MAX_BARS {
            return open;
        }
        k += 1;
    }
}

/// 判断時刻 t の判断に必要な足の本数。
#[derive(Debug, Clone, Copy)]
pub struct HistoryNeed<'w> {
    /// t までに確定した足の本数（異常な値動きの検出など、範囲で外さずに数える）。
    pub plain: usize,
    /// t までに確定した足のうち、範囲に重ならない足の本数（戦略の指標）。
    pub kept: usize,
    pub windows: &'w [(Timestamp, Timestamp)],
}

impl HistoryNeed<'_> {
    /// `candles`（古い順）のうち t までに確定した足で、`plain` と `kept` がそれぞれ何本足りないか。
    /// 新しい足から遡り、両方そろった時点で数えるのをやめる（判断時刻ごとに長い履歴をすべて調べない）。
    pub fn deficits(&self, candles: &[Candle], iv: Interval, t: Timestamp) -> (usize, usize) {
        let (mut plain, mut kept) = (0usize, 0usize);
        for c in candles.iter().rev() {
            if plain >= self.plain && kept >= self.kept {
                break;
            }
            if c.close_time(iv) > t {
                continue;
            }
            plain += 1;
            if !overlaps(c, iv, self.windows) {
                kept += 1;
            }
        }
        (
            self.plain.saturating_sub(plain),
            self.kept.saturating_sub(kept),
        )
    }

    /// `candles` の前に足す古い足（`older` は新しい順）を、不足が埋まるところまで選んで古い順に返す。
    /// 足りなければ、ある分をすべて返す（履歴が尽きた場合）。
    pub fn fill_from(
        &self,
        candles: &[Candle],
        iv: Interval,
        t: Timestamp,
        older: Vec<Candle>,
    ) -> Vec<Candle> {
        let (mut plain, mut kept) = self.deficits(candles, iv, t);
        let mut taken = Vec::new();
        for c in older {
            if plain == 0 && kept == 0 {
                break;
            }
            plain = plain.saturating_sub(1);
            if !overlaps(&c, iv, self.windows) {
                kept = kept.saturating_sub(1);
            }
            taken.push(c);
        }
        taken.reverse();
        taken
    }
}

/// 異常な値動きの判定結果。
#[derive(Debug, Clone, PartialEq)]
pub struct Anomaly {
    /// 直前に確定した足の変化率（前の足の終値に対する）。
    pub change: Decimal,
    /// その前 `lookback` 本の変化率の絶対値の平均。
    pub avg_abs_change: Decimal,
}

/// 直前に確定した足の変化率の絶対値が、その前 `lookback` 本の変化率の絶対値の平均の
/// `multiplier` 倍を超えていれば `Some`。
///
/// `candles` は判断時刻までに確定した足（古い順）。足が `lookback + 2` 本に満たない、
/// 終値が 0 以下の足がある、または過去の平均が 0（値動きがない）なら判定しない（`None`）。
pub fn detect_anomaly(candles: &[Candle], rule: &AnomalyRule) -> Option<Anomaly> {
    let n = rule.lookback + 2;
    if candles.len() < n {
        return None;
    }
    let tail = &candles[candles.len() - n..];
    let mut changes = Vec::with_capacity(n - 1);
    for w in tail.windows(2) {
        let (prev, cur) = (w[0].close, w[1].close);
        if prev <= Decimal::ZERO || cur <= Decimal::ZERO {
            return None;
        }
        changes.push(cur / prev - Decimal::ONE);
    }
    let change = *changes.last()?;
    let past = &changes[..changes.len() - 1];
    let avg = past.iter().map(|c| c.abs()).sum::<Decimal>() / Decimal::from(past.len());
    if avg <= Decimal::ZERO {
        return None;
    }
    (change.abs() > avg * rule.multiplier).then_some(Anomaly {
        change,
        avg_abs_change: avg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::import;
    use crate::domain::dec;
    use crate::engine::config::EventRuleMode;
    use crate::storage::Db;

    fn bar(open_time: Timestamp, close: &str) -> Candle {
        Candle {
            open_time,
            open: dec(close),
            high: dec(close),
            low: dec(close),
            close: dec(close),
            volume: dec("1"),
        }
    }

    fn t0() -> Timestamp {
        Timestamp::parse("2024-06-01T00:00:00Z").unwrap()
    }

    fn h(k: i64) -> Timestamp {
        t0().plus_ms(k * HOUR_MS)
    }

    /// 予定イベント 3 件（公表済み・公表前・公表時刻なし）と予定外のイベント 1 件。
    fn catalog() -> Catalog {
        let db = Db::open_in_memory().unwrap();
        import::import_str(
            db.conn(),
            r#"
[[market_events]]
ts = "2024-06-01T10:00:00Z"
schedule_type = "scheduled"
category = "fomc"
title = "公表済み"
known_at = "2024-05-01T00:00:00Z"
window_from = "2024-06-01T00:00:00Z"
window_to = "2024-06-02T00:00:00Z"

[[market_events]]
ts = "2024-06-01T20:00:00Z"
schedule_type = "scheduled"
category = "fomc"
title = "公表は 12 時"
known_at = "2024-06-01T12:00:00Z"
window_from = "2024-06-01T00:00:00Z"
window_to = "2024-06-02T00:00:00Z"

[[market_events]]
ts = "2024-06-01T10:00:00Z"
schedule_type = "scheduled"
category = "us_cpi"
title = "公表時刻なし"
window_from = "2024-06-01T00:00:00Z"
window_to = "2024-06-02T00:00:00Z"

[[market_events]]
ts = "2024-06-01T10:00:00Z"
schedule_type = "unscheduled"
category = "fomc"
title = "予定外"
window_from = "2024-06-01T00:00:00Z"
window_to = "2024-06-02T00:00:00Z"
"#,
        )
        .unwrap();
        Catalog::load(db.conn()).unwrap()
    }

    fn rule(categories: &[&str]) -> EventRule {
        EventRule {
            categories: categories.iter().map(|c| c.to_string()).collect(),
            pre_hours: 2,
            post_hours: 1,
            mode: EventRuleMode::NoTrade,
        }
    }

    #[test]
    fn only_scheduled_events_known_by_then_are_used() {
        let c = catalog();
        // 公表済みの予定イベントだけ（予定外・公表時刻なしは使わない）
        let titles = |t: Timestamp| -> Vec<String> {
            c.scheduled_events_known_at(t)
                .map(|e| e.title.clone())
                .collect()
        };
        assert_eq!(titles(h(11)), vec!["公表済み".to_string()]);
        // 12 時以降は 2 件目も使える
        assert_eq!(titles(h(12)).len(), 2);

        let r = rule(&["fomc"]);
        // 10 時のイベントの前後 [8 時, 11 時]
        assert!(events_around(&c, &r, h(7)).is_empty());
        assert_eq!(events_around(&c, &r, h(8)).len(), 1);
        assert_eq!(events_around(&c, &r, h(11)).len(), 1);
        assert!(events_around(&c, &r, h(12)).is_empty());
        // 20 時のイベントの前後 [18 時, 21 時]。日程の公表は 12 時なので、公表前の判断には影響しない
        assert_eq!(events_around(&c, &r, h(18)).len(), 1);
        // 対象外のカテゴリは使わない
        assert!(events_around(&c, &rule(&["us_nfp"]), h(10)).is_empty());
    }

    #[test]
    fn excluded_bars_are_skipped_to_fill_the_needed_count() {
        let c = catalog();
        let r = rule(&["fomc"]);
        // 0 時〜10 時に始まる 1 時間足 11 本（10 時の足の確定時刻は 11 時）
        let candles: Vec<Candle> = (0..11).map(|k| bar(h(k), "100")).collect();
        let w = exclusion_windows(&c, &r, h(11));
        // 範囲 [8 時, 11 時] に重なるのは 8 時・9 時・10 時に始まる足（7 時の足は 8 時に確定するので重ならない）
        let (tail, skipped) = signal_tail(&candles, Interval::Hour1, &w, 3);
        assert_eq!(skipped, 3);
        assert_eq!(
            tail.iter().map(|c| c.open_time).collect::<Vec<_>>(),
            vec![h(5), h(6), h(7)]
        );
        // 範囲がなければ末尾をそのまま返す
        let (tail, skipped) = signal_tail(&candles, Interval::Hour1, &[], 2);
        assert_eq!((tail.len(), skipped), (2, 0));
        assert_eq!(tail[1].open_time, h(10));
        // 公表前（7 時）の判断では、20 時のイベントの範囲は使わない
        assert_eq!(exclusion_windows(&c, &r, h(7)).len(), 1);

        // 範囲は閉区間: 上限の 11 時に始まる足は外し、下限の 8 時に確定する足（7 時に始まる足）は残す
        let candles: Vec<Candle> = (0..12).map(|k| bar(h(k), "100")).collect();
        let (tail, skipped) = signal_tail(&candles, Interval::Hour1, &w, 3);
        assert_eq!(skipped, 4);
        assert_eq!(
            tail.iter().map(|c| c.open_time).collect::<Vec<_>>(),
            vec![h(5), h(6), h(7)]
        );

        // 12 時の判断で 3 本そろえるのに必要な最も古い足は 5 時に始まる足（8〜11 時の 4 本を飛ばす）
        assert_eq!(history_start(h(12), Interval::Hour1, &w, 3), h(5));
        // 範囲がなければ直近 3 本
        assert_eq!(history_start(h(12), Interval::Hour1, &[], 3), h(9));
    }

    #[test]
    fn anomaly_compares_the_last_change_with_past_average() {
        let r = AnomalyRule {
            lookback: 3,
            multiplier: dec("3"),
        };
        // 変化率: +1%, -1%, +1%（平均 1%）、最後が +5% → 3 倍を超える
        let closes = ["100", "101", "99.99", "100.9899", "106.039395"];
        let candles: Vec<Candle> = closes
            .iter()
            .enumerate()
            .map(|(k, c)| bar(h(k as i64), c))
            .collect();
        let a = detect_anomaly(&candles, &r).unwrap();
        assert_eq!(a.change.round_dp(6), dec("0.05"));
        assert_eq!(a.avg_abs_change.round_dp(6), dec("0.01"));
        // 最後が +2% なら異常ではない
        let mut normal = candles.clone();
        normal[4] = bar(h(4), "103.009698");
        assert!(detect_anomaly(&normal, &r).is_none());
        // 足が足りない・値動きがない場合は判定しない
        assert!(detect_anomaly(&candles[1..], &r).is_none());
        let flat: Vec<Candle> = (0..5).map(|k| bar(h(k), "100")).collect();
        assert!(detect_anomaly(&flat, &r).is_none());
    }
}
