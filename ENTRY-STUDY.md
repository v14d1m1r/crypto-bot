# BTC and SOL entry comparison

**Keep the current 4h rule for live trading.** Allowing up to three extra candles improved the main simulation by 3.08 percentage points, about 6.16 USDT on 200 USDT. The advantage reversed in two earlier periods. The independent 2020 check generated no 4h trades, so it cannot establish an improvement. These experiments are available only through the paper backtester.

## Main comparison

March 1, 2024 to December 24, 2026 at 16:00 UTC. Returns are cumulative, after simulated trading costs. Drawdown uses combined equity at candle closes. Each market has its own 5% drawdown halt.

| Entry rule | Buys | Net return | Maximum drawdown | Fees (USDT) | Markets halted |
| --- | ---: | ---: | ---: | ---: | --- |
| Current 4h | 33 | +3.39% | 0.91% | 1.18 | None |
| 4h plus up to 2 bars | 50 | +5.62% | 1.32% | 1.76 | None |
| 4h plus up to 3 bars | 56 | +6.47% | 1.32% | 2.03 | None |
| 1h | 110 | −4.60% | 4.99% | 5.59 | BTC and SOL |
| 1h with 4h trend | 79 | −4.65% | 5.20% | 4.65 | BTC and SOL |

Both hourly approaches stopped opening new positions in each market after its halt. This affects the number of trades and the length of exposure. The longer confirmation windows allowed more entries and increased the observed drawdown. This period was already used for strategy review.

## Earlier comparisons

Each cell gives the simulated net return and the number of buys in parentheses. Each period starts flat with a new budget and no previous halt. The results cannot be added together. Dates are UTC, with the end excluded.

| Start | End | 4h | 4h +2 | 4h +3 | 1h | 1h with 4h trend |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 2020-10-15 | 2020-11-30 04:00 | 0% (0) | 0% (0) | 0% (0) | +0.19% (13) | −0.16% (12) |
| 2021-06-01 | 2021-08-13 | 0% (0) | −0.25% (1) | −0.25% (1) | +1.43% (13) | +0.75% (4) |
| 2022-02-01 | 2023-03-24 12:00 | +0.45% (15) | −0.13% (22) | −0.38% (23) | +2.63% (55) | −0.53% (32) |
| 2023-05-01 | 2024-03-01 | +1.43% (13) | +2.00% (20) | +2.00% (20) | −0.63% (61) | −1.55% (48) |

Only the 2020 sample was held out from earlier research. The planned end was January 1, 2021. Missing hourly bars on November 30 and in December shortened the usable window. The other comparisons use continuous stretches with sufficient warmup and exclude interrupted or irregular timestamps. Some of those dates were previously reviewed at 4h. There is no forward live record for the experimental rules.

## What changed in the simulations

- **Current 4h and 1h** require a fresh bullish EMA20/50 cross, a close above EMA200, RSI14 above 50 and volume above the previous 20 bars' average, all on the same closed candle.
- **4h +2 and +3** also accept the first confirmation on the next two or three closed bars, respectively. EMA20 must remain strictly above EMA50. A reversal or tie cancels the opportunity. The first confirmation consumes it even if execution is blocked. A new attempt requires another crossover.
- **1h with 4h trend** replaces the hourly buy trend check with the last fully closed 4h candle's close above its own EMA200. The hourly crossover, RSI, volume, ATR, and sell rules remain unchanged. A 4h close becomes eligible at the hour it completes.

All runs use BTC/USDT and SOL/USDT with 100 USDT each, a 50 USDT buy cap, 0.5% planned risk per market, two ATR stop distance, three ATR target distance, 0.1% fee and 0.02% adverse slippage per side. They share the existing simulator's next-open fills, 5 USDT minimum simulated protective exit, daily limits and drawdown controls. Prices inside a candle, actual spreads, exchange rounding, outages and partial fills can change results. An open position at the cutoff is marked at its closing price.

## Reproduce

The comparisons used [Binance Spot public archives](https://github.com/binance/binance-public-data) and [public candles](https://developers.binance.com/docs/binance-spot-api-docs/rest-api/market-data-endpoints). Earlier data used checksum-verified hourly archives. From January 2024 through November 2026 the source was archived one-minute bars aggregated to hourly. December used public hourly data. The command below fetches hourly history directly, so archive corrections or rounding may affect a repeat run.

Run in a fresh shell from the repository root using the default risk limits. No account keys are required. The command accepts UTC start and exclusive end in milliseconds on 4h boundaries. It requests an additional 804 hours for indicator warmup, aggregates aligned 4h candles, and rejects discontinuous history. Each result includes per-market trade counts, halt timestamps and fees.

```bash
export BOT_MODE=paper BOT_SYMBOLS=BTCUSDT,SOLUSDT BOT_STRATEGY=D
export BOT_FAST_EMA=20 BOT_SLOW_EMA=50 BOT_STARTING_CASH=200
export BOT_MAX_ORDER_QUOTE=50 BOT_RISK_PER_TRADE=0.005
export BOT_FEE_RATE=0.001 BOT_SLIPPAGE=0.0002

cargo run --locked -- backtest-entries 1709251200000 1798128000000
cargo run --locked -- backtest-entries 1602720000000 1606708800000
cargo run --locked -- backtest-entries 1622505600000 1628812800000
cargo run --locked -- backtest-entries 1643673600000 1679659200000
cargo run --locked -- backtest-entries 1682899200000 1709251200000
```
