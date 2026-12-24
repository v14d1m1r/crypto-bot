use std::{str::FromStr, time::Duration};

use anyhow::{Context, Result, bail};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{
    FromRow, Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

use crate::{
    binance::Candle,
    trader::{Trade, TraderState},
};

#[derive(Clone)]
pub struct Database {
    pub diagnostics: tokio::sync::watch::Sender<Option<crate::diagnostics::Snapshot>>,
    pub stream_connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) pool: SqlitePool,
}

#[derive(Debug, FromRow)]
pub struct BudgetRow {
    pub capital: String,
    pub initial_cash: String,
    pub initial_quantity: String,
    pub initial_cost: String,
    pub started_at: i64,
    pub snapshot_start_id: i64,
    pub flow_start_id: i64,
}

pub struct BudgetBalance {
    pub cash: Decimal,
    pub quantity: Decimal,
    pub cost: Decimal,
}

#[derive(Debug, Serialize, FromRow)]
pub struct TradeRow {
    pub id: i64,
    pub timestamp: i64,
    pub symbol: String,
    pub side: String,
    pub price: f64,
    pub quantity: f64,
    pub fee: f64,
    pub realized_pnl: f64,
    pub reason: String,
}

#[derive(Debug, Serialize, FromRow)]
pub struct EquityRow {
    pub timestamp: i64,
    pub cash: f64,
    pub equity: f64,
    pub position_quantity: Option<f64>,
    pub price: f64,
}

#[derive(Debug, Serialize, FromRow)]
pub struct CandleRow {
    pub close_time: i64,
    pub close: f64,
}

#[derive(Debug, Serialize, FromRow)]
pub struct ExchangeFillRow {
    pub trade_id: i64,
    pub order_id: i64,
    pub symbol: String,
    pub price: f64,
    pub quantity: f64,
    pub quote_quantity: f64,
    pub commission: f64,
    pub commission_asset: String,
    pub timestamp: i64,
}

#[derive(Debug, Serialize, FromRow)]
pub struct StatusRow {
    pub cash: f64,
    pub position_quantity: Option<f64>,
    pub entry_price: Option<f64>,
    pub last_price: f64,
    pub equity: f64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct RiskStatusRow {
    pub environment: String,
    pub symbol: String,
    pub utc_day_start: i64,
    pub halted: bool,
    pub reason: Option<String>,
    pub daily_realized_pnl: f64,
    pub entries_today: i64,
    pub consecutive_losses: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct RiskLimits {
    pub max_daily_loss_quote: f64,
    pub max_entries_per_day: i64,
    pub max_consecutive_losses: i64,
}

const TRADING_CONTROLS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS trading_controls (environment TEXT NOT NULL, symbol TEXT NOT NULL, paused INTEGER NOT NULL DEFAULT 0, peak_equity REAL, equity REAL, drawdown REAL NOT NULL DEFAULT 0, drawdown_halted INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(environment,symbol))";

impl Database {
    #[cfg(test)]
    pub async fn connect(url: &str) -> Result<Self> {
        Self::open(url, None).await
    }

    pub async fn connect_for(config: &crate::config::Config) -> Result<Self> {
        let identity = if config.mode == crate::config::ExecutionMode::Live {
            use sha2::{Digest, Sha256};
            let (key, _) = config.credentials()?;
            Some(format!(
                "{}:{}",
                config.symbol,
                hex::encode(Sha256::digest(key.as_bytes()))
            ))
        } else {
            None
        };
        let db = Self::open(&config.database_url, identity.as_deref()).await?;
        let mut tx = db.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS market_identity (id INTEGER PRIMARY KEY CHECK(id=1), mode TEXT NOT NULL, symbol TEXT NOT NULL, paired INTEGER NOT NULL, allocation REAL)")
            .execute(&mut *tx).await?;
        let stored: Option<(String, String, bool, Option<f64>)> =
            sqlx::query_as("SELECT mode,symbol,paired,allocation FROM market_identity WHERE id=1")
                .fetch_optional(&mut *tx)
                .await?;
        let allocation = (config.paired && config.mode == crate::config::ExecutionMode::Paper)
            .then_some(config.starting_cash);
        let expected = (
            config.mode.to_string(),
            config.symbol.clone(),
            config.paired,
            allocation,
        );
        if let Some(stored) = stored {
            anyhow::ensure!(
                stored == expected,
                "database belongs to another market, mode or allocation; restore its original configuration"
            );
        } else {
            let mismatch: bool = sqlx::query_scalar("SELECT EXISTS(SELECT symbol FROM trades WHERE symbol<>?1 UNION ALL SELECT symbol FROM candles WHERE symbol<>?1 UNION ALL SELECT symbol FROM testnet_budget WHERE symbol<>?1 UNION ALL SELECT symbol FROM trading_controls WHERE symbol<>?1 OR environment<>?2 UNION ALL SELECT symbol FROM exchange_orders WHERE symbol<>?1 OR environment<>?2)")
                .bind(&config.symbol).bind(config.mode.to_string()).fetch_one(&mut *tx).await?;
            anyhow::ensure!(
                !mismatch,
                "legacy database belongs to another symbol or mode"
            );
            if config.paired {
                let used: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bot_state UNION ALL SELECT 1 FROM trades UNION ALL SELECT 1 FROM testnet_budget UNION ALL SELECT 1 FROM exchange_orders)")
                    .fetch_one(&mut *tx).await?;
                anyhow::ensure!(
                    !used,
                    "two-pair mode requires fresh databases; reconcile any existing positions first"
                );
            }
            sqlx::query("INSERT INTO market_identity VALUES(1,?,?,?,?)")
                .bind(expected.0)
                .bind(expected.1)
                .bind(expected.2)
                .bind(expected.3)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(db)
    }

    async fn open(url: &str, live_identity: Option<&str>) -> Result<Self> {
        let options = SqliteConnectOptions::from_str(url)
            .with_context(|| format!("invalid SQLite database URL: {url}"))?
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(if live_identity.is_some() {
                SqliteSynchronous::Full
            } else {
                SqliteSynchronous::Normal
            })
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await
            .with_context(|| format!("failed to open SQLite database at {url}"))?;
        let database = Self {
            pool,
            stream_connected: Default::default(),
            diagnostics: tokio::sync::watch::channel(None).0,
        };
        let mut tx = database.pool.begin_with("BEGIN IMMEDIATE").await?;
        let has_marker: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='live_database_identity')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if let Some(identity) = live_identity {
            if !has_marker {
                let nonempty: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%')",
                )
                .fetch_one(&mut *tx)
                .await?;
                anyhow::ensure!(
                    !nonempty,
                    "live mode requires a fresh or already initialized live database"
                );
                sqlx::query("CREATE TABLE live_database_identity (identity TEXT PRIMARY KEY)")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("INSERT INTO live_database_identity VALUES (?)")
                    .bind(identity)
                    .execute(&mut *tx)
                    .await?;
            } else {
                let stored: String =
                    sqlx::query_scalar("SELECT identity FROM live_database_identity")
                        .fetch_one(&mut *tx)
                        .await?;
                anyhow::ensure!(
                    stored == identity,
                    "live database belongs to a different symbol or API key"
                );
            }
            sqlx::query("CREATE TABLE IF NOT EXISTS live_market_intent (symbol TEXT PRIMARY KEY, client_id TEXT NOT NULL, side TEXT NOT NULL)").execute(&mut *tx).await?;
            sqlx::query(TRADING_CONTROLS_SCHEMA)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT OR IGNORE INTO trading_controls(environment,symbol,paused) VALUES('live',?,1)")
                .bind(identity.split_once(':').context("invalid live database identity")?.0)
                .execute(&mut *tx).await?;
        } else {
            anyhow::ensure!(!has_marker, "this database is reserved for live mode");
        }
        tx.commit().await?;
        database.migrate().await?;
        Ok(database)
    }

    async fn migrate(&self) -> Result<()> {
        sqlx::query("CREATE TABLE IF NOT EXISTS candles (id INTEGER PRIMARY KEY, symbol TEXT NOT NULL, interval TEXT NOT NULL, close_time INTEGER NOT NULL, close REAL NOT NULL, UNIQUE(symbol, interval, close_time))")
            .execute(&self.pool).await?;
        let columns = sqlx::query("PRAGMA table_info(candles)")
            .fetch_all(&self.pool)
            .await?;
        for column in ["open", "high", "low", "volume"] {
            if !columns
                .iter()
                .any(|row| row.get::<String, _>("name") == column)
            {
                sqlx::query(&format!("ALTER TABLE candles ADD COLUMN {column} REAL"))
                    .execute(&self.pool)
                    .await?;
            }
        }
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_candles_symbol_interval_time ON candles(symbol, interval, close_time DESC)")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS trades (id INTEGER PRIMARY KEY, timestamp INTEGER NOT NULL, symbol TEXT NOT NULL, side TEXT NOT NULL, price REAL NOT NULL, quantity REAL NOT NULL, fee REAL NOT NULL, realized_pnl REAL NOT NULL, reason TEXT NOT NULL)")
            .execute(&self.pool).await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_trades_symbol_time ON trades(symbol, timestamp DESC)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS equity_snapshots (id INTEGER PRIMARY KEY, timestamp INTEGER NOT NULL, cash REAL NOT NULL, equity REAL NOT NULL, position_quantity REAL, price REAL NOT NULL)")
            .execute(&self.pool).await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_equity_time ON equity_snapshots(timestamp DESC)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS position_risk (id INTEGER PRIMARY KEY CHECK(id=1), entry_fee REAL, stop REAL, target REAL)").execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS pending_testnet_oco (symbol TEXT PRIMARY KEY, client_id TEXT NOT NULL UNIQUE)").execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS protection_risk (symbol TEXT PRIMARY KEY, stop_fraction REAL NOT NULL, target_fraction REAL NOT NULL)").execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS bot_state (id INTEGER PRIMARY KEY CHECK(id = 1), cash REAL NOT NULL, position_quantity REAL, entry_price REAL, last_price REAL NOT NULL, equity REAL NOT NULL, updated_at INTEGER NOT NULL)")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS exchange_orders (id INTEGER PRIMARY KEY, environment TEXT NOT NULL, symbol TEXT NOT NULL, exchange_order_id INTEGER NOT NULL, client_order_id TEXT NOT NULL, side TEXT NOT NULL, status TEXT NOT NULL, executed_quantity REAL NOT NULL, quote_quantity REAL NOT NULL, timestamp INTEGER NOT NULL, UNIQUE(environment, exchange_order_id), UNIQUE(environment, client_order_id))")
            .execute(&self.pool).await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_exchange_orders_symbol_time ON exchange_orders(environment, symbol, timestamp DESC)")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS exchange_fills (id INTEGER PRIMARY KEY, environment TEXT NOT NULL, symbol TEXT NOT NULL, trade_id INTEGER NOT NULL, exchange_order_id INTEGER NOT NULL, price REAL NOT NULL, quantity REAL NOT NULL, quote_quantity REAL NOT NULL, commission REAL NOT NULL, commission_asset TEXT NOT NULL, timestamp INTEGER NOT NULL, UNIQUE(environment, symbol, trade_id))")
            .execute(&self.pool).await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_exchange_fills_order ON exchange_fills(environment, symbol, exchange_order_id)")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS exchange_trade_records (id INTEGER PRIMARY KEY, environment TEXT NOT NULL, symbol TEXT NOT NULL, exchange_order_id INTEGER NOT NULL, UNIQUE(environment, symbol, exchange_order_id))")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS risk_state (id INTEGER PRIMARY KEY, environment TEXT NOT NULL, symbol TEXT NOT NULL, utc_day_start INTEGER NOT NULL, halted INTEGER NOT NULL, reason TEXT, daily_realized_pnl REAL NOT NULL, entries_today INTEGER NOT NULL, consecutive_losses INTEGER NOT NULL, updated_at INTEGER NOT NULL, UNIQUE(environment, symbol))")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS testnet_budget (symbol TEXT PRIMARY KEY, capital TEXT NOT NULL, initial_cash TEXT NOT NULL, initial_quantity TEXT NOT NULL, initial_cost TEXT NOT NULL, started_at INTEGER NOT NULL, snapshot_start_id INTEGER NOT NULL, flow_start_id INTEGER NOT NULL)")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS testnet_budget_flows (symbol TEXT NOT NULL, trade_id INTEGER NOT NULL, timestamp INTEGER NOT NULL, quote_delta TEXT NOT NULL, base_delta TEXT NOT NULL, PRIMARY KEY(symbol, trade_id))")
            .execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS testnet_realized_fills (symbol TEXT NOT NULL, trade_id INTEGER NOT NULL, timestamp INTEGER NOT NULL, pnl REAL NOT NULL, PRIMARY KEY(symbol,trade_id))").execute(&self.pool).await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_testnet_realized_time ON testnet_realized_fills(symbol,timestamp)").execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS testnet_reconciling (symbol TEXT PRIMARY KEY)")
            .execute(&self.pool)
            .await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS testnet_replay (symbol TEXT PRIMARY KEY, next_id INTEGER NOT NULL, quantity TEXT NOT NULL, cost TEXT NOT NULL)").execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS testnet_order_totals (symbol TEXT NOT NULL, order_id INTEGER NOT NULL, totals TEXT NOT NULL, PRIMARY KEY(symbol, order_id))").execute(&self.pool).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS exchange_summary_links (environment TEXT NOT NULL, symbol TEXT NOT NULL, order_id INTEGER NOT NULL, trade_row INTEGER NOT NULL UNIQUE REFERENCES trades(id), PRIMARY KEY(environment,symbol,order_id))").execute(&self.pool).await?;
        sqlx::query(TRADING_CONTROLS_SCHEMA)
            .execute(&self.pool)
            .await?;
        sqlx::query("PRAGMA optimize").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn budget(&self, symbol: &str) -> Result<Option<BudgetRow>> {
        Ok(sqlx::query_as("SELECT capital, initial_cash, initial_quantity, initial_cost, started_at, snapshot_start_id, flow_start_id FROM testnet_budget WHERE symbol=?")
            .bind(symbol).fetch_optional(&self.pool).await?)
    }

    pub async fn initialize_budget(
        &self,
        symbol: &str,
        capital: Decimal,
        quantity: Decimal,
        price: Decimal,
        entry: Decimal,
        timestamp: i64,
    ) -> Result<()> {
        if let Some(existing) = self.budget(symbol).await? {
            if Decimal::from_str(&existing.capital)? != capital {
                bail!(
                    "BOT_TESTNET_BUDGET differs from the persisted budget {}; restore that setting (restarts do not reset capital)",
                    existing.capital
                );
            }
            return Ok(());
        }
        let cash = capital - quantity * price;
        if cash < Decimal::ZERO {
            bail!(
                "existing tracked position exceeds BOT_TESTNET_BUDGET; budget was not initialized"
            );
        }
        sqlx::query("INSERT INTO testnet_budget(symbol, capital, initial_cash, initial_quantity, initial_cost, started_at, snapshot_start_id, flow_start_id) VALUES (?, ?, ?, ?, ?, ?, (SELECT COALESCE(MAX(id), 0) FROM equity_snapshots), (SELECT COALESCE(MAX(rowid), 0) FROM testnet_budget_flows))")
            .bind(symbol).bind(capital.to_string()).bind(cash.to_string())
            .bind(quantity.to_string()).bind((quantity * entry).to_string()).bind(timestamp)
            .execute(&self.pool).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn record_budget_flow(
        &self,
        symbol: &str,
        trade_id: i64,
        timestamp: i64,
        quote_delta: Decimal,
        base_delta: Decimal,
    ) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO testnet_budget_flows(symbol, trade_id, timestamp, quote_delta, base_delta) VALUES (?, ?, ?, ?, ?)")
            .bind(symbol).bind(trade_id).bind(timestamp).bind(quote_delta.to_string())
            .bind(base_delta.to_string()).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn budget_balance(&self, symbol: &str) -> Result<Option<BudgetBalance>> {
        let Some(budget) = self.budget(symbol).await? else {
            return Ok(None);
        };
        let mut balance = BudgetBalance {
            cash: Decimal::from_str(&budget.initial_cash)?,
            quantity: Decimal::from_str(&budget.initial_quantity)?,
            cost: Decimal::from_str(&budget.initial_cost)?,
        };
        let flows: Vec<(String, String)> = sqlx::query_as("SELECT quote_delta, base_delta FROM testnet_budget_flows WHERE symbol=? AND timestamp>=? AND rowid>? ORDER BY timestamp, trade_id")
            .bind(symbol).bind(budget.started_at).bind(budget.flow_start_id).fetch_all(&self.pool).await?;
        for (quote, base) in flows {
            let quote = Decimal::from_str(&quote)?;
            let base = Decimal::from_str(&base)?;
            balance.cash += quote;
            if base > Decimal::ZERO {
                balance.cost -= quote;
                balance.quantity += base;
            } else if balance.quantity > Decimal::ZERO {
                let debit = (-base).min(balance.quantity);
                balance.cost -= balance.cost / balance.quantity * debit;
                balance.quantity -= debit;
            }
        }
        Ok(Some(balance))
    }

    pub async fn budget_equity(&self, symbol: &str, limit: i64) -> Result<Vec<EquityRow>> {
        let budget = self
            .budget(symbol)
            .await?
            .context("budget not initialized")?;
        let mut rows = sqlx::query_as::<_, EquityRow>("SELECT timestamp, cash, equity, position_quantity, price FROM equity_snapshots WHERE id>? ORDER BY id DESC LIMIT ?")
            .bind(budget.snapshot_start_id).bind(limit).fetch_all(&self.pool).await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn record_candle(&self, symbol: &str, interval: &str, candle: &Candle) -> Result<()> {
        sqlx::query("INSERT INTO candles(symbol, interval, close_time, close, open, high, low, volume) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(symbol, interval, close_time) DO UPDATE SET close=excluded.close, open=excluded.open, high=excluded.high, low=excluded.low, volume=excluded.volume")
            .bind(symbol).bind(interval).bind(candle.close_time).bind(candle.close)
            .bind(candle.open).bind(candle.high).bind(candle.low).bind(candle.volume)
            .execute(&self.pool).await?;
        Ok(())
    }

    pub async fn record_trade(&self, symbol: &str, trade: &Trade) -> Result<()> {
        sqlx::query("INSERT INTO trades(timestamp, symbol, side, price, quantity, fee, realized_pnl, reason) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(trade.timestamp).bind(symbol).bind(trade.side).bind(trade.price)
            .bind(trade.quantity).bind(trade.fee).bind(trade.realized_pnl).bind(trade.reason)
            .execute(&self.pool).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn record_exchange_trade_once(
        &self,
        environment: &str,
        symbol: &str,
        exchange_order_id: i64,
        trade: &Trade,
    ) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        let inserted = sqlx::query("INSERT OR IGNORE INTO exchange_trade_records(environment, symbol, exchange_order_id) VALUES (?, ?, ?)")
            .bind(environment).bind(symbol).bind(exchange_order_id)
            .execute(&mut *transaction).await?.rows_affected() == 1;
        if inserted {
            let row = sqlx::query("INSERT INTO trades(timestamp, symbol, side, price, quantity, fee, realized_pnl, reason) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
                .bind(trade.timestamp).bind(symbol).bind(trade.side).bind(trade.price)
                .bind(trade.quantity).bind(trade.fee).bind(trade.realized_pnl).bind(trade.reason)
                .execute(&mut *transaction).await?.last_insert_rowid();
            sqlx::query("INSERT INTO exchange_summary_links VALUES(?,?,?,?)")
                .bind(environment)
                .bind(symbol)
                .bind(exchange_order_id)
                .bind(row)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(inserted)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_exchange_order(
        &self,
        environment: &str,
        symbol: &str,
        exchange_order_id: i64,
        client_order_id: &str,
        side: &str,
        status: &str,
        executed_quantity: f64,
        quote_quantity: f64,
        timestamp: i64,
    ) -> Result<()> {
        sqlx::query("INSERT INTO exchange_orders(environment, symbol, exchange_order_id, client_order_id, side, status, executed_quantity, quote_quantity, timestamp) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(environment, exchange_order_id) DO UPDATE SET status=excluded.status, executed_quantity=excluded.executed_quantity, quote_quantity=excluded.quote_quantity")
            .bind(environment).bind(symbol).bind(exchange_order_id).bind(client_order_id)
            .bind(side).bind(status).bind(executed_quantity).bind(quote_quantity).bind(timestamp)
            .execute(&self.pool).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn exchange_order_status(
        &self,
        environment: &str,
        exchange_order_id: i64,
    ) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT status FROM exchange_orders WHERE environment=? AND exchange_order_id=?",
        )
        .bind(environment)
        .bind(exchange_order_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn recent_exchange_fills(&self, limit: i64) -> Result<Vec<ExchangeFillRow>> {
        Ok(sqlx::query_as("SELECT trade_id, exchange_order_id AS order_id, symbol, price, quantity, quote_quantity, commission, commission_asset, timestamp FROM exchange_fills ORDER BY timestamp DESC, trade_id DESC LIMIT ?")
            .bind(limit).fetch_all(&self.pool).await?)
    }

    pub async fn evaluate_risk(
        &self,
        environment: &str,
        symbol: &str,
        timestamp: i64,
        limits: RiskLimits,
    ) -> Result<RiskStatusRow> {
        const UTC_DAY_MS: i64 = 86_400_000;
        let utc_day_start = timestamp.div_euclid(UTC_DAY_MS) * UTC_DAY_MS;
        // Replayed sell fills belong to their execution day, including when
        // one order spans midnight. Keep unreplayed legacy/paper summaries.
        let daily_realized_pnl: f64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(pnl),0.0) FROM (
                SELECT realized_pnl AS pnl FROM trades t
                WHERE symbol=?1 AND side='SELL' AND timestamp>=?2 AND timestamp<?3
                AND NOT EXISTS (
                    SELECT 1 FROM exchange_summary_links l JOIN testnet_order_totals o
                    ON l.symbol=o.symbol AND l.order_id=o.order_id
                    WHERE ?4 IN ('testnet','live') AND l.environment=?4 AND l.trade_row=t.id)
                UNION ALL
                SELECT pnl FROM testnet_realized_fills
                WHERE ?4 IN ('testnet','live') AND symbol=?1 AND timestamp>=?2 AND timestamp<?3)",
        )
        .bind(symbol)
        .bind(utc_day_start)
        .bind(utc_day_start + UTC_DAY_MS)
        .bind(environment)
        .fetch_one(&self.pool)
        .await?;
        let entries_today: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM trades WHERE symbol=? AND side='BUY' AND timestamp>=? AND timestamp<?")
            .bind(symbol).bind(utc_day_start).bind(utc_day_start + UTC_DAY_MS)
            .fetch_one(&self.pool).await?;
        let recent_exits: Vec<f64> = sqlx::query_scalar("SELECT realized_pnl FROM trades WHERE symbol=? AND side='SELL' AND timestamp>=? AND timestamp<? ORDER BY timestamp DESC, id DESC")
            .bind(symbol).bind(utc_day_start).bind(utc_day_start + UTC_DAY_MS)
            .fetch_all(&self.pool).await?;
        let consecutive_losses = recent_exits.iter().take_while(|pnl| **pnl < 0.0).count() as i64;
        let previous = self.risk_status(environment, symbol).await?;
        let persistent_reason = previous
            .filter(|state| state.utc_day_start == utc_day_start && state.halted)
            .and_then(|state| state.reason);
        let reason = persistent_reason.or_else(|| {
            if daily_realized_pnl <= -limits.max_daily_loss_quote {
                Some(format!(
                    "daily realized PnL {daily_realized_pnl:.8} reached loss limit -{:.8}",
                    limits.max_daily_loss_quote
                ))
            } else if entries_today >= limits.max_entries_per_day {
                Some(format!(
                    "daily entry limit reached: {entries_today}/{}",
                    limits.max_entries_per_day
                ))
            } else if consecutive_losses >= limits.max_consecutive_losses {
                Some(format!(
                    "consecutive loss limit reached: {consecutive_losses}/{}",
                    limits.max_consecutive_losses
                ))
            } else {
                None
            }
        });
        let state = RiskStatusRow {
            environment: environment.into(),
            symbol: symbol.into(),
            utc_day_start,
            halted: reason.is_some(),
            reason,
            daily_realized_pnl,
            entries_today,
            consecutive_losses,
            updated_at: timestamp,
        };
        sqlx::query("INSERT INTO risk_state(environment, symbol, utc_day_start, halted, reason, daily_realized_pnl, entries_today, consecutive_losses, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(environment, symbol) DO UPDATE SET utc_day_start=excluded.utc_day_start, halted=excluded.halted, reason=excluded.reason, daily_realized_pnl=excluded.daily_realized_pnl, entries_today=excluded.entries_today, consecutive_losses=excluded.consecutive_losses, updated_at=excluded.updated_at")
            .bind(&state.environment).bind(&state.symbol).bind(state.utc_day_start)
            .bind(state.halted).bind(&state.reason).bind(state.daily_realized_pnl)
            .bind(state.entries_today).bind(state.consecutive_losses).bind(state.updated_at)
            .execute(&self.pool).await?;
        Ok(state)
    }

    pub async fn risk_status(
        &self,
        environment: &str,
        symbol: &str,
    ) -> Result<Option<RiskStatusRow>> {
        Ok(sqlx::query_as("SELECT environment, symbol, utc_day_start, halted, reason, daily_realized_pnl, entries_today, consecutive_losses, updated_at FROM risk_state WHERE environment=? AND symbol=?")
            .bind(environment).bind(symbol).fetch_optional(&self.pool).await?)
    }

    pub async fn begin_oco(&self, symbol: &str, prefix: &str) -> Result<String> {
        Ok(sqlx::query_scalar("INSERT INTO pending_testnet_oco(symbol, client_id) VALUES (?, ? || 'O' || lower(hex(randomblob(12)))) RETURNING client_id")
            .bind(symbol).bind(prefix).fetch_one(&self.pool).await?)
    }

    pub async fn pending_oco(&self, symbol: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT client_id FROM pending_testnet_oco WHERE symbol=?")
                .bind(symbol)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn finish_oco(&self, symbol: &str, client_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM pending_testnet_oco WHERE symbol=? AND client_id=?")
            .bind(symbol)
            .bind(client_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn save_protection_risk(&self, symbol: &str, stop: f64, target: f64) -> Result<()> {
        sqlx::query("INSERT INTO protection_risk(symbol, stop_fraction, target_fraction) VALUES (?, ?, ?) ON CONFLICT(symbol) DO UPDATE SET stop_fraction=excluded.stop_fraction, target_fraction=excluded.target_fraction")
            .bind(symbol).bind(stop).bind(target).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn protection_risk(&self, symbol: &str) -> Result<Option<(f64, f64)>> {
        Ok(sqlx::query_as(
            "SELECT stop_fraction, target_fraction FROM protection_risk WHERE symbol=?",
        )
        .bind(symbol)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn record_triggers(&self, levels: Option<(f64, f64)>) -> Result<()> {
        sqlx::query("INSERT INTO position_risk(id,stop,target) VALUES(1,?,?) ON CONFLICT(id) DO UPDATE SET stop=excluded.stop,target=excluded.target")
            .bind(levels.map(|x|x.0)).bind(levels.map(|x|x.1)).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn save_state(
        &self,
        timestamp: i64,
        state: TraderState,
        last_price: f64,
        equity: f64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO position_risk(id, entry_fee, stop, target) VALUES(1, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET entry_fee=excluded.entry_fee, stop=excluded.stop, target=excluded.target")
            .bind(state.entry_fee).bind(state.stop).bind(state.target).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO equity_snapshots(timestamp, cash, equity, position_quantity, price) VALUES (?, ?, ?, ?, ?)")
            .bind(timestamp).bind(state.cash).bind(equity).bind(state.position_quantity).bind(last_price)
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO bot_state(id, cash, position_quantity, entry_price, last_price, equity, updated_at) VALUES (1, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET cash=excluded.cash, position_quantity=excluded.position_quantity, entry_price=excluded.entry_price, last_price=excluded.last_price, equity=excluded.equity, updated_at=excluded.updated_at")
            .bind(state.cash).bind(state.position_quantity).bind(state.entry_price)
            .bind(last_price).bind(equity).bind(timestamp).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn load_trader_state(&self) -> Result<Option<TraderState>> {
        let row = sqlx::query_as::<_, StatusRow>("SELECT cash, position_quantity, entry_price, last_price, equity, updated_at FROM bot_state WHERE id=1")
            .fetch_optional(&self.pool).await?;
        let risk: Option<(Option<f64>, Option<f64>, Option<f64>)> =
            sqlx::query_as("SELECT entry_fee, stop, target FROM position_risk WHERE id=1")
                .fetch_optional(&self.pool)
                .await?;
        let (entry_fee, stop, target) = risk.unwrap_or_default();
        Ok(row.map(|row| TraderState {
            entry_fee,
            stop,
            target,
            cash: row.cash,
            position_quantity: row.position_quantity,
            entry_price: row.entry_price,
        }))
    }

    pub async fn status(&self) -> Result<Option<StatusRow>> {
        Ok(sqlx::query_as("SELECT cash, position_quantity, entry_price, last_price, equity, updated_at FROM bot_state WHERE id=1")
            .fetch_optional(&self.pool).await?)
    }

    pub async fn recent_trades(&self, limit: i64) -> Result<Vec<TradeRow>> {
        Ok(sqlx::query_as("SELECT id, timestamp, symbol, side, price, quantity, fee, realized_pnl, reason FROM trades ORDER BY timestamp DESC LIMIT ?")
            .bind(limit).fetch_all(&self.pool).await?)
    }

    pub async fn recent_equity(&self, limit: i64) -> Result<Vec<EquityRow>> {
        let mut rows: Vec<EquityRow> = sqlx::query_as("SELECT timestamp, cash, equity, position_quantity, price FROM equity_snapshots ORDER BY timestamp DESC LIMIT ?")
            .bind(limit).fetch_all(&self.pool).await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn recent_candles(
        &self,
        symbol: &str,
        interval: &str,
        limit: i64,
    ) -> Result<Vec<CandleRow>> {
        let mut rows: Vec<CandleRow> = sqlx::query_as("SELECT close_time, close FROM candles WHERE symbol=? AND interval=? ORDER BY close_time DESC LIMIT ?")
            .bind(symbol).bind(interval).bind(limit).fetch_all(&self.pool).await?;
        rows.reverse();
        Ok(rows)
    }

    pub async fn latest_candle_time(&self, symbol: &str, interval: &str) -> Result<Option<i64>> {
        Ok(
            sqlx::query_scalar("SELECT MAX(close_time) FROM candles WHERE symbol=? AND interval=?")
                .bind(symbol)
                .bind(interval)
                .fetch_one(&self.pool)
                .await?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn budget_activation_boundary_counts_new_fills_in_same_millisecond() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.record_budget_flow("BTCUSDT", 1, 100, Decimal::from(-10), Decimal::new(1, 1))
            .await
            .unwrap();
        db.initialize_budget(
            "BTCUSDT",
            Decimal::from(100),
            Decimal::new(1, 1),
            Decimal::from(100),
            Decimal::from(100),
            100,
        )
        .await
        .unwrap();
        // Existing fill at the boundary is adopted, not debited twice.
        db.record_budget_flow("BTCUSDT", 1, 100, Decimal::from(-10), Decimal::new(1, 1))
            .await
            .unwrap();
        // New fill in that same millisecond must still be counted.
        db.record_budget_flow("BTCUSDT", 2, 100, Decimal::from(-20), Decimal::new(2, 1))
            .await
            .unwrap();
        // Older history discovered later must not be charged to the new budget.
        db.record_budget_flow("BTCUSDT", 3, 90, Decimal::from(-50), Decimal::new(5, 1))
            .await
            .unwrap();
        let result = db.budget_balance("BTCUSDT").await.unwrap().unwrap();
        assert_eq!(result.cash, Decimal::from(70));
        assert_eq!(result.quantity, Decimal::new(3, 1));
    }

    #[tokio::test]
    async fn budget_adopts_existing_position_and_accounts_for_round_trip_once() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        // Historic cash flows are outside the new budget's lifetime.
        db.record_budget_flow("BTCUSDT", 1, 99, Decimal::from(-500), Decimal::from(5))
            .await
            .unwrap();
        db.initialize_budget(
            "BTCUSDT",
            Decimal::from(100),
            Decimal::new(2, 1),
            Decimal::from(100),
            Decimal::from(90),
            100,
        )
        .await
        .unwrap();
        let initial = db.budget_balance("BTCUSDT").await.unwrap().unwrap();
        assert_eq!(initial.cash, Decimal::from(80));
        assert_eq!(
            initial.cash + initial.quantity * Decimal::from(100),
            Decimal::from(100)
        );
        // Sell the adopted position for 22, less 0.022 quote commission.
        for _ in 0..2 {
            db.record_budget_flow(
                "BTCUSDT",
                2,
                101,
                Decimal::new(21978, 3),
                Decimal::new(-2, 1),
            )
            .await
            .unwrap();
        }
        let result = db.budget_balance("BTCUSDT").await.unwrap().unwrap();
        assert_eq!(result.cash, Decimal::new(101978, 3));
        assert_eq!(result.quantity, Decimal::ZERO);
        assert_eq!(result.cost, Decimal::ZERO);
        db.initialize_budget(
            "BTCUSDT",
            Decimal::from(100),
            Decimal::ZERO,
            Decimal::from(100),
            Decimal::ZERO,
            200,
        )
        .await
        .unwrap();
        assert_eq!(
            db.budget_balance("BTCUSDT").await.unwrap().unwrap().cash,
            result.cash
        );
        assert!(
            db.initialize_budget(
                "ETHUSDT",
                Decimal::from(100),
                Decimal::from(2),
                Decimal::from(100),
                Decimal::from(100),
                200
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn sqlite_connections_enable_safety_pragmas() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        assert_eq!(busy_timeout, 5_000);
        assert_eq!(foreign_keys, 1);
    }

    #[tokio::test]
    async fn exchange_trade_summary_is_idempotent_by_order_id() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let trade = Trade {
            timestamp: 1,
            side: "SELL",
            price: 100.0,
            quantity: 0.1,
            fee: 0.01,
            realized_pnl: 1.0,
            reason: "test",
        };
        assert!(
            database
                .record_exchange_trade_once("testnet", "BTCUSDT", 42, &trade)
                .await
                .unwrap()
        );
        assert!(
            !database
                .record_exchange_trade_once("testnet", "BTCUSDT", 42, &trade)
                .await
                .unwrap()
        );
        assert_eq!(database.recent_trades(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn risk_halt_persists_until_next_utc_day() {
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let day = 86_400_000;
        database
            .record_trade(
                "BTCUSDT",
                &Trade {
                    timestamp: day + 1,
                    side: "SELL",
                    price: 100.0,
                    quantity: 0.1,
                    fee: 0.0,
                    realized_pnl: -6.0,
                    reason: "test loss",
                },
            )
            .await
            .unwrap();
        let limits = RiskLimits {
            max_daily_loss_quote: 5.0,
            max_entries_per_day: 10,
            max_consecutive_losses: 3,
        };
        let halted = database
            .evaluate_risk("testnet", "BTCUSDT", day + 2, limits)
            .await
            .unwrap();
        assert!(halted.halted);
        let next_day = database
            .evaluate_risk("testnet", "BTCUSDT", day * 2, limits)
            .await
            .unwrap();
        assert!(!next_day.halted);
        assert_eq!(next_day.daily_realized_pnl, 0.0);
    }

    #[tokio::test]
    async fn risk_limits_cover_entries_and_consecutive_losses() {
        let entry_database = Database::connect("sqlite::memory:").await.unwrap();
        let limits = RiskLimits {
            max_daily_loss_quote: 100.0,
            max_entries_per_day: 2,
            max_consecutive_losses: 2,
        };
        for timestamp in [1, 2] {
            entry_database
                .record_trade(
                    "BTCUSDT",
                    &Trade {
                        timestamp,
                        side: "BUY",
                        price: 100.0,
                        quantity: 0.1,
                        fee: 0.0,
                        realized_pnl: 0.0,
                        reason: "test entry",
                    },
                )
                .await
                .unwrap();
        }
        let entry_halt = entry_database
            .evaluate_risk("testnet", "BTCUSDT", 3, limits)
            .await
            .unwrap();
        assert!(entry_halt.halted);
        assert_eq!(entry_halt.entries_today, 2);

        let loss_database = Database::connect("sqlite::memory:").await.unwrap();
        for timestamp in [1, 2] {
            loss_database
                .record_trade(
                    "BTCUSDT",
                    &Trade {
                        timestamp,
                        side: "SELL",
                        price: 100.0,
                        quantity: 0.1,
                        fee: 0.0,
                        realized_pnl: -1.0,
                        reason: "test loss",
                    },
                )
                .await
                .unwrap();
        }
        let loss_halt = loss_database
            .evaluate_risk("testnet", "BTCUSDT", 3, limits)
            .await
            .unwrap();
        assert!(loss_halt.halted);
        assert_eq!(loss_halt.consecutive_losses, 2);
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;
    #[tokio::test]
    async fn position_risk_round_trip_and_clear() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let state = TraderState {
            cash: 500.0,
            position_quantity: Some(5.0),
            entry_price: Some(100.0),
            entry_fee: Some(0.5),
            stop: Some(96.0),
            target: Some(106.0),
        };
        db.save_state(1, state, 100.0, 1000.0).await.unwrap();
        let loaded = db.load_trader_state().await.unwrap().unwrap();
        assert_eq!(
            (loaded.stop, loaded.target, loaded.entry_fee),
            (Some(96.0), Some(106.0), Some(0.5))
        );
        db.save_state(
            2,
            TraderState {
                cash: 1000.0,
                position_quantity: None,
                entry_price: None,
                entry_fee: None,
                stop: None,
                target: None,
            },
            100.0,
            1000.0,
        )
        .await
        .unwrap();
        assert_eq!(db.load_trader_state().await.unwrap().unwrap().stop, None);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use crate::config::Config;

    #[tokio::test]
    async fn paired_databases_reject_another_symbol_single_mode_and_refunding() {
        let mut c = Config::default_for_test();
        let path = std::env::temp_dir().join(format!(
            "crux-pair-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        c.database_url = format!("sqlite://{}?mode=rwc", path.display());
        c.paired = true;
        let db = Database::connect_for(&c).await.unwrap();
        db.pool.close().await;
        let mut other = c.clone();
        other.symbol = "SOLUSDT".into();
        assert!(Database::connect_for(&other).await.is_err());
        other = c.clone();
        other.paired = false;
        assert!(Database::connect_for(&other).await.is_err());
        other = c.clone();
        other.starting_cash *= 2.;
        assert!(Database::connect_for(&other).await.is_err());
        Database::connect_for(&c).await.unwrap().pool.close().await;
        std::fs::remove_file(path).unwrap();
    }
}
