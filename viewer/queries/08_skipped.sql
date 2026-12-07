-- title: 見送り・動けなかった判断の回数
-- description: 実行ごとの、見送り（skipped_*）と動けなかった判断（blocked）の回数。
SELECT run_id, action, COUNT(*) AS count,
       datetime(MIN(ts) / 1000 + 32400, 'unixepoch') AS first_jst,
       datetime(MAX(ts) / 1000 + 32400, 'unixepoch') AS last_jst
FROM decisions
WHERE action IN ('blocked', 'skipped_event', 'skipped_anomaly', 'skipped_data')
GROUP BY run_id, action
ORDER BY run_id DESC, action
