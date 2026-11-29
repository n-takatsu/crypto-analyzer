//! 実行ループ（docs/architecture.md §6）。
//!
//! 1 tick の経路は 1 つで、優先順位は「強制売却 → 見送りルール → 通常の判断」。
//! 判断は足の確定時、約定は次の足の始値を基準にする（未来データの遮断、§8.1）。

pub mod clock;
pub mod config;
pub mod grid;

use std::collections::{BTreeSet, HashMap};

use rusqlite::Connection;
use rust_decimal::Decimal;
use serde_json::json;

use crate::catalog::{Catalog, FeeRate, ListingStatus};
use crate::domain::{
    Asset, Candle, ExecOutcome, Fill, Liquidity, OrderRequest, OrderSize, Side, TimeRange,
    Timestamp, fmt_dec,
};
use crate::execution::backtest::BacktestExecutor;
use crate::execution::planner::{PlanStep, plan};
use crate::execution::{ExecContext, Executor, PriceModel};
use crate::portfolio::Portfolio;
use crate::recorder::{self, DecisionRecord, EquityRecord, RunRecord};
use crate::storage::{Db, candles::load_candles};
use crate::strategy::{CostView, HoldingView, MarketView, Strategy, Target};
use crate::{Error, Result};

pub use clock::{Clock, HistoricalClock};
pub use config::{ExecModel, FeeMode, RunConfig, SweepConfig};

const BTC: &str = "BTC";

/// 実行結果。
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub run_id: i64,
    pub ticks: usize,
}

struct Series {
    pair: String,
    candles: Vec<Candle>,
    /// 各足の確定時刻（`candles` と同じ順）。
    close_times: Vec<Timestamp>,
}

impl Series {
    /// 時刻 t までに確定した足の本数。
    fn visible(&self, t: Timestamp) -> usize {
        self.close_times.partition_point(|c| *c <= t)
    }

    /// 時刻 t に始まる足の始値（約定の基準）。
    fn open_at(&self, t: Timestamp) -> Option<Decimal> {
        self.candles
            .binary_search_by_key(&t, |c| c.open_time)
            .ok()
            .map(|i| self.candles[i].open)
    }
}

struct BenchState {
    name: String,
    /// 買う予定の銘柄（未購入のもの）。`equal_weight` は最初の tick で決める。
    pending: Vec<Asset>,
    budget_each: Decimal,
    resolve_watchlist: Option<String>,
    portfolio: Portfolio,
}

/// バックテストを 1 回実行し、結果を DB に記録する。
pub fn run_backtest(
    db: &Db,
    catalog: &Catalog,
    strategy: &mut dyn Strategy,
    cfg: &RunConfig,
) -> Result<RunResult> {
    if !cfg.unsupported.is_empty() {
        return Err(Error::Unsupported(format!(
            "次の設定はまだ実装されていません: {}",
            cfg.unsupported.join(", ")
        )));
    }
    if let Some(s) = &cfg.sweep
        && s.destination != "external_wallet"
    {
        return Err(Error::Unsupported(format!(
            "移し先 {}（貸出は #5 で実装予定）",
            s.destination
        )));
    }
    if cfg.initial_jpy <= Decimal::ZERO {
        return Err(Error::Invalid("元手は 0 より大きくしてください".into()));
    }
    let mut runner = Runner::prepare(db.conn(), catalog, strategy, cfg)?;
    runner.run()
}

struct Runner<'a> {
    conn: &'a Connection,
    catalog: &'a Catalog,
    strategy: &'a mut dyn Strategy,
    cfg: &'a RunConfig,
    watchlist_id: i64,
    series: HashMap<Asset, Series>,
    ticks: Vec<Timestamp>,
    executor: BacktestExecutor,
    portfolio: Portfolio,
    benches: Vec<BenchState>,
    run_id: i64,
}

impl<'a> Runner<'a> {
    fn prepare(
        conn: &'a Connection,
        catalog: &'a Catalog,
        strategy: &'a mut dyn Strategy,
        cfg: &'a RunConfig,
    ) -> Result<Self> {
        let watchlist_id = catalog
            .watchlist_id(&cfg.watchlist)
            .ok_or_else(|| Error::NotFound(format!("銘柄リスト {}", cfg.watchlist)))?;

        let mut benchmarks: Vec<String> = vec![format!("hold:{BTC}")];
        for b in &cfg.benchmarks {
            if !benchmarks.contains(b) {
                benchmarks.push(b.clone());
            }
        }

        // 読み込む銘柄: 期間中に銘柄リストに入ったもの ＋ BTC ＋ 比較基準の銘柄
        let mut assets: BTreeSet<Asset> = catalog
            .watchlist_ever(&cfg.watchlist, cfg.range.from, cfg.range.to.plus_ms(1))?
            .into_iter()
            .collect();
        assets.insert(BTC.to_string());
        for b in &benchmarks {
            if let Some(a) = b.strip_prefix("hold:") {
                assets.insert(a.to_uppercase());
            } else if let Some(w) = b.strip_prefix("equal_weight:") {
                assets.extend(catalog.watchlist_ever(
                    w,
                    cfg.range.from,
                    cfg.range.to.plus_ms(1),
                )?);
            } else if b != "cash" {
                return Err(Error::Invalid(format!("未対応の比較基準です: {b}")));
            }
        }

        let iv = cfg.interval;
        let warmup = strategy.warmup_bars().max(1) as i64;
        let load_range = TimeRange::new(
            cfg.range.from.plus_ms(-(warmup + 1) * iv.duration_ms()),
            cfg.range.to.plus_ms(1),
        )?;
        let mut series = HashMap::new();
        for a in &assets {
            let Some(inst) = catalog.instrument(&cfg.exchange, a) else {
                if a == BTC {
                    return Err(Error::NotFound(format!(
                        "{} の BTC の売買ペア",
                        cfg.exchange
                    )));
                }
                continue; // その取引所で扱っていない銘柄は対象外
            };
            let candles = load_candles(conn, &cfg.exchange, &inst.pair, iv, load_range)?;
            let close_times = candles.iter().map(|c| c.close_time(iv)).collect();
            series.insert(
                a.clone(),
                Series {
                    pair: inst.pair.clone(),
                    candles,
                    close_times,
                },
            );
        }
        if series.get(BTC).is_none_or(|s| s.candles.is_empty()) {
            return Err(Error::NotFound(format!(
                "{} の BTC のローソク足（{}）。先に fetch か import-csv で取り込んでください",
                cfg.exchange,
                iv.as_str()
            )));
        }
        let mut ticks: Vec<Timestamp> = series
            .values()
            .flat_map(|s| s.close_times.iter().copied())
            .filter(|t| cfg.range.from <= *t && *t <= cfg.range.to)
            .collect();
        ticks.sort();
        ticks.dedup();
        if ticks.is_empty() {
            return Err(Error::NotFound(
                "期間内に確定したローソク足がありません".into(),
            ));
        }

        let benches = benchmarks
            .iter()
            .map(|name| {
                let (pending, resolve) = if let Some(a) = name.strip_prefix("hold:") {
                    (vec![a.to_uppercase()], None)
                } else if let Some(w) = name.strip_prefix("equal_weight:") {
                    (Vec::new(), Some(w.to_string()))
                } else {
                    (Vec::new(), None)
                };
                let n = pending.len().max(1);
                BenchState {
                    name: name.clone(),
                    budget_each: cfg.initial_jpy / Decimal::from(n),
                    pending,
                    resolve_watchlist: resolve,
                    portfolio: Portfolio::new(cfg.initial_jpy),
                }
            })
            .collect();

        Ok(Runner {
            conn,
            catalog,
            strategy,
            cfg,
            watchlist_id,
            series,
            ticks,
            executor: BacktestExecutor,
            portfolio: Portfolio::new(cfg.initial_jpy),
            benches,
            run_id: 0,
        })
    }

    fn run(&mut self) -> Result<RunResult> {
        let (fee_mode, fee_exchange, fee_override) = match &self.cfg.fee {
            FeeMode::Historical { fee_exchange } => ("historical", fee_exchange.as_deref(), None),
            FeeMode::Fixed { maker, taker } => (
                "fixed",
                None,
                Some(
                    json!({ "maker_rate": fmt_dec(*maker), "taker_rate": fmt_dec(*taker) })
                        .to_string(),
                ),
            ),
        };
        let params = self.strategy.params().to_string();
        let tx = self.conn.unchecked_transaction()?;
        self.run_id = recorder::insert_run(
            &tx,
            &RunRecord {
                mode: "backtest",
                exchange: &self.cfg.exchange,
                watchlist_id: Some(self.watchlist_id),
                strategy: self.strategy.name(),
                params_json: params,
                fee_mode,
                fee_exchange,
                fee_override_json: fee_override,
                exec_model_json: self.cfg.exec_model.to_json().to_string(),
                sweep_json: self.cfg.sweep.as_ref().map(|s| s.to_json().to_string()),
                initial_jpy: self.cfg.initial_jpy,
                code_version: self.cfg.code_version.as_deref(),
                data_from: self.cfg.range.from,
                data_to: self.cfg.range.to,
                split_role: self.cfg.split_role.as_deref(),
                parent_run_id: self.cfg.parent_run_id,
                note: self.cfg.note.as_deref(),
            },
        )?;
        for b in &self.benches {
            recorder::insert_benchmark(&tx, self.run_id, &b.name, &json!({ "spec": b.name }))?;
        }
        tx.commit()?;

        let mut clock = HistoricalClock::new(self.ticks.clone());
        let n = clock.len();
        let conn = self.conn;
        while let Some(t) = clock.next_tick() {
            // 開始・処理・コミットのどれが失敗しても同じ失敗処理に進む。
            // トランザクションはこのブロックの中で解放（失敗時はロールバック）される。
            let result = (|| -> Result<()> {
                let tx = conn.unchecked_transaction()?;
                self.tick(t)?;
                tx.commit()?;
                Ok(())
            })();
            if let Err(e) = result {
                return Err(match recorder::finish_run(conn, self.run_id, "failed") {
                    Ok(()) => e,
                    Err(update) => Error::Invalid(format!(
                        "実行 {} の tick {} が失敗しました（{e}）。さらに状態を failed に更新できませんでした（{update}）",
                        self.run_id,
                        t.to_jst_string()
                    )),
                });
            }
        }
        recorder::finish_run(conn, self.run_id, "finished")?;
        Ok(RunResult {
            run_id: self.run_id,
            ticks: n,
        })
    }

    // ---- 参照 ----

    fn prices(&self, t: Timestamp) -> HashMap<Asset, Decimal> {
        self.series
            .iter()
            .filter_map(|(a, s)| {
                let n = s.visible(t);
                (n > 0).then(|| (a.clone(), s.candles[n - 1].close))
            })
            .collect()
    }

    fn pair(&self, asset: &str) -> Result<&str> {
        self.series
            .get(asset)
            .map(|s| s.pair.as_str())
            .ok_or_else(|| Error::NotFound(format!("{asset} の売買ペアまたはローソク足")))
    }

    fn min_qty(&self, asset: &str) -> Option<Decimal> {
        self.catalog
            .instrument(&self.cfg.exchange, asset)
            .and_then(|i| i.min_order_qty)
    }

    fn fee_for(&self, asset: &str, t: Timestamp) -> Result<FeeRate> {
        match &self.cfg.fee {
            FeeMode::Fixed { maker, taker } => Ok(FeeRate {
                maker: *maker,
                taker: *taker,
                schedule_id: None,
            }),
            FeeMode::Historical { fee_exchange } => {
                let ex = fee_exchange.as_deref().unwrap_or(&self.cfg.exchange);
                let inst = self.catalog.instrument(ex, asset).ok_or_else(|| {
                    Error::NotFound(format!(
                        "手数料の参照先 {ex} に {asset} の売買ペアがありません"
                    ))
                })?;
                self.catalog.fee_at(ex, &inst.pair, t)
            }
        }
    }

    fn listing(&self, asset: &str, t: Timestamp) -> ListingStatus {
        match self.series.get(asset) {
            Some(s) => self.catalog.listing_at(&self.cfg.exchange, &s.pair, t),
            None => ListingStatus::NotListed,
        }
    }

    /// 時刻 t に購入対象にできる銘柄（docs/architecture.md §7.1）。
    fn universe(&self, t: Timestamp) -> Result<Vec<Asset>> {
        Ok(self
            .catalog
            .watchlist_at(&self.cfg.watchlist, t)?
            .into_iter()
            .filter(|a| self.tradable(a, t))
            .collect())
    }

    /// 銘柄リスト以外の購入可否の条件（本体と比較基準で共通）: ローソク足があり、
    /// 判断に必要な本数が確定済みで、上場状態が取引可能（廃止発表・停止・廃止でない）。
    fn tradable(&self, asset: &str, t: Timestamp) -> bool {
        let need = self.strategy.warmup_bars().max(1);
        self.series.get(asset).is_some_and(|s| s.visible(t) >= need)
            && self.listing(asset, t) == ListingStatus::Active
    }

    fn exec_ctx(&self, asset: &str, t: Timestamp, model: PriceModel) -> Result<ExecContext> {
        let s = self
            .series
            .get(asset)
            .ok_or_else(|| Error::NotFound(format!("{asset} のローソク足")))?;
        let inst = self.catalog.instrument(&self.cfg.exchange, asset);
        Ok(ExecContext {
            fill_ts: t,
            ref_price: s.open_at(t),
            fee: self.fee_for(asset, t)?,
            price_model: model,
            qty_step: inst.and_then(|i| i.qty_step),
            min_order_qty: inst.and_then(|i| i.min_order_qty),
        })
    }

    // ---- 本体の売買 ----

    /// 注文を執行し、記録してポートフォリオに反映する。約定した数量を返す。
    fn execute(
        &mut self,
        t: Timestamp,
        decision_id: i64,
        asset: &str,
        side: Side,
        size: OrderSize,
        model: PriceModel,
    ) -> Result<Option<Decimal>> {
        let ctx = self.exec_ctx(asset, t, model)?;
        let order = OrderRequest {
            asset: asset.to_string(),
            pair: self.pair(asset)?.to_string(),
            side,
            size,
        };
        let outcome = self.executor.submit(&order, &ctx)?;
        let fill_id = recorder::insert_order_and_fill(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            Some(decision_id),
            t,
            &order,
            &outcome,
        )?;
        let ExecOutcome::Filled(f) = outcome else {
            return Ok(None);
        };
        let change = match side {
            Side::Buy => self.portfolio.apply_buy(asset, f.qty, f.price, f.fee_jpy)?,
            Side::Sell => self
                .portfolio
                .apply_sell(asset, f.qty, f.price, f.fee_jpy, "sell")?,
        };
        recorder::insert_cost_basis(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            t,
            &change,
            fill_id,
            None,
        )?;
        Ok(Some(f.qty))
    }

    #[allow(clippy::too_many_arguments)] // decisions の列にそのまま対応させる
    fn decision(
        &self,
        t: Timestamp,
        held: Option<&str>,
        universe: &[Asset],
        scores: &serde_json::Value,
        action: &str,
        target: Option<&str>,
        reason: &str,
    ) -> Result<i64> {
        recorder::insert_decision(
            self.conn,
            self.run_id,
            &DecisionRecord {
                ts: t,
                held_asset: held,
                universe,
                scores,
                action,
                target_asset: target,
                reason,
            },
        )
    }

    fn tick(&mut self, t: Timestamp) -> Result<()> {
        let prices = self.prices(t);

        // 1. 廃止済みの保有（端数を含む）は強制換金する。
        let held: Vec<Asset> = self
            .portfolio
            .positions
            .iter()
            .filter(|(_, p)| p.qty > Decimal::ZERO)
            .map(|(a, _)| a.clone())
            .collect();
        for a in &held {
            if let ListingStatus::Delisted { conversion_price } = self.listing(a, t) {
                let price = conversion_price
                    .or_else(|| prices.get(a).copied())
                    .ok_or_else(|| Error::NotFound(format!("{a} の強制換金価格")))?;
                let did = self.decision(
                    t,
                    Some(a),
                    &[],
                    &json!({}),
                    "forced_exit",
                    Some(a),
                    "取扱廃止のため強制換金",
                )?;
                self.forced_conversion(t, did, a, price)?;
            }
        }

        let sellable = self.portfolio.sellable(&prices, |a| self.min_qty(a));
        let primary = sellable.first().cloned();

        // 2. 廃止発表済みの保有は売却する（見送りルール・通常の判断より優先）。
        let announced: Vec<Asset> = sellable
            .iter()
            .filter(|a| matches!(self.listing(a, t), ListingStatus::DelistAnnounced { .. }))
            .cloned()
            .collect();
        if !announced.is_empty() {
            for a in &announced {
                let did = self.decision(
                    t,
                    primary.as_deref(),
                    &[],
                    &json!({}),
                    "forced_exit",
                    Some(a),
                    "取扱廃止の発表により売却",
                )?;
                let model = self.cfg.exec_model.for_delist(self.pair(a)?);
                let qty = self.portfolio.qty(a);
                self.execute(t, did, a, Side::Sell, OrderSize::BaseQty(qty), model)?;
            }
        } else if let Some(p) = primary
            .as_deref()
            .filter(|p| self.listing(p, t) == ListingStatus::Halted)
        {
            // 3. 取引停止中の銘柄を保有していれば動けない。
            let p = p.to_string();
            self.decision(
                t,
                Some(&p),
                &[],
                &json!({}),
                "blocked",
                None,
                "保有銘柄が取引停止中",
            )?;
        } else {
            // 4. 通常の判断。
            self.normal_decision(t, &prices, &sellable)?;
        }

        // 5. 利確分の移送。
        if self.cfg.sweep.is_some() {
            self.sweep(t)?;
        }

        // 6. 比較基準。
        self.update_benchmarks(t)?;

        // 7. 残高の記録。
        let prices = self.prices(t);
        let hot = self.portfolio.hot_value(&prices);
        let cold = self.portfolio.cold_value(&prices);
        recorder::insert_equity(
            self.conn,
            self.run_id,
            &EquityRecord {
                ts: t,
                jpy_balance: self.portfolio.jpy,
                holdings_json: self.portfolio.holdings_json(),
                hot_jpy: hot,
                cold_btc: self.portfolio.cold_qty(BTC),
                total_jpy: hot + cold,
                max_weight: self.portfolio.max_weight(&prices),
            },
        )?;
        for b in &self.benches {
            recorder::insert_benchmark_snapshot(
                self.conn,
                self.run_id,
                &b.name,
                t,
                b.portfolio.hot_value(&prices),
            )?;
        }
        Ok(())
    }

    fn forced_conversion(
        &mut self,
        t: Timestamp,
        decision_id: i64,
        asset: &str,
        price: Decimal,
    ) -> Result<()> {
        let qty = self.portfolio.qty(asset);
        let order = OrderRequest {
            asset: asset.to_string(),
            pair: self.pair(asset)?.to_string(),
            side: Side::Sell,
            size: OrderSize::BaseQty(qty),
        };
        let outcome = ExecOutcome::Filled(Fill {
            ts: t,
            price,
            qty,
            fee_jpy: Decimal::ZERO,
            fee_rate: Decimal::ZERO,
            fee_schedule_id: None,
            liquidity: Liquidity::Taker,
            ref_price: Some(price),
            slippage_jpy: Decimal::ZERO,
        });
        let fill_id = recorder::insert_order_and_fill(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            Some(decision_id),
            t,
            &order,
            &outcome,
        )?;
        let change =
            self.portfolio
                .apply_sell(asset, qty, price, Decimal::ZERO, "forced_conversion")?;
        recorder::insert_cost_basis(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            t,
            &change,
            fill_id,
            None,
        )
    }

    fn normal_decision(
        &mut self,
        t: Timestamp,
        prices: &HashMap<Asset, Decimal>,
        sellable: &[Asset],
    ) -> Result<()> {
        let universe = self.universe(t)?;
        let mut fees = HashMap::new();
        let mut spreads = HashMap::new();
        for a in &universe {
            fees.insert(a.clone(), self.fee_for(a, t)?);
            spreads.insert(
                a.clone(),
                self.cfg.exec_model.for_pair(self.pair(a)?).cost_rate(),
            );
        }
        let costs = CostView {
            fees,
            spread_rates: spreads,
        };
        let holding = HoldingView {
            asset: sellable.first().cloned(),
            locked_until: None,
        };
        let visible: HashMap<&str, &[Candle]> = self
            .series
            .iter()
            .map(|(a, s)| (a.as_str(), &s.candles[..s.visible(t)]))
            .collect();
        let view = MarketView::new(t, &universe, visible);
        let decision = self.strategy.decide(&view, &holding, &costs);

        // 購入対象にない銘柄は買わない（戦略の誤りから守る）。
        let target = match &decision.target {
            Target::Hold { asset, .. } if !universe.contains(asset) => Target::Cash,
            other => other.clone(),
        };
        let primary = holding.asset.as_deref();
        let (action, target_asset) = match &target {
            Target::Cash => (
                if sellable.is_empty() {
                    "hold"
                } else {
                    "to_cash"
                },
                None,
            ),
            Target::Hold { asset, .. } => match primary {
                None => ("enter", Some(asset.as_str())),
                Some(p) if p == asset => ("hold", Some(asset.as_str())),
                Some(_) => ("switch", Some(asset.as_str())),
            },
        };
        let can_buy_more = match &target {
            Target::Hold { asset, .. } => self.can_buy_more(asset, prices),
            Target::Cash => false,
        };
        let reason = if target != decision.target {
            format!("{}（対象外の銘柄のため JPY で待機）", decision.reason)
        } else {
            decision.reason.clone()
        };
        let did = self.decision(
            t,
            primary,
            &universe,
            &decision.scores,
            action,
            target_asset,
            &reason,
        )?;
        for step in plan(&target, sellable, can_buy_more) {
            match step {
                PlanStep::SellAll(a) => {
                    let model = self.cfg.exec_model.for_pair(self.pair(&a)?);
                    let qty = self.portfolio.qty(&a);
                    let filled =
                        self.execute(t, did, &a, Side::Sell, OrderSize::BaseQty(qty), model)?;
                    if filled.is_none() {
                        // 売却が約定しなければ、この tick の残りの手順（買い）は行わない。
                        // 買いの金額は売却の約定結果が確定してから決める前提のため。
                        break;
                    }
                }
                PlanStep::BuyWithAllJpy(a) => {
                    let budget = self.portfolio.jpy;
                    if budget > Decimal::ZERO {
                        let model = self.cfg.exec_model.for_pair(self.pair(&a)?);
                        self.execute(t, did, &a, Side::Buy, OrderSize::QuoteBudget(budget), model)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// 目標銘柄を保有済みでも、残った JPY で最小注文数量以上を買い増せるか。
    /// 端数の JPY で毎回注文を出さないよう、取引所内評価額の 1% 以上の残高があることも条件にする。
    fn can_buy_more(&self, asset: &str, prices: &HashMap<Asset, Decimal>) -> bool {
        let Some(price) = prices.get(asset) else {
            return false;
        };
        let hot = self.portfolio.hot_value(prices);
        let min_qty = self.min_qty(asset).unwrap_or_default();
        self.portfolio.jpy >= hot / Decimal::from(100)
            && self.portfolio.jpy > *price * min_qty * Decimal::new(11, 1)
    }

    /// 利確分の BTC 移送（docs/architecture.md §9.4）。
    ///
    /// 移送数量と送金手数料の合計が超過分の BTC 換算を超えないようにする（元手を減らさない）。
    /// JPY 待機中に移送のための BTC を買う場合は、買う前に移送できる数量を見積もり、
    /// 最小移送数量に届かなければ買わない。
    fn sweep(&mut self, t: Timestamp) -> Result<()> {
        let Some(cfg) = self.cfg.sweep.clone() else {
            return Ok(());
        };
        let prices = self.prices(t);
        let Some(btc_price) = prices.get(BTC).copied().filter(|p| *p > Decimal::ZERO) else {
            return Ok(());
        };
        let hot = self.portfolio.hot_value(&prices);
        let excess = hot - cfg.base_capital_jpy;
        if excess < cfg.threshold_jpy || excess <= Decimal::ZERO {
            return Ok(());
        }
        let sellable = self.portfolio.sellable(&prices, |a| self.min_qty(a));
        // BTC 以外を保有していれば、移送のためだけの売却はしない。
        if sellable.iter().any(|a| a != BTC) {
            return Ok(());
        }
        let (fee_qty, fee_id) = self.catalog.withdrawal_fee_at(&self.cfg.exchange, BTC, t)?;
        let floor8 =
            |d: Decimal| d.round_dp_with_strategy(8, rust_decimal::RoundingStrategy::ToZero);
        // 超過分の上限（送金手数料込み）
        let cap_by_excess = excess / btc_price - fee_qty;

        let did = if sellable.is_empty() {
            // JPY 待機中: 超過分で BTC を買ってから移送する。買う前に移送できる数量を見積もる。
            let budget = excess.min(self.portfolio.jpy);
            let model = self.cfg.exec_model.for_pair(self.pair(BTC)?);
            let ctx = self.exec_ctx(BTC, t, model)?;
            let Some(ref_price) = ctx.ref_price else {
                return Ok(());
            };
            // 単価が 0 以下（始値 0、手数料率 -100% など）なら見積もれないので見送る（0 除算を避ける）
            let unit =
                ref_price * (Decimal::ONE + model.cost_rate()) * (Decimal::ONE + ctx.fee.taker);
            if ref_price <= Decimal::ZERO || unit <= Decimal::ZERO {
                return Ok(());
            }
            let est_bought = crate::domain::money::floor_to_step(budget / unit, ctx.qty_step);
            let est_transfer = floor8((est_bought - fee_qty).min(cap_by_excess));
            if est_transfer < cfg.min_transfer_btc || est_transfer <= Decimal::ZERO {
                return Ok(());
            }
            let did = self.decision(
                t,
                None,
                &[],
                &json!({}),
                "sweep",
                Some(BTC),
                "利確分を BTC にして移送",
            )?;
            if self
                .execute(
                    t,
                    did,
                    BTC,
                    Side::Buy,
                    OrderSize::QuoteBudget(budget),
                    model,
                )?
                .is_none()
            {
                return Ok(());
            }
            did
        } else {
            let est = floor8(cap_by_excess.min(self.portfolio.qty(BTC) - fee_qty));
            if est < cfg.min_transfer_btc || est <= Decimal::ZERO {
                return Ok(());
            }
            self.decision(
                t,
                Some(BTC),
                &[],
                &json!({}),
                "sweep",
                Some(BTC),
                "利確分の BTC を移送",
            )?
        };
        // 移送用の買いのコスト（スプレッド・手数料）で評価額が下がるため、上限は買った後の評価額で計算し直す
        let excess_now = self.portfolio.hot_value(&prices) - cfg.base_capital_jpy;
        let cap_now = (excess_now / btc_price - fee_qty).min(cap_by_excess);
        let free = self.portfolio.qty(BTC);
        let want = floor8(cap_now.min(free - fee_qty));
        if want < cfg.min_transfer_btc || want <= Decimal::ZERO {
            return Ok(());
        }
        let transfer_id = recorder::insert_transfer(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            Some(did),
            t,
            BTC,
            want,
            fee_qty,
            Some(fee_id),
            &cfg.destination_label,
        )?;
        let change = self.portfolio.apply_withdrawal(BTC, want, fee_qty)?;
        recorder::insert_cost_basis(
            self.conn,
            self.run_id,
            &self.cfg.exchange,
            t,
            &change,
            None,
            Some(transfer_id),
        )
    }

    /// 比較基準の更新。本体と同じ約定価格モデル・手数料・廃止の規則を使う（記録はしない）。
    fn update_benchmarks(&mut self, t: Timestamp) -> Result<()> {
        let prices = self.prices(t);
        let mut benches = std::mem::take(&mut self.benches);
        let result = (|| -> Result<()> {
            for b in benches.iter_mut() {
                if let Some(w) = b.resolve_watchlist.take() {
                    let assets: Vec<Asset> = self
                        .catalog
                        .watchlist_at(&w, t)?
                        .into_iter()
                        .filter(|a| self.series.contains_key(a))
                        .collect();
                    b.budget_each = self.cfg.initial_jpy / Decimal::from(assets.len().max(1));
                    b.pending = assets;
                }
                // 廃止の扱い
                let held: Vec<Asset> = b.portfolio.positions.keys().cloned().collect();
                for a in held {
                    match self.listing(&a, t) {
                        ListingStatus::Delisted { conversion_price } => {
                            if let Some(price) =
                                conversion_price.or_else(|| prices.get(&a).copied())
                            {
                                let q = b.portfolio.qty(&a);
                                b.portfolio.apply_sell(
                                    &a,
                                    q,
                                    price,
                                    Decimal::ZERO,
                                    "forced_conversion",
                                )?;
                            }
                        }
                        ListingStatus::DelistAnnounced { .. } => {
                            let q = b.portfolio.qty(&a);
                            let model = self.cfg.exec_model.for_delist(self.pair(&a)?);
                            let ctx = self.exec_ctx(&a, t, model)?;
                            let order = OrderRequest {
                                asset: a.clone(),
                                pair: self.pair(&a)?.to_string(),
                                side: Side::Sell,
                                size: OrderSize::BaseQty(q),
                            };
                            if let ExecOutcome::Filled(f) = BacktestExecutor.submit(&order, &ctx)? {
                                b.portfolio
                                    .apply_sell(&a, f.qty, f.price, f.fee_jpy, "sell")?;
                            }
                        }
                        _ => {}
                    }
                }
                // 未購入の銘柄を買う（次の足がなければ次の tick に持ち越す）
                let pending = std::mem::take(&mut b.pending);
                for a in pending {
                    if !self.series.contains_key(&a) {
                        continue; // その取引所で扱っていない銘柄は対象外
                    }
                    match self.listing(&a, t) {
                        // 廃止発表済み・廃止なら恒久的に除外
                        ListingStatus::DelistAnnounced { .. } | ListingStatus::Delisted { .. } => {
                            continue;
                        }
                        _ => {}
                    }
                    // 本体と同じ購入可否の判定。一時的に買えない（停止中・上場前・足が足りない）なら次の tick に持ち越す。
                    if !self.tradable(&a, t) {
                        b.pending.push(a);
                        continue;
                    }
                    let model = self.cfg.exec_model.for_pair(self.pair(&a)?);
                    let ctx = self.exec_ctx(&a, t, model)?;
                    let budget = b.budget_each.min(b.portfolio.jpy);
                    let order = OrderRequest {
                        asset: a.clone(),
                        pair: self.pair(&a)?.to_string(),
                        side: Side::Buy,
                        size: OrderSize::QuoteBudget(budget),
                    };
                    match BacktestExecutor.submit(&order, &ctx)? {
                        ExecOutcome::Filled(f) => {
                            b.portfolio.apply_buy(&a, f.qty, f.price, f.fee_jpy)?;
                        }
                        ExecOutcome::Rejected(_) if ctx.ref_price.is_none() => b.pending.push(a),
                        ExecOutcome::Rejected(_) => {}
                    }
                }
            }
            Ok(())
        })();
        self.benches = benches;
        result
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::catalog::import;
    use crate::domain::{Interval, dec};
    use crate::execution::PriceModel;
    use crate::portfolio::Position;
    use crate::storage::candles::upsert_candles;
    use crate::strategy::hold::HoldStrategy;

    const CATALOG: &str = r#"
[[exchanges]]
exchange = "ex"
name = "Test exchange"

[[assets]]
asset = "BTC"

[[instruments]]
exchange = "ex"
pair = "btc_jpy"
base = "BTC"
min_order_qty = "0.0001"
qty_step = "0.0001"

[[fee_schedules]]
exchange = "ex"
effective_from = "2023-01-01"
maker_rate = "0"
taker_rate = "0.001"

[[withdrawal_fees]]
exchange = "ex"
asset = "BTC"
effective_from = "2023-01-01"
fee_qty = "0.0006"

[[watchlists]]
name = "main"
members = [{ asset = "BTC", added_at = "2023-01-01" }]
"#;

    /// 端数の BTC を持った JPY 待機中の状態から移送しても、評価額は元手を下回らない。
    #[test]
    fn sweep_with_dust_keeps_base_capital() {
        let db = Db::open_in_memory().unwrap();
        import::import_str(db.conn(), CATALOG).unwrap();
        let t0 = Timestamp::parse("2024-01-01T00:00:00Z").unwrap();
        let candles: Vec<Candle> = (0..10)
            .map(|i| Candle {
                open_time: t0.plus_ms(i * Interval::Day1.duration_ms()),
                open: dec("10000000"),
                high: dec("10000000"),
                low: dec("10000000"),
                close: dec("10000000"),
                volume: dec("1"),
            })
            .collect();
        upsert_candles(
            db.conn(),
            "ex",
            "btc_jpy",
            Interval::Day1,
            &candles,
            "test",
            Timestamp(0),
        )
        .unwrap();
        let catalog = Catalog::load(db.conn()).unwrap();
        let cfg = RunConfig {
            exchange: "ex".into(),
            interval: Interval::Day1,
            range: TimeRange::new(
                t0.plus_ms(Interval::Day1.duration_ms()),
                t0.plus_ms(9 * Interval::Day1.duration_ms()),
            )
            .unwrap(),
            watchlist: "main".into(),
            initial_jpy: dec("20000"),
            fee: FeeMode::Historical { fee_exchange: None },
            exec_model: ExecModel {
                default: PriceModel {
                    half_spread_rate: dec("0.0005"),
                    slippage_rate: dec("0.0005"),
                },
                per_pair: HashMap::new(),
                delist_slippage_rate: dec("0.02"),
            },
            sweep: Some(SweepConfig {
                base_capital_jpy: dec("10000"),
                threshold_jpy: dec("1000"),
                min_transfer_btc: dec("0.0001"),
                destination: "external_wallet".into(),
                destination_label: "cold".into(),
            }),
            benchmarks: vec![],
            split_role: None,
            note: None,
            code_version: None,
            unsupported: vec![],
            parent_run_id: None,
        };
        let mut strategy = HoldStrategy::new("NONE");
        let mut runner = Runner::prepare(db.conn(), &catalog, &mut strategy, &cfg).unwrap();
        runner.run_id = recorder::insert_run(
            db.conn(),
            &RunRecord {
                mode: "backtest",
                exchange: "ex",
                watchlist_id: None,
                strategy: "test",
                params_json: "{}".into(),
                fee_mode: "historical",
                fee_exchange: None,
                fee_override_json: None,
                exec_model_json: "{}".into(),
                sweep_json: None,
                initial_jpy: dec("20000"),
                code_version: None,
                data_from: cfg.range.from,
                data_to: cfg.range.to,
                split_role: None,
                parent_run_id: None,
                note: None,
            },
        )
        .unwrap();
        // JPY 20,000 と、最小注文数量未満の端数 0.00005 BTC（500 円相当）
        runner.portfolio.jpy = dec("20000");
        runner.portfolio.positions.insert(
            BTC.to_string(),
            Position {
                qty: dec("0.00005"),
                cold_qty: dec("0"),
                avg_cost: dec("10000000"),
            },
        );
        let t = t0.plus_ms(2 * Interval::Day1.duration_ms());
        let prices = runner.prices(t);
        assert!(
            runner
                .portfolio
                .sellable(&prices, |a| runner.min_qty(a))
                .is_empty(),
            "端数は売却対象外"
        );

        runner.sweep(t).unwrap();

        let transfers: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM transfers", [], |r| r.get(0))
            .unwrap();
        assert_eq!(transfers, 1, "移送が行われる");
        let hot = runner.portfolio.hot_value(&runner.prices(t));
        assert!(hot >= dec("10000"), "移送後の評価額 {hot} が元手を下回った");
    }
}
