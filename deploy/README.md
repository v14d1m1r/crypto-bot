# Linode Testnet deployment

This runbook deploys the existing **Binance Spot Testnet** mode. It does not enable production trading or real-money credentials.

The first deployment keeps the Rust API private on `127.0.0.1:3001`. Run the dashboard on your local computer and reach the API through an SSH tunnel instead of exposing either service publicly.

## 1. Prepare Ubuntu

Use a supported Ubuntu LTS image, apply updates, confirm time synchronization, and install build/runtime dependencies:

```bash
sudo apt update
sudo apt upgrade
sudo apt install build-essential pkg-config libssl-dev sqlite3 curl git
timedatectl status
```

Create an unprivileged service account and private directories:

```bash
sudo useradd --system --home-dir /var/lib/crypto-bot --create-home --shell /usr/sbin/nologin crypto-bot
sudo install -d -o root -g root -m 0755 /opt/crypto-bot/bin
sudo install -d -o crypto-bot -g crypto-bot -m 0700 /var/lib/crypto-bot
sudo install -d -o root -g crypto-bot -m 0750 /etc/crypto-bot
sudo install -d -o crypto-bot -g crypto-bot -m 0700 /var/backups/crypto-bot
```

Configure a Linode Cloud Firewall with default-deny inbound traffic. Allow SSH only from your administrative IP where practical. The bot needs outbound TCP 443 for Binance and Telegram.

## 2. Build and install

Install Rust with `rustup` for your deployment account, copy or clone this repository, and build the release binary from the repository root:

```bash
cargo test
cargo test fault_harness -- --nocapture
cargo build --release --locked
```

Install immutable program files:

```bash
sudo install -o root -g root -m 0755 target/release/crypto-bot /opt/crypto-bot/bin/crypto-bot
sudo install -o root -g root -m 0755 deploy/backup-sqlite.sh /opt/crypto-bot/bin/backup-sqlite.sh
```

## 3. Configure secrets

Install the template, edit it on the server, and never copy the populated file back into the repository:

```bash
sudo install -o root -g crypto-bot -m 0640 deploy/crypto-bot.env.example /etc/crypto-bot/crypto-bot.env
sudoedit /etc/crypto-bot/crypto-bot.env
```

Replace every `replace-on-server` value. Use Testnet credentials only. Keep `BOT_API_ADDRESS=127.0.0.1:3001`.

Validate the environment and non-executing Testnet order check before installing the service:

```bash
sudo -u crypto-bot bash -c 'set -a; source /etc/crypto-bot/crypto-bot.env; set +a; /opt/crypto-bot/bin/crypto-bot testnet-check'
sudo -u crypto-bot bash -c 'set -a; source /etc/crypto-bot/crypto-bot.env; set +a; /opt/crypto-bot/bin/crypto-bot telegram-check'
```

## 4. Install systemd services

```bash
sudo install -o root -g root -m 0644 deploy/systemd/crypto-bot.service /etc/systemd/system/crypto-bot.service
sudo install -o root -g root -m 0644 deploy/systemd/crypto-bot-backup.service /etc/systemd/system/crypto-bot-backup.service
sudo install -o root -g root -m 0644 deploy/systemd/crypto-bot-backup.timer /etc/systemd/system/crypto-bot-backup.timer
sudo systemd-analyze verify /etc/systemd/system/crypto-bot.service /etc/systemd/system/crypto-bot-backup.service
sudo systemctl daemon-reload
sudo systemctl enable --now crypto-bot.service
sudo systemctl enable --now crypto-bot-backup.timer
```

Inspect startup and follow logs:

```bash
sudo systemctl status crypto-bot.service
sudo journalctl -u crypto-bot.service -f
```

The bot handles both `SIGINT` and systemd's `SIGTERM`, closes WebSockets, flushes queued Telegram alerts, and then exits.

## 5. Check health privately

The health endpoint returns HTTP `503` until a recent closed candle has been persisted, and whenever candle data becomes stale:

```bash
curl --fail-with-body http://127.0.0.1:3001/api/health
```

A risk circuit breaker does not make the process unhealthy; it sets `ready_for_entries` to `false` in the JSON response.

From your local computer, open an SSH tunnel:

```bash
ssh -N -L 3001:127.0.0.1:3001 your-user@your-linode-ip
```

Keep that session open, run the dashboard locally, and open `http://localhost:3000`:

```powershell
cd dashboard
npm.cmd run dev
```

Do not open ports 3000 or 3001 in the Linode firewall for this setup.

## 6. Verify backups and recovery

Trigger and inspect the first online SQLite backup:

```bash
sudo systemctl start crypto-bot-backup.service
sudo systemctl status crypto-bot-backup.service
sudo -u crypto-bot ls -la /var/backups/crypto-bot
```

The daily timer retains 14 days of database backups and validates each backup with `PRAGMA quick_check`. Also enable Linode instance backups as a second layer.

Rehearse a restore into a separate SQLite file while the bot is running. Check the backup journal for a fresh `Created` line before continuing:

```bash
sudo systemctl start crypto-bot-backup.service
sudo journalctl -u crypto-bot-backup.service -n 8 --no-pager
```

Run the following on the server. Timestamped backup filenames sort oldest to newest, so the last match is the most recent.

```bash
sudo -u crypto-bot bash -e <<'BASH'
shopt -s nullglob
backups=(/var/backups/crypto-bot/crypto_bot_testnet-*.db)
if (( ${#backups[@]} == 0 )); then
    echo "No Testnet backups found" >&2
    exit 1
fi
backup=${backups[-1]}
restore_dir=$(mktemp -d /tmp/crux-restore.XXXXXXXX)
restored="$restore_dir/crypto_bot_testnet.db"
install -m 0600 -- "$backup" "$restored"
printf 'Backup: %s\nRestored copy: %s\n' "$backup" "$restored"
integrity=$(sqlite3 -readonly -bail "$restored" 'PRAGMA integrity_check;')
printf 'SQLite integrity: %s\n' "$integrity"
[[ "$integrity" == ok ]]
sqlite3 -readonly -bail -header -column "$restored" <<'SQL'
SELECT cash, equity, position_quantity,
       datetime(updated_at / 1000, 'unixepoch') AS snapshot_utc
FROM bot_state;
SELECT symbol, capital, datetime(started_at / 1000, 'unixepoch') AS budget_started_utc
FROM testnet_budget;
SELECT environment, symbol, paused, peak_equity, equity,
       round(drawdown * 100, 4) AS drawdown_pct, drawdown_halted
FROM trading_controls;
SELECT side, count(*) AS trade_summaries FROM trades GROUP BY side;
SQL
BASH
```

Look for `SQLite integrity: ok` and confirm the position, budget, controls and trade history are present as of the backup time. A blank `position_quantity` means the bot was flat. The rehearsal copy stays in the printed temporary directory for inspection. Testnet can keep trading while the rehearsal runs, so compare the restored state against the backup time.

## Updating

### Enable a 100-USDT budget on an existing deployment

Commit and push the budget changes from your local checkout, then run on Linode:

```bash
cd /home/src/crypto-bot
git pull --ff-only
cargo test --locked && cargo build --release --locked
```

After the build succeeds, make an online database backup and stop the service:

```bash
sudo systemctl start crypto-bot-backup.service
sudo systemctl stop crypto-bot.service
sudoedit /etc/crypto-bot/crypto-bot.env
```

Add or update these settings (do not replace the file containing your credentials):

```dotenv
BOT_TESTNET_BUDGET=100
BOT_POSITION_FRACTION=0.25
BOT_MAX_ORDER_QUOTE=25
```

Install and start the updated binary:

```bash
sudo install -o root -g root -m 0755 target/release/crypto-bot /opt/crypto-bot/bin/crypto-bot
sudo systemctl restart crypto-bot.service
sudo journalctl -u crypto-bot.service --since "1 minute ago" --no-pager -l
curl --fail-with-body http://127.0.0.1:3001/api/status
```

The response includes `budget.initial_equity: 100`. The current equity starts near 100 USDT and then changes with fills and prices. The initial tracked position counts toward that allocation; unrelated exchange funds do not. Existing positions larger than the requested budget prevent activation. Restart the local dashboard with `npm.cmd run dev` from `dashboard/` if it is not already picking up the updated files, and keep the SSH tunnel open.

No database deletion is needed. Keep `BOT_TESTNET_BUDGET=100` on later restarts: the allocation is persistent, so changing/removing the setting will fail startup rather than refill losses. Existing circuit-breaker halts are preserved. Backups include the budget tables. The dashboard excludes pre-budget equity snapshots from its chart and keeps historical trades visible. See the [budget accounting notes](../README.md#testnet-portfolio-budget) for fee handling.

### Regular code updates

Build and test the new revision before replacing the binary:

```bash
cargo test
cargo build --release --locked
sudo systemctl stop crypto-bot.service
sudo install -o root -g root -m 0755 target/release/crypto-bot /opt/crypto-bot/bin/crypto-bot
sudo systemctl start crypto-bot.service
sudo journalctl -u crypto-bot.service -n 100 --no-pager
```

Keep this deployment on Testnet during the soak period. A future production mode needs a separate review, database, credentials, limits, and emergency controls.

### Audit a Testnet run

Use the online SQLite backup from the run and execute the report locally:

```bash
sqlite3 -readonly /path/to/crypto_bot_testnet-backup.db < deploy/audit-testnet.sql
```

The report shows candle coverage, recorded orders and commissions, discrepancies between local fills and orders, and marked drawdown since budget activation. The equity section requires a single-symbol database with a funded Testnet budget and subsequent snapshots. Check for account resets and deposits before interpreting equity changes. Obtain the exchange's order and trade history for independent reconciliation. Use redacted service logs covering the same period to time protective acknowledgements and investigate interruptions.

### Unconfirmed protective order

The bot saves the protective order list's client ID before submission. When Binance's response is uncertain or recording an acknowledged order fails, the bot suspends execution and checks that ID during reconciliation, including on restart. If lookup keeps failing, check service status and the journal for the client ID. Check the position, order list, and fills directly on Testnet, including whether the position currently has a working stop. A crash between saving the ID and sending the request can require operator investigation. Preserve the database and logs when investigating.

### Verify fill recovery on Testnet

Take an online backup before upgrading. The first startup reads the available account trade history for the configured symbol and checks local fill IDs against that history. Keep the database with the same exchange account and symbol. If a Testnet reset removed history or an older trade summary cannot be identified uniquely, preserve the backup and investigate the reported fill or order ID. Later startups resume at the next saved trade ID.

Partial executions update the same order summary. Each sell fill contributes realized P&L on its UTC execution day. During reconciliation, check `/api/health` for `ready_for_entries`. A working market order suspends new strategy orders while the bot continues to check fills. After a disconnect or restart, compare exchange order totals, remaining base quantity, working protection and the budget balance with the local ledger.

Run the recovery cases locally with `cargo test --locked --offline testnet::fault_tests`.

### Resume after a confirmed Binance Testnet data reset

A Testnet reset deletes exchange history and can reuse trade and order IDs. A database from the previous exchange run must be archived before starting a new run. The reset starts a fresh local budget and P&L history. Existing archive folders and backups retain the old results. Check current balances and orders through the API using `deploy/check-testnet-fill.py` with the service environment. The Testnet key management website does not provide the Spot wallet screens described for the main Binance website.

For the default deployment paths, stop the bot, make a verified backup, and archive the SQLite files:

```bash
sudo systemctl stop crypto-bot.service
sudo systemctl start crypto-bot-backup.service
sudo journalctl -u crypto-bot-backup.service -n 5 --no-pager
```

Continue after the backup service reports success:

```bash
archive="/var/lib/crypto-bot/reset-$(date -u +%Y%m%dT%H%M%S%NZ)"
sudo install -d -o crypto-bot -g crypto-bot -m 0700 "$archive"
for suffix in "" "-wal" "-shm"; do
    if sudo test -e "/var/lib/crypto-bot/crypto_bot_testnet.db$suffix"; then
        sudo mv -- "/var/lib/crypto-bot/crypto_bot_testnet.db$suffix" "$archive/"
    fi
done
sudo systemctl reset-failed crypto-bot.service
sudo systemctl start crypto-bot.service
sudo journalctl -u crypto-bot.service -n 40 --no-pager
```

Keep `BOT_MODE=testnet`. The bot reconstructs bot-owned executions still available in the current exchange history and initializes a new allocation from `BOT_TESTNET_BUDGET`. This requires sufficient Testnet funds. When the service runs, check `curl --fail-with-body http://127.0.0.1:3001/api/health` after the next closed candle.

### Protection rejected during startup

A recovered position can have an entry price whose stop and target no longer bracket the current market price. If Binance explicitly rejects protection, recovery checks open orders again and attempts a market sell capped at the tracked quantity and available base balance. It then replays the exit and refreshes position and budget state before resuming. An uncertain protection response retains its pending ID and requires reconciliation. Deploy this behavior with Testnet credentials and review the protection failure alert and recorded sell after startup.

### Pause entries and manage drawdown

The updated binary adds `pause`, `resume`, `control-status` and `drawdown-reset`. Load the service's environment for these commands so they address the same database and symbol as the running bot. Run this function on the server:

```bash
bot_control() {
    sudo systemd-run --quiet --wait --pipe --collect \
      --property=User=crypto-bot \
      --property=EnvironmentFile=/etc/crypto-bot/crypto-bot.env \
      --working-directory=/var/lib/crypto-bot \
      /opt/crypto-bot/bin/crypto-bot "$1"
}
bot_control control-status
```

Use `bot_control pause` to block new buys and `bot_control resume` to release the operator pause. The bot continues processing market data, exchange executions, strategy sells, and protective orders while paused. Manual Testnet buys use the same entry gate. An order already being submitted can complete after pause is requested. Allow it to reconcile and check position state.

`BOT_MAX_DRAWDOWN=0.05` sets a 5% limit from the recorded equity peak. The default is 0.05. Equity includes the tracked open position, with the persistent budget used when configured. The baseline starts at the first fresh observation after this feature is enabled. New highs raise the saved peak. Restarts, UTC midnight, changing the limit and `resume` preserve an existing drawdown halt.

Equity is sampled on closed candles and during Testnet reconciliation after connection or execution events. The drawdown control blocks new buys when the threshold is reached. Existing positions continue using their exits and protective orders. Sampling delay, price gaps and slippage can increase losses beyond the configured percentage.

To acknowledge a drawdown halt, keep the bot running, pause entries and inspect its current state:

```bash
bot_control pause
bot_control control-status
```

After reviewing the loss, `bot_control drawdown-reset` sets the peak to the latest sampled equity and clears the drawdown halt. It requires an operator pause and a recent positive equity sample. It preserves the pause. Then use `bot_control resume` when ready. Daily loss, entry-count, and consecutive-loss circuit breakers continue to apply independently.

`/api/status` includes `control` with the peak, equity, drawdown fraction, pause and drawdown halt. `/api/health` reports `ready_for_entries=false` for a pause, drawdown halt, missing Testnet control or stale equity sample. A paused healthy process can still report `ok=true`. SQLite backups include these controls.

After deploying to Testnet, run `pause`, verify the health response, restart the service, and verify that the pause persists. Observe a protected position exit while paused. Resume afterward and retain the database and logs from the exercise.

## Binance Spot live mode

Use [the live environment template](crypto-bot-live.env.example) for preflight. The template uses BTCUSDT and port 3002 alongside the Testnet service. Install it as `/etc/crypto-bot/crypto-bot-live.env` with mode `0600`, owned by root, and fill in the four blank settings there. Use the following preflight command on the server:

```bash
sudo systemd-run --quiet --wait --pipe --collect \
  --property=User=crypto-bot \
  --property=EnvironmentFile=/etc/crypto-bot/crypto-bot-live.env \
  /opt/crypto-bot/bin/crypto-bot live-check
```

Use a dedicated Binance Spot account or sub-account and a separate service configuration. Set `BOT_MODE=live`, `BINANCE_LIVE_API_KEY`, `BINANCE_LIVE_SECRET_KEY`, `BOT_LIVE_BUDGET` (in the symbol's quote currency), and `LIVE_DATABASE_URL=sqlite:///absolute/path/crypto_bot_live.db?mode=rwc`. Use a new private database file on the service host and a different loopback API port if running alongside Testnet. Configure the order cap, realized loss, drawdown and entry limits explicitly for the allocation. Use one bot instance and one database for the account. The file is tied to the configured symbol and API key fingerprint, so handle key rotation as an operator migration with the bot stopped and the account reconciled.

Run `crypto-bot live-check` with the live environment. It reads the account and symbol filters and sends Binance's test order request, which validates parameters and permissions without executing a trade. Use a Spot-trading key restricted to the server IP with withdrawals disabled. Review the account, limits, and live backup path before enabling execution.

To start the live service, set `BOT_LIVE_TRADING=I_ACCEPT_REAL_ORDERS`. A fresh database starts with entries paused. Verify the budget and account reconciliation, health, and controls before issuing `resume` with the live service environment. An existing database retains the operator pause and drawdown halt across restarts. The allocation sizes entries, while available exchange balance provides a second limit. Pausing preserves recovery and protective exits, including an emergency sell if protection is definitively rejected.

The live bot saves market order and protective order identifiers before submission. If an order remains unconfirmed, keep the database and reconcile the identifier against Binance before intervening. A fresh database is refused when bot orders from an earlier live run are present. Use a verified backup when recovering an existing run.

### Start the live service with entries paused

After preflight passes, install the live units from the server checkout at `/home/src/crypto-bot`. The paths below match the live environment template. The same backup script serves both units and writes live backups to `/var/backups/crypto-bot-live`.

```bash
cd /home/src/crypto-bot
sudo install -d -o crypto-bot -g crypto-bot -m 0700 /var/lib/crypto-bot-live /var/backups/crypto-bot-live
sudo install -o root -g root -m 0755 deploy/backup-sqlite.sh /opt/crypto-bot/bin/backup-sqlite.sh
sudo install -o root -g root -m 0644 deploy/systemd/crypto-bot-live{.service,-backup.service,-backup.timer} /etc/systemd/system/
sudo systemctl daemon-reload
```

Save the pause before enabling the service. Run both the pause command and the status check against the live environment.

```bash
live_control() {
    sudo systemd-run --quiet --wait --pipe --collect \
      --property=User=crypto-bot \
      --property=EnvironmentFile=/etc/crypto-bot/crypto-bot-live.env \
      --working-directory=/var/lib/crypto-bot-live \
      /opt/crypto-bot/bin/crypto-bot "$1"
}
live_control pause
```

Confirm the output reports `environment: live` and `paused: true`. Set `BOT_LIVE_TRADING=I_ACCEPT_REAL_ORDERS` in the live environment file and start the live service. Starting with a saved pause keeps entries blocked. An existing tracked position can still trigger recovery and exits.

```bash
sudo systemctl start crypto-bot-live.service
sudo journalctl -u crypto-bot-live.service -n 30 --no-pager
curl -sS http://127.0.0.1:3002/api/health
curl -sS http://127.0.0.1:3002/api/status
sudo systemctl start crypto-bot-live-backup.service
sudo journalctl -u crypto-bot-live-backup.service -n 8 --no-pager
sudo systemctl enable --now crypto-bot-live-backup.timer
```

After a candle closes, verify health, the persisted pause, the configured budget and the flat position for a new account. Check for a fresh `Created` line under `/var/backups/crypto-bot-live`.

### Rehearse a live database restore

Paste the full path from that `Created` line when prompted. The rehearsal copies the backup into a private temporary directory and checks its contents as the service user.

```bash
read -r -p "Full live backup path: " backup
sudo -u crypto-bot bash -e -s -- "$backup" <<'BASH'
restore_dir=$(mktemp -d /tmp/crux-live-restore.XXXXXXXX)
restored="$restore_dir/crypto_bot_live.db"
install -m 0600 -- "$1" "$restored"
printf 'Restored copy: %s\n' "$restored"

integrity=$(sqlite3 -readonly -bail "$restored" 'PRAGMA integrity_check;')
printf 'SQLite integrity: %s\n' "$integrity"
[[ "$integrity" == ok ]]

sqlite3 -readonly -bail -header -column "$restored" <<'SQL'
SELECT count(*) AS live_identity_rows FROM live_database_identity;
SELECT symbol, capital FROM testnet_budget;
SELECT cash, equity, coalesce(position_quantity, 0) AS tracked_btc,
       datetime(updated_at / 1000, 'unixepoch') AS snapshot_utc
FROM bot_state;
SELECT environment, symbol, paused, peak_equity, drawdown_halted
FROM trading_controls WHERE environment = 'live';
SELECT count(*) AS pending_market_orders FROM live_market_intent;
SQL
BASH
```

Check for `SQLite integrity: ok`, one live identity row, and the budget and pause state you expect at the backup time. The SQLite budget table keeps its historical name in both modes.

Check the effective live commissions, including fees paid in a third asset, when evaluating results. The ledger preserves fees in their native asset and currently converts only base and quote commissions into quote P&L.
