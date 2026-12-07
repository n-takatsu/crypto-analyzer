-- v5: 公開 API で手数料を確かめた記録と、確かめられていない期間（#47）。
-- 公開 API（bitbank /v1/spot/pairs、GMOコイン /public/v1/symbols）で現在の手数料を取得し、登録済みの
-- 行と比べる（catalog sync、デモの起動時）。どちらも fee_schedules とは別のテーブルにする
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
