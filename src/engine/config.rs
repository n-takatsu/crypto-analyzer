//! 実行（run）の設定。

use std::collections::HashMap;

use rust_decimal::Decimal;
use serde_json::json;

use crate::catalog::YieldKind;
use crate::domain::{Interval, TimeRange, fmt_dec};
use crate::execution::PriceModel;

/// 手数料の当て方（docs/architecture.md §4.2）。
#[derive(Debug, Clone, PartialEq)]
pub enum FeeMode {
    /// 各時点で有効だった `fee_schedules` を使う。`fee_exchange` が指定されれば、その取引所の手数料体系を当てる。
    Historical { fee_exchange: Option<String> },
    /// 全期間で一定の料率を使う。
    Fixed { maker: Decimal, taker: Decimal },
}

/// 約定価格モデルの設定（取引所単位の既定値とペアごとの上書き）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecModel {
    pub default: PriceModel,
    pub per_pair: HashMap<String, PriceModel>,
    /// 廃止発表後の売却に使う滑り率。
    pub delist_slippage_rate: Decimal,
}

impl ExecModel {
    pub fn for_pair(&self, pair: &str) -> PriceModel {
        self.per_pair.get(pair).copied().unwrap_or(self.default)
    }

    pub fn for_delist(&self, pair: &str) -> PriceModel {
        PriceModel {
            slippage_rate: self.delist_slippage_rate,
            ..self.for_pair(pair)
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let per: serde_json::Map<String, serde_json::Value> = self
            .per_pair
            .iter()
            .map(|(k, v)| (k.clone(), pm_json(v)))
            .collect();
        json!({
            "default": pm_json(&self.default),
            "per_pair": per,
            "delist_slippage_rate": fmt_dec(self.delist_slippage_rate),
        })
    }
}

fn pm_json(p: &PriceModel) -> serde_json::Value {
    json!({
        "half_spread_rate": fmt_dec(p.half_spread_rate),
        "slippage_rate": fmt_dec(p.slippage_rate),
    })
}

/// 利確分の移送（docs/architecture.md §9.4）。
#[derive(Debug, Clone, PartialEq)]
pub struct SweepConfig {
    pub base_capital_jpy: Decimal,
    pub threshold_jpy: Decimal,
    pub min_transfer_btc: Decimal,
    /// `external_wallet`（外部ウォレットへ送金）または `lending`（取引所の BTC 貸出に回す）。
    pub destination: String,
    /// 移送先のラベル。アドレスそのものは保存しない。
    pub destination_label: String,
}

impl SweepConfig {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "base_capital_jpy": fmt_dec(self.base_capital_jpy),
            "threshold_jpy": fmt_dec(self.threshold_jpy),
            "min_transfer_btc": fmt_dec(self.min_transfer_btc),
            "destination": self.destination,
            "destination_label": self.destination_label,
        })
    }
}

/// ロック期間中に戦略が売却・乗り換えを判断したときの扱い（docs/architecture.md §9.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnExit {
    /// ロック期間が終わるのを待って解除を申請する（途中解約はしない）。
    Request,
    /// 途中解約ができる条件なら、手数料を払って途中解約する。できなければ `Request` と同じ。
    EarlyExit,
}

impl OnExit {
    pub fn parse(s: &str) -> crate::Result<Self> {
        match s {
            "request" => Ok(OnExit::Request),
            "early_exit" => Ok(OnExit::EarlyExit),
            other => Err(crate::Error::Invalid(format!(
                "yield.on_exit は request か early_exit です: {other}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OnExit::Request => "request",
            OnExit::EarlyExit => "early_exit",
        }
    }
}

/// 利回りサービスの利用設定（`runs.yield_json`）。
#[derive(Debug, Clone, PartialEq)]
pub struct YieldConfig {
    /// 戦略が保有している銘柄を入れる種類。`None` なら保有中は使わない。
    pub holding_kind: Option<YieldKind>,
    /// 保有中に使う条件の名前（同じ銘柄・種類で複数ある場合に指定する）。
    pub holding_program: Option<String>,
    pub on_exit: OnExit,
    /// 利確分の移し先が `lending` のときに使う条件の名前。
    pub sweep_program: Option<String>,
}

impl YieldConfig {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "holding_kind": self.holding_kind.map(|k| k.as_str()),
            "holding_program": self.holding_program,
            "on_exit": self.on_exit.as_str(),
            "sweep_program": self.sweep_program,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunConfig {
    pub exchange: String,
    pub interval: Interval,
    /// 判断時刻（足の確定時刻）の範囲。
    pub range: TimeRange,
    pub watchlist: String,
    pub initial_jpy: Decimal,
    pub fee: FeeMode,
    pub exec_model: ExecModel,
    pub sweep: Option<SweepConfig>,
    /// 利回りサービスの利用設定。`None` なら使わない（移し先 `lending` は別に動く）。
    pub yield_cfg: Option<YieldConfig>,
    /// 比較基準（`hold:BTC` は必ず含める）。
    pub benchmarks: Vec<String>,
    pub split_role: Option<String>,
    pub note: Option<String>,
    pub code_version: Option<String>,
    /// 設定されているが未実装の機能（指定されていればエラーにする）。
    pub unsupported: Vec<String>,
    /// パラメータ総当たりの親の実行（`runs.parent_run_id`）。
    pub parent_run_id: Option<i64>,
}
