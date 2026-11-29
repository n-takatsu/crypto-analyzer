# アーキテクチャ設計書

対象 Issue: #2
関連: `docs/design.md`（目的・決定事項）、`schema.sql`（データベース構造）

この文書は実装の前提となる構成・境界・データの流れを定める。
決定事項の背景は `docs/design.md` を参照し、ここでは「どう作るか」に絞る。

---

## 1. 設計方針

| 方針 | 内容 |
|---|---|
| 戦略と執行の分離 | 戦略は「何を持ちたいか」だけを返す。注文の組み立て・約定・手数料計算は執行側が行う |
| モードの差し替え | バックテスト／デモ／本番は、同じ実行ループに渡す **時刻源・市場データ・執行** の実装を替えるだけで切り替える |
| 未来データの遮断 | 戦略に渡すデータは、判断時点で確定済みのものだけに型と API で制限する |
| 正確な金額計算 | 価格・数量・金額は `rust_decimal::Decimal`。`f64` は表示と統計集計のみ |
| すべてを記録 | 何もしなかった判断も含め、判断・注文・約定・損益・残高を SQLite に残す |
| 攻撃面を持たない | HTTP の待ち受けなし。外向き通信は取引所 API（と将来の通知）のみ |
| 同期処理 | 日足〜時間足の判断で高頻度処理は不要なため、非同期ランタイムを使わない（§9） |

---

## 2. 全体構成

```mermaid
flowchart LR
    subgraph 入力
        BB[bitbank 公開 API]
        CSV[CSV ファイル]
    end
    subgraph crypto-analyzer
        MD[market_data<br/>取得・取り込み]
        DB[(SQLite<br/>WAL)]
        ENG[engine<br/>実行ループ]
        STR[strategy]
        EXE[execution]
        PF[portfolio<br/>損益・移送]
        REC[recorder]
        RPT[report<br/>要約・CSV・税務集計]
    end
    subgraph 閲覧（必要時のみ起動）
        UI[Datasette / Jupyter 等<br/>localhost・読み取り専用]
    end

    BB --> MD
    CSV --> MD
    MD --> DB
    DB --> ENG
    ENG --> STR
    ENG --> EXE
    ENG --> PF
    ENG --> REC
    REC --> DB
    DB --> RPT
    DB -.読み取り専用.-> UI
```

---

## 3. クレート構成とモジュール

当面は **1 パッケージ（ライブラリ＋バイナリ）** とする。ロジックはすべて `lib` に置き、`main.rs` は CLI の受け付けだけを行う。
モジュールが育ち、ビルド時間や依存の切り分けが問題になった時点でワークスペースへの分割を検討する。

```
src/
├── main.rs              CLI（clap）。引数解析と各コマンドの呼び出しのみ
├── lib.rs
├── config.rs            設定ファイル（TOML）の読み込み
├── domain/              他のどのモジュールにも依存しない基本型
│   ├── mod.rs
│   ├── time.rs          Timestamp（UTC ms）、Interval、JST 換算
│   ├── asset.rs         Asset（BTC 等）、Pair（btc_jpy 等）、Side
│   ├── candle.rs        Candle
│   └── order.rs         OrderRequest、Fill、Liquidity
├── market_data/
│   ├── mod.rs           CandleSource trait
│   ├── bitbank.rs       bitbank 公開 API クライアント（ローソク足、将来は板）
│   └── csv.rs           CSV 取り込み
├── storage/
│   ├── mod.rs           Db（接続、PRAGMA、マイグレーション）
│   ├── candles.rs       ローソク足の保存・読み出し
│   └── records.rs       runs / decisions / orders / fills 等の書き込み
├── strategy/
│   ├── mod.rs           Strategy trait、MarketView、Decision
│   ├── hold_btc.rs      動作確認用（常に BTC 保有）
│   └── momentum.rs      モメンタム・ローテーション（#4）
├── execution/
│   ├── mod.rs           Executor trait、FeeModel、OrderPlanner
│   ├── backtest.rs      ローソク足ベースの約定（#3）
│   └── paper.rs         板ベースの約定（後続 Issue）
├── portfolio/
│   ├── mod.rs           Portfolio（JPY 残高・保有・移送済み BTC）
│   ├── cost_basis.rs    移動平均法の取得単価・実現損益
│   └── sweep.rs         利確分の BTC 移送ポリシー
├── engine/
│   ├── mod.rs           実行ループ（Runner）
│   ├── clock.rs         Clock trait（過去データ用／実時間用）
│   └── benchmark.rs     BTC 保有ベンチマーク
├── recorder.rs          実行中の記録（storage への橋渡し）
└── report/
    ├── mod.rs           実行要約
    ├── csv_export.rs    CSV 出力
    └── tax.rs           年別集計（移動平均法・総平均法）
```

### 依存方向

```mermaid
flowchart TD
    main --> engine & report & market_data & storage & config
    engine --> strategy & execution & portfolio & recorder
    recorder --> storage
    report --> storage
    market_data --> storage
    strategy --> domain
    execution --> domain
    portfolio --> domain
    storage --> domain
    engine --> domain
```

- `domain` はどこにも依存しない。
- `strategy` は `execution`・`portfolio`・`storage` に依存しない（戦略から DB や注文を直接触れない）。
- `engine` だけが各部品を組み合わせる。

---

## 4. 主要な trait

シグネチャは方針を示す案であり、実装時に調整してよい。

### 4.1 時刻源 `Clock`

```rust
pub trait Clock {
    /// 次の判断時刻を返す。過去データなら次の足の確定時刻、実時間なら次の定刻まで待って返す。
    /// 終了なら None。
    fn next_tick(&mut self) -> Option<Timestamp>;
}
```

| 実装 | モード | 動作 |
|---|---|---|
| `HistoricalClock` | バックテスト | 保存済みローソク足の確定時刻を順に返す。待たない |
| `RealtimeClock` | デモ・本番 | 実時間で次の足の確定時刻まで待つ |

### 4.2 市場データの参照 `MarketView`

戦略に渡す読み取り専用のデータ。**判断時刻 `now` より後に確定する足は含めない**。

```rust
pub struct MarketView<'a> {
    now: Timestamp,
    // pair ごとの、now 以前に確定した足のスライス
    candles: &'a HashMap<Pair, Vec<Candle>>,
}

impl MarketView<'_> {
    pub fn now(&self) -> Timestamp;
    /// 確定済みの足を新しい順に最大 n 本
    pub fn recent(&self, pair: &Pair, n: usize) -> &[Candle];
    pub fn last_close(&self, pair: &Pair) -> Option<Decimal>;
}
```

スライスの切り出しは engine が行い、戦略は `now` 以降の足に触れる手段を持たない。

### 4.3 戦略 `Strategy`

戦略は **目標の保有状態** と、その根拠（指標値・理由）だけを返す。数量や注文は決めない。

```rust
pub enum Target {
    Cash,          // JPY で待機
    Hold(Asset),   // その銘柄を全額で保有
}

pub struct Decision {
    pub target: Target,
    pub scores: serde_json::Value, // 各銘柄の指標値。decisions.scores_json に保存
    pub reason: String,
}

pub trait Strategy {
    fn name(&self) -> &str;
    fn params(&self) -> serde_json::Value;          // runs.params_json に保存
    fn decide(&mut self, market: &MarketView, holding: Option<&Asset>, fees: &FeeModel) -> Decision;
}
```

- `fees` を渡すのは、「乗り換えコストを上回る差があるか」を戦略が判断できるようにするため。
- 将来、複数銘柄への分散保有が必要になったら `Target` を配分比率に拡張する（当面は全額 1 銘柄か JPY）。

### 4.4 執行 `Executor`

```rust
pub struct ExecContext<'a> {
    pub now: Timestamp,
    pub market: &'a dyn Quotes, // 約定価格の根拠（次の足の始値、または板）
}

pub trait Executor {
    fn submit(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<Vec<Fill>, ExecError>;
}
```

| 実装 | モード | 約定価格の決め方 |
|---|---|---|
| `BacktestExecutor` | バックテスト | 次の足の始値に、半スプレッド＋滑りを不利な方向に加える（§6.2） |
| `PaperExecutor` | デモ | 公開 API の板を取得し、反対側の気配から数量分を順に消化する。約定時の板を `book_snapshots` に保存 |
| `LiveExecutor` | 本番（将来） | 取引所に発注する。必ず `OrderGuard` で包む（§10） |

### 4.5 注文の組み立て `OrderPlanner`

`Decision` と現在の保有から、注文の列を作る。戦略とは独立した共通処理。

- 保有 A → 目標 B：① A を全量売り（成行） → ② 得た JPY で B を買う（成行）
- 保有 A → 目標 Cash：A を全量売り
- Cash → 目標 B：JPY で B を買う
- 数量は銘柄ごとの刻み（`instruments.qty_step`）に切り捨て、最小注文数量未満なら注文せず理由を記録する。
- 買いの数量は「手数料込みで JPY 残高を超えない」ように計算する。
- ② の金額は ① の約定結果が確定してから計算する（順次実行）。

### 4.6 データ取得 `CandleSource`

```rust
pub trait CandleSource {
    fn fetch(&self, pair: &Pair, interval: Interval, range: TimeRange) -> Result<Vec<Candle>, FetchError>;
}
```

`BitbankPublic`（HTTP）と `CsvSource`（ファイル）が実装する。取得結果は `storage::candles` が主キーで重複を避けて保存する。

---

## 5. 実行ループ

バックテストとデモで同じ `Runner` を使う。

```mermaid
sequenceDiagram
    participant C as Clock
    participant R as Runner
    participant S as Strategy
    participant P as OrderPlanner
    participant E as Executor
    participant PF as Portfolio
    participant B as Benchmark
    participant D as Recorder

    R->>D: runs に実行情報を登録
    loop 各 tick
        C->>R: next_tick() = t
        R->>R: t 以前に確定した足で MarketView を作る
        R->>S: decide(view, 保有, fees)
        S-->>R: Decision
        R->>D: decisions に記録（hold も記録）
        R->>P: Decision → 注文列
        loop 各注文
            R->>E: submit(order)
            E-->>R: Fill
            R->>PF: 約定を反映（移動平均法で損益計算）
            R->>D: orders / fills / cost_basis_events に記録
        end
        R->>PF: 移送ポリシーを評価
        R->>D: transfers に記録（該当時）
        R->>B: ベンチマーク評価額を更新
        R->>D: equity_snapshots に記録
    end
    R->>D: runs を finished に更新
```

- 1 tick 分の書き込みは 1 トランザクションにまとめる。途中で失敗したら run を `failed` にして終了する。
- デモは長時間動くため、tick ごとにコミットし、再起動時は同じ run を再開するか新しい run にするかを設定で選べるようにする（デモ執行の Issue で詳細化）。

---

## 6. 時刻・価格・手数料のモデル

### 6.1 時刻と未来データの遮断

- ローソク足は開始時刻 `open_time` で保存し、確定時刻は `open_time + interval`。
- 時刻 `t` の判断では、確定時刻が `t` 以下の足だけを使う。
- **判断は足の確定時、約定は次の足**とする。バックテストでは次の足の始値を基準にする。
  確定した足の終値でそのまま約定させると、判断に使った価格で必ず約定できることになり、成績が実際より良く出るため。
- 日次集計は JST の暦日で区切る。bitbank の日足の区切りが UTC か JST かは実装時に確認する（§12）。

### 6.2 バックテストの約定価格

ローソク足には板の情報がないため、次のモデルで近似する。パラメータは `runs.fee_model_json` に記録する。

```
買い: 約定価格 = 次の足の始値 × (1 + 半スプレッド率 + 滑り率)
売り: 約定価格 = 次の足の始値 × (1 − 半スプレッド率 − 滑り率)
```

- 半スプレッド率・滑り率は銘柄ごとに設定する。初期値はデモ運用で記録した板から推定して見直す。
- `fills.ref_price` には始値を、`fills.slippage_jpy` には始値との差額 × 数量を記録する。

### 6.3 手数料

```rust
pub struct FeeModel {
    pub maker_rate: Decimal,          // 負ならリベート
    pub taker_rate: Decimal,
    pub withdrawal_fee_btc: Decimal,  // BTC 送金手数料
}
```

- 成行注文は taker として扱う。
- 手数料は JPY 建てで約定代金に対して計算する想定（bitbank の実際の徴収通貨は要確認、§12）。
- 料率は設定ファイルで与え、公式情報で確認した値を使う。コードに既定値を埋め込まない。

---

## 7. ポートフォリオと損益

### 7.1 保有状態

```rust
pub struct Portfolio {
    jpy: Decimal,
    positions: BTreeMap<Asset, Position>, // 取引所内（hot）
    cold_btc: Decimal,                    // 移送済み BTC の累計
}

pub struct Position {
    qty: Decimal,
    avg_cost: Decimal, // 移動平均法の 1 単位あたり取得単価（JPY）
}
```

### 7.2 移動平均法

- 買い: `新しい平均単価 = (保有数量 × 平均単価 + 約定代金 + 手数料) ÷ (保有数量 + 買い数量)`
- 売り: `実現損益 = (約定代金 − 手数料) − 平均単価 × 売り数量`。平均単価は変わらない。
- 約定ごとに `cost_basis_events` へ記録する。
- 総平均法は年単位の集計が必要なため、`report::tax` で `fills` から暦年（JST）ごとに算出する。

### 7.3 利確分の BTC 移送（`sweep`）

設定値:

| 項目 | 意味 |
|---|---|
| `base_capital_jpy` | 元手。取引所内にはこの額を残す |
| `threshold_jpy` | 取引所内の評価額が元手をこの額以上上回ったら移送を検討する |
| `min_transfer_btc` | 送金手数料に対して小さすぎる移送を避ける最小量 |

動作（初版）:

1. 取引所内の評価額 − 元手 ≥ `threshold_jpy` のとき、超過分を移送対象とする。
2. 保有が BTC なら、超過分に相当する BTC を移送する。保有が JPY なら、超過分で BTC を買ってから移送する。
3. 保有が BTC 以外の銘柄の場合は、移送を見送り次の機会に回す（移送のためだけの売却で損益を確定させない）。
4. 移送量が `min_transfer_btc` 未満なら見送る。
5. 送金手数料（BTC）を差し引き、`transfers` に `simulated`（本番当面は `notified`）で記録する。
6. 移送分は `cold_btc` に加算し、以後は `total_jpy` にのみ含める。

送金手数料として支払った BTC の税務上の扱いは要確認（§12）。初版では数量の減少として記録し、平均単価は変えない。

### 7.4 ベンチマーク

- 開始時刻の最初の約定機会に、元手の全額で BTC を買って持ち続けた場合の評価額。
- 買いには本体と同じ約定価格モデルと手数料を適用する（条件をそろえるため）。
- 毎 tick `equity_snapshots.benchmark_jpy` に記録する。

---

## 8. 記録とテーブルの対応

| テーブル | 書き込むモジュール | タイミング |
|---|---|---|
| `instruments` | `storage`（設定から登録） | 初期化時・設定変更時 |
| `candles` | `market_data` → `storage::candles` | 取得・取り込み時 |
| `runs` | `recorder` | 実行開始時と終了時 |
| `decisions` | `recorder` | 毎 tick（`hold` を含む） |
| `orders` / `fills` | `recorder` | 注文・約定ごと |
| `book_snapshots` | `recorder`（`PaperExecutor` から） | デモの約定ごと |
| `cost_basis_events` | `recorder`（`portfolio` の結果） | 約定・送金手数料ごと |
| `transfers` | `recorder`（`sweep` の結果） | 移送時 |
| `equity_snapshots` | `recorder` | 毎 tick |

- `runs.code_version` にはビルド時の git コミットハッシュを入れる（`build.rs` で埋め込む）。
- パラメータ総当たりでは、親の run を作り、各組み合わせを `parent_run_id` で紐づける。

---

## 9. 採用候補クレート

| 用途 | クレート | 理由 |
|---|---|---|
| 10 進数 | `rust_decimal` | 金額の誤差防止 |
| SQLite | `rusqlite`（`bundled`） | 同期 API で単純。SQLite を同梱しビルド環境に依存しない |
| HTTP | `reqwest`（`blocking`、`rustls-tls`） | 同期で使える。OpenSSL に依存しない |
| シリアライズ | `serde`、`serde_json`、`toml` | API 応答・設定・JSON 列 |
| CLI | `clap`（`derive`） | サブコマンドの定義 |
| 日時 | `chrono` | JST 換算と日付の表示 |
| エラー | `thiserror`（lib）、`anyhow`（main） | ライブラリは型付きエラー、CLI は簡潔に |
| ログ | `tracing`、`tracing-subscriber` | 秘密情報を出さないよう、出力項目を明示的に選ぶ |

**同期処理にする理由**: 判断は日足〜時間足で、1 回の tick で行う通信は数回。並行処理の利点が小さく、非同期ランタイムは依存とデバッグの負担を増やす。
将来 WebSocket で板を常時購読する必要が出た場合に再検討する。

依存クレートは最小限にとどめ、追加時は PR で理由を書く（サプライチェーン対策）。

---

## 10. 本番移行時の安全装置（将来）

デモ段階では実装しないが、構造上の置き場所を決めておく。

- `OrderGuard`: `LiveExecutor` を包むデコレータ。1 回あたり・1 日あたりの発注額上限を **コード内の定数** で持ち、超える注文は拒否して通知する。設定ファイルでは緩められない。
- API キーは環境変数または OS の資格情報ストアから読み、`config` 構造体には保持しない。`Debug` 出力にも出ない型で包む。
- 出金権限を持つキーを前提とするコードは書かない（移送は通知 → 手動）。

---

## 11. 設定・CLI・テスト

### 11.1 設定ファイル

- `config.example.toml` をリポジトリに置き、実際の設定は `config.local.toml`（`.gitignore` 済み）に書く。
- デモ段階の設定に秘密情報は含まれない。

```toml
db_path = "data/crypto-analyzer.db"

[[instruments]]
pair = "btc_jpy"
half_spread_rate = "0.0005"
slippage_rate = "0.0005"

[fees]
maker_rate = "..."   # 公式情報で確認した値を入れる
taker_rate = "..."
withdrawal_fee_btc = "..."

[sweep]
base_capital_jpy = "50000"
threshold_jpy = "10000"
min_transfer_btc = "..."
```

### 11.2 CLI（案）

| コマンド | 内容 | Issue |
|---|---|---|
| `db init` | スキーマ適用 | #3 |
| `fetch --pair --interval --from --to` | 公開 API からローソク足を取得・保存 | #3 |
| `import-csv --pair --interval <file>` | CSV からローソク足を取り込み | #3 |
| `backtest --strategy --params` | 1 回のバックテスト | #3 / #4 |
| `sweep --grid <file> --train <期間> --test <期間>` | パラメータ総当たり（探索用・確認用を分けて実行） | #4 |
| `report --run <id>` | 実行要約の表示 | #3 |
| `export --run <id> --table <名前>` | CSV 出力 | #3 |
| `paper` | デモ運用 | 後続 |

### 11.3 テスト

- **ネットワークを使わない**。bitbank の応答は記録済み JSON（`tests/fixtures/`）でパーサを検証する。実通信の確認は手動で行う。
- 単体テスト: 移動平均法、手数料、数量の丸め、約定価格モデル、移送ポリシー。
- 戦略テスト: 合成したローソク足で、乗り換え・待機の判定を確認する。
- 結合テスト: 「常に BTC 保有」戦略の評価額が、ベンチマークと一致することを確認する（実行ループ・約定・記録の整合性チェック）。
- 未来データ遮断のテスト: 判断時刻より後の足が `MarketView` から見えないことを確認する。
- テスト用 DB はメモリ上（`:memory:`）で作る。

---

## 12. 未決事項（実装時に確認）

| 項目 | 影響 | 確認先 |
|---|---|---|
| bitbank API の現行仕様（エンドポイント、レート制限、取得可能期間） | `market_data::bitbank` | 公式ドキュメント |
| 日足の区切りが UTC か JST か | 判断時刻・日次集計 | 公式ドキュメント／実データ |
| 手数料率と徴収通貨、BTC 送金手数料 | `FeeModel` | 公式の手数料ページ |
| 板取引の対象銘柄、最小注文数量、数量・価格の刻み | `instruments`、`OrderPlanner` | 公式ドキュメント |
| BTC で支払う送金手数料の税務上の扱い | `cost_basis_events` の記録方法 | 国税庁の資料・税理士 |
| 欠損した足（取引停止など）の扱い | 騰落率の計算 | 実データを見て決める |
| バックテストの半スプレッド・滑りの初期値 | 成績の信頼性 | デモ運用で記録した板から推定 |
