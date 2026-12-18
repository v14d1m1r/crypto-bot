use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sqlx::FromRow;

use crate::database::Database;

#[derive(Debug, Serialize, FromRow)]
pub struct TradingControl {
    pub paused: bool,
    pub peak_equity: Option<f64>,
    pub equity: Option<f64>,
    pub drawdown: f64,
    pub drawdown_halted: bool,
    pub updated_at: i64,
}

impl TradingControl {
    pub fn entry_block(&self) -> Option<&'static str> {
        if self.paused {
            Some("operator pause is active")
        } else if self.drawdown_halted {
            Some("equity drawdown limit reached; operator reset required")
        } else if self.equity.is_none() {
            Some("equity control has no sample")
        } else {
            None
        }
    }
}

impl Database {
    pub async fn trading_control(
        &self,
        environment: &str,
        symbol: &str,
    ) -> Result<Option<TradingControl>> {
        Ok(sqlx::query_as("SELECT paused,peak_equity,equity,drawdown,drawdown_halted,updated_at FROM trading_controls WHERE environment=? AND symbol=?")
            .bind(environment).bind(symbol).fetch_optional(&self.pool).await?)
    }

    pub async fn set_paused(&self, environment: &str, symbol: &str, paused: bool) -> Result<()> {
        sqlx::query("INSERT INTO trading_controls(environment,symbol,paused) VALUES(?,?,?) ON CONFLICT(environment,symbol) DO UPDATE SET paused=excluded.paused")
            .bind(environment).bind(symbol).bind(paused).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn observe_equity(
        &self,
        environment: &str,
        symbol: &str,
        equity: f64,
        limit: f64,
        timestamp: i64,
    ) -> Result<TradingControl> {
        ensure!(
            equity.is_finite() && equity >= 0.0,
            "invalid equity observation"
        );
        ensure!(
            limit.is_finite() && limit > 0.0 && limit < 1.0,
            "invalid drawdown limit"
        );
        // One write preserves a concurrent operator pause. A halt stays latched
        // across new highs, UTC midnight, reconnects and configuration changes.
        sqlx::query("INSERT INTO trading_controls(environment,symbol,peak_equity,equity,drawdown,drawdown_halted,updated_at)
            VALUES(?1,?2,max(?3,0.00000001),?3,CASE WHEN ?3=0 THEN 1.0 ELSE 0.0 END,?3=0,?5)
            ON CONFLICT(environment,symbol) DO UPDATE SET
                peak_equity=max(coalesce(peak_equity,0.00000001),excluded.peak_equity),
                equity=excluded.equity,
                drawdown=max(0.0,1.0-excluded.equity/max(coalesce(peak_equity,0.00000001),excluded.peak_equity)),
                drawdown_halted=drawdown_halted OR excluded.equity<=max(coalesce(peak_equity,0.00000001),excluded.peak_equity)*(1.0-?4),
                updated_at=excluded.updated_at
            WHERE excluded.updated_at>=updated_at")
            .bind(environment).bind(symbol).bind(equity).bind(limit).bind(timestamp).execute(&self.pool).await?;
        self.trading_control(environment, symbol)
            .await?
            .context("missing equity control")
    }

    pub async fn reset_drawdown(
        &self,
        environment: &str,
        symbol: &str,
        now: i64,
        max_age_ms: i64,
    ) -> Result<()> {
        // Reset and resume are separate operations so acknowledgement never
        // releases entries before the operator inspects the new baseline.
        let result = sqlx::query("UPDATE trading_controls SET peak_equity=equity,drawdown=0,drawdown_halted=0
            WHERE environment=? AND symbol=? AND paused=1 AND equity>0 AND updated_at<=? AND updated_at>=?")
            .bind(environment).bind(symbol).bind(now).bind(now.saturating_sub(max_age_ms))
            .execute(&self.pool).await?;
        ensure!(
            result.rows_affected() == 1,
            "pause first and wait for a fresh positive equity sample before resetting drawdown"
        );
        Ok(())
    }
}

pub async fn command(action: &str, markets: Vec<crate::config::Config>) -> Result<()> {
    use crate::config::ExecutionMode;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    let mut states = Vec::new();
    let mut errors = Vec::new();
    for config in markets {
        let db = match Database::connect_for(&config).await {
            Ok(db) => db,
            Err(err) if action == "pause" => {
                errors.push(format!("{}: {err}", config.symbol));
                continue;
            }
            Err(err) => return Err(err),
        };
        let environment = config.mode.to_string();
        if action == "resume" && config.mode == ExecutionMode::Live {
            ensure!(
                config.live_trading_enabled,
                "live resume requires BOT_LIVE_TRADING=I_ACCEPT_REAL_ORDERS"
            );
            let budget = db
                .budget(&config.symbol)
                .await?
                .context("verify the paused live service before resuming")?;
            ensure!(
                Some(budget.capital.parse::<rust_decimal::Decimal>()?) == config.live_budget,
                "restore the persisted live budget"
            );
            let control = db
                .trading_control(&environment, &config.symbol)
                .await?
                .context("missing controls")?;
            ensure!(
                control.equity.is_some()
                    && !config.candle_is_stale(control.updated_at, now)
                    && !control.drawdown_halted,
                "{} equity is stale or halted",
                config.symbol
            );
        }
        states.push((db, config, environment));
    }
    let mut results = Vec::new();
    for (db, c, env) in &states {
        match action {
            "resume" => {
                if let Err(err) = db.set_paused(env, &c.symbol, false).await {
                    for (db, c, env) in &states {
                        if let Err(error) = db.set_paused(env, &c.symbol, true).await {
                            tracing::error!(%error,symbol=%c.symbol,"could not restore pause");
                        }
                    }
                    return Err(err);
                }
            }
            "pause" => {
                if let Err(err) = db.set_paused(env, &c.symbol, true).await {
                    errors.push(format!("{}: {err}", c.symbol));
                    continue;
                }
            }
            "drawdown-reset"
                if !c.paired
                    || db
                        .trading_control(env, &c.symbol)
                        .await?
                        .is_some_and(|x| x.drawdown_halted) =>
            {
                db.reset_drawdown(
                    env,
                    &c.symbol,
                    now,
                    c.stale_data_seconds.saturating_mul(1000),
                )
                .await?;
            }
            _ => {}
        }
    }
    ensure!(errors.is_empty(), "pause incomplete: {}", errors.join(", "));
    for (db, c, env) in &states {
        let control = db.trading_control(env, &c.symbol).await?;
        results.push(serde_json::json!({
            "environment":env,"symbol":c.symbol,"max_drawdown":c.max_drawdown,
            "entry_block":control.as_ref().and_then(|x|x.entry_block()),"control":control
        }));
    }
    let result = if results.len() == 1 {
        results.remove(0)
    } else {
        serde_json::json!(results)
    };
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pause_and_drawdown_survive_reopen_and_need_separate_reset_and_resume() {
        let path = std::env::temp_dir().join(format!(
            "crux-controls-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let db = Database::connect(&url).await.unwrap();
        db.set_paused("testnet", "BTCUSDT", true).await.unwrap();
        let first = db
            .observe_equity("testnet", "BTCUSDT", 100.0, 0.05, 1000)
            .await
            .unwrap();
        assert!(first.paused);
        db.observe_equity("testnet", "BTCUSDT", 120.0, 0.05, 2000)
            .await
            .unwrap();
        let halted = db
            .observe_equity("testnet", "BTCUSDT", 114.0, 0.05, 3000)
            .await
            .unwrap();
        assert!(halted.drawdown_halted);
        db.pool.close().await;
        let db = Database::connect(&url).await.unwrap();
        db.set_paused("testnet", "BTCUSDT", false).await.unwrap();
        // A new UTC day, an equity recovery and a larger configured limit do
        // not clear the persistent drawdown latch.
        let recovered = db
            .observe_equity("testnet", "BTCUSDT", 125.0, 0.10, 86_400_000)
            .await
            .unwrap();
        assert!(recovered.drawdown_halted && !recovered.paused);
        assert!(
            db.reset_drawdown("testnet", "BTCUSDT", 86_400_000, 5000)
                .await
                .is_err()
        );
        db.set_paused("testnet", "BTCUSDT", true).await.unwrap();
        assert!(
            db.reset_drawdown("testnet", "BTCUSDT", 86_500_000, 5000)
                .await
                .is_err()
        );
        db.reset_drawdown("testnet", "BTCUSDT", 86_400_001, 5000)
            .await
            .unwrap();
        let reset = db
            .trading_control("testnet", "BTCUSDT")
            .await
            .unwrap()
            .unwrap();
        assert!(reset.paused && !reset.drawdown_halted);
        assert_eq!(reset.peak_equity, Some(125.0));
        db.set_paused("testnet", "BTCUSDT", false).await.unwrap();
        assert!(
            db.trading_control("testnet", "BTCUSDT")
                .await
                .unwrap()
                .unwrap()
                .entry_block()
                .is_none()
        );
        db.pool.close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn stale_samples_and_concurrent_observations_cannot_undo_pause_or_peak() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.observe_equity("testnet", "BTCUSDT", 100.0, 0.05, 1000)
            .await
            .unwrap();
        let (paused, sample) = tokio::join!(
            db.set_paused("testnet", "BTCUSDT", true),
            db.observe_equity("testnet", "BTCUSDT", 110.0, 0.05, 2000)
        );
        paused.unwrap();
        sample.unwrap();
        let stale = db
            .observe_equity("testnet", "BTCUSDT", 1000.0, 0.05, 1500)
            .await
            .unwrap();
        assert!(stale.paused);
        assert_eq!(stale.peak_equity, Some(110.0));
        assert!(
            db.observe_equity("testnet", "BTCUSDT", f64::NAN, 0.05, 3000)
                .await
                .is_err()
        );
        assert!(
            !db.observe_equity("paper", "BTCUSDT", 10.0, 0.05, 2000)
                .await
                .unwrap()
                .paused
        );
    }
}
