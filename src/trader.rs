use anyhow::{Result, bail};
use serde::Serialize;
use tracing::info;

use crate::strategy::Signal;

#[derive(Debug, Clone, Copy)]
struct Position {
    quantity: f64,
    entry_price: f64,
    entry_fee: f64,
    stop: Option<f64>,
    target: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Trade {
    pub timestamp: i64,
    pub side: &'static str,
    pub price: f64,
    pub quantity: f64,
    pub fee: f64,
    pub realized_pnl: f64,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct TraderState {
    pub cash: f64,
    pub position_quantity: Option<f64>,
    pub entry_price: Option<f64>,
    pub entry_fee: Option<f64>,
    pub stop: Option<f64>,
    pub target: Option<f64>,
}

pub struct PaperTrader {
    cash: f64,
    position: Option<Position>,
    position_fraction: f64,
    fee_rate: f64,
    stop_loss: f64,
    take_profit: f64,
    last_price: f64,
}

impl PaperTrader {
    pub fn new(
        cash: f64,
        position_fraction: f64,
        fee_rate: f64,
        stop_loss: f64,
        take_profit: f64,
    ) -> Result<Self> {
        if !cash.is_finite()
            || cash < 0.0
            || !(0.0..1.0).contains(&position_fraction)
            || !fee_rate.is_finite()
            || !(0.0..1.0).contains(&fee_rate)
            || !stop_loss.is_finite()
            || !(0.0..1.0).contains(&stop_loss)
            || !take_profit.is_finite()
            || take_profit <= 0.0
        {
            bail!("invalid paper trader cash or position fraction");
        }
        Ok(Self {
            cash,
            position: None,
            position_fraction,
            fee_rate,
            stop_loss,
            take_profit,
            last_price: 0.0,
        })
    }

    pub fn from_state(
        state: TraderState,
        position_fraction: f64,
        fee_rate: f64,
        stop_loss: f64,
        take_profit: f64,
    ) -> Result<Self> {
        let mut trader = Self::new(
            state.cash,
            position_fraction,
            fee_rate,
            stop_loss,
            take_profit,
        )?;
        trader.position = match (state.position_quantity, state.entry_price) {
            (Some(quantity), Some(entry_price)) => Some(Position {
                quantity,
                entry_price,
                entry_fee: state.entry_fee.unwrap_or(0.0),
                stop: state.stop,
                target: state.target,
            }),
            _ => None,
        };
        Ok(trader)
    }

    pub fn on_market_candle(
        &mut self,
        candle: &crate::binance::Candle,
        signal: Option<Signal>,
        atr: Option<f64>,
        config: &crate::config::Config,
    ) -> Option<Trade> {
        if candle.validate().is_err() {
            return None;
        }
        self.last_price = candle.close;
        if let Some(p) = self.position {
            let stop = p.stop.unwrap_or(p.entry_price * (1.0 - self.stop_loss));
            let target = p.target.unwrap_or(p.entry_price * (1.0 + self.take_profit));
            // Gap exits fill at the open; ambiguous bars conservatively hit the stop first.
            if candle.open <= stop {
                return self.sell(candle.open, "stop loss", candle.close_time);
            }
            if candle.open >= target {
                return self.sell(candle.open, "take profit", candle.close_time);
            }
            if candle.low <= stop {
                return self.sell(stop, "stop loss", candle.close_time);
            }
            if candle.high >= target {
                return self.sell(target, "take profit", candle.close_time);
            }
            if signal == Some(Signal::Sell) {
                return self.sell(candle.close, "EMA crossover", candle.close_time);
            }
            return None;
        }
        if signal != Some(Signal::Buy) {
            return None;
        }
        if config.strategy != crate::strategy::Variant::D {
            return Some(self.buy(candle.close, candle.close_time));
        }
        let plan = crate::risk::RiskManager::plan(
            self.cash,
            self.cash,
            config.risk_per_trade,
            candle.close,
            atr?,
            self.fee_rate,
        )?;
        let fee = plan.quantity * candle.close * self.fee_rate;
        self.cash = (self.cash - plan.quantity * candle.close - fee).max(0.0);
        self.position = Some(Position {
            quantity: plan.quantity,
            entry_price: candle.close,
            entry_fee: fee,
            stop: Some(plan.stop_loss),
            target: Some(plan.take_profit),
        });
        Some(Trade {
            timestamp: candle.close_time,
            side: "BUY",
            price: candle.close,
            quantity: plan.quantity,
            fee,
            realized_pnl: 0.0,
            reason: "EMA trend + ATR risk",
        })
    }

    #[cfg(test)]
    pub fn on_candle(
        &mut self,
        price: f64,
        signal: Option<Signal>,
        timestamp: i64,
    ) -> Option<Trade> {
        self.last_price = price;
        if let Some(position) = self.position {
            let change = price / position.entry_price - 1.0;
            if change <= -self.stop_loss {
                return self.sell(price, "stop loss", timestamp);
            }
            if change >= self.take_profit {
                return self.sell(price, "take profit", timestamp);
            }
        }
        match signal {
            Some(Signal::Buy) if self.position.is_none() => Some(self.buy(price, timestamp)),
            Some(Signal::Sell) if self.position.is_some() => {
                self.sell(price, "EMA crossover", timestamp)
            }
            _ => None,
        }
    }

    fn buy(&mut self, price: f64, timestamp: i64) -> Trade {
        let budget = self.cash * self.position_fraction;
        let quantity = budget * (1.0 - self.fee_rate) / price;
        let fee = budget * self.fee_rate;
        self.cash -= budget;
        self.position = Some(Position {
            quantity,
            entry_price: price,
            entry_fee: fee,
            stop: None,
            target: None,
        });
        info!(
            side = "BUY",
            price,
            quantity,
            fee,
            cash = self.cash,
            "paper order filled"
        );
        Trade {
            timestamp,
            side: "BUY",
            price,
            quantity,
            fee,
            realized_pnl: 0.0,
            reason: "EMA crossover",
        }
    }

    fn sell(&mut self, price: f64, reason: &'static str, timestamp: i64) -> Option<Trade> {
        if let Some(position) = self.position.take() {
            let gross = position.quantity * price;
            let fee = gross * self.fee_rate;
            let proceeds = gross * (1.0 - self.fee_rate);
            let pnl = proceeds - position.quantity * position.entry_price - position.entry_fee;
            self.cash += proceeds;
            info!(
                side = "SELL",
                price,
                quantity = position.quantity,
                fee,
                pnl,
                cash = self.cash,
                reason,
                "paper order filled"
            );
            return Some(Trade {
                timestamp,
                side: "SELL",
                price,
                quantity: position.quantity,
                fee,
                realized_pnl: pnl,
                reason,
            });
        }
        None
    }

    pub fn cash(&self) -> f64 {
        self.cash
    }
    pub fn last_price(&self) -> f64 {
        self.last_price
    }
    pub fn equity(&self, price: f64) -> f64 {
        self.cash
            + self
                .position
                .map_or(0.0, |position| position.quantity * price)
    }

    pub fn state(&self) -> TraderState {
        TraderState {
            cash: self.cash,
            position_quantity: self.position.map(|position| position.quantity),
            entry_price: self.position.map(|position| position.entry_price),
            entry_fee: self.position.map(|p| p.entry_fee),
            stop: self.position.and_then(|p| p.stop),
            target: self.position.and_then(|p| p.target),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_loss_closes_position() {
        let mut trader = PaperTrader::new(1_000.0, 0.5, 0.0, 0.02, 0.04).unwrap();
        trader.on_candle(100.0, Some(Signal::Buy), 1);
        assert_eq!(trader.cash(), 500.0);
        trader.on_candle(97.0, None, 2);
        assert_eq!(trader.equity(97.0), trader.cash());
        assert!(trader.cash() < 1_000.0);
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;
    use crate::{binance::Candle, config::Config, strategy::Variant};
    fn candle(open: f64, high: f64, low: f64, close: f64) -> Candle {
        Candle {
            close_time: 1,
            open,
            high,
            low,
            close,
            volume: 100.0,
        }
    }
    #[test]
    fn atr_stop_is_fixed_and_both_fees_are_in_realized_pnl() {
        let mut config = Config::default_for_test();
        config.strategy = Variant::D;
        let mut trader = PaperTrader::new(10000.0, 0.25, 0.001, 0.02, 0.04).unwrap();
        let buy = trader
            .on_market_candle(
                &candle(100.0, 100.0, 100.0, 100.0),
                Some(Signal::Buy),
                Some(2.0),
                &config,
            )
            .unwrap();
        let state = trader.state();
        assert_eq!(state.stop, Some(96.0));
        assert_eq!(state.target, Some(106.0));
        let mut trader = PaperTrader::from_state(state, 0.25, 0.001, 0.02, 0.04).unwrap();
        let sell = trader
            .on_market_candle(
                &candle(100.0, 107.0, 95.0, 101.0),
                None,
                Some(10.0),
                &config,
            )
            .unwrap();
        assert_eq!(sell.reason, "stop loss");
        assert_eq!(sell.price, 96.0);
        assert!((sell.realized_pnl + 100.0).abs() < 1e-8);
        assert!((trader.cash() - 9900.0).abs() < 1e-8);
        assert!(
            (sell.realized_pnl - (sell.quantity * (sell.price - buy.price) - buy.fee - sell.fee))
                .abs()
                < 1e-8
        );
    }
    #[test]
    fn gap_stop_fills_at_open_and_tiny_atr_cannot_overdraw_cash() {
        let mut config = Config::default_for_test();
        config.strategy = Variant::D;
        let mut trader = PaperTrader::new(1000.0, 0.25, 0.0, 0.02, 0.04).unwrap();
        trader
            .on_market_candle(
                &candle(100.0, 100.0, 100.0, 100.0),
                Some(Signal::Buy),
                Some(0.01),
                &config,
            )
            .unwrap();
        assert_eq!(trader.cash(), 0.0);
        let mut trader = PaperTrader::from_state(trader.state(), 0.25, 0.0, 0.02, 0.04).unwrap();
        let sell = trader
            .on_market_candle(&candle(90.0, 91.0, 89.0, 90.0), None, None, &config)
            .unwrap();
        assert_eq!(sell.price, 90.0);
    }
}
