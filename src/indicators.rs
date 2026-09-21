use crate::binance::Candle;
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct MarketContext {
    pub candle: Candle,
    pub fast: f64,
    pub slow: f64,
    pub ema200: f64,
    pub rsi14: f64,
    pub atr14: f64,
    /// Mean of the preceding 20 candles, excluding the current candle.
    pub avg_volume20: f64,
}

pub struct Indicators {
    fast_period: usize,
    slow_period: usize,
    samples: usize,
    fast: f64,
    slow: f64,
    trend: f64,
    previous_close: Option<f64>,
    gain: f64,
    loss: f64,
    atr: f64,
    volumes: VecDeque<f64>,
}

impl Indicators {
    pub fn new(fast: usize, slow: usize) -> Self {
        Self {
            fast_period: fast,
            slow_period: slow,
            samples: 0,
            fast: 0.0,
            slow: 0.0,
            trend: 0.0,
            previous_close: None,
            gain: 0.0,
            loss: 0.0,
            atr: 0.0,
            volumes: VecDeque::new(),
        }
    }

    pub fn update(&mut self, candle: &Candle) -> MarketContext {
        let avg_volume20 = if self.volumes.len() == 20 {
            self.volumes.iter().sum::<f64>() / 20.0
        } else {
            f64::NAN
        };
        self.volumes.push_back(candle.volume);
        if self.volumes.len() > 20 {
            self.volumes.pop_front();
        }
        if self.samples == 0 {
            self.fast = candle.close;
            self.slow = candle.close;
            self.trend = candle.close;
        } else {
            self.fast += (candle.close - self.fast) * 2.0 / (self.fast_period as f64 + 1.0);
            self.slow += (candle.close - self.slow) * 2.0 / (self.slow_period as f64 + 1.0);
            self.trend += (candle.close - self.trend) * 2.0 / 201.0;
        }
        if let Some(previous) = self.previous_close {
            let delta = candle.close - previous;
            let tr = (candle.high - candle.low)
                .max((candle.high - previous).abs())
                .max((candle.low - previous).abs());
            // Seed Wilder averages with the first 14 changes/true ranges.
            let divisor = self.samples.min(14) as f64;
            self.gain += (delta.max(0.0) - self.gain) / divisor;
            self.loss += ((-delta).max(0.0) - self.loss) / divisor;
            self.atr += (tr - self.atr) / divisor;
        }
        self.samples += 1;
        self.previous_close = Some(candle.close);
        let rsi = if self.gain == 0.0 && self.loss == 0.0 {
            50.0
        } else if self.loss == 0.0 {
            100.0
        } else {
            100.0 - 100.0 / (1.0 + self.gain / self.loss)
        };
        MarketContext {
            candle: candle.clone(),
            fast: self.fast,
            slow: self.slow,
            ema200: self.trend,
            rsi14: if self.samples > 14 { rsi } else { f64::NAN },
            atr14: if self.samples > 14 {
                self.atr
            } else {
                f64::NAN
            },
            avg_volume20,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wilder_seed_and_previous_volume() {
        let mut indicators = Indicators::new(20, 50);
        for i in 0..21 {
            let close = 100.0 + i as f64;
            let context = indicators.update(&Candle {
                close_time: i,
                open: close,
                high: close + 2.0,
                low: close - 2.0,
                close,
                volume: if i == 20 { 100.0 } else { 10.0 },
            });
            if i >= 14 {
                assert_eq!(context.rsi14, 100.0);
                assert_eq!(context.atr14, 4.0);
            }
            if i == 20 {
                assert_eq!(context.avg_volume20, 10.0);
            }
        }
    }
}
