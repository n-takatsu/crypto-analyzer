-- title: 比較基準との差（最終）
-- description: 実行ごと・比較基準ごとの最終評価額と差（v_benchmark_final）。
SELECT run_id, benchmark, final_total_jpy, final_benchmark_jpy, diff_jpy
FROM v_benchmark_final
WHERE run_id = :run_id
ORDER BY benchmark
