"""Compare local and Binance Spot Testnet fill identities without modifying either."""
import argparse
import hashlib
import hmac
import json
import os
import sqlite3
import sys
import time
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, unquote
from urllib.request import HTTPRedirectHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def exchange_reader(env):
    base = env.get("BINANCE_TESTNET_REST_BASE", "https://testnet.binance.vision").rstrip("/")
    if env.get("BOT_MODE") != "testnet" or base not in {
        "https://testnet.binance.vision", "https://api1.testnet.binance.vision"
    }:
        raise ValueError("Expected the service's Binance Spot Testnet configuration")
    key = env["BINANCE_TESTNET_API_KEY"]
    secret = env["BINANCE_TESTNET_SECRET_KEY"].encode()
    http = build_opener(NoRedirect())
    with http.open(base + "/api/v3/time", timeout=10) as response:
        server_time = json.load(response)["serverTime"]
    started = time.monotonic()

    def get(endpoint, **params):
        params["timestamp"] = server_time + int((time.monotonic() - started) * 1000)
        query = urlencode(params)
        sig = hmac.new(secret, query.encode(), hashlib.sha256).hexdigest()
        req = Request(f"{base}/api/v3/{endpoint}?{query}&signature={sig}", headers={"X-MBX-APIKEY": key})
        try:
            with http.open(req, timeout=10) as response:
                return json.load(response)
        except HTTPError as error:
            try:
                code = json.load(error).get("code")
            except (ValueError, AttributeError):
                code = None
            if endpoint == "myTrades" and "orderId" in params and code == -2013:
                return []
            raise ValueError(f"{endpoint} returned HTTP {error.code}, Binance code {code}") from None
    return get


def compare(db, symbol, trade_id, get):
    select = """SELECT trade_id, exchange_order_id, timestamp FROM exchange_fills
                WHERE environment='testnet' AND symbol=?"""
    local = db.execute(select + " AND trade_id=?", (symbol, trade_id)).fetchone()
    if not local:
        raise ValueError(f"Fill {trade_id} absent from configured local {symbol} database")
    latest = db.execute(select + " ORDER BY timestamp DESC, trade_id DESC LIMIT 1", (symbol,)).fetchone()
    orders = get("openOrders", symbol=symbol)
    print(json.dumps({"symbol": symbol, "open_orders": [
        {k: o[k] for k in ("orderId", "orderListId", "side", "type", "status", "origQty", "executedQty")}
        for o in orders
    ]}))
    account = get("account", omitZeroBalances="true")
    print(json.dumps({"balances": [balance for balance in account["balances"]
                                   if balance["asset"] in ("BTC", "USDT")]}))
    for fill_id, order, timestamp in dict.fromkeys((local, latest)):
        local_identity = (fill_id, order, timestamp)
        result = {"local": dict(zip(("trade_id", "order_id", "time_ms"), local_identity))}
        for label, params in (("by_trade_id", {}), ("by_order_and_trade_id", {"orderId": order})):
            rows = get("myTrades", symbol=symbol, fromId=fill_id, limit=1, **params)
            row = next((r for r in rows if r["id"] == fill_id), None)
            result[label] = "absent" if row is None else (
                "match" if (row["id"], row["orderId"], row["time"]) == local_identity else
                {"different_order_or_time": [row["orderId"], row["time"]]}
            )
        print(json.dumps(result))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trade_id", type=int, nargs="?")
    args = parser.parse_args()
    url = os.getenv("TESTNET_DATABASE_URL", "sqlite://crypto_bot_testnet.db?mode=rwc")
    if not url.startswith("sqlite://"):
        raise ValueError("Expected a file-backed sqlite:// Testnet database URL")
    path = Path(unquote(url[len("sqlite://"):].partition("?")[0])).resolve()
    with sqlite3.connect(path.as_uri() + "?mode=ro", uri=True) as db:
        if args.trade_id is None:
            row = db.execute("SELECT trade_id FROM exchange_fills WHERE environment='testnet' AND symbol=? ORDER BY timestamp DESC LIMIT 1",
                             (os.getenv("BOT_SYMBOL", "BTCUSDT").upper(),)).fetchone()
            if row is None:
                raise ValueError("No local Testnet fills found")
            args.trade_id = row[0]
        compare(db, os.getenv("BOT_SYMBOL", "BTCUSDT").upper(), args.trade_id, exchange_reader(os.environ))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, sqlite3.Error, KeyError, OSError, URLError) as error:
        # HTTP exceptions can contain signed URLs. Print only sanitized diagnostics.
        sys.exit(f"Diagnostic failed: {error}" if isinstance(error, (ValueError, sqlite3.Error, KeyError))
                 else f"Diagnostic connection failed ({type(error).__name__})")
