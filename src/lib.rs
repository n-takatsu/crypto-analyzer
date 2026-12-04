//! crypto-analyzer
//!
//! 暗号資産の売買戦略を、実資金を使わずにバックテストとデモ運用で検証するツール。
//! 構成・trait・実行ループは `docs/architecture.md`、データベース構造は `schema.sql` を参照。

pub mod catalog;
pub mod config;
pub mod daemon;
pub mod domain;
pub mod engine;
pub mod error;
pub mod execution;
pub mod files;
pub mod market_data;
pub mod portfolio;
pub mod recorder;
pub mod report;
pub mod setup;
pub mod storage;
pub mod strategy;
pub mod ui;

pub use error::{Error, Result};
