-- title: 実行の一覧と要約
-- description: すべての実行の状態・戦略・最終評価額・損益・損益率・最大ドローダウン・手数料など（v_run_summary）。時刻は JST。損益は最終評価額から元手と入金の累計を引いた額。入金のある実行（積立など）の損益率・最大ドローダウンは、入金を除く時間加重の指数で求める（損益率は report と同じ）。最大ドローダウンは最初の記録からの下落で、元手からの下落は含まない（report は元手が起点）。
SELECT s.run_id, s.mode, r.status, s.exchange, s.strategy, r.parent_run_id, r.note,
       r.interval,
       datetime(r.started_at / 1000 + 32400, 'unixepoch') AS started_jst,
       datetime(r.finished_at / 1000 + 32400, 'unixepoch') AS finished_jst,
       s.initial_jpy, s.final_deposited_jpy AS deposited_jpy, s.final_total_jpy,
       s.pnl_jpy, s.total_return,
       s.max_drawdown, s.avg_max_weight,
       s.fill_count, s.fee_total_jpy, s.slippage_total_jpy,
       s.staking_income_jpy, s.lending_income_jpy, s.scenario_loss_jpy,
       r.failure_reason, s.params_json
FROM v_run_summary s
JOIN runs r ON r.run_id = s.run_id
ORDER BY s.run_id DESC
