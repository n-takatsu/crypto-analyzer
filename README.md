# crypto-analyzer

暗号資産の売買戦略を、実資金を使わずにバックテストとデモ運用で検証するツールです（Rust 製、bitbank・GMOコイン対応）。

「儲けるボット」ではなく「戦略を検証する道具」として作っています。
手数料・スプレッド・滑りを含めた損益を、常に「BTC を持ち続けた場合」と並べて記録します。

> **注意**: 本ツールは投資助言を目的としたものではありません。利用は自己責任でお願いします。

## できること

- **バックテスト**: 過去のローソク足で戦略を動かし、手数料・スプレッド・滑りを含めた損益を比較基準と並べる
- **分析と比較**: パラメータの総当たり、評価分析（ウォークフォワード）、実行どうしの比較、リスク指標
- **デモ運用**: 実時間で判断し、公開 API の板で約定を模擬する（API キー不要）
- **常駐運用**: Docker・systemd での常駐、データベースのバックアップと復元
- **操作画面**: `ui` でブラウザの画面を開く（`127.0.0.1` だけ・合言葉つきの URL。初回セットアップ・条件の登録・ローソク足の取得・バックテストの実行と比較・デモの状態の表示。[操作画面を開く](docs/usage.md#操作画面を開く)）
- **記録の閲覧**: Datasette で、ブラウザから表・SQL・グラフで見る（`127.0.0.1` だけ・読み取り専用）

## はじめかた

最初のバックテストを動かして結果を見るまでの手順です。コマンドはリポジトリの最上位で実行します。

### 1. ビルドする

```bash
cargo build --release
```

### 2. 初回セットアップを行う

`setup` が、質問に答えて選んだ取引所・銘柄・比較基準・開始日で、次のことを続けて行います。API キーは要りません。

- データベースを作る（既定の場所は `data/crypto-analyzer.db`。`--db` で変えられます）。
- 取引所の公開 API から、売買ペア・最小注文数量・現在の手数料を取得して登録し、選んだ銘柄で銘柄リストを作る。
- 開始日から昨日までの日足を取得する。
- 実行設定ファイル `run.local.toml` を作る（戦略は「保有し続ける」で、比較の起点です。`*.local.toml` は `.gitignore` 済み）。

```bash
target/release/crypto-analyzer setup
```

- `[ ]` の中は既定値で、何も入れずに Enter で使います。BTC は常に含まれます（比較基準 `hold:BTC` に使うため）。どの銘柄を入れるかは利用者が決めます。
- 公開 API で分かるのは現在の手数料だけです。開始日から今まで手数料は変わっていないとみなして登録し、「確かめていない期間」として記録します（バックテストの前に知らせます）。改定の履歴を正確に入れるときは、条件ファイルで足します（[手数料の履歴を補う](docs/usage.md#手数料の履歴を補う)）。
- 質問せずに行うときは、`--exchange`・`--asset`・`--since` などを指定して `--yes` を付けます（`setup --help`）。
- 途中で止まっても、やり直せば続きから同じ結果になります（登録や足は重複しません）。同じ名前の銘柄リストに違う銘柄が入っているときは、別の名前を指定します。
- 開始日から今までに手数料を当てられない期間があると（すでに登録した行が開始日より後から始まる場合など）、その期間を示して、実行設定ファイルを作らずに止まります。
- 1 つずつコマンドで行う手順は、[初回の手順を個別のコマンドで行う](docs/usage.md#初回の手順を個別のコマンドで行う)にあります。

### 3. バックテストを実行する

```bash
target/release/crypto-analyzer backtest --config run.local.toml
```

- 実行の前に、手数料の行がない期間と、確かめていない期間があれば警告します。行がない期間の手数料を使うと、「…時点で有効な手数料（fee_schedules）」が見つからないというエラーで止まります。その場合は [手数料の履歴を補う](docs/usage.md#手数料の履歴を補う) の手順で行を足します。
- ほかの戦略を試すときは、`examples/run.*.example.toml` を参照して `run.local.toml` の `[strategy]` を書き換えます。

### 4. 結果を見る

要約を表示し、記録を CSV で書き出します。ブラウザで見るときは [記録を見る](docs/viewer.md) を参照してください。

```bash
target/release/crypto-analyzer report --run 1 --total-average
target/release/crypto-analyzer export --run 1 --table equity_snapshots --out equity.csv
```

## 次に読む

| やりたいこと | 文書 |
|---|---|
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
