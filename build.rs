//! ビルド時の git コミットハッシュを `runs.code_version` 用に埋め込む。git がなければ何もしない。

use std::process::Command;

fn main() {
    // 未ステージの編集でも識別子（-dirty）を再計算するよう、追跡対象のソース・設定も監視する。
    for path in [
        ".git/HEAD",
        ".git/index",
        "src",
        "tests",
        "schema.sql",
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
    ] {
        println!("cargo:rerun-if-changed={path}");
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
