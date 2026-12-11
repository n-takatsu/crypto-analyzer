//! 操作画面を起動する共通の処理（`ui` コマンドと、インストールしたアプリの入り口、#96）。
//!
//! - [`open`] — データベースを（移行しない開き方で）開き、待ち受けを始め、合言葉つきの URL を
//!   持ち主だけが読めるファイルに書く。`ui` コマンドとアプリの両方がこれを通る。
//! - [`app_data_dir`] — アプリのデータの置き場所（ドキュメント\crypto-analyzer。ドキュメントが
//!   OneDrive で同期されているときは、SQLite が壊れるおそれがあるので AppData\Local に置く）。
//! - [`running_url`] — 同じデータベースの操作画面がもう動いていれば、その URL（2 つ目は起動しない）。
//! - [`open_browser`]・[`show_error`] — ブラウザで開く・コンソールのないアプリでエラーを知らせる。

use crate::files::ShowPath as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{App, UrlFile, bind, bound_port, mismatch_guidance, url_file_path};
use crate::daemon;
use crate::storage::Db;
use crate::{Error, Result};

/// アプリのデータの置き場所のフォルダー名。
pub const APP_DIR_NAME: &str = "crypto-analyzer";
/// アプリが使うデータベースのファイル名。
pub const APP_DB_NAME: &str = "crypto-analyzer.db";

/// 起動した操作画面（待ち受けを始め、URL のファイルを書いたところ）。
pub struct Launched {
    pub app: App,
    pub server: tiny_http::Server,
    /// 合言葉を含む URL（端末かブラウザにだけ渡し、ログには残さない）
    pub url: String,
    /// URL を書いたファイル（手放すと消す）
    pub url_file: UrlFile,
    /// データベースを新しく作ったか
    pub created: bool,
}

/// データベースを開き（なければ作り）、`127.0.0.1:<port>` で待ち受けを始める。
///
/// 移行はしない（版が合わなければ案内を返す。docs/design.md「画面の作り」）。
pub fn open(db_path: &Path, port: u16, viewer_port: u16) -> Result<Launched> {
    // 先に待ち受けを始める（ポートが使われていて起動できないときに、空のデータベースを残さない）
    let server = bind(port)?;
    let port = bound_port(&server)?;
    let canonical = daemon::canonical_path(db_path)?;
    let existed = db_path.exists();
    let db = match Db::open_without_migration(db_path)? {
        Ok(db) => db,
        Err(m) => return Err(Error::Invalid(mismatch_guidance(m, db_path))),
    };
    let app = App::new(
        db,
        canonical,
        db_path.shown().to_string(),
        port,
        viewer_port,
    )?
    // ホームのローソク足のために、足りない日足だけを公開 API から取得する（#119）
    .with_home_fetch(true);
    let url = app.url();
    let url_file = UrlFile::write(&url_file_path(db_path, port), &url)
        .map_err(|e| Error::Invalid(format!("合言葉つきの URL のファイルを書けません: {e}")))?;
    Ok(Launched {
        app,
        server,
        url,
        url_file,
        created: !existed,
    })
}

/// 同じデータベース・ポートの操作画面が動いていれば、その URL。
///
/// URL のファイルがあり、そのポートで待ち受けているときだけ返す（前の起動が残したファイルは無視する）。
pub fn running_url(db_path: &Path, port: u16) -> Option<String> {
    let text = std::fs::read_to_string(url_file_path(db_path, port)).ok()?;
    let url = text.lines().next()?.trim().to_string();
    if !url.starts_with(&format!("http://localhost:{port}/")) {
        return None;
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok()?;
    Some(url)
}

/// アプリのデータの置き場所と、画面で知らせること（置き場所を変えたとき）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppDir {
    pub path: PathBuf,
    pub notice: Option<String>,
}

/// アプリのデータの置き場所を決める（作りはしない）。
pub fn app_data_dir() -> Result<AppDir> {
    choose_dir(documents_dir(), &onedrive_roots(), local_data_dir())
}

/// ドキュメントの下に置く。ドキュメントが OneDrive の同期の中なら、AppData\Local（Linux なら
/// ドキュメントがないときのホーム）に置き、そのことを知らせる。
fn choose_dir(
    documents: Option<PathBuf>,
    onedrive: &[PathBuf],
    local: Option<PathBuf>,
) -> Result<AppDir> {
    let synced = |d: &Path| {
        let d = d.to_string_lossy().to_lowercase();
        onedrive.iter().any(|r| {
            let r = r.to_string_lossy().to_lowercase();
            let r = r.trim_end_matches(['\\', '/']);
            !r.is_empty()
                && d.starts_with(r)
                && matches!(d[r.len()..].chars().next(), None | Some('\\' | '/'))
        })
    };
    match (documents, local) {
        // 同期の中でも、ほかに置く場所がなければドキュメントの下
        (Some(d), None) => Ok(AppDir {
            path: d.join(APP_DIR_NAME),
            notice: None,
        }),
        (Some(d), Some(_)) if !synced(&d) => Ok(AppDir {
            path: d.join(APP_DIR_NAME),
            notice: None,
        }),
        (Some(d), Some(l)) => Ok(AppDir {
            path: l.join(APP_DIR_NAME),
            notice: Some(format!(
                "ドキュメント（{}）は OneDrive で同期されているため、データベースはこちらに置きました。同期のフォルダーでは、データベース（SQLite）が壊れることがあります。",
                d.shown()
            )),
        }),
        (None, Some(l)) => Ok(AppDir {
            path: l.join(APP_DIR_NAME),
            notice: None,
        }),
        (None, None) => Err(Error::Invalid(
            "データの置き場所（ドキュメントのフォルダー）が分かりません".into(),
        )),
    }
}

/// OneDrive の同期のフォルダー（Windows が環境変数に入れるもの）。
fn onedrive_roots() -> Vec<PathBuf> {
    ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
        .iter()
        .filter_map(std::env::var_os)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .collect()
}

#[cfg(windows)]
fn documents_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_Documents, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };
    let mut p: *mut u16 = std::ptr::null_mut();
    // SAFETY: 戻り値の文字列は CoTaskMemFree で手放す（失敗しても p は手放してよい）
    unsafe {
        let hr = SHGetKnownFolderPath(
            &FOLDERID_Documents,
            KF_FLAG_DEFAULT as _,
            std::ptr::null_mut(),
            &mut p,
        );
        let out = if hr >= 0 && !p.is_null() {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            Some(PathBuf::from(std::ffi::OsString::from_wide(
                std::slice::from_raw_parts(p, len),
            )))
        } else {
            None
        };
        CoTaskMemFree(p as _);
        out
    }
}

#[cfg(not(windows))]
fn documents_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let docs = home.join("Documents");
    Some(if docs.is_dir() { docs } else { home })
}

#[cfg(windows)]
fn local_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(not(windows))]
fn local_data_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 既定のブラウザで URL を開く。
#[cfg(windows)]
pub fn open_browser(url: &str) -> Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let (op, file) = (wide("open"), wide(url));
    // SAFETY: 文字列は呼び出しの間生きている、0 で終わる UTF-16
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // 32 以下はエラー（ShellExecute の決まり）
    if (r as isize) <= 32 {
        return Err(Error::Invalid("ブラウザを開けません".into()));
    }
    Ok(())
}

/// 既定のブラウザで URL を開く。
#[cfg(not(windows))]
pub fn open_browser(url: &str) -> Result<()> {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(cmd)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| Error::Invalid(format!("ブラウザを開けません（{cmd}）: {e}")))
}

/// エラーを知らせる（Windows ではメッセージの窓。コンソールのないアプリでも見えるように）。
#[cfg(windows)]
pub fn show_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let (text, caption) = (wide(message), wide("crypto-analyzer"));
    // SAFETY: 文字列は呼び出しの間生きている、0 で終わる UTF-16
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// エラーを知らせる。
#[cfg(not(windows))]
pub fn show_error(message: &str) {
    eprintln!("{message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn data_goes_under_documents_unless_onedrive_syncs_it() {
        let local = Some(p(r"C:\Users\a\AppData\Local"));
        // ふつうはドキュメントの下
        let d = choose_dir(Some(p(r"C:\Users\a\Documents")), &[], local.clone()).unwrap();
        assert_eq!(d.path, p(r"C:\Users\a\Documents").join(APP_DIR_NAME));
        assert!(d.notice.is_none());
        // OneDrive が別の場所なら、ドキュメントのまま
        let od = [p(r"C:\Users\a\OneDrive")];
        let d = choose_dir(Some(p(r"C:\Users\a\Documents")), &od, local.clone()).unwrap();
        assert_eq!(d.path, p(r"C:\Users\a\Documents").join(APP_DIR_NAME));
        // 名前が似ているだけのフォルダーは同期の中とみなさない
        let d = choose_dir(
            Some(p(r"C:\Users\a\OneDrive2\Documents")),
            &od,
            local.clone(),
        )
        .unwrap();
        assert!(d.notice.is_none());
        // ドキュメントが OneDrive の中（大文字・小文字の違いも）なら AppData\Local に置き、知らせる
        let d = choose_dir(
            Some(p(r"c:\users\a\onedrive\ドキュメント")),
            &od,
            local.clone(),
        )
        .unwrap();
        assert_eq!(d.path, p(r"C:\Users\a\AppData\Local").join(APP_DIR_NAME));
        assert!(d.notice.unwrap().contains("OneDrive"));
        // ドキュメントが分からなければ AppData\Local、どちらもなければエラー
        let d = choose_dir(None, &od, local).unwrap();
        assert_eq!(d.path, p(r"C:\Users\a\AppData\Local").join(APP_DIR_NAME));
        assert!(choose_dir(None, &[], None).is_err());
    }

    #[test]
    fn running_url_needs_the_file_and_a_listener() {
        let dir = std::env::temp_dir().join(format!("ca-test-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("a.db");
        let l = open(&db, 0, 8001).unwrap();
        assert!(l.created);
        let port = bound_port(&l.server).unwrap();
        // 待ち受けていてファイルがあれば、その URL
        assert_eq!(running_url(&db, port).as_deref(), Some(l.url.as_str()));
        // 別のポートのファイルはない
        assert!(running_url(&db, port.wrapping_add(1)).is_none());
        // 止めた後（ファイルが消える・待ち受けがない）は None
        drop(l);
        assert!(running_url(&db, port).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
