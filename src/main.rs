//! crypto-analyzer の CLI。引数の解析と各機能の呼び出しだけを行う。

use std::fs::File;
use std::io::{self, BufReader};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crypto_analyzer::catalog::{Catalog, import};
use crypto_analyzer::config::RunFile;
use crypto_analyzer::domain::{Interval, TimeRange, Timestamp};
use crypto_analyzer::engine::grid::run_grid;
use crypto_analyzer::engine::run_backtest;
use crypto_analyzer::market_data::CandleSource;
use crypto_analyzer::market_data::bitbank::BitbankPublic;
use crypto_analyzer::report;
use crypto_analyzer::storage::{Db, candles::upsert_candles};

#[derive(Parser)]
#[command(
    name = "crypto-analyzer",
    about = "暗号資産の売買戦略を検証するツール（投資助言ではありません）"
)]
struct Cli {
    /// SQLite データベースのパス
    #[arg(long, global = true, default_value = "data/crypto-analyzer.db")]
    db: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// データベースを作成し、スキーマを適用する
    Db {
        #[command(subcommand)]
        action: DbAction,
    },
    /// 条件ファイル（取引所・銘柄・手数料・廃止告知・銘柄リスト・市場イベント）を取り込む
    Catalog {
        #[command(subcommand)]
        action: CatalogAction,
    },
    /// 公開 API からローソク足を取得して保存する（API キー不要）
    Fetch {
        #[arg(long, default_value = "bitbank")]
        exchange: String,
        #[arg(long)]
        pair: String,
        #[arg(long, default_value = "1day")]
        interval: String,
        /// 開始（YYYY-MM-DD は JST の 0 時、または RFC 3339）
        #[arg(long)]
        from: String,
        /// 終了（この時刻を含まない）
        #[arg(long)]
        to: String,
    },
    /// CSV からローソク足を取り込む
    ImportCsv {
        #[arg(long)]
        exchange: String,
        #[arg(long)]
        pair: String,
        #[arg(long, default_value = "1day")]
        interval: String,
        file: PathBuf,
    },
    /// バックテストを実行する
    Backtest {
        /// 実行設定ファイル（TOML）
        #[arg(long)]
        config: PathBuf,
    },
    /// パラメータを総当たりで実行する（探索用・確認用の期間を分けて実行）
    Grid {
        /// [grid] と [split] を含む実行設定ファイル（TOML）
        #[arg(long)]
        config: PathBuf,
        /// 結果を CSV でも出力する
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 実行結果の要約を表示する（総当たりの親の実行なら組み合わせの一覧）
    Report {
        #[arg(long)]
        run: i64,
        /// 総平均法の年別損益も表示する
        #[arg(long)]
        total_average: bool,
    },
    /// 実行結果を CSV で出力する
    Export {
        #[arg(long)]
        run: i64,
        #[arg(long)]
        table: String,
        /// 出力先（省略時は標準出力）
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum DbAction {
    Init,
}

#[derive(Subcommand)]
enum CatalogAction {
    Import { file: PathBuf },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Db {
            action: DbAction::Init,
        } => {
            let db = Db::open(&cli.db)?;
            println!(
                "データベースを用意しました: {}（スキーマ v{}）",
                cli.db.display(),
                db.schema_version()?.unwrap_or(0)
            );
        }
        Command::Catalog {
            action: CatalogAction::Import { file },
        } => {
            let db = Db::open(&cli.db)?;
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("{} を読めません", file.display()))?;
            let s = import::import_str(db.conn(), &text)?;
            println!(
                "取り込みました: 条件の履歴 追加 {} 件・更新 {} 件、取引所・銘柄などの登録 {} 件",
                s.inserted, s.updated, s.masters
            );
        }
        Command::Fetch {
            exchange,
            pair,
            interval,
            from,
            to,
        } => {
            if exchange != "bitbank" {
                bail!("未対応の取引所です: {exchange}（現在は bitbank のみ）");
            }
            let db = Db::open(&cli.db)?;
            let iv = Interval::parse(&interval)?;
            let range = TimeRange::new(Timestamp::parse(&from)?, Timestamp::parse(&to)?)?;
            ensure_instrument(&db, &exchange, &pair)?;
            let src = BitbankPublic::new()?;
            let candles = src.fetch(&pair, iv, range)?;
            let now = Timestamp(chrono::Utc::now().timestamp_millis());
            let n = upsert_candles(
                db.conn(),
                &exchange,
                &pair,
                iv,
                &candles,
                "bitbank_public",
                now,
            )?;
            println!("{exchange} {pair} {interval}: {n} 本を保存しました");
        }
        Command::ImportCsv {
            exchange,
            pair,
            interval,
            file,
        } => {
            let db = Db::open(&cli.db)?;
            let iv = Interval::parse(&interval)?;
            ensure_instrument(&db, &exchange, &pair)?;
            let f =
                File::open(&file).with_context(|| format!("{} を開けません", file.display()))?;
            let candles = crypto_analyzer::market_data::csv::read_candles(BufReader::new(f))?;
            let now = Timestamp(chrono::Utc::now().timestamp_millis());
            let n = upsert_candles(db.conn(), &exchange, &pair, iv, &candles, "csv", now)?;
            println!("{exchange} {pair} {interval}: {n} 本を取り込みました");
        }
        Command::Backtest { config } => {
            let db = Db::open(&cli.db)?;
            let text = std::fs::read_to_string(&config)
                .with_context(|| format!("{} を読めません", config.display()))?;
            let file = RunFile::parse(&text)?;
            if file.grid.is_some() || file.split.is_some() {
                bail!("[grid] / [split] を含む設定ファイルは grid コマンドで実行してください");
            }
            let cfg =
                file.to_run_config(option_env!("CRYPTO_ANALYZER_GIT_HASH").map(str::to_string))?;
            let mut strategy = file.build_strategy()?;
            let catalog = Catalog::load(db.conn())?;
            let r = run_backtest(&db, &catalog, strategy.as_mut(), &cfg)?;
            println!("実行 {} を記録しました（判断 {} 回）\n", r.run_id, r.ticks);
            print!("{}", report::summary(db.conn(), r.run_id)?);
        }
        Command::Grid { config, out } => {
            let db = Db::open(&cli.db)?;
            let text = std::fs::read_to_string(&config)
                .with_context(|| format!("{} を読めません", config.display()))?;
            let file = RunFile::parse(&text)?;
            let spec = file.grid_spec()?;
            let cfg =
                file.to_run_config(option_env!("CRYPTO_ANALYZER_GIT_HASH").map(str::to_string))?;
            let catalog = Catalog::load(db.conn())?;
            eprintln!(
                "{} 通りの組み合わせを実行します（確認用の期間{}）",
                spec.combos.len(),
                if spec.test.is_some() {
                    "あり"
                } else {
                    "なし"
                }
            );
            let r = run_grid(&db, &catalog, &cfg, &spec)?;
            print!("{}", report::grid_table(db.conn(), r.parent_run_id)?);
            if let Some(path) = out {
                let f = File::create(&path)
                    .with_context(|| format!("{} を作成できません", path.display()))?;
                let n = report::grid_csv(db.conn(), r.parent_run_id, f)?;
                eprintln!("{n} 行を {} に出力しました", path.display());
            }
        }
        Command::Report { run, total_average } => {
            let db = Db::open(&cli.db)?;
            let strategy: String = db
                .conn()
                .query_row("SELECT strategy FROM runs WHERE run_id = ?1", [run], |r| {
                    r.get(0)
                })
                .with_context(|| format!("実行 {run} が見つかりません"))?;
            if strategy.starts_with("grid:") {
                print!("{}", report::grid_table(db.conn(), run)?);
                return Ok(());
            }
            print!("{}", report::summary(db.conn(), run)?);
            if total_average {
                println!("総平均法による年別の実現損益（参考）:");
                for y in report::tax::total_average(db.conn(), run)? {
                    println!(
                        "  {} {}: 取得単価 {} 円  実現損益 {} 円",
                        y.year,
                        y.asset,
                        y.unit_cost.round_dp(2),
                        y.realized_pnl_jpy.round_dp(0)
                    );
                }
            }
        }
        Command::Export { run, table, out } => {
            let db = Db::open(&cli.db)?;
            let n = match out {
                Some(path) => {
                    let f = File::create(&path)
                        .with_context(|| format!("{} を作成できません", path.display()))?;
                    report::export_csv(db.conn(), run, &table, f)?
                }
                None => report::export_csv(db.conn(), run, &table, io::stdout().lock())?,
            };
            eprintln!("{n} 行を出力しました");
        }
    }
    Ok(())
}

fn ensure_instrument(db: &Db, exchange: &str, pair: &str) -> Result<()> {
    let n: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM instruments WHERE exchange = ?1 AND pair = ?2",
        [exchange, pair],
        |r| r.get(0),
    )?;
    if n == 0 {
        bail!(
            "{exchange} の {pair} が登録されていません。先に `catalog import` で instruments に登録してください"
        );
    }
    Ok(())
}
