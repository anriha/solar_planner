#!/usr/bin/env python3
"""Fit the house-import table the planner prices sharing against.

The planner needs `home_kw` per 15-minute MTU: how much the flat behind its own
meter is expected to import in the same bucket. That quantity is a known shape
with a known seasonal level, and the sharing window is short, so it is a static
table (month, heating regime, MTU) fitted once, not a live forecast.

Source is the flat's main meter through Thanos:

    homeassistant_sensor_power_w{entity="sensor.main_power_total_active_power"}

15-minute means, averaged per (month, regime, local quarter hour) over the whole
record. The regime is the measured one: a day is a heating day when the space
heating (boilers 01..03, not the DHW boiler) exceeds 3 kWh. Cells with fewer than
`--min-days` days fall back to the regime-wide profile, which is what happens to
the base regime in midwinter and to the heating regime in summer.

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
REGIMES = ("base", "heating")
HOUSE = 'sensor.main_power_total_active_power'
BOILERS = ('sensor.boiler_01_power_4', 'sensor.boiler_02_power_5', 'sensor.boiler_03_power_6')
HEATING_KWH_PER_DAY = 3.0
MIN_DAYS = 3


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


def power(selector: str) -> str:
    return f"avg_over_time({selector}[15m])"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--thanos", default="http://nina:12902")
    parser.add_argument("--start", default="2025-11-10T00:00:00+01:00")
    parser.add_argument("--end", default=None, help="default: now, floored to 15 min")
    parser.add_argument("--out", default="maps/house_profile.json")
    parser.add_argument("--min-days", type=int, default=MIN_DAYS)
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

    # One request per series per calendar month keeps every query under Prometheus's
    # 11k-point answer limit; a year at 15 minutes is ~35k points.
    series: dict[str, dict[int, float]] = {HOUSE: {}, **{b: {} for b in BOILERS}}
    cursor = datetime.fromtimestamp(start, TZ).replace(day=1, hour=0, minute=0, second=0)
    while int(cursor.timestamp()) <= end:
        chunk_start = max(start, int(cursor.timestamp()))
        nxt = (cursor.replace(day=28) + timedelta(days=4)).replace(day=1)
        chunk_end = min(end, int(nxt.timestamp()) - 1)
        if chunk_end >= chunk_start:
            for entity in series:
                points = query_range(
                    args.thanos, power(f'homeassistant_sensor_power_w{{entity="{entity}"}}'),
                    chunk_start, chunk_end,
                )
                series[entity].update(dict(points))
        cursor = nxt

    stamps = sorted(series[HOUSE])
    if not stamps:
        raise SystemExit("no house samples")

    # Daily space-heating energy, the regime test.
    heat_kwh: defaultdict[str, float] = defaultdict(float)
    for ts in stamps:
        boilers = sum(series[b].get(ts, 0.0) for b in BOILERS)
        heat_kwh[datetime.fromtimestamp(ts, TZ).date().isoformat()] += boilers / 1000.0 * 0.25
    regime_of_day = {
        day: ("heating" if kwh > HEATING_KWH_PER_DAY else "base")
        for day, kwh in heat_kwh.items()
    }

    # Per (month, regime, slot): the sum of kW and the number of distinct days, so
    # missing scrapes thin the sample instead of biasing it.
    sums: defaultdict[tuple[int, str, int], float] = defaultdict(float)
    days: defaultdict[tuple[int, str, int], set[str]] = defaultdict(set)
    for ts in stamps:
        local = datetime.fromtimestamp(ts, TZ)
        day = local.date().isoformat()
        regime = regime_of_day.get(day, "base")
        slot = local.hour * 4 + local.minute // 15
        key = (local.month, regime, slot)
        sums[key] += series[HOUSE][ts] / 1000.0
        days[key].add(day)

    # The regime-wide profile is the fallback for cells with too few days.
    regime_sum: defaultdict[tuple[str, int], float] = defaultdict(float)
    regime_days: defaultdict[tuple[str, int], set[str]] = defaultdict(set)
    for (month, regime, slot), total in sums.items():
        regime_sum[(regime, slot)] += total
        regime_days[(regime, slot)] |= days[(month, regime, slot)]
    regime_mean = {
        key: regime_sum[key] / len(regime_days[key])
        for key in regime_sum
        if regime_days[key]
    }

    months: dict[str, dict[str, object]] = {}
    fallbacks: list[str] = []
    for month in range(1, 13):
        row: dict[str, object] = {}
        for regime in REGIMES:
            values: list[float] = []
            used = 0
            for slot in range(SLOTS):
                key = (month, regime, slot)
                n = len(days[key])
                used = max(used, n)
                if n >= args.min_days:
                    values.append(sums[key] / n)
                else:
                    values.append(regime_mean.get((regime, slot), 0.0))
            if used < args.min_days:
                fallbacks.append(f"{month:02d}/{regime}")
            row[regime] = [round(v, 4) for v in values]
            row[f"{regime}_days"] = used
        months[f"{month:02d}"] = row

    doc = {
        "version": 1,
        "fitted_at": datetime.now(TZ).isoformat(timespec="seconds"),
        "source": (
            "homeassistant_sensor_power_w{entity=\"sensor.main_power_total_active_power\"} "
            f"via Thanos, {datetime.fromtimestamp(start, TZ).date()} to "
            f"{datetime.fromtimestamp(end, TZ).date()}"
        ),
        "heating_rule": f"space-heating energy > {HEATING_KWH_PER_DAY} kWh/day",
        "min_days": args.min_days,
        "fallbacks": fallbacks,
        "months": months,
    }

    with open(args.out, "w", encoding="utf-8") as out:
        json.dump(doc, out, indent=1)
        out.write("\n")

    # A short report: the daily total each row implies, against the observed mean.
    house_kwh: defaultdict[str, float] = defaultdict(float)
    for ts in stamps:
        house_kwh[datetime.fromtimestamp(ts, TZ).date().isoformat()] += (
            series[HOUSE][ts] / 1000.0 * 0.25
        )
    observed: defaultdict[tuple[int, str], list[float]] = defaultdict(list)
    for day, kwh in house_kwh.items():
        month = int(day[5:7])
        observed[(month, regime_of_day.get(day, "base"))].append(kwh)
    print(f"{len(stamps)} samples, {len(regime_of_day)} days, {len(fallbacks)} fallback cells")
    print(f"{'month/regime':16s} {'days':>5s} {'profile kWh/d':>14s} {'house kWh/d':>12s}")
    for month in range(1, 13):
        for regime in REGIMES:
            row = months[f"{month:02d}"]
            values = row[regime]
            assert isinstance(values, list)
            profile = sum(values) * 0.25
            days_n = row[f"{regime}_days"]
            seen = observed.get((month, regime), [])
            seen_mean = sum(seen) / len(seen) if seen else 0.0
            print(
                f"{month:02d}/{regime:8s} {str(days_n):>5s} {profile:14.1f} {seen_mean:12.1f}"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main())
