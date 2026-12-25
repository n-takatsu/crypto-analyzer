//! パラメータ総当たり（#4）。探索用（train）と確認用（test）の期間で別々に実行し、
//! 親の実行（`runs.parent_run_id`）で束ねる。

use serde_json::json;

use super::{RunConfig, ScheduledDeposit, run_backtest};
use crate::catalog::Catalog;
use crate::config::GridSpec;
use crate::recorder::{self, RunRecord};
use crate::storage::Db;
use crate::strategy::StrategyParams;
use crate::{Error, Result};

/// パラメータ総当たりの親に残すメモ（画面の一覧には出さない）。
pub const PARENT_NOTE: &str = "パラメータ総当たりの親。各組み合わせは parent_run_id で紐づく";

/// 1 つの組み合わせの実行結果。
#[derive(Debug, Clone, PartialEq)]
pub struct GridRow {
    pub params: StrategyParams,
    pub train_run: i64,
    pub test_run: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GridResult {
    pub parent_run_id: i64,
    pub rows: Vec<GridRow>,
}

/// 全組み合わせを実行する。途中で失敗したら親の実行を `failed` にしてエラーを返す。
pub fn run_grid(
    db: &Db,
    catalog: &Catalog,
    base: &RunConfig,
    spec: &GridSpec,
) -> Result<GridResult> {
    if spec.combos.is_empty() {
        return Err(Error::Invalid("試す組み合わせがありません".into()));
    }
    let conn = db.conn();
    let watchlist_id = catalog.watchlist_id(&base.watchlist);
    let name = spec.combos[0].name();
    if spec.combos.iter().any(|c| c.name() != name) {
        return Err(Error::Invalid(
            "パラメータ総当たりの組み合わせは同じ戦略にしてください".into(),
        ));
    }
    let params = spec
        .combos
        .iter()
        .map(|c| c.to_json())
        .collect::<Result<Vec<_>>>()?;
    let grid_json = json!({
        "strategy": name,
        "combinations": spec.combos.len(),
        "train": [spec.train.from.ms(), spec.train.to.ms()],
        "test": spec.test.map(|t| [t.from.ms(), t.to.ms()]),
        "params": params,
    });
    // ストレスシナリオの毀損の時刻は、分けた各期間の中になければならない（#15）。子の実行を作る前に
    // 確かめ、探索用の実行だけが記録されて親が失敗する形にしない
    if let Some(sc) = &base.scenario {
        for (role, range) in std::iter::once(("探索用（train）", spec.train))
            .chain(spec.test.map(|t| ("確認用（test）", t)))
        {
            sc.validate(&base.exec_model, &range).map_err(|e| {
                Error::Invalid(format!(
                    "パラメータ総当たりの{role}の期間でストレスシナリオを使えません（期間を分けるとき、\
                     exchange_haircut.at はそれぞれの期間の中にある必要があります。探索用と確認用で分けるなら、\
                     毀損のシナリオは期間を分けずに backtest で実行してください）: {e}"
                ))
            })?;
        }
    }
    let parent_strategy = format!("grid:{name}");
    let parent = recorder::insert_run(
        conn,
        &RunRecord {
            mode: "backtest",
            exchange: &base.exchange,
            watchlist_id,
            strategy: &parent_strategy,
            params_json: grid_json.to_string(),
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
            scenario_json: base.scenario.as_ref().map(|x| x.to_json().to_string()),
            deposits_json: ScheduledDeposit::to_json(&base.deposits),
            conditions_digest: None,
            initial_jpy: base.initial_jpy,
            code_version: base.code_version.as_deref(),
            data_from: spec.train.from,
            data_to: spec.test.map(|t| t.to).unwrap_or(spec.train.to),
            interval: base.interval.as_str(),
            split_role: None,
            parent_run_id: None,
            note: Some(PARENT_NOTE),
        },
    )?;
    // 親も、子を動かし終えるまで実行のロックを持つ（中断した実行と見分ける、#57）
    let _lock = super::lock_backtest_run(conn, parent)?;

    let result = (|| -> Result<Vec<GridRow>> {
        let mut rows = Vec::with_capacity(spec.combos.len());
        for p in &spec.combos {
            let run = |range, role: &str| -> Result<i64> {
                let mut cfg = base.clone();
                cfg.range = range;
                cfg.split_role = Some(role.to_string());
                cfg.parent_run_id = Some(parent);
                let mut s = p.build()?;
                Ok(run_backtest(db, catalog, s.as_mut(), &cfg)?.run_id)
            };
            let train_run = run(spec.train, "train")?;
            let test_run = spec.test.map(|t| run(t, "test")).transpose()?;
            rows.push(GridRow {
                params: p.clone(),
                train_run,
                test_run,
            });
        }
        Ok(rows)
    })();
    match result {
        Ok(rows) => {
            recorder::finish_run(conn, parent, "finished")?;
            Ok(GridResult {
                parent_run_id: parent,
                rows,
            })
        }
        Err(e) => {
            recorder::finish_run(conn, parent, "failed")?;
            Err(e)
        }
    }
}
