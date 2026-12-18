use anyhow::{Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Buy,
    Sell,
}

use crate::{
    binance::Candle,
    config::Config,
    indicators::{Indicators, MarketContext},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Variant {
    A,
    B,
    C,
    D,
}
impl std::str::FromStr for Variant {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "A" => Ok(Self::A),
            "B" => Ok(Self::B),
            "C" => Ok(Self::C),
            "D" => Ok(Self::D),
            _ => bail!("BOT_STRATEGY must be A, B, C, or D"),
        }
    }
}

pub trait Strategy {
    fn evaluate(&self, current: &MarketContext, previous: &MarketContext) -> Option<Signal>;
}

pub struct EmaTrendStrategy {
    pub variant: Variant,
}
impl Strategy for EmaTrendStrategy {
    fn evaluate(&self, c: &MarketContext, p: &MarketContext) -> Option<Signal> {
        let side = if p.fast <= p.slow && c.fast > c.slow {
            Signal::Buy
        } else if p.fast >= p.slow && c.fast < c.slow {
            Signal::Sell
        } else {
            return None;
        };
        let long = side == Signal::Buy;
        if self.variant != Variant::A
            && !(if long {
                c.candle.close > c.ema200
            } else {
                c.candle.close < c.ema200
            })
        {
            return None;
        }
        if matches!(self.variant, Variant::C | Variant::D)
            && !(if long { c.rsi14 > 50.0 } else { c.rsi14 < 50.0 })
        {
            return None;
        }
        if self.variant == Variant::D
            && (!c.avg_volume20.is_finite() || c.candle.volume <= c.avg_volume20)
        {
            return None;
        }
        Some(side)
    }
}

pub struct StrategyEngine {
    indicators: Indicators,
    strategy: EmaTrendStrategy,
    previous: Option<MarketContext>,
    samples: usize,
    warmup: usize,
}
impl StrategyEngine {
    pub fn new(config: &Config) -> Result<Self> {
        if config.fast_ema == 0 || config.fast_ema >= config.slow_ema {
            bail!("invalid EMA periods");
        }
        Ok(Self {
            indicators: Indicators::new(config.fast_ema, config.slow_ema),
            strategy: EmaTrendStrategy {
                variant: config.strategy,
            },
            previous: None,
            samples: 0,
            warmup: config.warmup(),
        })
    }
    pub fn seed(&mut self, candles: &[Candle]) {
        for candle in candles {
            self.on_candle(candle);
        }
    }
    pub fn last_time(&self) -> Option<i64> {
        self.previous.as_ref().map(|p| p.candle.close_time)
    }
    pub fn accepts(&self, candle: &Candle) -> bool {
        candle.validate().is_ok()
            && self
                .previous
                .as_ref()
                .is_none_or(|p| candle.close_time > p.candle.close_time)
    }
    pub fn on_candle(&mut self, candle: &Candle) -> Option<Signal> {
        if !self.accepts(candle) {
            return None;
        }
        let current = self.indicators.update(candle);
        let signal = if self.samples >= self.warmup {
            self.previous
                .as_ref()
                .and_then(|p| self.strategy.evaluate(&current, p))
        } else {
            None
        };
        self.samples += 1;
        self.previous = Some(current);
        signal
    }
    pub fn atr(&self) -> Option<f64> {
        self.previous
            .as_ref()
            .map(|c| c.atr14)
            .filter(|v| v.is_finite() && *v > 0.0)
    }
    pub fn averages(&self) -> Option<(f64, f64)> {
        self.previous.as_ref().map(|c| (c.fast, c.slow))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context(fast: f64, close: f64) -> MarketContext {
        MarketContext {
            candle: Candle {
                close_time: 1,
                open: close,
                high: close,
                low: close,
                close,
                volume: 11.0,
            },
            fast,
            slow: 100.0,
            ema200: 99.0,
            rsi14: 58.0,
            atr14: 2.0,
            avg_volume20: 10.0,
        }
    }
    #[test]
    fn each_filter_blocks_its_layer() {
        let p = context(99.0, 101.0);
        let mut c = context(101.0, 101.0);
        let evaluate = |variant, c: &MarketContext| EmaTrendStrategy { variant }.evaluate(c, &p);
        assert_eq!(evaluate(Variant::D, &c), Some(Signal::Buy));
        c.ema200 = 102.0;
        assert_eq!(evaluate(Variant::A, &c), Some(Signal::Buy));
        assert_eq!(evaluate(Variant::B, &c), None);
        c.ema200 = 99.0;
        c.rsi14 = 50.0;
        assert_eq!(evaluate(Variant::B, &c), Some(Signal::Buy));
        assert_eq!(evaluate(Variant::C, &c), None);
        c.rsi14 = 58.0;
        c.candle.volume = 10.0;
        assert_eq!(evaluate(Variant::C, &c), Some(Signal::Buy));
        assert_eq!(evaluate(Variant::D, &c), None);
        c.candle.volume = 11.0;
        assert_eq!(
            EmaTrendStrategy {
                variant: Variant::D
            }
            .evaluate(&c, &c),
            None
        );
    }
    #[test]
    fn bearish_confirmation_is_symmetric() {
        let p = context(101.0, 99.0);
        let mut c = context(99.0, 98.0);
        c.rsi14 = 42.0;
        assert_eq!(
            EmaTrendStrategy {
                variant: Variant::D
            }
            .evaluate(&c, &p),
            Some(Signal::Sell)
        );
        c.rsi14 = 50.0;
        assert_eq!(
            EmaTrendStrategy {
                variant: Variant::D
            }
            .evaluate(&c, &p),
            None
        );
    }
    #[test]
    fn engine_warms_up_and_ignores_duplicate_and_out_of_order_candles() {
        let mut config = Config::default_for_test();
        config.fast_ema = 2;
        config.slow_ema = 3;
        let mut engine = StrategyEngine::new(&config).unwrap();
        for (i, price) in [4.0, 3.0, 2.0].into_iter().enumerate() {
            let mut c = context(0.0, price).candle;
            c.close_time = i as i64;
            assert_eq!(engine.on_candle(&c), None);
        }
        let mut c = context(0.0, 5.0).candle;
        c.close_time = 3;
        assert_eq!(engine.on_candle(&c), Some(Signal::Buy));
        let averages = engine.averages();
        assert_eq!(engine.on_candle(&c), None);
        c.close_time = 0;
        assert_eq!(engine.on_candle(&c), None);
        assert_eq!(engine.averages(), averages);
        config.strategy = Variant::D;
        let mut engine = StrategyEngine::new(&config).unwrap();
        for i in 0..200 {
            c.close_time = i;
            assert_eq!(engine.on_candle(&c), None);
        }
    }
}
