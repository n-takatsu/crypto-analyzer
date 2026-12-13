//! 操作画面: パラメータを探す（#83）。
//!
//! 評価分析（`evaluate`、ウォークフォワード、#20）を画面から動かす。期間をずらしながら「探索用の期間で
//! 全組み合わせを実行し、利用者が選んだ基準で係数を選ぶ → 直後の確認用の期間で成績を見る」を繰り返し、
//! 最後に直近の探索用の期間で選んだ係数を、現時点の推定として示す。
//!
//! - 試す値の初めは「入力の目安」（`setup::PARAM_GUIDES`）の下限・中央値・上限。
//! - 評価分析は実行として記録する（`wf:<戦略>` の親の実行）。バックテストと同じく別のスレッドで動かし、
//!   実行のページで進み具合と結果を見る。
//! - 推定した値は、根拠（期間・基準・組み合わせの数・選ばれた回数）と注意書きとともに示し、試算の画面で
//!   確かめられるようにする。推奨値としては示さない（本ツールは投資助言を行わない）。

use std::fmt::Write as _;

use rusqlite::{Connection, OptionalExtension};

use super::backtest::percent_encode;
use super::backtest::warnings_html;
use super::conditions::{EXCHANGES, checkboxes, now};
use super::trial::{
    EXEC_DEFAULTS, assets_with_candles, candle_range_note, config_text, picked_assets,
};
use super::words::{glossary_html, param_label, strategy_name, strategy_options};
use super::{App, Form, esc};
use crate::config::RunFile;
use crate::domain::Timestamp;
use crate::engine::{self, walk_forward};
use crate::report::walk_forward::walk_forward_report;
use crate::setup;
use crate::{Error, Result};

/// 探せる戦略（パラメータのある戦略）。
const SEARCH_STRATEGIES: [&str; 7] = [
    "momentum_rotation",
    "mean_reversion",
    "ma_cross",
    "breakout",
    "ts_momentum",
    "rsi_reversion",
    "bollinger_reversion",
];
/// 探索用・確認用の期間の初めの長さ（日）。
const DEFAULT_TRAIN_DAYS: i64 = 180;
const DEFAULT_TEST_DAYS: i64 = 60;
/// 1 回の評価分析で動かす実行の数の上限（長く動き続けないように）。
const MAX_RUNS: usize = 3000;
/// 評価の基準（評価分析の `criterion`）と画面の名前。
const CRITERIA: [(&str, &str); 2] = [
    (
        "return_per_drawdown",
        "損益率 ÷ 最大下落率が最大（下落の大きさあたりの増え方）",
    ),
    ("return", "損益率が最大（途中の下落は考えない）"),
];

/// 試す値の欄の名前（戦略ごとに分ける。判定期間のように、戦略で共通のキーがあるため）。
fn candidate_field(strategy: &str, key: &str) -> String {
    format!("c_{strategy}_{key}")
}

/// 整数で書くキー。
fn is_integer_key(key: &str) -> bool {
    matches!(
        key,
        "lookback"
            | "max_hold_bars"
            | "short_window"
            | "long_window"
            | "entry_window"
            | "exit_window"
    )
}

/// 試す値の欄の中身（カンマ・読点・空白区切り）を、値の並びにする（重なりは 1 つにする）。
fn split_values(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in text.split([',', '、', ' ', '　']) {
        let v = v.trim();
        if !v.is_empty() && !out.iter().any(|o| o == v) {
            out.push(v.to_string());
        }
    }
    out
}

/// 入力から `[grid]` と `[walk_forward]` の節を作る。
fn search_sections(form: &Form, strategy: &str) -> Result<String> {
    let mut grid = toml::Table::new();
    for g in setup::PARAM_GUIDES
        .iter()
        .filter(|g| g.strategy == strategy)
    {
        let field = candidate_field(strategy, g.key);
        let values = split_values(form.get(&field).unwrap_or(""));
        if values.is_empty() {
            return Err(Error::Invalid(format!(
                "「{}」の試す値を 1 つ以上入れてください",
                param_label(g.key)
            )));
        }
        let array = values
            .iter()
            .map(|v| {
                if is_integer_key(g.key) {
                    v.parse::<i64>().map(toml::Value::Integer).map_err(|_| {
                        Error::Invalid(format!(
                            "「{}」は整数で入れてください: {v}",
                            param_label(g.key)
                        ))
                    })
                } else {
                    Ok(toml::Value::String(v.clone()))
                }
            })
            .collect::<Result<Vec<_>>>()?;
        grid.insert(g.key.into(), toml::Value::Array(array));
    }
    let days = |key: &str, label: &str| -> Result<Option<i64>> {
        match form.get(key).map(str::trim).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(v) => v
                .parse::<i64>()
                .map(Some)
                .map_err(|_| Error::Invalid(format!("{label}は日数（整数）で入れてください: {v}"))),
        }
    };
    let mut wf = toml::Table::new();
    let s = |v: &str| toml::Value::String(v.into());
    wf.insert("from".into(), s(form.required("from", "期間の開始")?));
    wf.insert("to".into(), s(form.required("to", "期間の終わり")?));
    let train = days("train_days", "探索用の期間")?.unwrap_or(DEFAULT_TRAIN_DAYS);
    let test = days("test_days", "確認用の期間")?.unwrap_or(DEFAULT_TEST_DAYS);
    wf.insert("train_days".into(), toml::Value::Integer(train));
    wf.insert("test_days".into(), toml::Value::Integer(test));
    if let Some(step) = days("step_days", "ずらす幅")? {
        wf.insert("step_days".into(), toml::Value::Integer(step));
    }
    let criterion = form.get("criterion").unwrap_or(CRITERIA[0].0);
    if !CRITERIA.iter().any(|(c, _)| *c == criterion) {
        return Err(Error::Invalid(format!(
            "評価の基準 {criterion} は選べません"
        )));
    }
    wf.insert("criterion".into(), s(criterion));
    if let Some(dd) = form
        .get("max_drawdown")
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        wf.insert("max_drawdown".into(), s(dd));
    }
    let section = |name: &str, t: &toml::Table| -> Result<String> {
        Ok(format!(
            "[{name}]\n{}",
            toml::to_string(t).map_err(|e| Error::Invalid(format!("実行設定を作れません: {e}")))?
        ))
    };
    Ok(format!(
        "\n{}\n{}",
        section("grid", &grid)?,
        section("walk_forward", &wf)?
    ))
}

/// 評価分析の実行設定（TOML）。`[strategy]` には目安の中央値を入れる（`[grid]` の値で上書きされる）。
fn search_text(form: &Form, watchlist: &str, assets: &[String]) -> Result<String> {
    let strategy = form.required("strategy", "戦略")?;
    if !SEARCH_STRATEGIES.contains(&strategy) {
        return Err(Error::Invalid(format!(
            "パラメータを探せる戦略は {} です",
            SEARCH_STRATEGIES.map(strategy_name).join("・")
        )));
    }
    let mut pairs: Vec<(String, String)> = form
        .pairs()
        .filter(|(k, _)| !setup::PARAM_GUIDES.iter().any(|g| g.key == *k))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    for (k, v) in setup::param_mids(strategy) {
        pairs.push((k.to_string(), v.to_string()));
    }
    let base = config_text(&Form(pairs), watchlist, assets)?;
    let base = base.replacen(
        "# crypto-analyzer の操作画面の試算から保存した実行設定",
        "# crypto-analyzer の操作画面の「パラメータを探す」で動かした評価分析の実行設定",
        1,
    );
    Ok(format!("{base}{}", search_sections(form, strategy)?))
}

impl App {
    /// 「パラメータを探す」へのリンク（試算の画面から、選んでいる条件のまま進む）。
    pub(super) fn search_link(
        &self,
        exchange: &str,
        assets: &[String],
        from: &str,
        to: &str,
        initial: &str,
        strategy: &str,
    ) -> String {
        let mut q = vec![
            format!("exchange={}", percent_encode(exchange)),
            format!("from={}", percent_encode(from)),
            format!("to={}", percent_encode(to)),
            format!("initial_jpy={}", percent_encode(initial)),
        ];
        q.extend(
            assets
                .iter()
                .map(|a| format!("assets={}", percent_encode(a))),
        );
        if SEARCH_STRATEGIES.contains(&strategy) {
            q.push(format!("strategy={}", percent_encode(strategy)));
        }
        self.link(&format!("search?{}", q.join("&")))
    }

    /// 「パラメータを探す」のページ。
    pub(super) fn search_page(&self, query: &Form) -> Result<String> {
        let conn = self.db.conn();
        let exchanges: Vec<&str> = EXCHANGES
            .iter()
            .copied()
            .filter(|e| assets_with_candles(conn, e).is_ok_and(|v| !v.is_empty()))
            .collect();
        let Some(first) = exchanges.first() else {
            return Ok(format!(
                "<p>日足のある銘柄がまだありません。<a href=\"{}\">初回セットアップ</a>か<a href=\"{}\">ローソク足</a>の画面で、日足を取得してください。</p>",
                self.link("setup"),
                self.link("candles")
            ));
        };
        let exchange = query
            .get("exchange")
            .filter(|e| exchanges.contains(e))
            .unwrap_or(first);
        let available = assets_with_candles(conn, exchange)?;
        let mut picked = picked_assets(query);
        if picked.is_empty() {
            let main = self.watchlist_assets("main").unwrap_or_default();
            picked = available
                .iter()
                .map(|(a, ..)| a.clone())
                .filter(|a| main.contains(a))
                .collect();
            if picked.is_empty() {
                picked = available.iter().map(|(a, ..)| a.clone()).collect();
            }
        }
        let today = now().jst_day_start();
        let from = query
            .get("from")
            .map(str::to_string)
            .unwrap_or_else(|| today.plus_ms(-365 * 86_400_000).to_jst_date());
        let to = query
            .get("to")
            .map(str::to_string)
            .unwrap_or_else(|| today.to_jst_date());
        let initial = query
            .get("initial_jpy")
            .unwrap_or(setup::DEFAULT_INITIAL_JPY);
        let strategy = query
            .get("strategy")
            .filter(|s| SEARCH_STRATEGIES.contains(s))
            .unwrap_or(SEARCH_STRATEGIES[0]);

        let items: Vec<(String, String, String)> = available
            .iter()
            .map(|(a, f, t, n)| (a.clone(), a.clone(), format!("日足 {n} 本（{f}〜{t}）")))
            .collect();
        let picked_refs: Vec<&str> = picked.iter().map(String::as_str).collect();
        let ex_opts: String = exchanges
            .iter()
            .map(|e| {
                let sel = if e == &exchange { " selected" } else { "" };
                format!("<option value=\"{0}\"{sel}>{0}</option>", esc(e))
            })
            .collect();
        let mut candidates = String::new();
        for s in SEARCH_STRATEGIES {
            let _ = write!(
                candidates,
                "<fieldset><legend>{}（戦略で選んだときに使います）</legend>",
                esc(&strategy_name(s))
            );
            for g in setup::PARAM_GUIDES.iter().filter(|g| g.strategy == s) {
                let field = candidate_field(s, g.key);
                let value = query
                    .get(&field)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{}, {}, {}", g.low, g.mid, g.high));
                let _ = write!(
                    candidates,
                    "<div class=\"param\"><label>{} <input name=\"{field}\" value=\"{}\" size=\"18\"></label>\
                     <span class=\"note guide\">目安 {}〜{}（{}）</span></div>",
                    esc(param_label(g.key)),
                    esc(&value),
                    esc(g.low),
                    esc(g.high),
                    esc(g.meaning)
                );
            }
            if s == "momentum_rotation" {
                candidates.push_str(
                    "<div class=\"param\"><label><input type=\"checkbox\" name=\"cost_aware\" value=\"on\" checked> 売買コストを閾値に上乗せする（すべての組み合わせで同じ）</label></div>",
                );
            }
            candidates.push_str("</fieldset>");
        }
        let criteria: String = CRITERIA
            .iter()
            .map(|(c, label)| format!("<option value=\"{c}\">{}</option>", esc(label)))
            .collect();
        let exec: String = EXEC_DEFAULTS
            .iter()
            .map(|(k, v)| {
                format!(
                    "<label>{} <input name=\"{k}\" value=\"{v}\" size=\"7\"></label> ",
                    esc(param_label(k))
                )
            })
            .collect();
        let range_note = candle_range_note(&available, &picked, &from, &to, &self.link("candles"));
        let inner = format!(
            "<p><label>取引所 <select name=\"exchange\">{ex_opts}</select></label></p>\
             <p>銘柄（日足があるもの）: {assets}<br><span class=\"note\">選んだ銘柄と同じ銘柄リストがあればそれを使い、なければ「試算-BTC-ETH」のような名前で作ります。</span></p>\
             <p><label>期間の開始 <input name=\"from\" value=\"{from}\" size=\"11\"></label> \
             <label>終わり <input name=\"to\" value=\"{to}\" size=\"11\"></label> \
             <label>元手（円） <input name=\"initial_jpy\" value=\"{initial}\" size=\"9\"></label></p>{range_note}\
             <p><label>戦略 <select name=\"strategy\">{st}</select></label></p>\
             <p class=\"note\">試す値はカンマで区切って入れます。初めの値は「入力の目安」の下限・中央値・上限です。値を増やすほど組み合わせが増え、時間がかかり、偶然よく見える値も選ばれやすくなります。</p>\
             {candidates}\
             <fieldset><legend>期間の分け方</legend>\
             <p><label>探索用の期間（日） <input name=\"train_days\" value=\"{train}\" size=\"5\"></label> \
             <label>確認用の期間（日） <input name=\"test_days\" value=\"{test}\" size=\"5\"></label> \
             <label>ずらす幅（日。空なら確認用の期間と同じ） <input name=\"step_days\" value=\"\" size=\"5\"></label></p>\
             <p class=\"note\">期間の初めから、探索用の期間で値を選び、直後の確認用の期間で成績を見ます。これをずらす幅ずつずらして繰り返し、最後に、期間の終わりまでの直近の探索用の期間で選んだ値を推定として示します。期間が 1 年なら、初めの値（180 日・60 日）で確認用の期間は 3 つです。</p></fieldset>\
             <fieldset><legend>良い成績の基準</legend>\
             <p><label>評価の基準 <select name=\"criterion\">{criteria}</select></label></p>\
             <p><label>最大下落率の上限（任意。比率） <input name=\"max_drawdown\" value=\"\" size=\"6\"></label> <span class=\"note\">0.30 = 30%。入れると、最大下落率がこれ以下の組み合わせからだけ選びます。</span></p></fieldset>\
             <details><summary>約定の見積もり</summary><p>{exec}</p></details>\
             <p class=\"note\">探し始めると、評価分析を実行として記録し、実行のページで進み具合と結果を見られます。実行の数は「組み合わせの数 ×（確認用の期間の数 × 2 + 1）」です（上限 {MAX_RUNS} 回）。</p>",
            assets = checkboxes("assets", &items, &picked_refs),
            from = esc(&from),
            to = esc(&to),
            initial = esc(initial),
            st = strategy_options(&SEARCH_STRATEGIES, Some(strategy)),
            train = DEFAULT_TRAIN_DAYS,
            test = DEFAULT_TEST_DAYS,
        );
        Ok(format!(
            "<p class=\"note\">過去のデータで、成績の良かったパラメータを探します（評価分析。コマンドの <code>evaluate</code> と同じ処理です）。見つかる値は、その期間・その条件で成績が良かった値の推定で、将来の成績を保証せず、推奨値でもありません（本ツールは投資助言を行いません）。</p>{}{}",
            self.form("search/start", &inner, "探し始める"),
            glossary_html()
        ))
    }

    /// 評価分析を始める。
    pub(super) fn post_search_start(&mut self, form: &Form) -> Result<String> {
        let assets = picked_assets(form);
        if assets.is_empty() {
            return Err(Error::Invalid("銘柄を 1 つ以上選んでください".into()));
        }
        // 銘柄リストを作る前に、入力と組み合わせ・期間を確かめる
        let check = RunFile::parse(&search_text(form, "試算", &assets)?)?;
        let spec = check.walk_forward_spec(|| {
            Err(Error::Invalid("期間の開始と終わりを入れてください".into()))
        })?;
        spec.validate()?;
        let runs = walk_forward::planned_runs(&spec)?;
        if runs > MAX_RUNS {
            return Err(Error::Invalid(format!(
                "実行の数が {runs} 回になり、上限（{MAX_RUNS} 回）を超えます。試す値か期間の数を減らしてください"
            )));
        }
        let windows = spec.windows()?.len();
        let watchlist = self.watchlist_for(&assets)?;
        let text = search_text(form, &watchlist, &assets)?;
        let file = RunFile::parse(&text)?;
        let code_version = option_env!("CRYPTO_ANALYZER_GIT_HASH").map(str::to_string);
        let cfg = file.to_run_config(code_version.clone())?;
        engine::validate_config(&cfg)?;
        let catalog = crate::catalog::Catalog::load(self.db.conn())?;
        let first = spec.combos[0].build()?;
        let warnings = engine::fee_warnings(&catalog, &cfg, first.as_ref());
        let combos = spec.combos.len();
        let id = self.start_job(
            Some("実行"),
            Box::new(move |db, catalog, progress| {
                let file = RunFile::parse(&text)?;
                let cfg = file.to_run_config(code_version)?;
                let spec = file.walk_forward_spec(|| {
                    Err(Error::Invalid("期間の開始と終わりを入れてください".into()))
                })?;
                walk_forward::run_walk_forward_with_progress(
                    db,
                    catalog,
                    &cfg,
                    &spec,
                    Some(progress),
                )
                .map(|_| ())
            }),
        )?;
        let mut b = format!(
            "<p>銘柄リスト {} の条件で、評価分析（実行 {id}）を始めました。組み合わせ {combos} 件を、窓 {windows} 件（推定に使う直近の期間を含む）で動かします（実行 {runs} 回）。</p>\
             <p><a href=\"{}\">実行 {id} のページ</a>で進み具合と結果を見られます。</p>\
             <p class=\"note\">このページを読み直しても、もう一度は始めません。</p>",
            esc(&watchlist),
            self.link(&format!("run?id={id}"))
        );
        b.push_str(&candle_range_note(
            &assets_with_candles(self.db.conn(), cfg.exchange.as_str())?,
            &assets,
            form.get("from").unwrap_or(""),
            form.get("to").unwrap_or(""),
            &self.link("candles"),
        ));
        b.push_str(&warnings_html(&warnings));
        Ok(b)
    }

    /// 評価分析の結果のページに添える、推定した値のまとめと、試算で確かめるリンク。
    pub(super) fn walk_forward_summary_html(&self, conn: &Connection, id: i64) -> Result<String> {
        let r = walk_forward_report(conn, id)?;
        let mut b = String::from("<h2>推定した値</h2>");
        let Some(sel) = r.proposal.selected else {
            b.push_str("<p>直近の探索用の期間で、評価の基準に合う組み合わせがありませんでした（最大下落率の上限を付けたときは、上限を緩めると選べることがあります）。</p>");
            return Ok(b);
        };
        let Some(params) = r.params.get(sel).and_then(|p| p.as_object()) else {
            return Ok(String::new());
        };
        b.push_str("<ul>");
        // 入力の欄と同じ順に並べる
        const ORDER: [&str; 13] = [
            "lookback",
            "switch_threshold",
            "min_return",
            "cost_aware",
            "entry_drop",
            "max_hold_bars",
            "short_window",
            "long_window",
            "entry_window",
            "exit_window",
            "entry_level",
            "exit_level",
            "band_width",
        ];
        for (k, v) in ORDER
            .iter()
            .filter_map(|k| params.get_key_value(*k))
            .chain(params.iter().filter(|(k, _)| !ORDER.contains(&k.as_str())))
        {
            let label = param_label(k);
            if label.is_empty() {
                continue;
            }
            let shown = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Bool(true) => "する".into(),
                serde_json::Value::Bool(false) => "しない".into(),
                other => other.to_string(),
            };
            let _ = write!(b, "<li>{}: {}</li>", esc(label), esc(&shown));
        }
        b.push_str("</ul>");
        let day = |t: Timestamp| t.to_jst_date();
        let _ = write!(
            b,
            "<p>根拠: 直近の探索用の期間（{}〜{}）で、基準「{}」{}に合う組み合わせです。試した組み合わせは {} 件で、確認用の期間のある窓 {} 件のうち {} 件でこの値が選ばれました。</p>",
            esc(&day(r.proposal.train.from)),
            esc(&day(r.proposal.train.to)),
            esc(r.criterion.label()),
            r.max_drawdown
                .map(|d| format!("（最大下落率 {d} 以下）"))
                .unwrap_or_default(),
            r.params.len(),
            r.windows.len(),
            r.proposal_support()
        );
        if !r.is_complete() {
            b.push_str("<p class=\"stopped\">評価分析が最後まで終わっていません。この値は途中までの記録からの参考値です。</p>");
        }
        if let Some(link) = self.trial_link_for(conn, id, &r.strategy, params, &r.range)? {
            let _ = write!(
                b,
                "<p><a href=\"{link}\">この値で試算する</a>（同じ取引所・銘柄・期間・元手で、試算の画面に値を入れて開きます。期間を変えて確かめることもできます）</p>"
            );
        }
        b.push_str("<p class=\"note\">推定は過去のデータから計算した値で、将来の成績を保証せず、推奨値でもありません。探索用の期間でだけ成績が良く、確認用の期間で落ちる値は、その期間に偶然合っただけのことがあります（下の表の「探索用」と「確認用」を比べてください）。本ツールは投資助言を行いません。動いているデモの設定は自動では変えません。</p>");
        Ok(b)
    }

    /// 評価分析の推定した値を入れて、試算の画面を開くリンク。
    fn trial_link_for(
        &self,
        conn: &Connection,
        id: i64,
        strategy: &str,
        params: &serde_json::Map<String, serde_json::Value>,
        range: &crate::domain::TimeRange,
    ) -> Result<Option<String>> {
        let row: Option<(String, Option<String>, String, String)> = conn
            .query_row(
                "SELECT r.exchange, w.name, r.initial_jpy, r.exec_model_json
                 FROM runs r LEFT JOIN watchlists w USING (watchlist_id) WHERE r.run_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((exchange, Some(watchlist), initial, exec)) = row else {
            return Ok(None);
        };
        let Some(assets) = self.watchlist_assets(&watchlist) else {
            return Ok(None);
        };
        let mut q = vec![
            format!("exchange={}", percent_encode(&exchange)),
            format!("from={}", percent_encode(&range.from.to_jst_date())),
            format!("to={}", percent_encode(&range.to.to_jst_date())),
            format!("initial_jpy={}", percent_encode(&initial)),
            format!("strategy={}", percent_encode(strategy)),
        ];
        q.extend(
            assets
                .iter()
                .map(|a| format!("assets={}", percent_encode(a))),
        );
        for (k, v) in params {
            if param_label(k).is_empty() {
                continue;
            }
            match v {
                serde_json::Value::String(s) => q.push(format!("{k}={}", percent_encode(s))),
                serde_json::Value::Bool(true) => q.push(format!("{k}=on")),
                serde_json::Value::Bool(false) => {}
                other => q.push(format!("{k}={}", percent_encode(&other.to_string()))),
            }
        }
        if let Ok(serde_json::Value::Object(em)) = serde_json::from_str::<serde_json::Value>(&exec)
        {
            // スプレッドとスリッページは "default" の下に、上場廃止時のスリッページは上の階層にある
            let default = em.get("default").and_then(|d| d.as_object());
            for (k, _) in EXEC_DEFAULTS {
                let found = em.get(k).or_else(|| default.and_then(|d| d.get(k)));
                if let Some(serde_json::Value::String(v)) = found {
                    q.push(format!("{k}={}", percent_encode(v)));
                }
            }
        }
        Ok(Some(self.link(&format!("try?{}", q.join("&")))))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::domain::time::DAY_MS;
    use crate::ui::conditions::tests::{env, get, post};

    fn wait(app: &App) {
        let start = Instant::now();
        while app.backtest_running() {
            assert!(start.elapsed() < Duration::from_secs(120), "終わりません");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn count_runs(app: &App) -> i64 {
        app.db
            .conn()
            .query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn search_runs_walk_forward_and_links_the_estimate_to_a_trial() {
        let mut e = env("search");
        let since = now().plus_ms(-30 * DAY_MS).to_jst_date();
        let (s, body) = post(
            &mut e.app,
            "setup",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("watchlist", "main"),
                ("since", since.as_str()),
                ("initial_jpy", "30000"),
                ("out", "run.s.toml"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        wait(&e.app);
        let to = now().to_jst_date();
        // 試算の画面から、選んでいる条件のまま進める
        let trial = String::from_utf8(get(&mut e.app, "try").body).unwrap();
        assert!(trial.contains("この条件でパラメータを探す"), "{trial}");
        // 初めの試す値は、目安の下限・中央値・上限
        let page = String::from_utf8(
            get(
                &mut e.app,
                &format!("search?exchange=bitbank&assets=ETH&from={since}&to={to}&initial_jpy=30000&strategy=mean_reversion"),
            )
            .body,
        )
        .unwrap();
        assert!(page.contains("value=\"7, 14, 21\""), "{page}");
        assert!(!page.contains("の分しかないため"), "{page}");
        let wide = String::from_utf8(
            get(
                &mut e.app,
                &format!(
                    "search?exchange=bitbank&assets=ETH&from=2020-01-01&to={to}&initial_jpy=30000"
                ),
            )
            .body,
        )
        .unwrap();
        assert!(wide.contains("の分しかないため"), "{wide}");
        assert!(
            page.contains("name=\"c_mean_reversion_entry_drop\" value=\"0.05, 0.10, 0.15\""),
            "{page}"
        );
        assert!(page.contains("value=\"mean_reversion\" selected"), "{page}");
        assert!(page.contains("推奨値でもありません"), "{page}");

        let base: Vec<(String, String)> = [
            ("exchange", "bitbank"),
            ("assets", "ETH"),
            ("from", since.as_str()),
            ("to", to.as_str()),
            ("initial_jpy", "30000"),
            ("strategy", "momentum_rotation"),
            ("c_momentum_rotation_lookback", "3, 5"),
            ("c_momentum_rotation_switch_threshold", "0.05"),
            ("c_momentum_rotation_min_return", "0"),
            ("cost_aware", "on"),
            ("train_days", "10"),
            ("test_days", "5"),
            ("criterion", "return"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let send = |e: &mut crate::ui::conditions::tests::Env, change: &[(&str, &str)]| {
            let mut f = base.clone();
            for (k, v) in change {
                f.retain(|(fk, _)| fk != k);
                f.push((k.to_string(), v.to_string()));
            }
            let refs: Vec<(&str, &str)> = f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            post(&mut e.app, "search/start", &refs)
        };
        let before = count_runs(&e.app);
        // 試す値がない・多すぎる・期間が短すぎるときは、始めない
        let (s, body) = send(&mut e, &[("c_momentum_rotation_switch_threshold", " ")]);
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("試す値を 1 つ以上"), "{body}");
        let many: Vec<String> = (2..=80).map(|n| n.to_string()).collect();
        let (s, body) = send(
            &mut e,
            &[
                ("c_momentum_rotation_lookback", many.join(",").as_str()),
                (
                    "c_momentum_rotation_switch_threshold",
                    "0.01,0.02,0.03,0.04,0.05",
                ),
            ],
        );
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("上限"), "{body}");
        let (s, body) = send(&mut e, &[("train_days", "100")]);
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("確認用の期間を作れません"), "{body}");
        assert_eq!(count_runs(&e.app), before);

        // 評価分析を動かして記録する
        let (s, body) = send(&mut e, &[]);
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("評価分析（実行"), "{body}");
        wait(&e.app);
        let conn = e.app.db.conn();
        let (parent, status): (i64, String) = conn
            .query_row(
                "SELECT run_id, status FROM runs WHERE strategy = 'wf:momentum_rotation'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "finished");
        let page = String::from_utf8(get(&mut e.app, &format!("run?id={parent}")).body).unwrap();
        assert!(page.contains("推定した値"), "{page}");
        assert!(page.contains("根拠: 直近の探索用の期間"), "{page}");
        assert!(page.contains("評価分析の結果"), "{page}");
        // 推定した値で試算を開ける
        let start = page.find("/try?").expect("試算へのリンク");
        let end = start + page[start..].find('"').unwrap();
        let link = page[start + 1..end].replace("&amp;", "&");
        assert!(link.contains("strategy=momentum_rotation"), "{link}");
        assert!(link.contains("cost_aware=on"), "{link}");
        // 約定の見積もりも、評価分析と同じ値で開く
        for k in ["half_spread_rate", "slippage_rate", "delist_slippage_rate"] {
            assert!(link.contains(&format!("{k}=")), "{link}");
        }
        let trial = String::from_utf8(get(&mut e.app, &link).body).unwrap();
        assert!(trial.contains("試算の結果"), "{trial}");
        assert!(!trial.contains("計算できませんでした"), "{trial}");
    }

    #[test]
    fn classic_strategies_run_in_trials_and_searches() {
        let mut e = env("classic");
        let since = now().plus_ms(-30 * DAY_MS).to_jst_date();
        let (s, body) = post(
            &mut e.app,
            "setup",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("watchlist", "main"),
                ("since", since.as_str()),
                ("initial_jpy", "30000"),
                ("out", "run.c.toml"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        wait(&e.app);
        let to = now().to_jst_date();
        // 試算の画面で 5 つの型を選べ、欄と目安が出る
        let page = String::from_utf8(get(&mut e.app, "try").body).unwrap();
        for (value, label) in [
            ("ma_cross", "移動平均のクロス"),
            ("breakout", "高値の更新（ブレイクアウト）"),
            ("ts_momentum", "時系列モメンタム"),
            ("rsi_reversion", "RSI の逆張り"),
            ("bollinger_reversion", "ボリンジャーバンドの逆張り"),
        ] {
            assert!(
                page.contains(&format!("<option value=\"{value}\">{label}</option>")),
                "{value}"
            );
        }
        assert!(page.contains("name=\"short_window\" value=\"7\""), "{page}");
        assert!(page.contains("name=\"band_width\" value=\"2.0\""), "{page}");
        assert!(page.contains("<dt>RSI の逆張り</dt>"), "{page}");
        // 5 つの型で試算できる（記録しない）
        let before = count_runs(&e.app);
        for (strategy, params, label) in [
            (
                "ma_cross",
                "short_window=2&long_window=5",
                "移動平均のクロス",
            ),
            ("breakout", "entry_window=3&exit_window=2", "高値の更新"),
            ("ts_momentum", "lookback=3&min_return=0", "時系列モメンタム"),
            (
                "rsi_reversion",
                "lookback=3&entry_level=30&exit_level=60",
                "RSI の逆張り",
            ),
            (
                "bollinger_reversion",
                "lookback=5&band_width=1",
                "ボリンジャーバンドの逆張り",
            ),
        ] {
            let q = format!(
                "try?exchange=bitbank&assets=BTC&assets=ETH&from={since}&to={to}&initial_jpy=30000&strategy={strategy}&{params}"
            );
            let page = String::from_utf8(get(&mut e.app, &q).body).unwrap();
            assert!(page.contains("試算の結果"), "{strategy}: {page}");
            assert!(
                page.contains(&format!("試算：{label}")),
                "{strategy}: {page}"
            );
        }
        assert_eq!(count_runs(&e.app), before);
        // 順の合わない値は、理由を示して断る
        let q = format!(
            "try?exchange=bitbank&assets=ETH&from={since}&to={to}&initial_jpy=30000&strategy=ma_cross&short_window=5&long_window=2"
        );
        let page = String::from_utf8(get(&mut e.app, &q).body).unwrap();
        assert!(page.contains("long_window より小さく"), "{page}");

        // パラメータを探す: 試す値の初めは目安で、評価分析を動かせる
        let page = String::from_utf8(
            get(
                &mut e.app,
                &format!("search?exchange=bitbank&assets=ETH&from={since}&to={to}&initial_jpy=30000&strategy=rsi_reversion"),
            )
            .body,
        )
        .unwrap();
        assert!(
            page.contains("name=\"c_rsi_reversion_entry_level\" value=\"20, 30, 40\""),
            "{page}"
        );
        let (s, body) = post(
            &mut e.app,
            "search/start",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("from", since.as_str()),
                ("to", to.as_str()),
                ("initial_jpy", "30000"),
                ("strategy", "ma_cross"),
                ("c_ma_cross_short_window", "2, 3, 5"),
                ("c_ma_cross_long_window", "5"),
                ("train_days", "10"),
                ("test_days", "5"),
                ("criterion", "return"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        wait(&e.app);
        let conn = e.app.db.conn();
        let (parent, status): (i64, String) = conn
            .query_row(
                "SELECT run_id, status FROM runs WHERE strategy = 'wf:ma_cross'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "finished");
        let page = String::from_utf8(get(&mut e.app, &format!("run?id={parent}")).body).unwrap();
        assert!(page.contains("推定した値"), "{page}");
        assert!(page.contains("長期の移動平均（足の本数）: 5"), "{page}");
    }
}
