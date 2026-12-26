//! 画面の見た目（テーマ・ページの一覧・数字のカード、#138）と「設定」のページ。
//!
//! - 色は CSS の変数にまとめ、`<html data-theme="…">` で暗い・明るいを切り替える。
//!   「Windows の設定に合わせる」は `prefers-color-scheme` で切り替える（スクリプトは使わない）。
//! - グラフ（SVG）は色を直接書かず、クラス（`g`・`ax`・`up`・`dn`・`s0`〜`s9`）で色を当てる。
//! - 選んだテーマは、データベースの隣のファイル（`<データベース>.ui.toml`）に残す。
//!   スキーマは変えない。読めないときは既定（暗い）で表示する。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::files::ShowPath as _;
use crate::{Error, Result};

use super::{App, Form, esc};

/// 画面のテーマ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    /// 暗い表示（既定）
    #[default]
    Dark,
    /// 明るい表示
    Light,
    /// Windows（OS）の設定に合わせる
    System,
}

impl Theme {
    /// すべて（設定のページに並べる順）。
    pub const ALL: [Theme; 3] = [Theme::Dark, Theme::Light, Theme::System];

    /// ファイルとフォームでの名前。
    pub fn key(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::System => "system",
        }
    }

    /// 画面での名前。
    pub fn label(self) -> &'static str {
        match self {
            Theme::Dark => "暗い（既定）",
            Theme::Light => "明るい",
            Theme::System => "Windows の設定に合わせる",
        }
    }

    pub fn from_key(s: &str) -> Option<Theme> {
        Theme::ALL.into_iter().find(|t| t.key() == s)
    }
}

/// 設定を残すファイル（データベースの隣）。
pub fn settings_path(db_path: &Path) -> PathBuf {
    let mut p = db_path.as_os_str().to_os_string();
    p.push(".ui.toml");
    PathBuf::from(p)
}

/// 残したテーマを読む（ファイルがない・読めない・知らない値なら既定）。
pub fn load(path: &Path) -> Theme {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Theme::default();
    };
    text.parse::<toml::Table>()
        .ok()
        .and_then(|t| {
            t.get("theme")
                .and_then(|v| v.as_str())
                .and_then(Theme::from_key)
        })
        .unwrap_or_default()
}

/// テーマを残す。
pub fn save(path: &Path, theme: Theme) -> Result<()> {
    let text = format!(
        "# crypto-analyzer の操作画面の設定（画面の「設定」で変えます）\ntheme = \"{}\"\n",
        theme.key()
    );
    std::fs::write(path, text).map_err(|e| {
        Error::Invalid(format!(
            "設定を保存できません（{}）: {e}",
            path.shown_short()
        ))
    })
}

/// 暗い表示の色。
const DARK: &str = "--bg:#0f141b;--side:#141b24;--card:#161e28;--line:#222c38;--row:#1e2732;--th:#1a222d;--text:#dbe2ea;--muted:#8592a3;\
--accent:#74ead9;--nav-on:#1f2b3a;--input:#0f141b;--input-line:#334152;--pos:#74ead9;--neg:#f0a868;--run:#74ead9;--stop:#ff8a80;\
--notice-bg:#2a2216;--notice-line:#e59a5a;--grid:#1e2732;--axis:#3a4656;--up:#5fb6d9;--dn:#e59a5a;\
--s0:#74ead9;--s1:#b49cf2;--s2:#e59a5a;--s3:#8fd18a;--s4:#5fb6d9;--s5:#f2c14e;--s6:#f28fb1;--s7:#a3b1c2;--s8:#c9a66b;--s9:#7fa7ff;color-scheme:dark;";

/// 明るい表示の色。
const LIGHT: &str = "--bg:#f4f6f9;--side:#ffffff;--card:#ffffff;--line:#e3e7ee;--row:#eef1f5;--th:#f6f8fb;--text:#1c2430;--muted:#6b7584;\
--accent:#1d4f86;--nav-on:#e8f0fa;--input:#ffffff;--input-line:#cfd6e0;--pos:#1d6fb8;--neg:#c2591a;--run:#1b7f3b;--stop:#b3261e;\
--notice-bg:#fff8f0;--notice-line:#f4a261;--grid:#eef1f5;--axis:#b8c0cc;--up:#3d7fc1;--dn:#d9822b;\
--s0:#1d6fb8;--s1:#7a5cc7;--s2:#d9822b;--s3:#2f9e6e;--s4:#0f8a8a;--s5:#b8860b;--s6:#c2407a;--s7:#5f6b7a;--s8:#8b5a2b;--s9:#3f5fd1;color-scheme:light;";

/// 画面の CSS（テーマの色と、並べ方）。
pub fn css() -> String {
    let mut s = format!(
        ":root,[data-theme=light]{{{LIGHT}}}[data-theme=dark]{{{DARK}}}\
         @media (prefers-color-scheme: dark){{[data-theme=system]{{{DARK}}}}}\n"
    );
    s.push_str(LAYOUT);
    for i in 0..10 {
        let _ = write!(
            s,
            "svg .s{i}{{stroke:var(--s{i})}}.swatch.s{i}{{border-top-color:var(--s{i})}}"
        );
    }
    s.push('\n');
    s
}

/// 並べ方と、色を当てる先。
const LAYOUT: &str = r#"* { box-sizing: border-box; }
body { font-family: "Yu Gothic UI", "Segoe UI", system-ui, sans-serif; margin: 0; color: var(--text); background: var(--bg); display: flex; min-height: 100vh; font-size: 15px; line-height: 1.6; }
a { color: var(--accent); }
aside.side { width: 14rem; flex: none; background: var(--side); border-right: 1px solid var(--line); padding: 1rem 0.7rem; display: flex; flex-direction: column; gap: 0.1rem; position: sticky; top: 0; height: 100vh; overflow-y: auto; }
.brand { display: flex; align-items: center; gap: 0.6rem; font-weight: 700; padding: 0 0.5rem 0.8rem; color: var(--text); text-decoration: none; }
.brand img { width: 1.8rem; height: 1.8rem; }
aside nav { display: flex; flex-direction: column; gap: 0.1rem; }
aside nav a { display: block; padding: 0.28rem 0.65rem; line-height: 1.5; border-radius: 0.45rem; color: var(--muted); text-decoration: none; }
aside nav a:hover { color: var(--text); background: var(--nav-on); }
aside nav a[aria-current=page] { color: var(--text); background: var(--nav-on); font-weight: 600; box-shadow: inset 3px 0 var(--accent); }
aside .grp { font-size: 0.72rem; letter-spacing: 0.08em; color: var(--muted); opacity: 0.8; padding: 0.7rem 0.65rem 0.15rem; }
aside .foot { margin-top: auto; padding: 0.8rem 0.5rem 0; border-top: 1px solid var(--line); display: flex; flex-direction: column; gap: 0.5rem; }
aside .foot form { display: inline; border: 0; padding: 0; margin: 0; background: none; }
main { flex: 1; min-width: 0; padding: 1.5rem 2rem; max-width: 100rem; }
h1 { font-size: 1.5rem; margin: 0 0 1rem; }
h2 { font-size: 1.1rem; margin: 1.6rem 0 0.6rem; }
table { border-collapse: collapse; background: var(--card); }
main table { display: block; width: fit-content; max-width: 100%; overflow-x: auto; border: 1px solid var(--line); border-radius: 0.5rem; }
th, td { border-bottom: 1px solid var(--row); padding: 0.4rem 0.7rem; text-align: left; vertical-align: top; }
th { background: var(--th); color: var(--muted); font-weight: 600; font-size: 0.85rem; }
.note { color: var(--muted); font-size: 0.85rem; }
.files-notice { border-left: 4px solid var(--notice-line); background: var(--notice-bg); padding: 0.5rem 0.8rem; border-radius: 0.3rem; }
.running { color: var(--run); font-weight: bold; }
.stopped { color: var(--stop); font-weight: bold; }
.pos { color: var(--pos); }
.neg { color: var(--neg); }
form { background: var(--card); border: 1px solid var(--line); border-radius: 0.5rem; padding: 0.6rem 0.9rem; margin: 0.5rem 0; }
td form { border: 0; padding: 0; margin: 0; background: none; }
input, select, button, textarea { font: inherit; color: var(--text); }
input:not([type=checkbox]):not([type=radio]), select, textarea { background: var(--input); border: 1px solid var(--input-line); border-radius: 0.35rem; padding: 0.2rem 0.4rem; max-width: 100%; }
button { background: var(--nav-on); border: 1px solid var(--input-line); border-radius: 0.4rem; padding: 0.25rem 0.9rem; cursor: pointer; }
button:hover { border-color: var(--accent); }
main p, main li, main dd { overflow-wrap: break-word; }
.wide { overflow-x: auto; }
form > .wide, form > details { margin-bottom: 0.6rem; }
.wide th, .wide td { white-space: nowrap; }
.wide td.memo { white-space: normal; min-width: 10rem; max-width: 24rem; }
a.mark { display: inline-block; font-size: 0.8rem; line-height: 1.4; padding: 0.05rem 0.55rem; border: 1px solid var(--accent); border-radius: 999px; text-decoration: none; white-space: nowrap; }
svg { background: var(--card); border: 1px solid var(--line); border-radius: 0.5rem; max-width: 100%; height: auto; }
.wide > svg { width: 100%; }
svg text { fill: var(--muted); }
svg .g { stroke: var(--grid); }
svg .ax { stroke: var(--axis); }
svg .up { stroke: var(--up); fill: var(--up); }
svg .dn { stroke: var(--dn); fill: var(--dn); }
.legend { list-style: none; padding: 0; display: flex; gap: 0.4rem 1.4rem; flex-wrap: wrap; }
.picks { display: inline-flex; flex-wrap: wrap; gap: 0.2rem 0.9rem; vertical-align: top; }
.swatch { display: inline-block; width: 2rem; vertical-align: middle; margin-right: 0.4rem; border-top-color: var(--muted); }
.kpis { display: grid; grid-template-columns: repeat(auto-fit, minmax(10.5rem, 1fr)); gap: 0.8rem; margin: 1rem 0; }
.kpi { background: var(--card); border: 1px solid var(--line); border-radius: 0.6rem; padding: 0.7rem 0.9rem; }
.kpi .k { font-size: 0.8rem; color: var(--muted); }
.kpi .v { font-size: 1.35rem; font-weight: 700; margin: 0.15rem 0; font-variant-numeric: tabular-nums; }
.kpi .s { font-size: 0.78rem; color: var(--muted); }
fieldset { border: 1px solid var(--line); border-radius: 0.4rem; margin: 0.4rem 0; padding: 0.3rem 0.6rem; min-width: 0; }
legend { font-weight: bold; }
.trial { display: grid; grid-template-columns: minmax(18rem, 28rem) minmax(0, 1fr); gap: 1rem; align-items: start; }
.trial-result { position: sticky; top: 0.5rem; min-width: 0; }
.trial-result h2 { margin-top: 0.4rem; }
@media (max-width: 60rem) { .trial { grid-template-columns: 1fr; } .trial-result { position: static; } }
.glossary dt { font-weight: bold; margin-top: 0.5rem; }
.param { margin: 0.2rem 0 0.4rem; }
.guide { display: block; margin-left: 1rem; }
.glossary dd { margin-left: 1rem; }
.themes label { display: block; margin: 0.3rem 0; }
/* 窓が低いとき（画面の拡大率が大きいときも）。左の列を固定せず本文と一緒に動かし、
   列の中にスクロールバーを出さない。「終了」は一覧のすぐ下に出す（#142） */
@media (max-height: 44rem) {
  aside.side { position: static; height: auto; overflow: visible; }
  aside .foot { margin-top: 0.8rem; }
}
/* 幅の狭い画面（スマホなど、#113）。ページの一覧は上の横にずらせる 1 行にする */
@media (max-width: 40rem) {
  body { display: block; font-size: 15px; }
  aside.side { width: auto; height: auto; position: static; padding: 0.4rem 0.6rem 0; border-right: 0; border-bottom: 1px solid var(--line); }
  .brand { padding: 0.2rem 0; }
  aside nav { flex-direction: row; overflow-x: auto; white-space: nowrap; margin: 0 -0.6rem; padding: 0 0.3rem; }
  aside nav a { display: inline-block; padding: 0.6rem 0.5rem; }
  aside .grp { display: none; }
  aside .foot { flex-direction: row; align-items: center; border-top: 0; padding: 0.3rem 0; }
  main { padding: 0.6rem; }
  th { white-space: nowrap; }
  h1 { font-size: 1.4rem; margin: 0.4rem 0 0.8rem; }
  h2 { font-size: 1.15rem; }
  .wide th:first-child, .wide td:first-child { position: sticky; left: 0; }
  .wide td:first-child { background: var(--card); }
  .wide > svg { max-width: none; width: 40rem; }
  .wide > svg text { font-size: 15px; }
  form { padding: 0.5rem 0.6rem; }
  button, select, input:not([type=checkbox]):not([type=radio]) { min-height: 2.5rem; }
  input[type=checkbox], input[type=radio] { width: 1.2rem; height: 1.2rem; vertical-align: middle; }
  td a, li a { display: inline-block; min-width: 1.5rem; padding: 0.2rem 0; }
}
"#;

/// ページの一覧の 1 つの群（見出しと、そこに入るページの パス・名前・説明）。`None` の見出しは出さない。
/// 説明は、リンクにマウスを重ねたときに出す（title）。
type NavGroup = (
    Option<&'static str>,
    &'static [(&'static str, &'static str, &'static str)],
);

/// ページの一覧。
const NAV: &[NavGroup] = &[
    (
        None,
        &[("", "ホーム", "値動き・最近の実行結果・デモの状態")],
    ),
    (
        Some("始める"),
        &[(
            "setup",
            "初回セットアップ",
            "取引所・銘柄・比較基準・開始日を選び、条件の登録・日足の取得・実行設定ファイルの作成まで。「まとめて試す」で 3 つの戦略を続けて実行して比べる",
        )],
    ),
    (
        Some("確かめる"),
        &[
            (
                "try",
                "試算",
                "期間・銘柄・戦略・パラメータを変えてグラフを更新する。記録しない。残したいものだけ保存する",
            ),
            (
                "search",
                "パラメータを探す",
                "過去のデータで成績の良かった値を、期間をずらしながら探して確かめる。評価分析として記録する",
            ),
            (
                "backtest",
                "バックテスト",
                "実行設定ファイルの作成、実行、比較・リスクの表とグラフ",
            ),
            ("runs", "実行結果", "記録したバックテストの実行の一覧"),
        ],
    ),
    (
        Some("条件"),
        &[
            (
                "conditions",
                "取引所・銘柄",
                "銘柄リスト、登録済みの売買ペア、公開 API からの登録",
            ),
            (
                "fees",
                "手数料",
                "今の手数料、対応が必要な期間・確かめていない期間、行の追加と履歴",
            ),
            ("candles", "ローソク足", "取得と、保存済みの足の一覧"),
            (
                "export",
                "条件ファイルに書き出す",
                "登録済みの条件を、取り込める TOML として書き出す",
            ),
        ],
    ),
    (
        Some("その他"),
        &[("settings", "設定", "画面の見た目・データベース・閲覧ツール")],
    ),
];

/// 数字のカード（見出し・値・補足・値の色のクラス）。
pub struct Kpi {
    pub label: &'static str,
    pub value: String,
    pub sub: String,
    pub class: &'static str,
}

/// 数字のカードを並べる。
pub fn kpis_html(items: &[Kpi]) -> String {
    let mut s = String::from("<div class=\"kpis\">");
    for k in items {
        let _ = write!(
            s,
            "<div class=\"kpi\"><div class=\"k\">{}</div><div class=\"v {}\">{}</div><div class=\"s\">{}</div></div>",
            esc(k.label),
            k.class,
            esc(&k.value),
            esc(&k.sub)
        );
    }
    s.push_str("</div>");
    s
}

/// 円の表示（1 円未満を丸め、3 桁ごとに区切る）。`signed` なら正の値に `+` を付ける。
pub fn yen(v: rust_decimal::Decimal, signed: bool) -> String {
    let v = v.round_dp(0);
    let digits = v.abs().trunc().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    let sign = if v.is_sign_negative() && !v.is_zero() {
        "-"
    } else if signed && !v.is_zero() {
        "+"
    } else {
        ""
    };
    format!("{sign}{out} 円")
}

/// 割合の表示（小数第 1 位まで）。`signed` なら正の値に `+` を付ける。
pub fn pct(v: rust_decimal::Decimal, signed: bool) -> String {
    let r = (v * rust_decimal::Decimal::ONE_HUNDRED).round_dp(1);
    let sign = if signed && r.is_sign_positive() && !r.is_zero() {
        "+"
    } else {
        ""
    };
    format!("{sign}{r}%")
}

/// 符号で値の色を決める（上回った・増えたら `pos`、下回った・減ったら `neg`）。
pub fn sign_class(s: &str) -> &'static str {
    let t = s.trim();
    if t.starts_with('-') || t.starts_with('−') {
        "neg"
    } else if t.starts_with('+') {
        "pos"
    } else {
        ""
    }
}

impl App {
    /// 左の列（ロゴ・ページの一覧・終了）。今のページに `aria-current` を付ける。
    pub(super) fn side_html(&self, title: &str, quit: &str) -> String {
        let mut s = format!(
            "<aside class=\"side\"><a class=\"brand\" href=\"{}\"><img src=\"{}\" alt=\"\">crypto-analyzer</a><nav aria-label=\"画面\">",
            self.link(""),
            self.link("icon.svg")
        );
        for (group, items) in NAV {
            if let Some(g) = group {
                let _ = write!(s, "<div class=\"grp\">{g}</div>");
            }
            for (path, label, desc) in *items {
                let current = if *label == title {
                    " aria-current=\"page\""
                } else {
                    ""
                };
                let _ = write!(
                    s,
                    "<a href=\"{}\" title=\"{}\"{current}>{label}</a>",
                    self.link(path),
                    esc(desc)
                );
            }
        }
        s.push_str("</nav>");
        if !quit.is_empty() {
            let _ = write!(s, "<div class=\"foot\">{quit}</div>");
        }
        s.push_str("</aside>");
        s
    }

    /// 「設定」のページ（画面の見た目・データベース・閲覧ツール）。`host` は閲覧ツールへのリンクに使う。
    pub(super) fn settings_page(&self, host: &str) -> Result<String> {
        let mut radios = String::from("<fieldset class=\"themes\"><legend>テーマ</legend>");
        for t in Theme::ALL {
            let checked = if t == self.theme { " checked" } else { "" };
            let _ = write!(
                radios,
                "<label><input type=\"radio\" name=\"theme\" value=\"{}\"{checked}> {}</label>",
                t.key(),
                esc(t.label())
            );
        }
        radios.push_str("</fieldset>");
        let version = self.db.schema_version()?.unwrap_or(0);
        // 閲覧ツールへのリンク（合言葉を含まない URL。同じ名前の別のポート）
        let name = host.rsplit_once(':').map_or(host, |(n, _)| n);
        let viewer = format!("http://{}:{}/", name, self.viewer_port);
        Ok(format!(
            "<h2>画面の見た目</h2>{}<p class=\"note\">選んだテーマは、データベースの隣のファイル（{}）に残し、次に起動したときも使います。「Windows の設定に合わせる」は、Windows の「アプリ モード」の暗い・明るいに合わせます。</p>\
             <h2>データベース</h2><p>{}（スキーマ v{version}）</p>\
             <h2>記録を見る</h2><p><a href=\"{v}\" rel=\"noreferrer\">閲覧ツール（{v}）</a></p>\
             <p class=\"note\">閲覧ツール（Datasette）は別に起動します（docs/viewer.md）。起動していなければ開けません。</p>",
            self.form("settings", &radios, "保存する"),
            esc(&settings_path(&self.db_path).shown_short()),
            esc(&self.db_label),
            v = esc(&viewer)
        ))
    }

    /// 「設定」の保存。
    pub(super) fn post_settings(&mut self, form: &Form) -> Result<String> {
        let key = form.required("theme", "テーマ")?;
        let theme = Theme::from_key(key)
            .ok_or_else(|| Error::Invalid(format!("知らないテーマです: {key}")))?;
        save(&settings_path(&self.db_path), theme)?;
        self.theme = theme;
        Ok(format!(
            "<p>テーマを「{}」にしました。</p>",
            esc(theme.label())
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_is_read_back_and_unknown_values_fall_back_to_dark() {
        let dir = std::env::temp_dir().join(format!("ca-test-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = settings_path(&dir.join("x.db"));
        assert!(p.to_string_lossy().ends_with("x.db.ui.toml"));
        assert_eq!(load(&p), Theme::Dark, "ファイルがなければ既定");
        save(&p, Theme::Light).unwrap();
        assert_eq!(load(&p), Theme::Light);
        std::fs::write(&p, "theme = \"pink\"\n").unwrap();
        assert_eq!(load(&p), Theme::Dark);
        std::fs::write(&p, "not toml [").unwrap();
        assert_eq!(load(&p), Theme::Dark);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn css_switches_colors_by_theme() {
        let c = css();
        assert!(c.contains("[data-theme=dark]{--bg:#0f141b"));
        assert!(c.contains("prefers-color-scheme: dark){[data-theme=system]{--bg:#0f141b"));
        assert!(c.contains("svg .s9{stroke:var(--s9)}"));
    }

    #[test]
    fn yen_and_pct_are_grouped_and_signed() {
        use rust_decimal::Decimal;
        assert_eq!(yen(Decimal::new(11843204, 1), false), "1,184,320 円");
        assert_eq!(yen(Decimal::from(-61000), true), "-61,000 円");
        assert_eq!(yen(Decimal::from(500), true), "+500 円");
        assert_eq!(yen(Decimal::ZERO, true), "0 円");
        assert_eq!(pct(Decimal::new(1844, 4), true), "+18.4%");
        assert_eq!(pct(Decimal::new(-35, 3), true), "-3.5%");
    }

    #[test]
    fn sign_class_follows_the_sign() {
        assert_eq!(sign_class("+3.2%"), "pos");
        assert_eq!(sign_class("-1,000"), "neg");
        assert_eq!(sign_class("0%"), "");
    }
}
