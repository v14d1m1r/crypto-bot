use std::sync::Arc;

use anyhow::Result;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderValue, Method, StatusCode, header},
    routing::get,
};
use serde_json::{Value, json};
use tower_http::cors::CorsLayer;
use tracing::info;

use crate::{config::Config, database::Database};

#[derive(Clone)]
struct ApiState {
    database: Database,
    config: Config,
}
type SharedState = Arc<ApiState>;
type ApiResult = Result<Json<Value>, (StatusCode, String)>;

pub async fn server(
    markets: Vec<(Database, Config)>,
    read_only: bool,
) -> Result<impl Future<Output = Result<()>>> {
    let address = markets[0].1.api_address.clone();
    let allowed_origin = markets[0].1.cors_origin.parse::<HeaderValue>()?;
    let states: Vec<_> = markets
        .into_iter()
        .map(|(database, config)| Arc::new(ApiState { database, config }))
        .collect();
    let cors = CorsLayer::new()
        .allow_origin(allowed_origin)
        .allow_methods([Method::GET])
        .allow_headers([header::CONTENT_TYPE]);
    let routes = |state: SharedState| {
        Router::new()
            .route("/status", get(status))
            .route("/trades", get(trades))
            .route("/fills", get(fills))
            .route("/equity", get(equity))
            .route("/candles", get(candles))
            .with_state(state)
    };
    let mut app = Router::new().nest("/api", routes(states[0].clone()));
    for state in &states {
        let market = state.clone();
        app = app.nest(
            &format!("/api/pairs/{}", state.config.symbol),
            routes(state.clone()).route("/health", get(move || checked_health(market, read_only))),
        );
    }
    let checks = states.clone();
    let app = app
        .route(
            "/api/health",
            get(move || portfolio_health(checks, read_only)),
        )
        .route("/api/portfolio", get(move || portfolio(states, read_only)))
        .layer(cors);
    let listener = tokio::net::TcpListener::bind(&address).await?;
    info!(%address,"dashboard API bound");
    Ok(async move {
        axum::serve(listener, app).await?;
        anyhow::bail!("dashboard API stopped unexpectedly")
    })
}

async fn checked_health(state: SharedState, read_only: bool) -> (StatusCode, Json<Value>) {
    let connected = state
        .database
        .stream_connected
        .load(std::sync::atomic::Ordering::Acquire);
    let (mut code, Json(mut value)) = health(State(state)).await;
    if read_only || !connected {
        value["ready_for_entries"] = json!(false);
        if read_only {
            value["reason"] = json!("read-only API");
        } else {
            code = StatusCode::SERVICE_UNAVAILABLE;
            value["ok"] = json!(false);
            value["reason"] = json!("stream disconnected or synchronizing");
        }
    }
    (code, Json(value))
}

async fn portfolio_health(states: Vec<SharedState>, read_only: bool) -> (StatusCode, Json<Value>) {
    let mut results = Vec::new();
    let mut code = StatusCode::OK;
    for state in states {
        let symbol = state.config.symbol.clone();
        let (status, Json(mut value)) = checked_health(state, read_only).await;
        if !status.is_success() {
            code = status;
        }
        value["symbol"] = json!(symbol);
        results.push(value);
    }
    if results.len() == 1 {
        return (code, Json(results.remove(0)));
    }
    let ready = results.iter().all(|v| v["ready_for_entries"] == true);
    (
        code,
        Json(json!({"ok":code.is_success(),"ready_for_entries":ready,"markets":results})),
    )
}

async fn portfolio(states: Vec<SharedState>, read_only: bool) -> ApiResult {
    let mut markets = Vec::new();
    for state in states {
        let Json(mut value) = status(State(state.clone())).await?;
        let (_, Json(check)) = checked_health(state, read_only).await;
        value["health"] = check;
        markets.push(value);
    }
    Ok(Json(json!({"markets":markets,"read_only":read_only})))
}

fn unavailable(reason: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"ok":false, "ready_for_entries":false, "reason":reason})),
    )
}

async fn health(State(state): State<SharedState>) -> (StatusCode, Json<Value>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default();
    let latest_candle = match state
        .database
        .latest_candle_time(&state.config.symbol, &state.config.interval)
        .await
    {
        Ok(value) => value,
        Err(_) => return unavailable("database query failed"),
    };
    let Some(latest_candle) = latest_candle else {
        return unavailable("no closed candle recorded");
    };
    let age_ms = now.saturating_sub(latest_candle);
    let stale = state.config.candle_is_stale(latest_candle, now);
    let testnet = state.config.mode != crate::config::ExecutionMode::Paper;
    let risk = match state
        .database
        .risk_status(&state.config.mode.to_string(), &state.config.symbol)
        .await
    {
        Ok(None) if testnet => return unavailable("risk state unavailable"),
        Ok(risk) => risk,
        Err(_) => return unavailable("risk state unavailable"),
    };
    if testnet {
        match sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM testnet_reconciling WHERE symbol=?)",
        )
        .bind(&state.config.symbol)
        .fetch_one(&state.database.pool)
        .await
        {
            Ok(true) => return unavailable("exchange reconciliation pending"),
            Err(_) => return unavailable("exchange reconciliation state unavailable"),
            Ok(false) => {}
        }
        match state.database.pending_oco(&state.config.symbol).await {
            Ok(Some(_)) => return unavailable("protective order awaiting confirmation"),
            Err(_) => return unavailable("protective order state unavailable"),
            Ok(None) => {}
        }
    }
    if state.config.mode == crate::config::ExecutionMode::Live {
        match sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM live_market_intent WHERE symbol=?)",
        )
        .bind(&state.config.symbol)
        .fetch_one(&state.database.pool)
        .await
        {
            Ok(false) => {}
            Ok(true) => return unavailable("live market order awaiting confirmation"),
            Err(_) => return unavailable("live market order state unavailable"),
        }
    }
    let control = match state
        .database
        .trading_control(&state.config.mode.to_string(), &state.config.symbol)
        .await
    {
        Ok(None) if testnet => return unavailable("equity control unavailable"),
        Ok(value) => value,
        Err(_) => return unavailable("equity control unavailable"),
    };
    let control_block = control.as_ref().and_then(|value| value.entry_block());
    let control_stale = control.as_ref().is_some_and(|value| {
        now.saturating_sub(value.updated_at) > state.config.stale_data_seconds.saturating_mul(1000)
    });
    let response = Json(json!({
        "ok": !stale,
        "ready_for_entries": !stale && !control_stale && control_block.is_none() && !risk.as_ref().is_some_and(|risk| risk.halted),
        "reason": if stale { Some("market data is stale") } else if control_stale { Some("equity control is stale") } else { control_block.or_else(||risk.as_ref().and_then(|value|value.reason.as_deref())) },
        "paused": control.as_ref().is_some_and(|value|value.paused),
        "drawdown_halted": control.as_ref().is_some_and(|value|value.drawdown_halted),
        "last_candle_time": latest_candle,
        "candle_age_seconds": age_ms / 1_000,
        "stale_after_seconds": state.config.stale_data_seconds,
        "risk_halted": risk.as_ref().is_some_and(|risk| risk.halted),
    }));
    if stale {
        (StatusCode::SERVICE_UNAVAILABLE, response)
    } else {
        (StatusCode::OK, response)
    }
}

async fn status(State(state): State<SharedState>) -> ApiResult {
    let status = state.database.status().await.map_err(internal)?;
    let environment = state.config.mode.to_string();
    let budget = if environment != "paper" {
        state
            .database
            .budget(&state.config.symbol)
            .await
            .map_err(internal)?
    } else {
        None
    };
    let starting_cash = match &budget {
        Some(budget) => budget
            .capital
            .parse::<f64>()
            .map_err(|error| internal(error.into()))?,
        None => state.config.starting_cash,
    };
    let risk = state
        .database
        .risk_status(&environment, &state.config.symbol)
        .await
        .map_err(internal)?;
    let control = state
        .database
        .trading_control(&environment, &state.config.symbol)
        .await
        .map_err(internal)?;
    let levels = state
        .database
        .load_trader_state()
        .await
        .map_err(internal)?
        .filter(|p| p.position_quantity.is_some())
        .and_then(|p| p.stop.zip(p.target))
        .map(|(stop, target)| json!({"stop":stop,"target":target}));
    let stats:(i64,f64,Option<f64>,f64,f64) = sqlx::query_as("SELECT COUNT(CASE WHEN side='SELL' THEN 1 END), TOTAL(fee), AVG(CASE WHEN side='SELL' THEN realized_pnl END), TOTAL(max(0.0,realized_pnl)), TOTAL(max(0.0,-realized_pnl)) FROM trades WHERE symbol=? AND timestamp>=?")
        .bind(&state.config.symbol).bind(budget.as_ref().map_or(0,|b|b.started_at)).fetch_one(&state.database.pool).await.map_err(|e|internal(e.into()))?;
    Ok(Json(json!({
        "diagnostics": state.database.diagnostics.borrow().clone(),
        "levels":levels,
        "stats":{"closed":stats.0,"fees":stats.1,"expectancy":stats.2,"profit_factor":(stats.4>0.).then(||stats.3/stats.4)},
        "bot": status,
        "risk": risk,
        "control": control,
        "budget": budget.as_ref().map(|budget| json!({"initial_equity": starting_cash, "started_at": budget.started_at})),
        "config": { "symbol": state.config.symbol, "interval": state.config.interval,
            "strategy": state.config.strategy, "risk_per_trade": state.config.risk_per_trade,
            "fast_ema": state.config.fast_ema, "slow_ema": state.config.slow_ema,
            "starting_cash": starting_cash, "mode": environment,
            "position_fraction": state.config.position_fraction,
            "fee_rate": state.config.fee_rate, "slippage": state.config.slippage,
            "stop_loss":state.config.stop_loss, "take_profit":state.config.take_profit,
            "max_order_quote": state.config.max_order_quote,
            "max_daily_loss_quote": state.config.max_daily_loss_quote,
            "max_drawdown": state.config.max_drawdown,
            "max_entries_per_day": state.config.max_entries_per_day,
            "max_consecutive_losses": state.config.max_consecutive_losses }
    })))
}

async fn trades(State(state): State<SharedState>) -> ApiResult {
    Ok(Json(json!(
        state.database.recent_trades(50).await.map_err(internal)?
    )))
}

async fn fills(State(state): State<SharedState>) -> ApiResult {
    Ok(Json(json!(
        state
            .database
            .recent_exchange_fills(100)
            .await
            .map_err(internal)?
    )))
}

async fn equity(State(state): State<SharedState>) -> ApiResult {
    if state.config.mode != crate::config::ExecutionMode::Paper
        && state
            .database
            .budget(&state.config.symbol)
            .await
            .map_err(internal)?
            .is_some()
    {
        return Ok(Json(json!(
            state
                .database
                .budget_equity(&state.config.symbol, 200)
                .await
                .map_err(internal)?
        )));
    }
    Ok(Json(json!(
        state.database.recent_equity(200).await.map_err(internal)?
    )))
}

async fn candles(State(state): State<SharedState>) -> ApiResult {
    Ok(Json(json!(
        state
            .database
            .recent_candles(&state.config.symbol, &state.config.interval, 200)
            .await
            .map_err(internal)?
    )))
}

fn internal(error: anyhow::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binance::Candle;

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    #[tokio::test]
    async fn budget_status_and_chart_use_persisted_allocation() {
        use crate::{config::ExecutionMode, trader::TraderState};
        use rust_decimal::Decimal;
        let database = Database::connect("sqlite::memory:").await.unwrap();
        database
            .save_state(
                1,
                TraderState {
                    entry_fee: None,
                    stop: None,
                    target: None,
                    cash: 10000.0,
                    position_quantity: None,
                    entry_price: None,
                },
                100.0,
                10000.0,
            )
            .await
            .unwrap();
        database
            .initialize_budget(
                "BTCUSDT",
                Decimal::from(100),
                Decimal::ZERO,
                Decimal::from(100),
                Decimal::ZERO,
                2,
            )
            .await
            .unwrap();
        database
            .save_state(
                3,
                TraderState {
                    entry_fee: None,
                    stop: None,
                    target: None,
                    cash: 100.0,
                    position_quantity: None,
                    entry_price: None,
                },
                100.0,
                100.0,
            )
            .await
            .unwrap();
        let mut config = Config::default_for_test();
        config.mode = ExecutionMode::Testnet;
        config.starting_cash = 10000.0;
        config.testnet_budget = Some(100.0);
        let state = Arc::new(ApiState { database, config });
        let body = status(State(state.clone())).await.unwrap().0;
        assert_eq!(body["config"]["starting_cash"], 100.0);
        assert_eq!(body["budget"]["initial_equity"], 100.0);
        assert_eq!(body["bot"]["equity"], 100.0);
        let chart = equity(State(state)).await.unwrap().0;
        assert_eq!(chart.as_array().unwrap().len(), 1);
        assert_eq!(chart[0]["equity"], 100.0);
    }

    #[tokio::test]
    async fn health_requires_a_recent_candle() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let config = Config::default_for_test();
        let state = Arc::new(ApiState {
            database: database.clone(),
            config: config.clone(),
        });
        let (status, body) = health(State(state.clone())).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["ok"], false);

        let timestamp = now_ms();
        database
            .record_candle(
                &config.symbol,
                &config.interval,
                &Candle {
                    close_time: timestamp,
                    close: 100.0,
                    open: 100.0,
                    high: 100.0,
                    low: 100.0,
                    volume: 1.0,
                },
            )
            .await
            .unwrap();
        let (status, body) = health(State(state)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.0["ok"], true);
    }

    #[tokio::test]
    async fn fresh_candle_cannot_override_unknown_testnet_risk_or_protection() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let mut config = Config::default_for_test();
        config.mode = crate::config::ExecutionMode::Testnet;
        let now = now_ms();
        database
            .record_candle(
                &config.symbol,
                &config.interval,
                &Candle {
                    close_time: now,
                    open: 1.0,
                    close: 1.0,
                    high: 1.0,
                    low: 1.0,
                    volume: 1.0,
                },
            )
            .await
            .unwrap();
        let state = Arc::new(ApiState {
            database: database.clone(),
            config,
        });
        let (code, body) = health(State(state.clone())).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["ready_for_entries"], false);
        database
            .evaluate_risk(
                "testnet",
                "BTCUSDT",
                now,
                crate::database::RiskLimits {
                    max_daily_loss_quote: 1.0,
                    max_entries_per_day: 1,
                    max_consecutive_losses: 1,
                },
            )
            .await
            .unwrap();
        let id = database.begin_oco("BTCUSDT", "crux").await.unwrap();
        let (code, body) = health(State(state.clone())).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["reason"], "protective order awaiting confirmation");
        database.finish_oco("BTCUSDT", &id).await.unwrap();
        database
            .observe_equity("testnet", "BTCUSDT", 100.0, 0.05, now)
            .await
            .unwrap();
        assert_eq!(
            health(State(state.clone())).await.1.0["ready_for_entries"],
            true
        );
        database
            .set_paused("testnet", "BTCUSDT", true)
            .await
            .unwrap();
        let (_, body) = health(State(state.clone())).await;
        assert_eq!(body.0["paused"], true);
        assert_eq!(body.0["ok"], true);
        assert_eq!(body.0["ready_for_entries"], false);
        database
            .set_paused("testnet", "BTCUSDT", false)
            .await
            .unwrap();
        database
            .observe_equity("testnet", "BTCUSDT", 94.0, 0.05, now + 1)
            .await
            .unwrap();
        let (_, body) = health(State(state)).await;
        assert_eq!(body.0["drawdown_halted"], true);
        assert_eq!(body.0["ready_for_entries"], false);
    }

    #[tokio::test]
    async fn health_rejects_stale_market_data() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let mut config = Config::default_for_test();
        config.stale_data_seconds = 1;
        database
            .record_candle(
                &config.symbol,
                &config.interval,
                &Candle {
                    close_time: now_ms() - 2_000,
                    close: 100.0,
                    open: 100.0,
                    high: 100.0,
                    low: 100.0,
                    volume: 1.0,
                },
            )
            .await
            .unwrap();
        let state = Arc::new(ApiState { database, config });
        let (status, body) = health(State(state)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["reason"], "market data is stale");
    }
}

#[cfg(test)]
mod portfolio_tests {
    use super::*;
    #[tokio::test]
    async fn empty_portfolio_shows_both_markets_without_making_up_balances() {
        let mut states = Vec::new();
        for symbol in ["BTCUSDT", "SOLUSDT"] {
            let mut config = Config::default_for_test();
            config.symbol = symbol.into();
            let database = Database::connect("sqlite::memory:").await.unwrap();
            states.push(Arc::new(ApiState { database, config }));
        }
        let result = portfolio(states, false).await.unwrap().0;
        assert_eq!(result["markets"][1]["config"]["symbol"], "SOLUSDT");
        for m in result["markets"].as_array().unwrap() {
            assert!(m["bot"].is_null());
            assert_eq!(m["stats"]["fees"], 0.0);
            assert_eq!(m["health"]["ready_for_entries"], false);
        }
    }
}
