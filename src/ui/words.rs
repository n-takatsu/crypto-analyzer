//! 画面に出す用語（日本語の名前と説明、#79）。
//!
//! 投資に詳しくない人にも分かるように、画面では戦略・パラメータ・比較基準を日本語で示す。投資で使われている
//! カタカナの専門用語（バイ・アンド・ホールド、モメンタム、スリッページなど）はそのまま使い、直訳の造語は
//! 使わない。実行設定ファイルのキー（`hold`・`lookback` など）は英語のまま変えない（コマンドと同じ書き方）。

use std::fmt::Write as _;

use super::esc;

/// 戦略の名前（画面に出す分）。知らない名前はそのまま。
pub(super) fn strategy_name(s: &str) -> String {
    match s {
        "hold" => "バイ・アンド・ホールド".into(),
        "momentum_rotation" => "モメンタム・ローテーション".into(),
        "mean_reversion" => "平均回帰（逆張り）".into(),
        "ma_cross" => "移動平均のクロス".into(),
        "breakout" => "高値の更新（ブレイクアウト）".into(),
        "ts_momentum" => "時系列モメンタム".into(),
        "rsi_reversion" => "RSI の逆張り".into(),
        "bollinger_reversion" => "ボリンジャーバンドの逆張り".into(),
        "accumulate" => "積立".into(),
        "phased" => "段階の切替".into(),
        "set:candidates" => "複数パターンの比較".into(),
        _ if s.starts_with("grid:") => {
            format!("パラメータ総当たり（{}）", strategy_name(&s[5..]))
        }
        _ if s.starts_with("wf:") => format!("評価分析（{}）", strategy_name(&s[3..])),
        _ => s.into(),
    }
}

/// 比較基準の名前（画面に出す分）。知らない書き方はそのまま。
pub(super) fn benchmark_name(b: &str) -> String {
    if let Some(a) = b.strip_prefix("hold:") {
        format!("{a} をバイ・アンド・ホールド")
    } else if let Some(w) = b.strip_prefix("equal_weight:") {
        format!("銘柄リスト {w} を均等にバイ・アンド・ホールド")
    } else if b == "cash" {
        "現金のまま".into()
    } else {
        b.into()
    }
}

/// 足の間隔の名前（`1day` → 日足 など）。知らない書き方はそのまま。
pub(super) fn interval_name(i: &str) -> String {
    match i {
        "1day" => "日足".into(),
        _ => match i.split_once("min").or_else(|| i.split_once("hour")) {
            Some((n, "")) if i.ends_with("min") => format!("{n} 分足"),
            Some((n, "")) => format!("{n} 時間足"),
            _ => i.into(),
        },
    }
}

/// パラメータの欄の名前（実行設定ファイルのキー → 画面の名前）。
pub(super) fn param_label(key: &str) -> &'static str {
    match key {
        "asset" => "保有する銘柄",
        "lookback" => "判定期間（足の本数）",
        "switch_threshold" => "乗り換えの閾値",
        "min_return" => "待機の基準（騰落率）",
        "cost_aware" => "売買コストを閾値に上乗せする",
        "entry_drop" => "買いの基準（下落率）",
        "max_hold_bars" => "最長の保有期間（足の本数）",
        "short_window" => "短期の移動平均（足の本数）",
        "long_window" => "長期の移動平均（足の本数）",
        "entry_window" => "買い: 高値を見る本数",
        "exit_window" => "売り: 安値を見る本数",
        "entry_level" => "買いの水準（RSI）",
        "exit_level" => "売りの水準（RSI）",
        "band_width" => "バンドの幅（標準偏差の倍数）",
        "half_spread_rate" => "スプレッド（片側）",
        "slippage_rate" => "スリッページ",
        "delist_slippage_rate" => "上場廃止時のスリッページ",
        _ => "",
    }
}

/// 欄の入力の目安（`setup::PARAM_GUIDES`）の案内。目安がなければ空。
pub(super) fn guide_hint(key: &str) -> String {
    let parts: Vec<String> = crate::setup::PARAM_GUIDES
        .iter()
        .filter(|g| g.key == key)
        .map(|g| {
            let short = match g.strategy {
                "momentum_rotation" => "モメンタム",
                "mean_reversion" => "平均回帰",
                "ma_cross" => "移動平均",
                "breakout" => "高値の更新",
                "ts_momentum" => "時系列モメンタム",
                "rsi_reversion" => "RSI",
                "bollinger_reversion" => "ボリンジャー",
                s => s,
            };
            format!(
                "{short} {}〜{}（中央値 {}。{}）",
                g.low, g.high, g.mid, g.meaning
            )
        })
        .collect();
    if parts.is_empty() {
        return String::new();
    }
    format!(
        "<span class=\"note guide\">目安: {}</span>",
        esc(&parts.join("／"))
    )
}

/// 値と表示を分けた `<option>` の並び。
pub(super) fn labeled_options(items: &[(&str, String)], selected: Option<&str>) -> String {
    let mut s = String::new();
    for (value, label) in items {
        let sel = if Some(*value) == selected {
            " selected"
        } else {
            ""
        };
        let _ = write!(
            s,
            "<option value=\"{}\"{sel}>{}</option>",
            esc(value),
            esc(label)
        );
    }
    s
}

/// 画面で選べる戦略の `<option>`（表示は日本語）。
pub(super) fn strategy_options(strategies: &[&str], selected: Option<&str>) -> String {
    let items: Vec<(&str, String)> = strategies.iter().map(|s| (*s, strategy_name(s))).collect();
    labeled_options(&items, selected)
}

/// 用語の説明（名前, 説明）。
const GLOSSARY: &[(&str, &str)] = &[
    (
        "バイ・アンド・ホールド",
        "1 つの銘柄を最初に買い、期間の終わりまで持ち続けます。ほかの戦略と比べる基準になります。",
    ),
    (
        "モメンタム・ローテーション",
        "判定期間の値上がり率がいちばん高い銘柄を持ちます。持っている銘柄との差が乗り換えの閾値以上になったら乗り換えます。どの銘柄の値上がり率も待機の基準以下なら、売って現金で待ちます。",
    ),
    (
        "平均回帰（逆張り）",
        "現金で待っている間は、判定期間に買いの基準以上に値下がりした銘柄のうち、いちばん下げた銘柄を買います。値段が判定期間の平均まで戻ったら売ります。最長の保有期間を過ぎても戻らなければ売ります。",
    ),
    (
        "移動平均のクロス・高値の更新・時系列モメンタム・RSI の逆張り・ボリンジャーバンドの逆張り",
        "銘柄ごとに買う条件と売る条件を決めて動く、よく比べられる単純な型です。持っている間は、その銘柄が売る条件に当たるまで持ち続けます（ほかの銘柄に乗り換えません）。現金で待っているときは、買う条件に当たる銘柄のうち、順張り（移動平均のクロス・高値の更新・時系列モメンタム）は勢いのいちばん強い銘柄を、逆張り（RSI・ボリンジャーバンド）はいちばん売られた銘柄を買います。",
    ),
    (
        "移動平均のクロス",
        "短期の移動平均（直近の短い本数の終値の平均）が長期の移動平均より上なら持ち、下になったら売ります（順張り）。",
    ),
    (
        "高値の更新（ブレイクアウト）",
        "終値が、その前の「買い: 高値を見る本数」の間の最高値を超えたら買い、その前の「売り: 安値を見る本数」の間の最安値を割ったら売ります（順張り）。",
    ),
    (
        "時系列モメンタム",
        "判定期間の値上がり率が待機の基準より高ければ持ち、基準以下になったら売ります（順張り）。モメンタム・ローテーションと違い、ほかの銘柄が強くなっても乗り換えません。",
    ),
    (
        "RSI の逆張り",
        "RSI は、判定期間の値上がり幅と値下がり幅の釣り合いを 0〜100 で表した値で、小さいほど売られています（値上がり幅と値下がり幅の単純平均で求めます）。RSI が買いの水準以下なら買い、売りの水準以上に戻ったら売ります。",
    ),
    (
        "ボリンジャーバンドの逆張り",
        "判定期間の終値の平均と標準偏差（ばらつき）を求め、終値が「平均 − バンドの幅 × 標準偏差」以下に下がったら買い、平均まで戻ったら売ります。",
    ),
    (
        "ローソク足・日足",
        "一定の期間ごとの始値・高値・安値・終値をまとめたものです。日足は 1 日ごとの足で、1 本 = 1 日です。",
    ),
    (
        "判定期間（足の本数）",
        "値上がり率や平均を計算するのに使う足の数です。日足なら 14 で「14 日前と比べる」という意味です。",
    ),
    (
        "乗り換えの閾値",
        "乗り換えに必要な値上がり率の差です。0.04 なら 4 ポイント差、0.10 なら 10 ポイント差です（4 と書くと 400 ポイント差になり、ほとんど乗り換えません）。",
    ),
    (
        "待機の基準（騰落率）",
        "いちばん高い値上がり率がこの値以下なら、現金で待ちます。0 なら「どの銘柄も値下がりしているとき」です。",
    ),
    (
        "売買コストを閾値に上乗せする",
        "乗り換えるときの手数料とスプレッドの分だけ、乗り換えの閾値を高くします。",
    ),
    (
        "買いの基準（下落率）",
        "判定期間にこの割合以上値下がりした銘柄を買う候補にします。0.10 なら 10% 以上の下落です。",
    ),
    (
        "最長の保有期間（足の本数）",
        "平均まで戻らなくても、買ってからこの本数がたったら売ります。0 なら上限なしです。",
    ),
    (
        "スプレッド（片側）",
        "買値と売値の差の半分です。売買のたびに、その分だけ不利な値段で約定したとみなします。0.0005 なら 0.05% です。",
    ),
    (
        "スリッページ",
        "注文してから約定するまでに値段がずれる分の見積もりです。損益に必ず含めます。",
    ),
    (
        "上場廃止時のスリッページ",
        "銘柄が上場廃止になって売るときに、値段がずれる分の見積もりです。",
    ),
    (
        "比較基準",
        "同じ元手で、ある銘柄を持ち続けた場合（バイ・アンド・ホールド）、銘柄リストの銘柄を均等に持ち続けた場合、現金のままだった場合の評価額です。グラフでは破線で示します。",
    ),
    (
        "元手・評価額",
        "元手は最初に用意した円の金額です。評価額は、その時点の保有を円に換算した金額です。",
    ),
    (
        "過剰な当てはめ（オーバーフィッティング）",
        "同じ期間のデータでパラメータを何度も変えて良い結果を探すと、その期間にだけ合った値になりやすくなります。別の期間でも確かめてください（「パラメータを探す」の評価分析）。",
    ),
    (
        "最大下落率（最大ドローダウン）",
        "期間中に評価額が、それまでの最高値からいちばん大きく下がった割合です。0.30 なら、最高値から 30% 下がった時点があったという意味です。",
    ),
    (
        "評価分析（ウォークフォワード）",
        "期間を「探索用の期間」と直後の「確認用の期間」に分け、探索用の期間で成績の良かった値を選び、確認用の期間でその値の成績を見ます。これを期間をずらして繰り返し、選んだ値が別の期間でも通用したかを確かめます。最後に、直近の探索用の期間で選んだ値を推定として示します。",
    ),
    (
        "探索用の期間・確認用の期間",
        "探索用の期間は値を選ぶのに使う期間、確認用の期間は選んだ値を確かめる、その直後の期間です。値を選ぶときに確認用の期間のデータは使いません。探索用の期間でだけ成績が良く、確認用の期間で落ちる値は、その期間に偶然合っただけのことがあります。",
    ),
];

/// 用語の説明（開いて読む形）。
pub(super) fn glossary_html() -> String {
    let mut s = String::from("<details class=\"glossary\"><summary>用語の説明</summary><dl>");
    for (term, text) in GLOSSARY {
        let _ = write!(s, "<dt>{}</dt><dd>{}</dd>", esc(term), esc(text));
    }
    s.push_str("<dt>入力の目安</dt><dd>パラメータの欄の横に出す範囲は、日足で使う前提の目安です。本ツールの例が使う値（移動平均のクロスなど 5 つの型は、解説でよく例に挙げられる値）の前後で、数日〜数週間の値動きを見る範囲にしています。市場の常識として決まった値ではなく、適した値は銘柄・期間・足の間隔で変わります。初回セットアップの「まとめて試す」と試算の初めの値は、この範囲の中央値です。推奨値ではありません。良し悪しは、総当たり（grid）と評価分析（evaluate）で、別の期間でも確かめてください。</dd>");
    s.push_str("</dl><p class=\"note\">本ツールは投資助言を行いません。画面に出す値は検証用の参考値です。</p></details>");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_japanese_and_unknown_names_stay() {
        assert_eq!(strategy_name("hold"), "バイ・アンド・ホールド");
        assert_eq!(
            strategy_name("grid:momentum_rotation"),
            "パラメータ総当たり（モメンタム・ローテーション）"
        );
        assert_eq!(strategy_name("other"), "other");
        assert_eq!(benchmark_name("hold:ETH"), "ETH をバイ・アンド・ホールド");
        assert_eq!(
            benchmark_name("equal_weight:main"),
            "銘柄リスト main を均等にバイ・アンド・ホールド"
        );
        assert_eq!(benchmark_name("cash"), "現金のまま");
        assert_eq!(param_label("lookback"), "判定期間（足の本数）");
        assert_eq!(interval_name("1day"), "日足");
        assert_eq!(interval_name("15min"), "15 分足");
        assert_eq!(interval_name("4hour"), "4 時間足");
        assert_eq!(interval_name("1week"), "1week");
        let o = strategy_options(&["hold"], Some("hold"));
        assert_eq!(
            o,
            "<option value=\"hold\" selected>バイ・アンド・ホールド</option>"
        );
        assert!(glossary_html().contains("<dt>乗り換えの閾値</dt>"));
        assert!(glossary_html().contains("入力の目安"));
        let h = guide_hint("lookback");
        assert!(h.contains("モメンタム 7〜21（中央値 14。"), "{h}");
        assert!(h.contains("平均回帰 3〜11（中央値 7。"), "{h}");
        assert_eq!(guide_hint("asset"), "");
    }
}
