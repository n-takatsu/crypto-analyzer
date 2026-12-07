-- title: 利回りサービスと移送の記録
-- description: 実行の利回りサービス（ステーキング・貸出）の出来事と、利確分の BTC 移送。
SELECT 'yield' AS kind_group, datetime(ts / 1000 + 32400, 'unixepoch') AS jst_time,
       kind, asset, qty, fee_qty, NULL AS destination_label, NULL AS status
FROM yield_events
WHERE run_id = :run_id
UNION ALL
SELECT 'transfer', datetime(ts / 1000 + 32400, 'unixepoch'),
       'transfer', asset, qty, fee_qty, destination_label, status
FROM transfers
WHERE run_id = :run_id
ORDER BY 2
