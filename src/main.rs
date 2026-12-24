mod alerts;
mod api;
mod backtest;
mod binance;
mod config;
mod controls;
mod database;
#[cfg(test)]
mod deployment_tests;
mod diagnostics;
mod entry_study;
mod indicators;
mod risk;
mod shutdown;
mod strategy;
mod testnet;
mod trader;

use std::time::Duration;

use anyhow::{Context, Result};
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
        .with_writer(std::io::stderr)
        .with_target(false)
        .compact()
        .init();

    let command = std::env::args().nth(1).unwrap_or_else(|| "bot".into());
    let config = Config::from_env()?;
    let symbols = std::env::var("BOT_SYMBOLS")
        .map(Some)
        .or_else(|err| match err {
            std::env::VarError::NotPresent => Ok(None),
            other => Err(other),
        })?;
    let markets = config.markets(symbols.as_deref())?;
    match command.as_str() {
        "backtest-entries" => return entry_study::command(markets).await,
        "prepare-live-portfolio" => return testnet::prepare_live_portfolio(&markets).await,
        "bot" | "serve" => return run_portfolio(markets, command == "serve").await,
        "backtest" | "backtest-compare" => {
            return backtest::command(markets, command == "backtest-compare").await;
        }
        "testnet-buy" | "testnet-sell" if markets.len() > 1 => {
            anyhow::bail!("manual orders are single-market only")
        }
        "telegram-check" => {
            return alerts::TelegramAlerter::from_config(&markets[0])
                .send("CRUX Telegram alert test succeeded.")
                .await;
        }
        _ => {}
    }
    if matches!(
        command.as_str(),
        "pause" | "resume" | "control-status" | "drawdown-reset"
    ) {
        return controls::command(&command, markets).await;
    }
    for config in markets {
        match command.as_str() {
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
            _ => {
                anyhow::bail!(
                    "unknown command '{command}'; use bot, prepare-live-portfolio, pause, resume, control-status, drawdown-reset, backtest, backtest-compare, backtest-entries, serve, live-check, testnet-check, testnet-buy, testnet-sell, or telegram-check"
                )
            }
        }?;
    }
    Ok(())
}

async fn run_portfolio(markets: Vec<Config>, serve_only: bool) -> Result<()> {
    let mut locks = Vec::new();
    let mut states = Vec::new();
    let mut workers = Vec::new();
    let mut traders = Vec::new();
    let entry_lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    if markets[0].paired {
        let exists = |c: &Config| -> Result<bool> {
            let options: sqlx::sqlite::SqliteConnectOptions = c.database_url.parse()?;
            Ok(options.get_filename().try_exists()?)
        };
        anyhow::ensure!(
            exists(&markets[0])? == exists(&markets[1])?,
            "one portfolio database is missing; restore the matching pair before startup"
        );
    }
    for config in markets {
        if !serve_only && config.mode == ExecutionMode::Live {
            anyhow::ensure!(
                config.live_trading_enabled,
                "live bot requires BOT_LIVE_TRADING=I_ACCEPT_REAL_ORDERS"
            );
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let lock = options
                .open(config.live_database_path()?)
                .context("could not open live database for exclusive bot lock")?;
            lock.try_lock()
                .context("another live bot owns this database")?;
            locks.push(lock);
        }
        let db = Database::connect_for(&config).await?;
        states.push((db, config));
    }
    let server = api::server(states.clone(), serve_only).await?;
    if serve_only {
        return server.await;
    }
    for (db, config) in &states {
        if config.mode != ExecutionMode::Paper {
            traders.push(testnet::TestnetTrader::initialize(config, db).await?);
        }
    }
    if traders.len() == 2 {
        traders[0].verify_funding(&states).await?;
        for (i, trader) in traders.iter_mut().enumerate() {
            let (db, config) = &states[1 - i];
            trader.share_wallet(db.clone(), config.symbol.clone(), entry_lock.clone());
        }
    }
    let mut histories = Vec::new();
    for (database, config) in &states {
        let history = binance::fetch_candles(config, config.warmup() + 2).await?;
        for bar in &history {
            database
                .record_candle(&config.symbol, &config.interval, bar)
                .await?;
        }
        histories.push(history);
    }
    let mut traders = traders.into_iter();
    for ((database, config), history) in states.into_iter().zip(histories) {
        let trader = traders.next();
        workers.push(async move {
            match trader {
                Some(trader) => run_spot_bot(config, database, trader, history).await,
                None => run_paper_bot(config, database, history).await,
            }
        });
    }
    tokio::select! {
        result = server => result,
        result = futures_util::future::try_join_all(workers) => result.map(|_| ()),
    }
}

async fn run_paper_bot(
    config: Config,
    database: Database,
    history: Vec<binance::Candle>,
) -> Result<()> {
    info!(symbol = %config.symbol, interval = %config.interval,
        fast_ema = config.fast_ema, slow_ema = config.slow_ema,
        starting_cash = config.starting_cash, "starting Binance paper-trading bot");

    let mut strategy = StrategyEngine::new(&config)?;
    strategy.seed(&history);
    diagnostics::publish(&database, &config, &strategy, None);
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
    let previous = database.status().await?.map(|s| s.updated_at);
    let last = history.last().context("missing market history")?;
    if previous.is_none() {
        database
            .save_state(
                last.close_time,
                trader.state(),
                last.close,
                trader.equity(last.close),
            )
            .await?;
    }
    for bar in history
        .iter()
        .filter(|bar| previous.is_some_and(|at| bar.close_time > at))
    {
        binance::replay_paper_bar(&config, &database, &mut trader, bar).await?;
    }
    database
        .observe_equity(
            "paper",
            &config.symbol,
            trader.equity(last.close),
            config.max_drawdown,
            last.close_time,
        )
        .await?;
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
    let mut last_connection_alert_ms = None;

    loop {
        let stream_result =
            binance::run_stream(&config, &mut strategy, &mut trader, &database, &alerts).await;
        database
            .stream_connected
            .store(false, std::sync::atomic::Ordering::Release);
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
        tokio::select! {
            _ = shutdown::signal() => break,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }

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

async fn run_spot_bot(
    config: Config,
    database: Database,
    mut trader: testnet::TestnetTrader,
    history: Vec<binance::Candle>,
) -> Result<()> {
    let mode = config.mode;
    let alert_mode = mode.to_string().to_ascii_uppercase();
    info!(%mode, symbol = %config.symbol, interval = %config.interval,
        fast_ema = config.fast_ema, slow_ema = config.slow_ema,
        max_order_quote = config.max_order_quote,
        max_daily_loss_quote = config.max_daily_loss_quote,
        max_entries_per_day = config.max_entries_per_day,
        max_consecutive_losses = config.max_consecutive_losses,
        "starting Binance Spot bot");
    let mut strategy = StrategyEngine::new(&config)?;
    strategy.seed(&history);
    diagnostics::publish(&database, &config, &strategy, None);
    trader
        .send_alert(&format!(
            "CRUX {alert_mode} STARTED\nSymbol: {}\nInterval: {}\nEMA: {}/{}",
            config.symbol, config.interval, config.fast_ema, config.slow_ema
        ))
        .await;
    loop {
        let stream_result =
            testnet::run_stream(&config, &mut strategy, &mut trader, &database).await;
        database
            .stream_connected
            .store(false, std::sync::atomic::Ordering::Release);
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
        tokio::select! {
            _ = shutdown::signal() => break,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
    trader.flush_alerts().await;
    trader
        .send_alert(&format!("CRUX {alert_mode} STOPPED"))
        .await;
    info!(%mode, "Binance Spot bot stopped");
    Ok(())
}
