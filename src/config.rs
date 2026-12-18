use std::{env, str::FromStr};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    Paper,
    Testnet,
    Live,
}

impl std::fmt::Display for ExecutionMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Paper => "paper",
            Self::Testnet => "testnet",
            Self::Live => "live",
        })
    }
}

#[derive(Clone)]
pub struct Config {
    pub mode: ExecutionMode,
    pub symbol: String,
    pub interval: String,
    pub strategy: crate::strategy::Variant,
    pub risk_per_trade: f64,
    pub fast_ema: usize,
    pub slow_ema: usize,
    pub starting_cash: f64,
    pub live_budget: Option<rust_decimal::Decimal>,
    pub live_api_key: Option<String>,
    pub live_secret_key: Option<String>,
    pub live_trading_enabled: bool,
    pub testnet_budget: Option<f64>,
    pub position_fraction: f64,
    pub fee_rate: f64,
    pub slippage: f64,
    pub paired: bool,
    pub stop_loss: f64,
    pub take_profit: f64,
    pub rest_base: String,
    pub ws_base: String,
    pub database_url: String,
    pub api_address: String,
    pub backtest_limit: usize,
    pub testnet_api_key: Option<String>,
    pub testnet_secret_key: Option<String>,
    pub max_order_quote: f64,
    pub sim_min_quote: f64,
    pub max_daily_loss_quote: f64,
    pub max_drawdown: f64,
    pub max_entries_per_day: i64,
    pub max_consecutive_losses: i64,
    pub testnet_ws_api_base: String,
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<String>,
    pub telegram_api_base: String,
    pub stale_data_seconds: i64,
    pub cors_origin: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let mode = match env::var("BOT_MODE")
            .unwrap_or_else(|_| "paper".into())
            .as_str()
        {
            "paper" => ExecutionMode::Paper,
            "testnet" => ExecutionMode::Testnet,
            "live" => ExecutionMode::Live,
            value => bail!("unsupported BOT_MODE '{value}'; use paper, testnet or live"),
        };
        let (default_rest, default_ws, default_database) = match mode {
            ExecutionMode::Live => (
                "https://api.binance.com",
                "wss://stream.binance.com:9443/ws",
                "",
            ),
            ExecutionMode::Paper => (
                "https://api.binance.com",
                "wss://stream.binance.com:9443/ws",
                "sqlite://crypto_bot.db?mode=rwc",
            ),
            ExecutionMode::Testnet => (
                "https://testnet.binance.vision",
                "wss://stream.testnet.binance.vision/ws",
                "sqlite://crypto_bot_testnet.db?mode=rwc",
            ),
        };
        let portfolio = env::var_os("BOT_SYMBOLS").is_some();
        let interval =
            env::var("BOT_INTERVAL").unwrap_or_else(|_| if portfolio { "4h" } else { "5m" }.into());
        let default_stale_data_seconds = interval_seconds(&interval)? * 3 + 30;
        let config = Self {
            mode,
            symbol: env::var("BOT_SYMBOL")
                .unwrap_or_else(|_| "BTCUSDT".into())
                .to_uppercase(),
            interval,
            strategy: env::var("BOT_STRATEGY")
                .unwrap_or_else(|_| "D".into())
                .parse()?,
            risk_per_trade: env_value("BOT_RISK_PER_TRADE", if portfolio { 0.005 } else { 0.01 })?,
            fast_ema: env_value("BOT_FAST_EMA", 20)?,
            slow_ema: env_value("BOT_SLOW_EMA", 50)?,
            starting_cash: env_value(
                "BOT_STARTING_CASH",
                if portfolio { 200.0 } else { 10_000.0 },
            )?,
            live_budget: optional_secret("BOT_LIVE_BUDGET")?
                .map(|s| s.parse().context("invalid BOT_LIVE_BUDGET"))
                .transpose()?,
            live_api_key: optional_secret("BINANCE_LIVE_API_KEY")?,
            live_secret_key: optional_secret("BINANCE_LIVE_SECRET_KEY")?,
            live_trading_enabled: env::var("BOT_LIVE_TRADING").as_deref()
                == Ok("I_ACCEPT_REAL_ORDERS"),
            testnet_budget: env::var("BOT_TESTNET_BUDGET")
                .ok()
                .map(|value| value.parse::<f64>().context("invalid BOT_TESTNET_BUDGET"))
                .transpose()?,
            position_fraction: env_value("BOT_POSITION_FRACTION", 0.25)?,
            fee_rate: env_value("BOT_FEE_RATE", 0.001)?,
            slippage: env_value("BOT_SLIPPAGE", 0.0002)?,
            paired: false,
            stop_loss: env_value("BOT_STOP_LOSS", 0.02)?,
            take_profit: env_value("BOT_TAKE_PROFIT", 0.04)?,
            rest_base: endpoint_env(mode, "REST", default_rest),
            ws_base: endpoint_env(mode, "WS", default_ws),
            database_url: match mode {
                ExecutionMode::Paper => env::var("DATABASE_URL"),
                ExecutionMode::Testnet => env::var("TESTNET_DATABASE_URL"),
                ExecutionMode::Live => env::var("LIVE_DATABASE_URL"),
            }
            .unwrap_or_else(|_| default_database.into()),
            api_address: env::var("BOT_API_ADDRESS").unwrap_or_else(|_| "127.0.0.1:3001".into()),
            backtest_limit: env_value("BOT_BACKTEST_LIMIT", 500)?,
            testnet_api_key: optional_secret("BINANCE_TESTNET_API_KEY")?,
            testnet_secret_key: optional_secret("BINANCE_TESTNET_SECRET_KEY")?,
            sim_min_quote: env_value("BOT_SIM_MIN_QUOTE", 5.)?,
            max_order_quote: env_value("BOT_MAX_ORDER_QUOTE", if portfolio { 50.0 } else { 25.0 })?,
            max_drawdown: env_value("BOT_MAX_DRAWDOWN", 0.05)?,
            max_daily_loss_quote: env_value("BOT_MAX_DAILY_LOSS_QUOTE", 10.0)?,
            max_entries_per_day: env_value("BOT_MAX_ENTRIES_PER_DAY", 10)?,
            max_consecutive_losses: env_value("BOT_MAX_CONSECUTIVE_LOSSES", 3)?,
            testnet_ws_api_base: env::var("BINANCE_TESTNET_WS_API_BASE")
                .unwrap_or_else(|_| "wss://ws-api.testnet.binance.vision/ws-api/v3".into()),
            telegram_bot_token: optional_secret("TELEGRAM_BOT_TOKEN")?,
            telegram_chat_id: env::var("TELEGRAM_CHAT_ID")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            telegram_api_base: env::var("TELEGRAM_API_BASE")
                .unwrap_or_else(|_| "https://api.telegram.org".into()),
            stale_data_seconds: env_value("BOT_STALE_DATA_SECONDS", default_stale_data_seconds)?,
            cors_origin: env::var("BOT_CORS_ORIGIN")
                .unwrap_or_else(|_| "http://localhost:3000".into()),
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.symbol.is_empty() || !self.symbol.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("BOT_SYMBOL must contain only ASCII letters and digits");
        }
        const INTERVALS: &[&str] = &[
            "1s", "1m", "3m", "5m", "15m", "30m", "1h", "2h", "4h", "6h", "8h", "12h", "1d", "3d",
            "1w", "1M",
        ];
        if !INTERVALS.contains(&self.interval.as_str()) {
            bail!("unsupported BOT_INTERVAL: {}", self.interval);
        }
        if self.stale_data_seconds <= 0 {
            bail!("BOT_STALE_DATA_SECONDS must be positive");
        }
        if self.cors_origin.contains('*')
            || (!self.cors_origin.starts_with("http://")
                && !self.cors_origin.starts_with("https://"))
        {
            bail!("BOT_CORS_ORIGIN must be one explicit HTTP(S) origin");
        }
        if self.fast_ema == 0 || self.fast_ema >= self.slow_ema || self.slow_ema > 1_000 {
            bail!("EMA windows must satisfy 0 < BOT_FAST_EMA < BOT_SLOW_EMA <= 1000");
        }
        if !self.starting_cash.is_finite() || self.starting_cash <= 0.0 {
            bail!("BOT_STARTING_CASH must be positive");
        }
        if self
            .testnet_budget
            .is_some_and(|value| !value.is_finite() || value <= 0.0)
        {
            bail!("BOT_TESTNET_BUDGET must be finite and positive");
        }
        validate_fraction("BOT_RISK_PER_TRADE", self.risk_per_trade, false)?;
        validate_fraction("BOT_POSITION_FRACTION", self.position_fraction, false)?;
        validate_fraction("BOT_FEE_RATE", self.fee_rate, true)?;
        validate_fraction("BOT_SLIPPAGE", self.slippage, true)?;
        validate_fraction("BOT_STOP_LOSS", self.stop_loss, false)?;
        validate_fraction("BOT_TAKE_PROFIT", self.take_profit, false)?;
        if !(self.warmup() + 2..=1_000_000).contains(&self.backtest_limit) {
            bail!("BOT_BACKTEST_LIMIT must be at least warmup + 2 and at most 1000000");
        }
        if !self.sim_min_quote.is_finite() || self.sim_min_quote < 0.0 {
            bail!("BOT_SIM_MIN_QUOTE must be finite and nonnegative");
        }
        if !self.max_order_quote.is_finite() || self.max_order_quote <= 0.0 {
            bail!("BOT_MAX_ORDER_QUOTE must be positive");
        }
        if !self.max_drawdown.is_finite() || self.max_drawdown <= 0.0 || self.max_drawdown >= 1.0 {
            bail!("BOT_MAX_DRAWDOWN must be greater than 0 and less than 1");
        }
        if !self.max_daily_loss_quote.is_finite() || self.max_daily_loss_quote <= 0.0 {
            bail!("BOT_MAX_DAILY_LOSS_QUOTE must be positive");
        }
        if self.max_entries_per_day <= 0 {
            bail!("BOT_MAX_ENTRIES_PER_DAY must be positive");
        }
        if self.max_consecutive_losses <= 0 {
            bail!("BOT_MAX_CONSECUTIVE_LOSSES must be positive");
        }
        if self.telegram_bot_token.is_some() != self.telegram_chat_id.is_some() {
            bail!("TELEGRAM_BOT_TOKEN and TELEGRAM_CHAT_ID must be configured together");
        }
        if !self.telegram_api_base.starts_with("https://")
            && !self.telegram_api_base.starts_with("http://127.0.0.1:")
        {
            bail!("TELEGRAM_API_BASE must use HTTPS (or loopback HTTP for tests)");
        }
        if self.mode == ExecutionMode::Live {
            self.credentials()?;
            require_live_budget(self.live_budget)?;
            self.live_database_path()?;
            let address: std::net::SocketAddr = self
                .api_address
                .parse()
                .context("live API address must use a loopback IP and port")?;
            if !address.ip().is_loopback() {
                bail!("live API address must be loopback");
            }
        }
        if self.mode == ExecutionMode::Testnet {
            if !testnet_endpoint(
                &self.rest_base,
                "https",
                &["testnet.binance.vision", "api1.testnet.binance.vision"],
            ) {
                bail!("testnet mode refuses a non-Testnet REST endpoint");
            }
            if !testnet_endpoint(&self.ws_base, "wss", &["stream.testnet.binance.vision"]) {
                bail!("testnet mode refuses a non-Testnet market-stream endpoint");
            }
            if !testnet_endpoint(
                &self.testnet_ws_api_base,
                "wss",
                &["ws-api.testnet.binance.vision"],
            ) {
                bail!("testnet mode refuses a non-Testnet user-data endpoint");
            }
        }
        Ok(())
    }

    /// Allocate the total once. Each market owns its ledger, P&L and exits.
    pub fn markets(mut self, symbols: Option<&str>) -> Result<Vec<Self>> {
        let Some(symbols) = symbols else {
            return Ok(vec![self]);
        };
        anyhow::ensure!(
            symbols == "BTCUSDT,SOLUSDT" && self.symbol == "BTCUSDT",
            "use BOT_SYMBOLS=BTCUSDT,SOLUSDT with BOT_SYMBOL=BTCUSDT, or unset BOT_SYMBOLS for single-symbol mode"
        );
        anyhow::ensure!(
            self.mode != ExecutionMode::Testnet || self.testnet_budget.is_some(),
            "two-pair Testnet requires a total BOT_TESTNET_BUDGET"
        );
        anyhow::ensure!(
            self.max_entries_per_day >= 2,
            "two markets require at least two daily entries"
        );
        self.paired = true;
        self.starting_cash /= 2.0;
        self.testnet_budget = self.testnet_budget.map(|x| x / 2.0);
        if let Some(total) = self.live_budget {
            let half = total / rust_decimal::Decimal::TWO;
            anyhow::ensure!(half + half == total, "live budget cannot be split exactly");
            self.live_budget = Some(half);
        }
        self.max_daily_loss_quote /= 2.0;
        let daily = self.max_entries_per_day;
        self.max_entries_per_day = daily - daily / 2;
        let mut sol = self.clone();
        sol.max_entries_per_day = daily / 2;
        sol.symbol = "SOLUSDT".into();
        let stem = self
            .database_url
            .strip_suffix(".db?mode=rwc")
            .context("two-pair database URL must end in .db?mode=rwc")?;
        sol.database_url = format!("{stem}.solusdt.db?mode=rwc");
        self.validate()?;
        sol.validate()?;
        Ok(vec![self, sol])
    }

    pub fn budget_capital(&self) -> Result<Option<rust_decimal::Decimal>> {
        if self.mode == ExecutionMode::Live {
            return require_live_budget(self.live_budget).map(Some);
        }
        self.testnet_budget
            .map(|v| rust_decimal::Decimal::from_f64_retain(v).context("invalid Testnet budget"))
            .transpose()
    }

    pub fn budget_variable(&self) -> &'static str {
        if self.mode == ExecutionMode::Live {
            "BOT_LIVE_BUDGET"
        } else {
            "BOT_TESTNET_BUDGET"
        }
    }

    pub fn live_database_path(&self) -> Result<&std::path::Path> {
        let path = self
            .database_url
            .strip_prefix("sqlite://")
            .and_then(|s| s.strip_suffix("?mode=rwc"))
            .context("LIVE_DATABASE_URL must use sqlite:///absolute/path.db?mode=rwc")?;
        if path.contains(['?', '#', '%']) || !std::path::Path::new(path).is_absolute() {
            bail!("LIVE_DATABASE_URL must use an absolute SQLite file path");
        }
        Ok(std::path::Path::new(path))
    }

    pub fn user_stream_endpoint(&self) -> &str {
        if self.mode == ExecutionMode::Live {
            "wss://ws-api.binance.com:443/ws-api/v3"
        } else {
            &self.testnet_ws_api_base
        }
    }

    pub fn credentials(&self) -> Result<(&str, &str)> {
        if self.mode == ExecutionMode::Live {
            return Ok((
                self.live_api_key
                    .as_deref()
                    .context("BINANCE_LIVE_API_KEY is required")?,
                self.live_secret_key
                    .as_deref()
                    .context("BINANCE_LIVE_SECRET_KEY is required")?,
            ));
        }
        self.testnet_credentials()
    }

    pub fn testnet_credentials(&self) -> Result<(&str, &str)> {
        if self.mode != ExecutionMode::Testnet {
            bail!("Testnet credentials requested while BOT_MODE is not testnet");
        }
        let key = self
            .testnet_api_key
            .as_deref()
            .context("BINANCE_TESTNET_API_KEY is required in testnet mode")?;
        let secret = self
            .testnet_secret_key
            .as_deref()
            .context("BINANCE_TESTNET_SECRET_KEY is required in testnet mode")?;
        Ok((key, secret))
    }

    #[cfg(test)]
    pub fn default_for_test() -> Self {
        Self {
            mode: ExecutionMode::Paper,
            symbol: "BTCUSDT".into(),
            interval: "1m".into(),
            strategy: crate::strategy::Variant::A,
            risk_per_trade: 0.01,
            fast_ema: 20,
            slow_ema: 50,
            starting_cash: 10_000.0,
            live_budget: None,
            live_api_key: None,
            live_secret_key: None,
            live_trading_enabled: false,
            testnet_budget: None,
            position_fraction: 0.25,
            fee_rate: 0.001,
            paired: false,
            slippage: 0.0,
            stop_loss: 0.02,
            take_profit: 0.04,
            rest_base: "https://api.binance.com".into(),
            ws_base: "wss://stream.binance.com:9443/ws".into(),
            database_url: "sqlite::memory:".into(),
            api_address: "127.0.0.1:3001".into(),
            backtest_limit: 500,
            testnet_api_key: None,
            testnet_secret_key: None,
            max_order_quote: 25.0,
            sim_min_quote: 5.,
            max_daily_loss_quote: 10.0,
            max_drawdown: 0.05,
            max_entries_per_day: 10,
            max_consecutive_losses: 3,
            testnet_ws_api_base: "wss://ws-api.testnet.binance.vision/ws-api/v3".into(),
            telegram_bot_token: None,
            telegram_chat_id: None,
            telegram_api_base: "https://api.telegram.org".into(),
            stale_data_seconds: 210,
            cors_origin: "http://localhost:3000".into(),
        }
    }

    pub fn limits(&self) -> crate::database::RiskLimits {
        crate::database::RiskLimits {
            max_daily_loss_quote: self.max_daily_loss_quote,
            max_entries_per_day: self.max_entries_per_day,
            max_consecutive_losses: self.max_consecutive_losses,
        }
    }

    pub fn warmup(&self) -> usize {
        if self.strategy == crate::strategy::Variant::A {
            self.slow_ema
        } else {
            self.slow_ema.max(200)
        }
    }

    // A 4h bar may remain the latest for hours, but its entry is time-sensitive.
    pub fn expired_entry(&self, close: i64, now: i64) -> bool {
        self.candle_is_stale(close, now)
            || now.saturating_sub(close) > 60_000
            || close > now.saturating_add(5000)
    }

    pub fn candle_is_stale(&self, close_time_ms: i64, now_ms: i64) -> bool {
        now_ms.saturating_sub(close_time_ms) > self.stale_data_seconds.saturating_mul(1_000)
    }
}

pub fn interval_seconds(interval: &str) -> Result<i64> {
    if interval == "1M" {
        return Ok(30 * 24 * 60 * 60);
    }
    let (number, unit) = interval.split_at(interval.len().saturating_sub(1));
    let number = number
        .parse::<i64>()
        .with_context(|| format!("invalid BOT_INTERVAL '{interval}'"))?;
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        "w" => 7 * 24 * 60 * 60,
        _ => bail!("invalid BOT_INTERVAL '{interval}'"),
    };
    Ok(number * multiplier)
}

fn endpoint_env(mode: ExecutionMode, kind: &str, default: &str) -> String {
    let name = match mode {
        ExecutionMode::Live => return default.into(),
        ExecutionMode::Paper => format!("BINANCE_{kind}_BASE"),
        ExecutionMode::Testnet => format!("BINANCE_TESTNET_{kind}_BASE"),
    };
    env::var(name).unwrap_or_else(|_| default.into())
}

fn testnet_endpoint(value: &str, scheme: &str, hosts: &[&str]) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        url.scheme() == scheme
            && url.host_str().is_some_and(|host| hosts.contains(&host))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

fn require_live_budget(budget: Option<rust_decimal::Decimal>) -> Result<rust_decimal::Decimal> {
    budget
        .filter(|v| *v > rust_decimal::Decimal::ZERO)
        .context("BOT_LIVE_BUDGET must be explicitly set to a positive quote amount")
}

fn optional_secret(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {name}")),
    }
}

fn env_value<T>(name: &str, default: T) -> Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match env::var(name) {
        Ok(value) => value.parse().with_context(|| format!("invalid {name}")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error).with_context(|| format!("could not read {name}")),
    }
}

fn validate_fraction(name: &str, value: f64, allow_zero: bool) -> Result<()> {
    let lower_ok = if allow_zero {
        value >= 0.0
    } else {
        value > 0.0
    };
    if !value.is_finite() || !lower_ok || value >= 1.0 {
        bail!(
            "{name} must be {} and less than 1",
            if allow_zero {
                "non-negative"
            } else {
                "positive"
            }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_budget_amounts() {
        let mut config = Config::default_for_test();
        for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            config.testnet_budget = Some(value);
            assert!(config.validate().is_err());
        }
        config.testnet_budget = Some(100.0);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn drawdown_limit_must_be_a_positive_fraction() {
        let mut config = Config::default_for_test();
        for limit in [0.0, -0.1, 1.0, f64::NAN, f64::INFINITY] {
            config.max_drawdown = limit;
            assert!(config.validate().is_err());
        }
        config.max_drawdown = 0.05;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn interval_to_seconds_supports_configured_units() {
        assert_eq!(interval_seconds("1m").unwrap(), 60);
        assert_eq!(interval_seconds("5m").unwrap(), 300);
        assert_eq!(interval_seconds("2h").unwrap(), 7_200);
        assert_eq!(interval_seconds("1M").unwrap(), 2_592_000);
    }

    #[test]
    fn stale_candle_boundary_is_deterministic() {
        let config = Config::default_for_test();
        assert!(!config.candle_is_stale(1_000, 211_000));
        assert!(config.candle_is_stale(1_000, 211_001));
        assert!(!config.expired_entry(1000, 61000));
        assert!(config.expired_entry(1000, 61001));
        assert!(config.expired_entry(10000, 1000));
    }
}

#[cfg(test)]
mod portfolio_tests {
    use super::*;
    #[test]
    fn two_markets_cannot_duplicate_capital_or_daily_limits() {
        let mut c = Config::default_for_test();
        c.database_url = "sqlite://test.db?mode=rwc".into();
        c.mode = ExecutionMode::Testnet;
        c.max_entries_per_day = 5;
        c.rest_base = "https://testnet.binance.vision".into();
        c.ws_base = "wss://stream.testnet.binance.vision/ws".into();
        let both = Some("BTCUSDT,SOLUSDT");
        assert!(c.clone().markets(both).is_err());
        c.testnet_budget = Some(100.);
        assert!(c.clone().markets(Some("BTCUSDT,BTCUSDT")).is_err());
        let pair = c.markets(both).unwrap();
        assert_eq!(pair[1].database_url, "sqlite://test.solusdt.db?mode=rwc");
        assert_eq!(pair[1].symbol, "SOLUSDT");
        assert!(
            pair.iter()
                .all(|x| x.testnet_budget == Some(50.) && x.max_daily_loss_quote == 5.)
        );
        assert_eq!(pair.iter().map(|x| x.max_entries_per_day).sum::<i64>(), 5);
    }
}
