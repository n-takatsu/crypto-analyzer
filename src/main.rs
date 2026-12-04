//! crypto-analyzer の CLI。引数の解析と各機能の呼び出しだけを行う。

use std::cell::RefCell;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crypto_analyzer::catalog::{Catalog, UnverifiedFeePeriod, import, sync};
use crypto_analyzer::config::RunFile;
use crypto_analyzer::daemon;
use crypto_analyzer::domain::{Interval, TimeRange, Timestamp, fmt_dec, parse_dec};
use crypto_analyzer::engine::grid::run_grid;
use crypto_analyzer::engine::set::{Candidate, SetResult, run_backtest_set, run_paper_set};
use crypto_analyzer::engine::walk_forward;
use crypto_analyzer::engine::{
    PaperOptions, ResumeOptions, RunConfig, resume_paper, run_backtest, run_paper,
};
use crypto_analyzer::market_data;
use crypto_analyzer::report;
use crypto_analyzer::storage::{self, Db, candles::upsert_candles};
use crypto_analyzer::strategy::Strategy;
use rusqlite::OptionalExtension;
use rust_decimal::Decimal;

#[derive(Parser)]
#[command(
    name = "crypto-analyzer",
    about = "暗号資産の売買戦略を検証するツール（投資助言ではありません）"
)]
struct Cli {
    /// SQLite データベースのパス
    #[arg(long, global = true, default_value = "data/crypto-analyzer.db")]
    db: PathBuf,
    /// 進捗・警告のログを標準エラー出力に加えてこのファイルにも追記する（例: logs/paper.log。.gitignore 済み）
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,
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
    /// 初回セットアップを対話式で行う（取引所・銘柄・比較基準・開始日を選び、条件の登録・日足の取得・実行設定ファイルの作成まで）
    Setup {
        /// 取引所（bitbank / gmocoin）。指定しなければ質問する
        #[arg(long)]
        exchange: Option<String>,
        /// 銘柄（BTC など。複数指定できる。BTC は常に含まれる）。指定しなければ質問する
        #[arg(long = "asset")]
        assets: Vec<String>,
        /// 作る銘柄リストの名前
        #[arg(long)]
        watchlist: Option<String>,
        /// 比較基準（hold:ETH・equal_weight:main・cash など。複数指定できる。hold:BTC は常に含まれる）
        #[arg(long = "benchmark")]
        benchmarks: Vec<String>,
        /// 開始日（YYYY-MM-DD）。この日からの日足を取得し、手数料はこの日から変わっていないとみなす
        #[arg(long)]
        since: Option<String>,
        /// 元手（円）
        #[arg(long)]
        initial_jpy: Option<String>,
        /// 作る実行設定ファイル
        #[arg(long, default_value = "run.local.toml")]
        out: PathBuf,
        /// 実行設定ファイルがあれば上書きする
        #[arg(long)]
        force: bool,
        /// 質問しない（指定のない項目は既定値を使う）
        #[arg(long)]
        yes: bool,
    },
    /// 操作画面を開く（127.0.0.1 だけで待ち受ける。表示する合言葉つきの URL をブラウザで開く）
    ///
    /// データベースは移行しません（版が古ければ止まって、db init での移行を案内します）。
    Ui {
        /// 待ち受けるポート（127.0.0.1 だけ）。SSH のポート転送は同じポートどうしで行う
        #[arg(long, default_value_t = crypto_analyzer::ui::DEFAULT_PORT)]
        port: u16,
        /// 閲覧ツール（Datasette）のポート（画面からのリンクに使う）
        #[arg(long, default_value_t = crypto_analyzer::ui::DEFAULT_VIEWER_PORT)]
        viewer_port: u16,
    },
    /// 公開 API からローソク足を取得して保存する（API キー不要）
    Fetch {
        /// 取引所（bitbank / gmocoin）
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
        /// 実行設定ファイル（TOML）。複数指定すると、同じ期間で並べて実行し、親の実行に束ねる
        /// （複数パターンの比較。取引所・足の間隔・期間・元手はそろえる）
        #[arg(long = "config", num_args = 1.., required = true)]
        config: Vec<PathBuf>,
    },
    /// デモ運用（paper モード）: 実時間で判断し、公開 API の板で約定を模擬する（API キー不要）
    ///
    /// 実行設定の [run] の from / to は使わず、起動時から --until（省略時は中断するまで）動く。
    /// Ctrl+C で中断すると、実行の状態を aborted にして終える。
    Paper {
        /// 実行設定ファイル（TOML）。複数指定すると、1 つのデモで同時に動かし、足と板の取得を共有する
        /// （複数パターンの比較。比較は参考で、動いている候補の設定は自動で切り替えない）
        #[arg(long = "config", num_args = 1.., required = true)]
        config: Vec<PathBuf>,
        /// この時刻を過ぎたら終える（YYYY-MM-DD は JST の 0 時、または RFC 3339）
        #[arg(long)]
        until: Option<String>,
        /// 処理する判断時刻の上限（動作確認用）
        #[arg(long)]
        max_ticks: Option<usize>,
        /// 足の確定時刻から取得を始めるまでに待つ秒数
        #[arg(long, default_value_t = 30)]
        settle_secs: u64,
        /// 足が揃わないときの再試行回数
        #[arg(long, default_value_t = 10)]
        retries: u32,
        /// 再試行の間隔（秒）
        #[arg(long, default_value_t = 30)]
        retry_secs: u64,
        /// 約定ごとに記録する板の段数
        #[arg(long, default_value_t = 50)]
        snapshot_levels: usize,
        /// 中断した実行（aborted・failed）を、同じ実行 ID のまま続ける。--config には元の実行と同じ設定を 1 つだけ指定する
        #[arg(long)]
        resume: Option<i64>,
        /// --resume で、running のまま残った実行（停電・強制終了など）も再開する。別のプロセスで動いていないことを確かめてから使う
        #[arg(long, requires = "resume")]
        force_running: bool,
        /// 続ける実行の ID を覚えるファイル（常駐運用、#31）。ファイルがあればその実行を再開し、なければ新しく始めて
        /// ID を書く。running のまま残った実行も、実行のロックが取れれば（ほかのプロセスで動いていなければ）再開する。
        /// 実行が期間の終わりまで終えたら（finished）消す
        #[arg(long, conflicts_with_all = ["resume", "force_running"])]
        state_file: Option<PathBuf>,
        /// 起動時に公開 API で現在の手数料を確かめない（既定では、最初の判断の前に確かめ、登録済みの値と
        /// 違えば新しい行を足して続ける。取得に失敗しても警告して続ける）
        #[arg(long)]
        no_fee_check: bool,
        /// 起動時の確かめで、前に確かめてからこの時間（時間単位）より長く空いていれば、その期間を記録して知らせる
        #[arg(long, default_value_t = 24)]
        unchecked_hours: u32,
    },
    /// デモ運用で記録した板から、半スプレッド率と成行の滑り率を集計する
    BookStats {
        #[arg(long)]
        exchange: String,
        #[arg(long)]
        pair: String,
        /// 滑り率を計算する約定金額（円）
        #[arg(long, default_value = "50000")]
        notional: String,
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
    /// 評価分析（ウォークフォワード）: 期間をずらしながら探索用の期間で係数を選び、直後の確認用の期間の
    /// 成績を見る。直近の探索用の期間で選んだ係数を、根拠と注意書きとともに示す
    ///
    /// 推定は過去のデータからの計算で、将来の成績を保証せず、投資助言でもありません。
    /// 動いているデモの設定は変えません（書き出した設定で利用者が起動し直します）。
    Evaluate {
        /// [grid]（候補）と [walk_forward]（期間・基準）を含む実行設定ファイル（TOML）
        #[arg(long)]
        config: PathBuf,
        /// 窓ごとの結果を CSV でも出力する
        #[arg(long)]
        out: Option<PathBuf>,
        /// 提案した係数で実行設定ファイルを書き出す（新しいファイル。既にあれば書かない）
        #[arg(long)]
        write_config: Option<PathBuf>,
    },
    /// 実行結果の要約を表示する（総当たりの親の実行なら組み合わせの一覧）
    Report {
        #[arg(long)]
        run: i64,
        /// 総平均法の年別損益も表示する
        #[arg(long)]
        total_average: bool,
    },
    /// 複数の実行を並べて比較する（取引所の比較、利確分の移し先の比較など）
    Compare {
        /// 比較する実行（複数指定）
        #[arg(long = "run", num_args = 1..)]
        runs: Vec<i64>,
        /// この実行と同じ戦略・パラメータ・期間・元手・移送と利回りの設定で、
        /// 取引所または手数料の当て方だけが異なる実行も並べる
        #[arg(long)]
        peers_of: Option<i64>,
        /// この実行と同じ条件で、予定イベント・異常な値動きのルールだけが異なる実行も並べる
        #[arg(long)]
        rule_peers_of: Option<i64>,
        /// この実行と同じ条件で、ストレスシナリオ（scenario）だけが異なる実行も並べる
        #[arg(long)]
        scenario_peers_of: Option<i64>,
        /// この親の実行（パラメータ総当たり・複数パターンの比較）に紐づく実行も並べる
        #[arg(long)]
        children_of: Option<i64>,
        /// 結果を CSV でも出力する
        #[arg(long)]
        out: Option<PathBuf>,
        /// 取引所破綻を仮定した評価額も表示する: 保全される取引所内資産の損失率（例: 0.1）
        #[arg(long)]
        haircut: Option<String>,
        /// 保全されない取引所内資産（貸出中など）の損失率（省略時は 1 = 全損）
        #[arg(long)]
        unprotected_haircut: Option<String>,
    },
    /// 複数の実行を、損益とリスク（最大ドローダウン・日次の変動・下方偏差・最悪の日）で並べる
    ///
    /// 比較は参考です。良し悪しの判断や推奨は行わず、動いている候補の設定も自動で切り替えません。
    Risk {
        /// 並べる実行（複数指定）
        #[arg(long = "run", num_args = 1..)]
        runs: Vec<i64>,
        /// この親の実行（複数パターンの比較・パラメータ総当たり）に紐づく実行も並べる
        #[arg(long)]
        children_of: Option<i64>,
        /// 直近の何日分（JST の暦日。集計時点の日を含む）の指標も出すか
        #[arg(long)]
        window_days: Option<usize>,
        /// 集計時点（この時刻までの記録だけを使う。YYYY-MM-DD は JST の 0 時、または RFC 3339）
        #[arg(long)]
        as_of: Option<String>,
        /// リスク区分に使う指標（max_drawdown・volatility・downside_deviation）
        #[arg(long, default_value = "max_drawdown")]
        bucket_by: String,
        /// リスク区分の閾値（昇順、カンマ区切り。例: 0.1,0.25 → 低・中・高）
        #[arg(long, value_delimiter = ',')]
        levels: Vec<String>,
        /// 並べる順（run・return・max_drawdown・volatility）
        #[arg(long, default_value = "run")]
        sort: String,
        /// 結果を CSV でも出力する（新しいファイルとして作る。既にあるファイルには書き出さない）
        #[arg(long)]
        out: Option<PathBuf>,
        /// デモの中断した区間を除いた指標も並べる（評価額・損益は区間を含めた実際の値のまま）
        #[arg(long)]
        exclude_gaps: bool,
        /// 実績の下限（日数）。指標に使った日数が足りなければ「実績不足」と示す
        #[arg(long)]
        min_days: Option<usize>,
    },
    /// 実行の記録の一覧と大きさ・不要な実行の記録の削除（#32）
    Runs {
        #[command(subcommand)]
        action: RunsAction,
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
    /// データベースの一貫した写しを作る（デモが動いていてもよい。#31）
    Backup {
        /// 写しを置くディレクトリ（ネットワークドライブでもよい）。名前は `<DB のファイル名>.backup-n<番号>-<時刻>-<プロセスID>.bak`（番号は作った順）
        #[arg(long)]
        to: PathBuf,
        /// 指定すると、このディレクトリの同じ DB の写しを新しい順にこの数だけ残し、古いものを消す（省略時は消さない）
        #[arg(long)]
        keep: Option<usize>,
        /// デモの状態ファイル（paper --state-file）。写しの前後で実行 ID を読み、写しの隣の <写し>.state に残す
        /// （前後で同じで、その実行が写しに含まれるときだけ残し、そうでなければ警告する。復元のときに状態ファイルを合わせられる）
        #[arg(long)]
        state_file: Option<PathBuf>,
    },
    /// 空いたページを戻してファイルを小さくする（VACUUM）。データベースを使うほかのプロセス（デモなど）を
    /// 止めてから行う。一時的に、データベースのファイルの最大 2 倍ほどの空き容量が要る
    Vacuum,
    /// 写しが壊れていないか（integrity_check）と、スキーマのバージョンを確かめる
    CheckBackup {
        file: PathBuf,
    },
    /// 写しでデータベースを置き換える。デモなどデータベースを使うプロセスを止めてから行う
    /// （置き換える前のデータベースは <DB>.before-restore-<時刻>.bak に残す）
    Restore {
        file: PathBuf,
        /// 実際に置き換える（省略時は、確認の結果と行う内容を示すだけ）
        #[arg(long)]
        yes: bool,
        /// デモの状態ファイル（paper --state-file）。写しの隣に <写し>.state があれば、その実行 ID に合わせる
        #[arg(long)]
        state_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum RunsAction {
    /// 実行の一覧と、記録の行数・おおよその大きさ（既定では親を持たない実行を、子孫の分を合算して並べる）
    List {
        /// この親の実行に紐づく子の実行を並べる
        #[arg(long)]
        parent: Option<i64>,
        /// すべての実行を 1 行ずつ並べる
        #[arg(long)]
        all: bool,
        /// モード（backtest・paper・live）で絞り込む
        #[arg(long)]
        mode: Option<String>,
        /// 状態（running・finished・failed・aborted）で絞り込む
        #[arg(long)]
        status: Option<String>,
    },
    /// 指定した実行の記録を消す。既定では消す対象を示すだけで、--yes を付けたときだけ消す
    ///
    /// 親の実行（総当たり・評価分析・複数パターンの比較）を指定すると、紐づく子の実行もまとめて消す。
    /// ローソク足・取引所の条件などの共有のデータは消さない。本番の実行は消さない。
    /// デモ（paper）の実行は --include-paper、running の実行は --include-running を付けたときだけ消す
    /// （別のプロセスで動いているデモは消さない）。
    Delete {
        /// 消す実行（複数指定）。省略すると、条件（--mode・--status・--started-before・--started-after）に合うすべての実行
        #[arg(long = "run")]
        runs: Vec<i64>,
        /// モード（backtest・paper）で絞り込む
        #[arg(long)]
        mode: Option<String>,
        /// 状態（finished・failed・aborted・running）で絞り込む
        #[arg(long)]
        status: Option<String>,
        /// この時刻より前に始めた実行（YYYY-MM-DD は JST の 0 時、または RFC 3339）
        #[arg(long)]
        started_before: Option<String>,
        /// この時刻以降に始めた実行（YYYY-MM-DD は JST の 0 時、または RFC 3339）
        #[arg(long)]
        started_after: Option<String>,
        /// デモ（paper）の実行も消す（再開できなくなり、税の見込みの元の記録もなくなる）
        #[arg(long)]
        include_paper: bool,
        /// running の実行も消す（動いているバックテストは失敗する。別のプロセスで動いているデモは消さない）
        #[arg(long)]
        include_running: bool,
        /// 実際に消す（省略時は、消す対象を示すだけ）
        #[arg(long)]
        yes: bool,
        /// 消した後に VACUUM で容量を戻す（データベースを使うほかのプロセスがいるときは行わない）
        #[arg(long)]
        vacuum: bool,
    },
}

#[derive(Subcommand)]
enum CatalogAction {
    /// 条件ファイル（TOML）を取り込む
    Import { file: PathBuf },
    /// 取引所の公開 API から、売買ペア・最小注文数量・刻み・現在の手数料を取得して登録する（API キー不要）。
    /// 登録済みの手数料と違えば、今回確かめた時刻から始まる行を足し、改定日が分からない期間を記録する
    Sync {
        /// 取引所（bitbank / gmocoin）
        #[arg(long, default_value = "bitbank")]
        exchange: String,
        /// 登録するペア（例: btc_jpy。複数指定可。省略すると JPY 建てのペアすべて）
        #[arg(long = "pair")]
        pairs: Vec<String>,
        /// 銘柄リストの名前。--asset の銘柄を加える（なければ作る。加えた銘柄はいつの時点でもリストにあるものとする）
        #[arg(long, requires = "assets")]
        watchlist: Option<String>,
        /// 銘柄リストに加える銘柄（例: BTC。複数指定可）
        #[arg(long = "asset", requires = "watchlist")]
        assets: Vec<String>,
        /// 前に確かめてから、この時間（時間単位）より長く空いていれば、その期間を「確かめていない期間」として記録する
        #[arg(long, default_value_t = 24)]
        unchecked_hours: u32,
        /// 手数料の行がまだないペアについて、取得した手数料をこの日時から有効な行として登録する
        /// （この日時から変わっていないとみなす場合。その間は「確かめていない期間」として記録する。
        /// YYYY-MM-DD は JST の 0 時、または RFC 3339）。省略すると今から
        #[arg(long)]
        since: Option<String>,
    },
    /// 手数料の行がない期間と、確かめられていない期間（公開 API で改定を見つけた期間など）を一覧にする
    Gaps {
        /// 取引所（省略するとすべて）
        #[arg(long)]
        exchange: Option<String>,
        /// ペア（例: btc_jpy。省略すると登録済みのペアすべて）
        #[arg(long)]
        pair: Option<String>,
        /// 調べる期間の開始（YYYY-MM-DD は JST の 0 時、または RFC 3339）。省略するとそのペアの最も古いローソク足から
        #[arg(long)]
        from: Option<String>,
        /// 調べる期間の終わり（この時刻を含まない）。省略すると現在
        #[arg(long)]
        to: Option<String>,
    },
}

/// ログの出力先を用意する。標準エラー出力には常に出し、`--log-file` があればファイルにも追記する。
/// ログに出すのは判断時刻・銘柄・件数・エラーの内容だけで、秘密情報（API キーなど）は出さない
/// （デモ段階は公開 API だけを使い、秘密情報を持たない。本番に備えて、出す項目はメッセージで明示的に選ぶ）。
fn init_logging(path: Option<&PathBuf>) -> Result<()> {
    use std::io::Write;
    use std::sync::Mutex;
    let file = match path {
        Some(p) => {
            if let Some(dir) = p.parent()
                && !dir.as_os_str().is_empty()
            {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("{} を作れません", dir.display()))?;
            }
            Some(Arc::new(Mutex::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .with_context(|| format!("ログファイル {} を開けません", p.display()))?,
            )))
        }
        None => None,
    };
    struct Tee(Option<Arc<Mutex<File>>>);
    impl Tee {
        fn with_file(&self, op: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
            match &self.0 {
                None => Ok(()),
                Some(f) => op(&mut *f
                    .lock()
                    .map_err(|_| io::Error::other("ログファイルのロックに失敗しました"))?),
            }
        }
    }
    impl Write for Tee {
        // 片方が失敗しても、もう片方には書く（標準エラー出力が閉じても、ログファイルには残す）
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let err = io::stderr().write_all(buf);
            let file = self.with_file(|f| f.write_all(buf));
            err.and(file).map(|()| buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            let err = io::stderr().flush();
            let file = self.with_file(|f| f.flush());
            err.and(file)
        }
    }
    let ansi = file.is_none();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .with_ansi(ansi)
        .with_writer(move || Tee(file.clone()))
        .init();
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging(cli.log_file.as_ref())?;
    // 失敗の理由もログに残す（長期稼働のデモで、ログファイルだけを見て原因を追えるように）
    run(cli).inspect_err(|e| tracing::error!("{e:#}"))
}

fn run(cli: Cli) -> Result<()> {
    // 前の復元が途中で止まっていれば、データベースを使う前に止める（復元のやり直しと写しの確認は除く、#34）
    if !matches!(
        &cli.command,
        Command::Db {
            action: DbAction::Restore { .. } | DbAction::CheckBackup { .. },
        }
    ) {
        storage::backup::check_no_pending_restore(&cli.db)?;
    }
    // データベースを使う間は共有のロックを持つ（復元は占有で取り、使っているプロセスがあれば拒否する。#31）
    let db_lock = match &cli.command {
        Command::Db {
            action: DbAction::Restore { .. } | DbAction::CheckBackup { .. } | DbAction::Vacuum,
        } => None,
        // VACUUM するときは、ほかのプロセスがいないことを確かめるため占有で取る（下で取る）
        Command::Runs {
            action: RunsAction::Delete { vacuum: true, .. },
        } => None,
        _ => Some(
            daemon::try_lock_db_shared(&daemon::db_lock_path(&daemon::canonical_path(&cli.db)?))?
                .with_context(|| {
                format!("データベース {} を復元中のため使えません", cli.db.display())
            })?,
        ),
    };
    // ロックを取った後にも確かめる（確かめてからロックを取るまでの間に、復元が始まって途中で止まった
    // 場合に備えて。ロックを持つ間は復元が印を作れないので、この後は変わらない、#34）
    if db_lock.is_some() {
        storage::backup::check_no_pending_restore(&cli.db)?;
    }
    match cli.command {
        Command::Db {
            action:
                DbAction::Backup {
                    to,
                    keep,
                    state_file,
                },
        } => {
            let db = Db::open(&cli.db)?;
            // 状態ファイルはこのデータベースのものとして読む（別のデータベースの実行を指していれば記録しない、#42）
            let db_id = db.identity()?;
            let state = state_file
                .as_deref()
                .map(|p| daemon::StateFile::new(p).for_db(db_id.clone()));
            let r = storage::backup::backup(&db, &cli.db, &to, keep, state.as_ref())?;
            println!("写しを作りました: {}", r.path.display());
            if let Some(id) = r.state_recorded {
                println!("状態ファイルの実行 {id} を写しの隣に残しました");
            }
            if let Some(why) = &r.state_skipped {
                tracing::warn!(
                    "{why}。状態ファイルの記録は写しの隣に残しませんでした（状態ファイルとデータベースが合っているか確かめてください）"
                );
            }
            print_check(&r.check);
            for p in &r.removed {
                println!("古い写しを消しました: {}", p.display());
            }
            if let Some(why) = &r.prune_skipped {
                tracing::warn!("{why}");
            }
            if !r.check.ok {
                bail!("作った写しの確認で問題が見つかりました");
            }
        }
        Command::Db {
            action: DbAction::Vacuum,
        } => {
            let path = daemon::canonical_path(&cli.db)?;
            let _lock = daemon::try_lock_db_exclusive(&daemon::db_lock_path(&path))?.with_context(
                || {
                    format!(
                        "データベース {} をほかのプロセス（デモ・バックアップなど）が使っているため、VACUUM できません。止めてから行ってください",
                        cli.db.display()
                    )
                },
            )?;
            storage::backup::check_no_pending_restore(&cli.db)?;
            let db = Db::open(&cli.db)?;
            print_vacuum(&storage::runs::vacuum(db.conn())?);
        }
        Command::Runs {
            action:
                RunsAction::List {
                    parent,
                    all,
                    mode,
                    status,
                },
        } => {
            let db = Db::open(&cli.db)?;
            print!(
                "{}",
                storage::runs::list_table(
                    db.conn(),
                    &storage::runs::ListFilter {
                        parent,
                        all,
                        mode,
                        status,
                    }
                )?
            );
        }
        Command::Runs {
            action:
                RunsAction::Delete {
                    runs,
                    mode,
                    status,
                    started_before,
                    started_after,
                    include_paper,
                    include_running,
                    yes,
                    vacuum,
                },
        } => {
            let path = daemon::canonical_path(&cli.db)?;
            let lock_path = daemon::db_lock_path(&path);
            // VACUUM するなら占有のロックを試す。取れなければ（ほかのプロセスが使っている）消すだけにする
            let exclusive = if vacuum && yes {
                daemon::try_lock_db_exclusive(&lock_path)?
            } else {
                None
            };
            let _shared = match (&exclusive, vacuum) {
                (None, true) => {
                    Some(daemon::try_lock_db_shared(&lock_path)?.with_context(|| {
                        format!("データベース {} を復元中のため使えません", cli.db.display())
                    })?)
                }
                _ => None,
            };
            // ロックを取った後に、前の復元が途中で止まっていないことを確かめる（#34）
            storage::backup::check_no_pending_restore(&cli.db)?;
            let parse = |s: Option<String>| -> Result<Option<i64>> {
                Ok(s.as_deref()
                    .map(Timestamp::parse)
                    .transpose()?
                    .map(|t| t.ms()))
            };
            let sel = storage::runs::Selection {
                runs,
                mode,
                status,
                started_before: parse(started_before)?,
                started_after: parse(started_after)?,
            };
            let db = Db::open(&cli.db)?;
            let plan = storage::runs::delete_runs(
                db.conn(),
                Some(&path),
                &sel,
                storage::runs::DeleteOptions {
                    include_paper,
                    include_running,
                },
                yes,
            )?;
            print!("{}", storage::runs::plan_text(&plan));
            if plan.applied && plan.delete.iter().any(|r| r.mode == "paper") {
                println!(
                    "※ デモの実行を消しました。その実行 ID を書いた状態ファイル（paper --state-file）があれば、消してから起動してください。"
                );
            }
            // 消したときだけ VACUUM する（消すものがなければ作り直さない）
            if vacuum && plan.applied {
                match exclusive {
                    Some(_) => {
                        let r = storage::runs::vacuum(db.conn()).context(
                            "記録は消しました（確定済み）が、VACUUM は終わっていません。原因（空き容量など）を解消してから、runs delete ではなく db vacuum だけを行ってください",
                        )?;
                        print_vacuum(&r);
                    }
                    None => println!(
                        "※ データベースをほかのプロセスが使っているため、VACUUM は行いませんでした。止めてから db vacuum で容量を戻してください。"
                    ),
                }
            } else if plan.applied {
                println!(
                    "※ ファイルの大きさは、db vacuum（または --vacuum）で空いたページを戻すまで変わりません。"
                );
            }
        }
        Command::Db {
            action: DbAction::CheckBackup { file },
        } => {
            let c = storage::backup::verify(&file)?;
            print_check(&c);
            if !c.ok {
                bail!("写し {} に問題があります", file.display());
            }
        }
        Command::Db {
            action:
                DbAction::Restore {
                    file,
                    yes,
                    state_file,
                },
        } => {
            let c = storage::backup::verify(&file)?;
            print_check(&c);
            if !c.ok {
                bail!("写し {} が壊れているため復元しません", file.display());
            }
            // 確認だけのときも、実際の復元と同じ基準（このプログラムで開けるスキーマか）で確かめる
            storage::backup::check_restorable(&c, &file)?;
            // 一時ファイルに写して、起動時と同じ確認（必要なテーブル・古い版の移行）を通ることも確かめる
            storage::backup::check_openable(&cli.db, &file)?;
            // 写しの隣の状態ファイルの記録（<写し>.state）は、置き換える前に読んで確かめる
            // （読めない記録や、写しにない実行を指す記録のために、データベースだけ置き換わった
            //   状態や、次の起動が止まる状態にしないように）
            let companion = storage::backup::state_companion(&file);
            let state_rec: Option<(i64, Option<String>)> = match &state_file {
                Some(_) if companion.exists() => {
                    let (id, recorded_db) =
                        daemon::parse_state(&std::fs::read_to_string(&companion)?)
                            .with_context(|| format!("{} を読めません", companion.display()))?;
                    // 記録が、この写しのデータベース（識別子）のものか確かめる（#42）
                    if let Some(rec) = &recorded_db
                        && storage::identity_of_file(&file)
                            .with_context(|| {
                                format!("写し {} の識別子を読めません", file.display())
                            })?
                            .as_deref()
                            != Some(rec.as_str())
                    {
                        bail!(
                            "{} は別のデータベース（識別子 {rec}）の記録です。写し {} と組み合わせて復元しません（--state-file を付けずに復元し、状態ファイルを手で合わせてください）",
                            companion.display(),
                            file.display()
                        );
                    }
                    if !storage::backup::has_paper_run(&file, id)? {
                        bail!(
                            "{} の実行 {id} が写しに状態ファイルで続けられるデモの実行（複数候補・総当たりの親や候補でないもの）として見つからないため、復元しません（--state-file を付けずに復元し、状態ファイルを手で合わせてください）",
                            companion.display()
                        );
                    }
                    Some((id, recorded_db))
                }
                _ => None,
            };
            let state_id = state_rec.as_ref().map(|(id, _)| *id);
            if !yes {
                println!(
                    "--yes を付けると、{} を写しで置き換えます（今のデータベースは同じ場所に .before-restore-<時刻>.bak として残します）。デモなどデータベースを使うプロセスを止めてから行ってください",
                    cli.db.display()
                );
                if let Some(id) = state_id {
                    println!("状態ファイルは実行 {id} に合わせます");
                }
                return Ok(());
            }
            // 状態ファイルを使っているデモ（状態ファイルのロックを持つ）があれば、置き換えない。
            // ロックは状態ファイルを合わせ終わるまで持つ
            // 同じ StateFile で書く（ロックを取ったときの場所に書く、#34）
            let state = state_file.as_deref().map(daemon::StateFile::new);
            let _state_lock = match &state {
                Some(s) => Some(s.lock()?),
                None => None,
            };
            // 状態ファイルを合わせ終わるまでデータベースのロックを持つ（その間にデモが古い状態ファイルで始まらないように）
            let state_path = state_file
                .as_deref()
                .map(daemon::canonical_path)
                .transpose()?;
            // 置き換えに使う一時ファイルでも、記録の識別子・実行を確かめ直す（上で確かめた後に
            // 写しが替わっても、記録と違うデータベースを復元しないように、#42）
            let expected = state_rec
                .as_ref()
                .map(|(id, db)| storage::backup::ExpectedState {
                    run_id: *id,
                    db_id: db.as_deref(),
                });
            let restored =
                storage::backup::restore_checked(&cli.db, &file, state_path.as_deref(), expected)?;
            match &restored.kept {
                Some(kept) => println!(
                    "復元しました。置き換える前のデータベース: {}",
                    kept.display()
                ),
                None => println!("復元しました（置き換える前のデータベースはありませんでした）"),
            }
            // 置き換える前の組を持ち主だけの権限にできなかったら知らせる（閲覧のグループが読めるまま、#43）
            for (p, why) in &restored.not_private {
                eprintln!(
                    "※ 置き換える前の組 {} を持ち主だけが読める権限にできませんでした（{why}）。閲覧のグループが読めるままなので、`chmod 600 {}` で直すか、確かめ終えたら消してください",
                    p.display(),
                    p.display()
                );
            }
            if let (Some(p), Some(st)) = (&state_file, &state) {
                match state_id {
                    Some(id) => {
                        // 復元したデータベースの識別子を一緒に記録する（#42）
                        let restored_id = Db::open(&cli.db)?.identity()?;
                        st.clone().for_db(restored_id).write(id).with_context(|| {
                            format!(
                                "データベースは復元しましたが、状態ファイル {} を実行 {id} に合わせられませんでした。デモを始める前に合わせてください",
                                p.display()
                            )
                        })?;
                        println!("状態ファイル {} を実行 {id} に合わせました", p.display());
                    }
                    None => println!(
                        "写しの隣に状態ファイルの記録（{}）がないため、状態ファイル {} は変えていません。写しにある実行を report などで確かめ、続ける実行の ID を書くか、新しく始めるなら状態ファイルを消してから起動してください",
                        companion.display(),
                        p.display()
                    ),
                }
            }
            // 状態ファイルを合わせ終えたので、復元の途中を示す印を消してからロックを手放す
            restored.finish()?;
        }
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
        Command::Catalog {
            action:
                CatalogAction::Sync {
                    exchange,
                    pairs,
                    watchlist,
                    assets,
                    unchecked_hours,
                    since,
                },
        } => {
            let db = Db::open(&cli.db)?;
            let api = sync::fetch(&exchange)?;
            let now = Timestamp(chrono::Utc::now().timestamp_millis());
            let opts = sync::SyncOptions {
                register: true,
                pairs: (!pairs.is_empty()).then_some(pairs),
                unchecked_after_ms: i64::from(unchecked_hours) * 3_600_000,
                since: since.as_deref().map(Timestamp::parse).transpose()?,
            };
            let r = sync::apply(db.conn(), &api, now, &opts)?;
            println!(
                "{exchange} の公開 API から、売買ペア {} 件を登録しました（手数料: 一致 {} 件、新しい行 {} 件）",
                r.instruments,
                r.confirmed,
                r.added.len()
            );
            for line in sync_lines(&exchange, &r) {
                println!("  {line}");
            }
            if let Some(name) = watchlist {
                let n = sync::add_to_watchlist(db.conn(), &name, &assets)?;
                println!("銘柄リスト {name} に {n} 件を加えました");
            }
            if r.periods.iter().any(|u| u.changed) {
                println!(
                    "改定日が分からない期間は、その期間にかかるバックテストを止めます。改定日を公式のお知らせで確かめ、その日からの行を条件ファイルに足して `catalog import` で取り込んでください"
                );
            }
        }
        Command::Catalog {
            action:
                CatalogAction::Gaps {
                    exchange,
                    pair,
                    from,
                    to,
                },
        } => {
            let db = Db::open(&cli.db)?;
            let catalog = Catalog::load(db.conn())?;
            let now = Timestamp(chrono::Utc::now().timestamp_millis());
            let to = to
                .as_deref()
                .map(Timestamp::parse)
                .transpose()?
                .unwrap_or(now);
            let from = from.as_deref().map(Timestamp::parse).transpose()?;
            if let Some(f) = from
                && f >= to
            {
                bail!("--from には --to（省略時は現在）より前の時刻を指定してください");
            }
            let pairs: Vec<(String, String)> = db
                .conn()
                .prepare(
                    "SELECT exchange, pair FROM instruments
                     WHERE (?1 IS NULL OR exchange = ?1) AND (?2 IS NULL OR pair = ?2)
                     ORDER BY exchange, pair",
                )?
                .query_map(rusqlite::params![exchange, pair], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            if pairs.is_empty() {
                bail!(
                    "登録済みの売買ペアがありません（先に catalog sync か catalog import で登録してください）"
                );
            }
            let mut found = 0usize;
            for (ex, p) in &pairs {
                // 調べ始め: 指定がなければ、そのペアの最も古いローソク足から（足がなければ行がない期間は調べない）
                let start = match from {
                    Some(f) => Some(f),
                    None => db
                        .conn()
                        .query_row(
                            "SELECT MIN(open_time) FROM candles WHERE exchange = ?1 AND pair = ?2",
                            [ex, p],
                            |r| r.get::<_, Option<i64>>(0),
                        )?
                        .map(Timestamp),
                };
                let mut lines = Vec::new();
                if let Some(s) = start.filter(|s| *s < to) {
                    for (a, b) in catalog.missing_fee_periods(ex, p, s, to) {
                        lines.push(format!(
                            "手数料の行がない期間 {}〜{}",
                            a.to_jst_string(),
                            b.to_jst_string()
                        ));
                    }
                }
                for u in catalog.unverified_fee_periods(
                    Some(ex),
                    Some(p),
                    start.unwrap_or(Timestamp(i64::MIN)),
                    to,
                ) {
                    lines.push(unverified_line(u));
                }
                if !lines.is_empty() {
                    println!("{ex} {p}:");
                    for l in &lines {
                        println!("  {l}");
                    }
                    found += lines.len();
                }
            }
            if found == 0 {
                println!(
                    "手数料の行がない期間・確かめられていない期間は見つかりませんでした（{} ペア）",
                    pairs.len()
                );
            }
        }
        Command::Ui { port, viewer_port } => run_ui(&cli.db, port, viewer_port)?,
        Command::Setup {
            exchange,
            assets,
            watchlist,
            benchmarks,
            since,
            initial_jpy,
            out,
            force,
            yes,
        } => run_setup(
            &cli.db,
            SetupArgs {
                exchange,
                assets,
                watchlist,
                benchmarks,
                since,
                initial_jpy,
                out,
                force,
                yes,
            },
        )?,
        Command::Fetch {
            exchange,
            pair,
            interval,
            from,
            to,
        } => {
            let src = market_data::public_source(&exchange)?;
            let db = Db::open(&cli.db)?;
            let iv = Interval::parse(&interval)?;
            let range = TimeRange::new(Timestamp::parse(&from)?, Timestamp::parse(&to)?)?;
            ensure_instrument(&db, &exchange, &pair)?;
            let candles = src.fetch(&pair, iv, range)?;
            let now = Timestamp(chrono::Utc::now().timestamp_millis());
            let n = upsert_candles(
                db.conn(),
                &exchange,
                &pair,
                iv,
                &candles,
                &format!("{exchange}_public"),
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
            let catalog = Catalog::load(db.conn())?;
            if config.len() == 1 {
                let (_, cfg, mut strategy) = load_candidate(&config[0], "バックテスト")?;
                warn_fee_gaps(&catalog, &cfg, strategy.as_ref());
                let r = run_backtest(&db, &catalog, strategy.as_mut(), &cfg)?;
                println!("実行 {} を記録しました（判断 {} 回）\n", r.run_id, r.ticks);
                print!("{}", report::summary(db.conn(), r.run_id)?);
            } else {
                let mut candidates = load_candidates(&config, "バックテスト", None)?;
                for c in &candidates {
                    warn_fee_gaps(&catalog, &c.cfg, c.strategy.as_ref());
                }
                let r = run_backtest_set(&db, &catalog, &mut candidates)?;
                print_set_result(&r);
                if r.all_failed() {
                    bail!(
                        "すべての候補が失敗しました（親の実行 {} は failed）",
                        r.parent_run_id
                    );
                }
                print!(
                    "{}",
                    report::risk::risk_table(
                        db.conn(),
                        &report::children_of(db.conn(), r.parent_run_id)?,
                        &report::risk::RiskOptions::default(),
                    )?
                );
            }
        }
        Command::Paper {
            config,
            until,
            max_ticks,
            settle_secs,
            retries,
            retry_secs,
            snapshot_levels,
            resume,
            force_running,
            state_file,
            no_fee_check,
            unchecked_hours,
        } => {
            let db = Db::open(&cli.db)?;
            if (resume.is_some() || state_file.is_some()) && config.len() != 1 {
                bail!(
                    "--resume・--state-file では --config を 1 つだけ指定してください（複数候補のデモの再開には対応していません）"
                );
            }
            // 続ける実行を決め、実行のロックを取る（同じ実行を 2 つのプロセスで動かさない。#31）
            // 状態ファイルはこのデータベースのものとして読み書きする（別のデータベースの実行を指していれば
            // 止める、#42）
            let db_id = db.identity()?;
            let state = state_file.map(|p| daemon::StateFile::new(p).for_db(db_id.clone()));
            // 同じ状態ファイルで 2 つのプロセスが起動しないよう、判断の前に状態ファイルのロックを取って終わるまで持つ
            let _state_lock = state.as_ref().map(|s| s.lock()).transpose()?;
            let run_lock: Rc<RefCell<Option<daemon::FileLock>>> = Rc::new(RefCell::new(None));
            let (resume, force_running) = match &state {
                Some(s) => match daemon::plan_start(db.conn(), s)? {
                    daemon::StartPlan::Abandon { run_id, .. } => {
                        // 最初の判断時刻の前に止まった実行は続けられない（状態の写しがない）。
                        // ほかで動いていないこと（ロック）を確かめてから aborted にし、新しく始める
                        let _lock = daemon::lock_run(&cli.db, run_id)?;
                        // ロックを取る前に読んだ判断を、ロックを取った後に確かめ直す（その間に別の
                        // プロセスが状態の写し・判断を記録して終えていれば、捨てずに起動をやり直す）
                        let stale_running = daemon::confirm_abandon(db.conn(), s, run_id)?;
                        if stale_running {
                            daemon::abandon(db.conn(), run_id)?;
                        }
                        s.remove()?;
                        tracing::warn!(
                            "実行 {run_id} は最初の判断時刻の前に止まっていた（状態の写しがない）ため、再開せずに新しく始めます"
                        );
                        (None, false)
                    }
                    daemon::StartPlan::New => {
                        tracing::info!(
                            "状態ファイル {} に続ける実行がないため、新しく始めます",
                            s.path().display()
                        );
                        (None, false)
                    }
                    daemon::StartPlan::Resume {
                        run_id,
                        stale_running,
                    } => {
                        *run_lock.borrow_mut() = Some(daemon::lock_run(&cli.db, run_id)?);
                        if stale_running {
                            tracing::warn!(
                                "実行 {run_id} は running のまま残っていましたが、ほかのプロセスでは動いていない（実行のロックを取れた）ため再開します"
                            );
                        }
                        (Some(run_id), stale_running)
                    }
                },
                None => {
                    if let Some(id) = resume {
                        *run_lock.borrow_mut() = Some(daemon::lock_run(&cli.db, id)?);
                    }
                    (resume, force_running)
                }
            };
            let now = Timestamp(chrono::Utc::now().timestamp_millis());
            let to = match (until.as_deref(), resume) {
                (Some(u), _) => Timestamp::parse(u)?,
                // 再開で --until がなければ、元の実行の期間の終わりをそのまま使う
                (None, Some(id)) => {
                    let to: Option<i64> = db
                        .conn()
                        .query_row("SELECT data_to FROM runs WHERE run_id = ?1", [id], |r| {
                            r.get(0)
                        })
                        .optional()?
                        .flatten();
                    Timestamp(to.with_context(|| format!("実行 {id} が見つかりません"))?)
                }
                // 期限なし（中断するまで）
                (None, None) => now.plus_ms(100 * 366 * 86_400_000),
            };
            let range = TimeRange::new(now, to)
                .context("--until には現在より後の時刻を指定してください")?;
            let mut candidates = load_candidates(&config, "デモ運用", Some(range))?;
            let exchange = candidates[0].cfg.exchange.clone();
            let interval = candidates[0].cfg.interval;
            // 最初の判断の前に、公開 API で現在の手数料を確かめる（#47）。違えば今から始まる行を足して続ける。
            // 照合した時刻を実行の期間の始まり（now）にそろえ、最初の判断が確かめられていない期間に入らないようにする
            if !no_fee_check {
                check_fees_on_start(
                    db.conn(),
                    &exchange,
                    now,
                    i64::from(unchecked_hours) * 3_600_000,
                );
            }
            let catalog = Catalog::load(db.conn())?;
            let candles = market_data::public_source(&exchange)?;
            let books = market_data::public_book_source(&exchange)?;
            let stop = Arc::new(AtomicBool::new(false));
            {
                let stop = stop.clone();
                ctrlc::set_handler(move || {
                    tracing::info!("中断の合図を受け取りました。次の区切りで終了します");
                    stop.store(true, Ordering::SeqCst);
                })
                .context("Ctrl+C の受け付けを設定できません")?;
            }
            tracing::info!(
                "デモ運用を{}（{} {}、{}{}）。Ctrl+C で中断できます",
                match resume {
                    Some(id) => format!("再開します（実行 {id}）"),
                    None => "開始します".to_string(),
                },
                exchange,
                interval.as_str(),
                match until {
                    Some(_) => format!("{} まで", to.to_jst_string()),
                    None => "中断するまで".to_string(),
                },
                if candidates.len() > 1 {
                    format!("、候補 {} 件", candidates.len())
                } else {
                    String::new()
                }
            );
            let opts = PaperOptions {
                candles: candles.as_ref(),
                books,
                clock: None,
                stop,
                settle: Duration::from_secs(settle_secs),
                retries,
                retry_wait: Duration::from_secs(retry_secs),
                max_ticks,
                snapshot_levels,
                on_started: (candidates.len() == 1).then(|| {
                    let (db_path, state, lock) = (cli.db.clone(), state.clone(), run_lock.clone());
                    let conn = db.conn();
                    Box::new(move |run_id: i64| -> crypto_analyzer::Result<()> {
                        // 新しく始めた実行は、ここで実行のロックを取る（再開では先に取っている）。
                        // 登録からロックまでの間に消されていないことも確かめる（#32）
                        if lock.borrow().is_none() {
                            *lock.borrow_mut() =
                                Some(daemon::lock_new_run(conn, &db_path, run_id)?);
                        }
                        if let Some(s) = &state {
                            s.write(run_id)?;
                        }
                        Ok(())
                    })
                        as Box<dyn FnMut(i64) -> crypto_analyzer::Result<()> + '_>
                }),
            };
            if candidates.len() == 1 {
                let c = &mut candidates[0];
                let r = match resume {
                    Some(run_id) => resume_paper(
                        &db,
                        &catalog,
                        c.strategy.as_mut(),
                        &c.cfg,
                        opts,
                        ResumeOptions {
                            run_id,
                            force_running,
                        },
                    )?,
                    None => run_paper(&db, &catalog, c.strategy.as_mut(), &c.cfg, opts)?,
                };
                println!(
                    "実行 {} を {} で終えました（判断 {} 回、足が揃わず見送り {} 回{}）\n",
                    r.run_id,
                    r.status,
                    r.ticks,
                    r.skipped,
                    if resume.is_some() {
                        format!("、中断していた間に処理しなかった判断時刻 {} 回", r.missed)
                    } else {
                        String::new()
                    }
                );
                // 期間の終わりまで終えたら、続ける実行はないので状態ファイルを消す
                if r.status == "finished"
                    && let Some(s) = &state
                    && s.read()? == Some(r.run_id)
                {
                    s.remove()?;
                }
                print!("{}", report::summary(db.conn(), r.run_id)?);
            } else {
                let r = run_paper_set(&db, &catalog, &mut candidates, opts, Some(&cli.db))?;
                print_set_result(&r);
                if r.all_failed() {
                    bail!(
                        "すべての候補が失敗しました（親の実行 {} は failed）",
                        r.parent_run_id
                    );
                }
                print!(
                    "{}",
                    report::risk::risk_table(
                        db.conn(),
                        &report::children_of(db.conn(), r.parent_run_id)?,
                        &report::risk::RiskOptions::default(),
                    )?
                );
            }
        }
        Command::BookStats {
            exchange,
            pair,
            notional,
        } => {
            let db = Db::open(&cli.db)?;
            let st = report::book::book_stats(db.conn(), &exchange, &pair, parse_dec(&notional)?)?;
            print!("{}", report::book::book_stats_text(&st));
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
        Command::Evaluate {
            config,
            out,
            write_config,
        } => {
            let db = Db::open(&cli.db)?;
            let text = std::fs::read_to_string(&config)
                .with_context(|| format!("{} を読めません", config.display()))?;
            let file = RunFile::parse(&text)?;
            let cfg =
                file.to_run_config(option_env!("CRYPTO_ANALYZER_GIT_HASH").map(str::to_string))?;
            let catalog = Catalog::load(db.conn())?;
            let spec = file.walk_forward_spec(|| {
                walk_forward::data_range(&db, &catalog, &cfg.exchange, cfg.interval, &cfg.watchlist)
            })?;
            // 書き出し先は実行の前に確かめる（長い評価の後で書けないと分からないように）
            for path in out.iter().chain(write_config.iter()) {
                if path.exists() {
                    bail!(
                        "{} は既にあります。結果は新しいファイルに書き出します（上書きしません）",
                        path.display()
                    );
                }
            }
            if let (Some(a), Some(b)) = (&out, &write_config)
                && same_target(a, b)
            {
                bail!(
                    "--out と --write-config に同じファイル（{}）は指定できません",
                    a.display()
                );
            }
            let windows = spec.windows()?;
            eprintln!(
                "{} 通りの組み合わせを、窓 {} 件（提案の窓を含む）で実行します（実行 {} 回）",
                spec.combos.len(),
                windows.len(),
                spec.combos.len()
                    * windows
                        .iter()
                        .map(|w| 1 + usize::from(w.test.is_some()))
                        .sum::<usize>()
            );
            let parent = walk_forward::run_walk_forward(&db, &catalog, &cfg, &spec)?;
            print!(
                "{}",
                report::walk_forward::walk_forward_table(db.conn(), parent)?
            );
            if let Some(path) = out {
                // 実行中に同じ名前のファイルができていても上書きしない
                let f = File::create_new(&path)
                    .with_context(|| format!("{} を作成できません", path.display()))?;
                let n = report::walk_forward::walk_forward_csv(db.conn(), parent, f)?;
                eprintln!("{n} 行を {} に出力しました", path.display());
            }
            if let Some(path) = write_config {
                let r = report::walk_forward::walk_forward_report(db.conn(), parent)?;
                let Some(i) = r.proposal.selected else {
                    bail!("評価の基準に合う組み合わせがなかったため、設定ファイルは書き出しません");
                };
                let header = proposal_header(&file, &r, i, &config);
                let out_text =
                    crypto_analyzer::config::proposed_config(&text, &r.params[i], &header)?;
                publish_new_file(&path, out_text.as_bytes())?;
                eprintln!(
                    "提案した係数で {} を書き出しました（反映の記録は先頭の注釈）。動いているデモには反映しません",
                    path.display()
                );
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
            if strategy.starts_with("wf:") {
                print!(
                    "{}",
                    report::walk_forward::walk_forward_table(db.conn(), run)?
                );
                return Ok(());
            }
            if strategy.starts_with("set:") {
                print!(
                    "{}",
                    report::risk::risk_table(
                        db.conn(),
                        &report::children_of(db.conn(), run)?,
                        &report::risk::RiskOptions::default(),
                    )?
                );
                return Ok(());
            }
            print!("{}", report::summary(db.conn(), run)?);
            let income = report::tax::yearly_income(db.conn(), run)?;
            if !income.is_empty() {
                println!(
                    "年別の所得（ステーキング報酬・貸借料、受取時の時価。税務上の扱いは要確認）:"
                );
                for y in income {
                    println!(
                        "  {} {} {}: 数量 {}  {} 円",
                        y.year,
                        y.asset,
                        y.kind,
                        y.qty.normalize(),
                        y.jpy.round_dp(0)
                    );
                }
            }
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
        Command::Compare {
            mut runs,
            peers_of,
            rule_peers_of,
            scenario_peers_of,
            children_of,
            out,
            haircut,
            unprotected_haircut,
        } => {
            let db = Db::open(&cli.db)?;
            let rate = |s: &str| -> Result<Decimal> {
                let v = parse_dec(s)?;
                if v < Decimal::ZERO || v > Decimal::ONE {
                    bail!("損失率は 0 以上 1 以下で指定してください: {s}");
                }
                Ok(v)
            };
            let h = match (haircut.as_deref(), unprotected_haircut.as_deref()) {
                (None, None) => None,
                (p, u) => Some(report::FailureHaircut {
                    protected: rate(p.unwrap_or("0"))?,
                    unprotected: rate(u.unwrap_or("1"))?,
                }),
            };
            if let Some(base) = peers_of {
                runs.extend(report::exchange_peers(db.conn(), base)?);
            }
            if let Some(base) = rule_peers_of {
                runs.extend(report::rule_peers(db.conn(), base)?);
            }
            if let Some(base) = scenario_peers_of {
                runs.extend(report::scenario_peers(db.conn(), base)?);
            }
            if let Some(parent) = children_of {
                runs.extend(report::children_of(db.conn(), parent)?);
            }
            // 指定順を保ったまま重複を除く
            let mut seen = std::collections::HashSet::new();
            runs.retain(|r| seen.insert(*r));
            if runs.is_empty() {
                bail!(
                    "--run・--peers-of・--rule-peers-of・--scenario-peers-of・--children-of のいずれかで比較する実行を指定してください"
                );
            }
            print!("{}", report::compare_table(db.conn(), &runs, h)?);
            if let Some(path) = out {
                let f = File::create(&path)
                    .with_context(|| format!("{} を作成できません", path.display()))?;
                let n = report::compare_csv(db.conn(), &runs, h, f)?;
                eprintln!("{n} 行を {} に出力しました", path.display());
            }
        }
        Command::Risk {
            mut runs,
            children_of,
            window_days,
            as_of,
            bucket_by,
            levels,
            sort,
            out,
            exclude_gaps,
            min_days,
        } => {
            let db = Db::open(&cli.db)?;
            if let Some(parent) = children_of {
                runs.extend(report::children_of(db.conn(), parent)?);
            }
            let mut seen = std::collections::HashSet::new();
            runs.retain(|r| seen.insert(*r));
            if runs.is_empty() {
                bail!("--run か --children-of で並べる実行を指定してください");
            }
            let levels = levels
                .iter()
                .map(|v| parse_dec(v.trim()))
                .collect::<std::result::Result<Vec<Decimal>, _>>()?;
            if levels.iter().any(|v| *v < Decimal::ZERO) || levels.windows(2).any(|w| w[0] >= w[1])
            {
                bail!("--levels は 0 以上の値を小さい順に指定してください");
            }
            let opts = report::risk::RiskOptions {
                as_of: as_of.as_deref().map(Timestamp::parse).transpose()?,
                window_days,
                bucket_by: report::risk::RiskMeasure::parse(&bucket_by)?,
                levels,
                sort: report::risk::RiskSort::parse(&sort)?,
                exclude_gaps,
                min_days,
            };
            print!("{}", report::risk::risk_table(db.conn(), &runs, &opts)?);
            if let Some(path) = out {
                // 既存のファイル（--db の DB など）を上書きしないよう、新しいファイルとしてだけ作る
                let f = File::create_new(&path).with_context(|| {
                    format!(
                        "{} を作成できません（既にあるファイルには書き出しません）",
                        path.display()
                    )
                })?;
                let n = report::risk::risk_csv(db.conn(), &runs, &opts, f)?;
                eprintln!("{n} 行を {} に出力しました", path.display());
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

/// 確かめられていない期間 1 つを、一覧の 1 行にする（#47）。
fn unverified_line(u: &UnverifiedFeePeriod) -> String {
    let span = format!("{}〜{}", u.from.to_jst_string(), u.to.to_jst_string());
    if !u.changed {
        return format!(
            "手数料を確かめていない期間 {span}（この間に改定されていても検出できません。改定されて元に戻った場合も含みます）"
        );
    }
    let values = match (u.old, u.new) {
        (Some((om, ot)), Some((nm, nt))) => format!(
            "maker {} / taker {} → maker {} / taker {}",
            fmt_dec(om),
            fmt_dec(ot),
            fmt_dec(nm),
            fmt_dec(nt)
        ),
        _ => "値の記録なし".to_string(),
    };
    if u.resolved {
        format!("改定日を補った期間 {span}（{values}）")
    } else {
        format!(
            "改定日が分からない期間 {span}（{values}。この期間にかかるバックテストは止まります。改定日からの行を条件ファイルに足してください）"
        )
    }
}

/// 公開 API との照合の結果を、知らせる行にする（#47）。
struct SetupArgs {
    exchange: Option<String>,
    assets: Vec<String>,
    watchlist: Option<String>,
    benchmarks: Vec<String>,
    since: Option<String>,
    initial_jpy: Option<String>,
    out: PathBuf,
    force: bool,
    yes: bool,
}

/// 質問して 1 行を読む。空の答え・入力の終わり・`--yes` なら既定値を返す。
fn ask(yes: bool, question: &str, default: &str) -> Result<String> {
    if yes {
        return Ok(default.to_string());
    }
    use std::io::Write as _;
    print!("{question} [{default}]: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let line = line.trim();
    Ok(if line.is_empty() { default } else { line }.to_string())
}

/// カンマ区切りの答えを分ける（空白では分けない。名前の中の空白を残すため）。
fn split_list(s: &str) -> Vec<String> {
    s.split([',', '、'])
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect()
}

/// 初回セットアップ（#54）。質問に答えて選び、`setup::run` で条件の登録・銘柄リスト・日足の取得を行い、
/// 実行設定ファイルを書く。
fn run_setup(db_path: &std::path::Path, a: SetupArgs) -> Result<()> {
    use crypto_analyzer::setup;

    // 実行設定ファイルの書き出し先がデータベースと同じなら、--force でも断る（データベースを壊さないように）
    // データベースに付くファイル（-wal・-shm・-journal・ロック）も同じ扱いにする
    let mut db_files = vec![db_path.to_path_buf(), daemon::db_lock_path(db_path)];
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut s = db_path.as_os_str().to_owned();
        s.push(suffix);
        db_files.push(PathBuf::from(s));
    }
    let same_db = db_files.iter().any(|f| {
        same_target(&a.out, f)
            || matches!((a.out.canonicalize(), f.canonicalize()), (Ok(x), Ok(y)) if x == y)
    });
    if same_db {
        bail!(
            "実行設定ファイルの書き出し先 {} は、データベース（とそれに付くファイル）と同じです。--out で別の名前を指定してください",
            a.out.display()
        );
    }
    // 実行設定ファイルを上書きするかは、公開 API に問い合わせる前に決める
    let mut overwrite = a.force;
    if a.out.exists() && !a.force {
        if a.yes {
            bail!(
                "{} はすでにあります（上書きするなら --force、別の名前なら --out）",
                a.out.display()
            );
        }
        let answer = ask(
            false,
            &format!(
                "{} はすでにあります。上書きしますか（y/n）",
                a.out.display()
            ),
            "n",
        )?;
        if !answer.eq_ignore_ascii_case("y") {
            bail!("止めました（別の名前にするなら --out で指定してください）");
        }
        overwrite = true;
    }
    println!("初回セットアップを始めます。[ ] の中は既定値で、何も入れずに Enter で使います。");
    let exchange = match a.exchange {
        Some(e) => e,
        None => ask(a.yes, "取引所（bitbank / gmocoin）", "bitbank")?,
    };
    println!("{exchange} の公開 API から売買ペアを取得しています…");
    let api = sync::fetch(&exchange)?;
    let mut bases: Vec<&str> = api
        .pairs
        .iter()
        .filter(|p| p.enabled)
        .map(|p| p.base.as_str())
        .collect();
    bases.sort_unstable();
    bases.dedup();
    let assets = if a.assets.is_empty() {
        println!("売買できる銘柄: {}", bases.join(", "));
        split_list(&ask(
            a.yes,
            "検証する銘柄（カンマ区切り。BTC は常に含まれます）",
            setup::REQUIRED_ASSET,
        )?)
    } else {
        a.assets
    };
    let watchlist = match a.watchlist {
        Some(w) => w,
        None => ask(a.yes, "銘柄リストの名前", "main")?,
    };
    let since = match a.since {
        Some(s) => s,
        None => {
            let year_ago = Timestamp(chrono::Utc::now().timestamp_millis())
                .plus_ms(-365 * 86_400_000)
                .to_jst_date();
            println!(
                "開始日からの日足を取得します。公開 API で分かるのは今の手数料だけなので、開始日から今まで手数料は変わっていないとみなして登録し、「確かめていない期間」として記録します（改定の履歴は docs/usage.md の「手数料の履歴を補う」で足せます）。"
            );
            ask(a.yes, "開始日（YYYY-MM-DD）", &year_ago)?
        }
    };
    let initial = match a.initial_jpy {
        Some(v) => v,
        None => ask(a.yes, "元手（円）", setup::DEFAULT_INITIAL_JPY)?,
    };
    let mut plan = setup::SetupPlan::new(
        &exchange,
        &assets,
        &watchlist,
        Vec::new(),
        Timestamp::parse(&since)?,
        parse_dec(&initial).with_context(|| format!("元手を数として読めません: {initial}"))?,
    )?;
    plan.benchmarks = if a.benchmarks.is_empty() {
        let defaults = setup::default_benchmarks(&plan.assets, &plan.watchlist);
        let d = defaults.join(", ");
        let answer = ask(
            a.yes,
            "比較基準（カンマ区切り。hold:BTC は常に含まれます。hold:<銘柄>・equal_weight:<銘柄リスト>・cash）",
            &d,
        )?;
        if answer == d {
            defaults
        } else {
            split_list(&answer)
        }
    } else {
        a.benchmarks
    };
    setup::check_benchmarks(&plan)?;
    println!(
        "\n取引所 {}、銘柄 {}（銘柄リスト {}）、比較基準 hold:BTC, {}、開始日 {}、元手 {} 円で登録し、{} を作ります。",
        plan.exchange,
        plan.assets.join(", "),
        plan.watchlist,
        plan.benchmarks.join(", "),
        plan.since.to_jst_date(),
        fmt_dec(plan.initial_jpy),
        a.out.display()
    );
    if !ask(a.yes, "始めますか（y/n）", "y")?.eq_ignore_ascii_case("y") {
        bail!("止めました");
    }

    let db = Db::open(db_path)?;
    let candles = market_data::public_source(&plan.exchange)?;
    let now = Timestamp(chrono::Utc::now().timestamp_millis());
    let r = setup::run(db.conn(), &api, candles.as_ref(), &plan, now)?;
    println!(
        "\nデータベース {} に、売買ペア {} 件を登録しました（手数料: 一致 {} 件、新しい行 {} 件）",
        db_path.display(),
        r.sync.instruments,
        r.sync.confirmed,
        r.sync.added.len()
    );
    for line in sync_lines(&plan.exchange, &r.sync) {
        println!("  {line}");
    }
    println!(
        "銘柄リスト {} に {} 件を加えました",
        plan.watchlist, r.watchlist_added
    );
    for (pair, n) in &r.candles {
        println!(
            "{} {pair} 1day: {n} 本を保存しました（{}〜{} の前日まで）",
            plan.exchange,
            plan.since.to_jst_date(),
            r.to.to_jst_date()
        );
    }
    if !r.fee_problems.is_empty() {
        println!("\n期間の中に、手数料を当てられない期間があります:");
        for line in &r.fee_problems {
            println!("  {line}");
        }
        bail!(
            "このままではバックテストが止まるため、実行設定ファイルは作りませんでした。docs/usage.md の「手数料の履歴を補う」の手順で、ペアを書いた行を条件ファイルで足して取り込んでから、setup をやり直してください（登録した条件と取得した足は残っていて、やり直しても重複しません）"
        );
    }
    let text = setup::run_config_toml(&plan, r.to);
    if overwrite {
        replace_file(&a.out, text.as_bytes())?;
    } else {
        // 問い合わせている間にほかで作られたファイルも上書きしない
        publish_new_file(&a.out, text.as_bytes())?;
    }
    println!(
        "実行設定 {} を作りました（戦略は「保有し続ける」。ほかの戦略は examples/run.*.example.toml を参照して書き換えます）",
        a.out.display()
    );
    // 空白を含むパスも 1 つの引数になるように表示する
    let arg = |p: &std::path::Path| {
        let s = p.display().to_string();
        if s.contains(char::is_whitespace) {
            format!("\"{s}\"")
        } else {
            s
        }
    };
    println!("\n次は、バックテストを実行して結果を見ます:");
    println!(
        "  crypto-analyzer --db {} backtest --config {}",
        arg(db_path),
        arg(&a.out)
    );
    println!(
        "  crypto-analyzer --db {} report --run <実行 ID>",
        arg(db_path)
    );
    Ok(())
}

fn sync_lines(exchange: &str, r: &sync::SyncReport) -> Vec<String> {
    let mut lines = Vec::new();
    for a in &r.added {
        lines.push(match a.old {
            Some((om, ot)) => format!(
                "{exchange} {}: 手数料が登録済みの値（maker {} / taker {}）と違うため、今から maker {} / taker {} の行を足しました",
                a.pair,
                fmt_dec(om),
                fmt_dec(ot),
                fmt_dec(a.new.0),
                fmt_dec(a.new.1)
            ),
            None => format!(
                "{exchange} {}: 手数料 maker {} / taker {} を {} から有効な行として登録しました（これより前の期間は条件ファイルで補ってください）",
                a.pair,
                fmt_dec(a.new.0),
                fmt_dec(a.new.1),
                a.from.to_jst_string()
            ),
        });
    }
    for u in &r.periods {
        lines.push(format!("{exchange} {}: {}", u.pair, unverified_line(u)));
    }
    for s in &r.skipped {
        lines.push(format!("{exchange} {s}"));
    }
    lines
}

/// デモの起動時に、公開 API で現在の手数料を確かめる（#47）。登録済みのペアだけを照合し、違えば今から
/// 始まる行を足す。取得・照合に失敗しても、警告してデモは続ける（次に確かめたときに、その間を記録する）。
fn check_fees_on_start(
    conn: &rusqlite::Connection,
    exchange: &str,
    now: Timestamp,
    unchecked_after_ms: i64,
) {
    let result = sync::fetch(exchange).and_then(|api| {
        sync::apply(
            conn,
            &api,
            now,
            &sync::SyncOptions {
                register: false,
                pairs: None,
                unchecked_after_ms,
                since: None,
            },
        )
    });
    match result {
        Ok(r) => {
            tracing::info!(
                "{exchange} の手数料を公開 API で確かめました（一致 {} 件、新しい行 {} 件）",
                r.confirmed,
                r.added.len()
            );
            for line in sync_lines(exchange, &r) {
                tracing::warn!("{line}");
            }
        }
        Err(e) => tracing::warn!(
            "{exchange} の手数料を公開 API で確かめられませんでした（登録済みの値で続けます）: {e}"
        ),
    }
}

/// バックテストの前に、手数料の行がない期間と確かめられていない期間を知らせる（#47）。
fn warn_fee_gaps(catalog: &Catalog, cfg: &RunConfig, strategy: &dyn Strategy) {
    let lines = crypto_analyzer::engine::fee_warnings(catalog, cfg, strategy);
    if lines.is_empty() {
        return;
    }
    tracing::warn!(
        "この実行の期間に、手数料の行がない期間か、確かめられていない期間があります（行がない期間と改定日が分からない期間は、その時点の手数料を使うと止まります。`catalog gaps` で一覧できます）"
    );
    for l in lines {
        tracing::warn!("  {l}");
    }
}

/// 実行設定ファイルを読み、候補の名前（ファイル名）・実行設定・戦略を返す。
fn load_candidate(path: &PathBuf, what: &str) -> Result<(String, RunConfig, Box<dyn Strategy>)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("{} を読めません", path.display()))?;
    let file = RunFile::parse(&text)?;
    if file.grid.is_some() || file.split.is_some() {
        bail!(
            "[grid] / [split] を含む設定ファイルは{what}に使えません（grid コマンドで実行してください）"
        );
    }
    let cfg = file.to_run_config(option_env!("CRYPTO_ANALYZER_GIT_HASH").map(str::to_string))?;
    let strategy = file.build_strategy()?;
    // 段階の切替で入金をやめる予定があれば、起動時に知らせる（#23。続けるなら設定に書く）
    if strategy.deposit_plan().is_some() {
        let params = strategy.params();
        for (i, p) in params["phases"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .skip(1)
        {
            if p["deposits"] == "stop"
                && let Some(from) = p["from"].as_str().and_then(|f| Timestamp::parse(f).ok())
            {
                tracing::warn!(
                    "{}（{}）",
                    crypto_analyzer::engine::deposit_stop_notice(
                        i,
                        p["strategy"].as_str().unwrap_or("?"),
                        from
                    ),
                    path.display()
                );
            }
        }
    }
    let label = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    Ok((label, cfg, strategy))
}

/// 複数の実行設定ファイルを候補として読む。`range` を指定すると、各候補の期間を置き換える（デモ）。
fn load_candidates(
    paths: &[PathBuf],
    what: &str,
    range: Option<TimeRange>,
) -> Result<Vec<Candidate>> {
    paths
        .iter()
        .map(|p| {
            let (label, mut cfg, strategy) = load_candidate(p, what)?;
            if let Some(r) = range {
                if cfg.split_role.is_some() {
                    bail!("デモ運用では split_role を指定できません");
                }
                cfg.range = r;
            }
            Ok(Candidate {
                label,
                strategy,
                cfg,
            })
        })
        .collect()
}

fn print_set_result(r: &SetResult) {
    println!(
        "複数パターンの比較を実行 {} に記録しました（全候補で足が揃わず見送り {} 回）",
        r.parent_run_id, r.skipped
    );
    for c in &r.candidates {
        match (&c.run_id, &c.error) {
            (Some(id), None) => println!(
                "  {}: 実行 {id}（{}、判断 {} 回、足が揃わず見送り {} 回）",
                c.label, c.status, c.ticks, c.skipped
            ),
            (id, Some(e)) => println!(
                "  {}: {}失敗しました（{e}）",
                c.label,
                id.map(|i| format!("実行 {i} は ")).unwrap_or_default()
            ),
            (None, None) => println!("  {}: 実行されませんでした", c.label),
        }
    }
    println!("※ 比較は参考です。動いている候補の設定を自動で切り替えることはしません。\n");
}

/// 写しの確認の結果を示す。
fn print_check(c: &storage::backup::Check) {
    println!(
        "確認: {}（スキーマ {}）",
        if c.ok {
            "問題なし".to_string()
        } else {
            format!("問題あり: {}", c.detail)
        },
        c.schema_version
            .map_or("不明".to_string(), |v| format!("v{v}"))
    );
}

/// 提案から書き出す設定ファイルの先頭に付ける、反映の記録（元の係数・日時・根拠・注意書き）。
/// 2 つの書き出し先が同じファイルを指すか（まだないファイルでも、置き場所を解決して比べる）。
fn same_target(a: &std::path::Path, b: &std::path::Path) -> bool {
    let resolve = |p: &std::path::Path| -> Option<std::path::PathBuf> {
        let dir = match p.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.canonicalize().ok()?,
            _ => std::env::current_dir().ok()?,
        };
        Some(dir.join(p.file_name()?))
    };
    match (resolve(a), resolve(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// 操作画面を開き、Ctrl+C まで要求を処理する（#55）。
fn run_ui(db_path: &std::path::Path, port: u16, viewer_port: u16) -> Result<()> {
    use crypto_analyzer::ui;
    let canonical = daemon::canonical_path(db_path)?;
    let existed = db_path.exists();
    // 移行しない開き方で開く（なければ新規作成として作る）
    let db = match Db::open_without_migration(db_path)? {
        Ok(db) => db,
        Err(m) => bail!("{}", ui::mismatch_guidance(m, db_path)),
    };
    if !existed {
        println!("データベース {} を新しく作りました", db_path.display());
    }
    let server = ui::bind(port)?;
    let port = ui::bound_port(&server)?;
    let mut app = ui::App::new(
        db,
        canonical,
        db_path.display().to_string(),
        port,
        viewer_port,
    )?;
    let url = app.url();
    let url_file = ui::UrlFile::write(&ui::url_file_path(db_path, port), &url)
        .context("合言葉つきの URL のファイルを書けません")?;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst))
            .context("Ctrl+C の受け付けを設定できません")?;
    }
    // 合言葉はログ（--log-file）に残さず、起動した端末にだけ出す
    println!("操作画面を開きました。ブラウザで次の URL を開いてください:");
    println!("  {url}");
    println!(
        "この URL は {} にも書きました（持ち主だけが読めるファイル。終了すると消します）。URL を人に渡さないでください。",
        url_file.path().display()
    );
    println!("Ctrl+C で止めます。");
    ui::serve(&mut app, &server, &stop)?;
    drop(url_file);
    println!("操作画面を止めました");
    Ok(())
}

/// 中身を同じフォルダーの一時ファイルに書き終えてから、`path` を置き換える（上書きを確かめた後に使う）。
/// 途中で失敗しても、`path` に書きかけのファイルを残さない。
fn replace_file(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let name = path
        .file_name()
        .with_context(|| format!("{} はファイル名ではありません", path.display()))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let mut f =
        File::create_new(&tmp).with_context(|| format!("{} を作成できません", tmp.display()))?;
    let result = (|| -> anyhow::Result<()> {
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    drop(f);
    let result = result.and_then(|()| {
        std::fs::rename(&tmp, path).with_context(|| format!("{} を書けません", path.display()))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 中身を同じフォルダーの一時ファイルに書き終えてから、`path` として公開する（既にあれば上書きしない）。
/// 途中で失敗したら一時ファイルだけを消し、`path` に書きかけのファイルを残さない。
fn publish_new_file(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let name = path
        .file_name()
        .with_context(|| format!("{} はファイル名ではありません", path.display()))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let mut f =
        File::create_new(&tmp).with_context(|| format!("{} を作成できません", tmp.display()))?;
    let result = (|| -> anyhow::Result<()> {
        f.write_all(bytes)?;
        f.sync_all()?;
        // ハードリンクは、同じ名前のファイルがあれば失敗する（上書きしない）
        std::fs::hard_link(&tmp, path)
            .with_context(|| format!("{} を作成できません", path.display()))?;
        Ok(())
    })();
    drop(f);
    // 自分で作った一時ファイルだけを消す
    let _ = std::fs::remove_file(&tmp);
    result
}

fn print_vacuum(r: &storage::runs::VacuumResult) {
    use storage::runs::human_bytes;
    println!(
        "VACUUM しました: {} → {}（{} 減）",
        human_bytes(r.before.total_bytes),
        human_bytes(r.after.total_bytes),
        human_bytes(r.before.total_bytes.saturating_sub(r.after.total_bytes))
    );
    if !r.wal_truncated {
        println!(
            "※ ほかの接続が読み取り中などで、WAL ファイル（<DB>-wal）を切り詰められませんでした。容量の回収は終わっていません。データベースを使うものをすべて止めてから、もう一度 db vacuum を行ってください。"
        );
    }
}

fn proposal_header(
    file: &RunFile,
    r: &report::walk_forward::WalkForwardReport,
    i: usize,
    source: &std::path::Path,
) -> String {
    let original = file
        .build_strategy()
        .map(|s| s.params().to_string())
        .unwrap_or_else(|_| "-".into());
    let opt = |v: Option<Decimal>| v.map(report::pct).unwrap_or_else(|| "-".into());
    let train = r.proposal.train;
    let mut h = vec![
        "評価分析（evaluate、#20）の提案から書き出した実行設定".to_string(),
        format!(
            "書き出した日時: {}",
            Timestamp(chrono::Utc::now().timestamp_millis()).to_jst_string()
        ),
        format!("元の設定ファイル: {}", source.display()),
        format!("元の係数: {original}"),
        format!("反映した係数: {}", r.params[i]),
        format!(
            "根拠: 評価分析の実行 {}（crypto-analyzer report --run {} で確認できる）",
            r.parent_run_id, r.parent_run_id
        ),
        format!(
            "  評価の基準: {}{}",
            r.criterion.label(),
            r.max_drawdown
                .map(|d| format!("（最大ドローダウン {} 以内）", report::pct(d)))
                .unwrap_or_default()
        ),
        format!(
            "  直近の探索用の期間 {} 〜 {} の成績: 損益率 {}、最大ドローダウン {}",
            train.from.to_jst_string(),
            train.to.to_jst_string(),
            opt(r.proposal.train_score.and_then(|s| s.0)),
            opt(r.proposal.train_score.map(|s| s.1))
        ),
        format!(
            "  確認用の期間のある窓 {} 件のうちこの係数が選ばれた窓 {} 件、確認用の期間をつないだ損益率 {}",
            r.windows.len(),
            r.proposal_support(),
            opt(r.chained_test_return())
        ),
        format!(
            "  試した組み合わせ {} 件、探索用と確認用の損益率の差の平均 {}",
            r.params.len(),
            opt(r.mean_train_test_gap())
        ),
        "注意: 過去のデータから計算した推定値で、将来の成績を保証しません。投資助言ではありません。".to_string(),
        "動いているデモには反映していません。この設定で利用者が起動し直してください。".to_string(),
    ];
    h.retain(|l| !l.is_empty());
    h.join("\n")
}
