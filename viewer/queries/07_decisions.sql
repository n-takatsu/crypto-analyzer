-- title: 判断の記録
-- description: 判断ごとの行動・保有・理由。action を空にするとすべて、たとえば blocked・skipped_event を入れるとその行動だけを示す。
SELECT decision_id, datetime(ts / 1000 + 32400, 'unixepoch') AS jst_time,
       action, held_asset, target_asset, reason, manual_override, scores_json, universe_json
FROM decisions
WHERE run_id = :run_id AND (:action = '' OR action = :action)
ORDER BY ts
