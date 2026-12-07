//! 記録した板（`book_snapshots`）の集計。バックテストの約定モデル（半スプレッド・滑り）の初期値を見直す材料にする。
//!
//! - 半スプレッド率: (最良売り気配 − 最良買い気配) ÷ 2 ÷ 仲値
//! - 滑り率（買い）: 指定した金額を成行で買ったときの平均約定価格 ÷ 最良売り気配 − 1
//! - 滑り率（売り）: 指定した金額相当（仲値で換算した数量）を成行で売ったときの 1 − 平均約定価格 ÷ 最良買い気配
//!
//! 記録した段数で金額を消化しきれない板は、滑り率の集計から除いて件数だけを数える。

use rusqlite::Connection;
use rust_decimal::Decimal;

use crate::Result;
use crate::domain::Timestamp;
use crate::market_data::book::{OrderBook, walk_budget, walk_qty};

/// 値の分布の要約。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summary {
    pub count: usize,
    pub mean: Decimal,
    pub median: Decimal,
    pub max: Decimal,
}

fn summarize(mut v: Vec<Decimal>) -> Option<Summary> {
    if v.is_empty() {
        return None;
    }
    v.sort();
    let n = v.len();
    let median = if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / Decimal::TWO
    };
    Some(Summary {
        count: n,
        mean: v.iter().sum::<Decimal>() / Decimal::from(n),
        median,
        max: v[n - 1],
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct BookStats {
    pub exchange: String,
    pub pair: String,
    pub notional_jpy: Decimal,
    pub snapshots: usize,
    pub first: Option<Timestamp>,
    pub last: Option<Timestamp>,
    pub half_spread: Option<Summary>,
    pub buy_slippage: Option<Summary>,
    pub sell_slippage: Option<Summary>,
    /// 記録した段数で金額を消化しきれなかった板の数（買い・売り）。
    pub insufficient_buy: usize,
    pub insufficient_sell: usize,
}

/// 取引所・ペアごとに、記録した板を集計する。約定に結び付いた板（`fills.book_snapshot_id`）だけを使い、
/// 同じ時刻・内容の板（複数パターンの比較で候補ごとに記録したもの）は 1 件として数える。
pub fn book_stats(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    notional_jpy: Decimal,
) -> Result<BookStats> {
    let mut stmt = conn.prepare(
        // 複数パターンの比較では、同じ板を候補ごとに記録するので、同じ時刻・内容の板は 1 件として数える
        "SELECT DISTINCT b.ts, b.bids_json, b.asks_json FROM book_snapshots b
         WHERE b.exchange = ?1 AND b.pair = ?2
           AND EXISTS (SELECT 1 FROM fills f WHERE f.book_snapshot_id = b.snapshot_id)
         ORDER BY b.ts",
    )?;
    let rows = stmt.query_map([exchange, pair], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut st = BookStats {
        exchange: exchange.to_string(),
        pair: pair.to_string(),
        notional_jpy,
        snapshots: 0,
        first: None,
        last: None,
        half_spread: None,
        buy_slippage: None,
        sell_slippage: None,
        insufficient_buy: 0,
        insufficient_sell: 0,
    };
    let (mut hs, mut buys, mut sells) = (Vec::new(), Vec::new(), Vec::new());
    for row in rows {
        let (ts, bids, asks) = row?;
        let book = OrderBook::new(
            exchange,
            pair,
            Timestamp(ts),
            OrderBook::levels_from_json(&asks)?,
            OrderBook::levels_from_json(&bids)?,
        )?;
        st.snapshots += 1;
        st.first.get_or_insert(book.ts);
        st.last = Some(book.ts);
        let (Some(ask), Some(bid), Some(mid)) = (book.best_ask(), book.best_bid(), book.mid())
        else {
            continue;
        };
        hs.push((ask - bid) / Decimal::TWO / mid);
        if notional_jpy <= Decimal::ZERO {
            continue;
        }
        let w = walk_budget(&book.asks, notional_jpy, Decimal::ZERO);
        match w.avg_price() {
            // 記録した段で金額を使い切れなければ厚み不足
            Some(avg) if w.notional >= notional_jpy * Decimal::new(999_999, 6) => {
                buys.push(avg / ask - Decimal::ONE)
            }
            _ => st.insufficient_buy += 1,
        }
        let qty = notional_jpy / mid;
        let w = walk_qty(&book.bids, qty);
        match w.avg_price() {
            Some(avg) if w.qty >= qty => sells.push(Decimal::ONE - avg / bid),
            _ => st.insufficient_sell += 1,
        }
    }
    st.half_spread = summarize(hs);
    st.buy_slippage = summarize(buys);
    st.sell_slippage = summarize(sells);
    Ok(st)
}

/// 集計結果を表示用の文字列にする。
pub fn book_stats_text(st: &BookStats) -> String {
    let pct = |v: Decimal| format!("{}%", (v * Decimal::ONE_HUNDRED).round_dp(4));
    let line = |name: &str, s: &Option<Summary>| match s {
        Some(s) => format!(
            "  {name}: 平均 {} / 中央値 {} / 最大 {}（{} 件）\n",
            pct(s.mean),
            pct(s.median),
            pct(s.max),
            s.count
        ),
        None => format!("  {name}: 記録なし\n"),
    };
    let mut out = format!(
        "{} {} の板: {} 件（{} 〜 {}）\n",
        st.exchange,
        st.pair,
        st.snapshots,
        st.first
            .map(|t| t.to_jst_string())
            .unwrap_or_else(|| "-".into()),
        st.last
            .map(|t| t.to_jst_string())
            .unwrap_or_else(|| "-".into()),
    );
    out.push_str(&line("半スプレッド率", &st.half_spread));
    out.push_str(&line(
        &format!("滑り率（{} 円の買い）", st.notional_jpy.round_dp(0)),
        &st.buy_slippage,
    ));
    out.push_str(&line(
        &format!("滑り率（{} 円の売り）", st.notional_jpy.round_dp(0)),
        &st.sell_slippage,
    ));
    if st.insufficient_buy + st.insufficient_sell > 0 {
        out.push_str(&format!(
            "  記録した段数で金額を消化しきれなかった板: 買い {} 件・売り {} 件（滑り率の集計から除外）\n",
            st.insufficient_buy, st.insufficient_sell
        ));
    }
    out.push_str(
        "※ 実行設定の [exec_model] の half_spread_rate・slippage_rate を見直す材料です。記録した時間帯に偏りがあれば値も偏ります。\n",
    );
    out
}
