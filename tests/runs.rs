//! 不要な実行の記録の整理（#32）の結合テスト（ネットワークを使わない合成データ）。
//!
//! 取引所 `ex`・手数料・価格・係数はテスト用の架空の値であり、実在の条件や推奨値ではない。

use std::collections::HashMap;
use std::path::PathBuf;

use rust_decimal::Decimal;

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::daemon;
use crypto_analyzer::domain::{Candle, Interval, TimeRange, Timestamp, dec};
use crypto_analyzer::engine::walk_forward::{Criterion, WalkForwardSpec, run_walk_forward};
use crypto_analyzer::engine::{ExecModel, FeeMode, RunConfig, run_backtest};
use crypto_analyzer::execution::PriceModel;
use crypto_analyzer::storage::runs::{
    DeleteOptions, ListFilter, RUN_TABLES, Selection, delete_runs, list_runs, vacuum,
};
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

/// BTC と ETH が交互に上がる日足を `db` に入れる。
fn fill(db: Db) -> (Db, Catalog) {
    let eth_days = 150;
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
        let cs: Vec<Candle> = cs;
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

/// 評価分析（親 + 子）を 1 つ、単独のバックテストを 2 つ、デモに見立てた実行を 1 つ記録する。
/// 返り値: (評価分析の親, 単独 1, 単独 2, デモ)
fn record_runs(db: &Db, catalog: &Catalog) -> (i64, i64, i64, i64) {
    let mut cfg = config();
    cfg.benchmarks = vec!["hold:BTC".into()];
    let sp = WalkForwardSpec {
        combos: vec![momentum(3, "0.02"), momentum(10, "0.02")],
        range: TimeRange::new(
            Timestamp::parse("2024-01-15").unwrap(),
            Timestamp::parse("2024-05-15").unwrap(),
        )
        .unwrap(),
        train_days: 40,
        test_days: 20,
        step_days: 20,
        criterion: Criterion::Return,
        max_drawdown: None,
    };
    let wf = run_walk_forward(db, catalog, &cfg, &sp).unwrap();
    let single = |lookback| {
        let mut s = momentum(lookback, "0.02").build().unwrap();
        run_backtest(db, catalog, s.as_mut(), &cfg).unwrap().run_id
    };
    let (a, b, p) = (single(3), single(5), single(7));
    db.conn()
        .execute("UPDATE runs SET mode = 'paper' WHERE run_id = ?1", [p])
        .unwrap();
    (wf, a, b, p)
}

/// テーブルごと・実行ごとの行数と、ローソク足の行数。
fn counts(db: &Db) -> (HashMap<(String, i64), i64>, i64) {
    let mut m = HashMap::new();
    for t in RUN_TABLES {
        let mut stmt = db
            .conn()
            .prepare(&format!("SELECT run_id, COUNT(*) FROM {t} GROUP BY run_id"))
            .unwrap();
        for row in stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
        {
            let (id, n) = row.unwrap();
            m.insert((t.to_string(), id), n);
        }
    }
    let candles = db
        .conn()
        .query_row("SELECT COUNT(*) FROM candles", [], |r| r.get(0))
        .unwrap();
    (m, candles)
}

fn run_ids(db: &Db) -> Vec<i64> {
    let mut stmt = db
        .conn()
        .prepare("SELECT run_id FROM runs ORDER BY run_id")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn children(db: &Db, parent: i64) -> Vec<i64> {
    let mut stmt = db
        .conn()
        .prepare("SELECT run_id FROM runs WHERE parent_run_id = ?1 ORDER BY run_id")
        .unwrap();
    stmt.query_map([parent], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn only(runs: &[i64]) -> Selection {
    Selection {
        runs: runs.to_vec(),
        ..Default::default()
    }
}

/// 確認だけでは何も消えない。消すと、指定した実行（親なら子も）の記録だけが消え、ほかの実行と
/// 共有のデータ（ローソク足）は残る。外部キーの整合も保たれる。
#[test]
fn deletes_only_the_selected_runs_and_their_children() {
    let (db, catalog) = fill(Db::open_in_memory().unwrap());
    let (wf, a, b, p) = record_runs(&db, &catalog);
    let kids = children(&db, wf);
    assert!(kids.len() > 2);
    let before = counts(&db);
    let ids_before = run_ids(&db);

    // 確認だけ
    let plan = delete_runs(
        db.conn(),
        None,
        &only(&[wf, a]),
        DeleteOptions::default(),
        false,
    )
    .unwrap();
    assert!(!plan.applied);
    assert_eq!(plan.delete.len(), 2 + kids.len());
    assert!(plan.rows() > 0);
    assert!(plan.rows_by_table.contains_key("benchmark_snapshots"));
    assert_eq!(counts(&db), before);
    assert_eq!(run_ids(&db), ids_before);

    // 消す
    let plan = delete_runs(
        db.conn(),
        None,
        &only(&[wf, a]),
        DeleteOptions::default(),
        true,
    )
    .unwrap();
    assert!(plan.applied);
    let removed: Vec<i64> = std::iter::once(wf).chain(kids.clone()).chain([a]).collect();
    assert_eq!(run_ids(&db), vec![b, p]);
    let (after, candles) = counts(&db);
    assert_eq!(candles, before.1, "ローソク足は消さない");
    for ((t, id), n) in &before.0 {
        if removed.contains(id) {
            assert!(
                !after.contains_key(&(t.clone(), *id)),
                "{t} の実行 {id} が残っている"
            );
        } else {
            assert_eq!(
                after.get(&(t.clone(), *id)),
                Some(n),
                "{t} の実行 {id} が変わった"
            );
        }
    }
    let n: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 0);
}

/// デモは --include-paper、running は --include-running を付けたときだけ消す。本番は消さない。
/// 消さない子がある親も消さない（子の一部だけを消すと、残る親を示す）。
#[test]
fn protected_runs_need_explicit_options() {
    let (db, catalog) = fill(Db::open_in_memory().unwrap());
    let (wf, a, _b, p) = record_runs(&db, &catalog);
    let kids = children(&db, wf);
    db.conn()
        .execute(
            "UPDATE runs SET status = 'running' WHERE run_id = ?1",
            [kids[0]],
        )
        .unwrap();
    db.conn()
        .execute("UPDATE runs SET mode = 'live' WHERE run_id = ?1", [a])
        .unwrap();

    let plan = delete_runs(
        db.conn(),
        None,
        &only(&[wf, a, p]),
        DeleteOptions::default(),
        true,
    )
    .unwrap();
    let kept: Vec<i64> = plan.kept.iter().map(|k| k.run.run_id).collect();
    assert_eq!(kept, {
        let mut v = vec![wf, kids[0], a, p];
        v.sort();
        v
    });
    let reason = |id| {
        plan.kept
            .iter()
            .find(|k| k.run.run_id == id)
            .unwrap()
            .reason
            .clone()
    };
    assert!(reason(p).contains("--include-paper"));
    assert!(reason(kids[0]).contains("--include-running"));
    assert!(reason(a).contains("本番"));
    assert!(reason(wf).contains("親の実行も消しません"));
    // running でない子だけが消え、親は残る
    assert_eq!(plan.delete.len(), kids.len() - 1);
    assert_eq!(plan.partial_parents, vec![wf]);
    assert_eq!(children(&db, wf), vec![kids[0]]);

    // 明示すれば消す（本番は明示しても消さない）
    let plan = delete_runs(
        db.conn(),
        None,
        &only(&[wf, a, p]),
        DeleteOptions {
            include_paper: true,
            include_running: true,
        },
        true,
    )
    .unwrap();
    let deleted: Vec<i64> = plan.delete.iter().map(|r| r.run_id).collect();
    assert_eq!(deleted, {
        let mut v = vec![wf, kids[0], p];
        v.sort();
        v
    });
    assert_eq!(plan.kept.len(), 1);
    assert_eq!(plan.kept[0].run.run_id, a);
    assert!(run_ids(&db).contains(&a));
}

/// 条件（モード・状態・始めた時刻）で選べる。何も指定しなければ拒む。ない実行はエラー。
#[test]
fn selection_by_conditions() {
    let (db, catalog) = fill(Db::open_in_memory().unwrap());
    let (wf, a, b, p) = record_runs(&db, &catalog);
    db.conn()
        .execute("UPDATE runs SET status = 'failed' WHERE run_id = ?1", [b])
        .unwrap();
    let e = delete_runs(
        db.conn(),
        None,
        &Selection::default(),
        DeleteOptions::default(),
        false,
    )
    .unwrap_err();
    assert!(e.to_string().contains("指定してください"), "{e}");
    assert!(
        delete_runs(
            db.conn(),
            None,
            &only(&[999_999]),
            DeleteOptions::default(),
            false
        )
        .is_err()
    );

    let failed = Selection {
        status: Some("failed".into()),
        ..Default::default()
    };
    let plan = delete_runs(db.conn(), None, &failed, DeleteOptions::default(), false).unwrap();
    assert_eq!(
        plan.delete.iter().map(|r| r.run_id).collect::<Vec<_>>(),
        vec![b]
    );

    // 始めた時刻: 全実行の後の時刻より前 → デモ以外すべて（デモは守る）
    let later = Timestamp(chrono::Utc::now().timestamp_millis() + 60_000);
    let before = Selection {
        started_before: Some(later.ms()),
        ..Default::default()
    };
    let plan = delete_runs(db.conn(), None, &before, DeleteOptions::default(), false).unwrap();
    assert!(plan.delete.iter().all(|r| r.run_id != p));
    assert!(plan.delete.iter().any(|r| r.run_id == wf));
    assert!(plan.delete.iter().any(|r| r.run_id == a));
    let after = Selection {
        started_after: Some(later.ms()),
        ..Default::default()
    };
    let plan = delete_runs(db.conn(), None, &after, DeleteOptions::default(), false).unwrap();
    assert!(plan.delete.is_empty());
    // モード（backtest だけ）: 子も backtest なので親と一緒に選ばれる
    let bt = Selection {
        mode: Some("backtest".into()),
        ..Default::default()
    };
    let plan = delete_runs(db.conn(), None, &bt, DeleteOptions::default(), false).unwrap();
    assert!(plan.kept.is_empty());
    // 評価分析の親と子、単独の a・b がすべて選ばれ、デモ p は入らない
    let mut expected: Vec<i64> = std::iter::once(wf)
        .chain(children(&db, wf))
        .chain([a, b])
        .collect();
    expected.sort();
    assert_eq!(
        plan.delete.iter().map(|r| r.run_id).collect::<Vec<_>>(),
        expected
    );
}

/// 消した実行の ID は使い回さない（消した後に始めた実行は、消した ID より大きい ID になる）。
/// 消した実行は deleted_runs に残る。
#[test]
fn deleted_run_ids_are_not_reused() {
    let (db, catalog) = fill(Db::open_in_memory().unwrap());
    let (_wf, _a, b, p) = record_runs(&db, &catalog);
    let newest = p.max(b);
    delete_runs(
        db.conn(),
        None,
        &only(&[newest]),
        DeleteOptions {
            include_paper: true,
            include_running: false,
        },
        true,
    )
    .unwrap();
    let (mode, deleted_at): (String, i64) = db
        .conn()
        .query_row(
            "SELECT mode, deleted_at FROM deleted_runs WHERE run_id = ?1",
            [newest],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(!mode.is_empty() && deleted_at > 0);
    let mut s = momentum(3, "0.02").build().unwrap();
    let next = run_backtest(&db, &catalog, s.as_mut(), &config())
        .unwrap()
        .run_id;
    assert_eq!(next, newest + 1, "消した ID {newest} を使い回さない");
}

/// 一覧は、親を持たない実行を子孫の分を合算して並べる。--parent で子、--all ですべて。
#[test]
fn list_shows_sizes_with_descendants() {
    let (db, catalog) = fill(Db::open_in_memory().unwrap());
    let (wf, a, b, p) = record_runs(&db, &catalog);
    let kids = children(&db, wf);
    let top = list_runs(db.conn(), &ListFilter::default()).unwrap();
    assert_eq!(
        top.iter().map(|r| r.run.run_id).collect::<Vec<_>>(),
        vec![wf, a, b, p]
    );
    let w = &top[0];
    assert_eq!(w.descendants, kids.len());
    let sub = list_runs(
        db.conn(),
        &ListFilter {
            parent: Some(wf),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(sub.len(), kids.len());
    assert_eq!(
        w.total_rows,
        sub.iter().map(|r| r.total_rows).sum::<u64>() + w.run.rows
    );
    assert!(w.total_bytes > 0 && top[1].total_bytes > 0);
    let all = list_runs(
        db.conn(),
        &ListFilter {
            all: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(all.len(), 4 + kids.len());
    // --all は --parent より優先する（ない親でもエラーにしない）
    let all2 = list_runs(
        db.conn(),
        &ListFilter {
            all: true,
            parent: Some(999_999),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(all2.len(), all.len());
    assert!(
        list_runs(
            db.conn(),
            &ListFilter {
                parent: Some(999_999),
                ..Default::default()
            },
        )
        .is_err()
    );
    // --all の表は各実行自身の行数を示す（親の行は親自身の分）
    let table = crypto_analyzer::storage::runs::list_table(
        db.conn(),
        &ListFilter {
            all: true,
            ..Default::default()
        },
    )
    .unwrap();
    let parent_line = table
        .lines()
        .find(|l| l.starts_with(&format!("{wf} | ")))
        .unwrap();
    let cols: Vec<&str> = parent_line.split(" | ").collect();
    assert_eq!(cols[7], w.run.rows.to_string(), "{parent_line}");
    let paper = list_runs(
        db.conn(),
        &ListFilter {
            mode: Some("paper".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(paper.len(), 1);
    let table =
        crypto_analyzer::storage::runs::list_table(db.conn(), &ListFilter::default()).unwrap();
    assert!(table.contains("データベースの大きさ"), "{table}");
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ca-runs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("test.sqlite")
}

/// 別のプロセスで動いているデモ（実行のロックが取れない）は、--include-paper でも消さない。
#[test]
fn a_demo_running_elsewhere_is_never_deleted() {
    let path = temp_db("lock");
    let (db, catalog) = fill(Db::open(&path).unwrap());
    let (_wf, _a, _b, p) = record_runs(&db, &catalog);
    let canonical = daemon::canonical_path(&path).unwrap();
    let opts = DeleteOptions {
        include_paper: true,
        include_running: true,
    };
    {
        let _running = daemon::lock_run(&path, p).unwrap();
        let plan = delete_runs(db.conn(), Some(&canonical), &only(&[p]), opts, true).unwrap();
        assert!(plan.delete.is_empty());
        assert!(plan.kept[0].reason.contains("別のプロセスで動いている"));
        assert!(run_ids(&db).contains(&p));
    }
    let plan = delete_runs(db.conn(), Some(&canonical), &only(&[p]), opts, true).unwrap();
    assert_eq!(plan.delete.len(), 1);
    assert!(!run_ids(&db).contains(&p));
    drop(db);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// 消した後の VACUUM で、データベースのファイルが小さくなる。
#[test]
fn vacuum_returns_the_space() {
    let path = temp_db("vacuum");
    let (db, catalog) = fill(Db::open(&path).unwrap());
    let (wf, a, b, _p) = record_runs(&db, &catalog);
    delete_runs(
        db.conn(),
        None,
        &only(&[wf, a, b]),
        DeleteOptions::default(),
        true,
    )
    .unwrap();
    let r = vacuum(db.conn()).unwrap();
    assert!(r.wal_truncated);
    let (before, after) = (r.before, r.after);
    assert!(before.free_bytes > 0);
    assert!(
        after.total_bytes < before.total_bytes,
        "{before:?} → {after:?}"
    );
    assert_eq!(after.free_bytes, 0);
    drop(db);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// 登録からロックを取るまでの間に消されたデモは、ロックを取った後の確認で止まる（#32）。
/// 消されていなければ（running のまま残っていれば）ロックを取って続けられる。
#[test]
fn a_run_deleted_before_its_lock_is_detected() {
    let path = temp_db("newlock");
    let (db, catalog) = fill(Db::open(&path).unwrap());
    let (_wf, _a, b, p) = record_runs(&db, &catalog);
    let canonical = daemon::canonical_path(&path).unwrap();
    // 登録した直後（running）に見立てる
    db.conn()
        .execute(
            "UPDATE runs SET status = 'running' WHERE run_id IN (?1, ?2)",
            [p, b],
        )
        .unwrap();
    db.conn()
        .execute("UPDATE runs SET mode = 'paper' WHERE run_id = ?1", [b])
        .unwrap();
    // p は、ロックを取る前に runs delete で消される
    delete_runs(
        db.conn(),
        Some(&canonical),
        &only(&[p]),
        DeleteOptions {
            include_paper: true,
            include_running: true,
        },
        true,
    )
    .unwrap();
    let e = daemon::lock_new_run(db.conn(), &path, p).unwrap_err();
    assert!(e.to_string().contains("消されていました"), "{e}");
    // b は残っているので、ロックを取れる。取った後は runs delete で消せない
    let _lock = daemon::lock_new_run(db.conn(), &path, b).unwrap();
    let plan = delete_runs(
        db.conn(),
        Some(&canonical),
        &only(&[b]),
        DeleteOptions {
            include_paper: true,
            include_running: true,
        },
        true,
    )
    .unwrap();
    assert!(plan.delete.is_empty());
    drop(_lock);
    drop(db);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
