//! 操作画面: 試算（#79）。
//!
//! ローソク足がある銘柄から、期間・銘柄・戦略・パラメータを選んで「グラフを更新」すると、その条件で
//! バックテストを計算して、結果（比較の表と推移のグラフ）を同じページの決まった場所に出す。
//!
//! - 試算はデータベースに記録しない。条件（取引所・銘柄・手数料など）と選んだ取引所の日足をメモリー上の
//!   データベースに写し、そこで計算して捨てる（同じ条件の実行を増やさない）。
//! - 残したい試算だけを「実行として保存」で、ふつうのバックテストとして記録する（銘柄の組み合わせに合う
//!   銘柄リストがなければ作る）。
//! - 「グラフを更新」は書き込まない要求なので GET で送る（合言葉はパスにあり、確認値は送らない）。
//!   スクリプトは使わない。

use std::fmt::Write as _;

use rusqlite::Connection;

use super::backtest::{
    STRATEGIES, chart_svg_with, load_run_config, report_html, strategy_params_html, strategy_table,
    warnings_html,
};
use super::conditions::{EXCHANGES, checkboxes, now};
use super::words::{benchmark_name, glossary_html, strategy_options};
use super::{App, Form, esc};
use crate::catalog::{Catalog, sync};
use crate::domain::Interval;
use crate::engine::{self, run_backtest};
use crate::report;
use crate::setup;
use crate::storage::Db;
use crate::{Error, Result};

/// 試算で使う銘柄リストの名前（メモリー上のデータベースだけで使う）。
const TRIAL_WATCHLIST: &str = "試算";
/// 保存するときに作る銘柄リストの名前の頭。
const SAVED_PREFIX: &str = "試算-";
/// 試算で使う足の間隔（初回セットアップで取得する日足）。
pub(super) const INTERVAL: Interval = Interval::Day1;
/// メモリー上のデータベースに写す条件のテーブル（参照の順）。
const COPIED: [&str; 12] = [
    "exchanges",
    "assets",
    "instruments",
    "instrument_events",
    "fee_schedules",
    "fee_checks",
    "fee_unverified_periods",
    "withdrawal_fees",
    "yield_programs",
    "market_events",
    "watchlists",
    "watchlist_members",
];
/// 試算の画面で、選んだ銘柄の均等なバイ・アンド・ホールドを示す名前（試算の中だけの銘柄リストの名前は出さない）。
const TRIAL_BASKET_NAME: &str = "選んだ銘柄を均等にバイ・アンド・ホールド";
/// 約定の見積もりの初めの値（初回セットアップと同じ動作確認用の例）。
pub(super) const EXEC_DEFAULTS: [(&str, &str); 3] = [
    ("half_spread_rate", "0.0005"),
    ("slippage_rate", "0.0005"),
    ("delist_slippage_rate", "0.02"),
];

/// 取引所ごとの、日足がある銘柄（銘柄, 最初の足の日, 最後の足の日, 本数）。
pub(super) fn assets_with_candles(
    conn: &Connection,
    exchange: &str,
) -> Result<Vec<(String, String, String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT i.base, MIN(c.open_time), MAX(c.open_time), COUNT(*)
         FROM candles c JOIN instruments i ON i.exchange = c.exchange AND i.pair = c.pair
         WHERE c.exchange = ?1 AND c.interval = ?2 AND i.quote = 'JPY'
         GROUP BY i.base ORDER BY i.base",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![exchange, INTERVAL.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|(a, f, t, n)| {
            (
                a,
                crate::domain::Timestamp(f).to_jst_date(),
                crate::domain::Timestamp(t).to_jst_date(),
                n,
            )
        })
        .collect())
}

/// 比較基準（BTC のバイ・アンド・ホールドは常に含まれるので書かない）: BTC 以外の銘柄の
/// バイ・アンド・ホールド、銘柄が 2 つ以上なら均等なバイ・アンド・ホールド、現金のまま。
fn trial_benchmarks(assets: &[String], watchlist: &str) -> Vec<String> {
    setup::default_benchmarks(assets, watchlist)
}

/// 試算の条件から実行設定（TOML）を作る。
pub(super) fn config_text(form: &Form, watchlist: &str, assets: &[String]) -> Result<String> {
    let s = |v: &str| toml::Value::String(v.into());
    let mut run = toml::Table::new();
    run.insert("exchange".into(), s(form.required("exchange", "取引所")?));
    run.insert("interval".into(), s(INTERVAL.as_str()));
    run.insert("from".into(), s(form.required("from", "期間の開始")?));
    run.insert("to".into(), s(form.required("to", "期間の終わり")?));
    run.insert("watchlist".into(), s(watchlist));
    run.insert(
        "initial_jpy".into(),
        s(form.required("initial_jpy", "元手")?),
    );
    run.insert(
        "benchmarks".into(),
        toml::Value::Array(
            trial_benchmarks(assets, watchlist)
                .iter()
                .map(|b| s(b))
                .collect(),
        ),
    );
    let strategy = strategy_table(form)?;
    let mut fees = toml::Table::new();
    fees.insert("mode".into(), s("historical"));
    let mut em = toml::Table::new();
    for (key, default) in EXEC_DEFAULTS {
        em.insert(key.into(), s(form.get(key).unwrap_or(default)));
    }
    let section = |name: &str, t: &toml::Table| -> Result<String> {
        Ok(format!(
            "[{name}]\n{}",
            toml::to_string(t).map_err(|e| Error::Invalid(format!("実行設定を作れません: {e}")))?
        ))
    };
    Ok(format!(
        "# crypto-analyzer の操作画面の試算から保存した実行設定（{}）。\n\
         # パラメータの値は利用者が入れたもので、本ツールが推奨する値ではありません（本ツールは投資助言を行いません）。\n\n{}\n{}\n{}\n{}",
        now().to_jst_date(),
        section("run", &run)?,
        section("strategy", &strategy)?,
        section("fees", &fees)?,
        section("exec_model", &em)?,
    ))
}

/// 画面で使う値: 送った値に、パラメータの目安の中央値（`setup::PARAM_GUIDES`）を当てたもの。
/// 初めて開いたときと、「目安の中央値にする」を選んだときは、選んだ戦略の中央値を入れる（ほかの戦略だけの
/// 欄は、その戦略の中央値）。送った値にない欄（評価分析の結果から開いたときのほかの戦略の欄など）も中央値に
/// する。初めて開いたときは、約定の見積もりも初めの値を入れる。
fn with_mids(query: &Form) -> Form {
    let submitted = query.get("strategy").is_some();
    let use_mid = !submitted || query.get("use_mid").is_some();
    let strategy = query.get("strategy").unwrap_or("momentum_rotation");
    let is_guide = |k: &str| setup::PARAM_GUIDES.iter().any(|g| g.key == k);
    let mut pairs: Vec<(String, String)> = query
        .pairs()
        .filter(|(k, _)| *k != "use_mid" && !(use_mid && is_guide(k)))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let put = |pairs: &mut Vec<(String, String)>, k: &str, v: &str| {
        if !pairs.iter().any(|(pk, _)| pk == k) {
            pairs.push((k.into(), v.into()));
        }
    };
    // 欄のない値（中央値にするときは、目安のある欄すべて）に中央値を入れる。選んだ戦略の中央値を先に入れる
    // （判定期間のように、戦略で共通の欄があるため）。送った欄の値は変えない（空にした欄も空のまま）
    let ordered = setup::PARAM_GUIDES
        .iter()
        .filter(|g| g.strategy == strategy)
        .chain(
            setup::PARAM_GUIDES
                .iter()
                .filter(|g| g.strategy != strategy),
        );
    for g in ordered {
        put(&mut pairs, g.key, g.mid);
    }
    if !submitted {
        put(&mut pairs, "cost_aware", "on");
        for (k, v) in EXEC_DEFAULTS {
            put(&mut pairs, k, v);
        }
    }
    Form(pairs)
}

/// 選んだ期間が、選んだ銘柄（と、いつも比べる BTC）の日足のある範囲より広いときの知らせ（範囲内なら空）。
/// 試算・評価分析は日足のある範囲だけで計算するので、期間を広げても結果が変わらないことを示す。
pub(super) fn candle_range_note(
    available: &[(String, String, String, i64)],
    assets: &[String],
    from: &str,
    to: &str,
    candles_link: &str,
) -> String {
    let mut range: Option<(&str, &str)> = None;
    for (_, f, t, _) in available
        .iter()
        .filter(|(a, ..)| a == "BTC" || assets.contains(a))
    {
        range = Some(match range {
            None => (f.as_str(), t.as_str()),
            Some((rf, rt)) => (rf.max(f.as_str()), rt.min(t.as_str())),
        });
    }
    let Some((first, last)) = range else {
        return String::new();
    };
    let ms = |d: &str| {
        crate::domain::Timestamp::parse(d.trim())
            .ok()
            .map(|t| t.ms())
    };
    let early = matches!((ms(from), ms(first)), (Some(a), Some(b)) if a < b);
    // 最後の足は前日までの確定した足なので、終わりの 2 日までの差は知らせない
    let late = matches!(
        (ms(to), ms(last)),
        (Some(a), Some(b)) if a > b + 2 * crate::domain::time::DAY_MS
    );
    if !early && !late {
        return String::new();
    }
    format!(
        "<p class=\"stopped\">選んだ銘柄の日足は {}〜{} の分しかないため、その範囲で計算します（期間 {}〜{} のうち、日足のない部分は計算に入りません）。足りない期間の日足は<a href=\"{candles_link}\">ローソク足</a>の画面で取得できます。</p>",
        esc(first),
        esc(last),
        esc(from),
        esc(to)
    )
}

/// 選んだ銘柄（大文字・重なりなし・名前順）。
pub(super) fn picked_assets(form: &Form) -> Vec<String> {
    let mut v: Vec<String> = form
        .all("assets")
        .into_iter()
        .map(|a| a.trim().to_uppercase())
        .filter(|a| !a.is_empty())
        .collect();
    v.sort();
    v.dedup();
    v
}

impl App {
    /// 条件と、取引所の日足を写したメモリー上のデータベース（試算で書き込んでも、元のデータベースは変わらない）。
    fn sandbox(&self, exchange: &str) -> Result<Db> {
        let mem = Db::open_in_memory()?;
        let conn = mem.conn();
        conn.execute(
            "ATTACH DATABASE ?1 AS src",
            [self.db_path.to_string_lossy().as_ref()],
        )?;
        let copy = |table: &str, filter: &str| -> Result<()> {
            // 移行の経緯で列の順が違うことがあるので、列の名前で写す
            let mut stmt = conn.prepare(&format!("PRAGMA main.table_info({table})"))?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<rusqlite::Result<_>>()?;
            let cols = cols
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            conn.execute(
                &format!(
                    "INSERT INTO main.{table} ({cols}) SELECT {cols} FROM src.{table} {filter}"
                ),
                [],
            )?;
            Ok(())
        };
        let result = (|| -> Result<()> {
            for t in COPIED {
                copy(t, "")?;
            }
            copy(
                "candles",
                &format!(
                    "WHERE exchange = '{}' AND interval = '{}'",
                    exchange.replace('\'', "''"),
                    INTERVAL.as_str()
                ),
            )
        })();
        conn.execute_batch("DETACH DATABASE src")?;
        result?;
        Ok(mem)
    }

    /// 試算のページ（入力は左、結果は右の決まった場所。結果だけを入れ替える）。
    pub(super) fn trial_page(&self, query: &Form) -> Result<String> {
        let conn = self.db.conn();
        // 日足がある取引所（なければ初回セットアップへ）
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
        let submitted = query.get("strategy").is_some();
        let effective = with_mids(query);
        let query = &effective;
        let exchange = query
            .get("exchange")
            .filter(|e| exchanges.contains(e))
            .unwrap_or(first);
        let available = assets_with_candles(conn, exchange)?;
        // 初めて開いたときは、銘柄リスト main のうち日足がある銘柄（なければすべて）
        let picked: Vec<String> = if submitted {
            picked_assets(query)
        } else {
            let main = self.watchlist_assets("main").unwrap_or_default();
            let v: Vec<String> = available
                .iter()
                .map(|(a, ..)| a.clone())
                .filter(|a| main.contains(a))
                .collect();
            if v.is_empty() {
                available.iter().map(|(a, ..)| a.clone()).collect()
            } else {
                v
            }
        };
        let pick = |key: &str| query.get(key).map(str::to_string);
        let val = |key: &str| esc(&pick(key).unwrap_or_default());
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
            .unwrap_or(setup::DEFAULT_INITIAL_JPY)
            .to_string();
        let strategy = query.get("strategy").unwrap_or("momentum_rotation");

        let items: Vec<(String, String, String)> = available
            .iter()
            .map(|(a, f, t, n)| (a.clone(), a.clone(), format!("日足 {n} 本（{f}〜{t}）")))
            .collect();
        let picked_refs: Vec<&str> = picked.iter().map(String::as_str).collect();
        let mut asset_opts = String::new();
        for (a, ..) in &available {
            let sel = if pick("asset").is_some_and(|p| p.eq_ignore_ascii_case(a)) {
                " selected"
            } else {
                ""
            };
            let _ = write!(
                asset_opts,
                "<option value=\"{0}\"{sel}>{0}</option>",
                esc(a)
            );
        }
        let ex_opts: String = exchanges
            .iter()
            .map(|e| {
                let sel = if e == &exchange { " selected" } else { "" };
                format!("<option value=\"{0}\"{sel}>{0}</option>", esc(e))
            })
            .collect();
        let form = format!(
            "<form method=\"get\" action=\"/{token}/try\">\
             <p><label>取引所 <select name=\"exchange\">{ex_opts}</select></label></p>\
             <p>銘柄（日足があるもの）: {assets}<br><span class=\"note\">名前にマウスを重ねると、日足の本数と期間が出ます。取引所を変えたときは、一度「グラフを更新」を押すと、その取引所の銘柄が出ます。</span></p>\
             <p><label>期間の開始 <input name=\"from\" value=\"{from}\" size=\"11\"></label> \
             <label>終わり <input name=\"to\" value=\"{to}\" size=\"11\"></label><br>\
             <label>元手（円） <input name=\"initial_jpy\" value=\"{initial}\" size=\"9\"></label></p>\
             <p><label>戦略 <select name=\"strategy\">{st}</select></label></p>\
             {params}\
             <details><summary>約定の見積もり</summary><p>\
             <label>スプレッド（片側） <input name=\"half_spread_rate\" value=\"{hs}\" size=\"7\"></label> \
             <label>スリッページ <input name=\"slippage_rate\" value=\"{sl}\" size=\"7\"></label> \
             <label>上場廃止時のスリッページ <input name=\"delist_slippage_rate\" value=\"{dl}\" size=\"7\"></label></p></details>\
             <p><label><input type=\"checkbox\" name=\"use_mid\" value=\"on\"> パラメータを、選んだ戦略の目安の中央値にする</label></p>\
             <p><button type=\"submit\">グラフを更新</button></p>\
             <p class=\"note\">初めの値は目安の範囲の中央値で、推奨値ではありません。「グラフを更新」では記録しません。</p></form>\
             <p><a href=\"{search}\">この条件でパラメータを探す</a><br><span class=\"note\">取引所・銘柄・期間・元手・戦略をそのまま使い、過去のデータで成績の良かった値を評価分析で探します（実行として記録します）。</span></p>",
            token = self.token,
            assets = checkboxes("assets", &items, &picked_refs),
            from = esc(&from),
            to = esc(&to),
            initial = esc(&initial),
            st = strategy_options(&STRATEGIES, Some(strategy)),
            params = strategy_params_html(&asset_opts, &val, pick("cost_aware").is_some()),
            hs = val("half_spread_rate"),
            sl = val("slippage_rate"),
            dl = val("delist_slippage_rate"),
            search = self.search_link(exchange, &picked, &from, &to, &initial, strategy),
        );

        let result = if submitted {
            match self.compute_trial(query, exchange, &picked) {
                Ok(r) => r,
                Err(e) => {
                    let msg = e.to_string();
                    let hint = if msg.contains("fee_schedules") {
                        format!(
                            "その時点の手数料の行がありません。<a href=\"{}\">手数料</a>の画面で、確かめた率を「手数料の行を足す」で入れるか、「行がない期間すべてに、直後の行の率を仮に当てる」を押してから、もう一度「グラフを更新」を押してください（期間の開始を手数料の行がある日より後にしても計算できます）。",
                            self.link("fees")
                        )
                    } else {
                        "左の値を直して、もう一度「グラフを更新」を押してください。".into()
                    };
                    format!(
                        "<p class=\"stopped\">計算できませんでした: {}</p><p class=\"note\">{hint}</p>",
                        esc(msg.strip_prefix("不正なデータ: ").unwrap_or(&msg))
                    )
                }
            }
        } else {
            "<p>左で条件を選んで「グラフを更新」を押すと、ここに結果が出ます。</p>".into()
        };
        Ok(format!(
            "<p class=\"note\">期間・銘柄・戦略・パラメータを変えて「グラフを更新」を押すと、右の結果だけが入れ替わります。試算はデータベースに記録しません。残したいときは「実行として保存」を押します。</p>\
             <div class=\"trial\"><div class=\"trial-form\">{form}</div><div class=\"trial-result\">{result}</div></div>{}",
            glossary_html()
        ))
    }

    /// 試算を計算し、結果の HTML（表・グラフ・保存のフォーム）を返す。
    fn compute_trial(&self, query: &Form, exchange: &str, assets: &[String]) -> Result<String> {
        if assets.is_empty() {
            return Err(Error::Invalid("銘柄を 1 つ以上選んでください".into()));
        }
        let mem = self.sandbox(exchange)?;
        sync::add_to_watchlist(mem.conn(), TRIAL_WATCHLIST, assets)?;
        let text = config_text(query, TRIAL_WATCHLIST, assets)?;
        let (cfg, mut strategy) = load_run_config(&text)?;
        engine::validate_config(&cfg)?;
        let catalog = Catalog::load(mem.conn())?;
        let warnings = engine::fee_warnings(&catalog, &cfg, strategy.as_ref());
        let res = run_backtest(&mem, &catalog, strategy.as_mut(), &cfg)?;
        let id = res.run_id;
        let mut b = String::from("<h2>試算の結果</h2>");
        b.push_str(&candle_range_note(
            &assets_with_candles(self.db.conn(), exchange)?,
            assets,
            query.get("from").unwrap_or(""),
            query.get("to").unwrap_or(""),
            &self.link("candles"),
        ));
        // 試算の中だけの銘柄リストの名前は出さず、「選んだ銘柄」と書く
        let basket = benchmark_name(&format!("equal_weight:{TRIAL_WATCHLIST}"));
        let plain = |html: String| html.replace(&basket, TRIAL_BASKET_NAME);
        let chart = chart_svg_with(mem.conn(), &[id], &|_| "試算".into())?;
        if chart.is_empty() {
            b.push_str("<p>描ける記録がありません。</p>");
        } else {
            b.push_str(&plain(chart));
        }
        b.push_str(&plain(report_html(&report::compare_table(
            mem.conn(),
            &[id],
            None,
        )?)));
        b.push_str("<p class=\"note\">表の「実行」の番号は、この試算の中だけの番号です（記録していません）。</p>");
        b.push_str(&warnings_html(&warnings));
        // 保存: 同じ値をそのまま送る
        let mut hidden = String::new();
        for (k, v) in query.pairs() {
            let _ = write!(
                hidden,
                "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
                esc(k),
                esc(v)
            );
        }
        b.push_str(&self.form("try/save", &hidden, "実行として保存"));
        let _ = write!(
            b,
            "<p class=\"note\">保存すると、この条件でふつうのバックテストとして記録します（実行結果の一覧に載ります）。比較基準: BTC のバイ・アンド・ホールド・{}。</p>\
             <p class=\"note\">同じ期間でパラメータを何度も変えて良い結果を探すと、その期間にだけ合った値になりやすくなります（過剰な当てはめ）。別の期間でも確かめてください。本ツールは投資助言を行いません。</p>",
            esc(&plain(
                trial_benchmarks(assets, TRIAL_WATCHLIST)
                    .iter()
                    .map(|b| benchmark_name(b))
                    .collect::<Vec<_>>()
                    .join("・")
            ))
        );
        Ok(b)
    }

    /// 試算を実行として保存する（銘柄の組み合わせに合う銘柄リストがなければ作る）。
    pub(super) fn post_trial_save(&mut self, form: &Form) -> Result<String> {
        let assets = picked_assets(form);
        if assets.is_empty() {
            return Err(Error::Invalid("銘柄を 1 つ以上選んでください".into()));
        }
        let watchlist = self.watchlist_for(&assets)?;
        let conn = self.db.conn();
        let text = config_text(form, &watchlist, &assets)?;
        let (cfg, strategy) = load_run_config(&text)?;
        engine::validate_config(&cfg)?;
        let catalog = Catalog::load(conn)?;
        let warnings = engine::fee_warnings(&catalog, &cfg, strategy.as_ref());
        let mut b = format!(
            "<p>銘柄リスト {} の条件で、試算を実行として保存します。</p>",
            esc(&watchlist)
        );
        b.push_str(&self.start_backtest(vec![("試算".into(), text)], &warnings)?);
        Ok(b)
    }

    /// 選んだ銘柄と同じ銘柄の銘柄リストの名前。なければ「試算-BTC-ETH」のような名前で作る。
    pub(super) fn watchlist_for(&self, assets: &[String]) -> Result<String> {
        let conn = self.db.conn();
        let names: Vec<String> = {
            let mut stmt = conn.prepare("SELECT name FROM watchlists ORDER BY name")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let found = names
            .iter()
            .find(|n| self.watchlist_assets(n).is_some_and(|m| m == assets))
            .cloned();
        let watchlist = match found {
            Some(n) => n,
            None => {
                let name = format!("{SAVED_PREFIX}{}", assets.join("-"));
                if names.contains(&name) {
                    return Err(Error::Invalid(format!(
                        "銘柄リスト {name} はあり、選んだ銘柄と違う銘柄が入っています。取引所・銘柄の画面で直してください"
                    )));
                }
                sync::add_to_watchlist(conn, &name, assets)?;
                name
            }
        };
        Ok(watchlist)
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
    fn setup_tries_three_strategies_and_trials_are_not_recorded() {
        let mut e = env("trial");
        // 日足がなければ、取得の画面へ案内する
        let page = String::from_utf8(get(&mut e.app, "try").body).unwrap();
        assert!(page.contains("日足のある銘柄がまだありません"), "{page}");

        // 初回セットアップの「まとめて試す」: 3 つの戦略の実行設定を作り、まとめて動かす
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
                ("out", "run.t.toml"),
                ("try_all", "on"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("推奨値ではありません"), "{body}");
        for f in [
            "run.t.toml",
            "run.t.momentum.toml",
            "run.t.mean_reversion.toml",
        ] {
            assert!(e.dir.join(f).exists(), "{f}");
        }
        wait(&e.app);
        let conn = e.app.db.conn();
        let parent: i64 = conn
            .query_row(
                "SELECT run_id FROM runs WHERE strategy = 'set:candidates'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let mut stmt = conn
            .prepare("SELECT strategy, status FROM runs WHERE parent_run_id = ?1 ORDER BY run_id")
            .unwrap();
        let children: Vec<(String, String)> = stmt
            .query_map([parent], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        drop(stmt);
        assert_eq!(
            children,
            [
                ("hold".to_string(), "finished".to_string()),
                ("momentum_rotation".into(), "finished".into()),
                ("mean_reversion".into(), "finished".into()),
            ]
        );
        // もう一度まとめて試すと、ほかの戦略のファイルがあるので断る（上書きしない）
        let (s, body) = post(
            &mut e.app,
            "setup",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("since", since.as_str()),
                ("out", "run.u.toml"),
                ("try_all", "on"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        wait(&e.app);
        std::fs::remove_file(e.dir.join("run.v.toml")).ok();
        std::fs::write(e.dir.join("run.v.momentum.toml"), "").unwrap();
        let (s, body) = post(
            &mut e.app,
            "setup",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("since", since.as_str()),
                ("out", "run.v.toml"),
                ("try_all", "on"),
            ],
        );
        assert_eq!(s, 400, "{body}");
        assert!(
            body.contains("run.v.momentum.toml は既にあります"),
            "{body}"
        );
        assert!(!e.dir.join("run.v.toml").exists());

        // 試算: 初めは例の値で、結果の場所に案内を出す
        let page = String::from_utf8(get(&mut e.app, "try").body).unwrap();
        assert!(page.contains("class=\"trial\""), "{page}");
        assert!(page.contains("ここに結果が出ます"), "{page}");
        assert!(page.contains("name=\"lookback\" value=\"14\""), "{page}");
        assert!(page.contains("モメンタム・ローテーション"), "{page}");
        assert!(page.contains("<dt>乗り換えの閾値</dt>"), "{page}");
        assert!(!page.contains("<script"), "{page}");
        // グラフを更新しても記録しない
        let before = count_runs(&e.app);
        let to = now().to_jst_date();
        let q = format!(
            "try?exchange=bitbank&assets=BTC&assets=ETH&from={since}&to={to}&initial_jpy=30000&strategy=momentum_rotation&lookback=3&switch_threshold=0.04&min_return=0"
        );
        let page = String::from_utf8(get(&mut e.app, &q).body).unwrap();
        assert!(page.contains("試算の結果"), "{page}");
        assert!(page.contains("<svg"), "{page}");
        // 期間が日足のある範囲に収まっていれば、知らせない
        assert!(!page.contains("の分しかないため"), "{page}");
        // 日足のない前の期間まで広げると、日足のある範囲で計算したことを知らせる
        let wide = String::from_utf8(
            get(
                &mut e.app,
                &q.replace(&format!("from={since}"), "from=2020-01-01"),
            )
            .body,
        )
        .unwrap();
        assert!(
            wide.contains(&format!("選んだ銘柄の日足は {since}〜")),
            "{wide}"
        );
        assert!(
            wide.contains("ローソク足</a>の画面で取得できます"),
            "{wide}"
        );
        assert!(page.contains("試算：モメンタム・ローテーション"), "{page}");
        assert!(page.contains("ETH をバイ・アンド・ホールド"), "{page}");
        // 試算の中だけの銘柄リストの名前は出さない
        assert!(
            page.contains("選んだ銘柄を均等にバイ・アンド・ホールド"),
            "{page}"
        );
        assert!(!page.contains("銘柄リスト 試算 "), "{page}");
        // 送った値が残る
        assert!(
            page.contains("name=\"switch_threshold\" value=\"0.04\""),
            "{page}"
        );
        assert!(page.contains("value=\"ETH\" checked"), "{page}");
        assert!(page.contains("実行として保存"), "{page}");
        assert_eq!(count_runs(&e.app), before);
        // 欄の横に目安の範囲を出す
        assert!(
            page.contains("目安: モメンタム 7〜21（中央値 14。"),
            "{page}"
        );
        assert!(
            page.contains("目安: 平均回帰 0.05〜0.15（中央値 0.10。"),
            "{page}"
        );
        // 「目安の中央値にする」を選ぶと、選んだ戦略の中央値で計算する（送った値は使わない）
        let page = String::from_utf8(
            get(
                &mut e.app,
                &format!(
                    "{}&use_mid=on",
                    q.replace("momentum_rotation", "mean_reversion")
                ),
            )
            .body,
        )
        .unwrap();
        assert!(page.contains("試算：平均回帰（逆張り）"), "{page}");
        assert!(page.contains("name=\"lookback\" value=\"7\""), "{page}");
        assert!(
            page.contains("name=\"entry_drop\" value=\"0.10\""),
            "{page}"
        );
        assert!(
            page.contains("name=\"switch_threshold\" value=\"0.10\""),
            "{page}"
        );
        assert!(
            !page.contains("name=\"use_mid\" value=\"on\" checked"),
            "{page}"
        );
        assert!(!page.contains("type=\"hidden\" name=\"use_mid\""), "{page}");
        assert_eq!(count_runs(&e.app), before);
        // 計算できない条件は、結果の場所に理由を出す
        let page = String::from_utf8(
            get(
                &mut e.app,
                &format!(
                    "try?exchange=bitbank&from={since}&to={to}&initial_jpy=30000&strategy=hold"
                ),
            )
            .body,
        )
        .unwrap();
        assert!(
            page.contains("計算できませんでした: 銘柄を 1 つ以上選んでください"),
            "{page}"
        );
        assert_eq!(count_runs(&e.app), before);

        // 保存すると、同じ銘柄の銘柄リストを使ってふつうの実行として記録する
        let fields = [
            ("exchange", "bitbank"),
            ("assets", "BTC"),
            ("assets", "ETH"),
            ("from", since.as_str()),
            ("to", to.as_str()),
            ("initial_jpy", "30000"),
            ("strategy", "momentum_rotation"),
            ("lookback", "3"),
            ("switch_threshold", "0.04"),
            ("min_return", "0"),
        ];
        let (s, body) = post(&mut e.app, "try/save", &fields);
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("銘柄リスト main の条件で"), "{body}");
        wait(&e.app);
        assert_eq!(count_runs(&e.app), before + 1);
        let (strategy, status, params): (String, String, String) = e
            .app
            .db
            .conn()
            .query_row(
                "SELECT strategy, status, params_json FROM runs ORDER BY run_id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (strategy.as_str(), status.as_str()),
            ("momentum_rotation", "finished")
        );
        assert!(params.contains("\"switch_threshold\":\"0.04\""), "{params}");
        // 銘柄の組み合わせに合う銘柄リストがなければ作る
        let mut f2 = fields.to_vec();
        f2.remove(2);
        let (s, body) = post(&mut e.app, "try/save", &f2);
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("銘柄リスト 試算-BTC の条件で"), "{body}");
        wait(&e.app);
        assert_eq!(e.app.watchlist_assets("試算-BTC"), Some(vec!["BTC".into()]));
    }
}

#[cfg(test)]
mod fee_gap_tests {
    use super::*;
    use crate::domain::time::DAY_MS;
    use crate::ui::conditions::tests::{env, get, post};

    /// 前の期間の足を足して手数料の行がない期間を作り、ボタンで直後の行の率を仮に当てると、試算できる（#86）。
    #[test]
    fn assuming_fees_for_missing_periods_lets_trials_run() {
        let mut e = env("feegap");
        let since = now().plus_ms(-20 * DAY_MS).to_jst_date();
        let (s, body) = post(
            &mut e.app,
            "setup",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("watchlist", "main"),
                ("since", since.as_str()),
                ("initial_jpy", "30000"),
                ("out", "run.f.toml"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        // 手数料の行より前の足（10 日分）を足す
        let conn = e.app.db.conn();
        for pair in ["btc_jpy", "eth_jpy"] {
            conn.execute(
                "INSERT INTO candles (exchange, pair, interval, open_time, open, high, low, close, volume, source, fetched_at)
                 SELECT exchange, pair, interval, open_time - 10 * ?2, open, high, low, close, volume, source, fetched_at
                 FROM candles WHERE exchange = 'bitbank' AND pair = ?1 AND interval = '1day'
                 ORDER BY open_time LIMIT 10",
                rusqlite::params![pair, DAY_MS],
            )
            .unwrap();
        }
        let early = now().plus_ms(-30 * DAY_MS).to_jst_date();
        let to = now().to_jst_date();
        let q = format!(
            "try?exchange=bitbank&assets=BTC&assets=ETH&from={early}&to={to}&initial_jpy=30000&strategy=hold&asset=ETH"
        );
        // 最初の足で買うので、手数料の行がない期間で止まり、手数料の画面のボタンを案内する
        let page = String::from_utf8(get(&mut e.app, &q).body).unwrap();
        assert!(page.contains("計算できませんでした"), "{page}");
        assert!(page.contains("直後の行の率を仮に当てる"), "{page}");
        // 手数料の画面に、行がない期間のボタンが出る
        let fees = String::from_utf8(get(&mut e.app, "fees").body).unwrap();
        assert!(
            fees.contains("行がない期間すべてに、直後の行の率を仮に当てる"),
            "{fees}"
        );
        assert!(fees.contains("このペアに仮の率を当てる"), "{fees}");
        assert!(fees.contains("<td>手数料の行がない</td>"), "{fees}");
        // 1 つのペアだけ当てる
        let (s, body) = post(
            &mut e.app,
            "fees/assume",
            &[("exchange", "bitbank"), ("pair", "eth_jpy")],
        );
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("bitbank eth_jpy:"), "{body}");
        assert!(!body.contains("bitbank btc_jpy:"), "{body}");
        // 残りすべてに当てる
        let (s, body) = post(&mut e.app, "fees/assume", &[]);
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("bitbank btc_jpy:"), "{body}");
        assert!(body.contains("確かめていない期間"), "{body}");
        // 手数料の画面では、対応が必要な期間がなくなり、確かめていない期間に移る。同じ期間のペアは 1 行にまとまる（#154）
        let fees = String::from_utf8(get(&mut e.app, "fees").body).unwrap();
        assert!(
            fees.contains("<h2>対応が必要な期間</h2><p>ありません"),
            "{fees}"
        );
        assert!(fees.contains("<td>BTC/JPY・ETH/JPY</td>"), "{fees}");
        assert!(!fees.contains("<h3>"), "{fees}");
        // 行がない期間はもうない
        let (s, body) = post(&mut e.app, "fees/assume", &[]);
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("見つかりませんでした"), "{body}");
        // 試算ができ、確かめていない期間の警告が出る
        let page = String::from_utf8(get(&mut e.app, &q).body).unwrap();
        assert!(!page.contains("計算できませんでした"), "{page}");
        assert!(page.contains("試算の結果"), "{page}");
        assert!(page.contains("確かめていない期間"), "{page}");
    }
}
