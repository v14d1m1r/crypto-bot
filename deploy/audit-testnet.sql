-- sqlite3 -readonly /path/to/online-backup.db < deploy/audit-testnet.sql
.bail on
.headers on
.mode column
PRAGMA query_only = ON;
BEGIN;
PRAGMA quick_check;

.print 'Closed candle coverage (UTC)'
SELECT symbol, interval, count(*) AS candles,
       datetime(min(close_time)/1000, 'unixepoch') AS first_utc,
       datetime(max(close_time)/1000, 'unixepoch') AS last_utc
FROM candles GROUP BY symbol, interval;

.print 'Local trade summaries across the backup'
SELECT symbol, side, count(*) AS orders, round(sum(realized_pnl), 8) AS realized_quote
FROM trades GROUP BY symbol, side;

.print 'Commissions in each native asset'
SELECT symbol, commission_asset, count(*) AS fills, sum(commission) AS commission
FROM exchange_fills WHERE environment='testnet' GROUP BY symbol, commission_asset;

.print 'Local order and fill discrepancies or missing trade summaries'
WITH fills AS (
    SELECT symbol, exchange_order_id, sum(quantity) AS qty, sum(quote_quantity) AS quote
    FROM exchange_fills WHERE environment='testnet' GROUP BY symbol, exchange_order_id
), ids AS (
    SELECT symbol, exchange_order_id FROM fills UNION
    SELECT symbol, exchange_order_id FROM exchange_orders WHERE environment='testnet'
)
SELECT ids.symbol, ids.exchange_order_id, o.status, o.executed_quantity, f.qty AS fill_qty,
       o.quote_quantity, f.quote AS fill_quote, r.id IS NOT NULL AS has_summary
FROM ids
LEFT JOIN fills f USING (symbol, exchange_order_id)
LEFT JOIN exchange_orders o ON o.symbol=ids.symbol AND o.exchange_order_id=ids.exchange_order_id AND o.environment='testnet'
LEFT JOIN exchange_trade_records r ON r.symbol=ids.symbol AND r.exchange_order_id=ids.exchange_order_id AND r.environment='testnet'
WHERE o.id IS NULL OR (o.executed_quantity > 0 AND (f.qty IS NULL OR r.id IS NULL))
   OR abs(o.executed_quantity - f.qty) > max(1e-12, abs(f.qty)*1e-12)
   OR abs(o.quote_quantity - f.quote) > max(1e-12, abs(f.quote)*1e-12);

.print 'Marked equity since budget activation (single-symbol database, includes open positions)'
WITH samples AS (
    SELECT symbol, snapshot_start_id AS id, cast(capital AS REAL) AS equity
    FROM testnet_budget
    UNION ALL
    SELECT b.symbol, s.id, s.equity FROM testnet_budget b
    JOIN equity_snapshots s ON s.id > b.snapshot_start_id
), curve AS (
    SELECT *, max(equity) OVER (PARTITION BY symbol ORDER BY id) AS peak,
           row_number() OVER (PARTITION BY symbol ORDER BY id DESC) AS newest
    FROM samples
)
SELECT c.symbol, b.capital AS initial_equity, count(*)-1 AS snapshots,
       max(CASE WHEN newest=1 THEN equity END) AS latest_equity,
       round(max(100*(peak-equity)/nullif(peak,0)), 4) AS max_drawdown_pct
FROM curve c JOIN testnet_budget b USING (symbol) GROUP BY c.symbol HAVING count(*) > 1;
COMMIT;
