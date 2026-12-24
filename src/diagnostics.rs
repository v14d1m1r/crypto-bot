//! Observations only. No database writes, order requests or awaited notifications.
use crate::{
    alerts::TelegramAlerter,
    config::Config,
    database::Database,
    strategy::{EntryChecks, StrategyEngine},
};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Rejection {
    close_time: i64,
    reasons: Vec<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    checks: EntryChecks,
    historical: bool,
    last_rejection: Option<Rejection>,
}

/// Startup only publishes the latest historical values. Stream callers have
/// already rejected duplicates and seeded any gaps without calling this function.
pub fn publish(
    db: &Database,
    config: &Config,
    strategy: &StrategyEngine,
    stream: Option<(&TelegramAlerter, i64)>,
) {
    let Some(checks) = strategy.checks else {
        return;
    };
    let previous = db.diagnostics.borrow().clone();
    if previous
        .as_ref()
        .is_some_and(|s| s.checks.close_time >= checks.close_time)
    {
        return;
    }
    let mut last_rejection = previous.and_then(|s| s.last_rejection);
    if let Some((alerts, now)) = stream
        && checks.bullish_cross
        && !checks.confirmed()
        && !config.expired_entry(checks.close_time, now)
    {
        let reasons = checks.failures();
        tracing::info!(symbol=%config.symbol, interval=%config.interval, close_time=checks.close_time, ?reasons, "bullish crossover rejected");
        if alerts.enabled() {
            let volume = checks
                .avg_volume20
                .filter(|v| *v > 0.)
                .map(|mean| format!("{:.2}× average", checks.volume / mean))
                .unwrap_or_else(|| "unavailable".into());
            alerts.notify(format!(
                "CRUX {} · {} · {}\nBullish EMA {}/{} crossover rejected\n{}\nClose {:.4} · EMA200 {:.4}\nRSI14 {} · Volume {}\nNo buy signal on this candle.",
                config.mode.to_string().to_uppercase(),config.symbol,config.interval,
                config.fast_ema,config.slow_ema,reasons.join("\n"),checks.close,checks.ema200,
                checks.rsi14.map(|r|format!("{r:.1}")).unwrap_or_else(||"unavailable".into()),volume));
        }
        last_rejection = Some(Rejection {
            close_time: checks.close_time,
            reasons,
        });
    }
    db.diagnostics.send_replace(Some(Snapshot {
        checks,
        historical: stream.is_none(),
        last_rejection,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        binance::Candle,
        strategy::{Signal, Variant},
    };
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};

    fn setup() -> (Config, StrategyEngine) {
        let mut config = Config::default_for_test();
        config.strategy = Variant::D;
        let mut engine = StrategyEngine::new(&config).unwrap();
        for index in 1..=201 {
            engine.on_candle(&bar(index, 100., 10.));
        }
        (config, engine)
    }

    fn bar(index: i64, close: f64, volume: f64) -> Candle {
        Candle {
            close_time: index * 60_000,
            open: close,
            high: close,
            low: close,
            close,
            volume,
        }
    }

    #[tokio::test]
    async fn warmup_replay_expired_and_confirmed_bars_do_not_record_rejections() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let (config, mut engine) = setup();
        let alerts = TelegramAlerter::default();
        let c = bar(202, 105., 10.);
        assert_eq!(engine.on_candle(&c), None);
        publish(&db, &config, &engine, None);
        let value = serde_json::to_value(db.diagnostics.borrow().clone()).unwrap();
        assert_eq!(value["historical"], true);
        assert_eq!(value["bullish_cross"], true);
        assert_eq!(value["volume_ok"], false);
        assert!(value["last_rejection"].is_null());
        for (volume, delay) in [(10., 60_001), (11., 0)] {
            let db = Database::connect("sqlite::memory:").await.unwrap();
            let (_, mut engine) = setup();
            assert_eq!(
                engine.on_candle(&bar(202, 105., volume)),
                (volume > 10.).then_some(Signal::Buy)
            );
            publish(&db, &config, &engine, Some((&alerts, c.close_time + delay)));
            assert!(
                db.diagnostics
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .last_rejection
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn rejected_cross_alert_is_unique_and_retained_on_the_next_bar() {
        let (tx, mut messages) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route(
            "/botexample/sendMessage",
            post(move |Json(body): Json<Value>| async move {
                tx.send(body).unwrap();
                Json(json!({"ok":true}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut config, mut engine) = setup();
        config.telegram_api_base = format!("http://{}", listener.local_addr().unwrap());
        config.telegram_bot_token = Some("example".into());
        config.telegram_chat_id = Some("test".into());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let alerts = TelegramAlerter::from_config(&config);
        publish(&db, &config, &engine, None);
        for i in [202, 202, 203] {
            let c = bar(i, 105., 9.);
            assert_eq!(engine.on_candle(&c), None);
            publish(&db, &config, &engine, Some((&alerts, c.close_time)));
        }
        alerts.flush().await;
        let body = messages.try_recv().unwrap();
        let text = body["text"].as_str().unwrap();
        assert!(
            text.contains("BTCUSDT")
                && text.contains("Volume did not exceed")
                && text.contains("PAPER")
        );
        assert!(!text.contains("RSI14 did not exceed"));
        assert!(messages.try_recv().is_err());
        let state = db.diagnostics.borrow().clone().unwrap();
        assert!(!state.checks.bullish_cross);
        assert_eq!(state.last_rejection.unwrap().close_time, 202 * 60_000);
        server.abort();
    }
}
