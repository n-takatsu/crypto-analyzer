//! 実行（run）の設定。

use std::collections::HashMap;

use rust_decimal::Decimal;
use serde_json::json;

use crate::catalog::YieldKind;
use crate::domain::{Interval, TimeRange, Timestamp, fmt_dec};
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

/// 予定イベントのルールの動作（docs/architecture.md §13.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventRuleMode {
    /// イベントの前後に入る判断時刻では売買を見送る（`skipped_event`）。
    NoTrade,
    /// 売買は行うが、イベントの前後に重なる足を戦略の指標の計算から外す。
    ExcludeFromSignal,
}

impl EventRuleMode {
    pub fn parse(s: &str) -> crate::Result<Self> {
        match s {
            "no_trade" => Ok(EventRuleMode::NoTrade),
            "exclude_from_signal" => Ok(EventRuleMode::ExcludeFromSignal),
            other => Err(crate::Error::Invalid(format!(
                "event_rule.mode は no_trade か exclude_from_signal です: {other}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            EventRuleMode::NoTrade => "no_trade",
            EventRuleMode::ExcludeFromSignal => "exclude_from_signal",
        }
    }
}

/// 予定イベントのルール（`runs.event_rule_json`、docs/architecture.md §13.2）。
/// 使うのは日程が判断時刻までに公表された予定イベント（`Catalog::scheduled_events_known_at`）だけ。
#[derive(Debug, Clone, PartialEq)]
pub struct EventRule {
    /// 対象のカテゴリ（`market_events.category`）。1 つ以上。
    pub categories: Vec<String>,
    /// イベントの時刻の何時間前から対象にするか。
    pub pre_hours: u32,
    /// イベントの時刻の何時間後まで対象にするか。
    pub post_hours: u32,
    pub mode: EventRuleMode,
}

impl EventRule {
    pub fn validate(&self) -> crate::Result<()> {
        if self.categories.is_empty() || self.categories.iter().any(|c| c.trim().is_empty()) {
            return Err(crate::Error::Invalid(
                "event_rule.categories に対象のカテゴリを 1 つ以上指定してください".into(),
            ));
        }
        if self.pre_hours == 0 && self.post_hours == 0 {
            return Err(crate::Error::Invalid(
                "event_rule.pre_hours と post_hours の少なくとも一方を 1 以上にしてください".into(),
            ));
        }
        Ok(())
    }

    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "categories": self.categories,
            "pre_hours": self.pre_hours,
            "post_hours": self.post_hours,
            "mode": self.mode.as_str(),
        })
    }
}

/// 異常な値動きの検出ルール（`runs.anomaly_rule_json`、docs/architecture.md §13.3）。
#[derive(Debug, Clone, PartialEq)]
pub struct AnomalyRule {
    /// 比べる過去の変化率の本数。
    pub lookback: usize,
    /// 直前の足の変化率の絶対値が、過去 `lookback` 本の平均のこの倍数を超えたら異常とする。
    pub multiplier: Decimal,
}

impl AnomalyRule {
    pub fn validate(&self) -> crate::Result<()> {
        if self.lookback == 0 {
            return Err(crate::Error::Invalid(
                "anomaly_rule.lookback は 1 以上にしてください".into(),
            ));
        }
        if self.multiplier <= Decimal::ZERO {
            return Err(crate::Error::Invalid(format!(
                "anomaly_rule.multiplier は 0 より大きくしてください（{}）",
                self.multiplier
            )));
        }
        Ok(())
    }

    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "lookback": self.lookback,
            "multiplier": fmt_dec(self.multiplier),
            "action": "skip_once",
        })
    }
}

/// 税額の見込みに使う税率（#22）。税率は利用者が決め、コードに決め打ちで書かない。
/// 税率の変更を見込む場合は `periods` に期間ごとの税率を並べる（#23）。
#[derive(Debug, Clone, PartialEq)]
pub struct TaxConfig {
    /// 売却益にかかる税率（比率。例: 0.2）。`periods` があれば、最初の期間より前に使う税率。
    pub rate: Decimal,
    /// 税率の変更（開始時刻の古い順）。開始時刻から後の売却・評価にその税率を使う。
    pub periods: Vec<(Timestamp, Decimal)>,
}

impl TaxConfig {
    /// 税率が 1 つだけの設定。
    pub fn flat(rate: Decimal) -> Self {
        TaxConfig {
            rate,
            periods: Vec::new(),
        }
    }

    pub fn validate(&self) -> crate::Result<()> {
        let bad = |r: Decimal| r < Decimal::ZERO || r >= Decimal::ONE;
        if bad(self.rate) || self.periods.iter().any(|(_, r)| bad(*r)) {
            return Err(crate::Error::Invalid(
                "tax.rate・tax.periods の rate は 0 以上 1 未満の比率で指定してください".into(),
            ));
        }
        if self.periods.windows(2).any(|w| w[1].0 <= w[0].0) {
            return Err(crate::Error::Invalid(
                "tax.periods は from の古い順に、重ならないように並べてください".into(),
            ));
        }
        Ok(())
    }

    /// 時刻 `t` に有効な税率。
    pub fn rate_at(&self, t: Timestamp) -> Decimal {
        self.periods
            .iter()
            .rev()
            .find(|(from, _)| *from <= t)
            .map(|(_, r)| *r)
            .unwrap_or(self.rate)
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "rate": crate::domain::fmt_dec(self.rate) });
        if !self.periods.is_empty() {
            v["periods"] = self
                .periods
                .iter()
                .map(|(from, r)| {
                    serde_json::json!({
                        "from": from.to_jst_string(),
                        "from_ms": from.ms(),
                        "rate": crate::domain::fmt_dec(*r),
                    })
                })
                .collect();
        }
        v
    }

    /// `runs.tax_json` から読み戻す。
    pub fn from_json(v: &serde_json::Value) -> crate::Result<Self> {
        let dec = |x: &serde_json::Value, what: &str| {
            crate::domain::parse_dec(x.as_str().ok_or_else(|| {
                crate::Error::Invalid(format!("runs.tax_json に {what} がありません"))
            })?)
        };
        let mut periods = Vec::new();
        if let Some(ps) = v.get("periods").and_then(|p| p.as_array()) {
            for p in ps {
                let from = p["from_ms"].as_i64().ok_or_else(|| {
                    crate::Error::Invalid("runs.tax_json の periods に from_ms がありません".into())
                })?;
                periods.push((Timestamp(from), dec(&p["rate"], "periods.rate")?));
            }
        }
        Ok(TaxConfig {
            rate: dec(&v["rate"], "rate")?,
            periods,
        })
    }
}

/// ストレスシナリオ（#15、docs/architecture.md §9.6）。最悪の場合を仮定した実行に使う（バックテストのみ）。
/// 損失率は利用者が決める仮定の値で、コードに決め打ちの値は持たない。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScenarioConfig {
    /// 廃止時の換金割引（比率）。廃止発表後の売却は、通常の廃止時の売却コスト（半スプレッド ＋
    /// `delist_slippage_rate`）に加えてこの比率だけ安く売り、強制換金は換金価格からこの比率だけ引く。
    pub delist_haircut: Option<Decimal>,
    /// 取引所内資産の毀損。
    pub exchange_haircut: Option<ExchangeHaircut>,
}

/// 取引所内資産の毀損（#15）。`at` 以後の最初の判断時刻に、取引所内の資産を失ったものとする。
#[derive(Debug, Clone, PartialEq)]
pub struct ExchangeHaircut {
    pub at: Timestamp,
    /// 取引所内の資産（JPY・売却可能な保有・保全される利回りサービス中の保有）の損失率。
    pub rate: Decimal,
    /// 保全されない利回りサービス中の保有（貸出中など）の損失率。
    pub unprotected_rate: Decimal,
}

impl ScenarioConfig {
    pub fn validate(&self, exec_model: &ExecModel, range: &TimeRange) -> crate::Result<()> {
        if self.delist_haircut.is_none() && self.exchange_haircut.is_none() {
            return Err(crate::Error::Invalid(
                "scenario には delist_haircut か exchange_haircut を指定してください".into(),
            ));
        }
        if let Some(x) = self.delist_haircut {
            if x < Decimal::ZERO || x >= Decimal::ONE {
                return Err(crate::Error::Invalid(
                    "scenario.delist_haircut は 0 以上 1 未満の比率で指定してください".into(),
                ));
            }
            // 廃止発表後の売却価格（基準価格 ×（1 − 半スプレッド − 廃止時の滑り − 換金割引））が正になること
            let worst = std::iter::once(&exec_model.default)
                .chain(exec_model.per_pair.values())
                .map(|m| m.half_spread_rate)
                .fold(Decimal::ZERO, Decimal::max);
            if worst + exec_model.delist_slippage_rate + x >= Decimal::ONE {
                return Err(crate::Error::Invalid(
                    "scenario.delist_haircut と、約定モデルの半スプレッド率・delist_slippage_rate の合計は 1 未満にしてください"
                        .into(),
                ));
            }
        }
        if let Some(h) = &self.exchange_haircut {
            let bad = |r: Decimal| r < Decimal::ZERO || r > Decimal::ONE;
            if bad(h.rate) || bad(h.unprotected_rate) {
                return Err(crate::Error::Invalid(
                    "scenario.exchange_haircut の rate・unprotected_rate は 0 以上 1 以下の比率で指定してください"
                        .into(),
                ));
            }
            if h.at < range.from || h.at > range.to {
                return Err(crate::Error::Invalid(format!(
                    "scenario.exchange_haircut.at（{}）は実行の期間（{} 〜 {}）の中にしてください",
                    h.at.to_jst_string(),
                    range.from.to_jst_string(),
                    range.to.to_jst_string()
                )));
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut v = json!({});
        if let Some(x) = self.delist_haircut {
            v["delist_haircut"] = json!(fmt_dec(x));
        }
        if let Some(h) = &self.exchange_haircut {
            v["exchange_haircut"] = json!({
                "at": h.at.to_jst_string(),
                "at_ms": h.at.ms(),
                "rate": fmt_dec(h.rate),
                "unprotected_rate": fmt_dec(h.unprotected_rate),
            });
        }
        v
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
    /// 予定イベントのルール。`None` なら使わない。
    pub event_rule: Option<EventRule>,
    /// 異常な値動きの検出ルール。`None` なら使わない。
    pub anomaly_rule: Option<AnomalyRule>,
    /// 税額の見込みに使う税率。`None` なら見込みを出さない。
    pub tax: Option<TaxConfig>,
    /// ストレスシナリオ（#15）。`None` なら通常の実行。デモでは使えない。
    pub scenario: Option<ScenarioConfig>,
    /// 日付と額を指定した入金の予定（#109。時刻の順）。空なら予定の入金はない。
    pub deposits: Vec<ScheduledDeposit>,
}

/// 日付と額を指定した入金（#109）。`at` 以後の最初の判断時刻に入金する。
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledDeposit {
    pub at: Timestamp,
    pub jpy: Decimal,
}

impl ScheduledDeposit {
    /// 入金の予定の一覧を検証する（額は 0 より大きい・時刻は実行の期間の中・時刻の順で重ならない）。
    pub fn validate_all(deposits: &[ScheduledDeposit], range: &TimeRange) -> crate::Result<()> {
        let mut prev: Option<Timestamp> = None;
        for d in deposits {
            if d.jpy <= Decimal::ZERO {
                return Err(crate::Error::Invalid(format!(
                    "入金の額は 0 より大きくしてください（{} の {}）",
                    d.at.to_jst_string(),
                    d.jpy
                )));
            }
            if d.at <= range.from || d.at > range.to {
                return Err(crate::Error::Invalid(format!(
                    "入金の日時 {} は、実行の期間の開始より後・終わりまでにしてください（期間の開始の資金は initial_jpy で指定します）",
                    d.at.to_jst_string()
                )));
            }
            if prev.is_some_and(|p| p >= d.at) {
                return Err(crate::Error::Invalid(format!(
                    "入金の予定は日時の早い順に、同じ日時を重ねずに書いてください（{}）",
                    d.at.to_jst_string()
                )));
            }
            prev = Some(d.at);
        }
        Ok(())
    }

    /// `runs.deposits_json` に残す形（空なら `None`）。
    pub fn to_json(deposits: &[ScheduledDeposit]) -> Option<String> {
        if deposits.is_empty() {
            return None;
        }
        let items: Vec<serde_json::Value> = deposits
            .iter()
            .map(|d| serde_json::json!({ "at": d.at.ms(), "jpy": fmt_dec(d.jpy) }))
            .collect();
        Some(serde_json::Value::Array(items).to_string())
    }
}
