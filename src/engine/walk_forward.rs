//! 評価分析（ウォークフォワード、#20、docs/architecture.md §6.3）。
//!
//! 期間をずらしながら「探索用の期間で全組み合わせを実行し、評価の基準で係数を選ぶ → 直後の確認用の
//! 期間で成績を見る」を繰り返す。最後に、期間の終わりまでの直近の探索用の期間で選んだ係数を提案する。
//!
//! - 各探索用の期間の実行は、その期間の終わりまでの足だけで判断する（実行ループが判断時刻より後の足を
//!   参照しない）。選択もその実行の成績だけで行うので、確認用の期間のデータを選択に使わない。
//! - 組み合わせごとの期間をまたいだばらつきを見られるよう、確認用の期間でも全組み合わせを実行する。
//! - 実行はすべて親の実行（`strategy = "wf:<戦略>"`）に紐づけ、条件（期間・窓・基準・候補）は親の
//!   `params_json` に記録する。結果は記録から計算し直せる（`report --run <親>`）。

use rust_decimal::Decimal;
use serde_json::json;

use super::{Progress, RunConfig, run_backtest};
use crate::catalog::Catalog;
use crate::domain::time::DAY_MS;
use crate::domain::{Interval, TimeRange, Timestamp, fmt_dec};
use crate::recorder::{self, RunRecord};
use crate::storage::Db;
use crate::strategy::StrategyParams;
use crate::{Error, Result};

/// 評価分析の親に残すメモ（画面の一覧には出さない）。
pub const PARENT_NOTE: &str = "評価分析（ウォークフォワード）の親。各実行は parent_run_id で紐づく";

/// 係数を選ぶ評価の基準（利用者が決める）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Criterion {
    /// 損益率が最大。
    Return,
    /// 損益率 ÷ 最大ドローダウン（リスクあたりの損益）が最大。
    ReturnPerDrawdown,
}

impl Criterion {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "return" => Ok(Criterion::Return),
            "return_per_drawdown" => Ok(Criterion::ReturnPerDrawdown),
            other => Err(Error::Invalid(format!(
                "walk_forward.criterion は return か return_per_drawdown です: {other}"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Criterion::Return => "return",
            Criterion::ReturnPerDrawdown => "return_per_drawdown",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Criterion::Return => "損益率が最大",
            Criterion::ReturnPerDrawdown => "損益率 ÷ 最大ドローダウンが最大",
        }
    }
}

/// リスクあたりの損益で、最大ドローダウンが 0 のときに割る値の下限（0.01%）。
pub const MIN_DRAWDOWN: Decimal = Decimal::from_parts(1, 0, 0, false, 4);

/// 評価分析の条件。
#[derive(Debug, Clone, PartialEq)]
pub struct WalkForwardSpec {
    pub combos: Vec<StrategyParams>,
    /// 評価する期間（判断時刻の範囲）。
    pub range: TimeRange,
    pub train_days: i64,
    pub test_days: i64,
    /// 窓をずらす幅（日）。
    pub step_days: i64,
    pub criterion: Criterion,
    /// 選ぶ条件: 最大ドローダウンがこの値以下（比率）。`None` なら条件なし。
    pub max_drawdown: Option<Decimal>,
}

/// 1 つの窓。`test` が `None` の窓は、提案に使う直近の探索用の期間。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub train: TimeRange,
    pub test: Option<TimeRange>,
}

impl WalkForwardSpec {
    pub fn validate(&self) -> Result<()> {
        if self.combos.is_empty() {
            return Err(Error::Invalid("試す組み合わせがありません".into()));
        }
        if self.train_days <= 0 || self.test_days <= 0 || self.step_days <= 0 {
            return Err(Error::Invalid(
                "walk_forward の train_days・test_days・step_days は 1 以上にしてください".into(),
            ));
        }
        if let Some(d) = self.max_drawdown
            && (d <= Decimal::ZERO || d > Decimal::ONE)
        {
            return Err(Error::Invalid(
                "walk_forward.max_drawdown は 0 より大きく 1 以下の比率で指定してください".into(),
            ));
        }
        let name = self.combos[0].name();
        if self.combos.iter().any(|c| c.name() != name) {
            return Err(Error::Invalid(
                "評価分析の組み合わせは同じ戦略にしてください".into(),
            ));
        }
        for (i, c) in self.combos.iter().enumerate() {
            if self.combos[..i].contains(c) {
                return Err(Error::Invalid(format!(
                    "評価分析の組み合わせが重複しています: {}",
                    c.to_json()?
                )));
            }
        }
        if self.windows()?.iter().all(|w| w.test.is_none()) {
            return Err(Error::Invalid(format!(
                "評価する期間（{} 〜 {}）が、探索用 {} 日と確認用 {} 日を合わせた長さより短いため、確認用の期間を作れません",
                self.range.from.to_jst_string(),
                self.range.to.to_jst_string(),
                self.train_days,
                self.test_days
            )));
        }
        Ok(())
    }

    /// 窓の並び。期間の初めから `step_days` ずつずらし、確認用の期間が評価する期間に収まるものだけを作る。
    /// 最後に、期間の終わりまでの直近 `train_days` 日を探索用の期間とする提案の窓（確認用なし）を加える。
    pub fn windows(&self) -> Result<Vec<Window>> {
        let overflow = || Error::Invalid("walk_forward の日数が大きすぎます".into());
        let days = |d: i64| d.checked_mul(DAY_MS).ok_or_else(overflow);
        let (train, test, step) = (
            days(self.train_days)?,
            days(self.test_days)?,
            days(self.step_days)?,
        );
        let (from, to) = (self.range.from.ms(), self.range.to.ms());
        let mut out = Vec::new();
        let mut s = from;
        loop {
            let mid = s.checked_add(train).ok_or_else(overflow)?;
            let end = mid.checked_add(test).ok_or_else(overflow)?;
            if end > to {
                break;
            }
            out.push(Window {
                train: TimeRange::new(Timestamp(s), Timestamp(mid))?,
                test: Some(TimeRange::new(Timestamp(mid), Timestamp(end))?),
            });
            s = s.checked_add(step).ok_or_else(overflow)?;
        }
        let start = to.checked_sub(train).ok_or_else(overflow)?.max(from);
        out.push(Window {
            train: TimeRange::new(Timestamp(start), self.range.to)?,
            test: None,
        });
        Ok(out)
    }

    /// 親の実行の `params_json` に記録する条件。
    pub fn to_json(&self) -> Result<serde_json::Value> {
        let range = |r: &TimeRange| json!([r.from.ms(), r.to.ms()]);
        Ok(json!({
            "strategy": self.combos[0].name(),
            "range": range(&self.range),
            "train_days": self.train_days,
            "test_days": self.test_days,
            "step_days": self.step_days,
            "criterion": self.criterion.as_str(),
            "max_drawdown": self.max_drawdown.map(fmt_dec),
            "windows": self.windows()?.iter().map(|w| json!({
                "train": range(&w.train),
                "test": w.test.as_ref().map(range),
            })).collect::<Vec<_>>(),
            "params": self.combos.iter().map(|c| c.to_json()).collect::<Result<Vec<_>>>()?,
        }))
    }
}

/// 候補の成績から、評価の基準で係数を選ぶ。`(番号, 損益率, 最大ドローダウン)` を受け取り、選んだ番号を返す。
/// 損益率のない（記録のない・失敗した）候補と、最大ドローダウンの条件を超える候補は選ばない。
/// 同じ値なら番号の小さい（設定で先に書いた）候補を選ぶ。
pub fn select(
    scores: &[(usize, Option<Decimal>, Decimal)],
    criterion: Criterion,
    max_drawdown: Option<Decimal>,
) -> Option<usize> {
    let key = |r: Decimal, dd: Decimal| match criterion {
        Criterion::Return => r,
        Criterion::ReturnPerDrawdown => r / dd.max(MIN_DRAWDOWN),
    };
    let mut best: Option<(usize, Decimal)> = None;
    for &(i, r, dd) in scores {
        let Some(r) = r else { continue };
        if max_drawdown.is_some_and(|m| dd > m) {
            continue;
        }
        let k = key(r, dd);
        if best.is_none_or(|(_, b)| k > b) {
            best = Some((i, k));
        }
    }
    best.map(|(i, _)| i)
}

/// 銘柄リストの銘柄（期間中に一度でも含まれたもののうち、足のあるもの）と BTC の足がそろう期間
/// （判断時刻の範囲）。各ペアの最初の足の確定時刻のうち最も遅いものから、最後の足の確定時刻のうち
/// 最も早いものまで。BTC の足がなければエラー。
pub fn data_range(
    db: &Db,
    catalog: &Catalog,
    exchange: &str,
    interval: Interval,
    watchlist: &str,
) -> Result<TimeRange> {
    let mut assets = catalog.watchlist_ever(watchlist, Timestamp(i64::MIN), Timestamp(i64::MAX))?;
    assets.push("BTC".to_string());
    assets.sort();
    assets.dedup();
    let (mut from, mut to) = (i64::MIN, i64::MAX);
    let mut btc = false;
    for a in &assets {
        let Some(inst) = catalog.instrument(exchange, a) else {
            continue;
        };
        let (lo, hi): (Option<i64>, Option<i64>) = db.conn().query_row(
            "SELECT MIN(open_time), MAX(open_time) FROM candles WHERE exchange = ?1 AND pair = ?2 AND interval = ?3",
            rusqlite::params![exchange, inst.pair, interval.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (Some(lo), Some(hi)) = (lo, hi) else {
            continue;
        };
        btc |= a == "BTC";
        // 判断時刻は足の確定時刻
        from = from.max(lo + interval.duration_ms());
        to = to.min(hi + interval.duration_ms());
    }
    if !btc {
        return Err(Error::NotFound(format!(
            "{exchange} の BTC の {} の足",
            interval.as_str()
        )));
    }
    TimeRange::new(Timestamp(from), Timestamp(to))
        .map_err(|_| Error::Invalid("BTC と銘柄リストの銘柄の足がそろう期間がありません".into()))
}

/// 評価分析を実行し、親の実行 ID を返す。途中で失敗したら親の実行を `failed` にしてエラーを返す。
pub fn run_walk_forward(
    db: &Db,
    catalog: &Catalog,
    base: &RunConfig,
    spec: &WalkForwardSpec,
) -> Result<i64> {
    run_walk_forward_with_progress(db, catalog, base, spec, None)
}

/// 予定する子の実行の数（窓ごとに、探索用と確認用の期間で全組み合わせ）。
pub fn planned_runs(spec: &WalkForwardSpec) -> Result<usize> {
    Ok(spec.combos.len()
        * spec
            .windows()?
            .iter()
            .map(|w| 1 + usize::from(w.test.is_some()))
            .sum::<usize>())
}

/// 評価分析を実行し、子の実行を 1 つ終えるたびに `progress` に（親の実行 ID, 終えた数, 予定の数）を
/// 知らせる（操作画面、#83）。
pub fn run_walk_forward_with_progress(
    db: &Db,
    catalog: &Catalog,
    base: &RunConfig,
    spec: &WalkForwardSpec,
    progress: Option<Progress<'_>>,
) -> Result<i64> {
    spec.validate()?;
    let total = planned_runs(spec)?;
    if base.scenario.is_some() {
        return Err(Error::Invalid(
            "評価分析ではストレスシナリオ（scenario）を使えません（窓ごとに期間が変わるため。シナリオは backtest で比べてください）".into(),
        ));
    }
    if !base.deposits.is_empty() {
        return Err(Error::Invalid(
            "評価分析では入金の予定（[[run.deposits]]）を使えません（窓ごとに期間が変わるため。入金のある場合は backtest で比べてください）".into(),
        ));
    }
    let conn = db.conn();
    let windows = spec.windows()?;
    let name = spec.combos[0].name();
    let parent = recorder::insert_run(
        conn,
        &RunRecord {
            mode: "backtest",
            exchange: &base.exchange,
            watchlist_id: catalog.watchlist_id(&base.watchlist),
            strategy: &format!("wf:{name}"),
            params_json: spec.to_json()?.to_string(),
            fee_mode: match base.fee {
                super::FeeMode::Historical { .. } => "historical",
                super::FeeMode::Fixed { .. } => "fixed",
            },
            fee_exchange: match &base.fee {
                super::FeeMode::Historical { fee_exchange } => fee_exchange.as_deref(),
                super::FeeMode::Fixed { .. } => None,
            },
            fee_override_json: None,
            exec_model_json: base.exec_model.to_json().to_string(),
            sweep_json: base.sweep.as_ref().map(|s| s.to_json().to_string()),
            yield_json: base.yield_cfg.as_ref().map(|y| y.to_json().to_string()),
            event_rule_json: base.event_rule.as_ref().map(|r| r.to_json().to_string()),
            anomaly_rule_json: base.anomaly_rule.as_ref().map(|r| r.to_json().to_string()),
            market_events_digest: crate::catalog::market_events_digest(catalog.market_events()),
            tax_json: None,
            scenario_json: None,
            deposits_json: None,
            conditions_digest: None,
            initial_jpy: base.initial_jpy,
            code_version: base.code_version.as_deref(),
            data_from: spec.range.from,
            data_to: spec.range.to,
            interval: base.interval.as_str(),
            split_role: None,
            parent_run_id: None,
            note: Some(PARENT_NOTE),
        },
    )?;
    // 親も、子を動かし終えるまで実行のロックを持つ（中断した実行と見分ける、#57）
    let _lock = super::lock_backtest_run(conn, parent)?;
    if let Some(p) = progress {
        p(parent, 0, total);
    }
    let mut done = 0;
    let result = (|| -> Result<()> {
        for (n, w) in windows.iter().enumerate() {
            let periods = std::iter::once((w.train, "train")).chain(w.test.map(|t| (t, "test")));
            for (range, role) in periods {
                for p in &spec.combos {
                    let mut cfg = base.clone();
                    cfg.range = range;
                    cfg.split_role = Some(role.to_string());
                    cfg.parent_run_id = Some(parent);
                    cfg.note = Some(format!(
                        "評価分析 窓 {}（{}）",
                        n + 1,
                        if role == "train" {
                            "探索用"
                        } else {
                            "確認用"
                        }
                    ));
                    let mut s = p.build()?;
                    run_backtest(db, catalog, s.as_mut(), &cfg)?;
                    done += 1;
                    if let Some(p) = progress {
                        p(parent, done, total);
                    }
                }
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            recorder::finish_run(conn, parent, "finished")?;
            Ok(parent)
        }
        Err(e) => {
            recorder::finish_run(conn, parent, "failed")?;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    #[test]
    fn select_uses_the_criterion_and_the_drawdown_limit() {
        let s = [
            (0, Some(dec("0.30")), dec("0.25")),
            (1, Some(dec("0.20")), dec("0.05")),
            (2, None, dec("0")),
            (3, Some(dec("0.20")), dec("0.05")),
        ];
        assert_eq!(select(&s, Criterion::Return, None), Some(0));
        assert_eq!(select(&s, Criterion::Return, Some(dec("0.10"))), Some(1));
        assert_eq!(select(&s, Criterion::ReturnPerDrawdown, None), Some(1));
        assert_eq!(select(&s, Criterion::Return, Some(dec("0.01"))), None);
        // ドローダウン 0 は下限 0.01% で割る
        let z = [
            (0, Some(dec("0.001")), dec("0")),
            (1, Some(dec("0.5")), dec("0.1")),
        ];
        assert_eq!(select(&z, Criterion::ReturnPerDrawdown, None), Some(0));
    }

    fn spec(from: &str, to: &str, train: i64, test: i64, step: i64) -> WalkForwardSpec {
        WalkForwardSpec {
            combos: vec![StrategyParams::Momentum(
                crate::strategy::momentum::MomentumParams {
                    lookback: 3,
                    switch_threshold: dec("0.1"),
                    min_return: dec("0"),
                    cost_aware: true,
                },
            )],
            range: TimeRange::new(
                Timestamp::parse(from).unwrap(),
                Timestamp::parse(to).unwrap(),
            )
            .unwrap(),
            train_days: train,
            test_days: test,
            step_days: step,
            criterion: Criterion::Return,
            max_drawdown: None,
        }
    }

    #[test]
    fn windows_slide_and_end_with_the_proposal_window() {
        let s = spec("2024-01-01", "2024-01-31", 10, 5, 5);
        let w = s.windows().unwrap();
        let d = |x: &str| Timestamp::parse(x).unwrap();
        // 1/1-1/11 → 1/11-1/16、1/6-1/16 → 1/16-1/21、… 1/16-1/26 → 1/26-1/31
        assert_eq!(w.len(), 4 + 1);
        assert_eq!(
            w[0].train,
            TimeRange::new(d("2024-01-01"), d("2024-01-11")).unwrap()
        );
        assert_eq!(
            w[0].test,
            Some(TimeRange::new(d("2024-01-11"), d("2024-01-16")).unwrap())
        );
        assert_eq!(w[3].test.unwrap().to, d("2024-01-31"));
        // 提案の窓: 期間の終わりまでの直近 10 日、確認用なし
        assert_eq!(
            w[4].train,
            TimeRange::new(d("2024-01-21"), d("2024-01-31")).unwrap()
        );
        assert_eq!(w[4].test, None);
        s.validate().unwrap();
        // 短すぎて確認用の期間を作れない
        let e = spec("2024-01-01", "2024-01-10", 10, 5, 5)
            .validate()
            .unwrap_err();
        assert!(e.to_string().contains("確認用の期間を作れません"), "{e}");
        // 日数が大きすぎるとエラー（桁あふれしない）
        let e = spec("2024-01-01", "2024-01-31", i64::MAX / 2, 5, 5)
            .windows()
            .unwrap_err();
        assert!(e.to_string().contains("大きすぎます"), "{e}");
        // 提案の窓の始め（期間の終わり − 探索用の日数）の桁あふれもエラー
        let mut low = spec("2024-01-01", "2024-01-31", 50, 5, 5);
        let from = Timestamp(i64::MIN + 5 * DAY_MS);
        low.range = TimeRange::new(from, Timestamp(from.ms() + 40 * DAY_MS)).unwrap();
        let e = low.windows().unwrap_err();
        assert!(e.to_string().contains("大きすぎます"), "{e}");
        // 同じ組み合わせの重複
        let mut d = spec("2024-01-01", "2024-01-31", 10, 5, 5);
        d.combos.push(d.combos[0].clone());
        let e = d.validate().unwrap_err();
        assert!(e.to_string().contains("重複"), "{e}");
    }
}
