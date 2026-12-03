#!/usr/bin/env python3
"""Fit the house-import profile the planner prices sharing against.

The planner needs `home_kw` per 15-minute MTU: how much the flat behind its own
meter is expected to import in the same bucket. Sharing runs for a short window,
so the profile is the *current* shape and level, not a seasonal model: one 96-slot
row averaged over the trailing days, fitted once and shipped as data.

Source is the flat's main meter through Thanos:

    homeassistant_sensor_power_w{entity="sensor.main_power_total_active_power"}

15-minute means, averaged per local quarter hour over the window. The default
window is the trailing 14 days, the length of the sharing test; a year of history
would blur in last winter's boiler stage and a mild October, neither of which is
the load the plan is about to share against.

Output is `maps/house_profile.json`; the bridge embeds it with `include_str!`,
so a refit is a rebuild and a deploy.

    python3 model/house/fit.py --thanos http://nina:12902
"""

from __future__ import annotations

import argparse
import json
import sys
import urllib.parse
import urllib.request
from collections import defaultdict
from datetime import datetime, timedelta, timezone
from zoneinfo import ZoneInfo

TZ = ZoneInfo("Europe/Prague")
STEP = 900  # seconds; the day-ahead MTU
SLOTS = 96
HOUSE = "sensor.main_power_total_active_power"


def query_range(base: str, expr: str, start: int, end: int) -> list[tuple[int, float]]:
    """One series over [start, end] at the MTU step, as (unix seconds, value)."""
    params = urllib.parse.urlencode(
        {"query": expr, "start": start, "end": end, "step": STEP}
    )
    url = f"{base.rstrip('/')}/api/v1/query_range?{params}"
    try:
        with urllib.request.urlopen(url, timeout=120) as response:
            doc = json.load(response)
    except urllib.error.HTTPError as error:
        raise SystemExit(f"query failed {error.code}: {error.read()[:400]!r}")
    if doc.get("status") != "success":
        raise SystemExit(f"query failed: {doc}")
    result = doc["data"]["result"]
    if not result:
        return []
    return [(int(float(ts)), float(value)) for ts, value in result[0]["values"]]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--thanos", default="http://nina:12902")
    parser.add_argument(
        "--days", type=int, default=14, help="trailing days to average (default 14)"
    )
    parser.add_argument("--end", default=None, help="default: now, floored to 15 min")
    parser.add_argument("--out", default="maps/house_profile.json")
    args = parser.parse_args()

    if args.end:
        end = int(datetime.fromisoformat(args.end).timestamp())
    else:
        end = int(datetime.now(timezone.utc).timestamp())
    end -= end % STEP
    # Whole civil days: the last `--days` Prague dates, today as far as it has run.
    last_date = datetime.fromtimestamp(end, TZ).date()
    first = datetime.combine(
        last_date - timedelta(days=args.days - 1), datetime.min.time(), TZ
    )
    start = int(first.timestamp())
    if start >= end:
        raise SystemExit("empty window")

    expr = f"avg_over_time(homeassistant_sensor_power_w{{entity=\"{HOUSE}\"}}[15m])"
    points = query_range(args.thanos, expr, start, end)
    if not points:
        raise SystemExit("no house samples")

    # Per slot: the sum of kW and the number of distinct days, so a missing scrape
    # thins the sample instead of biasing it.
    sums: defaultdict[int, float] = defaultdict(float)
    days: defaultdict[int, set[str]] = defaultdict(set)
    day_kwh: defaultdict[str, float] = defaultdict(float)
    for ts, value in points:
        local = datetime.fromtimestamp(ts, TZ)
        day = local.date().isoformat()
        slot = local.hour * 4 + local.minute // 15
        sums[slot] += value / 1000.0
        days[slot].add(day)
        day_kwh[day] += value / 1000.0 * 0.25

    profile = [
        round(sums[slot] / len(days[slot]), 4) if days[slot] else 0.0
        for slot in range(SLOTS)
    ]
    daily_kwh = round(sum(profile) * 0.25, 2)
    observed_kwh = sum(day_kwh.values()) / len(day_kwh) if day_kwh else 0.0

    doc = {
        "version": 3,
        "fitted_at": datetime.now(TZ).isoformat(timespec="seconds"),
        "source": (
            f"homeassistant_sensor_power_w{{entity=\"{HOUSE}\"}} via Thanos, "
            f"{datetime.fromtimestamp(start, TZ).isoformat(timespec='minutes')} to "
            f"{datetime.fromtimestamp(end, TZ).isoformat(timespec='minutes')}"
        ),
        "window_days": args.days,
        "days": len(day_kwh),
        "daily_kwh": daily_kwh,
        "kw": profile,
    }

    with open(args.out, "w", encoding="utf-8") as out:
        json.dump(doc, out, indent=1)
        out.write("\n")

    print(
        f"{len(points)} samples over {len(day_kwh)} days "
        f"({datetime.fromtimestamp(start, TZ).date()} to "
        f"{datetime.fromtimestamp(end, TZ).date()})"
    )
    print(f"profile {daily_kwh:.1f} kWh/day, observed mean {observed_kwh:.1f} kWh/day")
    print(f"busiest slot {max(profile):.2f} kW at {profile.index(max(profile)) // 4:02d}:"
          f"{profile.index(max(profile)) % 4 * 15:02d}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
