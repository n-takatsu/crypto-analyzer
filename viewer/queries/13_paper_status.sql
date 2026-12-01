-- title: デモの状態（再開・中断）
-- description: デモの実行ごとの状態、最後の状態の写しの時刻、再開の回数、中断した区間（run_gaps）の数と処理しなかった判断の数。
SELECT r.run_id, r.status, r.strategy, r.note,
       datetime(r.started_at / 1000 + 32400, 'unixepoch') AS started_jst,
       datetime(c.ts / 1000 + 32400, 'unixepoch') AS last_checkpoint_jst,
       (SELECT COUNT(*) FROM run_resumes x WHERE x.run_id = r.run_id) AS resumes,
       (SELECT COUNT(*) FROM run_gaps g WHERE g.run_id = r.run_id) AS gaps,
       (SELECT COALESCE(SUM(g.missed), 0) FROM run_gaps g WHERE g.run_id = r.run_id) AS missed_ticks,
       r.failure_reason
FROM runs r
LEFT JOIN run_checkpoints c ON c.run_id = r.run_id
WHERE r.mode = 'paper'
ORDER BY r.run_id DESC
