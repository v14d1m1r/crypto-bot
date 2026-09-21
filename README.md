# Rust Binance EMA paper-trading system

A local BTC/USDT trading workspace with Binance candle data, a configurable EMA trend strategy, paper execution, Binance Spot Testnet execution, SQLite persistence, a historical backtester, a Rust JSON API, and a React dashboard. Production Binance trading is not implemented.

## Architecture

```text
Binance REST + WebSocket
        ↓
closed OHLCV candles (default 5m)
        ↓
Indicators → Strategy trait → EmaTrendStrategy
        ↓
RiskManager → paper / Testnet execution
        ↓
SQLite ← Rust API ← React dashboard
        ↘ backtester
```

Paper trading, Testnet execution, and backtesting share the same strategy. The default is Strategy D: EMA20/50 crossover, close above/below EMA200, RSI14 above/below 50, and volume greater than the mean of the previous 20 candles. Spot execution opens longs and closes them on a confirmed bearish signal; it does not open shorts. Stops are 2×ATR14 and targets 3×ATR14, fixed at entry, with a default risk budget of 1%. Paper mode includes a configurable simulated fee; Testnet mode recovers exact per-fill prices, quantities, and native commission assets from Binance account trade history.

## Run locally

Requirements: Rust/Cargo, Node.js 22.13 or newer, npm, and outbound access to Binance.

Open PowerShell in this directory and start the bot/API:

```powershell
cargo test
cargo run -- bot
```

In a second PowerShell window, start the dashboard:

```powershell
cd dashboard
npm.cmd install
npm.cmd run dev
```

Open `http://localhost:3000`. The Rust API listens on `http://127.0.0.1:3001`. Stop either process with `Ctrl+C`.

For a hardened Binance Spot Testnet deployment on Linode, including `systemd`, private API access, backups, and recovery, follow [deploy/README.md](deploy/README.md).

SQLite data is stored in `crypto_bot.db`. Restarting the bot restores paper cash and an open position. Delete or rename that file only when you intentionally want a fresh paper account.

## Backtest

Run the strategy against the latest Binance candles:

```powershell
cargo run -- backtest
```

Compare the incremental variants on the same candles and a common 200-candle warmup (or the slow EMA period, if larger):

```sh
BOT_INTERVAL=15m BOT_BACKTEST_LIMIT=1000 cargo run -- backtest-compare
```

| Variant | Entry filters | Sizing / exits |
| --- | --- | --- |
| A | EMA20/50 crossover | Legacy fraction / percentage stops |
| B | A + EMA200 trend | Legacy fraction / percentage stops |
| C | B + RSI14 momentum | Legacy fraction / percentage stops |
| D (default) | C + previous-20-bar volume mean | Risk budget / 2×ATR stop, 3×ATR target |

The command prints JSON containing return, ending equity, maximum drawdown, fill count (`trades`), completed round trips (`closed_positions`), win rate, profit factor, average win/loss, and annualized Sharpe (zero risk-free rate). Profit factor is `null` when there are no losses; Sharpe is `null` when return variance is zero. Average loss is negative. Drawdown and Sharpe use candle-close marked equity; open positions remain marked at the end and are excluded from closed-trade statistics.

Signals use closed candles only, after indicator warmup, and duplicate/out-of-order stream candles are ignored. EMAs are seeded with the first close; RSI/ATR use Wilder smoothing seeded by the first 14 changes/true ranges. Backtests execute signals at the **next candle open** with no future-bar inputs. Stops/targets inspect OHLC: gaps fill at the open, otherwise at the touched level; if both levels are touched, the stop wins. Fees include both sides. Slippage, spread and intrabar paths are not modeled. Paper streaming enters at the confirmed close and evaluates protection on subsequent closed OHLC bars; Testnet uses exchange-hosted OCO protection.

D sizes by risk divided by stop distance plus estimated round-trip fees, capped at available cash (no leverage). Testnet also applies `BOT_MAX_ORDER_QUOTE`, exchange filters, and existing circuit breakers. Its ATR distances are converted to entry-relative percentages at the signal price and anchored to the actual fill price, then rounded to exchange ticks. Gaps, slippage, actual commissions and rounding can make realized loss exceed the requested risk. Paper stop/target levels and entry fees persist across restart; Testnet protection parameters persist before order submission and are reused during OCO recovery. Older paper positions without saved ATR levels retain the legacy percentage stops.

D deliberately bundles volume, ATR exits and risk sizing; A–D comparisons do not isolate those three effects from one another. Scoring and RSI 30–70 bounds are not enabled. These are testable rules, not evidence of improved returns.

 Binance's single kline request is limited to 1,000 candles, so `BOT_BACKTEST_LIMIT` must be at most 1,000.

## Automated fault/recovery harness

Run the deterministic Testnet recovery scenarios without Binance credentials or external network access:

```powershell
cargo test fault_harness -- --nocapture
```

The harness starts an ephemeral local mock exchange and exercises the production reconciliation code. It verifies recovery of missed protective fills without duplicate trades, rejection of duplicate execution reports, one-time OCO restoration after reconnect, retry after a transient REST failure, reconstruction of a buy filled immediately before a crash, recovery when a trade committed before final position state, and safe clearing of stale local state after a Testnet account reset.

## Configuration

PowerShell does not automatically load `.env.example`. Set variables in the terminal before starting the process:

```powershell
$env:BOT_SYMBOL = "BTCUSDT"
$env:BOT_INTERVAL = "5m"
$env:BOT_FAST_EMA = "20"
$env:BOT_SLOW_EMA = "50"
$env:BOT_STRATEGY = "D"
$env:BOT_RISK_PER_TRADE = "0.01"
$env:BOT_BACKTEST_LIMIT = "1000"
cargo run -- bot
```

See `.env.example` for every setting. Run only the API over existing SQLite data with `cargo run -- serve`. Set `NEXT_PUBLIC_API_URL` before building the dashboard if the API is not at its default address.

## Safety boundary

Production trading remains disabled. Testnet now covers signing, filters, market execution, unique client order IDs, exact account-trade fill recovery, signed user-data events, reconnect reconciliation, exchange-hosted protective orders, and persistent UTC-day entry circuit breakers. Before adding production execution, it still needs longer fault testing, operational alerting, and explicit production-only safety review. Keep withdrawal permission disabled on every production trading key.

This software does not make the EMA strategy profitable and is not financial advice.

## Binance Spot Testnet

Spot Testnet uses simulated assets and separate credentials. Create the keys at `https://testnet.binance.vision/`; do not use keys from your production Binance account and never commit secrets to this repository.

Set credentials only in the current PowerShell session:

```powershell
$env:BOT_MODE = "testnet"
$env:BINANCE_TESTNET_API_KEY = "your-testnet-api-key"
$env:BINANCE_TESTNET_SECRET_KEY = "your-testnet-secret"
$env:BOT_MAX_ORDER_QUOTE = "25"
$env:BOT_TESTNET_BUDGET = "100"
$env:BOT_MAX_DAILY_LOSS_QUOTE = "10"
$env:BOT_MAX_ENTRIES_PER_DAY = "10"
$env:BOT_MAX_CONSECUTIVE_LOSSES = "3"
```

First validate authentication, balances, symbol filters, signing, and a non-executing Binance test order:

```powershell
cargo run -- testnet-check
```

The command must finish successfully before starting execution:

```powershell
cargo run -- bot
```

In Testnet mode the bot:

- hard-locks REST and market data to Binance Spot Testnet hosts;
- uses the separate `crypto_bot_testnet.db` database;
- caps each buy at `BOT_MAX_ORDER_QUOTE` USDT and the configured cash fraction;
- submits `MARKET` buys with `quoteOrderQty` and rounded `MARKET` sells;
- records Binance order IDs, client order IDs, fills, trades, and account equity;
- exposes the latest exact Binance fills at `GET /api/fills`;
- queries an order by its unique client ID instead of blindly retrying an uncertain request;
- tracks only BTC acquired by this bot, rather than selling unrelated account BTC;
- reconciles balances, recent orders, open protective orders, and persisted state on startup and after every WebSocket reconnection;
- subscribes to signed user-data execution reports;
- installs a Binance-hosted OCO stop-loss/take-profit after each entry;
- cancels the OCO before an EMA strategy exit.
- persistently blocks new entries after the configured UTC-day loss, entry-count, or consecutive-loss limit is reached, while continuing to allow exits.

Every Binance fill is stored once by its exchange trade ID, including its native commission amount and asset. The summarized `trades.fee` value is exact in USDT when commission is charged in USDT, and uses the fill price when commission is charged in BTC. A commission paid in a third asset such as BNB remains exact in `/api/fills` but is not converted to a historical USDT value.

Risk status and configured limits are returned by `GET /api/status`. Once triggered, the Testnet circuit breaker stays halted in SQLite for the rest of that UTC day even if the process restarts. It resets automatically on the first evaluation in the next UTC day. The breaker never prevents an existing position from being closed.

### Testnet portfolio budget

Set `BOT_TESTNET_BUDGET=100` to allocate 100 USDT to this bot independently of the exchange's virtual wallet. `BOT_STARTING_CASH` still initializes new paper accounts; it does not fund a Testnet budget. Without the budget setting, existing unbudgeted databases retain their original behavior.

At first activation, the bot deducts the current value of its tracked BTC (including dust) from the allocation, so initial cash plus that position equals 100 USDT. Unrelated wallet BTC is excluded. Activation fails if the tracked position exceeds the allocation or available exchange cash cannot fund the remainder. Use one database per symbol and run only one bot process against it.

The initial allocation and exact decimal cash flows persist in SQLite. Bot buys debit the budget, sells credit it, and quote/base commissions are included. Third-asset fees (for example BNB) are stored in the fill ledger but are not converted to USDT, as with the existing trade summaries. Each buy uses the smaller of budget cash and exchange free cash. Strategy D uses stop-distance risk sizing; A/B/C multiply that cash by `BOT_POSITION_FRACTION`. All variants are capped by `BOT_MAX_ORDER_QUOTE`, with cash headroom for `BOT_FEE_RATE`. Orders below the minimum notional are skipped. The budget may grow or shrink with trading results; it is not a fixed equity ceiling.

Restarts never refill the allocation. Once initialized, keep the same `BOT_TESTNET_BUDGET` value: changing or removing it fails startup instead of silently resetting losses. Existing daily risk halts remain active. Old trades and equity history are retained, while the dashboard equity chart and headline P&L start at budget activation. The historical trade ledger retains its original trade cost bases.

The dashboard continues to run locally and reads the budget from the Linode API over the SSH tunnel. It does not enforce spending itself. See [the Linode runbook](deploy/README.md#enable-a-100-usdt-budget-on-an-existing-deployment) for upgrade commands.

### Telegram operational alerts

Create a bot with Telegram's `@BotFather`, open the new bot chat, and send `/start`. Configure the token only in the current PowerShell session:

```powershell
$env:TELEGRAM_BOT_TOKEN = "your-bot-token"
```

After sending `/start`, retrieve the chat ID from the latest bot update and keep it in the current session:

```powershell
$updates = Invoke-RestMethod -Uri "https://api.telegram.org/bot$($env:TELEGRAM_BOT_TOKEN)/getUpdates"
$env:TELEGRAM_CHAT_ID = [string]$updates.result[-1].message.chat.id
```

Send a deliberate test message before starting the bot:

```powershell
cargo run -- telegram-check
```

When enabled, both paper and Testnet modes send alerts for startup, shutdown, and executed buys and sells. Testnet additionally reports OCO installation or failure, emergency flattening, risk-circuit activation, connection failures, and successful stream recovery. Routine delivery is non-blocking and best-effort: a Telegram failure is logged but cannot stop trading or protective exits. Repeated connection-failure alerts are limited to one every five minutes. Short-lived manual Testnet commands flush their queued execution alerts before exiting.

Never commit the Telegram token or paste it into chat, logs, screenshots, or source files. Remove the session variables when finished:

```powershell
Remove-Item Env:TELEGRAM_BOT_TOKEN
Remove-Item Env:TELEGRAM_CHAT_ID
```

### Guarded manual Testnet cycle

Use these commands only to verify a complete Testnet lifecycle without waiting for an EMA crossover. They submit actual orders against simulated Testnet assets. Stop the continuously running bot first so only one process controls the account.

```powershell
$env:BOT_MANUAL_CONFIRM = "TESTNET_ONLY"
cargo run -- testnet-buy
```

Confirm that the market buy and its protective OCO appear in Testnet and the dashboard. Then test the exit; it cancels the OCO before submitting the market sell:

```powershell
cargo run -- testnet-sell
Remove-Item Env:BOT_MANUAL_CONFIRM
```

Manual buy refuses an existing tracked position, and manual sell refuses an empty tracked position. Never leave the confirmation variable enabled after testing.

The Testnet account can be reset by Binance, including balances and orders. If that happens, stop the bot, remove the local Testnet database intentionally, rerun `testnet-check`, and start again. Paper mode remains the default whenever `BOT_MODE` is unset.
