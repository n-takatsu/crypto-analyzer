# 試す・意見を送る・コードを見る

crypto-analyzer を試していただき、ありがとうございます。使ってみた感想、不具合、分かりにくかった所、コードへの指摘を歓迎します。

> **注意**: 本ツールは投資助言を目的としたものではありません。バックテストやデモ運用の結果は、将来の成績を示すものではありません。

## 試す

- Windows: [リリース](https://github.com/n-takatsu/crypto-analyzer/releases)の最新版のインストーラ `crypto-analyzer-setup-v<版>.exe` で入れ、スタートメニューから起動します。手順は README の「クイックスタート」です。
- Linux、またはインストールせずに使うとき: [操作画面のガイド](docs/ui-guide.md) の最初の節を参照してください。
- API キーは要りません（取引所の公開 API だけを使います）。注文は出しません（デモ運用も、公開 API の板で約定を模擬するだけです）。

試していただきたい流れの例: インストール → 初回セットアップ → 試算 → 実行結果を見る → 条件を変えて比べる。どこで迷ったか、何が分かりにくかったかを教えていただけると助かります。

## 意見を送る

[Issues](https://github.com/n-takatsu/crypto-analyzer/issues/new/choose) から、ひな形を選んで書いてください。

- **不具合**: 版（Windows の「設定」→「アプリ」の crypto-analyzer に出る版、または `crypto-analyzer --version`）・OS・どの画面で何をしたか・出たメッセージ。
- **分かりにくかった所**: 画面の言葉、手順、文書など。
- **要望**: やりたいこと（できれば、なぜ必要か）。

画面の写しを貼るときは、**ブラウザのアドレス欄を写さないでください**。操作画面の URL には合言葉が入っていて、それが分かると画面から書き込めます。データベースのファイル（`crypto-analyzer.db`）も貼らないでください。

弱点（セキュリティの問題）を見つけたときは、Issue にせず [SECURITY.md](SECURITY.md) の方法で知らせてください。

## コードを見る

- 目的と決めたことは [docs/design.md](docs/design.md)、構成・trait・実行の流れは [docs/architecture.md](docs/architecture.md)、データベースの構造は [schema.sql](schema.sql) にあります。
- 指摘は、Issue でも、PR の該当行へのコメントでも構いません。

### 手元でビルドして試験を流す

[Rust](https://www.rust-lang.org/tools/install)（1.85 以上）を入れて、リポジトリの最上位で次を実行します。

```bash
cargo build
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

閲覧ツールの試験（`tests/viewer.rs`）は `python3` を使います（Datasette は要りません）。

### 変更を送る（PR）

- ブランチは `main` ← `develop` ← 作業ブランチ です。PR は `develop` に向けてください。
- 大きな変更は、先に Issue で相談してください。
- PR では CI（書式・静的検査・Linux と Windows の試験）が通る必要があります。
- 守ってほしいこと:
  - 金額・数量・価格は `rust_decimal` で扱い、`f64` を使わない。
  - 時刻は UTC の UNIX ミリ秒で保存し、日次の集計は JST に換算する。
  - バックテストでは、判断した時点より後のデータを参照しない。手数料・スプレッド・滑りを必ず損益に含める。
  - API キー・シークレット・ウォレットアドレスを、コミット・ログ・エラーメッセージに含めない。API キーを必要とするコードは書かない。
  - 特定の銘柄や戦略を推奨する記述を、コードや文書に書かない。
  - 利用者に見せるファイルの場所は、`Path::display` ではなく `files::ShowPath` の `.shown()` で表示する（Windows で長いパスの形を見せないため。clippy で止まる）。
  - スキーマを変えるときは、`schema.sql` と同じ変更の移行 SQL を `migrations/` に足す（[migrations/README.md](migrations/README.md)）。

送っていただいた変更は、本リポジトリのライセンス（`MIT OR Apache-2.0`）で提供されるものとして扱います。
