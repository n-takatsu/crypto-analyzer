-- v3: 消した実行の記録（#32）。runs delete で消した実行を残し、実行 ID を使い回さないようにする。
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
