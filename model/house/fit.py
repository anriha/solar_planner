#!/usr/bin/env python3
"""Fit the house-import table the planner prices sharing against.

The planner needs `home_kw` per 15-minute MTU: how much the flat behind its own
meter is expected to import in the same bucket. That is a known shape with a
known seasonal level, and sharing runs for a short window, so it is a static
table fitted once, not a live forecast.

Source is the flat's main meter through Thanos:

    homeassistant_sensor_power_w{entity="sensor.main_power_total_active_power"}

15-minute means, averaged per (month, local quarter hour) over the whole record.
One row per civil month: the expected day of that month, mixing heating and
non-heating days the way the month actually did. No heating flag, because the
flag would be a second thing to remember and the table is only consulted while
sharing is on.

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
    parser.add_argument("--start", default="2025-11-10T00:00:00+01:00")
    parser.add_argument("--end", default=None, help="default: now, floored to 15 min")
    parser.add_argument("--out", default="maps/house_profile.json")
    args = parser.parse_args()

    start = int(datetime.fromisoformat(args.start).timestamp())
    start -= start % STEP
    if args.end:
        end = int(datetime.fromisoformat(args.end).timestamp())
    else:
        end = int(datetime.now(timezone.utc).timestamp())
    end -= end % STEP
    if end <= start:
        raise SystemExit("empty window")

    # One request per calendar month keeps every query under Prometheus's 11k-point
    # answer limit; a year at 15 minutes is ~35k points.
    samples: dict[int, float] = {}
    cursor = datetime.fromtimestamp(start, TZ).replace(day=1, hour=0, minute=0, second=0)
    while int(cursor.timestamp()) <= end:
        chunk_start = max(start, int(cursor.timestamp()))
        nxt = (cursor.replace(day=28) + timedelta(days=4)).replace(day=1)
        chunk_end = min(end, int(nxt.timestamp()) - 1)
        if chunk_end >= chunk_start:
            expr = f"avg_over_time(homeassistant_sensor_power_w{{entity=\"{HOUSE}\"}}[15m])"
            samples.update(dict(query_range(args.thanos, expr, chunk_start, chunk_end)))
        cursor = nxt

    if not samples:
        raise SystemExit("no house samples")

    # Per (month, slot): the sum of kW and the number of distinct days, so a missing
    # scrape thins the sample instead of biasing it.
    sums: defaultdict[tuple[int, int], float] = defaultdict(float)
    days: defaultdict[tuple[int, int], set[str]] = defaultdict(set)
    day_kwh: defaultdict[str, float] = defaultdict(float)
    for ts, value in samples.items():
        local = datetime.fromtimestamp(ts, TZ)
        day = local.date().isoformat()
        slot = local.hour * 4 + local.minute // 15
        month = local.month
        sums[(month, slot)] += value / 1000.0
        days[(month, slot)].add(day)
        day_kwh[day] += value / 1000.0 * 0.25

    months: dict[str, dict[str, object]] = {}
    for month in range(1, 13):
        row: list[float] = []
        used = 0
        for slot in range(SLOTS):
            n = len(days[(month, slot)])
            used = max(used, n)
            row.append(round(sums[(month, slot)] / n, 4) if n else 0.0)
        months[f"{month:02d}"] = {"kw": row, "days": used}

    doc = {
        "version": 2,
        "fitted_at": datetime.now(TZ).isoformat(timespec="seconds"),
        "source": (
            f"homeassistant_sensor_power_w{{entity=\"{HOUSE}\"}} via Thanos, "
            f"{datetime.fromtimestamp(start, TZ).date()} to "
            f"{datetime.fromtimestamp(end, TZ).date()}"
        ),
        "months": months,
    }

    with open(args.out, "w", encoding="utf-8") as out:
        json.dump(doc, out, indent=1)
        out.write("\n")

    # The daily total each row implies, against the observed mean of its days.
    observed: defaultdict[int, list[float]] = defaultdict(list)
    for day, kwh in day_kwh.items():
        observed[int(day[5:7])].append(kwh)
    print(f"{len(samples)} samples, {len(day_kwh)} days")
    print(f"{'month':6s} {'days':>5s} {'profile kWh/d':>14s} {'observed kWh/d':>15s}")
    for month in range(1, 13):
        row = months[f"{month:02d}"]
        values = row["kw"]
        assert isinstance(values, list)
        seen = observed.get(month, [])
        seen_mean = sum(seen) / len(seen) if seen else 0.0
        print(
            f"{month:02d} {str(row['days']):>5s} {sum(values) * 0.25:14.1f} {seen_mean:15.1f}"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
