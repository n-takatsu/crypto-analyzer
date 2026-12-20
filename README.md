# crypto-analyzer

暗号資産の売買戦略を、実資金を使わずにバックテストとデモ運用で検証するツールです（Rust 製、bitbank・GMOコイン対応）。
手数料・スプレッド・滑りを含めた損益を、常に「BTC を持ち続けた場合」と並べて記録します。

> **注意**: 本ツールは投資助言を目的としたものではありません。利用は自己責任でお願いします。

<img width="1522" height="943" alt="操作画面のホーム：bitbank BTC/JPY の直近 1 年の日足チャートと、期間の始値・終値・高値・安値の表" src="https://github.com/user-attachments/assets/182e0956-5846-4f69-a213-f869a1f422b7" />

操作画面のホーム。直近 1 年の日足と、期間の始値・終値・高値・安値を出します（画面は 2026-12-12 時点の例です）。

<img width="1785" height="841" alt="実行のページの評価額と比較基準の推移：3 つの戦略の実行と、BTC などを持ち続けた場合・現金のままの場合を並べた折れ線グラフ" src="https://github.com/user-attachments/assets/6de9cf5d-f8b9-41bc-9e5d-3c5c09e2176d" />

実行のページの「評価額と比較基準の推移」。同じ元手で、戦略の実行（実線）を、その銘柄や BTC を持ち続けた場合・現金のままの場合（破線）と並べます（画面は 2025-12-05〜2026-12-04 の例で、特定の戦略を勧めるものではありません）。

## クイックスタート

ブラウザの操作画面で、最初の比較を見るまでの手順です（Windows）。API キーは要りません。

**1. インストールする**

[リリース](https://github.com/n-takatsu/crypto-analyzer/releases)の最新版から `crypto-analyzer-setup-v<版>.exe` を取得して実行します。管理者権限は要りません。

- 「Windows によって PC が保護されました」と出ることがあります。そのときは「詳細情報」→「実行」で進めます（署名をしていないため）。

**2. スタートメニューの「crypto-analyzer」で起動する**

ブラウザで操作画面が開きます。止めるときは、画面の左の列の下にある「終了」を押します。

- ホームには直近 1 年の日足が出ます。足りない分は、ホームを開いたときに取引所の公開 API から取ります（取りに行くのは 1 日 1 回まで）。
- データベースと実行設定ファイルは「ドキュメント\crypto-analyzer」に作ります。アンインストールしても消えません。
- ブラウザのアドレス欄の URL には合言葉が入っています。人に渡さないでください。

**3. 「初回セットアップ」で「セットアップする」を押す**

銘柄（例: `BTC,ETH`）と開始日を入れて押します。取引所の条件の登録・日足の取得をして、3 つの戦略を続けて実行します。

**4. 結果を見る**

結果のページの「実行 ◯ のページ」（◯ は実行の番号）を開くと、比較の表と、BTC を持ち続けた場合などと並べた推移のグラフが出ます。

**5. 条件を変えて試す**

左の列の「試算」で、期間・銘柄・戦略・パラメータを変えて「グラフを更新」を押します。試算は記録しないので、何度でも試せます。

次は [操作画面のガイド](docs/ui-guide.md) へ。ローソク足を足す・パラメータを探す・手数料を確かめる・困ったときの対処を、順に説明しています。Linux で使うとき、インストールせずに使うとき、自分でビルドするときも、ガイドの最初の節にあります。

## できること

- **バックテスト**: 過去のローソク足で戦略を動かし、比較基準と並べる
- **分析と比較**: 試算、パラメータの総当たり・評価分析（ウォークフォワード）、リスク指標
- **デモ運用**: 実時間で判断し、公開 API の板で約定を模擬する
- **操作画面**: ブラウザで、セットアップ・試算・実行・比較を行う（`127.0.0.1` だけ）。ホームに直近 1 年の日足を出す
- **常駐運用と閲覧**: Docker・systemd での常駐、バックアップと復元、Datasette での閲覧

## はじめかた（コマンドで行う）

操作画面を使わずに、コマンドで最初のバックテストを動かす手順です。リリースの実行ファイルを使うときは、`target/release/crypto-analyzer` を展開したフォルダーの `./crypto-analyzer`（Windows は `.\crypto-analyzer.exe`）に読み替えます。

```bash
cargo build --release
target/release/crypto-analyzer setup                           # 質問に答えて、条件の登録・日足の取得・run.local.toml の作成
target/release/crypto-analyzer backtest --config run.local.toml
target/release/crypto-analyzer report --run 1 --total-average
```

- `setup` は、Enter だけで `[ ]` の中の既定値を使います。質問せずに行うときは `--exchange`・`--asset`・`--since` などと `--yes` を付けます（`setup --help`）。
- 過去の手数料は公開 API で分からないので、今の率を仮に当て、「確かめていない期間」として記録します（結果に警告が出ます）。確かめた率の入れ方は [手数料の履歴を補う](docs/usage.md#手数料の履歴を補う) にあります。
- ほかの戦略は `examples/run.*.example.toml` を参照して `[strategy]` を書き換えます。記録を CSV に書き出すときは `export`、ブラウザで見るときは [記録を見る](docs/viewer.md) を使います。
- `setup` が行うことの詳細と、1 つずつコマンドで行う手順は [docs/usage.md](docs/usage.md#初回セットアップsetupの補足) にあります。

## 次に読む

| やりたいこと | 文書 |
|---|---|
| 操作画面で、初回セットアップから試算・実行結果の確認まで進める | [docs/ui-guide.md](docs/ui-guide.md) |
| 総当たり・評価分析・比較・積立など、検証を深める | [docs/usage.md](docs/usage.md) |
| デモ運用、常駐（Docker・systemd）、バックアップと復元 | [docs/operations.md](docs/operations.md) |
| 記録をブラウザで見る（Datasette）、別の PC から見る | [docs/viewer.md](docs/viewer.md) |
| 実装済みの機能の一覧 | [docs/features.md](docs/features.md) |
| 設計の考え方と決定事項 | [docs/design.md](docs/design.md) |
| モジュール構成・trait・実行ループ | [docs/architecture.md](docs/architecture.md) |

## 構成

- `src/` — 本体
- `schema.sql` — SQLite のテーブル・ビュー定義（移行は `migrations/`）
- `examples/` — 条件ファイルのひな形と、実行設定の例
- `deploy/systemd/`・`compose.yaml`・`Dockerfile` — 常駐運用の例
- `viewer/` — 閲覧ツール（Datasette）
- `docs/` — 使い方・運用・設計の文書

## 試す・意見を送る

不具合・分かりにくかった所・要望は [Issues](https://github.com/n-takatsu/crypto-analyzer/issues/new/choose) へ。送り方、手元でのビルドと試験、PR の決まりは [CONTRIBUTING.md](CONTRIBUTING.md)、弱点の知らせ方は [SECURITY.md](SECURITY.md) にあります。

## ライセンス

MIT License と Apache License 2.0 のどちらかを選んで使えます（`MIT OR Apache-2.0`。文面は [LICENSE-MIT](LICENSE-MIT)・[LICENSE-APACHE](LICENSE-APACHE)）。

- 無保証です。本ツールを使って生じた損失などについて、作者は責任を負いません。
- 本ツールは投資助言を目的としたものではありません（冒頭の注意を参照）。
- 配っている実行ファイル・インストーラには、外部の部品（クレート）のライセンスの一覧 `THIRD_PARTY_LICENSES.txt` を同梱しています（#98）。
