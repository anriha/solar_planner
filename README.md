# solar_controller

RS485 bridge for a Deye SUN-12K-SG05LP3-EU-SM2 hybrid inverter: polls the register map, publishes
it to Home Assistant, plans the next ~35 hours against day-ahead spot prices and a PV forecast,
and drives the inverter through its own TOU registers.

The binary is the whole service. It renders nothing — history is in Grafana, the horizon is a
JSON document.

## Surfaces

| endpoint | who reads it |
|---|---|
| `ws://…/ws?token=…` | Home Assistant (`hello`, `state`, `plan`, `cmd`, `write`, `ping`) |
| `GET /metrics` | Prometheus text exposition — odometer counters, power/SOC gauges, the inverter's on/off switch, the prices the plan is priced with, the PV belief, the plan's command and costed AC, link quality |
| `GET /plan.json` | the horizon as flat JSON (Grafana's Infinity datasource); `from`/`to`/`history` params |
| `GET /state`, `/meta`, `/directives` | debugging |

`/metrics` and `/plan.json` are unauthenticated like `/state`; only `/ws` is token-guarded, because
it is the one interface that can move an actuator.

The periodic full-charge duty is off until `full_charge_interval_days` is set (0 = off; base
penalty in `full_charge_penalty_czk`, default 30 CZK at one interval, growing as
`B * (age / T)^2`). Its last confirmed 100 % observation and current state live beside the
directives file in `full_charge.json`; `/state` and `/metrics` carry the duty status.

## Layout

```
src/            the bridge (bus, decode, planner, state, server, metrics)
maps/           the register map
custom_components/solar_bridge/   the Home Assistant integration
systemd/        the user unit for the Pi
tests/          integration tests + the pinned /plan.json fixture
```

The design record — decisions, measurements, gotchas — lives in the wiki
(`solar-planner-design`, `solar-planner-runtime`, `deye-solar-system`,
`deye-inverter-energy-model`), not here. The repository carries only what
building, testing and operating the bridge needs.

## Build, test, deploy

```sh
just test        # cargo test + python unittest
just build-arm   # aarch64-musl static binary
just deploy      # scp to the Pi and restart the unit
```

Monitoring — the Prometheus scrape, recording rules and Grafana dashboards — lives with the rest
of the fleet's configuration in `~/.dotfiles/nina/solar.nix`, not here.
