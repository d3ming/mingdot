"""Quote-only adapter run by the isolated markets worker in a trusted Alpha checkout."""
import contextlib
from datetime import UTC, datetime, timedelta
from decimal import Decimal, ROUND_HALF_UP
import json
from pathlib import Path
import sys


def snapshot(symbols):
    sys.path.insert(0, str(Path.cwd()))
    from src.alpha.services.analyst.research_report import quote
    from src.folib.calculations.market_calendar import is_session
    from src.alpha.runtime.credentials import env_key
    from src.folib.data.fmp_client import FMPClient

    now = datetime.now(UTC)
    eastern = now.astimezone(quote.NEW_YORK)
    phase = quote.session_at(now)
    if phase == quote.CLOSED:
        day = eastern.date() + timedelta(days=int(eastern.hour >= 4))
        for _ in range(14):
            if is_session(day):
                start = datetime.combine(day, quote.PRE_OPEN, quote.NEW_YORK)
                return {"session": "CLOSED", "next_open": int(start.timestamp())}
            day += timedelta(days=1)
        raise ValueError("calendar unavailable")
    key = env_key("FMP_API_KEY")
    if not key:
        raise ValueError("quote unavailable")
    rows = []
    session = {quote.PRE: "PRE", quote.REGULAR: "LIVE", quote.POST: "AH"}[phase]
    with FMPClient(api_key=key) as client:
        for symbol in symbols:
            q = quote.read(client, symbol, now)
            if q.ticker != symbol or q.price <= 0 or q.previous_close <= 0:
                raise ValueError("invalid quote")
            price, close = Decimal(str(q.price)), Decimal(str(q.previous_close))
            rows.append({
                "ticker": symbol,
                "cents": int((price * 100).to_integral_value(rounding=ROUND_HALF_UP)),
                "change_bp": int(((price / close - 1) * 10000).to_integral_value(rounding=ROUND_HALF_UP)),
                "at": int(q.at.timestamp()),
            })
            if q.close_print or q.session != phase:
                session = "STALE"
    return {"session": session, "rows": rows}


if __name__ == "__main__":
    try:
        with contextlib.redirect_stdout(sys.stderr):
            data = snapshot(sys.argv[1:])
        print(json.dumps(data, allow_nan=False))
    except Exception:
        sys.exit(1)
