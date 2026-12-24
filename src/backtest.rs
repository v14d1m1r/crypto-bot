use anyhow::Result;
use serde::Serialize;

use crate::{binance::Candle, config::Config, strategy::StrategyEngine, trader::PaperTrader};

#[derive(Debug, Serialize)]
pub struct BacktestReport {
    #[serde(skip)]
    curve: Vec<f64>,
    pub buy_hold_percent: f64,
    pub total_fees: f64,
    pub largest_buy_quote: f64,
    pub expectancy: Option<f64>,
    pub drawdown_halt_at: Option<i64>,
    pub first_execution_bar_close: i64,
    pub last_close: i64,
    pub fee_rate: f64,
    pub slippage: f64,
    pub max_order_quote: f64,
    pub sim_min_quote: f64,
    pub strategy: crate::strategy::Variant,
    pub profit_factor: Option<f64>,
    pub average_win: f64,
    pub average_loss: f64,
    pub sharpe: Option<f64>,
    pub symbol: String,
    pub interval: String,
    pub candles: usize,
    pub fast_ema: usize,
    pub slow_ema: usize,
    pub starting_cash: f64,
    pub ending_equity: f64,
    pub return_percent: f64,
    pub max_drawdown_percent: f64,
    pub trades: usize,
    pub closed_positions: usize,
    pub winning_positions: usize,
    pub win_rate_percent: f64,
}

pub async fn command(mut markets: Vec<Config>, compare: bool) -> Result<()> {
    use crate::strategy::Variant;
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    let mut histories = Vec::new();
    for market in &mut markets {
        if compare {
            market.strategy = Variant::D;
        }
        let bars = crate::binance::history_until(market, market.backtest_limit, cutoff).await?;
        if let Some(first) = histories.first() {
            let first: &Vec<Candle> = first;
            anyhow::ensure!(
                first
                    .iter()
                    .map(|c| c.close_time)
                    .eq(bars.iter().map(|c| c.close_time)),
                "portfolio histories are not aligned"
            );
        }
        histories.push(bars);
    }
    let warmup = markets[0].warmup();
    let variants = if compare {
        vec![Variant::A, Variant::B, Variant::C, Variant::D]
    } else {
        vec![markets[0].strategy]
    };
    let mut results = Vec::new();
    for variant in variants {
        let mut reports = Vec::new();
        for (market, bars) in markets.iter_mut().zip(&histories) {
            market.strategy = variant;
            reports.push(run_after_warmup(market, bars, warmup)?);
        }
        results.push(summarize(&reports)?);
    }
    let output = if compare {
        serde_json::json!(results)
    } else {
        results.remove(0)
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

pub(crate) fn summarize(reports: &[BacktestReport]) -> Result<serde_json::Value> {
    let variant = reports[0].strategy;
    if reports.len() == 1 {
        Ok(serde_json::to_value(&reports[0])?)
    } else {
        let start = reports.iter().map(|r| r.starting_cash).sum::<f64>();
        let end = reports.iter().map(|r| r.ending_equity).sum::<f64>();
        let mut peak = start;
        let mut drawdown = 0f64;
        for (x, y) in reports[0].curve.iter().zip(&reports[1].curve) {
            peak = peak.max(x + y);
            drawdown = drawdown.max(1. - (x + y) / peak);
        }
        Ok(
            serde_json::json!({"strategy":variant,"starting_cash":start,"ending_equity":end,
                "return_percent":(end/start-1.)*100.,"max_drawdown_percent":drawdown*100.,
                "buy_hold_percent":(reports[0].buy_hold_percent+reports[1].buy_hold_percent)/2.,"markets":reports}),
        )
    }
}

#[derive(Default)]
struct Day {
    number: i64,
    entries: i64,
    losses: i64,
    realized: f64,
    halted: bool,
}

impl Day {
    fn observe(&mut self, trade: &crate::trader::Trade, config: &Config) {
        if trade.side == "BUY" {
            self.entries += 1;
        } else {
            self.realized += trade.realized_pnl;
            self.losses = if trade.realized_pnl < 0. {
                self.losses + 1
            } else {
                0
            };
        }
        self.halted |= self.entries >= config.max_entries_per_day
            || self.losses >= config.max_consecutive_losses
            || self.realized <= -config.max_daily_loss_quote;
    }
}

#[cfg(test)]
pub fn run(config: &Config, candles: &[Candle]) -> Result<BacktestReport> {
    run_after_warmup(config, candles, config.warmup())
}

pub fn run_after_warmup(
    config: &Config,
    candles: &[Candle],
    warmup: usize,
) -> Result<BacktestReport> {
    simulate(config, candles, warmup, |_, signal, _| signal)
}

pub(crate) fn simulate(
    config: &Config,
    candles: &[Candle],
    warmup: usize,
    mut entry_rule: impl FnMut(
        usize,
        Option<crate::strategy::Signal>,
        crate::strategy::EntryChecks,
    ) -> Option<crate::strategy::Signal>,
) -> Result<BacktestReport> {
    anyhow::ensure!(
        candles.len() > warmup + 1,
        "not enough candles after indicator warmup"
    );
    let mut strategy = StrategyEngine::new(config)?;
    let mut trader = PaperTrader::new(
        config.starting_cash,
        config.position_fraction,
        config.fee_rate,
        config.stop_loss,
        config.take_profit,
    )?;
    let mut curve = Vec::with_capacity(candles.len());
    let mut day = Day::default();
    let mut drawdown_halt_at = None;
    let mut largest_buy_quote = 0f64;
    let mut total_fees = 0.;
    let mut peak = config.starting_cash;
    let mut max_drawdown: f64 = 0.0;
    let mut trades = 0;
    let mut closed_positions = 0;
    let mut winning_positions = 0;

    let mut wins = 0.0;
    let mut losses = 0.0;
    let mut losing_positions = 0;
    let mut returns = Vec::new();
    let mut previous_equity = config.starting_cash;
    let mut pending = None;
    let mut pending_atr = None;
    let mut previous_time = None;
    for (index, candle) in candles.iter().enumerate() {
        candle.validate()?;
        anyhow::ensure!(
            previous_time.is_none_or(|t| candle.close_time > t),
            "backtest candles must be strictly chronological"
        );
        previous_time = Some(candle.close_time);
        // A close-confirmed signal executes at the NEXT candle's open.
        let open = Candle {
            close_time: candle.close_time,
            open: candle.open,
            high: candle.open,
            low: candle.open,
            close: candle.open,
            volume: 0.0,
        };
        let number = candle.close_time.div_euclid(86_400_000);
        if day.number != number {
            day = Day {
                number,
                ..Day::default()
            };
        }
        if (day.halted || drawdown_halt_at.is_some())
            && pending == Some(crate::strategy::Signal::Buy)
        {
            pending = None;
        }
        let opening = trader.on_market_candle(
            &open,
            pending,
            pending_atr.map(|fraction: f64| fraction * candle.open),
            config,
        );
        let intrabar = trader.on_market_candle(candle, None, None, config);
        for trade in opening.into_iter().chain(intrabar) {
            day.observe(&trade, config);
            total_fees += trade.fee;
            if trade.side == "BUY" {
                largest_buy_quote = largest_buy_quote.max(trade.price * trade.quantity);
            }
            trades += 1;
            if trade.side == "SELL" {
                closed_positions += 1;
                if trade.realized_pnl > 0.0 {
                    winning_positions += 1;
                    wins += trade.realized_pnl;
                } else if trade.realized_pnl < 0.0 {
                    losing_positions += 1;
                    losses -= trade.realized_pnl;
                }
            }
        }
        let signal = strategy.on_candle(candle);
        pending = if index >= warmup {
            strategy
                .checks
                .and_then(|checks| entry_rule(index, signal, checks))
        } else {
            None
        };
        pending_atr = strategy.atr().map(|atr| atr / candle.close);
        let equity = trader.equity(candle.close);
        if index > warmup {
            returns.push(equity / previous_equity - 1.0);
        }
        curve.push(equity);
        previous_equity = equity;
        peak = peak.max(equity);
        max_drawdown = max_drawdown.max((peak - equity) / peak);
        if equity <= peak * (1. - config.max_drawdown) {
            drawdown_halt_at.get_or_insert(candle.close_time);
        }
    }
    let sharpe = if returns.len() > 1 {
        let mean = returns.iter().sum::<f64>() / returns.len() as f64;
        let variance =
            returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (returns.len() - 1) as f64;
        let span = candles.last().unwrap().close_time - candles.first().unwrap().close_time;
        let bars_per_year =
            365.25 * 24.0 * 3600.0 * 1000.0 * (candles.len() - 1) as f64 / span as f64;
        if variance > 0.0 && span > 0 {
            Some(mean / variance.sqrt() * bars_per_year.sqrt())
        } else {
            None
        }
    } else {
        None
    };

    let ending_equity = candles
        .last()
        .map_or(config.starting_cash, |c| trader.equity(c.close));
    let first = &candles[warmup + 1];
    let last = candles.last().unwrap();
    let hold = last.close * (1. - config.slippage) * (1. - config.fee_rate)
        / (first.open * (1. + config.slippage) * (1. + config.fee_rate));
    Ok(BacktestReport {
        curve,
        total_fees,
        largest_buy_quote,
        drawdown_halt_at,
        buy_hold_percent: (hold - 1.) * 100.,
        first_execution_bar_close: first.close_time,
        last_close: last.close_time,
        fee_rate: config.fee_rate,
        slippage: config.slippage,
        max_order_quote: config.max_order_quote,
        sim_min_quote: config.sim_min_quote,
        expectancy: (closed_positions > 0).then(|| (wins - losses) / closed_positions as f64),
        strategy: config.strategy,
        profit_factor: if losses > 0.0 {
            Some(wins / losses)
        } else {
            None
        },
        average_win: if winning_positions > 0 {
            wins / winning_positions as f64
        } else {
            0.0
        },
        average_loss: if losing_positions > 0 {
            -losses / losing_positions as f64
        } else {
            0.0
        },
        sharpe,
        symbol: config.symbol.clone(),
        interval: config.interval.clone(),
        candles: candles.len(),
        fast_ema: config.fast_ema,
        slow_ema: config.slow_ema,
        starting_cash: config.starting_cash,
        ending_equity,
        return_percent: (ending_equity / config.starting_cash - 1.0) * 100.0,
        max_drawdown_percent: max_drawdown * 100.0,
        trades,
        closed_positions,
        winning_positions,
        win_rate_percent: if closed_positions == 0 {
            0.0
        } else {
            winning_positions as f64 / closed_positions as f64 * 100.0
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backtest_produces_finite_metrics() {
        let config = Config::default_for_test();
        let candles = (0..100)
            .map(|i| Candle {
                close_time: i,
                close: 100.0 + (i as f64 / 5.0).sin() * 10.0,
                open: 100.0 + (i as f64 / 5.0).sin() * 10.0,
                high: 111.0,
                low: 89.0,
                volume: 10.0,
            })
            .collect::<Vec<_>>();
        let report = run(&config, &candles).unwrap();
        assert!(report.ending_equity.is_finite());
        assert!(report.max_drawdown_percent >= 0.0);
    }
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    #[test]
    fn confirmed_cross_fills_next_open_without_future_information() {
        let mut config = Config::default_for_test();
        config.fast_ema = 2;
        config.slow_ema = 3;
        config.fee_rate = 0.0;
        let candles: Vec<_> = [4.0, 3.0, 2.0, 5.0, 10.0]
            .into_iter()
            .enumerate()
            .map(|(i, close)| Candle {
                close_time: i as i64 * 60_000,
                open: close,
                high: close,
                low: close,
                close,
                volume: 1.0,
            })
            .collect();
        let report = run(&config, &candles).unwrap();
        assert_eq!(report.trades, 1);
        // Filling on the signal's close at 5 would incorrectly profit at the next open at 10.
        assert_eq!(report.ending_equity, config.starting_cash);
        assert_eq!(report.closed_positions, 0);
        let mut reversed = candles;
        reversed.swap(0, 1);
        assert!(run(&config, &reversed).is_err());
    }
}
