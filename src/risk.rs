/// Long-only spot trade plan. Sizing reserves both entry and stop-exit fees.
#[derive(Debug, Clone, Copy)]
pub struct TradePlan {
    pub quantity: f64,
    pub stop_loss: f64,
    pub take_profit: f64,
}

impl TradePlan {
    pub fn covers_costs(&self, entry: f64, fee: f64, slippage: f64) -> bool {
        self.take_profit * (1.0 - slippage) * (1.0 - fee) > entry * (1.0 + slippage) * (1.0 + fee)
    }
}

pub struct RiskManager;
impl RiskManager {
    /// Decimal quote budget used by exchange execution, before exchange caps/rounding.
    pub fn quote_budget(
        cash: rust_decimal::Decimal,
        risk: f64,
        stop_fraction: f64,
        fee_rate: f64,
    ) -> anyhow::Result<rust_decimal::Decimal> {
        use anyhow::{Context, ensure};
        use rust_decimal::Decimal;
        use std::str::FromStr;
        ensure!(
            cash >= Decimal::ZERO
                && risk.is_finite()
                && risk > 0.0
                && risk < 1.0
                && stop_fraction.is_finite()
                && stop_fraction > 0.0
                && stop_fraction < 1.0
                && fee_rate.is_finite()
                && (0.0..1.0).contains(&fee_rate),
            "invalid risk sizing inputs"
        );
        let risk = Decimal::from_str(&risk.to_string()).context("invalid risk")?;
        let stop = Decimal::from_str(&stop_fraction.to_string()).context("invalid stop")?;
        let fee = Decimal::from_str(&fee_rate.to_string()).context("invalid fee")?;
        Ok((cash * risk / (stop + fee * (Decimal::from(2) - stop)))
            .min(cash / (Decimal::ONE + fee)))
    }

    pub fn plan(
        equity: f64,
        cash: f64,
        risk: f64,
        entry: f64,
        atr: f64,
        fee: f64,
    ) -> Option<TradePlan> {
        if [equity, cash, risk, entry, atr]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.0)
            || !fee.is_finite()
            || !(0.0..1.0).contains(&fee)
            || risk >= 1.0
        {
            return None;
        }
        let stop_loss = entry - 2.0 * atr;
        let take_profit = entry + 3.0 * atr;
        if stop_loss <= 0.0 || !take_profit.is_finite() {
            return None;
        }
        let risk_per_unit = entry - stop_loss + fee * (entry + stop_loss);
        let quantity = (equity * risk / risk_per_unit).min(cash / (entry * (1.0 + fee)));
        if !quantity.is_finite() || quantity <= 0.0 {
            return None;
        }
        Some(TradePlan {
            quantity,
            stop_loss,
            take_profit,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizing_and_fee_budget() {
        let p = RiskManager::plan(10_000.0, 10_000.0, 0.01, 70_000.0, 500.0, 0.0).unwrap();
        assert_eq!(p.quantity, 0.1);
        assert_eq!(p.stop_loss, 69_000.0);
        assert_eq!(p.take_profit, 71_500.0);
        let p = RiskManager::plan(10_000.0, 10_000.0, 0.01, 70_000.0, 500.0, 0.001).unwrap();
        assert!((p.quantity * (1_000.0 + 139.0) - 100.0).abs() < 1e-9);
        assert!(RiskManager::plan(100.0, 100.0, 0.01, 1.0, 1.0, 0.0).is_none());
    }
}
