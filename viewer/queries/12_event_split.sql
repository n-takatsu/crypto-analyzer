-- title: 市場イベントの切り分け
-- description: イベント期間を含む日と含まない日に分けた損益（v_event_pnl_split）。
SELECT run_id, bucket, days, pnl_jpy, avg_daily_pnl_jpy, worst_day_pnl_jpy, best_day_pnl_jpy
FROM v_event_pnl_split
WHERE run_id = :run_id
ORDER BY bucket
