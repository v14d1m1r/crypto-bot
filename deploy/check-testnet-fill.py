"""Compare Testnet state or inspect protection levels for live Binance Spot orders."""
import argparse
import hashlib
import hmac
import json
import os
import sqlite3
import sys
import time
from pathlib import Path
from decimal import Decimal
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, unquote
from urllib.request import HTTPRedirectHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def exchange_reader(env, mode="testnet"):
    if env.get("BOT_MODE") != mode:
        raise ValueError(f"Expected BOT_MODE={mode} in the service environment")
    if mode == "live":
        base = "https://api.binance.com"
        prefix = "BINANCE_LIVE"
    else:
        base = env.get("BINANCE_TESTNET_REST_BASE", "https://testnet.binance.vision").rstrip("/")
        if base not in {"https://testnet.binance.vision", "https://api1.testnet.binance.vision"}:
            raise ValueError("Expected a Binance Spot Testnet endpoint")
        prefix = "BINANCE_TESTNET"
    key = env[f"{prefix}_API_KEY"]
    secret = env[f"{prefix}_SECRET_KEY"].encode()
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


def local_position(db, symbol):
    # Keep both local reads on the same SQLite snapshot and release it before HTTP.
    with db:
        db.execute("BEGIN")
        state = db.execute(
            "SELECT position_quantity, cash, equity, updated_at FROM bot_state WHERE id=1"
        ).fetchone()
        orders = db.execute(
            """SELECT exchange_order_id, client_order_id, side, status, executed_quantity
               FROM exchange_orders WHERE environment='testnet' AND symbol=?
               AND status IN ('NEW','PARTIALLY_FILLED','PENDING_NEW','PENDING_CANCEL','EXECUTING')
               ORDER BY exchange_order_id""", (symbol,)
        ).fetchall()
    return state, orders


def compare_position(db, symbol, get):
    if symbol != "BTCUSDT":
        raise ValueError("--position supports the BTCUSDT deployment")
    state, local_orders = local_position(db, symbol)
    if state is None:
        raise ValueError("No bot state found in the configured database")
    orders = get("openOrders", symbol=symbol)
    account = get("account", omitZeroBalances="true")
    balances = {
        b["asset"]: {"free": b["free"], "locked": b["locked"]}
        for b in account["balances"] if b["asset"] in ("BTC", "USDT")
    }
    for asset in ("BTC", "USDT"):
        balances.setdefault(asset, {"free": "0", "locked": "0"})
    tracked = Decimal(str(state[0] or 0))
    total_btc = sum(Decimal(amount) for amount in balances["BTC"].values())
    bot_orders = [o for o in orders if o["clientOrderId"].startswith("crux")]
    local_ids = {o[0] for o in local_orders}
    remote_ids = {o["orderId"] for o in bot_orders}
    print(json.dumps({
        "symbol": symbol,
        "local_state_changed_during_check": (state, local_orders) != local_position(db, symbol),
        "local": {
            "tracked_btc": str(tracked), "cash": state[1], "equity": state[2],
            "updated_at_ms": state[3],
            "open_orders": [dict(zip(
                ("orderId", "clientOrderId", "side", "status", "executedQty"), row
            )) for row in local_orders],
        },
        "binance": {
            "balances": balances,
            "open_orders": [
                {**{key: order[key] for key in (
                    "orderId", "clientOrderId", "orderListId", "side", "type",
                    "status", "origQty", "executedQty"
                )}, "remainingQty": str(Decimal(order["origQty"]) - Decimal(order["executedQty"]))}
                for order in orders
            ],
        },
        "tracked_btc_exceeds_exchange_total": tracked > total_btc + Decimal("0.000000000001"),
        "local_only_open_bot_order_ids": sorted(local_ids - remote_ids),
        "binance_only_open_bot_order_ids": sorted(remote_ids - local_ids),
    }, indent=2))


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


def inspect_live_protection(symbol, sell_ids, get):
    for sell_id in sell_ids:
        sell = get("order", symbol=symbol, orderId=sell_id)
        list_id = sell["orderListId"]
        if (sell["symbol"] != symbol or sell["orderId"] != sell_id or sell["side"] != "SELL"
                or not sell["clientOrderId"].startswith("cruxL") or list_id < 0):
            raise ValueError(f"Order {sell_id} is not a live bot sell in an order list for {symbol}")
        protection = get("orderList", orderListId=list_id)
        if (protection["symbol"] != symbol or protection["orderListId"] != list_id
                or protection["contingencyType"] != "OCO"
                or sell_id not in {leg["orderId"] for leg in protection["orders"]}):
            raise ValueError(f"Order list does not match protective sell {sell_id}")
        legs = []
        for leg in protection["orders"]:
            order = sell if leg["orderId"] == sell_id else get("order", symbol=symbol, orderId=leg["orderId"])
            if (order["symbol"] != symbol or order["orderId"] != leg["orderId"]
                    or order["orderListId"] != list_id or order["side"] != "SELL"):
                raise ValueError(f"Order {leg['orderId']} does not match OCO list {list_id}")
            legs.append({key: order[key] for key in (
                "orderId", "type", "status", "stopPrice", "origQty", "executedQty", "cummulativeQuoteQty"
            )})
        print(json.dumps({"symbol": symbol, "sell_order_id": sell_id, "order_list_id": list_id,
                          "legs": legs}, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trade_id", type=int, nargs="?")
    parser.add_argument("--position", action="store_true", help="compare the current BTCUSDT position and open orders")
    parser.add_argument("--live-protection", type=int, nargs="+", metavar="SELL_ORDER_ID",
                        help="read Binance's saved OCO trigger prices for live bot sells")
    args = parser.parse_args()
    symbol = os.getenv("BOT_SYMBOL", "BTCUSDT").upper()
    if args.live_protection:
        if args.position or args.trade_id is not None:
            parser.error("--live-protection cannot be combined with Testnet checks")
        inspect_live_protection(symbol, args.live_protection, exchange_reader(os.environ, "live"))
        return
    if args.position and args.trade_id is not None:
        parser.error("--position and trade_id are mutually exclusive")
    url = os.getenv("TESTNET_DATABASE_URL", "sqlite://crypto_bot_testnet.db?mode=rwc")
    if not url.startswith("sqlite://"):
        raise ValueError("Expected a file-backed sqlite:// Testnet database URL")
    path = Path(unquote(url[len("sqlite://"):].partition("?")[0])).resolve()
    with sqlite3.connect(path.as_uri() + "?mode=ro", uri=True) as db:
        if args.position:
            compare_position(db, symbol, exchange_reader(os.environ))
            return
        if args.trade_id is None:
            row = db.execute("SELECT trade_id FROM exchange_fills WHERE environment='testnet' AND symbol=? ORDER BY timestamp DESC LIMIT 1",
                             (symbol,)).fetchone()
            if row is None:
                raise ValueError("No local Testnet fills found")
            args.trade_id = row[0]
        compare(db, symbol, args.trade_id, exchange_reader(os.environ))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, sqlite3.Error, KeyError, OSError, URLError) as error:
        # HTTP exceptions can contain signed URLs. Print only sanitized diagnostics.
        sys.exit(f"Diagnostic failed: {error}" if isinstance(error, (ValueError, sqlite3.Error, KeyError))
                 else f"Diagnostic connection failed ({type(error).__name__})")
