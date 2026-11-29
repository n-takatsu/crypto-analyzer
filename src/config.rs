//! 実行設定ファイル（TOML）の読み込み。
//!
//! 秘密情報は含めない。実際の設定は `*.local.toml`（.gitignore 済み）に置いてよい。

use std::collections::HashMap;

use serde::Deserialize;

use crate::domain::{Interval, TimeRange, Timestamp, parse_dec};
use crate::engine::{ExecModel, FeeMode, RunConfig, SweepConfig};
use crate::execution::PriceModel;
use crate::strategy::Strategy;
use crate::strategy::hold::HoldStrategy;
use crate::{Error, Result};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFile {
    pub run: RunSection,
    pub strategy: StrategySection,
    pub fees: FeeSection,
    pub exec_model: ExecModelSection,
    pub sweep: Option<SweepSection>,
    /// 以下は未実装。指定するとエラーになる。
    #[serde(rename = "yield")]
    pub yield_: Option<toml::Value>,
    pub scenario: Option<toml::Value>,
    pub event_rule: Option<toml::Value>,
    pub anomaly_rule: Option<toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSection {
    pub exchange: String,
    pub interval: String,
    pub from: String,
    pub to: String,
    pub watchlist: String,
    pub initial_jpy: String,
    #[serde(default)]
    pub benchmarks: Vec<String>,
    pub split_role: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategySection {
    pub name: String,
    pub asset: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeeSection {
    /// `historical` または `fixed`。
    pub mode: String,
    pub fee_exchange: Option<String>,
    pub maker_rate: Option<String>,
    pub taker_rate: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceModelSection {
    pub half_spread_rate: String,
    pub slippage_rate: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecModelSection {
    pub half_spread_rate: String,
    pub slippage_rate: String,
    pub delist_slippage_rate: String,
    #[serde(default)]
    pub pairs: HashMap<String, PriceModelSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepSection {
    pub base_capital_jpy: String,
    pub threshold_jpy: String,
    pub min_transfer_btc: String,
    pub destination: String,
    pub destination_label: String,
}

impl RunFile {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    pub fn to_run_config(&self, code_version: Option<String>) -> Result<RunConfig> {
        let r = &self.run;
        let range = TimeRange::new(Timestamp::parse(&r.from)?, Timestamp::parse(&r.to)?)?;
        let fee = match self.fees.mode.as_str() {
            "historical" => FeeMode::Historical {
                fee_exchange: self.fees.fee_exchange.clone(),
            },
            "fixed" => FeeMode::Fixed {
                maker: parse_dec(self.fees.maker_rate.as_deref().ok_or_else(|| {
                    Error::Invalid("fees.mode = \"fixed\" には maker_rate が必要です".into())
                })?)?,
                taker: parse_dec(self.fees.taker_rate.as_deref().ok_or_else(|| {
                    Error::Invalid("fees.mode = \"fixed\" には taker_rate が必要です".into())
                })?)?,
            },
            m => return Err(Error::Invalid(format!("未対応の手数料モードです: {m}"))),
        };
        let em = &self.exec_model;
        let mut per_pair = HashMap::new();
        for (pair, p) in &em.pairs {
            per_pair.insert(
                pair.clone(),
                PriceModel {
                    half_spread_rate: parse_dec(&p.half_spread_rate)?,
                    slippage_rate: parse_dec(&p.slippage_rate)?,
                },
            );
        }
        let exec_model = ExecModel {
            default: PriceModel {
                half_spread_rate: parse_dec(&em.half_spread_rate)?,
                slippage_rate: parse_dec(&em.slippage_rate)?,
            },
            per_pair,
            delist_slippage_rate: parse_dec(&em.delist_slippage_rate)?,
        };
        let sweep = self
            .sweep
            .as_ref()
            .map(|s| -> Result<SweepConfig> {
                Ok(SweepConfig {
                    base_capital_jpy: parse_dec(&s.base_capital_jpy)?,
                    threshold_jpy: parse_dec(&s.threshold_jpy)?,
                    min_transfer_btc: parse_dec(&s.min_transfer_btc)?,
                    destination: s.destination.clone(),
                    destination_label: s.destination_label.clone(),
                })
            })
            .transpose()?;
        let mut unsupported = Vec::new();
        if self.yield_.is_some() {
            unsupported.push("yield（利回りサービス、#5）".to_string());
        }
        if self.scenario.is_some() {
            unsupported.push("scenario（ストレスシナリオ）".to_string());
        }
        if self.event_rule.is_some() {
            unsupported.push("event_rule（予定イベントのルール）".to_string());
        }
        if self.anomaly_rule.is_some() {
            unsupported.push("anomaly_rule（異常な値動きの検出）".to_string());
        }
        Ok(RunConfig {
            exchange: r.exchange.clone(),
            interval: Interval::parse(&r.interval)?,
            range,
            watchlist: r.watchlist.clone(),
            initial_jpy: parse_dec(&r.initial_jpy)?,
            fee,
            exec_model,
            sweep,
            benchmarks: r.benchmarks.clone(),
            split_role: r.split_role.clone(),
            note: r.note.clone(),
            code_version,
            unsupported,
        })
    }

    pub fn build_strategy(&self) -> Result<Box<dyn Strategy>> {
        match self.strategy.name.as_str() {
            "hold" => {
                let asset = self.strategy.asset.as_deref().ok_or_else(|| {
                    Error::Invalid("strategy.name = \"hold\" には asset が必要です".into())
                })?;
                Ok(Box::new(HoldStrategy::new(asset)))
            }
            other => Err(Error::Unsupported(format!("戦略 {other}"))),
        }
    }
}
