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
