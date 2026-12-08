# Deye SUN-12K-SG05LP3-EU-SM2 — Solar Comms & HA Integration Plan

> **For Hermes:** Use subagent-driven-development skill to implement this plan task-by-task.

**Goal:** Get reliable Modbus RTU telemetry from the Deye inverter to the Raspberry Pi, expose it to Home Assistant bidirectionally (Pi owns control logic, HA provides overrides/UI), and leave a clean path to price-driven control.

**Architecture:** One Rust service on the Pi (`solar-bridge`) is the *sole* Modbus master on the RS485 bus, built as a **kameo actor system**. `BusActor` owns the serial port — single-master discipline is structural (all bus access serializes through one mailbox; no other task can even hold the client). It polls, decodes, and pushes snapshots to `StateActor`, which fans out to per-connection actors serving **one bidirectional WebSocket**. HA runs a small Python custom integration consuming that socket. No polling from HA, no MQTT, no cloud dependency for local data.

**Current scope decision (2026-09-27):** implement Phase 1 + Phase 2 *completely* — including Task 2.4 directives, so the write-path contract exists before the planner does. Phase 3 (price-driven control) stays future; no code writes registers until it lands.

**Tech Stack:** Bridge in Rust (tokio + tokio-modbus RTU master + tokio-serial + kameo actors + serde). Register map is a **TOML file** (`maps/sun_3ph_hybrid.toml`), compiled in via `include_str!` with an optional runtime path override. The HA-facing contract is the **JSON `meta` payload** serialized from the Rust types — no YAML anywhere. Deploy: **cross-compile on anriha-pc** (static aarch64 musl), scp, run under a plain systemd user service via a `justfile`. **No nix on the Pi.**

---

## Decisions log (2026-09-27 session)
1. **YAML is out.** Map lives in TOML; HA gets JSON meta over the WS. The original "shared YAML artifact" idea is dead — the only shared thing is the JSON schema of `meta`.
2. **kameo 0.22.2** for the actor system (verified healthy: updated 2026-07-18, ~887k downloads; core API read from vendored source in `~/.cargo/registry`). `kameo_actors` 0.8.1 available (pubsub/broker/message_bus modules exist; **their APIs have not been read yet — do so before using**).
3. **Deploy = cross-compile + justfile.** No nix on the Pi. Static musl binary (`aarch64-unknown-linux-musl`) via cargo-zigbuild or nix `pkgsCross` — decide at first build. Plain systemd user service on the Pi.
4. **HA is already on the tailnet** — former risk item closed.
5. **Directives (2.4) are in scope now** to freeze the write-path contract early.
6. **Planning values get a typed boundary:** `PlanningSignals` (newtypes) extracted from the snapshot; the planner never sees the 84-sensor diagnostic surface.
7. **base_word = LOW**, verified twice on hardware (see Verified section — and note the *original* capture in this plan was transposed; corrected below).

## Decisions log (2026-09-28 session)

1. **Partial poll failure = whole-cycle failure ("decision A").** Any span-read or sensor-decode error fails the poll; StateActor keeps the last good snapshot and flips `link_ok` only. Errors carry sensor name + address (coverage gap vs decode failure are distinct messages). Pinned by `tests/decode_all.rs::fails_loudly_when_a_span_is_missing`.
2. **`decode_all` reassembles via a flat address→word `BTreeMap`**, not per-span slicing — immune to a sensor ever straddling the 64-reg chunk boundary (586–679 splits at 650). `words_at` deleted (tests/spans now 8/8).
3. **Snapshot keyed by sensor name** — it's the meta↔state join key; `validate()` uniqueness makes it sound; HA entity `unique_id` = name. Address-keying saves zero bytes (JSON keys are strings anyway).
4. **systemd unit split out of Task 2.1 → Task 0.4** — no WS dependency, and the 24 h soak should run under `Restart=always`, not tmux.
5. **Backoff**: consecutive-failure exponent, cap 60 s; first retry paced by the regular ticker (no added delay) — avoids off-by-one tick-skips.
6. **`top` dropped** (2026-09-28): `dump` + journald cover debugging; a live table was speculative debug surface.
7. **axum 0.8.9** for the WS surface (2026-09-28, Phase 2): one router serves `/ws` upgrade + `GET /state /meta /directives`; tokio-tungstenite-direct rejected (hand-rolled upgrade + second listener for debug HTTP).
8. **Fan-out = plain mpsc subscribers** in StateActor (NOT per-connection kameo actors, NOT kameo_actors pubsub — risk #8 closed as unused). Each connection: reader loop in the handler + one writer task owning the socket sink; all frames serialize through the writer via an mpsc channel. Dead/lagging subscriber = pruned on `try_send` failure.
9. **Hello before Subscribe**, sent on the un-split socket: a push missed in the gap self-heals at the next tick — every state push carries full values + directives.
10. **DirectivesActor commit order:** validate → persist → notify StateActor → commit memory. Persist failure rejects the cmd; corrupt `directives.json` refuses startup (loud). `version` is a change counter — no-op cmds ack ok with no bump/persist/push.
11. **Protocol addition:** `{"type":"error","message":…}` server→client for malformed input (silent ignore would kill bring-up debugging).
12. **`run` requires `-c` and a non-empty token** — refusing to bind 0.0.0.0 unauthenticated is a startup error.

## Decisions log (2026-10-11 session)

1. **HACS custom-repository installability done** (not the default store): `hacs.json` added, manifest `documentation`/`issue_tracker` → anriha/solar_planner, manifest `version` 0.0.1, config_flow placeholder crash fixed (logger). Tagged `v0.0.1`, installed from HACS on home.anriha.space — working.
2. **Task 2.2 scope extended (decision 1b):** directive entities (switch/select/number) AND control readbacks as read-only sensors. Register writes stay Phase 3-only — unchanged (superseded by #8 below, same session).
3. **Directive entity schema ships in meta (decision 2b):** Rust emits a top-level `meta.directives` array; HA generates all directive entities from it, zero hardcoded names. Types are data-typed (`bool`/`enum`/`number`), not HA widgets. Exact JSON contract frozen in the `src/directives.rs` contract comment. Ranges mirror the Percent/Price newtypes but are UX clamps only — `apply()` stays the validation authority.
4. **No clear-from-HA for nullable directives in v1 (decision 3c):** null renders as unknown; clearing stays a websocat cmd; button entities later if actually needed.
5. **All entities on the existing Deye device** (same `{serial}` identifier) (superseded by #18 below, same session).
6. **HA write path:** `hub.async_cmd` — uuid id, pending-future map resolved by `cmd_ack` (ok=false → error surfaced in UI), pending failed on connection drop, 10 s ack timeout. Entity display always from server pushes — never optimistic. Directive entity availability gates on WS connectivity only (directives stay valid when link_ok=false); sensors still gate on link_ok.
7. **Division of work:** HA/Python side fully delegated to the agent (complete, in working copy); Rust changes scaffolded with DECIDE holes for the human: (a) DirectiveSpec representation + placement, (b) meta composition (typed envelope vs json merge), (c) controls decode (generalize decoder input vs second loop) + cross-kind name uniqueness in `validate()` (values is name-keyed; sensors∪controls dupes would silently overwrite) + `tests/decode_all.rs` coupling coverage for controls.
8. **Plan amended (D1): register writes pulled forward to now, HA as writer.** Was: "planner is provably the first writer" (2026-09-27 #5/Phase 3). Now: HA-writable control registers as a *debug tool* (rare manual writes, testing aid); planner directives stay but are secondary until Phase 3. Consequence: the future planner must treat registers as source of truth (read-before-write, no shadow state).
9. **Write protocol (D2): dedicated `write`/`write_ack` frames** — `{"type":"write","id","name","value"}` / `{"type":"write_ack","id","ok","error"?}`. Directives keep `cmd` untouched; DirectivesActor never sees register writes. BusActor's mailbox serializes writes with polls (single-master discipline preserved).
10. **Writable surface (D3): `writable = true` on ALL 64 active controls for now** — schema field is deny-by-default (`#[serde(default)]`), but the map sets true everywhere; 172–177/186 semantics still unresolved, so writes there are at the user's own risk until LCD-verified. Tightening later = flipping map entries.
11. **Validation (D4): out-of-range writes REJECTED, never clamped** — bridge is the authority; HA UI clamps are cosmetic.
12. **Readback (D5): FC06 → FC03 → raw equality before ok=true**; mismatch = error ack.
13. Open holes for the Rust fill: select-write value semantics (label vs u16 value), validation placement (server task vs BusActor), write-encoder placement + number representability policy — plus round-1 holes (directive_schema body, meta composition, controls decode, validate() cross-kind uniqueness, decode_all coverage).
14. **Write-path decisions (second batch):** select writes carry the option **u16 value** (1b — labels stay display-only, no new label-uniqueness invariant); **BusActor owns validation/encoding** (2b — ws reader stays thin, encoder lives bus-side as pure `encode_write`); **non-representable numbers rejected** (3a — 1e-6 float-artifact tolerance on `(value)/scale + offset`, genuine non-integers reject); **shared `Field` decode input** (4a — one decoder for SensorDef/ControlDef, controls' Select constraints feed the options path so enum readbacks decode to labels).
15. **Write path implemented:** `encode_write` (reject-never-clamp, s16 two's-complement wrap, writable gate, u16/s16-only) + `WriteRegister` message (FC06 with 2 s timeout → FC03 readback → raw equality; IO failure = record_failure + error ack; readback mismatch = loud error, link NOT flipped) + server routing via `AppState.bus` + `validate()` folds sensors∪controls into one name set. Tests: tests/write.rs (9: switch/select semantics, range reject, representability, offset roundtrip anchor, s16 wrap, gates, full real-map roundtrip), decode_all coupling covers controls, map_parse cross-kind duplicate.
16. Remaining: hardware bring-up verification of the write path (controlled window, LCD cross-check per plan gate), then `just deploy`, HA reload, tag `v0.0.2`.
17. **Independent review of the write path (pre-deploy):** fixed — controls `scale == 0` now rejected in `validate()` (NaN would silently write raw 0); protocol.rs contract comment updated to the settled select-u16 semantics; successful write+readback resets `fails`/`next_attempt` (polls no longer skip up to 60 s after a write proves the link); hub send-race OSError → BridgeCmdError; ControlEntity availability gates on `link_ok` too (reads AND writes are bus-dependent — unlike directives); ControlSwitch renders non-{on,off} raws as unknown; `_state_from` directives param required (dead default branch). **Open for the hardware window:** FC03 readback fires immediately after FC06 — Deye may serve a stale register on an eager readback; if spurious Readback errors show up, add a 50–200 ms settle delay (measure first, don't guess). Full suite 68/68 green.
18. **HA devices: planner separated** (supersedes #5): everything stays on the Deye inverter device exactly as before — readback sensors AND control write widgets (HA shows them as the Sensors/Controls sections of the one device page, which is the desired picture). Only the four directive entities move to a new "Solar Bridge planner" device (`{serial}-planner`, `via_device` the inverter) — planner override state is conceptually not inverter telemetry. A three-way split (writes on their own device) was briefly applied and reverted same session: write widgets belong next to their readbacks. `unique_id`s unchanged — entities regroup on integration reload, nothing orphans.

## Decisions log (2026-11-04 session)

1. **A lagging subscriber is never dropped — supersedes 2026-09-28 #8 ("lagging = pruned on `try_send` failure").** `StateActor::broadcast` now skips a frame for a connection whose queue is full and keeps the connection; only a *closed* queue is reaped. Every push is a complete snapshot, so a skipped frame self-heals on the next tick. Reaping on `Full` cost HA 19 h 30 m on 2026-11-03: the writer task ended, the WS socket stayed ESTABLISHED, axum kept answering protocol pings, and the client's read loop never received another frame — no exception, no `unavailable`, no reconnect. Pinned by `tests/subscribers.rs::full_channel_does_not_unsubscribe`, which was verified red against the pre-fix broadcast.
2. **Liveness is proven on the message channel, not by TCP.** `hub.py` pings `{"type":"ping"}` every 30 s over the WS — answered by the bridge's own connection task, the same one that pushes — and reconnects when no frame of any kind arrives for 90 s (`APP_PING_INTERVAL` / `SILENCE_TIMEOUT`). Protocol-level pings cannot see this failure: axum answers them below the feed.
3. **A peer that blocks a write for > 180 s is dropped** (`SEND_TIMEOUT`, `server.rs`). The writer ending now closes the socket (the reader `select!`s on the writer handle) instead of leaving a peer that looks connected and is deaf.
4. **The client closes the old socket before reconnecting.** Abandoned connections are what left two dead half-sockets on the bridge (one since 2026-10-29, one since 2026-10-31; the older had absorbed 262 MB of pushes against 307 bytes of client traffic).
5. **Logging stays `eprintln!` with `[tag]` prefixes** (`[state]`, `[server]`, `[bus]`, `[main]`) — no `tracing` dependency: journald already timestamps, the crate stays light for the static musl build, and the existing `[bus]` lines set the convention. Transition lines only (behind / caught up / reaped / link up), never one per frame.
6. **Enum readback sensors carry `device_class: enum`.** `sensor.py` set `_attr_options` without it, so `run_state`, `work_mode`, `gen_port_usage` and `tou_charge_source_1..6` failed to add on every setup ("providing enum options, but is missing the enum device class") and sat `unavailable` since 2026-10-29.
7. **The Pi's journal is made persistent.** `Storage=auto` is already set, but `/var/log/journal/<machine-id>` never existed and `konazumi` is not in `systemd-journal`, so the incident left no Pi-side trace at all. Recipe in `systemd/README.md`.
8. **Map counts corrected in the plan.** Was: 84 sensors / 46 controls in the Files block and
   90/64 in Task 1.3; now **90 sensors / 65 controls**, measured from the parsed TOML (all 90
   sensors enabled, all controls `writable = true`, none disabled). The control count grew with
   `tou_enabled` (2026-11-04) and `beep` @228 (2026-11-26; now 66).
9. **Efficiency model = the four measured paths, PV on the DC side** (supersedes "three
   directional curves" in Phase 3a item 7). `pv_to_battery` 94.7 / 94.3 / 92.8 / **87.0** % across
   5–9 / 3–5 / 1.5–3 / <1.5 kW, `pv_to_grid` 96–98 %, `battery_to_grid` 96.9 / 96.0 / 93.9 %
   across 6–11 / 3–6 / <3 kW, `grid_to_battery` ~95 % (**unmeasured** — the AC charger leg), plus
   `idle_kw` ≈ 0.09 kW charged to whichever source is active in the MTU. `Slot::pv_kw` is **DC**;
   every AC-side quantity is produced by one of the curves. There is no fifth round-trip stage:
   `0.947 × 0.969 = 0.918` sits inside the measured daily terminal ratio 0.918–0.932, so that ratio
   is a consistency check on the curve values, not a number in the model. **PV-first is a
   dominance rule, not a tuning preference:** the direct route crosses one curve, the same kWh
   cycled crosses two, and no state makes the detour cheaper.

## Decisions log (2026-11-06 session)

1. **The plan is its own frame — one per change, not one per poll.** It rode every 5 s
   telemetry frame: a full horizon is 240 MTUs ≈ **78 KB**, i.e. **1.2 GB/day per subscriber**,
   for a value republished once a minute. `ServerMsg::State` now carries telemetry only,
   `ServerMsg::Plan { plan: Option<Plan> }` goes out when the planner publishes (and with an
   explicit `null` on withdrawal), and `Hello` / `/state` still carry the complete snapshot.
   Because the plan is then the one message a skipped frame could lose, a connection that
   catches up is handed the current plan again — once, at the `lagging` → `live` transition
   (`StateActor::push`). Pinned by `tests/subscribers.rs` (separate frame, explicit null,
   replay on catch-up).
2. **The plan reports metered AC, not the commanded power.** `PlanStep::ac_kwh` is signed
   `ac_out − ac_in`. `action.kw` is a target the plant may not reach (12 kW import against a
   10.24 kW DC pack limit bills ≈2.72 kWh; a PV-less export tops out at ≈9.9 kW AC), so the
   calendar's event summary keeps the command while its description shows the meter.
   `net / |ac_kwh|` is then the price actually achieved in both directions.

## Decisions log (2026-11-28 session)

1. **The headroom reserve is a boundary in the DP, not a governor arm.** The governor's
   `ReserveSell` sold at the pack's rated power the moment the measured SOC sat above
   `ceiling − reserve` inside the forecast's solar window — a stateless rule for what is a
   stock with a deadline. It limit-cycled: measured 2026-11-28, 31 one-minute `selling_first`
   bursts (8.25 kW, `max_sell_power` 8250) between 13:30 and 15:31, 4.27 kWh sold at
   4.4 CZK/kWh, to reopen 0.2 kWh of headroom that the plan's own hold refilled between
   bursts. The DP's terminal value was ~8 CZK/kWh and the best price anywhere in the next
   30 h was 5.74, so no hour of the horizon justified the sale.
2. **The invariant is one instant: at the start of the next PV window the pack is at or
   below `capacity · soc_ceiling − reserve_headroom_kwh`.** `planner::reserve` derives the
   deadline from the forecast's own timing (the first MTU of the next window, ≥5 % of that
   day's peak, that has not already opened) and `build_value_table` clamps that one row: every
   level above the target is infeasible there, and because the rows are built backward the
   clamp reaches every earlier MTU. The DP then satisfies it however it likes in
   `[now, deadline)`, which is what puts the sale in the best-priced MTU instead of in the
   tick that noticed the excess.
3. **Cap, not equality, and no purchase.** A pack below the target at the deadline is a
   satisfied boundary; buying to reach it would pay for headroom nothing needs. The target is
   raised when the horizon cannot shed the configured amount in time, and snapped **down** onto
   the energy grid so the headroom is never smaller than the directive asks for.
4. **The boundary sale explains itself.** `Reason::ReserveHeadroom` is reported while the plan
   drains the buffer, so the calendar says "reserve: 3.4 kWh of headroom before the next PV
   window" instead of "sell 6.00 > stored 1.10", which would explain the arithmetic of a
   clamped row and not the decision. `ValueTable::marginal` reads its forward difference up to
   the target for the same reason: at the boundary the marginal is a real price, never the
   −10¹² infeasibility penalty.
5. **`governor` keeps only the measured ceiling spill.** Half a percent below the ceiling it
   holds the pack and lets PV surplus leave; that decision is genuinely instantaneous, needs
   no price, and has real hysteresis. Its reserve arm, window and three `GovernorParams`
   fields are gone.

## Engineering gotchas discovered (do not re-learn these)

- **TOML integer keys don't deserialize into `BTreeMap<u16, _>`** ("invalid type: string, expected u16" — TOML keys are strings by spec). Options are therefore **arrays of `{ value, label }`** (`EnumOptions`). Same shape on the JSON meta.
- **serde `deny_unknown_fields` does NOT fire inside internally-tagged enum variants** (verified live: `base_word` on a u16 entry was silently dropped). Fixed via deny-strict raw mirrors (`RawEncoding`, `RawConstraint`) + `deserialize_with` conversions that enforce field combinations and reject cross-kind fields. Bonus: errors carry TOML span positions. If a new tagged enum is ever added to the schema, it needs the same treatment.
- **`#[serde(default)]` on `f64` yields 0.0, not 1.0** — scale uses `default = "unit"`.
- **crane's `cleanCargoSource` drops `maps/`** — `include_str!("../maps/...")` breaks under `nix build`. The flake `src` filter must be widened when the cross-build is wired up. (Local `cargo` builds are unaffected.)
- **Block reads:** measured span layout from `plan_spans` @ MERGE_GAP=8: **12 FC03 spans** — (3–7) (20–21) (80) (99–162) (163–191) (209–228) (340) (500) (514–541) (555–558) (586–649) (650–679) — sensors ∪ control read-backs, gaps ≤8 dead regs bridged (99–162 and 163–191 are one 93-reg run chunked 64+29; without bridging it's 37 requests). 586–679 is 94 regs → chunked **≤64 regs per request**. Timing at 9600 8N1: ~1.15 ms/char, a 64-reg round-trip ≈ 200 ms incl. turnaround → 12 blocks ≈ 2–3 s per cycle. Fits the 5 s interval; don't go below 5 s without re-measuring.
- **kameo `ask` flattens `Result` replies:** with `type Reply = Result<T, E>` you get `Result<T, SendError<M, E>>` — the handler's error arrives as `SendError::HandlerError(e)`, no nested match.
- **axum `WebSocket::recv` exists only pre-split**; after `split()` use `StreamExt::next` / `SinkExt::send`.
- **`std::time::Instant`/`SystemTime` panic on `wasm32-unknown-unknown`** (`library/std/src/sys/time/unsupported.rs`). The browser page comes up **completely blank** — no error on the page, only a console panic — because the viewer panics before its first frame. Use the `web-time` crate (same API over `performance.now()`) behind a target cfg; this cost a deploy to find.
- **trunk writes absolute URLs by default** (`/viewer-….js`), which 404 when the bundle is served under `/app/` — again a blank page. `trunk build --public-url ./` (the `just web` recipe does this) keeps them relative.
- **A headless Chromium screenshot is the fastest way to debug the wasm** — no browser on the host needed: `chromium --headless=new --no-sandbox --use-angle=swiftshader --enable-unsafe-swiftshader --enable-logging=stderr --virtual-time-budget=15000 --screenshot=shot.png 'http://…/app/?token=…'` prints the page's `console` (including Rust panics through `console_error_panic_hook`) and writes the frame.
- **Internally-tagged wire enums need `rename_all = "snake_case"`** or tags serialize as variant names (`"Hello"`, not `"hello"`) — and deserialization of `"cmd"` silently falls into the error arm. Caught by the e2e test, not by the compiler.

## Crate pins (checked 2026-09-27, all alive)

`toml` 1.1.6 · `kameo` 0.22.2 · `kameo_actors` 0.8.1 · `tokio-modbus` 0.17.0 · `tokio-serial` 5.5.0 · `thiserror` 2 · `anyhow` · `clap` 4 (derive). `serde_norway` was considered and dropped (no YAML anymore). Prefer rustls over openssl if TLS ever appears (it shouldn't — plain `ws://` inside the tailnet), keeps the static binary clean.

---

## Context / verified facts

- Pi: hostname `solar`, `konazumi@100.64.0.3` (tailnet), Raspberry Pi OS trixie, Python 3.13.5, **no nix (by decision)**. `/dev/ttyUSB0` present, `konazumi` in `dialout`, `mbpoll` installed.
- HA: 192.168.1.187:8123 (home.anriha.space), **on the tailnet**. MQTT/Node-RED exist but rejected (see Phase 2 rationale).
- Inverter: SUN-12K-SG05LP3-EU-SM2 = three-phase low-voltage hybrid (SG05LP3 family).
- **Critical gotchas from field reports (still valid):**
  1. Three-phase SG05LP3 uses a **different register map** than the 1-phase SG03/SG04 docs. Use this repo's `maps/sun_3ph_hybrid.toml`.
  2. **Do NOT poll the BMS 485/CAN port** — it collides with battery comms. Use the dedicated Modbus port. (Reading the *BMS mirror* registers 210–220 is safe — that's the inverter's own cached copy.)
  3. COM port may default to master mode (meter driving). Ours is confirmed in slave mode.
  4. Serial: **9600 8N1, slave ID 1**, live values and settings both in holding registers, FC03 read / FC06-FC16 write.
  5. Many registers signed + scaled; wrong parsing = garbage. Sign conventions still open (see Risks).
  6. SolarMAN WiFi stick uses its own logger port; coexists. Only one Modbus master on the RS485 bus (enforced structurally by BusActor).
- Matter: rejected (see original assessment — HA support immature, full bridge stack needed, can't express TOU/grid-charge semantics).

**Register-map references:** `github.com/kellerza/sunsynk` (three_phase_common.py, three_phase_lv.py), `github.com/Developer089/deye-modbus-ha` (sun_3ph_hybrid.yaml), official Deye PDF. Our TOML was seeded from these and then **corrected against live hardware** — where sources conflict with our captures, the captures win.

---

## Phase 0 — Build & deploy environment (anriha-pc + Pi)

### Task 0.1: User in dialout group — DONE 2026-09-27
### Task 0.2: ~~Rust toolchain via nix on the Pi~~ → REPLACED: cross-compile on anriha-pc — **DONE 2026-09-27 (pkgsCross route)**
- Decision: **pkgsCross + `aarch64-unknown-linux-musl`** (cargo-zigbuild rejected — keeps the build inside the existing nix/crane graph). Verified: `nix build .#solar-bridge-arm` → `file` reports static aarch64 ELF.
- **Gotcha (rust-overlay × crossSystem):** applying rust-overlay inside the cross pkgs dispatches on hostPlatform → aarch64 toolchain *binaries* → `exec format error`. Toolchain must come from **nativePkgs** with `targets = [ "aarch64-unknown-linux-musl" ]`; the cross pkgs (no overlay) only feed `crane.mkLib` for the musl linker wrapper. (Same trap presumably applies to the qbittorrent_exporter pattern if its aarch64 image is ever built on x86_64.)
- crane `src` filter widened (`filterCargoSources || maps/*.toml`) — `include_str!` survives `nix build`; both native and cross builds green.
- `justfile`: `test` / `build` / `build-arm` / `deploy` (scp + atomic mv; systemd restart lands with Task 2.1) / `probe` (ssh passthrough). Pi coordinates centralized in the justfile header.

### Task 0.3: Stable serial device name on the Pi — SUPERSEDED 2026-10-04 (hardware change, rule retired)
Was: udev symlink `/dev/ttyRS485` for the CH340 USB dongle. Now: inverter connected via an SC16IS752 SPI-to-UART bridge (dmesg: `spi1.0 ... is a SC16IS752`) → `/dev/ttySC0` (channel 0; `ttySC1` = channel 1, unused). Numbering is fixed by the dtoverlay — deterministic across boots, no udev rule needed; there is no idVendor/idProduct on SPI. Rule file and `just install-udev` deleted from the repo. Pi was reinstalled 2026-10-04; the new install never had the rule.

### Task 0.4: systemd user unit — READY (handed over 2026-09-28, split from Task 2.1)
`systemd/solar-bridge.service` (user service, `Restart=always`); `just install-unit` ships + enables. Needs `loginctl enable-linger konazumi` once (user service without a session). journald timestamps stderr — no in-code log timestamps needed.

---

## Phase 1 — Modbus communication working (Goal 1)

### Task 1.1: Wiring + link check — DONE 2026-09-27 (mbpoll reads OK, slave mode confirmed)
### Task 1.2: Smoke test identity — **DONE 2026-09-27** (mbpoll first, then Rust `probe` reproduced SN 2605096069 on the Pi — first Rust↔hardware contact; tokio-modbus risk #6 retired for reads)
### Task 1.3: Register map file — **DONE**
`maps/sun_3ph_hybrid.toml`: 90 sensors, 66 controls (66th: `beep` @228, 2026-11-26). Every entry cross-checked against Developer089 + sunsynk and anchored to hardware captures (see comments inline). Notables:
- `base_word = "low"` on all 32-bit entries (hardware-verified twice).
- `serial_number` str/5 words @3; `rated_power` u32 @20; faults 555–558 raw; BMS mirror 210–220; battery-2 block included.
- Controls incl. TOU 148–177, SOC thresholds 115–117, current limits 108/109 (max 240 per live readback), grid protection 185/186 (widened, semantics unverified).
- Disabled: `active_power_regulation` @77 — reads 0xFFFF (unset sentinel; needs a `sentinel` schema concept before exposure).
- PV3/PV4 skipped (12K has 2 MPPTs).
- 2026-09-28 additions (readback-verified): UPS phases 640–642, inverter phases 633–635, battery V thresholds 99–101/118–120, charge starts 123–127, plus 133/135/137, 141, 191, 209, 104.
### Task 1.3b: Typed loader + strict validation — **DONE**
`src/map.rs`: `RegisterMap`/`SensorDef`/`ControlDef`/`Encoding`/`Constraint`/`EnumOptions`, raw-mirror strict deserialization (see gotchas), `validate()` (unique names, options⇒u16, scale≠0, min<max, on≠off). `load_from_str` + `load(path)` + `EMBEDDED_MAP`. Tests: `tests/map_parse.rs` — **13/13 green**, incl. real reject-fixtures (TOML, not the old vacuous YAML ones) and corrected anchors.
### Task 1.4: Span planner + decoding — **DONE**
- `src/decode.rs`: DONE (tests/decode.rs 11/11).
- `tests/decode.rs`: 11 vectors = the contract. Anchors: 0x1545→54.45 V; 0xFFF6→−10 (s16); u16 never sign-extended (0xFFFF→65535); temp (1165−1000)×0.1→16.5; **u32 base-low**: (534,535)=(0x022E,0x0000)→55.8 kWh and (20,21)=(0xD4C0,0x0001)→12 000 W; base-high mirror assembly-only; s32 sign across words; options 2→"normal", 7→UnknownOption(7); SN words→"2605096069"; word-count error.
- `src/spans.rs`: DONE — `plan_spans(map, merge_gap)` + `MERGE_GAP = 8`. Single `chunk_by` pass over the deduped sorted address set, predicate `b − a ≤ merge_gap + 1` (adjacent diff = dead regs + 1, so G=0 = pure contiguity), runs chunked ≤64 regs via `step_by`. Real map @ G=8 → **12 spans** (largest: 586–679, 94 regs → 64+30; settings run 99–191, 93 regs → 64+29); without bridging it would be 37 requests/cycle. `tests/spans.rs` 8/8: exactly-once coverage, G=0 exact-coverage property, sorted/disjoint/fully-bridged, chunk limit, hard 12-span layout anchor.
- `words_at` — REMOVED 2026-09-28: `decode_all` builds a flat address→word map instead (see decisions 2026-09-28 #2).
### Task 1.5: Robustness — **DONE (code)** 2026-09-28; Pi-side setup + soak pending
Backoff: consecutive-failure exponent in BusActor (skip ticks until `next_attempt`; cap 60 s; first retry paced by the ticker — `backoff_delay` pure fn). `src/config.rs` (port, baud, slave, interval_secs, bind, token — strict TOML, `deny_unknown_fields`). CLI: `-c/-p/-s/-b` are **global** flags, computed once before dispatch; `-c` wins wholesale over flags. `link_ok` in every snapshot; last-success timestamp = `latest.ts` (derived). Example: `config.example.toml` — real config only on the Pi, never committed (token).
### Task 1.6: CLI — **DONE** (probe + dump on hardware). `top` **DROPPED** 2026-09-28: `dump` + `just logs` (journald) cover debugging; a live table was speculative surface.
### Task 1.7: Actor skeleton — **DONE 2026-09-28** (first hardware run via `dump`; kameo 0.22.2 core API verified from vendored source — risk #8 retired for core kameo)
`src/bus.rs`: kameo `BusActor` — owns tokio-serial + tokio-modbus RTU client; interval poll; decode; `tell`s snapshot to StateActor. **No write handler in this phase** — the mailbox accepts reads' results only; the write message type arrives with Phase 3 so the planner is provably the first writer.
`src/state.rs`: `StateActor` — caches latest snapshot + link_ok; subscriber fan-out (plain Vec of ActorRefs or kameo_actors pubsub — read its API first).

---

## Phase 2 — Export to Home Assistant (Goal 2)

### Decision: Pi pushes state; HA sends commands (unchanged)
Rejected alternatives (for the record): HA RESTful polling (ownership inversion), Pi POSTs to /api/states (orphaned entities), MQTT discovery (user preference), ser2net + HA modbus (violates single-master), Matter (immature + wrong semantics). Chosen: one bidirectional WS, bridge pushes, entities native in HA.

### Task 2.1: Bridge WS server — **DONE 2026-09-28** (code + e2e `tests/server.rs`; deployed to the Pi, websocat-verified on hardware)
axum (`src/server.rs`): `/ws` upgrade (Bearer header or `?token=`) + `GET /state|/meta|/directives` on one router. Per-connection: reader loop + writer task over a split socket; pushes via mpsc subscribers in StateActor. hello/state/cmd/cmd_ack/ping/pong + `error` (see decisions #7–9, #11).
Protocol (JSON, unchanged):
```
server→client  {"type":"hello","meta":{...},"state":{...},"directives":{...}}
server→client  {"type":"state","ts":...,"link_ok":true,"values":{...},"directives":{...}}
client→server  {"type":"cmd","id":"c1","name":"force_mode","value":"charge"}
server→client  {"type":"cmd_ack","id":"c1","ok":true,"directives":{...}}
client→server  {"type":"ping"} / server→client {"type":"pong"}
```
- `meta` = serde-serialized `RegisterMap` (+ controls + directives schema) — **JSON from Rust types, map-driven HA entities, zero hardcoded addresses**.
- **Commands never write Modbus.** A `cmd` mutates directive state only. The server task has no write path to the bus by construction.
- Directive state versioned, persisted (`directives.json`), echoed in `hello`/`cmd_ack`/`state`.
- HTTP `GET /state|/meta|/directives` for curl-debug. ~~systemd user service on the Pi~~ → unit landed as Task 0.4.
Expected: `websocat` sees hello+stream; a manual `cmd` flips a directive and persists across restart.

### Task 2.2: Custom HA integration — HA side DONE 2026-10-11 (in working copy, untagged); bridge meta/decode extension scaffolded, Rust holes open
`custom_components/solar_bridge/` (Python, aiohttp WS client, auto-reconnect, entities from `meta`; options arrive as `{value,label}` arrays). `link_ok` drives availability; one HA device; state_class per meta → Energy dashboard native. Install via `ssh hassio@192.168.1.187` or Samba addon.
### Task 2.3: Energy dashboard readiness — OPEN
Cumulative registers exposed `state_class: total_increasing` (already set in the map); wire solar/grid/battery in/out; sanity-check 24 h curves.
### Task 2.4: HA → Pi directives — **DONE 2026-09-28** (contract frozen; consumed only in Phase 3)
`src/directives.rs`: typed `Directives` (version counter, ForceMode enum, `Option<Percent>` 0–100, `Option<Price>` sign-free ±10k) + `ApplyError`, atomic `directives.json` persistence (corrupt file refuses startup), `DirectivesActor` (persist-before-commit, no-op cmds change nothing). Tests: `tests/directives.rs` 10/10.
Directive schema: `planner_enabled` (bool), `force_mode` (auto|charge|discharge|hold), `soc_target_hold` (0–100|null), `price_override` (CZK/kWh|null). Validated against schema, persisted, acked with full state. Consumed only in Phase 3 — contract frozen now. HA side: switch/select/number entities from meta's directives section; displayed state from pushes, never optimistic.

---

## Phase 3 — Price-driven control (sketch, future)

- `PlannerActor`: consumes `PlanningSignals` + directives + OTE hourly prices; decides charge/discharge windows.
- **Sole Modbus writer.** Translates decisions into TOU writes (148–177), work mode (142), grid-charge (130). Safety limits are hard clamps in the write path (max charge power from `rated_power`/limits, SOC floor/ceiling, temperature gating, shutdown ≤ low ≤ restart ordering for 115–117), not suggestions. BusActor grows the write handler here — and only here.
- Recompute on price update + directive change; write only on plan delta.
- Before ANY first write: controlled window, one register at a time, readback-verified, LCD cross-checked. Resolve the 172–177 bitfield-vs-select question first (see Risks).

### The planning boundary (design fixed 2026-09-27, `src/telemetry.rs` — OPEN)
```rust
pub struct Snapshot { pub link_ok: bool, pub ts: u64, pub values: BTreeMap<String, Value> } // full diagnostic surface (HA/meta)
pub struct Watts(pub f64); pub struct Percent(pub f64); pub struct Celsius(pub f64);
pub enum RunState { Standby, SelfCheck, Normal, Alarm, Fault }
pub struct PlanningSignals { run_state, battery_soc, battery_power, battery_temperature,
                             pv1_power, pv2_power, pv_power_total /* derived */, load_power, grid_power }
impl PlanningSignals { fn extract(&Snapshot) -> Result<Self, ExtractError> } // fails LOUDLY on missing/renamed sensor
```
Coupling test: synthesize a full register image over the real map (zeros, first enum index for options), decode all sensors, assert extract succeeds — the CI-checked contract between the 84-value surface and the planner view.

---

## Files (current + planned)

```
Cargo.toml  flake.nix  justfile  config.example.toml
maps/sun_3ph_hybrid.toml       # register map — DONE, 90 sensors / 66 controls
src/main.rs                    # CLI: probe | run | dump (global -c/-p/-s/-b flags)
src/lib.rs
src/map.rs                     # types + strict loader + validate — DONE
src/decode.rs                  # decode — DONE (11/11)
src/spans.rs                   # span planner (plan_spans, MERGE_GAP) — DONE
src/config.rs                  # Task 1.5 — DONE (strict TOML + defaults)
src/telemetry.rs               # DONE — Snapshot (PlanningSignals lands with Phase 3)
src/bus.rs                     # DONE — connect/read_span/poll_once/decode_all/BusActor + backoff
src/state.rs                   # DONE — StateActor (Update, GetState/Status)
src/protocol.rs                 # DONE — wire types (StatePayload, ServerMsg, ClientMsg)
src/server.rs                   # DONE — axum WS + HTTP debug (2.1)
src/directives.rs               # DONE — directive schema, validation, persistence, actor (2.4)
src/units.rs                   # DONE — AC/DC/time/money newtypes, one curve per path
src/planner.rs                 # DONE — DP solve, Action/Reason/Plan/PlanStep, ValueTable
src/view.rs                    # DONE — flat browser projection of the plan (board-zpe)
src/planner/{price,forecast,horizon,actor,actuator}.rs  # DONE — OTE + forecast.solar, horizon, cycle, plan->TOU
custom_components/solar_bridge/plan_view.py   # DONE — plan -> runs + wording, no HA imports
custom_components/solar_bridge/calendar.py    # DONE — one calendar event per run
tests/planner.rs  tests/plan_wire.rs          # DONE — planner through its actors, wire contract
tests/view.rs                  # DONE — view projection + tests/fixtures/view.json pin
viewer/                        # DONE — eframe/egui_plot viewer, native + wasm served at /app
tests/test_plan_view.py                       # DONE — 13 stdlib tests, no HA install needed
tests/decode.rs                # 11-vector contract — green
tests/map_parse.rs             # 13 strict-loading tests — green
tests/spans.rs                 # 8 span-layout tests — green
tests/decode_all.rs            # 2 — synthetic-image coupling + loud failure — green
tests/backoff.rs, tests/config.rs, tests/directives.rs, tests/server.rs # DONE — green (4/5/10/3)
systemd/solar-bridge.service   # Task 0.4 — in repo; Pi install pending (just install-unit + linger)
# on the HA box: /config/custom_components/solar_bridge/
```

## Validation summary

- Phase 0: `just build-arm` produces static aarch64 binary; `just deploy` runs it on the Pi.
- Phase 1: `cargo test` green (map 13/13, decode 11/11, spans 8/8, decode_all 2/2); `probe` prints SN 2605096069 from Rust; `dump` produced a full snapshot on the Pi 2026-09-28; remaining: 24 h soak under the systemd unit surviving dongle replug (`top` dropped — see decisions #6).
- Phase 2 (2026-09-28): bridge side green — 43/43 tests incl. WS e2e (hello/ping/cmd→ack+push/persist/auth-reject); `nix build .#solar-bridge-arm` static; deployed, websocat hello + stream verified from the tailnet. Pending: 2.2 HA integration entities live over WS, unavailable within a minute of bridge stop; Energy dashboard curves after 24 h; HA toggle → cmd → ack → directive persisted across restart.
- Sign conventions confirmed under real import/export and charge/discharge before Phase 3 trusts them.

## Verified on hardware (2026-09-27)

- Link: Modbus port, RTU 9600-8N1, slave 1, FC03 OK; no process holding the port.
- Serial number ASCII at holding regs 3–7 → "2605096069". Run state (500) = 2 "normal".
- **Word order = base register holds the LOW word. VERIFIED TWICE:** rated power (20,21)=(0xD4C0,0x0001) → 0x0001D4C0=120000 → 12 000.0 W (independent ground truth: it's a 12K); PV total (534,535)=(0x022E,0x0000) → 558 → 55.8 kWh. ⚠️ **The original session note listed (534,535) as (0x0000,0x022E) — that pair was TRANSPOSED and briefly led us to implement base=high. Do not trust old captures; these two are the anchors.** Matches Developer089 `low_high` and sunsynk assembly.
- Battery V 587 (0x1545→54.45 V), SOC 588 (100 %), current 591 (s16, +0.07 A), temp 586 (offset 1000 → 16.5 °C); PV1/2 at 676-679/672-673 (V×I=P ✓); inverter V 627-629 (227.7/230.0/230.0), freq 638 (50.00 Hz), inverter power 636 = load power 653 = 2001 W; temps 540/541 (25.0/38.5 °C).
- Energy: PV today 529 (28.1 kWh), PV total 534/535 (55.8), batt 514-519, load 526/527.
- Control read-backs: 108=109=200 A (device default → constraint max 240); 185=276.0 V, 186=103.5 V (semantics unclear, widened to 0–300); 77=0xFFFF (unset sentinel, entry disabled); 340 = 13200 W, 143 = 12000 W (naming resolved 2026-10-11: 340 Max Solar, 143 Max Sell).
- Firmware: 542–547 reads zeros — NOT version registers. Candidate: reg 22 = 0x0203 (plausible "V2.03") — compare against LCD before adding.
- Grid/meter block 598–619 reads ~zero (open: CT/meter wiring or Meter Select setting).
- Topology: Pi offsite at 100.64.0.3; HA on tailnet; bridge binds 0.0.0.0:8300 with bearer token; plain ws:// (tailnet encrypts).

## Risks & open questions

1. **Sign conventions** (blocks Phase 3 trust, not Phase 1/2): grid 619 import-positive per Developer089 — unverified; battery 590/591 — sunsynk applies negative scale (native flip?) — unverified. Confirm under real flow; record in map comments when known.
2. ~~**reg 340 naming conflict** (Max Sell vs Max Solar)~~ - resolved 2026-10-11: LCD + upstreams confirm 340 = Max Solar Power (renamed max_solar_power); 143 = Max Sell Power (renamed from max_grid_output_power).
3. **regs 172–177 encoding** (plain 0–3 select vs packed bitfields incl. mode bits 2–4, sell bit 5): read back vs LCD before any write; planner must encode correctly.
4. **reg 186 = 103.5 V**: likely not a grid low-voltage limit at all. LCD grid-protection screen decides; possibly remove the entry.
5. **Sentinel values** (0xFFFF = unset on 77): needs a schema concept (`sentinel:` field → Text("unset") or Option) before exposing such controls.
6. **tokio-modbus maturity** on Deye specifically: mitigate with mbpoll ground truth during bring-up (`probe` cross-check). Pin crates via Cargo.lock.
7. **WS keepalive over tailnet**: ping/pong ~30 s; integration reconnects on drop.
8. ~~**kameo_actors APIs unread**~~ — closed 2026-09-28: not used; plain mpsc subscriber fan-out (decision #8).
9. ~~HA on tailnet~~ — resolved. ~~Register addresses~~ — verified. ~~Word order~~ — verified low. ~~serde strictness~~ — solved via raw mirrors.
10. ~~**Battery DC power limit is not modelled**~~ — **resolved 2026-11-06.** `Params::battery_max_kw`
    (10.24 kW DC) bounds the pack's share in both directions inside `next_energy`
    (`from_pack` for discharge, `room_left` for charge, the latter shared with the PV charge
    leg), and `pack_power_limit_bounds_both_directions` pins that a 12 kW command delivers
    only 10.24 kW DC and, at η=0.9, 9.216 kW AC at the meter.

## Phase 3a — Planner decisions (2026-11-03)

Scope for now: **selling only** — EDC sharing to the home is not wired yet (~1 month). Grid
charging is in the model as an action (`D1b`, "available and simple to make"), gated by price;
selling is always allowed, buying is the careful side.

**Amended from the 2026-09-27 sketch:** "planner is provably the first writer" is long gone — HA
writes control registers today, and the sell path is proven on hardware (grid export counters
moved 14.8 / 16.3 / 16.8 kWh on Oct 31–Nov 2). The planner goes live immediately; no soak gate.

### Settled

1. **Prices** — OTE 15-min day-ahead, **EUR/MWh natively**; CZK is a ČNB daily-rate conversion the
   HA integration does today and the Pi must do itself. Tomorrow's prices appear **~13:10 Prague**;
   before that the same request simply omits tomorrow, so the horizon ends at the last published
   MTU. **The Pi fetches everything itself — no HA dependency in the planner path.** Primary:
   OTE's public SOAP service (`POST /services/PublicDataService`, `pub:GetDamPricePeriodE`,
   `PeriodResolution=PT15M`, no key); fallback: per-day XLSX
   (`/pubweb/attachments/01/{Y}/month{MM}/day{DD}/DT_15MIN_{DD}_{MM}_{YYYY}_CZ.xlsx`), or ENTSO-E
   A44 once a token exists. Handle Prague civil dates + `PeriodIndex`, never assume 96 MTU/day.
   **Verified 2026-11-03:** `GetDamPricePeriodE` takes `StartDate`/`EndDate` as `xs:date`, so a
   historical window is *one* request (27 Oct – 2 Nov returned 288 items in 70 ms, no nulls) — the
   7-day lookback needs no XLSX parser and no local price store. `Price` is `minOccurs="0"`, so
   skip null items rather than reading them as 0. ČNB `api.cnb.cz/cnbapi/exrates/daily` *ignores*
   `?currency=EUR` and returns all 30 rows: filter `currencyCode == "EUR"` and divide `rate` by
   `amount` (24.34 CZK/EUR on 2026-11-03).
2. **Tariff** — spot both ways (corrected 2026-11-06; the flat tariff was wrong — see the
   spot-buy section at the end): sell = `spot − sell_fee`; buy = `spot × (1 + VAT) + distribution
   + seller fee` (VAT amended 2026-11-10 — see the VAT section at the end). Settled values
   `sell_fee 0.5`, `VAT 21 %`, `distribution 2.515`, `seller fee 0.3` (`300 CZK/MWh`),
   all CZK/kWh. The distribution and seller fee are the ceník's final, VAT-inclusive numbers;
   **only the spot is a net quote**, which is why exactly it takes the multiplier.
3. **Method** — **dynamic programming** over a discretized battery-energy grid (`V_t(E)`,
   forward argmax walk, marginal value by finite difference = the explanation). Chosen because the
   actuator is window+setpoint shaped, `η(P)` must sit inside the objective (slow-drain vs burst),
   and it needs no solver crate. Rejected: LP + Clarabel (continuous power cannot express the
   window actuator; η(P) would need a concave piecewise approximation); MILP + microlp (no duals,
   so no "why") and HiGHS (C++/CMake/bindgen; static musl cross-build broken since 2023). LP/MILP
   become viable only if the actuator gains true continuous power control.
4. **Actuator** — `work_mode` gate (`selling_first` + `tou_enabled=off` to sell,
   `zero_export_load` + `tou_enabled=on` to hold) **plus a per-MTU `max_sell_power` setpoint**
   (reg 143, 0–12000 W) so the DP can choose slow vs burst. **Amended 2026-11-05: the export
   cap is trusted, not a setpoint.** Reg 619 (external CT) still reads ~0 and the CT lands within
   days, but reg 607 reports grid import/export correctly and the grid counters track, so
   Max Sell Power is expected to work — the planner uses the commanded power as a limit, and any
   PV the pack cannot absorb and the cap cannot export is curtailed.
5. **Forecast** — `api.forecast.solar`, the same single plane HA is configured with: **16.5 kWp,
   azimuth 200°, tilt 37°**, hourly `wh_period` spread over its four quarters, with a
   measured/forecast calibration ratio. Measured optimism: 2026-11-03 forecast 18.86 kWh vs actual
   8.2 kWh (2.3×) — the ratio is not optional. Separate module so the model can be replaced.
6. **Battery** — `capacity_kwh = 32.0` (reg **102 = 628 Ah** at ~51.2 V). Reg **592 reads 200**
   and is NOT the pack; the map comment calling it "BMS-corrected" is wrong (fix mechanically).
7. **Config/tuning split** — boot-only settings stay in TOML (port, baud, token, endpoints, array
   geometry); everything tunable lives in **`Directives`** (persisted, validated, reject-never-clamp
   like the write path). `soc_target_hold` and `price_override` are **deleted**; `planner_enabled`
   and `force_mode` stay. New fields: `soc_floor 0.20`, `soc_ceiling 0.80`, `max_power_kw 12`,
   `buy_distribution_czk 2.515`, `buy_seller_fee_czk 0.3`, `sell_fee_czk 0.5`, `min_sell_price 0`,
   `forecast_calibration 1.0`,
   `battery_charge`/`battery_discharge`/`inverter` efficiency curves (points),
   `energy_step_kwh 0.32`, `action_step_kw 1.2`.
   Prices are never set from HA — the authoritative source is the Pi's own feed.
   **Amended** (was: `export_max_kw 12` / `import_max_kw 12` / `charge_max_kw 12` /
   `discharge_max_kw 12`; now: one `max_power_kw 12` plus three directional efficiency curves,
   because the four caps were never independent — the inverter bounds export, import, charge and
   discharge alike, and the directional difference belongs in `eta(P)`, not in a second cap).
   **Amended again 2026-11-04: four measured path curves, not three** (see decision 9 below).
   Also `action_step_kw` 1.0 → 1.2, because 1.2 / 6.0 / 12.0 land exactly on the 1.2 kW grid.
8. **Where it runs** — one binary: `PlannerActor` inside `solar-bridge`, publishing the plan
   through `StateActor` (visible in HA) and writing through `BusActor`.

### Layout (Rust module root + submodules)

```
src/planner.rs            units, Mtu/Slot/Params/Problem, Action/ActionLadder/PlanStep/Plan/Reason,
                          EfficiencyCurve, TerminalValue, ValueTable, solve/next_energy — DONE
                          (1381 lines + 19 tests; the user's own draft, graded 2026-11-05)
src/planner/price.rs      OTE SOAP client (index → prices), cache, publication edge — DONE
src/planner/forecast.rs   forecast.solar client, hourly→quarter spread — DONE (calibration is
                          horizon policy, not a client concern)
src/planner/horizon.rs    prices + PV + load → Vec<Slot>, HorizonActor (own refresh) — DONE
src/planner/actor.rs      PlannerActor: 60 s tick, solve, publish via StateActor — DONE
src/planner/actuator.rs   Plan → writes (mode gate + max_sell_power), drift reconciliation — TODO
```

### Settled in the scaffold (the former `DECIDE:` blocks are closed)

(a) `Action` stays `Idle | Export{kw} | Import{kw}` — no constrained struct.
(b) Ladder = the uniform `action_step_kw` grid **union** the three efficiency knots, sorted and
    deduped. At 1.2 kW that is 11 points, with the knots landing on steps 1/5/10. The union is the
    contract: a future knot change costs one extra action, never a mispriced kWh.
(c) `TerminalValue` is a single number: median over the 7 days ending *today* of each day's max
    spot price, minus the sell fee. Today, not yesterday, because a day-ahead curve is complete
    before the day begins — including it adds the freshest data without any intraday drift.
    Refreshed on the daily price fetch, not per solve; a stale value for a few hours is harmless
    because T is only a level and never enters a transition. Measured 2026-11-03: **8.474 CZK/kWh
    spot → 7.974 net**, against 8.342 (mean of daily maxima) and 5.583 (median of all MTUs); the
    13.43 CZK/kWh spike on 29 Oct is correctly ignored. Buying against T is **allowed** — after
    13:10 the horizon carries tomorrow's real prices and dominates the tail estimate anyway.

### Scaffold shapes closed (2026-11-04, second session)

1. **Ladder data:** `ActionLadder::new(&Params)` builds two stored vectors (`export`, `import`),
   each the union of the `action_step_kw` grid and the three curves' knots — sorted, deduped,
   0.0 present, all ≤ `max_power_kw`. Equal today (one `max_power_kw` bounds all four directions);
   carried separately so a directional rating needs no new type.
2. **`next_energy` returns `Flow { energy_after_kwh, battery_in_kwh, battery_out_kwh }`**, not a
   tuple — the accepted-charge side is what `Reason::PvCannotBeStored { headroom_kw }` needs, and a
   three-element tuple would be unreadable at the call site. Unclamped; `solve` clamps to the grid.
3. **`TerminalValue` is a struct, not an enum.** `Zero` and `Floor { soc }` deleted: a reserve
   belongs to `soc_floor` policy, not to the objective, and a zero terminal dumps the pack on the
   last MTU.
4. **Horizon construction belongs to `planner/price.rs`.** `planner.rs` stays a pure function of
   already-built `slots`; `horizon_edge_is_the_last_published_mtu` and
   `dst_day_does_not_assume_ninety_six_mtus` move there when that module is scaffolded and are
   parked in `planner.rs` until then.

### Scaffold state (2026-11-04 19:00)

`pub mod planner;` is in `src/lib.rs`. `src/planner.rs` is **433 lines, 22 `todo!()`, 16 named
tests**; `cargo check` clean (13 dead-code warnings, expected — nothing constructs these types
yet), `cargo test` 0/16 on the lib target (all "not yet implemented") and **75/75 green** on the
integration targets. Implemented: `EfficiencyCurve::new`/`flat`/`at` and the two ladder accessors.
Awaiting the user's draft: `ActionLadder::new`, `next_energy`, `build_value_table`,
`ValueTable::at`/`marginal`, `solve`, and all 16 test bodies.

Not created: `planner/price.rs`, `forecast.rs`, `actuator.rs`, `actor.rs`. The price module's API
(OTE fetch, ČNB conversion, publication edge, horizon assembly) is the next decide batch after the
DP core is drafted.

### Phase 3a state (2026-11-06, third session)

`cargo test` **124 passed / 0 failed** (1 ignored live-OTE check); `nix build .#solar-bridge-arm`
exit 0 with `reqwest` at its **default** features — `aws-lc-rs` cross-compiles for aarch64-musl
under crane, so the planned `rustls-no-provider`/ring workaround was unnecessary.

What exists now:

- `price.rs` — `OteClient` (two SOAP POSTs, index first), pure parsers pinned against captured
  fixtures in `tests/fixtures/`, `PriceCache` with `covers`/`age_secs`. No ČNB client: `EurRate`
  comes from OTE's own index, including for the delivery day.
- `forecast.rs` — `ForecastSolar` with site geometry; hourly `watt_hours_period` → four MTUs;
  keys are local wall-clock strings; azimuth is sent compass − 180.
- `horizon.rs` — `assemble` joins on `Mtu::start` (priced-without-PV = clear sky; forecast on an
  unpriced MTU *inside* the horizon = error; forecast beyond it is ignored), and `HorizonActor`
  refreshes independently — `build` never fetches, `NoPrices` is the boot state.
- `actor.rs` — `PlannerActor::cycle`: directives → horizon params → solve → publish, on a 60 s
  driver. Device constants live here (32 kWh, 10.24 kW DC, four measured curves); policy lives
  in `Directives`.
- Publish path: `StatePayload::plan` rides every frame and `/state`; `Update::Plan(None)`
  withdraws it when the planner is disabled. (**Superseded 2026-11-06** — the plan is its own
  frame; see the decisions log and the fourth-session state.)
- `Directives` — the Phase 3a tuning surface (soc_floor/ceiling with cross-field validation,
  max_power_kw, buy_distribution_czk, buy_seller_fee_czk, sell_fee_czk, forecast_calibration,
  energy_step_kwh, action_step_kw). `soc_target_hold` and `price_override` are deleted.
- `telemetry.rs` — `PlanningSignals` (battery_soc, battery_power), loud on missing/renamed, with
  a coupling test through the real map.

Open at the end of that session (the HA surface was finished in the fourth, below):

- `planner/actuator.rs` — drafted here and **wired into `main.rs` afterwards**: a deploy of the
  current tree writes registers, it is not a read-only deploy. No enable switch exists yet.
- `TerminalValue` is the constant 7.974 CZK/kWh; the daily median-of-daily-maxima refresh job and
  its 7-day price window are unwritten.
- ~~No HA entity for the plan (it is in `/state` and on every push only)~~ — see the fourth session.
- Nothing deployed since 2026-11-04; the Pi still runs the pre-planner binary.

### Phase 3a state (2026-11-06, fourth session) — the plan is a Home Assistant entity

`cargo test` **135 passed / 0 failed / 1 ignored** (live-OTE check); `python3 -m unittest`
**13 passed**. `just test` runs both suites now.

The plan was readable only in `/state` and on every push. It now has a surface on the HA side:

- `plan_view.py` — deliberately **no HA imports**, so `tests/test_plan_view.py` exercises it
  without an HA install. `segments()` merges consecutive MTUs whose action and power are equal
  into a run and **sums** the run's money, metered energy and discharged kWh — the figures
  describe the whole run, not its last quarter hour (which is what the first draft showed).
  `at()` / `upcoming()` answer "what now / what next"; `by_day()` rolls the runs up per local day.
- `calendar.py` — `calendar.<serial>_plan`, one event per run: summary `Sell 10.8 kW` /
  `Buy 12.0 kW` / `Hold`, description `1 h 30 min · 5.4 kWh sold · 5.48 CZK/kWh · net +28.60 CZK
  · pack 20.5 kWh · price above stored value`. Attributes: `expected_net_czk`, `horizon_end`,
  `computed_at`, `segments`. Derived from the live push state — a stored copy would only go stale.
- `sensor.py` — `Plan expected net` (CZK, `MONETARY`): the horizon total as the state, with
  `days` (sell/buy kWh and net per local day), `next`, `horizon_end` and `computed_at` as
  attributes. The calendar carries the actions; this carries the money, which only exists once
  the quarter hours are summed.
- `PlanStep::ac_kwh` (**wire change**, decision 2) — metered AC for the MTU, signed
  (`ac_out − ac_in`).
  `action.kw` is a *target*, not what the meter sees: an import is billed only for what the
  charger and the load actually took (12 kW offered against a 10.24 kW DC pack limit bills
  ≈2.72 kWh, not 3.0), and an export with no PV tops out at `battery_to_grid(10.24 kW)` ≈9.9 kW
  AC. With the signed field, `net / |ac_kwh|` is the true price in both directions. Pinned by
  `tests/plan_wire.rs`; `plan_view` falls back to `kw × hours` for a bridge that predates it.

Decision — **the power shown is the command, the energy shown is the meter.** The event summary
repeats `action.kw` because that is what is written to `max_sell_power`; the description's kWh is
`ac_kwh`, so the two can always be checked against each other.

Open:

- ~~**Deploying the current tree also enables control.**~~ **CLOSED 2026-11-06 (fifth session)** —
  `actuator_enabled` landed, default off; a deploy is report-only until HA flips it.
- ~~`TerminalValue` is still the 7.974 CZK/kWh constant.~~ **CLOSED 2026-11-06 (fifth session)** —
  measured on each price refresh; the constant survives only as the pre-history bootstrap.
- Nothing deployed since 2026-11-04; the Pi runs the pre-planner binary, so the calendar and the
  sensor exist in the working copy only until `just deploy` and a HA reload.

### Phase 3a state (2026-11-06, fifth session) — the control switch, a measured terminal value, and the DP handed back

`cargo test` **144 passed / 0 failed / 2 ignored** (both live-OTE), `python3 -m unittest`
**13 passed**, clippy clean.

- **`actuator_enabled`** — bool directive, **default off**, `#[serde(default)]` so a
  `directives.json` from the deployed pre-switch binary loads (off) instead of failing startup.
  One predicate, `writes_allowed(&Directives, link_ok)` in `planner/actor.rs`, gates the whole
  apply path; `planner_enabled` still decides whether a plan *exists*. The HA switch appears from
  `meta.directives` with no Python change. A disabled actuator still solves and publishes — the
  guard skips the write, never the cycle.
- **`TerminalValue::measured(points, now, sell_fee)`** — the rule settled on 2026-11-04 (median
  of each day's maximum over the 7 Prague days ending today, minus the fee), as code.
  `HorizonActor::refresh` now fetches `today − 6 .. today + 2` (`PRICE_HISTORY_DAYS`, one less
  than `TERMINAL_DAYS` because the window includes today) and caches the measured value from the
  same fetch; `build` ignores the history it brings back. `PlannerActor` uses
  `horizon.terminal()` and falls back to `bootstrap_terminal()` (7.974) only before the first
  refresh. Live check `live_ote_serves_a_week_of_history`: OTE serves the widened window and
  measures **7.984 CZK/kWh** on 2026-11-04 — the bootstrap constant is off by 0.01, so the rule
  and the measurement agree.
- Known shape of the failure: if the widened fetch were ever refused, the terminal value would
  silently stay bootstrap. The only tripwire is that ignored live test, run by hand.

**The DP core, authored by him (2026-11-06, same session).** `build_value_table` and `solve`
were reverted to a scaffold and written by the user, block by block, with the contract doc as
the spec: the backward pass over the 61-level grid (`V_t(E) = max_a money_t(a) + V_{t+1}(E')`,
the "fell AND below the floor" rejection, `clamp` before the interpolated lookup, `None` → the
loud `NoFeasibleAction`), then the forward walk (`table.at(index + 1, after)`, strict-improvement
tie-break so `Idle` wins, marginal taken before the step, `battery_out_kwh` floored, `explain`
given only the future slots). Both drafts needed one correction each — a missing
`rows[index] = row;` and nothing at all in the walk.

Everything is un-parked: `just test` → **144 Rust passed / 0 failed / 2 ignored** (the live OTE
checks) and **13 Python passed**. `nix build .#solar-bridge-arm` exit 0 on the final tree.

Still not done: **nothing is committed** (36 files in the working copy, no description) and
**nothing is deployed** — the Pi still runs the pre-planner binary. When it is deployed,
`actuator_enabled` is off, so it plans and reports (calendar + `Plan expected net`) without
touching a register until the switch is flipped in HA; that first switch-on is the moment to
use a controlled window, per the Phase 3 write protocol.

### Phase 3a state (2026-11-06, sixth session) — actuator safety, device routing, charger limit

`cargo test` **153 passed / 0 failed / 2 ignored** (the live-OTE checks), `python3 -m unittest`
**13 passed**, no new clippy warnings, `nix build .#solar-bridge-arm` exit 0. Working copy only;
nothing deployed.

- **Disarm is now a state, not an absent write.** `Directives::disarm` (bool, default off, a
  switch in HA) writes the safe state and holds it: `zero_export_load`, `max_sell_power 0`,
  `solar_sell` off, grid charge off, all six slots at SOC 100 / power 0 / charge off. The
  same state is applied when `planner_enabled` or `actuator_enabled` is switched off (on the
  transition), when no plan has been produced for `DISARM_AFTER_SECS` (600 s), on any refused
  write, and on SIGTERM/ctrl-c. Until now switching the planner off left the last schedule
  armed on the inverter.
- **`force_mode` deleted.** It was an HA select and a persisted field read by nothing. `load()`
  drops the retired key so a pre-deletion `directives.json` still loads instead of failing
  `deny_unknown_fields`.
- **PV routing corrected (B4).** `next_energy` now follows the unit: load → battery → grid.
  PV charges the pack before it reaches the meter, and only DC the pack refuses goes direct
  (`pv_to_grid`); an export target is met by the pack and the PV spill. A sunny sell now pays
  the round trip — the synthetic 24 h probe drops `expected_net` 275.2 → 260.1 CZK — and this
  is the first thing to verify on a live sunny sell.
- **Grid charger limit.** `Params::grid_charge_max_kw` = 185 A × 51.2 V = 9.472 kW; the actuator
  clamps reg 128 to 185 A and logs when the plan asked for more. The old 200 A clamp was above
  the map's own 185 A maximum, so every import ≥ 9.6 kW was rejected by the bridge — and the
  failure path had already enabled grid charge at the previous current.
- **Measured energy is no longer clamped into the band.** The value grid gains the measured
  level when it sits below the floor or above the ceiling, and the walk starts there. The floor
  is an **export** bound: an action that would export below it is skipped, while a discharge
  that only serves the ~90 W site load is allowed.
- **The first MTU is scaled** to the time left in it (`Problem::now`), so a plan computed at
  10:07 no longer counts 15 minutes of a 10:00 MTU.
- **Segment projection stops at local midnight** and uses `mtu.hours` instead of a hardcoded
  900 s. A target missing from the observed snapshot is an error in `writes_for`, not a blind
  write every tick.
- **Write order:** slots → charge current → charge enable → max sell → solar sell → work mode.
  A hold/disarm moves the mode to the front; arming selling is the last write.

Still open: 172–177 encoding (tested by the user, not LCD-cross-checked in this tree),
`max_sell_power = 0` semantics, `tou_power` as the export target rather than the pack's share
(monitoring — expected to go PV-first), `marginal`/`explain` units, a cycle cost, and the first
live write.

### Phase 3a fix (2026-11-06, seventh session) — the plan that never appeared

The first deploy of the planner (13:08) produced **no plan at all**. `[planner] no plan this
tick: PV is forecast for 1794031200, an MTU that has no published price` every 60 s.
1794031200 is 2026-11-07 07:00 Prague — tomorrow's first PV MTU.

Reproduced against the live feeds, not guessed: OTE served 96 items for 2026-11-06 only
(tomorrow published around 13:30 that day, later than the 13:10 this doc assumed), while
forecast.solar answered today **and** tomorrow (07:00–16:30 next day). `assemble`'s PV guard
was unbounded to the right — `forecast.keys().filter(|s| **s >= start)` — so the *unpriced
tail* killed the whole cycle. That contradicts `Settled 1` above ("the horizon ends at the
last published MTU") and the `horizon.rs` contract ("forecast beyond it is ignored"), so this
is an implementation defect, not a design change.

- **The horizon ends at the last published price, the PV tail is dropped.** The guard now
  runs over `start ..= last_priced`: a *hole* inside the priced window is still a contract
  break (a partial OTE answer must not read as a clear sky), a forecast *past* it is outside
  the horizon and ignored. Pinned by `pv_beyond_the_last_published_price_is_ignored`,
  `a_hole_inside_the_published_window_is_still_an_error`, the integration test
  `a_forecast_past_the_published_prices_still_produces_a_plan`, and the live check
  `live_horizon_ends_at_the_last_published_price` (`--ignored`; measured 138 MTUs from
  13:30 today to 23:45 tomorrow).
- **A refresh budget instead of a tick.** `is_fresh` asked the *price* cache to cover
  `now .. now+24 h`; before tomorrow publishes it never can, so the horizon refetched every
  60 s and forecast.solar's free tier (12 requests/hour/IP,
  `x-ratelimit-limit: 12`, 429 from 13:20 after exactly twelve ticks) spent the quota in
  twelve minutes. Now: prices and PV have **their own TTLs** (24 h coverage vs
  `FORECAST_TTL_SECS` = 1800 s), attempts are floored at `REFRESH_FLOOR_SECS` = 300 s, a
  failed attempt backs off 2× up to `RETRY_MAX_SECS` = 1800 s, and a 429's own
  `x-ratelimit-retry-at` is honoured over all of it (`ForecastError::RateLimited`).
  Steady-state cost: 2 PV requests an hour.
- **Commits are per source.** `refresh` returns a `RefreshReport` (one `Result` per feed)
  and commits each fetch independently. This one is not theoretical: at 13:31 the live OTE
  service *was* serving tomorrow, and the deployed planner still logged
  `PV is forecast for 1794031200` — the successful price fetch was thrown away because the
  PV call 429ed in the same `?`. A rate limit could therefore hide newly published prices
  until the quota reset.

`cargo test` **161 passed / 0 failed / 3 ignored** (the two live-OTE checks and the new live
horizon), `python3 -m unittest` **13 passed**, no new clippy warnings (the two in the tree —
`NoPv::fetch` `manual_async_fn`, `tests/decode.rs::num` — predate this session),
`nix build .#solar-bridge-arm` exit 0.

Still open: nothing deployed from this session. After the deploy, the first plan should
appear within one cycle; before ~13:30 it will be a *short* horizon ending at today's 23:45,
which is correct and is what the plan view will show.

### Phase 3a fix 2 (2026-11-06, seventh session) — a hold sells its surplus, and a restart stops writing

Two defects found on the live deploy, both by looking at the calendar rather than the code.

**A hold was curtailment.** `next_energy_hours` capped PV export by the action's target, so an
`Idle` MTU (target 0) exported nothing — and the actuator agreed with it: a hold wrote
`solar_sell = 0`, `max_sell_power = 0`, `work_mode = zero_export_load`. The current plan had a
**28 h 45 min hold** covering all of tomorrow, i.e. the whole sunny forecast surplus thrown
away, with "net +0.00 CZK" on the calendar to hide it. Holding is a decision about the
**pack**, never an instruction to give the sun away:

- `pv_overflow = spill − the part that meets the target`, credited for `Idle` and `Export`;
  a `Import` block is the one exception (it runs in a no-export mode, so its surplus really is
  curtailed and must not be paid for). `ac_out` is no longer capped by the target — an
  overflow is not something the plant chose.
- The actuator follows: a hold now writes `selling_first`, `solar_sell = 1` and
  `max_sell_power = 12000`, and the **slot** does the holding (`tou_soc = 100`,
  `tou_power = 0`, charge off). Write order is load-bearing: each slot's discharge cap goes out
  before its target SOC, and the mode is armed last / disarmed first, so the pack is never
  inside a slot rewrite with export live (the documented landmine: `selling_first` once
  discharged 9.5–9.8 kW from the battery toward the previous target).
- Replanned live with the Pi's own directives at 27.2 kWh: 21 segments / 319.02 CZK with a
  19 h hold that curtailed → **13 segments / 313.37 CZK**, the first hold now
  `11.3 kWh sold · +74.39 CZK`, day split 275.17 / 38.20. The expected net *drops* slightly and
  that is the point: the old plan dumped pack energy at 5.9 CZK/kWh (worth 7.986 stored) only
  because holding destroyed the PV instead. `plan_view` now reports the traded kWh of a hold
  and buckets a day by metered sign, not by action.

**A restart with the actuator off wrote three registers anyway.** `disarm_on_shutdown` ran on
every SIGTERM, so a report-only deploy put the plant into zero-export: history at 13:33:33 —
right after the 13:33:27 restart — shows `work_mode` `selling_first → zero_export_load`,
`max_sell_power` `12000 → 0`, `solar_sell` `1 → 0`, which is `disarm_globals`. Now gated by
`actuator::shutdown_disarms`: `actuator_enabled = false` means the inverter is left exactly as
it was, and an unreadable directive state still disarms (unknown is not off).

`cargo test` **166 passed / 0 failed / 3 ignored**, `python3 -m unittest` **14 passed**, no new
clippy warnings, `nix build .#solar-bridge-arm` exit 0.

Still open: the first **live write** must watch `battery_power` during a hold that exports — it
must sit near 0 while the export counters move. If the pack moves, the 0 W slot cap is not
enough and the hold must go back to disarmed mode with a different overflow mechanism.

### Phase 3a fix 3 (2026-11-06, eighth session) — the settings were saved, the screen was not

Reported as "the settings configured in HA should be persisted and currently aren't". They were
persisted: the Pi's `directives.json` held `version 4` and `buy_price_czk 7.649` (set at 13:18)
straight through the 13:33 restart. The loss was on the wire.

Probed the live bridge read-only (no cmd): `hello.directives` carried the file
(`buy_price_czk 7.649`, `version 4`); the first `state` frame, one poll later, carried
`buy_price_czk 5.0`, `version 0` — `Directives::default()`. `DirectivesActor::new` loaded the
file into the actor, but `StateActor` was spawned with `Directives::default()` and only heard
about directives when a command changed them. Every telemetry broadcast — every 5 s, and after
every HA or bridge restart — therefore overwrote the persisted policy on screen with the
compile-time defaults, while the planner kept using the file. The UI was describing a plant the
bridge was not running; `actuator_enabled` persisted true displayed false, which reads as
"disarmed" while the planner writes.

Fix: `DirectivesActor::new` seeds the state actor with the value it loaded (sync `try_send`), so
the invariant lives in the constructor instead of in each entry point. Regression test
`tests/server.rs::persisted_directives_survive_the_first_telemetry_frame` seeds a
`directives.json`, connects, checks the hello, pushes one telemetry frame and requires the state
frame to match the file — it failed with the defaults before the fix and passes after.

`cargo test` **167 passed / 0 failed / 3 ignored**, `python3 -m unittest` **14 passed**, no new
clippy warnings, `nix build .#solar-bridge-arm` exit 0.

Still open: nothing deployed from this session. The Pi runs the pre-fix binary, so HA will keep
showing defaults after every restart until `just deploy`.

### Phase 3a fix 4 (2026-11-06, ninth session) — the buy price was the wrong model

Reported as "the buy price is actually wrong. I thought we were using regular tariff but no."
The flat `buy_price_czk` (5.0 default, 7.649 hand-set on the Pi) modelled a fixed household
tariff. The plant is on **spot pricing both ways**: what it pays is the day-ahead price plus the
regulated per-kWh charges plus the supplier's fee, so the buy side moves MTU by MTU and can go
negative on a deep negative spot.

The rule, all CZK/kWh, **the two charges VAT included** (their ceník figures are final). The spot
term was missing its VAT here and is corrected in the 2026-11-10 section at the end: OTE quotes
the commodity net, so the buy side now reads `spot × (1 + buy_vat_pct/100) + 2.515 + 0.3`.

```
price_buy = spot + buy_distribution_czk + buy_seller_fee_czk     (pre-2026-11-10, wrong)
          = spot + 2.515 + 0.3
price_sell = spot − sell_fee_czk            (0.5, unchanged — its own fee, not the buy one)
```

Settled values: distribution **2.515** CZK/kWh, seller fee **0.3** CZK/kWh (the ceník's
**300 CZK/MWh**, stored in the unit the ceník speaks in), sell fee **0.5** CZK/kWh. Both buy
charges are directives, so the distributor's and supplier's price lists are tunable from HA
without a rebuild. `buy_price_czk` is **deleted**, not defaulted: `load()` drops it from an
older `directives.json` the same way it already drops `force_mode`, and the two new fields
carry `serde(default)` because the Pi's live file has neither.

Where the change lands — one expression per concern, which is why it is small:

- `horizon::assemble` computes `price_buy` per slot from the same `price.czk_per_kwh()` it
  already uses for the sell side. `Slot` stays a single price per MTU; the solver never learns
  the charges exist.
- `HorizonParams` carries `buy_distribution` + `buy_seller_fee` instead of `buy_price`;
  `actor::horizon_params` maps the two directives through.
- Nothing else: `Slot` is not on the wire (`Plan` is), the DP reads `price_buy` unchanged, and
  `plan_view.py` derives its displayed CZK/kWh from `net/ac` — so the HA plan entities became
  correct without touching Python.

Two consequences worth recording:

1. **Arbitrage is now about the intraday spread, not the absolute price.** The buy−sell gap is a
   fixed **3.315 CZK/kWh** (2.515 + 0.3 + 0.5), so charging from the grid to sell later needs the
   peak-to-trough spread above ~3.6 CZK/kWh (round-trip η ≈ 0.92) rather than "spot > ~5.9".
   Flat days stop importing; volatile ones import more. Buying and immediately re-selling is
   impossible by construction, which is correct.
2. **`TerminalValue` stays sell-side** (`spot − sell_fee`, median of daily maxima). The plant is
   offsite: a stored kWh at the end of the horizon can only leave through the meter, so the
   avoided buy price is not an alternative use of it. Left as is, and the bootstrap 7.974 is
   still only a level until the first fetch measures one.

Also added: the `meta.directives` number spec gained an optional **`step`** (additive; the HA
side already reads `spec.get("step") or 1.0`). Without it every entity inherits step 1.0, and a
1.0-step slider cannot reach 2.515 or 0.3 at all — the two new fields would have shipped
unreachable from the UI. The three CZK/kWh entities are now `step: 0.001`.

Tests: `buy_price_tracks_the_spot_instead_of_being_a_constant_tariff` and
`a_negative_spot_can_make_buying_cheaper_than_nothing` pin the arithmetic in `horizon.rs`;
`the_retired_flat_tariff_is_dropped_and_the_spot_charges_default` pins the file migration
(the Pi's `buy_price_czk 7.649` must load, vanish, and not reappear on the next save). The
frozen-schema test carries the two new names and the `step` key.

`cargo test` **170 passed / 0 failed / 3 ignored**, `python3 -m unittest` **14 passed**, no new
clippy warnings.

Still open: nothing deployed. `just deploy` puts it on the Pi; the HA entity
`number.solar_bridge_buy_price_czk` is orphaned by the rename (delete it and point any dashboard
at the two new entities).

### Phase 3a fix 5 (2026-11-06, tenth session) — the efficiency curves are editable points

The four path curves were compiled into `device_params()` while the code's own doc comments
promised they were "tunable from HA, one per knot" — nothing was emitted, so nothing on the HA
side could fail. HA has no efficiency concept anywhere (2026.11 battery docs describe flow
sensors only; `components/energy/` has no "efficiency" at all), so the curves have to live on the
bridge and be edited as data.

Settled shape:

- **A curve is a list of `(power, η)` points, both coordinates editable.** Five slots per path,
  `pct: 0` disables a slot, active points must ascend by power. `PathCurve` in
  `src/directives.rs`; the wire exposes each coordinate as its own number directive
  (`pv_to_battery_p3_pct`), because every HA entity looks up `directives[name]`.
- **No string/JSON editing.** A text entity was rejected (parsing in the UI), and HA has no
  list-editor entity; two numbers per slot is the native surface. `entity_category: config` plus
  a dedicated "Solar Bridge efficiency" device keeps the 40 numbers off the planner page.
- **Defaults are the measurements, unchanged**: pv→battery 0.5/1.5/3/6/10 kW at
  87.0/87.0/92.8/94.3/94.7 %; pv→grid 2/10 kW at 97.0/97.6 (one observation + nameplate);
  battery→grid 0.5/3/6/10.24 at 93.9/93.9/96.0/96.9; grid→battery 1/9.472 at 95 (unmeasured).
- **The bridge is the authority**: 50–100 % per point (0 disables; below 50 is a fraction typed
  into a percent field), power in (0, 30] kW, strictly ascending among active slots, at least one
  active point; a rejected edit leaves the curve untouched. `EfficiencyCurve::flat` survives as
  test scaffolding only.
- **Wire**: `Directives` keeps the curves nested in `directives.json`; `wire_json()` flattens them
  for `hello`/`state`/`cmd_ack`/`GET /directives`. A test pins wire keys ≡ schema names, so a
  curve coordinate cannot become invisible to HA.
- **Acks echo the state**: `hub.py` applies a successful `cmd_ack`'s directives immediately
  (server value, not optimistic) so a 40-box editor does not wait 5 s per write for the next
  telemetry frame.
- `Update::Directives` is boxed — four curves push the enum past clippy's variant-size lint.

Tests: frozen schema 12 → 52 entries; curve edit/ascend/disable/range/no-op/defaults/legacy-file/
wire-key tests in `tests/directives.rs`; `device_params_carry_the_directives_curves` proves an
edit reaches the DP. `cargo test` **179 passed / 0 failed / 3 ignored**, `python3 -m unittest`
**14 passed**, `nix build .#solar-bridge-arm` exit 0, clippy clean on the new code (two
pre-existing lints remain: `map.rs::as_str` dead code and a `manual_async_fn` in a horizon test).

Still open: nothing deployed. After `just deploy` and an HA reload the 40 entities appear on the
"Solar Bridge efficiency" device; the plan is unchanged until one of them is edited.

### Phase 3a fix 6 (2026-11-06, eleventh session) — the slot time the inverter would not store

Reported as "max sell power is toggled between 10800 and 0 every minute, on every plan". It was
not the plan: the actuator's **padding** wrote a TOU start the inverter cannot store, the write
verification refused it, and the fail-closed path disarmed the plant. 10800 is just the plan's
10.8 kW sell (nine 1.2 kW action steps) landing for a minute between disarms.

Measured on the Pi, read-only: 37 `tou_time_*` refusals in 134 logged minutes (18 of the 38
minutes before 18:37), every one of the shape `written = read back + 1 minute` — `0x077c/0x077b`
(19:16/19:15), `0x0853/0x0852` (21:31/21:30), `0x0736/0x0735` (18:46/18:45). Sampling `/state`
every 3 s while the plan's current step was `export 10.8 kW`:

```
18:37:28 max_sell=10800 selling_first     t6=21:30 p1=10800
18:37:31 max_sell=0     zero_export_load  t6=19:30 p1=0      <- 19:31 refused, disarm
18:38:41 max_sell=10800 selling_first     t6=21:30 p1=10800  <- six segments, no padding
```

The chain: `desired()` padded unused slots with `bump(last, 1)`; the inverter stores starts only
on a **5-minute grid** (its own pre-planner LCD config was 01:00 / 17:00 / 20:10 / 21:40 / 22:25 /
23:55 — 5-minute values, two of them not multiples of 15), so `19:31` never landed; `write_targets`
stopped the batch at the first refusal — before `max_sell_power`, which is written after the slots
— and `apply` disarmed: `zero_export_load`, `max_sell_power = 0`, `solar_sell = 0`, every slot cap
0 and every target 100 %. The next tick re-armed, so the plant ran about half its minutes disarmed
and the 18:30–19:15 evening peak sold at roughly half rate.

- **Padding moves on the grid**: `SLOT_GRID_MINUTES = 5`, the fallback is `23:55` (not the
  off-grid 23:59) and the no-future-segment anchor is floored through `on_grid()`. The tail still
  piles up near midnight — now on 23:55, where the settings are identical.
- **A refused slot start no longer disarms**: `actuator::is_slot_time` marks `tou_time_*` as
  skippable and `slot_of` finds the slot, so `write_targets` leaves that one slot exactly as it
  was and keeps writing the rest. Every money/mode register still stops the batch and disarms.
- Tests: `padded_slots_land_on_the_inverters_five_minute_grid`,
  `the_midnight_pile_up_stays_on_the_grid`, `an_empty_plan_still_starts_on_the_grid`,
  `only_a_slot_start_time_may_be_skipped`.

`cargo test` 80 lib passed / 0 failed / 3 ignored (full suite green), `python3 -m unittest` 14
passed, `nix build .#solar-bridge-arm` exit 0, clippy unchanged (three pre-existing lints).

Still open: **not deployed** — `just deploy` restarts the bridge and is the user's call. After it,
the watch items are fix 2's (`battery_power` near 0 while a hold exports) plus "no `tou_time_*`
refusal in the log for a full evening".

### Battery rate knobs (2026-11-06, twelfth session) — the pack's two rates are policy

Asked for HA values to set the battery's discharge rate, "and technically charge rate as well".
Before this the DP hardcoded one `BATTERY_MAX_KW = 10.24` for both directions, while the
inverter's own limit registers read **120 A** (≈6.14 kW) — invisible to the plan, which would
happily price a 10.2 kW pack flow the battery setting does not deliver (the BMS overrides
108/109 anyway; the knob is policy, not a register mirror).

- **Two directives**: `battery_discharge_kw` and `battery_charge_kw`, kW **DC**, 0.5–10.24,
  default 10.24. HA renders them as `Battery discharge limit` / `Battery charge limit` on the
  planner device (step 0.1); the `label` field is a new, additive part of the directive schema.
- **`Params` splits**: `battery_max_kw` became `battery_discharge_max_kw` (bounds `from_pack`
  and the salvage rate) and `battery_charge_max_kw` (bounds `pv_charge` and `room_left`). The
  grid charger's own 9.472 kW / 185 A stays a device fact — a charge rate above it simply never
  binds on an import.
- **Actuator follows**: `grid_charge_current` is clamped to the lower of the configured rate and
  185 A; `Desired::charge_limit_a` carries the binding ceiling so the log names it instead of
  always claiming 185 A.
- **Old files load unchanged**: both fields are `serde(default)` at 10.24, so the Pi's
  version-36 `directives.json` upgrades with no plan change.
- Tests: `a_lowered_charge_rate_clamps_the_current_register`,
  `a_charge_rate_above_the_registers_ceiling_still_writes_185_a`,
  `the_two_battery_rate_limits_are_directional`, `device_params_carry_the_battery_rate_limits`,
  plus the schema and legacy-load assertions.

`cargo test --all-targets` **187 passed / 0 failed / 3 ignored**, `python3 -m unittest` **14
passed**, clippy clean through the flake devshell (no new findings).

Still open: **not deployed**. After `just deploy` and an HA reload the two entities appear on
"Solar Bridge planner"; set them to 6.1 to line the plan up with the 120 A registers, or leave
them at 10.24 to keep pricing the pack's full 200 A.

### Phase 3a fix 4 (2026-11-08, thirteenth session) — a hold charges the pack again

Reported as "in selling first yesterday it still didn't charge battery first". The plant was
right about the manual and the manual was right about the plant: both the English and the
Chinese §5.7 say Selling First charges the battery before exporting, and the DP models a hold
that way (`next_energy`, step 2), but the **plant does not do it in `selling_first`**.

Measured 2026-11-07 (plan: one `Hold` 11:45 → 24:00, all six slots at target SOC 100 %, 0 W,
charge off; `work_mode` `selling_first`, `solar_sell` on, `max_sell_power` 12 000):

| 11-07 | pack | grid | PV | SOC |
| --- | --- | --- | --- | --- |
| 11:30 | −0.17 kW | −11.90 kW | 12.35 kW | 20 % |
| 12:15 | −0.29 kW | −11.98 kW | 12.58 kW | 21 % |

Day totals: PV 59.1 kWh, export 61.0 kWh, battery charged 7.3 kWh (all 18:00–21:00, from the
grid), discharged 5.7 kWh. The pack sat at 21 % behind a 100 % target while every kWh of PV
left. Across 11-07 00:00 → 11-08 17:00, charging > 1.5 kW happens only in `zero_export_load`
(3 153 samples) and discharging > 1.5 kW only in `selling_first` (639) — **the work mode is
the pack's direction valve**, and 2026-11-06's "holds run in `selling_first`" put the hold on
the wrong side of it.

- **`Desired` splits one flag into two**: `sell_from_pack` (`work_mode`: `selling_first` only
  for a sell) and `sell_surplus` (`solar_sell`: on for a sell and a hold, off for an import).
  A hold therefore runs `zero_export_load` with `solar_sell = 1` and `max_sell_power` at the
  interface rating: PV charges the pack, the surplus sells. Write order follows the same flag —
  the mode is written first when it is being disarmed, last when armed.
- **The hold target is the ceiling, not 100 %** (`block()`): `solve` clamps the measured
  energy into `[floor, ceiling]`, so a pack filled past 80 % is invisible to the planner and
  its energy is never scheduled. The 0 W discharge cap keeps the pack out either way.
- **Not changed, on purpose**: the Export branch still charges the pack first and reaches the
  target through it (a ~6 % round-trip haircut on midday sell blocks), Import still curtails
  its surplus, and there is still no curtail action for negative prices. Those are the next
  three items, not this fix.
- Tests: `a_hold_charges_to_the_ceiling_and_still_sells_the_surplus` (the regression that
  would have caught 11-07), `a_sell_arms_the_mode_last`,
  `a_hold_writes_the_discharge_cap_before_its_target_soc`, `a_buy_block_still_curtails_its_surplus`,
  and the midnight/mid-day hold tests moved to the ceiling.

`cargo test --all-targets` **188 passed / 0 failed / 3 ignored**, `python3 -m unittest` **14
passed**, clippy unchanged (three pre-existing lints), `nix build .#solar-bridge-arm` exit 0.

Still open: **not deployed**. On the first clear midday hold, watch that `battery_power` and
`grid_internal_power_total` are both negative at once (charge *and* export), that `work_mode`
reads `zero_export_load`, and that SOC stops at the ceiling. Second watch item: the device
charges at `min(battery_charge_kw, reg 108)` — today reg 108 sat at 90 A for hours (4.6 kW), so
a hold can fill slower than the DP prices until that register and the directive agree.

### Phase 3a state (2026-11-09, fourteenth session) — the plan gets a browser projection

Two board items, both pure Rust, neither deployed: **board-2ex** (the plan carries the curves it
was decided against) and **board-zpe** (one flat payload the wasm viewer can render without
parsing `Plan`).

- **`PlanStep` gained `price_sell`, `price_buy`, `pv_kw`** (board-2ex). `Slot` already held all
  four at solve time; copying them costs a measured 60.9 kB frame at 140 MTUs with every number
  at full 17-digit precision — under the 90 kB ceiling. `load_kw` stays out on purpose: it is
  the plant's own ~0.09 kW, a constant, never a decision input. HA reads only `action.kind/kw`
  and ignores unknown keys, so the wire stays compatible in both directions.
- **`src/view.rs` projects a plan onto one flat payload** (board-zpe): `steps[]` with the two
  price series, PV, signed metered `ac_kw`, `command_kw` as a marker, `soc_end_pct`, `net_czk`,
  a formatted `reason` plus `reason_kind`, and per-day totals split at Prague midnight.
  `ac_actual_kw`/`soc_actual_pct`/`adherence` are present but `null`/empty — they are the
  ledger's side (board-aru) and the shape is reserved so the viewer's contract does not change
  when it lands.
- **The metered-vs-command invariant is now enforced at the source**, not just in prose: bars
  are `ac_kwh / hours` (an 8.4 kW export command metered 7.94 kW; a 9.6 kW import metered
  8.84 kW), and `command_kw` exists only so a chart can annotate. `tests/view.rs` pins both.
- **`get_view{from,to}` over the existing WS**, both bounds optional (default: the plan's own
  horizon), answered with the window actually served. Longer than 60 days is clamped, never
  rejected; `to <= from` is an error frame. Answering also subscribes the connection to
  plan-change pushes — a **push per replan, opt-in**, so Home Assistant never receives a second
  copy of the plan it does not read. The MTU-close push in the board's design needs the ledger
  and lands with board-aru.
- **The contract is a file**, not a shared crate: `tests/view.rs` projects a fixture plan into
  `tests/fixtures/view.json` (regenerate with `UPDATE_VIEW_FIXTURE=1 cargo test --test view`)
  and fails if a field is renamed. The viewer's own test will parse that same file (board-b0o).
- **Not in this cut, on purpose**: no day-file history behind `get_view` (the bridge holds one
  plan; a 7-day window returns only the current horizon until board-aru), no static file
  serving for `/app` (board-b0o), no wasm packaging (board-fcg).

`cargo test --all-targets` **201 passed / 0 failed / 3 ignored**, `python3 -m unittest` **14
passed**, clippy unchanged (three pre-existing lints), `nix build .#solar-bridge-arm` exit 0.

### Phase 3a state (2026-11-09, fifteenth session) — the plan has a browser

board-b0o: a new workspace member `viewer/`, one codebase with two targets. `cargo run -p viewer`
opens a native window; `trunk build --release` produces `viewer/dist`, which **the bridge embeds
into its own binary** (`build.rs` → `include_bytes!`) and serves from memory at `/app/`. The
deployable artifact stays one file: a browser gets the wasm from the same origin that serves the
socket, so there is no CORS, no mixed content, and no way for the UI and the payload it parses to
be different versions.

- **Renderer: eframe 0.37 + egui_plot 0.38 + ewebsock 0.8, glow (WebGL2) on both targets.** Not
  wgpu: WebGPU still depends on browser flags on Linux Firefox, and this viewer has to open on
  the machine it is used from. The three crates' pins are current (checked 2026-11-09).
- **The root package stays the default member**, so `cargo build`, `cargo test` and the
  aarch64-musl derivation are unchanged; the viewer builds only with `-p viewer` (or trunk).
- **Five panels, linked by one x axis and one cursor**: sell/buy price lines, forecast PV area,
  metered AC bars (`ac_kw`) with the DP's command as points and the reason in the bar label,
  planned SOC (plus the measured line when the ledger exists), and the adherence strip, which
  reports "no ledger yet" rather than a flat zero that would read as perfect adherence.
- **The client repeats `hub.py`'s discipline**: a ping every 30 s, a reconnect after 90 s of
  utter silence, backoff 5 s → 60 s resetting on open, and `get_view` on every (re)connect. A
  bridge restart shows as "reconnecting" within seconds, not as a frozen chart.
- **Wire side**: `/app/{*path}` is answered out of the embedded table with the right content
  types (`application/wasm`), hashed assets cached `immutable` and the html `no-cache`; `/`
  redirects to `/app/`. The shell is **not** behind the token — only the data is, so a
  multi-megabyte wasm never carries `?token=` into a Referer or a proxy log. A checkout built
  without `viewer/dist` embeds a placeholder page that says to run `just web`, instead of
  failing the build or 404ing.
- **Deploy is one file again, and the bundle is built in Nix**: `packages.wasm` compiles the
  viewer for wasm32, runs `wasm-bindgen` and `wasm-opt -Oz` (4 524 727 B), and both binaries
  copy that `dist/` into `viewer/dist` in `preBuild` before cargo runs. Nothing is fetched at
  build time: the CLI comes from `pkgs.wasm-bindgen-cli_0_2_126`, and the viewer's
  `wasm-bindgen`/`futures`/`js-sys`/`web-sys` family is pinned to 0.2.126 to match it — the
  lock had resolved 0.2.130, which nixpkgs does not carry. The native binary went 12.25 MB →
  17.76 MB; `nix build .#default` and `.#solar-bridge-arm` both embed the same bundle, and the
  binary answers `/app/` 200, `viewer_bg.wasm` 200 `application/wasm` from memory.
- **Verified**: `cargo test --all-targets` **202 passed / 0 failed / 3 ignored**; `cargo test -p
  viewer` **11 passed**, including two headless frames of the whole window (with the pinned view
  and with none) so a plot item that panics on real data fails in CI rather than in a browser;
  `trunk build --release` green, **4.5 MB wasm + 84 KB js**; the real binary with `static_dir`
  pointing at the real dist answered `/app/` 200 (1 307 B html), the wasm 200 (4 565 429 B) and
  `/` 307 → `/app/`.
- **Devshell**: the native toolchain now carries `wasm32-unknown-unknown` and `trunk`;
  wasm-bindgen-cli is still downloaded by trunk at build time, which is board-fcg's job to pin.
- **Found while smoke-testing, not fixed**: `/state`, `/meta` and `/directives` answer **without
  the token**; only `/ws` checks it. Nothing in the HA integration uses those endpoints (the hub
  is WS-only), so they are debug surface — but they are open on `0.0.0.0:8300`.

### Phase 3a state (2026-11-09, seventeenth session) — a plan change is announced, not pushed

The transport correction after the fifteenth session: the viewer's data path is one mechanism
instead of two. Until now `StateActor::push_view` projected the plan **once per plan change** with
the default window and cloned the frame to every watcher. That was only sound while every watcher
wanted the same window; a viewer asking for a week would have had its chart reset to the 35 h
horizon on every replan, silently, once a minute.

- **`ServerMsg::PlanChanged { computed_at }` replaces the pushed `View`.** It carries no payload:
  the client re-requests `get_view` with the window it is actually showing. `View` is now always a
  reply to a `get_view` and its `id` is required (`Option` was only ever `None` on the push).
  A withdrawal still notifies (`computed_at: null`), so a viewer clears instead of drawing the
  plan it had a minute ago.
- **Window ownership is explicit and tested.** The request decides the window; the notice only
  says when to ask again. `WatchPlan` (was `WatchView`) still gates the notice to connections that
  have asked at least once, so Home Assistant never receives it — pinned by
  `a_connection_that_never_asked_is_never_sent_a_plan_change_notice`.
- **The catch-up path repairs notices too.** A watcher that fell behind gets `Plan` and now also
  `PlanChanged` at the `lagging` → `live` transition; otherwise it would sit one replan stale.
- **Client side (`viewer/src/link.rs`)**: the window lives on the client, one request is in flight
  at a time, a notice arriving mid-flight is coalesced (`dirty`) and re-requested on the reply, and
  a notice whose `computed_at` the client is already showing costs no round trip. Request ids are
  now a counter (`v0`, `v1`, …) rather than a constant, so a stale reply is visible in a log.
- **Verified**: root suite **205 passed / 0 failed / 3 ignored** (`tests/server.rs` 9/9, including
  the rewritten `get_view_answers_flat_and_a_replan_only_announces_itself`), viewer **12 passed**
  (new `a_plan_change_notice_carries_no_view`), `cargo clippy --all-targets` clean under the flake
  devshell, `cargo check -p viewer --target wasm32-unknown-unknown` green, `nix build .#wasm` green,
  and `viewer/dist` refreshed from that build so a local `cargo run` serves the current bundle.
- **Still open**: `/state`, `/meta` and `/directives` answer without the token (fifteenth session
  note); the ledger (`board-aru`) is what will make `get_view` answer anything older than the
  current horizon.

### Phase 3a state (2026-11-09, nineteenth session) — the ledger, and the meter nobody had checked

Three cuts: **board-3dx** (which register is the meter), **board-0os** (the day-file store) and
**board-aru** (the per-MTU ledger), plus the view merge that makes the browser show it.

- **The AC meter is register 607, not 619 — measured, not assumed.** `grid_power_total` (619) is
  annotated "import positive, VERIFY" and is the name a reader would reach for. Against
  2026-11-07, the clearest export day on record (9.4–12.1 kW out of the inverter), **607 read
  −9 379 … −12 109 W while 619 read 0 … 12 W for the whole of 2026-11-06…09**. 619 is not wired
  to the export on this install. A ledger integrating it would have written a plausible-looking
  zero for every MTU — the failure mode board-3dx existed to prevent. Both registers now carry
  the measurement in `maps/sun_3ph_hybrid.toml`, and `telemetry::MeteredSignals::ac_kw()` is the
  single place the sign flips to the plan's export-positive convention. 619 cannot stand in: a
  frame without 607 is an error, not a zero (`grid_power_total_cannot_stand_in_for_the_meter`).
- **`StoreActor` owns every history file.** One `{YYYY-MM-DD}.jsonl` per Prague day under
  `history_dir` (config, default `history`, i.e. `~/solar-bridge/history` in the unit). Rows
  buffer in memory and flush on a 30-minute ticker, on day rotation, on a 64 KiB batch, and on
  the graceful shutdown path — one `write_all` + one `sync_data` per flush, never per row. The
  buffer is a durability policy, not an SD-wear fix: 96 rows/day ≈ 25 KB/day is nothing next to
  the persistent journald. A crash can leave a torn last line; `read_range` drops it, so no
  reader ever sees half a row. Retention deletes whole day files older than 60 days at startup
  and on rotation. Reads go through the same actor, so `LedgerActor` holds no `Path`.
- **`LedgerActor` subscribes to the state fan-out like any socket.** No change to the bus or the
  planner: it receives `State` + `Plan` frames, extracts `MeteredSignals`, and integrates the
  meter by trapezoid over the 5 s polls. At each MTU boundary it closes a row with the plan
  **snapshot taken when the MTU opened** (`computed_at` stored beside it) and the measured
  energy, and hands it to the store. `link_ok = false` frames are skipped — billing stale values
  would invent energy. A restart mid-MTU drops that MTU's row on purpose: a half-integrated row
  would look like a plant that missed its target. A sample that lands after the boundary closes
  the MTU at the boundary, so the overshoot is never billed to the wrong quarter hour.
- **`View::of_plan` now takes the rows.** For each step inside the window it fills
  `ac_actual_kw` / `soc_actual_pct`; the window's closed MTUs become `adherence[]`
  (`planned_kw`, `actual_kw`, `delta_kw`), with the plan side taken from the row itself when the
  MTU is older than the current plan. `get_view` resolves the window once and passes it to both
  the ledger read and the projection, so they cannot disagree. A new optional `history` seconds
  field on `get_view` lets the browser ask for "a week back plus your horizon" without trusting
  its own clock; the viewer sends 604 800.
- **Verified**: `cargo test --all-targets` **219 passed / 0 failed / 3 ignored** (new:
  `tests/ledger.rs` 3, `store` 4, `telemetry` 4, the view merge and the regenerated
  `tests/fixtures/view.json` with two closed MTUs); `cargo test -p viewer` **13 passed**; clippy
  clean under the flake devshell.
- **Not deployed, and nothing to see yet**: the Pi still runs the pre-ledger binary, so the
  viewer's adherence strip says "no ledger yet" until the first deploy closes an MTU.

### Phase 3a state (2026-11-09, nineteenth session, second cut) — the calendar prints the meter

board-vht, the last surface still showing the ladder rung: `plan_view.Segment.summary` said
`Import 9.6 kW` while the same run's own `ac_kwh` priced 8.84 kW, reg 607 read 8.32 kW and the
pack took 7.77 kW (2026-11-08 23:15). The summary now prints `ac_kwh / hours` — the metered
power — and the description adds `commanded 9.6 kW` only when the command and the meter differ
by more than 0.05 kW, so the gap is explained rather than hidden. Holds keep reading `Hold`;
a hold that sells still reads its surplus in the description. Pinned by two new cases in
`tests/test_plan_view.py` (an import 9.6 → 8.8 kW, an export 8.4 → 7.9 kW); the legacy-payload
test still falls back to the command when `ac_kwh` is absent. `python3 -m unittest` 15 passed.

### Phase 3a state (2026-11-09, twentieth session) — Grafana is the surface, the bridge only feeds it

The viewer question was re-opened from the other end: *should this exist at all?* It should not.
The fleet already runs the machinery, and the plant's data is already in it — so the custom
history viewer proposed the same day was deleted before it was written.

- **What already exists (measured, not assumed).** HA's `prometheus:` integration is enabled and
  nina scrapes `192.168.1.187:8123/api/prometheus` every 1 min. Thanos ships those blocks to
  Garage S3 and retains **raw/5m/1h for 5 years**. `homeassistant_sensor_energy_kwh{entity=
  "sensor.deye_…pv_energy_total"}` queried through Thanos returns **41 continuous daily points,
  2026-09-29 → 2026-11-09**, 78.8 → 1112.2 kWh. Every odometer, SOC, power and temperature is
  already a series there.
- **The three things the stack could not see** are the ones only the bridge knows: the price the
  plan is priced with, the PV belief it acted on, and its own command. Hence `GET /metrics`
  (`src/metrics.rs`): six odometer counters passed through unchanged, gauges for power/SOC/
  temperatures, `solar_price_buy_czk_per_kwh` / `_sell_` as MTU step functions,
  `solar_forecast_pv_kw`, `solar_plan_power_kw`, `solar_plan_net_czk_horizon`,
  `solar_forecast_pv_kwh_remaining_today`, and quality gauges (`solar_bridge_up`,
  `solar_link_ok`, `solar_state_age_seconds`). **A missing value emits no metric, never a zero** —
  the register-619 lesson.
- **The plan is a view, not a record.** No time-series store can hold a mutable future timeline:
  a re-write of a future timestamp is an overwrite an append-only store refuses, and a store that
  accepts it only lets the newest writer win over the plan that was actually in force. So the
  horizon is served: `GET /plan.json` returns the same flat projection `get_view` does (from/to/
  history params), for Grafana's Infinity datasource. Forecast *history* stays Prometheus-shaped
  because the belief is recorded at issue time, not as a future timeline.
- **`Action::kind` / `Action::signed_kw`** now exist on the type; the plan projection and the
  ledger had their own copies of that `match` and one more was about to appear in the metrics.
- **Verified**: `cargo test --all-targets` **231 passed / 0 failed / 3 ignored** (new:
  `metrics` 11 unit tests pinning the exposition line by line, and
  `metrics_and_plan_json_are_views_of_the_same_state` end-to-end over TCP); clippy clean apart
  from the four pre-existing lints. `monitoring/` carried the scrape module, the recording rules
  (6, validated with `yq`) and two Grafana dashboards as JSON.
- **Not built, on purpose**: dashboards are starting points and were not imported anywhere; the
  Infinity panel is documented as a target block in the monitoring README rather than shipped
  as a dashboard, because the plugin's target schema moves between versions. The egui viewer is
  **frozen, not yet deleted** — it is still the only surface showing the horizon until the
  Infinity panel exists.
- **Still open**: `/state`, `/meta`, `/directives` and now `/metrics`, `/plan.json` answer without
  the token (the fifteenth session's note, unchanged). The ledger was deleted in the twenty-first
  session, so the changes that design note proposed are moot.

### Phase 3a state (2026-11-09, twenty-first session) — the ledger is deleted

The ledger existed to answer "what was planned vs what the meter did, per MTU". Once Prometheus
was shown to hold every odometer with five-year retention, it was a second record of the same
energy, with its own retention policy, its own actor and its own sign flip. Owner's call: remove
it. Removed:

- `src/ledger.rs`, `src/store.rs` (its only producer), `tests/ledger.rs`, the `StoreActor` /
  `LedgerActor` wiring in `main.rs`, the flush-on-shutdown, and `Config::history_dir`.
- `telemetry::MeteredSignals` — the AC-meter extraction existed for the ledger and nothing else;
  the 607-vs-619 measurement stays in the register map, in `/metrics`' help text and in this
  journal.
- The measured half of the plan projection: `View::of_plan` lost its `rows` parameter, and
  `adherence[]`, `ac_actual_kw`, `soc_actual_pct` are gone from the payload. The projection is
  **the plan alone** — a mutable future that no time-series store holds — and everything that
  already happened is read from Prometheus.
- The frozen wasm viewer lost its adherence strip and its measured SOC line to match (13 tests
  still pass, both native and wasm targets).

**What is lost on purpose:** per-MTU intent — what the plan commanded for a closed quarter hour
and why — is no longer recorded anywhere machine-readable. Grafana shows what happened,
`/plan.json` what is about to happen, and a decision older than the current plan survives only in
the journal. That is an accepted trade for deleting a second energy record.

**Also on 2026-11-09**: `GET /metrics` (Prometheus exposition: odometer counters, power/SOC/
temperature gauges, the MTU price step functions, the forecast belief the planner acted on, the
plan's command and quality gauges) and `GET /plan.json` (the flat horizon for Grafana's Infinity
datasource).

**Verified**: `cargo test --all-targets` **217 passed / 0 failed / 3 ignored**, `cargo test -p
viewer` 13, `cargo check -p viewer --target wasm32-unknown-unknown` green, `python3 -m unittest`
15, clippy unchanged (four pre-existing lints), and `nix build .#solar-bridge-arm` exit 0 from a
git-tracked copy. **Not deployed**: the Pi still runs the ledger binary; its
`~/solar-bridge/history/` directory is now orphaned and can be removed by hand.

### Phase 3a state (2026-11-09, twenty-second session) — the viewer is deleted

After the ledger went, the viewer was the only thing left holding a copy of the plan projection
for a UI nobody needed: Grafana draws the history, and `/plan.json` is the horizon. Deleted with
everything that existed to serve it:

- `viewer/` (the eframe/egui crate, its wasm target and the `index.html` shell), `build.rs` and
  `src/assets.rs` — the binary no longer embeds a UI, so there is no `/app` route, no static
  asset table, and no `trunk` in the devshell.
- The websocket projection path that only the browser used: `ClientMsg::GetView`,
  `ServerMsg::View`, `ServerMsg::PlanChanged`, `state::WatchPlan`, the per-connection
  `watches_plan` flag and the catch-up notice. `ServerMsg::Plan` remains — Home Assistant reads
  it — and `/plan.json` (HTTP) serves the flat projection for Grafana.
- Workspace plumbing: the viewer was the workspace's only member, so `[workspace]` is gone and
  the root package stands alone; `flake.nix` lost `packages.wasm`, the `wasm-bindgen-cli_0_2_126`
  pin, the `embedViewer` preBuild and the wasm32 target; `just web` / `just web-nix` are gone.
- Three tests went with it (the `/app` shell, the get_view round trip, the never-asked notice);
  the `/plan.json` + `/metrics` end-to-end test stays and now asserts the payload carries no
  measured half at all.

**Contract now**: `/metrics` for what happened (scraped to Prometheus), `/plan.json` for what is
about to happen (Grafana Infinity), `/ws` for Home Assistant. Nothing else in the binary renders
anything.

**Verified**: `cargo test --all-targets` **211 passed / 0 failed / 3 ignored**, `python3 -m
unittest` 15, clippy unchanged (four pre-existing lints), `nix eval` of both packages green, and
`nix build .#solar-bridge-arm .#default` exit 0 from a git-tracked copy. **Not deployed**.

### Phase 3a state (2026-11-09, twenty-third session) — dashboards move to the dotfiles, repo cleaned

The monitoring configuration now lives where the stack's configuration lives, and the repo keeps
only the controller.

- **`~/.dotfiles/nina/solar.nix`** (imported by `nina/configuration.nix`) wires the read side:
  the `solar` scrape job (`100.64.0.9:8300/metrics`, 15 s, 10 s timeout), the six recording rules
  in `nina/solar/solar.rules.yml`, and Grafana dashboard provisioning from
  `nina/solar/dashboards/` — folder `Solar`, `allowUiUpdates = false`, `disableDeletion = true`,
  60 s reload. Verified by evaluating the NixOS config from a git-tracked copy: the job list now
  starts with `solar`, the rules path resolves to a store copy, and the provider's `options.path`
  points at the dashboards directory.
- **Dashboards are provisioned files, not UI state.** Both carry a description saying the
  datasource must be Thanos, not the 14-day local Prometheus; the datasource variable no longer
  guesses a name.
- **Repo cleanup** (owner's call — "lots of things here that shouldn't be"): deleted `design/`,
  `monitoring/` (moved), the raw mode dumps `chg.txt` / `dischg.txt`, and the vestigial Python
  scaffold (`pyproject.toml` with a non-existent entry point, `uv.lock`, `.python-version`,
  `.venv`, `.ruff_cache`) — the HA component is tested with plain `unittest` and needs none of
  it. Local artifacts (`.direnv`, `__pycache__`, the `result` symlink) removed; `target/` kept as
  the build cache.
- **The suite is unchanged**: `cargo test --all-targets` **211 passed / 0 failed / 3 ignored**,
  `python3 -m unittest` 15.

### Phase 3b state (2026-11-09, twenty-fourth session) — the plan becomes visible, and gets a history

Deployed and asked for what was promised but never built: the horizon was served at `/plan.json`
and nothing read it, and the plan had no history beyond three gauges. Both are now real.

**Seeing the plan.** Grafana had zero provisioned datasources and no plugins, so no panel could
have read the JSON. `nina/solar.nix` now declares `services.grafana.declarativePlugins` (Infinity
4.1.0 from the pinned nixpkgs) and provisions a datasource with `uid = "solar-plan"` at the
bridge — the `uid` is what makes the panel portable, because `${ds}` is a Prometheus selector and
cannot reach a JSON endpoint. The `Solar — now` dashboard gained a ten-column table over
`/plan.json` (start, action, commanded kW, metered kW, PV, both prices, SOC at MTU end, net CZK,
and the reason in words).

`steps[].at` was added to the projection (`2026-11-09T20:05:00+01:00`) because a JSON datasource
cannot type an epoch column as time without the caller guessing the unit, and a human reading
`/plan.json` should not convert 1 792 000 000 in their head. `start` is still there for arithmetic.

**History.** A mutable future timeline cannot be a series, so the plan's *shape* stays a document.
What a series can hold is the aggregate belief, recorded per scrape: four label-free gauges —
`solar_plan_expected_{net_czk,export_kwh,import_kwh}_rest_of_day` and
`solar_plan_expected_soc_end_of_day_pct`. Read forwards they say what the plan still expects of
the day; read across scrapes they are the revision history of that belief, and at midnight the
last value is the day's forecast to compare with what the rules recorded. Cardinality is fixed at
four: one series per future MTU would be 96 a day, unbounded, for a question nobody asks.

Panels: `Committed vs delivered, last 6 h` (the commanded rung as a step function against
`-solar_grid_power_w`, sign flipped because the plan is export-positive and register 607 is not),
four `Expected …` stats, and on `Solar — history` "How the day's expectation moved", plus
"Plan vs delivered export" and "Plan vs earned" over rolling 24 h windows.

**Verified**: `cargo test --all-targets` **213 passed / 0 failed / 3 ignored** (two new metrics
tests, the view fixture regenerated for `at`), clippy unchanged (four pre-existing lints), and the
NixOS config evaluates from a git-tracked copy with the plugin, the datasource `uid`, and the
dashboards path resolving. Every `/plan.json` column selector was checked against a live response
— only `at` is missing until the bridge is redeployed. **Not deployed.**

### Phase 3c (2026-11-09) — the datasource variable was the trap

Deployed, and the plan was still "nowhere". Grafana's own logs say otherwise and say where it
broke: the browser ran the plan panel successfully twice (`url=http://100.64.0.9:8300/plan.json`,
`root_selector=steps`, `status=ok`), and twice sent a *blank* Infinity query (`url=` empty,
`root_selector=` empty) which fell back to the datasource's base URL, asked the bridge for `/`,
and got a 404 — `status code : 404 Not Found`.

The real defect was the dashboard's `Data source` variable, filtered to `query: "prometheus"`.
It cannot list the Infinity datasource (so it "cannot be selected"), and with `current: {}` it
resolves to the *default* datasource, which on nina is `Prometheus` at `192.168.1.100:9090` —
14 days — not `thanos` at `127.0.0.1:12902`. Every money panel was pointed at the store the
dashboard description warns about, and would have truncated silently after two weeks.

Fixed by removing the variable and pinning every panel to a uid, and by provisioning both
datasources so those uids are contracts rather than whatever the UI happened to create:

- `thanos`, uid `eehgs90hmn7k0d`, `http://127.0.0.1:12902` (provisioned now, so read-only in the
  UI — edits go through Nix);
- `solar-plan`, uid `solar-plan`, the bridge.

Evidence that the pinning is to the right store: for 2026-10-20, `:12902` returns 25 points of
the PV odometer and `192.168.1.100:9090` returns none.

### Phase 3d (2026-11-09) — the horizon is a graph, not a table

The table was the wrong shape for it. `/plan.json` now renders as three stepped time series on
`Solar — now`, each an Infinity query with `format = timeseries` and `start` typed
`timestamp_epoch_s` (Infinity turns that into a Grafana time field; verified through
`/api/ds/query`, 114 rows per frame, `Time` + numeric fields):

- **what it commands and what it prices** — `command_kw` against `ac_kw`, the gap being the
  plant's own round trip (8.4 kW commanded, 7.9 kW metered on an export on 2026-11-08);
- **the prices it is acting on** — `price_sell` / `price_buy`;
- **where it expects the battery to be** — `soc_end_pct`.

All three use `lineInterpolation: stepAfter`. An MTU is piecewise constant, so a linear segment
would draw a ramp the inverter never performs; the dashed line distinguishes the command from the
costed power. Window is `now-6h → now+24h`; the horizon is ~35 h, so its tail is clipped by the
view, not by the query.

### Tariff (2026-11-10) — the spot price is quoted without VAT

Reported as "buy price should also include VAT pricing. Probably only for the spot prices
themselves, distribution already has it in, and the sellers fee presumably too."

Correct, and the miss was one term. `assemble` built the buy side from
`PricePoint::czk_per_kwh()` — `eur_per_mwh × eur_rate / 1000`, OTE's **net** day-ahead quote —
and added the two charges without ever applying the tax to the commodity. Every import was
therefore priced 21 % of the spot too cheap (1.31 CZK/kWh at a 6.25 spot), which is enough to
shift the import gate and the grid-arbitrage decision.

The rule now (CZK/kWh):

```
price_buy  = spot × (1 + buy_vat_pct/100) + buy_distribution_czk + buy_seller_fee_czk
           = spot × 1.21 + 2.515 + 0.3
price_sell = spot − sell_fee_czk            (unchanged)
```

The multiplier sits on the spot term **alone**: the ceník's distribution and supplier fee are
final, VAT-inclusive numbers, so a factor over the whole sum would double-tax them. The sell
side keeps no VAT term on purpose — a household's export revenue is not a taxable supply, so the
same spot is worth `spot` when exported and `spot × 1.21` when imported. `TerminalValue` is
sell-side and stays untouched.

`buy_vat_pct` is a **directive** (default **21.0**, `%`, step 0.1, range 0–100 by the `Percent`
newtype), because the rate is set by law, not by the build. `serde(default)` so the Pi's live
`directives.json`, which has no such key, loads at 21 rather than at 0 — a missing tax is the
exact bug this fixes, and the migration test pins it. The HA integration generates the number
entity from `meta.directives` with no Python change.

Where it lands: `HorizonParams.buy_vat_pct` → `assemble` (one expression), `actor::horizon_params`
maps the directive through, `Slot`/`PlanStep`/`metrics` doc strings corrected, and
`examples/solve_bench.rs` prices its synthetic horizon the same way. Nothing else reads spot.

Consequence worth recording: **the buy−sell gap is no longer constant.** It was 3.315 CZK/kWh
(2.515 + 0.3 + 0.5); it is now `0.21 × spot + 3.315` — 4.6275 at a 6.25 spot, 5.415 at 10. So
grid-charging to re-sell needs a wider peak-to-trough spread the higher the cheap hour sits:
with η ≈ 0.92, buying at 2.00 and selling later turns a profit only above
`0.5 + (1.21 × 2.00 + 2.815)/0.92 ≈ 6.19` CZK/kWh (spread ≈ 4.19, was ≈ 3.73). The DP already
prices this exactly; the number is here so the next person does not re-derive it from the old
constant. A deep negative spot is *more* attractive now, in both directions: the credit grows by
21 % too, which is what the invoice does.

Tests: `vat_moves_the_spot_term_only_never_the_charges` pins the 21 %-of-spot delta and the
0 %-VAT baseline; `sell_is_spot_minus_the_fee_and_buy_is_spot_times_vat_plus_the_charges`,
`buy_price_tracks_the_spot_instead_of_being_a_constant_tariff` and
`a_negative_spot_can_make_buying_cheaper_than_nothing` carry the new arithmetic (6.25 spot →
10.3625 buy; 7.5 spread → 9.075 on the buy side, 7.5 on the sell side). `tests/directives.rs`
pins the 21.0 default, the range rejection, the legacy-file default and the frozen schema entry.

`cargo test` **214 passed / 0 failed / 3 ignored** (98 lib + 116 integration), `cargo fmt`
clean, and clippy reports only the three warnings that predate the change.

**Deployed and mirrored into HA the same afternoon.** The owner put the binary on the Pi at
16:10 (binary mtime 16:10:02, unit restarted 16:10:03; `directives.json` v83 — and it still has
no `buy_vat_pct` key, so the live process is running on the 21.0 `serde` default, which is the
migration path this section pins). The `cz_energy_spot_prices` entry's buy template was then
changed from `value + distribution + fee` to:

```jinja
{{ value * (1 + (states('number.solar_bridge_planner_buy_vat_pct') | float(21)) / 100)
        + (states('number.solar_bridge_planner_buy_distribution_czk') | float(2.515))
        + (states('number.solar_bridge_planner_buy_seller_fee_czk') | float(0.3)) }}
```

The `float(21)` fallback is the bridge-down literal, as with the other two knobs; it also made
the template correct before the new directive entity could be read. The sell template is
unchanged. Verified on the 16:15 MTU: spot **11.7906** → bridge `price_buy` **17.082**, HA
`sensor.current_buy_electricity_price_15min` **17.0816** (the bridge rounds to 3 dp, HA to 4);
sell 11.491 vs 11.4906. And the whole published curve follows, not just *now*: 2026-11-11
00:00 spot 5.4968 → 9.4661, 06:00 spot 4.538 → 8.306.

Two things left standalone:

- `buy_seller_fee_czk` stays 0.3 on the owner's reading that the ceník's 300 CZK/MWh is
  VAT-inclusive. The supplier research digest quotes per-MWh fees *excl.* VAT, so if the
  invoice taxes that fee too, the knob is 0.363 and no code changes.
- Unrelated to VAT but read off the live file while checking: **`sell_fee_czk` is 0.3 on the
  Pi**, not the 0.5 this record keeps calling "settled" — HA agrees, so both sides are
  consistent, but the plan's arbitrage arithmetic above assumes 0.5 and is therefore
  conservative by 0.2 CZK/kWh. Worth deciding whether 0.3 or 0.5 is the real fee.

### 2026-12-03 — EDC sharing: a price transform, a static house table, and the bound

Sharing is in the objective. It is not an action and adds no state: EDC allocates
`min(key · export, house import)` per 15-minute bucket automatically, so the planner cannot
choose the market over the house. What changed is what an exported kWh is worth.

**One revenue function, three uses.** `export_revenue` (`src/planner.rs`) prices the
allocated kWh at the household's avoided energy component and the excess at `spot − fee`;
`money()` is the only caller that also bills imports and curtailment. The terminal row uses
`terminal_price` = `min(share value, measured terminal)` while sharing is on, which is the
conservative, forecast-free bound: any stored kWh can be absorbed by the house, so holding
for a market peak and buying to sell at one are unattractive without a separate buy gate.
The gate falls out of the value table's argmax. The curtailment shadow price stays
market-priced: a curtailed kWh is a surplus kWh, so its marginal sale sits beyond the
house's appetite. `PriceAboveStoredValue` now carries `export_price`, the blended price the
sale actually earned, not the market price the settlement would not pay.

**The house input is a profile of the current days, not a feed.** `model/house/fit.py` fits
one 96-slot row of mean kW from the flat's main meter through Thanos over the last 14 Prague
dates (the length of the sharing test): 1 338 fifteen-minute samples, 2026-11-20 to
2026-12-03, giving 56.5 kWh/day with the busiest slot 4.7 kW at 19:30. A year of
history would blur in last winter's third boiler stage and a mild October, neither of which is
the load the plan is about to share against. No heating flag either: it would be a second
thing to remember for a two-week window, and next year the test is not planned to run. The
result is `maps/house_profile.json`, embedded with `include_str!` like the register map and
looked up by Prague wall clock, so a DST day is 92 or 100 slots and the lookup follows the
clock. `HorizonActor` owns the profile and `assemble` fills `Slot.home_kw` per MTU.

Why not the two-stage forecast: in the Nov 2026 out-of-sample fold the static heating profile
beat it on the metric the invoice follows (monthly sharing A +2 % against +5 %, daily A 0.686
against 0.753 kWh). The model's edge is cold-snap days, and sharing is off in the winter when
those matter. The trailing profile is the route; the forecast is parked until sharing becomes
a summer arrangement, and `model/house/fit.py` is how it would be revisited.

**Policy.** Three directives: `sharing_enabled` (default **off**, the winter regime),
`share_value_czk` (3.59 since 2026-12-04, originally 0.4: the household's avoided energy
component is ~4 CZK/kWh, the earlier 0.4 came from a wrong distribution split; tariff-
dependent, one-line edit) and `share_key_pct` (100 for the 1→1 group). `share_value_czk` is deliberately not the
agreed transfer price: both meters are the same owner, so the transfer cancels and only the
avoided cost moves.

**Surfaces.** `PlanStep` gains `home_kw` and `shared_kwh`, `ViewStep`/`DayTotals` the same, so
a plan frame explains why an export earned less than spot. `/metrics` gains
`solar_plan_home_kw`, `solar_plan_shared_kwh` and
`solar_plan_expected_shared_kwh_rest_of_day`. The HA plan sensor exposes
`expected_shared_kwh` only when it is non-zero, so a sharing-off plan is unchanged.

**Build trap, fixed.** The flake's `sourceFilter` kept only `maps/*.toml`; the arm build failed
with `file not found for module house` and, once the module was snapshotted, would have failed
on the JSON. `maps/*.json` is now in the filter, and `nix build .#solar-bridge-arm` exits 0.

`cargo test` **249 passed / 0 failed / 3 ignored** (133 lib, 116 integration), `python3 -m
unittest` 15 passed, clippy clean on the touched files. New tests: the revenue split at and
below the cap, a key below 100 %, sharing off equals market pricing, the terminal bound, a
two-hour case where sharing moves the sale out of the house's absorbing hour, no shared sale
beating the market, and a zero key rejected.

**What is left for the 14-day test.** Deploy, set `sharing_enabled`, and compare the plan's
expected allocation with the EDC settlement per day (not per MTU: rule phase offset). The Grafana export-money rule still
prices every kWh at výkup and overstates the shared part (`board-5fo`, sharing-adjusted rule
or a labelled variant). The `share_value_czk` composition is accepted as-is; the first
vyhodnocení only has to confirm that `A = min(D, I)` lands in practice.

## Inverter sleep (2026-12-09)

**D1. A sleep is a DP action, not a post-processing rule.** `Action::Off`, one more level in
the same ladder loop, no dwell state. A dark MTU is not automatically a sleep: a negative buy
price pays the plant to import, and a marginal PV forecast can be worth more than the standby.
The plan's net also has to carry the saving, or the ledger books it as forecast error. The
leeway lives in the actuator (D3), where the wake latency is known.

**D2. The model underneath it was wrong in the same place, and is fixed.** Measured 2026-12-06
over six nights (registers 607 and 590, cross-checked by the 8-hour counters): awake, a hold
imports **76 W** and takes **55 W** out of the pack; asleep (2026-11-27/28, 16.7 h) the meter
reads 0 W and the pack 22 W. Before this the plant was one `load_kw = 0.117 kW` constant at
`price_buy`, and the transition served the site load **from the pack** on an `Idle` — so a night
was planned as free and battery-fed while the plant was paying for it and holding the pack.
Three changes: `Slot::load_kw` is the meter's 0.076; `Params::pack_idle_kw` is the DC side,
0.055, taken whatever the action does; and a hold or a buy imports the load while only a sale
draws it from the pack. The night now costs what it costs, and the planned SOC falls by 55 W,
not 131 W.

The off window itself: every register answered while dark (SOC 20 %, pack 21–23 W, PV 0, load
port 0) and `solar_state_age_seconds` stayed at 3 s, so the bus and the switch are usable from
the loop. SOC did not move across 16.7 h while the discharge counter moved 0.3 kWh; frozen or
BMS-rounded, the whole error is under one 0.32 kWh energy level. Wake measured 2026-11-28:
PV 0 W at 08:57, 95 W at 08:58 — minutes, which is why the lead is ten of them.

**D3. The leeway is monotone toward ON.** `standby_wake_lead_s` (600) switches the unit on into
a hold before the first awake MTU, and nothing is armed on that tick. A sleep shorter than
`standby_min_off_min` (30) is run as a hold, decided only at the start of a run: the plan does
not carry the past, so `asleep` forbids cutting a run the plant is already inside. A missed lead
— a restart, a late plan change, a hand on the switch — wakes into a hold and arms the plan on
the next tick, one minute late rather than arming a booting inverter. The trim's worst-case
error is 0.2 CZK per run, which is why it is not in the solver.

**D4. The switch ordering mirrors the mode's.** On **first** (booting while the schedule is
written), off **last** (dark already disarmed). `disarm_globals` carries on first, so every
fail-closed path — refused write, planner off, disarm, shutdown, stale plan, `standby_enabled`
switched off — is also a wake. A sleep writes `max_sell_power = 0` and `solar_sell = 0`, so a
wake that outlives the controller finds a hold and not a live export cap.

**D5. PV veto and governor.** Measured PV above 200 W vetoes a planned sleep: the unit cannot
see its own array while dark, and an under-forecast morning is exactly the case the planner
cannot observe. The governor's spill no longer overrides a sleep at the ceiling — a sleep cannot
charge the pack, so there is nothing for the spill to stop.

**D6. Directives.** `standby_enabled` (default **off**, and the same switch that offers `Off` to
the solver: a plan may not command a sleep the actuator is told to refuse),
`standby_min_off_min` 30, `standby_wake_lead_s` 600.

**Worth.** 0.076 kW of import plus 0.033 kW of pack, about 0.76 CZK/h at a 7 CZK/kWh night
import — 6–9 CZK a dark night, order 1000 CZK a year. The source of the standby is not a
separate decision: a hold runs on the grid, a sell out of the pack, and the action already
picks one; the model states that, it does not choose it.

**Still needs the plant.** (a) Does the backup port drop on a sleep and is anything on it —
2026-11-27 drew 22 W for 16.7 h, so probably empty; (b) does a stale `selling_first` survive a
sleep and dump on wake (the 9.5 kW landmine); (c) does `80 = 0` hold over 48 h. Deployment is a
separate go, and `standby_enabled` stays off until the watchdog (`board-ztl`) exists: a hung
controller is the one failure the plant cannot recover from by itself.

`cargo test` **263 passed / 0 failed / 3 ignored** (145 lib, 118 integration), Python 15 passed,
clippy clean on the touched files. New tests: the dark night sleeps and saves the import it
stops paying; a sale keeps it awake; forecast PV keeps it awake; the sleep writes the switch
last and disarmed; the wake lead, the trim, the missed lead and the mid-run no-wake; the
governor allows a sleep at the ceiling; the wire tag `off` and its `sleep` reason; the directive
gate that offers `Off` only when the operator does; the HA "Sleep" wording.
