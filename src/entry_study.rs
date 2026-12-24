//! Research-only entry rules. All fills, risk limits and exits use the normal simulator.
use crate::{
    backtest,
    binance::{Candle, history_until},
    config::{Config, ExecutionMode},
    indicators::Indicators,
    strategy::{EntryChecks, Signal, Variant},
};
use anyhow::{Context, Result, ensure};
use serde_json::json;

const HOUR: i64 = 3_600_000;
const FOUR: i64 = HOUR * 4;

pub async fn command(mut markets: Vec<Config>) -> Result<()> {
    ensure!(
        markets.len() == 2
            && markets.iter().all(|c| c.mode == ExecutionMode::Paper
                && c.strategy == Variant::D
                && c.fast_ema == 20
                && c.slow_ema == 50),
        "backtest-entries requires paper mode, BTCUSDT,SOLUSDT and strategy D with EMA20/50"
    );
    let args: Vec<_> = std::env::args().skip(2).collect();
    ensure!(
        args.len() == 2,
        "usage: backtest-entries START_UTC_MS END_EXCLUSIVE_UTC_MS"
    );
    let start = args[0].parse::<i64>()?;
    let end = args[1].parse::<i64>()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    ensure!(
        start > 0 && start < end && end <= now && start % FOUR == 0 && end % FOUR == 0,
        "expected past timestamps aligned to UTC 4h boundaries"
    );
    // The signal at start-1ms can fill at the very first open, on either timeframe.
    let warmup = markets[0].warmup();
    let hours = (end - start) / HOUR + 4 * (warmup as i64 + 1);
    ensure!(hours <= 100_000, "study exceeds 100,000 bars");
    let mut histories = vec![];
    for market in &mut markets {
        market.interval = "1h".into();
        let hourly = history_until(market, hours as usize, end - 1).await?;
        ensure!(
            hourly.last().context("empty hourly data")?.close_time == end - 1,
            "history does not reach requested cutoff"
        );
        let higher = aggregate(&hourly)?;
        histories.push((hourly, higher));
    }
    let mut results = vec![];
    for (name, window, hourly, hybrid) in [
        ("4h", 0, false, false),
        ("4h_confirm_2", 2, false, false),
        ("4h_confirm_3", 3, false, false),
        ("1h", 0, true, false),
        ("1h_with_4h_trend", 0, true, true),
    ] {
        let mut reports = vec![];
        for (market, (hours, fours)) in markets.iter().zip(&histories) {
            let mut config = market.clone();
            let (bars, skip) = if hourly {
                (hours, 4 * (warmup + 1) - 1)
            } else {
                config.interval = "4h".into();
                (fours, warmup)
            };
            let mut indicators = Indicators::new(config.fast_ema, config.slow_ema);
            let trend: Vec<bool> = fours
                .iter()
                .map(|bar| bar.close > indicators.update(bar).ema200)
                .collect();
            let mut confirmation = Confirmation::default();
            reports.push(backtest::simulate(
                &config,
                bars,
                skip,
                |index, signal, mut checks| {
                    if hybrid {
                        checks.trend_ok = Some(completed_trend(&trend, index));
                    }
                    if confirmation.buy(checks, window) {
                        Some(Signal::Buy)
                    } else {
                        signal.filter(|s| *s == Signal::Sell)
                    }
                },
            )?);
        }
        let mut report = backtest::summarize(&reports)?;
        report["rule"] = json!(name);
        report["buys"] = json!(
            reports
                .iter()
                .map(|r| r.trades - r.closed_positions)
                .sum::<usize>()
        );
        report["fees"] = json!(reports.iter().map(|r| r.total_fees).sum::<f64>());
        results.push(report);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"start_ms":start,"end_exclusive_ms":end,"results":results})
        )?
    );
    Ok(())
}

// Hour 3 closes the first UTC block. Hours 4, 5 and 6 still use that block.
fn completed_trend(trend: &[bool], hour_index: usize) -> bool {
    ((hour_index + 1) / 4)
        .checked_sub(1)
        .and_then(|i| trend.get(i))
        .copied()
        .unwrap_or(false)
}

#[derive(Default)]
struct Confirmation {
    remaining: usize,
}
impl Confirmation {
    fn buy(&mut self, checks: EntryChecks, window: usize) -> bool {
        if checks.fast <= checks.slow {
            self.remaining = 0;
            return false;
        }
        if checks.bullish_cross {
            self.remaining = window;
        } else if self.remaining > 0 {
            self.remaining -= 1;
        } else {
            return false;
        }
        if checks.confirmed() {
            self.remaining = 0;
            return true;
        }
        false
    }
}

fn aggregate(hours: &[Candle]) -> Result<Vec<Candle>> {
    ensure!(
        !hours.is_empty()
            && hours.len().is_multiple_of(4)
            && hours[0].close_time.rem_euclid(FOUR) == HOUR - 1,
        "expected full UTC 4h blocks"
    );
    let mut result = Vec::with_capacity(hours.len() / 4);
    for (index, hour) in hours.iter().enumerate() {
        hour.validate()?;
        ensure!(
            hour.close_time == hours[0].close_time + index as i64 * HOUR,
            "missing or duplicate hourly bar"
        );
    }
    for group in hours.as_chunks::<4>().0 {
        result.push(Candle {
            open: group[0].open,
            high: group
                .iter()
                .map(|c| c.high)
                .fold(f64::NEG_INFINITY, f64::max),
            low: group.iter().map(|c| c.low).fold(f64::INFINITY, f64::min),
            close: group[3].close,
            close_time: group[3].close_time,
            volume: group.iter().map(|c| c.volume).sum(),
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checks(cross: bool, volume: bool) -> EntryChecks {
        EntryChecks {
            close_time: 0,
            close: 110.,
            fast: 102.,
            slow: 100.,
            ema200: 90.,
            rsi14: Some(60.),
            volume: if volume { 11. } else { 9. },
            avg_volume20: Some(10.),
            bullish_cross: cross,
            trend_ok: Some(true),
            rsi_ok: Some(true),
            volume_ok: Some(volume),
        }
    }

    #[test]
    fn delayed_entry_is_single_use_and_includes_the_last_allowed_bar() {
        for n in [0, 2, 3] {
            let mut state = Confirmation::default();
            assert!(state.buy(checks(true, true), n));
            assert!(!state.buy(checks(false, true), n));
            assert!(!state.buy(checks(true, false), n));
            for _ in 1..n {
                assert!(!state.buy(checks(false, false), n));
            }
            assert_eq!(state.buy(checks(false, true), n), n > 0);
            assert!(!state.buy(checks(false, true), n));
            assert!(!state.buy(checks(true, false), n));
            for _ in 0..n {
                assert!(!state.buy(checks(false, false), n));
            }
            assert!(!state.buy(checks(false, true), n));
        }
    }

    #[test]
    fn reversal_cancels_pending_confirmation() {
        let mut state = Confirmation::default();
        assert!(!state.buy(checks(true, false), 3));
        assert!(!state.buy(
            EntryChecks {
                fast: 100.,
                ..checks(false, true)
            },
            3
        ));
        assert!(!state.buy(checks(false, true), 3));
    }

    #[test]
    fn hybrid_cannot_see_the_incomplete_block() {
        let trend = [true, false, true];
        for (index, want) in [
            false, false, false, true, true, true, true, false, false, false, false, true,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(completed_trend(&trend, index), want);
        }
    }

    #[test]
    fn aggregate_checks_continuity_and_utc_alignment() {
        let mut h: Vec<_> = (1..=4)
            .map(|i| Candle {
                open: 10.,
                high: 15. + i as f64,
                low: 9. - i as f64,
                close: 10. + i as f64,
                volume: 2.,
                close_time: i * HOUR - 1,
            })
            .collect();
        let f = &aggregate(&h).unwrap()[0];
        assert_eq!(
            (f.open, f.high, f.low, f.close, f.volume, f.close_time),
            (10., 19., 5., 14., 8., FOUR - 1)
        );
        assert!(aggregate(&h[..3]).is_err());
        h[2].close_time += HOUR;
        assert!(aggregate(&h).is_err());
        h[0].close_time += HOUR;
        assert!(aggregate(&h).is_err());
    }
}
