-- title: 手数料・滑りの内訳
-- description: 実行ごとの約定回数と手数料・滑りの合計（v_fee_summary）。
SELECT f.run_id, r.strategy, f.fill_count, f.buy_count, f.sell_count,
       f.fee_total_jpy, f.slippage_total_jpy
FROM v_fee_summary f
JOIN runs r ON r.run_id = f.run_id
ORDER BY f.run_id DESC
