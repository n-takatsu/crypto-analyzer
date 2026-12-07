//! ファイルの書き出し（書きかけのファイルを残さない）。コマンドと操作画面で同じ処理を使う。

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// 書き出し先と同じフォルダーに作る一時ファイルの場所。
fn temp_beside(path: &Path) -> Result<PathBuf> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .ok_or_else(|| Error::Invalid(format!("{} はファイル名ではありません", path.display())))?;
    Ok(dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    )))
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> Error {
    Error::Invalid(format!("{} を{what}: {e}", path.display()))
}

/// 一時ファイルに書いて同期する。
fn write_temp(tmp: &Path, bytes: &[u8]) -> Result<File> {
    let mut f = File::create_new(tmp).map_err(|e| io_err("作成できません", tmp, e))?;
    let r = f.write_all(bytes).and_then(|()| f.sync_all());
    if let Err(e) = r {
        drop(f);
        let _ = std::fs::remove_file(tmp);
        return Err(io_err("書けません", tmp, e));
    }
    Ok(f)
}

/// 中身を同じフォルダーの一時ファイルに書き終えてから、`path` を置き換える（上書きを確かめた後に使う）。
/// 途中で失敗しても、`path` に書きかけのファイルを残さない。
pub fn replace_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temp_beside(path)?;
    drop(write_temp(&tmp, bytes)?);
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io_err("書けません", path, e)
    })
}

/// 中身を同じフォルダーの一時ファイルに書き終えてから、`path` として公開する（既にあれば上書きしない）。
/// 途中で失敗したら一時ファイルだけを消し、`path` に書きかけのファイルを残さない。
pub fn publish_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temp_beside(path)?;
    let f = write_temp(&tmp, bytes)?;
    // ハードリンクは、同じ名前のファイルがあれば失敗する（上書きしない）
    let r = std::fs::hard_link(&tmp, path).map_err(|e| io_err("作成できません", path, e));
    drop(f);
    // 自分で作った一時ファイルだけを消す
    let _ = std::fs::remove_file(&tmp);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_does_not_overwrite_and_replace_does() {
        let dir = std::env::temp_dir().join(format!("ca-test-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.toml");
        publish_new_file(&p, b"one").unwrap();
        assert!(publish_new_file(&p, b"two").is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        replace_file(&p, b"three").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"three");
        // 一時ファイルを残さない
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
