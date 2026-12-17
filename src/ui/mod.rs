//! 操作画面（`ui` コマンド、#55。設計は docs/design.md「画面と入り口」、architecture.md §10.5）。
//!
//! - `127.0.0.1` だけで待ち受け、サーバーで HTML を組み立てて返す（外部の CDN やスクリプトを読まない）。
//! - 要求は次の順で確かめ、合わなければ中身を返さない。
//!   1. `Host` が、待ち受けるポートの `127.0.0.1` か `localhost`（DNS リバインディング対策）。
//!   2. パスの先頭が、起動ごとに作る合言葉（`/<合言葉>/`）。ほかのアカウントのプロセスが
//!      `127.0.0.1` に届いても、合言葉のファイルを読めなければ何もできない。
//!   3. 書き込み（POST）は、`Origin` が同じであることと、フォームの確認値（起動ごとに作る）。
//! - クッキーは使わない（ポートで分かれず、同じ `localhost` の閲覧ツールにも送られるため）。
//!   応答には `Referrer-Policy: same-origin` などを付ける（[`SECURITY_HEADERS`]。合言葉を含む URL を
//!   ほかのオリジンへ送らない。`no-referrer` だとブラウザがフォームの送信に `Origin: null` を付ける）。
//!
//! HTTP の待ち受けは `tiny_http`（同期の小さなクレート。非同期ランタイムを入れない、§11）。
//! 要求は 1 つずつ順に処理する。バックテストだけは別のスレッドで動かす（[`backtest`]、#57）。

use crate::files::ShowPath as _;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};

use crate::catalog::sync::{self, ApiConditions};
use crate::daemon;
use crate::domain::time::Timestamp;
use crate::market_data::{self, CandleSource};
use crate::storage::{Db, SchemaMismatch};
use crate::{Error, Result};

mod backtest;
mod conditions;
pub mod launch;
mod market;
mod refill;
mod search;
mod trial;
mod words;

pub use conditions::EXCHANGES;

/// 取引所の公開 API（テストでは差し替える）。
pub trait PublicApi: Send {
    /// 売買ペア・最小注文数量・現在の手数料（`catalog sync` と同じ取得）。
    fn conditions(&self, exchange: &str) -> Result<ApiConditions>;
    /// ローソク足の取得元（`fetch` と同じ）。
    fn candles(&self, exchange: &str) -> Result<Box<dyn CandleSource>>;
}

/// 本物の公開 API。
struct RealPublic;

impl PublicApi for RealPublic {
    fn conditions(&self, exchange: &str) -> Result<ApiConditions> {
        sync::fetch(exchange)
    }
    fn candles(&self, exchange: &str) -> Result<Box<dyn CandleSource>> {
        market_data::public_source(exchange)
    }
}

/// 待ち受けるポートの既定値。
pub const DEFAULT_PORT: u16 = 8765;
/// 閲覧ツール（Datasette、viewer/serve.py）のポートの既定値。
pub const DEFAULT_VIEWER_PORT: u16 = 8001;
/// 受け付ける要求の本文の大きさの上限（フォームだけなので小さくてよい）。
const MAX_BODY: u64 = 1 << 20;
/// 画面に並べるデモの実行の数。
const DEMO_RUNS: i64 = 10;

/// ブラウザのタブに出すアイコン（#134）。
const ICON_SVG: &[u8] = include_bytes!("../../assets/icon.svg");

/// すべての応答に付けるヘッダー。
pub const SECURITY_HEADERS: &[(&str, &str)] = &[
    // 合言葉を含む URL を、ほかのオリジン（閲覧ツールを含む）へ送らない。`no-referrer` にすると、
    // ブラウザがフォームの送信に `Origin: null` を付けるため、書き込みの確かめに通らなくなる
    ("Referrer-Policy", "same-origin"),
    ("X-Content-Type-Options", "nosniff"),
    ("Cache-Control", "no-store"),
    ("X-Frame-Options", "DENY"),
    // 外部のスクリプト・画像などを読まない。フォームの送り先は同じオリジンだけ
    (
        "Content-Security-Policy",
        "default-src 'none'; style-src 'unsafe-inline'; img-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
    ),
];

/// 受け取った要求（`tiny_http` から取り出した、確かめに使う部分だけ）。
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub method: &'a str,
    /// 要求の対象（パスと問い合わせ）
    pub url: &'a str,
    /// `Host`（なければ、または複数あれば `None`）
    pub host: Option<&'a str>,
    /// `Origin`（なければ、または複数あれば `None`）
    pub origin: Option<&'a str>,
    pub body: &'a [u8],
}

/// 返す応答。
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: Option<&'static str>,
    pub body: Vec<u8>,
    /// `Content-Disposition`（ダウンロードさせるときだけ）
    pub disposition: Option<String>,
}

impl Response {
    /// 中身のない応答（確かめに通らなかった要求には、画面もフォームの確認値も返さない）。
    fn empty(status: u16) -> Self {
        Response {
            status,
            content_type: None,
            body: Vec::new(),
            disposition: None,
        }
    }

    fn html(status: u16, body: String) -> Self {
        Response {
            status,
            content_type: Some("text/html; charset=utf-8"),
            body: body.into_bytes(),
            disposition: None,
        }
    }

    /// 付けるヘッダー（[`SECURITY_HEADERS`]・`Content-Type`・`Content-Disposition`）。
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut h: Vec<(&'static str, String)> = SECURITY_HEADERS
            .iter()
            .map(|(k, v)| (*k, (*v).to_string()))
            .collect();
        if let Some(ct) = self.content_type {
            h.push(("Content-Type", ct.to_string()));
        }
        if let Some(d) = &self.disposition {
            h.push(("Content-Disposition", d.clone()));
        }
        h
    }
}

/// 版が合わないときの案内（版によって分ける、architecture.md §10.1・§10.5）。
pub fn mismatch_guidance(m: SchemaMismatch, db: &Path) -> String {
    let db = db.shown();
    match m {
        SchemaMismatch::Old { found, latest } => format!(
            "データベース {db} のスキーマ（v{found}）は、このプログラム（v{latest}）より古い版です。操作画面は移行しません。\
             デモ・閲覧ツールなど、このデータベースを使うほかのプロセスを止めてから、\
             `crypto-analyzer --db {db} db init` で移行し、操作画面を起動し直してください（移行の前に複製を作ります）"
        ),
        SchemaMismatch::TooNew { found, latest } => format!(
            "データベース {db} のスキーマ（v{found}）は、このプログラム（v{latest}）より新しい版です。\
             そのデータベースの版に合う新しいプログラムを使ってください。古いプログラムに戻すなら、\
             移行の前に作られた複製（{db}.v<旧版>-<時刻>.bak）を古いプログラムで使ってください"
        ),
        SchemaMismatch::BeforeBaseline { found } => format!(
            "データベース {db} のスキーマ（v{found}）は、移行できない古い版です。\
             データベースを作り直してください（別の名前に移してから、操作画面か `crypto-analyzer setup` を起動すると新しく作ります）"
        ),
    }
}

/// 暗号論的な乱数で、`bytes` バイトの値を 16 進の文字列にする（合言葉・フォームの確認値）。
pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| Error::Invalid(format!("乱数を取得できません: {e}")))?;
    Ok(buf
        .iter()
        .fold(String::with_capacity(bytes * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        }))
}

/// 長さと中身を、途中で打ち切らずに比べる（合言葉を 1 文字ずつ当てられないように）。
fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `application/x-www-form-urlencoded` の本文から、`name` の値を取り出す。
fn form_value(body: &[u8], name: &str) -> Option<String> {
    let s = std::str::from_utf8(body).ok()?;
    s.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (percent_decode(k)? == name)
            .then(|| percent_decode(v))
            .flatten()
    })
}

/// 送られたフォームの値。
#[derive(Debug, Default)]
pub(crate) struct Form(Vec<(String, String)>);

impl Form {
    /// 本文を読む（読めない値は捨てる）。
    fn parse(body: &[u8]) -> Self {
        let s = std::str::from_utf8(body).unwrap_or("");
        Form(
            s.split('&')
                .filter(|kv| !kv.is_empty())
                .filter_map(|kv| {
                    let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                    Some((percent_decode(k)?, percent_decode(v)?))
                })
                .collect(),
        )
    }

    /// 送られた値（名前, 値）を送られた順に。
    fn pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// 値（前後の空白を除き、空なら `None`）。
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
    }

    /// 同じ名前のすべての値をカンマでつないだもの（チェックボックスと、カンマ区切りの欄に同じ名前を
    /// 付けて、両方を受け取る）。値がなければ `None`。
    fn joined(&self, name: &str) -> Option<String> {
        let all = self.all(name);
        (!all.is_empty()).then(|| all.join(","))
    }

    /// 同じ名前のすべての値（前後の空白を除き、空を除く）。
    fn all(&self, name: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
            .collect()
    }

    /// 入れてもらう値（なければ、`label` を示したエラー）。
    fn required(&self, name: &str, label: &str) -> Result<&str> {
        self.get(name)
            .ok_or_else(|| Error::Invalid(format!("{label}を入れてください")))
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                let hi = (bytes.next()? as char).to_digit(16)?;
                let lo = (bytes.next()? as char).to_digit(16)?;
                out.push((hi * 16 + lo) as u8);
            }
            b => out.push(b),
        }
    }
    String::from_utf8(out).ok()
}

/// HTML に埋め込む文字列をエスケープする。
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// 操作画面の状態（データベースの接続と、起動ごとの合言葉・確認値）。
pub struct App {
    port: u16,
    viewer_port: u16,
    token: String,
    csrf: String,
    db: Db,
    /// 正規化したデータベースの場所（実行のロックの名前に使う）
    db_path: PathBuf,
    /// 画面に出すデータベースの場所（利用者が指定したとおり）
    db_label: String,
    /// 取引所の公開 API
    public: Box<dyn PublicApi>,
    /// 実行設定ファイルを作るフォルダー（操作画面を起動したフォルダー）
    out_dir: PathBuf,
    /// 動かしているバックテスト（#57。別のスレッドが進み具合を書く）
    job: backtest::JobSlot,
    /// 画面の「終了」で立てる旗（[`serve`] の `stop`。渡したときだけ「終了」を出す、#96）
    quit: Option<Arc<AtomicBool>>,
    /// ホームに出す知らせ（アプリがデータの置き場所を変えたときなど）
    notice: Option<String>,
    /// ホームを開いたとき、足りない日足を公開 API から取得するか（#119。起動したときだけ。テストでは取得しない）
    home_fetch: bool,
    /// この起動中に、ホームの日足の取得を試したペア（取引所・ペア）と、その時刻（ペアごとに 1 日 1 回まで）
    fetched: std::collections::HashMap<(String, String), Timestamp>,
}

impl App {
    /// `db_path` は `daemon::canonical_path` で正規化した場所。`db_label` は画面に出す場所。
    pub fn new(
        db: Db,
        db_path: PathBuf,
        db_label: String,
        port: u16,
        viewer_port: u16,
    ) -> Result<Self> {
        Ok(App {
            db_label,
            port,
            viewer_port,
            token: random_hex(32)?,
            csrf: random_hex(32)?,
            db,
            db_path,
            public: Box::new(RealPublic),
            out_dir: std::env::current_dir()?,
            job: Default::default(),
            quit: None,
            notice: None,
            home_fetch: false,
            fetched: Default::default(),
        })
    }

    /// 画面の上の帯に「終了」を出し、押されたら `stop` を立てる（#96）。
    pub fn with_quit(mut self, stop: Arc<AtomicBool>) -> Self {
        self.quit = Some(stop);
        self
    }

    /// ホームを開いたとき、足りない日足を公開 API から取得する（#119）。
    pub fn with_home_fetch(mut self, on: bool) -> Self {
        self.home_fetch = on;
        self
    }

    /// ホームの先頭に知らせを出す。
    pub fn with_notice(mut self, notice: Option<String>) -> Self {
        self.notice = notice;
        self
    }

    /// 公開 API を差し替える（テスト用）。
    pub fn with_public_api(mut self, public: Box<dyn PublicApi>) -> Self {
        self.public = public;
        self
    }

    /// 実行設定ファイルを作るフォルダーを変える。
    pub fn with_out_dir(mut self, dir: PathBuf) -> Self {
        self.out_dir = dir;
        self
    }

    /// 合言葉を含む、画面の URL。
    pub fn url(&self) -> String {
        format!("http://localhost:{}/{}/", self.port, self.token)
    }

    /// `Host` が、待ち受けるポートの `127.0.0.1`・`localhost` か（ほかのポートは許さない）。
    fn allowed_host(&self, host: &str) -> bool {
        let (name, port) = match host.rsplit_once(':') {
            Some((n, p)) => (n, p.parse::<u16>().ok()),
            // ポートを省くのは、既定のポート（80）で待ち受けるときだけ
            None => (host, Some(80)),
        };
        port == Some(self.port) && (name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost"))
    }

    /// 要求を確かめてから処理する。
    pub fn handle(&mut self, req: &Request) -> Response {
        let Some(host) = req.host.filter(|h| self.allowed_host(h)) else {
            return Response::empty(400);
        };
        let path = req.url.split(['?', '#']).next().unwrap_or("");
        let Some((token, rest)) = path.strip_prefix('/').and_then(|p| p.split_once('/')) else {
            return Response::empty(404);
        };
        if !same_secret(token, &self.token) {
            return Response::empty(404);
        }
        // 問い合わせ（`?` の後）。`run?id=<実行 ID>` で使う
        let query = req
            .url
            .split_once('?')
            .map_or("", |(_, q)| q.split('#').next().unwrap_or(""));
        match req.method {
            "GET" => self.get(rest, &Form::parse(query.as_bytes()), host),
            "POST" => {
                // ほかのサイトのページからの送信を断る（Origin は同じオリジンだけ。ないものも断る）
                let same_origin = req
                    .origin
                    .is_some_and(|o| same_secret(o, &format!("http://{host}")));
                let csrf_ok =
                    form_value(req.body, "csrf").is_some_and(|v| same_secret(&v, &self.csrf));
                if !same_origin || !csrf_ok {
                    return Response::empty(403);
                }
                self.post(rest, &Form::parse(req.body))
            }
            _ => Response::empty(405),
        }
    }

    fn get(&mut self, path: &str, query: &Form, host: &str) -> Response {
        let (title, body) = match path {
            "" => ("ホーム", self.home(host, query)),
            "backtest" => ("バックテスト", self.backtest_page()),
            "runs" => ("実行結果", self.runs_page(query)),
            "try" => ("試算", self.trial_page(query)),
            "search" => ("パラメータを探す", self.search_page(query)),
            "run" => return backtest::run_response(self, query, host),
            "conditions" => ("取引所・銘柄", self.conditions_page()),
            "fees" => ("手数料", self.fees_page()),
            "candles" => ("ローソク足", self.candles_page()),
            "setup" => ("初回セットアップ", self.setup_page()),
            "icon.svg" => {
                return Response {
                    status: 200,
                    content_type: Some("image/svg+xml"),
                    body: ICON_SVG.to_vec(),
                    disposition: None,
                };
            }
            "export" => {
                return self.export_response().unwrap_or_else(|e| {
                    Response::html(
                        500,
                        self.page(
                            "エラー",
                            &format!("<p>書き出せません: {}</p>", esc(&e.to_string())),
                        ),
                    )
                });
            }
            _ => return self.not_found(),
        };
        match body {
            Ok(body) => Response::html(200, self.page(title, &body)),
            Err(e) => Response::html(
                500,
                self.page(
                    "エラー",
                    &format!("<p>画面を作れません: {}</p>", esc(&e.to_string())),
                ),
            ),
        }
    }

    /// 書き込みの処理。結果のページを返す（ブラウザは同じ要求を自動では送り直さない）。
    fn post(&mut self, path: &str, form: &Form) -> Response {
        if path == "quit" {
            return self.post_quit();
        }
        if backtest::WRITES.contains(&path) && self.backtest_running() {
            return Response::html(
                400,
                self.page(
                    "できませんでした",
                    &format!(
                        "<p>バックテストを動かしています。終わってから、もう一度送ってください（同じデータベースへの書き込みが重なるのを避けるため）。</p><p><a href=\"{}\">バックテスト</a></p>",
                        self.link("backtest")
                    ),
                ),
            );
        }
        // 実行設定の作成は、断ったときに入れた値を残してフォームを出し直す
        if path == "backtest/config" {
            return match self.post_backtest_config(form) {
                Ok(body) => Response::html(
                    200,
                    self.page(
                        "結果",
                        &format!(
                            "{body}<p><a href=\"{}\">戻る</a></p>",
                            self.link("backtest")
                        ),
                    ),
                ),
                Err(e) => self.config_error_response(form, &e),
            };
        }
        let (back, result) = match path {
            "sync" => ("conditions", self.post_sync(form)),
            "watchlist/add" => ("conditions", self.post_watchlist_add(form)),
            "watchlist/remove" => ("conditions", self.post_watchlist_remove(form)),
            "fees/add" => ("fees", self.post_fee_add(form)),
            "fees/assume" => ("fees", self.post_fee_assume(form)),
            "candles/fetch" => ("candles", self.post_candles_fetch(form)),
            "setup" => ("setup", self.post_setup(form)),
            "backtest/run" => ("backtest", self.post_backtest_run(form)),
            "try/save" => ("try", self.post_trial_save(form)),
            "search/start" => ("search", self.post_search_start(form)),
            _ => return self.not_found(),
        };
        if let Err(e) = &result
            && let Some(r) = self.refilled_error(back, path, form, e)
        {
            return r;
        }
        let back = format!("<p><a href=\"{}\">戻る</a></p>", self.link(back));
        match result {
            Ok(body) => Response::html(200, self.page("結果", &format!("{body}{back}"))),
            Err(e) => Response::html(
                400,
                self.page(
                    "できませんでした",
                    &format!("<p>{}</p>{back}", esc(&e.to_string())),
                ),
            ),
        }
    }

    /// 断った送信の元のページを出し直す: 送ったフォームに値を入れ直し、その直前に理由を置く
    /// （入れ直さずに直せるように）。フォームが見つからない（同じ送り先が複数ある）ときは `None`。
    fn refilled_error(&self, back: &str, path: &str, form: &Form, e: &Error) -> Option<Response> {
        let (title, page) = match back {
            "conditions" => ("取引所・銘柄", self.conditions_page()),
            "fees" => ("手数料", self.fees_page()),
            "candles" => ("ローソク足", self.candles_page()),
            "setup" => ("初回セットアップ", self.setup_page()),
            "backtest" => ("バックテスト", self.backtest_page()),
            _ => return None,
        };
        let msg = e.to_string();
        let msg = msg.strip_prefix("不正なデータ: ").unwrap_or(&msg);
        let notice = format!(
            "<p id=\"err\" class=\"stopped\">{}</p><p class=\"note\">入れた値は残っています。直してから、もう一度送ってください。</p>",
            esc(msg)
        );
        let filled = refill::refill(
            &page.ok()?,
            &format!("/{}/{path}", self.token),
            form,
            &notice,
        )?;
        Some(Response::html(
            400,
            self.page(
                title,
                &format!(
                    "<p class=\"stopped\">できませんでした（<a href=\"#err\">理由と、入れた値を残したフォームへ</a>）。</p>{filled}"
                ),
            ),
        ))
    }

    fn not_found(&self) -> Response {
        Response::html(
            404,
            self.page("見つかりません", "<p>このページはありません。</p>"),
        )
    }

    /// 「終了」: 待ち受けを止める（バックテストが動いている間は、中断にしないよう断る、#96）。
    fn post_quit(&mut self) -> Response {
        let Some(stop) = self.quit.clone() else {
            return self.not_found();
        };
        if self.backtest_running() {
            return Response::html(
                400,
                self.page(
                    "終了できませんでした",
                    &format!(
                        "<p>バックテストを動かしています。今終了すると、その実行は「中断」になります。終わってから、もう一度「終了」を押してください。</p><p><a href=\"{}\">実行結果</a></p>",
                        self.link("runs")
                    ),
                ),
            );
        }
        stop.store(true, Ordering::SeqCst);
        // 止めた後はリンクが使えないので、帯のない短いページを返す
        Response::html(
            200,
            "<!doctype html><html lang=\"ja\"><head><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"same-origin\"><title>終了しました — crypto-analyzer</title></head><body style=\"font-family: system-ui, sans-serif; margin: 2rem;\"><h1>操作画面を終了しました</h1><p>このタブは閉じてかまいません。もう一度使うときは、スタートメニューの crypto-analyzer から（コマンドなら <code>ui</code> で）起動します。</p></body></html>".to_string(),
        )
    }

    /// 画面の枠。リンクとフォームの送り先は、すべて合言葉のパスの下に置く。
    fn page(&self, title: &str, body: &str) -> String {
        self.page_with(title, body, None)
    }

    /// 画面の枠（`refresh` を渡すと、その秒数ごとに読み直す。スクリプトは使わない）。
    fn page_with(&self, title: &str, body: &str, refresh: Option<u32>) -> String {
        let refresh = refresh
            .map(|s| format!("<meta http-equiv=\"refresh\" content=\"{s}\">\n"))
            .unwrap_or_default();
        let quit = if self.quit.is_some() {
            format!(
                "<span class=\"quit\">{}</span>",
                self.form("quit", "", "終了")
            )
        } else {
            String::new()
        };
        let icon = self.link("icon.svg");
        format!(
            r#"<!doctype html>
<html lang="ja">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="same-origin">
<link rel="icon" type="image/svg+xml" href="{icon}">
{refresh}<title>{title} — crypto-analyzer</title>
<style>
body {{ font-family: system-ui, sans-serif; margin: 0; color: #1d232a; background: #f7f8fa; }}
header {{ background: #1d3557; color: #fff; padding: 0.6rem 1rem; display: flex; gap: 1.2rem; align-items: baseline; flex-wrap: wrap; }}
header a {{ color: #fff; }}
header .bar {{ display: contents; }}
header nav {{ order: 1; flex: 1 1 20rem; display: flex; gap: 0.4rem 1.2rem; flex-wrap: wrap; }}
header .quit {{ order: 2; margin-left: auto; }}
header .quit form {{ display: inline; border: 0; padding: 0; margin: 0; background: none; }}
main {{ padding: 1rem; max-width: 100rem; }}
table {{ border-collapse: collapse; background: #fff; }}
main table {{ display: block; width: fit-content; max-width: 100%; overflow-x: auto; }}
th, td {{ border: 1px solid #d0d5dc; padding: 0.3rem 0.6rem; text-align: left; vertical-align: top; }}
th {{ background: #eef1f5; }}
.note {{ color: #555; font-size: 0.9rem; }}
.files-notice {{ border-left: 4px solid #f4a261; background: #fff8f0; padding: 0.5rem 0.8rem; }}
.running {{ color: #1b7f3b; font-weight: bold; }}
.stopped {{ color: #b3261e; font-weight: bold; }}
form {{ background: #fff; border: 1px solid #d0d5dc; padding: 0.5rem 0.8rem; margin: 0.5rem 0; }}
td form {{ border: 0; padding: 0; margin: 0; background: none; }}
input, select, button, textarea {{ font: inherit; }}
input:not([type=checkbox]):not([type=radio]), select, textarea {{ max-width: 100%; box-sizing: border-box; }}
main p, main li, main dd {{ overflow-wrap: break-word; }}
.wide {{ overflow-x: auto; }}
.wide th, .wide td {{ white-space: nowrap; }}
svg {{ background: #fff; border: 1px solid #d0d5dc; max-width: 100%; height: auto; box-sizing: border-box; }}
.legend {{ list-style: none; padding: 0; display: flex; gap: 0.4rem 1.4rem; flex-wrap: wrap; }}
.picks {{ display: inline-flex; flex-wrap: wrap; gap: 0.2rem 0.9rem; vertical-align: top; }}
.swatch {{ display: inline-block; width: 2rem; vertical-align: middle; margin-right: 0.4rem; }}
fieldset {{ border: 1px solid #d0d5dc; margin: 0.4rem 0; padding: 0.3rem 0.6rem; min-width: 0; }}
legend {{ font-weight: bold; }}
.trial {{ display: grid; grid-template-columns: minmax(18rem, 28rem) minmax(0, 1fr); gap: 1rem; align-items: start; }}
.trial-result {{ position: sticky; top: 0.5rem; min-width: 0; }}
.trial-result h2 {{ margin-top: 0.4rem; }}
@media (max-width: 60rem) {{ .trial {{ grid-template-columns: 1fr; }} .trial-result {{ position: static; }} }}
.glossary dt {{ font-weight: bold; margin-top: 0.5rem; }}
.param {{ margin: 0.2rem 0 0.4rem; }}
.guide {{ display: block; margin-left: 1rem; }}
.glossary dd {{ margin-left: 1rem; }}
/* 幅の狭い画面（スマホなど、#113）。PC の表示は変えない */
@media (max-width: 40rem) {{
  header {{ display: block; padding: 0.4rem 0.6rem 0; }}
  header .bar {{ display: flex; align-items: center; gap: 0.6rem; min-height: 2.5rem; }}
  header nav {{ flex-wrap: nowrap; overflow-x: auto; white-space: nowrap; gap: 0; margin: 0 -0.6rem; padding: 0 0.3rem; }}
  header nav a {{ display: inline-block; padding: 0.6rem 0.5rem; }}
  main {{ padding: 0.6rem; }}
  th {{ white-space: nowrap; }}
  h1 {{ font-size: 1.5rem; margin: 0.4rem 0 0.8rem; }}
  h2 {{ font-size: 1.2rem; }}
  .wide th:first-child, .wide td:first-child {{ position: sticky; left: 0; }}
  .wide td:first-child {{ background: #fff; }}
  .wide > svg {{ max-width: none; width: 40rem; }}
  .wide > svg text {{ font-size: 15px; }}
  form {{ padding: 0.5rem 0.6rem; }}
  button, select, input:not([type=checkbox]):not([type=radio]) {{ min-height: 2.5rem; }}
  input[type=checkbox], input[type=radio] {{ width: 1.2rem; height: 1.2rem; vertical-align: middle; }}
  td a, li a {{ display: inline-block; min-width: 1.5rem; padding: 0.2rem 0; }}
}}
</style>
</head>
<body>
<header><div class="bar"><strong>crypto-analyzer 操作画面</strong>{quit}</div><nav aria-label="画面"><a href="/{token}/">ホーム</a><a href="/{token}/setup">初回セットアップ</a><a href="/{token}/conditions">取引所・銘柄</a><a href="/{token}/fees">手数料</a><a href="/{token}/candles">ローソク足</a><a href="/{token}/try">試算</a><a href="/{token}/search">パラメータを探す</a><a href="/{token}/backtest">バックテスト</a><a href="/{token}/runs">実行結果</a><a href="/{token}/export">条件ファイルに書き出す</a></nav></header>
<main>
<h1>{title}</h1>
{body}
</main>
</body>
</html>
"#,
            title = esc(title),
            token = self.token,
        )
    }

    fn home(&mut self, host: &str, query: &Form) -> Result<String> {
        let mut b = String::new();
        if let Some(n) = &self.notice {
            let _ = write!(b, "<p class=\"files-notice\">{}</p>", esc(n));
        }
        // 開いた人が最初に目で掴めるように、値動きを先頭に出す（#119）
        b.push_str(&self.market_html(query)?);
        let conn = self.db.conn();
        let version = self.db.schema_version()?.unwrap_or(0);
        let _ = write!(
            b,
            "<h2>データベース</h2><p>{}（スキーマ v{version}）</p>",
            esc(&self.db_label)
        );
        b.push_str(&self.interrupted_html()?);
        // ふだん見る実行結果へ、ホームからすぐ行けるように
        b.push_str("<h2>最近の実行結果</h2>");
        let (table, _) = self.runs_table_html(backtest::HOME_RUNS, 0)?;
        b.push_str(&table);
        b.push_str(&self.all_runs_link());
        b.push_str("<h2>デモの状態</h2>");
        b.push_str(&self.demo_status(conn)?);
        // 閲覧ツールへのリンク（合言葉を含まない URL。同じ名前の別のポート）
        let name = host.rsplit_once(':').map_or(host, |(n, _)| n);
        let viewer = format!("http://{}:{}/", name, self.viewer_port);
        let _ = write!(
            b,
            "<h2>記録を見る</h2><p><a href=\"{v}\" rel=\"noreferrer\">閲覧ツール（{v}）</a></p>\
             <p class=\"note\">閲覧ツール（Datasette）は別に起動します（docs/viewer.md）。起動していなければ開けません。</p>",
            v = esc(&viewer)
        );
        let _ = write!(
            b,
            "<h2>条件</h2><ul><li><a href=\"{}\">初回セットアップ</a>（取引所・銘柄・比較基準・開始日を選び、条件の登録・日足の取得・実行設定ファイルの作成まで。「まとめて試す」で 3 つの戦略を続けて実行して比べる）</li>\
             <li><a href=\"{}\">取引所・銘柄</a>（公開 API からの登録、銘柄リスト）</li>\
             <li><a href=\"{}\">手数料</a>（履歴、足りない期間・確かめられていない期間）</li>\
             <li><a href=\"{}\">ローソク足</a>（取得）</li>\
             <li><a href=\"{}\">条件ファイルに書き出す</a></li></ul>\
             <h2>バックテスト</h2><ul><li><a href=\"{}\">試算</a>（期間・銘柄・戦略・パラメータを変えてグラフを更新する。記録しない。残したいものだけ保存する）</li>\
             <li><a href=\"{}\">パラメータを探す</a>（過去のデータで成績の良かった値を、期間をずらしながら探して確かめる。評価分析として記録する）</li>\
             <li><a href=\"{}\">バックテスト</a>（実行設定ファイルの作成、実行、比較・リスクの表とグラフ、最近の実行）</li></ul>",
            self.link("setup"),
            self.link("conditions"),
            self.link("fees"),
            self.link("candles"),
            self.link("export"),
            self.link("try"),
            self.link("search"),
            self.link("backtest"),
        );
        Ok(b)
    }

    /// デモの実行（新しい順）と、動いているか・最後の判断。
    fn demo_status(&self, conn: &Connection) -> Result<String> {
        let mut stmt = conn.prepare(
            "SELECT run_id, exchange, strategy, status, started_at, finished_at FROM runs
             WHERE mode = 'paper' ORDER BY run_id DESC LIMIT ?1",
        )?;
        let runs = stmt
            .query_map([DEMO_RUNS], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if runs.is_empty() {
            return Ok("<p>デモの実行はまだありません（デモの開始・停止はコマンドで行います。docs/operations.md）。</p>".into());
        }
        let mut b = String::from(
            "<table><tr><th>実行</th><th>取引所</th><th>戦略</th><th>状態</th><th>開始</th><th>終了</th><th>最後の判断</th></tr>",
        );
        for (id, ex, strategy, status, started, finished) in runs {
            let state = match status.as_str() {
                "running" if daemon::run_is_locked(&self.db_path, id)? => {
                    "<span class=\"running\">動いている</span>".to_string()
                }
                "running" => {
                    "<span class=\"stopped\">止まっている</span>（どのプロセスも動かしていません。続けるならコマンドで再開します）".to_string()
                }
                "finished" => "終了".into(),
                "failed" => "失敗".into(),
                "aborted" => "中止".into(),
                s => esc(s),
            };
            let last = last_decision(conn, id)?.unwrap_or_else(|| "（まだありません）".into());
            let _ = write!(
                b,
                "<tr><td>{id}</td><td>{}</td><td>{}</td><td>{state}</td><td>{}</td><td>{}</td><td>{last}</td></tr>",
                esc(&ex),
                esc(&words::strategy_name(&strategy)),
                Timestamp(started).to_jst_string(),
                finished.map_or(String::new(), |t| Timestamp(t).to_jst_string()),
            );
        }
        b.push_str("</table><p class=\"note\">時刻は JST。デモの開始・停止はコマンドで行います（docs/operations.md）。</p>");
        Ok(b)
    }
}

/// 実行の最後の判断（時刻・判断・保有と対象・理由）を、HTML の断片にする。
fn last_decision(conn: &Connection, run_id: i64) -> Result<Option<String>> {
    let row = conn
        .query_row(
            "SELECT ts, action, held_asset, target_asset, reason FROM decisions
             WHERE run_id = ?1 ORDER BY ts DESC, decision_id DESC LIMIT 1",
            [run_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    Ok(row.map(|(ts, action, held, target, reason)| {
        let mut s = format!("{} {}", Timestamp(ts).to_jst_string(), esc(&action));
        let held = held.as_deref().unwrap_or("JPY");
        match target {
            Some(t) => {
                let _ = write!(s, "（保有 {} → {}）", esc(held), esc(&t));
            }
            None => {
                let _ = write!(s, "（保有 {}）", esc(held));
            }
        }
        if let Some(r) = reason {
            let _ = write!(s, "<br><span class=\"note\">{}</span>", esc(&r));
        }
        s
    }))
}

/// 合言葉を含む URL を書くファイル（`<DB>.ui-<ポート>.url`）。
pub fn url_file_path(db: &Path, port: u16) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push(format!(".ui-{port}.url"));
    PathBuf::from(s)
}

/// 合言葉を含む URL を書いたファイル。手放すと（終了時に）消す。
#[derive(Debug)]
pub struct UrlFile {
    path: PathBuf,
}

impl UrlFile {
    /// 持ち主だけが読めるファイル（Unix では 0600）として新しく作って書く。前の起動のファイルが
    /// 残っていれば消してから作る（残ったファイルの権限を引き継がないように）。
    pub fn write(path: &Path, url: &str) -> Result<Self> {
        use std::io::Write as _;
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(path)?;
        f.write_all(format!("{url}\n").as_bytes())?;
        f.sync_all()?;
        Ok(UrlFile {
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UrlFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `127.0.0.1:<port>` で待ち受ける（`port` が 0 なら空いているポート）。
pub fn bind(port: u16) -> Result<tiny_http::Server> {
    tiny_http::Server::http(("127.0.0.1", port)).map_err(|e| {
        Error::Invalid(format!(
            "127.0.0.1:{port} で待ち受けられません（ほかのプロセスが使っていれば --port で別のポートを指定してください）: {e}"
        ))
    })
}

/// 待ち受けているポート。
pub fn bound_port(server: &tiny_http::Server) -> Result<u16> {
    server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or_else(|| Error::Invalid("待ち受けているポートが分かりません".into()))
}

/// ヘッダーがちょうど 1 つあるときだけ、その値を返す（重ねて送られた `Host` などを信じない）。
fn single_header<'a>(rq: &'a tiny_http::Request, name: &str) -> Option<&'a str> {
    let mut it = rq
        .headers()
        .iter()
        .filter(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name));
    let first = it.next()?;
    it.next().is_none().then(|| first.value.as_str())
}

/// 応答を返す（返せなくても、ブラウザが先に切ったなどなので、待ち受けは続ける）。
fn respond(rq: tiny_http::Request, resp: Response) {
    let headers = resp.headers();
    let mut out = tiny_http::Response::from_data(resp.body).with_status_code(resp.status);
    for (k, v) in headers {
        if let Ok(h) = tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            out.add_header(h);
        }
    }
    let _ = rq.respond(out);
}

/// 本文を読み終えた要求（画面の処理に渡すもの）。
struct Received {
    rq: tiny_http::Request,
    body: Vec<u8>,
}

/// `stop` が立つまで、要求を処理する。
///
/// 本文は、要求ごとのスレッドで読み終えてから、画面の処理（1 つずつ順に）に渡す。`tiny_http` は
/// 1024 バイトを超える本文を、読む側が読むときに接続から読み（時間切れはない）、読み残した本文は
/// 要求を手放すときに読み切ろうとする。画面の処理の中で読むと、本文を送らない要求 1 つで
/// （合言葉を知らないプロセスからでも）画面全体が止まるため。
pub fn serve(app: &mut App, server: &tiny_http::Server, stop: &AtomicBool) -> Result<()> {
    let (tx, rx) = std::sync::mpsc::channel::<Received>();
    while !stop.load(Ordering::SeqCst) {
        // 読み終えた要求を処理する
        while let Ok(Received { rq, body }) = rx.try_recv() {
            let method = rq.method().as_str().to_string();
            let url = rq.url().to_string();
            let host = single_header(&rq, "Host").map(str::to_string);
            let origin = single_header(&rq, "Origin").map(str::to_string);
            let resp = app.handle(&Request {
                method: &method,
                url: &url,
                host: host.as_deref(),
                origin: origin.as_deref(),
                body: &body,
            });
            respond(rq, resp);
        }
        let Some(mut rq) = server.recv_timeout(Duration::from_millis(50))? else {
            continue;
        };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut body = Vec::new();
            match rq.as_reader().take(MAX_BODY + 1).read_to_end(&mut body) {
                Ok(n) if n as u64 <= MAX_BODY => {
                    // 画面の処理が終わっていれば（止めた後）、要求は捨てる
                    let _ = tx.send(Received { rq, body });
                }
                Ok(_) => respond(rq, Response::empty(413)),
                Err(_) => respond(rq, Response::empty(400)),
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(tag: &str) -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ca-test-ui-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = daemon::canonical_path(&dir.join("ui.db")).unwrap();
        let db = Db::open_without_migration(&path).unwrap().unwrap();
        (
            App::new(db, path, "ui.db".into(), 8765, DEFAULT_VIEWER_PORT).unwrap(),
            dir,
        )
    }

    fn get<'a>(url: &'a str, host: &'a str) -> Request<'a> {
        Request {
            method: "GET",
            url,
            host: Some(host),
            origin: None,
            body: b"",
        }
    }

    #[test]
    fn opens_page_with_token_and_security_headers() {
        let (mut a, dir) = app("page");
        let url = format!("/{}/", a.token);
        for host in ["127.0.0.1:8765", "localhost:8765", "LOCALHOST:8765"] {
            let r = a.handle(&get(&url, host));
            assert_eq!(r.status, 200, "{host}");
            let body = String::from_utf8(r.body.clone()).unwrap();
            assert!(body.contains("デモの実行はまだありません"), "{body}");
            assert!(!body.contains("<script"), "スクリプトを置かない");
            assert!(
                r.headers()
                    .contains(&("Referrer-Policy", "same-origin".to_string()))
            );
        }
        // 閲覧ツールへのリンクは、合言葉を含まない、同じ名前の別のポート
        let body = String::from_utf8(a.handle(&get(&url, "localhost:8765")).body).unwrap();
        assert!(body.contains("href=\"http://localhost:8001/\""), "{body}");
        // 幅の狭い画面向けの表示（#113）：画面の一覧は nav にまとめ、狭い画面用の CSS を持つ
        assert!(body.contains("<nav aria-label=\"画面\">"), "{body}");
        assert!(body.contains("@media (max-width: 40rem)"), "{body}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_other_hosts() {
        let (mut a, dir) = app("host");
        let url = format!("/{}/", a.token);
        // DNS リバインディング（ほかの名前）・違うポート（転送のポート違いも）・Host なし
        for host in [
            Some("evil.example:8765"),
            Some("evil.example"),
            Some("127.0.0.1:8001"),
            Some("localhost"),
            Some("127.0.0.1.evil.example:8765"),
            Some("[::1]:8765"),
            None,
        ] {
            let r = a.handle(&Request {
                host,
                ..get(&url, "")
            });
            assert_eq!(r.status, 400, "{host:?}");
            assert!(r.body.is_empty(), "{host:?}");
            // 断る応答にも、ヘッダーは付ける
            assert!(
                r.headers()
                    .contains(&("Referrer-Policy", "same-origin".to_string()))
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_wrong_token_without_content() {
        let (mut a, dir) = app("token");
        let wrong = "0".repeat(a.token.len());
        let short = a.token[..10].to_string();
        for url in [
            "/".to_string(),
            "/favicon.ico".to_string(),
            format!("/{wrong}/"),
            format!("/{short}/"),
            format!("/{}", a.token), // 末尾の / がない
            format!("http://localhost:8765/{}/", a.token),
        ] {
            let r = a.handle(&get(&url, "localhost:8765"));
            assert_eq!(r.status, 404, "{url}");
            assert!(r.body.is_empty(), "画面もフォームの確認値も返さない: {url}");
        }
        // 書き込みも同じ
        let body = format!("csrf={}", a.csrf);
        let r = a.handle(&Request {
            method: "POST",
            url: &format!("/{wrong}/"),
            host: Some("localhost:8765"),
            origin: Some("http://localhost:8765"),
            body: body.as_bytes(),
        });
        assert_eq!(r.status, 404);
        assert!(r.body.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// タブのアイコンは合言葉のパスの下だけで返し、画面からそこを指す（#134）。
    #[test]
    fn icon_is_served_under_the_token() {
        let (mut a, dir) = app("icon");
        let url = format!("/{}/icon.svg", a.token);
        let home = a.handle(&get(&format!("/{}/", a.token), "localhost:8765"));
        let home = String::from_utf8(home.body).unwrap();
        assert!(home.contains(&format!("href=\"{url}\"")), "{home}");
        let r = a.handle(&get(&url, "localhost:8765"));
        assert_eq!((r.status, r.content_type), (200, Some("image/svg+xml")));
        assert!(r.body.starts_with(b"<svg "));
        let r = a.handle(&get("/icon.svg", "localhost:8765"));
        assert_eq!(r.status, 404);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 「終了」は、旗を渡したときだけ出し、押すと旗を立てる（#96）。
    #[test]
    fn quit_button_stops_only_when_enabled() {
        let (a, dir) = app("quit");
        let quit = |a: &mut App| {
            let body = format!("csrf={}", a.csrf);
            a.handle(&Request {
                method: "POST",
                url: &format!("/{}/quit", a.token),
                host: Some("localhost:8765"),
                origin: Some("http://localhost:8765"),
                body: body.as_bytes(),
            })
        };
        // 旗がなければ、帯に出さず、送っても何もしない
        let mut a = a;
        let home = String::from_utf8(
            a.handle(&get(&format!("/{}/", a.token), "localhost:8765"))
                .body,
        )
        .unwrap();
        assert!(!home.contains("/quit"), "{home}");
        assert_eq!(quit(&mut a).status, 404);
        // 旗を渡すと、帯に「終了」を出し、押すと旗を立てる
        let stop = Arc::new(AtomicBool::new(false));
        let mut a = a
            .with_quit(stop.clone())
            .with_notice(Some("置き場所を変えました".into()));
        let home = String::from_utf8(
            a.handle(&get(&format!("/{}/", a.token), "localhost:8765"))
                .body,
        )
        .unwrap();
        assert!(home.contains(&format!("/{}/quit", a.token)), "{home}");
        assert!(home.contains("置き場所を変えました"), "{home}");
        assert!(!stop.load(Ordering::SeqCst));
        let r = quit(&mut a);
        assert_eq!(r.status, 200);
        assert!(String::from_utf8(r.body).unwrap().contains("終了しました"));
        assert!(stop.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_cross_origin_writes() {
        let (mut a, dir) = app("csrf");
        let url = format!("/{}/", a.token);
        let good = format!("csrf={}", a.csrf);
        let bad = format!("csrf={}", "0".repeat(a.csrf.len()));
        let post = |origin: Option<&'static str>, body: &str, a: &mut App| {
            a.handle(&Request {
                method: "POST",
                url: &url,
                host: Some("localhost:8765"),
                origin,
                body: body.as_bytes(),
            })
        };
        // ほかのオリジン（閲覧ツールのポートも別のオリジン）、Origin なし、null
        for origin in [
            Some("http://evil.example"),
            Some("http://localhost:8001"),
            Some("http://127.0.0.1:8765"), // Host と違う名前
            Some("https://localhost:8765"),
            Some("null"),
            None,
        ] {
            let r = post(origin, &good, &mut a);
            assert_eq!(r.status, 403, "{origin:?}");
            assert!(r.body.is_empty());
        }
        // 確認値がない・違う
        for body in ["", "x=1", bad.as_str()] {
            let r = post(Some("http://localhost:8765"), body, &mut a);
            assert_eq!(r.status, 403, "{body}");
        }
        // 同じオリジンで確認値が合えば、確かめを通る（書き込みのページはまだないので 404）
        let r = post(
            Some("http://localhost:8765"),
            &format!("a=b&{good}"),
            &mut a,
        );
        assert_eq!(r.status, 404);
        // 書き込み以外の方法は断る
        let r = a.handle(&Request {
            method: "PUT",
            ..get(&url, "localhost:8765")
        });
        assert_eq!(r.status, 405);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shows_demo_status_with_run_lock() {
        let (mut a, dir) = app("demo");
        a.db.conn()
            .execute_batch(
                "INSERT INTO exchanges (exchange, name) VALUES ('ex', 'ex');
                 INSERT INTO runs (run_id, mode, exchange, strategy, params_json, exec_model_json, initial_jpy, interval, started_at)
                 VALUES (7, 'paper', 'ex', 'hold<x>', '{}', '{}', '10000', '1day', 0);
                 INSERT INTO decisions (run_id, ts, held_asset, universe_json, scores_json, action, target_asset, reason)
                 VALUES (7, 86400000, NULL, '[]', '{}', 'enter', 'BTC', '理由<b>');",
            )
            .unwrap();
        let url = format!("/{}/", a.token);
        let page =
            |a: &mut App| String::from_utf8(a.handle(&get(&url, "localhost:8765")).body).unwrap();
        // ロックを持つプロセスがなければ「止まっている」
        let body = page(&mut a);
        assert!(body.contains("止まっている"), "{body}");
        assert!(body.contains("enter（保有 JPY → BTC）"), "{body}");
        assert!(
            body.contains("hold&lt;x&gt;") && body.contains("理由&lt;b&gt;"),
            "エスケープする"
        );
        // 実行のロックを持たれていれば「動いている」
        let lock = daemon::lock_run(&a.db_path, 7).unwrap();
        assert!(page(&mut a).contains("動いている"));
        drop(lock);
        assert!(page(&mut a).contains("止まっている"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn decodes_form_values() {
        assert_eq!(
            form_value(b"a=1&csrf=x%2By+z", "csrf").as_deref(),
            Some("x+y z")
        );
        assert_eq!(form_value(b"csrf=%zz", "csrf"), None);
        assert_eq!(form_value(b"csrfx=1", "csrf"), None);
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd") && !same_secret("abc", "ab"));
        let t = random_hex(32).unwrap();
        assert_eq!(t.len(), 64);
        assert_ne!(t, random_hex(32).unwrap());
    }

    #[test]
    fn url_file_is_private_and_removed_on_drop() {
        let dir = std::env::temp_dir().join(format!("ca-test-ui-url-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = url_file_path(&dir.join("a.db"), 8765);
        assert!(p.to_string_lossy().ends_with("a.db.ui-8765.url"));
        // 前の起動で残ったファイルは消してから作る
        std::fs::write(&p, "old").unwrap();
        let f = UrlFile::write(&p, "http://localhost:8765/t/").unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "http://localhost:8765/t/\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0, "持ち主だけ（{mode:o}）");
        }
        drop(f);
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 実際に待ち受けて、画面を開ける・違う Host を断ることを確かめる。
    #[test]
    fn serves_over_http() {
        use std::io::Write as _;
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("ca-test-ui-http-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = daemon::canonical_path(&dir.join("ui.db")).unwrap();
        let server = bind(0).unwrap();
        let port = bound_port(&server).unwrap();
        let db = Db::open_without_migration(&path).unwrap().unwrap();
        let mut a = App::new(db, path, "ui.db".into(), port, DEFAULT_VIEWER_PORT).unwrap();
        let token = a.token.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let th = std::thread::spawn(move || serve(&mut a, &server, &s2));
        let send = |host: &str, path: &str| {
            let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(
                c,
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut s = String::new();
            c.read_to_string(&mut s).unwrap();
            s
        };
        // 本文を送らない書き込みの要求（合言葉なし）があっても、ほかの要求は止まらない
        let mut stalled = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stalled,
            "POST / HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Length: 5000\r\n\r\n"
        )
        .unwrap();
        stalled.flush().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let ok = send(&format!("localhost:{port}"), &format!("/{token}/"));
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(
            ok.to_ascii_lowercase()
                .contains("referrer-policy: same-origin"),
            "{ok}"
        );
        assert!(ok.contains("crypto-analyzer 操作画面"));
        let bad = send(&format!("evil.example:{port}"), &format!("/{token}/"));
        assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");
        assert!(!bad.contains("操作画面"));
        stop.store(true, Ordering::SeqCst);
        th.join().unwrap().unwrap();
        drop(stalled);
        let _ = std::fs::remove_dir_all(dir);
    }
}
