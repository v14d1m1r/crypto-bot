use std::{
    collections::HashMap,
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use reqwest::{Client, Method};
use rust_decimal::{Decimal, RoundingStrategy, prelude::ToPrimitive};
use serde::Deserialize;
use sha2::Sha256;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};
use url::form_urlencoded::Serializer;

use crate::{
    alerts::TelegramAlerter,
    binance::{self, Candle, StreamEnd},
    config::{Config, ExecutionMode},
    database::{Database, RiskStatusRow},
    strategy::{Signal, StrategyEngine},
    trader::TraderState,
};

mod replay;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerTime {
    server_time: i64,
}

#[derive(Debug, Deserialize)]
struct AveragePrice {
    price: String,
}

#[derive(Debug, Deserialize)]
struct ExchangeInfo {
    symbols: Vec<SymbolInfo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SymbolInfo {
    symbol: String,
    status: String,
    base_asset: String,
    quote_asset: String,
    quote_asset_precision: u32,
    filters: Vec<RawFilter>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFilter {
    filter_type: String,
    min_qty: Option<String>,
    max_qty: Option<String>,
    step_size: Option<String>,
    min_notional: Option<String>,
    tick_size: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AccountResponse {
    balances: Vec<Balance>,
}

#[derive(Debug, Deserialize)]
struct Balance {
    asset: String,
    free: String,
    locked: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderResponse {
    symbol: String,
    order_id: i64,
    client_order_id: String,
    #[serde(default = "negative_one")]
    order_list_id: i64,
    orig_qty: Option<String>,
    stop_price: Option<String>,
    status: String,
    side: String,
    executed_qty: String,
    cummulative_quote_qty: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountTrade {
    id: i64,
    order_id: i64,
    price: String,
    qty: String,
    quote_qty: String,
    commission: String,
    commission_asset: String,
    time: i64,
    is_buyer: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderListResponse {
    symbol: String,
    list_client_order_id: String,
    order_list_id: i64,
    transaction_time: i64,
    list_order_status: String,
    orders: Vec<OrderSummary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderSummary {
    order_id: i64,
    client_order_id: String,
}

#[derive(Debug)]
struct ProtectionRejected(String);

impl std::fmt::Display for ProtectionRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtectionRejected {}

#[derive(Debug, Deserialize)]
struct UserEnvelope {
    #[serde(default, deserialize_with = "execution_event")]
    event: Option<UserEvent>,
}

fn execution_event<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<UserEvent>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };
    match value.get("e").and_then(serde_json::Value::as_str) {
        Some("executionReport") => UserEvent::deserialize(&value).map(Some).map_err(|error| {
            let null_fields = ["s", "i", "c", "C", "S", "X", "z", "Z"]
                .into_iter()
                .filter(|field| value.get(field).is_some_and(serde_json::Value::is_null))
                .collect::<Vec<_>>();
            serde::de::Error::custom(format!(
                "execution report: {error}; null fields: {null_fields:?}"
            ))
        }),
        Some("eventStreamTerminated") => Err(serde::de::Error::custom(
            "Binance terminated the user-data subscription; reconnect required",
        )),
        Some(_) => Ok(None),
        None => Err(serde::de::Error::custom(
            "user-data event has no event type",
        )),
    }
}

fn nullable_client_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct UserEvent {
    #[serde(rename = "e")]
    event_type: String,
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "c", default, deserialize_with = "nullable_client_id")]
    client_order_id: String,
    #[serde(rename = "S")]
    side: String,
    #[serde(rename = "X")]
    status: String,
    #[serde(rename = "i")]
    order_id: i64,
    #[serde(rename = "z")]
    cumulative_quantity: String,
    #[serde(rename = "Z")]
    cumulative_quote: String,
    #[serde(rename = "C", default, deserialize_with = "nullable_client_id")]
    original_client_id: String,
}

#[derive(Debug, Deserialize)]
struct BinanceError {
    code: i64,
    msg: String,
}

#[derive(Clone)]
pub struct TestnetClient {
    mode: ExecutionMode,
    live_database: Option<Database>,
    http: Client,
    api_key: String,
    secret_key: String,
    rest_base: String,
    time_offset_ms: i64,
}

#[derive(Debug, Clone)]
pub struct SymbolRules {
    pub base_asset: String,
    pub quote_asset: String,
    quote_precision: u32,
    min_quantity: Decimal,
    max_quantity: Decimal,
    step_size: Decimal,
    min_notional: Decimal,
    tick_size: Decimal,
}

#[derive(Debug)]
pub struct AccountSnapshot {
    balances: HashMap<String, (Decimal, Decimal)>,
}

impl AccountSnapshot {
    fn free(&self, asset: &str) -> Decimal {
        self.balances
            .get(asset)
            .map(|balance| balance.0)
            .unwrap_or(Decimal::ZERO)
    }
    fn total(&self, asset: &str) -> Decimal {
        self.balances
            .get(asset)
            .map(|balance| balance.0 + balance.1)
            .unwrap_or(Decimal::ZERO)
    }
}

impl TestnetClient {
    pub async fn connect(config: &Config) -> Result<Self> {
        let (api_key, secret_key) = config.credentials()?;
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .build()?;
        let rest_base = config.rest_base.trim_end_matches('/').to_owned();
        let server: ServerTime = http
            .get(format!("{rest_base}/api/v3/time"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("invalid Binance Testnet server-time response")?;
        let local_time = now_ms()?;
        Ok(Self {
            mode: config.mode,
            live_database: None,
            http,
            api_key: api_key.into(),
            secret_key: secret_key.into(),
            rest_base,
            time_offset_ms: server.server_time - local_time,
        })
    }

    fn order_prefix(&self) -> &'static str {
        if self.mode == ExecutionMode::Live {
            "cruxL"
        } else {
            "crux"
        }
    }

    fn owns_order(&self, id: &str) -> bool {
        id.starts_with(self.order_prefix())
            && (self.mode == ExecutionMode::Live || !id.starts_with("cruxL"))
    }

    fn alert_mode(&self) -> &'static str {
        if self.mode == ExecutionMode::Live {
            "LIVE"
        } else {
            "TESTNET"
        }
    }

    fn environment(&self) -> &'static str {
        if self.mode == ExecutionMode::Live {
            "live"
        } else {
            "testnet"
        }
    }

    pub async fn symbol_rules(&self, symbol: &str) -> Result<SymbolRules> {
        let response: ExchangeInfo = self
            .http
            .get(format!("{}/api/v3/exchangeInfo", self.rest_base))
            .query(&[("symbol", symbol)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let info = response
            .symbols
            .into_iter()
            .next()
            .context("symbol missing from Testnet exchangeInfo")?;
        if info.symbol != symbol || info.status != "TRADING" {
            bail!("{symbol} is not available for Testnet trading");
        }
        let market = info
            .filters
            .iter()
            .find(|filter| filter.filter_type == "MARKET_LOT_SIZE");
        let lot = info
            .filters
            .iter()
            .find(|filter| filter.filter_type == "LOT_SIZE");
        let selected = market
            .filter(|filter| decimal_or_zero(filter.step_size.as_deref()) > Decimal::ZERO)
            .or(lot)
            .context("symbol has no usable market quantity filter")?;
        let min_notional = info
            .filters
            .iter()
            .find(|filter| filter.filter_type == "NOTIONAL" || filter.filter_type == "MIN_NOTIONAL")
            .and_then(|filter| filter.min_notional.as_deref())
            .map(Decimal::from_str)
            .transpose()?
            .unwrap_or(Decimal::ZERO);
        let tick_size = info
            .filters
            .iter()
            .find(|filter| filter.filter_type == "PRICE_FILTER")
            .and_then(|filter| filter.tick_size.as_deref())
            .map(Decimal::from_str)
            .transpose()?
            .context("symbol has no PRICE_FILTER tick size")?;
        Ok(SymbolRules {
            base_asset: info.base_asset,
            quote_asset: info.quote_asset,
            quote_precision: info.quote_asset_precision,
            min_quantity: parse_required(&selected.min_qty, "minQty")?,
            max_quantity: parse_required(&selected.max_qty, "maxQty")?,
            step_size: parse_required(&selected.step_size, "stepSize")?,
            min_notional,
            tick_size,
        })
    }

    pub async fn account(&self) -> Result<AccountSnapshot> {
        let response: AccountResponse = self
            .signed_json(
                Method::GET,
                "/api/v3/account",
                vec![("omitZeroBalances", "true".into())],
            )
            .await?;
        let balances = response
            .balances
            .into_iter()
            .map(|balance| {
                Ok((
                    balance.asset,
                    (
                        Decimal::from_str(&balance.free)?,
                        Decimal::from_str(&balance.locked)?,
                    ),
                ))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        Ok(AccountSnapshot { balances })
    }

    async fn current_price(&self, symbol: &str) -> Result<Decimal> {
        let response: AveragePrice = self
            .http
            .get(format!("{}/api/v3/avgPrice", self.rest_base))
            .query(&[("symbol", symbol)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(Decimal::from_str(&response.price)?)
    }

    pub async fn validate_market_buy(&self, config: &Config, rules: &SymbolRules) -> Result<()> {
        let quote = rules.round_quote(
            Decimal::from_f64_retain(config.max_order_quote)
                .context("invalid BOT_MAX_ORDER_QUOTE")?,
        );
        rules.validate_notional(quote)?;
        let _: serde_json::Value = self
            .signed_json(
                Method::POST,
                "/api/v3/order/test",
                vec![
                    ("symbol", config.symbol.clone()),
                    ("side", "BUY".into()),
                    ("type", "MARKET".into()),
                    ("quoteOrderQty", quote.normalize().to_string()),
                ],
            )
            .await?;
        Ok(())
    }

    async fn market_buy(
        &self,
        symbol: &str,
        quote: Decimal,
        rules: &SymbolRules,
    ) -> Result<OrderResponse> {
        rules.validate_notional(quote)?;
        self.place_market_order(
            symbol,
            "BUY",
            "quoteOrderQty",
            rules.round_quote(quote).normalize().to_string(),
        )
        .await
    }

    async fn market_sell(
        &self,
        symbol: &str,
        quantity: Decimal,
        rules: &SymbolRules,
    ) -> Result<OrderResponse> {
        let quantity = rules.round_quantity(quantity);
        rules.validate_quantity(quantity)?;
        self.place_market_order(symbol, "SELL", "quantity", quantity.normalize().to_string())
            .await
    }

    async fn place_market_order(
        &self,
        symbol: &str,
        side: &str,
        quantity_name: &str,
        quantity: String,
    ) -> Result<OrderResponse> {
        let client_id = if self.mode == ExecutionMode::Live {
            let db = self
                .live_database
                .as_ref()
                .context("live execution is not initialized")?;
            let control = if side == "BUY" {
                "SELECT ?, ? || lower(hex(randomblob(12))), ? WHERE EXISTS(SELECT 1 FROM trading_controls WHERE environment='live' AND symbol=? AND paused=0 AND drawdown_halted=0 AND equity IS NOT NULL)"
            } else {
                "SELECT ?, ? || lower(hex(randomblob(12))), ? WHERE ? IS NOT NULL"
            };
            sqlx::query_scalar::<_,String>(&format!("INSERT INTO live_market_intent(symbol,client_id,side) {control} RETURNING client_id"))
                .bind(symbol).bind(format!("{}{side}",self.order_prefix())).bind(side).bind(symbol)
                .fetch_optional(&db.pool).await?.context("live entry blocked by trading controls")?
        } else {
            format!(
                "crux{}{}",
                side.chars().next().unwrap_or('X'),
                self.timestamp()?
            )
        };
        let params = vec![
            ("symbol", symbol.into()),
            ("side", side.into()),
            ("type", "MARKET".into()),
            (quantity_name, quantity),
            ("newClientOrderId", client_id.clone()),
            ("newOrderRespType", "FULL".into()),
        ];
        let response = match self
            .signed_response(Method::POST, "/api/v3/order", params)
            .await
        {
            Ok(response) if response.status().is_success() => {
                response.json::<OrderResponse>().await?
            }
            Ok(response) if response.status().is_server_error() => {
                warn!(status = %response.status(), %client_id, "order response uncertain; querying by client order ID");
                self.query_order(symbol, &client_id).await?
            }
            Ok(response) => return Err(binance_error(response).await),
            Err(error) => {
                warn!(%error, %client_id, "order request failed; querying before any retry");
                self.query_order(symbol, &client_id)
                    .await
                    .context("order status remained unknown after request failure")?
            }
        };
        anyhow::ensure!(
            response.symbol == symbol
                && response.side == side
                && self.owns_order(&response.client_order_id)
                && (self.mode != ExecutionMode::Live || response.client_order_id == client_id),
            "market order {} still unresolved; reconnect to reconcile fills",
            response.order_id
        );
        anyhow::ensure!(
            !terminal_order(&response.status)
                || Decimal::from_str(&response.executed_qty)? > Decimal::ZERO,
            "market order has no executions; reconciling"
        );
        Ok(response)
    }

    async fn query_order(&self, symbol: &str, client_id: &str) -> Result<OrderResponse> {
        self.signed_json(
            Method::GET,
            "/api/v3/order",
            vec![
                ("symbol", symbol.into()),
                ("origClientOrderId", client_id.into()),
            ],
        )
        .await
    }

    async fn query_order_by_id(&self, symbol: &str, order_id: i64) -> Result<OrderResponse> {
        self.signed_json(
            Method::GET,
            "/api/v3/order",
            vec![("symbol", symbol.into()), ("orderId", order_id.to_string())],
        )
        .await
    }

    async fn open_orders(&self, symbol: &str) -> Result<Vec<OrderResponse>> {
        self.signed_json(
            Method::GET,
            "/api/v3/openOrders",
            vec![("symbol", symbol.into())],
        )
        .await
    }

    async fn recent_orders(&self, symbol: &str) -> Result<Vec<OrderResponse>> {
        self.signed_json(
            Method::GET,
            "/api/v3/allOrders",
            vec![("symbol", symbol.into()), ("limit", "100".into())],
        )
        .await
    }

    async fn account_trades_since(&self, symbol: &str, mut next: i64) -> Result<Vec<AccountTrade>> {
        let mut fills = Vec::new();
        loop {
            let params = vec![
                ("symbol", symbol.to_owned()),
                ("fromId", next.to_string()),
                ("limit", "1000".into()),
            ];
            let mut page: Vec<AccountTrade> = self
                .signed_json(Method::GET, "/api/v3/myTrades", params)
                .await?;
            let full = page.len() == 1000;
            page.sort_by_key(|fill| fill.id);
            for fill in page {
                anyhow::ensure!(fill.id >= next, "unexpected fill history page");
                next = fill.id.checked_add(1).context("trade ID overflow")?;
                fills.push(fill);
            }
            if !full {
                return Ok(fills);
            }
        }
    }

    async fn place_protection(
        &self,
        symbol: &str,
        client_id: &str,
        quantity: Decimal,
        stop: Decimal,
        take: Decimal,
        rules: &SymbolRules,
    ) -> Result<OrderListResponse> {
        let quantity = rules.round_quantity(quantity);
        rules.validate_quantity(quantity)?;
        let suffix = client_id
            .strip_prefix(&format!("{}O", self.order_prefix()))
            .context("invalid OCO client ID")?;
        let response = self
            .signed_response(
                Method::POST,
                "/api/v3/orderList/oco",
                vec![
                    ("symbol", symbol.into()),
                    ("side", "SELL".into()),
                    ("quantity", quantity.normalize().to_string()),
                    ("listClientOrderId", client_id.into()),
                    ("aboveType", "TAKE_PROFIT".into()),
                    ("aboveStopPrice", take.normalize().to_string()),
                    (
                        "aboveClientOrderId",
                        format!("{}T{suffix}", self.order_prefix()),
                    ),
                    ("belowType", "STOP_LOSS".into()),
                    ("belowStopPrice", stop.normalize().to_string()),
                    (
                        "belowClientOrderId",
                        format!("{}S{suffix}", self.order_prefix()),
                    ),
                    ("newOrderRespType", "RESULT".into()),
                ],
            )
            .await?;
        if response.status() == reqwest::StatusCode::BAD_REQUEST {
            let error: BinanceError = response.json().await?;
            // Duplicate client IDs can refer to an existing order.
            if matches!(error.code, -1013 | -2010)
                && !error.msg.to_lowercase().contains("duplicate")
            {
                return Err(ProtectionRejected(error.msg).into());
            }
            bail!("uncertain OCO response {}: {}", error.code, error.msg);
        }
        if !response.status().is_success() {
            return Err(binance_error(response).await);
        }
        Ok(response.json().await?)
    }

    async fn cancel_protection(&self, symbol: &str, order_list_id: i64) -> Result<()> {
        let _: serde_json::Value = self
            .signed_json(
                Method::DELETE,
                "/api/v3/orderList",
                vec![
                    ("symbol", symbol.into()),
                    ("orderListId", order_list_id.to_string()),
                ],
            )
            .await?;
        Ok(())
    }

    fn user_subscription(&self) -> Result<String> {
        let timestamp = self.timestamp()?;
        let query = format!(
            "apiKey={}&recvWindow=5000&timestamp={timestamp}",
            self.api_key
        );
        let signature = sign_query(&self.secret_key, &query)?;
        Ok(serde_json::json!({
            "id": format!("crux-sub-{timestamp}"),
            "method": "userDataStream.subscribe.signature",
            "params": { "apiKey": self.api_key, "recvWindow": 5000, "timestamp": timestamp, "signature": signature }
        }).to_string())
    }

    async fn signed_json<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        params: Vec<(&str, String)>,
    ) -> Result<T> {
        let response = self.signed_response(method, path, params).await?;
        if !response.status().is_success() {
            return Err(binance_error(response).await);
        }
        response
            .json()
            .await
            .context("invalid signed Binance Testnet response")
    }

    async fn signed_response(
        &self,
        method: Method,
        path: &str,
        mut params: Vec<(&str, String)>,
    ) -> Result<reqwest::Response> {
        params.push(("recvWindow", "5000".into()));
        params.push(("timestamp", self.timestamp()?.to_string()));
        let mut serializer = Serializer::new(String::new());
        for (key, value) in &params {
            serializer.append_pair(key, value);
        }
        let query = serializer.finish();
        let signature = sign_query(&self.secret_key, &query)?;
        let url = format!(
            "{}{}?{}&signature={}",
            self.rest_base, path, query, signature
        );
        Ok(self
            .http
            .request(method, url)
            .header("X-MBX-APIKEY", &self.api_key)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?)
    }

    fn timestamp(&self) -> Result<i64> {
        Ok(now_ms()? + self.time_offset_ms)
    }
}

impl SymbolRules {
    fn triggers(
        &self,
        entry: Decimal,
        stop_loss: f64,
        take_profit: f64,
    ) -> Result<(Decimal, Decimal)> {
        let stop = self.price_down(
            entry
                * (Decimal::ONE
                    - Decimal::from_str(&stop_loss.to_string()).context("invalid stop loss")?),
        );
        let take = self.price_up(
            entry
                * (Decimal::ONE
                    + Decimal::from_str(&take_profit.to_string())
                        .context("invalid take profit")?),
        );
        Ok((stop, take))
    }

    // Test the rounded, sellable quantity rather than the raw wallet balance.
    // Dust stays in accounting but cannot support an exchange order yet.
    fn is_dust(&self, quantity: Decimal, price: Decimal) -> bool {
        let quantity = self.round_quantity(quantity);
        quantity <= Decimal::ZERO
            || quantity < self.min_quantity
            || quantity * price < self.min_notional
    }

    fn round_quantity(&self, quantity: Decimal) -> Decimal {
        if self.step_size.is_zero() {
            return quantity;
        }
        (quantity / self.step_size).floor() * self.step_size
    }
    fn round_quote(&self, quote: Decimal) -> Decimal {
        quote.round_dp_with_strategy(self.quote_precision, RoundingStrategy::ToZero)
    }
    fn validate_quantity(&self, quantity: Decimal) -> Result<()> {
        if quantity < self.min_quantity || quantity > self.max_quantity {
            bail!(
                "quantity {quantity} violates Testnet market limits {}..={}",
                self.min_quantity,
                self.max_quantity
            );
        }
        Ok(())
    }
    fn validate_notional(&self, quote: Decimal) -> Result<()> {
        if quote < self.min_notional {
            bail!(
                "order value {quote} {} is below Testnet minimum {}",
                self.quote_asset,
                self.min_notional
            );
        }
        Ok(())
    }
    fn price_down(&self, price: Decimal) -> Decimal {
        (price / self.tick_size).floor() * self.tick_size
    }
    fn price_up(&self, price: Decimal) -> Decimal {
        (price / self.tick_size).ceil() * self.tick_size
    }
}

#[derive(PartialEq)]
enum ProtectionState {
    Settled,
    RecheckAfterCancel,
}

#[derive(Clone)]
struct SharedWallet {
    peer: Database,
    symbol: String,
    entries: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl SharedWallet {
    async fn reserve(&self) -> Result<Decimal> {
        let cash = self
            .peer
            .budget_balance(&self.symbol)
            .await?
            .context("other market has no initialized allocation")?
            .cash;
        Ok(cash.max(Decimal::ZERO))
    }
}

pub struct TestnetTrader {
    wallet: Option<SharedWallet>,
    client: TestnetClient,
    rules: SymbolRules,
    tracked_quantity: Decimal,
    entry_price: Option<Decimal>,
    protective_list_id: Option<i64>,
    triggers: Option<(f64, f64)>,
    alerts: TelegramAlerter,
    last_risk_alert: Option<(i64, String)>,
    last_reconnect_alert_ms: Option<i64>,
    connection_warning_active: bool,
    working_market_order: bool,
}

impl TestnetTrader {
    pub fn share_wallet(
        &mut self,
        peer: Database,
        symbol: String,
        entries: std::sync::Arc<tokio::sync::Mutex<()>>,
    ) {
        self.wallet = Some(SharedWallet {
            peer,
            symbol,
            entries,
        });
    }

    pub async fn verify_funding(&self, markets: &[(Database, Config)]) -> Result<()> {
        let mut required = Decimal::ZERO;
        for (db, c) in markets {
            let balance = db
                .budget_balance(&c.symbol)
                .await?
                .context("missing portfolio budget")?;
            required += balance.cash.max(Decimal::ZERO);
        }
        anyhow::ensure!(
            self.client.account().await?.free("USDT") >= required,
            "exchange free USDT cannot cover both recorded cash balances ({required}); reconcile account funding"
        );
        Ok(())
    }

    async fn available_cash(
        &self,
        config: &Config,
        database: &Database,
        account: &AccountSnapshot,
    ) -> Result<Decimal> {
        let cash = self.portfolio_cash(config, database, account).await?;
        let free = account.free(&self.rules.quote_asset);
        if let Some(wallet) = &self.wallet {
            let reserved = wallet.reserve().await?;
            if free < reserved + cash.max(Decimal::ZERO) {
                warn!(symbol=%config.symbol, %free, %reserved, "insufficient wallet backing for both allocations; skipping buy");
                return Ok(Decimal::ZERO);
            }
        } else {
            anyhow::ensure!(!config.paired, "paired entry missing wallet guard");
        }
        Ok(cash.min(free).max(Decimal::ZERO))
    }

    async fn refresh_risk(
        &mut self,
        config: &Config,
        database: &Database,
        timestamp: i64,
    ) -> Result<RiskStatusRow> {
        let mut risk = database
            .evaluate_risk(
                self.client.environment(),
                &config.symbol,
                timestamp,
                config.limits(),
            )
            .await?;
        let control = database
            .trading_control(self.client.environment(), &config.symbol)
            .await?
            .context("equity control unavailable")?;
        if let Some(reason) = control.entry_block() {
            risk.halted = true;
            risk.reason = Some(reason.to_owned());
        }
        if risk.halted {
            let reason = risk.reason.as_deref().unwrap_or("risk limit reached");
            let key = (risk.utc_day_start, reason.to_owned());
            if self.last_risk_alert.as_ref() != Some(&key) {
                warn!(
                    reason,
                    daily_realized_pnl = risk.daily_realized_pnl,
                    entries_today = risk.entries_today,
                    consecutive_losses = risk.consecutive_losses,
                    "Spot risk circuit breaker is active; new buys are disabled"
                );
                self.alerts.notify(format!(
                    "CRUX {} RISK HALT {}\n{}\nDaily PnL: {:.8}\nEntries: {}\nConsecutive losses: {}",
                    self.client.alert_mode(),
                    config.symbol, reason,
                    risk.daily_realized_pnl,
                    risk.entries_today,
                    risk.consecutive_losses
                ));
                self.last_risk_alert = Some(key);
            }
        } else {
            self.last_risk_alert = None;
        }
        Ok(risk)
    }

    pub async fn initialize(config: &Config, database: &Database) -> Result<Self> {
        let mut client = TestnetClient::connect(config).await?;
        if config.mode == ExecutionMode::Live {
            anyhow::ensure!(
                config.live_trading_enabled,
                "live trading has not been explicitly enabled"
            );
            client.live_database = Some(database.clone());
        }
        let rules = client.symbol_rules(&config.symbol).await?;
        anyhow::ensure!(
            !config.paired || rules.quote_asset == "USDT",
            "portfolio requires USDT markets"
        );
        let saved = database.load_trader_state().await?;
        let saved_quantity = saved
            .and_then(|state| state.position_quantity)
            .and_then(Decimal::from_f64_retain)
            .unwrap_or(Decimal::ZERO);
        let entry_price = if saved_quantity > Decimal::ZERO {
            saved
                .and_then(|state| state.entry_price)
                .and_then(Decimal::from_f64_retain)
        } else {
            None
        };
        let mut trader = Self {
            client,
            rules,
            tracked_quantity: saved_quantity,
            entry_price,
            protective_list_id: None,
            triggers: None,
            alerts: TelegramAlerter::from_config(config),
            last_risk_alert: None,
            last_reconnect_alert_ms: None,
            connection_warning_active: false,
            working_market_order: false,
            wallet: None,
        };
        trader.reconcile(config, database).await?;
        Ok(trader)
    }

    /// Refresh local execution state from Binance before processing more signals.
    ///
    /// This is deliberately called after every user-data subscription, not only
    /// during process startup, because order events can be missed while either
    /// WebSocket is disconnected.
    async fn reconcile(&mut self, config: &Config, database: &Database) -> Result<()> {
        self.reconcile_event(config, database, None).await
    }

    async fn reconcile_event(
        &mut self,
        config: &Config,
        database: &Database,
        event: Option<&UserEvent>,
    ) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO testnet_reconciling VALUES(?)")
            .bind(&config.symbol)
            .execute(&database.pool)
            .await?;
        // Reread executions after a confirmed resize cancellation. A leg can
        // fill between the first snapshot and Binance processing the cancel.
        for _ in 0..2 {
            if self.reconcile_snapshot(config, database, event).await? == ProtectionState::Settled {
                return Ok(());
            }
        }
        bail!("protection is still changing; trading suspended")
    }

    async fn reconcile_snapshot(
        &mut self,
        config: &Config,
        database: &Database,
        event: Option<&UserEvent>,
    ) -> Result<ProtectionState> {
        if let Some(budget) = database.budget(&config.symbol).await? {
            let setting = config.budget_variable();
            let configured = config.budget_capital()?.with_context(|| {
                format!("restore {setting}: this database already has a persistent budget")
            })?;
            if configured != Decimal::from_str(&budget.capital)? {
                bail!(
                    "restore {setting}={}: changing the setting cannot reset an existing budget",
                    budget.capital
                );
            }
        }
        // A POST or a local commit may have lost its reply. Resolve the original
        // list before treating an empty open-orders snapshot as permission to trade.
        let pending = if let Some(id) = database.pending_oco(&config.symbol).await? {
            let list: OrderListResponse = self
                .client
                .signed_json(
                    Method::GET,
                    "/api/v3/orderList",
                    vec![("origClientOrderId", id.clone())],
                )
                .await
                .with_context(|| format!("cannot verify pending OCO {id}; trading suspended"))?;
            anyhow::ensure!(
                list.symbol == config.symbol && list.list_client_order_id == id,
                "mismatched response for pending OCO {id}"
            );
            Some((id, list))
        } else {
            None
        };
        let mut recent_orders = self.client.recent_orders(&config.symbol).await?;
        let market_intent: Option<(String, String)> = if config.mode == ExecutionMode::Live {
            sqlx::query_as("SELECT client_id,side FROM live_market_intent WHERE symbol=?")
                .bind(&config.symbol)
                .fetch_optional(&database.pool)
                .await?
        } else {
            None
        };
        if let Some((id, side)) = &market_intent {
            let order = self
                .client
                .query_order(&config.symbol, id)
                .await
                .with_context(|| {
                    format!("live market order {id} remains unconfirmed; trading suspended")
                })?;
            anyhow::ensure!(
                order.symbol == config.symbol
                    && order.side == *side
                    && order.client_order_id == *id,
                "live market order identity mismatch"
            );
            recent_orders.retain(|item| item.order_id != order.order_id);
            recent_orders.push(order);
        }
        if let Some(event) = event {
            let mut order = self
                .client
                .query_order_by_id(&config.symbol, event.order_id)
                .await?;
            if !self.client.owns_order(&order.client_order_id)
                && self.client.owns_order(&event.original_client_id)
            {
                order.client_order_id.clone_from(&event.original_client_id);
            }
            anyhow::ensure!(
                order.symbol == config.symbol
                    && order.order_id == event.order_id
                    && self.client.owns_order(&order.client_order_id)
                    && order.side == event.side
                    && Decimal::from_str(&order.executed_qty)?
                        >= Decimal::from_str(&event.cumulative_quantity)?
                    && (Decimal::from_str(&order.cummulative_quote_qty)? < Decimal::ZERO
                        || Decimal::from_str(&order.cummulative_quote_qty)?
                            >= Decimal::from_str(&event.cumulative_quote)?)
                    && (!terminal_order(&event.status) || terminal_order(&order.status)),
                "execution history has not caught up to order {}",
                event.order_id
            );
            recent_orders.retain(|item| item.order_id != order.order_id);
            recent_orders.push(order);
        }
        if let Some((id, list)) = &pending {
            match list.list_order_status.as_str() {
                "EXECUTING" => {}
                "ALL_DONE" => {
                    anyhow::ensure!(list.orders.len() == 2, "incomplete pending OCO {id}");
                    for leg in &list.orders {
                        if !recent_orders.iter().any(|o| o.order_id == leg.order_id) {
                            recent_orders.push(
                                self.client
                                    .query_order_by_id(&config.symbol, leg.order_id)
                                    .await?,
                            );
                        }
                        anyhow::ensure!(
                            recent_orders.iter().any(|o| o.order_id == leg.order_id
                                && o.order_list_id == list.order_list_id
                                && o.client_order_id == leg.client_order_id
                                && terminal_order(&o.status)),
                            "missing terminal leg for OCO {id}"
                        );
                    }
                }
                status => bail!("unresolved status {status} for OCO {id}; trading suspended"),
            }
        }
        self.replay_fills(database, &config.symbol, &mut recent_orders, None)
            .await?;
        let account = self
            .client
            .account()
            .await
            .context("could not verify account after fill replay")?;
        for order in &recent_orders {
            if self.client.owns_order(&order.client_order_id) {
                database
                    .record_exchange_order(
                        self.client.environment(),
                        &config.symbol,
                        order.order_id,
                        &order.client_order_id,
                        &order.side,
                        &order.status,
                        decimal_f64(Decimal::from_str(&order.executed_qty)?)?,
                        decimal_f64(Decimal::from_str(&order.cummulative_quote_qty)?)?,
                        now_ms()?,
                    )
                    .await?;
            }
        }
        if let Some((id, _)) = market_intent {
            self.finish_live_market(database, &config.symbol, &id)
                .await?;
        }
        let open = self.client.open_orders(&config.symbol).await?;
        if config.mode == ExecutionMode::Live {
            anyhow::ensure!(
                !open
                    .iter()
                    .any(|o| !self.client.owns_order(&o.client_order_id)),
                "live account has open orders from outside this bot for the configured symbol"
            );
            if database.budget(&config.symbol).await?.is_none() {
                anyhow::ensure!(
                    open.is_empty()
                        && self.tracked_quantity.is_zero()
                        && !recent_orders
                            .iter()
                            .any(|o| self.client.owns_order(&o.client_order_id)),
                    "fresh live database requires a clean bot order history"
                );
            }
        }
        let standalone = open.iter().chain(recent_orders.iter()).find(|order| {
            self.client.owns_order(&order.client_order_id)
                && order.order_list_id < 0
                && !terminal_order(&order.status)
        });
        let protective = open.iter().find(|order| {
            self.client.owns_order(&order.client_order_id) && order.order_list_id >= 0
        });
        self.protective_list_id = protective.map(|order| order.order_list_id);
        let trigger = |leg: char| {
            open.iter()
                .find(|o| {
                    Some(o.order_list_id) == self.protective_list_id
                        && o.client_order_id
                            .strip_prefix(self.client.order_prefix())
                            .is_some_and(|id| id.starts_with(leg))
                })
                .and_then(|o| o.stop_price.as_ref()?.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.)
        };
        self.triggers = trigger('S').zip(trigger('T'));

        if let Some((id, list)) = pending {
            if list.list_order_status == "EXECUTING"
                && self.protective_list_id != Some(list.order_list_id)
            {
                bail!("pending OCO {id} is executing but its open order is unconfirmed");
            }
            database.finish_oco(&config.symbol, &id).await?;
        }

        // Replay durable, deduplicated fills so a crash between an exchange fill
        // and saving bot_state cannot lose a budget purchase or credit it twice.
        if let Some(balance) = database.budget_balance(&config.symbol).await? {
            self.tracked_quantity = balance.quantity;
            self.entry_price = if balance.quantity > Decimal::ZERO {
                Some(balance.cost / balance.quantity)
            } else {
                None
            };
        }
        let previous_quantity = self.tracked_quantity;
        self.tracked_quantity = self
            .tracked_quantity
            .min(account.total(&self.rules.base_asset));
        if self.tracked_quantity.is_zero() {
            self.tracked_quantity = Decimal::ZERO;
            self.entry_price = None;
            self.protective_list_id = None;
        }
        if previous_quantity != self.tracked_quantity {
            anyhow::ensure!(
                config.mode != ExecutionMode::Live,
                "live exchange balance below tracked position; trading suspended"
            );
            // Old Testnet databases can contain a pre-reset position with no
            // surviving fills. Only adjust that unverified opening snapshot.
            let corrected = sqlx::query(
                "UPDATE testnet_replay SET quantity=?,cost=? WHERE symbol=? AND next_id=0",
            )
            .bind(self.tracked_quantity.to_string())
            .bind((self.tracked_quantity * self.entry_price.unwrap_or_default()).to_string())
            .bind(&config.symbol)
            .execute(&database.pool)
            .await?;
            anyhow::ensure!(
                corrected.rows_affected() == 1,
                "exchange balance below replayed position; trading suspended"
            );
            warn!(previous = %previous_quantity, reconciled = %self.tracked_quantity,
                "adjusted legacy opening position to Testnet balance");
        }
        let price = self.client.current_price(&config.symbol).await?;
        if let Some(capital) = config.budget_capital()? {
            if database.budget(&config.symbol).await?.is_none()
                && capital - self.tracked_quantity * price > account.free(&self.rules.quote_asset)
            {
                bail!(
                    "account has insufficient available cash to fund {}",
                    config.budget_variable()
                );
            }
            database
                .initialize_budget(
                    &config.symbol,
                    capital,
                    self.tracked_quantity,
                    price,
                    self.entry_price.unwrap_or(price),
                    self.client.timestamp()?,
                )
                .await?;
        }
        let cash = self.portfolio_cash(config, database, &account).await?;
        let equity = cash + self.tracked_quantity * price;
        let timestamp = now_ms()?;
        database
            .save_state(
                timestamp,
                TraderState {
                    entry_fee: None,
                    stop: self.triggers.map(|x| x.0),
                    target: self.triggers.map(|x| x.1),
                    cash: decimal_f64(cash)?,
                    position_quantity: if self.tracked_quantity.is_zero() {
                        None
                    } else {
                        Some(decimal_f64(self.tracked_quantity)?)
                    },
                    entry_price: self.entry_price.map(decimal_f64).transpose()?,
                },
                decimal_f64(price)?,
                decimal_f64(equity)?,
            )
            .await?;
        database
            .observe_equity(
                self.client.environment(),
                &config.symbol,
                decimal_f64(equity)?,
                config.max_drawdown,
                timestamp,
            )
            .await?;
        self.refresh_risk(config, database, timestamp).await?;
        // A working market sell can still debit the remainder. Wait for its
        // final fills before locking that quantity in a new protective list.
        self.working_market_order = standalone.is_some();
        if standalone.is_some_and(|order| order.side == "SELL") {
            return Ok(ProtectionState::Settled);
        }
        if let Some(leg) = protective
            && let Some(original) = &leg.orig_qty
        {
            let remaining = Decimal::from_str(original)? - Decimal::from_str(&leg.executed_qty)?;
            if remaining != self.rules.round_quantity(self.tracked_quantity) {
                self.cancel_protection(config, database).await?;
                return Ok(ProtectionState::RecheckAfterCancel);
            }
        }
        if self.tracked_quantity > Decimal::ZERO
            && self.protective_list_id.is_none()
            && self.rules.is_dust(self.tracked_quantity, price)
        {
            warn!(quantity = %self.tracked_quantity, %price,
                min_notional = %self.rules.min_notional,
                "retaining Spot dust in accounting; too small for protection or sale");
        } else if self.tracked_quantity > Decimal::ZERO
            && self.protective_list_id.is_none()
            && let Err(error) = self.install_protection(config, database).await
        {
            if !error.is::<ProtectionRejected>() || self.working_market_order {
                return Err(
                    error.context("tracked Testnet position has no exchange-hosted protection")
                );
            }
            self.flatten_unprotected(config, database, &error.to_string())
                .await?;
            return Ok(ProtectionState::RecheckAfterCancel);
        }

        if self.working_market_order {
            return Ok(ProtectionState::Settled);
        }
        sqlx::query("DELETE FROM testnet_reconciling WHERE symbol=?")
            .bind(&config.symbol)
            .execute(&database.pool)
            .await?;
        info!(mode = %config.mode, base = %self.rules.base_asset, quote = %self.rules.quote_asset,
            quote_free = %cash, base_total = %account.total(&self.rules.base_asset),
            tracked_quantity = %self.tracked_quantity, protective_list_id = ?self.protective_list_id,
            "Binance Spot state reconciled");
        Ok(ProtectionState::Settled)
    }

    pub async fn send_alert(&self, text: &str) {
        if self.alerts.enabled()
            && let Err(error) = self.alerts.send(text).await
        {
            warn!(%error, "Telegram lifecycle alert delivery failed");
        }
    }

    pub async fn flush_alerts(&self) {
        self.alerts.flush().await;
    }

    pub fn notify_reconnect(&mut self, text: impl Into<String>) {
        self.connection_warning_active = true;
        let timestamp = now_ms().unwrap_or_default();
        if self
            .last_reconnect_alert_ms
            .is_none_or(|last| timestamp - last >= 300_000)
        {
            self.alerts.notify(text);
            self.last_reconnect_alert_ms = Some(timestamp);
        }
    }

    pub fn notify_recovered(&mut self) {
        if self.connection_warning_active {
            self.alerts.notify(format!(
                "CRUX {} CONNECTION RECOVERED\nMarket and user-data streams reconciled.",
                self.client.alert_mode()
            ));
            self.connection_warning_active = false;
        }
    }

    async fn portfolio_cash(
        &self,
        config: &Config,
        database: &Database,
        account: &AccountSnapshot,
    ) -> Result<Decimal> {
        Ok(match database.budget_balance(&config.symbol).await? {
            Some(balance) => balance.cash,
            None => account.free(&self.rules.quote_asset),
        })
    }

    async fn settle_market_execution(
        &mut self,
        config: &Config,
        database: &Database,
        order: OrderResponse,
        reason: &'static str,
    ) -> Result<()> {
        let working = !terminal_order(&order.status);
        let selling = order.side == "SELL";
        self.persist_market_execution(config, database, order, reason)
            .await?;
        if working {
            self.working_market_order = true;
            self.reconcile(config, database).await?;
        } else if selling && !self.tracked_quantity.is_zero() {
            self.reconcile(config, database).await?;
        }
        Ok(())
    }

    async fn persist_market_execution(
        &mut self,
        config: &Config,
        database: &Database,
        order: OrderResponse,
        reason: &'static str,
    ) -> Result<()> {
        let id = order.order_id;
        let mut orders = vec![order];
        self.replay_fills(database, &config.symbol, &mut orders, Some((id, reason)))
            .await?;
        let order = &orders[0];
        database
            .record_exchange_order(
                self.client.environment(),
                &config.symbol,
                id,
                &order.client_order_id,
                &order.side,
                &order.status,
                decimal_f64(Decimal::from_str(&order.executed_qty)?)?,
                decimal_f64(Decimal::from_str(&order.cummulative_quote_qty)?)?,
                now_ms()?,
            )
            .await?;
        if config.mode == ExecutionMode::Live {
            self.finish_live_market(database, &config.symbol, &order.client_order_id)
                .await?;
        }
        Ok(())
    }

    async fn finish_live_market(&self, database: &Database, symbol: &str, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM live_market_intent WHERE symbol=? AND client_id=?")
            .bind(symbol)
            .bind(id)
            .execute(&database.pool)
            .await?;
        Ok(())
    }

    async fn flatten_unprotected(
        &mut self,
        config: &Config,
        database: &Database,
        reason: &str,
    ) -> Result<()> {
        // Only callers with an explicit exchange rejection reach this path.
        // Recheck open orders and free base immediately before submitting a sell.
        let open = self.client.open_orders(&config.symbol).await?;
        anyhow::ensure!(
            !open
                .iter()
                .any(|order| self.client.owns_order(&order.client_order_id)),
            "orders appeared after protection rejection; reconcile before selling"
        );
        let account = self.client.account().await?;
        let quantity = self.rules.round_quantity(
            self.tracked_quantity
                .min(account.free(&self.rules.base_asset)),
        );
        self.rules.validate_quantity(quantity)?;
        self.alerts.notify(format!("CRUX {} CRITICAL\nProtection rejected: {reason}\nClosing tracked quantity {quantity} for {}.",self.client.alert_mode(),config.symbol));
        let exit = self
            .client
            .market_sell(&config.symbol, quantity, &self.rules)
            .await?;
        self.persist_market_execution(config, database, exit, "protection failure")
            .await?;
        Ok(())
    }

    pub async fn validate(config: &Config) -> Result<()> {
        let client = TestnetClient::connect(config).await?;
        let rules = client.symbol_rules(&config.symbol).await?;
        let account = client.account().await?;
        client.validate_market_buy(config, &rules).await?;
        info!(symbol = %config.symbol, quote_free = %account.free(&rules.quote_asset),
            base_free = %account.free(&rules.base_asset), "credentials, account, filters, and test order validated");
        Ok(())
    }

    pub async fn manual(config: &Config, side: Signal) -> Result<()> {
        anyhow::ensure!(
            config.mode == ExecutionMode::Testnet,
            "manual orders require Testnet mode"
        );
        if std::env::var("BOT_MANUAL_CONFIRM").as_deref() != Ok("TESTNET_ONLY") {
            bail!("manual Testnet orders require BOT_MANUAL_CONFIRM=TESTNET_ONLY");
        }
        let database = Database::connect_for(config).await?;
        let mut trader = Self::initialize(config, &database).await?;
        if side == Signal::Buy && !trader.tracked_quantity.is_zero() {
            bail!("manual buy refused because a tracked position already exists");
        }
        if side == Signal::Sell && trader.tracked_quantity.is_zero() {
            bail!("manual sell refused because there is no tracked position");
        }
        anyhow::ensure!(
            !trader.working_market_order,
            "manual order refused while an existing order is working"
        );
        let price = trader.client.current_price(&config.symbol).await?;
        let candle = Candle {
            close_time: now_ms()?,
            close: decimal_f64(price)?,
            open: decimal_f64(price)?,
            high: decimal_f64(price)?,
            low: decimal_f64(price)?,
            volume: 0.0,
        };
        let mut execution_config = config.clone();
        if config.strategy == crate::strategy::Variant::D && side == Signal::Buy {
            let history = binance::fetch_candles(config, config.warmup() + 2).await?;
            let mut engine = StrategyEngine::new(config)?;
            engine.seed(&history);
            let plan = crate::risk::RiskManager::plan(
                1.0,
                1.0,
                config.risk_per_trade,
                candle.close,
                engine.atr().context("ATR unavailable")?,
                config.fee_rate,
            )
            .context("invalid ATR trade levels")?;
            execution_config.stop_loss = (candle.close - plan.stop_loss) / candle.close;
            execution_config.take_profit = (plan.take_profit - candle.close) / candle.close;
        }
        let result = trader
            .on_candle(&execution_config, &database, &candle, Some(side))
            .await;
        trader.flush_alerts().await;
        result
    }

    async fn install_protection(&mut self, config: &Config, database: &Database) -> Result<()> {
        let reference_price = self
            .protection_reference_price(database, &config.symbol)
            .await?
            .context("cannot protect a position without a reference price")?;
        let (stop_loss, take_profit) = database
            .protection_risk(&config.symbol)
            .await?
            .unwrap_or((config.stop_loss, config.take_profit));
        self.rules
            .validate_quantity(self.rules.round_quantity(self.tracked_quantity))?;
        let (stop, take) = self
            .rules
            .triggers(reference_price, stop_loss, take_profit)?;
        let id = database
            .begin_oco(&config.symbol, self.client.order_prefix())
            .await?;
        let placement = self
            .client
            .place_protection(
                &config.symbol,
                &id,
                self.tracked_quantity,
                stop,
                take,
                &self.rules,
            )
            .await;
        let list = match placement {
            Ok(list)
                if list.symbol == config.symbol
                    && list.list_client_order_id == id
                    && list.orders.len() == 2
                    && list.list_order_status == "EXECUTING" =>
            {
                list
            }
            Ok(_) => bail!("OCO {id} already changed status; reconcile before trading"),
            Err(error) if error.is::<ProtectionRejected>() => {
                database.finish_oco(&config.symbol, &id).await?;
                return Err(error);
            }
            Err(error) => return Err(error.context(format!("outcome unknown for OCO {id}"))),
        };
        for order in &list.orders {
            database
                .record_exchange_order(
                    self.client.environment(),
                    &config.symbol,
                    order.order_id,
                    &order.client_order_id,
                    "SELL",
                    &list.list_order_status,
                    0.0,
                    0.0,
                    list.transaction_time,
                )
                .await?;
        }
        database.finish_oco(&config.symbol, &id).await?;
        self.protective_list_id = Some(list.order_list_id);
        self.triggers = Some((decimal_f64(stop)?, decimal_f64(take)?));
        database.record_triggers(self.triggers).await?;
        info!(
            order_list_id = list.order_list_id,
            %reference_price,
            "exchange-hosted Testnet stop-loss/take-profit installed"
        );
        self.alerts.notify(format!(
            "CRUX {} OCO INSTALLED {}\nOrder list: {}\nQuantity: {}\nProtection reference: {}",
            self.client.alert_mode(),
            config.symbol,
            list.order_list_id,
            self.tracked_quantity,
            reference_price
        ));
        Ok(())
    }

    async fn cancel_protection(&mut self, config: &Config, database: &Database) -> Result<()> {
        if let Some(order_list_id) = self.protective_list_id.take() {
            self.client
                .cancel_protection(&config.symbol, order_list_id)
                .await?;
            self.triggers = None;
            database.record_triggers(None).await?;
            info!(
                order_list_id,
                "protective order list canceled before strategy exit"
            );
        }
        Ok(())
    }

    async fn on_candle(
        &mut self,
        config: &Config,
        database: &Database,
        candle: &Candle,
        signal: Option<Signal>,
    ) -> Result<()> {
        if self.working_market_order {
            self.reconcile(config, database).await?;
            database
                .record_candle(&config.symbol, &config.interval, candle)
                .await?;
            return Ok(());
        }
        let price = Decimal::from_f64_retain(candle.close).context("invalid candle price")?;
        if !config.candle_is_stale(candle.close_time, now_ms()?) {
            let account = self.client.account().await?;
            let cash = self.portfolio_cash(config, database, &account).await?;
            database
                .observe_equity(
                    self.client.environment(),
                    &config.symbol,
                    decimal_f64(cash + self.tracked_quantity * price)?,
                    config.max_drawdown,
                    candle.close_time,
                )
                .await?;
        }
        let dust = self.rules.is_dust(self.tracked_quantity, price);
        // A retained residual may become tradable after a price rise.
        if self.tracked_quantity > Decimal::ZERO && !dust && self.protective_list_id.is_none() {
            self.install_protection(config, database).await?;
        }
        let stale_entry = config.candle_is_stale(candle.close_time, now_ms()?);
        // Tradable positions have exchange-hosted stops and targets at this point.
        let exit_reason =
            (self.entry_price.is_some() && signal == Some(Signal::Sell)).then_some("EMA crossover");
        // Serialize buys through settlement. Never make a sell wait for the other market.
        let wallet = self.wallet.clone();
        let _entry_guard = match (&wallet, signal) {
            (Some(w), Some(Signal::Buy)) if dust => Some(w.entries.lock().await),
            _ => None,
        };
        let order_and_reason = if dust
            && self.protective_list_id.is_none()
            && signal == Some(Signal::Buy)
        {
            if stale_entry {
                warn!(
                    close_time = candle.close_time,
                    stale_after_seconds = config.stale_data_seconds,
                    "stale Testnet candle cannot open a new position"
                );
                None
            } else {
                let risk = self.refresh_risk(config, database, now_ms()?).await?;
                if risk.halted {
                    info!(
                        reason = risk.reason.as_deref().unwrap_or("risk limit reached"),
                        "Spot buy signal blocked by risk circuit breaker"
                    );
                    None
                } else {
                    let account = self.client.account().await?;
                    let fraction = Decimal::from_f64_retain(config.position_fraction)
                        .context("invalid position fraction")?;
                    let cap = Decimal::from_f64_retain(config.max_order_quote)
                        .context("invalid max order quote")?;
                    let available = self.available_cash(config, database, &account).await?;
                    let fee =
                        Decimal::from_f64_retain(config.fee_rate).context("invalid fee reserve")?;
                    let allocation = if config.strategy == crate::strategy::Variant::D {
                        crate::risk::RiskManager::quote_budget(
                            available,
                            config.risk_per_trade,
                            config.stop_loss,
                            config.fee_rate,
                        )?
                    } else {
                        available * fraction
                    };
                    let quote = self
                        .rules
                        .round_quote(allocation.min(cap).min(available / (Decimal::ONE + fee)));
                    // A valid buy can still leave too little sellable base for a protective exit.
                    let estimated_qty = self
                        .rules
                        .round_quantity(quote / price * (Decimal::ONE - fee));
                    let (stop, _) =
                        self.rules
                            .triggers(price, config.stop_loss, config.take_profit)?;
                    if quote <= Decimal::ZERO
                        || quote < self.rules.min_notional
                        || self.rules.is_dust(estimated_qty, stop)
                        || estimated_qty > self.rules.max_quantity
                    {
                        info!(%available, %quote, "Spot buy skipped: estimated trade or protective exit is outside symbol limits");
                        None
                    } else {
                        let control = database
                            .trading_control(self.client.environment(), &config.symbol)
                            .await?
                            .context("equity control unavailable")?;
                        if config.expired_entry(candle.close_time, now_ms()?) {
                            warn!("signal expired during entry checks");
                            None
                        } else if let Some(reason) = control.entry_block() {
                            info!(reason, "buy blocked immediately before submission");
                            None
                        } else {
                            database
                                .save_protection_risk(
                                    &config.symbol,
                                    config.stop_loss,
                                    config.take_profit,
                                )
                                .await?;
                            Some((
                                self.client
                                    .market_buy(&config.symbol, quote, &self.rules)
                                    .await?,
                                "EMA crossover",
                            ))
                        }
                    }
                }
            }
        } else if let Some(reason) = exit_reason.filter(|_| !dust) {
            self.cancel_protection(config, database).await?;
            let account = self.client.account().await?;
            let quantity = self
                .tracked_quantity
                .min(account.free(&self.rules.base_asset));
            Some((
                self.client
                    .market_sell(&config.symbol, quantity, &self.rules)
                    .await?,
                reason,
            ))
        } else {
            None
        };

        if let Some((order, reason)) = order_and_reason {
            let needs_initial_protection = order.side == "BUY" && terminal_order(&order.status);
            self.settle_market_execution(config, database, order, reason)
                .await?;
            if needs_initial_protection
                && !self.rules.is_dust(self.tracked_quantity, price)
                && let Err(error) = self.install_protection(config, database).await
            {
                if !error.is::<ProtectionRejected>() {
                    self.alerts.notify(format!("CRUX {} CRITICAL\nOCO unconfirmed for {}. Trading suspended pending reconciliation.", self.client.alert_mode(),config.symbol));
                    return Err(error
                        .context("protection unconfirmed; reconciling before any further order"));
                }
                warn!(%error, "protection placement rejected; immediately flattening Testnet position");
                self.alerts.notify(format!(
                    "CRUX {} CRITICAL\nOCO protection failed: {error}\nFlattening position immediately.",self.client.alert_mode()
                ));
                let account = self.client.account().await?;
                let available = self
                    .tracked_quantity
                    .min(account.free(&self.rules.base_asset));
                let emergency = self
                    .client
                    .market_sell(&config.symbol, available, &self.rules)
                    .await?;
                self.settle_market_execution(config, database, emergency, "protection failure")
                    .await?;
            }
        }

        let account = self.client.account().await?;
        let cash = self.portfolio_cash(config, database, &account).await?;
        let equity = cash + self.tracked_quantity * price;
        database
            .record_candle(&config.symbol, &config.interval, candle)
            .await?;
        database
            .save_state(
                candle.close_time,
                TraderState {
                    entry_fee: None,
                    stop: self.triggers.map(|x| x.0),
                    target: self.triggers.map(|x| x.1),
                    cash: decimal_f64(cash)?,
                    position_quantity: if self.tracked_quantity.is_zero() {
                        None
                    } else {
                        Some(decimal_f64(self.tracked_quantity)?)
                    },
                    entry_price: self.entry_price.map(decimal_f64).transpose()?,
                },
                candle.close,
                decimal_f64(equity)?,
            )
            .await?;
        if !stale_entry {
            database
                .observe_equity(
                    self.client.environment(),
                    &config.symbol,
                    decimal_f64(equity)?,
                    config.max_drawdown,
                    candle.close_time,
                )
                .await?;
        }
        self.refresh_risk(config, database, now_ms()?).await?;
        Ok(())
    }

    async fn on_user_event(
        &mut self,
        config: &Config,
        database: &Database,
        event: UserEvent,
    ) -> Result<()> {
        if event.event_type != "executionReport" || event.symbol != config.symbol {
            return Ok(());
        }
        let event = if event.client_order_id.is_empty() && event.original_client_id.is_empty() {
            let stored: Option<String> = sqlx::query_scalar("SELECT client_order_id FROM exchange_orders WHERE environment=? AND symbol=? AND exchange_order_id=?")
                .bind(self.client.environment()).bind(&config.symbol).bind(event.order_id)
                .fetch_optional(&database.pool).await?;
            let id = match stored.filter(|id| self.client.owns_order(id)) {
                Some(id) => id,
                None => {
                    let order = self
                        .client
                        .query_order_by_id(&config.symbol, event.order_id)
                        .await
                        .context("could not verify execution report without client order IDs")?;
                    anyhow::ensure!(
                        order.symbol == config.symbol && order.order_id == event.order_id,
                        "execution report order identity mismatch"
                    );
                    if !self.client.owns_order(&order.client_order_id) {
                        return Ok(());
                    }
                    order.client_order_id
                }
            };
            // Reconciliation validates the exchange order and cumulative quantities
            // before replaying its fills, even when the stream omitted the IDs.
            UserEvent {
                original_client_id: id,
                ..event
            }
        } else {
            event
        };
        if !self.client.owns_order(&event.client_order_id)
            && !self.client.owns_order(&event.original_client_id)
        {
            return Ok(());
        }
        if Decimal::from_str(&event.cumulative_quantity)? > Decimal::ZERO
            || terminal_order(&event.status)
        {
            self.reconcile_event(config, database, Some(&event)).await?;
        }
        Ok(())
    }
}

pub async fn run_stream(
    config: &Config,
    strategy: &mut StrategyEngine,
    trader: &mut TestnetTrader,
    database: &Database,
) -> Result<StreamEnd> {
    let url = binance::market_stream_url(config);
    let (socket, _) = connect_async(&url)
        .await
        .with_context(|| format!("failed to connect to {url}"))?;
    info!(mode = %config.mode, %url, "Binance Spot market stream connected");
    let (mut writer, mut reader) = socket.split();
    let (user_socket, _) = connect_async(config.user_stream_endpoint())
        .await
        .context("failed to connect to Binance Spot user-data WebSocket API")?;
    let (mut user_writer, mut user_reader) = user_socket.split();
    user_writer
        .send(Message::Text(trader.client.user_subscription()?.into()))
        .await?;
    let acknowledgement =
        tokio::time::timeout(std::time::Duration::from_secs(10), user_reader.next())
            .await
            .context("timed out subscribing to Binance Spot user-data stream")?
            .context("Binance Spot user-data stream closed before subscription")??;
    let acknowledgement: serde_json::Value = match acknowledgement {
        Message::Text(text) => serde_json::from_str(&text)?,
        _ => bail!("unexpected Binance Spot user-data subscription response"),
    };
    if acknowledgement
        .get("status")
        .and_then(serde_json::Value::as_i64)
        != Some(200)
    {
        bail!("Binance Spot user-data subscription rejected: {acknowledgement}");
    }
    info!(mode = %config.mode, "Binance Spot user-data stream subscribed");
    trader
        .reconcile(config, database)
        .await
        .context("failed to reconcile Binance Spot state after stream connection")?;
    database
        .stream_connected
        .store(true, std::sync::atomic::Ordering::Release);
    trader.notify_recovered();
    loop {
        tokio::select! {
            _ = crate::shutdown::signal() => {
                let _ = writer.close().await;
                let _ = user_writer.close().await;
                return Ok(StreamEnd::Shutdown);
            },
            _ = tokio::time::sleep(std::time::Duration::from_secs(90)) => bail!("spot stream timed out"),
            message = reader.next() => match message {
                Some(Ok(Message::Text(text))) => if let Some(candle) = binance::parse_closed_candle(&text)? {
                    if !strategy.accepts(&candle) { continue; }
                    let missed=binance::missing_bars(config,strategy,&candle).await?;
                    for bar in &missed {database.record_candle(&config.symbol,&config.interval,bar).await?;}
                    strategy.seed(&missed);
                    let mut signal = strategy.on_candle(&candle);
                    crate::diagnostics::publish(database, config, strategy, Some((&trader.alerts,now_ms()?)));
                    let mut execution_config = config.clone();
                    if config.strategy == crate::strategy::Variant::D {
                        if let Some(plan) = strategy.atr().and_then(|atr| crate::risk::RiskManager::plan(
                            1.0, 1.0, config.risk_per_trade, candle.close, atr, config.fee_rate)) {
                            if signal==Some(Signal::Buy) && !plan.covers_costs(candle.close, config.fee_rate, config.slippage) {
                                info!(symbol=%config.symbol, "skipping entry: ATR target below estimated round-trip costs");
                                signal=None;
                            }
                            execution_config.stop_loss = (candle.close - plan.stop_loss) / candle.close;
                            execution_config.take_profit = (plan.take_profit - candle.close) / candle.close;
                        } else if signal == Some(Signal::Buy) { signal = None; }
                    }
                    let (fast, slow) = strategy.averages().unwrap_or_default();
                    debug!(price = candle.close, fast_ema = fast, slow_ema = slow, ?signal, "Testnet strategy evaluated");
                    trader.on_candle(&execution_config, database, &candle, signal).await?;
                },
                Some(Ok(Message::Ping(payload))) => writer.send(Message::Pong(payload)).await?,
                Some(Ok(Message::Close(_))) | None => return Ok(StreamEnd::Disconnected),
                Some(Ok(_)) => {},
                Some(Err(error)) => return Err(error.into()),
            },
            message = user_reader.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    let envelope: UserEnvelope = serde_json::from_str(&text)
                        .context("invalid Binance Spot user-data event")?;
                    if let Some(event) = envelope.event { trader.on_user_event(config, database, event).await?; }
                }
                Some(Ok(Message::Ping(payload))) => user_writer.send(Message::Pong(payload)).await?,
                Some(Ok(Message::Close(_))) | None => return Ok(StreamEnd::Disconnected),
                Some(Ok(_)) => {},
                Some(Err(error)) => return Err(error.into()),
            }
        }
    }
}

fn parse_required(value: &Option<String>, name: &str) -> Result<Decimal> {
    Decimal::from_str(
        value
            .as_deref()
            .with_context(|| format!("missing {name} filter"))?,
    )
    .map_err(Into::into)
}
fn decimal_or_zero(value: Option<&str>) -> Decimal {
    value
        .and_then(|value| Decimal::from_str(value).ok())
        .unwrap_or(Decimal::ZERO)
}
fn terminal_order(status: &str) -> bool {
    matches!(
        status,
        "FILLED" | "CANCELED" | "REJECTED" | "EXPIRED" | "EXPIRED_IN_MATCH"
    )
}

fn negative_one() -> i64 {
    -1
}
fn sign_query(secret: &str, query: &str) -> Result<String> {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).context("invalid secret key")?;
    mac.update(query.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}
fn decimal_f64(value: Decimal) -> Result<f64> {
    value.to_f64().context("decimal is outside f64 range")
}
fn now_ms() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64)
}
async fn binance_error(response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    match response.json::<BinanceError>().await {
        Ok(error) => anyhow::anyhow!(
            "Binance Testnet error {} (HTTP {}): {}",
            error.code,
            status,
            error.msg
        ),
        Err(error) => anyhow::anyhow!("Binance Testnet returned HTTP {status}: {error}"),
    }
}

/// The single-market capital must already equal one half of the new total.
/// This command never constructs an execution trader or submits an order.
pub async fn prepare_live_portfolio(markets: &[Config]) -> Result<()> {
    let [btc, sol] = markets else {
        bail!("expected BTCUSDT,SOLUSDT")
    };
    anyhow::ensure!(
        markets
            .iter()
            .all(|c| c.mode == ExecutionMode::Live && c.paired && !c.live_trading_enabled)
            && btc.symbol == "BTCUSDT"
            && sol.symbol == "SOLUSDT"
            && btc.live_budget == sol.live_budget,
        "prepare-live-portfolio requires live mode, two equal allocations and disabled execution"
    );
    let existing = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(btc.live_database_path()?)
        .context("expected the existing BTC live database")?;
    existing
        .try_lock()
        .context("stop the live bot before preparing its database")?;
    anyhow::ensure!(
        !sol.live_database_path()?.try_exists()?,
        "SOL database already exists; inspect both files before proceeding"
    );
    let mut single = btc.clone();
    single.paired = false;
    let db = Database::connect_for(&single).await?;
    let check: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&db.pool)
        .await?;
    anyhow::ensure!(check == "ok", "BTC database integrity check failed");
    let client = TestnetClient::connect(btc).await?;
    let rules = client.symbol_rules(&btc.symbol).await?;
    let price = client.current_price(&btc.symbol).await?;
    let balance = verify_btc_ledger(&db, btc, &rules, price).await?;
    for c in markets {
        anyhow::ensure!(
            client.open_orders(&c.symbol).await?.is_empty(),
            "{} has open orders; leave protection in place and reconcile first",
            c.symbol
        );
    }
    let cursor: i64 =
        sqlx::query_scalar("SELECT next_id FROM testnet_replay WHERE symbol='BTCUSDT'")
            .fetch_one(&db.pool)
            .await
            .context("missing BTC fill checkpoint")?;
    anyhow::ensure!(
        client
            .account_trades_since(&btc.symbol, cursor)
            .await?
            .is_empty(),
        "BTC fills are pending; reconcile with the current single-pair bot"
    );
    anyhow::ensure!(
        !client
            .recent_orders(&sol.symbol)
            .await?
            .iter()
            .any(|o| client.owns_order(&o.client_order_id)),
        "existing bot orders on SOL require separate reconciliation"
    );
    let account = client.account().await?;
    let additional = sol.budget_capital()?.context("missing SOL allocation")?;
    anyhow::ensure!(
        account.total("BTC") >= balance.quantity,
        "BTC balance below ledger"
    );
    anyhow::ensure!(
        account.free("USDT") >= balance.cash + additional,
        "insufficient free USDT for existing BTC cash {} plus {} for SOL",
        balance.cash,
        additional
    );
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let sibling = options.open(sol.live_database_path()?)?;
    sibling.try_lock()?;
    let sol_db = Database::connect_for(sol).await?;
    anyhow::ensure!(
        sol_db
            .trading_control("live", "SOLUSDT")
            .await?
            .is_some_and(|c| c.paused),
        "SOL pause missing"
    );
    mark_btc_paired(&db).await?;
    println!(
        "BTC history retained. Both markets paused. SOL allocation of {additional} USDT will initialize during startup reconciliation."
    );
    Ok(())
}

async fn verify_btc_ledger(
    db: &Database,
    c: &Config,
    rules: &SymbolRules,
    price: Decimal,
) -> Result<crate::database::BudgetBalance> {
    let capital = db
        .budget(&c.symbol)
        .await?
        .context("no existing BTC allocation")?
        .capital
        .parse::<Decimal>()?;
    anyhow::ensure!(
        Some(capital) == c.live_budget,
        "existing BTC allocation must equal half of BOT_LIVE_BUDGET"
    );
    let balance = db
        .budget_balance(&c.symbol)
        .await?
        .context("missing balance")?;
    let saved = db.status().await?.context("missing BTC snapshot")?;
    anyhow::ensure!(
        balance.cash >= Decimal::ZERO
            && balance.quantity >= Decimal::ZERO
            && price > Decimal::ZERO
            && rules.is_dust(balance.quantity, price)
            && (saved.position_quantity.unwrap_or(0.) - decimal_f64(balance.quantity)?).abs()
                < 1e-12
            && (saved.cash - decimal_f64(balance.cash)?).abs() < 1e-7,
        "BTC position still tradable or snapshot disagrees with ledger; reconcile first"
    );
    anyhow::ensure!(
        can_pair(db).await?,
        "pause BTC and reconcile pending orders before migration"
    );
    Ok(balance)
}

const CAN_PAIR:&str="EXISTS(SELECT 1 FROM trading_controls WHERE environment='live' AND symbol='BTCUSDT' AND paused=1)
    AND NOT EXISTS(SELECT 1 FROM live_market_intent)
    AND NOT EXISTS(SELECT 1 FROM pending_testnet_oco)
    AND NOT EXISTS(SELECT 1 FROM testnet_reconciling)";

async fn can_pair(db: &Database) -> Result<bool> {
    Ok(sqlx::query_scalar(&format!("SELECT {CAN_PAIR}"))
        .fetch_one(&db.pool)
        .await?)
}

async fn mark_btc_paired(db: &Database) -> Result<()> {
    let result=sqlx::query(&format!("UPDATE market_identity SET paired=1 WHERE mode='live' AND symbol='BTCUSDT' AND paired=0 AND {CAN_PAIR}"))
        .execute(&db.pool).await?;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "BTC pause or identity changed; both databases require inspection"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> SymbolRules {
        SymbolRules {
            base_asset: "BTC".into(),
            quote_asset: "USDT".into(),
            quote_precision: 2,
            min_quantity: Decimal::from_str("0.00001").unwrap(),
            max_quantity: Decimal::from(100),
            step_size: Decimal::from_str("0.00001").unwrap(),
            min_notional: Decimal::from(5),
            tick_size: Decimal::from_str("0.01").unwrap(),
        }
    }

    #[test]
    fn rounds_market_quantity_down() {
        assert_eq!(
            rules().round_quantity(Decimal::from_str("0.1234567").unwrap()),
            Decimal::from_str("0.12345").unwrap()
        );
    }

    #[test]
    fn rejects_too_small_notional() {
        assert!(rules().validate_notional(Decimal::from(4)).is_err());
    }

    #[test]
    fn dust_uses_rounded_quantity_and_current_notional() {
        let rules = rules();
        assert!(rules.is_dust(Decimal::new(1, 5), Decimal::new(8049145, 2)));
        assert!(rules.is_dust(Decimal::new(1, 6), Decimal::from(10_000_000)));
        assert!(rules.is_dust(Decimal::new(699, 7), Decimal::from(80_000)));
        assert!(!rules.is_dust(Decimal::new(1, 4), Decimal::from(50_000)));
        assert!(!rules.is_dust(Decimal::from(101), Decimal::from(80_000)));
    }

    #[test]
    fn rounds_protective_prices_away_from_market() {
        let rules = rules();
        assert_eq!(
            rules.price_down(Decimal::from_str("99.999").unwrap()),
            Decimal::from_str("99.99").unwrap()
        );
        assert_eq!(
            rules.price_up(Decimal::from_str("100.001").unwrap()),
            Decimal::from_str("100.01").unwrap()
        );
    }

    #[test]
    fn matches_binance_hmac_example() {
        let query = "symbol=LTCBTC&side=BUY&type=LIMIT&timeInForce=GTC&quantity=1&price=0.1&recvWindow=5000&timestamp=1499827319559";
        let secret = "NhqPtmdSJYdKjVHjA7PZj4Mge3R5YNiP1e3UZjInClVN65XAbvqqM6A7H5fATj0j";
        assert_eq!(
            sign_query(secret, query).unwrap(),
            "c8db56825ae71d6d79447849e617115f4a920fa2acdcab2b053c4b2838bd6b71"
        );
    }
}

#[cfg(test)]
mod fault_tests;
