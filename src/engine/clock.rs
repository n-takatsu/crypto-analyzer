//! 時刻源（docs/architecture.md §5.1）。

use crate::domain::Timestamp;

pub trait Clock {
    /// 次の判断時刻。終了なら None。
    fn next_tick(&mut self) -> Option<Timestamp>;
}

/// 保存済みローソク足の確定時刻を順に返す（バックテスト用、待たない）。
pub struct HistoricalClock {
    ticks: Vec<Timestamp>,
    pos: usize,
}

impl HistoricalClock {
    pub fn new(mut ticks: Vec<Timestamp>) -> Self {
        ticks.sort();
        ticks.dedup();
        HistoricalClock { ticks, pos: 0 }
    }

    pub fn len(&self) -> usize {
        self.ticks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ticks.is_empty()
    }
}

impl Clock for HistoricalClock {
    fn next_tick(&mut self) -> Option<Timestamp> {
        let t = self.ticks.get(self.pos).copied();
        self.pos += 1;
        t
    }
}

/// 実時間で次の足の確定時刻まで待つ時刻源（デモ・本番用、docs/architecture.md §5.1）。
///
/// 確定時刻の `settle` 後に、その確定時刻を返す（取引所側で足が出揃うのを待つため）。
/// 待っている間に PC がスリープしたなどで確定時刻を複数過ぎていた場合は、最新の確定時刻だけを返す
/// （過去の判断を後からまとめて行わない）。`until` を過ぎるか、`stop` が立てば `None` を返す。
pub struct RealtimeClock {
    interval_ms: i64,
    next: Timestamp,
    until: Option<Timestamp>,
    settle_ms: i64,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl RealtimeClock {
    pub fn new(
        interval: crate::domain::Interval,
        first: Timestamp,
        until: Option<Timestamp>,
        settle: std::time::Duration,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        RealtimeClock {
            interval_ms: interval.duration_ms(),
            next: first,
            until,
            settle_ms: i64::try_from(settle.as_millis()).unwrap_or(i64::MAX),
            stop,
        }
    }
}

/// 次に返す確定時刻と、その後に待つ確定時刻を決める（時計に依存しない部分。テスト用に分離）。
///
/// `now` が `next + settle` に達していなければ `None`（まだ待つ）。達していれば、過ぎた確定時刻のうち
/// 最新のものと、その次の確定時刻を返す。
pub fn due_tick(
    next: Timestamp,
    interval_ms: i64,
    settle_ms: i64,
    now: Timestamp,
) -> Option<(Timestamp, Timestamp)> {
    if now.ms() < next.ms().saturating_add(settle_ms) {
        return None;
    }
    let behind = (now.ms() - settle_ms - next.ms()) / interval_ms;
    let t = next.plus_ms(behind * interval_ms);
    Some((t, t.plus_ms(interval_ms)))
}

impl Clock for RealtimeClock {
    fn next_tick(&mut self) -> Option<Timestamp> {
        use std::sync::atomic::Ordering;
        loop {
            if self.stop.load(Ordering::SeqCst) || self.until.is_some_and(|u| self.next > u) {
                return None;
            }
            let now = Timestamp(chrono::Utc::now().timestamp_millis());
            if let Some((t, next)) = due_tick(self.next, self.interval_ms, self.settle_ms, now) {
                if self.until.is_some_and(|u| t > u) {
                    return None;
                }
                self.next = next;
                return Some(t);
            }
            // 中断の合図に早く気付けるよう、最長 1 秒ずつ待つ
            let wait = (self.next.ms() + self.settle_ms - now.ms()).clamp(1, 1000);
            std::thread::sleep(std::time::Duration::from_millis(wait as u64));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_tick_waits_for_settle_and_catches_up_to_the_latest_close() {
        let h = 3_600_000;
        let next = Timestamp(10 * h);
        let settle = 30_000;
        // 確定直後で、まだ settle が過ぎていない
        assert_eq!(due_tick(next, h, settle, Timestamp(10 * h + 29_999)), None);
        // settle を過ぎたらその確定時刻
        assert_eq!(
            due_tick(next, h, settle, Timestamp(10 * h + 30_000)),
            Some((Timestamp(10 * h), Timestamp(11 * h)))
        );
        // 3 本分遅れていたら最新の確定時刻だけを返す
        assert_eq!(
            due_tick(next, h, settle, Timestamp(13 * h + 40_000)),
            Some((Timestamp(13 * h), Timestamp(14 * h)))
        );
    }

    #[test]
    fn realtime_clock_stops_on_signal_and_after_until() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        let stop = Arc::new(AtomicBool::new(true));
        let mut c = RealtimeClock::new(
            crate::domain::Interval::Min1,
            Timestamp(0),
            None,
            std::time::Duration::ZERO,
            stop,
        );
        assert_eq!(c.next_tick(), None);
        // 過去の確定時刻は待たずに返り、until を過ぎたら終わる
        let mut c = RealtimeClock::new(
            crate::domain::Interval::Min1,
            Timestamp(60_000),
            Some(Timestamp(60_000)),
            std::time::Duration::ZERO,
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(c.next_tick(), None); // 現在は until より後なので、最新の確定時刻は until を過ぎている
    }
}
