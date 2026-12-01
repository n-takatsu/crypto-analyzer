-- v2: 入金のある実行で、ビューの損益・損益率に入金額が入らないようにする（#36）。
-- v_daily_pnl（日次損益から入金を差し引き、入金の累計・その日の入金の列を足す）と
-- v_run_summary（損益率・最大ドローダウンを入金を除く時間加重の指数で求め、入金の累計・損益の列を足す）を作り直す。
-- 入金のない実行の値は変わらない。v_daily_pnl_events・v_event_pnl_split・v_benchmark_final は
-- 定義を変えない（作り直したビューを名前で参照する）。
DROP VIEW IF EXISTS v_daily_pnl;
DROP VIEW IF EXISTS v_run_summary;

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
