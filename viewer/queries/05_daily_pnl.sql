-- title: 日次損益
-- description: JST の日ごとの評価額と損益。損益は入金を除く（その日の評価額の増加から、同じ期間の入金の増加を差し引く）。初日は元手との差。
WITH daily AS (
    SELECT e.run_id,
           date(e.ts / 1000 + 32400, 'unixepoch') AS jst_date,
           CAST(e.total_jpy AS REAL) AS total_jpy,
           CAST(e.hot_jpy AS REAL) AS hot_jpy,
           -- 元手と入金の累計（記録のない古い行は元手）
           COALESCE(NULLIF(CAST(e.deposited_jpy AS REAL), 0), CAST(r.initial_jpy AS REAL)) AS deposited_jpy,
           ROW_NUMBER() OVER (PARTITION BY date(e.ts / 1000 + 32400, 'unixepoch') ORDER BY e.ts DESC) AS rn
    FROM equity_snapshots e
    JOIN runs r ON r.run_id = e.run_id
    WHERE e.run_id = :run_id
)
SELECT jst_date, total_jpy, hot_jpy, deposited_jpy,
       -- 累計の損益（評価額 − 元手と入金の累計）の前日との差
       (total_jpy - deposited_jpy)
         - COALESCE(LAG(total_jpy - deposited_jpy) OVER (ORDER BY jst_date), 0) AS total_pnl_jpy,
       total_jpy - deposited_jpy AS cumulative_pnl_jpy
FROM daily
WHERE rn = 1
ORDER BY jst_date
