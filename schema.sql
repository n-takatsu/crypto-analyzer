-- crypto-analyzer データベーススキーマ v2
--
-- 規約
--   * 時刻はすべて UTC の UNIX ミリ秒（INTEGER）。日次集計は JST（+9h）に換算する。
--   * 価格・数量・金額・料率は TEXT（10進文字列）で保存する。Rust 側は rust_decimal で扱い、
--     浮動小数点の誤差を税務計算に持ち込まない。ビューでは REAL に変換して表示用に使う。
--   * 適用期間を持つデータは [effective_from, effective_to) の半開区間。effective_to が NULL なら現在も有効。
--   * 接続時に PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; を設定する。
--     閲覧ツール（Datasette 等）は読み取り専用で開く。
--
-- バージョンと移行
--   * v0 はどの環境にも適用していないため、v1 を最初に適用するバージョンとする（v0 からの移行手順はない）。
--     v0 で作ったデータベースがあれば削除して作り直す。
--   * このファイルは新規作成用で、常に最新のスキーマ全体を書く。CREATE TABLE IF NOT EXISTS は既存テーブルの
--     定義を変えないので、既存のデータベースは schema_version を見て migrations/ の移行 SQL を順に当てる（#28）。
--     このファイルを変えたら、同じ変更の移行 SQL を migrations/ に足し、末尾の記録するバージョンを上げること
--     （手順は migrations/README.md。v1 ＋ 移行 SQL と一致しなければ cargo test が失敗する）。
--   * 全体を 1 つのトランザクションで適用し、schema_version への記録は最後に行う。
--   * 適用する側は、文が 1 つでも失敗したらその時点で実行を止め、COMMIT を実行せずにロールバックすること。
--     エラー後も後続の文を実行し続けると、末尾の COMMIT が不完全なスキーマを確定させ、schema_version に
--     v1 が記録されてしまう。sqlite3 コマンドで手動適用する場合は -bail を付ける（docs/architecture.md §10.1）。
--     この条件を守れば、途中で失敗・中断しても何も残らない。
--
-- 実行（run）と取引所
--   * 1 つの実行は 1 つの取引所で動く（runs.exchange）。実行に属する記録（注文・約定・取得単価・
--     利回りサービス・移送・シナリオ）は (run_id, exchange) の外部キーで、実行の取引所と一致することを強制する。
--
-- v0 からの主な変更
--   * 取引所の次元を追加（exchanges、各テーブルの exchange 列）
--   * 手数料・送金手数料・利回りサービス（ステーキング・貸出）の条件を適用期間つきの履歴データ化
--   * 銘柄の上場・廃止などの履歴（instrument_events）と、銘柄リスト（watchlists）
--   * 比較基準を複数化（benchmarks / benchmark_snapshots）
--   * 利回りサービス（yield_events / income_events）とストレスシナリオ（scenario_events）
--   * 市場イベント（market_events）と、イベント期間の切り分け・売買見送りルール

-- PRAGMA はトランザクションの中では変更できないため、BEGIN より前に置く。
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

BEGIN;

CREATE TABLE IF NOT EXISTS schema_version (
    version     INTEGER PRIMARY KEY,
    applied_at  INTEGER NOT NULL
);

---------------------------------------------------------------------------
-- マスタ
---------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS exchanges (
    exchange    TEXT PRIMARY KEY,               -- 例: 'bitbank'
    name        TEXT NOT NULL,
    note        TEXT
);

CREATE TABLE IF NOT EXISTS assets (
    asset       TEXT PRIMARY KEY,               -- 例: 'BTC'
    name        TEXT,
    note        TEXT
);

-- 取引所ごとの売買ペア（板取引のある JPY 建てペア）。
-- 上場・廃止の状態はここに持たず、instrument_events の履歴から時点ごとに判定する。
CREATE TABLE IF NOT EXISTS instruments (
    exchange        TEXT NOT NULL REFERENCES exchanges(exchange),
    pair            TEXT NOT NULL,              -- 例: 'btc_jpy'（取引所の表記）
    base            TEXT NOT NULL REFERENCES assets(asset),
    quote           TEXT NOT NULL DEFAULT 'JPY',
    min_order_qty   TEXT,                       -- 最小注文数量（公式情報で要確認）
    qty_step        TEXT,                       -- 数量の刻み
    price_step      TEXT,                       -- 価格の刻み
    note            TEXT,
    PRIMARY KEY (exchange, pair)
);

-- 銘柄の状態変化の履歴。発表情報は API で取れないことが多いため手入力を前提とする。
-- 廃止された銘柄も削除しない（生存者バイアスの防止）。
CREATE TABLE IF NOT EXISTS instrument_events (
    event_id        INTEGER PRIMARY KEY,
    exchange        TEXT NOT NULL,
    pair            TEXT NOT NULL,
    ts              INTEGER NOT NULL,           -- 事象の発生（発表）時刻
    kind            TEXT NOT NULL CHECK (kind IN (
                        'listed',               -- 取扱開始
                        'delist_announced',     -- 廃止発表（effective_at に廃止予定日時）
                        'trading_halted',       -- 取引停止
                        'trading_resumed',      -- 取引再開
                        'delisted',             -- 取扱廃止
                        'forced_conversion'     -- 残高の強制換金（price に換金価格）
                    )),
    effective_at    INTEGER,                    -- 発表の場合の実施予定時刻
    price           TEXT,                       -- 強制換金価格など
    source_url      TEXT,                       -- 公式告知
    note            TEXT,
    FOREIGN KEY (exchange, pair) REFERENCES instruments(exchange, pair)
);
CREATE INDEX IF NOT EXISTS idx_instrument_events ON instrument_events (exchange, pair, ts);

---------------------------------------------------------------------------
-- 条件の履歴（手数料・送金手数料・利回りサービス）
---------------------------------------------------------------------------

-- 売買手数料。pair が NULL ならその取引所の全ペアに適用（個別指定が優先）。
CREATE TABLE IF NOT EXISTS fee_schedules (
    fee_schedule_id INTEGER PRIMARY KEY,
    exchange        TEXT NOT NULL REFERENCES exchanges(exchange),
    pair            TEXT,
    effective_from  INTEGER NOT NULL,
    effective_to    INTEGER,
    maker_rate      TEXT NOT NULL,              -- 負ならリベート
    taker_rate      TEXT NOT NULL,
    fee_currency    TEXT NOT NULL DEFAULT 'JPY',
    source_url      TEXT,
    note            TEXT,
    CHECK (effective_to IS NULL OR effective_to > effective_from)
);
CREATE INDEX IF NOT EXISTS idx_fee_schedules ON fee_schedules (exchange, pair, effective_from);

-- 公開 API で手数料を確かめた記録と、確かめられていない期間（#47）。fee_schedules とは別のテーブルにする
-- （確かめた時刻が変わるたびに、再開時の条件の比較 conditions_digest が変わらないように）。
-- 取引所・ペアごとに、最後に確かめた時刻と、そのとき有効で値が一致した fee_schedules の行。
CREATE TABLE IF NOT EXISTS fee_checks (
    exchange        TEXT NOT NULL REFERENCES exchanges(exchange),
    pair            TEXT NOT NULL,
    fee_schedule_id INTEGER NOT NULL REFERENCES fee_schedules(fee_schedule_id),
    checked_at      INTEGER NOT NULL,           -- 最後に確かめた時刻（UTC ms）
    -- 確かめた料率。条件ファイルで行の料率を同じ ID のまま直したときは、前の照合を当てにしない
    maker_rate      TEXT NOT NULL,
    taker_rate      TEXT NOT NULL,
    PRIMARY KEY (exchange, pair)
);

-- 手数料を確かめられていない期間。
--   changed:   公開 API の値が登録済みの行と違った。前に確かめた時刻（なければその行の適用開始）から
--              今回確かめた時刻までのどこかで改定された。この期間にかかるバックテストは止める。
--              記録した後に足した行のうち、期間の中に適用開始があり、その時点で fee_at が選ぶ行
--              （ペア個別の行。ペア個別の行がなければ取引所全体の行）があると、止めなくなる（改定日を補ったとみなす）。
--   unchecked: 前に確かめてから、しきい値より長く確かめていなかった（値は同じ）。その間に改定されて
--              元の値へ戻った場合は検出できないため、記録して知らせるだけにする（バックテストは止めない）。
CREATE TABLE IF NOT EXISTS fee_unverified_periods (
    period_id       INTEGER PRIMARY KEY,
    exchange        TEXT NOT NULL REFERENCES exchanges(exchange),
    pair            TEXT NOT NULL,
    kind            TEXT NOT NULL CHECK (kind IN ('changed', 'unchecked')),
    period_from     INTEGER NOT NULL,
    period_to       INTEGER NOT NULL,           -- 含まない（今回確かめた時刻）
    detected_at     INTEGER NOT NULL,
    old_maker_rate  TEXT,                       -- changed のときの、登録済みの値と公開 API の値
    old_taker_rate  TEXT,
    new_maker_rate  TEXT,
    new_taker_rate  TEXT,
    -- 記録した時点の fee_schedules の ID の最大値。これより後に足された行だけを、改定日を補った行とみなす
    -- （記録した時点ですでにあった行で、期間を補ったことにしない）
    max_fee_schedule_id INTEGER NOT NULL,
    -- 記録した時点で、期間の始まり（period_from）に当てていた行の料率（行がなければ NULL）。
    -- 期間の始まりに当てる行の料率がこれと違ってきたら、利用者が直したとみなす
    start_maker_rate TEXT,
    start_taker_rate TEXT,
    CHECK (period_to > period_from)
);
CREATE INDEX IF NOT EXISTS idx_fee_unverified_periods ON fee_unverified_periods (exchange, pair, period_from);

-- 暗号資産の送金手数料
CREATE TABLE IF NOT EXISTS withdrawal_fees (
    withdrawal_fee_id   INTEGER PRIMARY KEY,
    exchange            TEXT NOT NULL REFERENCES exchanges(exchange),
    asset               TEXT NOT NULL REFERENCES assets(asset),
    effective_from      INTEGER NOT NULL,
    effective_to        INTEGER,
    fee_qty             TEXT NOT NULL,
    source_url          TEXT,
    note                TEXT,
    CHECK (effective_to IS NULL OR effective_to > effective_from)
);
CREATE INDEX IF NOT EXISTS idx_withdrawal_fees ON withdrawal_fees (exchange, asset, effective_from);

-- 利回りサービス（ステーキング・貸出）の条件。過去の条件は手入力を前提とする。
--   * 貸出（lending）は取引所への貸付であり、取引所の破綻時に分別管理で保全されない可能性がある。
--     protected_on_default でその区別を持ち、ストレスシナリオ（取引所内資産の毀損）に使う。
CREATE TABLE IF NOT EXISTS yield_programs (
    yield_program_id        INTEGER PRIMARY KEY,
    exchange                TEXT NOT NULL REFERENCES exchanges(exchange),
    asset                   TEXT NOT NULL REFERENCES assets(asset),
    kind                    TEXT NOT NULL CHECK (kind IN ('staking', 'lending')),
    name                    TEXT,                       -- 取引所でのサービス名・プラン名
    effective_from          INTEGER NOT NULL,
    effective_to            INTEGER,
    annual_rate             TEXT NOT NULL,              -- 年率（取引所の手数料控除後の受取ベース）
    lock_days               INTEGER NOT NULL DEFAULT 0, -- 開始後に売れない期間（ステーキングのロックアップ・貸出期間）
    unbonding_days          INTEGER NOT NULL DEFAULT 0, -- 解除申請から売れるまでの期間
    early_exit              TEXT NOT NULL DEFAULT 'none'
                            CHECK (early_exit IN ('none', 'allowed', 'with_fee')), -- 期間中の途中解約
    early_exit_fee_rate     TEXT,                       -- 途中解約の手数料率（数量に対する比率）
    payout_interval_days    INTEGER NOT NULL DEFAULT 1, -- 報酬・貸借料の付与間隔（満期一括なら lock_days と同じ）
    min_qty                 TEXT,
    protected_on_default    INTEGER NOT NULL CHECK (protected_on_default IN (0, 1)), -- 取引所破綻時に分別管理で保全されるか
    source_url              TEXT,
    note                    TEXT,
    CHECK (effective_to IS NULL OR effective_to > effective_from),
    CHECK (early_exit <> 'with_fee' OR early_exit_fee_rate IS NOT NULL)
);
CREATE INDEX IF NOT EXISTS idx_yield_programs ON yield_programs (exchange, asset, kind, effective_from);

---------------------------------------------------------------------------
-- 市場イベント
---------------------------------------------------------------------------

-- 経済指標の発表・政策・要人の発言など、相場が乱れやすいイベント。手入力を前提とする。
--   * 予定されたイベント（scheduled）は、日程が公表された時刻 known_at 以降の判断でだけ使える。
--   * 予定外のイベント（unscheduled）は発生後にしか分からないため、売買ルールには使わず、
--     成績の切り分け（分析）にだけ使う。
CREATE TABLE IF NOT EXISTS market_events (
    market_event_id INTEGER PRIMARY KEY,
    ts              INTEGER NOT NULL,           -- 発表・発生時刻
    schedule_type   TEXT NOT NULL CHECK (schedule_type IN ('scheduled', 'unscheduled')),
    category        TEXT NOT NULL,              -- 例: 'us_nfp'（米雇用統計）, 'fomc', 'us_cpi', 'executive_order', 'other'
    title           TEXT NOT NULL,
    region          TEXT,                       -- 例: 'US', 'JP'
    known_at        INTEGER,                    -- 日程が公表された時刻（scheduled のみ。NULL なら売買ルールに使わない）
    window_from     INTEGER NOT NULL,           -- 分析で「イベント期間」とみなす範囲 [window_from, window_to)
    window_to       INTEGER NOT NULL,
    source_url      TEXT,
    note            TEXT,
    CHECK (window_to > window_from),
    CHECK (schedule_type = 'scheduled' OR known_at IS NULL)
);
CREATE INDEX IF NOT EXISTS idx_market_events_ts ON market_events (ts);
CREATE INDEX IF NOT EXISTS idx_market_events_window ON market_events (window_from, window_to);

---------------------------------------------------------------------------
-- 銘柄リスト
---------------------------------------------------------------------------

-- 検証対象の銘柄リスト。どの銘柄を入れるかは利用者が判断して登録する。
CREATE TABLE IF NOT EXISTS watchlists (
    watchlist_id    INTEGER PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE,
    note            TEXT,
    created_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS watchlist_members (
    watchlist_id    INTEGER NOT NULL REFERENCES watchlists(watchlist_id),
    asset           TEXT NOT NULL REFERENCES assets(asset),
    added_at        INTEGER NOT NULL,
    removed_at      INTEGER,
    reason          TEXT,                       -- 追加・除外の理由
    PRIMARY KEY (watchlist_id, asset, added_at)
);

---------------------------------------------------------------------------
-- 市場データ
---------------------------------------------------------------------------

-- ローソク足（取得し直しても主キーで重複しない）
CREATE TABLE IF NOT EXISTS candles (
    exchange    TEXT    NOT NULL,
    pair        TEXT    NOT NULL,
    interval    TEXT    NOT NULL,               -- '1min', '1hour', '1day' など
    open_time   INTEGER NOT NULL,               -- UTC ms
    open        TEXT    NOT NULL,
    high        TEXT    NOT NULL,
    low         TEXT    NOT NULL,
    close       TEXT    NOT NULL,
    volume      TEXT    NOT NULL,
    source      TEXT    NOT NULL,               -- 'bitbank_public', 'csv' など
    fetched_at  INTEGER NOT NULL,
    PRIMARY KEY (exchange, pair, interval, open_time),
    FOREIGN KEY (exchange, pair) REFERENCES instruments(exchange, pair)
) WITHOUT ROWID;

-- 約定瞬間の板（板の全履歴は保存しない）
CREATE TABLE IF NOT EXISTS book_snapshots (
    snapshot_id INTEGER PRIMARY KEY,
    exchange    TEXT NOT NULL,
    pair        TEXT NOT NULL,
    ts          INTEGER NOT NULL,
    bids_json   TEXT NOT NULL,                  -- [[price, qty], ...] 上位N段
    asks_json   TEXT NOT NULL,
    FOREIGN KEY (exchange, pair) REFERENCES instruments(exchange, pair)
);

---------------------------------------------------------------------------
-- 実行単位
---------------------------------------------------------------------------

-- バックテスト／デモ／本番の各実行。パラメータ一式を紐づけて実行同士を比較する。
CREATE TABLE IF NOT EXISTS runs (
    run_id              INTEGER PRIMARY KEY,
    mode                TEXT NOT NULL CHECK (mode IN ('backtest', 'paper', 'live')),
    exchange            TEXT NOT NULL REFERENCES exchanges(exchange), -- 価格データと執行の取引所
    watchlist_id        INTEGER REFERENCES watchlists(watchlist_id),
    strategy            TEXT NOT NULL,          -- 例: 'momentum_rotation'
    params_json         TEXT NOT NULL,          -- 戦略パラメータ
    -- 手数料の当て方:
    --   'historical' … fee_exchange の各時点で有効だった fee_schedules を使う
    --   'fixed'      … fee_override_json の料率を全期間に使う
    fee_mode            TEXT NOT NULL DEFAULT 'historical' CHECK (fee_mode IN ('historical', 'fixed')),
    fee_exchange        TEXT REFERENCES exchanges(exchange), -- NULL なら exchange と同じ。別取引所の手数料での仮定比較に使う
    fee_override_json   TEXT,
    exec_model_json     TEXT NOT NULL,          -- 半スプレッド率・滑り率などの約定モデル
    sweep_json          TEXT,                   -- 利確分の BTC 移送の設定。NULL なら移送しない
    yield_json          TEXT,                   -- 利回りサービス（ステーキング・貸出）の利用設定。NULL なら使わない
    scenario_json       TEXT,                   -- ストレスシナリオ（廃止時の換金割引率など）。NULL なら通常
    deposits_json       TEXT,                   -- 日付と額を指定した入金の予定（#109。[{"at": UTC ms, "jpy": 額}] の時刻の順）。NULL なら予定の入金はない
    event_rule_json     TEXT,                   -- 予定イベント前後の売買見送り・指標除外ルール。NULL なら使わない
    anomaly_rule_json   TEXT,                   -- 異常な値動きの検出ルール。NULL なら使わない
    market_events_digest TEXT,                  -- 実行で使った市場イベントの写し（run_market_events）の要約値。イベントがなければ NULL
    tax_json            TEXT,                   -- 税額の見込みに使う税率（利用者が設定、#22）。NULL なら見込みを出さない
    conditions_digest   TEXT,                   -- 実行の開始時の条件（手数料・送金手数料・利回りサービス・銘柄と上場廃止の記録・銘柄リスト）の要約値（#17。再開時の照合に使う）
    failure_reason      TEXT,                   -- status が failed になった理由（#17）。再開すると消す（再開の履歴 run_resumes に残す）
    initial_jpy         TEXT NOT NULL,          -- 元手
    code_version        TEXT,                   -- git のコミットハッシュ
    data_from           INTEGER,                -- 対象期間（UTC ms）
    data_to             INTEGER,
    interval            TEXT NOT NULL,          -- ローソク足の間隔（判断の間隔）。例: '1day', '1hour'
    split_role          TEXT CHECK (split_role IN ('train', 'test')), -- 探索用／確認用。NULL は区別なし
    parent_run_id       INTEGER REFERENCES runs(run_id), -- グリッド探索の親など
    started_at          INTEGER NOT NULL,
    finished_at         INTEGER,
    status              TEXT NOT NULL DEFAULT 'running'
                        CHECK (status IN ('running', 'finished', 'failed', 'aborted')),
    note                TEXT,
    UNIQUE (run_id, exchange)                   -- 子テーブルの (run_id, exchange) 外部キーの参照先
);

-- 実行ごとの比較基準の定義（例: 'hold:BTC', 'hold:ETH', 'equal_weight:<watchlist>'）
CREATE TABLE IF NOT EXISTS benchmarks (
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    benchmark       TEXT NOT NULL,
    definition_json TEXT NOT NULL,
    PRIMARY KEY (run_id, benchmark)
) WITHOUT ROWID;

---------------------------------------------------------------------------
-- 判断と執行
---------------------------------------------------------------------------

-- 判断ログ（毎回の評価結果を、何もしなかった場合も含めて残す）
CREATE TABLE IF NOT EXISTS decisions (
    decision_id     INTEGER PRIMARY KEY,
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    ts              INTEGER NOT NULL,
    held_asset      TEXT,                       -- 判断時の保有銘柄。NULL は JPY 待機
    universe_json   TEXT NOT NULL,              -- その時点で購入対象にできた銘柄
    scores_json     TEXT NOT NULL,              -- 各銘柄の指標値（騰落率など）
    action          TEXT NOT NULL CHECK (action IN (
                        'hold', 'enter', 'switch', 'to_cash',
                        'forced_exit',          -- 廃止発表などによる退出
                        'blocked',              -- 乗り換えたいがロックアップ中などで動けない
                        'sweep',
                        'yield_start',          -- ステーキング・貸出の開始
                        'yield_exit',           -- 解除申請・途中解約
                        'skipped_event',        -- 予定イベント前後のため見送り
                        'skipped_anomaly',      -- 異常な値動きを検出したため見送り
                        'skipped_data',         -- デモで判断に必要な足が足りないため見送り
                        'accumulate'            -- 積立の購入（#22）
                    )),
    target_asset    TEXT,
    reason          TEXT,
    manual_override INTEGER NOT NULL DEFAULT 0 CHECK (manual_override IN (0, 1)) -- 「手動で止めたくなった」記録用
);
CREATE INDEX IF NOT EXISTS idx_decisions_run_ts ON decisions (run_id, ts);

-- 実行で使った市場イベントの写し（実行の開始時に market_events から複製する、#14）。
-- 売買ルールの判断と成績の切り分けは、この写しで再現できる。後から market_events を直しても、記録済みの実行は変わらない。
CREATE TABLE IF NOT EXISTS run_market_events (
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    market_event_id INTEGER NOT NULL,           -- 複製元の market_events の ID（元の行が消えても残す）
    ts              INTEGER NOT NULL,
    schedule_type   TEXT NOT NULL CHECK (schedule_type IN ('scheduled', 'unscheduled')),
    category        TEXT NOT NULL,
    title           TEXT NOT NULL,
    known_at        INTEGER,
    window_from     INTEGER NOT NULL,
    window_to       INTEGER NOT NULL,
    PRIMARY KEY (run_id, market_event_id)
);

-- 注文（本番で取引所の注文IDと対応させるため約定と分ける）
CREATE TABLE IF NOT EXISTS orders (
    order_id            INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    decision_id         INTEGER REFERENCES decisions(decision_id),
    ts                  INTEGER NOT NULL,
    exchange            TEXT NOT NULL,
    pair                TEXT NOT NULL,
    side                TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    order_type          TEXT NOT NULL CHECK (order_type IN ('market', 'limit')),
    requested_qty       TEXT,
    requested_jpy       TEXT,
    limit_price         TEXT,
    exchange_order_id   TEXT,                   -- 本番のみ
    status              TEXT NOT NULL CHECK (status IN ('new', 'partially_filled', 'filled', 'canceled', 'rejected')),
    reject_reason       TEXT,                   -- 最小数量未満・取引停止中など
    UNIQUE (order_id, run_id),                  -- fills の (order_id, run_id) 外部キーの参照先
    FOREIGN KEY (exchange, pair) REFERENCES instruments(exchange, pair),
    FOREIGN KEY (run_id, exchange) REFERENCES runs(run_id, exchange) -- 実行の取引所と一致させる
);
CREATE INDEX IF NOT EXISTS idx_orders_run_ts ON orders (run_id, ts);

-- 約定（仮想・実約定とも）
CREATE TABLE IF NOT EXISTS fills (
    fill_id             INTEGER PRIMARY KEY,
    order_id            INTEGER NOT NULL REFERENCES orders(order_id),
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    ts                  INTEGER NOT NULL,
    exchange            TEXT NOT NULL,
    pair                TEXT NOT NULL,
    side                TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    price               TEXT NOT NULL,
    qty                 TEXT NOT NULL,
    fee_jpy             TEXT NOT NULL,          -- maker リベートは負値
    fee_rate            TEXT NOT NULL,
    fee_schedule_id     INTEGER REFERENCES fee_schedules(fee_schedule_id), -- fee_mode='fixed' なら NULL
    liquidity           TEXT NOT NULL CHECK (liquidity IN ('maker', 'taker')),
    ref_price           TEXT,                   -- 判断時の最良気配または次の足の始値（滑りの基準）
    slippage_jpy        TEXT NOT NULL DEFAULT '0',
    book_snapshot_id    INTEGER REFERENCES book_snapshots(snapshot_id),
    FOREIGN KEY (exchange, pair) REFERENCES instruments(exchange, pair),
    FOREIGN KEY (order_id, run_id) REFERENCES orders(order_id, run_id), -- 注文と同じ実行に属する
    FOREIGN KEY (run_id, exchange) REFERENCES runs(run_id, exchange) -- 実行の取引所と一致させる
);
CREATE INDEX IF NOT EXISTS idx_fills_run_ts ON fills (run_id, ts);

---------------------------------------------------------------------------
-- 利回りサービス・移送・シナリオ
---------------------------------------------------------------------------

-- 利回りサービス（ステーキング・貸出）の開始・解除・満期
CREATE TABLE IF NOT EXISTS yield_events (
    yield_event_id      INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    decision_id         INTEGER REFERENCES decisions(decision_id),
    ts                  INTEGER NOT NULL,
    exchange            TEXT NOT NULL REFERENCES exchanges(exchange),
    asset               TEXT NOT NULL REFERENCES assets(asset),
    yield_program_id    INTEGER NOT NULL REFERENCES yield_programs(yield_program_id),
    kind                TEXT NOT NULL CHECK (kind IN (
                            'start',            -- 開始（ステーキング開始・貸出開始）
                            'exit_request',     -- 解除申請
                            'exit_complete',    -- 解除完了・満期返還（売却可能に戻る）
                            'early_exit'        -- 途中解約（手数料は fee_qty）
                        )),
    qty                 TEXT NOT NULL,
    fee_qty             TEXT NOT NULL DEFAULT '0', -- 途中解約手数料など
    available_at        INTEGER,                -- 売却可能になる時刻（ロック期間・解除待ちの終了）
    FOREIGN KEY (run_id, exchange) REFERENCES runs(run_id, exchange) -- 実行の取引所と一致させる
);
CREATE INDEX IF NOT EXISTS idx_yield_events ON yield_events (run_id, ts);

-- 報酬などの所得（受取時の時価が所得額、かつ取得単価になる）
CREATE TABLE IF NOT EXISTS income_events (
    income_event_id     INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    ts                  INTEGER NOT NULL,
    exchange            TEXT NOT NULL REFERENCES exchanges(exchange),
    asset               TEXT NOT NULL REFERENCES assets(asset),
    kind                TEXT NOT NULL CHECK (kind IN ('staking_reward', 'lending_fee')), -- 報酬・貸借料
    qty                 TEXT NOT NULL,
    unit_price_jpy      TEXT NOT NULL,          -- 受取時の時価
    jpy_value           TEXT NOT NULL,
    yield_program_id    INTEGER REFERENCES yield_programs(yield_program_id),
    FOREIGN KEY (run_id, exchange) REFERENCES runs(run_id, exchange) -- 実行の取引所と一致させる
);
CREATE INDEX IF NOT EXISTS idx_income_events ON income_events (run_id, ts);

-- 利確分の BTC 移送（本番当面は notified → 手動で done）
CREATE TABLE IF NOT EXISTS transfers (
    transfer_id         INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    decision_id         INTEGER REFERENCES decisions(decision_id),
    ts                  INTEGER NOT NULL,
    exchange            TEXT NOT NULL REFERENCES exchanges(exchange),
    asset               TEXT NOT NULL DEFAULT 'BTC' REFERENCES assets(asset),
    qty                 TEXT NOT NULL,          -- 送金額（手数料を含まない）
    fee_qty             TEXT NOT NULL,          -- 送金手数料
    withdrawal_fee_id   INTEGER REFERENCES withdrawal_fees(withdrawal_fee_id),
    destination_label   TEXT NOT NULL,          -- アドレスそのものは保存しない
    status              TEXT NOT NULL CHECK (status IN ('simulated', 'notified', 'done', 'canceled')),
    FOREIGN KEY (run_id, exchange) REFERENCES runs(run_id, exchange) -- 実行の取引所と一致させる
);

-- ストレスシナリオで発生させた損失（廃止時の換金割引、取引所内資産の毀損など）
CREATE TABLE IF NOT EXISTS scenario_events (
    scenario_event_id   INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    ts                  INTEGER NOT NULL,
    kind                TEXT NOT NULL CHECK (kind IN ('delist_haircut', 'exchange_haircut')),
    exchange            TEXT NOT NULL REFERENCES exchanges(exchange),
    asset               TEXT REFERENCES assets(asset), -- NULL は取引所内の全資産
    qty_lost            TEXT,
    jpy_value_lost      TEXT NOT NULL,
    note                TEXT,
    FOREIGN KEY (run_id, exchange) REFERENCES runs(run_id, exchange) -- 実行の取引所と一致させる
);

---------------------------------------------------------------------------
-- 資産・税務
---------------------------------------------------------------------------

-- 移動平均法による取得単価と実現損益（取得・処分の事象ごと）。総平均法は年単位で別途算出する。
CREATE TABLE IF NOT EXISTS cost_basis_events (
    event_id            INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    ts                  INTEGER NOT NULL,
    exchange            TEXT NOT NULL REFERENCES exchanges(exchange),
    asset               TEXT NOT NULL REFERENCES assets(asset),
    kind                TEXT NOT NULL CHECK (kind IN (
                            'buy', 'sell',
                            'staking_reward',       -- 時価で取得
                            'lending_fee',          -- 貸借料。時価で取得（税務上の扱いは要確認）
                            'yield_exit_fee',       -- 途中解約手数料としての減少（税務上の扱いは要確認）
                            'transfer_fee',         -- 送金手数料としての減少（税務上の扱いは要確認）
                            'forced_conversion',    -- 廃止に伴う強制換金（売却として扱う）
                            'loss_writeoff'         -- シナリオ上の毀損（税務上の扱いは要確認）
                        )),
    fill_id             INTEGER REFERENCES fills(fill_id),
    transfer_id         INTEGER REFERENCES transfers(transfer_id),
    income_event_id     INTEGER REFERENCES income_events(income_event_id),
    yield_event_id      INTEGER REFERENCES yield_events(yield_event_id),
    scenario_event_id   INTEGER REFERENCES scenario_events(scenario_event_id),
    qty_change          TEXT NOT NULL,          -- 取得は正、処分は負
    jpy_amount          TEXT NOT NULL,          -- 取得額または処分額（手数料込み）
    qty_after           TEXT NOT NULL,
    avg_cost_after      TEXT NOT NULL,          -- 移動平均の1単位あたり取得単価
    realized_pnl_jpy    TEXT NOT NULL DEFAULT '0',
    FOREIGN KEY (run_id, exchange) REFERENCES runs(run_id, exchange) -- 実行の取引所と一致させる
);
CREATE INDEX IF NOT EXISTS idx_cbe_run_asset_ts ON cost_basis_events (run_id, asset, ts);

-- 残高推移（hot: 取引所内の評価額、cold: 移送済み BTC）
CREATE TABLE IF NOT EXISTS equity_snapshots (
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    ts              INTEGER NOT NULL,
    jpy_balance     TEXT NOT NULL,
    holdings_json   TEXT NOT NULL,              -- 売却可能な保有 {"BTC": "0.01", ...}（端数を含む）
    locked_json     TEXT NOT NULL DEFAULT '{}', -- ステーキング・貸出中、解除待ちの保有 {"BTC": {"staking": "...", "lending": "..."}}
    hot_jpy         TEXT NOT NULL,              -- 取引所内の評価額（利回りサービス中の分を含む）
    unprotected_jpy TEXT NOT NULL DEFAULT '0',  -- hot_jpy のうち取引所破綻時に保全されない分（貸出中など）
    cold_btc        TEXT NOT NULL,              -- 移送済み BTC の累計
    total_jpy       TEXT NOT NULL,              -- hot + cold の評価額
    max_weight      TEXT NOT NULL,              -- 取引所内で最大の1銘柄が占める比率（集中度）
    deposited_jpy   TEXT NOT NULL DEFAULT '0',  -- 元手と、その時点までの入金の累計（#22。入金のない実行では元手）
    pre_deposit_jpy TEXT,                       -- この判断時刻に入金した場合の、入金直前の評価額（時間加重の損益率の区間の終わり、#22）
    unrealized_pnl_jpy TEXT NOT NULL DEFAULT '0', -- 保有の含み損益（評価額 − 取得価額。負なら含み損、#23）
    PRIMARY KEY (run_id, ts)
) WITHOUT ROWID;

-- 入金（積立の期間ごとの予算 #22、日付と額を指定した予定 #109）。実行の元手（runs.initial_jpy）とは分けて記録する
CREATE TABLE IF NOT EXISTS deposits (
    deposit_id      INTEGER PRIMARY KEY,
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    ts              INTEGER NOT NULL,           -- 入金した判断時刻
    amount_jpy      TEXT NOT NULL,
    periods         INTEGER NOT NULL CHECK (periods >= 1), -- 何期間分か（#27 以降、判断時刻が抜けた期間の分は見送るため通常 1。予定の入金は 1）
    deposited_after TEXT NOT NULL,              -- 入金後の元手と入金の累計
    kind            TEXT NOT NULL DEFAULT 'periodic'
                    CHECK (kind IN ('periodic', 'scheduled')) -- periodic: 積立の期間ごと、scheduled: 日付と額を指定した予定（#109）
);
CREATE INDEX IF NOT EXISTS idx_deposits_run_ts ON deposits (run_id, ts);

-- 段階の切替と延期（#23）。段階の切替を持つ実行だけが記録する
CREATE TABLE IF NOT EXISTS phase_events (
    phase_event_id  INTEGER PRIMARY KEY,
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    ts              INTEGER NOT NULL,           -- 判断時刻
    kind            TEXT NOT NULL CHECK (kind IN (
                        'start',                -- 最初の段階で始めた
                        'switch',               -- 次の段階へ切り替えた
                        'postpone'              -- 延期の条件に当たり、切替を延期した
                    )),
    phase_index     INTEGER NOT NULL CHECK (phase_index >= 0), -- start・switch はその後の段階、postpone は延期した切替の移り先（0 から）
    strategy        TEXT NOT NULL,              -- phase_index の段階の戦略
    scheduled_at    INTEGER,                    -- 切替の予定日（start では NULL）
    holdings_cost_jpy  TEXT NOT NULL,           -- その時点の保有の取得価額
    holdings_value_jpy TEXT NOT NULL,           -- その時点の保有の評価額
    postponed_until INTEGER,                    -- postpone: 次に条件を見る日時。無期限なら NULL
    reason          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_phase_events_run_ts ON phase_events (run_id, ts);

-- デモの実行の状態の写し（#17）。判断時刻ごとに、その判断時刻の記録と同じトランザクションで書き換える。
-- 中断した実行の再開（paper --resume）に使う。保有・利回りサービスの口・比較基準・入金・段階・戦略の状態を持つ
CREATE TABLE IF NOT EXISTS run_checkpoints (
    run_id          INTEGER PRIMARY KEY REFERENCES runs(run_id),
    ts              INTEGER NOT NULL,           -- 写しを取った判断時刻（equity_snapshots の最後の ts と同じ）
    state_json      TEXT NOT NULL
);

-- デモの中断した区間（#17）。再開した実行で、中断していた間に処理しなかった判断時刻がある場合に記録する。
-- 区間の中は戦略が判断していない（保有をそのまま持っていた）ため、分析の信頼性は Low として示す
CREATE TABLE IF NOT EXISTS run_gaps (
    gap_id          INTEGER PRIMARY KEY,
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    gap_from        INTEGER NOT NULL,           -- 中断する前の最後の判断時刻（状態の写しの時刻）
    gap_to          INTEGER NOT NULL,           -- 再開して最初に処理した判断時刻
    missed          INTEGER NOT NULL CHECK (missed >= 1), -- 処理しなかった判断時刻の数
    notes_json      TEXT NOT NULL DEFAULT '[]'  -- 中断中に期限を迎えたもの（積立の期間・段階の切替の予定日）の説明
);
CREATE INDEX IF NOT EXISTS idx_run_gaps_run ON run_gaps (run_id, gap_from);

-- デモの再開の履歴（#17）。再開するたびに、前の状態・失敗の理由と、元の実行との違い（プログラムの版・条件）を記録する
CREATE TABLE IF NOT EXISTS run_resumes (
    resume_id           INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    resumed_at          INTEGER NOT NULL,       -- 再開した時刻（実時間）
    checkpoint_ts       INTEGER NOT NULL,       -- 再開に使った状態の写しの判断時刻
    prev_status         TEXT NOT NULL,          -- 再開する前の状態（aborted / failed / running）
    prev_failure_reason TEXT,                   -- 再開する前の失敗の理由
    code_version        TEXT,                   -- 再開したプログラムの版
    conditions_digest   TEXT,                   -- 再開した時点の条件の要約値
    warnings_json       TEXT NOT NULL DEFAULT '[]' -- 元の実行との違いの警告
);
CREATE INDEX IF NOT EXISTS idx_run_resumes_run ON run_resumes (run_id, resumed_at);

-- 比較基準の評価額の推移
CREATE TABLE IF NOT EXISTS benchmark_snapshots (
    run_id      INTEGER NOT NULL,
    benchmark   TEXT NOT NULL,
    ts          INTEGER NOT NULL,
    value_jpy   TEXT NOT NULL,
    PRIMARY KEY (run_id, benchmark, ts),
    FOREIGN KEY (run_id, benchmark) REFERENCES benchmarks(run_id, benchmark)
) WITHOUT ROWID;

-- 消した実行の記録（#32）。runs delete で消した実行を残し、実行 ID を使い回さないようにする。
-- 新しい実行の ID は、runs と deleted_runs の最大の ID の次にする（recorder::insert_run）。
-- 状態ファイル（paper --state-file）や動いているバックテストが覚えている ID が、消した後に
-- 別の実行を指すことのないように。実行ごとの記録とは結び付けない（外部キーなし）。
CREATE TABLE IF NOT EXISTS deleted_runs (
    run_id          INTEGER PRIMARY KEY,        -- 消した実行の ID（runs から消えた後も残す）
    mode            TEXT NOT NULL,
    strategy        TEXT NOT NULL,
    parent_run_id   INTEGER,                    -- 消した時点の親の実行
    status          TEXT NOT NULL,              -- 消した時点の状態
    started_at      INTEGER NOT NULL,
    deleted_at      INTEGER NOT NULL            -- 消した時刻（UTC ms）
);

-- データベースの識別子（#42）。作成時（移行時）に一度だけ決める、ランダムな値。
-- 状態ファイル（paper --state-file）と写しの隣の <写し>.state に一緒に記録し、別のデータベースとの
-- 組み合わせを見つける。写し（VACUUM INTO）と復元したデータベースは、元と同じ識別子を持つ
-- （同じデータベースの別の時点として扱う）。--keep で古い写しを消す対象も、この識別子で決める。
CREATE TABLE IF NOT EXISTS db_identity (
    singleton       INTEGER PRIMARY KEY CHECK (singleton = 1), -- 1 行だけ
    db_id           TEXT NOT NULL,              -- 32 桁の 16 進数
    created_at      INTEGER NOT NULL            -- 決めた時刻（UTC ms）
);
INSERT OR IGNORE INTO db_identity (singleton, db_id, created_at)
VALUES (1, lower(hex(randomblob(16))), CAST(strftime('%s', 'now') AS INTEGER) * 1000);

---------------------------------------------------------------------------
-- ビュー（閲覧ツールから共通定義で参照する）
---------------------------------------------------------------------------

-- 銘柄の最新状態（現在時点）。時点ごとの判定は Rust 側で instrument_events から行う。
CREATE VIEW IF NOT EXISTS v_instrument_status AS
SELECT i.exchange, i.pair, i.base,
       e.kind AS last_event, e.ts AS last_event_ts, e.effective_at, e.source_url
FROM instruments i
LEFT JOIN (
    SELECT *, ROW_NUMBER() OVER (PARTITION BY exchange, pair ORDER BY ts DESC, event_id DESC) AS rn
    FROM instrument_events
) e ON e.exchange = i.exchange AND e.pair = i.pair AND e.rn = 1;

-- 日次損益（JST 日付で区切り、その日最後のスナップショットを採用）。入金は損益に含めない（#36）。
-- 初日は元手（runs.initial_jpy）との差、翌日以降は前日との差から、その間の入金を差し引く。
-- deposited_jpy は元手と入金の累計（減らない前提。元手より小さい行は元手だけとして扱う）、
-- deposit_jpy はその日（初日は元手から）の入金の増分。入金のない実行では従来の値と同じ。
CREATE VIEW IF NOT EXISTS v_daily_pnl AS
WITH snap AS (
    SELECT e.run_id, e.ts,
           date((e.ts / 1000) + 9 * 3600, 'unixepoch') AS jst_date,
           CAST(e.hot_jpy AS REAL)   AS hot_jpy,
           CAST(e.total_jpy AS REAL) AS total_jpy,
           CAST(r.initial_jpy AS REAL) AS initial_jpy,
           MAX(MAX(CAST(e.deposited_jpy AS REAL), CAST(r.initial_jpy AS REAL)))
               OVER (PARTITION BY e.run_id ORDER BY e.ts ROWS UNBOUNDED PRECEDING) AS deposited_jpy,
           ROW_NUMBER() OVER (PARTITION BY e.run_id, date((e.ts / 1000) + 9 * 3600, 'unixepoch')
                              ORDER BY e.ts DESC) AS rn
    FROM equity_snapshots e
    JOIN runs r ON r.run_id = e.run_id
),
daily AS (
    SELECT run_id, jst_date, hot_jpy, total_jpy, deposited_jpy,
           COALESCE(LAG(total_jpy) OVER w, initial_jpy)     AS prev_total_jpy,
           COALESCE(LAG(deposited_jpy) OVER w, initial_jpy) AS prev_deposited_jpy
    FROM snap
    WHERE rn = 1
    WINDOW w AS (PARTITION BY run_id ORDER BY jst_date)
)
SELECT run_id, jst_date, hot_jpy, total_jpy,
       total_jpy - prev_total_jpy - (deposited_jpy - prev_deposited_jpy) AS total_pnl_jpy,
       deposited_jpy,
       deposited_jpy - prev_deposited_jpy AS deposit_jpy
FROM daily;

-- 各比較基準との差の推移
CREATE VIEW IF NOT EXISTS v_vs_benchmark AS
SELECT e.run_id, e.ts, b.benchmark,
       CAST(e.total_jpy AS REAL) AS total_jpy,
       CAST(b.value_jpy AS REAL) AS benchmark_jpy,
       CAST(e.total_jpy AS REAL) - CAST(b.value_jpy AS REAL) AS diff_jpy
FROM equity_snapshots e
JOIN benchmark_snapshots b ON b.run_id = e.run_id AND b.ts = e.ts;

-- 手数料・滑りの合計と取引回数
CREATE VIEW IF NOT EXISTS v_fee_summary AS
SELECT run_id,
       COUNT(*)                                        AS fill_count,
       SUM(CASE WHEN side = 'buy'  THEN 1 ELSE 0 END)  AS buy_count,
       SUM(CASE WHEN side = 'sell' THEN 1 ELSE 0 END)  AS sell_count,
       SUM(CAST(fee_jpy AS REAL))                      AS fee_total_jpy,
       SUM(CAST(slippage_jpy AS REAL))                 AS slippage_total_jpy
FROM fills
GROUP BY run_id;

-- 実行ごとの要約（最終評価額、損益率、最大ドローダウン、最大集中度、利回りサービスの所得、シナリオ損失）。
-- 入金のある実行（#22）では、損益率と最大ドローダウンを入金を除く時間加重の指数で求める（#36。report と同じ
-- 区間の分け方: 入金直前の評価額があれば入金の前後で区間を分ける）。入金のない実行では従来どおり
-- 「最終評価額 ÷ 元手 − 1」と評価額の最大ドローダウンで、値は変わらない。最大ドローダウンは最初の
-- スナップショットからの下落で、元手からの下落（初回の売買コストなど）は含まない（report は含む）。
-- final_deposited_jpy は最後の時点の元手と入金の累計、pnl_jpy は最終評価額 − final_deposited_jpy。
CREATE VIEW IF NOT EXISTS v_run_summary AS
WITH RECURSIVE snap AS (
    SELECT e.run_id, e.ts,
           CAST(e.total_jpy AS REAL)       AS total_jpy,
           CAST(e.max_weight AS REAL)      AS max_weight,
           CAST(e.pre_deposit_jpy AS REAL) AS pre_deposit_jpy,
           CAST(r.initial_jpy AS REAL)     AS initial_jpy,
           MAX(MAX(CAST(e.deposited_jpy AS REAL), CAST(r.initial_jpy AS REAL)))
               OVER (PARTITION BY e.run_id ORDER BY e.ts ROWS UNBOUNDED PRECEDING) AS deposited_jpy,
           ROW_NUMBER() OVER (PARTITION BY e.run_id ORDER BY e.ts) AS n
    FROM equity_snapshots e
    JOIN runs r ON r.run_id = e.run_id
),
step AS (
    SELECT s.*,
           s.deposited_jpy - COALESCE(LAG(s.deposited_jpy) OVER w, s.initial_jpy) AS flow_jpy,
           COALESCE(LAG(s.total_jpy) OVER w, s.initial_jpy) AS prev_total_jpy,
           MAX(s.total_jpy) OVER (w ROWS UNBOUNDED PRECEDING) AS peak_jpy
    FROM snap s
    WINDOW w AS (PARTITION BY s.run_id ORDER BY s.n)
),
-- 区間の係数（1 ＋ 損益率）と、入金の前後で分けるときの入金前の係数（before）
fac AS (
    SELECT run_id, n, total_jpy, max_weight, deposited_jpy, flow_jpy, peak_jpy,
           CASE WHEN pre_deposit_jpy IS NOT NULL AND flow_jpy > 0 THEN
                     CASE WHEN pre_deposit_jpy + flow_jpy > 0 THEN
                          (CASE WHEN prev_total_jpy > 0 THEN pre_deposit_jpy / prev_total_jpy ELSE 1.0 END)
                          * total_jpy / (pre_deposit_jpy + flow_jpy) END
                WHEN prev_total_jpy + flow_jpy > 0 THEN total_jpy / (prev_total_jpy + flow_jpy)
           END AS factor,
           -- 入金直前の点は、前の評価額が正のときだけ下落の判定に使う（元手 0 で始める実行の最初の
           -- 入金で、元手の時点を高値にしない。損益率の係数は上の factor で 1 として扱う）
           CASE WHEN pre_deposit_jpy IS NOT NULL AND flow_jpy > 0 AND pre_deposit_jpy + flow_jpy > 0
                 AND prev_total_jpy > 0 THEN pre_deposit_jpy / prev_total_jpy
           END AS before
    FROM step
),
-- 時間加重の指数（起点 1）。係数を出せない区間（起点が 0 以下）は指数を変えない
twr(run_id, n, idx, pre_idx) AS (
    SELECT run_id, n, COALESCE(factor, 1.0), before FROM fac WHERE n = 1
    UNION ALL
    SELECT f.run_id, f.n, t.idx * COALESCE(f.factor, 1.0), t.idx * f.before
    FROM twr t
    JOIN fac f ON f.run_id = t.run_id AND f.n = t.n + 1
),
-- 指数の点（入金直前の点を含む）と、その時点までの高値
pts AS (
    SELECT run_id, v, MAX(v) OVER (PARTITION BY run_id ORDER BY n, k ROWS UNBOUNDED PRECEDING) AS peak
    FROM (SELECT run_id, n, 0 AS k, pre_idx AS v FROM twr WHERE pre_idx IS NOT NULL
          UNION ALL
          SELECT run_id, n, 1 AS k, idx AS v FROM twr)
),
last AS (
    SELECT f.run_id, f.total_jpy, f.deposited_jpy, t.idx,
           ROW_NUMBER() OVER (PARTITION BY f.run_id ORDER BY f.n DESC) AS rn
    FROM fac f
    JOIN twr t ON t.run_id = f.run_id AND t.n = f.n
),
agg AS (
    SELECT run_id,
           MAX(CASE WHEN peak_jpy > 0 THEN (peak_jpy - total_jpy) / peak_jpy END) AS max_drawdown,
           AVG(max_weight) AS avg_max_weight,
           MAX(flow_jpy) > 0 AS has_deposit,
           COUNT(factor) AS steps
    FROM fac GROUP BY run_id
),
twr_dd AS (
    SELECT run_id, MAX(CASE WHEN peak > 0 THEN (peak - v) / peak END) AS max_drawdown
    FROM pts GROUP BY run_id
),
inc AS (
    SELECT run_id,
           SUM(CASE WHEN kind = 'staking_reward' THEN CAST(jpy_value AS REAL) ELSE 0 END) AS staking_income_jpy,
           SUM(CASE WHEN kind = 'lending_fee'    THEN CAST(jpy_value AS REAL) ELSE 0 END) AS lending_income_jpy
    FROM income_events GROUP BY run_id
),
scn AS (
    SELECT run_id, SUM(CAST(jpy_value_lost AS REAL)) AS scenario_loss_jpy
    FROM scenario_events GROUP BY run_id
)
SELECT r.run_id, r.mode, r.exchange, r.fee_mode, COALESCE(r.fee_exchange, r.exchange) AS fee_exchange,
       r.watchlist_id, r.strategy, r.params_json, r.scenario_json, r.split_role,
       CAST(r.initial_jpy AS REAL) AS initial_jpy,
       l.total_jpy                 AS final_total_jpy,
       CASE WHEN a.has_deposit THEN CASE WHEN a.steps > 0 THEN l.idx - 1 END
            ELSE l.total_jpy / CAST(r.initial_jpy AS REAL) - 1 END AS total_return,
       CASE WHEN a.has_deposit THEN d.max_drawdown ELSE a.max_drawdown END AS max_drawdown,
       a.avg_max_weight,
       f.fill_count, f.fee_total_jpy, f.slippage_total_jpy,
       i.staking_income_jpy, i.lending_income_jpy, s.scenario_loss_jpy,
       l.deposited_jpy               AS final_deposited_jpy,
       l.total_jpy - l.deposited_jpy AS pnl_jpy
FROM runs r
LEFT JOIN last   l ON l.run_id = r.run_id AND l.rn = 1
LEFT JOIN agg    a ON a.run_id = r.run_id
LEFT JOIN twr_dd d ON d.run_id = r.run_id
LEFT JOIN v_fee_summary f ON f.run_id = r.run_id
LEFT JOIN inc    i ON i.run_id = r.run_id
LEFT JOIN scn    s ON s.run_id = r.run_id;

-- 実行ごと・比較基準ごとの最終評価額と差
CREATE VIEW IF NOT EXISTS v_benchmark_final AS
WITH last AS (
    SELECT run_id, benchmark, CAST(value_jpy AS REAL) AS value_jpy,
           ROW_NUMBER() OVER (PARTITION BY run_id, benchmark ORDER BY ts DESC) AS rn
    FROM benchmark_snapshots
)
SELECT s.run_id, l.benchmark, s.final_total_jpy, l.value_jpy AS final_benchmark_jpy,
       s.final_total_jpy - l.value_jpy AS diff_jpy
FROM v_run_summary s
JOIN last l ON l.run_id = s.run_id AND l.rn = 1;

-- 年別の実現損益（移動平均法）と所得（ステーキング報酬・貸借料）。JST の暦年で集計する。
-- 総平均法は年単位の取得総額／取得数量が必要なため、Rust 側の集計関数で別途算出する。
CREATE VIEW IF NOT EXISTS v_tax_yearly_moving_avg AS
SELECT c.run_id, c.exchange, c.asset,
       strftime('%Y', (c.ts / 1000) + 9 * 3600, 'unixepoch') AS jst_year,
       SUM(CAST(c.realized_pnl_jpy AS REAL)) AS realized_pnl_jpy,
       SUM(CASE WHEN c.kind = 'staking_reward' THEN CAST(c.jpy_amount AS REAL) ELSE 0 END) AS staking_income_jpy,
       SUM(CASE WHEN c.kind = 'lending_fee'    THEN CAST(c.jpy_amount AS REAL) ELSE 0 END) AS lending_income_jpy
FROM cost_basis_events c
GROUP BY c.run_id, c.exchange, c.asset, jst_year;

-- 日ごとにイベント期間と重なるかを付けた損益（JST 日付）。
-- 予定・予定外のどちらも対象にする（分析用。売買判断には使わない）。
-- イベントは、その実行の開始時に保存した写し（run_market_events）を使う。後から market_events を直しても変わらない。
CREATE VIEW IF NOT EXISTS v_daily_pnl_events AS
SELECT d.run_id, d.jst_date, d.total_jpy, d.total_pnl_jpy,
       (SELECT COUNT(*) FROM run_market_events m
         WHERE m.run_id = d.run_id
           AND m.window_from < (CAST(strftime('%s', d.jst_date) AS INTEGER) - 9 * 3600 + 86400) * 1000
           AND m.window_to   > (CAST(strftime('%s', d.jst_date) AS INTEGER) - 9 * 3600) * 1000
       ) AS event_count,
       (SELECT group_concat(m.category, ',') FROM run_market_events m
         WHERE m.run_id = d.run_id
           AND m.window_from < (CAST(strftime('%s', d.jst_date) AS INTEGER) - 9 * 3600 + 86400) * 1000
           AND m.window_to   > (CAST(strftime('%s', d.jst_date) AS INTEGER) - 9 * 3600) * 1000
       ) AS event_categories
FROM v_daily_pnl d;

-- イベント期間を含む日と含まない日に分けた損益の合計。
-- 成績そのもの（v_run_summary）は除外せず、この切り分けを並べて見る。
CREATE VIEW IF NOT EXISTS v_event_pnl_split AS
SELECT run_id,
       CASE WHEN event_count > 0 THEN 'event_days' ELSE 'other_days' END AS bucket,
       COUNT(*)                     AS days,
       SUM(total_pnl_jpy)           AS pnl_jpy,
       AVG(total_pnl_jpy)           AS avg_daily_pnl_jpy,
       MIN(total_pnl_jpy)           AS worst_day_pnl_jpy,
       MAX(total_pnl_jpy)           AS best_day_pnl_jpy
FROM v_daily_pnl_events
WHERE total_pnl_jpy IS NOT NULL
GROUP BY run_id, bucket;

-- すべてのオブジェクトを作成した後に、適用済みのバージョンを記録する。
INSERT OR IGNORE INTO schema_version (version, applied_at)
VALUES (6, CAST(strftime('%s', 'now') AS INTEGER) * 1000);

COMMIT;
