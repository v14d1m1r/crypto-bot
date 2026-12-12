mod alerts;
mod api;
mod backtest;
mod binance;
mod config;
mod controls;
mod database;
#[cfg(test)]
mod deployment_tests;
mod indicators;
mod risk;
mod shutdown;
mod strategy;
mod testnet;
mod trader;

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use config::{Config, ExecutionMode};
use database::Database;
use strategy::StrategyEngine;
use tracing::{error, info, warn};
use trader::{PaperTrader, TraderState};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "crypto_bot=info".into()),
        )
        .with_target(false)
        .compact()
        .init();

    let command = std::env::args().nth(1).unwrap_or_else(|| "bot".into());
    let config = Config::from_env()?;
    match command.as_str() {
        "bot" => run_bot(config).await,
        "backtest" => run_backtest(config).await,
        "backtest-compare" => {
            let mut config = config;
            config.strategy = strategy::Variant::D;
            let candles = binance::fetch_candles(&config, config.backtest_limit).await?;
            let mut reports = Vec::new();
            let common_warmup = config.warmup();
            for variant in [
                strategy::Variant::A,
                strategy::Variant::B,
                strategy::Variant::C,
                strategy::Variant::D,
            ] {
                config.strategy = variant;
                reports.push(backtest::run_after_warmup(
                    &config,
                    &candles,
                    common_warmup,
                )?);
            }
            println!("{}", serde_json::to_string_pretty(&reports)?);
            Ok(())
        }
        "pause" | "resume" | "control-status" | "drawdown-reset" => {
            let database = Database::connect_for(&config).await?;
            let environment = config.mode.to_string();
            match command.as_str() {
                "pause" => {
                    database
                        .set_paused(&environment, &config.symbol, true)
                        .await?
                }
                "resume" => {
                    if config.mode == ExecutionMode::Live {
                        anyhow::ensure!(
                            config.live_trading_enabled,
                            "live resume requires BOT_LIVE_TRADING=I_ACCEPT_REAL_ORDERS"
                        );
                        anyhow::ensure!(
                            database.budget(&config.symbol).await?.is_some(),
                            "start and verify the paused live service before resuming"
                        );
                    }
                    database
                        .set_paused(&environment, &config.symbol, false)
                        .await?
                }
                "drawdown-reset" => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_millis() as i64;
                    database
                        .reset_drawdown(
                            &environment,
                            &config.symbol,
                            now,
                            config.stale_data_seconds.saturating_mul(1000),
                        )
                        .await?;
                }
                _ => {}
            }
            let control = database
                .trading_control(&environment, &config.symbol)
                .await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "environment": environment, "symbol": config.symbol,
                    "max_drawdown": config.max_drawdown,
                    "entry_block": control.as_ref().and_then(|value|value.entry_block()),
                    "control": control,
                }))?
            );
            Ok(())
        }
        "serve" => run_api(config).await,
        "testnet-check" | "live-check" => {
            let expected = if command == "live-check" {
                ExecutionMode::Live
            } else {
                ExecutionMode::Testnet
            };
            anyhow::ensure!(
                config.mode == expected,
                "command requires BOT_MODE={expected}"
            );
            testnet::TestnetTrader::validate(&config).await
        }
        "testnet-buy" => testnet::TestnetTrader::manual(&config, strategy::Signal::Buy).await,
        "testnet-sell" => testnet::TestnetTrader::manual(&config, strategy::Signal::Sell).await,
        "telegram-check" => {
            alerts::TelegramAlerter::from_config(&config)
                .send("CRUX Telegram alert test succeeded.")
                .await
        }
        _ => {
            anyhow::bail!(
                "unknown command '{command}'; use bot, pause, resume, control-status, drawdown-reset, backtest, backtest-compare, serve, live-check, testnet-check, testnet-buy, testnet-sell, or telegram-check"
            )
        }
    }
}

async fn run_bot(config: Config) -> Result<()> {
    match config.mode {
        ExecutionMode::Paper => run_paper_bot(config).await,
        ExecutionMode::Testnet | ExecutionMode::Live => run_spot_bot(config).await,
    }
}

async fn run_paper_bot(config: Config) -> Result<()> {
    info!(symbol = %config.symbol, interval = %config.interval,
        fast_ema = config.fast_ema, slow_ema = config.slow_ema,
        starting_cash = config.starting_cash, "starting Binance paper-trading bot");

    let database = Database::connect_for(&config).await?;
    let history = binance::fetch_candles(&config, config.warmup() + 2).await?;
    let mut strategy = StrategyEngine::new(&config)?;
    strategy.seed(&history);
    let saved_state = database.load_trader_state().await?.unwrap_or(TraderState {
        entry_fee: None,
        stop: None,
        target: None,
        cash: config.starting_cash,
        position_quantity: None,
        entry_price: None,
    });
    let mut trader = PaperTrader::from_state(
        saved_state,
        config.position_fraction,
        config.fee_rate,
        config.stop_loss,
        config.take_profit,
    )?;
    let alerts = alerts::TelegramAlerter::from_config(&config);
    if alerts.enabled()
        && let Err(error) = alerts
            .send(&format!(
                "CRUX PAPER STARTED\nSymbol: {}\nInterval: {}\nEMA: {}/{}",
                config.symbol, config.interval, config.fast_ema, config.slow_ema
            ))
            .await
    {
        warn!(%error, "Telegram paper lifecycle alert delivery failed");
    }
    let mut api_task = tokio::spawn(api::serve(database.clone(), config.clone()));
    let mut last_connection_alert_ms = None;

    loop {
        let stream_result = tokio::select! {
            result = binance::run_stream(&config, &mut strategy, &mut trader, &database, &alerts) => result,
            result = &mut api_task => return api_stopped(result),
        };
        match stream_result {
            Ok(binance::StreamEnd::Shutdown) => break,
            Ok(binance::StreamEnd::Disconnected) => {
                warn!("market stream disconnected; reconnecting in 5 seconds");
                notify_paper_connection(
                    &alerts,
                    &mut last_connection_alert_ms,
                    "CRUX PAPER CONNECTION WARNING\nMarket stream disconnected; reconnecting in 5 seconds.",
                );
            }
            Err(error) => {
                error!(%error, "market stream failed; reconnecting in 5 seconds");
                notify_paper_connection(
                    &alerts,
                    &mut last_connection_alert_ms,
                    format!("CRUX PAPER CONNECTION ERROR\n{error}\nRetrying in 5 seconds."),
                );
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    api_task.abort();
    alerts.flush().await;
    if alerts.enabled()
        && let Err(error) = alerts.send("CRUX PAPER STOPPED").await
    {
        warn!(%error, "Telegram paper shutdown alert delivery failed");
    }
    info!(
        cash = trader.cash(),
        equity = trader.equity(trader.last_price()),
        "bot stopped"
    );
    Ok(())
}

fn notify_paper_connection(
    alerts: &alerts::TelegramAlerter,
    last_alert_ms: &mut Option<i64>,
    message: impl Into<String>,
) {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default();
    if last_alert_ms.is_none_or(|last| timestamp - last >= 300_000) {
        alerts.notify(message);
        *last_alert_ms = Some(timestamp);
    }
}

async fn run_spot_bot(config: Config) -> Result<()> {
    let _live_lock = if config.mode == ExecutionMode::Live {
        anyhow::ensure!(
            config.live_trading_enabled,
            "live bot requires BOT_LIVE_TRADING=I_ACCEPT_REAL_ORDERS"
        );
        let path = config.live_database_path()?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(path)
            .context("could not open live database for exclusive bot lock")?;
        lock.try_lock()
            .context("another live bot owns this database")?;
        Some(lock)
    } else {
        None
    };
    let mode = config.mode;
    let alert_mode = mode.to_string().to_ascii_uppercase();
    info!(%mode, symbol = %config.symbol, interval = %config.interval,
        fast_ema = config.fast_ema, slow_ema = config.slow_ema,
        max_order_quote = config.max_order_quote,
        max_daily_loss_quote = config.max_daily_loss_quote,
        max_entries_per_day = config.max_entries_per_day,
        max_consecutive_losses = config.max_consecutive_losses,
        "starting Binance Spot bot");
    let database = Database::connect_for(&config).await?;
    let history = binance::fetch_candles(&config, config.warmup() + 2).await?;
    let mut strategy = StrategyEngine::new(&config)?;
    strategy.seed(&history);
    let mut trader = testnet::TestnetTrader::initialize(&config, &database).await?;
    trader
        .send_alert(&format!(
            "CRUX {alert_mode} STARTED\nSymbol: {}\nInterval: {}\nEMA: {}/{}",
            config.symbol, config.interval, config.fast_ema, config.slow_ema
        ))
        .await;
    let mut api_task = tokio::spawn(api::serve(database.clone(), config.clone()));
    loop {
        let stream_result = tokio::select! {
            result = testnet::run_stream(&config, &mut strategy, &mut trader, &database) => result,
            result = &mut api_task => return api_stopped(result),
        };
        match stream_result {
            Ok(binance::StreamEnd::Shutdown) => break,
            Ok(binance::StreamEnd::Disconnected) => {
                warn!(%mode, "Spot stream disconnected; reconnecting in 5 seconds");
                trader.notify_reconnect(format!(
                    "CRUX {alert_mode} CONNECTION WARNING\nStream disconnected; reconnecting in 5 seconds."),
                );
            }
            Err(error) => {
                error!(%mode, error = %format!("{error:#}"), "Spot stream failed; reconnecting in 5 seconds");
                trader.notify_reconnect(format!(
                    "CRUX {alert_mode} CONNECTION ERROR\n{error}\nRetrying in 5 seconds."
                ));
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    api_task.abort();
    trader.flush_alerts().await;
    trader
        .send_alert(&format!("CRUX {alert_mode} STOPPED"))
        .await;
    info!(%mode, "Binance Spot bot stopped");
    Ok(())
}

fn api_stopped(result: Result<Result<()>, tokio::task::JoinError>) -> Result<()> {
    match result {
        Ok(Ok(())) => Err(anyhow!("dashboard API stopped unexpectedly")),
        Ok(Err(error)) => Err(error).context("dashboard API failed"),
        Err(error) => Err(error).context("dashboard API task failed"),
    }
}

async fn run_backtest(config: Config) -> Result<()> {
    let candles = binance::fetch_candles(&config, config.backtest_limit).await?;
    let report = backtest::run(&config, &candles)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn run_api(config: Config) -> Result<()> {
    let database = Database::connect_for(&config).await?;
    api::serve(database, config).await
}
