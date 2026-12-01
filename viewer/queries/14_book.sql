-- title: デモの板（半スプレッド・滑り）
-- description: デモで約定に使った板ごとの半スプレッド率と、notional（円）を成行で売買したときの滑り率（book-stats 相当。浮動小数で計算するので、細かい値は book-stats コマンドで確かめる）。記録した段数で消化しきれない板の滑り率は空。
WITH snaps AS (
    SELECT ROW_NUMBER() OVER (ORDER BY ts, bids_json, asks_json) AS sid, ts, bids_json, asks_json
    FROM (SELECT DISTINCT b.ts, b.bids_json, b.asks_json
          FROM book_snapshots b
          WHERE b.exchange = :exchange AND b.pair = :pair
            AND EXISTS (SELECT 1 FROM fills f WHERE f.book_snapshot_id = b.snapshot_id))
),
asks AS (
    SELECT s.sid, CAST(json_extract(a.value, '$[0]') AS REAL) AS p, CAST(json_extract(a.value, '$[1]') AS REAL) AS q
    FROM snaps s, json_each(s.asks_json) a
),
bids AS (
    SELECT s.sid, CAST(json_extract(b.value, '$[0]') AS REAL) AS p, CAST(json_extract(b.value, '$[1]') AS REAL) AS q
    FROM snaps s, json_each(s.bids_json) b
),
top AS (
    SELECT s.sid, s.ts,
           (SELECT MIN(p) FROM asks a WHERE a.sid = s.sid) AS ask,
           (SELECT MAX(p) FROM bids b WHERE b.sid = s.sid) AS bid
    FROM snaps s
),
buy AS (
    SELECT sid, SUM(take_jpy) AS used_jpy, SUM(take_jpy / p) AS used_qty
    FROM (SELECT sid, p, MIN(p * q, MAX(CAST(:notional AS REAL) - COALESCE(before, 0), 0)) AS take_jpy
          FROM (SELECT sid, p, q,
                       SUM(p * q) OVER (PARTITION BY sid ORDER BY p
                                        ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS before
                FROM asks))
    GROUP BY sid
),
sell AS (
    SELECT sid, MAX(target) AS target, SUM(take_qty) AS used_qty, SUM(take_qty * p) AS used_jpy
    FROM (SELECT sid, p, target, MIN(q, MAX(target - COALESCE(before, 0), 0)) AS take_qty
          FROM (SELECT b.sid, b.p, b.q, t.target,
                       SUM(b.q) OVER (PARTITION BY b.sid ORDER BY b.p DESC
                                      ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS before
                FROM bids b
                JOIN (SELECT sid, CAST(:notional AS REAL) / ((ask + bid) / 2) AS target FROM top) t
                  ON t.sid = b.sid))
    GROUP BY sid
)
SELECT datetime(t.ts / 1000 + 32400, 'unixepoch') AS jst_time,
       t.ask, t.bid,
       (t.ask - t.bid) / 2 / ((t.ask + t.bid) / 2) AS half_spread,
       -- 買いは book-stats と同じく、使った金額が notional の 0.999999 倍以上なら足りるとする
       CASE WHEN buy.used_jpy >= CAST(:notional AS REAL) * 0.999999 AND buy.used_qty > 0
            THEN (buy.used_jpy / buy.used_qty) / t.ask - 1 END AS buy_slippage,
       -- 売りは book-stats では数量が目標以上のときだけ出す。ここでは浮動小数の足し算・割り算の誤差
       -- （1 回あたり相対 1e-16 程度）の分だけ許し、許す幅は相対 1e-14 とする。これより小さい不足
       -- （例: 目標 10 万に対し 1e-9 未満の不足）は浮動小数では見分けられないので、book-stats で確かめる
       CASE WHEN sell.used_qty >= sell.target * (1 - 1e-14) AND sell.used_qty > 0
            THEN 1 - (sell.used_jpy / sell.used_qty) / t.bid END AS sell_slippage
FROM top t
LEFT JOIN buy ON buy.sid = t.sid
LEFT JOIN sell ON sell.sid = t.sid
WHERE t.ask IS NOT NULL AND t.bid IS NOT NULL
ORDER BY t.ts
