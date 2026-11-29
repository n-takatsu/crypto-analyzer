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
        validate_exec_model(&exec_model)?;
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

/// 約定コストの設定を検証する。コストは負にできず、売りの約定価格が 0 以下になる合計も認めない。
fn validate_price_model(field: &str, p: &PriceModel) -> Result<()> {
    if p.half_spread_rate < rust_decimal::Decimal::ZERO {
        return Err(Error::Invalid(format!(
            "{field}.half_spread_rate は 0 以上にしてください（{}）",
            p.half_spread_rate
        )));
    }
    if p.slippage_rate < rust_decimal::Decimal::ZERO {
        return Err(Error::Invalid(format!(
            "{field}.slippage_rate は 0 以上にしてください（{}）",
            p.slippage_rate
        )));
    }
    if p.cost_rate() >= rust_decimal::Decimal::ONE {
        return Err(Error::Invalid(format!(
            "{field} の half_spread_rate と slippage_rate の合計は 1 未満にしてください（合計 {}。売りの約定価格が 0 以下になります）",
            p.cost_rate()
        )));
    }
    Ok(())
}

/// 既定値・ペアごとの設定・廃止発表後の滑り率を適用した後のモデルをそれぞれ検証する。
pub fn validate_exec_model(m: &ExecModel) -> Result<()> {
    validate_price_model("exec_model", &m.default)?;
    // ペア名を介さずに既定の廃止用モデルを組み立てる（同名のペア設定に隠されないように）
    validate_price_model(
        "exec_model（delist_slippage_rate 適用時）",
        &PriceModel {
            slippage_rate: m.delist_slippage_rate,
            ..m.default
        },
    )?;
    let mut pairs: Vec<&String> = m.per_pair.keys().collect();
    pairs.sort();
    for pair in pairs {
        validate_price_model(&format!("exec_model.pairs.{pair}"), &m.for_pair(pair))?;
        validate_price_model(
            &format!("exec_model.pairs.{pair}（delist_slippage_rate 適用時）"),
            &m.for_delist(pair),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-01"
to = "2024-02-01"
watchlist = "main"
initial_jpy = "50000"

[strategy]
name = "hold"
asset = "BTC"

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"
"#;

    #[test]
    fn valid_config() {
        let f = RunFile::parse(BASE).unwrap();
        assert!(f.to_run_config(None).is_ok());
    }

    #[test]
    fn rejects_negative_or_too_large_costs() {
        let neg = BASE.replace(
            r#"half_spread_rate = "0.0005""#,
            r#"half_spread_rate = "-0.01""#,
        );
        let e = RunFile::parse(&neg)
            .unwrap()
            .to_run_config(None)
            .unwrap_err();
        assert!(e.to_string().contains("exec_model.half_spread_rate"), "{e}");

        let big = BASE.replace(
            r#"delist_slippage_rate = "0.02""#,
            r#"delist_slippage_rate = "1""#,
        );
        let e = RunFile::parse(&big)
            .unwrap()
            .to_run_config(None)
            .unwrap_err();
        assert!(e.to_string().contains("delist_slippage_rate"), "{e}");

        let pair = format!(
            "{BASE}\n[exec_model.pairs.eth_jpy]\nhalf_spread_rate = \"0.001\"\nslippage_rate = \"-0.5\"\n"
        );
        let e = RunFile::parse(&pair)
            .unwrap()
            .to_run_config(None)
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("exec_model.pairs.eth_jpy.slippage_rate"),
            "{e}"
        );
    }

    #[test]
    fn default_delist_model_is_validated_even_if_a_pair_has_the_same_name() {
        let text = BASE
            .replace(
                r#"half_spread_rate = "0.0005""#,
                r#"half_spread_rate = "0.6""#,
            )
            .replace(r#"slippage_rate = "0.0005""#, r#"slippage_rate = "0.1""#)
            .replace(
                r#"delist_slippage_rate = "0.02""#,
                r#"delist_slippage_rate = "0.5""#,
            )
            + "\n[exec_model.pairs.__default__]\nhalf_spread_rate = \"0.1\"\nslippage_rate = \"0.1\"\n";
        let e = RunFile::parse(&text)
            .unwrap()
            .to_run_config(None)
            .unwrap_err();
        assert!(e.to_string().contains("delist_slippage_rate"), "{e}");
    }

    #[test]
    fn unsupported_sections_are_reported() {
        let y = format!("{BASE}\n[yield]\nkind = \"lending\"\n");
        let cfg = RunFile::parse(&y).unwrap().to_run_config(None).unwrap();
        assert_eq!(cfg.unsupported.len(), 1);
    }
}
