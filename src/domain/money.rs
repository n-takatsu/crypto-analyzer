//! 10 進数（`rust_decimal::Decimal`）の文字列変換。
//!
//! 価格・数量・金額は f64 を使わず、データベースには 10 進文字列（TEXT）で保存する。

use std::str::FromStr;

use rust_decimal::Decimal;

use crate::{Error, Result};

/// 10 進文字列を `Decimal` に変換する。指数表記も受け付ける。
pub fn parse_dec(s: &str) -> Result<Decimal> {
    let t = s.trim();
    Decimal::from_str(t)
        .or_else(|_| Decimal::from_scientific(t))
        .map_err(|e| Error::Parse(format!("10 進数として解釈できません ({t}): {e}")))
}

/// データベースに保存する文字列表現（末尾の 0 を除く）。
pub fn fmt_dec(d: Decimal) -> String {
    d.normalize().to_string()
}

/// テストや定数用の簡易変換。不正な文字列なら panic する。
pub fn dec(s: &str) -> Decimal {
    parse_dec(s).expect("invalid decimal literal")
}

/// 数量の刻みが登録されていない場合に使う小数点以下の桁数。
pub const DEFAULT_QTY_DP: u32 = 8;

/// `step` の倍数に切り捨てる。`step` が未指定（または 0 以下）なら小数点以下 8 桁に切り捨てる。
/// 割り算の結果を丸めずに使うと、約定代金と手数料の合計が予算をわずかに超えることがあるため。
pub fn floor_to_step(value: Decimal, step: Option<Decimal>) -> Decimal {
    match step {
        Some(s) if s > Decimal::ZERO => {
            // 割り算の結果は 28 桁で丸められ、境界の直下で整数に丸め上がることがある。
            // 結果が value を超えたら 1 刻み戻し、「value 以下の最大の step の倍数」を保証する。
            let mut r = (value / s).floor() * s;
            while r > value {
                r -= s;
            }
            r
        }
        _ => value.round_dp_with_strategy(DEFAULT_QTY_DP, rust_decimal::RoundingStrategy::ToZero),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format() {
        assert_eq!(fmt_dec(dec("1.2300")), "1.23");
        assert_eq!(parse_dec("1e-4").unwrap(), dec("0.0001"));
        assert!(parse_dec("abc").is_err());
    }

    #[test]
    fn floor_step() {
        assert_eq!(
            floor_to_step(dec("0.123456"), Some(dec("0.0001"))),
            dec("0.1234")
        );
        assert_eq!(floor_to_step(dec("0.123456789"), None), dec("0.12345678"));
        // 回帰テスト: 刻みの倍数の直下（28 桁）で、結果が入力を超えない
        let v = dec("2.9999999999999999999999999999");
        let r = floor_to_step(v, Some(dec("3")));
        assert!(r <= v, "{r} > {v}");
        assert_eq!(r, dec("0"));
        assert_eq!(floor_to_step(dec("3"), Some(dec("3"))), dec("3"));
        assert_eq!(floor_to_step(dec("2.9"), Some(dec("3"))), dec("0"));
    }
}
