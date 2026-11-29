//! 戦略の trait と、戦略に渡す読み取り専用のデータ（docs/architecture.md §5.2、§5.3）。
//!
//! 戦略は「何を持ちたいか」とその根拠だけを返す。数量・注文・手数料の計算は執行側が行う。

pub mod hold;
pub mod momentum;

use std::collections::HashMap;

use rust_decimal::Decimal;

use crate::catalog::{FeeRate, YieldProgram};
use crate::domain::{Asset, Candle, Timestamp};

/// 判断時刻 `now` までに確定した足と、購入対象にできる銘柄だけを見せる。
pub struct MarketView<'a> {
    now: Timestamp,
    universe: &'a [Asset],
    candles: HashMap<&'a str, &'a [Candle]>,
}

impl<'a> MarketView<'a> {
    /// engine が作る。`candles` には `now` 以前に確定した足だけを渡すこと。
    pub fn new(
        now: Timestamp,
        universe: &'a [Asset],
        candles: HashMap<&'a str, &'a [Candle]>,
    ) -> Self {
        MarketView {
            now,
            universe,
            candles,
        }
    }

    pub fn now(&self) -> Timestamp {
        self.now
    }

    pub fn universe(&self) -> &[Asset] {
        self.universe
    }

    /// 確定済みの足のうち最新の最大 n 本（古い順）。
    pub fn recent(&self, asset: &str, n: usize) -> &[Candle] {
        let s = self.candles.get(asset).copied().unwrap_or(&[]);
        &s[s.len().saturating_sub(n)..]
    }

    pub fn last_close(&self, asset: &str) -> Option<Decimal> {
        self.recent(asset, 1).first().map(|c| c.close)
    }
}

/// 戦略に見せる保有状態。
#[derive(Debug, Clone, PartialEq)]
pub struct HoldingView {
    /// 主な保有銘柄（端数を除き評価額が最大の 1 銘柄）。なければ JPY 待機。
    pub asset: Option<Asset>,
    /// 保有銘柄が利回りサービス中の場合、いま解除を申請したときに売却可能になる見込みの時刻
    /// （申請済みならその時刻）。利回りサービス中でなければ `None`。
    pub locked_until: Option<Timestamp>,
}

/// 判断時点のコスト情報。
#[derive(Debug, Clone)]
pub struct CostView {
    /// 銘柄ごとの手数料（その時点で有効なもの）。
    pub fees: HashMap<Asset, FeeRate>,
    /// 銘柄ごとの想定コスト率（半スプレッド＋滑り）。
    pub spread_rates: HashMap<Asset, Decimal>,
    /// 保有中に使う設定の利回りサービスがあれば、銘柄ごとのその時点の条件。
    pub yields: HashMap<Asset, YieldProgram>,
}

/// 目標の保有状態。
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// JPY で待機。
    Cash,
    /// その銘柄を全額で保有。`use_yield` が false なら利回りサービスに入れない。
    /// true でも、実際に使うかは実行設定 `[yield]` で決まる（指定がなければ使わない）。
    Hold { asset: Asset, use_yield: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub target: Target,
    /// 各銘柄の指標値。`decisions.scores_json` に保存する。
    pub scores: serde_json::Value,
    pub reason: String,
}

pub trait Strategy {
    fn name(&self) -> &str;
    /// `runs.params_json` に保存するパラメータ。
    fn params(&self) -> serde_json::Value;
    /// 判断に必要な確定済みの足の本数。対象銘柄の判定と、データの読み込み範囲に使う。
    fn warmup_bars(&self) -> usize {
        1
    }
    fn decide(&mut self, market: &MarketView, holding: &HoldingView, costs: &CostView) -> Decision;
}
