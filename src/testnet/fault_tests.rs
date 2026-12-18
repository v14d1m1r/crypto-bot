use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use reqwest::Client;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;
use crate::{config::ExecutionMode, trader::Trade};

struct MockExchange {
    account: Value,
    recovery_exit: Option<(Value, Value)>,
    orders: Vec<Value>,
    trades: Vec<Value>,
    fail_account_requests: AtomicUsize,
    protection_installed: AtomicBool,
    open_quantity: Mutex<Option<String>>,
    lose_oco_ack: AtomicBool,
    reject_oco: AtomicBool,
    oco_calls: AtomicUsize,
    market_calls: AtomicUsize,
    requested_quotes: Mutex<Vec<String>>,
    requested_protection: Mutex<Vec<HashMap<String, String>>>,
}

impl MockExchange {
    fn new(account: Value, orders: Vec<Value>, trades: Vec<Value>) -> Self {
        Self {
            account,
            recovery_exit: None,
            orders,
            trades,
            fail_account_requests: AtomicUsize::new(0),
            protection_installed: AtomicBool::new(false),
            open_quantity: Mutex::new(None),
            lose_oco_ack: AtomicBool::new(false),
            reject_oco: AtomicBool::new(false),
            oco_calls: AtomicUsize::new(0),
            market_calls: AtomicUsize::new(0),
            requested_quotes: Mutex::new(Vec::new()),
            requested_protection: Mutex::new(Vec::new()),
        }
    }
}

async fn account(State(state): State<Arc<MockExchange>>) -> Response {
    if state
        .fail_account_requests
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"code": -1000, "msg": "injected account failure"})),
        )
            .into_response();
    }
    Json(state.account.clone()).into_response()
}

async fn all_orders(State(state): State<Arc<MockExchange>>) -> Json<Vec<Value>> {
    let mut orders = state.orders.clone();
    if state.market_calls.load(Ordering::SeqCst) > 0
        && let Some((order, _)) = &state.recovery_exit
    {
        orders.push(order.clone());
    }
    Json(orders.into_iter().rev().take(100).collect())
}

async fn account_trades(
    State(state): State<Arc<MockExchange>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Vec<Value>> {
    let from = query["fromId"].parse::<i64>().unwrap();
    let order = query.get("orderId").map(|id| id.parse::<i64>().unwrap());
    let mut trades = state.trades.clone();
    if state.market_calls.load(Ordering::SeqCst) > 0
        && let Some((_, fill)) = &state.recovery_exit
    {
        trades.push(fill.clone());
    }
    let mut rows: Vec<_> = trades
        .iter()
        .filter(|fill| {
            fill["id"].as_i64().unwrap() >= from && order.is_none_or(|id| fill["orderId"] == id)
        })
        .cloned()
        .collect();
    rows.sort_by_key(|fill| fill["id"].as_i64());
    rows.truncate(1000);
    Json(rows)
}

async fn query_order(
    State(state): State<Arc<MockExchange>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    let mut orders = state.orders.clone();
    if state.market_calls.load(Ordering::SeqCst) > 0
        && let Some((order, _)) = &state.recovery_exit
    {
        orders.push(order.clone());
    }
    Json(
        orders
            .iter()
            .find(|o| {
                query
                    .get("orderId")
                    .is_some_and(|id| o["orderId"].as_i64().unwrap().to_string() == *id)
                    || query
                        .get("origClientOrderId")
                        .is_some_and(|id| o["clientOrderId"] == *id)
            })
            .cloned()
            .unwrap_or_else(|| json!({})),
    )
}

async fn place_market(
    State(state): State<Arc<MockExchange>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    state.market_calls.fetch_add(1, Ordering::SeqCst);
    if let Some(quote) = query.get("quoteOrderQty") {
        state.requested_quotes.lock().unwrap().push(quote.clone());
    }
    if query.get("side").is_some_and(|side| side == "SELL")
        && let Some((order, _)) = &state.recovery_exit
    {
        assert_eq!(query["quantity"], "0.1");
        return Json(order.clone());
    }
    Json(state.orders.first().cloned().unwrap_or_else(|| json!({})))
}

async fn open_orders(State(state): State<Arc<MockExchange>>) -> Json<Vec<Value>> {
    if state.protection_installed.load(Ordering::SeqCst) {
        Json(vec![json!({
            "symbol": "BTCUSDT", "orderId": 901, "clientOrderId": "cruxT901",
            "orderListId": 999, "status": "NEW", "side": "SELL", "origQty":state.open_quantity.lock().unwrap().clone(),
            "executedQty": "0", "cummulativeQuoteQty": "0"
        })])
    } else {
        Json(Vec::new())
    }
}

async fn average_price() -> Json<Value> {
    Json(json!({"price": "100"}))
}

async fn place_oco(
    State(state): State<Arc<MockExchange>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut reply = oco_response(&query["listClientOrderId"]);
    reply.0["symbol"] = json!(query["symbol"]);
    *state.open_quantity.lock().unwrap() = query.get("quantity").cloned();
    state.requested_protection.lock().unwrap().push(query);
    state.oco_calls.fetch_add(1, Ordering::SeqCst);
    if state.reject_oco.load(Ordering::SeqCst) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"code": -1013, "msg":"Filter failure"})),
        )
            .into_response();
    }
    state.protection_installed.store(true, Ordering::SeqCst);
    if state.lose_oco_ack.load(Ordering::SeqCst) {
        return (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"code":-1007,"msg":"status unknown"})),
        )
            .into_response();
    }
    reply.into_response()
}

async fn cancel_list(State(state): State<Arc<MockExchange>>) -> Json<Value> {
    state.protection_installed.store(false, Ordering::SeqCst);
    Json(json!({}))
}

async fn query_list(
    State(state): State<Arc<MockExchange>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if state.protection_installed.load(Ordering::SeqCst)
        && state
            .requested_protection
            .lock()
            .unwrap()
            .last()
            .is_some_and(|params| params.get("listClientOrderId") == query.get("origClientOrderId"))
    {
        oco_response(&query["origClientOrderId"]).into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"code":-2013,"msg":"Order does not exist"})),
        )
            .into_response()
    }
}

fn oco_response(id: &str) -> Json<Value> {
    Json(json!({
        "orderListId": 999, "listClientOrderId": id, "symbol":"BTCUSDT",
        "transactionTime": 2_000,
        "listOrderStatus": "EXECUTING",
        "orders": [
            {"orderId": 901, "clientOrderId": "cruxT901"},
            {"orderId": 902, "clientOrderId": "cruxS902"}
        ]
    }))
}

async fn spawn_mock(state: Arc<MockExchange>) -> (String, JoinHandle<()>) {
    let app = Router::new()
        .route("/api/v3/time", get(|| async { Json(json!({"serverTime":now_ms().unwrap()})) }))
        .route("/api/v3/exchangeInfo", get(|| async { Json(json!({"symbols":[{
            "symbol":"BTCUSDT","baseAsset":"BTC","quoteAsset":"USDT","quoteAssetPrecision":8,"status":"TRADING",
            "filters":[{"filterType":"LOT_SIZE","minQty":"0.00001","maxQty":"1000","stepSize":"0.00001"},
            {"filterType":"PRICE_FILTER","tickSize":"0.01"},{"filterType":"NOTIONAL","minNotional":"5"}]
        }]})) }))
        .route("/api/v3/account", get(account))
        .route("/api/v3/allOrders", get(all_orders))
        .route("/api/v3/myTrades", get(account_trades))
        .route("/api/v3/order", get(query_order).post(place_market))
        .route("/api/v3/openOrders", get(open_orders))
        .route("/api/v3/avgPrice", get(average_price))
        .route("/api/v3/orderList", get(query_list).delete(cancel_list))
        .route("/api/v3/orderList/oco", post(place_oco))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), task)
}

fn rules() -> SymbolRules {
    SymbolRules {
        base_asset: "BTC".into(),
        quote_asset: "USDT".into(),
        quote_precision: 2,
        min_quantity: Decimal::new(1, 5),
        max_quantity: Decimal::from(100),
        step_size: Decimal::new(1, 5),
        min_notional: Decimal::from(5),
        tick_size: Decimal::new(1, 2),
    }
}

fn config() -> Config {
    let mut config = Config::default_for_test();
    config.mode = ExecutionMode::Testnet;
    config
}

fn trader(rest_base: String, quantity: Decimal, entry: Option<Decimal>) -> TestnetTrader {
    TestnetTrader {
        client: TestnetClient {
            mode: ExecutionMode::Testnet,
            live_database: None,
            http: Client::builder().build().unwrap(),
            api_key: "fault-test-key".into(),
            secret_key: "fault-test-secret".into(),
            rest_base,
            time_offset_ms: 0,
        },
        rules: rules(),
        tracked_quantity: quantity,
        entry_price: entry,
        protective_list_id: None,
        triggers: None,
        alerts: TelegramAlerter::default(),
        last_risk_alert: None,
        last_reconnect_alert_ms: None,
        connection_warning_active: false,
        working_market_order: false,
        wallet: None,
    }
}

fn account_json(base_free: &str, quote_free: &str) -> Value {
    json!({"balances": [
        {"asset": "BTC", "free": base_free, "locked": "0"},
        {"asset": "USDT", "free": quote_free, "locked": "0"}
    ]})
}

#[tokio::test]
async fn fault_harness_budget_ignores_exchange_wallet_and_survives_restart() {
    let state = Arc::new(MockExchange::new(
        account_json("1", "10000"),
        Vec::new(),
        Vec::new(),
    ));
    let (base, server) = spawn_mock(state).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut config = config();
    config.testnet_budget = Some(100.0);
    let mut first = trader(base.clone(), Decimal::ZERO, None);
    first.reconcile(&config, &database).await.unwrap();
    assert_eq!(database.status().await.unwrap().unwrap().equity, 100.0);
    let started = database
        .budget(&config.symbol)
        .await
        .unwrap()
        .unwrap()
        .started_at;
    database
        .record_budget_flow(
            &config.symbol,
            1000,
            started + 1,
            Decimal::from(-10),
            Decimal::ZERO,
        )
        .await
        .unwrap();
    let mut restarted = trader(base, Decimal::ZERO, None);
    restarted.reconcile(&config, &database).await.unwrap();
    assert_eq!(database.status().await.unwrap().unwrap().cash, 90.0);
    config.testnet_budget = Some(200.0);
    assert!(restarted.reconcile(&config, &database).await.is_err());
    config.testnet_budget = None;
    assert!(restarted.reconcile(&config, &database).await.is_err());
    server.abort();
}

#[tokio::test]
async fn fault_harness_budget_sizes_buy_and_recovers_filled_order_once() {
    let state = Arc::new(MockExchange::new(
        account_json("1", "10000"),
        vec![json!({
            "symbol":"BTCUSDT", "orderId":99, "clientOrderId":"cruxB99", "orderListId":-1,
            "transactTime":1201, "status":"FILLED", "side":"BUY", "executedQty":"0.25", "cummulativeQuoteQty":"25"
        })],
        vec![
            json!({"id":900,"orderId":99,"price":"100","qty":"0.25","quoteQty":"25",
            "commission":"0.025","commissionAsset":"USDT","time":1201,"isBuyer":true}),
        ],
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut config = config();
    config.testnet_budget = Some(100.0);
    database
        .initialize_budget(
            &config.symbol,
            Decimal::from(100),
            Decimal::ZERO,
            Decimal::from(100),
            Decimal::ZERO,
            1000,
        )
        .await
        .unwrap();
    let mut first = trader(base.clone(), Decimal::ZERO, None);
    first
        .on_candle(
            &config,
            &database,
            &Candle {
                close_time: now_ms().unwrap(),
                close: 100.0,
                open: 100.0,
                high: 100.0,
                low: 100.0,
                volume: 1.0,
            },
            Some(Signal::Buy),
        )
        .await
        .unwrap();
    assert_eq!(*state.requested_quotes.lock().unwrap(), vec!["25"]);
    let balance = database
        .budget_balance(&config.symbol)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(balance.cash, Decimal::new(74975, 3));
    assert_eq!(balance.quantity, Decimal::new(25, 2));
    // Simulate stale bot_state after a crash: replay the exchange fill instead.
    let mut restarted = trader(base, Decimal::ZERO, None);
    restarted.reconcile(&config, &database).await.unwrap();
    restarted.reconcile(&config, &database).await.unwrap();
    let saved = database.status().await.unwrap().unwrap();
    assert_eq!(saved.cash, 74.975);
    assert_eq!(saved.equity, 99.975);
    assert_eq!(restarted.tracked_quantity, Decimal::new(25, 2));
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn fault_harness_depleted_budget_does_not_use_exchange_reserves() {
    let state = Arc::new(MockExchange::new(
        account_json("1", "10000"),
        Vec::new(),
        Vec::new(),
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut config = config();
    config.testnet_budget = Some(100.0);
    database
        .initialize_budget(
            &config.symbol,
            Decimal::from(100),
            Decimal::ZERO,
            Decimal::from(100),
            Decimal::ZERO,
            1000,
        )
        .await
        .unwrap();
    database
        .record_budget_flow(&config.symbol, 1, 1001, Decimal::from(-99), Decimal::ZERO)
        .await
        .unwrap();
    let mut trader = trader(base, Decimal::ZERO, None);
    trader
        .on_candle(
            &config,
            &database,
            &Candle {
                close_time: now_ms().unwrap(),
                close: 100.0,
                open: 100.0,
                high: 100.0,
                low: 100.0,
                volume: 1.0,
            },
            Some(Signal::Buy),
        )
        .await
        .unwrap();
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 0);
    assert_eq!(database.status().await.unwrap().unwrap().equity, 1.0);
    server.abort();
}

#[tokio::test]
async fn fault_harness_retains_recovered_dust_without_order_attempts() {
    let state = Arc::new(MockExchange::new(
        account_json("0.00001", "1000"),
        vec![json!({
            "symbol": "BTCUSDT", "orderId": 99, "clientOrderId": "cruxB99",
            "orderListId": -1, "status": "FILLED", "side": "BUY",
            "executedQty": "0.00001", "cummulativeQuoteQty": "0.8049145"
        })],
        vec![json!({
            "id": 900, "orderId": 99, "price": "80491.45", "qty": "0.00001",
            "quoteQty": "0.8049145", "commission": "0", "commissionAsset": "BTC",
            "time": 1201, "isBuyer": true
        })],
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut trader = trader(base, Decimal::ZERO, None);
    let config = config();
    for _ in 0..2 {
        trader.reconcile(&config, &database).await.unwrap();
        trader
            .on_candle(
                &config,
                &database,
                &Candle {
                    close_time: now_ms().unwrap(),
                    close: 80491.45,
                    open: 80491.45,
                    high: 80491.45,
                    low: 80491.45,
                    volume: 1.0,
                },
                Some(Signal::Sell),
            )
            .await
            .unwrap();
    }
    assert_eq!(trader.tracked_quantity, Decimal::new(1, 5));
    assert_eq!(trader.entry_price, Some(Decimal::new(8049145, 2)));
    let saved = database.load_trader_state().await.unwrap().unwrap();
    assert_eq!(saved.position_quantity, Some(0.00001));
    assert_eq!(saved.entry_price, Some(80491.45));
    assert_eq!(database.recent_exchange_fills(10).await.unwrap().len(), 1);
    assert_eq!(state.oco_calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn fault_harness_strategy_buy_combines_dust_and_installs_protection() {
    let state = buy_exchange();
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut trader = trader(base, Decimal::new(8, 3), Some(Decimal::from(80)));
    trader
        .on_candle(
            &config(),
            &database,
            &Candle {
                close_time: now_ms().unwrap(),
                close: 100.0,
                open: 100.0,
                high: 100.0,
                low: 100.0,
                volume: 1.0,
            },
            Some(Signal::Buy),
        )
        .await
        .unwrap();
    assert_eq!(trader.tracked_quantity, Decimal::new(108, 3));
    assert_eq!(
        trader.entry_price,
        Some(Decimal::new(1064, 2) / Decimal::new(108, 3))
    );
    assert_eq!(trader.protective_list_id, Some(999));
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.oco_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        trader
            .protection_reference_price(&database, &config().symbol)
            .await
            .unwrap(),
        Some(Decimal::from(100))
    );
    server.abort();
}

#[tokio::test]
async fn fault_harness_completed_sale_preserves_dust_and_clears_protection() {
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let state = Arc::new(MockExchange::new(
        account_json("0.008", "10"),
        vec![execution(901, "SELL", "FILLED", "0.1", "10")],
        vec![fill(902, 901, false, "0.1", "10", "0", "USDT")],
    ));
    let (base, server) = spawn_mock(state).await;
    let mut trader = trader(base, Decimal::new(108, 3), Some(Decimal::from(100)));
    trader.protective_list_id = Some(999);
    trader.reconcile(&config(), &database).await.unwrap();
    server.abort();
    assert_eq!(trader.tracked_quantity, Decimal::new(8, 3));
    assert_eq!(trader.entry_price, Some(Decimal::from(100)));
    assert_eq!(trader.protective_list_id, None);
}

#[tokio::test]
async fn fault_harness_recovers_missed_protective_fill_once() {
    let state = Arc::new(MockExchange::new(
        account_json("0", "1009.99"),
        vec![json!({
            "symbol": "BTCUSDT", "orderId": 77, "clientOrderId": "cruxT77",
            "orderListId": 7, "transactTime": 1_001, "status": "FILLED", "side": "SELL",
            "executedQty": "0.1", "cummulativeQuoteQty": "10"
        })],
        vec![json!({
            "symbol": "BTCUSDT", "id": 700, "orderId": 77, "price": "100",
            "qty": "0.1", "quoteQty": "10", "commission": "0.01",
            "commissionAsset": "USDT", "time": 1_001, "isBuyer": false,
            "isMaker": false, "isBestMatch": true
        })],
    ));
    let (base, server) = spawn_mock(state).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    database
        .record_exchange_order(
            "testnet", "BTCUSDT", 77, "cruxT77", "SELL", "NEW", 0.0, 0.0, 900,
        )
        .await
        .unwrap();
    let mut trader = trader(base, Decimal::new(1, 1), Some(Decimal::from(90)));
    let config = config();

    trader.reconcile(&config, &database).await.unwrap();
    trader.reconcile(&config, &database).await.unwrap();

    assert_eq!(trader.tracked_quantity, Decimal::ZERO);
    assert_eq!(database.recent_trades(10).await.unwrap().len(), 1);
    assert_eq!(database.recent_exchange_fills(10).await.unwrap().len(), 1);
    assert_eq!(
        database
            .exchange_order_status("testnet", 77)
            .await
            .unwrap()
            .as_deref(),
        Some("FILLED")
    );
    server.abort();
}

#[tokio::test]
async fn fault_harness_restores_missing_oco_without_duplicates() {
    let state = Arc::new(MockExchange::new(
        account_json("0.1", "990"),
        Vec::new(),
        Vec::new(),
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut trader = trader(base, Decimal::new(1, 1), Some(Decimal::from(100)));
    let config = config();

    trader.reconcile(&config, &database).await.unwrap();
    trader.reconcile(&config, &database).await.unwrap();

    assert_eq!(trader.protective_list_id, Some(999));
    assert_eq!(state.oco_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn fault_harness_retries_cleanly_after_transient_rest_failure() {
    let state = Arc::new(MockExchange::new(
        account_json("0", "1000"),
        Vec::new(),
        Vec::new(),
    ));
    state.fail_account_requests.store(1, Ordering::SeqCst);
    let (base, server) = spawn_mock(state).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut trader = trader(base, Decimal::ZERO, None);
    let config = config();

    assert!(trader.reconcile(&config, &database).await.is_err());
    trader.reconcile(&config, &database).await.unwrap();

    assert_eq!(trader.tracked_quantity, Decimal::ZERO);
    assert!(database.status().await.unwrap().is_some());
    assert!(
        !database
            .risk_status("testnet", "BTCUSDT")
            .await
            .unwrap()
            .unwrap()
            .halted
    );
    server.abort();
}

#[tokio::test]
async fn fault_harness_recovers_state_after_crash_boundary() {
    let state = Arc::new(MockExchange::new(
        account_json("0", "1009.99"),
        vec![json!({
            "symbol": "BTCUSDT", "orderId": 88, "clientOrderId": "cruxS88",
            "orderListId": 8, "transactTime": 1_101, "status": "FILLED", "side": "SELL",
            "executedQty": "0.1", "cummulativeQuoteQty": "10"
        })],
        vec![json!({
            "symbol": "BTCUSDT", "id": 800, "orderId": 88, "price": "100",
            "qty": "0.1", "quoteQty": "10", "commission": "0.01",
            "commissionAsset": "USDT", "time": 1_101, "isBuyer": false,
            "isMaker": false, "isBestMatch": true
        })],
    ));
    let (base, server) = spawn_mock(state).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    database
        .record_exchange_order(
            "testnet", "BTCUSDT", 88, "cruxS88", "SELL", "NEW", 0.0, 0.0, 1_000,
        )
        .await
        .unwrap();
    database
        .record_exchange_trade_once(
            "testnet",
            "BTCUSDT",
            88,
            &Trade {
                timestamp: 1_101,
                side: "SELL",
                price: 100.0,
                quantity: 0.1,
                fee: 0.01,
                realized_pnl: 1.0,
                reason: "pre-crash committed trade",
            },
        )
        .await
        .unwrap();
    let mut trader = trader(base, Decimal::new(1, 1), Some(Decimal::from(90)));
    let config = config();

    trader.reconcile(&config, &database).await.unwrap();

    assert_eq!(trader.tracked_quantity, Decimal::ZERO);
    assert_eq!(database.recent_trades(10).await.unwrap().len(), 1);
    assert_eq!(
        database
            .exchange_order_status("testnet", 88)
            .await
            .unwrap()
            .as_deref(),
        Some("FILLED")
    );
    server.abort();
}

#[tokio::test]
async fn fault_harness_reconstructs_buy_filled_before_crash() {
    let state = Arc::new(MockExchange::new(
        account_json("0.0999", "990"),
        vec![json!({
            "symbol": "BTCUSDT", "orderId": 99, "clientOrderId": "cruxB99",
            "orderListId": -1, "transactTime": 1_201, "status": "FILLED", "side": "BUY",
            "executedQty": "0.1", "cummulativeQuoteQty": "10"
        })],
        vec![json!({
            "symbol": "BTCUSDT", "id": 900, "orderId": 99, "price": "100",
            "qty": "0.1", "quoteQty": "10", "commission": "0.0001",
            "commissionAsset": "BTC", "time": 1_201, "isBuyer": true,
            "isMaker": false, "isBestMatch": true
        })],
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut trader = trader(base, Decimal::ZERO, None);
    let config = config();

    trader.reconcile(&config, &database).await.unwrap();

    assert_eq!(trader.tracked_quantity, Decimal::new(999, 4));
    assert_eq!(
        trader.entry_price.unwrap(),
        Decimal::from(10) / Decimal::new(999, 4)
    );
    assert_eq!(trader.protective_list_id, Some(999));
    assert_eq!(state.oco_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn fault_harness_clears_stale_position_after_exchange_reset() {
    let state = Arc::new(MockExchange::new(
        account_json("0", "1000"),
        Vec::new(),
        Vec::new(),
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut trader = trader(base, Decimal::new(1, 1), Some(Decimal::from(100)));
    let config = config();

    trader.reconcile(&config, &database).await.unwrap();

    assert_eq!(trader.tracked_quantity, Decimal::ZERO);
    assert_eq!(trader.entry_price, None);
    assert_eq!(trader.protective_list_id, None);
    assert_eq!(state.oco_calls.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn fault_harness_ignores_duplicate_execution_reports() {
    let state = Arc::new(MockExchange::new(
        account_json("0", "1009.99"),
        vec![json!({
            "symbol": "BTCUSDT", "orderId": 111, "clientOrderId": "cruxT111",
            "orderListId": 11, "transactTime": 1_301, "status": "FILLED", "side": "SELL",
            "executedQty": "0.1", "cummulativeQuoteQty": "10"
        })],
        vec![json!({
            "symbol": "BTCUSDT", "id": 1_100, "orderId": 111, "price": "100",
            "qty": "0.1", "quoteQty": "10", "commission": "0.01",
            "commissionAsset": "USDT", "time": 1_301, "isBuyer": false,
            "isMaker": false, "isBestMatch": true
        })],
    ));
    let (base, server) = spawn_mock(state).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    database
        .record_exchange_order(
            "testnet", "BTCUSDT", 111, "cruxT111", "SELL", "NEW", 0.0, 0.0, 1_200,
        )
        .await
        .unwrap();
    let mut trader = trader(base, Decimal::new(1, 1), Some(Decimal::from(90)));
    let config = config();
    let event = || UserEvent {
        event_type: "executionReport".into(),
        symbol: "BTCUSDT".into(),
        client_order_id: "cruxT111".into(),
        side: "SELL".into(),
        status: "FILLED".into(),
        order_id: 111,
        cumulative_quantity: "0.1".into(),
        cumulative_quote: "10".into(),
        original_client_id: String::new(),
    };

    let report = serde_json::from_value::<UserEnvelope>(json!({"event":{
        "e":"executionReport","s":"BTCUSDT","c":null,"C":null,"S":"SELL","X":"FILLED",
        "i":111,"z":"0.1","Z":"10"
    }}))
    .unwrap()
    .event
    .unwrap();
    trader
        .on_user_event(&config, &database, report)
        .await
        .unwrap();
    trader
        .on_user_event(&config, &database, event())
        .await
        .unwrap();

    assert_eq!(trader.tracked_quantity, Decimal::ZERO);
    assert_eq!(database.recent_trades(10).await.unwrap().len(), 1);
    assert_eq!(database.recent_exchange_fills(10).await.unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn fault_harness_v2_risk_sizing_and_persisted_oco() {
    let state = Arc::new(MockExchange::new(
        account_json("1", "100"),
        vec![json!({
            "symbol":"BTCUSDT", "orderId":99, "clientOrderId":"cruxB99", "orderListId":-1,
            "transactTime":1201, "status":"FILLED", "side":"BUY", "executedQty":"0.25", "cummulativeQuoteQty":"25"
        })],
        vec![
            json!({"id":900,"orderId":99,"price":"99","qty":"0.15","quoteQty":"14.85",
                "commission":"0.0001","commissionAsset":"BTC","time":1201,"isBuyer":true}),
            json!({"id":901,"orderId":99,"price":"101.50","qty":"0.10","quoteQty":"10.15",
                "commission":"0.025","commissionAsset":"USDT","time":1202,"isBuyer":true}),
        ],
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut config = config();
    config.strategy = crate::strategy::Variant::D;
    config.fee_rate = 0.0;
    config.stop_loss = 0.04;
    config.take_profit = 0.06;
    config.max_order_quote = 100.0;
    config.position_fraction = 0.9;
    let mut first = trader(base.clone(), Decimal::ZERO, None);
    first
        .on_candle(
            &config,
            &database,
            &Candle {
                close_time: now_ms().unwrap(),
                close: 100.0,
                open: 100.0,
                high: 100.0,
                low: 100.0,
                volume: 10.0,
            },
            Some(Signal::Buy),
        )
        .await
        .unwrap();
    assert_eq!(*state.requested_quotes.lock().unwrap(), vec!["25"]);
    assert_eq!(
        database.protection_risk(&config.symbol).await.unwrap(),
        Some((0.04, 0.06))
    );
    config.stop_loss = 0.02;
    config.take_profit = 0.04;
    state.protection_installed.store(false, Ordering::SeqCst);
    let mut restarted = trader(base, Decimal::ZERO, None);
    restarted.reconcile(&config, &database).await.unwrap();
    let cost_basis = Decimal::new(25025, 3) / Decimal::new(2499, 4);
    assert_eq!(first.entry_price, Some(cost_basis));
    assert_eq!(restarted.entry_price, Some(cost_basis));
    let requests = state.requested_protection.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert_eq!(request["belowStopPrice"], "96");
        assert_eq!(request["aboveStopPrice"], "106");
    }
    server.abort();
}

fn buy_exchange() -> Arc<MockExchange> {
    Arc::new(MockExchange::new(
        account_json("0.108", "990"),
        vec![json!({
            "symbol": "BTCUSDT", "orderId": 99, "clientOrderId": "cruxB99",
            "orderListId": -1, "transactTime": 1201, "status": "FILLED", "side": "BUY",
            "executedQty": "0.1", "cummulativeQuoteQty": "10"
        })],
        vec![json!({
            "id": 900, "orderId": 99, "price": "100", "qty": "0.1",
            "quoteQty": "10", "commission": "0", "commissionAsset": "BTC",
            "time": 1201, "isBuyer": true
        })],
    ))
}

fn buy_candle() -> Candle {
    Candle {
        close_time: now_ms().unwrap(),
        open: 100.0,
        close: 100.0,
        low: 100.0,
        high: 100.0,
        volume: 1.0,
    }
}

#[tokio::test]
async fn lost_oco_ack_blocks_orders_and_recovers_by_client_id_after_restart() {
    let state = buy_exchange();
    state.lose_oco_ack.store(true, Ordering::SeqCst);
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut first = trader(base.clone(), Decimal::ZERO, None);
    let config = config();
    let result = first
        .on_candle(&config, &database, &buy_candle(), Some(Signal::Buy))
        .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("protection unconfirmed")
    );
    let id = database.pending_oco(&config.symbol).await.unwrap().unwrap();
    assert_eq!(
        state.requested_protection.lock().unwrap()[0]["listClientOrderId"],
        id
    );
    drop(first);
    let mut restarted = trader(base, Decimal::ZERO, None);
    // A temporarily missing list cannot be treated as a rejection.
    state.protection_installed.store(false, Ordering::SeqCst);
    assert!(restarted.reconcile(&config, &database).await.is_err());
    assert_eq!(
        database.pending_oco(&config.symbol).await.unwrap(),
        Some(id)
    );
    state.protection_installed.store(true, Ordering::SeqCst);
    restarted.reconcile(&config, &database).await.unwrap();
    assert_eq!(restarted.protective_list_id, Some(999));
    assert!(
        database
            .pending_oco(&config.symbol)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.oco_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn confirmed_oco_filter_rejection_releases_intent() {
    let state = buy_exchange();
    state.reject_oco.store(true, Ordering::SeqCst);
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut trader = trader(base, Decimal::new(1, 1), Some(Decimal::from(100)));
    let error = trader
        .install_protection(&config(), &database)
        .await
        .unwrap_err();
    assert!(error.is::<ProtectionRejected>());
    assert!(database.pending_oco("BTCUSDT").await.unwrap().is_none());
    server.abort();
}

#[tokio::test]
async fn local_leg_write_failure_after_acceptance_keeps_pending_oco() {
    let state = buy_exchange();
    let (base, server) = spawn_mock(state.clone()).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    // Conflict on the unique client ID when recording the second OCO leg.
    database
        .record_exchange_order(
            "testnet", "BTCUSDT", 9002, "cruxS902", "SELL", "CANCELED", 0.0, 0.0, 1,
        )
        .await
        .unwrap();
    let mut first = trader(base, Decimal::ZERO, None);
    let result = first
        .on_candle(&config(), &database, &buy_candle(), Some(Signal::Buy))
        .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("protection unconfirmed")
    );
    assert!(database.pending_oco("BTCUSDT").await.unwrap().is_some());
    assert!(state.protection_installed.load(Ordering::SeqCst));
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.oco_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

fn execution(id: i64, side: &str, status: &str, qty: &str, quote: &str) -> Value {
    json!({"symbol":"BTCUSDT", "orderId":id, "clientOrderId":format!("crux{id}"),
        "orderListId":-1,"side":side,"status":status,"executedQty":qty,"cummulativeQuoteQty":quote})
}

fn fill(id: i64, order: i64, buy: bool, qty: &str, quote: &str, fee: &str, asset: &str) -> Value {
    let price = Decimal::from_str(quote).unwrap() / Decimal::from_str(qty).unwrap();
    json!({"id":id,"orderId":order,"isBuyer":buy,"qty":qty,"quoteQty":quote,"price":price.to_string(),"commission":fee,"commissionAsset":asset,"time":1000+id})
}

#[tokio::test]
async fn partial_exit_then_cancel_recovers_additional_fill_once() {
    let mut partial = execution(20, "SELL", "PARTIALLY_FILLED", "0.04", "4.40");
    partial["orderListId"] = json!(999);
    let buy = execution(10, "BUY", "FILLED", "0.101", "10.1");
    let mut fills = vec![
        fill(1, 10, true, "0.101", "10.1", "0.001", "BTC"),
        fill(2, 20, false, "0.04", "4.40", "0.02", "USDT"),
    ];
    let path = std::env::temp_dir().join(format!(
        "crypto-bot-replay-{}-{}.db",
        std::process::id(),
        now_ms().unwrap()
    ));
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let db = Database::connect(&url).await.unwrap();
    let mut cfg = config();
    cfg.testnet_budget = Some(100.0);
    db.initialize_budget(
        "BTCUSDT",
        100.into(),
        Decimal::ZERO,
        100.into(),
        Decimal::ZERO,
        0,
    )
    .await
    .unwrap();
    let state = Arc::new(MockExchange::new(
        account_json("0.06", "94.28"),
        vec![buy.clone(), partial.clone()],
        fills.clone(),
    ));
    state.protection_installed.store(true, Ordering::SeqCst);
    let (base, server) = spawn_mock(state).await;
    let mut bot = trader(base, Decimal::ZERO, None);
    let mut event = UserEvent {
        event_type: "executionReport".into(),
        symbol: "BTCUSDT".into(),
        client_order_id: "crux20".into(),
        original_client_id: String::new(),
        side: "SELL".into(),
        status: "PARTIALLY_FILLED".into(),
        order_id: 20,
        cumulative_quantity: "0.04".into(),
        cumulative_quote: "4.40".into(),
    };
    bot.on_user_event(&cfg, &db, event).await.unwrap();
    assert_eq!(bot.tracked_quantity, Decimal::new(6, 2));
    assert_eq!(db.recent_trades(5).await.unwrap()[0].realized_pnl, 0.34);
    server.abort();
    drop(bot);
    db.pool.close().await;
    let db = Database::connect(&url).await.unwrap();

    partial["status"] = json!("CANCELED");
    partial["executedQty"] = json!("0.06");
    partial["cummulativeQuoteQty"] = json!("6.80");
    fills.push(fill(3, 20, false, "0.02", "2.40", "0.01", "USDT"));
    fills.last_mut().unwrap()["time"] = json!(86_400_000);
    let state = Arc::new(MockExchange::new(
        account_json("0.04", "96.67"),
        vec![buy, partial],
        fills,
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let mut restarted = trader(base, Decimal::ZERO, None);
    // Binance cancellation reports may carry the original client ID in C.
    event = UserEvent {
        event_type: "executionReport".into(),
        symbol: "BTCUSDT".into(),
        client_order_id: "cancel".into(),
        original_client_id: "crux20".into(),
        side: "SELL".into(),
        status: "CANCELED".into(),
        order_id: 20,
        cumulative_quantity: "0.06".into(),
        cumulative_quote: "6.80".into(),
    };
    restarted.on_user_event(&cfg, &db, event).await.unwrap();
    restarted.reconcile(&cfg, &db).await.unwrap();
    let rows = db.recent_trades(5).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].quantity, rows[0].fee, rows[0].realized_pnl),
        (0.06, 0.03, 0.71)
    );
    assert_eq!(restarted.entry_price, Some(101.into()));
    assert_eq!(restarted.tracked_quantity, Decimal::new(4, 2));
    assert_eq!(db.status().await.unwrap().unwrap().cash, 96.67);
    assert_eq!(db.recent_exchange_fills(10).await.unwrap().len(), 3);
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 0);
    let day_one = db
        .evaluate_risk("testnet", "BTCUSDT", 1003, cfg.limits())
        .await
        .unwrap();
    let day_two = db
        .evaluate_risk("testnet", "BTCUSDT", 86_400_001, cfg.limits())
        .await
        .unwrap();
    assert_eq!(day_one.daily_realized_pnl, 0.34);
    assert_eq!(day_two.daily_realized_pnl, 0.37);
    db.pool.close().await;
    std::fs::remove_file(path).unwrap();
    server.abort();
}

#[tokio::test]
async fn incomplete_history_rolls_back_then_recovers_interleaved_missed_orders() {
    let orders = vec![
        execution(20, "SELL", "CANCELED", "1", "110"),
        execution(10, "BUY", "FILLED", "2", "200"),
        execution(40, "SELL", "FILLED", "2", "280"),
        execution(30, "BUY", "FILLED", "1", "140"),
    ];
    let mut fills = vec![
        fill(10, 10, true, "2", "200", "0", "BTC"),
        fill(11, 20, false, "1", "110", "1", "USDT"),
        fill(12, 30, true, "1", "140", "0", "BTC"),
    ];
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let cfg = config();
    let state = Arc::new(MockExchange::new(
        account_json("0", "1000"),
        orders.clone(),
        fills.clone(),
    ));
    let (base, server) = spawn_mock(state).await;
    let mut first = trader(base, Decimal::ZERO, None);
    assert!(
        first
            .reconcile(&cfg, &db)
            .await
            .unwrap_err()
            .to_string()
            .contains("incomplete fills")
    );
    assert!(db.recent_trades(10).await.unwrap().is_empty());
    assert!(db.recent_exchange_fills(10).await.unwrap().is_empty());
    server.abort();
    fills.push(fill(13, 40, false, "2", "280", "1", "USDT"));
    let (base, server) = spawn_mock(Arc::new(MockExchange::new(
        account_json("0", "1000"),
        orders,
        fills,
    )))
    .await;
    let mut restarted = trader(base, Decimal::ZERO, None);
    restarted.reconcile(&cfg, &db).await.unwrap();
    restarted.reconcile(&cfg, &db).await.unwrap();
    let rows = db.recent_trades(10).await.unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].realized_pnl, 39.0);
    assert_eq!(rows[2].realized_pnl, 9.0);
    assert!(restarted.tracked_quantity.is_zero());
    server.abort();
}

#[tokio::test]
async fn replay_pages_over_one_thousand_fills_and_recovers_order_outside_recent_window() {
    let mut orders = vec![execution(1, "BUY", "FILLED", "1001", "1001")];
    for id in 2..=102 {
        let mut other = execution(id, "BUY", "CANCELED", "0", "0");
        other["clientOrderId"] = json!(format!("external{id}"));
        orders.push(other);
    }
    let fills = (0..1001)
        .map(|id| fill(id, 1, true, "1", "1", "0", "BTC"))
        .collect();
    let state = Arc::new(MockExchange::new(
        account_json("1001", "1000"),
        orders,
        fills,
    ));
    state.protection_installed.store(true, Ordering::SeqCst);
    let (base, server) = spawn_mock(state).await;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let mut bot = trader(base, Decimal::ZERO, None);
    bot.reconcile(&config(), &db).await.unwrap();
    bot.reconcile(&config(), &db).await.unwrap();
    assert_eq!(bot.tracked_quantity, 1001.into());
    assert_eq!(db.recent_trades(10).await.unwrap().len(), 1);
    assert_eq!(db.recent_exchange_fills(2000).await.unwrap().len(), 1001);
    server.abort();
}

#[tokio::test]
async fn partial_buy_protects_filled_slice_and_resizes_after_expiry() {
    let first_fill = fill(1, 10, true, "0.1", "10", "0", "BTC");
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let cfg = config();
    let state = Arc::new(MockExchange::new(
        account_json("0.1", "90"),
        vec![execution(10, "BUY", "PARTIALLY_FILLED", "0.1", "10")],
        vec![first_fill.clone()],
    ));
    let (base, server) = spawn_mock(state.clone()).await;
    let mut first = trader(base, Decimal::ZERO, None);
    first
        .on_candle(&cfg, &db, &buy_candle(), Some(Signal::Buy))
        .await
        .unwrap();
    assert!(first.working_market_order);
    first
        .on_candle(&cfg, &db, &buy_candle(), Some(Signal::Sell))
        .await
        .unwrap();
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.open_quantity.lock().unwrap().as_deref(), Some("0.1"));
    assert_eq!(
        db.status().await.unwrap().unwrap().position_quantity,
        Some(0.1)
    );
    server.abort();
    let state = Arc::new(MockExchange::new(
        account_json("0.2", "79"),
        vec![execution(10, "BUY", "EXPIRED", "0.2", "21")],
        vec![first_fill, fill(2, 10, true, "0.1", "11", "0", "BTC")],
    ));
    state.protection_installed.store(true, Ordering::SeqCst);
    *state.open_quantity.lock().unwrap() = Some("0.1".into());
    let (base, server) = spawn_mock(state.clone()).await;
    let mut restarted = trader(base, Decimal::ZERO, None);
    restarted.reconcile(&cfg, &db).await.unwrap();
    assert_eq!(restarted.entry_price, Some(105.into()));
    assert_eq!(db.recent_trades(5).await.unwrap().len(), 1);
    assert_eq!(state.open_quantity.lock().unwrap().as_deref(), Some("0.2"));
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn legacy_summary_is_adopted_once_on_first_replay() {
    let state = buy_exchange();
    let (base, server) = spawn_mock(state).await;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    sqlx::query("INSERT INTO trades(timestamp,symbol,side,price,quantity,fee,realized_pnl,reason) VALUES(1201,'BTCUSDT','BUY',100,0.1,0,0,'EMA crossover')").execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO exchange_trade_records(environment,symbol,exchange_order_id) VALUES('testnet','BTCUSDT',99)").execute(&db.pool).await.unwrap();
    let mut restarted = trader(base, Decimal::ZERO, None);
    restarted.reconcile(&config(), &db).await.unwrap();
    restarted.reconcile(&config(), &db).await.unwrap();
    let rows = db.recent_trades(5).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason, "EMA crossover");
    server.abort();
}

#[tokio::test]
async fn reset_reusing_a_trade_id_cannot_resume_from_old_checkpoint() {
    let original = buy_exchange();
    let mut reset_orders = original.orders.clone();
    let mut reset_trades = original.trades.clone();
    reset_trades[0]["time"] = json!(999_999);
    reset_orders[0]["orderId"] = json!(123456);
    reset_trades[0]["orderId"] = json!(123456);
    let (base, server) = spawn_mock(original).await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let mut bot = trader(base, Decimal::ZERO, None);
    bot.reconcile(&config(), &database).await.unwrap();
    let before = database.recent_trades(10).await.unwrap();
    server.abort();

    let reset = Arc::new(MockExchange::new(
        account_json("1", "10000"),
        reset_orders,
        reset_trades,
    ));
    let (base, server) = spawn_mock(reset.clone()).await;
    let mut restarted = trader(base, Decimal::ZERO, None);
    let error = restarted.reconcile(&config(), &database).await.unwrap_err();
    assert!(error.to_string().contains("testnet history changed"));
    assert_eq!(
        database.recent_trades(10).await.unwrap().len(),
        before.len()
    );
    assert_eq!(reset.market_calls.load(Ordering::SeqCst), 0);
    assert_eq!(reset.oco_calls.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn recovery_closes_tracked_position_after_confirmed_protection_rejection() {
    let mut exchange = MockExchange::new(
        account_json("0.5", "90"),
        vec![execution(10, "BUY", "FILLED", "0.1", "10")],
        vec![fill(1, 10, true, "0.1", "10", "0", "USDT")],
    );
    exchange.reject_oco.store(true, Ordering::SeqCst);
    exchange.recovery_exit = Some((
        execution(20, "SELL", "FILLED", "0.1", "9"),
        fill(2, 20, false, "0.1", "9", "0.009", "USDT"),
    ));
    let exchange = Arc::new(exchange);
    let (base, server) = spawn_mock(exchange.clone()).await;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.initialize_budget(
        "BTCUSDT",
        100.into(),
        Decimal::ZERO,
        100.into(),
        Decimal::ZERO,
        0,
    )
    .await
    .unwrap();
    let mut config = config();
    config.testnet_budget = Some(100.0);
    let mut bot = trader(base, Decimal::ZERO, None);
    bot.reconcile(&config, &db).await.unwrap();
    bot.reconcile(&config, &db).await.unwrap();
    assert_eq!(bot.tracked_quantity, Decimal::ZERO);
    assert_eq!(db.status().await.unwrap().unwrap().position_quantity, None);
    assert_eq!(db.status().await.unwrap().unwrap().cash, 98.991);
    let trades = db.recent_trades(10).await.unwrap();
    assert_eq!(trades.len(), 2);
    assert_eq!(trades[0].realized_pnl, -1.009);
    assert_eq!(trades[0].reason, "protection failure");
    assert_eq!(exchange.market_calls.load(Ordering::SeqCst), 1);
    assert_eq!(exchange.oco_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn recovery_never_sells_when_protective_ack_is_uncertain() {
    let exchange = Arc::new(MockExchange::new(
        account_json("0.1", "90"),
        vec![execution(10, "BUY", "FILLED", "0.1", "10")],
        vec![fill(1, 10, true, "0.1", "10", "0", "USDT")],
    ));
    exchange.lose_oco_ack.store(true, Ordering::SeqCst);
    let (base, server) = spawn_mock(exchange.clone()).await;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let mut bot = trader(base, Decimal::ZERO, None);
    assert!(bot.reconcile(&config(), &db).await.is_err());
    bot.reconcile(&config(), &db).await.unwrap();
    assert_eq!(bot.protective_list_id, Some(999));
    assert_eq!(exchange.market_calls.load(Ordering::SeqCst), 0);
    assert_eq!(exchange.oco_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[test]
fn execution_report_accepts_nullable_original_id_and_validates_execution_fields() {
    let payload = json!({"subscriptionId":0,"event":{
        "e":"executionReport","s":"BTCUSDT","c":"crux20","C":null,
        "S":"SELL","X":"FILLED","i":20,"z":"0.1","Z":"10"
    }});
    let event = serde_json::from_value::<UserEnvelope>(payload.clone())
        .unwrap()
        .event
        .unwrap();
    assert_eq!(event.original_client_id, "");
    assert_eq!(event.cumulative_quantity, "0.1");
    let mut missing = payload.clone();
    missing["event"].as_object_mut().unwrap().remove("C");
    assert!(serde_json::from_value::<UserEnvelope>(missing).is_ok());
    let mut wrong = payload.clone();
    wrong["event"]["C"] = json!(123);
    assert!(serde_json::from_value::<UserEnvelope>(wrong).is_err());
    for field in ["s", "S", "X", "i", "z", "Z"] {
        let mut invalid = payload.clone();
        invalid["event"][field] = Value::Null;
        assert!(
            serde_json::from_value::<UserEnvelope>(invalid).is_err(),
            "{field}"
        );
    }
}

#[test]
fn unrelated_account_messages_do_not_use_execution_report_fields() {
    let event = serde_json::from_value::<UserEnvelope>(
        json!({"event":{"e":"listStatus","s":"BTCUSDT","c":null,"C":null}}),
    )
    .unwrap();
    assert!(event.event.is_none());
    assert!(
        serde_json::from_value::<UserEnvelope>(json!({"event":{"e":"eventStreamTerminated"}}))
            .is_err()
    );
}

#[tokio::test]
async fn persistent_pause_blocks_candle_buy_and_resume_releases_it() {
    let exchange = buy_exchange();
    let (base, server) = spawn_mock(exchange.clone()).await;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.set_paused("testnet", "BTCUSDT", true).await.unwrap();
    let mut bot = trader(base, Decimal::ZERO, None);
    bot.on_candle(&config(), &db, &buy_candle(), Some(Signal::Buy))
        .await
        .unwrap();
    assert_eq!(exchange.market_calls.load(Ordering::SeqCst), 0);
    db.set_paused("testnet", "BTCUSDT", false).await.unwrap();
    bot.on_candle(&config(), &db, &buy_candle(), Some(Signal::Buy))
        .await
        .unwrap();
    assert_eq!(exchange.market_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn unrealized_drawdown_latches_and_pause_still_allows_protected_strategy_exit() {
    let mut exchange = MockExchange::new(
        account_json("0.1", "90"),
        vec![execution(10, "BUY", "FILLED", "0.1", "10")],
        vec![fill(1, 10, true, "0.1", "10", "0", "USDT")],
    );
    exchange.recovery_exit = Some((
        execution(20, "SELL", "FILLED", "0.1", "10"),
        fill(2, 20, false, "0.1", "10", "0", "USDT"),
    ));
    let exchange = Arc::new(exchange);
    let (base, server) = spawn_mock(exchange.clone()).await;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let mut bot = trader(base, Decimal::ZERO, None);
    bot.reconcile(&config(), &db).await.unwrap();
    db.set_paused("testnet", "BTCUSDT", true).await.unwrap();
    // The loss below exists only in the marked position, before any sale.
    let mut candle = buy_candle();
    candle.close_time += 1;
    candle.close = 40.0;
    candle.low = 40.0;
    bot.on_candle(&config(), &db, &candle, None).await.unwrap();
    let control = db
        .trading_control("testnet", "BTCUSDT")
        .await
        .unwrap()
        .unwrap();
    assert!(control.drawdown_halted);
    assert_eq!(exchange.market_calls.load(Ordering::SeqCst), 0);
    assert_eq!(bot.protective_list_id, Some(999));
    bot.on_candle(&config(), &db, &buy_candle(), Some(Signal::Sell))
        .await
        .unwrap();
    assert_eq!(exchange.market_calls.load(Ordering::SeqCst), 1);
    assert_eq!(bot.tracked_quantity, Decimal::ZERO);
    assert!(
        db.trading_control("testnet", "BTCUSDT")
            .await
            .unwrap()
            .unwrap()
            .paused
    );
    db.set_paused("testnet", "BTCUSDT", false).await.unwrap();
    bot.on_candle(&config(), &db, &buy_candle(), Some(Signal::Buy))
        .await
        .unwrap();
    assert_eq!(exchange.market_calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn live_database_defaults_to_pause_and_retains_an_ambiguous_order_intent() {
    let directory = std::env::temp_dir().join(format!(
        "crux-live-{}-{}",
        std::process::id(),
        now_ms().unwrap()
    ));
    std::fs::create_dir(&directory).unwrap();
    let mut config = config();
    config.mode = ExecutionMode::Live;
    config.database_url = format!("sqlite://{}/live.db?mode=rwc", directory.display());
    config.live_api_key = Some("mock-live-key".into());
    config.live_secret_key = Some("mock-live-secret".into());
    config.live_budget = Some(100.into());
    let database = Database::connect_for(&config).await.unwrap();
    assert!(
        database
            .trading_control("live", &config.symbol)
            .await
            .unwrap()
            .unwrap()
            .paused
    );
    assert!(Database::connect(&config.database_url).await.is_err());

    let state = buy_exchange();
    let (base, server) = spawn_mock(state.clone()).await;
    let mut bot = trader(base, Decimal::ZERO, None);
    bot.client.mode = ExecutionMode::Live;
    bot.client.live_database = Some(database.clone());
    bot.reconcile(&config, &database).await.unwrap();
    assert_eq!(
        database
            .budget(&config.symbol)
            .await
            .unwrap()
            .unwrap()
            .capital,
        "100"
    );
    assert_eq!(bot.tracked_quantity, Decimal::ZERO);
    assert!(
        bot.client
            .market_buy(&config.symbol, 10.into(), &bot.rules)
            .await
            .is_err()
    );
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 0);

    database
        .set_paused("live", &config.symbol, false)
        .await
        .unwrap();
    // The mock replies with an unrelated order ID, simulating an ambiguous
    // response that cannot confirm the order we submitted.
    assert!(
        bot.client
            .market_buy(&config.symbol, 10.into(), &bot.rules)
            .await
            .is_err()
    );
    let pending: String = sqlx::query_scalar("SELECT client_id FROM live_market_intent")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert!(pending.starts_with("cruxLBUY"));
    assert!(
        bot.reconcile(&config, &database)
            .await
            .unwrap_err()
            .to_string()
            .contains("remains unconfirmed")
    );
    assert!(
        bot.client
            .market_buy(&config.symbol, 10.into(), &bot.rules)
            .await
            .is_err()
    );
    assert_eq!(state.market_calls.load(Ordering::SeqCst), 1);

    let reopened = Database::connect_for(&config).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT client_id FROM live_market_intent")
            .fetch_one(&reopened.pool)
            .await
            .unwrap(),
        pending
    );
    config.live_api_key = Some("different-key".into());
    assert!(Database::connect_for(&config).await.is_err());
    let old_url = format!("sqlite://{}/testnet.db?mode=rwc", directory.display());
    let old = Database::connect(&old_url).await.unwrap();
    config.database_url = old_url;
    assert!(Database::connect_for(&config).await.is_err());
    server.abort();
    reopened.pool.close().await;
    old.pool.close().await;
    database.pool.close().await;
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn simultaneous_btc_and_sol_entries_respect_shared_cash_and_isolate_fills() {
    let btc = buy_exchange();
    let mut sol = Arc::try_unwrap(buy_exchange()).ok().unwrap();
    sol.orders[0]["symbol"] = json!("SOLUSDT");
    sol.trades[0]["commissionAsset"] = json!("SOL");
    sol.account = json!({"balances":[{"asset":"SOL","free":"0.1","locked":"0"},{"asset":"USDT","free":"100","locked":"0"}]});
    let sol = Arc::new(sol);
    let (btc_url, bserver) = spawn_mock(btc.clone()).await;
    let (sol_url, sserver) = spawn_mock(sol.clone()).await;
    let mut b = trader(btc_url, Decimal::ZERO, None);
    let mut s = trader(sol_url, Decimal::ZERO, None);
    s.rules.base_asset = "SOL".into();
    let mut bc = config();
    bc.testnet_budget = Some(50.);
    bc.position_fraction = 0.2;
    bc.paired = true;
    let mut sc = bc.clone();
    sc.symbol = "SOLUSDT".into();
    let bd = Database::connect("sqlite::memory:").await.unwrap();
    let sd = Database::connect("sqlite::memory:").await.unwrap();
    for (db, c) in [(&bd, &bc), (&sd, &sc)] {
        db.initialize_budget(
            &c.symbol,
            50.into(),
            Decimal::ZERO,
            100.into(),
            Decimal::ZERO,
            1000,
        )
        .await
        .unwrap();
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    b.share_wallet(sd.clone(), sc.symbol.clone(), lock.clone());
    s.share_wallet(bd.clone(), bc.symbol.clone(), lock.clone());
    let mut snapshot = b.client.account().await.unwrap();
    snapshot
        .balances
        .insert("USDT".into(), (99.into(), Decimal::ZERO));
    assert_eq!(
        b.available_cash(&bc, &bd, &snapshot).await.unwrap(),
        Decimal::ZERO
    );
    assert_eq!(
        s.available_cash(&sc, &sd, &snapshot).await.unwrap(),
        Decimal::ZERO
    );
    let candle = buy_candle();
    let guard = lock.lock().await;
    let both = async {
        tokio::try_join!(
            b.on_candle(&bc, &bd, &candle, Some(Signal::Buy)),
            s.on_candle(&sc, &sd, &candle, Some(Signal::Buy))
        )
    };
    tokio::pin!(both);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut both)
            .await
            .is_err()
    );
    assert_eq!(
        btc.market_calls.load(Ordering::SeqCst) + sol.market_calls.load(Ordering::SeqCst),
        0
    );
    drop(guard);
    both.await.unwrap();
    for (db, symbol, mock) in [(&bd, "BTCUSDT", btc), (&sd, "SOLUSDT", sol)] {
        assert_eq!(mock.requested_quotes.lock().unwrap().as_slice(), ["10"]);
        assert_eq!(mock.oco_calls.load(Ordering::SeqCst), 1);
        let account = db.budget_balance(symbol).await.unwrap().unwrap();
        assert_eq!(account.cash, Decimal::from(40));
        assert_eq!(account.quantity, Decimal::new(1, 1));
        let state = db.load_trader_state().await.unwrap().unwrap();
        assert_eq!((state.stop, state.target), (Some(98.), Some(104.)));
        assert_eq!(
            db.recent_exchange_fills(10).await.unwrap()[0].symbol,
            symbol
        );
    }
    bserver.abort();
    sserver.abort();
}

#[tokio::test]
async fn migration_keeps_live_history_losses_and_halts_and_never_orders() {
    let dir = std::env::temp_dir().join(format!(
        "crux-migrate-{}-{}",
        std::process::id(),
        now_ms().unwrap()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mock = Arc::new(MockExchange::new(account_json("0", "198"), vec![], vec![]));
    let (base, server) = spawn_mock(mock.clone()).await;
    let mut c = config();
    c.mode = ExecutionMode::Live;
    c.rest_base = base;
    c.live_api_key = Some("mock".into());
    c.live_secret_key = Some("mock-secret".into());
    c.database_url = format!("sqlite://{}/btc.db?mode=rwc", dir.display());
    c.live_budget = Some(100.into());
    let db = Database::connect_for(&c).await.unwrap();
    db.initialize_budget(
        "BTCUSDT",
        100.into(),
        Decimal::ZERO,
        100.into(),
        Decimal::ZERO,
        1000,
    )
    .await
    .unwrap();
    db.record_budget_flow("BTCUSDT", 1, 1001, (-2).into(), Decimal::ZERO)
        .await
        .unwrap();
    db.record_trade(
        "BTCUSDT",
        &Trade {
            side: "SELL",
            price: 100.,
            quantity: 0.1,
            fee: 0.,
            timestamp: 1001,
            realized_pnl: -2.,
            reason: "prior exit",
        },
    )
    .await
    .unwrap();
    db.save_state(
        1001,
        TraderState {
            cash: 98.,
            position_quantity: None,
            entry_price: None,
            entry_fee: None,
            stop: None,
            target: None,
        },
        100.,
        98.,
    )
    .await
    .unwrap();
    db.observe_equity("live", "BTCUSDT", 110., 0.05, 1000)
        .await
        .unwrap();
    db.observe_equity("live", "BTCUSDT", 98., 0.05, 1001)
        .await
        .unwrap();
    sqlx::query("INSERT INTO testnet_replay VALUES('BTCUSDT',2,'0','0')")
        .execute(&db.pool)
        .await
        .unwrap();
    // The already-deployed version predates market_identity.
    sqlx::query("DROP TABLE market_identity")
        .execute(&db.pool)
        .await
        .unwrap();
    c.live_budget = Some(200.into());
    let markets = c.markets(Some("BTCUSDT,SOLUSDT")).unwrap();
    let mut wrong = markets.clone();
    wrong[0].live_trading_enabled = true;
    assert!(prepare_live_portfolio(&wrong).await.is_err());
    let mut wrong = markets.clone();
    for m in &mut wrong {
        m.live_budget = Some(150.into());
    }
    assert!(prepare_live_portfolio(&wrong).await.is_err());
    db.set_paused("live", "BTCUSDT", false).await.unwrap();
    assert!(prepare_live_portfolio(&markets).await.is_err());
    db.set_paused("live", "BTCUSDT", true).await.unwrap();
    let pending = db.begin_oco("BTCUSDT", "cruxL").await.unwrap();
    assert!(prepare_live_portfolio(&markets).await.is_err());
    db.finish_oco("BTCUSDT", &pending).await.unwrap();
    let lock = std::fs::File::open(markets[0].live_database_path().unwrap()).unwrap();
    lock.try_lock().unwrap();
    assert!(prepare_live_portfolio(&markets).await.is_err());
    drop(lock);
    assert!(!markets[1].live_database_path().unwrap().exists());
    prepare_live_portfolio(&markets).await.unwrap();
    assert!(prepare_live_portfolio(&markets).await.is_err());
    assert_eq!(mock.market_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mock.oco_calls.load(Ordering::SeqCst), 0);
    let btc = Database::connect_for(&markets[0]).await.unwrap();
    let sol = Database::connect_for(&markets[1]).await.unwrap();
    assert_eq!(
        btc.budget_balance("BTCUSDT").await.unwrap().unwrap().cash,
        Decimal::from(98)
    );
    assert_eq!(btc.recent_trades(10).await.unwrap()[0].realized_pnl, -2.);
    let state = btc
        .trading_control("live", "BTCUSDT")
        .await
        .unwrap()
        .unwrap();
    assert!(state.paused && state.drawdown_halted);
    assert!(
        sol.trading_control("live", "SOLUSDT")
            .await
            .unwrap()
            .unwrap()
            .paused
    );
    assert!(sol.budget("SOLUSDT").await.unwrap().is_none());
    for d in [db, btc, sol] {
        d.pool.close().await;
    }
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
