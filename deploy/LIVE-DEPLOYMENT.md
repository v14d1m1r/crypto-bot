# Routine live updates for BTC/USDT and SOL/USDT

Use this for reviewed, binary-only releases **after** the [one-time BTC migration](README.md#existing-live-btc-account-with-a-100-usdt-allocation). The live service must already run `/opt/crypto-bot/bin/crypto-bot-portfolio` with both ledgers on port 3002. The Testnet service uses a different executable.

**A successful update leaves both markets paused.** Recovery and protective exits can still place real orders while entries are paused. Avoid concurrent deployments, manual trades, withdrawals and control changes during the update. Check Binance for unresolved orders and confirm any open positions have exchange-side protection before starting.

## 1. Pull and deploy

Run on the server as the deployment user with Rust installed. Run each block separately and stop at the first error.

```bash
cd /home/src/crypto-bot &&
git status --short --branch
```

Confirm you are on a clean `master` branch. Pull the release you reviewed and pushed.

```bash
git pull --ff-only origin master &&
git log -1 --oneline
```

Confirm the commit matches the intended release before running the script with sudo. Releases that change database formats, budgets, markets, systemd units or backup scripts need their own review and deployment steps. This command updates only the live executable.

```bash
sudo bash deploy/update-live.sh
```

The updater runs locked tests and a release build as the deployment user while the old service continues trading. It checks the candidate using the existing account and non-executing test orders. It then pauses both markets, verifies the existing service and daily backups, and stops the service for a matched backup of both ledgers. It replaces the executable atomically, starts with entries paused, waits for both streams, checks the running executable and verifies both markets and backups again.

Keep the printed `/var/backups/crypto-bot-update.XXXXXXXX` path. Each private directory contains the previous executable, a copy of the live environment **including credentials**, and two integrity-checked SQLite snapshots after a successful update. These directories are separate from the rotating daily backups. Monitor disk space and retain them securely.

## 2. Review the result

```bash
sudo systemctl status crypto-bot-live.service --no-pager
sudo journalctl -u crypto-bot-live.service -n 50 --no-pager
curl -fsS http://127.0.0.1:3002/api/portfolio | python3 -m json.tool
sudo journalctl -u crypto-bot-live-backup.service -n 10 --no-pager
sudo systemctl is-active crypto-bot-live-backup.timer
```

Look for two fresh backup paths with matching timestamps. Compare the ledger balances, fills, positions and protective orders with Binance. Check these values for both markets.

| Setting | Expected |
| --- | --- |
| Symbols and mode | BTCUSDT and SOLUSDT, live |
| Initial allocations | 100 USDT each, 200 USDT total. Current equity includes P&L. |
| Maximum buy | 50 USDT per order. Protective exits can be larger. |
| Strategy | D, 4h, EMA 20/50, risk 0.005 per allocation |
| Health | `ok=true`, `ready_for_entries=false`, reason `operator pause is active` |
| Controls | Both paused, no risk or drawdown halt |

If the bot was already paused, keep it paused until the original reason has been resolved. Never reset a halt to make a deployment pass.

## 3. Authorize new buys separately

**This permits real purchases on both markets.** Only run it after successful verification and review.

```bash
sudo bash deploy/upgrade-live-portfolio.sh resume
```

Check the health of both markets and confirm the intended pause state. Use Ctrl+C to leave the log viewer.

```bash
curl -fsS http://127.0.0.1:3002/api/health | python3 -m json.tool
sudo journalctl -u crypto-bot-live.service -f
```

## Pause both markets

```bash
cd /home/src/crypto-bot &&
sudo bash deploy/upgrade-live-portfolio.sh pause-both
curl -fsS http://127.0.0.1:3002/api/portfolio | python3 -m json.tool
```

Confirm both pauses. If the command fails, either market may still be trading. Inspect the service, both ledgers and Binance immediately.

## If an update fails

Start with the service status and logs in step 2. The API can be unavailable during startup or while stopped. The updater never automatically resumes purchases or restores old trading data.

- **Before pausing** the original service can still trade. Resolve the reported build, checkout or configuration issue first.
- **During pause or verification** check both pause flags. If the service is running, investigate any pending fills, stale feeds, missing protection or risk halts. After resolving the cause, repeat the verification below.
- **During backup, before installation** the old executable is still installed and the service may be stopped. Check free space, permissions, both ledgers and the environment. A partial backup is unsafe to restore. If the original installation is intact and both pauses are confirmed, start it with `sudo bash deploy/upgrade-live-portfolio.sh start-paused`.
- **After installation** inspect the logs and exchange state first. If the streams were still connecting, wait for synchronization and repeat verification. If the new build cannot run, use the recovery procedure below only after confirming database compatibility.

```bash
sudo bash deploy/upgrade-live-portfolio.sh verify
```

### Recover the previous executable

Use the recovery directory printed by **this update**. Confirm the previous executable understands the current database schema and the environment is unchanged. Inspect any orders or fills since the update. Leave both live databases in place. If compatibility or exchange state is uncertain, keep entries paused and reconcile before proceeding.

```bash
cd /home/src/crypto-bot
read -r -p "Full recovery directory from this update: " backup
sudo test -x "$backup/crypto-bot-portfolio" &&
sudo cmp -s "$backup/live.env" /etc/crypto-bot/crypto-bot-live.env &&
sudo systemctl stop crypto-bot-live.service &&
sudo install -o root -g root -m 0755 "$backup/crypto-bot-portfolio" /opt/crypto-bot/bin/crypto-bot-portfolio.rollback &&
sudo mv -fT /opt/crypto-bot/bin/crypto-bot-portfolio.rollback /opt/crypto-bot/bin/crypto-bot-portfolio &&
sudo bash deploy/upgrade-live-portfolio.sh start-paused
```

Wait for both streams, run `sudo bash deploy/upgrade-live-portfolio.sh verify` and repeat step 2. A database restore is a separate recovery operation. Keep both matching snapshots together and reconcile against Binance before resuming. Restoring stale data can hide real fills.
