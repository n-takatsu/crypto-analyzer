-- title: 比較基準との推移
-- description: 評価額と各比較基準（hold:BTC など）の推移（v_vs_benchmark）。人が見られるよう、期間を約 50 点に間引く（最初と最後の時点は必ず含む）。金額は円（整数に丸める）。グラフ（Vega）で jst_time を横軸、series で色分けする。間引かない全部の記録は v_vs_benchmark の表で見られる。
WITH t AS (
    SELECT DISTINCT ts FROM v_vs_benchmark WHERE run_id = :run_id
),
n AS (
    SELECT ts, ROW_NUMBER() OVER (ORDER BY ts) - 1 AS i, COUNT(*) OVER () AS cnt FROM t
),
keep AS (
    SELECT ts FROM n WHERE i % MAX(1, (cnt + 49) / 50) = 0 OR i = cnt - 1
)
SELECT datetime(v.ts / 1000 + 32400, 'unixepoch') AS jst_time, 'この実行' AS series,
       CAST(ROUND(v.total_jpy) AS INTEGER) AS value_jpy
FROM (SELECT DISTINCT ts, total_jpy FROM v_vs_benchmark WHERE run_id = :run_id) v
JOIN keep USING (ts)
UNION ALL
SELECT datetime(v.ts / 1000 + 32400, 'unixepoch'), v.benchmark, CAST(ROUND(v.benchmark_jpy) AS INTEGER)
FROM v_vs_benchmark v
JOIN keep USING (ts)
WHERE v.run_id = :run_id
ORDER BY 1, 2
