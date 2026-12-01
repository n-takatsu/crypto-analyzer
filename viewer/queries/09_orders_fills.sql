-- title: 注文と約定
-- description: 実行の注文と、その約定（価格・数量・手数料・滑り）。約定のない注文（拒否など）も示す。
SELECT o.order_id, datetime(o.ts / 1000 + 32400, 'unixepoch') AS jst_time,
       o.pair, o.side, o.order_type, o.status, o.reject_reason,
       o.requested_qty, o.requested_jpy,
       f.fill_id, f.price, f.qty, f.fee_jpy, f.fee_rate, f.liquidity, f.ref_price, f.slippage_jpy,
       f.book_snapshot_id
FROM orders o
LEFT JOIN fills f ON f.order_id = o.order_id
WHERE o.run_id = :run_id
ORDER BY o.ts, o.order_id, f.fill_id
