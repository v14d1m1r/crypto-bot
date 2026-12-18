#!/usr/bin/env bash
set -euo pipefail

case "${1:-testnet}" in
  testnet)
    database_path="${CRYPTO_BOT_DB_PATH:-/var/lib/crypto-bot/crypto_bot_testnet.db}"
    backup_directory="${CRYPTO_BOT_BACKUP_DIR:-/var/backups/crypto-bot}"
    backup_name=crypto_bot_testnet
    case "$database_path" in
      /var/lib/crypto-bot/*.db) ;;
      *) echo "Refusing unexpected database path: $database_path" >&2; exit 1 ;;
    esac
    case "$backup_directory" in
      /var/backups/crypto-bot|/var/backups/crypto-bot/*) ;;
      *) echo "Refusing unexpected backup directory: $backup_directory" >&2; exit 1 ;;
    esac
    ;;
  live)
    database_path=/var/lib/crypto-bot-live/crypto_bot_live.db
    backup_directory=/var/backups/crypto-bot-live
    backup_name=crypto_bot_live
    ;;
  *) echo "Expected backup mode: testnet or live" >&2; exit 1 ;;
esac

test -f "$database_path"
command -v sqlite3 >/dev/null
umask 077
mkdir -p "$backup_directory"

timestamp="$(date -u +%Y%m%dT%H%M%SZ)"
backup_database() {
  local source="$1" name="$2"
  local temporary="$backup_directory/.$name-$timestamp.db.tmp"
  local destination="$backup_directory/$name-$timestamp.db"
  test -f "$source"
  sqlite3 "$source" ".timeout 5000" ".backup '$temporary'"
  sqlite3 "$temporary" "PRAGMA quick_check" | grep -qx "ok"
  mv -- "$temporary" "$destination"
  find "$backup_directory" -maxdepth 1 -type f -name "$name-*.db" -mtime +14 -delete
  echo "Created $destination"
}

backup_database "$database_path" "$backup_name"
# Older, single-market databases have no market_identity table.
if [[ "$(sqlite3 "$database_path" "SELECT count(*) FROM sqlite_schema WHERE name='market_identity'")" == 1 ]] &&
   [[ "$(sqlite3 "$database_path" "SELECT paired FROM market_identity WHERE id=1")" == 1 ]]; then
  secondary="${database_path%.db}.solusdt.db"
  test -f "$secondary"
  test "$(sqlite3 "$secondary" "SELECT symbol FROM market_identity WHERE paired=1")" = SOLUSDT
  backup_database "$secondary" "$backup_name.solusdt"
fi
