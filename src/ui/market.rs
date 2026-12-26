//! ホームの値動き：直近 1 年の日足のローソク足（#119）。
//!
//! - 出すペアの日足が直近 1 年で足りなければ、公開 API から取得して保存する（`fetch` と同じ取得元）。
//!   足りていればネットワークに出ない。取得を試すのはペアごとに 1 日 1 回まで。
//! - 保存するのは確定した足だけ（形成中の今日の足は保存しない、`setup` と同じ）。
//! - 値動きを見せるだけにし、売買の判断を促す表示は付けない。

use std::fmt::Write as _;

use rusqlite::Connection;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;

use super::{App, Form, PublicApi, esc};
use crate::catalog::sync;
use crate::domain::time::DAY_MS;
use crate::domain::{Candle, Interval, TimeRange, Timestamp};
use crate::storage::candles;
use crate::{Result, market_data};

/// 日足がまだないときに出すペア。
pub(super) const DEFAULT_PAIR: (&str, &str) = ("bitbank", "btc_jpy");
/// 出す期間（直近 1 年）。
const SPAN_MS: i64 = 365 * DAY_MS;
const INTERVAL: Interval = Interval::Day1;

/// 取引所とペア。
type Pair = (String, String);

/// 日足のあるペア（取引所・ペアの順）。
fn daily_pairs(conn: &Connection) -> Result<Vec<Pair>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT exchange, pair FROM candles WHERE interval = ?1 ORDER BY exchange, pair",
    )?;
    let rows = stmt.query_map([INTERVAL.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 選べるペアと、出すペア（`want` は `取引所 ペア`）。
///
/// 日足がまだなければ [`DEFAULT_PAIR`] だけ。あれば日足のあるペアから選び、既定は
/// [`DEFAULT_PAIR`]（日足があれば）か最初のペア。
fn choose(conn: &Connection, want: Option<&str>) -> Result<(Vec<Pair>, Pair)> {
    let mut pairs = daily_pairs(conn)?;
    let default = (DEFAULT_PAIR.0.to_string(), DEFAULT_PAIR.1.to_string());
    if pairs.is_empty() {
        pairs.push(default.clone());
    }
    let wanted = want
        .and_then(|w| w.split_once(' '))
        .map(|(e, p)| (e.to_string(), p.to_string()))
        .filter(|w| pairs.contains(w));
    let shown = wanted.unwrap_or_else(|| {
        if pairs.contains(&default) {
            default
        } else {
            pairs[0].clone()
        }
    });
    Ok((pairs, shown))
}

/// 直近 1 年の日足が足りないか（まだない・最後の確定した足がない・1 年前の分がない）。
fn needs_fetch(conn: &Connection, (exchange, pair): (&str, &str), now: Timestamp) -> Result<bool> {
    let from = now.0 - SPAN_MS;
    let (first, last): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT MIN(open_time), MAX(open_time) FROM candles
         WHERE exchange = ?1 AND pair = ?2 AND interval = ?3 AND open_time >= ?4",
        rusqlite::params![exchange, pair, INTERVAL.as_str(), from],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(true);
    };
    // 最後の足が閉じてから 1 日より空いていれば、確定した足が足りない
    let missing_recent = last + 2 * DAY_MS <= now.0;
    // 1 年前の分（数日のずれは許す）がなければ、前の期間が足りない
    let missing_old = first > from + 3 * DAY_MS;
    Ok(missing_recent || missing_old)
}

/// 前に取得を試した時刻から、日足の区切り（UTC の 0 時。bitbank の日足は日本時間の 9 時に確定する）を
/// 越えたか。起動したままでも、新しい日足が確定すれば取り直し、取得は 1 日 1 回までにする。
fn may_try(last: Option<Timestamp>, now: Timestamp) -> bool {
    last.is_none_or(|t| now.0.div_euclid(DAY_MS) > t.0.div_euclid(DAY_MS))
}

/// 足りなければ取得して保存する。取得したときは、何をしたかを返す。
fn ensure(
    conn: &Connection,
    public: &dyn PublicApi,
    (exchange, pair): (&str, &str),
    now: Timestamp,
) -> Result<Option<String>> {
    if !needs_fetch(conn, (exchange, pair), now)? {
        return Ok(None);
    }
    let mut done = Vec::new();
    let registered: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM instruments WHERE exchange = ?1 AND pair = ?2",
        [exchange, pair],
        |r| r.get(0),
    )?;
    if !registered {
        // そのペアだけを登録する（`catalog sync` と同じ。今の手数料の行も入る）
        let api = public.conditions(exchange)?;
        let opts = sync::SyncOptions {
            register: true,
            pairs: Some(vec![pair.to_string()]),
            ..sync::SyncOptions::default()
        };
        sync::apply(conn, &api, now, &opts)?;
        market_data::ensure_instrument(conn, exchange, pair)?;
        done.push("売買ペアと今の手数料を登録し".to_string());
    }
    let src = public.candles(exchange)?;
    let range = TimeRange::new(Timestamp(now.0 - SPAN_MS), now)?;
    let mut got = src.fetch(pair, INTERVAL, range)?;
    got.retain(|c| c.close_time(INTERVAL) <= now);
    let n = candles::upsert_candles(
        conn,
        exchange,
        pair,
        INTERVAL,
        &got,
        &format!("{exchange}_public"),
        now,
    )?;
    done.push(format!("日足 {n} 本を保存しました"));
    Ok(Some(format!(
        "表示のために、{exchange} の公開 API から {} の{}",
        pair_label(pair),
        done.join("、")
    )))
}

/// ペアの表記（`btc_jpy` → `BTC/JPY`）。
pub(super) fn pair_label(pair: &str) -> String {
    pair.to_uppercase().replace('_', "/")
}

/// 価格の表示（1,000 円以上は整数、それより小さければ `decimals` 桁まで）。
fn price(v: f64, decimals: usize) -> String {
    let s = format!("{:.*}", decimals, v.abs());
    let (int, frac) = s.split_once('.').map_or((s.as_str(), ""), |(i, f)| (i, f));
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    format!("{}{out} 円", if v < 0.0 { "-" } else { "" })
}

/// 目盛りの刻みに合う小数の桁数。
fn decimals_for(step: f64) -> usize {
    if step >= 1.0 {
        0
    } else {
        (-step.log10().floor()).max(0.0) as usize
    }
}

/// 目盛りの切りのよい刻み（1・2・2.5・5 × 10 のべき乗のうち、`raw` 以上で最小のもの）。
fn nice_step(raw: f64) -> f64 {
    if !(raw.is_finite() && raw > 0.0) {
        return 1.0;
    }
    let mag = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * mag)
        .find(|s| *s >= raw)
        .unwrap_or(10.0 * mag)
}

fn f(d: Decimal) -> f64 {
    d.to_f64().unwrap_or(0.0)
}

/// 期間の要約（終値・変化率・始値・高値・安値）を、数字のカードで並べる（#138）。
fn summary_html(cs: &[Candle]) -> String {
    use super::theme::{Kpi, kpis_html, sign_class};
    let (Some(first), Some(last)) = (cs.first(), cs.last()) else {
        return String::new();
    };
    let high = cs.iter().max_by_key(|c| c.high).unwrap_or(first);
    let low = cs.iter().min_by_key(|c| c.low).unwrap_or(first);
    let change = if first.open.is_zero() {
        "-".to_string()
    } else {
        super::theme::pct((last.close - first.open) / first.open, true)
    };
    let d = decimals_for(nice_step(f(low.low).abs() / 1000.0));
    let day = |c: &Candle| c.open_time.to_jst_date();
    kpis_html(&[
        Kpi {
            label: "終値",
            value: price(f(last.close), d),
            sub: day(last),
            class: "",
        },
        Kpi {
            label: "期間の変化率",
            class: sign_class(&change),
            value: change,
            sub: format!("{}の始値から", day(first)),
        },
        Kpi {
            label: "始値",
            value: price(f(first.open), d),
            sub: day(first),
            class: "",
        },
        Kpi {
            label: "高値",
            value: price(f(high.high), d),
            sub: day(high),
            class: "",
        },
        Kpi {
            label: "安値",
            value: price(f(low.low), d),
            sub: day(low),
            class: "",
        },
    ])
}

/// ローソク足の SVG（日足を古い順に）。
fn candles_svg(cs: &[Candle], label: &str) -> String {
    let (w, h, left, right, top, bottom) = (900.0, 360.0, 96.0, 16.0, 12.0, 28.0);
    let lo = cs.iter().map(|c| f(c.low)).fold(f64::INFINITY, f64::min);
    let hi = cs
        .iter()
        .map(|c| f(c.high))
        .fold(f64::NEG_INFINITY, f64::max);
    let (mut y0, mut y1) = (lo, hi);
    if !(y0.is_finite() && y1.is_finite()) {
        return String::new();
    }
    if (y1 - y0).abs() < f64::EPSILON {
        y0 -= 1.0;
        y1 += 1.0;
    }
    let pad = (y1 - y0) * 0.04;
    let (y0, y1) = (y0 - pad, y1 + pad);
    let py = |y: f64| top + (y1 - y) / (y1 - y0) * (h - top - bottom);
    let slot = (w - left - right) / cs.len() as f64;
    let body = (slot * 0.6).max(1.0);
    let yb = h - bottom;
    let xr = w - right;
    let mut svg = format!(
        "<svg viewBox=\"0 0 {w} {h}\" width=\"{w}\" height=\"{h}\" role=\"img\" aria-label=\"{} の日足（直近 1 年）\">",
        esc(label)
    );
    // 横の目盛り線と価格
    let step = nice_step((y1 - y0) / 4.0);
    let dec = decimals_for(step);
    let mut v = (y0 / step).ceil() * step;
    while v <= y1 {
        let y = py(v);
        let _ = write!(
            svg,
            "<line x1=\"{left}\" y1=\"{y:.1}\" x2=\"{xr}\" y2=\"{y:.1}\" class=\"g\"/>\
             <text x=\"{tl}\" y=\"{ty:.1}\" text-anchor=\"end\" font-size=\"12\">{label}</text>",
            tl = left - 6.0,
            ty = y + 4.0,
            label = esc(&price(v, dec)),
        );
        v += step;
    }
    // 縦の目盛りと日付
    const TICKS: usize = 4;
    for i in 0..=TICKS {
        let idx = ((cs.len() - 1) * i) / TICKS;
        let x = left + slot * (idx as f64 + 0.5);
        let anchor = match i {
            0 => "start",
            i if i == TICKS => "end",
            _ => "middle",
        };
        let _ = write!(
            svg,
            "<line x1=\"{x:.1}\" y1=\"{top}\" x2=\"{x:.1}\" y2=\"{yb}\" class=\"g\"/>\
             <text x=\"{x:.1}\" y=\"{tx}\" text-anchor=\"{anchor}\" font-size=\"12\">{date}</text>",
            tx = h - 8.0,
            date = esc(&cs[idx].open_time.to_jst_date()),
        );
    }
    let _ = write!(
        svg,
        "<line x1=\"{left}\" y1=\"{top}\" x2=\"{left}\" y2=\"{yb}\" class=\"ax\"/>\
         <line x1=\"{left}\" y1=\"{yb}\" x2=\"{xr}\" y2=\"{yb}\" class=\"ax\"/>"
    );
    // ローソク（終値が始値以上なら UP、下なら DOWN の色）
    for (i, c) in cs.iter().enumerate() {
        let x = left + slot * (i as f64 + 0.5);
        let up = c.close >= c.open;
        let class = if up { "up" } else { "dn" };
        let (o, cl) = (py(f(c.open)), py(f(c.close)));
        let top_y = o.min(cl);
        let height = (o - cl).abs().max(1.0);
        let _ = write!(
            svg,
            "<line x1=\"{x:.1}\" y1=\"{:.1}\" x2=\"{x:.1}\" y2=\"{:.1}\" class=\"{class}\"/>\
             <rect x=\"{:.1}\" y=\"{top_y:.1}\" width=\"{body:.1}\" height=\"{height:.1}\" class=\"{class}\"/>",
            py(f(c.high)),
            py(f(c.low)),
            x - body / 2.0,
        );
    }
    svg.push_str("</svg>");
    svg
}

impl App {
    /// ホームの値動きの節（足りなければ取得してから描く）。
    pub(super) fn market_html(&mut self, query: &Form) -> Result<String> {
        let now = super::conditions::now();
        let (pairs, (exchange, pair)) = choose(self.db.conn(), query.get("pair"))?;
        let label = format!("{exchange} {}", pair_label(&pair));
        let mut b = String::from("<h2>値動き（直近 1 年の日足）</h2>");
        // ペアの選択（書き込まないので GET。合言葉のパスの下へ送る）
        if pairs.len() > 1 {
            let opts: String = pairs
                .iter()
                .map(|(e, p)| {
                    let v = format!("{e} {p}");
                    let sel = if (e, p) == (&exchange, &pair) {
                        " selected"
                    } else {
                        ""
                    };
                    format!(
                        "<option value=\"{}\"{sel}>{} {}</option>",
                        esc(&v),
                        esc(e),
                        esc(&pair_label(p))
                    )
                })
                .collect();
            let _ = write!(
                b,
                "<form method=\"get\" action=\"{}\"><label>ペア <select name=\"pair\">{opts}</select></label> <button type=\"submit\">表示</button></form>",
                self.link("")
            );
        }
        // 足りなければ取得する（ペアごとに 1 日 1 回まで。バックテストの間は書き込まない）
        let mut notes = Vec::new();
        let key = (exchange.clone(), pair.clone());
        if self.home_fetch && may_try(self.fetched.get(&key).copied(), now) {
            if self.backtest_running() {
                notes.push("バックテストを動かしている間は、日足を取得しません。終わってから、もう一度開いてください。".to_string());
            } else {
                self.fetched.insert(key, now);
                match ensure(
                    self.db.conn(),
                    self.public.as_ref(),
                    (&exchange, &pair),
                    now,
                ) {
                    Ok(Some(m)) => notes.push(m),
                    Ok(None) => {}
                    Err(e) => notes.push(format!(
                        "日足を取得できませんでした（あるぶんだけで描きます。次の日足が確定した後に開くと、もう一度取得します）: {e}"
                    )),
                }
            }
        }
        let range = TimeRange::new(Timestamp(now.0 - SPAN_MS), now)?;
        let cs = candles::load_candles(self.db.conn(), &exchange, &pair, INTERVAL, range)?;
        if cs.is_empty() {
            let _ = write!(
                b,
                "<p>{} の日足がまだありません。<a href=\"{}\">初回セットアップ</a>か<a href=\"{}\">ローソク足</a>のページで取得できます。</p>",
                esc(&label),
                self.link("setup"),
                self.link("candles")
            );
        } else {
            b.push_str(&summary_html(&cs));
            let _ = write!(b, "<div class=\"wide\">{}</div>", candles_svg(&cs, &label));
            let _ = write!(
                b,
                "<p class=\"note\">{} の日足です（青は終値が始値以上の日、橙は下がった日）。値動きを示すだけで、売買を勧めるものではありません。</p>",
                esc(&label)
            );
        }
        for n in notes {
            let _ = write!(b, "<p class=\"note\">{}</p>", esc(&n));
        }
        Ok(b)
    }
}

/// 確かめに使う（テスト）。
#[cfg(test)]
fn latest(conn: &Connection, (exchange, pair): (&str, &str)) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension as _;
    Ok(conn
        .query_row(
            "SELECT MAX(open_time) FROM candles WHERE exchange = ?1 AND pair = ?2 AND interval = '1day'",
            [exchange, pair],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::conditions::tests::{env, get};

    fn get_home(app: &mut App, query: &str) -> String {
        let r = get(app, query);
        assert_eq!(r.status, 200);
        String::from_utf8(r.body).unwrap()
    }

    /// 日足がなければ取得して描き、2 回目は取得しない（#119）。
    #[test]
    fn home_fetches_missing_daily_candles_once() {
        let mut e = env("market");
        e.app.home_fetch = true;
        let page = get_home(&mut e.app, "");
        assert!(page.contains("値動き（直近 1 年の日足）"), "{page}");
        assert!(page.contains("売買ペアと今の手数料を登録し"), "{page}");
        assert!(page.contains("<svg"), "{page}");
        let conn = e.app.db.conn();
        let now = crate::ui::conditions::now();
        // 確定した足だけを保存する（最後の足は今より前に閉じている）
        let last = latest(conn, DEFAULT_PAIR).unwrap().unwrap();
        assert!(last + DAY_MS <= now.0);
        assert!(!needs_fetch(conn, DEFAULT_PAIR, now).unwrap());
        // 2 回目は取得しない
        let page = get_home(&mut e.app, "");
        assert!(!page.contains("保存しました"), "{page}");
        assert!(page.contains("<svg"), "{page}");
    }

    /// 取得しない設定（テストの既定）なら、ネットワークに出ずに案内だけを出す。
    #[test]
    fn home_without_fetch_shows_guidance() {
        let mut e = env("market-off");
        let page = get_home(&mut e.app, "");
        assert!(page.contains("の日足がまだありません"), "{page}");
        assert!(!page.contains("<svg"), "{page}");
    }

    /// 起動したままでも、日足の区切りを越えれば取り直す（1 日 1 回まで）。
    #[test]
    fn may_try_once_per_daily_close() {
        let day = 20_000 * DAY_MS;
        assert!(may_try(None, Timestamp(day)));
        // 同じ日のうちは試さない
        assert!(!may_try(
            Some(Timestamp(day + 1)),
            Timestamp(day + DAY_MS - 1)
        ));
        // 区切り（UTC の 0 時）を越えたら試す
        assert!(may_try(
            Some(Timestamp(day + DAY_MS - 1)),
            Timestamp(day + DAY_MS)
        ));
    }

    #[test]
    fn needs_fetch_checks_recent_and_old_candles() {
        let e = env("market-need");
        let conn = e.app.db.conn();
        let now = Timestamp(1_800_000_000_000);
        let p = ("bitbank", "btc_jpy");
        assert!(needs_fetch(conn, p, now).unwrap());
        crate::catalog::sync::apply(
            conn,
            &crate::ui::conditions::tests::api(),
            now,
            &sync::SyncOptions {
                register: true,
                ..Default::default()
            },
        )
        .unwrap();
        let day = |from: i64, to: i64| -> Vec<Candle> {
            (from..to)
                .map(|i| Candle {
                    open_time: Timestamp(now.0 - i * DAY_MS),
                    open: Decimal::ONE,
                    high: Decimal::ONE,
                    low: Decimal::ONE,
                    close: Decimal::ONE,
                    volume: Decimal::ONE,
                })
                .collect()
        };
        let store = |cs: &[Candle]| {
            candles::upsert_candles(conn, "bitbank", "btc_jpy", INTERVAL, cs, "t", now).unwrap();
        };
        // 最近の分だけ → 1 年前の分が足りない
        store(&day(1, 30));
        assert!(needs_fetch(conn, p, now).unwrap());
        // 1 年分そろった
        store(&day(1, 365));
        assert!(!needs_fetch(conn, p, now).unwrap());
        // 時間が進んで、確定した足が足りなくなった
        assert!(needs_fetch(conn, p, Timestamp(now.0 + 2 * DAY_MS)).unwrap());
    }

    #[test]
    fn choose_prefers_default_and_known_pairs() {
        let e = env("market-choose");
        let conn = e.app.db.conn();
        let (pairs, shown) = choose(conn, Some("gmo BTC")).unwrap();
        assert_eq!(pairs, vec![("bitbank".into(), "btc_jpy".into())]);
        assert_eq!(shown, ("bitbank".into(), "btc_jpy".into()));
    }

    #[test]
    fn price_and_svg() {
        assert_eq!(price(12_345_678.4, 0), "12,345,678 円");
        assert_eq!(price(0.1234, 3), "0.123 円");
        assert_eq!(decimals_for(0.05), 2);
        let cs: Vec<Candle> = (0..3)
            .map(|i| Candle {
                open_time: Timestamp(i * DAY_MS),
                open: Decimal::from(100 + i),
                high: Decimal::from(110 + i),
                low: Decimal::from(90 + i),
                close: Decimal::from(105 - 10 * i),
                volume: Decimal::ONE,
            })
            .collect();
        let svg = candles_svg(&cs, "bitbank BTC/JPY");
        assert_eq!(svg.matches("<rect").count(), 3);
        assert!(svg.contains("class=\"up\"") && svg.contains("class=\"dn\""));
        let s = summary_html(&cs);
        assert!(s.contains("-15.0%"), "{s}");
    }
}
