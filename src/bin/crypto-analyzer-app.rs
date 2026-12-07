//! インストールしたアプリの入り口（スタートメニューから起動する、#96）。
//!
//! - Windows ではコンソールの窓を出さない。操作画面を裏で動かし、既定のブラウザで開く。
//! - データは「ドキュメント\crypto-analyzer」（OneDrive で同期されていれば AppData\Local）に置く。
//!   データベース `crypto-analyzer.db` と、画面で作る実行設定ファイルを、ここに置く。
//! - 同じデータベースの操作画面がもう動いていれば、新しく起動せず、その画面をブラウザで開く。
//! - 止めるのは、画面の上の帯の「終了」。起動できないときは、メッセージの窓で知らせる。
//! - 合言葉つきの URL は、ブラウザと、持ち主だけが読めるファイルにだけ渡す（ログに残さない）。
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crypto_analyzer::ui::{self, launch};

fn main() {
    if let Err(e) = run() {
        launch::show_error(&format!("crypto-analyzer を起動できません。\n\n{e}"));
        std::process::exit(1);
    }
}

/// 確かめるときだけ、置き場所とポートを変える（デバッグ用のビルドだけ。配る版では使えない）。
#[cfg(debug_assertions)]
fn overrides(dir: launch::AppDir) -> (launch::AppDir, u16) {
    let dir = match std::env::var_os("CRYPTO_ANALYZER_APP_DIR") {
        Some(d) if !d.is_empty() => launch::AppDir {
            path: d.into(),
            notice: None,
        },
        _ => dir,
    };
    let port = std::env::var("CRYPTO_ANALYZER_APP_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(ui::DEFAULT_PORT);
    (dir, port)
}

#[cfg(not(debug_assertions))]
fn overrides(dir: launch::AppDir) -> (launch::AppDir, u16) {
    (dir, ui::DEFAULT_PORT)
}

fn run() -> crypto_analyzer::Result<()> {
    let (dir, port) = overrides(launch::app_data_dir()?);
    std::fs::create_dir_all(&dir.path)?;
    let db = dir.path.join(launch::APP_DB_NAME);
    if let Some(url) = launch::running_url(&db, port) {
        return launch::open_browser(&url);
    }
    let launched = launch::open(&db, port, ui::DEFAULT_VIEWER_PORT).map_err(|e| {
        crypto_analyzer::Error::Invalid(format!(
            "{e}\n\nポート {port} を、ほかのプログラム（コマンドで起動した操作画面など）が使っているときは、それを止めてから起動し直してください。"
        ))
    })?;
    let stop = Arc::new(AtomicBool::new(false));
    let launch::Launched {
        app,
        server,
        url,
        url_file,
        ..
    } = launched;
    let mut app = app
        .with_out_dir(dir.path.clone())
        .with_quit(stop.clone())
        .with_notice(dir.notice);
    launch::open_browser(&url)?;
    ui::serve(&mut app, &server, &stop)?;
    drop(url_file);
    Ok(())
}
