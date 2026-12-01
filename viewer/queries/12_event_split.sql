-- title: 市場イベントの切り分け
-- description: イベント期間を含む日と含まない日に分けた損益（v_event_pnl_split）。注意：今のビューは入金を除いていないため、入金のある実行（積立など）では入金のあった日の損益に入金額が入る（#36 で直す）。
SELECT run_id, bucket, days, pnl_jpy, avg_daily_pnl_jpy, worst_day_pnl_jpy, best_day_pnl_jpy
FROM v_event_pnl_split
WHERE run_id = :run_id
ORDER BY bucket
