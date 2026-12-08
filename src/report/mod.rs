//! 実行結果の要約と CSV 出力。

pub mod book;
pub mod events;
pub mod gaps;
pub mod phases;
pub mod risk;
pub mod tax;
pub mod walk_forward;

use std::io::Write;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension};

use rust_decimal::Decimal;

use crate::domain::parse_dec;
use crate::{Error, Result};

/// CSV に出力できるテーブル・ビュー（実行 ID で絞り込む）。
pub const EXPORTABLE: &[&str] = &[
    "decisions",
    "orders",
    "fills",
    "cost_basis_events",
    "transfers",
    "equity_snapshots",
    "benchmark_snapshots",
    "v_daily_pnl",
    "v_vs_benchmark",
    "v_benchmark_final",
    "v_event_pnl_split",
    "run_market_events",
    "v_tax_yearly_moving_avg",
];

fn value_to_string(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(_) => "<blob>".into(),
    }
}

/// 実行 ID で絞り込んだテーブル・ビューを CSV で書き出す。
pub fn export_csv<W: Write>(conn: &Connection, run_id: i64, table: &str, out: W) -> Result<usize> {
    if !EXPORTABLE.contains(&table) {
        return Err(Error::Invalid(format!(
            "出力できないテーブルです: {table}（対象: {}）",
            EXPORTABLE.join(", ")
        )));
    }
    // テーブル名は上の一覧で検証済み
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table} WHERE run_id = ?1"))?;
    let cols: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
    let mut w = csv::Writer::from_writer(out);
    w.write_record(&cols)?;
    let mut rows = stmt.query([run_id])?;
    let mut n = 0;
    while let Some(row) = rows.next()? {
        let rec: Vec<String> = (0..cols.len())
            .map(|i| row.get_ref(i).map(value_to_string))
            .collect::<std::result::Result<_, _>>()?;
        w.write_record(&rec)?;
        n += 1;
    }
    w.flush()?;
    Ok(n)
}

/// 1 回の実行の成績（金額はすべて `Decimal`）。
#[derive(Debug, Clone, PartialEq)]
pub struct RunMetrics {
    pub run_id: i64,
    pub mode: String,
    pub exchange: String,
    pub strategy: String,
    pub params_json: String,
    pub fee_mode: String,
    pub fee_exchange: String,
    pub split_role: Option<String>,
    pub initial_jpy: Decimal,
    pub final_total_jpy: Option<Decimal>,
    /// 損益率。入金のある実行（積立、#22）では入金を考えた時間加重の損益率。
    pub total_return: Option<Decimal>,
    /// 元手を起点にした最大ドローダウン（比率。入金のある実行では時間加重の指数で求める）。
    pub max_drawdown: Decimal,
    /// 最終時点の元手と入金の累計（#22）。評価額の記録がなければ None。
    pub final_deposited_jpy: Option<Decimal>,
    /// 入金の回数と合計（元手を除く、#22）。
    pub deposits: u64,
    pub deposits_jpy: Decimal,
    pub avg_max_weight: Option<Decimal>,
    pub fills: u64,
    pub fee_jpy: Decimal,
    pub slippage_jpy: Decimal,
    /// 比較基準ごとの最終評価額（記録がなければ None）。
    pub benchmarks: Vec<(String, Option<Decimal>)>,
    /// 利確分の移し先（`runs.sweep_json` の destination）。移送しなければ None。
    pub sweep_destination: Option<String>,
    /// 最終時点の取引所内の評価額（利回りサービス中を含む）。
    pub final_hot_jpy: Option<Decimal>,
    /// 最終時点で取引所破綻時に保全されない評価額（貸出中など）。
    pub final_unprotected_jpy: Option<Decimal>,
    /// ステーキング報酬・貸借料の合計（受取時の時価）。
    pub staking_income_jpy: Decimal,
    pub lending_income_jpy: Decimal,
    /// 利回りサービス中のため売却・乗り換えできなかった判断の回数（`decisions.action = 'blocked'`）。
    pub blocked: u64,
    /// 予定イベントのルール（`runs.event_rule_json`）。使っていなければ None。
    pub event_rule_json: Option<String>,
    /// 異常な値動きの検出ルール（`runs.anomaly_rule_json`）。使っていなければ None。
    pub anomaly_rule_json: Option<String>,
    /// 予定イベントのルールで見送った判断の回数（`skipped_event`）。
    pub skipped_event: u64,
    /// 異常な値動きの検出で見送った判断の回数（`skipped_anomaly`）。
    pub skipped_anomaly: u64,
    /// デモで判断に必要な足が足りず見送った判断の回数（`skipped_data`）。
    pub skipped_data: u64,
}

impl RunMetrics {
    pub fn benchmark(&self, name: &str) -> Option<Decimal> {
        self.benchmarks
            .iter()
            .find(|(b, _)| b == name)
            .and_then(|(_, v)| *v)
    }

    /// 最終評価額 − 比較基準の最終評価額。
    pub fn diff_vs(&self, name: &str) -> Option<Decimal> {
        Some(self.final_total_jpy? - self.benchmark(name)?)
    }
}

/// 入金を考えた損益率（時間加重）を順に積み上げる（#22）。
///
/// 各区間の損益率は「評価額 ÷（前の評価額 ＋ その区間の入金）− 1」とし、入金を利益と取り違えない。
/// 入金直前の評価額（`pre_deposit`）が分かれば、区間を入金の前後で分け、入金前の値動きを
/// 「入金直前の評価額 ÷ 前の評価額」、入金後を「評価額 ÷（入金直前の評価額 ＋ 入金）」として掛け合わせる。
/// 入金のない実行では、評価額 ÷ 元手 − 1 と同じになる。最大ドローダウンもこの指数で求める
/// （入金で評価額が増えても、下落が隠れない）。`deposited` は元手と入金の累計（減ることはない前提で、
/// 前の値より小さければ入金なしとして扱う）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TwrIndex {
    prev_value: Decimal,
    prev_deposited: Decimal,
    index: Decimal,
    peak: Decimal,
    /// 指数の最大ドローダウン（比率）。
    pub max_drawdown: Decimal,
    /// 損益率を計算できた区間の数。
    pub steps: usize,
}

impl TwrIndex {
    /// `start_value`・`start_deposited` は起点の評価額と入金の累計（通常はどちらも元手）。
    pub fn new(start_value: Decimal, start_deposited: Decimal) -> Self {
        TwrIndex {
            prev_value: start_value,
            prev_deposited: start_deposited,
            index: Decimal::ONE,
            peak: Decimal::ONE,
            max_drawdown: Decimal::ZERO,
            steps: 0,
        }
    }

    /// 次の評価額を加え、その区間の損益率と損益（円。入金を除く）を返す。起点が 0 なら `None`。
    /// `pre_deposit` はこの時点で入金した場合の、入金直前の評価額（分からなければ `None`）。
    pub fn push(
        &mut self,
        value: Decimal,
        deposited: Decimal,
        pre_deposit: Option<Decimal>,
    ) -> Option<(Decimal, Decimal)> {
        let flow = (deposited - self.prev_deposited).max(Decimal::ZERO);
        let prev = self.prev_value;
        let pnl = value - prev - flow;
        self.prev_value = value;
        self.prev_deposited = self.prev_deposited.max(deposited);
        let factor = match pre_deposit {
            // 入金の前後で区間を分ける（前の評価額が 0 なら、入金前の値動きはない）
            Some(pre) if flow > Decimal::ZERO => {
                let before = if prev > Decimal::ZERO {
                    pre / prev
                } else {
                    Decimal::ONE
                };
                let base = pre + flow;
                if base <= Decimal::ZERO {
                    return None;
                }
                // 入金直前の点でも高値と下落を更新する（入金前の高値からの下落を取りこぼさない）
                self.mark(self.index * before);
                before * (value / base)
            }
            _ => {
                let base = prev + flow;
                if base <= Decimal::ZERO {
                    return None;
                }
                value / base
            }
        };
        let r = factor - Decimal::ONE;
        self.index *= Decimal::ONE + r;
        self.mark(self.index);
        self.steps += 1;
        Some((r, pnl))
    }

    /// 指数の点で高値と最大ドローダウンを更新する。
    fn mark(&mut self, index: Decimal) {
        self.peak = self.peak.max(index);
        if self.peak > Decimal::ZERO {
            self.max_drawdown = self.max_drawdown.max((self.peak - index) / self.peak);
        }
    }

    /// ここまでの指数（起点を 1 とする）。
    pub fn index(&self) -> Decimal {
        self.index
    }

    /// ここまでの損益率（時間加重）。区間がなければ `None`。
    pub fn total_return(&self) -> Option<Decimal> {
        (self.steps > 0).then(|| self.index - Decimal::ONE)
    }
}

/// 実行の成績を求める。保存した 10 進文字列を `Decimal` で読み、f64 を使わない。
/// すべての照会を 1 つの読み取りスナップショット（SAVEPOINT）の中で行い、実行中の書き込みと混ざらないようにする。
/// SAVEPOINT は呼び出し側がトランザクションを開いていても入れ子にできる。
pub fn metrics(conn: &Connection, run_id: i64) -> Result<RunMetrics> {
    conn.execute_batch("SAVEPOINT report_metrics")?;
    let result = metrics_inner(conn, run_id);
    // 読み取りのみなので、成功・失敗のどちらでも RELEASE で閉じる
    conn.execute_batch("RELEASE report_metrics")?;
    result
}

fn metrics_inner(conn: &Connection, run_id: i64) -> Result<RunMetrics> {
    let row = conn.query_row(
        "SELECT mode, exchange, strategy, params_json, fee_mode, COALESCE(fee_exchange, exchange), initial_jpy, split_role,
                json_extract(sweep_json, '$.destination'), event_rule_json, anomaly_rule_json
         FROM runs WHERE run_id = ?1",
        [run_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
            ))
        },
    );
    let (
        mode,
        exchange,
        strategy,
        params_json,
        fee_mode,
        fee_exchange,
        init,
        split_role,
        sweep_destination,
        event_rule_json,
        anomaly_rule_json,
    ) = match row {
        Ok(r) => r,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(Error::NotFound(format!("実行 {run_id}")));
        }
        Err(e) => return Err(e.into()),
    };
    let initial_jpy = parse_dec(&init)?;

    // 評価額の推移。ドローダウンの起点は元手（初回の売買コストによる下落も含める）
    let mut stmt = conn.prepare(
        "SELECT total_jpy, max_weight, hot_jpy, unprotected_jpy, deposited_jpy, pre_deposit_jpy FROM equity_snapshots
         WHERE run_id = ?1 ORDER BY ts",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut twr = TwrIndex::new(initial_jpy, initial_jpy);
    let mut last = None::<Decimal>;
    let mut last_deposited = None::<Decimal>;
    let (mut weight_sum, mut n) = (Decimal::ZERO, 0u32);
    let (mut last_hot, mut last_unprotected) = (None::<Decimal>, None::<Decimal>);
    for row in rows {
        let (total, w, hot, unprotected, deposited, pre) = row?;
        last_hot = Some(parse_dec(&hot)?);
        last_unprotected = Some(parse_dec(&unprotected)?);
        let total = parse_dec(&total)?;
        // 入金の累計が元手より小さい行（列の既定値のままの行）は、元手だけとして扱う
        let deposited = parse_dec(&deposited)?.max(initial_jpy);
        twr.push(total, deposited, pre.as_deref().map(parse_dec).transpose()?);
        weight_sum += parse_dec(&w)?;
        n += 1;
        last = Some(total);
        last_deposited = Some(deposited);
    }
    let (deposits, deposits_jpy): (i64, Option<String>) = conn.query_row(
        "SELECT COUNT(*), (SELECT deposited_after FROM deposits WHERE run_id = ?1 ORDER BY ts DESC, deposit_id DESC LIMIT 1)
         FROM deposits WHERE run_id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let deposits_jpy = deposits_jpy
        .as_deref()
        .map(parse_dec)
        .transpose()?
        .map_or(Decimal::ZERO, |d| d - initial_jpy);

    let mut stmt = conn.prepare("SELECT fee_jpy, slippage_jpy FROM fills WHERE run_id = ?1")?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let (mut fills, mut fee_jpy, mut slippage_jpy) = (0u64, Decimal::ZERO, Decimal::ZERO);
    for row in rows {
        let (f, s) = row?;
        fee_jpy += parse_dec(&f)?;
        slippage_jpy += parse_dec(&s)?;
        fills += 1;
    }

    let mut stmt = conn.prepare(
        "SELECT b.benchmark,
                (SELECT value_jpy FROM benchmark_snapshots x
                  WHERE x.run_id = b.run_id AND x.benchmark = b.benchmark ORDER BY x.ts DESC LIMIT 1)
         FROM benchmarks b WHERE b.run_id = ?1 ORDER BY b.benchmark",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut benchmarks = Vec::new();
    for row in rows {
        let (b, v) = row?;
        benchmarks.push((b, v.as_deref().map(parse_dec).transpose()?));
    }

    let mut stmt = conn.prepare("SELECT kind, jpy_value FROM income_events WHERE run_id = ?1")?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let (mut staking_income_jpy, mut lending_income_jpy) = (Decimal::ZERO, Decimal::ZERO);
    for row in rows {
        let (kind, v) = row?;
        match kind.as_str() {
            "staking_reward" => staking_income_jpy += parse_dec(&v)?,
            _ => lending_income_jpy += parse_dec(&v)?,
        }
    }
    let count_action = |action: &str| -> Result<u64> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM decisions WHERE run_id = ?1 AND action = ?2",
            rusqlite::params![run_id, action],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    };
    let blocked = count_action("blocked")?;
    let skipped_event = count_action("skipped_event")?;
    let skipped_anomaly = count_action("skipped_anomaly")?;
    let skipped_data = count_action("skipped_data")?;

    Ok(RunMetrics {
        run_id,
        mode,
        exchange,
        strategy,
        params_json,
        fee_mode,
        fee_exchange,
        split_role,
        initial_jpy,
        final_total_jpy: last,
        total_return: twr.total_return(),
        max_drawdown: twr.max_drawdown,
        final_deposited_jpy: last_deposited,
        deposits: deposits as u64,
        deposits_jpy,
        avg_max_weight: (n > 0).then(|| weight_sum / Decimal::from(n)),
        fills,
        fee_jpy,
        slippage_jpy,
        benchmarks,
        sweep_destination,
        final_hot_jpy: last_hot,
        final_unprotected_jpy: last_unprotected,
        staking_income_jpy,
        lending_income_jpy,
        blocked,
        event_rule_json,
        anomaly_rule_json,
        skipped_event,
        skipped_anomaly,
        skipped_data,
    })
}

/// 取引所破綻を仮定した最終評価額: 移送済み ＋ 保全される取引所内資産 ×（1 − `haircut`）
/// ＋ 保全されない取引所内資産 ×（1 − `unprotected_haircut`）。
/// 時系列のシナリオではなく、最終時点の内訳に損失率を当てた参考値。
pub fn value_after_exchange_failure(
    m: &RunMetrics,
    haircut: Decimal,
    unprotected_haircut: Decimal,
) -> Option<Decimal> {
    let total = m.final_total_jpy?;
    let hot = m.final_hot_jpy?;
    let unprotected = m.final_unprotected_jpy.unwrap_or_default();
    let cold = total - hot;
    Some(
        cold + (hot - unprotected) * (Decimal::ONE - haircut)
            + unprotected * (Decimal::ONE - unprotected_haircut),
    )
}

/// 取引所破綻時の損失率（比較表の参考値）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FailureHaircut {
    /// 保全される取引所内資産の損失率。
    pub protected: Decimal,
    /// 保全されない取引所内資産（貸出中など）の損失率。
    pub unprotected: Decimal,
}

/// 比較表の 1 行（`compare` の表と CSV で共通）。
#[derive(Debug, Clone, PartialEq)]
pub struct CompareRow {
    pub metrics: RunMetrics,
    pub status: String,
    /// 移送済みの評価額（最終評価額 − 取引所内の評価額）。
    pub cold_jpy: Option<Decimal>,
    /// 取引所破綻を仮定した評価額（損失率を指定したときだけ）。
    pub after_failure_jpy: Option<Decimal>,
    /// ストレスシナリオの設定（`runs.scenario_json`、#15）。
    pub scenario_json: Option<String>,
    /// シナリオで発生させた損失の合計（`scenario_events.jpy_value_lost`）。
    pub scenario_loss_jpy: Decimal,
    /// 取引所内資産の毀損を設定したのに、指定時刻以後に判断時刻がなく当てなかったか。
    pub exchange_haircut_skipped: bool,
}

impl CompareRow {
    /// 手数料の当て方の表示。別の取引所の手数料体系を当てた仮定比較ならその取引所を示す。
    pub fn fee_label(&self) -> String {
        let m = &self.metrics;
        match m.fee_mode.as_str() {
            "fixed" => "固定料率".to_string(),
            _ if m.fee_exchange != m.exchange => format!("{} の体系", m.fee_exchange),
            _ => "履歴".to_string(),
        }
    }

    /// ストレスシナリオの表示（使っていなければ "-"）。
    pub fn scenario_label(&self) -> String {
        let label = scenario_label(self.scenario_json.as_deref());
        if self.exchange_haircut_skipped {
            format!("{label}（毀損は未適用）")
        } else {
            label
        }
    }

    /// 予定イベント・異常な値動きのルールの表示（使っていなければ "-"）。
    pub fn rule_label(&self) -> String {
        let m = &self.metrics;
        let mut parts = Vec::new();
        if let Some(j) = &m.event_rule_json {
            let mode = serde_json::from_str::<serde_json::Value>(j)
                .ok()
                .and_then(|v| v.get("mode").and_then(|x| x.as_str()).map(str::to_string))
                .unwrap_or_default();
            parts.push(format!("予定イベント（{mode}）"));
        }
        if m.anomaly_rule_json.is_some() {
            parts.push("異常な値動き".to_string());
        }
        if parts.is_empty() {
            "-".to_string()
        } else {
            parts.join("＋")
        }
    }
}

/// 比較する実行の成績を集める。
pub fn compare_rows(
    conn: &Connection,
    run_ids: &[i64],
    haircut: Option<FailureHaircut>,
) -> Result<Vec<CompareRow>> {
    // 成績・状態・シナリオの損失を 1 つの読み取りスナップショットで読む（実行中の書き込みと混ぜない）
    conn.execute_batch("SAVEPOINT report_compare")?;
    let result = compare_rows_inner(conn, run_ids, haircut);
    // 読み取りのみなので、成功・失敗のどちらでも RELEASE で閉じる
    conn.execute_batch("RELEASE report_compare")?;
    result
}

fn compare_rows_inner(
    conn: &Connection,
    run_ids: &[i64],
    haircut: Option<FailureHaircut>,
) -> Result<Vec<CompareRow>> {
    let mut out = Vec::new();
    for &id in run_ids {
        let m = metrics(conn, id)?;
        // 正常に終わっていない実行は、最後に記録した評価額を最終値として並べてしまわないよう状態を示す
        let status: String =
            conn.query_row("SELECT status FROM runs WHERE run_id = ?1", [id], |r| {
                r.get(0)
            })?;
        let cold_jpy = match (m.final_total_jpy, m.final_hot_jpy) {
            (Some(t), Some(h)) => Some(t - h),
            _ => None,
        };
        let after_failure_jpy =
            haircut.and_then(|h| value_after_exchange_failure(&m, h.protected, h.unprotected));
        let scenario_json: Option<String> = conn.query_row(
            "SELECT scenario_json FROM runs WHERE run_id = ?1",
            [id],
            |r| r.get(0),
        )?;
        let exchange_haircut_skipped =
            exchange_haircut_skipped(conn, id, scenario_json.as_deref())?;
        let mut scenario_loss_jpy = Decimal::ZERO;
        let mut stmt =
            conn.prepare("SELECT jpy_value_lost FROM scenario_events WHERE run_id = ?1")?;
        for v in stmt.query_map([id], |r| r.get::<_, String>(0))? {
            scenario_loss_jpy += parse_dec(&v?)?;
        }
        out.push(CompareRow {
            metrics: m,
            status,
            cold_jpy,
            after_failure_jpy,
            scenario_json,
            scenario_loss_jpy,
            exchange_haircut_skipped,
        });
    }
    Ok(out)
}

/// 同じ戦略・パラメータ・期間・足の間隔・元手・移送と利回りサービスの設定で、取引所または手数料の当て方だけが
/// 異なる実行を探す（基準の実行を含め、実行 ID の順）。総当たりの親の実行は含めない。
pub fn exchange_peers(conn: &Connection, run_id: i64) -> Result<Vec<i64>> {
    let found: Option<i64> = conn
        .query_row("SELECT run_id FROM runs WHERE run_id = ?1", [run_id], |r| {
            r.get(0)
        })
        .optional()?;
    if found.is_none() {
        return Err(Error::NotFound(format!("実行 {run_id}")));
    }
    let mut stmt = conn.prepare(
        "SELECT p.run_id FROM runs p JOIN runs b ON b.run_id = ?1
         WHERE p.strategy = b.strategy AND p.params_json = b.params_json
           AND p.data_from IS b.data_from AND p.data_to IS b.data_to AND p.interval = b.interval
           AND p.initial_jpy = b.initial_jpy
           AND p.sweep_json IS b.sweep_json AND p.yield_json IS b.yield_json
           AND p.scenario_json IS b.scenario_json AND p.deposits_json IS b.deposits_json
           AND p.market_events_digest IS b.market_events_digest
           AND p.event_rule_json IS b.event_rule_json AND p.anomaly_rule_json IS b.anomaly_rule_json
           AND p.mode = b.mode AND p.strategy NOT LIKE 'grid:%' AND p.strategy NOT LIKE 'set:%'
         ORDER BY p.run_id",
    )?;
    let ids = stmt
        .query_map([run_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// 親の実行（パラメータ総当たり・複数パターンの比較）に紐づく実行（実行 ID の順）。
pub fn children_of(conn: &Connection, parent: i64) -> Result<Vec<i64>> {
    let found: Option<i64> = conn
        .query_row("SELECT run_id FROM runs WHERE run_id = ?1", [parent], |r| {
            r.get(0)
        })
        .optional()?;
    if found.is_none() {
        return Err(Error::NotFound(format!("実行 {parent}")));
    }
    let mut stmt =
        conn.prepare("SELECT run_id FROM runs WHERE parent_run_id = ?1 ORDER BY run_id")?;
    let ids = stmt
        .query_map([parent], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// ストレスシナリオ（`runs.scenario_json`）の表示（使っていなければ "-"）。
pub fn scenario_label(json: Option<&str>) -> String {
    let Some(v) = json.and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok()) else {
        return "-".to_string();
    };
    let rate = |x: &serde_json::Value| {
        x.as_str()
            .and_then(|s| crate::domain::parse_dec(s).ok())
            .map(|v| format!("{}%", (v * Decimal::ONE_HUNDRED).round_dp(2).normalize()))
            .unwrap_or_else(|| "?".into())
    };
    let mut parts = Vec::new();
    if let Some(x) = v.get("delist_haircut") {
        parts.push(format!("換金割引 {}", rate(x)));
    }
    if let Some(h) = v.get("exchange_haircut") {
        parts.push(format!(
            "毀損 {} {}（保全されない分 {}）",
            h.get("at").and_then(|a| a.as_str()).unwrap_or("?"),
            rate(&h["rate"]),
            rate(&h["unprotected_rate"])
        ));
    }
    parts.join("＋")
}

/// 取引所内資産の毀損を設定したのに当てなかったか（指定時刻以後に判断時刻がなかった）。
/// 当てた場合は損失が 0 でも `scenario_events` に 1 行を記録するので、行がないことで見分ける。
/// 途中で止まった実行（finished 以外）は、まだ当てていないだけの場合があるので未適用とはしない。
/// 親の実行（パラメータ総当たり・複数パターンの比較）は自分では売買せず、子の実行が当てるので対象外。
fn exchange_haircut_skipped(conn: &Connection, run_id: i64, json: Option<&str>) -> Result<bool> {
    let configured = json
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .is_some_and(|v| v.get("exchange_haircut").is_some());
    if !configured {
        return Ok(false);
    }
    let (status, strategy, applied): (String, String, i64) = conn.query_row(
        "SELECT status, strategy, (SELECT COUNT(*) FROM scenario_events
                                   WHERE run_id = ?1 AND kind = 'exchange_haircut')
         FROM runs WHERE run_id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let parent = strategy.starts_with("grid:") || strategy.starts_with("set:");
    Ok(!parent && status == "finished" && applied == 0)
}

/// ストレスシナリオ（#15）の要約。シナリオのない実行では空。
fn scenario_lines(conn: &Connection, run_id: i64) -> Result<String> {
    let json: Option<String> = conn.query_row(
        "SELECT scenario_json FROM runs WHERE run_id = ?1",
        [run_id],
        |r| r.get(0),
    )?;
    let Some(json) = json else {
        return Ok(String::new());
    };
    let label = scenario_label(Some(&json));
    let mut stmt = conn.prepare(
        "SELECT ts, kind, asset, jpy_value_lost, note FROM scenario_events WHERE run_id = ?1
         ORDER BY ts, scenario_event_id",
    )?;
    let rows = stmt
        .query_map([run_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut total = Decimal::ZERO;
    let mut lines = String::new();
    for (ts, kind, asset, v, note) in rows {
        let v = parse_dec(&v)?;
        total += v;
        let what = match kind.as_str() {
            "delist_haircut" => format!("換金割引 {}", asset.unwrap_or_default()),
            _ => "取引所内資産の毀損".to_string(),
        };
        lines.push_str(&format!(
            "  {} {what}: {}{}\n",
            crate::domain::Timestamp(ts).to_jst_string(),
            yen(v),
            note.map(|n| format!("（{n}）")).unwrap_or_default()
        ));
    }
    if exchange_haircut_skipped(conn, run_id, Some(&json))? {
        lines.push_str(
            "  取引所内資産の毀損は、指定時刻以後に判断時刻がなかったため当てていません\n",
        );
    }
    Ok(format!(
        "ストレスシナリオ {label}: 仮定の損失の合計 {}（損失率は設定した仮定の値）\n{lines}",
        yen(total)
    ))
}

/// ストレスシナリオ（`runs.scenario_json`）だけが異なる実行を探す（基準の実行を含め、実行 ID の順、#15）。
/// 取引所・手数料の当て方・約定モデル・銘柄リスト・戦略・パラメータ・期間・足の間隔・元手・移送と利回りサービス・
/// 予定イベントと異常な値動きのルールが同じ実行を並べる。総当たりの親の実行は含めない。
pub fn scenario_peers(conn: &Connection, run_id: i64) -> Result<Vec<i64>> {
    let found: Option<i64> = conn
        .query_row("SELECT run_id FROM runs WHERE run_id = ?1", [run_id], |r| {
            r.get(0)
        })
        .optional()?;
    if found.is_none() {
        return Err(Error::NotFound(format!("実行 {run_id}")));
    }
    let mut stmt = conn.prepare(
        "SELECT p.run_id FROM runs p JOIN runs b ON b.run_id = ?1
         WHERE p.exchange = b.exchange AND p.fee_mode = b.fee_mode
           AND p.fee_exchange IS b.fee_exchange AND p.fee_override_json IS b.fee_override_json
           AND p.exec_model_json = b.exec_model_json AND p.watchlist_id IS b.watchlist_id
           AND p.strategy = b.strategy AND p.params_json = b.params_json
           AND p.data_from IS b.data_from AND p.data_to IS b.data_to AND p.interval = b.interval
           AND p.initial_jpy = b.initial_jpy
           AND p.sweep_json IS b.sweep_json AND p.yield_json IS b.yield_json
           AND p.market_events_digest IS b.market_events_digest
           AND p.event_rule_json IS b.event_rule_json AND p.anomaly_rule_json IS b.anomaly_rule_json
           AND p.mode = b.mode AND p.strategy NOT LIKE 'grid:%' AND p.strategy NOT LIKE 'set:%'
         ORDER BY p.run_id",
    )?;
    let ids = stmt
        .query_map([run_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// 予定イベント・異常な値動きのルールだけが異なる実行を探す（基準の実行を含め、実行 ID の順）。
/// 取引所・手数料の当て方・約定モデル・銘柄リスト・戦略・パラメータ・期間・足の間隔・元手・移送と利回りサービスの設定が
/// 同じ実行を並べる（docs/architecture.md §13.2、§13.3）。総当たりの親の実行は含めない。
pub fn rule_peers(conn: &Connection, run_id: i64) -> Result<Vec<i64>> {
    let found: Option<i64> = conn
        .query_row("SELECT run_id FROM runs WHERE run_id = ?1", [run_id], |r| {
            r.get(0)
        })
        .optional()?;
    if found.is_none() {
        return Err(Error::NotFound(format!("実行 {run_id}")));
    }
    let mut stmt = conn.prepare(
        "SELECT p.run_id FROM runs p JOIN runs b ON b.run_id = ?1
         WHERE p.exchange = b.exchange AND p.fee_mode = b.fee_mode
           AND p.fee_exchange IS b.fee_exchange AND p.fee_override_json IS b.fee_override_json
           AND p.exec_model_json = b.exec_model_json AND p.watchlist_id IS b.watchlist_id
           AND p.strategy = b.strategy AND p.params_json = b.params_json
           AND p.data_from IS b.data_from AND p.data_to IS b.data_to AND p.interval = b.interval
           AND p.initial_jpy = b.initial_jpy
           AND p.sweep_json IS b.sweep_json AND p.yield_json IS b.yield_json
           AND p.scenario_json IS b.scenario_json AND p.deposits_json IS b.deposits_json
           AND p.market_events_digest IS b.market_events_digest
           AND p.mode = b.mode AND p.strategy NOT LIKE 'grid:%' AND p.strategy NOT LIKE 'set:%'
         ORDER BY p.run_id",
    )?;
    let ids = stmt
        .query_map([run_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// 複数の実行を並べて比較する（取引所の比較、移し先の比較など）。
pub fn compare_table(
    conn: &Connection,
    run_ids: &[i64],
    haircut: Option<FailureHaircut>,
) -> Result<String> {
    let rows = compare_rows(conn, run_ids, haircut)?;
    let mut s = String::from(
        "実行 | 状態 | 取引所 | 手数料 | 戦略 | 移し先 | ルール | シナリオ | 最終評価額 | 損益率 | BTC保有との差 | 最大DD | 約定 | 手数料合計 | 滑り | うち移送済み | うち保全されない分 | 報酬・貸借料 | 動けなかった判断 | ルールで見送り | シナリオの損失",
    );
    if let Some(h) = haircut {
        s.push_str(&format!(
            " | 破綻を仮定した評価額（損失率 {} / 保全されない分 {}）",
            pct(h.protected),
            pct(h.unprotected)
        ));
    }
    s.push('\n');
    let opt = |v: Option<Decimal>| v.map(yen).unwrap_or_else(|| "-".into());
    for r in &rows {
        let m = &r.metrics;
        s.push_str(&format!(
            "{} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}",
            m.run_id,
            r.status,
            m.exchange,
            r.fee_label(),
            m.strategy,
            m.sweep_destination.as_deref().unwrap_or("-"),
            r.rule_label(),
            r.scenario_label(),
            opt(m.final_total_jpy),
            m.total_return.map(pct).unwrap_or_else(|| "-".into()),
            m.diff_vs("hold:BTC")
                .map(signed_yen)
                .unwrap_or_else(|| "-".into()),
            pct(m.max_drawdown),
            m.fills,
            yen(m.fee_jpy),
            yen(m.slippage_jpy),
            opt(r.cold_jpy),
            opt(m.final_unprotected_jpy),
            yen(m.staking_income_jpy + m.lending_income_jpy),
            m.blocked,
            m.skipped_event + m.skipped_anomaly,
            if r.scenario_json.is_some() {
                yen(r.scenario_loss_jpy)
            } else {
                "-".into()
            }
        ));
        if haircut.is_some() {
            s.push_str(&format!(" | {}", opt(r.after_failure_jpy)));
        }
        s.push('\n');
    }
    s.push_str("※ BTC保有との差は、その実行と同じ取引所の価格・手数料で BTC を保有し続けた場合との差です。\n");
    s.push_str("※ 状態が finished 以外の実行は、途中で止まった時点の評価額です。\n");
    if haircut.is_some() {
        s.push_str("※ 破綻を仮定した評価額は、最終時点の内訳に損失率を当てた参考値です。\n");
    }
    if rows.iter().any(|r| r.scenario_json.is_some()) {
        s.push_str("※ シナリオは、実行の途中で仮定の損失（換金割引・取引所内資産の毀損）を発生させた実行です。損失率は設定した仮定の値です。\n");
    }
    s.push_str("※ 本ツールは投資助言を行いません。結果は検証用の参考値です。\n");
    Ok(s)
}

/// 比較表を CSV で書き出す。書いた行数（見出しを除く）を返す。
pub fn compare_csv<W: Write>(
    conn: &Connection,
    run_ids: &[i64],
    haircut: Option<FailureHaircut>,
    out: W,
) -> Result<usize> {
    let rows = compare_rows(conn, run_ids, haircut)?;
    let mut w = csv::Writer::from_writer(out);
    w.write_record([
        "run_id",
        "status",
        "exchange",
        "fee_mode",
        "fee_exchange",
        "strategy",
        "params_json",
        "split_role",
        "sweep_destination",
        "initial_jpy",
        "final_total_jpy",
        "total_return",
        "diff_vs_hold_btc_jpy",
        "max_drawdown",
        "fills",
        "fee_jpy",
        "slippage_jpy",
        "cold_jpy",
        "unprotected_jpy",
        "staking_income_jpy",
        "lending_income_jpy",
        "blocked",
        "after_exchange_failure_jpy",
        "event_rule_json",
        "anomaly_rule_json",
        "skipped_event",
        "skipped_anomaly",
        "skipped_data",
        "scenario_json",
        "scenario_loss_jpy",
        "exchange_haircut_skipped",
    ])?;
    let d = |v: Option<Decimal>| v.map(|x| x.normalize().to_string()).unwrap_or_default();
    for r in &rows {
        let m = &r.metrics;
        w.write_record([
            m.run_id.to_string(),
            r.status.clone(),
            m.exchange.clone(),
            m.fee_mode.clone(),
            m.fee_exchange.clone(),
            m.strategy.clone(),
            m.params_json.clone(),
            m.split_role.clone().unwrap_or_default(),
            m.sweep_destination.clone().unwrap_or_default(),
            d(Some(m.initial_jpy)),
            d(m.final_total_jpy),
            d(m.total_return),
            d(m.diff_vs("hold:BTC")),
            d(Some(m.max_drawdown)),
            m.fills.to_string(),
            d(Some(m.fee_jpy)),
            d(Some(m.slippage_jpy)),
            d(r.cold_jpy),
            d(m.final_unprotected_jpy),
            d(Some(m.staking_income_jpy)),
            d(Some(m.lending_income_jpy)),
            m.blocked.to_string(),
            d(r.after_failure_jpy),
            m.event_rule_json.clone().unwrap_or_default(),
            m.anomaly_rule_json.clone().unwrap_or_default(),
            m.skipped_event.to_string(),
            m.skipped_anomaly.to_string(),
            m.skipped_data.to_string(),
            r.scenario_json.clone().unwrap_or_default(),
            if r.scenario_json.is_some() {
                d(Some(r.scenario_loss_jpy))
            } else {
                String::new()
            },
            if r.exchange_haircut_skipped {
                "true".into()
            } else {
                String::new()
            },
        ])?;
    }
    w.flush()?;
    Ok(rows.len())
}

pub fn pct(v: Decimal) -> String {
    format!("{}%", (v * Decimal::ONE_HUNDRED).round_dp(2))
}

fn yen(v: Decimal) -> String {
    format!("{} 円", v.round_dp(0))
}

fn signed_yen(v: Decimal) -> String {
    let v = v.round_dp(0);
    if v >= Decimal::ZERO {
        format!("+{v} 円")
    } else {
        format!("{v} 円")
    }
}

/// 実行要約を文字列で返す。
/// 成績とイベント期間との切り分けを 1 つの読み取りスナップショット（SAVEPOINT）で読み、
/// デモの実行中に開いても両者が食い違わないようにする（`metrics` の SAVEPOINT は入れ子になる）。
pub fn summary(conn: &Connection, run_id: i64) -> Result<String> {
    conn.execute_batch("SAVEPOINT report_summary")?;
    let result = summary_inner(conn, run_id);
    // 読み取りのみなので、成功・失敗のどちらでも RELEASE で閉じる
    conn.execute_batch("RELEASE report_summary")?;
    result
}

fn summary_inner(conn: &Connection, run_id: i64) -> Result<String> {
    let m = metrics(conn, run_id)?;
    let mut s = String::new();
    s.push_str(&format!(
        "実行 {}（{}） 取引所 {} 戦略 {} {}\n",
        m.run_id, m.mode, m.exchange, m.strategy, m.params_json
    ));
    s.push_str(&format!(
        "手数料: {}（参照先 {}）\n",
        m.fee_mode, m.fee_exchange
    ));
    match (m.final_total_jpy, m.total_return) {
        // 積立（#22）: 入金を利益と取り違えないよう、入金の累計・評価額・損益を分けて示す
        (Some(fin), r) if m.deposits > 0 => {
            let deposited = m
                .final_deposited_jpy
                .unwrap_or(m.initial_jpy + m.deposits_jpy);
            s.push_str(&format!(
                "元手 {} ＋ 入金 {}（{} 回）＝ 入金の累計 {} → 最終評価額 {}（損益 {}、時間加重の損益率 {}）\n",
                yen(m.initial_jpy),
                yen(m.deposits_jpy),
                m.deposits,
                yen(deposited),
                yen(fin),
                signed_yen(fin - deposited),
                r.map(pct).unwrap_or_else(|| "-".into())
            ));
        }
        (Some(fin), Some(r)) => s.push_str(&format!(
            "元手 {} → 最終評価額 {}（{}）\n",
            yen(m.initial_jpy),
            yen(fin),
            pct(r)
        )),
        _ => s.push_str(&format!("元手 {} → 評価額の記録なし\n", yen(m.initial_jpy))),
    }
    s.push_str(&format!(
        "最大ドローダウン {}  平均集中度 {}\n",
        pct(m.max_drawdown),
        m.avg_max_weight.map(pct).unwrap_or_else(|| "-".into())
    ));
    // 含み損で保有していた期間（#23。戦略によらず示す）
    let (loss_days, days) = phases::loss_days(conn, run_id, None)?;
    if days > 0 {
        s.push_str(&format!(
            "含み損で保有していた日 {loss_days} 日／記録のある日 {days} 日（JST の日ごとの最後の記録で、保有の評価額が取得価額を下回った日）\n"
        ));
    }
    if let Some(r) = phases::phase_report(conn, run_id, None)? {
        s.push_str(&phases::summary_lines(&r));
    }
    // デモの中断した区間と稼働率（#17）
    s.push_str(&gaps::summary_lines(&gaps::gap_summary(
        conn, run_id, None,
    )?));
    s.push_str(&gaps::resume_lines(conn, run_id)?);
    s.push_str(&format!(
        "約定 {} 件  手数料 {}  滑り {}\n",
        m.fills,
        yen(m.fee_jpy),
        yen(m.slippage_jpy)
    ));
    if m.staking_income_jpy > Decimal::ZERO || m.lending_income_jpy > Decimal::ZERO {
        s.push_str(&format!(
            "ステーキング報酬 {}  貸借料 {}（受取時の時価）\n",
            yen(m.staking_income_jpy),
            yen(m.lending_income_jpy)
        ));
    }
    if let Some(u) = m.final_unprotected_jpy.filter(|u| *u > Decimal::ZERO) {
        s.push_str(&format!(
            "最終時点で取引所破綻時に保全されない評価額 {}\n",
            yen(u)
        ));
    }
    if m.blocked > 0 {
        s.push_str(&format!(
            "ロック期間・解除待ち・取引停止で動けなかった判断 {} 回\n",
            m.blocked
        ));
    }
    if let Some(r) = &m.event_rule_json {
        s.push_str(&format!(
            "予定イベントのルール {r}: 見送り {} 回\n",
            m.skipped_event
        ));
    }
    if m.skipped_data > 0 {
        s.push_str(&format!(
            "判断に必要な足が足りず見送った判断 {} 回\n",
            m.skipped_data
        ));
    }
    if let Some(r) = &m.anomaly_rule_json {
        s.push_str(&format!(
            "異常な値動きのルール {r}: 見送り {} 回\n",
            m.skipped_anomaly
        ));
    }
    s.push_str(&scenario_lines(conn, run_id)?);
    if let Some(t) = tax::estimate(conn, run_id)? {
        s.push_str(&format!(
            "税額の見込み（設定の税率 {}、移動平均法）: 売却済みの実現損益 {}、保有の含み益 {}（評価額 {} − 取得価額 {}）\n",
            pct(t.rate),
            signed_yen(t.realized_pnl_jpy),
            signed_yen(t.unrealized_pnl_jpy()),
            yen(t.holdings_value_jpy),
            yen(t.holdings_cost_jpy)
        ));
        // 税率の期間（#23）があれば、期間ごとの実現損益と税率を示す
        // 実現損益に当てた税率が最終時点の税率と違う場合（最初の税率の期間だけに実現損益がある場合を含む）も示す
        if t.realized_by_rate
            .iter()
            .any(|(from, rate, _)| from.is_some() || *rate != t.rate)
        {
            for (from, rate, pnl) in &t.realized_by_rate {
                s.push_str(&format!(
                    "  {}: 税率 {}、実現損益 {}\n",
                    from.map(|f| format!("{} から", f.to_jst_string()))
                        .unwrap_or_else(|| "最初の税率の期間".into()),
                    pct(*rate),
                    signed_yen(*pnl)
                ));
            }
            s.push_str("  ※ 税率の期間があるため、実現損益は売却の時点の税率、含み益は最終時点の税率（上の「設定の税率」）で見込みます（税率の期間をまたぐ損益の通算はしません）。\n");
        }
        s.push_str(&format!(
            "  実現損益にかかる税額の見込み {}、いま全部売った場合に含み益にかかる税額の見込み {}\n",
            yen(t.tax_on_realized_jpy()),
            yen(t.tax_on_unrealized_jpy())
        ));
        s.push_str("  ※ 設定の税率を当てた概算です（他の所得との通算・控除・年ごとの区切り・売却時の手数料は考えていません）。税務上の判断は利用者が行ってください。\n");
    }
    s.push_str("比較基準との差（最終評価額 − 比較基準）:\n");
    for (b, v) in &m.benchmarks {
        match (v, m.final_total_jpy) {
            (Some(v), Some(fin)) => s.push_str(&format!(
                "  {b}: {}（差 {}）\n",
                yen(*v),
                signed_yen(fin - v)
            )),
            _ => s.push_str(&format!("  {b}: 記録なし\n")),
        }
        // 一括購入は最初に予定の入金の合計を持つ。本体の入金の累計と違えば（デモを途中で止めたなど）知らせる
        if let Some(funded) = lump_funded(conn, run_id, b)?
            && let Some(deposited) = m.final_deposited_jpy
            && funded != deposited
        {
            s.push_str(&format!(
                "    ※ {b} は元手と予定の入金の合計 {} を最初に持ちます。本体の入金の累計 {} と {} 違うため、差は同じ入金額での比較ではありません\n",
                yen(funded),
                yen(deposited),
                signed_yen(funded - deposited)
            ));
        }
    }
    if let Some(split) = events::event_split(conn, run_id)? {
        s.push_str("イベント期間との切り分け（参考。上の成績からは除外していない）:\n");
        for (label, b) in [
            ("イベント期間を含む日", &split.event_days),
            ("含まない日", &split.other_days),
        ] {
            let opt = |v: Option<Decimal>| v.map(signed_yen).unwrap_or_else(|| "-".into());
            s.push_str(&format!(
                "  {label}: {} 日  損益 {}  1 日平均 {}  最悪の日 {}  最良の日 {}\n",
                b.days,
                signed_yen(b.pnl_jpy),
                opt(b.avg_jpy().map(|v| v.round_dp(0))),
                opt(b.worst_day_jpy),
                opt(b.best_day_jpy)
            ));
        }
    }
    if m.deposits > 0 {
        s.push_str("※ 入金のある実行では、比較基準にも同じ時期に同じ額を入金しています（dca:first_day は期間の最初の判断時刻に同じ配分で買う単純な積立、cash は JPY のまま、hold: は入金のたびにその銘柄を買う）。lump: は元手と期間中の入金の合計を最初の判断時刻にまとめて買った場合で、入金の時期が違います。\n");
        s.push_str("※ 時間加重の損益率は、入金の額によらず期間ごとの値動きを積み上げた値です。入金の多い時期の成績が損益（円）に大きく効くため、損益と損益率の符号が違うことがあります。\n");
    }
    s.push_str("※ 本ツールは投資助言を行いません。結果は検証用の参考値です。\n");
    Ok(s)
}

/// 一括購入の比較基準が最初に持った金額（`benchmarks.definition_json` の `funded_jpy`、#22）。
fn lump_funded(conn: &Connection, run_id: i64, name: &str) -> Result<Option<Decimal>> {
    if !name.starts_with("lump:") {
        return Ok(None);
    }
    let def: Option<String> = conn
        .query_row(
            "SELECT definition_json FROM benchmarks WHERE run_id = ?1 AND benchmark = ?2",
            rusqlite::params![run_id, name],
            |r| r.get(0),
        )
        .optional()?;
    let Some(def) = def else {
        return Ok(None);
    };
    let v: serde_json::Value = serde_json::from_str(&def)
        .map_err(|e| Error::Invalid(format!("benchmarks.definition_json を読めません: {e}")))?;
    v.get("funded_jpy")
        .and_then(|x| x.as_str())
        .map(parse_dec)
        .transpose()
}

/// パラメータ総当たりの 1 行（探索用・確認用の成績）。
#[derive(Debug, Clone, PartialEq)]
pub struct GridReportRow {
    pub params_json: String,
    pub train: RunMetrics,
    pub test: Option<RunMetrics>,
}

/// 親の実行に紐づく組み合わせの成績を、探索用の最終評価額の高い順に返す。
/// 正常に終わった（`status = 'finished'`）実行だけを使う。途中で失敗・中断した実行は
/// 評価額が途中の値になるため順位に含めず、件数は [`grid_unfinished_count`] で別に示す。
pub fn grid_rows(conn: &Connection, parent_run_id: i64) -> Result<Vec<GridReportRow>> {
    let mut stmt = conn.prepare(
        "SELECT run_id, params_json, split_role FROM runs
         WHERE parent_run_id = ?1 AND status = 'finished' ORDER BY run_id",
    )?;
    let rows = stmt.query_map([parent_run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut by_params: Vec<(String, Option<RunMetrics>, Option<RunMetrics>)> = Vec::new();
    for row in rows {
        let (id, params, role) = row?;
        let m = metrics(conn, id)?;
        let idx = match by_params.iter().position(|(p, _, _)| *p == params) {
            Some(i) => i,
            None => {
                by_params.push((params.clone(), None, None));
                by_params.len() - 1
            }
        };
        match role.as_deref() {
            Some("test") => by_params[idx].2 = Some(m),
            _ => by_params[idx].1 = Some(m),
        }
    }
    let mut out: Vec<GridReportRow> = by_params
        .into_iter()
        .filter_map(|(params_json, train, test)| {
            train.map(|train| GridReportRow {
                params_json,
                train,
                test,
            })
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.train.final_total_jpy));
    Ok(out)
}

/// 親の実行に紐づく実行のうち、正常に終わっていない（実行中・失敗・中断）ものの件数。
pub fn grid_unfinished_count(conn: &Connection, parent_run_id: i64) -> Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE parent_run_id = ?1 AND status <> 'finished'",
        [parent_run_id],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

/// パラメータ総当たりの結果を表にする。
pub fn grid_table(conn: &Connection, parent_run_id: i64) -> Result<String> {
    let rows = grid_rows(conn, parent_run_id)?;
    let unfinished = grid_unfinished_count(conn, parent_run_id)?;
    let mut s = format!(
        "パラメータ総当たり（親の実行 {parent_run_id}）: 試した組み合わせ {} 件\n",
        rows.len()
    );
    if unfinished > 0 {
        s.push_str(&format!(
            "※ 正常に終わらなかった実行が {unfinished} 件あります（失敗・中断・実行中）。これらは順位に含めていません。\n"
        ));
    }
    s.push_str(
        "※ 組み合わせを多く試すほど、探索用の期間で偶然よく見える組み合わせが現れます。確認用の期間の成績と並べて判断してください。\n",
    );
    s.push_str("順位 | パラメータ | 探索用: 損益率 / 最終評価額 / BTC保有との差 / 最大DD / 約定 / 手数料 | 確認用: 損益率 / 最終評価額 / BTC保有との差 / 最大DD / 約定 / 手数料\n");
    let fmt = |m: &RunMetrics| {
        format!(
            "{} / {} / {} / {} / {} / {}",
            m.total_return.map(pct).unwrap_or_else(|| "-".into()),
            m.final_total_jpy.map(yen).unwrap_or_else(|| "-".into()),
            m.diff_vs("hold:BTC")
                .map(signed_yen)
                .unwrap_or_else(|| "-".into()),
            pct(m.max_drawdown),
            m.fills,
            yen(m.fee_jpy)
        )
    };
    for (i, r) in rows.iter().enumerate() {
        s.push_str(&format!(
            "{:>3} | {} | {} | {}\n",
            i + 1,
            r.params_json,
            fmt(&r.train),
            r.test.as_ref().map(fmt).unwrap_or_else(|| "-".into())
        ));
    }
    s.push_str("※ 本ツールは投資助言を行いません。結果は検証用の参考値です。\n");
    Ok(s)
}

/// パラメータ総当たりの結果を CSV で書き出す。
pub fn grid_csv<W: Write>(conn: &Connection, parent_run_id: i64, out: W) -> Result<usize> {
    let rows = grid_rows(conn, parent_run_id)?;
    let mut w = csv::Writer::from_writer(out);
    w.write_record([
        "rank",
        "params_json",
        "train_run_id",
        "train_return",
        "train_final_jpy",
        "train_diff_vs_hold_btc_jpy",
        "train_max_drawdown",
        "train_fills",
        "train_fee_jpy",
        "test_run_id",
        "test_return",
        "test_final_jpy",
        "test_diff_vs_hold_btc_jpy",
        "test_max_drawdown",
        "test_fills",
        "test_fee_jpy",
    ])?;
    let d = |v: Option<Decimal>| v.map(|x| x.normalize().to_string()).unwrap_or_default();
    let cols = |m: Option<&RunMetrics>| -> Vec<String> {
        match m {
            Some(m) => vec![
                m.run_id.to_string(),
                d(m.total_return),
                d(m.final_total_jpy),
                d(m.diff_vs("hold:BTC")),
                d(Some(m.max_drawdown)),
                m.fills.to_string(),
                d(Some(m.fee_jpy)),
            ],
            None => vec![String::new(); 7],
        }
    };
    for (i, r) in rows.iter().enumerate() {
        let mut rec = vec![(i + 1).to_string(), r.params_json.clone()];
        rec.extend(cols(Some(&r.train)));
        rec.extend(cols(r.test.as_ref()));
        w.write_record(&rec)?;
    }
    w.flush()?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Db;

    #[test]
    fn drawdown_counts_the_peak_just_before_a_deposit() {
        use crate::domain::dec;
        // 100 → 入金直前に 200 → 100 を入金して 285。入金直前の指数 2.0 から 1.9 への 5% の下落
        let mut t = TwrIndex::new(dec("100"), dec("100"));
        t.push(dec("285"), dec("200"), Some(dec("200")));
        assert_eq!(t.index(), dec("1.9"));
        assert_eq!(t.max_drawdown, dec("0.05"));
        assert_eq!(t.total_return(), Some(dec("0.9")));
    }

    #[test]
    fn drawdown_starts_from_initial_capital_and_reads_in_a_savepoint() {
        let db = Db::open_in_memory().unwrap();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO exchanges VALUES ('ex', 'ex', NULL);
             INSERT INTO runs (run_id, mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at)
             VALUES (1, 'backtest', 'ex', 's', '{}', '{}', '50000', '1day', 0);
             INSERT INTO equity_snapshots (run_id, ts, jpy_balance, holdings_json, hot_jpy, cold_btc, total_jpy, max_weight)
             VALUES (1, 1, '0', '{}', '49900', '0', '49900', '1'),
                    (1, 2, '0', '{}', '49900', '0', '49900', '1');",
        )
        .unwrap();
        let m = metrics(c, 1).unwrap();
        // 初回の売買コストで 50,000 → 49,900 に下がった分（0.2%）をドローダウンに含める
        assert_eq!(m.max_drawdown, crate::domain::dec("0.002"));
        // 呼び出し側がトランザクションを開いていても入れ子で動く
        c.execute_batch("BEGIN").unwrap();
        assert!(metrics(c, 1).is_ok());
        c.execute_batch("COMMIT").unwrap();
        assert!(c.is_autocommit());
        assert!(matches!(metrics(c, 999), Err(Error::NotFound(_))));
        assert!(c.is_autocommit(), "失敗しても SAVEPOINT を閉じる");
    }
}
