//! Recover owned fills in exchange trade-ID order. The position, order summaries,
//! budget flows and next unread ID commit together, including on reconnect.
use super::*;
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use std::collections::BTreeMap;

#[derive(Default, Serialize, Deserialize)]
struct Totals {
    base: Decimal,
    quote: Decimal,
    fee: Decimal,
    pnl: Decimal,
    timestamp: i64,
}

impl Totals {
    fn verify(&self, order: &OrderResponse) -> Result<()> {
        let quote = Decimal::from_str(&order.cummulative_quote_qty)?;
        anyhow::ensure!(
            self.base == Decimal::from_str(&order.executed_qty)?
                && (quote < Decimal::ZERO || self.quote == quote),
            "incomplete fills for order {}: local base={}, exchange base={}, local quote={}, exchange quote={}; trading suspended (check Testnet reset history)",
            order.order_id,
            self.base,
            order.executed_qty,
            self.quote,
            quote
        );
        Ok(())
    }
}

async fn load_totals(db: &mut SqliteConnection, symbol: &str, id: i64) -> Result<Totals> {
    let json: Option<String> =
        sqlx::query_scalar("SELECT totals FROM testnet_order_totals WHERE symbol=? AND order_id=?")
            .bind(symbol)
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(json
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or_default())
}

async fn save_summary(
    db: &mut SqliteConnection,
    environment: &str,
    prefix: &str,
    symbol: &str,
    order: &OrderResponse,
    totals: &Totals,
    reason: Option<&str>,
) -> Result<()> {
    let qty = decimal_f64(totals.base)?;
    let price = decimal_f64(totals.quote / totals.base)?;
    let fee = decimal_f64(totals.fee)?;
    let pnl = decimal_f64(totals.pnl)?;
    let inserted = sqlx::query("INSERT OR IGNORE INTO exchange_trade_records(environment,symbol,exchange_order_id) VALUES(?,?,?)")
        .bind(environment).bind(symbol).bind(order.order_id).execute(&mut *db).await?.rows_affected() == 1;
    let link: Option<i64> = sqlx::query_scalar("SELECT trade_row FROM exchange_summary_links WHERE environment=? AND symbol=? AND order_id=?")
        .bind(environment).bind(symbol).bind(order.order_id).fetch_optional(&mut *db).await?;
    let row = if inserted {
        let reason = reason.unwrap_or(
            if order
                .client_order_id
                .strip_prefix(prefix)
                .is_some_and(|id| id.starts_with('T'))
            {
                "exchange take profit"
            } else if order.order_list_id >= 0 {
                "exchange stop loss"
            } else {
                "recovered exchange execution"
            },
        );
        sqlx::query("INSERT INTO trades(timestamp,symbol,side,price,quantity,fee,realized_pnl,reason) VALUES(?,?,?,?,?,?,?,?)")
            .bind(totals.timestamp).bind(symbol).bind(&order.side).bind(price).bind(qty).bind(fee).bind(pnl).bind(reason)
            .execute(&mut *db).await?.last_insert_rowid()
    } else if let Some(row) = link {
        row
    } else {
        // Older releases wrote the summary and its deduplication key in one
        // transaction, without storing the relationship. Only adopt a unique match.
        let candidates: Vec<(i64,i64)> = sqlx::query_as("SELECT id,timestamp FROM trades WHERE symbol=? AND side=? AND quantity=? AND price=? AND fee=? AND id NOT IN (SELECT trade_row FROM exchange_summary_links)")
            .bind(symbol).bind(&order.side).bind(qty).bind(price).bind(fee).fetch_all(&mut *db).await?;
        match candidates.as_slice() {
            [(id, _)] => *id,
            many => {
                let mut exact = many.iter().filter(|(_, time)| *time == totals.timestamp);
                let row = exact
                    .next()
                    .with_context(|| {
                        format!(
                            "cannot identify legacy summary for order {}",
                            order.order_id
                        )
                    })?
                    .0;
                anyhow::ensure!(
                    exact.next().is_none(),
                    "ambiguous legacy summary for order {}",
                    order.order_id
                );
                row
            }
        }
    };
    if link.is_none() {
        sqlx::query("INSERT INTO exchange_summary_links VALUES(?,?,?,?)")
            .bind(environment)
            .bind(symbol)
            .bind(order.order_id)
            .bind(row)
            .execute(&mut *db)
            .await?;
    }
    if !inserted {
        sqlx::query(
            "UPDATE trades SET timestamp=?,price=?,quantity=?,fee=?,realized_pnl=? WHERE id=?",
        )
        .bind(totals.timestamp)
        .bind(price)
        .bind(qty)
        .bind(fee)
        .bind(pnl)
        .bind(row)
        .execute(&mut *db)
        .await?;
    }
    sqlx::query("INSERT INTO testnet_order_totals VALUES(?,?,?) ON CONFLICT(symbol,order_id) DO UPDATE SET totals=excluded.totals")
        .bind(symbol).bind(order.order_id).bind(serde_json::to_string(totals)?).execute(db).await?;
    Ok(())
}

impl TestnetTrader {
    pub(super) async fn protection_reference_price(
        &self,
        database: &Database,
        symbol: &str,
    ) -> Result<Option<Decimal>> {
        let totals: Option<String> = sqlx::query_scalar(
            "SELECT o.totals FROM exchange_summary_links l
             JOIN trades t ON t.id = l.trade_row
             JOIN testnet_order_totals o ON o.symbol = l.symbol AND o.order_id = l.order_id
             WHERE l.environment = ? AND l.symbol = ? AND t.side = 'BUY'
             ORDER BY t.timestamp DESC, t.id DESC LIMIT 1",
        )
        .bind(self.client.environment())
        .bind(symbol)
        .fetch_optional(&database.pool)
        .await?;
        let Some(totals) = totals else {
            // Legacy positions may predate exchange fill replay.
            return Ok(self.entry_price);
        };
        let totals: Totals = serde_json::from_str(&totals)?;
        anyhow::ensure!(
            totals.base > Decimal::ZERO && totals.quote > Decimal::ZERO,
            "invalid buy fill totals for {symbol} protection"
        );
        Ok(Some(totals.quote / totals.base))
    }

    pub(super) async fn replay_fills(
        &mut self,
        database: &Database,
        symbol: &str,
        orders: &mut Vec<OrderResponse>,
        direct: Option<(i64, &str)>,
    ) -> Result<()> {
        let environment = self.client.environment();
        let checkpoint: Option<(i64, String, String)> =
            sqlx::query_as("SELECT next_id,quantity,cost FROM testnet_replay WHERE symbol=?")
                .bind(symbol)
                .fetch_optional(&database.pool)
                .await?;
        if checkpoint.is_some() {
            // Trade IDs can restart or be reused after a Testnet reset. Verify
            // the last committed fill's identity before trusting the saved cursor.
            let anchor: Option<(i64,i64,i64)> = sqlx::query_as(
                "SELECT trade_id,exchange_order_id,timestamp FROM exchange_fills WHERE environment=? AND symbol=? ORDER BY trade_id DESC LIMIT 1")
                .bind(environment).bind(symbol).fetch_optional(&database.pool).await?;
            if let Some((id, order, time)) = anchor {
                let rows: Vec<AccountTrade> = self
                    .client
                    .signed_json(
                        Method::GET,
                        "/api/v3/myTrades",
                        vec![
                            ("symbol", symbol.to_owned()),
                            ("fromId", id.to_string()),
                            ("limit", "1".into()),
                        ],
                    )
                    .await?;
                anyhow::ensure!(
                    rows.first().is_some_and(|fill| fill.id == id
                        && fill.order_id == order
                        && fill.time == time),
                    "{environment} history changed: saved fill {id} for order {order} is missing or was reused; preserve the database and investigate"
                );
            }
        }
        let start = checkpoint.as_ref().map_or(0, |row| row.0);
        let fills = self.client.account_trades_since(symbol, start).await?;
        if checkpoint.is_none() {
            let legacy: Vec<(i64,i64,i64)> = sqlx::query_as("SELECT trade_id,exchange_order_id,timestamp FROM exchange_fills WHERE environment=? AND symbol=?")
                .bind(environment).bind(symbol).fetch_all(&database.pool).await?;
            for (id, order, time) in legacy {
                anyhow::ensure!(
                    fills
                        .binary_search_by_key(&id, |f| f.id)
                        .ok()
                        .is_some_and(|i| fills[i].order_id == order && fills[i].time == time),
                    "exchange history does not cover local fill {id}; check Testnet reset boundaries"
                );
            }
        }
        let mut by_id = orders
            .iter()
            .map(|o| (o.order_id, o.clone()))
            .collect::<HashMap<_, _>>();
        for fill in &fills {
            if let std::collections::hash_map::Entry::Vacant(slot) = by_id.entry(fill.order_id) {
                let order = self.client.query_order_by_id(symbol, fill.order_id).await?;
                anyhow::ensure!(
                    order.order_id == fill.order_id && order.symbol == symbol,
                    "unexpected order lookup result"
                );
                orders.push(order.clone());
                slot.insert(order);
            }
        }
        for order in orders
            .iter_mut()
            .filter(|order| !self.client.owns_order(&order.client_order_id))
        {
            let known: Option<String> = sqlx::query_scalar("SELECT client_order_id FROM exchange_orders WHERE environment=? AND symbol=? AND exchange_order_id=?")
                .bind(environment).bind(symbol).bind(order.order_id).fetch_optional(&database.pool).await?;
            if let Some(id) = known.filter(|id| self.client.owns_order(id)) {
                order.client_order_id = id;
                by_id.insert(order.order_id, order.clone());
            }
        }
        let owned = fills
            .iter()
            .filter(|f| self.client.owns_order(&by_id[&f.order_id].client_order_id));
        let (mut quantity, mut cost) = match &checkpoint {
            Some((_, q, c)) => (Decimal::from_str(q)?, Decimal::from_str(c)?),
            None if direct.is_none() && owned.clone().next().is_some_and(|fill| fill.is_buyer) => {
                (Decimal::ZERO, Decimal::ZERO)
            }
            None => (
                self.tracked_quantity,
                self.tracked_quantity * self.entry_price.unwrap_or_default(),
            ),
        };
        let next = fills.last().map_or(Ok(start), |f| {
            f.id.checked_add(1).context("trade ID overflow")
        })?;
        let mut tx = database.pool.begin().await?;
        let mut changed = BTreeMap::new();
        for fill in owned {
            let order = &by_id[&fill.order_id];
            anyhow::ensure!(
                order.symbol == symbol
                    && ((fill.is_buyer && order.side == "BUY")
                        || (!fill.is_buyer && order.side == "SELL")),
                "fill side or symbol mismatch"
            );
            let qty = Decimal::from_str(&fill.qty)?;
            let quote = Decimal::from_str(&fill.quote_qty)?;
            let price = Decimal::from_str(&fill.price)?;
            let commission = Decimal::from_str(&fill.commission)?;
            anyhow::ensure!(
                qty > Decimal::ZERO
                    && quote > Decimal::ZERO
                    && price > Decimal::ZERO
                    && commission >= Decimal::ZERO,
                "invalid execution amounts"
            );
            let base_fee = if fill.commission_asset == self.rules.base_asset {
                commission
            } else {
                Decimal::ZERO
            };
            let quote_fee = if fill.commission_asset == self.rules.quote_asset {
                commission
            } else {
                Decimal::ZERO
            };
            let (base_delta, quote_delta) = if fill.is_buyer {
                (qty - base_fee, -quote - quote_fee)
            } else {
                (-qty - base_fee, quote - quote_fee)
            };
            let mut pnl = Decimal::ZERO;
            if fill.is_buyer {
                cost -= quote_delta;
            } else {
                anyhow::ensure!(
                    quantity >= -base_delta && cost > Decimal::ZERO,
                    "missing opening cost basis for sell fill {}; trading suspended",
                    fill.id
                );
                let sold_cost = if quantity == -base_delta {
                    cost
                } else {
                    cost / quantity * -base_delta
                };
                cost -= sold_cost;
                pnl = quote_delta - sold_cost;
            }
            if !fill.is_buyer {
                sqlx::query("INSERT INTO testnet_realized_fills VALUES(?,?,?,?)")
                    .bind(symbol)
                    .bind(fill.id)
                    .bind(fill.time)
                    .bind(decimal_f64(pnl)?)
                    .execute(&mut *tx)
                    .await?;
            }
            quantity += base_delta;
            let total = match changed.entry(fill.order_id) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(load_totals(&mut tx, symbol, fill.order_id).await?)
                }
                std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
            };
            total.base += qty;
            total.quote += quote;
            total.fee += quote_fee + price * base_fee;
            total.pnl += pnl;
            if total.timestamp == 0 || !fill.is_buyer {
                total.timestamp = fill.time;
            }
            sqlx::query("INSERT INTO exchange_fills(environment,symbol,trade_id,exchange_order_id,price,quantity,quote_quantity,commission,commission_asset,timestamp) VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(environment,symbol,trade_id) DO NOTHING")
                .bind(environment).bind(symbol).bind(fill.id).bind(fill.order_id).bind(decimal_f64(price)?).bind(decimal_f64(qty)?).bind(decimal_f64(quote)?).bind(decimal_f64(commission)?).bind(&fill.commission_asset).bind(fill.time).execute(&mut *tx).await?;
            sqlx::query("INSERT OR IGNORE INTO testnet_budget_flows VALUES(?,?,?,?,?)")
                .bind(symbol)
                .bind(fill.id)
                .bind(fill.time)
                .bind(quote_delta.to_string())
                .bind(base_delta.to_string())
                .execute(&mut *tx)
                .await?;
        }
        for order in by_id
            .values()
            .filter(|order| self.client.owns_order(&order.client_order_id))
        {
            if let Some(totals) = changed.get(&order.order_id) {
                totals.verify(order)?;
                save_summary(
                    &mut tx,
                    environment,
                    self.client.order_prefix(),
                    symbol,
                    order,
                    totals,
                    direct
                        .filter(|(id, _)| *id == order.order_id)
                        .map(|(_, reason)| reason),
                )
                .await?;
            } else {
                load_totals(&mut tx, symbol, order.order_id)
                    .await?
                    .verify(order)?;
            }
        }
        let saved = sqlx::query("INSERT INTO testnet_replay VALUES(?,?,?,?) ON CONFLICT(symbol) DO UPDATE SET next_id=excluded.next_id,quantity=excluded.quantity,cost=excluded.cost WHERE testnet_replay.next_id=?")
            .bind(symbol).bind(next).bind(quantity.to_string()).bind(cost.to_string()).bind(start).execute(&mut *tx).await?;
        anyhow::ensure!(
            saved.rows_affected() == 1,
            "concurrent fill recovery; retry required"
        );
        tx.commit().await?;
        // A first synchronization can import months of history; avoid flooding
        // the alert queue with historical executions.
        for (id, totals) in changed
            .into_iter()
            .filter(|_| checkpoint.is_some() || direct.is_some())
        {
            self.alerts.notify(format!("CRUX {} {}\n{} order {}\nExecuted: {} at {}\nFee (quote equivalent): {}\nRealized PnL: {}",
                self.client.alert_mode(),by_id[&id].side,symbol,id,totals.base,totals.quote/totals.base,totals.fee,totals.pnl));
        }
        self.tracked_quantity = quantity;
        self.entry_price = if quantity.is_zero() {
            None
        } else {
            Some(cost / quantity)
        };
        Ok(())
    }
}
