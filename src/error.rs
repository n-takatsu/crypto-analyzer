//! ライブラリ共通のエラー型。

/// ライブラリのエラー。秘密情報をメッセージに含めないこと。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("データベースのエラー: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("入出力のエラー: {0}")]
    Io(#[from] std::io::Error),
    #[error("不正なデータ: {0}")]
    Invalid(String),
    #[error("見つかりません: {0}")]
    NotFound(String),
    #[error("未実装の機能です: {0}")]
    Unsupported(String),
    #[error("データ取得のエラー: {0}")]
    Fetch(String),
    #[error("解析のエラー: {0}")]
    Parse(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<toml::de::Error> for Error {
    fn from(e: toml::de::Error) -> Self {
        Error::Parse(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Parse(e.to_string())
    }
}

impl From<csv::Error> for Error {
    fn from(e: csv::Error) -> Self {
        Error::Parse(e.to_string())
    }
}

impl From<rust_decimal::Error> for Error {
    fn from(e: rust_decimal::Error) -> Self {
        Error::Parse(e.to_string())
    }
}
