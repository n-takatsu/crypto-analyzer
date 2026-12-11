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
        .ok_or_else(|| Error::Invalid(format!("{} はファイル名ではありません", path.shown())))?;
    Ok(dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    )))
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> Error {
    Error::Invalid(format!("{} を{what}: {e}", path.shown()))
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

/// 利用者に見せる場所（`path.shown()`。`Path::display` の代わりに使う、#107）。
///
/// 場所を正規化すると、Windows では長いパスの形（`\\?\C:\…`・`\\?\UNC\server\share\…`）で返る。
/// ロックや同じファイルかの判定にはその形のまま使い、見せるときだけふだんの形（`C:\…`・`\\server\share\…`）に戻す。
pub trait ShowPath {
    fn shown(&self) -> Shown<'_>;

    /// 画面に出す場所（ユーザーのフォルダーを `%USERPROFILE%`・`~` と短く書き、ユーザー名を出さない、#117）。
    ///
    /// 操作画面のページにだけ使う。コマンドの出力・ログ・エラーメッセージは、貼ってそのまま使えるように
    /// [`ShowPath::shown`] で場所をそのまま出す。
    fn shown_short(&self) -> String;
}

impl ShowPath for Path {
    fn shown(&self) -> Shown<'_> {
        Shown(self)
    }

    fn shown_short(&self) -> String {
        let s = self.shown().to_string();
        let (var, home) = if cfg!(windows) {
            ("USERPROFILE", "%USERPROFILE%")
        } else {
            ("HOME", "~")
        };
        match std::env::var_os(var) {
            Some(h) => shorten_home(&s, &h.to_string_lossy(), home, cfg!(windows)),
            None => s,
        }
    }
}

/// `path` がユーザーのフォルダー `home` の中なら、その部分を `label` に置き換える。
///
/// フォルダー名の途中では切らない（`C:\Users\a` のホームで `C:\Users\ab\…` は短くしない）。
/// `windows` なら、大文字小文字と `\`・`/` の違いを同じとみなす。
fn shorten_home(path: &str, home: &str, label: &str, windows: bool) -> String {
    let sep = |c: char| c == '/' || (windows && c == '\\');
    let home = home.trim_end_matches(sep);
    // ホームが分からない・ルートそのもの（`/`・`C:`）なら短くしない
    if home.is_empty() || (windows && home.len() <= 2) {
        return path.to_string();
    }
    let same = |a: char, b: char| {
        if windows {
            (sep(a) && sep(b)) || a.to_lowercase().eq(b.to_lowercase())
        } else {
            a == b
        }
    };
    let mut rest = path.char_indices();
    for h in home.chars() {
        match rest.next() {
            Some((_, p)) if same(p, h) => {}
            _ => return path.to_string(),
        }
    }
    let tail = rest.next().map_or("", |(i, _)| &path[i..]);
    if tail.is_empty() {
        label.to_string()
    } else if tail.starts_with(sep) {
        format!("{label}{tail}")
    } else {
        path.to_string()
    }
}

/// [`ShowPath::shown`] の表示。
pub struct Shown<'a>(&'a Path);

impl std::fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.0.to_string_lossy();
        if cfg!(windows) {
            f.write_str(&plain_windows_path(&s))
        } else {
            f.write_str(&s)
        }
    }
}

/// Windows の長いパスの形を、ふだんの形に戻す（ドライブ文字の場所と UNC の場所だけ。ほかはそのまま）。
fn plain_windows_path(s: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}").into();
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return rest.into();
        }
    }
    s.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 長いパスの形は、ドライブ文字と UNC の場所だけ、ふだんの形に戻す（#107）。
    #[test]
    fn plain_windows_path_drops_the_verbatim_prefix() {
        assert_eq!(
            plain_windows_path(r"\\?\C:\Users\a\m.db.bak"),
            r"C:\Users\a\m.db.bak"
        );
        assert_eq!(
            plain_windows_path(r"\\?\UNC\nas\share\m.db"),
            r"\\nas\share\m.db"
        );
        // ふだんの形・ほかの長いパスの形（ボリュームの GUID など）・Unix の場所はそのまま
        for s in [
            r"C:\Users\a\m.db",
            r"\\nas\share\m.db",
            r"\\?\Volume{0b1c}\m.db",
            r"\\?\C:",
            "/home/a/m.db",
        ] {
            assert_eq!(plain_windows_path(s), s);
        }
        let p = Path::new("data").join("m.db");
        #[allow(clippy::disallowed_methods)]
        let display = p.display().to_string();
        assert_eq!(p.shown().to_string(), display);
    }

    /// 画面に出す場所では、ユーザーのフォルダーを短く書く（#117）。
    #[test]
    fn shorten_home_hides_the_user_folder() {
        let w = |p: &str| shorten_home(p, r"C:\Users\alice", "%USERPROFILE%", true);
        assert_eq!(
            w(r"C:\Users\alice\Documents\crypto-analyzer\crypto-analyzer.db"),
            r"%USERPROFILE%\Documents\crypto-analyzer\crypto-analyzer.db"
        );
        // 大文字小文字・区切りの違い、ホームそのもの
        assert_eq!(
            w("c:/users/ALICE/AppData/m.db"),
            "%USERPROFILE%/AppData/m.db"
        );
        assert_eq!(w(r"C:\Users\alice"), "%USERPROFILE%");
        // 名前が似ているだけのフォルダー・ホームの外はそのまま
        for p in [
            r"C:\Users\alicex\m.db",
            r"D:\data\m.db",
            "ui.db",
            r"C:\Users\ali",
        ] {
            assert_eq!(w(p), p);
        }
        // ホームの末尾の区切りは無視する。ルートそのものは短くしない
        assert_eq!(
            shorten_home(
                r"C:\Users\alice\m.db",
                r"C:\Users\alice\",
                "%USERPROFILE%",
                true
            ),
            r"%USERPROFILE%\m.db"
        );
        assert_eq!(
            shorten_home(r"C:\m.db", r"C:\", "%USERPROFILE%", true),
            r"C:\m.db"
        );
        // Unix は大文字小文字を区別し、`\` を区切りとみなさない
        let u = |p: &str| shorten_home(p, "/home/alice", "~", false);
        assert_eq!(u("/home/alice/crypto-analyzer.db"), "~/crypto-analyzer.db");
        assert_eq!(u("/home/Alice/m.db"), "/home/Alice/m.db");
        assert_eq!(u("/home/alice2/m.db"), "/home/alice2/m.db");
        assert_eq!(shorten_home("/m.db", "/", "~", false), "/m.db");
    }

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
