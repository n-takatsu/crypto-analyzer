-- title: 実行の一覧と要約
-- description: すべての実行の状態・戦略・最終評価額・損益・損益率・最大ドローダウン・手数料など（v_run_summary）。時刻は JST。損益は最終評価額から元手と入金の累計を引いた額。入金のある実行（積立など）の損益率は空欄で、時間加重の損益率は report で確かめる。
SELECT s.run_id, s.mode, r.status, s.exchange, s.strategy, r.parent_run_id, r.note,
       r.interval,
       datetime(r.started_at / 1000 + 32400, 'unixepoch') AS started_jst,
       datetime(r.finished_at / 1000 + 32400, 'unixepoch') AS finished_jst,
       s.initial_jpy, d.deposited_jpy, s.final_total_jpy,
       s.final_total_jpy - COALESCE(NULLIF(d.deposited_jpy, 0), s.initial_jpy) AS pnl_jpy,
       -- 元手に対する損益率は、入金のない実行だけに出す（入金があると、入金額まで損益率に入るため）
       CASE WHEN EXISTS (SELECT 1 FROM deposits x WHERE x.run_id = s.run_id) THEN NULL
            ELSE s.total_return END AS total_return,
       s.max_drawdown, s.avg_max_weight,
       s.fill_count, s.fee_total_jpy, s.slippage_total_jpy,
       s.staking_income_jpy, s.lending_income_jpy, s.scenario_loss_jpy,
       r.failure_reason, s.params_json
FROM v_run_summary s
JOIN runs r ON r.run_id = s.run_id
-- 最後の記録の、元手と入金の累計
LEFT JOIN (SELECT run_id, CAST(deposited_jpy AS REAL) AS deposited_jpy,
                  ROW_NUMBER() OVER (PARTITION BY run_id ORDER BY ts DESC) AS rn
           FROM equity_snapshots) d ON d.run_id = s.run_id AND d.rn = 1
ORDER BY s.run_id DESC
