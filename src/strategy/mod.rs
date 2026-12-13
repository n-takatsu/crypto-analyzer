//! 戦略の trait と、戦略に渡す読み取り専用のデータ（docs/architecture.md §5.2、§5.3）。
//!
//! 戦略は「何を持ちたいか」とその根拠だけを返す。数量・注文・手数料の計算は執行側が行う。

pub mod accumulate;
pub mod bollinger;
pub mod breakout;
pub mod hold;
pub mod ma_cross;
pub mod mean_reversion;
pub mod momentum;
pub mod phased;
pub mod rsi;
pub mod signal;
pub mod ts_momentum;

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
    /// 積立（#22）。各銘柄を指定した金額（円）だけ買い増し、売らない。空なら何も買わない。
    /// 銘柄の保有は売らずに残す（廃止に伴う強制換金は engine が行う）。
    Accumulate { buys: Vec<(Asset, Decimal)> },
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
    /// いまの判断に必要な確定済みの足の本数。購入対象の判定・デモで待つ本数に使う
    /// （データの読み込み範囲は `warmup_bars`）。段階の切替（#23）では、いまの段階の本数になる。
    fn decision_bars(&self) -> usize {
        self.warmup_bars()
    }
    /// 期間ごとの入金の予定（積立だけが持つ）。`Some` なら engine が期間ごとに入金を記録する。
    fn deposit_plan(&self) -> Option<accumulate::DepositPlan> {
        None
    }
    /// 入金を数え始める時刻を知らせる（engine が実行の最初の判断時刻の前に呼ぶ。積立だけが使う）。
    /// バックテストは実行の期間の開始時刻、デモは最初の判断時刻。購入の進み具合もここで初めからにする。
    fn set_deposit_origin(&mut self, _origin: Timestamp) {}
    /// 期間の番号 `period` より前の、まだ買っていない期間の購入を見送る（積立だけが使う）。
    /// デモを再開したとき、中断中に始まった期間の分をまとめて買わないために engine が呼ぶ（#17）。
    fn skip_periods_before(&mut self, _period: i64) {}
    /// `Target::Accumulate` で指定した銘柄の買いで使った金額（手数料込み。約定しなければ 0）を知らせる
    /// （積立だけが使う）。
    fn on_buy_result(&mut self, _asset: &str, _spent_jpy: Decimal) {}
    /// 判断の間に持ち越す内部の状態（デモの再開に使う、#17）。状態を持たない戦略は `null`。
    fn state(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    /// `state` で保存した状態を戻す（デモの再開、#17）。形が合わなければエラー。
    fn restore_state(&mut self, _state: &serde_json::Value) -> crate::Result<()> {
        Ok(())
    }
    /// 段階の切替（#23）を持つ戦略だけが返す。いまの段階の番号（0 から）と戦略の名前。
    fn current_phase(&self) -> Option<(usize, String)> {
        None
    }
    /// 次の段階への切替の予定（段階の切替を持つ戦略だけが返す）。
    fn next_switch(&self) -> Option<phased::SwitchRule> {
        None
    }
    /// 次の段階へ切り替える（engine が予定日の後の判断時刻で、延期の条件を見てから呼ぶ）。
    fn switch_phase(&mut self) {}
    /// 段階の切替で入金をやめることがあるか（一括購入の比較基準は入金の予定の全額で始めるため、組み合わせない）。
    fn deposits_may_stop(&self) -> bool {
        false
    }
    fn decide(&mut self, market: &MarketView, holding: &HoldingView, costs: &CostView) -> Decision;
}

/// パラメータで決まる戦略（パラメータ総当たり・複数パターンの比較で使う）。
#[derive(Debug, Clone, PartialEq)]
pub enum StrategyParams {
    Momentum(momentum::MomentumParams),
    MeanReversion(mean_reversion::MeanReversionParams),
    MaCross(ma_cross::MaCrossParams),
    Breakout(breakout::BreakoutParams),
    TsMomentum(ts_momentum::TsMomentumParams),
    Rsi(rsi::RsiParams),
    Bollinger(bollinger::BollingerParams),
}

impl StrategyParams {
    pub fn name(&self) -> &'static str {
        match self {
            StrategyParams::Momentum(_) => "momentum_rotation",
            StrategyParams::MeanReversion(_) => "mean_reversion",
            StrategyParams::MaCross(_) => "ma_cross",
            StrategyParams::Breakout(_) => "breakout",
            StrategyParams::TsMomentum(_) => "ts_momentum",
            StrategyParams::Rsi(_) => "rsi_reversion",
            StrategyParams::Bollinger(_) => "bollinger_reversion",
        }
    }

    pub fn build(&self) -> crate::Result<Box<dyn Strategy>> {
        Ok(match self {
            StrategyParams::Momentum(p) => Box::new(momentum::MomentumRotation::new(p.clone())?),
            StrategyParams::MeanReversion(p) => {
                Box::new(mean_reversion::MeanReversion::new(p.clone())?)
            }
            StrategyParams::MaCross(p) => Box::new(ma_cross::MaCross::new(p.clone())?),
            StrategyParams::Breakout(p) => Box::new(breakout::Breakout::new(p.clone())?),
            StrategyParams::TsMomentum(p) => Box::new(ts_momentum::TsMomentum::new(p.clone())?),
            StrategyParams::Rsi(p) => Box::new(rsi::RsiReversion::new(p.clone())?),
            StrategyParams::Bollinger(p) => {
                Box::new(bollinger::BollingerReversion::new(p.clone())?)
            }
        })
    }

    /// `runs.params_json` と同じ形のパラメータ。
    pub fn to_json(&self) -> crate::Result<serde_json::Value> {
        Ok(self.build()?.params())
    }
}
