//! 初回セットアップ（#54）。
//!
//! 取引所・銘柄・比較基準・いつからのデータを使うかを受け取り、データベースの用意から、
//! 公開 API での条件の登録（`catalog sync` と同じ処理）、銘柄リストの作成、日足の取得、
//! 実行設定ファイルの中身の作成までを続けて行う。対話式の `setup` コマンドと、操作画面（#56）の
//! 初回セットアップの両方から呼ぶ。
//!
//! 作る実行設定は「保有し続ける」（`hold`）戦略で、比較の起点にするためのもの。保有する銘柄は、
//! BTC 以外で最初に選んだ銘柄（BTC だけなら BTC。BTC の保有は比較基準 `hold:BTC` に常に入るため）。
//! ほかの戦略は `examples/run.*.example.toml` を参照して書き換える（本ツールは戦略を推奨しない）。

use rusqlite::Connection;
use rust_decimal::Decimal;

use crate::catalog::Catalog;
use crate::catalog::sync::{self, ApiConditions, ApiPair, SyncReport};
use crate::domain::{Interval, TimeRange, Timestamp, fmt_dec};
use crate::market_data::CandleSource;
use crate::storage::candles::store_refreshed_candles;
use crate::{Error, Result};

/// 比較基準 `hold:BTC` は常に含まれるので、BTC は必ず登録する。
pub const REQUIRED_ASSET: &str = "BTC";
/// 初回セットアップで取得するローソク足の間隔（ほかの間隔は `fetch` で取得する）。
pub const INTERVAL: Interval = Interval::Day1;
/// 元手の既定値（docs/design.md「戦略の方針」の想定）。
pub const DEFAULT_INITIAL_JPY: &str = "50000";

/// 初回セットアップで決めること。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupPlan {
    pub exchange: String,
    /// 銘柄（`BTC` など）。BTC を含む（[`SetupPlan::new`] が足す）。
    pub assets: Vec<String>,
    /// 作る銘柄リストの名前。
    pub watchlist: String,
    /// 比較基準（`hold:BTC` は常に含まれるので書かない）。
    pub benchmarks: Vec<String>,
    /// この日からのローソク足を取得し、手数料はこの日から変わっていないとみなす（`catalog sync --since`）。
    pub since: Timestamp,
    pub initial_jpy: Decimal,
}

impl SetupPlan {
    /// 作る実行設定の「保有し続ける」戦略の銘柄。BTC 以外で最初に選んだ銘柄で、BTC だけなら BTC
    /// （BTC の保有は比較基準 `hold:BTC` に常に入るので、ほかの銘柄を選んだなら、その銘柄と比べる）。
    pub fn hold_asset(&self) -> &str {
        self.assets
            .iter()
            .find(|a| a.as_str() != REQUIRED_ASSET)
            .map_or(REQUIRED_ASSET, String::as_str)
    }

    /// 銘柄を大文字にそろえ、重複を除き、BTC がなければ先頭に足す。
    pub fn new(
        exchange: &str,
        assets: &[String],
        watchlist: &str,
        benchmarks: Vec<String>,
        since: Timestamp,
        initial_jpy: Decimal,
    ) -> Result<Self> {
        let mut list: Vec<String> = Vec::new();
        for a in std::iter::once(REQUIRED_ASSET.to_string()).chain(assets.iter().cloned()) {
            let a = a.trim().to_uppercase();
            if a.is_empty() {
                continue;
            }
            if !list.contains(&a) {
                list.push(a);
            }
        }
        if watchlist.trim().is_empty() {
            return Err(Error::Invalid("銘柄リストの名前を指定してください".into()));
        }
        if initial_jpy <= Decimal::ZERO {
            return Err(Error::Invalid("元手は 0 より大きくしてください".into()));
        }
        Ok(SetupPlan {
            exchange: exchange.trim().to_string(),
            assets: list,
            watchlist: watchlist.trim().to_string(),
            benchmarks,
            since: since.jst_day_start(),
            initial_jpy,
        })
    }
}

/// 銘柄に合わせた比較基準の候補（`hold:BTC` は常に含まれるので除く）。BTC 以外の銘柄の保有、
/// 銘柄が 2 つ以上なら銘柄リストの均等保有、現金。
pub fn default_benchmarks(assets: &[String], watchlist: &str) -> Vec<String> {
    let mut b: Vec<String> = assets
        .iter()
        .filter(|a| a.as_str() != REQUIRED_ASSET)
        .map(|a| format!("hold:{a}"))
        .collect();
    if assets.len() > 1 {
        b.push(format!("equal_weight:{watchlist}"));
    }
    b.push("cash".into());
    b
}

/// 比較基準が、このセットアップで用意するデータで計算できるかを確かめる（取得しない銘柄の保有や、
/// 作らない銘柄リストの均等保有を書くと、バックテストで初めて失敗するため）。
pub fn check_benchmarks(plan: &SetupPlan) -> Result<()> {
    for b in &plan.benchmarks {
        let ok = if let Some(a) = b.strip_prefix("hold:") {
            plan.assets.iter().any(|x| x.eq_ignore_ascii_case(a))
        } else if let Some(w) = b.strip_prefix("equal_weight:") {
            w == plan.watchlist
        } else {
            b == "cash"
        };
        if !ok {
            return Err(Error::Invalid(format!(
                "比較基準 {b} は使えません（hold:<選んだ銘柄>・equal_weight:{}・cash から選んでください）",
                plan.watchlist
            )));
        }
    }
    Ok(())
}

/// 公開 API で取得した売買ペアのうち、銘柄 `asset` の JPY 建てのペア。
pub fn pair_for<'a>(api: &'a ApiConditions, asset: &str) -> Option<&'a ApiPair> {
    api.pairs
        .iter()
        .find(|p| p.base.eq_ignore_ascii_case(asset))
}

/// 銘柄リスト `name` に入ったことのある銘柄（なければ `None`）。除外した銘柄は「（除外済み）」を付ける
/// （バックテストは期間の中の時点ごとの銘柄を読むので、除外済みの銘柄も入ることがある）。
fn watchlist_members(conn: &Connection, name: &str) -> Result<Option<Vec<String>>> {
    use rusqlite::OptionalExtension;
    let id: Option<i64> = conn
        .query_row(
            "SELECT watchlist_id FROM watchlists WHERE name = ?1",
            [name],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(None) };
    let mut stmt = conn.prepare(
        "SELECT asset, MAX(removed_at IS NOT NULL) FROM watchlist_members
         WHERE watchlist_id = ?1 GROUP BY asset ORDER BY asset",
    )?;
    let members = stmt
        .query_map([id], |r| {
            let (a, removed): (String, bool) = (r.get(0)?, r.get(1)?);
            Ok(if removed {
                format!("{a}（除外済み）")
            } else {
                a
            })
        })?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(Some(members))
}

/// 初回セットアップの結果。
#[derive(Debug)]
pub struct SetupReport {
    pub sync: SyncReport,
    /// 銘柄リストに加えた銘柄の数。
    pub watchlist_added: usize,
    /// 売買ペアごとに保存したローソク足の本数。
    pub candles: Vec<(String, usize)>,
    /// 取得した期間の終わり（今日の JST 0 時。形成中の足は取得しない）。
    pub to: Timestamp,
    /// 期間の中で、手数料を当てられない期間（行がない期間と、改定日が分からない期間）。
    /// 空でなければ、そのままではバックテストが止まる。
    pub fee_problems: Vec<String>,
}

/// 初回セットアップを行う。`api` は `plan.exchange` の公開 API から取得した条件、`candles` は
/// 同じ取引所のローソク足の取得元。`now` は条件を確かめた時刻として記録する。
///
/// 条件の登録と銘柄リストの作成を先に確定し、その後にローソク足を取得する。ローソク足の取得に
/// 失敗しても、やり直せば同じ結果になる（条件の登録・銘柄リスト・足の保存は、重ねても重複しない）。
pub fn run(
    conn: &Connection,
    api: &ApiConditions,
    candles: &dyn CandleSource,
    plan: &SetupPlan,
    now: Timestamp,
) -> Result<SetupReport> {
    if api.exchange != plan.exchange || candles.exchange() != plan.exchange {
        return Err(Error::Invalid(format!(
            "取引所が合いません（指定 {}、公開 API {}、ローソク足 {}）",
            plan.exchange,
            api.exchange,
            candles.exchange()
        )));
    }
    check_benchmarks(plan)?;
    let to = now.jst_day_start();
    let range = TimeRange::new(plan.since, to).map_err(|_| {
        Error::Invalid(format!(
            "開始日 {} は、今日（{}）より前の日にしてください",
            plan.since.to_jst_date(),
            to.to_jst_date()
        ))
    })?;
    let mut pairs = Vec::new();
    for a in &plan.assets {
        let p = pair_for(api, a).ok_or_else(|| {
            Error::NotFound(format!(
                "{} の公開 API に、{a} の JPY 建ての売買ペアがありません",
                plan.exchange
            ))
        })?;
        // 登録済みのデータベースでも、今売買できないペアは選ばせない（新しいデータベースと同じ扱い）
        if !p.enabled {
            return Err(Error::Invalid(format!(
                "{a}（{}）は、{} で今は売買できない状態です",
                p.pair, plan.exchange
            )));
        }
        pairs.push(p.pair.clone());
    }
    // 既にある銘柄リストに別の銘柄が入っていれば、均等保有の比較基準に取得しない銘柄が混ざるので止める
    if let Some(members) = watchlist_members(conn, &plan.watchlist)? {
        let mut want = plan.assets.clone();
        want.sort();
        if members != want {
            return Err(Error::Invalid(format!(
                "銘柄リスト {} はすでにあり、選んだ銘柄（{}）と違う銘柄（{}）が入っています。別の名前を指定してください",
                plan.watchlist,
                plan.assets.join(", "),
                if members.is_empty() {
                    "なし".to_string()
                } else {
                    members.join(", ")
                }
            )));
        }
    }
    let opts = sync::SyncOptions {
        register: true,
        pairs: Some(pairs.clone()),
        since: Some(plan.since),
        ..sync::SyncOptions::default()
    };
    let report = sync::apply(conn, api, now, &opts)?;
    // 売買できない状態などで登録しなかったペアがあれば、銘柄リストに入れる前に止める
    for (a, pair) in plan.assets.iter().zip(&pairs) {
        let registered: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM instruments WHERE exchange = ?1 AND pair = ?2",
            rusqlite::params![plan.exchange, pair],
            |r| r.get(0),
        )?;
        if !registered {
            return Err(Error::Invalid(format!(
                "{a}（{pair}）を登録できませんでした: {}",
                report.skipped.join("、")
            )));
        }
    }
    let watchlist_added = sync::add_to_watchlist(conn, &plan.watchlist, &plan.assets)?;
    // 足をすべて取得してから、1 つのトランザクションで保存する。確定した足だけを保存し（取引所の日足の
    // 区切りが JST の 0 時でなくても、形成中の足を残さない）、ほかの保存元の確定した足（import-csv で
    // 取り込んだ足など）は置き換えない
    let source = format!("{}_public", plan.exchange);
    let mut batch = Vec::new();
    for pair in &pairs {
        let mut got = candles.fetch(pair, INTERVAL, range)?;
        got.retain(|c| c.close_time(INTERVAL) <= now);
        // 作る実行設定の期間（`to` まで）の中で確定する足がなければ、バックテストできない
        if !got.iter().any(|c| c.close_time(INTERVAL) <= to) {
            return Err(Error::Invalid(format!(
                "{pair} の日足で、{}〜{} の間に確定したものがありません。開始日をもっと前にしてください",
                plan.since.to_jst_date(),
                to.to_jst_date()
            )));
        }
        batch.push((pair.clone(), got));
    }
    store_refreshed_candles(conn, &plan.exchange, INTERVAL, &batch, &source, now)?;
    let saved = batch.iter().map(|(p, c)| (p.clone(), c.len())).collect();

    // 期間の中で手数料を当てられない時点があれば知らせる（行は自動では補わない）
    let catalog = Catalog::load(conn)?;
    let mut fee_problems = Vec::new();
    // バックテストは期間の終わりの時刻も判断に使うので、終わりの時刻まで含めて確かめる
    let check_to = to.plus_ms(1);
    for pair in &pairs {
        for (f, t) in catalog.missing_fee_periods(&plan.exchange, pair, plan.since, check_to) {
            fee_problems.push(format!(
                "{pair}: 手数料の行がない期間 {}〜{}",
                f.to_jst_string(),
                t.to_jst_string()
            ));
        }
        for u in
            catalog.unverified_fee_periods(Some(&plan.exchange), Some(pair), plan.since, check_to)
        {
            if u.blocks() {
                fee_problems.push(format!(
                    "{pair}: 手数料の改定日が分からない期間 {}〜{}",
                    u.from.to_jst_string(),
                    u.to.to_jst_string()
                ));
            }
        }
    }
    Ok(SetupReport {
        sync: report,
        watchlist_added,
        candles: saved,
        to,
        fee_problems,
    })
}

/// 戦略のパラメータの入力の目安（#79）。日足で使う前提の範囲で、`mid` は範囲の中央値。
///
/// 根拠: 本ツールの例（`examples/run.*.example.toml`・`examples/grid.momentum.example.toml`）が使う値の前後
/// （#130 の戦略は、解説でよく例に挙げられる値の前後）で、日足で数日〜数週間の値動きを見る範囲。市場の常識として決まった値ではなく、適した値は銘柄・期間・足の間隔で
/// 変わる。推奨値ではない（本ツールは投資助言を行わない）。利用者のデータでの良し悪しは、総当たり（`grid`）と
/// 評価分析（`evaluate`）で確かめる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParamGuide {
    /// 戦略（`momentum_rotation` など）
    pub strategy: &'static str,
    /// 実行設定ファイルのキー
    pub key: &'static str,
    pub low: &'static str,
    pub high: &'static str,
    /// 範囲の中央値（まとめて試す・試算の初めの値）
    pub mid: &'static str,
    /// 値の読み方（画面の案内に添える）
    pub meaning: &'static str,
}

/// パラメータの入力の目安の一覧（[`ParamGuide`]）。
pub const PARAM_GUIDES: [ParamGuide; 17] = [
    ParamGuide {
        strategy: "momentum_rotation",
        key: "lookback",
        low: "7",
        high: "21",
        mid: "14",
        meaning: "日足なら 1〜3 週間前の終値と比べる",
    },
    ParamGuide {
        strategy: "momentum_rotation",
        key: "switch_threshold",
        low: "0.05",
        high: "0.15",
        mid: "0.10",
        meaning: "5〜15 ポイント差で乗り換える",
    },
    ParamGuide {
        strategy: "momentum_rotation",
        key: "min_return",
        low: "-0.05",
        high: "0.05",
        mid: "0",
        meaning: "0 なら、どの銘柄も値下がりしているときに現金で待つ",
    },
    ParamGuide {
        strategy: "mean_reversion",
        key: "lookback",
        low: "3",
        high: "11",
        mid: "7",
        meaning: "日足なら数日〜1 週間半前と比べ、その間の平均に戻ったら売る",
    },
    ParamGuide {
        strategy: "mean_reversion",
        key: "entry_drop",
        low: "0.05",
        high: "0.15",
        mid: "0.10",
        meaning: "5〜15% 下げた銘柄を買う候補にする",
    },
    ParamGuide {
        strategy: "mean_reversion",
        key: "max_hold_bars",
        low: "7",
        high: "21",
        mid: "14",
        meaning: "日足なら 1〜3 週間で売る",
    },
    // 以下は #130 の戦略。よく例に挙げられる値（移動平均の 5・25 日、RSI の 14 本・30・70、
    // ボリンジャーバンドの 20 本・2 倍など）の前後
    ParamGuide {
        strategy: "ma_cross",
        key: "short_window",
        low: "3",
        high: "11",
        mid: "7",
        meaning: "日足なら 3〜11 日の平均を短期とする",
    },
    ParamGuide {
        strategy: "ma_cross",
        key: "long_window",
        low: "20",
        high: "40",
        mid: "30",
        meaning: "日足なら 3〜6 週間の平均を長期とする",
    },
    ParamGuide {
        strategy: "breakout",
        key: "entry_window",
        low: "10",
        high: "30",
        mid: "20",
        meaning: "日足なら 2〜4 週間の最高値を超えたら買う",
    },
    ParamGuide {
        strategy: "breakout",
        key: "exit_window",
        low: "5",
        high: "15",
        mid: "10",
        meaning: "日足なら 1〜2 週間の最安値を割ったら売る",
    },
    ParamGuide {
        strategy: "ts_momentum",
        key: "lookback",
        low: "14",
        high: "42",
        mid: "28",
        meaning: "日足なら 2〜6 週間前の終値と比べる",
    },
    ParamGuide {
        strategy: "ts_momentum",
        key: "min_return",
        low: "-0.05",
        high: "0.05",
        mid: "0",
        meaning: "0 なら、値下がりしている銘柄は持たない",
    },
    ParamGuide {
        strategy: "rsi_reversion",
        key: "lookback",
        low: "7",
        high: "21",
        mid: "14",
        meaning: "日足なら 1〜3 週間の値動きで RSI を求める",
    },
    ParamGuide {
        strategy: "rsi_reversion",
        key: "entry_level",
        low: "20",
        high: "40",
        mid: "30",
        meaning: "RSI がこの値以下で買う",
    },
    ParamGuide {
        strategy: "rsi_reversion",
        key: "exit_level",
        low: "50",
        high: "70",
        mid: "60",
        meaning: "RSI がこの値以上で売る",
    },
    ParamGuide {
        strategy: "bollinger_reversion",
        key: "lookback",
        low: "10",
        high: "30",
        mid: "20",
        meaning: "日足なら 2〜4 週間の平均と標準偏差",
    },
    ParamGuide {
        strategy: "bollinger_reversion",
        key: "band_width",
        low: "1.5",
        high: "2.5",
        mid: "2.0",
        meaning: "平均から標準偏差の 1.5〜2.5 倍下で買う",
    },
];

/// 戦略とキーの目安。
pub fn param_guide(strategy: &str, key: &str) -> Option<&'static ParamGuide> {
    PARAM_GUIDES
        .iter()
        .find(|g| g.strategy == strategy && g.key == key)
}

/// 戦略のパラメータの中央値（目安の順）。
pub fn param_mids(strategy: &str) -> Vec<(&'static str, &'static str)> {
    PARAM_GUIDES
        .iter()
        .filter(|g| g.strategy == strategy)
        .map(|g| (g.key, g.mid))
        .collect()
}

/// まとめて試すときの、ほかの戦略の実行設定（ファイル名の後ろに付ける名前, 中身）。#79
///
/// [`run_config_toml`] と同じ条件で、`[strategy]` だけを替える。パラメータは
/// [`PARAM_GUIDES`] の目安の範囲の中央値で、推奨値ではない（本ツールは投資助言を行わない）。
pub fn example_configs(plan: &SetupPlan, to: Timestamp) -> Vec<(&'static str, String)> {
    let hold_note = [
        "# 戦略は「保有し続ける」（hold。銘柄は BTC 以外で最初に選んだもの）で、比較の起点にするためのもの。ほかの戦略を試すときは",
        "# examples/run.*.example.toml を参照して [strategy] を書き換える（本ツールは戦略を推奨しない）。",
    ]
    .join("\n");
    let base = run_config_toml(plan, to).replace(
        &hold_note,
        "# setup の「まとめて試す」で作った、バイ・アンド・ホールドと比べるための実行設定。",
    );
    let examples: [(&str, &str, &str, &[&str]); 2] = [
        (
            "momentum",
            "momentum_rotation",
            "モメンタム・ローテーション",
            &["cost_aware = true  # 乗り換えの売買コストを閾値に上乗せする"],
        ),
        (
            "mean_reversion",
            "mean_reversion",
            "平均回帰（逆張り）",
            &[
                "# hold_basis = \"decisions\"  # 最長の保有期間を判断の回数で数える（既定は時間で数える）",
            ],
        ),
    ];
    let start = base.find("\n[strategy]\n").expect("[strategy] がある") + 1;
    let end = start + base[start..].find("\n\n").expect("[strategy] の終わり") + 1;
    examples
        .into_iter()
        .map(|(suffix, name, label, extra)| {
            let mut lines = vec![format!("name = \"{name}\"")];
            for g in PARAM_GUIDES.iter().filter(|g| g.strategy == name) {
                // 整数のキーは数で、ほかは 10 進の文字列で書く
                let value = if g.mid.contains('.') || g.key == "min_return" {
                    format!("\"{}\"", g.mid)
                } else {
                    g.mid.to_string()
                };
                lines.push(format!(
                    "{} = {value}  # 目安 {}〜{} の中央値（{}）",
                    g.key, g.low, g.high, g.meaning
                ));
            }
            lines.extend(extra.iter().map(|l| l.to_string()));
            let body = format!(
                "{}[strategy]\n# 戦略は「{label}」。パラメータは日足での目安の範囲の中央値で、推奨値ではない（本ツールは投資助言を行わない）。\n{}\n{}",
                &base[..start],
                lines.join("\n"),
                &base[end..]
            );
            (suffix, body)
        })
        .collect()
}

/// 実行設定ファイル（`backtest --config` に渡す TOML）の中身を作る。期間は `plan.since` から `to` まで。
pub fn run_config_toml(plan: &SetupPlan, to: Timestamp) -> String {
    // TOML の文字列として書く（引用符・逆斜線・改行・制御文字も読み戻せるように）
    let quote = |s: &str| toml::Value::String(s.to_string()).to_string();
    let benchmarks: Vec<String> = plan.benchmarks.iter().map(|b| quote(b)).collect();
    format!(
        r#"# crypto-analyzer setup で作った実行設定（{made}）。
#
#   crypto-analyzer backtest --config <このファイル>
#
# 戦略は「保有し続ける」（hold。銘柄は BTC 以外で最初に選んだもの）で、比較の起点にするためのもの。ほかの戦略を試すときは
# examples/run.*.example.toml を参照して [strategy] を書き換える（本ツールは戦略を推奨しない）。

[run]
exchange = {exchange}
interval = "{interval}"
from = "{from}"          # 判断時刻の範囲。YYYY-MM-DD は JST の 0 時
to = "{to}"
watchlist = {watchlist}
initial_jpy = "{initial}"
benchmarks = [{benchmarks}]   # hold:BTC は常に含まれる

[strategy]
name = "hold"
asset = {asset}

[fees]
mode = "historical"          # fee_schedules の履歴どおり

# スプレッドと滑りの見積もり。値は動作確認用の例で、book-stats で記録した板から見積もり直せる。
[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"
"#,
        made = to.to_jst_date(),
        exchange = quote(&plan.exchange),
        interval = INTERVAL.as_str(),
        from = plan.since.to_jst_date(),
        to = to.to_jst_date(),
        watchlist = quote(&plan.watchlist),
        initial = fmt_dec(plan.initial_jpy),
        benchmarks = benchmarks.join(", "),
        asset = quote(plan.hold_asset()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::config::RunFile;
    use crate::domain::time::DAY_MS;
    use crate::domain::{Candle, dec};
    use crate::engine::run_backtest;
    use crate::storage::Db;

    fn t(s: &str) -> Timestamp {
        Timestamp::parse(s).unwrap()
    }

    fn bitbank() -> ApiConditions {
        ApiConditions {
            exchange: "bitbank".into(),
            name: "bitbank".into(),
            source_url: sync::BITBANK_PAIRS_URL.into(),
            pairs: sync::parse_bitbank_pairs(include_str!(
                "../tests/fixtures/bitbank_spot_pairs.json"
            ))
            .unwrap(),
        }
    }

    /// 日足を、範囲の中で 1 日 1 本返す取得元（価格は日ごとに少しずつ上がる）。
    struct FakeCandles;

    impl CandleSource for FakeCandles {
        fn exchange(&self) -> &str {
            "bitbank"
        }
        fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
            assert_eq!(interval, Interval::Day1);
            let base = if pair == "btc_jpy" {
                10_000_000
            } else {
                500_000
            };
            let mut out = Vec::new();
            let mut ts = range.from;
            let mut i = 0i64;
            while ts < range.to {
                let p = Decimal::from(base + i * 1000);
                out.push(Candle {
                    open_time: ts,
                    open: p,
                    high: p,
                    low: p,
                    close: p,
                    volume: Decimal::ONE,
                });
                ts = ts.plus_ms(DAY_MS);
                i += 1;
            }
            Ok(out)
        }
    }

    fn plan(assets: &[&str]) -> SetupPlan {
        let assets: Vec<String> = assets.iter().map(|s| s.to_string()).collect();
        let p = SetupPlan::new(
            "bitbank",
            &assets,
            "main",
            Vec::new(),
            t("2026-01-01"),
            dec("50000"),
        )
        .unwrap();
        SetupPlan {
            benchmarks: default_benchmarks(&p.assets, &p.watchlist),
            ..p
        }
    }

    #[test]
    fn plan_always_includes_btc_and_dedups() {
        let p = plan(&["eth", "ETH", " "]);
        assert_eq!(p.assets, ["BTC", "ETH"]);
        assert_eq!(p.benchmarks, ["hold:ETH", "equal_weight:main", "cash"]);
        assert_eq!(plan(&[]).benchmarks, ["cash"]);
        // 保有する銘柄は、BTC 以外で最初に選んだ銘柄（BTC だけなら BTC）
        assert_eq!(p.hold_asset(), "ETH");
        assert_eq!(plan(&["xrp", "btc", "eth"]).hold_asset(), "XRP");
        assert_eq!(plan(&["btc"]).hold_asset(), "BTC");
        assert_eq!(plan(&[]).hold_asset(), "BTC");
        assert!(run_config_toml(&p, t("2026-02-01")).contains("asset = \"ETH\""));
        assert!(SetupPlan::new("bitbank", &[], "", vec![], t("2026-01-01"), dec("1")).is_err());
        assert!(SetupPlan::new("bitbank", &[], "m", vec![], t("2026-01-01"), dec("0")).is_err());
    }

    #[test]
    fn jst_day_start_and_date() {
        let now = t("2026-03-01T08:30:00+09:00");
        assert_eq!(now.jst_day_start(), t("2026-03-01"));
        assert_eq!(
            t("2026-03-01T23:59:00+09:00").jst_day_start(),
            t("2026-03-01")
        );
        assert_eq!(now.to_jst_date(), "2026-03-01");
    }

    #[test]
    fn setup_makes_a_database_ready_for_a_backtest() {
        let db = Db::open_in_memory().unwrap();
        let p = plan(&["ETH"]);
        let now = t("2026-03-01T08:30:00+09:00");
        let r = run(db.conn(), &bitbank(), &FakeCandles, &p, now).unwrap();
        assert_eq!(r.sync.instruments, 2);
        assert_eq!(r.watchlist_added, 2);
        // 2026-01-01 から今日（2026-03-01）の前日まで。形成中の今日の足は取らない
        assert_eq!(
            r.candles,
            [("btc_jpy".to_string(), 59), ("eth_jpy".to_string(), 59)]
        );
        assert_eq!(r.to, t("2026-03-01"));

        // 作った実行設定で、そのままバックテストを実行できる
        let text = run_config_toml(&p, r.to);
        let file = RunFile::parse(&text).unwrap();
        let cfg = file.to_run_config(None).unwrap();
        let mut strategy = file.build_strategy().unwrap();
        let catalog = Catalog::load(db.conn()).unwrap();
        let res = run_backtest(&db, &catalog, strategy.as_mut(), &cfg).unwrap();
        assert!(res.ticks > 0);

        // 目安の中央値は範囲のちょうど真ん中で、まとめて試すときの値に使う（#79）
        for g in PARAM_GUIDES {
            let (lo, hi, mid) = (dec(g.low), dec(g.high), dec(g.mid));
            assert!(lo < hi, "{g:?}");
            assert_eq!((lo + hi) / Decimal::TWO, mid, "{g:?}");
        }
        assert_eq!(param_guide("mean_reversion", "lookback").unwrap().mid, "7");
        assert_eq!(
            param_mids("momentum_rotation"),
            [
                ("lookback", "14"),
                ("switch_threshold", "0.10"),
                ("min_return", "0")
            ]
        );
        // まとめて試すときのほかの戦略も、同じ条件でそのまま実行できる（#79）
        let examples = example_configs(&p, r.to);
        assert_eq!(
            examples.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            ["momentum", "mean_reversion"]
        );
        for ((_, ex), name) in examples.iter().zip(["momentum_rotation", "mean_reversion"]) {
            assert!(ex.contains("推奨値ではない"), "{ex}");
            assert!(ex.contains("の中央値"), "{ex}");
            assert!(!ex.contains("保有し続ける"), "{ex}");
            let f = RunFile::parse(ex).unwrap();
            let c = f.to_run_config(None).unwrap();
            assert_eq!((c.range, &c.watchlist), (cfg.range, &cfg.watchlist));
            let mut st = f.build_strategy().unwrap();
            assert_eq!(st.name(), name);
            assert!(run_backtest(&db, &catalog, st.as_mut(), &c).unwrap().ticks > 0);
        }

        // やり直しても重複しない
        let r2 = run(db.conn(), &bitbank(), &FakeCandles, &p, now).unwrap();
        assert_eq!(r2.watchlist_added, 0);
        assert!(r2.sync.added.is_empty());
    }

    /// 日足の区切りが JST の 9 時（UTC の 0 時）の取得元。最後の足は、今日の 9 時に確定する。
    struct UtcDayCandles;

    impl CandleSource for UtcDayCandles {
        fn exchange(&self) -> &str {
            "bitbank"
        }
        fn fetch(&self, pair: &str, interval: Interval, range: TimeRange) -> Result<Vec<Candle>> {
            let shifted = TimeRange::new(
                range.from.plus_ms(9 * 3_600_000),
                range.to.plus_ms(9 * 3_600_000),
            )?;
            let mut v = FakeCandles.fetch(pair, interval, shifted)?;
            v.retain(|c| range.contains(c.open_time));
            Ok(v)
        }
    }

    #[test]
    fn only_closed_candles_are_saved_and_other_sources_are_kept() {
        let db = Db::open_in_memory().unwrap();
        // 先に CSV で取り込んだ確定済みの足
        db.conn()
            .execute_batch(
                "INSERT INTO exchanges (exchange, name) VALUES ('bitbank', 'bitbank');
                 INSERT INTO assets (asset) VALUES ('BTC');
                 INSERT INTO instruments (exchange, pair, base) VALUES ('bitbank', 'btc_jpy', 'BTC');",
            )
            .unwrap();
        let csv = Candle {
            open_time: t("2026-01-10T09:00:00+09:00"),
            open: dec("1"),
            high: dec("1"),
            low: dec("1"),
            close: dec("1"),
            volume: dec("1"),
        };
        crate::storage::candles::upsert_candles(
            db.conn(),
            "bitbank",
            "btc_jpy",
            Interval::Day1,
            std::slice::from_ref(&csv),
            "csv",
            t("2026-02-01"),
        )
        .unwrap();
        // 今は 8 時半なので、昨日の 9 時に始まった足はまだ形成中
        let now = t("2026-03-01T08:30:00+09:00");
        let r = run(db.conn(), &bitbank(), &UtcDayCandles, &plan(&[]), now).unwrap();
        let last: i64 = db
            .conn()
            .query_row(
                "SELECT MAX(open_time) FROM candles WHERE pair = 'btc_jpy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(Timestamp(last), t("2026-02-27T09:00:00+09:00"));
        assert_eq!(r.candles, [("btc_jpy".to_string(), 58)]);
        let source: String = db
            .conn()
            .query_row(
                "SELECT source FROM candles WHERE pair = 'btc_jpy' AND open_time = ?1",
                [csv.open_time.ms()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(source, "csv");
    }

    #[test]
    fn fee_gaps_in_the_period_are_reported() {
        let db = Db::open_in_memory().unwrap();
        // 開始日より後から始まる行がすでにある（--since では既存の行を覆わない）
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[exchanges]]
exchange = "bitbank"
name = "bitbank"
[[assets]]
asset = "BTC"
[[instruments]]
exchange = "bitbank"
pair = "btc_jpy"
base = "BTC"
[[fee_schedules]]
exchange = "bitbank"
pair = "btc_jpy"
effective_from = "2026-02-01"
maker_rate = "0"
taker_rate = "0.001"
"#,
        )
        .unwrap();
        let r = run(
            db.conn(),
            &bitbank(),
            &FakeCandles,
            &plan(&[]),
            t("2026-03-01T10:00:00+09:00"),
        )
        .unwrap();
        assert_eq!(r.fee_problems.len(), 1, "{:?}", r.fee_problems);
        assert!(r.fee_problems[0].contains("btc_jpy"));
    }

    #[test]
    fn an_existing_watchlist_with_other_assets_is_rejected() {
        let db = Db::open_in_memory().unwrap();
        let now = t("2026-03-01T10:00:00+09:00");
        run(db.conn(), &bitbank(), &FakeCandles, &plan(&["ETH"]), now).unwrap();
        // 同じ銘柄ならやり直せる。違う銘柄なら、均等保有に取得しない銘柄が混ざるので止める
        run(db.conn(), &bitbank(), &FakeCandles, &plan(&["eth"]), now).unwrap();
        let e = run(db.conn(), &bitbank(), &FakeCandles, &plan(&[]), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("main"), "{e}");
    }

    #[test]
    fn a_disabled_pair_is_rejected_even_if_registered() {
        let db = Db::open_in_memory().unwrap();
        let now = t("2026-03-01T10:00:00+09:00");
        run(db.conn(), &bitbank(), &FakeCandles, &plan(&["ETH"]), now).unwrap();
        let mut api = bitbank();
        for p in &mut api.pairs {
            if p.pair == "eth_jpy" {
                p.enabled = false;
            }
        }
        let e = run(db.conn(), &api, &FakeCandles, &plan(&["ETH"]), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("eth_jpy"), "{e}");
    }

    #[test]
    fn names_are_written_as_toml_strings() {
        let name = "long term \"a\"\\b\nc";
        let p = SetupPlan {
            watchlist: name.into(),
            benchmarks: vec![format!("equal_weight:{name}"), "cash".into()],
            ..plan(&[])
        };
        let text = run_config_toml(&p, t("2026-03-01"));
        let v: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(v["run"]["watchlist"].as_str(), Some(name));
        assert_eq!(
            v["run"]["benchmarks"][0].as_str(),
            Some(format!("equal_weight:{name}").as_str())
        );
        assert!(check_benchmarks(&p).is_ok());
    }

    #[test]
    fn no_closed_candle_in_the_period_is_rejected() {
        let db = Db::open_in_memory().unwrap();
        // 開始日が昨日で、日足の区切りが JST の 9 時。今は 8 時半なので、期間の中で確定した足がない
        let p = SetupPlan {
            since: t("2026-02-28"),
            ..plan(&[])
        };
        let e = run(
            db.conn(),
            &bitbank(),
            &UtcDayCandles,
            &p,
            t("2026-03-01T08:30:00+09:00"),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("開始日をもっと前"), "{e}");
    }

    #[test]
    fn a_watchlist_with_a_removed_member_is_rejected() {
        let db = Db::open_in_memory().unwrap();
        let now = t("2026-03-01T10:00:00+09:00");
        run(db.conn(), &bitbank(), &FakeCandles, &plan(&["ETH"]), now).unwrap();
        // ETH を除外した銘柄リストは、期間の中では ETH を含むことがあるので使わない
        db.conn()
            .execute(
                "UPDATE watchlist_members SET removed_at = 1 WHERE asset = 'ETH'",
                [],
            )
            .unwrap();
        let e = run(db.conn(), &bitbank(), &FakeCandles, &plan(&[]), now)
            .unwrap_err()
            .to_string();
        assert!(e.contains("除外済み"), "{e}");
    }

    #[test]
    fn setup_rejects_unknown_assets_and_bad_dates() {
        let db = Db::open_in_memory().unwrap();
        let e = run(
            db.conn(),
            &bitbank(),
            &FakeCandles,
            &plan(&["DOGE"]),
            t("2026-03-01"),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("DOGE"), "{e}");
        let p = SetupPlan {
            since: t("2026-03-01"),
            ..plan(&[])
        };
        let e = run(
            db.conn(),
            &bitbank(),
            &FakeCandles,
            &p,
            t("2026-03-01T10:00:00+09:00"),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("今日"), "{e}");
        for bad in ["hold:XRP", "equal_weight:other", "dca:first_day"] {
            let p = SetupPlan {
                benchmarks: vec![bad.into()],
                ..plan(&["ETH"])
            };
            assert!(
                run(db.conn(), &bitbank(), &FakeCandles, &p, t("2026-03-01")).is_err(),
                "{bad}"
            );
        }
    }
}
