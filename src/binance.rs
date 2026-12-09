use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::{
    alerts::TelegramAlerter, config::Config, database::Database, strategy::StrategyEngine,
    trader::PaperTrader,
};

#[derive(Debug, Clone)]
pub struct Candle {
    pub close_time: i64,
    pub close: f64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub volume: f64,
}

#[derive(Debug, Deserialize)]
struct KlineEvent {
    #[serde(rename = "e")]
    event_type: Option<String>,
    #[serde(rename = "k")]
    kline: Option<Kline>,
}

#[derive(Debug, Deserialize)]
struct Kline {
    #[serde(rename = "o")]
    open: String,
    #[serde(rename = "h")]
    high: String,
    #[serde(rename = "l")]
    low: String,
    #[serde(rename = "v")]
    volume: String,
    #[serde(rename = "c")]
    close: String,
    #[serde(rename = "x")]
    closed: bool,
    #[serde(rename = "T")]
    close_time: u64,
}

pub fn parse_closed_candle(text: &str) -> Result<Option<Candle>> {
    let event: KlineEvent = serde_json::from_str(text).context("invalid Binance kline event")?;
    if event.event_type.as_deref() == Some("serverShutdown") {
        bail!("Binance market stream announced serverShutdown; reconnect required");
    }
    let kline = event
        .kline
        .context("Binance kline event has no candle payload")?;
    if !kline.closed {
        return Ok(None);
    }
    let candle = Candle {
        open: kline.open.parse()?,
        high: kline.high.parse()?,
        low: kline.low.parse()?,
        volume: kline.volume.parse()?,
        close: kline
            .close
            .parse::<f64>()
            .context("invalid streamed close price")?,
        close_time: kline.close_time as i64,
    };
    candle.validate()?;
    Ok(Some(candle))
}

pub fn market_stream_url(config: &Config) -> String {
    let stream = format!("{}@kline_{}", config.symbol.to_lowercase(), config.interval);
    format!("{}/{}", config.ws_base.trim_end_matches('/'), stream)
}

pub enum StreamEnd {
    Shutdown,
    Disconnected,
}

pub async fn fetch_candles(config: &Config, limit: usize) -> Result<Vec<Candle>> {
    let url = format!("{}/api/v3/klines", config.rest_base.trim_end_matches('/'));
    let limit = limit.to_string();
    let response = reqwest::Client::new()
        .get(url)
        .query(&[
            ("symbol", config.symbol.as_str()),
            ("interval", config.interval.as_str()),
            ("limit", limit.as_str()),
        ])
        .send()
        .await
        .context("failed to request Binance kline history")?
        .error_for_status()
        .context("Binance rejected the kline history request")?;
    let rows: Vec<Vec<Value>> = response
        .json()
        .await
        .context("invalid Binance kline history response")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    let candles = rows
        .into_iter()
        .map(|row| {
            let close = row
                .get(4)
                .and_then(Value::as_str)
                .context("kline has no close price")?
                .parse::<f64>()
                .context("invalid kline close price")?;
            let close_time = row
                .get(6)
                .and_then(Value::as_i64)
                .context("kline has no close time")?;
            let value = |index: usize| -> Result<f64> {
                row.get(index)
                    .and_then(Value::as_str)
                    .context("missing OHLCV value")?
                    .parse()
                    .context("invalid OHLCV value")
            };
            let candle = Candle {
                close_time,
                close,
                open: value(1)?,
                high: value(2)?,
                low: value(3)?,
                volume: value(5)?,
            };
            candle.validate()?;
            Ok(candle)
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|candle| candle.close_time <= now)
        .collect::<Vec<_>>();
    if candles.len() < config.warmup() {
        bail!(
            "Binance returned only {} candles; need {}",
            candles.len(),
            config.warmup()
        );
    }
    info!(candles = candles.len(), "loaded historical candles");
    Ok(candles)
}

pub async fn run_stream(
    config: &Config,
    strategy: &mut StrategyEngine,
    trader: &mut PaperTrader,
    database: &Database,
    alerts: &TelegramAlerter,
) -> Result<StreamEnd> {
    let url = market_stream_url(config);
    let (socket, _) = connect_async(&url)
        .await
        .with_context(|| format!("failed to connect to {url}"))?;
    info!(%url, "market stream connected");
    let (mut writer, mut reader) = socket.split();

    loop {
        tokio::select! {
            _ = crate::shutdown::signal() => {
                let _ = writer.close().await;
                return Ok(StreamEnd::Shutdown);
            }
            message = reader.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    if let Some(candle) = parse_closed_candle(&text)? {
                        let price = candle.close;
                        if !strategy.accepts(&candle) { continue; }
                        let signal = strategy.on_candle(&candle);
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_millis() as i64;
                        let stale_entry = config.candle_is_stale(candle.close_time, now)
                            && signal == Some(crate::strategy::Signal::Buy)
                            && trader.state().position_quantity.is_none();
                        let signal = if stale_entry {
                            warn!(close_time = candle.close_time, stale_after_seconds = config.stale_data_seconds,
                                "stale paper candle cannot open a new position");
                            None
                        } else {
                            signal
                        };
                        let control = if !config.candle_is_stale(candle.close_time,now) {
                            Some(database.observe_equity("paper",&config.symbol,trader.equity(price),config.max_drawdown,candle.close_time).await?)
                        } else {
                            database.trading_control("paper",&config.symbol).await?
                        };
                        let blocked = control.as_ref().and_then(|control|control.entry_block()).is_some() || control.is_none();
                        let signal = if blocked && signal == Some(crate::strategy::Signal::Buy) { None } else { signal };
                        let (fast, slow) = strategy.averages().unwrap_or_default();
                        debug!(price, fast_ema = fast, slow_ema = slow, close_time = candle.close_time, "candle closed");
                        let trade = trader.on_market_candle(&candle, signal, strategy.atr(), config);
                        let equity = trader.equity(price);
                        database.record_candle(&config.symbol, &config.interval, &candle).await?;
                        if let Some(trade) = &trade {
                            database.record_trade(&config.symbol, trade).await?;
                            alerts.notify(format!(
                                "CRUX PAPER {}\n{}\nPrice: {:.8}\nQuantity: {:.8}\nFee: {:.8}\nRealized PnL: {:.8}",
                                trade.side, trade.reason, trade.price, trade.quantity, trade.fee,
                                trade.realized_pnl
                            ));
                        }
                        database.save_state(candle.close_time, trader.state(), price, equity).await?;
                        if !config.candle_is_stale(candle.close_time,now) {
                            let after = database.observe_equity("paper",&config.symbol,equity,config.max_drawdown,candle.close_time).await?;
                            if after.drawdown_halted && !control.as_ref().is_some_and(|before|before.drawdown_halted) {
                                alerts.notify(format!("CRUX PAPER DRAWDOWN HALT\nEquity: {equity}\nPeak: {:?}",after.peak_equity));
                            }
                        }
                        info!(price, fast_ema = fast, slow_ema = slow, equity, ?signal, "strategy evaluated");
                    }
                }
                Some(Ok(Message::Ping(payload))) => writer.send(Message::Pong(payload)).await.context("failed to answer Binance ping")?,
                Some(Ok(Message::Close(_))) | None => return Ok(StreamEnd::Disconnected),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error).context("Binance WebSocket error"),
            }
        }
    }
}

impl Candle {
    pub fn validate(&self) -> Result<()> {
        if [self.open, self.high, self.low, self.close]
            .iter()
            .any(|v| !v.is_finite() || *v <= 0.0)
            || !self.volume.is_finite()
            || self.volume < 0.0
            || self.low > self.open.min(self.close)
            || self.high < self.open.max(self.close)
        {
            bail!("invalid OHLCV candle");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_shutdown_requests_reconnect_and_malformed_candles_still_fail() {
        let error = parse_closed_candle(r#"{"e":"serverShutdown","E":1770123456789}"#).unwrap_err();
        assert!(error.to_string().contains("serverShutdown"));
        assert!(parse_closed_candle(r#"{"e":"kline"}"#).is_err());
    }

    #[test]
    fn only_closed_valid_ohlcv_is_accepted() {
        let event = r#"{"k":{"o":"100","h":"102","l":"99","c":"101","v":"12","T":123,"x":true}}"#;
        let c = parse_closed_candle(event).unwrap().unwrap();
        assert_eq!(
            (c.open, c.high, c.low, c.close, c.volume),
            (100.0, 102.0, 99.0, 101.0, 12.0)
        );
        assert!(
            parse_closed_candle(&event.replace("true", "false"))
                .unwrap()
                .is_none()
        );
        assert!(parse_closed_candle(&event.replace("102", "98")).is_err());
        assert!(parse_closed_candle(&event.replace("101", "NaN")).is_err());
    }
}
