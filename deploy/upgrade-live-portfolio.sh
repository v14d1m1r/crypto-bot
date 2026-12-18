#!/usr/bin/env bash
# Run one phase at a time from the tested checkout on the standard systemd host.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
service=crypto-bot-live.service
data=/var/lib/crypto-bot-live
db=$data/crypto_bot_live.db
sol=$data/crypto_bot_live.solusdt.db
envfile=/etc/crypto-bot/crypto-bot-live.env
candidate=$envfile.portfolio
bin=/opt/crypto-bot/bin/crypto-bot
next=$bin-portfolio
api=http://127.0.0.1:3002/api
fail() { echo "STOP: $*" >&2; exit 1; }
[[ $EUID == 0 ]] || fail "run this helper with sudo"
[[ -f $envfile && -s $db ]] || fail "expected an existing live installation"
control() {
  systemd-run --quiet --wait --pipe --collect --property=User=crypto-bot \
    --property="EnvironmentFile=$1" --working-directory="$data" "$2" "$3"
}
old_paused() {
  # SQLite can create WAL sidecars even for read-only queries.
  [[ $(runuser -u crypto-bot -- sqlite3 -readonly "$db" "SELECT paused FROM trading_controls WHERE environment='live' AND symbol='BTCUSDT'") == 1 ]] ||
    fail "BTC must be paused first"
}
both_paused() {
  old_paused
  [[ -s $sol && $(runuser -u crypto-bot -- sqlite3 -readonly "$sol" "SELECT paused FROM trading_controls WHERE environment='live' AND symbol='SOLUSDT'") == 1 ]] ||
    fail "missing SOL database or operator pause"
}
verify() {
  systemctl is-active --quiet "$service" || fail "live service is not active"
  curl -fsS --max-time 10 "$api/portfolio" | python3 -c '
import json,sys
markets=json.load(sys.stdin)["markets"]
if [m["config"]["symbol"] for m in markets] != ["BTCUSDT","SOLUSDT"]:
    sys.exit("Unexpected markets")
for m in markets:
    c=m["config"]
    print(c["symbol"],"allocation",c["starting_cash"],"cap",c["max_order_quote"],"state",m["bot"],"health",m["health"])
    if not (c["mode"]=="live" and c["starting_cash"]==100 and c["max_order_quote"]==50 and
            c["interval"]=="4h" and c["strategy"]=="D" and c["risk_per_trade"]==0.005 and
            c["fast_ema"]==20 and c["slow_ema"]==50 and m["budget"] and m["bot"] and
            m["health"]["ok"] and m["control"]["paused"] and not m["health"]["ready_for_entries"]
            and m["health"]["reason"]=="operator pause is active" and
            not m["risk"]["halted"] and not m["control"]["drawdown_halted"]):
        sys.exit("Unexpected settings, stale data or a risk halt. Keep both markets paused.")'
}
case "${1:-}" in
  stage)
    systemctl is-active --quiet "$service" || fail "expected the existing live service"
    [[ -d /var/backups/crypto-bot-live && -f /opt/crypto-bot/bin/backup-sqlite.sh ]] || fail "expected the standard live backup installation"
    for tool in sqlite3 python3 curl systemd-run runuser; do
      command -v "$tool" >/dev/null || fail "missing $tool"
    done
    [[ ! -e /etc/systemd/system/crypto-bot-live.service.d/portfolio.conf && ! -e $candidate && ! -e $sol && ! -e $next ]] || fail "previous staging files or SOL database exist"
    [[ $(systemctl show -p ExecStart --value "$service") == *"path=$bin ;"* ]] || fail "unexpected service binary"
    [[ $(systemctl show -p EnvironmentFiles --value "$service") == "$envfile "* ]] || fail "unexpected service environment"
    python3 - "$envfile" "$candidate" "$db" <<'PY'
from pathlib import Path
import sys
src,dest,db=sys.argv[1:]
lines=Path(src).read_text().splitlines()
values={}
for line in lines:
    if not line.strip() or line.lstrip().startswith(("#",";")): continue
    key,sep,value=line.partition("=")
    key=key.strip()
    if not sep or key in values or line.endswith("\\"):sys.exit("Expected one simple assignment per setting")
    values[key]=value.strip().strip(chr(34)+chr(39))
if (values.get("BOT_MODE")!="live" or values.get("BOT_SYMBOL","BTCUSDT")!="BTCUSDT" or
    "BOT_SYMBOLS" in values or values.get("LIVE_DATABASE_URL")!="sqlite://"+db+"?mode=rwc" or
    values.get("BOT_API_ADDRESS")!="127.0.0.1:3002" or float(values["BOT_LIVE_BUDGET"])!=100):
    sys.exit("Expected the standard single BTC live environment and 100 USDT allocation")
new=dict(BOT_SYMBOLS="BTCUSDT,SOLUSDT",BOT_INTERVAL="4h",BOT_STRATEGY="D",BOT_FAST_EMA="20",
         BOT_SLOW_EMA="50",BOT_LIVE_BUDGET="200",BOT_RISK_PER_TRADE="0.005",
         BOT_MAX_ORDER_QUOTE="50",BOT_LIVE_TRADING="disabled")
new["BOT_STALE_DATA_SECONDS"]="43230"
with open(dest,"x") as out:
    for line in lines:
        if line.partition("=")[0].strip() not in new: print(line,file=out)
    for k,v in new.items():print(k+"="+v,file=out)
PY
    install -o root -g root -m 0755 target/release/crypto-bot "$next"
    control "$candidate" "$next" live-check
    echo "Candidate checked with order execution disabled. Original service unchanged."
    ;;
  pause)
    [[ -f $candidate && ! -e $sol ]] || fail "stage first"
    control "$envfile" "$bin" pause
    old_paused
    curl -fsS "$api/status" | python3 -m json.tool
    ;;
  migrate)
    [[ ! -e $sol && -f $candidate ]] || fail "expected a staged candidate and no SOL ledger"
    grep -qx 'BOT_LIVE_TRADING=disabled' "$candidate" || fail "disable execution for migration"
    old_paused
    control "$candidate" "$next" live-check
    curl -fsS "$api/health" | python3 -c 'import json,sys
h=json.load(sys.stdin)
if not (h.get("ok") and h.get("paused") and h.get("ready_for_entries")==False):sys.exit("Current bot must be healthy and paused")'
    # Rehearse against an online copy. Failed checks leave the current bot running paused.
    trial=$(runuser -u crypto-bot -- mktemp -d "$data/portfolio-check.XXXXXXXX")
    runuser -u crypto-bot -- sqlite3 -readonly "$db" ".backup '$trial/btc.db'"
    trial_env=$(mktemp /etc/crypto-bot/portfolio-check.XXXXXXXX)
    trap 'unlink "$trial_env"' EXIT
    cat "$candidate" > "$trial_env"
    printf '\nLIVE_DATABASE_URL=sqlite://%s/btc.db?mode=rwc\n' "$trial" >> "$trial_env"
    echo "Rehearsing on a copy in $trial"
    control "$trial_env" "$next" prepare-live-portfolio
    [[ -s $trial/btc.solusdt.db && ! -e $sol ]] || fail "unexpected rehearsal output"
    old_paused
    backup=$(mktemp -d /var/backups/crypto-bot-live/pre-portfolio.XXXXXXXX)
    echo "Pre-migration backup: $backup"
    cp -p "$envfile" "$backup/live.env"
    cp -p "$bin" "$backup/crypto-bot"
    cp -p /opt/crypto-bot/bin/backup-sqlite.sh "$backup/backup-sqlite.sh"
    systemctl stop "$service"
    old_paused
    runuser -u crypto-bot -- sqlite3 -readonly "$db" ".backup '$trial/stopped.db'"
    runuser -u crypto-bot -- cat "$trial/stopped.db" > "$backup/btc.db"
    [[ $(sqlite3 -readonly "$backup/btc.db" 'PRAGMA integrity_check') == ok ]] || fail "invalid backup"
    control "$candidate" "$next" prepare-live-portfolio
    both_paused
    install -o root -g root -m 0755 deploy/backup-sqlite.sh /opt/crypto-bot/bin/backup-sqlite.sh
    install -o root -g root -m 0644 deploy/systemd/crypto-bot-live-backup.{timer,service} /etc/systemd/system/
    install -d -m 0755 /etc/systemd/system/crypto-bot-live.service.d
    printf '[Service]\nExecStart=\nExecStart=%s bot\n' "$next" > /etc/systemd/system/crypto-bot-live.service.d/portfolio.conf
    install -o root -g root -m 0600 "$candidate" "$envfile"
    chmod 0644 /etc/systemd/system/crypto-bot-live.service.d/portfolio.conf
    systemctl daemon-reload
    echo "Migration prepared. Service stopped. Both markets paused. Execution disabled."
    ;;
  start-paused)
    both_paused
    grep -qx 'BOT_LIVE_TRADING=I_ACCEPT_REAL_ORDERS' "$envfile" || fail "review the live opt-in first"
    [[ $(systemctl show -p ExecStart --value "$service") == *"path=$next ;"* ]] || fail "unexpected service binary"
    systemctl start "$service"
    echo "Check logs and run verify once both streams have connected."
    ;;
  verify)
    both_paused
    verify
    systemctl start crypto-bot-live-backup.service
    systemctl enable --now crypto-bot-live-backup.timer
    journalctl -u crypto-bot-live-backup.service -n 10 --no-pager
    ;;
  resume)
    both_paused
    verify
    control "$envfile" "$next" resume
    curl -fsS "$api/health" | python3 -m json.tool
    ;;
  pause-both)
    [[ -s $sol ]] || fail "expected both databases"
    control "$envfile" "$next" pause
    both_paused
    ;;
  *) fail "choose stage, pause, migrate, start-paused, verify, resume or pause-both" ;;
esac
