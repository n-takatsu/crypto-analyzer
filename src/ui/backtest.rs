//! 操作画面: バックテストの実行と比較（#57。設計は docs/design.md「画面と入り口」、architecture.md §10.5）。
//!
//! - 実行設定ファイル（`*.toml`）を画面で作り、操作画面を起動したフォルダーに置く（上書きしない）。
//! - バックテストは、操作画面のプロセスの中の別のスレッドで動かす（同時には 1 つだけ。複数の実行設定を
//!   選ぶと、`backtest` コマンドと同じく複数パターンの比較として順に動かす）。
//! - 要求には、実行を登録したらすぐに実行 ID を返す。画面は `runs.status` を読み直して状態を示す
//!   （状態は `runs.status` を正とし、進み具合は参考）。同じ要求を自動では送り直さない。
//! - 実行は、コマンドと同じく実行のロックを持つ（`engine::lock_backtest_run`）。`running` のまま残り、
//!   ロックが取れる実行は「中断」として示し、比較には含めない（片付けは `runs delete` で行う）。
//! - 比較は、`compare`・`risk` コマンドと同じ表と、比較基準との推移のグラフ（SVG）を示す。
//!   総当たり（`grid`）の結果は見るだけ（実行はコマンドで行う）。評価分析（`evaluate`）は「パラメータを探す」
//!   の画面からも動かせる（#83）。

use crate::files::ShowPath as _;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};

use rusqlite::{Connection, OptionalExtension};

use super::conditions::{
    EXCHANGES, checkboxes, config_file_name, known_assets, now, options, split_list, time_html,
};
use super::words::{benchmark_name, interval_name, param_label, strategy_name, strategy_options};
use super::{App, Form, Response, esc};
use crate::catalog::Catalog;
use crate::config::RunFile;
use crate::domain::{Interval, Timestamp};
use crate::engine::set::{Candidate, run_backtest_set_with_progress};
use crate::engine::{self, RunConfig, run_backtest_with_progress};
use crate::report;
use crate::setup;
use crate::storage::Db;
use crate::storage::runs::interrupted_backtests;
use crate::strategy::Strategy;
use crate::{Error, Result, files};

/// 画面で選べる戦略（ほかの戦略・積立・段階の切替などは、実行設定ファイルを直接書く）。
pub(super) const STRATEGIES: [&str; 8] = [
    "hold",
    "momentum_rotation",
    "mean_reversion",
    "ma_cross",
    "breakout",
    "ts_momentum",
    "rsi_reversion",
    "bollinger_reversion",
];
/// 並べる実行設定ファイルの数の上限。
const MAX_CONFIGS: usize = 200;
/// 読む実行設定ファイルの大きさの上限。
const MAX_CONFIG_BYTES: u64 = 1 << 20;
/// 最近の実行として並べる数（バックテストのページ・ホーム）と、実行結果の一覧の 1 ページの数。
const RECENT_RUNS: i64 = 20;
pub(super) const HOME_RUNS: i64 = 5;
const RUNS_PER_PAGE: i64 = 50;
/// グラフに描く実行の数の上限と、1 本の線の点の数の上限。
const CHART_RUNS: usize = 8;
const CHART_POINTS: usize = 1000;
/// 実行中のページを読み直す間隔（秒）。
pub(super) const REFRESH_SECS: u32 = 2;

/// 操作画面で動かしているバックテスト（同時には 1 つだけ）。
#[derive(Debug, Default)]
pub(super) struct Job {
    /// 実行 ID（複数の候補なら親）。登録するまでは `None`
    run_id: Option<i64>,
    /// 実行ごとの進み具合（処理した数・全体の数。親では終えた候補の数・候補の数）
    progress: BTreeMap<i64, (usize, usize)>,
    /// 終えたか（成否は `runs.status` で見る）
    done: bool,
    /// 親の実行か（`run_id` が親。複数パターンの比較・評価分析）
    parent: bool,
    /// 親の進み具合の数え方（「候補」・「実行」）
    parent_unit: &'static str,
}

/// 別のスレッドで動かす仕事（開き直したデータベースと条件で動かし、進み具合を知らせる）。
pub(super) type Work = Box<dyn FnOnce(&Db, &Catalog, engine::Progress<'_>) -> Result<()> + Send>;

/// バックテストを動かしている間は断る、画面の書き込み（同じデータベースへの書き込みが重なると、
/// どちらかが `SQLITE_BUSY` で失敗し、取得し直した足を動いている途中のバックテストが読むことがあるため）。
pub(super) const WRITES: [&str; 9] = [
    "sync",
    "watchlist/add",
    "watchlist/remove",
    "fees/add",
    "fees/assume",
    "candles/fetch",
    "setup",
    "try/save",
    "search/start",
];

/// スレッドが終わるとき（panic で抜けたときも）に、ジョブを終えた印にする。
struct MarkDone(JobSlot);

impl Drop for MarkDone {
    fn drop(&mut self) {
        if let Some(j) = lock_job(&self.0).as_mut() {
            j.done = true;
        }
    }
}

pub(super) type JobSlot = Arc<Mutex<Option<Job>>>;

fn lock_job(j: &JobSlot) -> MutexGuard<'_, Option<Job>> {
    j.lock().unwrap_or_else(|e| e.into_inner())
}

/// 実行設定ファイルの中身を、バックテストに使う実行設定と戦略にする（`backtest` コマンドと同じ確かめ）。
pub(super) fn load_run_config(text: &str) -> Result<(RunConfig, Box<dyn Strategy>)> {
    let file = RunFile::parse(text)?;
    if file.grid.is_some() || file.split.is_some() {
        return Err(Error::Invalid(
            "[grid] / [split] を含む設定ファイルはバックテストに使えません（grid コマンドで実行してください）"
                .into(),
        ));
    }
    let cfg = file.to_run_config(option_env!("CRYPTO_ANALYZER_GIT_HASH").map(str::to_string))?;
    let strategy = file.build_strategy()?;
    Ok((cfg, strategy))
}

/// 実行設定ファイルを読む（大きすぎるファイルは読まない）。
fn read_config(path: &Path) -> Result<String> {
    if std::fs::metadata(path)?.len() > MAX_CONFIG_BYTES {
        return Err(Error::Invalid(format!(
            "{} は大きすぎます",
            path.file_name().unwrap_or_default().to_string_lossy()
        )));
    }
    Ok(std::fs::read_to_string(path)?)
}

/// 実行の状態の表示。
fn status_text(status: &str, interrupted: bool) -> &str {
    match status {
        "running" if interrupted => {
            "中断（動かしていたプロセスが止まり、running のまま残っています）"
        }
        "running" => "実行中",
        "finished" => "終了",
        "failed" => "失敗",
        "aborted" => "中断（止めました）",
        s => s,
    }
}

/// コマンドの表（` | ` で区切った行）を、HTML の表にする。表でない行は注記にする。
pub(super) fn report_html(text: &str) -> String {
    fn flush(rows: &mut Vec<&str>, out: &mut String) {
        if rows.is_empty() {
            return;
        }
        out.push_str("<div class=\"wide\"><table>");
        for (i, r) in rows.iter().enumerate() {
            let tag = if i == 0 { "th" } else { "td" };
            out.push_str("<tr>");
            for c in r.split(" | ") {
                let _ = write!(out, "<{tag}>{}</{tag}>", esc(&cell_name(c.trim())));
            }
            out.push_str("</tr>");
        }
        out.push_str("</table></div>");
        rows.clear();
    }
    let mut out = String::new();
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.contains(" | ") {
            rows.push(line);
        } else {
            flush(&mut rows, &mut out);
            if !line.trim().is_empty() {
                let _ = write!(out, "<p class=\"note\">{}</p>", esc(line));
            }
        }
    }
    flush(&mut rows, &mut out);
    out
}

/// 実行設定ファイルの要約（バックテストのページの表の 1 行。欄ごとに分けて出す。#152）。
struct ConfigSummary {
    /// 戦略の日本語の名前と、保有・積立の銘柄
    strategy: String,
    period: String,
    /// 足の間隔と取引所
    market: String,
    watchlist: String,
    /// 銘柄リストの銘柄
    members: String,
    benchmarks: Vec<String>,
    initial: String,
    /// 途中の入金の回数と合計（あれば）
    deposits: Option<String>,
}

impl ConfigSummary {
    fn row_html(&self, file: &str) -> String {
        let deposits = self
            .deposits
            .as_deref()
            .map(|d| format!("<br><span class=\"note\">{}</span>", esc(d)))
            .unwrap_or_default();
        let items: String = self
            .benchmarks
            .iter()
            .map(|b| format!("{}<br>", esc(b)))
            .collect();
        format!(
            "<tr><td><input type=\"checkbox\" name=\"file\" value=\"{n}\" id=\"f-{n}\"></td>\
             <td><label for=\"f-{n}\">{}</label></td>\
             <td>{}<br><span class=\"note\">{}</span></td>\
             <td>{}<br><span class=\"note\">{}</span></td>\
             <td><details><summary title=\"{}\">{} 件</summary><span class=\"note\">{items}</span></details></td>\
             <td>{}{deposits}</td>\
             <td><label for=\"f-{n}\">{n}</label></td></tr>",
            esc(&self.strategy),
            esc(&self.period),
            esc(&self.market),
            esc(&self.watchlist),
            esc(&self.members),
            esc(&self.benchmarks.join("、")),
            self.benchmarks.len(),
            esc(&self.initial),
            n = esc(file)
        )
    }
}

/// 設定ファイルの日付（`2026-12-05`）を `2026/12/05` にする。時刻付きなどはそのまま。
fn slash_date(s: &str) -> String {
    if s.len() == 10 {
        s.replace('-', "/")
    } else {
        s.to_string()
    }
}

/// 表の欄のうち、戦略・比較基準の名前だけを日本語にする（#79）。
fn cell_name(c: &str) -> String {
    let s = strategy_name(c);
    if s != c {
        return s;
    }
    if c == "cash" || c.starts_with("hold:") || c.starts_with("equal_weight:") {
        return benchmark_name(c);
    }
    let status = match c {
        "finished" => "終了",
        "running" => "実行中",
        "failed" => "失敗",
        "aborted" => "中止",
        _ => c,
    };
    if status != c {
        return status.to_string();
    }
    c.to_string()
}

/// グラフの 1 本の線。
struct Series {
    label: String,
    /// 重なりを知らせるときの短い名前（実行は「実行 N」、比較基準は label と同じ）
    short: String,
    /// 比較基準（破線で描く）
    benchmark: bool,
    points: Vec<(i64, f64)>,
}

/// 評価額と比較基準の推移のグラフ（SVG。スクリプトを使わない）。点がなければ空。
fn chart_svg(conn: &Connection, run_ids: &[i64]) -> Result<String> {
    chart_svg_with(conn, run_ids, &|id| format!("実行 {id}"))
}

/// 凡例に出す戦略の説明。保有し続ける戦略は、持ち続ける銘柄も示す（例: ETH のバイ・アンド・ホールド）。
fn strategy_desc(strategy: &str, params_json: &str) -> String {
    if strategy == "hold"
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(params_json)
        && let Some(asset) = v.get("asset").and_then(|a| a.as_str())
    {
        return format!("{asset} のバイ・アンド・ホールド");
    }
    strategy_name(strategy)
}

/// 評価額と比較基準の推移のグラフ。実行の線の名前を `run_label` で決める（試算では実行 ID を出さない）。
pub(super) fn chart_svg_with(
    conn: &Connection,
    run_ids: &[i64],
    run_label: &dyn Fn(i64) -> String,
) -> Result<String> {
    let mut series = Vec::new();
    let read = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Result<Vec<(i64, f64)>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params, |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut v = Vec::new();
        for row in rows {
            let (ts, s) = row?;
            if let Ok(x) = s.parse::<f64>() {
                v.push((ts, x));
            }
        }
        Ok(v)
    };
    for id in run_ids.iter().take(CHART_RUNS) {
        let (strategy, params): (String, String) = conn
            .query_row(
                "SELECT strategy, params_json FROM runs WHERE run_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        let short = run_label(*id);
        series.push(Series {
            label: format!("{short}：{}", strategy_desc(&strategy, &params)),
            short,
            benchmark: false,
            points: read(
                "SELECT ts, total_jpy FROM equity_snapshots WHERE run_id = ?1 ORDER BY ts",
                &[id],
            )?,
        });
    }
    // 比較基準は最初の実行のもの（比べる候補は、取引所・期間・元手をそろえている）
    if let Some(first) = run_ids.first() {
        let mut stmt =
            conn.prepare("SELECT benchmark FROM benchmarks WHERE run_id = ?1 ORDER BY benchmark")?;
        let names: Vec<String> = stmt
            .query_map([first], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        for name in names {
            series.push(Series {
                points: read(
                    "SELECT ts, value_jpy FROM benchmark_snapshots WHERE run_id = ?1 AND benchmark = ?2 ORDER BY ts",
                    &[first, &name],
                )?,
                short: benchmark_name(&name),
                label: benchmark_name(&name),
                benchmark: true,
            });
        }
    }
    series.retain(|s| !s.points.is_empty());
    if series.is_empty() {
        return Ok(String::new());
    }
    let (mut x0, mut x1, mut y0, mut y1) = (i64::MAX, i64::MIN, f64::MAX, f64::MIN);
    for (x, y) in series.iter().flat_map(|s| s.points.iter()) {
        x0 = x0.min(*x);
        x1 = x1.max(*x);
        y0 = y0.min(*y);
        y1 = y1.max(*y);
    }
    if x1 == x0 {
        x1 = x0 + 1;
    }
    if (y1 - y0).abs() < f64::EPSILON {
        y0 -= 1.0;
        y1 += 1.0;
    }
    // 上下に少し余白をとる（線が枠に張り付かないように）
    let pad = (y1 - y0) * 0.04;
    let (y0, y1) = (y0 - pad, y1 + pad);
    // 線の色はテーマの CSS で当てる（s0〜s9、#138）
    const COLORS: usize = 10;
    const TICKS: usize = 4;
    let (w, h, left, right, top, bottom) = (900.0, 360.0, 96.0, 16.0, 12.0, 28.0);
    let px = |x: i64| left + (x - x0) as f64 / (x1 - x0) as f64 * (w - left - right);
    let py = |y: f64| top + (y1 - y) / (y1 - y0) * (h - top - bottom);
    let yb = h - bottom;
    let xr = w - right;
    let mut svg = format!(
        "<svg viewBox=\"0 0 {w} {h}\" width=\"{w}\" height=\"{h}\" role=\"img\" aria-label=\"評価額と比較基準の推移\">"
    );
    // 横の目盛り線と金額（切りのよい刻み）
    let step = nice_step((y1 - y0) / TICKS as f64);
    let mut v = (y0 / step).ceil() * step;
    while v <= y1 {
        let y = py(v);
        let _ = write!(
            svg,
            "<line x1=\"{left}\" y1=\"{y:.1}\" x2=\"{xr}\" y2=\"{y:.1}\" class=\"g\"/>\
             <text x=\"{tl}\" y=\"{ty:.1}\" text-anchor=\"end\" font-size=\"12\">{label}</text>",
            tl = left - 6.0,
            ty = y + 4.0,
            label = esc(&yen(v)),
        );
        v += step;
    }
    // 縦の目盛りと日付
    for i in 0..=TICKS {
        let t = x0 + ((x1 - x0) as f64 * i as f64 / TICKS as f64) as i64;
        let x = px(t);
        let anchor = match i {
            0 => "start",
            i if i == TICKS => "end",
            _ => "middle",
        };
        let _ = write!(
            svg,
            "<line x1=\"{x:.1}\" y1=\"{top}\" x2=\"{x:.1}\" y2=\"{yb}\" class=\"g\"/>\
             <text x=\"{x:.1}\" y=\"{tx}\" text-anchor=\"{anchor}\" font-size=\"12\">{date}</text>",
            tx = h - 8.0,
            date = esc(&Timestamp(t).to_jst_date()),
        );
    }
    let _ = write!(
        svg,
        "<line x1=\"{left}\" y1=\"{top}\" x2=\"{left}\" y2=\"{yb}\" class=\"ax\"/>\
         <line x1=\"{left}\" y1=\"{yb}\" x2=\"{xr}\" y2=\"{yb}\" class=\"ax\"/>"
    );
    // 比較基準が実行とほぼ同じ線か（グラフの高さの 0.5% 以内）。同じなら、凡例でそう示す
    let near = (y1 - y0) * 0.005;
    let overlaps = |a: &Series, b: &Series| -> bool {
        let bm: std::collections::HashMap<i64, f64> = b.points.iter().copied().collect();
        let mut common = 0;
        for (x, y) in &a.points {
            if let Some(v) = bm.get(x) {
                if (v - y).abs() > near {
                    return false;
                }
                common += 1;
            }
        }
        common * 2 >= a.points.len()
    };
    let mut lines = Vec::new();
    let mut legend = String::from("<ul class=\"legend\">");
    for (i, s) in series.iter().enumerate() {
        let color = format!("s{}", i % COLORS);
        let step = s.points.len().div_ceil(CHART_POINTS).max(1);
        let mut pts: Vec<(i64, f64)> = s.points.iter().step_by(step).copied().collect();
        if let Some(last) = s.points.last()
            && pts.last() != Some(last)
        {
            pts.push(*last);
        }
        let points: Vec<String> = pts
            .iter()
            .map(|(x, y)| format!("{:.1},{:.1}", px(*x), py(*y)))
            .collect();
        // 実行は太い実線、比較基準は細い破線。実行を後に描いて手前に出す
        let (width, dash) = if s.benchmark {
            ("1.6", " stroke-dasharray=\"6 4\"")
        } else {
            ("2.6", "")
        };
        lines.push((
            !s.benchmark,
            format!(
                "<polyline fill=\"none\" class=\"{color}\" stroke-width=\"{width}\"{dash} points=\"{}\"/>",
                points.join(" ")
            ),
        ));
        let hidden = if s.benchmark {
            series
                .iter()
                .find(|r| !r.benchmark && overlaps(s, r))
                .map(|r| format!("（{} と同じ線）", r.short))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let final_value = s.points.last().map(|(_, y)| yen(*y)).unwrap_or_default();
        let _ = write!(
            legend,
            "<li><span class=\"swatch {color}\" style=\"border-top-width:3px;border-top-style:{}\"></span>{} <b>{}</b>{}</li>",
            if s.benchmark { "dashed" } else { "solid" },
            esc(&s.label),
            esc(&final_value),
            esc(&hidden)
        );
    }
    lines.sort_by_key(|(run, _)| *run);
    for (_, l) in lines {
        svg.push_str(&l);
    }
    svg.push_str("</svg>");
    legend.push_str("</ul>");
    let note = "<p class=\"note\">実線は実行の評価額、破線は比較基準の評価額です（同じ元手で、その銘柄を持ち続けた場合・銘柄リストの銘柄を均等に持ち続けた場合・現金のままだった場合）。金額は最後の時点の評価額です。</p>";
    Ok(format!("<div class=\"wide\">{svg}</div>{legend}{note}"))
}

/// 1 つの実行の主な数字を、カードで並べる（#138）。表と同じ値を、見るべき順に上に出す。
fn run_kpis_html(conn: &Connection, id: i64) -> Result<String> {
    use super::theme::{Kpi, kpis_html, pct, sign_class, yen};
    let Some(r) = report::compare_rows(conn, &[id], None)?.into_iter().next() else {
        return Ok(String::new());
    };
    let m = &r.metrics;
    let dash = || "-".to_string();
    let ret = m.total_return.map(|v| pct(v, true)).unwrap_or_else(dash);
    let diff = m
        .diff_vs("hold:BTC")
        .map(|v| yen(v, true))
        .unwrap_or_else(dash);
    Ok(kpis_html(&[
        Kpi {
            label: "最後の評価額",
            value: m
                .final_total_jpy
                .map(|v| yen(v, false))
                .unwrap_or_else(dash),
            sub: "入金を含む最後の時点の評価額".into(),
            class: "",
        },
        Kpi {
            label: "損益率",
            class: sign_class(&ret),
            value: ret,
            sub: "入金を除いた時間加重".into(),
        },
        Kpi {
            label: "BTC を持ち続けた場合との差",
            class: sign_class(&diff),
            value: diff,
            sub: "同じ取引所の価格・手数料で比べた差".into(),
        },
        Kpi {
            label: "最大下落率",
            value: pct(m.max_drawdown, false),
            sub: "途中でいちばん大きく減った割合".into(),
            class: "",
        },
        Kpi {
            label: "費用",
            value: yen(m.fee_jpy + m.slippage_jpy, false),
            sub: format!(
                "手数料 {}・滑り {}",
                yen(m.fee_jpy, false),
                yen(m.slippage_jpy, false)
            ),
            class: "",
        },
        Kpi {
            label: "約定の回数",
            value: format!("{} 回", m.fills),
            sub: "少ない回数の成績は、たまたまの可能性があります".into(),
            class: "",
        },
    ]))
}

/// 目盛りの切りのよい刻み（1・2・2.5・5 × 10 のべき乗のうち、`raw` 以上で最小のもの）。
fn nice_step(raw: f64) -> f64 {
    if !(raw.is_finite() && raw > 0.0) {
        return 1.0;
    }
    let mag = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * mag)
        .find(|s| *s >= raw)
        .unwrap_or(10.0 * mag)
}

/// 円の表示（グラフの目盛り。3 桁ごとに区切る）。
/// 親の実行に自動で入るメモか（一覧には出さない）。
fn is_parent_note(note: &str) -> bool {
    [
        engine::set::PARENT_NOTE,
        engine::grid::PARENT_NOTE,
        engine::walk_forward::PARENT_NOTE,
    ]
    .contains(&note)
}

fn yen(v: f64) -> String {
    let n = v.round() as i64;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("{}{out} 円", if n < 0 { "-" } else { "" })
}

/// 実行の行（画面に出す分）。
struct RunRow {
    run_id: i64,
    mode: String,
    strategy: String,
    status: String,
    started_at: i64,
    failure_reason: Option<String>,
    note: Option<String>,
    parent_run_id: Option<i64>,
}

fn run_row(conn: &Connection, id: i64) -> Result<Option<RunRow>> {
    Ok(conn
        .query_row(
            "SELECT run_id, mode, strategy, status, started_at, failure_reason, note, parent_run_id
             FROM runs WHERE run_id = ?1",
            [id],
            |r| {
                Ok(RunRow {
                    run_id: r.get(0)?,
                    mode: r.get(1)?,
                    strategy: r.get(2)?,
                    status: r.get(3)?,
                    started_at: r.get(4)?,
                    failure_reason: r.get(5)?,
                    note: r.get(6)?,
                    parent_run_id: r.get(7)?,
                })
            },
        )
        .optional()?)
}

/// 同じ条件で終えた、ほかのバックテストの実行（古い順）。
///
/// 条件は実行の記録（`runs`）で比べる: 取引所・銘柄リスト・戦略とパラメータ・手数料の当て方・約定の見積もり・
/// 移送・利回り・シナリオ・イベントと異常値のルール・税率・期間・元手・足の間隔と、実行の開始時に記録した
/// 条件の要約値（手数料・銘柄・銘柄リストなど）と市場イベントの要約値。ローソク足とプログラムの版は比べない。
/// 親（複数パターンの比較・総当たり・評価分析）は比べない（候補ごとに比べる）。
fn same_condition_runs(conn: &Connection, id: i64) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT o.run_id FROM runs r JOIN runs o
           ON o.run_id <> r.run_id AND o.mode = r.mode AND o.status = 'finished'
          AND o.exchange = r.exchange AND o.watchlist_id IS r.watchlist_id
          AND o.strategy = r.strategy AND o.params_json = r.params_json
          AND o.fee_mode = r.fee_mode AND o.fee_exchange IS r.fee_exchange
          AND o.fee_override_json IS r.fee_override_json AND o.exec_model_json = r.exec_model_json
          AND o.sweep_json IS r.sweep_json AND o.yield_json IS r.yield_json
          AND o.scenario_json IS r.scenario_json AND o.deposits_json IS r.deposits_json
          AND o.event_rule_json IS r.event_rule_json
          AND o.anomaly_rule_json IS r.anomaly_rule_json
          AND o.market_events_digest IS r.market_events_digest AND o.tax_json IS r.tax_json
          AND o.conditions_digest IS r.conditions_digest AND o.initial_jpy = r.initial_jpy
          AND o.data_from IS r.data_from AND o.data_to IS r.data_to
          AND o.interval = r.interval AND o.split_role IS r.split_role
         WHERE r.run_id = ?1 AND r.mode = 'backtest'
           AND r.strategy NOT LIKE 'set:%' AND r.strategy NOT LIKE 'grid:%' AND r.strategy NOT LIKE 'wf:%'
         ORDER BY o.run_id",
    )?;
    let ids = stmt
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// 実行結果の一覧の上に出す、バックテストの実行の件数と内訳（#101）。
/// 一覧には親を持たない実行だけが出るので、比較などの中の実行（候補など）の件数も示す。
fn runs_count_html(conn: &Connection) -> Result<String> {
    let (total, top): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE parent_run_id IS NULL)
         FROM runs WHERE mode = 'backtest'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let inner = total - top;
    Ok(if total == 0 {
        String::new()
    } else if inner == 0 {
        format!("<p>バックテストの実行は全 {total} 件です。</p>")
    } else {
        format!(
            "<p>バックテストの実行は全 {total} 件です（この一覧に {top} 件、複数パターンの比較などの中に {inner} 件）。\
             比較などの中の実行（候補）は、親の実行のページから開きます。</p>"
        )
    })
}

/// 画面の「途中の入金」（1 行に「日付 金額」）から、実行設定の `[[run.deposits]]` の行を作る（#109）。
/// 空なら空の文字列。日付と金額の形だけをここで確かめ、期間の中か・順などは設定の読み込みで確かめる。
fn deposits_toml(text: &str) -> Result<String> {
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line
            .split(|c: char| c.is_whitespace() || c == ',' || c == '、')
            .filter(|p| !p.is_empty())
            .collect();
        let [at, jpy] = parts.as_slice() else {
            return Err(Error::Invalid(format!(
                "途中の入金の {} 行目は「日付 金額」の形で書いてください（例: 2025-06-01 100000）: {line}",
                i + 1
            )));
        };
        Timestamp::parse(at).map_err(|_| {
            Error::Invalid(format!(
                "途中の入金の {} 行目の日付を読めません（YYYY-MM-DD で書いてください）: {at}",
                i + 1
            ))
        })?;
        let jpy = jpy.replace('_', "");
        crate::domain::parse_dec(&jpy).map_err(|_| {
            Error::Invalid(format!(
                "途中の入金の {} 行目の金額を読めません（円の数で書いてください）: {jpy}",
                i + 1
            ))
        })?;
        let _ = write!(
            out,
            "\n[[run.deposits]]\nat = {}\njpy = {}\n",
            toml::Value::String((*at).to_string()),
            toml::Value::String(jpy)
        );
    }
    Ok(out)
}

/// 画面の入力から、`[strategy]` の表を作る（入れた項目だけを書く。値の確かめは設定の読み込みで行う）。
/// 実行設定を作るのに要る欄のうち、空のもの（画面の欄の名前。戦略ごとに要る欄も含む）。
/// 1 つずつ断らず、まとめて示すため。
fn missing_config_fields(form: &Form) -> Vec<&'static str> {
    let mut need: Vec<(&str, &'static str)> = vec![
        ("name", "実行設定ファイル"),
        ("from", "期間の開始"),
        ("to", "期間の終わり"),
        ("initial_jpy", "元手（円）"),
    ];
    match form.get("strategy") {
        Some("hold") => need.push(("asset", "バイ・アンド・ホールド: 保有する銘柄")),
        Some("momentum_rotation") => need.extend([
            ("lookback", "判定期間（足の本数）"),
            ("switch_threshold", "乗り換えの閾値"),
        ]),
        Some("mean_reversion") => need.extend([
            ("lookback", "判定期間（足の本数）"),
            ("entry_drop", "買いの基準（下落率）"),
        ]),
        Some("ma_cross") => need.extend([
            ("short_window", "短期の移動平均（足の本数）"),
            ("long_window", "長期の移動平均（足の本数）"),
        ]),
        Some("breakout") => need.extend([
            ("entry_window", "買い: 高値を見る本数"),
            ("exit_window", "売り: 安値を見る本数"),
        ]),
        Some("ts_momentum") => need.push(("lookback", "判定期間（足の本数）")),
        Some("rsi_reversion") => need.extend([
            ("lookback", "判定期間（足の本数）"),
            ("entry_level", "買いの水準（RSI）"),
            ("exit_level", "売りの水準（RSI）"),
        ]),
        Some("bollinger_reversion") => need.extend([
            ("lookback", "判定期間（足の本数）"),
            ("band_width", "バンドの幅（標準偏差の倍数）"),
        ]),
        _ => need.push(("strategy", "戦略")),
    }
    need.into_iter()
        .filter(|(key, _)| form.get(key).is_none())
        .map(|(_, label)| label)
        .collect()
}

/// 戦略ごとのパラメータの欄（実行設定の作成と試算で共通）。`val` は欄の今の値（エスケープ済み）。
pub(super) fn strategy_params_html(
    asset_opts: &str,
    val: &dyn Fn(&str) -> String,
    cost_aware: bool,
) -> String {
    let input = |key: &str, size: u32, hint: &str| {
        format!(
            "<div class=\"param\"><label>{} <input name=\"{key}\" value=\"{}\" size=\"{size}\"></label>{hint}{}</div>",
            param_label(key),
            val(key),
            super::words::guide_hint(key)
        )
    };
    format!(
        "<fieldset><legend>{hold}</legend><label>{asset_label} <select name=\"asset\">{asset_opts}</select></label></fieldset>\
         <fieldset><legend>{momentum}・{mean}・{ts}・{rsi}・{bollinger}</legend>{lookback}</fieldset>\
         <fieldset><legend>{momentum}・{ts}</legend>{min_return}</fieldset>\
         <fieldset><legend>{momentum}</legend>{switch}\
         <label><input type=\"checkbox\" name=\"cost_aware\"{checked}> {cost_label}</label></fieldset>\
         <fieldset><legend>{mean}</legend>{entry}{max_hold}</fieldset>\
         <fieldset><legend>{ma}</legend>{short_window}{long_window}</fieldset>\
         <fieldset><legend>{breakout}</legend>{entry_window}{exit_window}</fieldset>\
         <fieldset><legend>{rsi}</legend>{entry_level}{exit_level}</fieldset>\
         <fieldset><legend>{bollinger}</legend>{band_width}</fieldset>\
         <p class=\"note\">目安は日足で使う前提の範囲で、推奨値ではありません（根拠は「用語の説明」の「入力の目安」）。</p>",
        hold = strategy_name("hold"),
        momentum = strategy_name("momentum_rotation"),
        mean = strategy_name("mean_reversion"),
        ma = strategy_name("ma_cross"),
        breakout = strategy_name("breakout"),
        ts = strategy_name("ts_momentum"),
        rsi = strategy_name("rsi_reversion"),
        bollinger = strategy_name("bollinger_reversion"),
        short_window = input("short_window", 5, ""),
        long_window = input("long_window", 5, ""),
        entry_window = input("entry_window", 5, ""),
        exit_window = input("exit_window", 5, ""),
        entry_level = input(
            "entry_level",
            5,
            "<span class=\"note\">（0〜100。30 = RSI 30 以下で買う）</span>"
        ),
        exit_level = input(
            "exit_level",
            5,
            "<span class=\"note\">（買いの水準より大きく）</span>"
        ),
        band_width = input(
            "band_width",
            5,
            "<span class=\"note\">（2 = 平均から標準偏差の 2 倍下）</span>"
        ),
        asset_label = param_label("asset"),
        lookback = input(
            "lookback",
            5,
            "<span class=\"note\">（日足なら 1 本 = 1 日）</span>"
        ),
        switch = input(
            "switch_threshold",
            6,
            "<span class=\"note\">（0.04 = 4 ポイント差）</span>"
        ),
        min_return = input(
            "min_return",
            6,
            "<span class=\"note\">（0 = どれも値下がりなら待機）</span>"
        ),
        checked = if cost_aware { " checked" } else { "" },
        cost_label = param_label("cost_aware"),
        entry = input(
            "entry_drop",
            6,
            "<span class=\"note\">（0.10 = 10% の下落）</span>"
        ),
        max_hold = input(
            "max_hold_bars",
            5,
            "<span class=\"note\">（0 = 上限なし）</span>"
        ),
    )
}

pub(super) fn strategy_table(form: &Form) -> Result<toml::Table> {
    let name = form.required("strategy", "戦略")?;
    if !STRATEGIES.contains(&name) {
        return Err(Error::Invalid(format!(
            "戦略 {name} は画面からは選べません（{}。ほかの戦略は実行設定ファイルを直接書いてください）",
            STRATEGIES.map(strategy_name).join("・")
        )));
    }
    let mut t = toml::Table::new();
    t.insert("name".into(), toml::Value::String(name.into()));
    let int = |key: &str, label: &str| -> Result<Option<toml::Value>> {
        form.get(key)
            .map(|v| {
                v.parse::<i64>()
                    .map(toml::Value::Integer)
                    .map_err(|_| Error::Invalid(format!("{label}は整数で入れてください: {v}")))
            })
            .transpose()
    };
    let text = |key: &str| form.get(key).map(|v| toml::Value::String(v.into()));
    let mut put = |key: &str, v: Option<toml::Value>| {
        if let Some(v) = v {
            t.insert(key.into(), v);
        }
    };
    match name {
        "hold" => put(
            "asset",
            form.get("asset")
                .map(|a| toml::Value::String(a.to_uppercase())),
        ),
        "momentum_rotation" => {
            put("lookback", int("lookback", "判定期間")?);
            put("switch_threshold", text("switch_threshold"));
            put("min_return", text("min_return"));
            put(
                "cost_aware",
                Some(toml::Value::Boolean(form.get("cost_aware").is_some())),
            );
        }
        "mean_reversion" => {
            put("lookback", int("lookback", "判定期間")?);
            put("entry_drop", text("entry_drop"));
            put("max_hold_bars", int("max_hold_bars", "最長の保有期間")?);
        }
        "ma_cross" => {
            put("short_window", int("short_window", "短期の移動平均")?);
            put("long_window", int("long_window", "長期の移動平均")?);
        }
        "breakout" => {
            put("entry_window", int("entry_window", "買いで高値を見る本数")?);
            put("exit_window", int("exit_window", "売りで安値を見る本数")?);
        }
        "ts_momentum" => {
            put("lookback", int("lookback", "判定期間")?);
            put("min_return", text("min_return"));
        }
        "rsi_reversion" => {
            put("lookback", int("lookback", "判定期間")?);
            put("entry_level", text("entry_level"));
            put("exit_level", text("exit_level"));
        }
        _ => {
            put("lookback", int("lookback", "判定期間")?);
            put("band_width", text("band_width"));
        }
    }
    Ok(t)
}

impl App {
    /// 操作画面でバックテストを動かしているか。
    pub(super) fn backtest_running(&self) -> bool {
        lock_job(&self.job).as_ref().is_some_and(|j| !j.done)
    }

    // ---- 表示 ----

    /// バックテストのページ（実行・実行設定の作成・最近の実行）。
    pub(super) fn backtest_page(&self) -> Result<String> {
        let mut b = String::from(
            "<p class=\"note\">バックテストは、この操作画面のプロセスの中で 1 つずつ動かします（<code>backtest</code> コマンドと同じ処理）。始めるとすぐに実行 ID を返し、実行のページで状態（<code>runs.status</code>）を示します。操作画面を止めると、動いているバックテストは中断します。結果は検証用の参考値で、本ツールは投資助言を行いません。</p>",
        );
        if let Some((id, done)) = lock_job(&self.job).as_ref().map(|j| (j.run_id, j.done))
            && !done
        {
            let _ = write!(
                b,
                "<p class=\"running\">実行中: {}</p>",
                match id {
                    Some(id) => format!(
                        "<a href=\"{}\">実行 {id}</a>",
                        self.link(&format!("run?id={id}"))
                    ),
                    None => "準備中".into(),
                }
            );
        }
        b.push_str(&self.interrupted_html()?);

        b.push_str("<h2>バックテストを実行する</h2>");
        let configs = self.config_files();
        let runnable: Vec<(&String, &ConfigSummary)> = configs
            .iter()
            .filter_map(|(n, s)| s.as_ref().ok().map(|s| (n, s)))
            .collect();
        let _ = write!(
            b,
            "<p class=\"note\">操作画面を起動したフォルダー（{}）の実行設定ファイルから選びます。2 つ以上選ぶと、複数パターンの比較（取引所・足の間隔・期間・元手をそろえたもの）として順に動かします。</p>",
            esc(&self.out_dir.shown_short())
        );
        if runnable.is_empty() {
            b.push_str("<p>実行できる実行設定ファイルがありません。下の「実行設定を作る」か、初回セットアップで作ってください。</p>");
        } else {
            let mut fields = String::from(
                "<div class=\"wide\"><table><tr><th>選ぶ</th><th>戦略</th><th>期間</th><th>銘柄リスト</th><th>比較基準</th><th>元手</th><th>ファイル</th></tr>",
            );
            for (name, summary) in &runnable {
                fields.push_str(&summary.row_html(name));
            }
            fields.push_str("</table></div>");
            b.push_str(&self.form("backtest/run", &fields, "バックテストを始める"));
        }
        let unusable: Vec<String> = configs
            .iter()
            .filter_map(|(n, s)| s.as_ref().err().map(|e| format!("{n}: {e}")))
            .collect();
        if !unusable.is_empty() {
            b.push_str("<details><summary>使えない実行設定ファイル</summary><ul>");
            for u in unusable {
                let _ = write!(b, "<li>{}</li>", esc(&u));
            }
            b.push_str("</ul></details>");
        }

        b.push_str("<h2>実行設定を作る</h2>");
        let _ = write!(
            b,
            "<p class=\"note\">ここで作れるのは、{}の戦略だけです。積立・段階の切替・予定イベントのルールなどは、実行設定ファイルを直接書いてください（examples/run.*.example.toml）。パラメータに既定の値はありません。入れた値は利用者が決めたもので、本ツールが推奨する値ではありません。</p>",
            STRATEGIES.map(strategy_name).join("・")
        );
        b.push_str(&self.config_form(None)?);
        b.push_str(&super::words::glossary_html());

        b.push_str("<h2>最近の実行</h2>");
        let (table, _) = self.runs_table_html(RECENT_RUNS, 0)?;
        b.push_str(&table);
        b.push_str(&self.all_runs_link());
        Ok(b)
    }

    /// 実行設定を作るフォーム。`prev`（前に送った値）があれば、その値を入れて出し直す
    /// （入力の漏れで断ったときに、入れ直さずに直せるように）。
    fn config_form(&self, prev: Option<&Form>) -> Result<String> {
        let conn = self.db.conn();
        let pick = |key: &str| prev.and_then(|f| f.get(key));
        let val = |key: &str| esc(pick(key).unwrap_or(""));
        let today = now().jst_day_start();
        let default_from = today.plus_ms(-365 * 86_400_000).to_jst_date();
        let default_to = today.to_jst_date();
        let watchlists: Vec<String> = {
            let mut stmt = conn.prepare("SELECT name FROM watchlists ORDER BY name")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        let wl_refs: Vec<&str> = watchlists.iter().map(String::as_str).collect();
        let intervals: Vec<&str> = Interval::ALL.iter().map(|i| i.as_str()).collect();
        // 保有する銘柄の選択肢（登録済みの売買ペアの銘柄）
        let assets = known_assets(conn)?;
        let mut asset_opts = String::from("<option value=\"\">（選ばない）</option>");
        for (a, ex) in &assets {
            let sel = if pick("asset").is_some_and(|p| p.eq_ignore_ascii_case(a)) {
                " selected"
            } else {
                ""
            };
            let _ = write!(
                asset_opts,
                "<option value=\"{0}\" title=\"取引所: {1}\"{sel}>{0}</option>",
                esc(a),
                esc(ex)
            );
        }
        // 比較基準の選択肢: 銘柄リストの銘柄の hold、銘柄リストごとの equal_weight、cash
        // （hold:BTC は常に含まれるので出さない）
        let mut bench: Vec<(String, String, String)> = Vec::new();
        let mut members: Vec<String> = Vec::new();
        for w in &watchlists {
            for a in self.watchlist_assets(w).unwrap_or_default() {
                if !members.contains(&a) {
                    members.push(a);
                }
            }
        }
        members.sort();
        for a in members.iter().filter(|a| a.as_str() != "BTC") {
            let b = format!("hold:{a}");
            bench.push((b.clone(), benchmark_name(&b), b));
        }
        for w in &watchlists {
            let b = format!("equal_weight:{w}");
            bench.push((b.clone(), benchmark_name(&b), b));
        }
        bench.push(("cash".into(), benchmark_name("cash"), "cash".into()));
        // 前に送った比較基準: 選択肢にあるものはチェック、ないものは欄に戻す
        let sent: Vec<String> = prev
            .map(|f| split_list(&f.joined("benchmarks").unwrap_or_default()))
            .unwrap_or_default();
        let bench_checked: Vec<&str> = sent
            .iter()
            .map(String::as_str)
            .filter(|v| bench.iter().any(|(b, _, _)| b == v))
            .collect();
        let bench_other: Vec<&str> = sent
            .iter()
            .map(String::as_str)
            .filter(|v| !bench.iter().any(|(b, _, _)| b == v))
            .collect();
        Ok(self.form(
            "backtest/config",
            &format!(
                "<p><label>実行設定ファイル <input name=\"name\" value=\"{name}\" size=\"20\"></label></p>\
                 <p><label>取引所 <select name=\"exchange\">{ex}</select></label> \
                 <label>足の間隔 <select name=\"interval\">{iv}</select></label> \
                 <label>銘柄リスト <select name=\"watchlist\">{wl}</select></label></p>\
                 <p><label>期間の開始（YYYY-MM-DD） <input name=\"from\" value=\"{from}\" size=\"12\"></label> \
                 <label>期間の終わり <input name=\"to\" value=\"{to}\" size=\"12\"></label> \
                 <label>元手（円） <input name=\"initial_jpy\" value=\"{initial}\" size=\"10\"></label><br>\
                 <span class=\"note\">期間と元手は、初回セットアップと同じく 1 年前から今日まで・{default_initial} 円で始めます（比べる実行どうしは、取引所・足の間隔・期間・元手をそろえてください）。</span></p>\
                 <p><label>途中の入金（任意。1 行に「日付 金額」） <textarea name=\"deposits\" rows=\"3\" cols=\"30\" placeholder=\"2025-06-01 100000\">{deposits}</textarea></label><br>\
                 <span class=\"note\">期間の途中で資金を足した場合を試せます（#109）。その日以後の最初の判断時刻に入金し、戦略の目標に沿って使います（目標の銘柄を持っていれば買い増し、JPY で待機中なら待機を続けます）。比較基準にも同じ日に同じ額を入金し、損益・損益率には入金を数えません。</span></p>\
                 <p>比較基準（任意）: {bench}<br><label>そのほかの比較基準（任意。カンマ区切り） <input name=\"benchmarks\" value=\"{bench_other}\" size=\"30\"></label><br>\
                 <span class=\"note\">BTC のバイ・アンド・ホールドは常に含まれます。そのほかの比較基準の書き方: hold:&lt;銘柄&gt;（その銘柄を持ち続ける）、equal_weight:&lt;銘柄リスト&gt;（均等に持ち続ける）、cash（現金のまま）。銘柄にはローソク足が要ります（名前にマウスを重ねると、設定ファイルでの書き方が出ます）。</span></p>\
                 <p><label>戦略 <select name=\"strategy\">{st}</select></label></p>\
                 {params}\
                 <p>約定の見積もり: <label>スプレッド（片側） <input name=\"half_spread_rate\" value=\"{half_spread}\" size=\"7\"></label> \
                 <label>スリッページ <input name=\"slippage_rate\" value=\"{slippage}\" size=\"7\"></label> \
                 <label>上場廃止時のスリッページ <input name=\"delist_slippage_rate\" value=\"{delist}\" size=\"7\"></label><br>\
                 <span class=\"note\">約定の見積もりの値は、初回セットアップと同じ動作確認用の例です（<code>book-stats</code> で記録した板から見積もり直せます）。手数料は登録した履歴どおり（historical）です。</span></p>",
                ex = options(&EXCHANGES, pick("exchange")),
                iv = super::words::labeled_options(
                    &intervals
                        .iter()
                        .map(|i| (*i, super::words::interval_name(i)))
                        .collect::<Vec<_>>(),
                    Some(pick("interval").unwrap_or("1day"))
                ),
                wl = options(&wl_refs, Some(pick("watchlist").unwrap_or("main"))),
                st = strategy_options(&STRATEGIES, pick("strategy")),
                params = strategy_params_html(&asset_opts, &val, prev.is_some_and(|f| f.get("cost_aware").is_some())),
                bench = checkboxes("benchmarks", &bench, &bench_checked),
                bench_other = esc(&bench_other.join(", ")),
                name = esc(&pick("name").map_or_else(|| self.free_config_name("run.ui"), String::from)),
                from = esc(pick("from").unwrap_or(&default_from)),
                to = esc(pick("to").unwrap_or(&default_to)),
                initial = esc(pick("initial_jpy").unwrap_or(setup::DEFAULT_INITIAL_JPY)),
                deposits = esc(pick("deposits").unwrap_or("")),
                default_initial = setup::DEFAULT_INITIAL_JPY,
                half_spread = esc(pick("half_spread_rate").unwrap_or("0.0005")),
                slippage = esc(pick("slippage_rate").unwrap_or("0.0005")),
                delist = esc(pick("delist_slippage_rate").unwrap_or("0.02")),
            ),
            "実行設定ファイルを作る",
        ))
    }

    /// 実行設定を作れなかったときのページ: 理由と、送った値を入れたままのフォーム。
    pub(super) fn config_error_response(&self, form: &Form, e: &Error) -> Response {
        let msg = e.to_string();
        let msg = msg.strip_prefix("不正なデータ: ").unwrap_or(&msg);
        let body = match self.config_form(Some(form)) {
            Ok(f) => format!(
                "<p class=\"stopped\">{}</p><p class=\"note\">入れた値は残っています。直してから、もう一度送ってください。</p>{f}<p><a href=\"{}\">バックテストのページへ</a></p>",
                esc(msg),
                self.link("backtest")
            ),
            Err(fe) => format!(
                "<p class=\"stopped\">{}</p><p>フォームを作れません: {}</p>",
                esc(msg),
                esc(&fe.to_string())
            ),
        };
        Response::html(400, self.page("実行設定を作る", &body))
    }

    /// 「すべての実行結果」へのリンク。
    pub(super) fn all_runs_link(&self) -> String {
        format!(
            "<p><a href=\"{}\">すべての実行結果</a></p>",
            self.link("runs")
        )
    }

    /// 実行結果の一覧のページ（新しい順。`page` で前後のページへ送る）。
    pub(super) fn runs_page(&self, query: &Form) -> Result<String> {
        // ページの指定がない・読めないときは 1 ページ目
        let page: i64 = query
            .get("page")
            .and_then(|p| p.parse().ok())
            .filter(|p| (1..=1_000_000).contains(p))
            .unwrap_or(1);
        let offset = (page - 1).saturating_mul(RUNS_PER_PAGE);
        let (table, more) = self.runs_table_html(RUNS_PER_PAGE, offset)?;
        let mut b = String::from(
            "<p>バックテストの実行結果です（新しい順）。番号を押すと、比較・リスクの表と推移のグラフを開きます。</p>",
        );
        b.push_str(&runs_count_html(self.db.conn())?);
        b.push_str(&table);
        let mut nav = Vec::new();
        if page > 1 {
            nav.push(format!(
                "<a href=\"{}\">← 新しい実行</a>",
                self.link(&format!("runs?page={}", page - 1))
            ));
        }
        if more {
            nav.push(format!(
                "<a href=\"{}\">古い実行 →</a>",
                self.link(&format!("runs?page={}", page + 1))
            ));
        }
        if !nav.is_empty() {
            let _ = write!(b, "<p>{}（{page} ページ目）</p>", nav.join("　"));
        }
        Ok(b)
    }

    /// バックテスト（親を持たない実行）の表（新しい順に `offset` 件を飛ばして `limit` 件）と、
    /// その先にまだ実行があるか。
    pub(super) fn runs_table_html(&self, limit: i64, offset: i64) -> Result<(String, bool)> {
        let conn = self.db.conn();
        let interrupted = interrupted_backtests(conn, &self.db_path, now())?;
        // 1 件多く読んで、次のページがあるかを知る
        let mut stmt = conn.prepare(
            "SELECT r.run_id, r.strategy, r.status, r.started_at, r.note,
                    (SELECT e.total_jpy FROM equity_snapshots e
                     WHERE e.run_id = r.run_id ORDER BY e.ts DESC LIMIT 1)
             FROM runs r
             WHERE r.mode = 'backtest' AND r.parent_run_id IS NULL
             ORDER BY r.run_id DESC LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map([limit.saturating_add(1), offset], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let now = now();
        let mut b = String::from(
            "<div class=\"wide\"><table><tr><th>実行</th><th>戦略</th><th>状態</th><th>最終評価額</th><th>始めた時刻</th><th>メモ</th></tr>",
        );
        let mut count = 0;
        let mut more = false;
        for row in rows {
            let (id, strategy, status, started, note, total) = row?;
            if count == limit {
                more = true;
                break;
            }
            count += 1;
            // 親（複数パターンの比較・総当たり・評価分析）は評価額を持たない（結果ページで見る）
            let total = match total.and_then(|t| t.parse::<f64>().ok()) {
                Some(t) => yen(t),
                None if strategy.starts_with("set:") => "候補ごと".into(),
                None if strategy.starts_with("grid:") || strategy.starts_with("wf:") => {
                    "結果ページで".into()
                }
                None => "-".into(),
            };
            let mut name = strategy_name(&strategy);
            if strategy.starts_with("set:") {
                let _ = write!(name, "（候補 {}）", report::children_of(conn, id)?.len());
            }
            let mut memo = self.same_runs_mark(conn, id, &strategy)?;
            // 親に自動で入るメモは内部向けなので出さない
            if let Some(n) = note.as_deref().filter(|n| !is_parent_note(n)) {
                if !memo.is_empty() {
                    memo.push(' ');
                }
                memo.push_str(&esc(n));
            }
            let _ = write!(
                b,
                "<tr><td><a href=\"{}\">{id}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td class=\"memo\">{memo}</td></tr>",
                self.link(&format!("run?id={id}")),
                esc(&name),
                esc(status_text(&status, interrupted.contains(&id))),
                esc(&total),
                esc(&Timestamp(started).to_jst_short(now)),
            );
        }
        b.push_str("</table></div>");
        if count == 0 {
            let msg = if offset == 0 {
                "<p>バックテストの実行はまだありません。</p>"
            } else {
                "<p>このページに実行はありません。</p>"
            };
            return Ok((msg.into(), false));
        }
        b.push_str("<p class=\"note\">最終評価額は最後に記録した評価額です（「-」は記録がないもの。複数パターンの比較は、結果ページで候補ごとに見ます）。時刻は日本時間です。「同じ条件あり」の印は、取引所・戦略とパラメータ・手数料・期間・元手などが同じで、結果も同じになる実行がほかにあることを示します（押すと、結果ページでその実行の番号を見られます。要らないものは <code>runs delete</code> で消せます）。総当たり（grid:）の実行は、ここでは結果を見るだけです（実行は <code>grid</code> コマンドで行います）。評価分析（wf:）は「パラメータを探す」の画面からも動かせます。</p>");
        Ok((b, more))
    }

    /// `ids` の実行と同じ条件で動かした実行の知らせ（なければ空）。
    fn same_runs_html(&self, conn: &Connection, ids: &[i64]) -> Result<String> {
        let mut lines = String::new();
        for &id in ids {
            let same = same_condition_runs(conn, id)?;
            if same.is_empty() {
                continue;
            }
            let links: Vec<String> = same
                .iter()
                .map(|o| format!("<a href=\"{}\">{o}</a>", self.link(&format!("run?id={o}"))))
                .collect();
            let _ = write!(
                lines,
                "<li>実行 {id} と同じ条件: 実行 {}</li>",
                links.join("、")
            );
        }
        if lines.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "<div id=\"same\" class=\"stopped\"><p>同じ条件で動かした実行がすでにあります。</p><ul>{lines}</ul></div>\
             <p class=\"note\">取引所・銘柄リスト・戦略とパラメータ・手数料・約定の見積もり・期間・元手・足の間隔などが同じ実行です。\
             同じ条件なら結果も同じになります（あとでローソク足を取り直した・プログラムを更新した場合は変わることがあります）。\
             要らない実行は <code>crypto-analyzer runs delete --run 番号</code> で消せます（複数パターンの比較の親を消すと、その候補の実行もまとめて消えます）。</p>"
        ))
    }

    /// 一覧の 1 行の実行（複数パターンの比較なら、その候補ごと）と同じ条件の、ほかの実行。
    /// 同じ条件の実行がある分だけを、（実行または候補, ほかの実行）で返す。
    fn same_runs_of_row(
        &self,
        conn: &Connection,
        id: i64,
        strategy: &str,
    ) -> Result<Vec<(i64, Vec<i64>)>> {
        if strategy.starts_with("grid:") || strategy.starts_with("wf:") {
            return Ok(Vec::new());
        }
        let own = if strategy.starts_with("set:") {
            report::children_of(conn, id)?
        } else {
            vec![id]
        };
        let mut out = Vec::new();
        for &i in &own {
            // 同じ組の候補どうしは示さない
            let others: Vec<i64> = same_condition_runs(conn, i)?
                .into_iter()
                .filter(|o| !own.contains(o))
                .collect();
            if !others.is_empty() {
                out.push((i, others));
            }
        }
        Ok(out)
    }

    /// 一覧の「同じ条件あり ◯ 件」の印（同じ条件の実行がなければ空）。押すと結果ページの
    /// 同じ条件の実行の欄に飛ぶ。件数は、ほかの実行の数（複数パターンの比較は候補をまとめて数える）。
    fn same_runs_mark(&self, conn: &Connection, id: i64, strategy: &str) -> Result<String> {
        let others: std::collections::BTreeSet<i64> = self
            .same_runs_of_row(conn, id, strategy)?
            .into_iter()
            .flat_map(|(_, o)| o)
            .collect();
        if others.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(
            "<a class=\"mark\" href=\"{}#same\" title=\"同じ条件で動かした実行がほかに {n} 件あります。結果も同じになります\">同じ条件あり {n} 件</a>",
            self.link(&format!("run?id={id}")),
            n = others.len()
        ))
    }

    /// 中断した実行の知らせ（なければ空）。
    pub(super) fn interrupted_html(&self) -> Result<String> {
        let ids = interrupted_backtests(self.db.conn(), &self.db_path, now())?;
        if ids.is_empty() {
            return Ok(String::new());
        }
        let list: Vec<String> = ids
            .iter()
            .map(|id| {
                format!(
                    "<a href=\"{}\">{id}</a>",
                    self.link(&format!("run?id={id}"))
                )
            })
            .collect();
        let args: String = ids.iter().map(|id| format!(" --run {id}")).collect();
        Ok(format!(
            "<h2>中断した実行</h2><p class=\"stopped\">次のバックテストは、動かしていたプロセスが止まり、running のまま残っています: {}</p>\
             <p class=\"note\">比較には含めません。片付けるときは、コマンドで消してください（<code>--yes</code> を付けると消します。付けなければ消す対象を示すだけです）: <code>crypto-analyzer --db {} runs delete{args} --include-running</code></p>",
            list.join("、"),
            esc(&self.db_label)
        ))
    }

    /// 中断した実行の知らせ（起動したときに端末に出す）。なければ `None`。
    pub fn interrupted_notice(&self) -> Result<Option<String>> {
        let ids = interrupted_backtests(self.db.conn(), &self.db_path, now())?;
        if ids.is_empty() {
            return Ok(None);
        }
        let list: Vec<String> = ids.iter().map(i64::to_string).collect();
        Ok(Some(format!(
            "中断したバックテストがあります（running のまま残っています）: 実行 {}。比較には含めません。片付けるときは runs delete --include-running で消してください",
            list.join(", ")
        )))
    }

    /// 銘柄リストの今の銘柄（銘柄リストがなければ `None`）。
    pub(super) fn watchlist_assets(&self, name: &str) -> Option<Vec<String>> {
        let conn = self.db.conn();
        let mut stmt = conn
            .prepare(
                "SELECT m.asset FROM watchlist_members m JOIN watchlists w USING (watchlist_id)
                 WHERE w.name = ?1 AND (m.removed_at IS NULL OR m.removed_at > ?2)
                 GROUP BY m.asset ORDER BY m.asset",
            )
            .ok()?;
        let assets: Vec<String> = stmt
            .query_map(rusqlite::params![name, now().ms()], |r| r.get(0))
            .ok()?
            .filter_map(|r| r.ok())
            .collect();
        (!assets.is_empty()).then_some(assets)
    }

    /// 操作画面を起動したフォルダーの `*.toml`（名前と、使えるなら設定の要約、使えなければその理由）。
    fn config_files(&self) -> Vec<(String, std::result::Result<ConfigSummary, String>)> {
        let Ok(dir) = std::fs::read_dir(&self.out_dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = dir
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| config_file_name(n).is_ok() && !self.is_db_file(&self.out_dir.join(n)))
            .collect();
        names.sort();
        names.truncate(MAX_CONFIGS);
        names
            .into_iter()
            .filter_map(|n| {
                let text = read_config(&self.out_dir.join(&n));
                // [run] のない TOML（Cargo.toml・条件ファイルなど）は、実行設定ではないので並べない。
                // TOML として読めないものは、壊れた実行設定かもしれないので「使えない」に出す
                if let Ok(t) = &text
                    && t.parse::<toml::Table>()
                        .is_ok_and(|v| !v.contains_key("run"))
                {
                    return None;
                }
                let summary = text
                    .and_then(|text| {
                        let file = RunFile::parse(&text)?;
                        if file.grid.is_some() || file.split.is_some() {
                            return Err(Error::Invalid(
                                "総当たり用の設定です（grid コマンドで実行します）".into(),
                            ));
                        }
                        let r = &file.run;
                        // 保有・積立の銘柄（どの銘柄を買う戦略か分かるように）
                        let st = &file.strategy;
                        let mut strategy = strategy_name(&st.name);
                        let targets: Vec<&str> =
                            st.targets.iter().map(|t| t.asset.as_str()).collect();
                        if let Some(a) = &st.asset {
                            strategy.push_str(&format!("（{a}）"));
                        } else if !targets.is_empty() {
                            strategy.push_str(&format!("（{}）", targets.join("・")));
                        }
                        if !file.phases.is_empty() {
                            strategy.push_str("（段階の切替あり）");
                        }
                        let members = self
                            .watchlist_assets(&r.watchlist)
                            .map(|m| m.join("・"))
                            .unwrap_or_else(|| "データベースにありません".into());
                        let mut benchmarks = vec!["hold:BTC".to_string()];
                        for b in &r.benchmarks {
                            if !benchmarks.contains(b) {
                                benchmarks.push(b.clone());
                            }
                        }
                        let deposits = (!r.deposits.is_empty()).then(|| {
                            let total: rust_decimal::Decimal = r
                                .deposits
                                .iter()
                                .filter_map(|d| crate::domain::parse_dec(&d.jpy).ok())
                                .sum();
                            format!(
                                "途中の入金 {} 回（合計 {}）",
                                r.deposits.len(),
                                super::theme::yen(total, false)
                            )
                        });
                        Ok(ConfigSummary {
                            strategy,
                            period: format!("{}〜{}", slash_date(&r.from), slash_date(&r.to)),
                            market: format!("{}・{}", interval_name(&r.interval), r.exchange),
                            watchlist: r.watchlist.clone(),
                            members,
                            benchmarks: benchmarks.iter().map(|b| benchmark_name(b)).collect(),
                            initial: crate::domain::parse_dec(&r.initial_jpy)
                                .map(|v| super::theme::yen(v, false))
                                .unwrap_or_else(|_| format!("{} 円", r.initial_jpy)),
                            deposits,
                        })
                    })
                    .map_err(|e| e.to_string());
                Some((n, summary))
            })
            .collect()
    }

    /// 実行のページ（状態・進み具合・比較の表とグラフ）。実行中なら読み直すよう `true` を返す。
    pub(super) fn run_page(&self, query: &Form, host: &str) -> Result<(String, String, bool)> {
        let id: i64 = query
            .required("id", "実行 ID")?
            .parse()
            .map_err(|_| Error::Invalid("実行 ID は整数です".into()))?;
        let conn = self.db.conn();
        let Some(run) = run_row(conn, id)? else {
            return Ok((
                "実行".into(),
                format!("<p>実行 {id} はありません（消された可能性があります）。</p>"),
                false,
            ));
        };
        let interrupted = interrupted_backtests(conn, &self.db_path, now())?;
        let is_interrupted = interrupted.contains(&id);
        let mut b = String::new();
        let _ = write!(
            b,
            "<table><tr><th>実行</th><td>{}</td></tr><tr><th>モード</th><td>{}</td></tr><tr><th>戦略</th><td>{}</td></tr>\
             <tr><th>状態</th><td>{}</td></tr><tr><th>始めた時刻（日本時間）</th><td>{}</td></tr><tr><th>メモ</th><td>{}</td></tr></table>",
            run.run_id,
            esc(&run.mode),
            esc(&strategy_name(&run.strategy)),
            esc(status_text(&run.status, is_interrupted)),
            time_html(Timestamp(run.started_at)),
            esc(run.note.as_deref().unwrap_or("")),
        );
        if let Some(p) = run.parent_run_id {
            let _ = write!(
                b,
                "<p>親の実行: <a href=\"{}\">{p}</a></p>",
                self.link(&format!("run?id={p}"))
            );
        }
        if let Some(reason) = &run.failure_reason {
            let _ = write!(b, "<p class=\"stopped\">失敗の理由: {}</p>", esc(reason));
        }
        let running = run.status == "running" && !is_interrupted;
        if running {
            b.push_str(&self.progress_html(id));
            let _ = write!(
                b,
                "<p class=\"note\">{REFRESH_SECS} 秒ごとに読み直します。状態はデータベースの記録（runs.status）を示します。</p>"
            );
            return Ok((format!("実行 {id}"), b, true));
        }
        if is_interrupted {
            b.push_str(&self.interrupted_html()?);
            return Ok((format!("実行 {id}"), b, false));
        }
        if run.mode != "backtest" {
            b.push_str(
                "<p class=\"note\">バックテストでない実行は、閲覧ツールで見てください。</p>",
            );
            return Ok((format!("実行 {id}"), b, false));
        }
        // 総当たり・評価分析は、コマンドと同じ表を見るだけ
        if run.strategy.starts_with("grid:") {
            b.push_str("<h2>パラメータ総当たりの結果</h2>");
            b.push_str(&report_html(&report::grid_table(conn, id)?));
            return Ok((format!("実行 {id}"), b, false));
        }
        if run.strategy.starts_with("wf:") {
            b.push_str(&self.walk_forward_summary_html(conn, id)?);
            b.push_str("<h2>評価分析の結果</h2>");
            b.push_str(&report_html(&report::walk_forward::walk_forward_table(
                conn, id,
            )?));
            return Ok((format!("実行 {id}"), b, false));
        }
        let ids: Vec<i64> = if run.strategy.starts_with("set:") {
            // 中断・実行中の候補は比べない（途中の値になるため）
            report::children_of(conn, id)?
                .into_iter()
                .filter(|c| {
                    run_row(conn, *c)
                        .ok()
                        .flatten()
                        .is_some_and(|r| r.status != "running")
                })
                .collect()
        } else {
            vec![id]
        };
        if ids.is_empty() {
            b.push_str("<p>比べられる実行がありません。</p>");
            return Ok((format!("実行 {id}"), b, false));
        }
        if ids == [id] {
            b.push_str(&run_kpis_html(conn, id)?);
        }
        b.push_str(&self.same_runs_html(conn, &ids)?);
        b.push_str("<h2>比較（compare と同じ表）</h2>");
        b.push_str(&report_html(&report::compare_table(conn, &ids, None)?));
        b.push_str("<h2>リスク（risk と同じ表）</h2>");
        b.push_str(&report_html(&report::risk::risk_table(
            conn,
            &ids,
            &report::risk::RiskOptions::default(),
        )?));
        b.push_str("<h2>評価額と比較基準の推移</h2>");
        let chart = chart_svg(conn, &ids)?;
        if chart.is_empty() {
            b.push_str("<p>描ける記録がありません。</p>");
        } else {
            b.push_str(&chart);
            if ids.len() > CHART_RUNS {
                let _ = write!(
                    b,
                    "<p class=\"note\">グラフには最初の {CHART_RUNS} 件の実行だけを描きます。</p>"
                );
            }
        }
        // 閲覧ツールの「比較基準との推移」（合言葉を含まない URL）
        let name = host.rsplit_once(':').map_or(host, |(n, _)| n);
        let db = self
            .db_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        b.push_str("<h2>閲覧ツールで見る</h2><ul>");
        for i in &ids {
            let url = format!(
                // グラフの設定（横軸は時刻、系列で色分け）を付けて開く
                "http://{name}:{}/{}/vs_benchmark?run_id={i}#g.mark=line&g.x_column=jst_time&g.x_type=temporal&g.y_column=value_jpy&g.y_type=quantitative&g.color_column=series",
                self.viewer_port,
                percent_encode(&db)
            );
            let _ = write!(
                b,
                "<li><a href=\"{u}\" rel=\"noreferrer\">実行 {i} の比較基準との推移</a></li>",
                u = esc(&url)
            );
        }
        b.push_str("</ul><p class=\"note\">閲覧ツール（Datasette）は別に起動します（docs/viewer.md）。</p>");
        Ok((format!("実行 {id}"), b, false))
    }

    /// 操作画面で動かしている実行の進み具合（その実行でなければ空）。
    fn progress_html(&self, id: i64) -> String {
        let job = lock_job(&self.job);
        let Some(job) = job.as_ref().filter(|j| j.progress.contains_key(&id)) else {
            return "<p>実行中です（ほかのプロセスで動いている実行は、進み具合を示せません）。</p>"
                .into();
        };
        let mut b = String::from("<h2>進み具合</h2><ul>");
        let is_parent = job.parent && job.run_id == Some(id);
        for (rid, (done, total)) in &job.progress {
            if *rid != id && !is_parent {
                continue;
            }
            let what = if *rid == id && is_parent {
                job.parent_unit
            } else {
                "判断時刻"
            };
            let _ = write!(
                b,
                "<li>実行 <a href=\"{}\">{rid}</a>: {what} {done} / {total}</li>",
                self.link(&format!("run?id={rid}"))
            );
        }
        b.push_str("</ul>");
        b
    }

    // ---- 書き込み ----

    /// 実行設定ファイルを作る（画面の入力から。上書きしない）。
    pub(super) fn post_backtest_config(&mut self, form: &Form) -> Result<String> {
        let missing = missing_config_fields(form);
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "次の欄が空です。入れてから、もう一度送ってください: {}",
                missing
                    .iter()
                    .map(|m| format!("「{m}」"))
                    .collect::<Vec<_>>()
                    .join("・")
            )));
        }
        let name = config_file_name(form.required("name", "実行設定ファイルの名前")?)?.to_string();
        let out = self.out_dir.join(&name);
        if self.is_db_file(&out) {
            return Err(Error::Invalid(format!(
                "{name} はデータベースのファイルです"
            )));
        }
        if out.exists() {
            return Err(Error::Invalid(format!(
                "実行設定ファイル {name} は既にあります（上書きしません）。別の名前を入れてください"
            )));
        }
        let s = |v: &str| toml::Value::String(v.into());
        let mut run = toml::Table::new();
        run.insert("exchange".into(), s(form.required("exchange", "取引所")?));
        run.insert("interval".into(), s(form.required("interval", "足の間隔")?));
        run.insert("from".into(), s(form.required("from", "期間の開始")?));
        run.insert("to".into(), s(form.required("to", "期間の終わり")?));
        run.insert(
            "watchlist".into(),
            s(form.required("watchlist", "銘柄リスト")?),
        );
        run.insert(
            "initial_jpy".into(),
            s(form.required("initial_jpy", "元手")?),
        );
        let benchmarks = split_list(&form.joined("benchmarks").unwrap_or_default());
        run.insert(
            "benchmarks".into(),
            toml::Value::Array(benchmarks.iter().map(|b| s(b)).collect()),
        );
        let deposits = deposits_toml(form.get("deposits").unwrap_or(""))?;
        let strategy = strategy_table(form)?;
        let mut fees = toml::Table::new();
        fees.insert("mode".into(), s("historical"));
        let mut em = toml::Table::new();
        for (key, label) in [
            ("half_spread_rate", "片側スプレッド"),
            ("slippage_rate", "滑り"),
            ("delist_slippage_rate", "上場廃止時の滑り"),
        ] {
            em.insert(key.into(), s(form.required(key, label)?));
        }
        let section = |name: &str, t: &toml::Table| -> Result<String> {
            Ok(format!(
                "[{name}]\n{}",
                toml::to_string(t)
                    .map_err(|e| Error::Invalid(format!("実行設定ファイルを作れません: {e}")))?
            ))
        };
        let text = format!(
            "# crypto-analyzer の操作画面で作った実行設定（{}）。\n\
             #\n\
             #   crypto-analyzer backtest --config <このファイル>\n\
             #\n\
             # パラメータの値は利用者が入れたもので、本ツールが推奨する値ではありません（本ツールは投資助言を行いません）。\n\
             # 約定の見積もり（[exec_model]）の既定値は動作確認用の例です。\n\n{}{}\n{}\n{}\n{}",
            now().to_jst_date(),
            section("run", &run)?,
            deposits,
            section("strategy", &strategy)?,
            section("fees", &fees)?,
            section("exec_model", &em)?,
        );
        // 読み戻して、バックテストに使えることを確かめてから書く
        let (cfg, strategy) = load_run_config(&text)?;
        engine::validate_config(&cfg)?;
        let catalog = Catalog::load(self.db.conn())?;
        let warnings = engine::fee_warnings(&catalog, &cfg, strategy.as_ref());
        files::publish_new_file(&out, text.as_bytes())?;
        let mut b = format!(
            "<p>実行設定ファイル {} を作りました（{}）。<a href=\"{}\">バックテストのページ</a>で選んで実行できます。</p>",
            esc(&name),
            esc(&self.out_dir.shown_short()),
            self.link("backtest")
        );
        b.push_str(&warnings_html(&warnings));
        Ok(b)
    }

    /// 選んだ実行設定ファイルでバックテストを始め、実行 ID を返す（終わるのは待たない）。
    pub(super) fn post_backtest_run(&mut self, form: &Form) -> Result<String> {
        let names: Vec<String> = form
            .all("file")
            .into_iter()
            .map(|n| config_file_name(n).map(str::to_string))
            .collect::<Result<_>>()?;
        if names.is_empty() {
            return Err(Error::Invalid("実行設定ファイルを選んでください".into()));
        }
        let mut seen = std::collections::BTreeSet::new();
        if !names.iter().all(|n| seen.insert(n)) {
            return Err(Error::Invalid(
                "同じ実行設定ファイルが重なっています".into(),
            ));
        }
        // 先に読んで確かめる（間違いは、始める前にこのページで示す）
        let catalog = Catalog::load(self.db.conn())?;
        let mut texts = Vec::with_capacity(names.len());
        let mut warnings = Vec::new();
        for n in &names {
            let path = self.out_dir.join(n);
            if self.is_db_file(&path) {
                return Err(Error::Invalid(format!("{n} はデータベースのファイルです")));
            }
            // 一覧と同じく、通常のファイルだけを読む（シンボリックリンクはたどらない）
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|_| Error::Invalid(format!("{n} がありません")))?;
            if !meta.is_file() {
                return Err(Error::Invalid(format!(
                    "{n} は通常のファイルではありません"
                )));
            }
            let text = read_config(&path)?;
            let (cfg, strategy) =
                load_run_config(&text).map_err(|e| Error::Invalid(format!("{n}: {e}")))?;
            warnings.extend(
                engine::fee_warnings(&catalog, &cfg, strategy.as_ref())
                    .into_iter()
                    .map(|w| format!("{n}: {w}")),
            );
            texts.push((n.clone(), text));
        }
        self.start_backtest(texts, &warnings)
    }

    /// 実行設定（名前, 中身）でバックテストを始め、始めたことを示す HTML を返す（終わるのは待たない）。
    /// 2 つ以上なら複数パターンの比較として動かす。`warnings` は結果に添える手数料の警告。
    pub(super) fn start_backtest(
        &self,
        texts: Vec<(String, String)>,
        warnings: &[String],
    ) -> Result<String> {
        let parent = (texts.len() > 1).then_some("候補");
        let id = self.start_job(
            parent,
            Box::new(move |db, catalog, progress| run_texts(db, catalog, texts, progress)),
        )?;
        let mut b = format!(
            "<p>実行 {id} を始めました。<a href=\"{}\">実行 {id} のページ</a>で状態と結果を見られます。</p>             <p class=\"note\">このページを読み直しても、もう一度は始めません。始めたかどうかは、バックテストのページの「最近の実行」で確かめられます。</p>",
            self.link(&format!("run?id={id}"))
        );
        b.push_str(&warnings_html(warnings));
        Ok(b)
    }

    /// 仕事を別のスレッドで始め、登録した実行 ID（親があれば親）を返す。同時には 1 つだけ。
    /// `parent` は、親の実行を作る仕事の、親の進み具合の数え方。
    pub(super) fn start_job(&self, parent: Option<&'static str>, work: Work) -> Result<i64> {
        {
            let mut job = lock_job(&self.job);
            if let Some(j) = job.as_ref().filter(|j| !j.done) {
                return Err(Error::Invalid(format!(
                    "ほかのバックテスト（{}）を動かしています。終わってから、もう一度始めてください",
                    j.run_id
                        .map(|id| format!("実行 {id}"))
                        .unwrap_or_else(|| "準備中".into())
                )));
            }
            *job = Some(Job {
                parent: parent.is_some(),
                parent_unit: parent.unwrap_or(""),
                ..Job::default()
            });
        }
        let (tx, rx) = mpsc::channel::<std::result::Result<i64, String>>();
        let slot = Arc::clone(&self.job);
        let db_path = self.db_path.clone();
        std::thread::spawn(move || {
            // panic で抜けても、次のバックテストを始められるようにする（最後に手放す）
            let _mark = MarkDone(Arc::clone(&slot));
            let progress = |id: i64, done: usize, total: usize| {
                let mut job = lock_job(&slot);
                if let Some(j) = job.as_mut() {
                    if j.run_id.is_none() {
                        j.run_id = Some(id);
                        let _ = tx.send(Ok(id));
                    }
                    j.progress.insert(id, (done, total));
                }
            };
            let result = run_job(&db_path, work, &progress);
            let mut job = lock_job(&slot);
            if let Some(j) = job.as_mut() {
                // 登録する前に失敗したら、その理由を返す（登録した後の失敗は runs.status と理由に残る）
                if j.run_id.is_none() {
                    let _ = tx.send(Err(match result {
                        Err(e) => e.to_string(),
                        Ok(()) => "実行を登録できませんでした".into(),
                    }));
                }
                j.done = true;
            }
        });
        match rx.recv() {
            Ok(Ok(id)) => Ok(id),
            Ok(Err(e)) => Err(Error::Invalid(format!("始められませんでした: {e}"))),
            Err(_) => Err(Error::Invalid("始められませんでした".into())),
        }
    }
}

/// 手数料の行がない期間・確かめられていない期間の知らせ（コマンドの警告と同じ）。
pub(super) fn warnings_html(warnings: &[String]) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let mut b = String::from(
        "<p class=\"stopped\">この実行の期間に、手数料の行がない期間か、確かめられていない期間があります（行がない期間と改定日が分からない期間は、その時点の手数料を使うと止まります）。</p><ul>",
    );
    for w in warnings {
        let _ = write!(b, "<li>{}</li>", esc(w));
    }
    b.push_str("</ul>");
    b
}

/// 別のスレッドで、データベースを開き直して仕事を動かす。
fn run_job(db_path: &Path, work: Work, progress: &(dyn Fn(i64, usize, usize) + '_)) -> Result<()> {
    let db = match Db::open_without_migration(db_path)? {
        Ok(db) => db,
        Err(m) => return Err(Error::Invalid(super::mismatch_guidance(m, db_path))),
    };
    let catalog = Catalog::load(db.conn())?;
    work(&db, &catalog, progress)
}

/// 実行設定（1 つならバックテスト、2 つ以上なら複数パターンの比較）を動かす。
fn run_texts(
    db: &Db,
    catalog: &Catalog,
    texts: Vec<(String, String)>,
    progress: engine::Progress<'_>,
) -> Result<()> {
    if texts.len() == 1 {
        let (_, text) = &texts[0];
        let (cfg, mut strategy) = load_run_config(text)?;
        run_backtest_with_progress(db, catalog, strategy.as_mut(), &cfg, Some(progress))?;
    } else {
        let mut candidates = texts
            .iter()
            .map(|(label, text)| {
                let (cfg, strategy) = load_run_config(text)?;
                Ok(Candidate {
                    label: label.clone(),
                    strategy,
                    cfg,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        run_backtest_set_with_progress(db, catalog, &mut candidates, Some(progress))?;
    }
    Ok(())
}

/// URL のパスの 1 区切りに入れる文字列（英数字と - . _ ~ 以外を % で表す）。
pub(super) fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// 画面に出す前に、HTML の応答にする（実行中なら読み直す）。
pub(super) fn run_response(app: &App, query: &Form, host: &str) -> Response {
    match app.run_page(query, host) {
        Ok((title, body, refresh)) => Response::html(
            200,
            app.page_with(&title, &body, refresh.then_some(REFRESH_SECS)),
        ),
        Err(e) => Response::html(
            400,
            app.page(
                "できませんでした",
                &format!("<p>{}</p>", esc(&e.to_string())),
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::daemon;
    use crate::domain::time::DAY_MS;
    use crate::engine::set::run_backtest_set;
    use crate::storage::runs::{DeleteOptions, Selection, delete_runs};
    use crate::ui::conditions::tests::{Env, env, get, post};

    /// 動かしているバックテストが終わるまで待つ。
    fn wait(app: &App) {
        let start = Instant::now();
        while !lock_job(&app.job).as_ref().is_some_and(|j| j.done) {
            assert!(start.elapsed() < Duration::from_secs(120), "終わりません");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 初回セットアップで条件と日足を入れ、保有し続ける実行設定（run.hold.toml）を作る。期間を返す。
    fn prepare(e: &mut Env) -> (String, String) {
        let since = now().plus_ms(-20 * DAY_MS).to_jst_date();
        let (s, body) = post(
            &mut e.app,
            "setup",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("watchlist", "main"),
                ("benchmarks", "hold:ETH, cash"),
                ("since", since.as_str()),
                ("initial_jpy", "30000"),
                ("out", "run.hold.toml"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        let file =
            RunFile::parse(&std::fs::read_to_string(e.dir.join("run.hold.toml")).unwrap()).unwrap();
        (file.run.from.clone(), file.run.to.clone())
    }

    fn momentum_fields<'a>(name: &'a str, from: &'a str, to: &'a str) -> Vec<(&'a str, &'a str)> {
        vec![
            ("name", name),
            ("exchange", "bitbank"),
            ("interval", "1day"),
            ("watchlist", "main"),
            ("from", from),
            ("to", to),
            ("initial_jpy", "30000"),
            // チェックボックスで選んだ値と、欄に打った値（重なりは 1 つにする）
            ("benchmarks", "hold:ETH"),
            ("benchmarks", "cash, hold:ETH"),
            ("strategy", "momentum_rotation"),
            ("lookback", "3"),
            ("switch_threshold", "0.1"),
            ("min_return", "0"),
            ("cost_aware", "on"),
            ("half_spread_rate", "0.0005"),
            ("slippage_rate", "0.0005"),
            ("delist_slippage_rate", "0.02"),
        ]
    }

    /// 始めたページから実行 ID を読む。
    fn started(body: &str) -> i64 {
        let rest = body.split("実行 ").nth(1).expect(body);
        rest.split(' ').next().unwrap().parse().expect(body)
    }

    fn start(app: &mut App, files: &[&str]) -> i64 {
        let fields: Vec<(&str, &str)> = files.iter().map(|f| ("file", *f)).collect();
        let (s, body) = post(app, "backtest/run", &fields);
        assert_eq!(s, 200, "{body}");
        let id = started(&body);
        wait(app);
        id
    }

    fn status(app: &App, id: i64) -> String {
        app.db
            .conn()
            .query_row("SELECT status FROM runs WHERE run_id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    /// バックテストの実行のうち、`cond` に当たるものの件数。
    fn count_runs(conn: &Connection, cond: &str) -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM runs WHERE mode = 'backtest' AND {cond}"),
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// 件数の内訳は、実行がなければ出さず、比較などの中の実行がなければ全件数だけを出す（#101）。
    #[test]
    fn runs_count_shows_the_breakdown_only_when_needed() {
        let mut e = env("bt-count");
        assert_eq!(runs_count_html(e.app.db.conn()).unwrap(), "");
        prepare(&mut e);
        let id = start(&mut e.app, &["run.hold.toml"]);
        assert_eq!(status(&e.app, id), "finished");
        let html = runs_count_html(e.app.db.conn()).unwrap();
        assert_eq!(html, "<p>バックテストの実行は全 1 件です。</p>");
    }

    #[test]
    fn chart_ticks_are_round_numbers() {
        assert_eq!(nice_step(7_731.0), 10_000.0);
        assert_eq!(nice_step(4_200.0), 5_000.0);
        assert_eq!(nice_step(2_100.0), 2_500.0);
        assert_eq!(nice_step(1_000.0), 1_000.0);
        assert_eq!(nice_step(0.3), 0.5);
        assert_eq!(nice_step(0.0), 1.0);
        assert_eq!(yen(-1_234_567.4), "-1,234,567 円");
    }

    /// 途中の入金（#109）を画面で入れると、実行設定の `[[run.deposits]]` に書き、実行の一覧の要約にも出す。
    /// 形の読めない行は、行の番号を示して断り、入れた値を残す。
    #[test]
    fn config_form_writes_scheduled_deposits() {
        let mut e = env("bt-deposits");
        let (from, to) = prepare(&mut e);
        let d1 = Timestamp::parse(&from)
            .unwrap()
            .plus_ms(5 * DAY_MS)
            .to_jst_date();
        let d2 = Timestamp::parse(&from)
            .unwrap()
            .plus_ms(9 * DAY_MS)
            .to_jst_date();
        let lines = format!("{d1} 50000\n\n{d2},1_000\n");
        let mut f = momentum_fields("run.dep.toml", &from, &to);
        f.push(("deposits", &lines));
        let (s, body) = post(&mut e.app, "backtest/config", &f);
        assert_eq!(s, 200, "{body}");
        let text = std::fs::read_to_string(e.dir.join("run.dep.toml")).unwrap();
        let (cfg, _) = load_run_config(&text).unwrap();
        assert_eq!(cfg.deposits.len(), 2);
        assert_eq!(cfg.deposits[0].at, Timestamp::parse(&d1).unwrap());
        assert_eq!(cfg.deposits[1].jpy, crate::domain::dec("1000"));
        let page = String::from_utf8(get(&mut e.app, "backtest").body).unwrap();
        assert!(page.contains("途中の入金 2 回（合計 51,000 円）"), "{page}");

        let mut f = momentum_fields("run.bad.toml", &from, &to);
        f.push(("deposits", "2025-06-01"));
        let (s, body) = post(&mut e.app, "backtest/config", &f);
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("途中の入金の 1 行目"), "{body}");
        assert!(body.contains(">2025-06-01</textarea>"), "{body}");
        // 期間の外の入金は、設定の読み込みで断る
        let mut f = momentum_fields("run.bad.toml", &from, &to);
        f.push(("deposits", "2000-01-01 1000"));
        let (s, body) = post(&mut e.app, "backtest/config", &f);
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("実行の期間の開始より後"), "{body}");
        assert!(!e.dir.join("run.bad.toml").exists());
    }

    #[test]
    fn runs_ui_configs_like_the_commands() {
        let mut e = env("bt");
        let (from, to) = prepare(&mut e);
        // 実行設定ファイルを作る（上書きしない。読み戻して使えるものだけ）
        let fields = momentum_fields("run.mom.toml", &from, &to);
        let (s, body) = post(&mut e.app, "backtest/config", &fields);
        assert_eq!(s, 200, "{body}");
        let text = std::fs::read_to_string(e.dir.join("run.mom.toml")).unwrap();
        let (cfg, strategy) = load_run_config(&text).unwrap();
        assert_eq!(strategy.name(), "momentum_rotation");
        assert_eq!(cfg.benchmarks, vec!["hold:ETH".to_string(), "cash".into()]);
        let (s, body) = post(&mut e.app, "backtest/config", &fields);
        assert_eq!(s, 400);
        assert!(body.contains("既にあります"), "{body}");
        // 空の欄はまとめて示し、送った値を入れたままフォームを出し直す（入れ直さずに直せる）
        let mut f = momentum_fields("run.keep.toml", "", &to);
        for (k, v) in f.iter_mut() {
            if *k == "lookback" || *k == "switch_threshold" {
                *v = "";
            }
        }
        f.push(("benchmarks", "hold:XYZ"));
        let (s, body) = post(&mut e.app, "backtest/config", &f);
        assert_eq!(s, 400, "{body}");
        for label in [
            "「期間の開始」",
            "「判定期間（足の本数）」",
            "「乗り換えの閾値」",
        ] {
            assert!(body.contains(label), "{label}: {body}");
        }
        assert!(body.contains("入れた値は残っています"), "{body}");
        assert!(body.contains("value=\"run.keep.toml\""), "{body}");
        assert!(
            body.contains(&format!("name=\"to\" value=\"{to}\"")),
            "{body}"
        );
        assert!(
            body.contains("value=\"momentum_rotation\" selected>"),
            "{body}"
        );
        assert!(body.contains("name=\"cost_aware\" checked>"), "{body}");
        assert!(body.contains("value=\"cash\" checked>"), "{body}");
        assert!(body.contains("value=\"hold:XYZ\""), "{body}");
        assert!(!e.dir.join("run.keep.toml").exists());

        // 戦略に要る値が空なら、画面の欄の名前で案内する
        for (strategy, key, label) in [
            ("hold", "asset", "保有する銘柄"),
            ("momentum_rotation", "lookback", "判定期間"),
            ("momentum_rotation", "switch_threshold", "乗り換えの閾値"),
            ("mean_reversion", "entry_drop", "買いの基準"),
        ] {
            let mut f = momentum_fields("run.need.toml", &from, &to);
            for (k, v) in f.iter_mut() {
                if *k == "strategy" {
                    *v = strategy;
                }
                if *k == key {
                    *v = "";
                }
            }
            f.push(("asset", if key == "asset" { "" } else { "ETH" }));
            f.push(("entry_drop", if key == "entry_drop" { "" } else { "0.05" }));
            let (s, body) = post(&mut e.app, "backtest/config", &f);
            assert_eq!(s, 400, "{strategy} {key}: {body}");
            assert!(body.contains(label), "{strategy} {key}: {body}");
            assert!(!e.dir.join("run.need.toml").exists());
        }
        for (k, v) in [
            ("strategy", "accumulate"),
            ("lookback", "x"),
            ("name", "../x.toml"),
            ("from", "not-a-date"),
        ] {
            let mut f = momentum_fields("run.bad.toml", &from, &to);
            f.retain(|(n, _)| *n != k);
            f.push((k, v));
            let (s, body) = post(&mut e.app, "backtest/config", &f);
            assert_eq!(s, 400, "{k}={v}: {body}");
        }
        assert!(!e.dir.join("run.bad.toml").exists());
        // 実行設定ではない TOML（[run] がない）は並べない。TOML として壊れたものは「使えない」に出す
        std::fs::write(
            e.dir.join("Cargo.toml"),
            "[package]
name = \"x\"
",
        )
        .unwrap();
        std::fs::write(
            e.dir.join("broken.toml"),
            "[run
",
        )
        .unwrap();
        let page = String::from_utf8(get(&mut e.app, "backtest").body).unwrap();
        assert!(!page.contains("Cargo.toml"), "{page}");
        assert!(page.contains("使えない実行設定ファイル"), "{page}");
        assert!(page.contains("broken.toml"), "{page}");
        assert!(page.contains("value=\"run.hold.toml\""), "{page}");
        // 保有する銘柄・銘柄リストの銘柄・比較基準・元手を、欄ごとに分けて出す（#152）
        assert!(
            page.contains(">バイ・アンド・ホールド（ETH）</label>"),
            "{page}"
        );
        assert!(
            page.contains("<td>main<br><span class=\"note\">BTC・ETH</span></td>"),
            "{page}"
        );
        assert!(
            page.contains("<span class=\"note\">日足・bitbank</span>"),
            "{page}"
        );
        assert!(
            page.contains(
                "<summary title=\"BTC をバイ・アンド・ホールド、ETH をバイ・アンド・ホールド、現金のまま\">3 件</summary>"
            ),
            "{page}"
        );
        assert!(page.contains("<td>30,000 円</td>"), "{page}");
        assert!(page.contains("value=\"run.mom.toml\""), "{page}");

        // 2 つ選ぶと、複数パターンの比較として動かす
        let parent = start(&mut e.app, &["run.hold.toml", "run.mom.toml"]);
        assert_eq!(status(&e.app, parent), "finished");
        let conn = e.app.db.conn();
        let children = report::children_of(conn, parent).unwrap();
        assert_eq!(children.len(), 2);
        let page = String::from_utf8(get(&mut e.app, &format!("run?id={parent}")).body).unwrap();
        let compare = report::compare_table(e.app.db.conn(), &children, None).unwrap();
        let risk = report::risk::risk_table(
            e.app.db.conn(),
            &children,
            &report::risk::RiskOptions::default(),
        )
        .unwrap();
        assert!(page.contains(&report_html(&compare)), "{page}");
        assert!(page.contains(&report_html(&risk)), "{page}");
        assert!(page.contains("<svg"), "{page}");
        // 複数パターンの比較には、1 つの実行の数字のカードを出さない（#138）
        assert!(!page.contains("class=\"kpis\""), "{page}");
        // 初めての条件なので、同じ条件の実行の知らせは出さない
        assert!(!page.contains("同じ条件で動かした実行"), "{page}");
        // 実行結果の一覧（左の列・ホーム・バックテストのページから行ける）
        let runs = String::from_utf8(get(&mut e.app, "runs").body).unwrap();
        assert!(runs.contains(&format!("run?id={parent}")), "{runs}");
        assert!(!runs.contains("古い実行"), "{runs}");
        // 件数の内訳（親 1 件と候補 2 件、#101）
        let (total, top) = (
            count_runs(e.app.db.conn(), "1=1"),
            count_runs(e.app.db.conn(), "parent_run_id IS NULL"),
        );
        assert_eq!(total - top, 2);
        assert!(
            runs.contains(&format!(
                "全 {total} 件です（この一覧に {top} 件、複数パターンの比較などの中に 2 件）"
            )),
            "{runs}"
        );
        let empty = String::from_utf8(get(&mut e.app, "runs?page=2").body).unwrap();
        assert!(empty.contains("このページに実行はありません"), "{empty}");
        assert!(empty.contains("新しい実行"), "{empty}");
        assert_eq!(get(&mut e.app, "runs?page=x").status, 200);
        let home = String::from_utf8(get(&mut e.app, "").body).unwrap();
        assert!(home.contains("最近の実行結果"), "{home}");
        assert!(home.contains(&format!("run?id={parent}")), "{home}");
        assert!(
            home.contains("/runs\" title=\"記録したバックテストの実行の一覧\">実行結果</a>"),
            "{home}"
        );
        assert!(home.contains("すべての実行結果"), "{home}");
        assert!(page.contains("vs_benchmark?run_id="), "{page}");
        assert!(
            page.contains("#g.mark=line&amp;g.x_column=jst_time"),
            "{page}"
        );
        // ETH を保有し続ける実行と、比較基準 ETH のバイ・アンド・ホールドの線は重なる（凡例でそう示す）
        assert!(page.contains("ETH をバイ・アンド・ホールド <b>"), "{page}");
        assert!(page.contains("（実行 2 と同じ線）"), "{page}");
        assert!(
            page.contains("実行 2：ETH のバイ・アンド・ホールド"),
            "{page}"
        );
        assert!(!page.contains("http-equiv=\"refresh\""), "{page}");
        // 終えた実行のロックのファイルは残さない
        for id in children.iter().chain([&parent]) {
            assert!(!daemon::run_lock_path(&e.app.db_path, *id).exists());
        }

        // コマンドと同じ処理で同じ実行設定を動かすと、同じ値になる
        let catalog = Catalog::load(e.app.db.conn()).unwrap();
        let mut candidates: Vec<Candidate> = ["run.hold.toml", "run.mom.toml"]
            .iter()
            .map(|n| {
                let (cfg, strategy) =
                    load_run_config(&std::fs::read_to_string(e.dir.join(n)).unwrap()).unwrap();
                Candidate {
                    label: (*n).into(),
                    strategy,
                    cfg,
                }
            })
            .collect();
        let cmd = run_backtest_set(&e.app.db, &catalog, &mut candidates).unwrap();
        let cmd_children = report::children_of(e.app.db.conn(), cmd.parent_run_id).unwrap();
        let ui = report::compare_rows(e.app.db.conn(), &children, None).unwrap();
        let by_cmd = report::compare_rows(e.app.db.conn(), &cmd_children, None).unwrap();
        assert_eq!(ui.len(), by_cmd.len());
        for (a, b) in ui.iter().zip(&by_cmd) {
            let (a, b) = (&a.metrics, &b.metrics);
            assert_eq!(a.strategy, b.strategy);
            assert_eq!(a.final_total_jpy, b.final_total_jpy);
            assert_eq!(a.total_return, b.total_return);
            assert_eq!(a.max_drawdown, b.max_drawdown);
            assert_eq!(a.fills, b.fills);
            assert_eq!(a.fee_jpy, b.fee_jpy);
        }
        // risk の表も、実行 ID の列を除けば同じ
        let strip = |ids: &[i64]| -> Vec<String> {
            report::risk::risk_table(e.app.db.conn(), ids, &report::risk::RiskOptions::default())
                .unwrap()
                .lines()
                .map(|l| l.split_once(" | ").map_or(l, |(_, r)| r).to_string())
                .collect()
        };
        assert_eq!(strip(&children), strip(&cmd_children));

        // 1 つだけ選ぶと、単独の実行
        let single = start(&mut e.app, &["run.mom.toml"]);
        assert_eq!(status(&e.app, single), "finished");
        let page = String::from_utf8(get(&mut e.app, &format!("run?id={single}")).body).unwrap();
        let compare = report::compare_table(e.app.db.conn(), &[single], None).unwrap();
        assert!(page.contains(&report_html(&compare)), "{page}");
        // 主な数字を、表と同じ値でカードに出す（#138）
        let m = report::compare_rows(e.app.db.conn(), &[single], None).unwrap()[0]
            .metrics
            .clone();
        let card = super::super::theme::yen(m.final_total_jpy.unwrap(), false);
        assert!(page.contains("class=\"kpis\""), "{page}");
        assert!(page.contains(&format!(">{}<", esc(&card))), "{page}");
        assert!(page.contains("約定の回数"), "{page}");
        // 同じ条件で動かした実行（画面とコマンドで動かした候補）を知らせる
        let mom = |ids: &[i64]| -> i64 {
            *ids.iter()
                .find(|i| {
                    run_row(e.app.db.conn(), **i).unwrap().unwrap().strategy == "momentum_rotation"
                })
                .unwrap()
        };
        let (ui_mom, cmd_mom) = (mom(&children), mom(&cmd_children));
        assert!(
            page.contains("同じ条件で動かした実行がすでにあります"),
            "{page}"
        );
        assert!(
            page.contains(&format!("実行 {single} と同じ条件: 実行 <a href=\"{}\">{ui_mom}</a>、<a href=\"{}\">{cmd_mom}</a>",
                e.app.link(&format!("run?id={ui_mom}")), e.app.link(&format!("run?id={cmd_mom}")))),
            "{page}"
        );
        assert_eq!(
            same_condition_runs(e.app.db.conn(), single).unwrap(),
            vec![ui_mom, cmd_mom]
        );
        // 親は比べない（候補ごとに比べる）
        assert!(
            same_condition_runs(e.app.db.conn(), parent)
                .unwrap()
                .is_empty()
        );
        // 一覧では、複数パターンの比較の行に、候補ごとに同じ条件の実行（自分の組の候補を除く）を示す
        let hold = |ids: &[i64]| -> i64 { *ids.iter().find(|i| **i != mom(ids)).unwrap() };
        let (ui_hold, cmd_hold) = (hold(&children), hold(&cmd_children));
        let mut expect = vec![(ui_hold, vec![cmd_hold]), (ui_mom, vec![cmd_mom, single])];
        expect.sort_unstable();
        assert_eq!(
            e.app
                .same_runs_of_row(e.app.db.conn(), parent, "set:candidates")
                .unwrap(),
            expect
        );
        let runs = String::from_utf8(get(&mut e.app, "runs").body).unwrap();
        // 番号を並べる列はやめ、同じ条件の実行の数の印だけを出す（押すと結果ページの欄に飛ぶ）
        let mark = |id: i64, n: usize| {
            format!(
                "href=\"{}#same\" title=\"同じ条件で動かした実行がほかに {n} 件あります。結果も同じになります\">同じ条件あり {n} 件</a>",
                e.app.link(&format!("run?id={id}"))
            )
        };
        assert!(!runs.contains("<th>同じ条件の実行</th>"), "{runs}");
        // 複数パターンの比較の行は、候補ごとのほかの実行をまとめて数える（cmd の 2 候補と single）
        assert!(runs.contains(&mark(parent, 3)), "{runs}");
        // 単独の実行の行は、ほかの 2 つの実行
        assert!(runs.contains(&mark(single, 2)), "{runs}");
        // 結果ページには、飛び先の欄がある
        let page = String::from_utf8(get(&mut e.app, &format!("run?id={parent}")).body).unwrap();
        assert!(page.contains("<div id=\"same\""), "{page}");
        // 候補の数を戦略名に付け、親に自動で入るメモは出さない
        assert!(
            runs.contains("<td>複数パターンの比較（候補 2）</td>"),
            "{runs}"
        );
        assert!(runs.contains("<td>候補ごと</td>"), "{runs}");
        assert!(!runs.contains(crate::engine::set::PARENT_NOTE), "{runs}");
        let page = String::from_utf8(get(&mut e.app, "backtest").body).unwrap();
        assert!(page.contains(&format!("run?id={single}")), "{page}");
        assert!(page.contains(&format!("run?id={parent}")), "{page}");

        // 選んでいない・ほかの場所のファイルは断る
        for files in [vec![], vec!["../run.mom.toml"], vec!["none.toml"]] {
            let fields: Vec<(&str, &str)> = files.iter().map(|f| ("file", *f)).collect();
            let (s, body) = post(&mut e.app, "backtest/run", &fields);
            assert_eq!(s, 400, "{files:?}: {body}");
        }
        // ない実行・数でない ID
        let r = get(&mut e.app, "run?id=999");
        assert!(String::from_utf8(r.body).unwrap().contains("ありません"));
        assert_eq!(get(&mut e.app, "run?id=x").status, 400);
    }

    #[test]
    fn a_running_backtest_holds_its_lock() {
        let mut e = env("bt-lock");
        prepare(&mut e);
        let text = std::fs::read_to_string(e.dir.join("run.hold.toml")).unwrap();
        let (cfg, mut strategy) = load_run_config(&text).unwrap();
        let catalog = Catalog::load(e.app.db.conn()).unwrap();
        let db_path = e.app.db_path.clone();
        let seen = std::cell::Cell::new(None);
        // 動いている間（エンジンが取ったロック）は、中断とみなさず、--include-running でも消さない
        let check = |id: i64, done: usize, _total: usize| {
            if done != 1 {
                return;
            }
            let other = Db::open_without_migration(&db_path).unwrap().unwrap();
            assert!(daemon::run_is_locked(&db_path, id).unwrap());
            other
                .conn()
                .execute(
                    "UPDATE runs SET started_at = started_at - 120000 WHERE run_id = ?1",
                    [id],
                )
                .unwrap();
            assert!(
                interrupted_backtests(other.conn(), &db_path, now())
                    .unwrap()
                    .is_empty()
            );
            let sel = Selection {
                runs: vec![id],
                ..Default::default()
            };
            let opts = DeleteOptions {
                include_paper: false,
                include_running: true,
            };
            let plan = delete_runs(other.conn(), Some(&db_path), &sel, opts, false).unwrap();
            assert!(plan.delete.is_empty());
            seen.set(Some(id));
        };
        run_backtest_with_progress(&e.app.db, &catalog, strategy.as_mut(), &cfg, Some(&check))
            .unwrap();
        let id = seen.get().expect("進み具合が届きません");
        assert!(!daemon::run_lock_path(&db_path, id).exists());
    }

    #[test]
    fn one_run_at_a_time_and_interrupted_runs() {
        let mut e = env("bt-int");
        prepare(&mut e);
        // 動かしている間は、次を始めない
        *lock_job(&e.app.job) = Some(Job::default());
        let (s, body) = post(&mut e.app, "backtest/run", &[("file", "run.hold.toml")]);
        assert_eq!(s, 400);
        assert!(body.contains("終わってから"), "{body}");
        // 同じデータベースへの画面の書き込みも断る
        let (s, body) = post(&mut e.app, "candles/fetch", &[("exchange", "bitbank")]);
        assert_eq!(s, 400);
        assert!(body.contains("バックテストを動かしています"), "{body}");
        // スレッドが終わったら（panic でも）次を始められる
        drop(MarkDone(Arc::clone(&e.app.job)));
        assert!(!e.app.backtest_running());
        *lock_job(&e.app.job) = None;

        let id = start(&mut e.app, &["run.hold.toml"]);
        let conn = e.app.db.conn();
        let db_path = e.app.db_path.clone();
        // 始めたばかり（1 分以内）の running は、中断とみなさない
        conn.execute("UPDATE runs SET status = 'running' WHERE run_id = ?1", [id])
            .unwrap();
        assert!(
            interrupted_backtests(conn, &db_path, now())
                .unwrap()
                .is_empty()
        );
        // 1 分より前に始め、ロックが取れる running は中断
        conn.execute(
            "UPDATE runs SET started_at = started_at - 120000 WHERE run_id = ?1",
            [id],
        )
        .unwrap();
        assert_eq!(
            interrupted_backtests(conn, &db_path, now()).unwrap(),
            vec![id]
        );
        let home = String::from_utf8(get(&mut e.app, "").body).unwrap();
        assert!(home.contains("中断した実行"), "{home}");
        assert!(home.contains("--include-running"), "{home}");
        let page = String::from_utf8(get(&mut e.app, &format!("run?id={id}")).body).unwrap();
        assert!(
            page.contains("中断（動かしていたプロセスが止まり"),
            "{page}"
        );
        assert!(!page.contains("http-equiv=\"refresh\""), "{page}");
        assert!(e.app.interrupted_notice().unwrap().is_some());

        // ロックを持つ（動いている）実行は、中断とみなさず、--include-running でも消さない
        let lock = daemon::lock_run(&db_path, id).unwrap();
        let conn = e.app.db.conn();
        assert!(
            interrupted_backtests(conn, &db_path, now())
                .unwrap()
                .is_empty()
        );
        let page = String::from_utf8(get(&mut e.app, &format!("run?id={id}")).body).unwrap();
        assert!(page.contains("http-equiv=\"refresh\""), "{page}");
        let sel = Selection {
            runs: vec![id],
            ..Default::default()
        };
        let opts = DeleteOptions {
            include_paper: false,
            include_running: true,
        };
        let conn = e.app.db.conn();
        let plan = delete_runs(conn, Some(&db_path), &sel, opts, true).unwrap();
        assert!(plan.delete.is_empty());
        assert!(plan.kept[0].reason.contains("別のプロセスで動いている実行"));
        drop(lock);
        // 中断した実行は消せて、ロックのファイルも残さない
        let plan = delete_runs(conn, Some(&db_path), &sel, opts, true).unwrap();
        assert!(plan.applied);
        assert!(!daemon::run_lock_path(&db_path, id).exists());
    }
}
