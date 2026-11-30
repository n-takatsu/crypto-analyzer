# アーキテクチャ設計書

対象 Issue: #2
関連: `docs/design.md`（目的・決定事項）、`schema.sql`（データベース構造 v1）

この文書は実装の前提となる構成・境界・データの流れを定める。
決定事項の背景は `docs/design.md` を参照し、ここでは「どう作るか」に絞る。

---

## 1. 設計方針

| 方針 | 内容 |
|---|---|
| 戦略と執行の分離 | 戦略は「何を持ちたいか」だけを返す。注文の組み立て・約定・手数料計算は執行側が行う |
| モードの差し替え | バックテスト／デモ／本番は、同じ実行ループに渡す **時刻源・市場データ・執行** の実装を替えるだけで切り替える |
| 未来データの遮断 | 戦略に渡すデータは、判断時点で確定済みのものだけに型と API で制限する |
| 時点ごとの条件 | 手数料・送金手数料・利回りサービス（ステーキング・貸出）の条件・銘柄の上場状態は **適用期間つきの履歴データ** とし、各時点で有効だったものを使う |
| 生存者バイアスの防止 | 廃止された銘柄もデータから消さない。各時点で取引できた銘柄だけを戦略に見せる |
| 異常な値動きを成績から消さない | 相場が乱れたイベント期間も成績に含める。イベントは記録して切り分け、事前に分かるものだけを売買ルールに使う（§13） |
| 複数取引所を前提にした構造 | データと条件はすべて取引所の次元を持つ。実装は当面 bitbank のみ |
| 正確な金額計算 | 価格・数量・金額は `rust_decimal::Decimal`。`f64` は表示と統計集計のみ |
| すべてを記録 | 何もしなかった判断も含め、判断・注文・約定・損益・残高を SQLite に残す |
| 攻撃面を持たない | HTTP の待ち受けなし。外向き通信は取引所 API（と将来の通知）のみ |
| 同期処理 | 日足〜時間足の判断で高頻度処理は不要なため、非同期ランタイムを使わない（§11） |

---

## 2. 全体構成

```mermaid
flowchart LR
    subgraph 入力
        BB[bitbank 公開 API]
        EX[他取引所 公開 API<br/>（将来）]
        CSV[CSV ファイル]
        MAN[手入力<br/>手数料・廃止告知・<br/>利回りサービス条件・<br/>市場イベント]
    end
    subgraph crypto-analyzer
        MD[market_data<br/>取得・取り込み]
        CAT[catalog<br/>時点ごとの条件参照]
        DB[(SQLite<br/>WAL)]
        ENG[engine<br/>実行ループ]
        STR[strategy]
        EXE[execution]
        PF[portfolio<br/>損益・利回り・移送]
        REC[recorder]
        RPT[report<br/>要約・CSV・税務集計]
    end
    subgraph 閲覧（必要時のみ起動）
        UI[Datasette / Jupyter 等<br/>localhost・読み取り専用]
    end

    BB --> MD
    EX -.-> MD
    CSV --> MD
    MAN --> CAT
    MD --> DB
    CAT <--> DB
    DB --> ENG
    CAT --> ENG
    ENG --> STR
    ENG --> EXE
    ENG --> PF
    ENG --> REC
    REC --> DB
    DB --> RPT
    DB -.読み取り専用.-> UI
```

手数料・廃止告知・利回りサービスの条件・市場イベントは API で取れないことが多いため、TOML などのファイルに書いて `catalog import` で取り込む（§12.2）。
取り込み元のファイルをリポジトリで管理すれば、条件の変更履歴も git に残る。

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
│   ├── time.rs          Timestamp（UTC ms）、Interval、TimeRange、JST 換算
│   ├── asset.rs         ExchangeId、Asset、Instrument（exchange + pair）、Side
│   ├── candle.rs        Candle
│   └── order.rs         OrderRequest、Fill、Liquidity
├── market_data/
│   ├── mod.rs           CandleSource trait
│   ├── bitbank.rs       bitbank 公開 API クライアント（ローソク足・板）
│   ├── book.rs          板情報の型と BookSource trait（#12）
│   └── csv.rs           CSV 取り込み
├── catalog/             時点ごとの条件参照（すべて「時刻 t で有効なもの」を返す）
│   ├── mod.rs           Catalog（下記をまとめた読み取り口）
│   ├── fees.rs          手数料・送金手数料の履歴
│   ├── listing.rs       銘柄の上場状態（instrument_events）
│   ├── yields.rs        利回りサービス（ステーキング・貸出）の条件の履歴
│   ├── watchlist.rs     銘柄リスト
│   ├── events.rs        市場イベント（予定・予定外）
│   └── import.rs        手入力ファイルの取り込み
├── storage/
│   ├── mod.rs           Db（接続、PRAGMA、マイグレーション）
│   ├── candles.rs       ローソク足の保存・読み出し
│   └── records.rs       runs / decisions / orders / fills 等の書き込み
├── strategy/
│   ├── mod.rs           Strategy trait、MarketView、Decision
│   ├── hold.rs          動作確認・比較基準用（指定銘柄を保有し続ける）
│   ├── momentum.rs      モメンタム・ローテーション（#4）
│   ├── mean_reversion.rs 逆張り（平均回帰、#19）
│   └── accumulate.rs    積立（期間ごとの予算を相場を見て期間内に買い、売らない、#22）
├── execution/
│   ├── mod.rs           Executor trait、OrderPlanner
│   ├── price_model.rs   約定価格モデル（半スプレッド・滑り）
│   ├── backtest.rs      ローソク足ベースの約定（#3）
│   └── paper.rs         板ベースの約定（#12）
├── portfolio/
│   ├── mod.rs           Portfolio（JPY 残高・保有・利回りサービス中・移送済み BTC）
│   ├── cost_basis.rs    移動平均法の取得単価・実現損益
│   ├── yields.rs        利回りサービスの開始・解除・満期・報酬（#5。現状は portfolio/mod.rs と engine/mod.rs）
│   └── sweep.rs         利確分の BTC 移送ポリシー
├── engine/
│   ├── mod.rs           実行ループ（Runner）
│   ├── clock.rs         Clock trait（過去データ用／実時間用）
│   ├── benchmark.rs     比較基準（指定銘柄の保有、均等保有など）
│   ├── scenario.rs      ストレスシナリオ（廃止時の換金割引、取引所内資産の毀損）
│   ├── rules.rs         予定イベント前後の見送り・指標からの除外、異常な値動きの検出（§13、#14）
│   └── set.rs           複数パターンの並行実行（§6.2、#19）
├── recorder.rs          実行中の記録（storage への橋渡し）
└── report/
    ├── mod.rs           実行要約
    ├── csv_export.rs    CSV 出力
    ├── events.rs        イベント期間との切り分け（§13.1、#14）
    ├── risk.rs          リスク指標とリスク別の比較（§6.2、#19）
    └── tax.rs           年別集計（移動平均法・総平均法、ステーキング報酬・貸借料）
```

### 依存方向

```mermaid
flowchart TD
    main --> engine & report & market_data & storage & catalog & config
    engine --> strategy & execution & portfolio & recorder & catalog
    catalog --> storage
    recorder --> storage
    report --> storage
    market_data --> storage
    strategy --> domain
    execution --> domain
    portfolio --> domain
    storage --> domain
    catalog --> domain
    engine --> domain
```

- `domain` はどこにも依存しない。
- `strategy`・`execution`・`portfolio` は `catalog` や `storage` に依存しない。必要な条件（手数料率、取引可能な銘柄、ロックアップ）は engine が `catalog` から引いて値として渡す。
- `engine` だけが各部品を組み合わせる。

---

## 4. 複数取引所と時点ごとの条件

### 4.1 取引所の扱い

- 1 回の実行（run）は **1 つの取引所** の価格データで動く（`runs.exchange`）。取引所をまたいだ売買や裁定は扱わない。
- 取引所の比較は「同じ戦略・同じ期間で、取引所だけ変えた run」を並べて行う。
- 取引所ごとに違うのは、価格データ（`CandleSource` の実装）、手数料・送金手数料、取扱銘柄、利回りサービスの条件、約定モデルのパラメータ。いずれも取引所の次元を持つデータなので、取引所の追加はコード側では `CandleSource`（と将来の `Executor`）の実装追加で済む。
- 対応している取引所（#6）:

  | 識別子（`exchanges.exchange`） | 取得元 | 備考 |
  |---|---|---|
  | `bitbank` | `market_data::bitbank`（公開 API） | |
  | `gmocoin` | `market_data::gmo`（公開 API） | 取引所（板取引）の現物。ペア `btc_jpy` を API の銘柄 `BTC` に変換して取得する。1 時間足以下は 2021-04-15 以降のみ |

  取引所の識別子から取得元を選ぶのは `market_data::public_source`。ひな形は `examples/catalog.<取引所>.template.toml`。
- 約定モデル（半スプレッド・滑り）は実行設定の `[exec_model]` に持つので、取引所ごとに別の実行設定ファイルを用意して値を変える（例: `examples/run.momentum.gmocoin.example.toml`）。
- 比較の出力（#6）: `compare --peers-of <id>` は、基準の実行と戦略・パラメータ・期間・足の間隔・元手・移送と利回りサービスの設定・市場イベントのルールと写しの版が同じで、取引所または手数料の当て方だけが異なる実行を並べる。
  表には取引所、手数料の当て方（履歴／別取引所の体系／固定料率）、最終評価額、BTC 保有との差（同じ取引所の価格・手数料で保有し続けた場合との差）、手数料・滑りの合計などを示し、`--out` で CSV にも出す。
  ローソク足の間隔は `runs.interval` に記録し（#14）、間隔が同じ実行だけを並べる。
- 足の区切りは取引所で異なる（実際の応答で確認）。日足は bitbank が 9 時（JST、UTC 0 時）始まり、GMOコインが朝 6 時（JST）始まり。
  判断時刻（足の確定時刻）も同じだけずれるため、取引所の比較は「同じ時刻の判断」ではなく「同じ規則・同じ期間の判断」の比較になる。

### 4.2 手数料の当て方

`runs.fee_mode` と `runs.fee_exchange` で次の比較を表す。

| 比較したいこと | 設定 |
|---|---|
| 実際の手数料履歴どおりの成績（改定の影響を含む） | `fee_mode = 'historical'`、`fee_exchange = NULL` |
| 同じ値動きに別の取引所の手数料体系を当てた場合 | `fee_mode = 'historical'`、`fee_exchange = 'other'` |
| 手数料を一定と仮定した場合（感度分析） | `fee_mode = 'fixed'`、`fee_override_json` に料率 |

- 約定ごとに、使った `fee_schedule_id` を `fills` に残す。後から「どの料率で計算されたか」をたどれる。
- 料率は公式情報で確認した値を `fee_schedules` に登録する。コードに既定値を埋め込まない。

### 4.3 Catalog（時点ごとの条件参照）

```rust
pub trait Catalog {
    fn fee_at(&self, ex: &ExchangeId, inst: &Instrument, t: Timestamp) -> Result<FeeRate, CatalogError>;
    fn withdrawal_fee_at(&self, ex: &ExchangeId, asset: &Asset, t: Timestamp) -> Result<Decimal, CatalogError>;
    fn listing_at(&self, inst: &Instrument, t: Timestamp) -> ListingStatus;
    /// 種類・名前で絞り込み、該当が複数なら名前の指定を求めるエラーにする（#5）
    fn yield_program_at(&self, ex: &ExchangeId, asset: &Asset, kind: YieldKind, name: Option<&str>, t: Timestamp) -> Result<Option<YieldProgram>, CatalogError>;
    fn watchlist_at(&self, watchlist: WatchlistId, t: Timestamp) -> Vec<Asset>;
    /// t 時点で日程が公表済み（known_at <= t）の予定イベントのうち、range と重なるもの
    fn scheduled_events_known_at(&self, t: Timestamp, range: TimeRange) -> Vec<MarketEvent>;
}

pub enum ListingStatus {
    NotListed,
    Active,
    DelistAnnounced { delist_at: Timestamp },
    Halted,
    Delisted,
}
```

- 実行開始時に必要な期間分をメモリに読み込み、tick ごとに DB を引かない。
- 有効な手数料が見つからない時刻があればエラーにする（黙って 0 として扱わない）。
- 予定外のイベント（`unscheduled`）を返す口は `Catalog` に設けない。売買判断の経路から構造的に参照できないようにする（§13）。

---

## 5. 主要な trait

シグネチャは方針を示す案であり、実装時に調整してよい。

### 5.1 時刻源 `Clock`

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
| `RealtimeClock` | デモ・本番 | 実時間で次の足の確定時刻まで待つ（#12） |

`RealtimeClock` の動作（#12）:

- 最初の判断時刻は、起動時に取得した最新の確定済みの足の次の確定時刻とする。
- 確定時刻の `settle`（既定 30 秒）後に、その確定時刻を返す。取引所側で足が出揃うのを待つため。
- PC のスリープなどで確定時刻を複数過ぎていた場合は、最新の確定時刻だけを返す（過去の判断を後からまとめて行わない）。
- 中断の合図（Ctrl+C）に早く気付けるよう、最長 1 秒ずつ待つ。

### 5.2 市場データの参照 `MarketView`

戦略に渡す読み取り専用のデータ。**判断時刻 `now` より後に確定する足は含めず、`now` 時点で購入対象にできる銘柄だけを列挙する**。

```rust
pub struct MarketView<'a> {
    now: Timestamp,
    universe: &'a [Asset],                       // 購入対象にできる銘柄（§7.1）
    candles: &'a HashMap<Asset, Vec<Candle>>,     // now 以前に確定した足
}

impl MarketView<'_> {
    pub fn now(&self) -> Timestamp;
    pub fn universe(&self) -> &[Asset];
    /// 確定済みの足のうち最新の最大 n 本（古い順）
    pub fn recent(&self, asset: &Asset, n: usize) -> &[Candle];
    pub fn last_close(&self, asset: &Asset) -> Option<Decimal>;
}
```

スライスの切り出しと対象銘柄の判定は engine が行い、戦略は `now` 以降の足や、その時点で存在しない銘柄に触れる手段を持たない。

### 5.3 戦略 `Strategy`

戦略は **目標の保有状態** と、その根拠（指標値・理由）だけを返す。数量や注文は決めない。

```rust
pub enum Target {
    Cash,                                  // JPY で待機
    Hold { asset: Asset, use_yield: bool }, // その銘柄を全額で保有。use_yield は利回りサービスの利用を希望するか
    Accumulate { buys: Vec<(Asset, Decimal)> }, // 積立（#22）: 各銘柄を指定額だけ買い増し、売らない
}

pub struct Decision {
    pub target: Target,
    pub scores: serde_json::Value, // 各銘柄の指標値。decisions.scores_json に保存
    pub reason: String,
}

pub struct HoldingView<'a> {
    pub asset: Option<&'a Asset>,          // 主な保有銘柄（端数を除く。§9.1）。なければ JPY 待機
    pub locked_until: Option<Timestamp>,   // 利回りサービスのロック期間・解除待ちで売れない期限
}

pub trait Strategy {
    fn name(&self) -> &str;
    fn params(&self) -> serde_json::Value;          // runs.params_json に保存
    fn deposit_plan(&self) -> Option<DepositPlan> { None } // 積立の入金の予定（#22）
    fn decide(&mut self, market: &MarketView, holding: &HoldingView, costs: &CostView) -> Decision;
}
```

- `CostView` には、その時点の手数料率・想定スプレッド・利用できる利回りサービス（利回り・ロック期間・途中解約の条件）が入る。戦略が「乗り換えコストやロックアップを上回る利点があるか」を判断できるようにするため。
- 将来、複数銘柄への分散保有が必要になったら `Target` を配分比率に拡張する（当面は全額 1 銘柄か JPY）。

実装している戦略（パラメータは利用者が決める。本ツールは推奨値を持たない）:

| 戦略 | 名前 | 規則 |
|---|---|---|
| 保有し続ける | `hold` | 指定した銘柄を保有し続ける（動作確認・比較用） |
| 順張り | `momentum_rotation`（#4） | 過去 N 本の騰落率が最上位の銘柄を保有し、保有銘柄を閾値以上上回ったら乗り換える。最上位が下限以下なら JPY で待機 |
| 逆張り（平均回帰） | `mean_reversion`（#19） | JPY 待機中は、過去 N 本で `entry_drop` 以上下げた銘柄のうち最も下げた銘柄を買う。保有中は、最新の終値が直近 N 本の終値の平均以上に戻ったら売る。保有が `max_hold_bars` 回（0 なら上限なし）に達しても売る。利回りサービスは使わない |
| 積立 | `accumulate`（#22） | 期間ごとの予算を入金として記録し、期間内のどの判断時刻で買うかを決める。売らない（§6.3） |

- 逆張りの保有回数は、戦略が保有を見た判断の回数で数える（ルールで見送った判断時刻は数えない）。
- パラメータ総当たり（`grid`）は `momentum_rotation` と `mean_reversion` に対応する（`[grid]` に候補値を並べる。`StrategyParams`）。

### 5.4 執行 `Executor`

```rust
pub struct ExecContext<'a> {
    pub now: Timestamp,
    pub quotes: &'a dyn Quotes, // 約定価格の根拠（次の足の始値、または板）
    pub fee: FeeRate,           // その時点の手数料（catalog から engine が渡す）
}

pub trait Executor {
    fn submit(&mut self, order: &OrderRequest, ctx: &ExecContext) -> Result<Vec<Fill>, ExecError>;
}
```

| 実装 | モード | 約定価格の決め方 |
|---|---|---|
| `BacktestExecutor` | バックテスト | 次の足の始値に、半スプレッド＋滑りを不利な方向に加える（§8.2） |
| `PaperExecutor` | デモ（#12） | 公開 API の板を取得し、反対側の気配から数量分を順に消化する。約定時の板を `book_snapshots` に保存 |
| `LiveExecutor` | 本番（将来） | 取引所に発注する。必ず `OrderGuard` で包む（§12） |

### 5.5 注文の組み立て `OrderPlanner`

`Decision` と現在の保有から、注文・利回りサービス操作の列を作る。戦略とは独立した共通処理。

- 保有 A → 目標 B：① A の売却可能な全量を売り（成行、刻みに切り捨て） → ② 得た JPY で B を買う（成行）
- 保有 A → 目標 Cash：A の売却可能な全量を売り
- Cash → 目標 B：JPY で B を買う
- 目標が `use_yield: true` で、実行の設定（`runs.yield_json`）が許す利回りサービスがあれば、買った後に開始する（§9.3）。
- **売れない場合**: A が利回りサービスのロック期間・解除待ち中なら売らず、`decisions.action = 'blocked'` を記録する。途中解約できる条件なら、設定に従って解除申請または途中解約を行う（§9.3）。
- 目標銘柄を利回りサービス中で保有していれば、売却可能でなくても保有済みとみなし、買い直さない。
- **端数**: 最小注文数量に満たない保有（§9.1）は売却の計画に含めない。最小数量未満の売り注文を毎回出して拒否される状態にしないため。
- **買えない場合**: B が取引停止・廃止発表済みなら買わない（`MarketView` の対象銘柄に入らないので通常は起きない）。
- ② の金額は ① の約定結果が確定してから計算する（順次実行）。

**注文の指定方法**: 判断時点では約定価格（次の足の始値や板）が分からないため、買いは数量ではなく **JPY の予算** で指定する。

```rust
pub enum OrderSize {
    /// 買い: この JPY 予算（手数料込み）を超えない範囲で買う。数量は執行側が約定価格から決める
    QuoteBudget(Decimal),
    /// 売り: この数量を売る
    BaseQty(Decimal),
}
```

- 執行側（`Executor`）は約定価格が決まった時点で、`数量 = 予算 ÷ (約定価格 × (1 + 手数料率))` を計算し、銘柄ごとの刻み（`instruments.qty_step`）に切り捨てる。これで約定価格が判断時より上がっても、代金と手数料が JPY 残高を超えない。
- 板で約定させるデモでは、板を順に消化しながら、累計の代金と手数料が予算に収まる範囲で止める。
- 切り捨て後の数量が最小注文数量未満なら約定させず、`orders.status = 'rejected'`、`orders.reject_reason` に理由を記録する。
- 売りの数量も刻みに切り捨てる。切り捨てで残った分は端数として保有に残る（§9.1）。
- `orders.requested_jpy` に予算、`orders.requested_qty` に売り数量を記録する。

### 5.6 データ取得 `CandleSource`

```rust
pub trait CandleSource {
    fn exchange(&self) -> &ExchangeId;
    fn fetch(&self, inst: &Instrument, interval: Interval, range: TimeRange) -> Result<Vec<Candle>, FetchError>;
}
```

`BitbankPublic`（HTTP）と `CsvSource`（ファイル）が実装する。他の取引所はこの trait の実装を追加する。
取得結果は `storage::candles` が主キーで重複を避けて保存する。

---

## 6. 実行ループ

バックテストとデモで同じ `Runner` を使う。

```mermaid
sequenceDiagram
    participant C as Clock
    participant R as Runner
    participant K as Catalog
    participant S as Strategy
    participant P as OrderPlanner
    participant E as Executor
    participant PF as Portfolio
    participant B as Benchmarks
    participant D as Recorder

    R->>D: runs / benchmarks を登録
    loop 各 tick
        C->>R: next_tick() = t
        R->>K: t 時点の上場状態・手数料・利回りサービス条件・銘柄リスト
        R->>R: 廃止の強制換金・シナリオ損失・利回りサービスの報酬・解除完了・満期を反映
        R->>R: 対象銘柄と t 以前に確定した足で MarketView を作る
        alt 廃止発表・廃止による強制売却が必要（§7.2）
            R->>D: decisions に forced_exit を記録
            R->>P: 対象銘柄の売却だけを計画
        else 予定イベント・異常な値動きのルールに該当（§13）
            R->>D: decisions に skipped_event / skipped_anomaly を記録
            Note over R,P: OrderPlanner を呼ばず、注文を出さない
        else 通常
            R->>S: decide(view, holding, costs)
            S-->>R: Decision
            R->>D: decisions に記録（hold・blocked も記録）
            R->>P: Decision → 注文・利回りサービス操作の列
        end
        loop 各注文（計画がある場合のみ）
            R->>E: submit(order)
            E-->>R: Fill
            R->>PF: 約定を反映（移動平均法で損益計算）
            R->>D: orders / fills / cost_basis_events に記録
        end
        R->>PF: 移送ポリシーを評価
        R->>D: transfers に記録（該当時）
        R->>B: 各比較基準の評価額を更新
        R->>D: equity_snapshots / benchmark_snapshots に記録
    end
    R->>D: runs を finished に更新
```

- tick の最初に「時間の経過で起きること」（廃止・報酬・解除完了・シナリオ）を処理してから戦略を呼ぶ。
- 1 つの tick で取る経路は 1 つで、優先順位は **強制売却 → 見送りルール → 通常の判断** とする。
  見送りのときは `Decision` を作り替えず、`OrderPlanner` 自体を呼ばない（`Target::Hold` は「全額をその銘柄で持つ」目標なので、見送りの代わりに使うと残っている JPY で買い注文が出てしまうため）。
  見送り中も、移送ポリシーの評価と残高・比較基準の記録は通常どおり行う。ただし移送は保有中の BTC を移すだけとし、JPY 待機中に BTC を買ってから移す経路（注文を伴う）は使わない（#14）。
- 1 tick 分の書き込みは 1 トランザクションにまとめる。途中で失敗したら run を `failed` にして終了する。
- デモは長時間動くため、tick ごとにコミットする。再起動のたびに新しい run として記録する（中断した run の再開は後続で検討する）。

### 6.1 デモ執行（paper モード、#12）

`paper --config <file> [--until <時刻>] [--max-ticks <N>]` で、バックテストと同じ `Runner` を実時間で動かす。差し替えるのは次の 3 つだけ。

| 差し替えるもの | バックテスト | デモ |
|---|---|---|
| 時刻源 | `HistoricalClock`（保存済みの足の確定時刻） | `RealtimeClock` |
| 執行 | `BacktestExecutor`（次の足の始値＋約定モデル） | `PaperExecutor`（公開 API の板） |
| 足 | 実行前に `fetch` で保存したもの | 判断時刻ごとに直近の足を取得して保存し直す |

- **期間**: 実行設定の `[run]` の `from`・`to` は使わない。起動時から `--until`（省略時は中断するまで）動く。`runs.mode = 'paper'` として記録する。
- **足の取り直し**: 判断時刻ごとに、判断に必要な本数＋2 本分の足を取得して保存する（保存元の名前は `<取引所>_paper`。`fetch` コマンドの `<取引所>_public` とは分ける）。
  - 取得するのは、その時点で足が必要な銘柄だけ: BTC、その時点の銘柄リスト、保有中（利回りサービス中を含む）の銘柄、比較基準が保有中・購入予定の銘柄。銘柄リストから外れても、保有中なら取得を続ける。
  - 形成中の足（確定時刻が判断時刻より後）は、取得した足からも DB から読み直した足からも除く。
  - 判断時刻に確定する BTC の足と、戦略が判断に必要とする本数が揃うまで再試行する（`--retries`、`--retry-secs`）。市場イベントのルールで必要な本数（指標から外す足を除いた本数、異常な値動きの検出の `lookback + 2`）だけが足りない場合は、判断時刻の処理を進めて通常の判断だけを見送る（`skipped_data`、§13）。通信の失敗も再試行する。起動時の取得も同様に再試行する。
  - 揃わなければ、その判断時刻は見送る。見送りでは判断・残高を記録せず、件数を表示する。待っている間に中断の合図があれば、見送りに数えず中断する。
  - BTC 以外の銘柄の取得の失敗は警告にとどめる。その銘柄は判断時刻の足がないので、その回は購入対象にしない。
  - DB の保存・読込のエラーは再試行せず、実行を `failed` にする。
  - 全銘柄を取得し終えてから、1 つのトランザクションでまとめて保存する。取得の途中で失敗した場合（BTC の取得の失敗など）は何も保存しない。
  - 同じ時刻の行が DB にあるとき、上書きするのは保存元が同じ行（`<取引所>_paper`）と、保存した時点でまだ形成中だった行（`fetched_at` が確定時刻より前。CSV の末尾など）だけとする。保存元が違う確定済みの行（`fetch` で保存した足、`import-csv` で取り込んだ足など）は残し、デモの判断にもその値を使う。`fetch` コマンドは従来どおり上書きする。
  - 保存はその判断時刻の処理（判断・約定の記録）とは別に確定する。その判断時刻が見送り・中断・失敗になっても、保存した足は残る（上書きするのは上記の行だけ）。
- **約定**（`PaperExecutor`）: 成行を反対側の最良気配から順に消化する（§5.5）。
  - 約定価格は消化した段の加重平均で、0 方向に丸める。
  - 板の厚みが足りない分は約定させない。乗り換えの売りが一部しか約定せず、売却可能な量が残る場合は、その回の買いを行わない（次の判断時刻に持ち越す）。
  - `fills.ref_price` は最良気配、`fills.slippage_jpy` は最良気配で約定した場合との差。
  - 板は判断時刻ごとに、書き込みトランザクションを始める前に、売買しうるペア（BTC、その時点の銘柄リスト、保有中の銘柄）の分を取得しておく（`Executor::prefetch_books`）。その判断時刻の約定・見積もりはこの板だけを使い、処理中は通信しない。そのため、取引所の応答を待つ間に DB の書き込みロックを持たない。注文がなくても、判断時刻ごとにペアの数だけ板を取得する。
  - 板を取得できなかったペアの注文は約定させず、理由を付けて `rejected` として記録する（実行は続ける）。
  - 約定の根拠にした板の上位 N 段（`--snapshot-levels`、既定 50、1 以上）を `book_snapshots` に記録し、`fills.book_snapshot_id` で結び付ける。約定しなかった注文の板は記録しない。
  - 移送のための買い（JPY 待機中の移送）は、板で約定を見積もってから行い、取得済みの板で見積もり、同じ板で約定させる（`Executor::preview`）。見積もった数量が移送の条件を満たさなければ買わない。
- **複数の候補**: `paper --config a.toml --config b.toml ...` で、1 つのデモで複数の候補を同時に動かせる（§6.2）。
- **市場イベントのルール**: `[event_rule]`・`[anomaly_rule]` はデモでも同じように働く（判断時刻ごとの処理はバックテストと共通、§13）。
- **約定以外の価格**: 移送の見積もりや比較基準の評価には、最新の終値に約定モデル（`[exec_model]`）を当てる。比較基準は仮想の保有なので、板ではなくモデルのコストになる。そのため、本体（板のコスト）との差には、両者のコストの違いも含まれる。
- **中断**: Ctrl+C で中断の合図を受けると、処理中の判断時刻を終えてから `runs.status = 'aborted'` にして終える。板の事前取得はペアごとに中断の合図を確かめ、合図があればその判断時刻を処理せずに終える。
- **期間の終わり**: 判断時刻が実行の期間（`--until`）より後なら、その判断時刻を扱わずに終える（実時間の時刻源はその時刻を返さない。`run_paper` に外から時刻源を渡した場合も同じ）。
- 取引プロセスは HTTP の待ち受けポートを持たず、API キーを使わない。
- `run_paper` は、足・板の取得元の取引所が実行設定の取引所と一致しない場合、`max_ticks` が 0 の場合、記録する板の段数が 0 の場合を拒否する。

**板の集計**（`book-stats --exchange <取引所> --pair <ペア> [--notional <円>]`）: 記録した板のうち約定に結び付いたもの（`fills.book_snapshot_id` から参照される板）から、次の値の平均・中央値・最大を出す。`[exec_model]` の初期値を見直す材料にする。

- 半スプレッド率
- 指定金額を成行で買う・売るときの滑り率

記録した段数で金額を消化しきれない板は、滑り率の集計から除いて件数を示す。

### 6.2 複数パターンの比較（#19）

売買タイミングの違う複数の候補（戦略・パラメータ）を、同じ相場で並べて実行し、損益とリスクを比べる。
**比較は参考として見るだけで、動いている候補の設定を自動で切り替える機能は持たない**（自動調整による暴走を防ぐため）。採用する候補は、利用者が実行設定を書き換えて決める。

- **実行**: `backtest` と `paper` に `--config` を複数指定する（候補の名前は設定ファイルの名前）。
  - 候補ごとに別の実行として記録し、親の実行（`strategy = 'set:candidates'`）に `parent_run_id` で結び付ける。候補の名前は `runs.note` に「候補 …」として残す。
  - 候補どうしは、取引所・足の間隔・期間・元手をそろえる（違えばエラー）。名前の重複も認めない。
  - 1 つの候補が失敗しても、ほかの候補は続ける。失敗した候補は `failed` として記録する（準備・登録の段階で失敗した候補は実行を残さない）。成功した候補が 1 つもなければ、親の実行も `failed` にする。
  - 終了時の状態の更新は、1 件が失敗しても残りの候補と親の更新を続ける（最初のエラーを返す）。候補の状態を更新できなかった場合は、親を `failed` にする。途中で失敗した候補が `running` のまま残っていれば、終了時に `failed` に書き直す。
  - すべての候補が失敗した場合、`backtest`・`paper` は結果を表示したうえでエラー（0 以外の終了コード）で終える。
  - 候補の名前（設定ファイルの名前）は、空・制御文字・表の区切り `|` を含むものを認めない。
  - 親の実行は、取引所の比較・ルールの比較（§4.1、§13）の対象に含めない。
- **デモでの共有**（`engine::set::run_paper_set`）:
  - 時刻源は 1 つ。判断時刻ごとに足を取り直し、全候補の判断に必要な足がそろうまで再試行する（再試行は全候補で 1 回ずつ数える）。
  - 足の取得で通信エラーになった候補があっても、その回の残りの候補の取得は続けて試す。
  - 時刻源は、必要な足が最も多い候補が代表して作る。起動時にその候補の足を取得できなければ、デモ全体を始めない（足は全候補で共有するため、ほかの候補も取得できない可能性が高い）。
  - 最後までそろわなければ、そろった候補だけがその判断時刻を処理し、そろわない候補だけが見送る（単独の実行と同じ扱い。見送りの回数は候補ごとに数える）。他の候補の履歴不足で、廃止に伴う売却などを遅らせない。
  - 処理の前に、全候補の板を先に取得する。それまでに中断の合図があれば、その判断時刻はどの候補も処理せずに終える。板を取得し終えたら、全候補の処理を済ませてから終える（候補ごとに最後の判断時刻がずれないようにする）。
  - 足の取得は `SharedCandles` で共有する（同じペア・間隔・終わりの時刻の要求には、取得済みの足から返す）。必要な足が最も多い候補が先に取得する。
  - 板の取得は `SharedBooks` で共有し、判断時刻ごとに取り直す。各候補は同じ板でそれぞれ約定を模擬する（候補どうしの約定は板に影響しない仮定）。
  - 約定の根拠にした板は候補ごとに `book_snapshots` に記録する。`book-stats` は同じ時刻・内容の板を 1 件として数える。
- **リスク指標**（`report::risk`）: 日次の損益率（JST の日ごとに、その日最後の評価額の前日に対する比。初日は元手に対する比）から求める。
  - 日次の変動（標準偏差、標本）、下方偏差（損失の日だけの二乗平均の平方根。利益の日は 0 として数える）、最大ドローダウン（日次）、最悪の日の損益率と損益。
  - 最大ドローダウン（日次）は、JST の日ごとの最後の評価額（日次終値）で求め、元手を起点にする。日中の下落は含まない。`compare` の最大ドローダウンは記録した時点ごとの評価額で求めるため、値が異なることがある。
  - 直近 N 日（`--window-days`）は、集計時点（指定がなければ最後の記録）の日を含む JST の N 暦日。その期間の日次の変動・下方偏差・最大ドローダウン・最悪の日を求める（起点は期間より前の最後の日の評価額、なければ元手）。
  - 対象の日に評価額の記録がなければ、指標は欠測（表では「-」）とし、区分・並べ替えでも値がないものとして扱う（0% とはしない）。
  - 集計時点（`--as-of`）を指定すると、その時刻までの記録だけを使う。
  - 金額・比率は `Decimal` で計算し、平方根は `rust_decimal` の数学関数で求める。
- **比較の表示**（`risk --children-of <親> [--window-days N] [--bucket-by 指標] [--levels a,b] [--sort 順] [--out csv]`）:
  - 候補ごとに、評価額・損益率・BTC 保有との差・リスク指標を並べる。`compare --children-of` でも通常の比較表に並べられる。
  - `--levels` に昇順の閾値を指定すると、`--bucket-by` の指標（最大ドローダウン・日次の変動・下方偏差）で区分に分ける（閾値が 2 つなら低・中・高）。区分の区切りは利用者が決める。
  - 並べ替え（`--sort`。`run` は実行 ID の昇順）はできるが、「おすすめ」「最良」などの表示はしない（本ツールは投資助言を行わない）。
  - CSV の最大ドローダウンの列は、日次終値基準であることがわかるよう `max_drawdown_daily`・`recent_max_drawdown_daily` とする。
  - `--out` の CSV は新しいファイルとしてだけ作る（既にあるファイル、たとえば DB を上書きしない）。表計算ソフトで数式と解釈されないよう、`=`・`+`・`-`・`@` などで始まる文字列には先頭に `'` を付ける。
  - `report --run <親>` は候補のリスクの比較表を表示する。

### 6.3 積立（#22）

期間ごとに決まった額を買い続け、売らない積立を検証する。買う時期は決まった日時に固定せず、期間内で相場を見てずらす。
規則の値は利用者が決める（本ツールは推奨値を持たない。検証データからの推定は #20 で扱う）。

- **期間と入金**（`strategy::accumulate`、engine の `credit_deposits`）
  - 期間は `weekly`（JST の月曜 0 時で区切る）または `days`（`period_days` 日ごと、実行の期間の開始日から数える）。判断時刻（足の確定時刻）の JST の日付で、どの期間に入るかを決める。
  - 期間に入った最初の判断時刻に、その期間の予算を入金として `deposits` に記録し、JPY 残高に加える（実行の元手 `runs.initial_jpy` とは分ける）。足の欠けで判断時刻がなかった期間の分も、次の判断時刻にまとめて入金する（予算を飛ばさない）。
  - 入金を数え始める時刻（起点）は、バックテストでは実行の期間の開始時刻、デモでは起動後の最初の判断時刻（`[run]` の `from` より前の期間の分は入金しない）。engine が最初の判断時刻の前に戦略へ知らせ（`Strategy::set_deposit_origin`）、戦略は購入の進み具合をここで初めからにする（同じ戦略の値を別の実行に使っても持ち越さない）。
  - 元手 0 は積立だけで認める。積立では利確分の移送（`[sweep]`）と利回りサービス（`[yield]`）は使えない（元手を基準にする・乗り換えを前提にするため）。
- **期間内の購入の時期**（銘柄ごとに、まだ買っていない期間の分を次の順で判断する。判断に使うのは確定した足だけ）
  1. 期限: 期間の最後の判断時刻（次の判断時刻が次の期間に入る）なら必ず買う。
  2. 急騰後は遅らせる: 直近 N 本で `delay_rise` 以上上がっていれば、その判断時刻は見送る。
  3. 前倒し: 最新の終値が直近 N 本の終値の平均を下回れば買う（`buy_below_mean`）。
  4. どれにも当たらなければ待つ。
  - 期限の判断時刻を過ぎた期間の分（足の欠けなど）は、次の判断時刻ですぐ買う。
  - engine は買いで使った金額（手数料込み）を戦略に知らせる（`Strategy::on_buy_result`）。約定しなかった（最小注文数量に届かない、板を取得できないなど）ときは、その期間を未購入に戻す。次の判断時刻から買い直し、期限を過ぎた分は次の期間の分と合わせて買う。
  - 一部だけ約定した、または数量の刻みに切り捨てて使い切れなかった予算は、次にその銘柄を買うときに上乗せする（予算を捨てない）。
  - 入金の起点を決めた後の戦略のパラメータ（N 日ごとの期間の起点など）で `runs.params_json` を更新する。期間内の購入は銘柄ごとに 1 回にまとめる（分けて買う形は後から足せるよう、戦略が銘柄ごとの金額を返す形にしている）。
  - 複数銘柄は配分比率（合計 1）で予算を分け、銘柄ごとに判断する。購入対象にない銘柄の分は買わず、JPY のまま残す。
  - 売らない（`Target::Accumulate` は買いだけ）。廃止の発表・廃止に伴う売却・強制換金は、ほかの戦略と同じく engine が行う（§7.2）。
  - 判断は `decisions` に `accumulate`（買った）または `hold`（待つ）として理由とともに記録する。
- **損益の記録**
  - `equity_snapshots.deposited_jpy` に、元手と入金の累計を毎 tick 記録する。損益は「評価額 − 入金の累計」。
  - 入金した判断時刻には、入金直前の評価額（その判断時刻の価格）を `equity_snapshots.pre_deposit_jpy` に記録する。
  - 損益率は入金を考えた時間加重とする（`report::TwrIndex`）。区間を入金の前後で分け、「入金直前の評価額 ÷ 前の評価額」と「評価額 ÷（入金直前の評価額 ＋ 入金）」を掛け合わせて積み上げる（入金前の値動きを入金で薄めない）。最大ドローダウンもこの指数で求め、入金で評価額が増えても下落が隠れないようにする。入金のない実行では従来の値（評価額 ÷ 元手 − 1）と同じ。
  - `risk` の日次の損益率は、記録した時点ごとに積み上げた指数を JST の日ごとに区切った前日比。日次の損益は「評価額 − 入金の累計」の前日差。
  - `report`（要約）・`compare`・`risk`（§6.2）はこの損益率・最大ドローダウンを使う。`risk` の表・CSV には入金の累計と損益の列を加えた。
- **比べる相手**（§9.5）: 入金のある実行では、どの比較基準にも同じ時期に同じ額を入金する。`dca:first_day`（期間の最初の判断時刻に同じ銘柄・配分で必ず買う単純な積立）、`lump:<銘柄>`（元手と期間中の入金の合計を最初の判断時刻にまとめて買う。期間の終わりは、バックテストでは最後の判断時刻、デモでは `to`。デモを `to` より前に止めると、一括購入だけがまだ来ていない期間の入金も持つ。最初に持った金額を `benchmarks.definition_json` の `funded_jpy` に記録し、本体の入金の累計と違えば `report` で知らせる）、`cash`、`hold:BTC`（入金のたびに BTC を買う）と並べる。
  - 比較基準の買いが約定しなかった（最小注文数量に届かないなど）予算は捨てずに次の判断時刻へ持ち越し、同じ銘柄の予定と合算して買い直す。
  - 複数パターンの比較（§6.2）の候補にでき、候補どうしは入金の流れ（期間・予算）もそろえる。デモでは入金の起点を全候補で最初に処理する判断時刻にそろえる（判断に必要な足の本数の違いで処理を始める時刻がずれても、入金の時期と合計を同じにする）（入金のある候補とない候補は混ぜない）。
- **税額の見込み**（`report::tax::estimate`）: 実行設定の `[tax] rate`（利用者が指定する税率。コードに決め打ちの税率は書かない）を `runs.tax_json` に記録し、`report` に移動平均法の実現損益・保有の含み益（評価額 − 取得価額）と、それぞれに税率を当てた税額の見込みを出す。他の所得との通算・控除・年ごとの区切りは考えない概算で、税務上の判断は利用者が行う。
- 範囲外: 実際の取引所口座の残高の読み込み（API キーが必要。本番移行の検討で扱う）、税制の内容をコードに組み込むこと、本番（実売買）。積立から売買への切替予定は #23 で扱う。

---

## 7. 銘柄の扱い

### 7.1 対象銘柄（ユニバース）

時刻 `t` に戦略へ渡す対象銘柄は、次をすべて満たすもの。

1. 実行に指定した銘柄リスト（`watchlists`）に `t` 時点で含まれている
2. 実行の取引所に、その銘柄の JPY ペアがある
3. `t` 時点の上場状態が `Active`（廃止発表済み・取引停止・廃止は除く）
4. 判断に必要な本数の確定済みの足がある

各 tick の対象銘柄は `decisions.universe_json` に記録する。
**どの銘柄をリストに入れるかは利用者が判断して登録する。本ツールは銘柄を推奨しない。**

### 7.2 廃止の扱い

| 状態 | 動作 |
|---|---|
| 廃止発表（`delist_announced`） | 新規購入の対象から外す。保有中なら、設定した猶予（既定: 次の tick）で売却する（`action = 'forced_exit'`） |
| 取引停止（`trading_halted`） | 売買できない。保有中なら評価は最後の価格のまま、停止解除まで待つ |
| 廃止（`delisted`）時点で残っている | `forced_conversion` の価格で JPY に換える。価格が登録されていなければ最後の価格を使う |

強制換金は売却として扱い、損益を確定させる（`cost_basis_events.kind = 'forced_conversion'`）。

### 7.3 生存者バイアス

- 廃止された銘柄のローソク足と `instrument_events` は削除しない。
- バックテストの期間に、その時点で上場していた銘柄が含まれていないと結果が実際より良く出る。データ取得時に、廃止銘柄の過去データも取れるかを確認する（§15）。

---

## 8. 時刻・価格・手数料のモデル

### 8.1 時刻と未来データの遮断

- ローソク足は開始時刻 `open_time` で保存し、確定時刻は `open_time + interval`。
- 時刻 `t` の判断では、確定時刻が `t` 以下の足だけを使う。
- **判断は足の確定時、約定は次の足**とする。バックテストでは次の足の始値を基準にする。
  確定した足の終値でそのまま約定させると、判断に使った価格で必ず約定できることになり、成績が実際より良く出るため。
- 条件の履歴（手数料・上場状態・利回りサービス条件・銘柄リスト）も `t` 時点で有効なものだけを使う。
  廃止発表は、発表時刻より前の判断には反映しない。
- 日次集計は JST の暦日で区切る。bitbank の日足の区切りが UTC か JST かは実装時に確認する（§15）。

### 8.2 バックテストの約定価格

ローソク足には板の情報がないため、次のモデルで近似する。パラメータは `runs.exec_model_json` に記録する。

```
買い: 約定価格 = 次の足の始値 × (1 + 半スプレッド率 + 滑り率)
売り: 約定価格 = 次の足の始値 × (1 − 半スプレッド率 − 滑り率)
```

- 半スプレッド率・滑り率は取引所・銘柄ごとに設定する。初期値はデモ運用で記録した板から推定して見直す。
- 廃止発表後の売却には、別の滑り率（板が薄くなることを想定した値）を設定できるようにする。
- `fills.ref_price` には始値を、`fills.slippage_jpy` には始値との差額 × 数量を記録する。

### 8.3 手数料

- 成行注文は taker として扱う。
- 料率は `Catalog::fee_at` で約定時刻に有効なものを引く（§4.2）。
- 手数料は約定代金に対して計算する。徴収通貨は `fee_schedules.fee_currency` で持ち、当面は JPY を前提とする（bitbank の実際は要確認、§15）。

---

## 9. ポートフォリオと損益

### 9.1 保有状態

```rust
pub struct Portfolio {
    jpy: Decimal,
    positions: BTreeMap<Asset, Position>, // 取引所内（hot）
    cold_btc: Decimal,                    // 移送済み BTC の累計
}

pub struct Position {
    free_qty: Decimal,          // 売却可能（端数を含む）
    locked: Vec<LockedLot>,     // 利回りサービス中・解除待ち（program、available_at、取引所破綻時に保全されるかを持つ）
    avg_cost: Decimal,          // 移動平均法の 1 単位あたり取得単価（JPY）。free と locked で共通
}
```

**端数（dust）の扱い**

売却数量を刻みに切り捨てると、最小注文数量に満たない保有が残ることがある。これを「端数」と呼び、次のように扱う。

- 判定: 売却可能な数量が、その時点の最小注文数量（`instruments.min_order_qty`）未満の保有を端数とする。
- 評価: 端数も保有として残し、評価額（`hot_jpy`・`total_jpy`）と集中度に含める。取得単価（平均単価）も保持する。
- 売却: 売却の計画には含めない（§5.5）。
- 買い直し: 同じ銘柄を後で買ったときは端数と合算し、1 つの保有として移動平均の平均単価を更新する。合算後に最小注文数量以上になれば、通常の売却対象に戻る。
- 戦略への提示: `HoldingView.asset` には、端数を除いた保有のうち評価額が最大の 1 銘柄を渡す。端数しかなければ `None`（JPY 待機）とする。売却可能でない保有（利回りサービス中）しかない場合は、その銘柄と `locked_until` を渡す。
- 廃止: 端数の銘柄が廃止された場合も、§7.2 の強制換金で JPY に換える。

### 9.2 移動平均法

- 買い: `新しい平均単価 = (保有数量 × 平均単価 + 約定代金 + 手数料) ÷ (保有数量 + 買い数量)`
- 売り: `実現損益 = (約定代金 − 手数料) − 平均単価 × 売り数量`。平均単価は変わらない。
- ステーキング報酬・貸借料: 受取時の時価を取得額として加え、平均単価を更新する（§9.3）。
- 途中解約手数料（数量で支払う場合）: 数量の減少として記録し（`kind = 'yield_exit_fee'`）、平均単価は変えない。税務上の扱いは要確認（§15）。
- 取得・処分の事象ごとに `cost_basis_events` へ記録する（`kind` で種類を区別）。
- 総平均法は年単位の集計が必要なため、`report::tax` で暦年（JST）ごとに算出する。

### 9.3 利回りサービス：ステーキング・貸出（#5）

ステーキングと貸出を「利回りサービス」として同じ枠組みで扱い、条件は `yield_programs` に種類（`kind`）つきで持つ。

| 観点 | ステーキング | 貸出 |
|---|---|---|
| 売れない期間 | ロックアップ・解除待ち | 貸出期間（年単位のこともある） |
| 途中解約 | 解除申請で可能なことが多い | 不可、または手数料つき（`early_exit`） |
| 取引所破綻時 | サービスによる | 分別管理の対象外で保全されない恐れがある（`protected_on_default = 0`） |
| 所得 | 報酬（`staking_reward`） | 貸借料（`lending_fee`） |

**条件の取り込み**: `catalog import` の `[[yield_programs]]` で登録する。識別キーは（取引所, 銘柄, 種類, 名前, 適用開始）。
破綻時に保全されるか（`protected_on_default`）は必須で、不明なら `false` として記入する。

**利用設定**（実行設定の `[yield]`、`runs.yield_json`。節がなければ保有中は使わない）:

| 項目 | 意味 |
|---|---|
| `holding_kind` | 戦略が保有している銘柄を入れる種類（`staking` / `lending`）。省略すると保有中は使わない |
| `holding_program` | 使う条件の名前。同じ銘柄・種類で有効な条件が複数あると名前の指定を求めるエラーにする |
| `on_exit` | ロック期間中に戦略が売却・乗り換えを判断したときの扱い。`request`（既定。ロック期間の終わりを待って解除申請）／ `early_exit`（途中解約できる条件なら手数料を払って途中解約） |
| `sweep_program` | 利確分の移し先が `lending` のとき（§9.4）に使う条件の名前 |

**動作**（tick の最初に報酬・満期・解除完了を処理し、その後で通常の判断を行う）:

- 条件は開始時に有効だったものを、その口（`YieldLot`）の終わりまで固定で使う（利率の途中改定は反映しない）。
- 開始: 目標銘柄を保有していて、その時点で使える条件があれば、売却可能な全量を入れる（`yield_events.kind = 'start'`、`decisions.action = 'yield_start'`）。条件の最小数量（なければ最小注文数量）に満たない端数は入れない。
- 開始から `lock_days` の間はロック期間。満期のある貸出（`lock_days > 0` の貸出）は満期で自動的に返還する（`exit_complete`）。ステーキングと期間のない貸出は、解除を申請するまで続く。
- 解除申請（`exit_request`）はロック期間の後にでき、`unbonding_days` 後に売却可能に戻る（この時刻を `yield_events.available_at` に記録する）。解除待ちが 0 日なら同じ tick で売却できる。
- 途中解約（`early_exit`）はロック期間中に、条件が許し、`on_exit = "early_exit"` のときに行う。手数料（`early_exit_fee_rate`）は数量で差し引き、`cost_basis_events.kind = 'yield_exit_fee'`（数量の減少のみ、平均単価は変えない）として記録する。途中解約後も `unbonding_days` の解除待ちがある。
- 報酬・貸借料: 開始から `payout_interval_days` ごとに、`数量 × annual_rate × 経過日数 ÷ 365` を 8 桁で切り捨てて付与する。満期のある貸出は満期で端数の期間も付与する。解除申請・途中解約の後は付与しない（申請時点までの端数の期間は付与しない）。
  受け取った数量は売却可能な保有に加え、その tick の終値を時価として `income_events` と `cost_basis_events`（`staking_reward` / `lending_fee`）に記録し、平均単価を更新する（§9.2）。
- 戦略が別の銘柄（または JPY）を目標にしたとき、保有中の口について解除申請または途中解約を試みる（手続きをしたら `decisions.action = 'yield_exit'`）。売却可能に戻っていない口が残る間は売買せず、`decisions.action = 'blocked'` と売却可能になる見込みの時刻を記録する。乗り換え戦略と利回りサービスの相性は、この記録から評価する。
- 戦略には `HoldingView.asset` に、銘柄ごとに売却可能な保有と保有目的の口を合算した評価額が最大の銘柄を渡す（利確分の貸出は含めない）。`HoldingView.locked_until` には、いま解除を申請した場合に売却可能になる見込みの時刻（満期のある貸出で未申請なら満期）を渡す。`CostView.yields` には、対象銘柄ごとにその時点で使える条件を渡す。
- 廃止発表（§7.2）: 利回りサービス中の口は、途中解約できれば途中解約し、できなければロック期間の後に解除申請する（`on_exit` の設定によらない）。売却可能に戻った時点で売却する。手続きも売却もできない間は `blocked` を記録する。廃止（強制換金）の時点で残っている口は、返還されたものとして換金する。
- 取引所破綻時に保全されない分の評価額は、毎 tick `equity_snapshots.unprotected_jpy` に記録する。利回りサービス中の数量は `locked_json` に種類別に記録し、`hot_jpy` に含める。
- 一般に、ステーキング報酬・貸借料は受取時の時価で所得になるとされる。この扱いは公式の資料で確認する（§15）。年別の所得は `report` に表示する（`report::tax::yearly_income`）。
- bitbank の貸出・ステーキングの有無と条件（対象銘柄、期間、料率、途中解約、保全の扱い）は、公式情報で確認して記入する（§15）。

### 9.4 利確分の BTC 移送（`sweep`）

設定値（`runs.sweep_json`）:

| 項目 | 意味 |
|---|---|
| `base_capital_jpy` | 元手。取引所内にはこの額を残す |
| `threshold_jpy` | 取引所内の評価額が元手をこの額以上上回ったら移送を検討する |
| `min_transfer_btc` | 送金手数料に対して小さすぎる移送を避ける最小量 |
| `destination` | 移し先。`external_wallet`（外部ウォレットへ送金）または `lending`（取引所の BTC 貸出に回す） |

動作（初版）:

1. 取引所内の評価額 − 元手 ≥ `threshold_jpy` のとき、超過分を移送対象とする。
2. 保有が BTC なら、超過分に相当する BTC を移送する。保有が JPY なら、超過分で BTC を買ってから移送する。
3. 保有が BTC 以外の銘柄の場合は、移送を見送り次の機会に回す（移送のためだけの売却で損益を確定させない）。
4. 利回りサービス中で売れない分は移送の対象にしない。
5. 移送量が `min_transfer_btc` 未満なら見送る。
6. 送金手数料（`Catalog::withdrawal_fee_at`）を差し引き、`transfers` に `simulated`（本番当面は `notified`）で記録する。
7. 移送分は `cold_btc` に加算し、以後は `total_jpy` にのみ含める。取引所内資産の毀損シナリオ（§9.6）の影響を受けない。

送金手数料として支払った BTC の税務上の扱いは要確認（§15）。初版では数量の減少として記録し（`kind = 'transfer_fee'`）、平均単価は変えない。

**移し先の比較**: `destination` を変えた実行を並べると、「外部ウォレットへ移す（利回りなし・取引所のリスクから切り離す）」と「貸出に回す（貸借料あり・取引所破綻時に保全されない恐れ）」を比較できる。
`lending` の場合は送金せず、§9.3 の貸出として記録する（`cold_btc` には加えず、条件が保全されないものなら取引所内の `unprotected_jpy` に含める）。
送金手数料はかからない。その時点で使える BTC の貸出の条件がなければ見送る。最小移送数量は `min_transfer_btc` と条件の最小数量（なければ最小注文数量）の大きいほうとする。
貸し出した分は取引所内の評価額に含めるが、次の移送の判定（取引所内の評価額 − 元手）からは外す（二重に数えない）。
満期で返還されたら、返還された口と同じ名前・種類の条件で貸し直す（その時点で条件が一意に決まらない、または数量が条件の最小数量（なければ最小注文数量）に満たなければ、売却可能な BTC に戻る）。貸借料は売却可能な BTC に加わる。

`compare --run <id> --run <id> [--haircut Y] [--unprotected-haircut Z]` で実行を並べると（実行の状態も表示する）、最終評価額・移送済み・保全されない分・報酬と貸借料に加え、
最終時点の内訳に損失率を当てた「取引所破綻を仮定した評価額」（移送済み ＋ 保全される分 ×（1 − Y）＋ 保全されない分 ×（1 − Z））を比較できる。
時系列で損失を発生させるシナリオ（§9.6）は後続で実装する。

### 9.5 比較基準（ベンチマーク）

実行ごとに複数の比較基準を `benchmarks` に登録し、毎 tick の評価額を `benchmark_snapshots` に記録する。

| 名前の例 | 内容 |
|---|---|
| `hold:BTC` | 開始時に元手の全額で BTC を買って持ち続ける（既定で必ず含める） |
| `hold:<銘柄>` | 指定銘柄を同様に持ち続ける |
| `equal_weight:<リスト名>` | 開始時の銘柄リストを均等に買って持ち続ける |
| `cash` | JPY のまま何もしない |
| `dca:first_day` | 積立（#22）だけ: 入金のたびに、期間の最初の判断時刻に積立と同じ銘柄・配分ですぐ買う（単純な積立） |
| `lump:<銘柄>` | 積立（#22）だけ: 元手と期間中の入金の合計を、最初の判断時刻にまとめてその銘柄で買う（入金の時期が違うことに注意） |

- 入金のある実行（積立、§6.3）では、`lump:` 以外の比較基準にも本体と同じ時期に同じ額を入金する（`hold:` は入金のたびにその銘柄を買い、`equal_weight:` はその時点の銘柄リストに均等に配分する）。

- 買いには本体と同じ約定価格モデルと手数料を適用する（条件をそろえるため）。
- 比較基準の銘柄が廃止された場合も、本体と同じ規則（§7.2）で換金する。

### 9.6 ストレスシナリオ

通常の実行とは別に、最悪の場合を仮定した実行を行い、結果を並べて比べる。設定は `runs.scenario_json` に記録する。

| シナリオ | 内容 |
|---|---|
| 廃止時の換金割引 | 強制換金・廃止発表後の売却価格を、直前の価格から X% 引きにする |
| 取引所内資産の毀損 | 指定時刻に、取引所内の資産（hot）を Y% 失ったものとする。保全されない資産（貸出中など）には別の損失率 Z% を指定できる。移送済み BTC（cold）は影響を受けない |

- 発生させた損失は `scenario_events` と `cost_basis_events`（`kind = 'loss_writeoff'`）に記録する。
- 全額を 1 銘柄に入れる戦略の集中度は、毎 tick `equity_snapshots.max_weight` に記録する。
- 毀損の税務上の扱いは要確認（§15）。

---

## 10. 記録とテーブルの対応

| テーブル | 書き込むモジュール | タイミング |
|---|---|---|
| `exchanges` / `assets` / `instruments` | `catalog::import` | 初期化時・設定変更時 |
| `instrument_events` / `fee_schedules` / `withdrawal_fees` / `yield_programs` | `catalog::import` | 手入力ファイルの取り込み時 |
| `watchlists` / `watchlist_members` | `catalog::import` | 手入力ファイルの取り込み時 |
| `market_events` | `catalog::import` | 手入力ファイルの取り込み時 |
| `run_market_events` | `recorder`（`Catalog` の市場イベントを写す） | 実行開始時 |
| `candles` | `market_data` → `storage::candles` | 取得・取り込み時 |
| `runs` / `benchmarks` | `recorder` | 実行開始時と終了時 |
| `decisions` | `recorder` | 毎 tick（`hold`・`blocked`・`skipped_*` を含む） |
| `orders` / `fills` | `recorder` | 注文・約定ごと |
| `book_snapshots` | `recorder`（`PaperExecutor` から） | デモの約定ごと |
| `yield_events` / `income_events` | `recorder`（`portfolio::yields` の結果） | 利回りサービスの操作・報酬・満期ごと |
| `transfers` | `recorder`（`sweep` の結果） | 移送時 |
| `scenario_events` | `recorder`（`engine::scenario` の結果） | シナリオ損失の発生時 |
| `cost_basis_events` | `recorder`（`portfolio` の結果） | 取得・処分の事象ごと |
| `deposits` | `recorder`（engine の `credit_deposits`） | 積立の期間に入った最初の判断時刻（#22） |
| `equity_snapshots` / `benchmark_snapshots` | `recorder` | 毎 tick |

- `runs.code_version` にはビルド時の git コミットハッシュを入れる（`build.rs` で埋め込む）。
- パラメータ総当たりでは、親の run を作り、各組み合わせを `parent_run_id` で紐づける。

---

### 10.1 スキーマのバージョンと移行

- `schema.sql` v0 は、どの環境のデータベースにも適用していない（実装前に v1 へ置き換えた）。**v1 を最初に適用するバージョン**とし、v0 からの移行手順は用意しない。万一 v0 で作ったデータベースがあれば、削除して v1 で作り直す。
- v1 には、#14 で `runs.interval`（ローソク足の間隔）・`runs.market_events_digest` の列と `run_market_events` テーブルを加え、`v_daily_pnl_events` を写しを使う形に変えた。デモ・本番の記録がまだない段階のため、移行は用意せず v1 のまま変更した。#22 で `runs.tax_json`・`equity_snapshots.deposited_jpy`・`pre_deposit_jpy` の列と `deposits` テーブル、`decisions.action` の `accumulate` を加えた（同じく移行は用意しない）。これらがない v1 のデータベースは、開くときに作り直しを求めるエラーにする。
- v1 以降の変更は、`schema_version` で現在のバージョンを確認し、`migrations/` 以下の移行 SQL（例: `0002_xxx.sql`）を順に適用する方式とする。`CREATE TABLE IF NOT EXISTS` は既存テーブルの定義を変えないため、列やキーの変更は必ず移行 SQL で行う。
- 移行 SQL には、テーブルの再構築・既存行の値の補完・影響するビューの作り直しを含める。
- 新規作成（`schema.sql`）も移行 SQL も、**全体を 1 つのトランザクションで適用し、`schema_version` への記録は最後に行う**。
- **適用する側は、文が 1 つでも失敗したらその時点で実行を止め、`COMMIT` を実行せずにロールバックする**（`schema_version` も更新しない）。エラー後も後続の文を実行し続けると、末尾の `COMMIT` が不完全なスキーマを確定させ、v1 と記録されてしまうため。
  - Rust の初期化処理は、文を 1 つずつ実行して最初のエラーで中断し、トランザクションをロールバックする（`rusqlite` の `execute_batch` は最初のエラーで中断するが、開いたトランザクションは明示的にロールバックする）。
  - `sqlite3` コマンドで手動適用する場合は `-bail` を付ける。
  - この条件を守れば、途中で失敗・中断しても中途半端な状態が残らず、バージョンの記録と実際の構造が食い違わない。
- 初期化処理（`storage::Db`）は、起動時に `schema_version` を確認し、未作成なら `schema.sql` を、古ければ移行 SQL を適用する。記録されたバージョンより新しいコードが想定するテーブルが欠けていれば、起動を止めてエラーにする。

### 10.2 実行と取引所の整合性

- 1 つの実行は 1 つの取引所で動く（§4.1）。実行に属する記録（`orders`・`fills`・`cost_basis_events`・`yield_events`・`income_events`・`transfers`・`scenario_events`）は、`(run_id, exchange)` の外部キーで `runs(run_id, exchange)` を参照し、実行の取引所と異なる取引所の記録をデータベースが拒否する。
- `fills` は `(order_id, run_id)` で `orders` を参照し、注文と約定が同じ実行に属することを強制する。
- 別の取引所の手数料体系を当てる比較（`runs.fee_exchange`）では、手数料の参照先（`fills.fee_schedule_id`）だけが別の取引所になり、約定そのものは実行の取引所で記録する。
- 年別の税務集計（`v_tax_yearly_moving_avg`）は、実行・取引所・銘柄・年で集計する。

---

## 11. 採用候補クレート

| 用途 | クレート | 理由 |
|---|---|---|
| 10 進数 | `rust_decimal` | 金額の誤差防止 |
| SQLite | `rusqlite`（`bundled`） | 同期 API で単純。SQLite を同梱しビルド環境に依存しない |
| HTTP | `reqwest`（`blocking`、`rustls-tls`） | 同期で使える。OpenSSL に依存しない |
| シリアライズ | `serde`、`serde_json`、`toml` | API 応答・設定・JSON 列・手入力ファイル |
| CLI | `clap`（`derive`） | サブコマンドの定義 |
| 日時 | `chrono` | JST 換算と日付の表示 |
| エラー | `thiserror`（lib）、`anyhow`（main） | ライブラリは型付きエラー、CLI は簡潔に |
| ログ | `tracing`、`tracing-subscriber` | 秘密情報を出さないよう、出力項目を明示的に選ぶ（未導入。デモ執行（#12）は進捗と見送りを標準エラー出力に出すだけで足りたため。常駐の監視が必要になったら導入する） |
| CSV | `csv` | ローソク足の取り込みと結果の出力 |

**同期処理にする理由**: 判断は日足〜時間足で、1 回の tick で行う通信は数回。並行処理の利点が小さく、非同期ランタイムは依存とデバッグの負担を増やす。
将来 WebSocket で板を常時購読する必要が出た場合に再検討する。

依存クレートは最小限にとどめ、追加時は PR で理由を書く（サプライチェーン対策）。

---

## 12. 設定・CLI・テスト

### 12.1 設定ファイル

- `config.example.toml` をリポジトリに置き、実際の設定は `config.local.toml`（`.gitignore` 済み）に書く。
- デモ段階の設定に秘密情報は含まれない。

```toml
db_path = "data/crypto-analyzer.db"

[exec_model.bitbank]
default_half_spread_rate = "0.0005"
default_slippage_rate = "0.0005"
delist_slippage_rate = "0.02"     # 廃止発表後の売却に使う滑り率
```

### 12.2 手入力の条件ファイル

手数料・送金手数料・上場状態の変化・利回りサービスの条件・銘柄リスト・市場イベントは、`catalog/` 以下の TOML に書いて `catalog import` で取り込む。
公開情報だけを書くファイルなのでリポジトリで管理し、変更履歴を git に残す。

```toml
# catalog/bitbank.toml（例。値は公式情報で確認して記入する）
[[fee_schedules]]
effective_from = "2024-01-01T00:00:00+09:00"
maker_rate = "..."
taker_rate = "..."
source_url = "https://..."

[[instrument_events]]
pair = "xxx_jpy"
kind = "delist_announced"
ts = "..."
effective_at = "..."
source_url = "https://..."
```

### 12.3 CLI（案）

| コマンド | 内容 | Issue |
|---|---|---|
| `db init` | スキーマ適用 | #3 |
| `catalog import <file>` | 手入力の条件ファイルを取り込み | #3 |
| `fetch --exchange --pair --interval --from --to` | 公開 API からローソク足を取得・保存 | #3 |
| `import-csv --exchange --pair --interval <file>` | CSV からローソク足を取り込み | #3 |
| `backtest --strategy --params --watchlist --exchange [--fee-exchange] [--scenario]` | 1 回のバックテスト | #3 / #4 |
| `grid --config <file> [--out <csv>]` | パラメータ総当たり（`[grid]` の候補値の全組み合わせを、`[split]` の探索用・確認用の期間で実行。親の実行に紐づける） | #4 |
| `report --run <id>` | 実行要約と比較基準との差、イベント期間の切り分けを表示。総当たりの親の実行なら組み合わせの一覧 | #3 / #4 |
| `compare --run <id> --run <id> [--peers-of <id>] [--rule-peers-of <id>] [--out <csv>] [--haircut] [--unprotected-haircut]` | 複数の実行を並べて比較（取引所・手数料体系の比較、利確分の移し先の比較、予定イベント・異常な値動きのルールの有無の比較、取引所破綻を仮定した評価額） | #5 / #6 / #14 |
| `export --run <id> --table <名前>` | CSV 出力 | #3 |
| `paper --config <file> [--until] [--max-ticks] [--settle-secs] [--retries] [--retry-secs] [--snapshot-levels]` | デモ運用（§6.1） | #12 |
| `book-stats --exchange --pair [--notional]` | 記録した板の集計（半スプレッド率・滑り率） | #12 |
| `backtest --config a.toml --config b.toml ...` / `paper --config ... --config ...` | 複数パターンを並べて実行（§6.2） | #19 |
| `risk [--run <id> ...] [--children-of <id>] [--window-days N] [--as-of 時刻] [--bucket-by 指標] [--levels a,b] [--sort 順] [--out csv]` | 損益とリスクで並べる（リスク区分は利用者の閾値） | #19 |

### 12.4 本番移行時の安全装置（将来）

デモ段階では実装しないが、構造上の置き場所を決めておく。

- `OrderGuard`: `LiveExecutor` を包むデコレータ。1 回あたり・1 日あたりの発注額上限を **コード内の定数** で持ち、超える注文は拒否して通知する。設定ファイルでは緩められない。
- API キーは環境変数または OS の資格情報ストアから読み、`config` 構造体には保持しない。`Debug` 出力にも出ない型で包む。
- 出金権限を持つキーを前提とするコードは書かない（移送は通知 → 手動）。

### 12.5 テスト

- **ネットワークを使わない**。取引所の応答は記録済み JSON（`tests/fixtures/`）でパーサを検証する。実通信の確認は手動で行う。
- 単体テスト: 移動平均法、手数料、数量の丸め、約定価格モデル、移送ポリシー、時点ごとの条件参照（適用期間の境界）。
- 戦略テスト: 合成したローソク足で、乗り換え・待機・`blocked` の判定を確認する。
- 結合テスト:
  - 「BTC を保有し続ける」戦略の評価額が、比較基準 `hold:BTC` と一致する（実行ループ・約定・記録の整合性）。
  - 手数料の改定日をまたぐ実行で、改定前後の約定に別の `fee_schedule_id` が使われる。
  - 廃止発表後は対象銘柄から外れ、保有していれば売却される。
- 未来データ遮断のテスト: 判断時刻より後の足・後の廃止発表・後の手数料改定・日程公表前の予定イベント・予定外のイベントが判断に影響しないことを確認する。
- イベントルールのテスト: 予定イベントの前後で見送りになる、異常な値動きの検出がその時点までの足だけで判定される。
- テスト用 DB はメモリ上（`:memory:`）で作る。

---

## 13. 市場イベントと異常な値動き

米国の雇用統計・FOMC・大統領令などの前後は、相場が感情的に動きやすい。
この期間を**成績から除外することはしない**。実際に運用すればその損益は発生し、
予定外のイベントを後から除外すると判断時点より後の情報を使うことになるため。
代わりに、次の 3 つの方法で扱う。

| 方法 | 目的 | 使うデータ | 判断時点より後の情報 |
|---|---|---|---|
| A. 記録と切り分け | イベント期間を除いたときの戦略の実力を見る | 予定・予定外の両方 | 分析のみに使い、売買判断には使わない |
| B. 予定イベントのルール | 乱れやすい期間の売買を避ける効果を検証する | 予定イベントのうち、日程が公表済みのもの | 使わない |
| C. 異常な値動きの検出 | 予定外の急変時に判断を見送る効果を検証する | その時点までに確定した足のみ | 使わない |

### 13.1 A. 記録と切り分け

- イベントは `market_events` に手入力で登録する（§12.2）。分析で「イベント期間」とみなす範囲を `window_from`〜`window_to` に持つ。
- `v_daily_pnl_events` で日ごとにイベント期間との重なりを付け、`v_event_pnl_split` で「イベント期間を含む日」と「含まない日」の損益を分けて集計する。
- `report` では、通常の成績（除外しない）と切り分けを**並べて**表示する。切り分けた数字だけを成績として扱わない。
- 予定外のイベントは発生後に登録するため、この分析にだけ使う。
- `report` の切り分けは `report::events::event_split` で求める（#14）。`v_event_pnl_split` と同じ定義（JST の日付ごとにその日最後の評価額の前日との差、日と `[window_from, window_to)` が重なればイベント期間を含む日）だが、ビューは REAL で集計するため、保存した 10 進文字列を `Decimal` で読み直して計算する。市場イベントが 1 件も登録されていなければ表示しない。

### 13.2 B. 予定イベントのルール

設定（`runs.event_rule_json`）:

```json
{
  "categories": ["us_nfp", "fomc", "us_cpi"],
  "pre_hours": 12,
  "post_hours": 12,
  "mode": "no_trade"
}
```

| `mode` | 動作 |
|---|---|
| `no_trade` | 判断時刻がイベントの前後 `pre_hours`〜`post_hours` に入っていれば、売買を見送る（`decisions.action = 'skipped_event'`。戦略の `decide` も `OrderPlanner` も呼ばない、§6） |
| `exclude_from_signal` | 売買は行うが、イベント前後に重なる足を指標の計算から外す |

- 使えるのは `schedule_type = 'scheduled'` かつ `known_at <= 判断時刻` のイベントだけ（`Catalog::scheduled_events_known_at`）。
- 日足で判断する場合、`exclude_from_signal` は該当日の足をまるごと外すことになる。足の欠落が騰落率の計算に与える影響は戦略側で扱う（例: 欠けた日を飛ばして N 本を数える）。
- 同じ戦略で「ルールあり」と「ルールなし」の run を並べて比較する（`compare --rule-peers-of <id>`。ルール以外の条件（足の間隔を含む）がすべて同じ実行を並べる。`--peers-of` は逆に、ルールが同じ実行だけを並べる）。
- 廃止に伴う強制売却（§7.2）は、このルールより優先する。

実装（#14）:

- 実行設定の `[event_rule]` で指定する（`categories`・`pre_hours`・`post_hours` は必須、`mode` の既定は `no_trade`）。`categories` は 1 つ以上、`pre_hours` と `post_hours` の少なくとも一方を 1 以上にする。
- 前後の範囲は閉区間 `[ts − pre_hours, ts + post_hours]`。`no_trade` は判断時刻がこの範囲に入れば見送る。見送りの `decisions.scores_json` には、根拠にしたイベント（ID・カテゴリ・名前・時刻）を記録する。
- `exclude_from_signal` は、足 `[開始, 確定)` が範囲（閉区間）と重なれば指標から外す（開始時刻が範囲の上限と同じ足は外し、確定時刻が範囲の下限と同じ足は残す）。戦略が使うのは最新の `warmup_bars` 本までなので、末尾から数えて範囲外の足がその本数そろうまでを `MarketView` に渡す（長い履歴を毎回すべて調べない）。外した足の本数は `decisions.reason` に書く（BTC の足で数える）。対象銘柄の判定（判断に必要な本数があるか）は、外す前の足で行う。
- 比較基準（ベンチマーク）にはルールを当てない（ルールの効果を比べる基準のため）。
- 足の読み込み範囲（バックテストの初期読込、デモの取り直し）は、戦略の必要本数・異常な値動きの検出の必要本数（`lookback + 2`）・外した足を補う本数のうち最も多いものに合わせる（`history_from`。外した足の分は、足の時刻と範囲だけから求める）。ルールがなければ従来どおり。
  足が欠けていて本数が足りなければ、実際の足の本数で数え直して範囲を広げる。バックテストでは DB にある古い足を遡って足し、デモでは取得する範囲を倍ずつ広げて取り直す（3 回まで。古い足が増えなければやめる）。それでも足りない場合、デモでは BTC の足が足りなければ通常の判断だけを見送り、`decisions.action = 'skipped_data'` として記録する（取得を広げても長い欠けの先の足に届かない場合を含む）。判断時刻の処理は進めるので、廃止に伴う売却・残高の記録は行い、移送のための買いは出さない（予定イベントのルールと同じ扱い）。どちらでも足りない銘柄は購入対象にしない（`tradable`）。足りないまま戦略に判断させない。
- ルールに該当する判断時刻は、どの経路（廃止に伴う売却を含む）でも、移送のための買いを出さない（保有中の BTC の移送は行う）。
- 実行の開始時に、`market_events` の全件を `run_market_events` に写し、その要約値を `runs.market_events_digest` に記録する。売買ルールの判断と成績の切り分け（`report`、`v_daily_pnl_events`・`v_event_pnl_split`）は、この写しを使う。後から `market_events` を直しても、記録済みの実行の判断・切り分けは変わらない。直したイベントを使うには新しく実行する（新しい写しが保存される）。
- `compare --rule-peers-of`・`--peers-of` は、写しの要約値が同じ（同じ版のイベントを使った）実行だけを並べる。
- 写しの各イベントには `known_at` も残すので、売買ルールが「その時点で日程が分かっていたイベントだけを使う」判定も写しから再現できる。イベントをいつ登録したか（取り込みの時刻）は判断に使わない。

### 13.3 C. 異常な値動きの検出

設定（`runs.anomaly_rule_json`）:

```json
{
  "lookback": 30,
  "multiplier": 3.0,
  "action": "skip_once"
}
```

- 判断時刻の直前に確定した足の変化率の絶対値が、その前 `lookback` 本の変化率の絶対値の平均の `multiplier` 倍を超えたら「異常」とする。
- 判定には判断時刻までに確定した足だけを使う。
- `skip_once` では、その tick の売買を見送る（`decisions.action = 'skipped_anomaly'`）。戦略の `decide` も `OrderPlanner` も呼ばない（§6）。検出した値は `decisions.scores_json` に記録する。
- 廃止に伴う強制売却（§7.2）は、このルールより優先する。
- B と同様に、ルールの有無で run を並べて比較する。

実装（#14）:

- 実行設定の `[anomaly_rule]` で指定する（`lookback` は 1 以上、`multiplier` は 0 より大きい 10 進文字列、`action` は `skip_once` だけ）。
- 調べる銘柄は、その判断時刻の購入対象と、売却可能な保有銘柄。どれか 1 つでも異常なら見送り、異常だった銘柄ごとに変化率と過去の平均を `scores_json` に記録する。
- 変化率は前の足の終値に対する比。足が `lookback + 2` 本に満たない、終値が 0 以下の足がある、過去の平均が 0（値動きがない）場合は判定しない。
- 予定イベントのルールと両方を使う場合は、予定イベントを先に調べる。

### 13.4 注意

- B・C のルールは「相場の乱れを避けると成績が良くなるか」を検証するためのものであり、効果があるかどうかは結果を見て判断する。
- パラメータ（`pre_hours`、`multiplier` など）も過剰適合の対象になる。探索用と確認用の期間を分けて評価する（#4）。

---

## 14. 実装の段階

| 段階 | 範囲 | Issue |
|---|---|---|
| 1 | スキーマ v1 の適用、catalog の取り込み、bitbank のローソク足取得、バックテスト基盤、比較基準、要約・CSV 出力 | #3 |
| 2 | モメンタム・ローテーション、パラメータ総当たり、探索用・確認用の分離 | #4 |
| 3 | 板を使ったデモ執行 | #12 |
| 4 | 利回りサービス（ステーキング・貸出。条件の履歴、ロック期間・途中解約、報酬・貸借料と税務記録、利確分の移し先としての貸出） | #5 |
| 5 | 他の取引所の `CandleSource` と手数料データ、取引所間の比較 | #6 |
| 6 | 市場イベントの切り分け（A）、予定イベントのルール（B）、異常な値動きの検出（C） | #14 |
| 7 | ストレスシナリオの拡充（#15）、本番移行の検討（後続） | #15 |
| 8 | 逆張り（平均回帰）戦略、複数パターンのリスク別比較（並行デモ） | #19 |
| 9 | 積立専用モデル（期間ごとの入金、期間内の購入時期の規則、入金を考えた損益率、税額の見込み） | #22 |

段階 1 から、スキーマと trait は取引所・条件の履歴・廃止・利回りサービスを表せる形にしておく。実装していない機能は、該当する設定が与えられたらエラーにする（黙って無視しない）。

---

## 15. 未決事項（実装時に確認）

| 項目 | 影響 | 確認先 |
|---|---|---|
| bitbank API の現行仕様（エンドポイント、レート制限、取得可能期間） | `market_data::bitbank` | 公式ドキュメント |
| GMOコイン公開 API の呼び出し上限（Public REST API は公式ドキュメントに記載なし）。確認済み: `/public/v1/klines` の銘柄・間隔・`date` の形式、日単位は 20210415 以降、日単位・年単位とも朝 6 時（JST）切り替え（実際の応答で確認。ドキュメントの応答例とは異なる）、日足は朝 6 時始まり、定期メンテナンス中は足が欠ける | `market_data::gmo`（リクエストの間隔を空ける。区切りの変更に備えて前後 1 単位を余分に要求する） | 公式への問い合わせ／運用で様子を見る |
| GMOコインの取引所（板取引）の手数料率の改定履歴、送金手数料（現在の手数料率・最小注文数量・数量の刻みは `GET /public/v1/symbols` で確認できる） | `fee_schedules` / `withdrawal_fees` / `instruments` | 公式の手数料ページ・お知らせ、取引ルール API |
| 廃止された銘柄の過去ローソク足を取得できるか | 生存者バイアス対策 | 公式ドキュメント／実際の応答 |
| 日足の区切りが UTC か JST か | 判断時刻・日次集計 | 公式ドキュメント／実データ |
| 手数料率と徴収通貨、BTC 送金手数料、過去の改定履歴 | `fee_schedules` / `withdrawal_fees` | 公式の手数料ページ・お知らせ |
| 板取引の対象銘柄、最小注文数量、数量・価格の刻み | `instruments`、`OrderPlanner` | 公式ドキュメント |
| 過去の取扱廃止の告知（日時・換金価格） | `instrument_events` | 公式のお知らせ |
| bitbank の貸出・ステーキングにあたるサービスの有無と条件（対象銘柄、期間、料率、途中解約、破綻時の保全の扱い） | `yield_programs` | 公式サイト・利用規約 |
| ステーキング報酬・貸借料、途中解約手数料、BTC で支払う送金手数料、資産毀損の税務上の扱い | `cost_basis_events` の記録方法 | 国税庁の資料・税理士 |
| 欠損した足（取引停止など）の扱い | 騰落率の計算 | 実データを見て決める |
| バックテストの半スプレッド・滑りの初期値 | 成績の信頼性 | デモ運用で記録した板から推定（`book-stats`、#12） |
| 足の確定直後に取得した足が確定値か（取得が早すぎると形成中の値を確定値として扱うおそれ） | デモの判断 | 運用で `--settle-secs` を調整する |
| 市場イベントの登録元と、カテゴリごとの既定のイベント期間 | `market_events` | 経済指標カレンダーなど。登録の手間との兼ね合いで決める |
