-- title: 日次損益
-- description: JST の日ごとの評価額と損益（v_daily_pnl）。初日は元手との差。
SELECT jst_date, total_jpy, hot_jpy, total_pnl_jpy
FROM v_daily_pnl
WHERE run_id = :run_id
ORDER BY jst_date
