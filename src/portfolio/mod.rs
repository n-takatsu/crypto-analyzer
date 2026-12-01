//! 保有状態と、移動平均法による取得単価・実現損益（docs/architecture.md §9.1、§9.2）。

use std::collections::{BTreeMap, HashMap};

use rust_decimal::Decimal;

use crate::catalog::{YieldKind, YieldProgram};
use crate::domain::{Asset, Timestamp};
use crate::{Error, Result};

/// 1 銘柄の保有。取得単価は取引所内（`qty`・`locked_qty`）と移送済み（`cold_qty`）で共通の移動平均とする。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Position {
    /// 取引所内で売却可能な数量（端数を含む）。
    pub qty: Decimal,
    /// 利回りサービス中・解除待ちで売却できない数量（`Portfolio::lots` の合計）。
    pub locked_qty: Decimal,
    /// 外部ウォレットへ移送済みの数量（売買しない）。
    pub cold_qty: Decimal,
    /// 移動平均法の 1 単位あたり取得単価（JPY）。
    pub avg_cost: Decimal,
}

impl Position {
    pub fn total_qty(&self) -> Decimal {
        self.qty + self.locked_qty + self.cold_qty
    }
}

/// 利回りサービスに入れた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LotPurpose {
    /// 戦略が保有している銘柄を、保有中に利回りサービスへ入れたもの。
    Holding,
    /// 利確分の移し先（§9.4 の `destination = "lending"`）。元手との比較から外す。
    Sweep,
}

/// 利回りサービス中の 1 口（docs/architecture.md §9.1 の LockedLot）。条件は開始時のものを固定で使う。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct YieldLot {
    pub lot_id: u64,
    pub asset: Asset,
    pub program: YieldProgram,
    pub purpose: LotPurpose,
    pub qty: Decimal,
    pub started_at: Timestamp,
    /// 直前に報酬・貸借料を計算した時刻（最初は開始時刻）。
    pub last_payout: Timestamp,
    /// 開始から `lock_days` 後。これより前の解除は途中解約になる。
    pub lock_until: Timestamp,
    /// 次に報酬・貸借料を付与する時刻。解除申請・途中解約の後は `None`（付与しない）。
    pub next_payout: Option<Timestamp>,
    /// 解除申請・途中解約の後、売却可能に戻る時刻。
    pub available_at: Option<Timestamp>,
}

impl YieldLot {
    pub fn exit_requested(&self) -> bool {
        self.available_at.is_some()
    }

    /// 期間の終わりに自動で返還される（満期がある）か。貸出で `lock_days > 0` のもの。
    /// ステーキングはロック期間の後も解除を申請するまで続く。
    pub fn matures(&self) -> bool {
        self.program.kind == YieldKind::Lending && self.program.lock_days > 0
    }

    /// いま解除を申請した場合に売却可能になる時刻（申請済みならその時刻）。
    /// 満期のある貸出で未申請なら、満期で自動的に返還される時刻。
    pub fn earliest_available(&self, now: Timestamp) -> Timestamp {
        if let Some(a) = self.available_at {
            return a;
        }
        if self.matures() {
            return self.lock_until.max(now);
        }
        let start = self.lock_until.max(now);
        start.plus_ms(i64::from(self.program.unbonding_days) * crate::domain::time::DAY_MS)
    }
}

/// `cost_basis_events` に記録する変化。
#[derive(Debug, Clone, PartialEq)]
pub struct CostBasisChange {
    pub asset: Asset,
    pub kind: &'static str,
    pub qty_change: Decimal,
    pub jpy_amount: Decimal,
    pub qty_after: Decimal,
    pub avg_cost_after: Decimal,
    pub realized_pnl_jpy: Decimal,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Portfolio {
    pub jpy: Decimal,
    pub positions: BTreeMap<Asset, Position>,
    /// 利回りサービス中の口（開始順）。
    pub lots: Vec<YieldLot>,
    next_lot_id: u64,
}

impl Portfolio {
    pub fn new(jpy: Decimal) -> Self {
        Portfolio {
            jpy,
            positions: BTreeMap::new(),
            lots: Vec::new(),
            next_lot_id: 1,
        }
    }

    pub fn locked_qty(&self, asset: &str) -> Decimal {
        self.positions
            .get(asset)
            .map(|p| p.locked_qty)
            .unwrap_or_default()
    }

    pub fn lot(&self, lot_id: u64) -> Option<&YieldLot> {
        self.lots.iter().find(|l| l.lot_id == lot_id)
    }

    /// 売却可能な数量のうち `qty` を利回りサービスに入れる。口の ID を返す。
    pub fn start_lot(
        &mut self,
        program: &YieldProgram,
        qty: Decimal,
        purpose: LotPurpose,
        t: Timestamp,
    ) -> Result<u64> {
        let asset = program.asset.clone();
        let p = self
            .positions
            .get_mut(&asset)
            .ok_or_else(|| Error::Invalid(format!("{asset} を保有していません")))?;
        if qty <= Decimal::ZERO || qty > p.qty {
            return Err(Error::Invalid(format!(
                "{asset} の売却可能な保有 {} を超える、または 0 以下の数量は利回りサービスに入れられません（{qty}）",
                p.qty
            )));
        }
        p.qty -= qty;
        p.locked_qty += qty;
        let day = crate::domain::time::DAY_MS;
        let lot_id = self.next_lot_id;
        self.next_lot_id += 1;
        let mut lot = YieldLot {
            lot_id,
            asset,
            program: program.clone(),
            purpose,
            qty,
            started_at: t,
            last_payout: t,
            lock_until: t.plus_ms(i64::from(program.lock_days) * day),
            next_payout: Some(t.plus_ms(i64::from(program.payout_interval_days) * day)),
            available_at: None,
        };
        // 満期のある貸出は、初回の付与も満期を超えない（満期が付与間隔より短い場合）
        if lot.matures() {
            lot.next_payout = lot.next_payout.map(|n| n.min(lot.lock_until));
        }
        self.lots.push(lot);
        Ok(lot_id)
    }

    pub fn lot_mut(&mut self, lot_id: u64) -> Result<&mut YieldLot> {
        self.lots
            .iter_mut()
            .find(|l| l.lot_id == lot_id)
            .ok_or_else(|| Error::Invalid(format!("利回りサービスの口 {lot_id} がありません")))
    }

    /// 解除申請・途中解約を記録する。報酬の付与を止め、`available_at` に売却可能に戻る。
    /// 途中解約手数料（数量）は口から差し引き、減少として記録する（平均単価は変えない。税務上の扱いは要確認）。
    pub fn request_exit(
        &mut self,
        lot_id: u64,
        available_at: Timestamp,
        fee_qty: Decimal,
    ) -> Result<Option<CostBasisChange>> {
        let lot = self.lot_mut(lot_id)?;
        if fee_qty < Decimal::ZERO || fee_qty > lot.qty {
            return Err(Error::Invalid(format!(
                "途中解約手数料 {fee_qty} が口の数量 {} を超えています",
                lot.qty
            )));
        }
        lot.next_payout = None;
        lot.available_at = Some(available_at);
        lot.qty -= fee_qty;
        let asset = lot.asset.clone();
        if fee_qty.is_zero() {
            return Ok(None);
        }
        let p = self
            .positions
            .get_mut(&asset)
            .ok_or_else(|| Error::Invalid(format!("{asset} を保有していません")))?;
        p.locked_qty -= fee_qty;
        Ok(Some(CostBasisChange {
            asset,
            kind: "yield_exit_fee",
            qty_change: -fee_qty,
            jpy_amount: Decimal::ZERO,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: Decimal::ZERO,
        }))
    }

    /// 口を閉じて売却可能に戻す（解除完了・満期返還）。閉じた口を返す。
    pub fn release_lot(&mut self, lot_id: u64) -> Result<YieldLot> {
        let i = self
            .lots
            .iter()
            .position(|l| l.lot_id == lot_id)
            .ok_or_else(|| Error::Invalid(format!("利回りサービスの口 {lot_id} がありません")))?;
        // 途中解約手数料で数量が 0 になった口は、保有の記録がなくても閉じる
        if self.lots[i].qty.is_zero() {
            return Ok(self.lots.remove(i));
        }
        let asset = self.lots[i].asset.clone();
        let p = self
            .positions
            .get_mut(&asset)
            .ok_or_else(|| Error::Invalid(format!("{asset} を保有していません")))?;
        let lot = self.lots.remove(i);
        p.locked_qty -= lot.qty;
        p.qty += lot.qty;
        Ok(lot)
    }

    /// 報酬・貸借料の受け取り。受取時の時価を取得額として加え、平均単価を更新する（§9.2）。
    /// 受け取った数量は売却可能な保有に加える。
    pub fn apply_income(
        &mut self,
        asset: &str,
        qty: Decimal,
        price: Decimal,
        kind: YieldKind,
    ) -> Result<CostBasisChange> {
        if qty < Decimal::ZERO || price < Decimal::ZERO {
            return Err(Error::Invalid(format!(
                "{asset} の報酬の数量・時価が負です（{qty}、{price}）"
            )));
        }
        let amount = qty * price;
        let p = self.positions.entry(asset.to_string()).or_default();
        let total = p.total_qty();
        if total + qty > Decimal::ZERO {
            p.avg_cost = (total * p.avg_cost + amount) / (total + qty);
        }
        p.qty += qty;
        Ok(CostBasisChange {
            asset: asset.to_string(),
            kind: kind.income_kind(),
            qty_change: qty,
            jpy_amount: amount,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: Decimal::ZERO,
        })
    }

    /// 利回りサービス中の評価額のうち、取引所破綻時に保全されない分。
    pub fn unprotected_value(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        self.lots
            .iter()
            .filter(|l| !l.program.protected_on_default)
            .map(|l| l.qty * prices.get(&l.asset).copied().unwrap_or_default())
            .sum()
    }

    /// 利確分の移し先として貸し出している分の評価額（元手との比較から外す）。
    pub fn sweep_lot_value(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        self.lots
            .iter()
            .filter(|l| l.purpose == LotPurpose::Sweep)
            .map(|l| l.qty * prices.get(&l.asset).copied().unwrap_or_default())
            .sum()
    }

    /// 利回りサービス中・解除待ちの保有を `{"BTC": {"staking": "0.01"}}` 形式で返す。
    pub fn locked_json(&self) -> serde_json::Value {
        let mut m: BTreeMap<&str, BTreeMap<&str, Decimal>> = BTreeMap::new();
        for l in &self.lots {
            *m.entry(l.asset.as_str())
                .or_default()
                .entry(l.program.kind.as_str())
                .or_default() += l.qty;
        }
        serde_json::to_value(
            m.into_iter()
                .map(|(a, k)| {
                    (
                        a.to_string(),
                        k.into_iter()
                            .map(|(kind, q)| (kind.to_string(), crate::domain::fmt_dec(q)))
                            .collect::<BTreeMap<_, _>>(),
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        )
        .unwrap_or_default()
    }

    pub fn qty(&self, asset: &str) -> Decimal {
        self.positions.get(asset).map(|p| p.qty).unwrap_or_default()
    }

    pub fn cold_qty(&self, asset: &str) -> Decimal {
        self.positions
            .get(asset)
            .map(|p| p.cold_qty)
            .unwrap_or_default()
    }

    /// 買い: 平均単価 = (保有数量 × 平均単価 + 約定代金 + 手数料) ÷ (保有数量 + 買い数量)。
    pub fn apply_buy(
        &mut self,
        asset: &str,
        qty: Decimal,
        price: Decimal,
        fee_jpy: Decimal,
    ) -> Result<CostBasisChange> {
        let cost = price * qty + fee_jpy;
        if cost > self.jpy {
            return Err(Error::Invalid(format!(
                "JPY 残高 {} を超える買いです（{cost}）",
                self.jpy
            )));
        }
        self.jpy -= cost;
        let p = self.positions.entry(asset.to_string()).or_default();
        let total = p.total_qty();
        p.avg_cost = (total * p.avg_cost + cost) / (total + qty);
        p.qty += qty;
        Ok(CostBasisChange {
            asset: asset.to_string(),
            kind: "buy",
            qty_change: qty,
            jpy_amount: cost,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: Decimal::ZERO,
        })
    }

    /// 売り: 実現損益 = (約定代金 − 手数料) − 平均単価 × 売り数量。平均単価は変わらない。
    /// `kind` は `sell` または `forced_conversion`。
    pub fn apply_sell(
        &mut self,
        asset: &str,
        qty: Decimal,
        price: Decimal,
        fee_jpy: Decimal,
        kind: &'static str,
    ) -> Result<CostBasisChange> {
        let p = self
            .positions
            .get_mut(asset)
            .ok_or_else(|| Error::Invalid(format!("{asset} を保有していません")))?;
        if qty > p.qty {
            return Err(Error::Invalid(format!(
                "{asset} の保有 {} を超える売りです（{qty}）",
                p.qty
            )));
        }
        let proceeds = price * qty - fee_jpy;
        let realized = proceeds - p.avg_cost * qty;
        p.qty -= qty;
        let change = CostBasisChange {
            asset: asset.to_string(),
            kind,
            qty_change: -qty,
            jpy_amount: proceeds,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: realized,
        };
        if p.total_qty().is_zero() {
            self.positions.remove(asset);
        }
        self.jpy += proceeds;
        Ok(change)
    }

    /// 外部ウォレットへの移送。移送分は処分ではないため取得単価を変えない。
    /// 送金手数料（数量）は減少として記録する（税務上の扱いは要確認）。
    pub fn apply_withdrawal(
        &mut self,
        asset: &str,
        qty: Decimal,
        fee_qty: Decimal,
    ) -> Result<CostBasisChange> {
        let p = self
            .positions
            .get_mut(asset)
            .ok_or_else(|| Error::Invalid(format!("{asset} を保有していません")))?;
        if qty + fee_qty > p.qty {
            return Err(Error::Invalid(format!(
                "{asset} の保有 {} を超える移送です（{qty} + 手数料 {fee_qty}）",
                p.qty
            )));
        }
        p.qty -= qty + fee_qty;
        p.cold_qty += qty;
        Ok(CostBasisChange {
            asset: asset.to_string(),
            kind: "transfer_fee",
            qty_change: -fee_qty,
            jpy_amount: Decimal::ZERO,
            qty_after: p.total_qty(),
            avg_cost_after: p.avg_cost,
            realized_pnl_jpy: Decimal::ZERO,
        })
    }

    /// 取引所内資産の毀損（ストレスシナリオ、#15）。JPY と売却可能な保有、保全される利回りサービス中の
    /// 保有を `rate`、保全されない利回りサービス中の保有を `unprotected_rate` の割合で失ったものとする。
    /// 移送済み（cold）は減らさない。失った JPY と、銘柄ごとの減少（`loss_writeoff`）を返す。
    /// 減少は途中解約手数料・送金手数料と同じく平均単価を変えず、処分額・実現損益は 0 とする
    /// （税務上の扱いは要確認、§15）。
    pub fn apply_exchange_loss(
        &mut self,
        rate: Decimal,
        unprotected_rate: Decimal,
    ) -> Result<(Decimal, Vec<CostBasisChange>)> {
        let bad = |r: Decimal| r < Decimal::ZERO || r > Decimal::ONE;
        if bad(rate) || bad(unprotected_rate) {
            return Err(Error::Invalid(format!(
                "毀損の損失率は 0 以上 1 以下にしてください（{rate}、{unprotected_rate}）"
            )));
        }
        let jpy_lost = self.jpy * rate;
        self.jpy -= jpy_lost;
        let mut lost: BTreeMap<Asset, Decimal> = BTreeMap::new();
        for (a, p) in self.positions.iter_mut() {
            let q = p.qty * rate;
            if q > Decimal::ZERO {
                p.qty -= q;
                *lost.entry(a.clone()).or_default() += q;
            }
        }
        for l in self.lots.iter_mut() {
            let r = if l.program.protected_on_default {
                rate
            } else {
                unprotected_rate
            };
            let q = l.qty * r;
            if q > Decimal::ZERO {
                l.qty -= q;
                let p = self
                    .positions
                    .get_mut(&l.asset)
                    .ok_or_else(|| Error::Invalid(format!("{} を保有していません", l.asset)))?;
                p.locked_qty -= q;
                *lost.entry(l.asset.clone()).or_default() += q;
            }
        }
        let mut changes = Vec::new();
        for (a, q) in lost {
            let p = self
                .positions
                .get(&a)
                .ok_or_else(|| Error::Invalid(format!("{a} を保有していません")))?;
            changes.push(CostBasisChange {
                asset: a.clone(),
                kind: "loss_writeoff",
                qty_change: -q,
                jpy_amount: Decimal::ZERO,
                qty_after: p.total_qty(),
                avg_cost_after: p.avg_cost,
                realized_pnl_jpy: Decimal::ZERO,
            });
            if p.total_qty().is_zero() && !self.lots.iter().any(|l| l.asset == a) {
                self.positions.remove(&a);
            }
        }
        Ok((jpy_lost, changes))
    }

    /// 取引所内の評価額（JPY ＋ 売却可能な保有 ＋ 利回りサービス中の保有）。
    pub fn hot_value(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        self.jpy
            + self
                .positions
                .iter()
                .map(|(a, p)| (p.qty + p.locked_qty) * prices.get(a).copied().unwrap_or_default())
                .sum::<Decimal>()
    }

    /// 保有（取引所内・利回りサービス中・移送済みのすべて）の取得価額と評価額（#23 の含み損）。
    /// 価格の分からない銘柄は両方から除く（評価額 0 として含み損に数えないため）。
    pub fn holdings_cost_value(&self, prices: &HashMap<Asset, Decimal>) -> (Decimal, Decimal) {
        let mut cost = Decimal::ZERO;
        let mut value = Decimal::ZERO;
        for (a, p) in &self.positions {
            let q = p.total_qty();
            if q <= Decimal::ZERO {
                continue;
            }
            let Some(price) = prices.get(a) else {
                continue;
            };
            cost += q * p.avg_cost;
            value += q * *price;
        }
        (cost, value)
    }

    /// 移送済みの評価額。
    pub fn cold_value(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        self.positions
            .iter()
            .map(|(a, p)| p.cold_qty * prices.get(a).copied().unwrap_or_default())
            .sum()
    }

    /// 取引所内で最大の 1 銘柄が占める比率（集中度）。
    pub fn max_weight(&self, prices: &HashMap<Asset, Decimal>) -> Decimal {
        let hot = self.hot_value(prices);
        if hot <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        self.positions
            .iter()
            .map(|(a, p)| (p.qty + p.locked_qty) * prices.get(a).copied().unwrap_or_default())
            .max()
            .unwrap_or_default()
            / hot
    }

    /// 売却可能な（端数でない）保有を評価額の大きい順に返す。
    /// `min_qty` は銘柄ごとの売却できる最小の保有量（未登録なら 0 を超えれば端数ではない）。
    pub fn sellable(
        &self,
        prices: &HashMap<Asset, Decimal>,
        min_qty: impl Fn(&str) -> Option<Decimal>,
    ) -> Vec<Asset> {
        let mut v: Vec<(Decimal, Asset)> = self
            .positions
            .iter()
            .filter(|(a, p)| p.qty > Decimal::ZERO && min_qty(a).is_none_or(|m| p.qty >= m))
            .map(|(a, p)| {
                (
                    p.qty * prices.get(a).copied().unwrap_or_default(),
                    a.clone(),
                )
            })
            .collect();
        v.sort_by(|x, y| y.0.cmp(&x.0).then_with(|| x.1.cmp(&y.1)));
        v.into_iter().map(|(_, a)| a).collect()
    }

    /// 取引所内の保有（端数を含む）を `{"BTC": "0.01"}` 形式で返す。
    pub fn holdings_json(&self) -> serde_json::Value {
        let m: serde_json::Map<String, serde_json::Value> = self
            .positions
            .iter()
            .filter(|(_, p)| !p.qty.is_zero())
            .map(|(a, p)| {
                (
                    a.clone(),
                    serde_json::Value::String(crate::domain::fmt_dec(p.qty)),
                )
            })
            .collect();
        serde_json::Value::Object(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::dec;

    #[test]
    fn moving_average_and_realized_pnl() {
        let mut p = Portfolio::new(dec("100000"));
        p.apply_buy("BTC", dec("0.01"), dec("1000000"), dec("10"))
            .unwrap();
        // 平均単価 = (10000 + 10) / 0.01 = 1,001,000
        assert_eq!(p.positions["BTC"].avg_cost, dec("1001000"));
        p.apply_buy("BTC", dec("0.01"), dec("2000000"), dec("20"))
            .unwrap();
        // (0.01 × 1,001,000 + 20,020) / 0.02 = 1,501,500
        assert_eq!(p.positions["BTC"].avg_cost, dec("1501500"));
        let c = p
            .apply_sell("BTC", dec("0.01"), dec("3000000"), dec("30"), "sell")
            .unwrap();
        // (30000 - 30) - 1,501,500 × 0.01 = 14,955
        assert_eq!(c.realized_pnl_jpy, dec("14955"));
        assert_eq!(c.avg_cost_after, dec("1501500"));
        assert_eq!(
            p.jpy,
            dec("100000") - dec("10010") - dec("20020") + dec("29970")
        );
    }

    #[test]
    fn withdrawal_keeps_cost_basis_and_counts_cold() {
        let mut p = Portfolio::new(dec("100000"));
        p.apply_buy("BTC", dec("0.01"), dec("1000000"), dec("0"))
            .unwrap();
        let c = p
            .apply_withdrawal("BTC", dec("0.004"), dec("0.0006"))
            .unwrap();
        assert_eq!(c.kind, "transfer_fee");
        assert_eq!(p.qty("BTC"), dec("0.0054"));
        assert_eq!(p.cold_qty("BTC"), dec("0.004"));
        assert_eq!(p.positions["BTC"].avg_cost, dec("1000000"));
        // 後の買いは移送済み分も含めた移動平均になる: (0.0094 × 1,000,000 + 1,200) / 0.01
        p.apply_buy("BTC", dec("0.0006"), dec("2000000"), dec("0"))
            .unwrap();
        assert_eq!(p.positions["BTC"].avg_cost, dec("1060000"));
        assert!(p.apply_withdrawal("BTC", dec("1"), dec("0")).is_err());
    }

    #[test]
    fn dust_is_not_sellable_but_is_valued() {
        let mut p = Portfolio::new(dec("0"));
        p.positions.insert(
            "BTC".into(),
            Position {
                qty: dec("0.00005"),
                avg_cost: dec("1"),
                ..Default::default()
            },
        );
        p.positions.insert(
            "ETH".into(),
            Position {
                qty: dec("1"),
                avg_cost: dec("1"),
                ..Default::default()
            },
        );
        let prices: HashMap<Asset, Decimal> = [
            ("BTC".to_string(), dec("10000000")),
            ("ETH".to_string(), dec("400000")),
        ]
        .into();
        let min = |a: &str| {
            if a == "BTC" {
                Some(dec("0.0001"))
            } else {
                Some(dec("0.001"))
            }
        };
        assert_eq!(p.sellable(&prices, min), vec!["ETH".to_string()]);
        assert_eq!(p.hot_value(&prices), dec("400500"));
    }

    /// 取引所内資産の毀損（#15）: JPY・売却可能な保有・保全される口は rate、保全されない口は
    /// unprotected_rate の割合で減り、移送済みは減らない。平均単価は変えない。
    #[test]
    fn exchange_loss_spares_cold_and_uses_the_unprotected_rate() {
        let mut p = Portfolio::new(dec("100000"));
        p.apply_buy("ETH", dec("4"), dec("1000"), Decimal::ZERO)
            .unwrap();
        p.apply_buy("BTC", dec("2"), dec("10000"), Decimal::ZERO)
            .unwrap();
        p.apply_withdrawal("BTC", dec("1"), Decimal::ZERO).unwrap();
        p.start_lot(&program(true), dec("1"), LotPurpose::Holding, Timestamp(0))
            .unwrap();
        p.start_lot(&program(false), dec("2"), LotPurpose::Holding, Timestamp(0))
            .unwrap();
        let jpy = p.jpy;
        let (jpy_lost, changes) = p.apply_exchange_loss(dec("0.5"), dec("1")).unwrap();
        assert_eq!(jpy_lost, jpy * dec("0.5"));
        assert_eq!(p.jpy, jpy * dec("0.5"));
        // ETH: 売却可能 1 → 0.5、保全される口 1 → 0.5、保全されない口 2 → 0（合計 3 を失う）
        let eth = &p.positions["ETH"];
        assert_eq!((eth.qty, eth.locked_qty), (dec("0.5"), dec("0.5")));
        assert_eq!(eth.avg_cost, dec("1000"), "平均単価は変えない");
        // BTC: 取引所内 1 → 0.5、移送済み 1 はそのまま
        let btc = &p.positions["BTC"];
        assert_eq!((btc.qty, btc.cold_qty), (dec("0.5"), dec("1")));
        let by: std::collections::HashMap<_, _> = changes
            .iter()
            .map(|c| (c.asset.as_str(), (c.kind, c.qty_change, c.qty_after)))
            .collect();
        assert_eq!(by["ETH"], ("loss_writeoff", dec("-3"), dec("1")));
        assert_eq!(by["BTC"], ("loss_writeoff", dec("-0.5"), dec("1.5")));
        assert!(p.apply_exchange_loss(dec("1.5"), dec("1")).is_err());
    }

    fn program(protected: bool) -> YieldProgram {
        YieldProgram {
            id: 1,
            exchange: "ex".into(),
            asset: "ETH".into(),
            kind: YieldKind::Staking,
            name: None,
            annual_rate: dec("0.05"),
            lock_days: 10,
            unbonding_days: 2,
            early_exit: crate::catalog::EarlyExit::Allowed,
            payout_interval_days: 1,
            min_qty: None,
            protected_on_default: protected,
        }
    }

    #[test]
    fn locked_lots_are_valued_but_not_sellable() {
        let mut p = Portfolio::new(dec("1000"));
        p.apply_buy("ETH", dec("2"), dec("100"), dec("0")).unwrap();
        let t = Timestamp(0);
        let id = p
            .start_lot(&program(false), dec("1.5"), LotPurpose::Holding, t)
            .unwrap();
        assert!(
            p.start_lot(&program(false), dec("1"), LotPurpose::Holding, t)
                .is_err()
        );
        let prices: HashMap<Asset, Decimal> = [("ETH".to_string(), dec("200"))].into();
        assert_eq!(p.qty("ETH"), dec("0.5"));
        assert_eq!(p.locked_qty("ETH"), dec("1.5"));
        assert_eq!(p.hot_value(&prices), dec("1200"));
        assert_eq!(p.unprotected_value(&prices), dec("300"));
        assert_eq!(p.max_weight(&prices), dec("400") / dec("1200"));
        assert_eq!(
            p.locked_json(),
            serde_json::json!({"ETH": {"staking": "1.5"}})
        );
        // 報酬は時価で取得: (2 × 100 + 0.1 × 200) ÷ 2.1
        let c = p
            .apply_income("ETH", dec("0.1"), dec("200"), YieldKind::Staking)
            .unwrap();
        assert_eq!(c.kind, "staking_reward");
        assert_eq!(c.jpy_amount, dec("20"));
        assert_eq!(p.positions["ETH"].avg_cost, dec("220") / dec("2.1"));
        // 途中解約手数料は数量の減少のみ
        let avg = p.positions["ETH"].avg_cost;
        let fee = p
            .request_exit(id, Timestamp(5), dec("0.015"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (fee.kind, fee.qty_change),
            ("yield_exit_fee", dec("-0.015"))
        );
        assert_eq!(p.positions["ETH"].avg_cost, avg);
        assert_eq!(
            p.lot(id).unwrap().earliest_available(Timestamp(1)),
            Timestamp(5)
        );
        let lot = p.release_lot(id).unwrap();
        assert_eq!(lot.qty, dec("1.485"));
        assert_eq!(p.qty("ETH"), dec("2.085"));
        assert_eq!(p.locked_qty("ETH"), Decimal::ZERO);
        assert!(p.lots.is_empty());
    }

    #[test]
    fn maturing_lending_pays_and_returns_at_maturity() {
        let mut p = Portfolio::new(dec("1000"));
        p.apply_buy("ETH", dec("1"), dec("100"), dec("0")).unwrap();
        let day = crate::domain::time::DAY_MS;
        let prog = YieldProgram {
            kind: YieldKind::Lending,
            lock_days: 7,
            unbonding_days: 2,
            payout_interval_days: 30,
            early_exit: crate::catalog::EarlyExit::None,
            ..program(false)
        };
        let id = p
            .start_lot(&prog, dec("1"), LotPurpose::Holding, Timestamp(0))
            .unwrap();
        let lot = p.lot(id).unwrap();
        // 付与間隔が満期より長くても、初回の付与は満期
        assert_eq!(lot.next_payout, Some(Timestamp(7 * day)));
        // 未申請の満期つき貸出は、解除待ちを足さず満期で売却可能になる
        assert_eq!(lot.earliest_available(Timestamp(day)), Timestamp(7 * day));
    }

    #[test]
    fn zero_quantity_lot_closes_without_position() {
        let mut p = Portfolio::new(dec("0"));
        p.apply_buy("ETH", dec("1"), dec("0"), dec("0")).unwrap();
        let prog = YieldProgram {
            early_exit: crate::catalog::EarlyExit::WithFee(dec("1")),
            ..program(true)
        };
        let id = p
            .start_lot(&prog, dec("1"), LotPurpose::Holding, Timestamp(0))
            .unwrap();
        p.request_exit(id, Timestamp(1), dec("1")).unwrap();
        // 同じ銘柄の売却などで保有の記録が消えた状態（全数量 0 の保有は apply_sell が削除する）
        assert!(p.positions["ETH"].total_qty().is_zero());
        p.positions.remove("ETH");
        let lot = p.release_lot(id).unwrap();
        assert!(lot.qty.is_zero());
        assert!(p.lots.is_empty());
    }
}
