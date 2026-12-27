//! 操作画面: 条件の登録とローソク足の取得（#56）。
//!
//! 画面から行う処理は、コマンドと同じ lib の関数を通す（`catalog::sync`・`catalog::import`・
//! `catalog::gaps`・`market_data::fetch_and_store`・`setup`）。画面のために処理を二重に持たない。

use crate::files::ShowPath as _;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use rusqlite::OptionalExtension;

use super::market::pair_label;
use super::{App, Form, Response, esc, words};
use crate::catalog::import::{self, CatalogFile, FeeEntry, WatchlistEntry, WatchlistMemberEntry};
use crate::catalog::{Catalog, UnverifiedFeePeriod, export, gaps, sync};
use crate::domain::{Interval, TimeRange, Timestamp, fmt_dec, parse_dec};
use crate::{Error, Result, files, market_data, setup};

/// 画面から登録できる取引所（公開 API に対応しているもの）。
pub const EXCHANGES: [&str; 2] = ["bitbank", market_data::gmo::EXCHANGE_ID];

pub(super) fn now() -> Timestamp {
    Timestamp(chrono::Utc::now().timestamp_millis())
}

/// カンマ・読点・空白で分けた銘柄（大文字にそろえ、空を除く）。
fn split_assets(s: &str) -> Vec<String> {
    dedup(
        s.split([',', '、', ' ', '　'])
            .map(|a| a.trim().to_uppercase())
            .filter(|a| !a.is_empty())
            .collect(),
    )
}

/// 比較基準はカンマ・読点だけで分ける（`equal_weight:<名前>` の名前の空白を残すため）。
pub(super) fn split_list(s: &str) -> Vec<String> {
    dedup(
        s.split([',', '、'])
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect(),
    )
}

/// 同じ値を 1 つにする（チェックボックスで選び、欄にも打った値を二重にしない。順は最初に出た順）。
fn dedup(v: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(v.len());
    for x in v {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

/// 登録済みの売買ペア（円建て）の銘柄と、その銘柄を扱う取引所。
pub(super) fn known_assets(conn: &rusqlite::Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT base, group_concat(DISTINCT exchange) FROM instruments
         WHERE quote = 'JPY' GROUP BY base ORDER BY base",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// チェックボックスの並び（`(値, 表示, 補足)`）。`checked` の値は最初から選んでおく。
pub(super) fn checkboxes(
    name: &str,
    items: &[(String, String, String)],
    checked: &[&str],
) -> String {
    let mut s = String::from("<span class=\"picks\">");
    for (value, label, title) in items {
        let on = if checked.contains(&value.as_str()) {
            " checked"
        } else {
            ""
        };
        let _ = write!(
            s,
            "<label title=\"{}\"><input type=\"checkbox\" name=\"{}\" value=\"{}\"{on}> {}</label>",
            esc(title),
            esc(name),
            esc(value),
            esc(label)
        );
    }
    s.push_str("</span>");
    s
}

/// 銘柄のチェックボックス（登録済みの売買ペアから）と、カンマ区切りの欄（同じ名前 `name`）。
/// 選択肢がなければ欄だけにし、`fallback` を初めから入れておく。
pub(super) fn asset_picker(
    conn: &rusqlite::Connection,
    name: &str,
    checked: &[&str],
    fallback: &str,
) -> Result<String> {
    let items: Vec<(String, String, String)> = known_assets(conn)?
        .into_iter()
        .map(|(a, ex)| (a.clone(), a, format!("取引所: {ex}")))
        .collect();
    if items.is_empty() {
        return Ok(format!(
            "<input name=\"{}\" value=\"{}\" size=\"20\"> <span class=\"note\">（カンマ区切り。取引所の公開 API から登録すると、選べる銘柄が出ます）</span>",
            esc(name),
            esc(fallback)
        ));
    }
    Ok(format!(
        "{}<br><label>そのほかの銘柄（任意。カンマ区切り） <input name=\"{}\" size=\"20\"></label>",
        checkboxes(name, &items, checked),
        esc(name)
    ))
}

/// 畳んだ銘柄のチェックボックス。直接入力の欄（同じ名前 `name`）は、開かなくても使えるように外に出す（#158）。
fn folded_asset_picker(conn: &rusqlite::Connection, name: &str) -> Result<String> {
    let items: Vec<(String, String, String)> = known_assets(conn)?
        .into_iter()
        .map(|(a, ex)| (a.clone(), a, format!("取引所: {ex}")))
        .collect();
    let mut s = format!(
        "<p><label>銘柄（カンマ区切り） <input name=\"{}\" size=\"20\"></label></p>",
        esc(name)
    );
    if !items.is_empty() {
        let _ = write!(
            s,
            "<details><summary>{} 銘柄から選ぶ</summary>{}</details>",
            items.len(),
            checkboxes(name, &items, &[])
        );
    }
    Ok(s)
}

fn supported(exchange: &str) -> Result<&str> {
    EXCHANGES
        .iter()
        .find(|e| **e == exchange)
        .copied()
        .ok_or_else(|| {
            Error::Invalid(format!(
                "取引所 {exchange} は画面から登録できません（対応: {}）",
                EXCHANGES.join(", ")
            ))
        })
}

pub(super) fn options(values: &[&str], selected: Option<&str>) -> String {
    values
        .iter()
        .map(|v| {
            let sel = if Some(*v) == selected {
                " selected"
            } else {
                ""
            };
            format!("<option value=\"{0}\"{sel}>{0}</option>", esc(v))
        })
        .collect()
}

fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    let mut s = String::from("<table><tr>");
    for h in head {
        let _ = write!(s, "<th>{}</th>", esc(h));
    }
    s.push_str("</tr>");
    for r in rows {
        s.push_str("<tr>");
        for c in r {
            let _ = write!(s, "<td>{c}</td>");
        }
        s.push_str("</tr>");
    }
    s.push_str("</table>");
    s
}

/// セットアップで作ったファイルの一覧（どこに何を作ったかを、結果の中で目立つように示す）。
fn created_files_html(paths: &[&std::path::Path]) -> String {
    let lines: Vec<String> = paths.iter().map(|p| p.shown_short()).collect();
    format!(
        "<h2>作ったファイル</h2>{}<p class=\"note\">いらなくなったファイルは消してかまいません（記録した実行の結果はデータベースに残ります）。</p>",
        ul(&lines)
    )
}

fn ul(lines: &[String]) -> String {
    let mut s = String::from("<ul>");
    for l in lines {
        let _ = write!(s, "<li>{}</li>", esc(l));
    }
    s.push_str("</ul>");
    s
}

fn opt_ts(v: Option<i64>) -> String {
    v.map_or(String::new(), |t| time_html(Timestamp(t)))
}

/// 書き出す実行設定ファイルの名前（操作画面を起動したフォルダーに作る）。ほかの場所に書けないよう、
/// フォルダーを含まない `*.toml` の名前だけを受け付ける。
pub(super) fn config_file_name(name: &str) -> Result<&str> {
    let ok = name.ends_with(".toml")
        && name.len() > ".toml".len()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(name)
    } else {
        Err(Error::Invalid(format!(
            "実行設定ファイルの名前 {name} は使えません（フォルダーを含まない、英数字・. _ - だけの *.toml の名前にしてください）"
        )))
    }
}

/// 手数料の行がない期間に仮の率を当てた結果の HTML（当てたものがなければ当てなかった理由だけ。何もなければ空）。
fn assumed_fees_html(results: &[(&str, &str, sync::AssumedFee)]) -> String {
    let (done, skipped): (Vec<_>, Vec<_>) = results.iter().partition(|(_, _, a)| a.result.is_ok());
    let lines = |v: &[&(&str, &str, sync::AssumedFee)]| -> Vec<String> {
        v.iter().map(|(ex, p, a)| a.line(ex, p)).collect()
    };
    let mut b = String::new();
    if !done.is_empty() {
        let _ = write!(
            b,
            "{}<p class=\"note\">当てた期間は「確かめていない期間」として記録しました。バックテスト・試算はできますが、結果には警告が出続けます。取引所の公式のお知らせで確かめた率が分かったら、手数料の画面の「手数料の行を足す」で、同じ適用開始の行を直してください。</p>",
            ul(&lines(&done))
        );
    }
    if !skipped.is_empty() {
        b.push_str(&ul(&lines(&skipped)));
    }
    b
}

/// 時刻（日本時間、分まで）。正確な時刻は、マウスを重ねると出す（#162）。
pub(super) fn time_html(t: Timestamp) -> String {
    format!(
        "<span title=\"{}\">{}</span>",
        esc(&t.to_jst_string()),
        esc(&t.to_jst_minute())
    )
}

/// 日付（日本時間）。正確な時刻は、マウスを重ねると出す。
fn day_html(t: Timestamp) -> String {
    format!(
        "<span title=\"{}\">{}</span>",
        esc(&t.to_jst_string()),
        t.to_jst_date().replace('-', "/")
    )
}

/// 率を % で示す（丸めない）。
fn rate_pct(r: rust_decimal::Decimal) -> String {
    format!(
        "{}%",
        fmt_dec((r * rust_decimal::Decimal::ONE_HUNDRED).normalize())
    )
}

/// 見つけた改定の、前後の率（例: `（maker 0% → -0.02%、taker 0.1% → 0.12%）`）。記録がなければ空。
fn rate_change(u: &UnverifiedFeePeriod) -> String {
    match (u.old, u.new) {
        (Some((om, ot)), Some((nm, nt))) => format!(
            "（maker {} → {}、taker {} → {}）",
            rate_pct(om),
            rate_pct(nm),
            rate_pct(ot),
            rate_pct(nt)
        ),
        _ => String::new(),
    }
}

/// 登録済みの売買ペア。取引所ごとに 1 行にまとめ、開くと表が出る（#158）。
fn instruments_html(conn: &rusqlite::Connection) -> Result<String> {
    let exchanges: Vec<(String, String)> = conn
        .prepare("SELECT exchange, name FROM exchanges ORDER BY exchange")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut b = String::from("<h2>登録済みの売買ペア</h2>");
    if exchanges.is_empty() {
        b.push_str("<p>まだ登録されていません。</p>");
    }
    let mut stmt = conn.prepare(
        "SELECT pair, base, min_order_qty, qty_step, price_step FROM instruments
         WHERE exchange = ?1 ORDER BY pair",
    )?;
    for (id, name) in &exchanges {
        let rows: Vec<Vec<String>> = stmt
            .query_map([id], |r| {
                (0..5)
                    .map(|i| Ok(esc(&r.get::<_, Option<String>>(i)?.unwrap_or_default())))
                    .collect()
            })?
            .collect::<rusqlite::Result<_>>()?;
        let label = if id == name {
            esc(id)
        } else {
            format!("{}（{}）", esc(name), esc(id))
        };
        if rows.is_empty() {
            let _ = write!(b, "<p>{label}：売買ペアはまだ登録されていません。</p>");
        } else {
            let _ = write!(
                b,
                "<details><summary>{label}：{} ペア</summary>{}</details>",
                rows.len(),
                table(
                    &["ペア", "銘柄", "最小注文数量", "数量の刻み", "価格の刻み"],
                    &rows
                )
            );
        }
    }
    Ok(b)
}

/// まとめた行の「ペア」の欄。3 つまではそのまま並べ、多ければ数だけを出して開いて見る。
fn pairs_cell(pairs: &[String]) -> String {
    let names = esc(&pairs.join("・"));
    if pairs.len() <= 3 {
        names
    } else {
        format!(
            "<details><summary>{} ペア</summary><span class=\"note\">{names}</span></details>",
            pairs.len()
        )
    }
}

/// 今の手数料。率が同じペアを 1 行にまとめる。
fn current_fees_html(
    conn: &rusqlite::Connection,
    catalog: &Catalog,
    at: Timestamp,
) -> Result<String> {
    let pairs: Vec<(String, String)> = conn
        .prepare("SELECT exchange, pair FROM instruments ORDER BY exchange, pair")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // 率が決まらないペア（今の行がない）は None
    let mut groups: BTreeMap<_, Vec<String>> = BTreeMap::new();
    for (ex, p) in pairs {
        let rate = catalog.fee_at(&ex, &p, at).ok().map(|f| (f.maker, f.taker));
        groups.entry((ex, rate)).or_default().push(pair_label(&p));
    }
    let rows: Vec<Vec<String>> = groups
        .iter()
        .map(|((ex, rate), pairs)| {
            let (maker, taker) = rate.map_or_else(
                || ("登録なし".into(), "登録なし".into()),
                |(m, t)| (rate_pct(m), rate_pct(t)),
            );
            vec![esc(ex), maker, taker, pairs_cell(pairs)]
        })
        .collect();
    Ok(format!(
        "<h2>今の手数料</h2><p class=\"note\">登録済みの行のうち、今の時点で有効な率です。同じ率のペアをまとめています。maker がマイナスのときは、受け取る側です。</p>{}",
        table(&["取引所", "maker", "taker", "ペア"], &rows)
    ))
}

/// 確かめていない期間（知らせるだけで、計算は止めないもの）。日付が同じ期間のペアを 1 行にまとめる。
fn unchecked_fees_html(g: &gaps::GapsReport) -> String {
    // (取引所, 開始日, 終了日, 補った改定の説明) → (最も早い開始, 最も遅い終わり, ペア)
    let mut groups: BTreeMap<_, (Timestamp, Timestamp, Vec<String>)> = BTreeMap::new();
    for p in &g.found {
        for u in p.unverified.iter().filter(|u| !u.blocks()) {
            let resolved = u
                .changed
                .then(|| format!("改定日を補った期間{}", rate_change(u)));
            let e = groups
                .entry((
                    p.exchange.clone(),
                    u.from.to_jst_date(),
                    u.to.to_jst_date(),
                    resolved,
                ))
                .or_insert_with(|| (u.from, u.to, Vec::new()));
            e.0 = e.0.min(u.from);
            e.1 = e.1.max(u.to);
            e.2.push(pair_label(&p.pair));
        }
    }
    let mut s = String::from("<h2>確かめていない期間</h2>");
    if groups.is_empty() {
        s.push_str("<p>ありません。</p>");
        return s;
    }
    s.push_str("<p class=\"note\">手数料が変わっていないとみなして計算している期間です。計算は止まりませんが、結果に警告が出ます。この間に改定されていても（改定されて元に戻った場合も）検出できません。気になる期間は、取引所の公式のお知らせで確かめ、違っていれば「手数料の行を足す」で直します。</p>");
    let rows: Vec<Vec<String>> = groups
        .iter()
        .map(|((ex, _, _, resolved), (from, to, pairs))| {
            let note = resolved
                .as_ref()
                .map(|r| format!("<br><span class=\"note\">{}</span>", esc(r)))
                .unwrap_or_default();
            vec![
                esc(ex),
                format!("{}〜{}{note}", day_html(*from), day_html(*to)),
                pairs_cell(pairs),
            ]
        })
        .collect();
    s.push_str(&table(&["取引所", "期間", "ペア"], &rows));
    s
}

/// 手数料の行がない期間（取引所, ペア, 期間の一覧）。
type FeeGaps = (String, String, Vec<(Timestamp, Timestamp)>);

impl App {
    /// 画面の中のページへのリンク（合言葉のパスの下）。
    pub(super) fn link(&self, path: &str) -> String {
        format!("/{}/{path}", self.token)
    }

    /// フォームの送り先は合言葉のパスの下に置き、確認値を埋め込む。
    pub(super) fn form(&self, action: &str, fields: &str, button: &str) -> String {
        format!(
            "<form method=\"post\" action=\"/{}/{action}\">{fields}<input type=\"hidden\" name=\"csrf\" value=\"{}\"><button type=\"submit\">{}</button></form>",
            self.token,
            self.csrf,
            esc(button)
        )
    }

    // ---- 表示 ----

    /// 銘柄リスト・銘柄の追加・登録済みの売買ペア・公開 API からの登録（よく使う順。#158）。
    pub(super) fn conditions_page(&self) -> Result<String> {
        let conn = self.db.conn();
        let mut b = format!(
            "<p class=\"note\">ここで登録した条件はデータベースに直接書きます（<code>catalog sync</code>・<code>catalog import</code> と同じ処理）。条件ファイルで管理するときは、<a href=\"{}\">条件ファイルに書き出し</a>てください。画面で直した後に古い条件ファイルを取り込み直すと、古い値に戻ります。</p>",
            self.link("export")
        );
        let has_pairs: bool =
            conn.query_row("SELECT EXISTS (SELECT 1 FROM instruments)", [], |r| {
                r.get(0)
            })?;
        // まだ何も登録していなければ、最初にすることを先頭に出す
        if !has_pairs {
            b.push_str(&self.sync_form_html());
        }
        b.push_str(&self.watchlists_html(conn)?);
        b.push_str(&instruments_html(conn)?);
        if has_pairs {
            b.push_str(&self.sync_form_html());
        }
        Ok(b)
    }

    /// 取引所の公開 API から登録するフォーム。
    fn sync_form_html(&self) -> String {
        format!(
            "<h2>取引所の公開 API から登録する</h2><p class=\"note\">売買ペア・最小注文数量・刻み・現在の手数料を取得して登録します（API キーは要りません）。手数料の行がまだないペアは、開始日（省略すると今）から有効な行として登録し、その間は「確かめていない期間」として記録します。銘柄リストは変えません。</p>{}",
            self.form(
                "sync",
                &format!(
                    "<p><label>取引所 <select name=\"exchange\">{}</select></label> \
                     <label>開始日（任意。YYYY-MM-DD） <input name=\"since\" size=\"12\"></label></p>",
                    options(&EXCHANGES, None)
                ),
                "取得して登録する",
            )
        )
    }

    /// 銘柄リストの中身と、銘柄を加えるフォーム。
    fn watchlists_html(&self, conn: &rusqlite::Connection) -> Result<String> {
        let mut b = String::from("<h2>銘柄リスト</h2>");
        let lists: Vec<(i64, String)> = conn
            .prepare("SELECT watchlist_id, name FROM watchlists ORDER BY name")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if lists.is_empty() {
            b.push_str("<p>まだありません。</p>");
        } else {
            b.push_str("<p class=\"note\">時刻は日本時間です。</p>");
        }
        for (id, name) in &lists {
            let _ = write!(b, "<h3>{}</h3>", esc(name));
            let mut stmt = conn.prepare(
                "SELECT asset, added_at, removed_at, reason FROM watchlist_members
                 WHERE watchlist_id = ?1 ORDER BY asset, added_at",
            )?;
            let members = stmt
                .query_map([id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let rows: Vec<Vec<String>> = members
                .iter()
                .map(|(asset, added, removed, reason)| {
                    let action = if removed.is_none() {
                        self.form(
                            "watchlist/remove",
                            &format!(
                                "<input type=\"hidden\" name=\"watchlist\" value=\"{}\"><input type=\"hidden\" name=\"asset\" value=\"{}\"><input name=\"reason\" placeholder=\"除外の理由（任意）\" size=\"14\">",
                                esc(name),
                                esc(asset)
                            ),
                            "今から除外する",
                        )
                    } else {
                        String::new()
                    };
                    vec![
                        esc(asset),
                        if *added == 0 { "（最初から）".into() } else { opt_ts(Some(*added)) },
                        opt_ts(*removed),
                        esc(reason.as_deref().unwrap_or("")),
                        action,
                    ]
                })
                .collect();
            b.push_str(&table(&["銘柄", "追加", "除外", "理由", ""], &rows));
        }
        b.push_str("<h2>銘柄を加える</h2><p class=\"note\">銘柄リストがなければ作ります。初めて加える銘柄は、いつの時点でもリストにあるものとします（<code>catalog sync --watchlist</code> と同じ）。除外した銘柄を加え直すと、今から加えたものとして記録します。</p>");
        b.push_str(&self.form(
            "watchlist/add",
            &format!(
                "<p><label>銘柄リスト <input name=\"watchlist\" value=\"{}\" size=\"10\" required></label></p>{}",
                // リストが 1 つなら、その名前を初めから入れておく（複数あれば選び間違えないよう空にする）
                match lists.as_slice() {
                    [] => "main".to_string(),
                    [(_, only)] => esc(only),
                    _ => String::new(),
                },
                folded_asset_picker(conn, "assets")?
            ),
            "加える",
        ));
        Ok(b)
    }

    /// 対応が必要な期間・今の手数料・確かめていない期間・行の追加・履歴（同じ内容のペアはまとめる。#154）。
    pub(super) fn fees_page(&self) -> Result<String> {
        let conn = self.db.conn();
        let mut b = String::new();
        let catalog = Catalog::load(conn)?;
        let at = now();
        let g = gaps::fee_gaps(conn, &catalog, None, None, None, at)?;
        b.push_str("<h2>対応が必要な期間</h2>");
        if g.pairs == 0 {
            b.push_str("<p>登録済みの売買ペアがありません。</p>");
        } else {
            b.push_str(&self.fee_blocking_html(&g));
            b.push_str(&current_fees_html(conn, &catalog, at)?);
            b.push_str(&unchecked_fees_html(&g));
        }

        b.push_str("<h2>手数料の行を足す</h2><p class=\"note\">条件ファイルの <code>[[fee_schedules]]</code> を取り込むのと同じです。取引所・ペア・適用開始が同じ行があれば、その行を直します。値は取引所の公式のお知らせで確かめたものを入れてください。ペアを空にすると、取引所のすべてのペアに当てる行になります。</p>");
        let exchanges: Vec<String> = conn
            .prepare("SELECT exchange FROM exchanges ORDER BY exchange")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let ex_refs: Vec<&str> = exchanges.iter().map(String::as_str).collect();
        b.push_str(&self.form(
            "fees/add",
            &format!(
                "<p><label>取引所 <select name=\"exchange\">{}</select></label> \
                 <label>ペア（任意。例: btc_jpy） <input name=\"pair\" size=\"10\"></label></p>\
                 <p><label>適用開始（YYYY-MM-DD か RFC 3339） <input name=\"effective_from\" size=\"24\" required></label> \
                 <label>適用終了（任意） <input name=\"effective_to\" size=\"24\"></label></p>\
                 <p><label>maker <input name=\"maker_rate\" size=\"10\" required></label> \
                 <label>taker <input name=\"taker_rate\" size=\"10\" required></label> \
                 <span class=\"note\">（率。例: 0.0012 は 0.12%。負ならリベート）</span></p>\
                 <p><label>出典の URL（任意） <input name=\"source_url\" size=\"40\"></label> \
                 <label>メモ（任意） <input name=\"note\" size=\"20\"></label></p>",
                options(&ex_refs, None)
            ),
            "足す",
        ));

        b.push_str("<h2>手数料の履歴</h2>");
        let rows: Vec<Vec<String>> = conn
            .prepare(
                "SELECT exchange, pair, effective_from, effective_to, maker_rate, taker_rate, source_url, note
                 FROM fee_schedules ORDER BY exchange, pair IS NOT NULL, pair, effective_from",
            )?
            .query_map([], |r| {
                Ok(vec![
                    esc(&r.get::<_, String>(0)?),
                    esc(&r.get::<_, Option<String>>(1)?.unwrap_or_else(|| "（すべて）".into())),
                    day_html(Timestamp(r.get(2)?)),
                    r.get::<_, Option<i64>>(3)?
                        .map_or(String::new(), |t| day_html(Timestamp(t))),
                    esc(&r.get::<_, String>(4)?),
                    esc(&r.get::<_, String>(5)?),
                    esc(&r.get::<_, Option<String>>(6)?.unwrap_or_default()),
                    esc(&r.get::<_, Option<String>>(7)?.unwrap_or_default()),
                ])
            })?
            .collect::<rusqlite::Result<_>>()?;
        if rows.is_empty() {
            b.push_str("<p>まだありません。</p>");
        } else {
            let _ = write!(
                b,
                "<details><summary>{} 行を表示する</summary>{}</details>",
                rows.len(),
                table(
                    &[
                        "取引所",
                        "ペア",
                        "適用開始",
                        "適用終了",
                        "maker",
                        "taker",
                        "出典",
                        "メモ",
                    ],
                    &rows,
                )
            );
        }
        Ok(b)
    }

    /// バックテスト・試算が止まる期間（手数料の行がない・改定日が分からない）と、仮の率を当てるボタン。
    fn fee_blocking_html(&self, g: &gaps::GapsReport) -> String {
        let mut rows = Vec::new();
        let mut any_missing = false;
        for p in &g.found {
            let (ex, pair) = (esc(&p.exchange), esc(&pair_label(&p.pair)));
            if !p.missing.is_empty() {
                any_missing = true;
                let spans: Vec<String> = p
                    .missing
                    .iter()
                    .map(|(a, b)| format!("{}〜{}", day_html(*a), day_html(*b)))
                    .collect();
                rows.push(vec![
                    ex.clone(),
                    pair.clone(),
                    spans.join("<br>"),
                    "手数料の行がない".into(),
                    self.form(
                        "fees/assume",
                        &format!(
                            "<input type=\"hidden\" name=\"exchange\" value=\"{ex}\"><input type=\"hidden\" name=\"pair\" value=\"{}\">",
                            esc(&p.pair)
                        ),
                        "このペアに仮の率を当てる",
                    ),
                ]);
            }
            for u in p.unverified.iter().filter(|u| u.blocks()) {
                rows.push(vec![
                    ex.clone(),
                    pair.clone(),
                    format!("{}〜{}", day_html(u.from), day_html(u.to)),
                    format!("改定日が分からない{}", rate_change(u)),
                    "改定日を公式のお知らせで確かめ、その日からの行を下で足す".into(),
                ]);
            }
        }
        if rows.is_empty() {
            return "<p>ありません（行がない期間は、ローソク足のあるペアについて、最も古い足から今までを調べます）。</p>".into();
        }
        let mut s = String::from(
            "<p class=\"note\">この期間を含むバックテスト・試算は止まります。取引所の公式のお知らせで確かめた率を「手数料の行を足す」で入れるのが確かです。</p>",
        );
        if any_missing {
            s.push_str("<p class=\"note\">行がない期間の率を確かめられないときは、下のボタンで、その期間の直後に有効な行の率を仮に当てられます（確かめていない期間として記録し、結果には警告が出続けます）。</p>");
            s.push_str(&self.form(
                "fees/assume",
                "",
                "行がない期間すべてに、直後の行の率を仮に当てる",
            ));
        }
        s.push_str(&table(&["取引所", "ペア", "期間", "理由", "直し方"], &rows));
        s
    }

    /// 保存済みのローソク足と、取得のフォーム。
    pub(super) fn candles_page(&self) -> Result<String> {
        let conn = self.db.conn();
        let mut b = String::from(
            "<h2>ローソク足を取得する</h2><p class=\"note\"><code>fetch</code> と同じです。取引所の公開 API から取得し、同じ足は上書きします。先に売買ペアを登録してください。</p>",
        );
        let pairs: Vec<String> = conn
            .prepare("SELECT exchange || ' ' || pair FROM instruments ORDER BY exchange, pair")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let pair_refs: Vec<&str> = pairs.iter().map(String::as_str).collect();
        let intervals: Vec<&str> = Interval::ALL.iter().map(|i| i.as_str()).collect();
        b.push_str(&self.form(
            "candles/fetch",
            &format!(
                "<p><label>取引所とペア <select name=\"pair\">{}</select></label> \
                 <label>間隔 <select name=\"interval\">{}</select></label></p>\
                 <p><label>開始（YYYY-MM-DD か RFC 3339） <input name=\"from\" size=\"24\" required></label> \
                 <label>終わり（任意。省略すると今） <input name=\"to\" size=\"24\"></label></p>",
                options(&pair_refs, None),
                options(&intervals, Some(setup::INTERVAL.as_str()))
            ),
            "取得する",
        ));
        b.push_str("<p class=\"note\">取得には時間がかかることがあります。終わるまで画面は応答しません。</p>");
        b.push_str("<h2>保存済みのローソク足</h2>");
        let rows: Vec<Vec<String>> = conn
            .prepare(
                "SELECT exchange, pair, interval, COUNT(*), MIN(open_time), MAX(open_time) FROM candles
                 GROUP BY exchange, pair, interval ORDER BY exchange, pair, interval",
            )?
            .query_map([], |r| {
                let interval: String = r.get(2)?;
                // 日足の始まりの時刻はいつも同じなので、日付だけにする
                let open = if interval == Interval::Day1.as_str() {
                    day_html
                } else {
                    time_html
                };
                Ok(vec![
                    esc(&r.get::<_, String>(0)?),
                    esc(&r.get::<_, String>(1)?),
                    esc(&interval),
                    r.get::<_, i64>(3)?.to_string(),
                    open(Timestamp(r.get(4)?)),
                    open(Timestamp(r.get(5)?)),
                ])
            })?
            .collect::<rusqlite::Result<_>>()?;
        if rows.is_empty() {
            b.push_str("<p>まだありません。</p>");
        } else {
            b.push_str(&table(
                &["取引所", "ペア", "間隔", "本数", "最初の足", "最後の足"],
                &rows,
            ));
            b.push_str("<p class=\"note\">時刻は日本時間で、足の始まりです。日足は、bitbank は 9 時、GMOコインは 6 時に始まるので、日付だけを出しています（マウスを重ねると正確な時刻が出ます）。</p>");
        }
        Ok(b)
    }

    /// 初回セットアップのフォーム（`setup` と同じ処理）。
    /// 実行設定ファイルの名前の既定値（`<stem>.toml` か、それがあれば `<stem>-2.toml` などのまだない名前）。
    pub(super) fn free_config_name(&self, stem: &str) -> String {
        (1..100)
            .map(|n| {
                if n == 1 {
                    format!("{stem}.toml")
                } else {
                    format!("{stem}-{n}.toml")
                }
            })
            .find(|n| !self.out_dir.join(n).exists())
            .unwrap_or_else(|| format!("{stem}.toml"))
    }

    pub(super) fn setup_page(&self) -> Result<String> {
        let year_ago = now().plus_ms(-365 * 86_400_000).to_jst_date();
        let mut b = String::from(
            "<p class=\"note\"><code>setup</code> コマンドと同じ処理です。取引所の公開 API から条件を登録し、選んだ銘柄で銘柄リストを作り、開始日から昨日までの日足を取得して、実行設定ファイル（戦略はバイ・アンド・ホールドで、比較の起点）を作ります。BTC は常に含まれます。バイ・アンド・ホールドする銘柄は、BTC 以外で最初に選んだ銘柄です（BTC だけなら BTC）。取得が終わるまで画面は応答しません。</p>",
        );
        let default_name = self.free_config_name("run.local");
        let stem = default_name.strip_suffix(".toml").unwrap_or(&default_name);
        b.push_str(&self.form(
            "setup",
            &format!(
                "<p><label>取引所 <select name=\"exchange\">{}</select></label></p>\
                 <p>銘柄: {}<br><span class=\"note\">選んだ取引所にない銘柄はエラーになります（銘柄にマウスを重ねると、扱う取引所が出ます）。</span></p>\
                 <p><label>銘柄リストの名前 <input name=\"watchlist\" value=\"main\" size=\"10\"></label></p>\
                 <p><label>比較基準（任意。カンマ区切り） <input name=\"benchmarks\" size=\"40\"></label><br>\
                 <span class=\"note\">BTC のバイ・アンド・ホールドは常に含まれます。空なら、BTC 以外の銘柄のバイ・アンド・ホールド、銘柄が 2 つ以上なら銘柄リストの均等なバイ・アンド・ホールド、現金のままを使います。書くときは hold:&lt;選んだ銘柄&gt;・equal_weight:&lt;銘柄リスト&gt;・cash の形で書きます。</span></p>\
                 <p><label>開始日（YYYY-MM-DD） <input name=\"since\" value=\"{year_ago}\" size=\"12\"></label> \
                 <label>元手（円） <input name=\"initial_jpy\" value=\"{}\" size=\"10\"></label></p>\
                 <p><label>実行設定ファイル <input name=\"out\" value=\"{}\" size=\"20\"></label></p>\
                 <p><label><input type=\"checkbox\" name=\"try_all\" value=\"on\" checked> まとめて試す（{}・{}・{} の 3 つの戦略の実行設定を作り、続けて実行して比べます）</label><br>\
                 <span class=\"note\">ほかの 2 つの戦略の実行設定は、実行設定ファイルの名前の後ろに .momentum・.mean_reversion を付けて作ります。パラメータは戦略ごとの目安の範囲の中央値で、推奨値ではありません（本ツールは投資助言を行いません）。値を変えて試すときは<a href=\"{}\">試算</a>の画面を使います。</span></p>                 <p class=\"files-notice\"><strong>「セットアップする」を押すと、次のファイルを {} に作ります。</strong><br>                 {} （まとめて試すときは {}・{} も）<br>                 <span class=\"note\">名前の欄を変えたときは、その名前で作ります。同じ名前のファイルがあれば、何も作らずに止めます。いらなくなったファイルは消してかまいません（記録した実行の結果はデータベースに残ります）。</span></p>",
                options(&EXCHANGES, None),
                asset_picker(self.db.conn(), "assets", &["BTC"], "BTC")?,
                setup::DEFAULT_INITIAL_JPY,
                esc(&default_name),
                words::strategy_name("hold"),
                words::strategy_name("momentum_rotation"),
                words::strategy_name("mean_reversion"),
                self.link("try"),
                esc(&self.out_dir.shown_short()),
                esc(&default_name),
                esc(&format!("{stem}.momentum.toml")),
                esc(&format!("{stem}.mean_reversion.toml")),
            ),
            "セットアップする",
        ));
        b.push_str(&words::glossary_html());
        Ok(b)
    }

    /// 条件ファイルを書き出す（ダウンロード）。
    pub(super) fn export_response(&self) -> Result<Response> {
        let t = now();
        let text = export::export_toml(self.db.conn(), t)?;
        let name = format!("catalog-{}.toml", t.to_jst_date());
        Ok(Response {
            status: 200,
            content_type: Some("application/toml; charset=utf-8"),
            body: text.into_bytes(),
            disposition: Some(format!("attachment; filename=\"{name}\"")),
        })
    }

    // ---- 書き込み ----

    /// 公開 API から条件を取得して登録する（`catalog sync` と同じ）。銘柄リストは変えない。
    pub(super) fn post_sync(&mut self, f: &Form) -> Result<String> {
        let exchange = supported(f.required("exchange", "取引所")?)?;
        let since = f.get("since").map(Timestamp::parse).transpose()?;
        let api = self.public.conditions(exchange)?;
        let opts = sync::SyncOptions {
            register: true,
            pairs: None,
            unchecked_after_ms: sync::DEFAULT_UNCHECKED_AFTER_MS,
            since,
        };
        let conn = self.db.conn();
        let r = sync::apply(conn, &api, now(), &opts)?;
        let mut lines = vec![format!(
            "{exchange} の公開 API から、売買ペア {} 件を登録しました（手数料: 一致 {} 件、新しい行 {} 件）",
            r.instruments,
            r.confirmed,
            r.added.len()
        )];
        lines.extend(sync::report_lines(exchange, &r));
        if r.periods.iter().any(|u| u.changed) {
            lines.push("改定日が分からない期間は、その期間にかかるバックテストを止めます。改定日を公式のお知らせで確かめ、手数料の画面でその日からの行を足してください".into());
        }
        Ok(ul(&lines))
    }

    /// 銘柄リストに銘柄を加える。
    pub(super) fn post_watchlist_add(&mut self, f: &Form) -> Result<String> {
        let name = f.required("watchlist", "銘柄リストの名前")?;
        let assets = split_assets(&f.joined("assets").unwrap_or_default());
        if assets.is_empty() {
            return Err(Error::Invalid("銘柄を入れてください".into()));
        }
        let conn = self.db.conn();
        // 除外したことのある銘柄（今は入っていない）は、今から加えた行として足す
        let mut again = Vec::new();
        let mut fresh = Vec::new();
        for a in &assets {
            let state: Option<bool> = conn
                .query_row(
                    // 除外の日時が先の行（条件ファイルで入れたもの）は、今は入っているとみなす
                    "SELECT MAX(m.removed_at IS NULL OR m.removed_at > ?3) FROM watchlist_members m
                     JOIN watchlists w USING (watchlist_id) WHERE w.name = ?1 AND m.asset = ?2",
                    rusqlite::params![name, a, now().ms()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            match state {
                None => fresh.push(a.clone()),
                Some(false) => again.push(a.clone()),
                Some(true) => {}
            }
        }
        let mut lines = Vec::new();
        let n = sync::add_to_watchlist(conn, name, &fresh)?;
        lines.push(format!("銘柄リスト {name} に {n} 件を加えました"));
        if !again.is_empty() {
            let added_at = export::ts_text(now().ms());
            let entry = WatchlistEntry {
                name: name.to_string(),
                note: watchlist_note(conn, name)?,
                members: again
                    .iter()
                    .map(|a| WatchlistMemberEntry {
                        asset: a.clone(),
                        added_at: added_at.clone(),
                        removed_at: None,
                        reason: Some("操作画面で加え直した".into()),
                    })
                    .collect(),
            };
            import::import(
                conn,
                &CatalogFile {
                    watchlists: vec![entry],
                    ..Default::default()
                },
            )?;
            lines.push(format!(
                "除外していた {} を、今から加え直しました",
                again.join(", ")
            ));
        }
        let already = assets.len() - fresh.len() - again.len();
        if already > 0 {
            lines.push(format!("{already} 件はすでに入っています"));
        }
        Ok(ul(&lines))
    }

    /// 銘柄リストから銘柄を今から除外する（条件ファイルで `removed_at` を書いて取り込むのと同じ）。
    pub(super) fn post_watchlist_remove(&mut self, f: &Form) -> Result<String> {
        let name = f.required("watchlist", "銘柄リストの名前")?;
        let asset = f.required("asset", "銘柄")?.to_uppercase();
        let conn = self.db.conn();
        let open: Option<(i64, Option<String>)> = conn
            .query_row(
                "SELECT m.added_at, m.reason FROM watchlist_members m JOIN watchlists w USING (watchlist_id)
                 WHERE w.name = ?1 AND m.asset = ?2 AND m.removed_at IS NULL",
                [name, &asset],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((added_at, old_reason)) = open else {
            return Err(Error::NotFound(format!(
                "銘柄リスト {name} に今入っている {asset}"
            )));
        };
        let t = now();
        let entry = WatchlistEntry {
            name: name.to_string(),
            note: watchlist_note(conn, name)?,
            members: vec![WatchlistMemberEntry {
                asset: asset.clone(),
                added_at: export::ts_text(added_at),
                removed_at: Some(export::ts_text(t.ms())),
                reason: f.get("reason").map(str::to_string).or(old_reason),
            }],
        };
        import::import(
            conn,
            &CatalogFile {
                watchlists: vec![entry],
                ..Default::default()
            },
        )?;
        Ok(ul(&[format!(
            "銘柄リスト {name} から {asset} を {} に除外しました（これより前の期間には入っています）",
            t.to_jst_minute()
        )]))
    }

    /// 手数料の行がない期間（取引所, ペア, 期間）。各ペアの最も古いローソク足から今まで（`catalog gaps` と同じ範囲）。
    fn missing_fee_gaps(
        &self,
        catalog: &Catalog,
        exchange: Option<&str>,
        pair: Option<&str>,
    ) -> Result<Vec<FeeGaps>> {
        let conn = self.db.conn();
        let pairs: Vec<(String, String, Option<i64>)> = conn
            .prepare(
                "SELECT i.exchange, i.pair,
                        (SELECT MIN(open_time) FROM candles c WHERE c.exchange = i.exchange AND c.pair = i.pair)
                 FROM instruments i
                 WHERE (?1 IS NULL OR i.exchange = ?1) AND (?2 IS NULL OR i.pair = ?2)
                 ORDER BY i.exchange, i.pair",
            )?
            .query_map(rusqlite::params![exchange, pair], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let to = now();
        Ok(pairs
            .into_iter()
            .filter_map(|(ex, p, first)| {
                let first = Timestamp(first?);
                (first < to).then(|| {
                    let gaps = catalog.missing_fee_periods(&ex, &p, first, to);
                    (ex, p, gaps)
                })
            })
            .filter(|(_, _, gaps)| !gaps.is_empty())
            .collect())
    }

    /// 手数料の行がない期間に、その期間の直後に有効な行の率を仮に当てる（#86）。
    pub(super) fn post_fee_assume(&mut self, f: &Form) -> Result<String> {
        let catalog = Catalog::load(self.db.conn())?;
        let pair = f.get("pair").map(str::to_lowercase);
        let missing = self.missing_fee_gaps(&catalog, f.get("exchange"), pair.as_deref())?;
        if missing.is_empty() {
            return Err(Error::Invalid(
                "手数料の行がない期間は見つかりませんでした".into(),
            ));
        }
        let conn = self.db.conn();
        let at = now();
        let mut results = Vec::new();
        for (ex, p, _) in &missing {
            for a in sync::assume_fees_for_missing(conn, ex, p, at)? {
                results.push((ex.as_str(), p.as_str(), a));
            }
        }
        Ok(assumed_fees_html(&results))
    }

    /// 手数料の行を足す（条件ファイルの `[[fee_schedules]]` を取り込むのと同じ）。
    pub(super) fn post_fee_add(&mut self, f: &Form) -> Result<String> {
        let conn = self.db.conn();
        let exchange = f.required("exchange", "取引所")?;
        let pair = f.get("pair").map(str::to_lowercase);
        if let Some(p) = &pair {
            market_data::ensure_instrument(conn, exchange, p)?;
        }
        let entry = FeeEntry {
            exchange: exchange.to_string(),
            pair: pair.clone(),
            effective_from: f.required("effective_from", "適用開始")?.to_string(),
            effective_to: f.get("effective_to").map(str::to_string),
            maker_rate: f.required("maker_rate", "maker")?.to_string(),
            taker_rate: f.required("taker_rate", "taker")?.to_string(),
            fee_currency: None,
            source_url: f.get("source_url").map(str::to_string),
            note: f.get("note").map(str::to_string),
        };
        let from = Timestamp::parse(&entry.effective_from)?;
        let (maker, taker) = (parse_dec(&entry.maker_rate)?, parse_dec(&entry.taker_rate)?);
        let s = import::import(
            conn,
            &CatalogFile {
                fee_schedules: vec![entry],
                ..Default::default()
            },
        )?;
        let what = if s.updated > 0 {
            "直しました"
        } else {
            "足しました"
        };
        Ok(ul(&[format!(
            "{exchange} {} の手数料 maker {} / taker {} の行（{} から）を{what}",
            pair.as_deref().unwrap_or("（すべてのペア）"),
            fmt_dec(maker),
            fmt_dec(taker),
            from.to_jst_minute()
        )]))
    }

    /// ローソク足を取得して保存する（`fetch` と同じ）。
    pub(super) fn post_candles_fetch(&mut self, f: &Form) -> Result<String> {
        let (exchange, pair) = f
            .required("pair", "取引所とペア")?
            .split_once(' ')
            .ok_or_else(|| Error::Invalid("取引所とペアを選んでください".into()))?;
        let interval = Interval::parse(f.required("interval", "間隔")?)?;
        let from = Timestamp::parse(f.required("from", "開始")?)?;
        let to = f
            .get("to")
            .map(Timestamp::parse)
            .transpose()?
            .unwrap_or_else(now);
        let range = TimeRange::new(from, to)?;
        let src = self.public.candles(exchange)?;
        let conn = self.db.conn();
        let n = market_data::fetch_and_store(conn, src.as_ref(), pair, interval, range, now())?;
        let mut b = ul(&[format!(
            "{exchange} {pair} {}: {n} 本を保存しました",
            interval.as_str()
        )]);
        // 前の期間まで取得したら、手数料の行がない期間に今の率を仮に当てる（#90）
        let results: Vec<_> = sync::assume_fees_for_missing(conn, exchange, pair, now())?
            .into_iter()
            .map(|a| (exchange, pair, a))
            .collect();
        b.push_str(&assumed_fees_html(&results));
        Ok(b)
    }

    /// 初回セットアップ（`setup` と同じ）。
    pub(super) fn post_setup(&mut self, f: &Form) -> Result<String> {
        let exchange = supported(f.required("exchange", "取引所")?)?;
        let out_name = config_file_name(f.get("out").unwrap_or("run.local.toml"))?;
        let out = self.out_dir.join(out_name);
        if self.is_db_file(&out) {
            return Err(Error::Invalid(format!(
                "実行設定ファイル {out_name} は、データベース（とそれに付くファイル）と同じです"
            )));
        }
        if out.exists() {
            return Err(Error::Invalid(format!(
                "実行設定ファイル {out_name} は既にあります（上書きしません）。別の名前を入れてください"
            )));
        }
        // まとめて試すときに作る、ほかの戦略の実行設定ファイル（先に確かめる。上書きしない）
        let mut extra: Vec<(String, std::path::PathBuf)> = Vec::new();
        if f.get("try_all").is_some() {
            let stem = out_name.strip_suffix(".toml").unwrap_or(out_name);
            for suffix in ["momentum", "mean_reversion"] {
                let name = config_file_name(&format!("{stem}.{suffix}.toml"))?.to_string();
                let path = self.out_dir.join(&name);
                if self.is_db_file(&path) || path.exists() {
                    return Err(Error::Invalid(format!(
                        "まとめて試すときに作る実行設定ファイル {name} は既にあります（上書きしません）。実行設定ファイルの名前を変えてください"
                    )));
                }
                extra.push((name, path));
            }
        }
        let since = Timestamp::parse(f.required("since", "開始日")?)?;
        let initial = f.get("initial_jpy").unwrap_or(setup::DEFAULT_INITIAL_JPY);
        let initial = parse_dec(initial)
            .map_err(|_| Error::Invalid(format!("元手を数として読めません: {initial}")))?;
        let assets = split_assets(&f.joined("assets").unwrap_or_default());
        let watchlist = f.get("watchlist").unwrap_or("main");
        let mut plan =
            setup::SetupPlan::new(exchange, &assets, watchlist, Vec::new(), since, initial)?;
        plan.benchmarks = match f.get("benchmarks") {
            Some(b) => split_list(b),
            None => setup::default_benchmarks(&plan.assets, &plan.watchlist),
        };
        setup::check_benchmarks(&plan)?;
        let api = self.public.conditions(exchange)?;
        let src = self.public.candles(exchange)?;
        let r = setup::run(self.db.conn(), &api, src.as_ref(), &plan, now())?;
        let mut lines = vec![format!(
            "売買ペア {} 件を登録しました（手数料: 一致 {} 件、新しい行 {} 件）",
            r.sync.instruments,
            r.sync.confirmed,
            r.sync.added.len()
        )];
        lines.extend(sync::report_lines(exchange, &r.sync));
        lines.push(format!(
            "銘柄リスト {} に {} 件を加えました",
            plan.watchlist, r.watchlist_added
        ));
        for (pair, n) in &r.candles {
            lines.push(format!(
                "{exchange} {pair} 1day: {n} 本を保存しました（{}〜{} の前日まで）",
                plan.since.to_jst_date(),
                r.to.to_jst_date()
            ));
        }
        let mut b = ul(&lines);
        if !r.fee_problems.is_empty() {
            let _ = write!(
                b,
                "<h2>実行設定ファイルは作りませんでした</h2><p>期間の中に、手数料を当てられない期間があります。このままではバックテストが止まります。<a href=\"{}\">手数料</a>の画面で行を足してから、もう一度セットアップしてください（登録した条件と取得した足は残っていて、やり直しても重複しません）。</p>{}",
                self.link("fees"),
                ul(&r.fee_problems)
            );
            return Ok(b);
        }
        files::publish_new_file(&out, setup::run_config_toml(&plan, r.to).as_bytes())?;
        let benchmarks: Vec<String> = std::iter::once("hold:BTC".to_string())
            .chain(plan.benchmarks.iter().cloned())
            .map(|b| words::benchmark_name(&b))
            .collect();
        let _ = write!(
            b,
            "<p>実行設定 {} を作りました（戦略は「{} のバイ・アンド・ホールド」、比較基準は {}）。<a href=\"{}\">バックテストのページ</a>で選んで実行できます（コマンドなら <code>crypto-analyzer --db {} backtest --config {}</code>）。</p>",
            esc(&out.shown_short()),
            esc(plan.hold_asset()),
            esc(&benchmarks.join("・")),
            self.link("backtest"),
            esc(&self.db_label),
            esc(out_name)
        );
        if extra.is_empty() {
            b.push_str(&created_files_html(&[&out]));
            return Ok(b);
        }
        // まとめて試す: ほかの戦略の実行設定も作り、3 つを複数パターンの比較として動かす（#79）
        let mut texts = vec![(out_name.to_string(), setup::run_config_toml(&plan, r.to))];
        for ((suffix, text), (name, path)) in
            setup::example_configs(&plan, r.to).into_iter().zip(&extra)
        {
            debug_assert!(name.contains(suffix));
            files::publish_new_file(path, text.as_bytes())?;
            texts.push((name.clone(), text));
        }
        let _ = write!(
            b,
            "<p>ほかの戦略の実行設定 {} も作りました（パラメータは目安の範囲の中央値で、推奨値ではありません）。</p>",
            esc(&extra
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join("・"))
        );
        let mut created = vec![out.as_path()];
        created.extend(extra.iter().map(|(_, p)| p.as_path()));
        b.push_str(&created_files_html(&created));
        b.push_str(&self.start_backtest(texts, &[])?);
        Ok(b)
    }

    /// `p` がデータベースかそれに付くファイル（-wal・-shm・-journal・ロック）か。
    pub(super) fn is_db_file(&self, p: &Path) -> bool {
        let Some(dir) = p.parent().and_then(|d| d.canonicalize().ok()) else {
            return false;
        };
        let Some(name) = p.file_name() else {
            return false;
        };
        let p = dir.join(name);
        ["", "-wal", "-shm", "-journal", ".lock"]
            .iter()
            .any(|suffix| {
                let mut s = self.db_path.as_os_str().to_owned();
                s.push(suffix);
                s == p.as_os_str()
            })
    }
}

/// 銘柄リストの今のメモ（取り込みで消さないように、そのまま渡す）。
fn watchlist_note(conn: &rusqlite::Connection, name: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT note FROM watchlists WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .optional()?
        .flatten())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::catalog::sync::ApiConditions;
    use crate::daemon;
    use crate::domain::Candle;
    use crate::domain::time::DAY_MS;
    use crate::market_data::CandleSource;
    use crate::storage::Db;
    use crate::ui::{PublicApi, Request};
    use rust_decimal::Decimal;

    pub(in crate::ui) fn api() -> ApiConditions {
        ApiConditions {
            exchange: "bitbank".into(),
            name: "bitbank".into(),
            source_url: sync::BITBANK_PAIRS_URL.into(),
            pairs: sync::parse_bitbank_pairs(include_str!(
                "../../tests/fixtures/bitbank_spot_pairs.json"
            ))
            .unwrap(),
        }
    }

    /// 範囲の中で 1 日 1 本の日足を返す取得元。
    pub(in crate::ui) struct FakeCandles;

    impl CandleSource for FakeCandles {
        fn exchange(&self) -> &str {
            "bitbank"
        }
        fn fetch(&self, _pair: &str, _iv: Interval, range: TimeRange) -> Result<Vec<Candle>> {
            let mut out = Vec::new();
            let mut ts = range.from;
            while ts < range.to {
                let p = Decimal::from(1_000_000);
                out.push(Candle {
                    open_time: ts,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: Decimal::ONE,
                });
                ts = ts.plus_ms(DAY_MS);
            }
            Ok(out)
        }
    }

    pub(in crate::ui) struct FakePublic;

    impl PublicApi for FakePublic {
        fn conditions(&self, exchange: &str) -> Result<ApiConditions> {
            assert_eq!(exchange, "bitbank");
            Ok(api())
        }
        fn candles(&self, _exchange: &str) -> Result<Box<dyn CandleSource>> {
            Ok(Box::new(FakeCandles))
        }
    }

    pub(in crate::ui) struct Env {
        pub(in crate::ui) app: App,
        pub(in crate::ui) dir: std::path::PathBuf,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(in crate::ui) fn env(tag: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("ca-test-uic-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = daemon::canonical_path(&dir.join("ui.db")).unwrap();
        let db = Db::open_without_migration(&path).unwrap().unwrap();
        let app = App::new(db, path, "ui.db".into(), 8765, 8001)
            .unwrap()
            .with_public_api(Box::new(FakePublic))
            .with_out_dir(dir.clone());
        Env { app, dir }
    }

    fn enc(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' => {
                    (b as char).to_string()
                }
                b => format!("%{b:02X}"),
            })
            .collect()
    }

    /// 確認値を付けてフォームを送り、状態と本文を返す。
    pub(in crate::ui) fn post(app: &mut App, path: &str, fields: &[(&str, &str)]) -> (u16, String) {
        let mut body = format!("csrf={}", app.csrf);
        for (k, v) in fields {
            body.push_str(&format!("&{}={}", enc(k), enc(v)));
        }
        let url = format!("/{}/{path}", app.token);
        let r = app.handle(&Request {
            method: "POST",
            url: &url,
            host: Some("localhost:8765"),
            origin: Some("http://localhost:8765"),
            body: body.as_bytes(),
        });
        (r.status, String::from_utf8(r.body).unwrap())
    }

    pub(in crate::ui) fn get(app: &mut App, path: &str) -> super::Response {
        let url = format!("/{}/{path}", app.token);
        app.handle(&Request {
            method: "GET",
            url: &url,
            host: Some("localhost:8765"),
            origin: None,
            body: b"",
        })
    }

    /// 時刻によらない条件の写し（取引所・銘柄・売買ペア・手数料の行・銘柄リストの銘柄）。
    fn dump(conn: &rusqlite::Connection) -> Vec<String> {
        let mut out = Vec::new();
        for sql in [
            "SELECT quote(json_array(exchange, name, note)) FROM exchanges",
            "SELECT quote(json_array(asset, name, note)) FROM assets",
            // 公開 API から登録した行のメモには取得した時刻が入るので、メモは比べない
            "SELECT quote(json_array(exchange, pair, base, quote, min_order_qty, qty_step, price_step)) FROM instruments",
            "SELECT quote(json_array(exchange, pair, effective_from, effective_to, maker_rate, taker_rate, fee_currency, source_url, substr(note, 1, 9))) FROM fee_schedules",
            "SELECT quote(json_array(w.name, m.asset, m.added_at, m.removed_at IS NULL)) FROM watchlist_members m JOIN watchlists w USING (watchlist_id)",
            "SELECT quote(json_array(exchange, pair, kind, period_from)) FROM fee_unverified_periods",
        ] {
            let mut stmt = conn.prepare(&format!("{sql} ORDER BY 1")).unwrap();
            for r in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
                out.push(r.unwrap());
            }
        }
        out
    }

    /// 断った送信は、元のページを出し直し、送った値を入れたフォームの直前に理由を置く。
    #[test]
    fn rejected_forms_keep_the_values() {
        let mut e = env("refill");
        let app = &mut e.app;
        let (s, body) = post(
            app,
            "setup",
            &[
                ("exchange", "bitbank"),
                ("assets", "ETH"),
                ("watchlist", "w2"),
                ("benchmarks", "cash"),
                ("since", "not-a-date"),
                ("initial_jpy", "12345"),
                ("out", "run.x.toml"),
            ],
        );
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("<h1>初回セットアップ</h1>"), "{body}");
        assert!(body.contains("id=\"err\""), "{body}");
        assert!(body.contains("入れた値は残っています"), "{body}");
        for v in [
            "name=\"assets\" value=\"ETH\"",
            "value=\"w2\"",
            "value=\"cash\" name=\"benchmarks\"",
            "value=\"not-a-date\"",
            "value=\"12345\"",
            "value=\"run.x.toml\"",
        ] {
            assert!(body.contains(v), "{v}: {body}");
        }
        assert!(!e.dir.join("run.x.toml").exists());
        // ローソク足の取得も、送った値を残す
        let (s, body) = post(
            app,
            "candles/fetch",
            &[
                ("pair", "bitbank:btc_jpy"),
                ("interval", "1day"),
                ("from", "x"),
            ],
        );
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("value=\"x\""), "{body}");
    }

    /// 銘柄・比較基準は、登録済みの銘柄から選べ（チェックボックス・プルダウン）、選んだ値と欄に打った値を
    /// 合わせて受け取る（重なりは 1 つにする）。
    #[test]
    fn pickers_offer_registered_assets_and_join_typed_values() {
        let mut e = env("pick");
        let app = &mut e.app;
        // 登録する前は、カンマ区切りの欄だけ
        let page = String::from_utf8(get(app, "setup").body).unwrap();
        assert!(
            !page.contains("type=\"checkbox\" name=\"assets\""),
            "{page}"
        );
        assert!(page.contains("name=\"assets\" value=\"BTC\""), "{page}");
        // 取引所・銘柄のページは、登録する前は公開 API からの登録を先頭に出す
        let at =
            |page: &str, text: &str| page.find(text).unwrap_or_else(|| panic!("{text}\n{page}"));
        let page = String::from_utf8(get(app, "conditions").body).unwrap();
        assert!(
            at(&page, "<h2>取引所の公開 API から登録する</h2>") < at(&page, "<h2>銘柄リスト</h2>"),
            "{page}"
        );
        assert!(!page.contains("銘柄から選ぶ"), "{page}");
        assert!(page.contains("name=\"watchlist\" value=\"main\""), "{page}");
        let (s, body) = post(app, "sync", &[("exchange", "bitbank")]);
        assert_eq!(s, 200, "{body}");
        let page = String::from_utf8(get(app, "setup").body).unwrap();
        assert!(
            page.contains("name=\"assets\" value=\"BTC\" checked>"),
            "{page}"
        );
        assert!(page.contains("name=\"assets\" value=\"ETH\">"), "{page}");
        assert!(page.contains("そのほかの銘柄"), "{page}");
        let page = String::from_utf8(get(app, "conditions").body).unwrap();
        // 登録した後は、よく使う順に並べ、チェックボックスは 1 か所だけ・畳んで出す（#158）
        assert_eq!(
            page.matches("name=\"assets\" value=\"ETH\">").count(),
            1,
            "{page}"
        );
        let order = [
            "<h2>銘柄リスト</h2>",
            "<h2>銘柄を加える</h2>",
            "銘柄から選ぶ</summary><span class=\"picks\">",
            "<h2>登録済みの売買ペア</h2>",
            "ペア</summary><table>",
            "<h2>取引所の公開 API から登録する</h2>",
        ]
        .map(|t| at(&page, t));
        assert!(order.is_sorted(), "{order:?}\n{page}");

        // チェックした ETH と、欄に打った「eth, btc」を合わせて、ETH・BTC を 1 回ずつ加える
        let (s, body) = post(
            app,
            "watchlist/add",
            &[
                ("watchlist", "w"),
                ("assets", "ETH"),
                ("assets", "eth, btc"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        let members: Vec<String> = app
            .db
            .conn()
            .prepare(
                "SELECT m.asset FROM watchlist_members m JOIN watchlists w USING (watchlist_id)
                 WHERE w.name = 'w' ORDER BY m.asset",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(members, ["BTC", "ETH"]);
        // 何も選ばず、何も打たなければ断る
        let (s, _) = post(app, "watchlist/add", &[("watchlist", "w"), ("assets", "")]);
        assert_eq!(s, 400);

        // 実行設定: 保有する銘柄はプルダウン、比較基準はチェックボックス
        let page = String::from_utf8(get(app, "backtest").body).unwrap();
        assert!(page.contains("<select name=\"asset\">"), "{page}");
        assert!(page.contains("<option value=\"ETH\""), "{page}");
        for v in ["hold:ETH", "equal_weight:w", "cash"] {
            assert!(
                page.contains(&format!("name=\"benchmarks\" value=\"{v}\"")),
                "{v}: {page}"
            );
        }
        assert!(!page.contains("value=\"hold:BTC\""), "{page}");
    }

    /// 画面だけで、取引所・銘柄・銘柄リスト・手数料の履歴を登録でき、コマンドと同じ結果になる。
    #[test]
    fn registers_conditions_like_the_commands() {
        let mut e = env("reg");
        let app = &mut e.app;
        let (s, body) = post(
            app,
            "sync",
            &[("exchange", "bitbank"), ("since", "2024-01-01")],
        );
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("売買ペア"), "{body}");
        let (s, body) = post(
            app,
            "watchlist/add",
            &[("watchlist", "main"), ("assets", "btc, ETH")],
        );
        assert_eq!(s, 200, "{body}");
        let fee = [
            ("exchange", "bitbank"),
            ("pair", "btc_jpy"),
            ("effective_from", "2023-06-01"),
            ("effective_to", "2024-01-01"),
            ("maker_rate", "-0.0002"),
            ("taker_rate", "0.0012"),
            ("source_url", "https://example.com/fee"),
        ];
        let (s, body) = post(app, "fees/add", &fee);
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("足しました"), "{body}");
        // 同じ行をもう一度送ると、直す（増えない）
        let (_, body) = post(app, "fees/add", &fee);
        assert!(body.contains("直しました"), "{body}");

        // コマンドと同じ処理で、もう 1 つのデータベースに登録する
        let cmd = Db::open_in_memory().unwrap();
        let opts = sync::SyncOptions {
            register: true,
            pairs: None,
            unchecked_after_ms: sync::DEFAULT_UNCHECKED_AFTER_MS,
            since: Some(Timestamp::parse("2024-01-01").unwrap()),
        };
        sync::apply(cmd.conn(), &api(), now(), &opts).unwrap();
        sync::add_to_watchlist(cmd.conn(), "main", &["BTC".into(), "ETH".into()]).unwrap();
        import::import_str(
            cmd.conn(),
            r#"
[[fee_schedules]]
exchange = "bitbank"
pair = "btc_jpy"
effective_from = "2023-06-01"
effective_to = "2024-01-01"
maker_rate = "-0.0002"
taker_rate = "0.0012"
source_url = "https://example.com/fee"
"#,
        )
        .unwrap();
        assert_eq!(dump(app.db.conn()), dump(cmd.conn()));

        // 銘柄リストから除外し、加え直す
        let (s, body) = post(
            app,
            "watchlist/remove",
            &[("watchlist", "main"), ("asset", "ETH"), ("reason", "試し")],
        );
        assert_eq!(s, 200, "{body}");
        let conn = app.db.conn();
        let catalog = Catalog::load(conn).unwrap();
        let later = now().plus_ms(1000);
        assert_eq!(
            catalog.watchlist_at("main", later).unwrap(),
            vec!["BTC".to_string()]
        );
        assert!(
            catalog
                .watchlist_at("main", Timestamp::parse("2024-06-01").unwrap())
                .unwrap()
                .contains(&"ETH".to_string()),
            "除外より前の期間には入っている"
        );
        let (s, body) = post(
            app,
            "watchlist/add",
            &[("watchlist", "main"), ("assets", "eth btc")],
        );
        assert_eq!(s, 200, "{body}");
        assert!(
            body.contains("加え直しました") && body.contains("1 件はすでに入っています"),
            "{body}"
        );
        let catalog = Catalog::load(app.db.conn()).unwrap();
        let mut now_members = catalog.watchlist_at("main", now().plus_ms(1000)).unwrap();
        now_members.sort();
        assert_eq!(now_members, vec!["BTC".to_string(), "ETH".to_string()]);

        // 画面に表示される
        for (page, text) in [
            ("conditions", "btc_jpy"),
            ("conditions", "試し"),
            ("fees", "https://example.com/fee"),
            ("fees", "<h2>確かめていない期間</h2>"),
        ] {
            let r = get(app, page);
            assert_eq!(r.status, 200);
            let body = String::from_utf8(r.body).unwrap();
            assert!(body.contains(text), "{page}: {text}\n{body}");
            assert!(body.contains(&format!("name=\"csrf\" value=\"{}\"", app.csrf)));
        }
    }

    #[test]
    fn fetches_candles_and_rejects_bad_input() {
        let mut e = env("fetch");
        let app = &mut e.app;
        // 売買ペアの登録の前は、取得できない
        let (s, body) = post(
            app,
            "candles/fetch",
            &[
                ("pair", "bitbank btc_jpy"),
                ("interval", "1day"),
                ("from", "2024-01-01"),
                ("to", "2024-01-11"),
            ],
        );
        assert_eq!(s, 400, "{body}");
        assert!(body.contains("登録されていません"), "{body}");
        post(app, "sync", &[("exchange", "bitbank")]);
        let (s, body) = post(
            app,
            "candles/fetch",
            &[
                ("pair", "bitbank btc_jpy"),
                ("interval", "1day"),
                ("from", "2024-01-01"),
                ("to", "2024-01-11"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        assert!(body.contains("10 本を保存しました"), "{body}");
        // 手数料の行は今からしかないので、足の最初から今までに今の率を仮に当てる（#90）
        assert!(
            body.contains("bitbank btc_jpy: 手数料の行がない 2024-01-01〜"),
            "{body}"
        );
        assert!(body.contains("を仮に当てました"), "{body}");
        assert!(body.contains("確かめていない期間"), "{body}");
        let fees = String::from_utf8(get(app, "fees").body).unwrap();
        assert!(!fees.contains("直後の行の率を仮に当てる"), "{fees}");
        // 同じ期間をもう一度取得しても、もう行がない期間はないので何も当てない
        let (s, body) = post(
            app,
            "candles/fetch",
            &[
                ("pair", "bitbank btc_jpy"),
                ("interval", "1day"),
                ("from", "2024-01-01"),
                ("to", "2024-01-11"),
            ],
        );
        assert_eq!(s, 200, "{body}");
        assert!(!body.contains("仮に当て"), "{body}");
        let page = String::from_utf8(get(app, "candles").body).unwrap();
        assert!(page.contains("<td>10</td>"), "{page}");
        // 日足は日付だけ、短い足は時刻も出す（日本時間。正確な時刻はマウスを重ねると出る。#162）
        assert!(page.contains(">2024/01/01</span></td>"), "{page}");
        app.db
            .conn()
            .execute_batch(
                "CREATE TEMP TABLE c AS SELECT * FROM candles ORDER BY open_time LIMIT 1;
                 UPDATE c SET interval = '1hour', open_time = 1704067200000;
                 INSERT INTO candles SELECT * FROM c;",
            )
            .unwrap();
        let page = String::from_utf8(get(app, "candles").body).unwrap();
        assert!(
            page.contains("<span title=\"2024-01-01T09:00:00+09:00\">2024/01/01 09:00</span></td>"),
            "{page}"
        );
        assert!(page.contains("時刻は日本時間で"), "{page}");
        // 登録していないペアの手数料・対応していない取引所・入れ忘れ
        let (s, body) = post(
            app,
            "fees/add",
            &[
                ("exchange", "bitbank"),
                ("pair", "xxx_jpy"),
                ("effective_from", "2024-01-01"),
                ("maker_rate", "0"),
                ("taker_rate", "0"),
            ],
        );
        assert_eq!(s, 400);
        assert!(body.contains("xxx_jpy"), "{body}");
        let (s, _) = post(app, "sync", &[("exchange", "other")]);
        assert_eq!(s, 400);
        let (s, body) = post(app, "fees/add", &[("exchange", "bitbank")]);
        assert_eq!(s, 400);
        assert!(body.contains("適用開始を入れてください"), "{body}");
        // HTML に埋め込む値はエスケープする
        let (_, body) = post(
            app,
            "watchlist/remove",
            &[("watchlist", "<b>x</b>"), ("asset", "BTC")],
        );
        assert!(
            body.contains("&lt;b&gt;x&lt;/b&gt;") && !body.contains("<b>x</b>"),
            "{body}"
        );
    }

    /// 画面の初回セットアップは、setup コマンドと同じ実行設定ファイルを作る。
    #[test]
    fn setup_writes_the_same_run_config() {
        let mut e = env("setup");
        let since = now().plus_ms(-20 * DAY_MS).to_jst_date();
        let fields = [
            ("exchange", "bitbank"),
            ("assets", "ETH"),
            ("watchlist", "main"),
            ("benchmarks", "hold:ETH, cash"),
            ("since", since.as_str()),
            ("initial_jpy", "30000"),
            ("out", "run.test.toml"),
        ];
        let (s, body) = post(&mut e.app, "setup", &fields);
        assert_eq!(s, 200, "{body}");
        assert!(
            body.contains("戦略は「ETH のバイ・アンド・ホールド」"),
            "{body}"
        );
        // 作ったファイルを、結果の中で一覧にする
        assert!(body.contains("<h2>作ったファイル</h2>"), "{body}");
        assert!(body.contains("run.test.toml</li>"), "{body}");
        // 結果から、バックテストのページへ進める
        assert!(
            body.contains(&format!("href=\"{}\"", e.app.link("backtest"))),
            "{body}"
        );
        // 既定のファイル名は、まだない名前にする
        let page = String::from_utf8(get(&mut e.app, "setup").body).unwrap();
        assert!(page.contains("value=\"run.local.toml\""), "{page}");
        std::fs::write(e.dir.join("run.local.toml"), "").unwrap();
        let page = String::from_utf8(get(&mut e.app, "setup").body).unwrap();
        assert!(page.contains("value=\"run.local-2.toml\""), "{page}");
        // 押すと作るファイルを、ボタンの近くで名前を挙げて知らせる
        assert!(
            page.contains("「セットアップする」を押すと、次のファイルを"),
            "{page}"
        );
        assert!(
            page.contains("run.local-2.momentum.toml・run.local-2.mean_reversion.toml"),
            "{page}"
        );
        assert!(!page.contains("動作確認用の例"), "{page}");
        let text = std::fs::read_to_string(e.dir.join("run.test.toml")).unwrap();
        // コマンドと同じ処理で作ったもの
        let cmd = Db::open_in_memory().unwrap();
        let mut plan = setup::SetupPlan::new(
            "bitbank",
            &["ETH".into()],
            "main",
            vec!["hold:ETH".into(), "cash".into()],
            Timestamp::parse(&since).unwrap(),
            parse_dec("30000").unwrap(),
        )
        .unwrap();
        setup::check_benchmarks(&plan).unwrap();
        let r = setup::run(cmd.conn(), &api(), &FakeCandles, &plan, now()).unwrap();
        assert_eq!(text, setup::run_config_toml(&plan, r.to));
        assert_eq!(dump(e.app.db.conn()), dump(cmd.conn()));
        // 既にあるファイルは上書きしない
        let (s, body) = post(&mut e.app, "setup", &fields);
        assert_eq!(s, 400);
        assert!(body.contains("既にあります"), "{body}");
        // 比較基準を空にすると既定値
        let mut f2 = fields;
        f2[3] = ("benchmarks", "");
        f2[6] = ("out", "run.default.toml");
        let (s, body) = post(&mut e.app, "setup", &f2);
        assert_eq!(s, 200, "{body}");
        plan.benchmarks = setup::default_benchmarks(&plan.assets, &plan.watchlist);
        let text = std::fs::read_to_string(e.dir.join("run.default.toml")).unwrap();
        assert_eq!(text, setup::run_config_toml(&plan, r.to));
        // 選べない比較基準・ほかの場所のファイル名は断る
        for (k, v) in [
            ("benchmarks", "hold:DOGE"),
            ("out", "../x.toml"),
            ("out", "sub/x.toml"),
            ("out", "x.txt"),
            ("out", ".x.toml"),
        ] {
            let mut f = fields;
            f[6] = ("out", "run.other.toml");
            for item in f.iter_mut() {
                if item.0 == k {
                    item.1 = v;
                }
            }
            let (s, body) = post(&mut e.app, "setup", &f);
            assert_eq!(s, 400, "{k}={v}: {body}");
        }
        assert!(!e.dir.join("run.other.toml").exists());
        assert!(!e.dir.parent().unwrap().join("x.toml").exists());
    }

    #[test]
    fn exports_catalog_as_download() {
        let mut e = env("export");
        post(&mut e.app, "sync", &[("exchange", "bitbank")]);
        post(
            &mut e.app,
            "watchlist/add",
            &[("watchlist", "main"), ("assets", "BTC")],
        );
        let r = get(&mut e.app, "export");
        assert_eq!(r.status, 200);
        let headers = r.headers();
        assert!(headers.iter().any(|(k, v)| *k == "Content-Disposition"
            && v.starts_with("attachment; filename=\"catalog-")));
        assert!(headers.contains(&("Referrer-Policy", "same-origin".to_string())));
        let text = String::from_utf8(r.body).unwrap();
        let other = Db::open_in_memory().unwrap();
        import::import_str(other.conn(), &text).unwrap();
        let n: i64 = other
            .conn()
            .query_row("SELECT COUNT(*) FROM instruments", [], |r| r.get(0))
            .unwrap();
        assert!(n > 0);
    }

    #[test]
    fn config_file_names() {
        assert!(config_file_name("run.local.toml").is_ok());
        for bad in [
            "run.toml/..",
            "a/b.toml",
            "a\\b.toml",
            ".toml",
            ".a.toml",
            "a.toml ",
            "ａ.toml",
            "x.txt",
        ] {
            assert!(config_file_name(bad).is_err(), "{bad}");
        }
    }
}
