//! 実行中の記録（docs/architecture.md §10）。
//!
//! 価格・数量・金額は 10 進文字列で保存する。秘密情報は扱わない。

use rusqlite::{Connection, params};
use rust_decimal::Decimal;

use crate::Result;
use crate::domain::{ExecOutcome, OrderRequest, OrderSize, Timestamp, fmt_dec};
use crate::portfolio::CostBasisChange;

fn d(v: Decimal) -> String {
    fmt_dec(v)
}

pub struct RunRecord<'a> {
    pub mode: &'a str,
    pub exchange: &'a str,
    pub watchlist_id: Option<i64>,
    pub strategy: &'a str,
    pub params_json: String,
    pub fee_mode: &'a str,
    pub fee_exchange: Option<&'a str>,
    pub fee_override_json: Option<String>,
    pub exec_model_json: String,
    pub sweep_json: Option<String>,
    pub yield_json: Option<String>,
    /// 予定イベントのルール（`runs.event_rule_json`）。
    pub event_rule_json: Option<String>,
    /// 異常な値動きの検出ルール（`runs.anomaly_rule_json`）。
    pub anomaly_rule_json: Option<String>,
    /// 実行で使った市場イベントの写しの要約値（`runs.market_events_digest`）。
    pub market_events_digest: Option<String>,
    /// 税額の見込みに使う税率（`runs.tax_json`、#22）。
    pub tax_json: Option<String>,
    /// ストレスシナリオ（`runs.scenario_json`、#15）。
    pub scenario_json: Option<String>,
    /// 日付と額を指定した入金の予定（`runs.deposits_json`、#109）。
    pub deposits_json: Option<String>,
    /// 実行の開始時の条件の要約値（`runs.conditions_digest`、#17）。
    pub conditions_digest: Option<String>,
    pub initial_jpy: Decimal,
    pub code_version: Option<&'a str>,
    pub data_from: Timestamp,
    pub data_to: Timestamp,
    /// ローソク足の間隔（`runs.interval`）。
    pub interval: &'a str,
    pub split_role: Option<&'a str>,
    pub parent_run_id: Option<i64>,
    pub note: Option<&'a str>,
}

/// 実行を登録し、実行 ID を返す。ID は、今ある実行と消した実行（`deleted_runs`、#32）の最大の ID の次
/// （消した実行の ID を使い回さない）。
pub fn insert_run(conn: &Connection, r: &RunRecord) -> Result<i64> {
    conn.execute(
        "INSERT INTO runs (run_id, mode, exchange, watchlist_id, strategy, params_json, fee_mode, fee_exchange,
                           fee_override_json, exec_model_json, sweep_json, initial_jpy, code_version,
                           data_from, data_to, split_role, parent_run_id, started_at, status, note, yield_json,
                           event_rule_json, anomaly_rule_json, interval, market_events_digest, tax_json,
                           conditions_digest, scenario_json, deposits_json)
         VALUES ((SELECT MAX(COALESCE((SELECT MAX(run_id) FROM runs), 0),
                             COALESCE((SELECT MAX(run_id) FROM deleted_runs), 0)) + 1),
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, 'running', ?18, ?19,
                 ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
        params![
            r.mode,
            r.exchange,
            r.watchlist_id,
            r.strategy,
            r.params_json,
            r.fee_mode,
            r.fee_exchange,
            r.fee_override_json,
            r.exec_model_json,
            r.sweep_json,
            d(r.initial_jpy),
            r.code_version,
            r.data_from.ms(),
            r.data_to.ms(),
            r.split_role,
            r.parent_run_id,
            chrono::Utc::now().timestamp_millis(),
            r.note,
            r.yield_json,
            r.event_rule_json,
            r.anomaly_rule_json,
            r.interval,
            r.market_events_digest,
            r.tax_json,
            r.conditions_digest,
            r.scenario_json,
            r.deposits_json,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// シナリオで発生させた損失（`scenario_events`、#15）。
pub struct ScenarioEventRecord<'a> {
    pub ts: Timestamp,
    /// `delist_haircut` または `exchange_haircut`。
    pub kind: &'a str,
    /// 銘柄。`None` は取引所内の全資産（取引所内資産の毀損）。
    pub asset: Option<&'a str>,
    pub qty_lost: Option<Decimal>,
    pub jpy_value_lost: Decimal,
    pub note: Option<&'a str>,
}

pub fn insert_scenario_event(
    conn: &Connection,
    run_id: i64,
    exchange: &str,
    e: &ScenarioEventRecord,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO scenario_events (run_id, ts, kind, exchange, asset, qty_lost, jpy_value_lost, note)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run_id,
            e.ts.ms(),
            e.kind,
            exchange,
            e.asset,
            e.qty_lost.map(d),
            d(e.jpy_value_lost),
            e.note,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 実行で使う市場イベントの写しを保存する（`run_market_events`、#14）。
pub fn insert_run_market_events(
    conn: &Connection,
    run_id: i64,
    events: &[crate::catalog::MarketEvent],
) -> Result<()> {
    let mut stmt = conn.prepare(
        "INSERT INTO run_market_events (run_id, market_event_id, ts, schedule_type, category, title, known_at,
                                        window_from, window_to)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for e in events {
        stmt.execute(params![
            run_id,
            e.id,
            e.ts.ms(),
            if e.scheduled {
                "scheduled"
            } else {
                "unscheduled"
            },
            e.category,
            e.title,
            e.known_at.map(|k| k.ms()),
            e.window_from.ms(),
            e.window_to.ms(),
        ])?;
    }
    Ok(())
}

/// 実行の戦略パラメータ（`runs.params_json`）を更新する（積立の入金の起点を決めた後、#22）。
pub fn update_run_params(conn: &Connection, run_id: i64, params_json: &str) -> Result<()> {
    conn.execute(
        "UPDATE runs SET params_json = ?2 WHERE run_id = ?1",
        params![run_id, params_json],
    )?;
    Ok(())
}

pub fn finish_run(conn: &Connection, run_id: i64, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE runs SET status = ?2, finished_at = ?3 WHERE run_id = ?1",
        params![run_id, status, chrono::Utc::now().timestamp_millis()],
    )?;
    Ok(())
}

/// 中断した実行を再開する（#17）。デモの実行が `aborted`・`failed`（`allow_running` なら `running` も）のときだけ、
/// 状態を `running` に戻し、期間の終わりを置き換える。確認と更新を 1 つの文で行うので、同じ実行を 2 つのプロセスが
/// ほぼ同時に再開しようとしても、先に更新した方だけが `true` になる。
/// `checkpoint_ts` は再開の前に読んだ状態の写しの時刻。写しがその後に書き換わっていれば（別のプロセスが先に
/// 再開して進めた場合）、更新せずに `false` を返す。
pub fn resume_run(
    conn: &Connection,
    run_id: i64,
    data_to: Timestamp,
    allow_running: bool,
    checkpoint_ts: Timestamp,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE runs SET status = 'running', finished_at = NULL, failure_reason = NULL, data_to = ?2
         WHERE run_id = ?1 AND mode = 'paper'
           AND (status IN ('aborted', 'failed') OR (?3 AND status = 'running'))
           AND EXISTS (SELECT 1 FROM run_checkpoints c WHERE c.run_id = ?1 AND c.ts = ?4)",
        params![run_id, data_to.ms(), allow_running, checkpoint_ts.ms()],
    )?;
    Ok(n == 1)
}

/// 中断した区間を記録する（#17）。
pub fn insert_gap(
    conn: &Connection,
    run_id: i64,
    gap_from: Timestamp,
    gap_to: Timestamp,
    missed: usize,
    notes: &[String],
) -> Result<()> {
    conn.execute(
        "INSERT INTO run_gaps (run_id, gap_from, gap_to, missed, notes_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            run_id,
            gap_from.ms(),
            gap_to.ms(),
            missed as i64,
            serde_json::to_string(notes).unwrap_or_else(|_| "[]".into())
        ],
    )?;
    Ok(())
}

/// 再開の履歴（#17）。
pub struct ResumeRecord<'a> {
    pub checkpoint_ts: Timestamp,
    pub prev_status: &'a str,
    pub prev_failure_reason: Option<&'a str>,
    pub code_version: Option<&'a str>,
    pub conditions_digest: Option<&'a str>,
    pub warnings: &'a [String],
}

pub fn insert_resume(conn: &Connection, run_id: i64, r: &ResumeRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO run_resumes (run_id, resumed_at, checkpoint_ts, prev_status, prev_failure_reason,
                                  code_version, conditions_digest, warnings_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run_id,
            chrono::Utc::now().timestamp_millis(),
            r.checkpoint_ts.ms(),
            r.prev_status,
            r.prev_failure_reason,
            r.code_version,
            r.conditions_digest,
            serde_json::to_string(r.warnings).unwrap_or_else(|_| "[]".into())
        ],
    )?;
    Ok(())
}

/// 実行を失敗として終え、理由を残す（#17）。
pub fn fail_run(conn: &Connection, run_id: i64, reason: &str) -> Result<()> {
    conn.execute(
        "UPDATE runs SET status = 'failed', finished_at = ?2, failure_reason = ?3 WHERE run_id = ?1",
        params![run_id, chrono::Utc::now().timestamp_millis(), reason],
    )?;
    Ok(())
}

/// デモの実行の状態の写しを保存する（#17。1 実行に 1 行で、判断時刻ごとに書き換える）。
pub fn upsert_checkpoint(
    conn: &Connection,
    run_id: i64,
    ts: Timestamp,
    state_json: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO run_checkpoints (run_id, ts, state_json) VALUES (?1, ?2, ?3)
         ON CONFLICT (run_id) DO UPDATE SET ts = excluded.ts, state_json = excluded.state_json",
        params![run_id, ts.ms(), state_json],
    )?;
    Ok(())
}

/// 実行が `running` のままなら `failed` にする（すでに終わった状態は変えない）。
pub fn fail_if_running(conn: &Connection, run_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE runs SET status = 'failed', finished_at = ?2 WHERE run_id = ?1 AND status = 'running'",
        params![run_id, chrono::Utc::now().timestamp_millis()],
    )?;
    Ok(())
}

pub fn insert_benchmark(
    conn: &Connection,
    run_id: i64,
    name: &str,
    definition: &serde_json::Value,
) -> Result<()> {
    conn.execute(
        "INSERT INTO benchmarks (run_id, benchmark, definition_json) VALUES (?1, ?2, ?3)",
        params![run_id, name, definition.to_string()],
    )?;
    Ok(())
}

/// 比較基準の定義（`benchmarks.definition_json`）を更新する（一括購入の比較基準が最初に持った金額、#22）。
pub fn update_benchmark_definition(
    conn: &Connection,
    run_id: i64,
    name: &str,
    definition: &serde_json::Value,
) -> Result<()> {
    conn.execute(
        "UPDATE benchmarks SET definition_json = ?3 WHERE run_id = ?1 AND benchmark = ?2",
        params![run_id, name, definition.to_string()],
    )?;
    Ok(())
}

pub struct DecisionRecord<'a> {
    pub ts: Timestamp,
    pub held_asset: Option<&'a str>,
    pub universe: &'a [String],
    pub scores: &'a serde_json::Value,
    pub action: &'a str,
    pub target_asset: Option<&'a str>,
    pub reason: &'a str,
}

pub fn insert_decision(conn: &Connection, run_id: i64, r: &DecisionRecord) -> Result<i64> {
    conn.execute(
        "INSERT INTO decisions (run_id, ts, held_asset, universe_json, scores_json, action, target_asset, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run_id,
            r.ts.ms(),
            r.held_asset,
            serde_json::to_string(r.universe)?,
            r.scores.to_string(),
            r.action,
            r.target_asset,
            r.reason,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 注文と、約定していれば約定を記録する。約定 ID を返す。
pub fn insert_order_and_fill(
    conn: &Connection,
    run_id: i64,
    exchange: &str,
    decision_id: Option<i64>,
    ts: Timestamp,
    order: &OrderRequest,
    outcome: &ExecOutcome,
) -> Result<Option<i64>> {
    let (req_qty, req_jpy) = match order.size {
        OrderSize::BaseQty(q) => (Some(d(q)), None),
        OrderSize::QuoteBudget(b) => (None, Some(d(b))),
    };
    let (status, reject) = match outcome {
        ExecOutcome::Filled(_) => ("filled", None),
        ExecOutcome::Rejected(r) => ("rejected", Some(r.as_str())),
    };
    conn.execute(
        "INSERT INTO orders (run_id, decision_id, ts, exchange, pair, side, order_type, requested_qty,
                             requested_jpy, status, reject_reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'market', ?7, ?8, ?9, ?10)",
        params![
            run_id,
            decision_id,
            ts.ms(),
            exchange,
            order.pair,
            order.side.as_str(),
            req_qty,
            req_jpy,
            status,
            reject
        ],
    )?;
    let order_id = conn.last_insert_rowid();
    let ExecOutcome::Filled(f) = outcome else {
        return Ok(None);
    };
    conn.execute(
        "INSERT INTO fills (order_id, run_id, ts, exchange, pair, side, price, qty, fee_jpy, fee_rate,
                            fee_schedule_id, liquidity, ref_price, slippage_jpy)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            order_id,
            run_id,
            f.ts.ms(),
            exchange,
            order.pair,
            order.side.as_str(),
            d(f.price),
            d(f.qty),
            d(f.fee_jpy),
            d(f.fee_rate),
            f.fee_schedule_id,
            f.liquidity.as_str(),
            f.ref_price.map(d),
            d(f.slippage_jpy),
        ],
    )?;
    Ok(Some(conn.last_insert_rowid()))
}

/// 取得・処分の記録が参照する元の事象。
#[derive(Debug, Clone, Copy, Default)]
pub struct CostRefs {
    pub fill_id: Option<i64>,
    pub transfer_id: Option<i64>,
    pub income_event_id: Option<i64>,
    pub yield_event_id: Option<i64>,
    /// シナリオ上の毀損（`loss_writeoff`、#15）。
    pub scenario_event_id: Option<i64>,
}

pub fn insert_cost_basis(
    conn: &Connection,
    run_id: i64,
    exchange: &str,
    ts: Timestamp,
    c: &CostBasisChange,
    refs: CostRefs,
) -> Result<()> {
    conn.execute(
        "INSERT INTO cost_basis_events (run_id, ts, exchange, asset, kind, fill_id, transfer_id, income_event_id,
                                        yield_event_id, qty_change, jpy_amount, qty_after, avg_cost_after,
                                        realized_pnl_jpy, scenario_event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            run_id,
            ts.ms(),
            exchange,
            c.asset,
            c.kind,
            refs.fill_id,
            refs.transfer_id,
            refs.income_event_id,
            refs.yield_event_id,
            d(c.qty_change),
            d(c.jpy_amount),
            d(c.qty_after),
            d(c.avg_cost_after),
            d(c.realized_pnl_jpy),
            refs.scenario_event_id,
        ],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn insert_transfer(
    conn: &Connection,
    run_id: i64,
    exchange: &str,
    decision_id: Option<i64>,
    ts: Timestamp,
    asset: &str,
    qty: Decimal,
    fee_qty: Decimal,
    withdrawal_fee_id: Option<i64>,
    destination_label: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO transfers (run_id, decision_id, ts, exchange, asset, qty, fee_qty, withdrawal_fee_id,
                                destination_label, status)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'simulated')",
        params![
            run_id,
            decision_id,
            ts.ms(),
            exchange,
            asset,
            d(qty),
            d(fee_qty),
            withdrawal_fee_id,
            destination_label
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub struct EquityRecord {
    pub ts: Timestamp,
    pub jpy_balance: Decimal,
    pub holdings_json: serde_json::Value,
    pub locked_json: serde_json::Value,
    pub hot_jpy: Decimal,
    pub unprotected_jpy: Decimal,
    pub cold_btc: Decimal,
    pub total_jpy: Decimal,
    pub max_weight: Decimal,
    /// 元手と、その時点までの入金の累計。
    pub deposited_jpy: Decimal,
    /// この判断時刻に入金した場合の、入金直前の評価額（この判断時刻の価格）。入金がなければ `None`。
    pub pre_deposit_jpy: Option<Decimal>,
    /// 保有の含み損益（評価額 − 取得価額、#23）。
    pub unrealized_pnl_jpy: Decimal,
}

pub fn insert_equity(conn: &Connection, run_id: i64, e: &EquityRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO equity_snapshots (run_id, ts, jpy_balance, holdings_json, locked_json, hot_jpy,
                                       unprotected_jpy, cold_btc, total_jpy, max_weight, deposited_jpy,
                                       pre_deposit_jpy, unrealized_pnl_jpy)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            run_id,
            e.ts.ms(),
            d(e.jpy_balance),
            e.holdings_json.to_string(),
            e.locked_json.to_string(),
            d(e.hot_jpy),
            d(e.unprotected_jpy),
            d(e.cold_btc),
            d(e.total_jpy),
            d(e.max_weight.round_dp(6)),
            d(e.deposited_jpy),
            e.pre_deposit_jpy.map(d),
            d(e.unrealized_pnl_jpy),
        ],
    )?;
    Ok(())
}

/// 入金を記録する（#22）。`periods` は何期間分の入金か（予定の入金は 1）。
/// `kind` は `periodic`（積立の期間ごと）か `scheduled`（日付と額を指定した予定、#109）。
pub fn insert_deposit(
    conn: &Connection,
    run_id: i64,
    ts: Timestamp,
    amount: Decimal,
    periods: i64,
    deposited_after: Decimal,
    kind: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO deposits (run_id, ts, amount_jpy, periods, deposited_after, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            run_id,
            ts.ms(),
            d(amount),
            periods,
            d(deposited_after),
            kind
        ],
    )?;
    Ok(())
}

/// 段階の切替・延期の記録（#23）。
pub struct PhaseEventRecord<'a> {
    pub ts: Timestamp,
    /// `start` / `switch` / `postpone`
    pub kind: &'a str,
    pub phase_index: usize,
    pub strategy: &'a str,
    pub scheduled_at: Option<Timestamp>,
    pub holdings_cost_jpy: Decimal,
    pub holdings_value_jpy: Decimal,
    pub postponed_until: Option<Timestamp>,
    pub reason: &'a str,
}

pub fn insert_phase_event(conn: &Connection, run_id: i64, e: &PhaseEventRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO phase_events (run_id, ts, kind, phase_index, strategy, scheduled_at,
                                   holdings_cost_jpy, holdings_value_jpy, postponed_until, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            run_id,
            e.ts.ms(),
            e.kind,
            e.phase_index as i64,
            e.strategy,
            e.scheduled_at.map(|t| t.ms()),
            d(e.holdings_cost_jpy),
            d(e.holdings_value_jpy),
            e.postponed_until.map(|t| t.ms()),
            e.reason,
        ],
    )?;
    Ok(())
}

pub fn insert_benchmark_snapshot(
    conn: &Connection,
    run_id: i64,
    name: &str,
    ts: Timestamp,
    value: Decimal,
) -> Result<()> {
    conn.execute(
        "INSERT INTO benchmark_snapshots (run_id, benchmark, ts, value_jpy) VALUES (?1, ?2, ?3, ?4)",
        params![run_id, name, ts.ms(), d(value)],
    )?;
    Ok(())
}

/// 利回りサービスの事象（開始・解除申請・解除完了・途中解約）。
pub struct YieldEventRecord<'a> {
    pub decision_id: Option<i64>,
    pub ts: Timestamp,
    pub asset: &'a str,
    pub yield_program_id: i64,
    pub kind: &'a str,
    pub qty: Decimal,
    pub fee_qty: Decimal,
    pub available_at: Option<Timestamp>,
}

pub fn insert_yield_event(
    conn: &Connection,
    run_id: i64,
    exchange: &str,
    r: &YieldEventRecord,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO yield_events (run_id, decision_id, ts, exchange, asset, yield_program_id, kind, qty,
                                   fee_qty, available_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            run_id,
            r.decision_id,
            r.ts.ms(),
            exchange,
            r.asset,
            r.yield_program_id,
            r.kind,
            d(r.qty),
            d(r.fee_qty),
            r.available_at.map(|t| t.ms()),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 報酬・貸借料の受け取り（受取時の時価）。
#[allow(clippy::too_many_arguments)] // income_events の列にそのまま対応させる
pub fn insert_income(
    conn: &Connection,
    run_id: i64,
    exchange: &str,
    ts: Timestamp,
    asset: &str,
    kind: &str,
    qty: Decimal,
    unit_price: Decimal,
    yield_program_id: i64,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO income_events (run_id, ts, exchange, asset, kind, qty, unit_price_jpy, jpy_value,
                                    yield_program_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            run_id,
            ts.ms(),
            exchange,
            asset,
            kind,
            d(qty),
            d(unit_price),
            d(qty * unit_price),
            yield_program_id,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 約定に、その根拠にした板を結び付ける（`fills.book_snapshot_id`）。
pub fn link_fill_book_snapshot(conn: &Connection, fill_id: i64, snapshot_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE fills SET book_snapshot_id = ?2 WHERE fill_id = ?1",
        params![fill_id, snapshot_id],
    )?;
    Ok(())
}

/// 約定の根拠にした板を記録する（デモ執行）。
pub fn insert_book_snapshot(
    conn: &Connection,
    book: &crate::market_data::book::OrderBook,
) -> Result<i64> {
    use crate::market_data::book::OrderBook;
    conn.execute(
        "INSERT INTO book_snapshots (exchange, pair, ts, bids_json, asks_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            book.exchange,
            book.pair,
            book.ts.ms(),
            OrderBook::levels_json(&book.bids).to_string(),
            OrderBook::levels_json(&book.asks).to_string(),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}
