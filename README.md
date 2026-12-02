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

### 3. 条件ファイルを取り込む

- ローソク足を取得するより先に、取引所と銘柄を登録します。
- ひな形をコピーし、「要確認」の箇所を公式情報で埋めてから取り込みます。
- 手数料は、まず現在の料率の 1 行だけで構いません。過去の改定は、検証する期間が決まってから、その期間の分だけ足します（手順 5 を参照）。

```bash
cp examples/catalog.bitbank.template.toml catalog/bitbank.toml
target/release/crypto-analyzer catalog import catalog/bitbank.toml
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
- その期間に有効な手数料が条件ファイルになければ、「…時点で有効な手数料（fee_schedules）」が見つからないというエラーで止まります。止まった時点の料率と改定日を公式のお知らせで確かめ、`catalog/bitbank.toml` に行を足して取り込み直します。行は新しい順に書き足してよく、`effective_to` は通常要りません。取り込み直しても重複しません。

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
