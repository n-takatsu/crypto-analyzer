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
- **記録の閲覧**: Datasette で、ブラウザから表・SQL・グラフで見る（`127.0.0.1` だけ・読み取り専用）

## はじめかた

最初のバックテストを動かして結果を見るまでの手順です。コマンドはリポジトリの最上位で実行します。

### 1. ビルドする

```bash
cargo build --release
```

### 2. データベースを作る

既定の場所は `data/crypto-analyzer.db` です（`--db` で変えられます）。

```bash
target/release/crypto-analyzer db init
```

### 3. 取引所の条件を登録する

- ローソク足を取得するより先に、取引所と売買ペアを登録します。
- `catalog sync` で、取引所の公開 API から売買ペア・最小注文数量・現在の手数料を取得して登録します。API キーは要りません。
- 公開 API で分かるのは現在の手数料だけです。過去の期間を検証するには、`--since` で「この日から手数料は変わっていない」とみなす日を指定します。指定した日から今までは「確かめていない期間」として記録され、バックテストの前に知らせます。改定の履歴を正確に入れるときは、条件ファイルで足します（[使い方](docs/usage.md#手数料の履歴を補う)）。
- `--watchlist` と `--asset` で、検証する銘柄のリストを作ります。どの銘柄を入れるかは利用者が決めます。

```bash
target/release/crypto-analyzer catalog sync --exchange bitbank --pair btc_jpy --pair eth_jpy \
  --since 2023-01-01 --watchlist main --asset BTC --asset ETH
```

### 4. ローソク足を取得する

- 検証したい期間を決めて取得します。公開 API を使うので、API キーは要りません。
- 銘柄リスト `main` の ETH も判断の対象にするなら、`eth_jpy` も取得します。足のない銘柄は判断から外れます。設定例の比較基準 `hold:ETH`・`equal_weight:main` も ETH の足を使います。

```bash
target/release/crypto-analyzer fetch --pair btc_jpy --interval 1day --from 2023-01-01 --to 2025-01-01
target/release/crypto-analyzer fetch --pair eth_jpy --interval 1day --from 2023-01-01 --to 2025-01-01
```

CSV から取り込むこともできます。

```bash
target/release/crypto-analyzer import-csv --exchange bitbank --pair btc_jpy --interval 1day btc_jpy.csv
```

### 5. バックテストを実行する

- 設定例をコピーし（`*.local.toml` は `.gitignore` 済み）、`[run]` の `from`・`to` を、ローソク足を取得した期間の中にします。
- 実行の前に、手数料の行がない期間と、確かめていない期間があれば警告します。行がない期間の手数料を使うと、「…時点で有効な手数料（fee_schedules）」が見つからないというエラーで止まります。その場合は [手数料の履歴を補う](docs/usage.md#手数料の履歴を補う) の手順で行を足します。

```bash
cp examples/run.hold_btc.example.toml run.local.toml
target/release/crypto-analyzer backtest --config run.local.toml
```

### 6. 結果を見る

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
