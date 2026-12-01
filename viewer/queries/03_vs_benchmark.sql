-- title: 比較基準との推移
-- description: 評価額と各比較基準（hold:BTC など）の推移（v_vs_benchmark）。グラフ（Vega）で jst_time を横軸、series で色分けする。
SELECT datetime(ts / 1000 + 32400, 'unixepoch') AS jst_time, 'この実行' AS series, total_jpy AS value_jpy
FROM (SELECT DISTINCT ts, total_jpy FROM v_vs_benchmark WHERE run_id = :run_id)
UNION ALL
SELECT datetime(ts / 1000 + 32400, 'unixepoch'), benchmark, benchmark_jpy
FROM v_vs_benchmark
WHERE run_id = :run_id
ORDER BY 1, 2
