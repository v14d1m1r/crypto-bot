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

/// The same comparisons drive decisions, the dashboard and crossover alerts.
/// None means that the active strategy does not require this filter.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct EntryChecks {
    pub close_time: i64,
    pub close: f64,
    pub fast: f64,
    pub slow: f64,
    pub ema200: f64,
    pub rsi14: Option<f64>,
    pub volume: f64,
    pub avg_volume20: Option<f64>,
    pub bullish_cross: bool,
    pub trend_ok: Option<bool>,
    pub rsi_ok: Option<bool>,
    pub volume_ok: Option<bool>,
}
impl EntryChecks {
    fn new(variant: Variant, c: &MarketContext, p: &MarketContext) -> Self {
        Self {
            close_time: c.candle.close_time,
            close: c.candle.close,
            fast: c.fast,
            slow: c.slow,
            ema200: c.ema200,
            rsi14: c.rsi14.is_finite().then_some(c.rsi14),
            volume: c.candle.volume,
            avg_volume20: c.avg_volume20.is_finite().then_some(c.avg_volume20),
            bullish_cross: p.fast <= p.slow && c.fast > c.slow,
            trend_ok: (variant != Variant::A).then_some(c.candle.close > c.ema200),
            rsi_ok: matches!(variant, Variant::C | Variant::D).then_some(c.rsi14 > 50.0),
            volume_ok: (variant == Variant::D)
                .then_some(c.avg_volume20.is_finite() && c.candle.volume > c.avg_volume20),
        }
    }

    pub fn confirmed(&self) -> bool {
        self.trend_ok != Some(false) && self.rsi_ok != Some(false) && self.volume_ok != Some(false)
    }

    pub fn failures(&self) -> Vec<&'static str> {
        [
            (self.trend_ok, "Close did not exceed EMA200"),
            (self.rsi_ok, "RSI14 did not exceed 50"),
            (
                self.volume_ok,
                "Volume did not exceed the prior 20-bar average",
            ),
        ]
        .into_iter()
        .filter_map(|(passed, reason)| (passed == Some(false)).then_some(reason))
        .collect()
    }
}

pub struct EmaTrendStrategy {
    pub variant: Variant,
}
impl EmaTrendStrategy {
    fn evaluate(&self, c: &MarketContext, p: &MarketContext) -> (Option<Signal>, EntryChecks) {
        let checks = EntryChecks::new(self.variant, c, p);
        let signal = if checks.bullish_cross && checks.confirmed() {
            Some(Signal::Buy)
        } else if p.fast >= p.slow
            && c.fast < c.slow
            && (self.variant == Variant::A || c.candle.close < c.ema200)
            && (!matches!(self.variant, Variant::C | Variant::D) || c.rsi14 < 50.)
            && checks.volume_ok != Some(false)
        {
            Some(Signal::Sell)
        } else {
            None
        };
        (signal, checks)
    }
}

pub struct StrategyEngine {
    indicators: Indicators,
    strategy: EmaTrendStrategy,
    previous: Option<MarketContext>,
    pub checks: Option<EntryChecks>,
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
            checks: None,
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
            let (signal, checks) = self.strategy.evaluate(&current, self.previous.as_ref()?);
            self.checks = Some(checks);
            signal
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
        let evaluate = |variant, c: &MarketContext| EmaTrendStrategy { variant }.evaluate(c, &p).0;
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
            .evaluate(&c, &c)
            .0,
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
            .evaluate(&c, &p)
            .0,
            Some(Signal::Sell)
        );
        c.rsi14 = 50.0;
        assert_eq!(
            EmaTrendStrategy {
                variant: Variant::D
            }
            .evaluate(&c, &p)
            .0,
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
