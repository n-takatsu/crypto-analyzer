//! ビルド時の git コミットハッシュを `runs.code_version` 用に埋め込む。git がなければ何もしない。
//! Windows では、実行ファイルにアイコンも埋め込む（#134）。
//! 環境変数 `CRYPTO_ANALYZER_GIT_HASH` があればそれを使う（`.git` を含めない Docker のビルド用、#31）。

use std::process::Command;

/// 実行ファイル（アプリの入り口とコマンド）にアイコンと版の情報を埋め込む。
#[cfg(windows)]
fn embed_icon() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        // タスクマネージャーなどに出る名前（既定は Cargo.toml の長い説明文）
        .set("FileDescription", "crypto-analyzer")
        .compile()
        .expect("アイコンを埋め込めません（Windows SDK の rc.exe が必要です）");
}

#[cfg(not(windows))]
fn embed_icon() {}

fn main() {
    embed_icon();
    // `git status` の判定対象（追跡対象のファイル）と再実行の条件を一致させる。
    // 追跡対象のどれかを編集すれば識別子（-dirty）が再計算される。
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CRYPTO_ANALYZER_GIT_HASH");
    if let Some(h) = std::env::var("CRYPTO_ANALYZER_GIT_HASH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        println!("cargo:rustc-env=CRYPTO_ANALYZER_GIT_HASH={h}");
        return;
    }
    if let Some(files) = Command::new("git")
        .args(["ls-files", "-z"])
        .output()
        .ok()
        .filter(|o| o.status.success())
    {
        for path in files.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            if let Ok(p) = std::str::from_utf8(path) {
                println!("cargo:rerun-if-changed={p}");
            }
        }
    }
    let hash = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let dirty = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| !o.stdout.is_empty());
    if let Some(h) = hash {
        let v = if dirty { format!("{h}-dirty") } else { h };
        println!("cargo:rustc-env=CRYPTO_ANALYZER_GIT_HASH={v}");
    }
}
