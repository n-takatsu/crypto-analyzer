//! 公開 API からの取引所の条件の取得と照合（#47、docs/architecture.md §4.4）。
//!
//! - bitbank `GET https://api.bitbank.cc/v1/spot/pairs`、GMOコイン `GET https://api.coin.z.com/public/v1/symbols`
//!   から、売買ペア・最小注文数量・数量と価格の刻み・現在の手数料を取得する。API キーは使わない。
//! - 取得した手数料は、その時点で有効な登録済みの行と比べる。一致すれば確かめた時刻を記録し
//!   （`fee_checks`）、違えば今回確かめた時刻から始まる行を足す。改定日は API では分からないので、
//!   前に確かめた時刻（なければ登録済みの行の適用開始）から今回までを「確かめられていない期間」として
//!   記録する（`fee_unverified_periods`）。その期間にかかるバックテストは止める（`Catalog::fee_at`）。
//! - 値が同じでも、前に確かめてからしきい値より長く空いていれば、その間に改定されて元の値に戻った
//!   場合を検出できないので、その期間を記録して知らせる（バックテストは止めない）。
//! - 過去の改定履歴は API で取れないため、手で書く条件ファイル（`catalog import`）で補う。
//!   本ツールが手数料などの既定値を持たない方針は変えない（取得した値には取得元と時刻を残す）。

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use rust_decimal::Decimal;
use serde::Deserialize;

use super::UnverifiedFeePeriod;
use crate::domain::{Asset, Timestamp, fmt_dec, parse_dec};
use crate::market_data::gmo;
use crate::{Error, Result};

pub const BITBANK_PAIRS_URL: &str = "https://api.bitbank.cc/v1/spot/pairs";
pub const GMO_SYMBOLS_URL: &str = "https://api.coin.z.com/public/v1/symbols";

/// 確かめずに空いた期間を記録する既定のしきい値（1 日）。
pub const DEFAULT_UNCHECKED_AFTER_MS: i64 = 86_400_000;

/// 公開 API から取得した、JPY 建ての売買ペア 1 つの条件。
#[derive(Debug, Clone, PartialEq)]
pub struct ApiPair {
    /// 本ツールのペア表記（例: `btc_jpy`）。
    pub pair: String,
    /// 銘柄（大文字。例: `BTC`）。
    pub base: Asset,
    pub min_order_qty: Option<Decimal>,
    pub qty_step: Option<Decimal>,
    pub price_step: Option<Decimal>,
    /// 現在の手数料（maker, taker）。JPY 建てで取れなければ `None`。
    pub fee: Option<(Decimal, Decimal)>,
    /// 取引所で売買できる状態か。
    pub enabled: bool,
}

/// 公開 API から取得した、取引所の条件。
#[derive(Debug, Clone, PartialEq)]
pub struct ApiConditions {
    pub exchange: String,
    /// 取引所の表示名（取引所を新しく登録するときだけ使う）。
    pub name: String,
    pub source_url: String,
    pub pairs: Vec<ApiPair>,
}

#[derive(Deserialize)]
struct BitbankEnvelope {
    success: i64,
    data: serde_json::Value,
}

#[derive(Deserialize)]
struct BitbankPairs {
    pairs: Vec<BitbankPair>,
}

#[derive(Deserialize)]
struct BitbankPair {
    name: String,
    base_asset: String,
    quote_asset: String,
    maker_fee_rate_base: String,
    taker_fee_rate_base: String,
    maker_fee_rate_quote: String,
    taker_fee_rate_quote: String,
    unit_amount: String,
    price_digits: u32,
    amount_digits: u32,
    is_enabled: bool,
}

/// 小数点以下の桁数から刻みを作る（例: 4 → 0.0001）。
fn step_of_digits(digits: u32) -> Result<Decimal> {
    Decimal::try_new(1, digits).map_err(|e| Error::Parse(format!("桁数 {digits}: {e}")))
}

/// bitbank の `/v1/spot/pairs` の応答を解釈する。JPY 建てのペアだけを返す。
pub fn parse_bitbank_pairs(body: &str) -> Result<Vec<ApiPair>> {
    let env: BitbankEnvelope = serde_json::from_str(body)?;
    if env.success != 1 {
        return Err(Error::Fetch(format!(
            "bitbank の売買ペアの応答がエラーです: {}",
            env.data
        )));
    }
    let data: BitbankPairs = serde_json::from_value(env.data)?;
    let mut out = Vec::new();
    for p in data.pairs {
        if p.quote_asset != "jpy" {
            continue;
        }
        // 手数料が base（暗号資産）建てで取られる体系には対応しない（§8.3）。JPY として計算しないよう取らない
        let base_fee_zero = parse_dec(&p.maker_fee_rate_base)?.is_zero()
            && parse_dec(&p.taker_fee_rate_base)?.is_zero();
        let fee = if base_fee_zero {
            Some((
                parse_dec(&p.maker_fee_rate_quote)?,
                parse_dec(&p.taker_fee_rate_quote)?,
            ))
        } else {
            None
        };
        out.push(ApiPair {
            pair: p.name,
            base: p.base_asset.to_uppercase(),
            min_order_qty: Some(parse_dec(&p.unit_amount)?),
            qty_step: Some(step_of_digits(p.amount_digits)?),
            price_step: Some(step_of_digits(p.price_digits)?),
            fee,
            enabled: p.is_enabled,
        });
    }
    Ok(out)
}

#[derive(Deserialize)]
struct GmoEnvelope {
    status: i64,
    #[serde(default)]
    data: serde_json::Value,
    #[serde(default)]
    messages: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GmoSymbol {
    symbol: String,
    min_order_size: String,
    size_step: String,
    tick_size: String,
    taker_fee: String,
    maker_fee: String,
}

/// GMOコインの `/public/v1/symbols` の応答を解釈する。現物（`BTC` など。`BTC_JPY` はレバレッジ取引）だけを返す。
pub fn parse_gmo_symbols(body: &str) -> Result<Vec<ApiPair>> {
    let env: GmoEnvelope = serde_json::from_str(body)?;
    if env.status != 0 {
        return Err(Error::Fetch(format!(
            "GMOコインの銘柄の応答がエラーです（status {}）: {}",
            env.status, env.messages
        )));
    }
    let data: Vec<GmoSymbol> = serde_json::from_value(env.data)?;
    let mut out = Vec::new();
    for s in data {
        if s.symbol.contains('_') {
            continue; // レバレッジ取引の銘柄
        }
        out.push(ApiPair {
            pair: format!("{}_jpy", s.symbol.to_lowercase()),
            base: s.symbol.to_uppercase(),
            min_order_qty: Some(parse_dec(&s.min_order_size)?),
            qty_step: Some(parse_dec(&s.size_step)?),
            price_step: Some(parse_dec(&s.tick_size)?),
            fee: Some((parse_dec(&s.maker_fee)?, parse_dec(&s.taker_fee)?)),
            enabled: true,
        });
    }
    Ok(out)
}

/// 応答の本文を解釈する関数。
type ParseFn = fn(&str) -> Result<Vec<ApiPair>>;

/// 取引所の公開 API から、売買ペアと現在の手数料を取得する（対応: bitbank, gmocoin）。
pub fn fetch(exchange: &str) -> Result<ApiConditions> {
    let (url, name, parse): (&str, &str, ParseFn) = match exchange {
        "bitbank" => (BITBANK_PAIRS_URL, "bitbank", parse_bitbank_pairs),
        gmo::EXCHANGE_ID => (GMO_SYMBOLS_URL, "GMOコイン", parse_gmo_symbols),
        other => {
            return Err(Error::Unsupported(format!(
                "取引所 {other} の条件の取得（対応: bitbank, {}）",
                gmo::EXCHANGE_ID
            )));
        }
    };
    let client = reqwest::blocking::Client::builder()
        .user_agent("crypto-analyzer")
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| Error::Fetch(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
    if !status.is_success() {
        return Err(Error::Fetch(format!("{url}: HTTP {status}")));
    }
    Ok(ApiConditions {
        exchange: exchange.to_string(),
        name: name.to_string(),
        source_url: url.to_string(),
        pairs: parse(&body)?,
    })
}

/// 照合の結果を、利用者に示す文にする（`catalog sync`・`setup`・操作画面で同じ文を使う）。
pub fn report_lines(exchange: &str, r: &SyncReport) -> Vec<String> {
    let mut lines = Vec::new();
    for a in &r.added {
        lines.push(match a.old {
            Some((om, ot)) => format!(
                "{exchange} {}: 手数料が登録済みの値（maker {} / taker {}）と違うため、今から maker {} / taker {} の行を足しました",
                a.pair,
                fmt_dec(om),
                fmt_dec(ot),
                fmt_dec(a.new.0),
                fmt_dec(a.new.1)
            ),
            None => format!(
                "{exchange} {}: 手数料 maker {} / taker {} を {} から有効な行として登録しました（これより前の期間は条件ファイルで補ってください）",
                a.pair,
                fmt_dec(a.new.0),
                fmt_dec(a.new.1),
                a.from.to_jst_string()
            ),
        });
    }
    for u in &r.periods {
        lines.push(format!("{exchange} {}: {}", u.pair, u.describe()));
    }
    for s in &r.skipped {
        lines.push(format!("{exchange} {s}"));
    }
    lines
}

/// 照合のしかた。
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// 取引所・銘柄・売買ペアを登録・更新する（`catalog sync`）。false なら、登録済みのペアの手数料だけを
    /// 確かめる（デモの起動時）。
    pub register: bool,
    /// 対象のペア（`None` なら API が返す JPY 建てのペアすべて）。
    pub pairs: Option<Vec<String>>,
    /// 前に確かめてから、これより長く空いていれば、その期間を記録する（ミリ秒）。
    pub unchecked_after_ms: i64,
    /// 手数料の行がまだないペアについて、取得した手数料をこの時刻から有効な行として登録する
    /// （利用者が「この時刻から変わっていない」とみなす場合。`catalog sync --since`）。その間は確かめて
    /// いないので、`unchecked` の期間として記録する。`None` なら今回確かめた時刻から。
    pub since: Option<Timestamp>,
}

impl Default for SyncOptions {
    fn default() -> Self {
        SyncOptions {
            register: false,
            pairs: None,
            unchecked_after_ms: DEFAULT_UNCHECKED_AFTER_MS,
            since: None,
        }
    }
}

/// 公開 API の値と違ったため、新しく足した手数料の行。
#[derive(Debug, Clone, PartialEq)]
pub struct FeeAdded {
    pub pair: String,
    /// それまで有効だった行の値（なければ `None`）。
    pub old: Option<(Decimal, Decimal)>,
    pub new: (Decimal, Decimal),
    /// 足した行の適用開始（今回確かめた時刻、または `--since` の時刻）。
    pub from: Timestamp,
}

/// 照合の結果。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SyncReport {
    /// 登録・更新した売買ペアの数。
    pub instruments: usize,
    /// 登録済みの値と一致した（確かめた時刻だけを記録した）ペアの数。
    pub confirmed: usize,
    pub added: Vec<FeeAdded>,
    /// 今回記録した、確かめられていない期間。
    pub periods: Vec<UnverifiedFeePeriod>,
    /// 照合しなかったペアと、その理由。
    pub skipped: Vec<String>,
}

/// 時刻 `now` に有効な手数料の行（`Catalog::fee_at` と同じく、ペア個別の指定を優先する）。
fn current_fee(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    now: Timestamp,
) -> Result<Option<(i64, Timestamp, Decimal, Decimal)>> {
    let row = conn
        .query_row(
            "SELECT fee_schedule_id, effective_from, maker_rate, taker_rate FROM fee_schedules
             WHERE exchange = ?1 AND (pair = ?2 OR pair IS NULL)
               AND effective_from <= ?3 AND (effective_to IS NULL OR effective_to > ?3)
             ORDER BY pair IS NULL, effective_from DESC, fee_schedule_id DESC LIMIT 1",
            params![exchange, pair, now.ms()],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(id, from, m, t)| Ok((id, Timestamp(from), parse_dec(&m)?, parse_dec(&t)?)))
        .transpose()
}

#[allow(clippy::too_many_arguments)]
fn record_period(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    changed: bool,
    from: Timestamp,
    now: Timestamp,
    old: Option<(Decimal, Decimal)>,
    new: Option<(Decimal, Decimal)>,
) -> Result<UnverifiedFeePeriod> {
    let text = |v: Option<(Decimal, Decimal)>| v.map(|(m, t)| (fmt_dec(m), fmt_dec(t)));
    let (o, n) = (text(old), text(new));
    // 期間の始まりに当てていた行の料率（後で、利用者が直したかを見分けるため）
    let start = text(current_fee(conn, exchange, pair, from)?.map(|(_, _, m, t)| (m, t)));
    conn.execute(
        "INSERT INTO fee_unverified_periods (exchange, pair, kind, period_from, period_to, detected_at,
                                             old_maker_rate, old_taker_rate, new_maker_rate, new_taker_rate,
                                             max_fee_schedule_id, start_maker_rate, start_taker_rate)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9,
                 (SELECT COALESCE(MAX(fee_schedule_id), 0) FROM fee_schedules), ?10, ?11)",
        params![
            exchange,
            pair,
            if changed { "changed" } else { "unchecked" },
            from.ms(),
            now.ms(),
            o.as_ref().map(|v| &v.0),
            o.as_ref().map(|v| &v.1),
            n.as_ref().map(|v| &v.0),
            n.as_ref().map(|v| &v.1),
            start.as_ref().map(|v| &v.0),
            start.as_ref().map(|v| &v.1),
        ],
    )?;
    Ok(UnverifiedFeePeriod {
        exchange: exchange.to_string(),
        pair: pair.to_string(),
        changed,
        from,
        to: now,
        detected_at: now,
        old,
        new,
        resolved: false,
    })
}

/// 取得した条件を登録し、手数料を照合する。全体を 1 つのトランザクションで行う。
pub fn apply(
    conn: &Connection,
    api: &ApiConditions,
    now: Timestamp,
    opts: &SyncOptions,
) -> Result<SyncReport> {
    let ex = api.exchange.as_str();
    if let Some(want) = &opts.pairs
        && let Some(p) = want
            .iter()
            .find(|p| !api.pairs.iter().any(|a| &a.pair == *p))
    {
        return Err(Error::NotFound(format!(
            "{ex} の公開 API に JPY 建ての売買ペア {p} がありません"
        )));
    }
    let tx = conn.unchecked_transaction()?;
    let mut report = SyncReport::default();
    if opts.register {
        tx.execute(
            "INSERT INTO exchanges (exchange, name, note) VALUES (?1, ?2, ?3)
             ON CONFLICT (exchange) DO NOTHING",
            params![ex, api.name, "公開 API から登録"],
        )?;
    }
    let note = format!(
        "公開 API で取得（{}、{}）",
        api.source_url,
        now.to_jst_string()
    );
    for p in &api.pairs {
        if opts
            .pairs
            .as_ref()
            .is_some_and(|want| !want.contains(&p.pair))
        {
            continue;
        }
        let registered: bool = tx.query_row(
            "SELECT COUNT(*) > 0 FROM instruments WHERE exchange = ?1 AND pair = ?2",
            params![ex, p.pair],
            |r| r.get(0),
        )?;
        if opts.register {
            if !p.enabled {
                report.skipped.push(format!(
                    "{}: 取引所で売買できない状態のため登録しません",
                    p.pair
                ));
                continue;
            }
            tx.execute(
                "INSERT INTO assets (asset) VALUES (?1) ON CONFLICT (asset) DO NOTHING",
                [&p.base],
            )?;
            let dec = |d: Option<Decimal>| d.map(fmt_dec);
            tx.execute(
                "INSERT INTO instruments (exchange, pair, base, min_order_qty, qty_step, price_step, note)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (exchange, pair) DO UPDATE SET min_order_qty = excluded.min_order_qty,
                   qty_step = excluded.qty_step, price_step = excluded.price_step",
                params![
                    ex,
                    p.pair,
                    p.base,
                    dec(p.min_order_qty),
                    dec(p.qty_step),
                    dec(p.price_step),
                    note
                ],
            )?;
            report.instruments += 1;
        } else if !registered {
            continue; // 登録していないペアは照合しない
        }
        let Some(fee) = p.fee else {
            report.skipped.push(format!(
                "{}: 手数料が JPY 建てでないため照合しません",
                p.pair
            ));
            continue;
        };
        let cur = current_fee(&tx, ex, &p.pair, now)?;
        let prev: Option<(i64, i64, String, String)> = tx
            .query_row(
                "SELECT fee_schedule_id, checked_at, maker_rate, taker_rate FROM fee_checks
                 WHERE exchange = ?1 AND pair = ?2",
                params![ex, p.pair],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((_, at, _, _)) = prev
            && at >= now.ms()
        {
            // 同じデータベースで、これより後の時刻の照合がすでに済んでいる（重なって走った照合が
            // 後から書き込み、照合した時刻を巻き戻さないようにする）
            report.skipped.push(format!(
                "{}: これより新しい照合（{}）がすでにあるため照合しません",
                p.pair,
                Timestamp(at).to_jst_string()
            ));
            continue;
        }
        // 今有効な行を、今と同じ料率のまま前に確かめた時刻。行の料率を同じ ID のまま直した後は、
        // 前の照合はその料率を確かめたものではないので当てにしない（PR #52 のレビュー）
        let mut same_prev = None;
        if let (Some((pid, at, pm, pt)), Some((id, _, m, t))) = (&prev, cur)
            && *pid == id
            && (parse_dec(pm)?, parse_dec(pt)?) == (m, t)
        {
            same_prev = Some(*at);
        }
        let checked_id = match cur {
            Some((id, from, m, t)) if (m, t) == fee => {
                // 値は同じ。前に確かめた時刻（この行をこの料率で確かめていなければ行の適用開始）から
                // 長く空いていれば、その間を記録する
                let since = same_prev.map_or(from, Timestamp);
                if since < now && now.ms() - since.ms() >= opts.unchecked_after_ms {
                    report.periods.push(record_period(
                        &tx, ex, &p.pair, false, since, now, None, None,
                    )?);
                }
                report.confirmed += 1;
                id
            }
            _ => {
                if let Some((_, from, m, t)) = cur {
                    // 改定された。前に確かめた時刻（この行を確かめていなければ行の適用開始）から今回までのどこか
                    let start = same_prev.map_or(from, Timestamp);
                    if start < now {
                        report.periods.push(record_period(
                            &tx,
                            ex,
                            &p.pair,
                            true,
                            start,
                            now,
                            Some((m, t)),
                            Some(fee),
                        )?);
                    }
                }
                // 行がまだ 1 つもないペアだけ、利用者が指定した時刻から有効とする（既存の行を覆わないように）
                let has_rows: bool = tx.query_row(
                    "SELECT COUNT(*) > 0 FROM fee_schedules WHERE exchange = ?1 AND (pair = ?2 OR pair IS NULL)",
                    params![ex, p.pair],
                    |r| r.get(0),
                )?;
                let from = match opts.since {
                    Some(s) if !has_rows && s < now => {
                        report
                            .periods
                            .push(record_period(&tx, ex, &p.pair, false, s, now, None, None)?);
                        s
                    }
                    _ => now,
                };
                let row_note = if from < now {
                    format!(
                        "{note}。{} から変わっていないとみなして登録（catalog sync --since）",
                        from.to_jst_string()
                    )
                } else {
                    note.clone()
                };
                tx.execute(
                    "INSERT INTO fee_schedules (exchange, pair, effective_from, effective_to, maker_rate, taker_rate,
                                                fee_currency, source_url, note)
                     VALUES (?1, ?2, ?3, NULL, ?4, ?5, 'JPY', ?6, ?7)",
                    params![
                        ex,
                        p.pair,
                        from.ms(),
                        fmt_dec(fee.0),
                        fmt_dec(fee.1),
                        api.source_url,
                        row_note
                    ],
                )?;
                report.added.push(FeeAdded {
                    pair: p.pair.clone(),
                    old: cur.map(|(_, _, m, t)| (m, t)),
                    new: fee,
                    from,
                });
                tx.last_insert_rowid()
            }
        };
        tx.execute(
            "INSERT INTO fee_checks (exchange, pair, fee_schedule_id, checked_at, maker_rate, taker_rate)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (exchange, pair) DO UPDATE SET fee_schedule_id = excluded.fee_schedule_id,
               checked_at = excluded.checked_at, maker_rate = excluded.maker_rate,
               taker_rate = excluded.taker_rate",
            params![ex, p.pair, checked_id, now.ms(), fmt_dec(fee.0), fmt_dec(fee.1)],
        )?;
    }
    tx.commit()?;
    Ok(report)
}

/// 銘柄リスト `name` を作り（なければ）、銘柄を加える（#47）。加えた銘柄は、いつの時点でもリストに
/// 入っているものとして扱う（`added_at` は 1970-01-01）。すでにリストにある銘柄はそのままにする。
/// 加えた銘柄の数を返す。
pub fn add_to_watchlist(conn: &Connection, name: &str, assets: &[String]) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO watchlists (name, note, created_at) VALUES (?1, NULL, ?2)
         ON CONFLICT (name) DO NOTHING",
        params![name, chrono::Utc::now().timestamp_millis()],
    )?;
    let id: i64 = tx.query_row(
        "SELECT watchlist_id FROM watchlists WHERE name = ?1",
        [name],
        |r| r.get(0),
    )?;
    let mut added = 0;
    for a in assets {
        let a = a.to_uppercase();
        let known: bool = tx.query_row(
            "SELECT COUNT(*) > 0 FROM assets WHERE asset = ?1",
            [&a],
            |r| r.get(0),
        )?;
        if !known {
            return Err(Error::NotFound(format!(
                "銘柄 {a}（先に catalog sync か catalog import で登録してください）"
            )));
        }
        let member: bool = tx.query_row(
            "SELECT COUNT(*) > 0 FROM watchlist_members WHERE watchlist_id = ?1 AND asset = ?2",
            params![id, a],
            |r| r.get(0),
        )?;
        if !member {
            tx.execute(
                "INSERT INTO watchlist_members (watchlist_id, asset, added_at, removed_at, reason)
                 VALUES (?1, ?2, 0, NULL, 'catalog sync で追加')",
                params![id, a],
            )?;
            added += 1;
        }
    }
    tx.commit()?;
    Ok(added)
}

/// 手数料の行がない期間 `[from, to)` に、`to` の時点で有効な行の率を、確かめずに当てる（#86）。
///
/// 行を足し、その期間を確かめていない期間（`unchecked`）として記録する（`catalog sync --since` と同じ
/// 扱い。計算はでき、結果には確かめていない期間の警告が出る）。当てた率（maker, taker）を返す。
/// 期間に行が重なるとき・`to` の時点で有効な行がないときはエラー（何も書かない）。
pub fn assume_fee_for_gap(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    from: Timestamp,
    to: Timestamp,
    now: Timestamp,
) -> Result<(Decimal, Decimal)> {
    if from >= to {
        return Err(Error::Invalid(
            "当てる期間の開始は、終わりより前にしてください".into(),
        ));
    }
    let span = format!("{}〜{}", from.to_jst_string(), to.to_jst_string());
    let tx = conn.unchecked_transaction()?;
    let overlap: bool = tx.query_row(
        "SELECT COUNT(*) > 0 FROM fee_schedules
         WHERE exchange = ?1 AND (pair = ?2 OR pair IS NULL)
           AND effective_from < ?4 AND (effective_to IS NULL OR effective_to > ?3)",
        params![exchange, pair, from.ms(), to.ms()],
        |r| r.get(0),
    )?;
    if overlap {
        return Err(Error::Invalid(format!(
            "{exchange} {pair} の {span} には手数料の行があります（行がない期間にだけ当てます）"
        )));
    }
    let Some((id, effective, maker, taker)) = current_fee(&tx, exchange, pair, to)? else {
        return Err(Error::Invalid(format!(
            "{exchange} {pair} は {span} の直後に有効な手数料の行がないため、当てる率がありません（「手数料の行を足す」で入れてください）"
        )));
    };
    let note = format!(
        "手数料の行 {id}（{} から有効）の率を、確かめずに {span} にも当てた（操作画面、#86）。取引所の公式のお知らせで確かめたら直す",
        effective.to_jst_string()
    );
    tx.execute(
        "INSERT INTO fee_schedules (exchange, pair, effective_from, effective_to, maker_rate, taker_rate,
                                    fee_currency, source_url, note)
         SELECT ?1, ?2, ?3, ?4, maker_rate, taker_rate, fee_currency, NULL, ?5
         FROM fee_schedules WHERE fee_schedule_id = ?6",
        params![exchange, pair, from.ms(), to.ms(), note, id],
    )?;
    let (m, t) = (fmt_dec(maker), fmt_dec(taker));
    tx.execute(
        "INSERT INTO fee_unverified_periods (exchange, pair, kind, period_from, period_to, detected_at,
                                             max_fee_schedule_id, start_maker_rate, start_taker_rate)
         VALUES (?1, ?2, 'unchecked', ?3, ?4, ?5,
                 (SELECT COALESCE(MAX(fee_schedule_id), 0) FROM fee_schedules), ?6, ?7)",
        params![exchange, pair, from.ms(), to.ms(), now.ms(), m, t],
    )?;
    tx.commit()?;
    Ok((maker, taker))
}

/// 手数料の行がない期間に仮の率を当てた結果（期間ごと）。
pub struct AssumedFee {
    pub from: Timestamp,
    pub to: Timestamp,
    /// 当てた率（maker, taker）。当てなかったときはその理由。
    pub result: Result<(Decimal, Decimal)>,
}

impl AssumedFee {
    /// 画面とコマンドに出す 1 行。
    pub fn line(&self, exchange: &str, pair: &str) -> String {
        let span = format!("{}〜{}", self.from.to_jst_date(), self.to.to_jst_date());
        match &self.result {
            Ok((m, t)) => format!(
                "{exchange} {pair}: 手数料の行がない {span} に、maker {}・taker {} を仮に当てました（確かめていない期間として記録）",
                fmt_dec(*m),
                fmt_dec(*t)
            ),
            Err(e) => {
                format!("{exchange} {pair}: 手数料の行がない {span} には当てませんでした（{e}）")
            }
        }
    }
}

/// `pair` の最も古いローソク足から `now` までの、手数料の行がない期間すべてに、
/// その期間の直後に有効な行の率を仮に当てる（#86 の手数料の画面のボタン、#90 のローソク足の保存の後）。
/// 期間ごとの結果を返す（行がない期間がなければ空）。
pub fn assume_fees_for_missing(
    conn: &Connection,
    exchange: &str,
    pair: &str,
    now: Timestamp,
) -> Result<Vec<AssumedFee>> {
    let first: Option<i64> = conn.query_row(
        "SELECT MIN(open_time) FROM candles WHERE exchange = ?1 AND pair = ?2",
        params![exchange, pair],
        |r| r.get(0),
    )?;
    let Some(first) = first.map(Timestamp).filter(|f| *f < now) else {
        return Ok(Vec::new());
    };
    let catalog = super::Catalog::load(conn)?;
    Ok(catalog
        .missing_fee_periods(exchange, pair, first, now)
        .into_iter()
        .map(|(from, to)| AssumedFee {
            from,
            to,
            result: assume_fee_for_gap(conn, exchange, pair, from, to, now),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::domain::dec;
    use crate::storage::Db;

    fn t(s: &str) -> Timestamp {
        Timestamp::parse(s).unwrap()
    }

    fn bitbank() -> ApiConditions {
        ApiConditions {
            exchange: "bitbank".into(),
            name: "bitbank".into(),
            source_url: BITBANK_PAIRS_URL.into(),
            pairs: parse_bitbank_pairs(include_str!(
                "../../tests/fixtures/bitbank_spot_pairs.json"
            ))
            .unwrap(),
        }
    }

    fn with_fee(mut api: ApiConditions, pair: &str, maker: &str, taker: &str) -> ApiConditions {
        for p in &mut api.pairs {
            if p.pair == pair {
                p.fee = Some((dec(maker), dec(taker)));
            }
        }
        api
    }

    fn register() -> SyncOptions {
        SyncOptions {
            register: true,
            ..SyncOptions::default()
        }
    }

    #[test]
    fn parse_bitbank_keeps_only_jpy_pairs() {
        let pairs = bitbank().pairs;
        let names: Vec<&str> = pairs.iter().map(|p| p.pair.as_str()).collect();
        assert_eq!(names, ["btc_jpy", "eth_jpy"]);
        let btc = &pairs[0];
        assert_eq!(btc.base, "BTC");
        assert_eq!(btc.min_order_qty, Some(dec("0.0001")));
        assert_eq!(btc.qty_step, Some(dec("0.0001")));
        assert_eq!(btc.price_step, Some(dec("1")));
        assert_eq!(btc.fee, Some((dec("0"), dec("0.001"))));
        assert_eq!(pairs[1].fee, Some((dec("-0.0002"), dec("0.0012"))));
    }

    #[test]
    fn parse_bitbank_skips_fees_in_base_currency() {
        let body = r#"{"success":1,"data":{"pairs":[{"name":"x_jpy","base_asset":"x","quote_asset":"jpy",
            "maker_fee_rate_base":"0.001","taker_fee_rate_base":"0","maker_fee_rate_quote":"0",
            "taker_fee_rate_quote":"0","unit_amount":"1","price_digits":3,"amount_digits":0,"is_enabled":true}]}}"#;
        let p = &parse_bitbank_pairs(body).unwrap()[0];
        assert_eq!(p.fee, None);
        assert_eq!(p.qty_step, Some(dec("1")));
        assert_eq!(p.price_step, Some(dec("0.001")));
        assert!(parse_bitbank_pairs(r#"{"success":0,"data":{"code":10000}}"#).is_err());
    }

    #[test]
    fn parse_gmo_keeps_only_spot_symbols() {
        let pairs =
            parse_gmo_symbols(include_str!("../../tests/fixtures/gmocoin_symbols.json")).unwrap();
        let names: Vec<&str> = pairs.iter().map(|p| p.pair.as_str()).collect();
        assert_eq!(names, ["btc_jpy", "eth_jpy"]);
        assert_eq!(pairs[0].base, "BTC");
        assert_eq!(pairs[0].min_order_qty, Some(dec("0.00001")));
        assert_eq!(pairs[0].fee, Some((dec("-0.0001"), dec("0.0005"))));
        assert!(
            parse_gmo_symbols(r#"{"status":5,"messages":[{"message_code":"ERR-5201"}]}"#).is_err()
        );
    }

    #[test]
    fn first_sync_registers_pairs_and_current_fees() {
        let db = Db::open_in_memory().unwrap();
        let r = apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        assert_eq!(r.instruments, 2);
        assert_eq!(r.added.len(), 2);
        assert!(r.periods.is_empty());
        let c = Catalog::load(db.conn()).unwrap();
        assert_eq!(c.instrument("bitbank", "ETH").unwrap().pair, "eth_jpy");
        assert_eq!(
            c.fee_at("bitbank", "btc_jpy", t("2026-01-02"))
                .unwrap()
                .taker,
            dec("0.001")
        );
        // 取得より前の手数料はない（過去は条件ファイルで補う）
        assert!(c.fee_at("bitbank", "btc_jpy", t("2025-12-31")).is_err());
        assert_eq!(
            c.missing_fee_periods("bitbank", "btc_jpy", t("2025-12-01"), t("2026-02-01")),
            [(t("2025-12-01"), t("2026-01-01"))]
        );
    }

    #[test]
    fn same_fee_only_updates_the_check_and_long_gaps_are_recorded() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        // 1 日未満なら記録しない
        let r = apply(
            db.conn(),
            &bitbank(),
            t("2026-01-01T12:00:00+09:00"),
            &SyncOptions::default(),
        )
        .unwrap();
        assert_eq!((r.confirmed, r.added.len(), r.periods.len()), (2, 0, 0));
        // 前に確かめてから 1 日以上空いた
        let r = apply(
            db.conn(),
            &bitbank(),
            t("2026-01-05"),
            &SyncOptions::default(),
        )
        .unwrap();
        assert_eq!(r.confirmed, 2);
        assert_eq!(r.periods.len(), 2);
        assert!(!r.periods[0].changed);
        assert_eq!(r.periods[0].from, t("2026-01-01T12:00:00+09:00"));
        let c = Catalog::load(db.conn()).unwrap();
        // 知らせるだけで、バックテストは止めない
        assert!(c.fee_at("bitbank", "btc_jpy", t("2026-01-03")).is_ok());
        assert_eq!(
            c.unverified_fee_periods(Some("bitbank"), None, t("2026-01-01"), t("2026-02-01"))
                .len(),
            2
        );
    }

    #[test]
    fn changed_fee_adds_a_row_and_blocks_until_the_revision_date_is_added() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        let api = with_fee(bitbank(), "btc_jpy", "-0.0002", "0.0012");
        let r = apply(db.conn(), &api, t("2026-03-01"), &SyncOptions::default()).unwrap();
        assert_eq!(r.confirmed, 1);
        assert_eq!(
            r.added,
            [FeeAdded {
                pair: "btc_jpy".into(),
                old: Some((dec("0"), dec("0.001"))),
                new: (dec("-0.0002"), dec("0.0012")),
                from: t("2026-03-01"),
            }]
        );
        // btc_jpy は改定（changed）、eth_jpy は値が同じで 2 か月空いた（unchecked）
        let kinds: Vec<(&str, bool)> = r
            .periods
            .iter()
            .map(|u| (u.pair.as_str(), u.changed))
            .collect();
        assert_eq!(kinds, [("btc_jpy", true), ("eth_jpy", false)]);
        assert_eq!(
            (r.periods[0].from, r.periods[0].to),
            (t("2026-01-01"), t("2026-03-01"))
        );

        let c = Catalog::load(db.conn()).unwrap();
        // 確かめられていない期間は止める。その前後は使える
        let e = c
            .fee_at("bitbank", "btc_jpy", t("2026-02-01"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("catalog gaps"), "{e}");
        assert!(c.fee_at("bitbank", "eth_jpy", t("2026-02-01")).is_ok());
        assert_eq!(
            c.fee_at("bitbank", "btc_jpy", t("2026-03-02"))
                .unwrap()
                .taker,
            dec("0.0012")
        );

        // 改定日（2026-02-10）からの行を条件ファイルで足すと、止めなくなる
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "bitbank"
pair = "btc_jpy"
effective_from = "2026-02-10"
maker_rate = "-0.0002"
taker_rate = "0.0012"
"#,
        )
        .unwrap();
        let c = Catalog::load(db.conn()).unwrap();
        assert_eq!(
            c.fee_at("bitbank", "btc_jpy", t("2026-02-01"))
                .unwrap()
                .taker,
            dec("0.001")
        );
        assert_eq!(
            c.fee_at("bitbank", "btc_jpy", t("2026-02-15"))
                .unwrap()
                .taker,
            dec("0.0012")
        );
        assert!(
            c.unverified_fee_periods(None, None, t("2026-01-01"), t("2026-04-01"))
                .iter()
                .all(|u| !u.blocks())
        );
    }

    #[test]
    fn an_exchange_wide_row_does_not_fill_a_pair_revision() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        let api = with_fee(bitbank(), "btc_jpy", "-0.0002", "0.0012");
        apply(db.conn(), &api, t("2026-03-01"), &SyncOptions::default()).unwrap();
        let blocked = |c: &Catalog| c.fee_at("bitbank", "btc_jpy", t("2026-02-01")).is_err();

        // ペア個別の行（sync が登録した行）が覆う時刻なので、取引所全体の行は fee_at に選ばれない。
        // これでは改定日を補ったことにならない（PR #52 のレビュー）
        let wide = r#"
[[fee_schedules]]
exchange = "bitbank"
effective_from = "2026-02-10"
maker_rate = "-0.0002"
taker_rate = "0.0012"
"#;
        crate::catalog::import::import_str(db.conn(), wide).unwrap();
        assert!(blocked(&Catalog::load(db.conn()).unwrap()));

        // ペアを書いた行なら補える
        crate::catalog::import::import_str(
            db.conn(),
            &wide.replace(
                "exchange = \"bitbank\"",
                "exchange = \"bitbank\"\npair = \"btc_jpy\"",
            ),
        )
        .unwrap();
        assert!(!blocked(&Catalog::load(db.conn()).unwrap()));
    }

    #[test]
    fn correcting_the_row_at_the_period_start_fills_the_period() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        let api = with_fee(bitbank(), "btc_jpy", "-0.0002", "0.0012");
        apply(db.conn(), &api, t("2026-03-01"), &SyncOptions::default()).unwrap();
        // 期間の始まり（2026-01-01）から、もう改定後だった。同じ effective_from で行を直す
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "bitbank"
pair = "btc_jpy"
effective_from = "2026-01-01"
maker_rate = "-0.0002"
taker_rate = "0.0012"
"#,
        )
        .unwrap();
        let c = Catalog::load(db.conn()).unwrap();
        assert_eq!(
            c.fee_at("bitbank", "btc_jpy", t("2026-02-01"))
                .unwrap()
                .taker,
            dec("0.0012")
        );
    }

    #[test]
    fn a_check_of_other_rates_is_not_trusted_after_the_row_is_corrected() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        apply(
            db.conn(),
            &bitbank(),
            t("2026-01-20"),
            &SyncOptions::default(),
        )
        .unwrap();
        // 同じ行（同じ ID）の料率を直す。2026-01-20 の照合は、この料率を確かめたものではない
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "bitbank"
pair = "btc_jpy"
effective_from = "2026-01-01"
maker_rate = "0"
taker_rate = "0.0015"
"#,
        )
        .unwrap();
        let r = apply(
            db.conn(),
            &bitbank(),
            t("2026-03-01"),
            &SyncOptions::default(),
        )
        .unwrap();
        let p = r.periods.iter().find(|u| u.pair == "btc_jpy").unwrap();
        assert!(p.changed);
        assert_eq!(p.from, t("2026-01-01"));
    }

    #[test]
    fn a_corrected_row_matching_the_api_is_unchecked_from_its_start() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        apply(
            db.conn(),
            &bitbank(),
            t("2026-01-20"),
            &SyncOptions::default(),
        )
        .unwrap();
        // 同じ行の料率を直し、API もその料率を返す。2026-01-20 の照合は直した料率を確かめていない
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "bitbank"
pair = "btc_jpy"
effective_from = "2026-01-01"
maker_rate = "0"
taker_rate = "0.0015"
"#,
        )
        .unwrap();
        let api = with_fee(bitbank(), "btc_jpy", "0", "0.0015");
        let r = apply(db.conn(), &api, t("2026-03-01"), &SyncOptions::default()).unwrap();
        assert!(r.added.is_empty());
        let p = r.periods.iter().find(|u| u.pair == "btc_jpy").unwrap();
        assert!(!p.changed);
        assert_eq!((p.from, p.to), (t("2026-01-01"), t("2026-03-01")));
    }

    #[test]
    fn no_empty_unchecked_period_with_a_zero_threshold() {
        let db = Db::open_in_memory().unwrap();
        // 確かめる時刻と同じ時刻から始まる、まだ確かめていない行
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[exchanges]]
exchange = "bitbank"
name = "bitbank"
[[assets]]
asset = "BTC"
[[instruments]]
exchange = "bitbank"
pair = "btc_jpy"
base = "BTC"
[[fee_schedules]]
exchange = "bitbank"
pair = "btc_jpy"
effective_from = "2026-01-01"
maker_rate = "0"
taker_rate = "0.001"
"#,
        )
        .unwrap();
        let opts = SyncOptions {
            unchecked_after_ms: 0,
            ..SyncOptions::default()
        };
        let r = apply(db.conn(), &bitbank(), t("2026-01-01"), &opts).unwrap();
        assert_eq!((r.confirmed, r.periods.len()), (1, 0));
    }

    #[test]
    fn an_older_check_does_not_move_the_check_time_back() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-05"), &register()).unwrap();
        // 先に始まった照合が、後から書き込もうとする
        let api = with_fee(bitbank(), "btc_jpy", "-0.0002", "0.0012");
        let r = apply(db.conn(), &api, t("2026-01-03"), &SyncOptions::default()).unwrap();
        assert_eq!((r.confirmed, r.added.len(), r.periods.len()), (0, 0, 0));
        assert_eq!(r.skipped.len(), 2);
        let at: i64 = db
            .conn()
            .query_row(
                "SELECT checked_at FROM fee_checks WHERE pair = 'btc_jpy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(Timestamp(at), t("2026-01-05"));
    }

    #[test]
    fn a_manual_row_never_checked_is_unverified_from_its_start() {
        let db = Db::open_in_memory().unwrap();
        apply(db.conn(), &bitbank(), t("2026-01-01"), &register()).unwrap();
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[fee_schedules]]
exchange = "bitbank"
effective_from = "2026-02-01"
maker_rate = "0"
taker_rate = "0.002"
"#,
        )
        .unwrap();
        // ペア個別の行（API で登録した行）が優先されるので、取引所全体の行とは比べない
        let r = apply(
            db.conn(),
            &bitbank(),
            t("2026-03-01"),
            &SyncOptions::default(),
        )
        .unwrap();
        assert_eq!((r.confirmed, r.added.len()), (2, 0));

        // 取引所全体の行しかない取引所では、その行の適用開始から確かめられていない
        let db = Db::open_in_memory().unwrap();
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[exchanges]]
exchange = "bitbank"
name = "bitbank"
[[assets]]
asset = "BTC"
[[instruments]]
exchange = "bitbank"
pair = "btc_jpy"
base = "BTC"
[[fee_schedules]]
exchange = "bitbank"
effective_from = "2025-06-01"
maker_rate = "0"
taker_rate = "0.002"
"#,
        )
        .unwrap();
        let r = apply(
            db.conn(),
            &bitbank(),
            t("2026-03-01"),
            &SyncOptions::default(),
        )
        .unwrap();
        // 登録していない eth_jpy は照合しない
        assert_eq!(r.added.len(), 1);
        assert_eq!(r.periods[0].from, t("2025-06-01"));
        assert!(r.periods[0].changed);
    }

    #[test]
    fn since_applies_only_to_pairs_without_rows_and_is_recorded_as_unchecked() {
        let db = Db::open_in_memory().unwrap();
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[exchanges]]
exchange = "bitbank"
name = "bitbank"
[[assets]]
asset = "ETH"
[[instruments]]
exchange = "bitbank"
pair = "eth_jpy"
base = "ETH"
[[fee_schedules]]
exchange = "bitbank"
pair = "eth_jpy"
effective_from = "2026-01-01"
effective_to = "2026-02-01"
maker_rate = "-0.0002"
taker_rate = "0.0012"
"#,
        )
        .unwrap();
        let opts = SyncOptions {
            since: Some(t("2025-01-01")),
            ..register()
        };
        let r = apply(db.conn(), &bitbank(), t("2026-03-01"), &opts).unwrap();
        let from: Vec<(&str, Timestamp)> =
            r.added.iter().map(|a| (a.pair.as_str(), a.from)).collect();
        // btc_jpy は行がないので指定の時刻から。eth_jpy は行があるので今から（既存の行を覆わない）
        assert_eq!(
            from,
            [("btc_jpy", t("2025-01-01")), ("eth_jpy", t("2026-03-01"))]
        );
        let u = &r.periods[0];
        assert_eq!((u.pair.as_str(), u.changed), ("btc_jpy", false));
        assert_eq!((u.from, u.to), (t("2025-01-01"), t("2026-03-01")));
        let c = Catalog::load(db.conn()).unwrap();
        assert!(c.fee_at("bitbank", "btc_jpy", t("2025-06-01")).is_ok());
        assert!(c.fee_at("bitbank", "eth_jpy", t("2026-02-15")).is_err());
    }

    #[test]
    fn assume_fee_fills_only_missing_periods_and_records_them_as_unchecked() {
        let db = Db::open_in_memory().unwrap();
        crate::catalog::import::import_str(
            db.conn(),
            r#"
[[exchanges]]
exchange = "bitbank"
name = "bitbank"
[[assets]]
asset = "ETH"
[[instruments]]
exchange = "bitbank"
pair = "eth_jpy"
base = "ETH"
[[fee_schedules]]
exchange = "bitbank"
pair = "eth_jpy"
effective_from = "2026-01-01"
maker_rate = "-0.0002"
taker_rate = "0.0012"
"#,
        )
        .unwrap();
        let conn = db.conn();
        let (from, to, now) = (t("2023-01-01"), t("2026-01-01"), t("2026-03-01"));
        let fee = assume_fee_for_gap(conn, "bitbank", "eth_jpy", from, to, now).unwrap();
        assert_eq!(fee, (dec("-0.0002"), dec("0.0012")));
        let c = Catalog::load(conn).unwrap();
        // 行がない期間はなくなり、確かめていない期間として残る
        assert!(
            c.missing_fee_periods("bitbank", "eth_jpy", from, now)
                .is_empty()
        );
        assert!(c.fee_at("bitbank", "eth_jpy", t("2024-06-01")).is_ok());
        let u = c.unverified_fee_periods(Some("bitbank"), Some("eth_jpy"), from, now);
        assert_eq!(u.len(), 1);
        assert_eq!((u[0].from, u[0].to, u[0].changed), (from, to, false));
        let note: String = conn
            .query_row(
                "SELECT note FROM fee_schedules WHERE effective_from = ?1",
                [from.ms()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(note.contains("確かめずに"), "{note}");
        // 行が重なる期間・直後に行がない期間には当てない（何も書かない）
        let rows = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM fee_schedules", [], |r| r.get(0))
                .unwrap()
        };
        let before = rows(conn);
        let e = assume_fee_for_gap(
            conn,
            "bitbank",
            "eth_jpy",
            t("2025-06-01"),
            t("2026-02-01"),
            now,
        )
        .unwrap_err();
        assert!(e.to_string().contains("行があります"), "{e}");
        let e = assume_fee_for_gap(conn, "bitbank", "btc_jpy", from, to, now).unwrap_err();
        assert!(e.to_string().contains("当てる率がありません"), "{e}");
        assert_eq!(rows(conn), before);
    }

    #[test]
    fn unknown_pair_and_watchlist() {
        let db = Db::open_in_memory().unwrap();
        let opts = SyncOptions {
            pairs: Some(vec!["nope_jpy".into()]),
            ..register()
        };
        assert!(apply(db.conn(), &bitbank(), t("2026-01-01"), &opts).is_err());
        let opts = SyncOptions {
            pairs: Some(vec!["btc_jpy".into()]),
            ..register()
        };
        let r = apply(db.conn(), &bitbank(), t("2026-01-01"), &opts).unwrap();
        assert_eq!(r.instruments, 1);
        assert!(add_to_watchlist(db.conn(), "main", &["ETH".into()]).is_err());
        assert_eq!(
            add_to_watchlist(db.conn(), "main", &["btc".into()]).unwrap(),
            1
        );
        assert_eq!(
            add_to_watchlist(db.conn(), "main", &["BTC".into()]).unwrap(),
            0
        );
        let c = Catalog::load(db.conn()).unwrap();
        assert_eq!(c.watchlist_at("main", t("2020-01-01")).unwrap(), ["BTC"]);
    }
}
