-- crypto-analyzer データベーススキーマ v0
--
-- 規約
--   * 時刻はすべて UTC の UNIX ミリ秒（INTEGER）。日次集計は JST（+9h）に換算する。
--   * 価格・数量・金額は TEXT（10進文字列）で保存する。Rust 側は rust_decimal で扱い、
--     浮動小数点の誤差を税務計算に持ち込まない。ビューでは REAL に変換して表示用に使う。
--   * 接続時に PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; を設定する。
--     閲覧ツール（Datasette 等）は読み取り専用で開く。

PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS schema_version (
    version     INTEGER PRIMARY KEY,
    applied_at  INTEGER NOT NULL
);
INSERT OR IGNORE INTO schema_version (version, applied_at)
VALUES (0, CAST(strftime('%s', 'now') AS INTEGER) * 1000);

---------------------------------------------------------------------------
-- マスタ・市場データ
---------------------------------------------------------------------------

-- 対象銘柄（板取引のある JPY 建てペアのみ登録する）
CREATE TABLE IF NOT EXISTS instruments (
    pair            TEXT PRIMARY KEY,           -- 例: 'btc_jpy'
    base            TEXT NOT NULL,              -- 例: 'BTC'
    quote           TEXT NOT NULL DEFAULT 'JPY',
    enabled         INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    min_order_qty   TEXT,                       -- 最小注文数量（公式情報で要確認）
    qty_step        TEXT,                       -- 数量の刻み
    price_step      TEXT,                       -- 価格の刻み
    note            TEXT
);

-- ローソク足（取得し直しても主キーで重複しない）
CREATE TABLE IF NOT EXISTS candles (
    pair        TEXT    NOT NULL REFERENCES instruments(pair),
    interval    TEXT    NOT NULL,               -- '1min', '1hour', '1day' など
    open_time   INTEGER NOT NULL,               -- UTC ms
    open        TEXT    NOT NULL,
    high        TEXT    NOT NULL,
    low         TEXT    NOT NULL,
    close       TEXT    NOT NULL,
    volume      TEXT    NOT NULL,
    source      TEXT    NOT NULL DEFAULT 'bitbank_public',
    fetched_at  INTEGER NOT NULL,
    PRIMARY KEY (pair, interval, open_time)
) WITHOUT ROWID;

---------------------------------------------------------------------------
-- 実行単位
---------------------------------------------------------------------------

-- バックテスト／デモ／本番の各実行。パラメータ一式を紐づけて実行同士を比較する。
CREATE TABLE IF NOT EXISTS runs (
    run_id          INTEGER PRIMARY KEY,
    mode            TEXT NOT NULL CHECK (mode IN ('backtest', 'paper', 'live')),
    strategy        TEXT NOT NULL,              -- 例: 'momentum_rotation'
    params_json     TEXT NOT NULL,              -- N日、閾値など戦略パラメータ
    fee_model_json  TEXT NOT NULL,              -- maker/taker 率、送金手数料、滑りモデル
    initial_jpy     TEXT NOT NULL,              -- 元手
    code_version    TEXT,                       -- git のコミットハッシュ
    data_from       INTEGER,                    -- 対象期間（UTC ms）
    data_to         INTEGER,
    split_role      TEXT CHECK (split_role IN ('train', 'test')), -- 探索用／確認用。NULL は区別なし
    parent_run_id   INTEGER REFERENCES runs(run_id), -- グリッド探索の親など
    started_at      INTEGER NOT NULL,
    finished_at     INTEGER,
    status          TEXT NOT NULL DEFAULT 'running'
                    CHECK (status IN ('running', 'finished', 'failed', 'aborted')),
    note            TEXT
);

---------------------------------------------------------------------------
-- 判断と執行
---------------------------------------------------------------------------

-- 判断ログ（毎回の評価結果を、何もしなかった場合も含めて残す）
CREATE TABLE IF NOT EXISTS decisions (
    decision_id     INTEGER PRIMARY KEY,
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    ts              INTEGER NOT NULL,
    held_asset      TEXT,                       -- 判断時の保有銘柄。NULL は JPY 待機
    scores_json     TEXT NOT NULL,              -- 各銘柄の指標値（騰落率など）
    action          TEXT NOT NULL CHECK (action IN ('hold', 'enter', 'switch', 'to_cash', 'sweep')),
    target_asset    TEXT,
    reason          TEXT,
    manual_override INTEGER NOT NULL DEFAULT 0 CHECK (manual_override IN (0, 1)) -- 「手動で止めたくなった」記録用
);
CREATE INDEX IF NOT EXISTS idx_decisions_run_ts ON decisions (run_id, ts);

-- 注文（本番で取引所の注文IDと対応させるため約定と分ける）
CREATE TABLE IF NOT EXISTS orders (
    order_id            INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    decision_id         INTEGER REFERENCES decisions(decision_id),
    ts                  INTEGER NOT NULL,
    pair                TEXT NOT NULL REFERENCES instruments(pair),
    side                TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    order_type          TEXT NOT NULL CHECK (order_type IN ('market', 'limit')),
    requested_qty       TEXT,
    requested_jpy       TEXT,
    limit_price         TEXT,
    exchange_order_id   TEXT,                   -- 本番のみ
    status              TEXT NOT NULL CHECK (status IN ('new', 'partially_filled', 'filled', 'canceled', 'rejected'))
);
CREATE INDEX IF NOT EXISTS idx_orders_run_ts ON orders (run_id, ts);

-- 約定瞬間の板（板の全履歴は保存しない）
CREATE TABLE IF NOT EXISTS book_snapshots (
    snapshot_id INTEGER PRIMARY KEY,
    ts          INTEGER NOT NULL,
    pair        TEXT NOT NULL REFERENCES instruments(pair),
    bids_json   TEXT NOT NULL,                  -- [[price, qty], ...] 上位N段
    asks_json   TEXT NOT NULL
);

-- 約定（仮想・実約定とも）
CREATE TABLE IF NOT EXISTS fills (
    fill_id             INTEGER PRIMARY KEY,
    order_id            INTEGER NOT NULL REFERENCES orders(order_id),
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    ts                  INTEGER NOT NULL,
    pair                TEXT NOT NULL REFERENCES instruments(pair),
    side                TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    price               TEXT NOT NULL,
    qty                 TEXT NOT NULL,
    fee_jpy             TEXT NOT NULL,          -- maker リベートは負値
    fee_rate            TEXT NOT NULL,
    liquidity           TEXT NOT NULL CHECK (liquidity IN ('maker', 'taker')),
    ref_price           TEXT,                   -- 判断時の最良気配（滑りの基準）
    slippage_jpy        TEXT NOT NULL DEFAULT '0',
    book_snapshot_id    INTEGER REFERENCES book_snapshots(snapshot_id)
);
CREATE INDEX IF NOT EXISTS idx_fills_run_ts ON fills (run_id, ts);

---------------------------------------------------------------------------
-- 資産・税務
---------------------------------------------------------------------------

-- 移動平均法による取得単価と実現損益（約定ごと）。総平均法はビューで年単位に算出する。
CREATE TABLE IF NOT EXISTS cost_basis_events (
    event_id            INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    fill_id             INTEGER REFERENCES fills(fill_id),
    transfer_id         INTEGER REFERENCES transfers(transfer_id),
    ts                  INTEGER NOT NULL,
    asset               TEXT NOT NULL,          -- 'BTC' など
    qty_change          TEXT NOT NULL,          -- 買いは正、売り・送金手数料は負
    jpy_amount          TEXT NOT NULL,          -- 取得額（買い）または売却額（売り）。手数料込み
    qty_after           TEXT NOT NULL,
    avg_cost_after      TEXT NOT NULL,          -- 移動平均の1単位あたり取得単価
    realized_pnl_jpy    TEXT NOT NULL DEFAULT '0'
);
CREATE INDEX IF NOT EXISTS idx_cbe_run_asset_ts ON cost_basis_events (run_id, asset, ts);

-- 利確分の BTC 移送（本番当面は notified → 手動で done）
CREATE TABLE IF NOT EXISTS transfers (
    transfer_id         INTEGER PRIMARY KEY,
    run_id              INTEGER NOT NULL REFERENCES runs(run_id),
    decision_id         INTEGER REFERENCES decisions(decision_id),
    ts                  INTEGER NOT NULL,
    asset               TEXT NOT NULL DEFAULT 'BTC',
    qty                 TEXT NOT NULL,          -- 送金額（手数料を含まない）
    fee_qty             TEXT NOT NULL,          -- 送金手数料
    destination_label   TEXT NOT NULL,          -- アドレスそのものは保存しない
    status              TEXT NOT NULL CHECK (status IN ('simulated', 'notified', 'done', 'canceled'))
);

-- 残高推移（hot: 取引所内の評価額、cold: 移送済み BTC）
CREATE TABLE IF NOT EXISTS equity_snapshots (
    run_id          INTEGER NOT NULL REFERENCES runs(run_id),
    ts              INTEGER NOT NULL,
    jpy_balance     TEXT NOT NULL,
    holdings_json   TEXT NOT NULL,              -- {"BTC": "0.01", ...}
    hot_jpy         TEXT NOT NULL,              -- 取引所内の評価額
    cold_btc        TEXT NOT NULL,              -- 移送済み BTC の累計
    total_jpy       TEXT NOT NULL,              -- hot + cold の評価額
    benchmark_jpy   TEXT NOT NULL,              -- 開始時に全額 BTC を買って持ち続けた場合の評価額
    PRIMARY KEY (run_id, ts)
) WITHOUT ROWID;

---------------------------------------------------------------------------
-- ビュー（閲覧ツールから共通定義で参照する）
---------------------------------------------------------------------------

-- 日次損益（JST 日付で区切り、その日最後のスナップショットを採用）
CREATE VIEW IF NOT EXISTS v_daily_pnl AS
WITH daily AS (
    SELECT run_id,
           date((ts / 1000) + 9 * 3600, 'unixepoch') AS jst_date,
           ts,
           CAST(hot_jpy AS REAL)       AS hot_jpy,
           CAST(total_jpy AS REAL)     AS total_jpy,
           CAST(benchmark_jpy AS REAL) AS benchmark_jpy,
           ROW_NUMBER() OVER (PARTITION BY run_id, date((ts / 1000) + 9 * 3600, 'unixepoch')
                              ORDER BY ts DESC) AS rn
    FROM equity_snapshots
)
SELECT run_id, jst_date, hot_jpy, total_jpy, benchmark_jpy,
       total_jpy     - LAG(total_jpy)     OVER w AS total_pnl_jpy,
       benchmark_jpy - LAG(benchmark_jpy) OVER w AS benchmark_pnl_jpy
FROM daily
WHERE rn = 1
WINDOW w AS (PARTITION BY run_id ORDER BY jst_date);

-- BTC 保有との差の推移
CREATE VIEW IF NOT EXISTS v_vs_benchmark AS
SELECT run_id, ts,
       CAST(total_jpy AS REAL) AS total_jpy,
       CAST(benchmark_jpy AS REAL) AS benchmark_jpy,
       CAST(total_jpy AS REAL) - CAST(benchmark_jpy AS REAL) AS diff_jpy
FROM equity_snapshots;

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

-- 実行ごとの要約（最終評価額、BTC 保有との差、最大ドローダウン）
CREATE VIEW IF NOT EXISTS v_run_summary AS
WITH eq AS (
    SELECT run_id, ts,
           CAST(total_jpy AS REAL)     AS total_jpy,
           CAST(benchmark_jpy AS REAL) AS benchmark_jpy,
           MAX(CAST(total_jpy AS REAL)) OVER (PARTITION BY run_id ORDER BY ts
                                              ROWS UNBOUNDED PRECEDING) AS peak
    FROM equity_snapshots
),
last AS (
    SELECT run_id, total_jpy, benchmark_jpy,
           ROW_NUMBER() OVER (PARTITION BY run_id ORDER BY ts DESC) AS rn
    FROM eq
),
dd AS (
    SELECT run_id, MAX(CASE WHEN peak > 0 THEN (peak - total_jpy) / peak END) AS max_drawdown
    FROM eq GROUP BY run_id
)
SELECT r.run_id, r.mode, r.strategy, r.params_json, r.split_role,
       CAST(r.initial_jpy AS REAL)               AS initial_jpy,
       l.total_jpy                               AS final_total_jpy,
       l.benchmark_jpy                           AS final_benchmark_jpy,
       l.total_jpy - l.benchmark_jpy             AS diff_vs_benchmark_jpy,
       l.total_jpy / CAST(r.initial_jpy AS REAL) - 1 AS total_return,
       d.max_drawdown,
       f.fill_count, f.fee_total_jpy, f.slippage_total_jpy
FROM runs r
LEFT JOIN last l ON l.run_id = r.run_id AND l.rn = 1
LEFT JOIN dd   d ON d.run_id = r.run_id
LEFT JOIN v_fee_summary f ON f.run_id = r.run_id;

-- 年別の実現損益（移動平均法）。JST の暦年で集計する。
-- 総平均法は年単位の取得総額／取得数量が必要なため、Rust 側の集計関数で別途算出する。
CREATE VIEW IF NOT EXISTS v_tax_yearly_moving_avg AS
SELECT run_id, asset,
       strftime('%Y', (ts / 1000) + 9 * 3600, 'unixepoch') AS jst_year,
       SUM(CAST(realized_pnl_jpy AS REAL)) AS realized_pnl_jpy
FROM cost_basis_events
GROUP BY run_id, asset, jst_year;
