#!/usr/bin/env bash
# Routine binary updates after the BTC + SOL migration. Never authorize new buys here.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
service=crypto-bot-live.service
binary=/opt/crypto-bot/bin/crypto-bot-portfolio
envfile=/etc/crypto-bot/crypto-bot-live.env
data=/var/lib/crypto-bot-live
api=http://127.0.0.1:3002/api
helper=deploy/upgrade-live-portfolio.sh

fail() { echo "STOP: $*" >&2; exit 1; }
[[ $# == 0 && $EUID == 0 && -n ${SUDO_USER:-} && $SUDO_USER != root ]] ||
  fail "Run sudo bash deploy/update-live.sh from your non-root deployment account."
exec 9>/run/lock/crypto-bot-live-update.lock
flock -n 9 || fail "Another live update is running."
for tool in runuser sqlite3 python3 curl systemctl systemd-run; do
  command -v "$tool" >/dev/null || fail "Missing $tool"
done

running_binary() {
  local pid
  systemctl is-active --quiet "$service" || return 1
  pid=$(systemctl show -p MainPID --value "$service") || return 1
  [[ $pid =~ ^[1-9][0-9]*$ && /proc/$pid/exe -ef "$binary" ]]
}
running_binary || fail "Expected the active, migrated portfolio service."
[[ $(systemctl show -p ExecStart --value "$service") == *"path=$binary ;"* &&
   $(systemctl show -p EnvironmentFiles --value "$service") == "$envfile "* &&
   -s $data/crypto_bot_live.db && -s $data/crypto_bot_live.solusdt.db ]] ||
  fail "Unexpected live unit, environment or missing portfolio database."

# Run Cargo and all project build scripts as the deployment account, without live secrets.
runuser -u "$SUDO_USER" -- bash -ec '
  export PATH="$HOME/.cargo/bin:$PATH"
  export CARGO_TARGET_DIR="$PWD/target"
  umask 022
  revision=$(git rev-parse HEAD)
  if [[ $(git branch --show-current) != master || $revision != "$(git rev-parse origin/master)" ]]; then
    echo "Expected master at origin/master. Pull the reviewed revision first." >&2
    exit 1
  fi
  check_tree() {
    local changes
    changes=$(git status --porcelain)
    [[ -z $changes && $(git rev-parse HEAD) == "$revision" ]] ||
      { echo "Checkout changed or dirty. Inspect git status." >&2; exit 1; }
  }
  check_tree
  echo "Testing and building $revision"
  cargo test --locked
  cargo build --release --locked
  check_tree
'
[[ -x target/release/crypto-bot ]] || fail "Release binary missing."

candidate=$(mktemp "$binary.new.XXXXXXXX")
backup=
phase="before requesting a pause"
cleanup() {
  local status=$?
  if [[ -n $candidate && -f $candidate ]]; then unlink "$candidate"; fi
  if (( status != 0 )); then
    echo "Update failed $phase. Check both markets, systemd and Binance before continuing." >&2
    if [[ -n $backup ]]; then echo "Backup directory (check completeness): $backup" >&2; fi
  fi
}
trap cleanup EXIT
install -o root -g root -m 0755 target/release/crypto-bot "$candidate"

# Read the effective environment with systemd. Never source secrets as shell code.
check_live() {
  systemd-run --quiet --wait --pipe --collect --property=User=crypto-bot \
    --property="EnvironmentFile=$envfile" --working-directory="$data" "$@"
}
check_live /usr/bin/python3 -c '
import os, sys
required = dict(BOT_MODE="live", BOT_SYMBOLS="BTCUSDT,SOLUSDT",
    BOT_API_ADDRESS="127.0.0.1:3002", BOT_LIVE_TRADING="I_ACCEPT_REAL_ORDERS",
    LIVE_DATABASE_URL="sqlite:///var/lib/crypto-bot-live/crypto_bot_live.db?mode=rwc",
    BOT_LIVE_BUDGET="200", BOT_MAX_ORDER_QUOTE="50", BOT_INTERVAL="4h",
    BOT_STRATEGY="D", BOT_FAST_EMA="20", BOT_SLOW_EMA="50", BOT_RISK_PER_TRADE="0.005")
for key, expected in required.items():
    if os.environ.get(key) != expected:
        sys.exit("Review unexpected live setting " + key)'
check_live /usr/bin/env BOT_LIVE_TRADING=disabled "$candidate" live-check
running_binary || fail "Live service changed during build."
phase="while pausing or checking the existing service"
bash "$helper" pause-both
bash "$helper" verify

# Keep a private, matched recovery set separate from the rotating daily backups.
backup=$(mktemp -d /var/backups/crypto-bot-update.XXXXXXXX)
echo "Recovery directory: $backup"
install -m 0700 "$binary" "$backup/crypto-bot-portfolio"
install -m 0600 "$envfile" "$backup/live.env"
snapshot() {
  local name=$1 tmp
  # Opening a WAL database as root can leave root-owned sidecars.
  tmp=$(runuser -u crypto-bot -- mktemp "$data/.update.XXXXXXXX")
  runuser -u crypto-bot -- sqlite3 -readonly "$data/$name" ".backup '$tmp'"
  runuser -u crypto-bot -- cat "$tmp" > "$backup/$name"
  runuser -u crypto-bot -- unlink "$tmp"
  [[ $(sqlite3 "$backup/$name" 'PRAGMA integrity_check') == ok ]] ||
    fail "Invalid SQLite snapshot for $name"
}

phase="during shutdown or backup, before replacing the executable"
systemctl stop "$service"
snapshot crypto_bot_live.db
snapshot crypto_bot_live.solusdt.db
cmp -s "$envfile" "$backup/live.env" || fail "Environment changed during update."
phase="during installation or startup with entries paused"
mv -fT "$candidate" "$binary"
candidate=
bash "$helper" start-paused

# Wait for both streams to synchronize before running the stricter portfolio checks.
for attempt in {1..45}; do
  if running_binary && curl -fs --max-time 3 "$api/health" >/dev/null; then break; fi
  sleep 2
done
running_binary || fail "Updated service is not running the installed executable."
curl -fsS --max-time 5 "$api/health" >/dev/null
bash "$helper" verify
echo "Update verified. Both markets remain paused. Review deploy/LIVE-DEPLOYMENT.md before resuming."
