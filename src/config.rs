//! 実行設定ファイル（TOML）の読み込み。
//!
//! 秘密情報は含めない。実際の設定は `*.local.toml`（.gitignore 済み）に置いてよい。

use std::collections::HashMap;

use serde::Deserialize;

use rust_decimal::Decimal;

use crate::catalog::YieldKind;
use crate::domain::{Interval, TimeRange, Timestamp, parse_dec};
use crate::engine::{
    AnomalyRule, EventRule, EventRuleMode, ExchangeHaircut, ExecModel, FeeMode, OnExit, RunConfig,
    ScenarioConfig, ScheduledDeposit, SweepConfig, TaxConfig, YieldConfig,
};
use crate::execution::PriceModel;
use crate::strategy::Strategy;
use crate::strategy::StrategyParams;
use crate::strategy::accumulate::{Accumulate, AccumulateParams, Period};
use crate::strategy::hold::HoldStrategy;
use crate::strategy::mean_reversion::{HoldBasis, MeanReversion, MeanReversionParams};
use crate::strategy::momentum::{MomentumParams, MomentumRotation};
use crate::strategy::phased::{DepositsAfter, Phase, Phased, Postpone, PostponeMode};
use crate::{Error, Result};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFile {
    pub run: RunSection,
    pub strategy: StrategySection,
    pub fees: FeeSection,
    pub exec_model: ExecModelSection,
    pub sweep: Option<SweepSection>,
    /// `grid` コマンドでのみ使う
    pub grid: Option<GridSection>,
    pub split: Option<SplitSection>,
    #[serde(rename = "yield")]
    pub yield_: Option<YieldSection>,
    /// 予定イベントのルール（docs/architecture.md §13.2）
    pub event_rule: Option<EventRuleSection>,
    /// 異常な値動きの検出（docs/architecture.md §13.3）
    pub anomaly_rule: Option<AnomalyRuleSection>,
    /// 税額の見込みに使う税率（#22。期間ごとの税率は #23）
    pub tax: Option<TaxSection>,
    /// 段階の切替（#23）。`[strategy]` が最初の段階で、ここに開始日の順に次の段階を並べる
    #[serde(default)]
    pub phases: Vec<PhaseSection>,
    /// ストレスシナリオ（#15、docs/architecture.md §9.6。バックテストのみ）
    pub scenario: Option<ScenarioSection>,
    /// 評価分析（ウォークフォワード、#20）。`evaluate` コマンドでのみ使う（候補は `[grid]`）
    pub walk_forward: Option<WalkForwardSection>,
}

/// 評価分析（#20）の条件。評価の基準は利用者が決める。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalkForwardSection {
    /// 評価する期間（JST の日付か RFC 3339）。省略すると、BTC と銘柄リストの足がそろう最大の期間
    pub from: Option<String>,
    pub to: Option<String>,
    /// 探索用・確認用の期間の長さと、窓をずらす幅（日）。ずらす幅の既定は確認用の期間の長さ
    pub train_days: i64,
    pub test_days: i64,
    pub step_days: Option<i64>,
    /// 評価の基準: `return`（損益率が最大）か `return_per_drawdown`（損益率 ÷ 最大ドローダウンが最大）
    pub criterion: String,
    /// 選ぶ条件: 最大ドローダウンがこの比率以下（省略すると条件なし）
    pub max_drawdown: Option<String>,
}

/// ストレスシナリオ（#15）。損失率は利用者が決める仮定の値（比率。10 進文字列）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioSection {
    /// 廃止時の換金割引: 廃止発表後の売却・強制換金の価格を、この比率だけ下げる
    pub delist_haircut: Option<String>,
    /// 取引所内資産の毀損
    pub exchange_haircut: Option<ExchangeHaircutSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeHaircutSection {
    /// 毀損の時刻（JST の日付か RFC 3339）。この時刻以後の最初の判断時刻に当てる
    pub at: String,
    /// 取引所内の資産（JPY・売却可能な保有・保全される利回りサービス中の保有）の損失率
    pub rate: String,
    /// 保全されない利回りサービス中の保有（貸出中など）の損失率。省略時は rate と同じ
    pub unprotected_rate: Option<String>,
}

/// 税額の見込み（#22）。税率は利用者が決める（本ツールは決め打ちの税率を持たない）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaxSection {
    /// 売却益にかかる税率（比率。10 進文字列）。`periods` を使うときは、最初の期間より前に使う税率
    pub rate: String,
    /// 税率の変更（#23）。`from`（JST の日付か RFC 3339）から後の売却・評価にその税率を使う
    #[serde(default)]
    pub periods: Vec<TaxPeriodSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaxPeriodSection {
    pub from: String,
    pub rate: String,
}

/// 段階（#23）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseSection {
    /// 開始日（JST の日付か RFC 3339）。この時刻以降の最初の判断時刻で切り替える
    pub from: String,
    /// 切替の後の入金: `stop`（既定）または `continue`
    pub deposits: Option<String>,
    pub strategy: StrategySection,
    pub postpone: Option<PostponeSection>,
}

/// 切替の延期の条件（#23）。延期の仕方（`mode`）は省略できない（無期限の延期を既定にしない）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostponeSection {
    /// 予定日の時点の含み損の比率（含み損 ÷ 取得価額）がこの値以上なら延期する（10 進文字列）
    pub max_unrealized_loss: String,
    /// `until`（日時指定）または `indefinite`（無期限）
    pub mode: String,
    pub until: Option<String>,
    /// `until` で、延期先でも条件に当たれば同じ長さだけ延期を重ねるか（既定 false）
    pub recheck: Option<bool>,
}

/// 積立で買う銘柄と配分比率。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetWeightSection {
    pub asset: String,
    pub weight: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventRuleSection {
    pub categories: Vec<String>,
    pub pre_hours: u32,
    pub post_hours: u32,
    /// `no_trade`（既定）または `exclude_from_signal`
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnomalyRuleSection {
    pub lookback: usize,
    /// 倍数（10 進文字列。例: "3.0"）
    pub multiplier: String,
    /// `skip_once`（既定。現在はこれだけ）
    pub action: Option<String>,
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
    /// 日付と額を指定した入金の予定（`[[run.deposits]]`、#109）
    #[serde(default)]
    pub deposits: Vec<DepositSection>,
}

/// 入金の予定の 1 行（#109）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepositSection {
    /// 入金する日（JST の日付か RFC 3339）。この時刻以後の最初の判断時刻に入金する
    pub at: String,
    /// 入金の額（円）
    pub jpy: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategySection {
    pub name: String,
    /// `hold` の対象銘柄
    pub asset: Option<String>,
    /// `momentum_rotation` のパラメータ
    pub lookback: Option<usize>,
    pub switch_threshold: Option<String>,
    pub min_return: Option<String>,
    pub cost_aware: Option<bool>,
    /// `mean_reversion` のパラメータ（`lookback` も使う）
    pub entry_drop: Option<String>,
    pub max_hold_bars: Option<usize>,
    /// 保有の上限の数え方: `bars`（時間。既定）か `decisions`（判断の回数）（#27）
    pub hold_basis: Option<String>,
    /// `accumulate` のパラメータ（`lookback` も使う。銘柄は `asset` か `targets`）
    /// 期間: `weekly`（JST の月曜 0 時で区切る）または `days`（`period_days` 日ごと、期間の開始日から数える）
    pub period: Option<String>,
    pub period_days: Option<u32>,
    /// 期間ごとの予算（円）
    pub budget_jpy: Option<String>,
    #[serde(default)]
    pub targets: Vec<TargetWeightSection>,
    /// 直近 lookback 本でこの比率以上上がっていれば、その判断時刻は見送る
    pub delay_rise: Option<String>,
    /// 最新の終値が直近 lookback 本の平均を下回れば前倒しで買う（既定 false）
    pub buy_below_mean: Option<bool>,
}

/// パラメータ総当たり（`grid` コマンド）の候補値。省略した項目は `[strategy]` の値を使う。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GridSection {
    #[serde(default)]
    pub lookback: Vec<usize>,
    #[serde(default)]
    pub switch_threshold: Vec<String>,
    #[serde(default)]
    pub min_return: Vec<String>,
    #[serde(default)]
    pub cost_aware: Vec<bool>,
    #[serde(default)]
    pub entry_drop: Vec<String>,
    #[serde(default)]
    pub max_hold_bars: Vec<usize>,
}

/// 探索用（train）と確認用（test）の期間。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitSection {
    pub train_from: String,
    pub train_to: String,
    pub test_from: Option<String>,
    pub test_to: Option<String>,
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

/// 利回りサービスの利用設定（docs/architecture.md §9.3）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YieldSection {
    /// 保有中の銘柄を入れる種類（`staking` / `lending`）。省略すると保有中は使わない
    pub holding_kind: Option<String>,
    pub holding_program: Option<String>,
    /// `request`（既定）または `early_exit`
    pub on_exit: Option<String>,
    /// 利確分の移し先が `lending` のときに使う条件の名前
    pub sweep_program: Option<String>,
}

impl StrategySection {
    /// 戦略を組み立てる。`interval` と `from` は積立の期間の起点に使う（実行の設定の値）。
    pub fn build(&self, interval: Interval, from: Timestamp) -> Result<Box<dyn Strategy>> {
        match self.name.as_str() {
            "hold" => {
                let asset = self.asset.as_deref().ok_or_else(|| {
                    Error::Invalid("strategy.name = \"hold\" には asset が必要です".into())
                })?;
                Ok(Box::new(HoldStrategy::new(asset)))
            }
            "momentum_rotation" => Ok(Box::new(MomentumRotation::new(self.momentum_params()?)?)),
            "mean_reversion" => Ok(Box::new(MeanReversion::new(
                self.mean_reversion_params(interval)?,
            )?)),
            "accumulate" => Ok(Box::new(Accumulate::new(
                self.accumulate_params()?,
                interval,
                from,
            )?)),
            other => Err(Error::Unsupported(format!("戦略 {other}"))),
        }
    }

    /// `[strategy]` のモメンタム・ローテーションのパラメータ（省略時の既定: min_return = 0、cost_aware = true）。
    pub fn momentum_params(&self) -> Result<MomentumParams> {
        let s = self;
        let p = MomentumParams {
            lookback: s.lookback.ok_or_else(|| {
                Error::Invalid(
                    "strategy.name = \"momentum_rotation\" には lookback が必要です".into(),
                )
            })?,
            switch_threshold: parse_dec(s.switch_threshold.as_deref().ok_or_else(|| {
                Error::Invalid(
                    "strategy.name = \"momentum_rotation\" には switch_threshold が必要です".into(),
                )
            })?)?,
            min_return: parse_dec(s.min_return.as_deref().unwrap_or("0"))?,
            cost_aware: s.cost_aware.unwrap_or(true),
        };
        p.validate()?;
        Ok(p)
    }

    /// `[strategy]` の積立のパラメータ（#22）。N 日ごとの期間の起点は、実行の期間の開始日にする。
    pub fn accumulate_params(&self) -> Result<AccumulateParams> {
        let s = self;
        let need = |what: &str| {
            Error::Invalid(format!(
                "strategy.name = \"accumulate\" には {what} が必要です"
            ))
        };
        let period = match s.period.as_deref().ok_or_else(|| need("period"))? {
            "weekly" => {
                if s.period_days.is_some() {
                    return Err(Error::Invalid(
                        "period = \"weekly\" では period_days は使えません".into(),
                    ));
                }
                Period::Weekly
            }
            "days" => Period::Days {
                days: s
                    .period_days
                    .ok_or_else(|| need("period_days（period = \"days\" のとき）"))?,
                anchor_day: 0, // Accumulate::new で実行の期間の開始日にする
            },
            other => {
                return Err(Error::Invalid(format!(
                    "strategy.period は weekly か days です: {other}"
                )));
            }
        };
        let targets = match (&s.asset, s.targets.is_empty()) {
            (Some(a), true) => vec![(a.to_uppercase(), Decimal::ONE)],
            (None, false) => s
                .targets
                .iter()
                .map(|t| Ok((t.asset.to_uppercase(), parse_dec(&t.weight)?)))
                .collect::<Result<Vec<_>>>()?,
            (Some(_), false) => {
                return Err(Error::Invalid(
                    "積立の銘柄は asset か targets のどちらか一方で指定してください".into(),
                ));
            }
            (None, true) => return Err(need("asset または targets")),
        };
        let p = AccumulateParams {
            period,
            budget_jpy: parse_dec(s.budget_jpy.as_deref().ok_or_else(|| need("budget_jpy"))?)?,
            targets,
            lookback: s.lookback.ok_or_else(|| need("lookback"))?,
            delay_rise: s.delay_rise.as_deref().map(parse_dec).transpose()?,
            buy_below_mean: s.buy_below_mean.unwrap_or(false),
        };
        p.validate()?;
        Ok(p)
    }

    pub fn mean_reversion_params(&self, interval: Interval) -> Result<MeanReversionParams> {
        let s = self;
        let p = MeanReversionParams {
            lookback: s.lookback.ok_or_else(|| {
                Error::Invalid("strategy.name = \"mean_reversion\" には lookback が必要です".into())
            })?,
            entry_drop: parse_dec(s.entry_drop.as_deref().ok_or_else(|| {
                Error::Invalid(
                    "strategy.name = \"mean_reversion\" には entry_drop が必要です".into(),
                )
            })?)?,
            max_hold_bars: s.max_hold_bars.unwrap_or(0),
            hold_basis: s.hold_basis()?,
            interval,
        };
        p.validate()?;
        Ok(p)
    }

    fn hold_basis(&self) -> Result<HoldBasis> {
        self.hold_basis
            .as_deref()
            .map_or(Ok(HoldBasis::Bars), HoldBasis::parse)
    }
}

impl PostponeSection {
    fn to_postpone(&self, what: &str) -> Result<Postpone> {
        let mode = match self.mode.as_str() {
            "until" => PostponeMode::Until {
                until: Timestamp::parse(self.until.as_deref().ok_or_else(|| {
                    Error::Invalid(format!(
                        "{what}.postpone の mode = \"until\" には until が必要です"
                    ))
                })?)?,
                recheck: self.recheck.unwrap_or(false),
            },
            "indefinite" => {
                if self.until.is_some() || self.recheck.is_some() {
                    return Err(Error::Invalid(format!(
                        "{what}.postpone の mode = \"indefinite\" では until・recheck は使えません"
                    )));
                }
                PostponeMode::Indefinite
            }
            other => {
                return Err(Error::Invalid(format!(
                    "{what}.postpone.mode は until か indefinite です: {other}"
                )));
            }
        };
        Ok(Postpone {
            max_unrealized_loss: parse_dec(&self.max_unrealized_loss)?,
            mode,
        })
    }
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
        if let Some(s) = &sweep
            && !matches!(s.destination.as_str(), "external_wallet" | "lending")
        {
            return Err(Error::Invalid(format!(
                "sweep.destination は external_wallet か lending です: {}",
                s.destination
            )));
        }
        let yield_cfg = self
            .yield_
            .as_ref()
            .map(|y| -> Result<YieldConfig> {
                Ok(YieldConfig {
                    holding_kind: y
                        .holding_kind
                        .as_deref()
                        .map(YieldKind::parse)
                        .transpose()?,
                    holding_program: y.holding_program.clone(),
                    on_exit: OnExit::parse(y.on_exit.as_deref().unwrap_or("request"))?,
                    sweep_program: y.sweep_program.clone(),
                })
            })
            .transpose()?;
        let unsupported = Vec::new();
        let scenario = self
            .scenario
            .as_ref()
            .map(|sc| -> Result<ScenarioConfig> {
                let c = ScenarioConfig {
                    delist_haircut: sc.delist_haircut.as_deref().map(parse_dec).transpose()?,
                    exchange_haircut: sc
                        .exchange_haircut
                        .as_ref()
                        .map(|h| -> Result<ExchangeHaircut> {
                            let rate = parse_dec(&h.rate)?;
                            Ok(ExchangeHaircut {
                                at: Timestamp::parse(&h.at)?,
                                rate,
                                unprotected_rate: h
                                    .unprotected_rate
                                    .as_deref()
                                    .map(parse_dec)
                                    .transpose()?
                                    .unwrap_or(rate),
                            })
                        })
                        .transpose()?,
                };
                c.validate(&exec_model, &range)?;
                Ok(c)
            })
            .transpose()?;
        let event_rule = self
            .event_rule
            .as_ref()
            .map(|e| -> Result<EventRule> {
                let rule = EventRule {
                    categories: e.categories.clone(),
                    pre_hours: e.pre_hours,
                    post_hours: e.post_hours,
                    mode: EventRuleMode::parse(e.mode.as_deref().unwrap_or("no_trade"))?,
                };
                rule.validate()?;
                Ok(rule)
            })
            .transpose()?;
        let anomaly_rule = self
            .anomaly_rule
            .as_ref()
            .map(|a| -> Result<AnomalyRule> {
                match a.action.as_deref().unwrap_or("skip_once") {
                    "skip_once" => {}
                    other => {
                        return Err(Error::Invalid(format!(
                            "anomaly_rule.action は skip_once だけに対応しています: {other}"
                        )));
                    }
                }
                let rule = AnomalyRule {
                    lookback: a.lookback,
                    multiplier: parse_dec(&a.multiplier)?,
                };
                rule.validate()?;
                Ok(rule)
            })
            .transpose()?;
        let deposits = r
            .deposits
            .iter()
            .map(|d| {
                Ok(ScheduledDeposit {
                    at: Timestamp::parse(&d.at)?,
                    jpy: parse_dec(&d.jpy)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        ScheduledDeposit::validate_all(&deposits, &range)?;
        Ok(RunConfig {
            exchange: r.exchange.clone(),
            interval: Interval::parse(&r.interval)?,
            range,
            watchlist: r.watchlist.clone(),
            initial_jpy: parse_dec(&r.initial_jpy)?,
            fee,
            exec_model,
            sweep,
            yield_cfg,
            benchmarks: r.benchmarks.clone(),
            split_role: r.split_role.clone(),
            note: r.note.clone(),
            code_version,
            unsupported,
            parent_run_id: None,
            event_rule,
            anomaly_rule,
            tax: self
                .tax
                .as_ref()
                .map(|t| -> Result<TaxConfig> {
                    let c = TaxConfig {
                        rate: parse_dec(&t.rate)?,
                        periods: t
                            .periods
                            .iter()
                            .map(|p| Ok((Timestamp::parse(&p.from)?, parse_dec(&p.rate)?)))
                            .collect::<Result<_>>()?,
                    };
                    c.validate()?;
                    Ok(c)
                })
                .transpose()?,
            scenario,
            deposits,
        })
    }

    pub fn build_strategy(&self) -> Result<Box<dyn Strategy>> {
        let interval = Interval::parse(&self.run.interval)?;
        let from = Timestamp::parse(&self.run.from)?;
        let first = self.strategy.build(interval, from)?;
        if self.phases.is_empty() {
            return Ok(first);
        }
        let mut phases = vec![Phase {
            from: None,
            strategy: first,
            postpone: None,
            deposits: DepositsAfter::Stop,
        }];
        for (i, p) in self.phases.iter().enumerate() {
            let what = format!("phases[{i}]");
            phases.push(Phase {
                from: Some(Timestamp::parse(&p.from)?),
                strategy: p.strategy.build(interval, from)?,
                postpone: p
                    .postpone
                    .as_ref()
                    .map(|pp| pp.to_postpone(&what))
                    .transpose()?,
                deposits: match p.deposits.as_deref().unwrap_or("stop") {
                    "stop" => DepositsAfter::Stop,
                    "continue" => DepositsAfter::Continue,
                    other => {
                        return Err(Error::Invalid(format!(
                            "{what}.deposits は stop か continue です: {other}"
                        )));
                    }
                },
            });
        }
        Ok(Box::new(Phased::new(phases)?))
    }

    pub fn momentum_params(&self) -> Result<MomentumParams> {
        self.strategy.momentum_params()
    }

    pub fn accumulate_params(&self) -> Result<AccumulateParams> {
        self.strategy.accumulate_params()
    }

    pub fn mean_reversion_params(&self) -> Result<MeanReversionParams> {
        self.strategy
            .mean_reversion_params(Interval::parse(&self.run.interval)?)
    }

    /// パラメータで決まる戦略（`hold` は対象外）。
    pub fn strategy_params(&self) -> Result<StrategyParams> {
        if !self.phases.is_empty() {
            return Err(Error::Unsupported(
                "段階の切替（[[phases]]）はパラメータ総当たりに使えません".into(),
            ));
        }
        match self.strategy.name.as_str() {
            "momentum_rotation" => Ok(StrategyParams::Momentum(self.momentum_params()?)),
            "mean_reversion" => Ok(StrategyParams::MeanReversion(self.mean_reversion_params()?)),
            other => Err(Error::Unsupported(format!(
                "パラメータで決まる戦略ではありません: {other}"
            ))),
        }
    }
    /// `grid` コマンド用: 候補値の全組み合わせと、探索用・確認用の期間。
    pub fn grid_spec(&self) -> Result<GridSpec> {
        if !self.phases.is_empty() {
            return Err(Error::Unsupported(
                "段階の切替（[[phases]]）はパラメータ総当たりに使えません（切替の日付や延期の条件は複数パターンの比較で比べてください）".into(),
            ));
        }
        let combos = match self.strategy.name.as_str() {
            "momentum_rotation" => self.momentum_grid()?,
            "mean_reversion" => self.mean_reversion_grid()?,
            other => {
                return Err(Error::Unsupported(format!(
                    "パラメータ総当たりは momentum_rotation と mean_reversion に対応しています（{other}）"
                )));
            }
        };
        let sp = self
            .split
            .as_ref()
            .ok_or_else(|| Error::Invalid("[split] がありません".into()))?;
        let train = TimeRange::new(
            Timestamp::parse(&sp.train_from)?,
            Timestamp::parse(&sp.train_to)?,
        )?;
        let test = match (&sp.test_from, &sp.test_to) {
            (Some(f), Some(t)) => Some(TimeRange::new(Timestamp::parse(f)?, Timestamp::parse(t)?)?),
            (None, None) => None,
            _ => {
                return Err(Error::Invalid(
                    "split.test_from と split.test_to は両方指定してください".into(),
                ));
            }
        };
        if let Some(te) = test
            && te.from < train.to
        {
            return Err(Error::Invalid(
                "確認用の期間（test）は探索用の期間（train）の後にしてください".into(),
            ));
        }
        Ok(GridSpec {
            combos,
            train,
            test,
        })
    }

    /// `evaluate` コマンド用: 評価分析の条件。期間を省略したときは `default_range` で求める
    /// （BTC と銘柄リストの足がそろう最大の期間）。
    pub fn walk_forward_spec(
        &self,
        default_range: impl FnOnce() -> Result<TimeRange>,
    ) -> Result<crate::engine::walk_forward::WalkForwardSpec> {
        let w = self
            .walk_forward
            .as_ref()
            .ok_or_else(|| Error::Invalid("[walk_forward] がありません".into()))?;
        if !self.phases.is_empty() {
            return Err(Error::Unsupported(
                "段階の切替（[[phases]]）は評価分析に使えません".into(),
            ));
        }
        let combos = match self.strategy.name.as_str() {
            "momentum_rotation" => self.momentum_grid()?,
            "mean_reversion" => self.mean_reversion_grid()?,
            other => {
                return Err(Error::Unsupported(format!(
                    "評価分析は momentum_rotation と mean_reversion に対応しています（{other}）"
                )));
            }
        };
        // 同じ値を重ねて書いた組み合わせは 1 つにまとめる（先に出た順を保つ）
        let mut unique: Vec<StrategyParams> = Vec::with_capacity(combos.len());
        for c in combos {
            if !unique.contains(&c) {
                unique.push(c);
            }
        }
        let combos = unique;
        let range = match (&w.from, &w.to) {
            (Some(f), Some(t)) => TimeRange::new(Timestamp::parse(f)?, Timestamp::parse(t)?)?,
            (None, None) => default_range()?,
            (f, t) => {
                // 片方だけなら、もう片方を最大の期間から補う
                let d = default_range()?;
                TimeRange::new(
                    f.as_deref()
                        .map(Timestamp::parse)
                        .transpose()?
                        .unwrap_or(d.from),
                    t.as_deref()
                        .map(Timestamp::parse)
                        .transpose()?
                        .unwrap_or(d.to),
                )?
            }
        };
        let spec = crate::engine::walk_forward::WalkForwardSpec {
            combos,
            range,
            train_days: w.train_days,
            test_days: w.test_days,
            step_days: w.step_days.unwrap_or(w.test_days),
            criterion: crate::engine::walk_forward::Criterion::parse(&w.criterion)?,
            max_drawdown: w.max_drawdown.as_deref().map(parse_dec).transpose()?,
        };
        spec.validate()?;
        Ok(spec)
    }

    fn grid_section(&self) -> Result<&GridSection> {
        self.grid
            .as_ref()
            .ok_or_else(|| Error::Invalid("[grid] がありません".into()))
    }

    fn grid_lookbacks(&self, g: &GridSection) -> Result<Vec<usize>> {
        if g.lookback.is_empty() {
            Ok(vec![self.strategy.lookback.ok_or_else(|| {
                Error::Invalid("grid.lookback か strategy.lookback のどちらかが必要です".into())
            })?])
        } else {
            Ok(g.lookback.clone())
        }
    }

    fn mean_reversion_grid(&self) -> Result<Vec<StrategyParams>> {
        let g = self.grid_section()?;
        let s = &self.strategy;
        let lookbacks = self.grid_lookbacks(g)?;
        let drops: Vec<Decimal> = if g.entry_drop.is_empty() {
            vec![parse_dec(s.entry_drop.as_deref().ok_or_else(|| {
                Error::Invalid("grid.entry_drop か strategy.entry_drop のどちらかが必要です".into())
            })?)?]
        } else {
            g.entry_drop
                .iter()
                .map(|x| parse_dec(x))
                .collect::<Result<_>>()?
        };
        let holds = if g.max_hold_bars.is_empty() {
            vec![s.max_hold_bars.unwrap_or(0)]
        } else {
            g.max_hold_bars.clone()
        };
        let mut combos = Vec::new();
        for &lookback in &lookbacks {
            for &entry_drop in &drops {
                for &max_hold_bars in &holds {
                    let p = MeanReversionParams {
                        lookback,
                        entry_drop,
                        max_hold_bars,
                        hold_basis: s.hold_basis()?,
                        interval: Interval::parse(&self.run.interval)?,
                    };
                    p.validate()?;
                    combos.push(StrategyParams::MeanReversion(p));
                }
            }
        }
        Ok(combos)
    }

    fn momentum_grid(&self) -> Result<Vec<StrategyParams>> {
        let g = self.grid_section()?;
        let s = &self.strategy;
        let or_base = |v: &[String], base: Option<&str>, name: &str| -> Result<Vec<Decimal>> {
            if v.is_empty() {
                let b = base.ok_or_else(|| {
                    Error::Invalid(format!(
                        "grid.{name} か strategy.{name} のどちらかが必要です"
                    ))
                })?;
                Ok(vec![parse_dec(b)?])
            } else {
                v.iter().map(|x| parse_dec(x)).collect()
            }
        };
        let lookbacks = self.grid_lookbacks(g)?;
        let thresholds = or_base(
            &g.switch_threshold,
            s.switch_threshold.as_deref(),
            "switch_threshold",
        )?;
        let min_returns = or_base(
            &g.min_return,
            Some(s.min_return.as_deref().unwrap_or("0")),
            "min_return",
        )?;
        let cost_aware = if g.cost_aware.is_empty() {
            vec![s.cost_aware.unwrap_or(true)]
        } else {
            g.cost_aware.clone()
        };
        let mut combos = Vec::new();
        for &lookback in &lookbacks {
            for &switch_threshold in &thresholds {
                for &min_return in &min_returns {
                    for &ca in &cost_aware {
                        let p = MomentumParams {
                            lookback,
                            switch_threshold,
                            min_return,
                            cost_aware: ca,
                        };
                        p.validate()?;
                        combos.push(StrategyParams::Momentum(p));
                    }
                }
            }
        }
        Ok(combos)
    }
}

/// 評価分析の提案から実行設定ファイルを書き出す（#20）。元の設定ファイル `source` の `[strategy]` の
/// 係数を `params`（`runs.params_json` と同じ形）で置き換え、`[grid]`・`[split]`・`[walk_forward]` を除く。
/// 先頭に `header`（反映の記録）を注釈として付ける。書き出した内容が設定として読め、同じ係数の戦略に
/// なることを確かめてから返す。
pub fn proposed_config(source: &str, params: &serde_json::Value, header: &str) -> Result<String> {
    let mut table: toml::Table = toml::from_str(source)
        .map_err(|e| Error::Invalid(format!("元の設定ファイルを読めません: {e}")))?;
    let strategy = table
        .get_mut("strategy")
        .and_then(|v| v.as_table_mut())
        .ok_or_else(|| Error::Invalid("元の設定ファイルに [strategy] がありません".into()))?;
    let obj = params
        .as_object()
        .ok_or_else(|| Error::Invalid(format!("係数が読めません: {params}")))?;
    for (k, v) in obj {
        let tv = match v {
            serde_json::Value::String(x) => toml::Value::String(x.clone()),
            serde_json::Value::Bool(b) => toml::Value::Boolean(*b),
            serde_json::Value::Number(n) => toml::Value::Integer(
                n.as_i64()
                    .ok_or_else(|| Error::Invalid(format!("係数 {k} が整数ではありません: {n}")))?,
            ),
            other => {
                return Err(Error::Invalid(format!(
                    "係数 {k} の値を設定に書けません: {other}"
                )));
            }
        };
        strategy.insert(k.clone(), tv);
    }
    for k in ["grid", "split", "walk_forward"] {
        table.remove(k);
    }
    // 探索用・確認用の役割は評価分析のためのもの。書き出した設定は backtest でも paper でも読めるようにする
    if let Some(toml::Value::Table(run)) = table.get_mut("run") {
        run.remove("split_role");
    }
    let body = toml::to_string(&table)
        .map_err(|e| Error::Invalid(format!("設定ファイルを書けません: {e}")))?;
    let header: String = header.lines().map(|l| format!("# {l}\n")).collect();
    let text = format!("{header}\n{body}");
    // 書き出した設定がそのまま読め、同じ係数の戦略になることを確かめる
    let file = RunFile::parse(&text)?;
    file.to_run_config(None)?;
    let built = file.build_strategy()?.params();
    if built != *params {
        return Err(Error::Invalid(format!(
            "書き出した設定の係数 {built} が提案 {params} と一致しません"
        )));
    }
    Ok(text)
}

/// パラメータ総当たりの内容。
#[derive(Debug, Clone, PartialEq)]
pub struct GridSpec {
    pub combos: Vec<StrategyParams>,
    pub train: TimeRange,
    pub test: Option<TimeRange>,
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
    fn scenario_section_is_parsed_and_validated() {
        let y = format!(
            "{BASE}\n[scenario]\ndelist_haircut = \"0.3\"\n\n[scenario.exchange_haircut]\nat = \"2024-01-15\"\nrate = \"0.5\"\n"
        );
        let cfg = RunFile::parse(&y).unwrap().to_run_config(None).unwrap();
        let sc = cfg.scenario.unwrap();
        assert_eq!(sc.delist_haircut, Some(crate::domain::dec("0.3")));
        let h = sc.exchange_haircut.unwrap();
        assert_eq!(h.at, Timestamp::parse("2024-01-15").unwrap());
        // 保全されない資産の損失率は、省略すれば rate と同じ
        assert_eq!(
            (h.rate, h.unprotected_rate),
            (crate::domain::dec("0.5"), crate::domain::dec("0.5"))
        );
        assert!(cfg.unsupported.is_empty());

        let bad = |extra: &str| {
            RunFile::parse(&format!("{BASE}\n{extra}"))
                .unwrap()
                .to_run_config(None)
                .unwrap_err()
                .to_string()
        };
        // 何も指定しない・損失率が範囲外・時刻が期間の外
        assert!(bad("[scenario]\n").contains("delist_haircut か exchange_haircut"));
        assert!(bad("[scenario]\ndelist_haircut = \"1\"\n").contains("1 未満"));
        assert!(
            bad("[scenario.exchange_haircut]\nat = \"2024-01-15\"\nrate = \"1.5\"\n")
                .contains("0 以上 1 以下")
        );
        assert!(
            bad("[scenario.exchange_haircut]\nat = \"2024-03-01\"\nrate = \"0.5\"\n")
                .contains("期間")
        );
        // 換金割引と、半スプレッド・廃止時の滑りの合計が 1 以上
        assert!(bad("[scenario]\ndelist_haircut = \"0.99\"\n").contains("合計は 1 未満"));
        // 知らない項目
        assert!(RunFile::parse(&format!("{BASE}\n[scenario]\nkind = \"x\"\n")).is_err());
    }

    #[test]
    fn yield_section_is_parsed_and_validated() {
        let y = format!(
            "{BASE}\n[yield]\nholding_kind = \"staking\"\non_exit = \"early_exit\"\nsweep_program = \"p\"\n"
        );
        let cfg = RunFile::parse(&y).unwrap().to_run_config(None).unwrap();
        let yc = cfg.yield_cfg.unwrap();
        assert_eq!(yc.holding_kind, Some(YieldKind::Staking));
        assert_eq!(yc.on_exit, OnExit::EarlyExit);
        assert_eq!(yc.sweep_program.as_deref(), Some("p"));
        assert!(cfg.unsupported.is_empty());

        let bad = format!("{BASE}\n[yield]\nholding_kind = \"mining\"\n");
        assert!(RunFile::parse(&bad).unwrap().to_run_config(None).is_err());
        let bad = format!("{BASE}\n[yield]\non_exit = \"never\"\n");
        assert!(RunFile::parse(&bad).unwrap().to_run_config(None).is_err());
        let unknown = format!("{BASE}\n[yield]\nkind = \"lending\"\n");
        assert!(RunFile::parse(&unknown).is_err());
    }

    #[test]
    fn event_and_anomaly_rules_are_parsed_and_validated() {
        let y = format!(
            "{BASE}\n[event_rule]\ncategories = [\"fomc\", \"us_nfp\"]\npre_hours = 12\npost_hours = 6\nmode = \"exclude_from_signal\"\n\n[anomaly_rule]\nlookback = 30\nmultiplier = \"3.0\"\n"
        );
        let cfg = RunFile::parse(&y).unwrap().to_run_config(None).unwrap();
        let e = cfg.event_rule.unwrap();
        assert_eq!(e.categories, vec!["fomc".to_string(), "us_nfp".to_string()]);
        assert_eq!((e.pre_hours, e.post_hours), (12, 6));
        assert_eq!(e.mode, EventRuleMode::ExcludeFromSignal);
        let a = cfg.anomaly_rule.unwrap();
        assert_eq!((a.lookback, a.multiplier), (30, crate::domain::dec("3.0")));
        assert!(cfg.unsupported.is_empty());

        // mode の既定は no_trade
        let y = format!(
            "{BASE}\n[event_rule]\ncategories = [\"fomc\"]\npre_hours = 1\npost_hours = 0\n"
        );
        let cfg = RunFile::parse(&y).unwrap().to_run_config(None).unwrap();
        assert_eq!(cfg.event_rule.unwrap().mode, EventRuleMode::NoTrade);

        for bad in [
            "[event_rule]\ncategories = []\npre_hours = 1\npost_hours = 1\n",
            "[event_rule]\ncategories = [\"fomc\"]\npre_hours = 0\npost_hours = 0\n",
            "[event_rule]\ncategories = [\"fomc\"]\npre_hours = 1\npost_hours = 1\nmode = \"pause\"\n",
            "[anomaly_rule]\nlookback = 0\nmultiplier = \"3\"\n",
            "[anomaly_rule]\nlookback = 10\nmultiplier = \"0\"\n",
            "[anomaly_rule]\nlookback = 10\nmultiplier = \"3\"\naction = \"skip_day\"\n",
        ] {
            let y = format!("{BASE}\n{bad}");
            assert!(
                RunFile::parse(&y).unwrap().to_run_config(None).is_err(),
                "{bad}"
            );
        }
    }
}
