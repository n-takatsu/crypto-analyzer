//! 評価分析（ウォークフォワード、#20）の結合テスト（ネットワークを使わない合成データ）。
//!
//! 取引所 `ex`・手数料・価格・係数はテスト用の架空の値であり、実在の条件や推奨値ではない。

use std::collections::HashMap;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::config::{RunFile, proposed_config};
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec};
use crypto_analyzer::engine::walk_forward::{
    Criterion, WalkForwardSpec, data_range, run_walk_forward, select,
};
use crypto_analyzer::engine::{ExecModel, FeeMode, RunConfig, run_backtest};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::report;
use crypto_analyzer::report::walk_forward::walk_forward_report;
use crypto_analyzer::storage::{Db, candles::upsert_candles};
use crypto_analyzer::strategy::StrategyParams;
use crypto_analyzer::strategy::momentum::MomentumParams;

const DAY: i64 = 86_400_000;

const CATALOG: &str = r#"
[[exchanges]]
exchange = "ex"
name = "Test exchange"

[[assets]]
asset = "BTC"
[[assets]]
asset = "ETH"

[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.0001"
qty_step = "0.0001"

[[instruments]]
exchange = "ex"
pair = "eth_jpy"
base = "ETH"
min_order_qty = "0.001"
qty_step = "0.001"

[[fee_schedules]]
exchange = "ex"
effective_from = "2023-01-01"
maker_rate = "0"
taker_rate = "0.001"

[[watchlists]]
name = "main"
members = [
  { asset = "BTC", added_at = "2023-01-01" },
  { asset = "ETH", added_at = "2023-01-01" },
]
"#;

/// 2024-01-01 から日足を `n` 本作る。日次の変化率は `rate(i)`。
fn candles(start: &str, n: i64, rate: impl Fn(i64) -> &'static str) -> Vec<Candle> {
    let t0 = Timestamp::parse("2024-01-01T00:00:00Z").unwrap();
    let mut p = dec(start);
    (0..n)
        .map(|i| {
            let g = Decimal::ONE + dec(rate(i));
            let open = p;
            let close = (p * g).round_dp(2);
            p = close;
            Candle {
                open_time: t0.plus_ms(i * DAY),
                open,
                high: open.max(close),
                low: open.min(close),
                close,
                volume: dec("1"),
            }
        })
        .collect()
}

/// BTC と ETH が交互に上がる（20 日ごとに入れ替わる）日足。`after` 以降の足は `bump` 倍にする
/// （その時刻より後のデータを変えても、前の判断が変わらないことを確かめる）。
fn setup(eth_days: i64, after: Option<(Timestamp, &str)>) -> (Db, Catalog) {
    setup_with(eth_days, |c| {
        if let Some((t, k)) = after
            && c.open_time >= t
        {
            let k = dec(k);
            c.open *= k;
            c.high *= k;
            c.low *= k;
            c.close *= k;
        }
    })
}

/// `setup` と同じ日足を作り、各足を `edit` で書き換える。
fn setup_with(eth_days: i64, edit: impl Fn(&mut Candle)) -> (Db, Catalog) {
    let db = Db::open_in_memory().unwrap();
    import::import_str(db.conn(), CATALOG).unwrap();
    let up = |i: i64| if (i / 20) % 2 == 0 { "0.01" } else { "-0.005" };
    let down = |i: i64| if (i / 20) % 2 == 0 { "-0.005" } else { "0.012" };
    for (pair, start, n, cs) in [
        ("btc_jpy", "10000000", 150, candles("10000000", 150, up)),
        (
            "eth_jpy",
            "400000",
            eth_days,
            candles("400000", eth_days, down),
        ),
    ] {
        let _ = (start, n);
        let cs: Vec<Candle> = cs
            .into_iter()
            .map(|mut c| {
                edit(&mut c);
                c
            })
            .collect();
        upsert_candles(
            db.conn(),
            "ex",
            pair,
            Interval::Day1,
            &cs,
            "test",
            Timestamp(0),
        )
        .unwrap();
    }
    let catalog = Catalog::load(db.conn()).unwrap();
    (db, catalog)
}

fn config() -> RunConfig {
    RunConfig {
        exchange: "ex".into(),
        interval: Interval::Day1,
        range: TimeRange::new(
            Timestamp::parse("2024-01-15").unwrap(),
            Timestamp::parse("2024-05-25").unwrap(),
        )
        .unwrap(),
        watchlist: "main".into(),
        initial_jpy: dec("50000"),
        fee: FeeMode::Historical { fee_exchange: None },
        exec_model: ExecModel {
            default: PriceModel {
                half_spread_rate: dec("0.0005"),
                slippage_rate: dec("0.0005"),
            },
            per_pair: HashMap::new(),
            delist_slippage_rate: dec("0.02"),
        },
        sweep: None,
        yield_cfg: None,
        benchmarks: vec![],
        split_role: None,
        note: None,
        code_version: None,
        unsupported: vec![],
        parent_run_id: None,
        event_rule: None,
        anomaly_rule: None,
        tax: None,
        scenario: None,
        deposits: Vec::new(),
    }
}

fn momentum(lookback: usize, th: &str) -> StrategyParams {
    StrategyParams::Momentum(MomentumParams {
        lookback,
        switch_threshold: dec(th),
        min_return: dec("0"),
        cost_aware: true,
    })
}

fn spec(criterion: Criterion) -> WalkForwardSpec {
    WalkForwardSpec {
        combos: vec![
            momentum(3, "0.02"),
            momentum(10, "0.02"),
            momentum(5, "0.2"),
        ],
        range: TimeRange::new(
            Timestamp::parse("2024-01-15").unwrap(),
            Timestamp::parse("2024-05-15").unwrap(),
        )
        .unwrap(),
        train_days: 40,
        test_days: 20,
        step_days: 20,
        criterion,
        max_drawdown: None,
    }
}

/// 窓ごとに探索用の期間の全組み合わせを実行し、その成績だけで選ぶ。確認用の期間でも全組み合わせを
/// 実行して組み合わせごとのばらつきを出し、最後に直近の探索用の期間で選んだ係数を提案する。
#[test]
fn runs_every_window_and_selects_from_the_training_results() {
    let (db, catalog) = setup(150, None);
    let sp = spec(Criterion::Return);
    let windows = sp.windows().unwrap();
    // 1/15〜2/24→3/15、… 4/4〜5/14→… のうち確認用が 5/15 までに収まるもの ＋ 提案の窓
    let wf = windows.iter().filter(|w| w.test.is_some()).count();
    assert_eq!(wf, 4);
    let parent = run_walk_forward(&db, &catalog, &config(), &sp).unwrap();
    let n: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE parent_run_id = ?1 AND status = 'finished'",
            [parent],
            |x| x.get(0),
        )
        .unwrap();
    assert_eq!(n as usize, 3 * (2 * wf + 1));

    let r = walk_forward_report(db.conn(), parent).unwrap();
    assert_eq!(r.windows.len(), wf);
    assert_eq!(r.unfinished, 0);
    // 各窓の選択は、探索用の期間の子の実行の成績を基準に当てた結果と同じ
    for w in r.windows.iter().chain(std::iter::once(&r.proposal)) {
        let mut scores = Vec::new();
        for (i, p) in r.params.iter().enumerate() {
            let id: i64 = db
                .conn()
                .query_row(
                    "SELECT run_id FROM runs WHERE parent_run_id = ?1 AND split_role = 'train'
                     AND data_from = ?2 AND data_to = ?3 AND params_json = ?4",
                    rusqlite::params![parent, w.train.from.ms(), w.train.to.ms(), p.to_string()],
                    |x| x.get(0),
                )
                .unwrap();
            let m = report::metrics(db.conn(), id).unwrap();
            scores.push((i, m.total_return, m.max_drawdown));
        }
        assert_eq!(w.selected, select(&scores, Criterion::Return, None));
        assert!(w.selected.is_some());
    }
    // 組み合わせごとに、確認用の期間の成績が窓の数だけある
    assert!(r.combos.iter().all(|c| c.test_returns.len() == wf));
    assert_eq!(r.combos.iter().map(|c| c.selected).sum::<usize>(), wf);
    // 確認用の期間をつないだ損益率は、選んだ係数の確認用の損益率を順に掛け合わせたもの
    let mut idx = Decimal::ONE;
    for w in &r.windows {
        idx *= Decimal::ONE + w.test_score.unwrap().0.unwrap();
    }
    assert_eq!(r.chained_test_return(), Some(idx - Decimal::ONE));

    let table = report::walk_forward::walk_forward_table(db.conn(), parent).unwrap();
    for needle in [
        "評価分析（ウォークフォワード",
        "確認用の期間をつないだ損益率",
        "現時点の係数の推定",
        "安定性",
        "過剰適合の目安: 試した組み合わせ 3 件",
        "将来の成績を保証しません",
        "投資助言を行いません",
    ] {
        assert!(table.contains(needle), "{needle}\n{table}");
    }
    let mut csv = Vec::new();
    let rows = report::walk_forward::walk_forward_csv(db.conn(), parent, &mut csv).unwrap();
    assert_eq!(rows, wf + 1);
    assert!(String::from_utf8(csv).unwrap().contains("proposal"));
}

/// 探索用の期間の選択は、その期間の終わりより後のデータを使わない。後のデータを大きく変えても、
/// 最初の窓の探索用の成績と選択は変わらない（確認用の成績は変わる）。
#[test]
fn selection_does_not_use_data_after_the_training_period() {
    let sp = spec(Criterion::ReturnPerDrawdown);
    let first = sp.windows().unwrap()[0];
    let run = |after: Option<(Timestamp, &str)>| {
        let (db, catalog) = setup(150, after);
        let parent = run_walk_forward(&db, &catalog, &config(), &sp).unwrap();
        walk_forward_report(db.conn(), parent).unwrap()
    };
    let base = run(None);
    // 最初の探索用の期間の終わりの翌日以降の足を 3 倍にする
    let changed = run(Some((first.train.to.plus_ms(DAY), "3")));
    assert_eq!(base.windows[0].selected, changed.windows[0].selected);
    assert_eq!(base.windows[0].train_score, changed.windows[0].train_score);
    assert_ne!(
        base.windows[0].test_score, changed.windows[0].test_score,
        "確認用の期間の成績は後のデータで変わる（データを変えたことの確かめ）"
    );
}

/// 境界の足: 探索用の期間の終わりをまたぐ足（その終わりより後に確定する最初の足）は、始値を変えずに
/// 高値・安値・終値だけを変えても、探索用の成績と選択を変えない（確定前の足を判断に使わない）。
#[test]
fn the_bar_closing_after_the_training_period_does_not_affect_the_selection() {
    let sp = spec(Criterion::ReturnPerDrawdown);
    let first = sp.windows().unwrap()[0];
    let end = first.train.to.ms();
    let run = |edit: bool| {
        let (db, catalog) = setup_with(150, |c| {
            // 始値の時刻が探索用の期間の終わり以前で、確定（始値の時刻 + 1 日）がそれより後の足
            if edit && c.open_time.ms() <= end && c.open_time.ms() + DAY > end {
                c.close *= dec("3");
                c.high = c.open.max(c.close);
                c.low = c.open.min(c.close) * dec("0.5");
            }
        });
        let parent = run_walk_forward(&db, &catalog, &config(), &sp).unwrap();
        walk_forward_report(db.conn(), parent).unwrap()
    };
    let base = run(false);
    let changed = run(true);
    assert_eq!(base.windows[0].selected, changed.windows[0].selected);
    assert_eq!(base.windows[0].train_score, changed.windows[0].train_score);
    assert_ne!(
        base.windows[0].test_score, changed.windows[0].test_score,
        "確認用の期間の成績は境界の足で変わる（足を変えたことの確かめ）"
    );
}

/// 評価分析が途中で終わった（親が finished でない・予定した実行が欠けている）ときは、そのことを示し、
/// 確認用の期間をつないだ損益率を出さない。
#[test]
fn incomplete_evaluation_is_flagged_and_hides_the_chained_return() {
    let (db, catalog) = setup(150, None);
    let sp = spec(Criterion::Return);
    let parent = run_walk_forward(&db, &catalog, &config(), &sp).unwrap();
    let r = walk_forward_report(db.conn(), parent).unwrap();
    assert!(r.is_complete());
    assert_eq!(r.missing, 0);
    assert!(r.chained_test_return().is_some());

    // 最後の確認用の実行を失敗にし、親を failed にする（途中で止まった評価分析）
    db.conn()
        .execute(
            "UPDATE runs SET status = 'failed' WHERE run_id = (SELECT MAX(run_id) FROM runs
               WHERE parent_run_id = ?1 AND split_role = 'test')",
            [parent],
        )
        .unwrap();
    db.conn()
        .execute(
            "UPDATE runs SET status = 'failed' WHERE run_id = ?1",
            [parent],
        )
        .unwrap();
    let r = walk_forward_report(db.conn(), parent).unwrap();
    assert!(!r.is_complete());
    assert_eq!(r.missing, 1);
    assert_eq!(r.unfinished, 1);
    assert_eq!(r.parent_status, "failed");
    assert_eq!(r.chained_test_return(), None);
    let table = report::walk_forward::walk_forward_table(db.conn(), parent).unwrap();
    assert!(table.contains("最後まで終わっていません"), "{table}");
    assert!(!table.contains("確認用の期間をつないだ損益率（"), "{table}");
}

/// 最大ドローダウンの条件に合う組み合わせがなければ、その窓では選ばない。
#[test]
fn drawdown_limit_can_leave_a_window_without_a_selection() {
    let (db, catalog) = setup(150, None);
    let mut sp = spec(Criterion::Return);
    sp.max_drawdown = Some(dec("0.0000001"));
    let parent = run_walk_forward(&db, &catalog, &config(), &sp).unwrap();
    let r = walk_forward_report(db.conn(), parent).unwrap();
    assert!(r.windows.iter().any(|w| w.selected.is_none()));
    let table = report::walk_forward::walk_forward_table(db.conn(), parent).unwrap();
    assert!(table.contains("条件に合う組み合わせなし"), "{table}");
}

/// データがある最大期間は、BTC と銘柄リストの銘柄の足がそろう期間（判断時刻は足の確定時刻）。
#[test]
fn data_range_is_where_btc_and_watchlist_candles_overlap() {
    let (db, catalog) = setup(100, None);
    let r = data_range(&db, &catalog, "ex", Interval::Day1, "main").unwrap();
    let t0 = Timestamp::parse("2024-01-01T00:00:00Z").unwrap();
    // 最初の足の確定（1/2 0 時 UTC）から、短い方（ETH、100 本）の最後の足の確定まで
    assert_eq!(r.from, t0.plus_ms(DAY));
    assert_eq!(r.to, t0.plus_ms(100 * DAY));
}

const SOURCE: &str = r#"
[run]
exchange = "ex"
interval = "1day"
from = "2024-01-15"
to = "2024-05-25"
watchlist = "main"
initial_jpy = "50000"

[strategy]
name = "momentum_rotation"
lookback = 7
switch_threshold = "0.05"
min_return = "0"
cost_aware = true

[grid]
lookback = [3, 10]
switch_threshold = ["0.02"]

[walk_forward]
train_days = 40
test_days = 20
criterion = "return_per_drawdown"
max_drawdown = "0.5"

[fees]
mode = "historical"

[exec_model]
half_spread_rate = "0.0005"
slippage_rate = "0.0005"
delist_slippage_rate = "0.02"
"#;

/// 設定ファイルの [walk_forward] と [grid] から条件を作る。期間を省略すると最大の期間を使う。
/// 提案から書き出した設定は、そのまま backtest で読める（[grid]・[walk_forward] を除き、係数を置き換える）。
#[test]
fn config_round_trip_from_walk_forward_to_a_backtest_config() {
    let (db, catalog) = setup(150, None);
    let file = RunFile::parse(SOURCE).unwrap();
    let sp = file
        .walk_forward_spec(|| data_range(&db, &catalog, "ex", Interval::Day1, "main"))
        .unwrap();
    assert_eq!(sp.combos.len(), 2);
    assert_eq!((sp.train_days, sp.test_days, sp.step_days), (40, 20, 20));
    assert_eq!(sp.criterion, Criterion::ReturnPerDrawdown);
    assert_eq!(sp.max_drawdown, Some(dec("0.5")));
    assert_eq!(
        sp.range,
        data_range(&db, &catalog, "ex", Interval::Day1, "main").unwrap()
    );

    // 同じ値を重ねて書いた組み合わせは 1 つにまとめる
    let dup = RunFile::parse(&SOURCE.replace("lookback = [3, 10]", "lookback = [3, 10, 3]"))
        .unwrap()
        .walk_forward_spec(|| data_range(&db, &catalog, "ex", Interval::Day1, "main"))
        .unwrap();
    assert_eq!(dup.combos, sp.combos);

    // 探索用・確認用の役割（[run].split_role）は書き出した設定から除く（paper でも読めるように）
    let source = SOURCE.replace(
        "initial_jpy = \"50000\"\n",
        "initial_jpy = \"50000\"\nsplit_role = \"train\"\n",
    );
    let params = sp.combos[1].to_json().unwrap();
    let text = proposed_config(&source, &params, "反映の記録\n根拠: テスト").unwrap();
    assert!(!text.contains("split_role"), "{text}");
    assert!(text.starts_with("# 反映の記録\n# 根拠: テスト\n"), "{text}");
    assert!(
        !text.contains("[grid]") && !text.contains("[walk_forward]"),
        "{text}"
    );
    let out = RunFile::parse(&text).unwrap();
    assert_eq!(out.build_strategy().unwrap().params(), params);
    let mut s = out.build_strategy().unwrap();
    let cfg = out.to_run_config(None).unwrap();
    // paper は split_role のある設定を拒む（main.rs）。書き出した設定には残らない
    assert_eq!(cfg.split_role, None);
    run_backtest(&db, &catalog, s.as_mut(), &cfg).unwrap();

    // 条件の誤り
    let bad = |find: &str, to: &str| {
        RunFile::parse(&SOURCE.replace(find, to))
            .unwrap()
            .walk_forward_spec(|| data_range(&db, &catalog, "ex", Interval::Day1, "main"))
            .unwrap_err()
            .to_string()
    };
    assert!(bad("\"return_per_drawdown\"", "\"sharpe\"").contains("criterion"));
    assert!(bad("train_days = 40", "train_days = 0").contains("1 以上"));
    assert!(bad("max_drawdown = \"0.5\"", "max_drawdown = \"0\"").contains("max_drawdown"));
    assert!(bad("train_days = 40", "train_days = 400").contains("確認用の期間を作れません"));
}

/// リスクの比較で、デモの中断した区間を除いた指標と、実績の下限に足りるかを並べる（#20）。
/// 評価額・損益は区間を含めた実際の値のまま。
#[test]
fn risk_can_exclude_gaps_and_flags_insufficient_records() {
    use crypto_analyzer::report::risk::{RiskOptions, risk_rows, risk_table};
    let (db, catalog) = setup(150, None);
    let mut s = momentum(3, "0.02").build().unwrap();
    let r = run_backtest(&db, &catalog, s.as_mut(), &config()).unwrap();
    // 中断した区間を 1 つ入れる（2 月 1 日から 2 月 11 日まで）。デモの中断と同じく、区間の中の
    // 判断時刻の記録はない
    let ts = |d: &str| Timestamp::parse(d).unwrap().ms();
    let (from, to) = (
        ts("2024-02-01T09:00:00+09:00"),
        ts("2024-02-11T09:00:00+09:00"),
    );
    db.conn()
        .execute(
            "INSERT INTO run_gaps (run_id, gap_from, gap_to, missed) VALUES (?1, ?2, ?3, 9)",
            rusqlite::params![r.run_id, from, to],
        )
        .unwrap();
    for table in ["equity_snapshots", "benchmark_snapshots"] {
        db.conn()
            .execute(
                &format!("DELETE FROM {table} WHERE run_id = ?1 AND ts > ?2 AND ts < ?3"),
                rusqlite::params![r.run_id, from, to],
            )
            .unwrap();
    }
    let all = &risk_rows(db.conn(), &[r.run_id], &RiskOptions::default()).unwrap()[0];
    assert!(all.risk.excluding_gaps.is_none());
    let opts = RiskOptions {
        exclude_gaps: true,
        min_days: Some(all.risk.all.days),
        ..RiskOptions::default()
    };
    let ex = &risk_rows(db.conn(), &[r.run_id], &opts).unwrap()[0];
    let x = ex.risk.excluding_gaps.as_ref().unwrap();
    // 中断をまたぐ 1 日（区間の中の記録がないので、2/1 の記録から 2/11 の記録まで）を数えない
    assert_eq!(x.days, all.risk.all.days - 1);
    assert_eq!(
        ex.total_jpy, all.total_jpy,
        "評価額は区間を含めた実際の値のまま"
    );
    assert_eq!(ex.insufficient(opts.min_days), Some(true));
    let table = risk_table(db.conn(), &[r.run_id], &opts).unwrap();
    assert!(table.contains("中断を除く: 損益率"), "{table}");
    assert!(table.contains("実績不足"), "{table}");
}

#[test]
fn example_config_parses() {
    let text = std::fs::read_to_string("examples/walk_forward.momentum.example.toml").unwrap();
    let file = RunFile::parse(&text).unwrap();
    file.to_run_config(None).unwrap();
    let range = TimeRange::new(
        Timestamp::parse("2022-01-01").unwrap(),
        Timestamp::parse("2025-01-01").unwrap(),
    )
    .unwrap();
    let sp = file.walk_forward_spec(|| Ok(range)).unwrap();
    assert_eq!(sp.combos.len(), 9);
    assert_eq!(sp.criterion, Criterion::ReturnPerDrawdown);
    assert_eq!(sp.step_days, 90);
}
