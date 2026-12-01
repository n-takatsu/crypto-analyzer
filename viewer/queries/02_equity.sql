-- title: 評価額の推移
-- description: 実行ごとの評価額（合計・取引所内・移送済み BTC）と入金の累計・含み損益の推移。グラフ（Vega）で jst_time を横軸にする。
SELECT datetime(ts / 1000 + 32400, 'unixepoch') AS jst_time,
       CAST(total_jpy AS REAL) AS total_jpy,
       CAST(hot_jpy AS REAL) AS hot_jpy,
       CAST(cold_btc AS REAL) AS cold_btc,
       CAST(deposited_jpy AS REAL) AS deposited_jpy,
       CAST(unrealized_pnl_jpy AS REAL) AS unrealized_pnl_jpy,
       CAST(max_weight AS REAL) AS max_weight,
       holdings_json, locked_json
FROM equity_snapshots
WHERE run_id = :run_id
ORDER BY ts
