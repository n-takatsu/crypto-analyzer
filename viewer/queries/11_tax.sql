-- title: 年別の実現損益と所得（移動平均法）
-- description: JST の暦年ごとの実現損益と、ステーキング報酬・貸借料（v_tax_yearly_moving_avg）。総平均法は report --total-average で出す。税額の見込みは参考値。
SELECT run_id, exchange, asset, jst_year, realized_pnl_jpy, staking_income_jpy, lending_income_jpy
FROM v_tax_yearly_moving_avg
WHERE run_id = :run_id
ORDER BY jst_year, asset
