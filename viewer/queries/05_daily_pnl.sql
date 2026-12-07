-- title: 日次損益
-- description: JST の日ごとの評価額と損益（v_daily_pnl）。損益は入金を除く（その日の評価額の増加から、同じ期間の入金を差し引く）。初日は元手との差。累計の損益は 評価額 − 元手と入金の累計。
SELECT jst_date, total_jpy, hot_jpy, deposited_jpy, deposit_jpy, total_pnl_jpy,
       total_jpy - deposited_jpy AS cumulative_pnl_jpy
FROM v_daily_pnl
WHERE run_id = :run_id
ORDER BY jst_date
