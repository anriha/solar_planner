//! Price-driven dispatch planner for the offsite PV + battery plant.
//!
//! # Contract
//!
//! [`solve`] is a pure function: horizon, prices, forecasts, params and the measured
//! battery energy in, a [`Plan`] out. It performs no I/O, keeps no state between
//! calls, and never touches the Modbus bus — `BusActor` stays the only writer.
//!
//! # Horizon
//!
//! The horizon is the list of *published* market time units (MTUs), from now to the
//! end of the available spot prices: today's remaining MTUs, plus tomorrow's once OTE
//! publishes them (~13:10 Prague). Never assume 24 h per day or 96 MTUs per day —
//! both the publication edge and DST break that assumption.
//!
//! # Method
//!
//! Dynamic programming over a discretized battery-energy grid. `V_t(E)` is the best
//! revenue obtainable over MTUs `t..T` given energy `E` at the start of `t`:
//!
//! ```text
//! V_T(E) = terminal value
//! V_t(E) = max over actions a: revenue_t(a) + V_{t+1}(E'(E, a))
//! ```
//!
//! The plan is the forward argmax walk from the measured energy. The marginal value of
//! a stored kWh at MTU `t` is `V_{t+1}(E + dE) - V_{t+1}(E)`, which is what turns a
//! plan step into an explanation: "selling at 7.9 beats 6.4 of stored value".
//!
//! # Units
//!
//! Power in kW, energy in kWh, price in CZK/kWh, MTU length in hours. SOC is carried
//! as energy in kWh (`soc = energy / params.capacity_kwh`); efficiencies are one-way
//! factors in `(0, 1]` that depend on the power at which the conversion happens.

use std::marker::PhantomData;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use thiserror::Error;

use crate::units::{AcKw, AcKwh, Czk, CzkPerKwh, DcKw, DcKwh, Hours, Quantity};

pub mod actor;
pub mod actuator;
pub mod duty;
pub mod forecast;
pub mod governor;
pub mod horizon;
pub mod price;
pub mod reserve;

/// The pack's nameplate capacity: reg 102 = 628 Ah at ~51.2 V.
///
/// A **device** fact, not policy: it changes when the hardware does. It lives here rather
/// than in [`actor`] because the browser view needs the same number to turn the plan's
/// energy into a SOC percentage, and a second copy of a nameplate in a projection is how
/// two surfaces start disagreeing about the pack.
pub const CAPACITY_KWH: f64 = 32.0;

/// One market time unit. `start` is unix seconds, `hours` is its length (0.25 for the
/// 15-minute day-ahead MTU, 1.0 if an hourly feed is ever used).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Mtu {
    pub start: i64,
    pub hours: Hours,
}

/// One MTU's exogenous inputs: what exporting it pays, what importing it costs, how
/// much PV is expected, and how much the site is expected to consume.
#[derive(Debug, Clone, Serialize)]
pub struct Slot {
    pub mtu: Mtu,
    /// Net price received per kWh exported (spot − sell fee).
    pub price_sell: CzkPerKwh,
    /// Price paid per kWh imported: the spot price times VAT, plus the configured
    /// distribution and seller charges (all in CZK/kWh; the charges are VAT-inclusive and
    /// only the spot is quoted net). Set by `horizon::assemble`, never a constant — the
    /// plant is on spot pricing both ways since 2026-11-06.
    pub price_buy: CzkPerKwh,
    /// Forecast PV production on the DC side during this MTU — array output, before any
    /// conversion. Every AC-side quantity is produced through a [`Params`] path curve.
    pub pv_kw: DcKw,
    /// The plant's own **AC** consumption during this MTU: what the meter carries while the
    /// inverter is awake, measured 76 W over six December nights (register 607, and the
    /// 8-hour import counter agrees: 0.600 kWh). The inverter's DC-side draw is separate and
    /// comes out of the pack ([`Params::pack_idle_kw`]); the on-site computer is on another
    /// supply and stays up through a sleep, so it is not here.
    pub load_kw: AcKw,
}

// Settled 2026-11-04 (plan Phase 3a, scaffold notes a): the sum type. The inverter has
// exactly one work mode per MTU, so "export while charging from grid" is unrepresentable
// rather than rejected at runtime.
/// What the planner chooses for one MTU.
///
/// **PV charges the pack first (corrected 2026-11-06).** The unit's own routing is load →
/// battery → grid (manual §5.7), so PV arrives as DC, serves the site load, and then charges
/// the pack; only the DC the pack refuses reaches the meter directly. An export target is
/// therefore met by the pack (and the PV spill), not by PV straight to the grid. An action
/// names the *grid-facing* power, and the pack flow is derived from it, [`Slot::pv_kw`] and
/// [`Slot::load_kw`] inside [`next_energy`]. There is deliberately no action that could
/// send PV into the pack while the grid supplies the meter — that is a strictly worse
/// route to the same kWh.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// No grid-facing target: PV covers the site load, the surplus charges the pack,
    /// a shortfall discharges it.
    Idle,
    /// Put the inverter to sleep: nothing crosses the meter, the pack pays its own
    /// [`Params::standby_asleep_pack_kw`] draw, and any PV is wasted. Offered as an action
    /// only where the plant can actually sleep, because the saving that pays for it is the
    /// awake standby the MTU would otherwise buy.
    ///
    /// The sleep is not terminal and carries no dwell: the plant is woken by the next MTU
    /// that plans something else, with the wake lead the actuator writes. A short run is
    /// therefore allowed here and trimmed there, where the wake latency is known.
    Off,
    /// Export `kw` of AC from the site (cap written to `max_sell_power`). PV serves the
    /// site load and this target first; the remainder comes out of the pack.
    Export { kw: AcKw },
    /// Import `kw` of AC into the plant on top of whatever PV produces; it charges the
    /// pack once PV has covered the site load.
    Import { kw: AcKw },
}

impl Action {
    /// The same decision as the wire tag: `idle` | `off` | `export` | `import`.
    ///
    /// Every surface that shows a decision (the plan projection, the Prometheus exposition)
    /// needs this string, and each one had its own `match` until 2026-11-09.
    pub fn kind(&self) -> &'static str {
        match self {
            Action::Idle => "idle",
            Action::Off => "off",
            Action::Export { .. } => "export",
            Action::Import { .. } => "import",
        }
    }

    /// The grid-facing power, **signed the way the meter and the plan read it**: positive
    /// exports, negative imports. The single flip point for every consumer.
    pub fn signed_kw(&self) -> f64 {
        match self {
            Action::Idle | Action::Off => 0.0,
            Action::Export { kw } => kw.get(),
            Action::Import { kw } => -kw.get(),
        }
    }
}

// Settled 2026-11-05, superseding the knot-union rule of 2026-11-04: the ladder is the
// plain uniform `action_step_kw` grid. Efficiency knots do not belong here — they are a
// property of the conversion curves and of the routing behind a target, not of the set of
// powers the planner may command, and at 1.2 kW steps against a ~7 % spread over the whole
// power range they change no decision. This type enumerates levels and nothing else.
/// The set of powers the planner may pick from in any MTU.
#[derive(Debug, Clone)]
pub struct ActionLadder {
    export: Vec<AcKw>,
    import: Vec<AcKw>,
}

impl ActionLadder {
    /// Build both ladders from `params`: `k · action_step_kw` for `k = 0 ..= floor(
    /// max_power_kw / action_step_kw)`, ascending, so `0.0` is always present and the
    /// default 1.2 kW step reaches exactly 12.0. Export and import are equal today — one
    /// `max_power_kw` bounds all four directions — carried separately only so that a
    /// directional rating would need no new type.
    pub fn new(params: &Params) -> Self {
        let steps = (params.max_power_kw.get() / params.action_step_kw.get()).floor() as usize;
        let levels: Vec<AcKw> = (0..=steps)
            .map(|k| AcKw::new(k as f64 * params.action_step_kw.get()))
            .collect();

        Self {
            export: levels.clone(),
            import: levels,
        }
    }

    /// Ascending export powers in kW, including 0.0, all ≤ `Params::max_power_kw`.
    pub fn export_levels(&self) -> Vec<AcKw> {
        self.export.clone()
    }

    /// Ascending import powers in kW, including 0.0, all ≤ `Params::max_power_kw`.
    pub fn import_levels(&self) -> Vec<AcKw> {
        self.import.clone()
    }
}

// Settled 2026-11-04 (plan Phase 3a, scaffold notes c): one number, "salable at" — the
// median, over the 7 days ending *today*, of each day's maximum spot price minus the sell
// fee. Refreshed on the daily price fetch, not per solve: T is only a level and never
// enters a transition, so a value a few hours stale is harmless. Measured 2026-11-03:
// 8.474 CZK/kWh spot → 7.974 net, against 8.342 (mean of daily maxima) and 5.583 (median
// of all MTUs); the 13.43 CZK/kWh spike of 29 Oct is correctly ignored. Buying against T
// is allowed. Zero and floor variants were rejected: a reserve belongs to `soc_floor`
// policy, not to the objective, and a zero terminal dumps the pack on the last MTU.
/// Value of the pack's energy at the end of the horizon, CZK/kWh.
#[derive(Debug, Clone, Copy)]
pub struct TerminalValue {
    pub czk_per_kwh: CzkPerKwh,
}

/// The window [`TerminalValue::measured`] averages over: the 7 Prague days ending *today*.
pub const TERMINAL_DAYS: i64 = 7;

/// What the solver assumes before it has seen a single day of prices — the median of the 7
/// daily maxima measured on 2026-11-03, net of the 0.5 CZK/kWh sell fee.
pub const BOOTSTRAP_TERMINAL_CZK_PER_KWH: f64 = 7.974;

impl TerminalValue {
    /// The settled rule (2026-11-04): the **median** of each day's maximum spot price over
    /// the [`TERMINAL_DAYS`] Prague days ending today, minus the sell fee.
    ///
    /// `points` may hold more than the window — the price cache also carries the horizon —
    /// so anything outside it is skipped. `None` when the window holds no price at all: the
    /// caller keeps [`BOOTSTRAP_TERMINAL_CZK_PER_KWH`] rather than invent a level, because
    /// the terminal value is a *level*, never a transition, and a wrong one only tilts the
    /// last MTU of the plan.
    ///
    /// Today's maximum is taken from the MTUs OTE has already published, so it is partial
    /// until the day ends. That is deliberate: the value is refreshed on the daily price
    /// fetch, not per solve.
    pub fn measured(points: &[price::PricePoint], now: i64, sell_fee: CzkPerKwh) -> Option<Self> {
        use std::collections::BTreeMap;

        let zone = price::prague().ok()?;
        let today = jiff::Timestamp::from_second(now)
            .ok()?
            .to_zoned(zone.clone())
            .date();
        let first = today
            .checked_sub(jiff::Span::new().days(TERMINAL_DAYS - 1))
            .ok()?;

        // Keyed by civil date, so the map comes out oldest-first and the median is stable
        // whatever order the points arrived in.
        let mut maxima: BTreeMap<jiff::civil::Date, f64> = BTreeMap::new();
        for point in points {
            let date = jiff::Timestamp::from_second(point.mtu.start)
                .ok()?
                .to_zoned(zone.clone())
                .date();
            if date < first || date > today {
                continue;
            }
            let czk = point.czk_per_kwh().get();
            let slot = maxima.entry(date).or_insert(f64::MIN);
            if czk > *slot {
                *slot = czk;
            }
        }

        let mut maxima: Vec<f64> = maxima.into_values().collect();
        if maxima.is_empty() {
            return None;
        }
        maxima.sort_by(f64::total_cmp);
        let middle = maxima.len() / 2;
        let median = if maxima.len() % 2 == 1 {
            maxima[middle]
        } else {
            (maxima[middle - 1] + maxima[middle]) / 2.0
        };
        Some(Self {
            czk_per_kwh: CzkPerKwh::new(median - sell_fee.get()),
        })
    }
}

/// One-way efficiency as a function of the power at which the conversion happens.
///
/// Configured as **anchor points**: [`Directives`](crate::directives::Directives) carries
/// both coordinates of every point, so a measurement moves a knot rather than only
/// rescaling a fixed band. Piecewise-linear between knots, clamped to the end segments.
/// [`EfficiencyCurve::flat`] survives as test scaffolding; production always builds from
/// the directives' point lists.
#[derive(Debug, Clone)]
pub struct EfficiencyCurve<I: Quantity, O: Quantity> {
    /// `(input power, efficiency)` pairs, ascending by input power.
    points: Vec<(I, f64)>,
    output: PhantomData<O>,
}

impl<I: Quantity, O: Quantity> EfficiencyCurve<I, O> {
    pub fn new(mut points: Vec<(I, f64)>) -> Result<Self, PlanError> {
        if points.is_empty() {
            return Err(PlanError::InvalidParams(
                "No points in efficiency curve".to_string(),
            ));
        }
        if points
            .iter()
            .any(|(_, efficiency)| !(efficiency > &0.0 && *efficiency <= 1.0))
        {
            return Err(PlanError::InvalidParams(
                "Invalid efficiency values not in range (0, 1]".to_string(),
            ));
        }

        points.sort_by(|(a, _), (b, _)| a.get().total_cmp(&b.get()));
        Ok(Self {
            points,
            output: PhantomData,
        })
    }

    /// A constant curve — the single-number case, used by tests and as a fallback.
    pub fn flat(eta: f64) -> Self {
        debug_assert!(eta > 0.0 && eta <= 1.0);

        Self {
            points: vec![(I::from_f64(0.0), eta)],
            output: PhantomData,
        }
    }

    /// Efficiency at `kw`, piecewise-linear between knots and clamped outside them.
    /// Panics on an empty curve.
    pub fn at(&self, input: I) -> f64 {
        let i = self
            .points
            .partition_point(|(power, _)| power.get() < input.get());

        match i {
            0 => {
                // Smaller than any point take first available
                self.points[i].1
            }
            i if i == self.points.len() => self.points[self.points.len() - 1].1,
            i => {
                let (l_p, l_e) = self.points[i - 1];
                let (h_p, h_e) = self.points[i];

                l_e + (h_e - l_e) * (input.get() - l_p.get()) / (h_p.get() - l_p.get())
            }
        }
    }

    /// Forward direction: the output produced by `input` on the input side,
    /// `input_kw · η(input_kw)`. The knots are keyed on the input power, which is the
    /// side each path was measured into.
    pub fn through(&self, input: I) -> O {
        O::from_f64(input.get() * self.at(input))
    }

    /// Inverse direction: the input power needed to deliver `output` on the output
    /// side — solves `x · η(x) = output_kw` for `x`.
    ///
    /// The product `x · η(x)` is strictly increasing (η is validated into `(0, 1]`), so
    /// the root is unique and the input always exceeds the output. Fixed-point iteration
    /// from above (`x ← output / η(x)`) converges in a handful of steps because η varies
    /// slowly; a curve steep enough to make that stall falls back to bisection on a
    /// bracket that is guaranteed to contain the root.
    pub fn input_for(&self, output: O) -> I {
        let output_kw = output.get();

        if output_kw <= 0.0 {
            return I::from_f64(0.0);
        }

        let mut x = output_kw;
        for _ in 0..32 {
            let next = output_kw / self.at(I::from_f64(x));
            if (next - x).abs() <= 1e-9 {
                return I::from_f64(next);
            }
            x = next;
        }

        // `x >= output_kw` because η <= 1, so this bracket always contains the root.
        let mut lo = output_kw;
        let mut hi = output_kw + 1.0;
        while hi * self.at(I::from_f64(hi)) < output_kw {
            lo = hi;
            hi *= 2.0;
        }
        for _ in 0..64 {
            let mid = 0.5 * (lo + hi);
            if mid * self.at(I::from_f64(mid)) < output_kw {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        I::from_f64(0.5 * (lo + hi))
    }
}

/// What one solve needs to know about the plant: physics, bounds, grid resolution.
///
/// Assembled by the actor from boot config (device facts: pack energy, interface
/// rating, efficiency knots) and `Directives` (policy: SOC bounds, efficiency
/// measurements, pack limits). Per-MTU prices are **not** here: they arrive in
/// [`Slot`].
///
/// The efficiency model is the **four measured paths and nothing else**: PV→pack,
/// PV→grid, pack→grid, grid→pack. Each is a power-dependent curve with its own measured
/// values. The pack's own loss (voltage + coulombic, ~91 % round trip) is **folded into**
/// the three paths that charge or discharge it, because `E` is SOC × capacity — cell
/// energy — and there is no battery stage of its own. Nothing here includes the inverter
/// standby: [`Slot::load_kw`] carries the AC half the meter sees and
/// [`Params::pack_idle_kw`] the DC half taken from the pack.
///
/// The terminal-to-terminal ratio in the Deye's daily counters (`battery_discharge_today /
/// battery_charge_today`, 0.918–0.932) is the **pack alone** and is not a consistency check
/// on these curves — 2026-11-09 correction; multiplying the two inverter legs happened to
/// land near it, which is why the earlier note claimed a match.
#[derive(Debug, Clone)]
pub struct Params {
    /// Nominal pack energy (boot config; reg 102 = 628 Ah at ~51.2 V ≈ 32 kWh).
    pub capacity_kwh: DcKwh,
    /// The pack's own draw **while the inverter is awake**, kWh/h: its DC-side electronics
    /// (control board, relays, fans) run off the pack even when the grid carries the AC
    /// side. Measured median 55 W over six December nights (register 590), cross-checked by
    /// the discharge counter's 0.4–0.5 kWh per 8-hour night. The efficiency curves are
    /// standby-free, so this is the only place that draw is charged.
    ///
    /// Zero in the ideal fixtures: every flow test asserts the conversion path, and a
    /// constant 55 W would make each expected number an offset from it.
    pub pack_idle_kw: DcKw,
    /// The pack's own draw **while the inverter is asleep**, or `None` when the plant may
    /// not sleep. Offering [`Action::Off`] is the same decision as having a number for it,
    /// so the action set and the physics cannot disagree.
    ///
    /// Measured 22 W over the 2026-11-27/28 off window (grid meter 0 W, load port 0 W,
    /// 16.7 h, discharge counter +0.3 kWh). The site's own computer is on another supply
    /// and keeps running, which is why the asleep grid import is zero rather than a
    /// smaller standby.
    pub standby_asleep_pack_kw: Option<DcKw>,
    /// Single AC interface rating (boot config). Bounds export, import, charge and
    /// discharge alike — the inverter has one rating, not four. It bounds the plant's
    /// **total** AC, PV included, which is why the ladder tops out here.
    pub max_power_kw: AcKw,
    /// The pack's own DC **discharge** limit, from `Directives::battery_discharge_kw`:
    /// 200 A at ~51.2 V ≈ 10.24 kW from the BMS, **not** regs 108/109, and the operator
    /// may lower it. `max_power_kw` can be reached with PV contributing, so this bounds
    /// only the pack's share of a flow.
    pub battery_discharge_max_kw: DcKw,
    /// The pack's own DC **charge** limit, from `Directives::battery_charge_kw`, PV and
    /// grid legs alike. The grid charger's 185 A ceiling below still applies on top; the
    /// pack limit is what a lowered charge rate bites first when the sun is strong.
    pub battery_charge_max_kw: DcKw,
    /// The grid charger's own DC limit: reg 128 tops out at 185 A, ≈ 9.47 kW at the pack
    /// voltage — below the pack's 10.24 kW, so a purchase is capped here unless PV is
    /// already charging. The actuator clamps its current register to the same number.
    pub grid_charge_max_kw: DcKw,
    /// PV DC → pack energy, by power, with the pack's own round trip folded in. Measured
    /// 92.7 % at 0.94 kW down to 88.8 % at 10.1 — the loss grows with charging current.
    pub pv_to_battery: EfficiencyCurve<DcKw, DcKw>,
    /// PV DC → AC at the meter, by power; serves the site load and the export alike.
    /// Measured 97.5–98.3 % above 4 kW; there is no trustworthy point below that.
    pub pv_to_grid: EfficiencyCurve<DcKw, AcKw>,
    /// Pack energy → AC at the meter, by power, with the discharge leg folded in.
    /// Measured 95.9 % at 4.84 kW down to 92.8 % at 9.55.
    pub battery_to_grid: EfficiencyCurve<DcKw, AcKw>,
    /// Grid AC → pack energy, by power — the AC charger leg with the charge leg folded
    /// in. Measured 92.8 % at 2.17 kW AC in, 89.0 % at 8.32; nothing between.
    pub grid_to_battery: EfficiencyCurve<AcKw, DcKw>,
    /// Hard lower SOC bound, `0.0..=1.0`.
    pub soc_floor: f64,
    /// Hard upper SOC bound, `0.0..=1.0`.
    pub soc_ceiling: f64,
    /// Energy-grid resolution in kWh.
    pub energy_step_kwh: DcKwh,
    /// Power-grid resolution in kW.
    pub action_step_kw: AcKw,
    /// DC energy kept free at the start of the next PV window ([`Reserve`]).
    ///
    /// Not a control law: the solver treats the target as infeasible territory at the deadline
    /// and is free to reach it however it likes before then, which is what lets the sale land
    /// in the best-priced MTU of the interval. 0 disables the reserve.
    pub reserve_headroom_kwh: DcKwh,
    pub terminal: TerminalValue,
}

/// Everything one solve needs.
#[derive(Debug, Clone)]
pub struct Problem {
    pub slots: Vec<Slot>,
    /// Battery energy measured at the instant `now`, which is inside `slots[0]` (the
    /// horizon starts at the MTU containing `now`). The first MTU is planned for the part
    /// that is still ahead, not for its full length.
    pub initial_energy_kwh: DcKwh,
    /// Unix seconds the measurement was taken.
    pub now: i64,
    pub params: Params,
    /// The headroom deadline, when the reserve is on and the horizon reaches it
    /// ([`reserve::boundary`]).
    pub reserve: Option<Reserve>,
    /// A due full-charge event: enables the `(energy, topped)` state and the terminal
    /// hinge. `None` is the ordinary one-state planner.
    pub duty: Option<FullChargeDuty>,
}

/// The penalty for not topping while the duty is due, CZK.
///
/// The hinge is applied on the terminal row of the "not topped" half; it is a shadow
/// value, not cash, so it never enters a step's `net_czk` or the plan's
/// `expected_net_czk`. The caller evaluates the age-scaled penalty once per solve, so one
/// `FullChargeDuty` describes one planning cycle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FullChargeDuty {
    pub penalty_czk: Czk,
}

/// The one instant the pack must be at or below a level, and that level.
///
/// `max_energy_kwh` is a *state* bound, not an action: `solve` forbids the state above it at
/// `deadline` and leaves every MTU before it free, so the cheapest compliant path wins. The
/// value is already raised when the horizon cannot shed the configured amount in time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reserve {
    /// Unix seconds when the next PV window opens.
    pub deadline: i64,
    /// Energy the pack may hold at that instant, kWh DC.
    pub max_energy_kwh: DcKwh,
}

/// DM: the plan and why.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// The market export price beat what a stored kWh is worth later.
    PriceAboveStoredValue {
        export_price: CzkPerKwh,
        marginal: CzkPerKwh,
    },
    /// The pack cannot absorb the forecast PV, so the surplus has to leave.
    PvCannotBeStored { pv_kw: DcKw, headroom_kw: DcKw },
    /// Buying was cheaper than the energy is worth later.
    BuyBelowFutureValue {
        price_buy: CzkPerKwh,
        marginal: CzkPerKwh,
    },
    /// Keeping the energy; it is worth more later in the horizon.
    HoldForLater {
        marginal: CzkPerKwh,
        best_later_price: CzkPerKwh,
    },
    /// Selling the energy above the reserve target to open headroom before the next PV
    /// window ([`Reserve`]) — the deadline, not the price, is why this MTU sells.
    ReserveHeadroom { over_kwh: DcKwh },
    /// The plant is asleep: nothing this MTU could earn is worth the AC standby the awake
    /// plant would import while doing it. `avoided_ac_kw` is that standby.
    Sleep { avoided_ac_kw: AcKw },
    /// Nothing to trade this MTU.
    Idle,
}

impl Reason {
    /// The variant name as it appears on the wire (the serde tag).
    ///
    /// Hand-written rather than read back out of a serialized copy: the projection runs once
    /// per MTU per minute, and this keeps it allocation-free. [`tests`] pins it against serde
    /// so the two cannot drift.
    pub fn kind(&self) -> &'static str {
        match self {
            Reason::PriceAboveStoredValue { .. } => "price_above_stored_value",
            Reason::PvCannotBeStored { .. } => "pv_cannot_be_stored",
            Reason::BuyBelowFutureValue { .. } => "buy_below_future_value",
            Reason::HoldForLater { .. } => "hold_for_later",
            Reason::ReserveHeadroom { .. } => "reserve_headroom",
            Reason::Sleep { .. } => "sleep",
            Reason::Idle => "idle",
        }
    }

    /// One line a chart can label a bar with. The numbers are the ones the decision compared,
    /// so a surprising plan explains itself without a second lookup.
    pub fn describe(&self) -> String {
        match *self {
            Reason::PriceAboveStoredValue {
                export_price,
                marginal,
            } => format!("sell {:.2} > stored {:.2} CZK/kWh", export_price, marginal),
            Reason::PvCannotBeStored { pv_kw, headroom_kw } => {
                format!("PV {:.1} kW, headroom {:.1} kW", pv_kw, headroom_kw)
            }
            Reason::BuyBelowFutureValue {
                price_buy,
                marginal,
            } => format!("buy {:.2} < later {:.2} CZK/kWh", price_buy, marginal),
            Reason::HoldForLater {
                marginal,
                best_later_price,
            } => format!(
                "hold: stored {:.2}, best later {:.2} CZK/kWh",
                marginal, best_later_price
            ),
            Reason::ReserveHeadroom { over_kwh } => format!(
                "reserve: {:.1} kWh of headroom before the next PV window",
                over_kwh
            ),
            Reason::Sleep { avoided_ac_kw } => {
                format!("asleep: {:.2} kW of standby avoided", avoided_ac_kw)
            }
            Reason::Idle => "idle".to_string(),
        }
    }
}

/// One MTU of the plan.
#[derive(Debug, Clone, Serialize)]
pub struct PlanStep {
    pub mtu: Mtu,
    /// Net price received per kWh exported this MTU (spot − sell fee). Carried so a plan
    /// frame can be charted without joining it against a second copy of the horizon.
    pub price_sell: CzkPerKwh,
    /// Price paid per kWh imported this MTU (spot × VAT + distribution + seller charges; the
    /// charges are VAT-inclusive) — the same number [`Slot::price_buy`] gave the DP.
    pub price_buy: CzkPerKwh,
    /// Forecast PV on the DC side during this MTU, before any conversion curve.
    pub pv_kw: DcKw,
    pub action: Action,
    /// Energy that left the pack this MTU (kWh), derived as `E − E'` whenever the pack
    /// discharged and 0 otherwise.
    pub battery_out_kwh: DcKwh,
    /// AC energy that crossed the meter this MTU, **signed**: positive is exported,
    /// negative imported. Deliberately not `action.kw × hours` — on an import the target
    /// is an offer, and only the part the charger and the load actually took is billed.
    pub ac_kwh: AcKwh,
    /// Battery energy at the end of this MTU (kWh).
    pub energy_after_kwh: DcKwh,
    /// Revenue minus cost for this MTU (CZK).
    pub net_czk: Czk,
    /// Marginal value of a stored kWh at the start of this MTU (CZK/kWh).
    pub marginal_czk_per_kwh: CzkPerKwh,
    pub reason: Reason,
}

/// The DP result, ready to publish to HA and to turn into register writes.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    /// Unix seconds when this plan was computed.
    pub computed_at: i64,
    pub steps: Vec<PlanStep>,
    /// Sum of `PlanStep::net_czk` over the horizon (CZK).
    pub expected_net_czk: Czk,
    /// Unix seconds of the end of the last MTU in the horizon.
    pub horizon_end: i64,
}

#[derive(Debug, Error)]
pub enum PlanError {
    #[error("horizon is empty")]
    EmptyHorizon,
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("no feasible action from {energy_kwh:.2} kWh in MTU {index}")]
    NoFeasibleAction { index: usize, energy_kwh: DcKwh },
}

/// Backward pass: `V_t(E)`. Row `t` is the value of starting MTU `t` with the energy
/// on the level grid; row `len(slots)` is the terminal value.
#[derive(Debug, Clone)]
pub struct ValueTable {
    /// Energy levels in kWh, ascending. The policy band is the normal grid; the measured
    /// energy is added as an extra level when it sits outside that band, so the plan starts
    /// from the real number instead of a clamp.
    levels: Vec<DcKwh>,
    /// `rows[t][i]` = `V_t(levels[i])`.
    rows: Vec<Vec<Czk>>,
    /// `V_t` for a pack that has **not** touched full since the duty began: the same grid
    /// and horizon as `rows`, with `penalty_czk` subtracted from the terminal row. `None`
    /// when no duty was active, so the ordinary table is exactly as before.
    not_topped: Option<Vec<Vec<Czk>>>,
    /// Energy at or above which a state counts as topped. Set only when the hinge is
    /// active: the full pack, because the operator latches completion on telemetry 100 %
    /// and a lower threshold would let the solver stop one step short while the register
    /// still reads 99.
    threshold: Option<DcKwh>,
    /// Uniform spacing of the normal band, used by [`ValueTable::marginal`].
    step: DcKwh,
    /// The reserve boundary: the row it clamps and the highest level that row still allows.
    /// Kept beside the rows so [`ValueTable::marginal`] can report a real price instead of
    /// the infeasibility penalty.
    boundary: Option<(usize, usize)>,
}

/// What a state above the reserve target is worth at the deadline: nothing, minus enough to
/// outweigh any real money. Finite on purpose — `−∞` through the interpolation in
/// [`value_at`] would make `(−∞)·0` a NaN.
const INFEASIBLE_CZK: f64 = -1e12;

impl ValueTable {
    pub fn levels(&self) -> &[DcKwh] {
        &self.levels
    }

    /// `V_t` at an arbitrary energy on the topped half, linearly interpolated between
    /// levels. Being at or above the threshold implies topped even if the caller passed
    /// `false` to [`Self::at_state`].
    pub fn at(&self, index: usize, energy_kwh: DcKwh) -> Czk {
        self.at_state(index, energy_kwh, true)
    }

    /// `V_t` on the named half. When the duty is off this is [`Self::at`]; when it is on,
    /// the not-topped half is the terminal-hinge table.
    pub fn at_state(&self, index: usize, energy_kwh: DcKwh, topped: bool) -> Czk {
        let topped = topped
            || self
                .threshold
                .is_some_and(|t| energy_kwh >= t - DcKwh::new(1e-9));
        match (&self.not_topped, topped) {
            (Some(rows0), false) => value_at(&rows0[index], &self.levels, energy_kwh),
            _ => value_at(&self.rows[index], &self.levels, energy_kwh),
        }
    }

    /// Marginal value of one more kWh at the start of MTU `index` (CZK/kWh), i.e.
    /// `V_{index+1}(E + dE) - V_{index+1}(E)` with `dE` one energy level. A forward
    /// difference, because the backward one degenerates at the floor: `E - dE` is off the
    /// grid there and clamps to `E`. At the ceiling this correctly reads zero — nothing
    /// more can be stored.
    ///
    /// At the reserve boundary the difference stops at the target level: one more kWh there
    /// is not storable, and reading it across the infeasibility penalty would report a price
    /// of −10¹² instead of the value of the headroom.
    pub fn marginal(&self, index: usize, energy_kwh: DcKwh) -> CzkPerKwh {
        self.marginal_state(index, energy_kwh, true)
    }

    /// Marginal value on the named half. The forward difference is taken within the state
    /// row unless the step crosses the topped threshold, in which case the ahead value is
    /// read on the topped half: crossing into full earns the hinge, which is why the
    /// marginal at the last step can far exceed the terminal price.
    pub fn marginal_state(&self, index: usize, energy_kwh: DcKwh, topped: bool) -> CzkPerKwh {
        let next = index + 1;
        if next >= self.rows.len() || self.levels.len() < 2 {
            return CzkPerKwh::ZERO;
        }
        let step = self.step;
        if step <= DcKwh::ZERO {
            return CzkPerKwh::ZERO;
        }
        let ahead_energy = match self.boundary {
            Some((row, allowed)) if row == next && energy_kwh + step > self.levels[allowed] => {
                self.levels[allowed]
            }
            _ => energy_kwh + step,
        };
        if ahead_energy <= energy_kwh {
            return CzkPerKwh::ZERO;
        }
        let ahead = self.at_state(next, ahead_energy, topped);
        let here = self.at_state(next, energy_kwh, topped);
        CzkPerKwh::new((ahead - here).get() / (ahead_energy - energy_kwh).get())
    }
}

/// Linear interpolation of one value row, clamped to the ends of the level grid.
fn value_at(row: &[Czk], levels: &[DcKwh], energy_kwh: DcKwh) -> Czk {
    let energy = energy_kwh.get();
    let first = levels[0].get();
    let last = levels[levels.len() - 1].get();
    if energy <= first {
        return row[0];
    }
    if energy >= last {
        return row[row.len() - 1];
    }
    let upper = levels.partition_point(|level| level.get() <= energy);
    let lower = upper - 1;
    let span = levels[upper].get() - levels[lower].get();
    let fraction = (energy - levels[lower].get()) / span;
    row[lower] + (row[upper] - row[lower]) * fraction
}

/// A stored DC kWh reaches the meter only through `battery_to_grid`, so the salvage price
/// is applied to AC energy, not to DC energy. The curve is a function of power, not of
/// energy: the tail is valued at the pack's rated discharge rate
/// (`battery_discharge_max_kw`). On the measured curve the efficiency **falls** with power,
/// so this is now the worst point and the valuation errs toward selling rather than
/// holding — the opposite of the note it carried while the curve rose. A lowered discharge
/// limit moves the reference point with it, so the valuation never assumes a flow the pack
/// will not deliver. (2026-11-09 review, open choice: a typical selling power may be the
/// better reference.)
fn salvage_energy(level: DcKwh, params: &Params) -> AcKwh {
    AcKwh::new(level.get() * params.battery_to_grid.at(params.battery_discharge_max_kw))
}

/// Whether this MTU's charge filled the pack to the full state (100 % capacity).
///
/// The pack's own draw is subtracted after the charge, so a charge that fills the last
/// kWh lands at `capacity - idle · hours`; adding that draw back is what "the charge
/// filled the remaining headroom" means. A pack that was merely near full and idled there
/// does not satisfy this, and a lower effective ceiling never can.
fn reached_full(energy_after: DcKwh, action: Action, params: &Params, hours: Hours) -> bool {
    let idle = match action {
        Action::Off => params.standby_asleep_pack_kw.unwrap_or(DcKw::ZERO),
        _ => params.pack_idle_kw,
    };
    energy_after + idle * hours >= params.capacity_kwh - DcKwh::new(1e-9)
}

/// Revenue minus cost of one MTU: money is a function of the metered AC only, less the
/// shadow price of any PV the plant curtailed. The curtailment term is what makes the DP
/// open headroom ahead of a peak instead of letting the above-cap surplus waste.
///
/// `curtailment_price` is the opportunity cost of a refused kWh, taken per MTU as
/// [`best_later_price`]: the best net sell price still ahead in the horizon, floored at the
/// live terminal value. It is the same market-derived quantity the [`Reason::HoldForLater`]
/// explanation compares against, so it moves with the published price curve like every other
/// price in the objective — not a static knob. A kWh the plant refuses is a kWh it cannot
/// store and sell at that best upcoming price. The per-energy marginal value is deliberately
/// *not* used: it reads zero at the ceiling, exactly where the shadow price must still bite.
fn money(slot: &Slot, flow: &Flow, curtailment_price: CzkPerKwh) -> Czk {
    slot.price_sell * flow.ac_out_kwh
        - slot.price_buy * flow.ac_in_kwh
        - curtailment_price * flow.curtailed_kwh
}

/// Every action the planner may command: `Idle` first so ties resolve toward doing nothing,
/// then the sleep, then the two grid-facing ladders. The sleep is offered only when the
/// plant has a model for it ([`Params::standby_asleep_pack_kw`]), which is the same switch
/// the operator uses to forbid it.
fn action_set(params: &Params) -> Vec<Action> {
    let ladder = ActionLadder::new(params);
    let mut actions = vec![Action::Idle];
    if params.standby_asleep_pack_kw.is_some() {
        actions.push(Action::Off);
    }
    actions.extend(
        ladder
            .export_levels()
            .into_iter()
            .filter(|kw| !kw.is_zero())
            .map(|kw| Action::Export { kw }),
    );
    actions.extend(
        ladder
            .import_levels()
            .into_iter()
            .filter(|kw| !kw.is_zero())
            .map(|kw| Action::Import { kw }),
    );
    actions
}

fn validate_params(params: &Params) -> Result<(), PlanError> {
    let invalid = |what: &str| PlanError::InvalidParams(what.to_string());
    if params.capacity_kwh <= DcKwh::ZERO {
        return Err(invalid("capacity_kwh must be positive"));
    }
    if params.energy_step_kwh <= DcKwh::ZERO {
        return Err(invalid("energy_step_kwh must be positive"));
    }
    if params.action_step_kw <= AcKw::ZERO {
        return Err(invalid("action_step_kw must be positive"));
    }
    if params.max_power_kw <= AcKw::ZERO {
        return Err(invalid("max_power_kw must be positive"));
    }
    if params.battery_discharge_max_kw <= DcKw::ZERO {
        return Err(invalid("battery_discharge_max_kw must be positive"));
    }
    if params.battery_charge_max_kw <= DcKw::ZERO {
        return Err(invalid("battery_charge_max_kw must be positive"));
    }
    if params.grid_charge_max_kw <= DcKw::ZERO {
        return Err(invalid("grid_charge_max_kw must be positive"));
    }
    if params.soc_floor < 0.0 || params.soc_ceiling > 1.0 {
        return Err(invalid("soc bounds must lie in 0..=1"));
    }
    if params.soc_floor >= params.soc_ceiling {
        return Err(invalid("soc_floor must be below soc_ceiling"));
    }
    Ok(())
}

/// Compute `V_t(E)` for the whole horizon: `rows[t][i]` is the best net revenue obtainable
/// over MTUs `t..T` when MTU `t` starts with `levels[i]` in the pack; row `T` holds the
/// terminal value.
///
/// The scaffolding around the numbers is already written and is **not** to be re-derived:
///
/// * the grid — `levels` run from `soc_floor · capacity` to `soc_ceiling · capacity` in
///   `params.energy_step_kwh` steps, and the ceiling is always a level, because a full pack
///   must stay representable when the band is not a whole number of steps. The **measured**
///   energy is added as an extra level when it sits outside the band: the plant can be at
///   15 % or 95 % at noon, and the plan must start from that number rather than pretend it is
///   at the policy bound (2026-11-06);
/// * `value_at(row, levels, energy)` — a value row read at an arbitrary energy;
/// * `salvage_energy(level, params)` and `params.terminal.czk_per_kwh` — what the pack is
///   worth at the end of the horizon, applied to **AC** energy because a stored DC kWh only
///   reaches the meter through `battery_to_grid`;
/// * `next_energy(E, slot, action, params)` — the physics of one MTU: the next state and the
///   metered AC. The first MTU is planned for the part that is still ahead of `now`;
/// * `money(slot, flow, curtailment_price)` — revenue minus cost of one MTU, priced
///   on the metered AC only, less the shadow price of curtailed PV. The shadow price is
///   [`best_later_price`] per MTU (best net sell price ahead, floored at the terminal), not a
///   knob, so it tracks the published price curve like every other price in the objective;
/// * `action_set(params)` — every action the planner may command, `Idle` first so ties
///   resolve toward doing nothing.
///
/// # Invariants the parked tests pin
///
/// * The recursion is `V_t(E) = max over a of money_t(a) + V_{t+1}(E')`, with `E'` clamped
///   to the **grid**; `V_T(E)` is the terminal value of `E`.
/// * The floor is an **export** bound, not a state bound: an action that would take the pack
///   below the floor **while exporting** is infeasible and is skipped. A discharge that only
///   serves the site load below the floor is allowed — the plant does it, and the pack
///   recovers from PV (2026-11-06).
/// * A state with no feasible action is `PlanError::NoFeasibleAction { index, energy_kwh }`.
///   An error, never `f64::INFINITY` and never a silently skipped level.
/// * An empty horizon is `PlanError::EmptyHorizon`; impossible params are
///   `PlanError::InvalidParams` via `validate_params`. Both are checked before any table.
pub fn build_value_table(problem: &Problem) -> Result<ValueTable, PlanError> {
    let params = &problem.params;

    if problem.slots.is_empty() {
        return Err(PlanError::EmptyHorizon);
    }
    validate_params(params)?;
    // A zero (or absent) penalty is no hinge; a negative or non-finite one is a wiring
    // error, not a policy. The duty is only meaningful with the effective ceiling at
    // 100 %, because otherwise the pack cannot reach the topped threshold at all.
    let duty = match problem.duty {
        Some(d) => {
            let penalty = d.penalty_czk.get();
            if !penalty.is_finite() || penalty < 0.0 {
                return Err(PlanError::InvalidParams(
                    "full-charge duty penalty must be finite and non-negative".to_string(),
                ));
            }
            (d.penalty_czk > Czk::ZERO).then_some(d)
        }
        None => None,
    };
    if duty.is_some() && params.soc_ceiling < 1.0 {
        return Err(PlanError::InvalidParams(
            "a full-charge duty needs an effective ceiling of 100 %".to_string(),
        ));
    }

    let floor = params.capacity_kwh * params.soc_floor;
    let ceiling = params.capacity_kwh * params.soc_ceiling;
    let step = params.energy_step_kwh;

    let steps = (((ceiling - floor).get() / step.get()) + 1e-9).floor() as usize;
    let mut levels: Vec<DcKwh> = (0..=steps).map(|k| floor + step * k as f64).collect();
    if levels[levels.len() - 1] < ceiling {
        levels.push(ceiling);
    }
    // Extend the grid in whole steps so the measured energy is representable on both sides
    // of the policy band. The extra levels are not a policy change: charging above the
    // ceiling is still bounded by `headroom`, and the floor still forbids exporting below
    // itself.
    let measured = problem
        .initial_energy_kwh
        .max(DcKwh::ZERO)
        .min(params.capacity_kwh);
    while levels[0] > measured {
        levels.insert(0, levels[0] - step);
    }
    while *levels.last().expect("levels is non-empty") < measured {
        levels.push(*levels.last().expect("levels is non-empty") + step);
    }
    let lowest = levels[0];
    let highest = *levels.last().expect("levels is non-empty");

    let actions = action_set(params);
    let horizon = problem.slots.len();
    // The topped threshold is the full pack: the operator latches completion on telemetry
    // 100 %, and with the ceiling raised to 100 % the capacity is always the top level.
    let threshold = duty.map(|_| params.capacity_kwh);

    // The reserve boundary: one row, clamped. Every level above the target is infeasible
    // there, and because the rows are built backward the clamp propagates into every earlier
    // MTU — which is exactly "the pack is at or below the target by the deadline, however the
    // plan gets there". The row is the first MTU starting at the deadline; index 0 is the MTU
    // the clock is already inside, whose state cannot be priced, and beyond the horizon there
    // is nothing to clamp.
    let boundary_row = problem.reserve.and_then(|reserve| {
        problem
            .slots
            .iter()
            .position(|slot| slot.mtu.start >= reserve.deadline)
            .filter(|index| *index >= 1 && *index <= horizon)
            .map(|index| (index, allowed_level(&levels, reserve.max_energy_kwh)))
    });

    let terminal_row = |penalty: Czk| -> Vec<Czk> {
        levels
            .iter()
            .map(|&level| params.terminal.czk_per_kwh * salvage_energy(level, params) - penalty)
            .collect()
    };
    let mut rows: Vec<Vec<Czk>> = vec![Vec::new(); horizon + 1];
    rows[horizon] = terminal_row(Czk::ZERO);
    let mut not_topped: Option<Vec<Vec<Czk>>> = duty.map(|_| vec![Vec::new(); horizon + 1]);
    if let (Some(d), Some(rows0)) = (duty, not_topped.as_mut()) {
        rows0[horizon] = terminal_row(d.penalty_czk);
    }

    for index in (0..horizon).rev() {
        let slot = &problem.slots[index];
        let hours = step_hours(problem, index);
        // The shadow price of refused PV is the best sell price still ahead, floored at the
        // terminal value (and at zero: wasting energy is never a gain). Constant across the
        // energy/action loops below — it depends only on the prices left in the horizon.
        let curtailment_price =
            best_later_price(&problem.slots[index + 1..], params).max(CzkPerKwh::ZERO);
        let mut row = Vec::with_capacity(levels.len());
        let mut row0 = not_topped
            .as_ref()
            .map(|_| Vec::with_capacity(levels.len()));

        for &energy in &levels {
            let mut best: Option<Czk> = None;
            let mut best0: Option<Czk> = None;

            for &action in &actions {
                let flow = next_energy_hours(energy, slot, action, params, hours);

                // Never export out of the floor. An MTU that sells nothing may end under it:
                // the pack's own draw is not worth buying back at the floor, and the plant
                // does not stop for it.
                if flow.energy_after_kwh < floor && flow.ac_out_kwh > AcKwh::ZERO {
                    continue;
                }

                let after = flow.energy_after_kwh.clamp(lowest, highest);
                let earned = money(slot, &flow, curtailment_price);
                let value = earned + value_at(&rows[index + 1], &levels, after);

                best = Some(match best {
                    Some(current) if current >= value => current,
                    _ => value,
                });

                if let (Some(_), Some(rows0_next)) = (duty, not_topped.as_ref()) {
                    let future = if reached_full(flow.energy_after_kwh, action, params, hours) {
                        value_at(&rows[index + 1], &levels, after)
                    } else {
                        value_at(&rows0_next[index + 1], &levels, after)
                    };
                    let value0 = earned + future;
                    best0 = Some(match best0 {
                        Some(current) if current >= value0 => current,
                        _ => value0,
                    });
                }
            }

            let value = best.ok_or(PlanError::NoFeasibleAction {
                index,
                energy_kwh: energy,
            })?;
            row.push(value);
            if let (Some(value0), Some(out)) = (best0, row0.as_mut()) {
                out.push(value0);
            }
        }

        rows[index] = row;
        if let (Some(out), Some(rows0)) = (row0, not_topped.as_mut()) {
            rows0[index] = out;
        }

        if let Some((row, allowed)) = boundary_row
            && row == index
        {
            for value in rows[index].iter_mut().skip(allowed + 1) {
                *value = Czk::new(INFEASIBLE_CZK);
            }
            if let Some(rows0) = not_topped.as_mut() {
                for value in rows0[index].iter_mut().skip(allowed + 1) {
                    *value = Czk::new(INFEASIBLE_CZK);
                }
            }
        }
    }

    Ok(ValueTable {
        levels,
        rows,
        not_topped,
        threshold,
        step,
        boundary: boundary_row,
    })
}

/// Index of the highest level at or below `target`. The target is snapped **down** so the
/// headroom is never smaller than the directive asks for.
fn allowed_level(levels: &[DcKwh], target: DcKwh) -> usize {
    levels
        .partition_point(|level| *level <= target)
        .saturating_sub(1)
}

/// The part of MTU `index` that is still ahead of `problem.now`. Only the first MTU can be
/// partial, and it usually is: the horizon starts at the MTU **containing** the tick time,
/// so a plan computed at 10:07 must not count 15 minutes of a 10:00 MTU.
fn step_hours(problem: &Problem, index: usize) -> Hours {
    let slot = &problem.slots[index];
    if index != 0 {
        return slot.mtu.hours;
    }
    let end = slot.mtu.start + (slot.mtu.hours.get() * 3600.0).round() as i64;
    let remaining = (end - problem.now) as f64 / 3600.0;
    // At least a second, at most the MTU: a clock exactly on the boundary keeps the full
    // interval, and a stale `now` past the end does not produce a zero-length step.
    Hours::new(remaining.clamp(1.0 / 3600.0, slot.mtu.hours.get()))
}

/// Walk the table forward from the measured energy and return the plan plus its per-MTU
/// explanations.
///
/// Same action set and same feasibility rule as the backward pass, one MTU at a time, so the
/// forward walk and the table cannot disagree about what a state is worth — the grid is only
/// ever consulted through `table.at(index + 1, after)`.
///
/// Each `PlanStep` carries:
///
/// * `action` — the command; `action.kw` is a *target*, not what the meter saw;
/// * `ac_kwh` — metered AC, signed (`ac_out − ac_in`);
/// * `battery_out_kwh` — `E − E'`, floored at zero, so an import step reports 0;
/// * `energy_after_kwh` — the next state, clamped to the energy grid;
/// * `net_czk` — `money` for this MTU alone;
/// * `marginal_czk_per_kwh` — `table.marginal(index, energy)` taken **before** the step;
/// * `reason` — `explain(slot, action, energy, marginal, &problem.slots[index + 1..], params, reserve)`.
///
/// The plan's `expected_net_czk` is the sum of the steps' `net_czk`; `computed_at` is now;
/// `horizon_end` is the instant the last MTU ends, `start + hours · 3600`.
pub fn solve(problem: &Problem) -> Result<Plan, PlanError> {
    let table = build_value_table(problem)?;
    let params = &problem.params;
    let floor = params.capacity_kwh * params.soc_floor;
    let actions = action_set(params);
    let lowest = table.levels()[0];
    let highest = *table.levels().last().expect("levels is non-empty");
    let threshold = table.threshold;

    // Start from the measured energy, not a clamp into the policy band: a pack at 15 % is
    // planned at 15 % (and the floor still forbids exporting below 20 %).
    let mut energy = problem
        .initial_energy_kwh
        .max(DcKwh::ZERO)
        .min(params.capacity_kwh)
        .clamp(lowest, highest);
    let mut topped = threshold.is_some_and(|t| energy >= t - DcKwh::new(1e-9));
    let mut steps = Vec::with_capacity(problem.slots.len());
    let mut net = Czk::ZERO;

    for (index, slot) in problem.slots.iter().enumerate() {
        let hours = step_hours(problem, index);
        // Same per-MTU shadow price the backward pass used, so the walk and the table agree.
        let curtailment_price =
            best_later_price(&problem.slots[index + 1..], params).max(CzkPerKwh::ZERO);
        let mut best: Option<(Czk, Action, Flow, DcKwh, bool)> = None;

        for &action in &actions {
            let flow = next_energy_hours(energy, slot, action, params, hours);

            if flow.energy_after_kwh < floor && flow.ac_out_kwh > AcKwh::ZERO {
                continue;
            }

            let after = flow.energy_after_kwh.clamp(lowest, highest);
            let next_topped = topped
                || threshold
                    .is_some_and(|_| reached_full(flow.energy_after_kwh, action, params, hours));
            let value = money(slot, &flow, curtailment_price)
                + table.at_state(index + 1, after, next_topped);

            let better = match best {
                Some((current, ..)) => value > current,
                None => true,
            };

            if better {
                best = Some((value, action, flow, after, next_topped));
            }
        }

        let Some((_, action, flow, after, next_topped)) = best else {
            return Err(PlanError::NoFeasibleAction {
                index,
                energy_kwh: energy,
            });
        };

        let earned = money(slot, &flow, curtailment_price);
        let marginal = table.marginal_state(index, energy, topped);

        steps.push(PlanStep {
            mtu: slot.mtu,
            price_sell: slot.price_sell,
            price_buy: slot.price_buy,
            pv_kw: slot.pv_kw,
            action,
            battery_out_kwh: (energy - after).max(DcKwh::ZERO),
            ac_kwh: flow.ac_out_kwh - flow.ac_in_kwh,
            energy_after_kwh: after,
            net_czk: earned,
            marginal_czk_per_kwh: marginal,
            reason: explain(
                slot,
                action,
                energy,
                marginal,
                &problem.slots[index + 1..],
                params,
                problem.reserve.as_ref(),
            ),
        });

        net += earned;
        energy = after;
        topped = next_topped;
    }

    let last = &problem.slots[problem.slots.len() - 1];

    Ok(Plan {
        computed_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_secs() as i64)
            .unwrap_or(0),
        steps,
        expected_net_czk: net,
        horizon_end: last.mtu.start + (last.mtu.hours.get() * 3600.0) as i64,
    })
}

/// Why the solver picked this action, in terms a reader can check against the numbers.
///
/// Seven arguments is the shape of the decision (the slot, the action, the two prices it
/// compared, the value of the next kWh, the horizon, the policy and the reserve); grouping
/// them would duplicate [`PlanStep`], which does not exist yet at this point.
#[allow(clippy::too_many_arguments)]
fn explain(
    slot: &Slot,
    action: Action,
    energy: DcKwh,
    marginal: CzkPerKwh,
    later: &[Slot],
    params: &Params,
    reserve: Option<&Reserve>,
) -> Reason {
    // A sale that drains the reserve buffer is the deadline talking, not the price: the
    // marginal there is bounded by the boundary, so "sell 5.43 > stored 1.10" would explain
    // the arithmetic and not the decision.
    if let (Action::Export { kw }, Some(reserve)) = (action, reserve)
        && kw > AcKw::ZERO
        && energy > reserve.max_energy_kwh
    {
        return Reason::ReserveHeadroom {
            over_kwh: energy - reserve.max_energy_kwh,
        };
    }

    let ceiling = params.capacity_kwh * params.soc_ceiling;
    match action {
        Action::Import { kw } if kw > AcKw::ZERO => Reason::BuyBelowFutureValue {
            price_buy: slot.price_buy,
            marginal,
        },
        // The sleep is not a price decision: the MTU has nothing worth the standby, which
        // is the AC import the awake plant would pay whatever it did.
        Action::Off => Reason::Sleep {
            avoided_ac_kw: slot.load_kw,
        },
        Action::Export { kw } if kw > AcKw::ZERO => {
            if slot.price_sell > marginal {
                Reason::PriceAboveStoredValue {
                    export_price: slot.price_sell,
                    marginal,
                }
            } else {
                Reason::PvCannotBeStored {
                    pv_kw: slot.pv_kw,
                    headroom_kw: (ceiling - energy).max(DcKwh::ZERO) / slot.mtu.hours,
                }
            }
        }
        _ => {
            let spilling = !slot.pv_kw.is_zero() && energy >= ceiling - DcKwh::new(1e-9);
            if spilling {
                Reason::PvCannotBeStored {
                    pv_kw: slot.pv_kw,
                    headroom_kw: DcKwh::ZERO / slot.mtu.hours,
                }
            } else if marginal > slot.price_sell {
                Reason::HoldForLater {
                    marginal,
                    best_later_price: best_later_price(later, params),
                }
            } else {
                Reason::Idle
            }
        }
    }
}

/// The best sell price left in the horizon, or the terminal value when none is left.
fn best_later_price(later: &[Slot], params: &Params) -> CzkPerKwh {
    later
        .iter()
        .fold(params.terminal.czk_per_kwh, |best, slot| {
            if slot.price_sell > best {
                slot.price_sell
            } else {
                best
            }
        })
}

/// What one MTU does to the plant: the next state, and the AC that crossed the meter.
///
/// The pack-side in/out flows are deliberately **not** here. The solver derives them
/// from `E` and `energy_after_kwh` — `E − E'` is the pack's outflow, `E' − E` its
/// inflow — and money is a function of the metered AC, not of what was commanded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Flow {
    /// Energy in the pack at the end of the MTU, **before** clamping to the energy grid.
    pub energy_after_kwh: DcKwh,
    /// AC delivered to the grid this MTU, after `pv_to_grid` and `battery_to_grid`. This
    /// is what happened, not the commanded target: a short delivery is possible, and
    /// `solve` prices the delivered number.
    pub ac_out_kwh: AcKwh,
    /// AC drawn from the grid this MTU, billed at the slot's `price_buy`.
    pub ac_in_kwh: AcKwh,
    /// PV the plant refused this MTU: the surplus above the AC interface rating after the
    /// pack took its share (Idle/Export), or the whole refused spill in a no-export block
    /// (Import). Not metered, not stored — priced at the best later sell price (see
    /// [`money`]) so the DP feels the waste. Zero when everything the array made was stored
    /// or sold.
    pub curtailed_kwh: AcKwh,
}

/// One MTU of plant physics: `(E, slot, action, params) → Flow`.
///
/// Routing order, every MTU, no exceptions — **the device charges the battery before it
/// exports** (manual §5.7: *"the PV energy will be used to power the load and charge the
/// battery, then the excess will flow to grid"*; corrected 2026-11-06 after the original
/// PV-direct-to-meter assumption):
///
/// 1. PV ([`Slot::pv_kw`], DC) is converted at `pv_to_grid` to cover the site load. AC
///    targets are turned into input power with [`EfficiencyCurve::input_for`] — the curves
///    are keyed on the input side, so dividing a target by `η` needs the inverse.
/// 2. The rest of the PV charges the pack at `pv_to_battery`, bounded by the pack's power
///    limit and the ceiling's headroom. Only DC the pack refuses goes straight to the meter
///    through `pv_to_grid`; a full pack therefore exports PV directly, a pack with room
///    absorbs it.
/// 3. The action's grid-facing target (`Export{kw}`) is met after that: the direct PV spill
///    first, then the pack through `battery_to_grid`. This is the selling-first + TOU
///    behaviour — PV charges the pack while the pack sells to the grid, so the net pack
///    change is the difference of the two legs. `Import{kw}` adds grid energy on top of PV;
///    `Idle` has no target.
/// 4. A purchase covers the load PV left, then charges the pack through `grid_to_battery`
///    with whatever room the PV charge left; the charger's own 185 A limit
///    ([`Params::grid_charge_max_kw`]) applies. Only the part that lands in the pack is
///    billed, so a full pack costs nothing to have "offered" a charge it refused.
/// 5. The plant's own AC standby is [`Slot::load_kw`] and enters the routing above like
///    any other site load; its DC-side draw is [`Params::pack_idle_kw`] and leaves the pack
///    whatever the action does, including a sleep.
///
/// `Off` is the one exception to the order: nothing is routed at all. The plant sleeps, the
/// array's output is refused, and only [`Params::standby_asleep_pack_kw`] leaves the pack.
///
/// The result is **not clamped** — `solve` clamps to the energy grid. It reports the
/// metered AC and the next state; the pack's own net in/out flow is `E` minus
/// [`Flow::energy_after_kwh`] in whichever direction.
pub fn next_energy(energy_kwh: DcKwh, slot: &Slot, action: Action, params: &Params) -> Flow {
    next_energy_hours(energy_kwh, slot, action, params, slot.mtu.hours)
}

/// [`next_energy`] for an explicit fraction of the MTU. The first MTU of a live plan is
/// usually partly elapsed, and `solve` passes the remaining time here.
pub fn next_energy_hours(
    energy_kwh: DcKwh,
    slot: &Slot,
    action: Action,
    params: &Params,
    hours: Hours,
) -> Flow {
    // A zero-length step would divide by zero in the per-hour caps; one second is the
    // smallest interval the plan can represent.
    let hours = Hours::new(hours.get().max(1.0 / 3600.0));

    // The sleeping plant: no AC at all, the pack pays only its own idle draw, and every
    // kWh the array makes is refused. Nothing else happens, so this is a complete flow.
    //
    // A plant without that draw in its model must not be asked to sleep: the action set
    // never offers it (`standby_asleep_pack_kw` is `None`), and a direct caller asking
    // anyway gets the literal "off" behaviour with a free pack, not a silent hold.
    if let Action::Off = action {
        let asleep = params.standby_asleep_pack_kw.unwrap_or(DcKw::ZERO);
        let pv_ac = params.pv_to_grid.through(slot.pv_kw);
        return Flow {
            energy_after_kwh: energy_kwh - asleep * hours,
            ac_out_kwh: AcKwh::ZERO,
            ac_in_kwh: AcKwh::ZERO,
            curtailed_kwh: pv_ac * hours,
        };
    }

    // What the plant must put on the AC bus this MTU: its own consumption plus whatever the
    // action asks of the meter. The inverter's single rating bounds the sum.
    let target = match action {
        Action::Export { kw } => kw,
        Action::Idle | Action::Off | Action::Import { .. } => AcKw::ZERO,
    };
    let bought = match action {
        Action::Import { kw } => kw,
        Action::Idle | Action::Off | Action::Export { .. } => AcKw::ZERO,
    };
    let demand = (slot.load_kw + target).min(params.max_power_kw);

    // 1. PV serves the site load first.
    let pv_ac = params.pv_to_grid.through(slot.pv_kw);
    let pv_to_load = pv_ac.min(slot.load_kw);
    let pv_dc_load = params.pv_to_grid.input_for(pv_to_load);

    // 2. The rest charges the pack before anything reaches the meter.
    let headroom = (params.capacity_kwh * params.soc_ceiling - energy_kwh).max(DcKwh::ZERO);
    let spare_dc = (slot.pv_kw - pv_dc_load).max(DcKw::ZERO);
    let pv_charge = params
        .pv_to_battery
        .through(spare_dc)
        .min(params.battery_charge_max_kw)
        .min(headroom / hours);
    let pv_dc_charge = params.pv_to_battery.input_for(pv_charge);

    // 3. Only the DC the pack refused can go straight to the grid.
    let spill_dc = (spare_dc - pv_dc_charge).max(DcKw::ZERO);
    let spill_ac = params.pv_to_grid.through(spill_dc);
    // The part of it that meets the action's target...
    let pv_export = spill_ac.min((demand - pv_to_load).max(AcKw::ZERO));
    // ...and the rest, which has nowhere else to go. A hold or a sell runs the plant with PV
    // export enabled, so the surplus leaves through the meter: holding the pack is a decision
    // about the battery, not an instruction to throw the afternoon away (2026-11-06 — a hold
    // over a full pack used to curtail the whole forecast surplus). A grid-charge block is
    // the one exception: it runs in a no-export mode, so its surplus really is curtailed and
    // must not be credited to the plan.
    let pv_overflow = match action {
        Action::Import { .. } => AcKw::ZERO,
        // `Off` returned above; it never runs this routing.
        Action::Idle | Action::Off | Action::Export { .. } => {
            (spill_ac - pv_export).max(AcKw::ZERO)
        }
    };

    // A purchase covers what PV left of the load, before the pack is touched at all.
    let uncovered = (demand - pv_to_load - pv_export).max(AcKw::ZERO);
    let purchase_to_load = bought.min(uncovered);

    // Who carries the site load. A **hold and a buy** run the plant on the grid: the actuator
    // writes the hold's TOU target at the ceiling, and with the measured SOC below it that
    // target holds the pack and lets the meter supply the load (measured 2026-12-06, six
    // nights: 76 W of import and 55 W out of the pack, the pack's own electronics). Only a
    // **sale** draws the load from the pack, because there the pack is already the source.
    //
    // That is a consequence of the target, not of the work mode. The other TOU regime is
    // measured and real: with the target at or below the SOC the load sits on the pack
    // instead (2026-10-31: target lowered 100 → 13, grid 81 → 7 W, pack 82 W). Nothing this
    // planner commands reaches it, which is why only one branch is modelled:
    //   * a hold below the ceiling is grid-fed by the target it writes;
    //   * a hold at or above the ceiling is replaced by the governor's spill, and
    //     `selling_first` is grid-fed (measured 81-85 W);
    //   * a planned sleep that a measured PV output vetoes becomes that same spill at the
    //     ceiling, and a hold below it otherwise (see `PlannerActor`).
    // The way in is a target written below the SOC by hand, which the next tick overwrites:
    // that tick is a plan-vs-actual deviation for the ledger, not a case to price. Stating
    // the invariant here is what keeps the actuator and the model on one number; the split
    // between grid and pack standby inside either regime is still open (`board-3dx`).
    //
    // This is not cosmetic. Modeled the other way a hold looks free and drains the pack by
    // the site load instead of by its own draw, so every night would be planned as a
    // battery-fed one and the plan would miss the import it actually pays.
    let grid_carries_load = !matches!(action, Action::Export { .. });
    let from_import = if grid_carries_load {
        uncovered
    } else {
        purchase_to_load
    };

    // The pack covers the remainder of the demand, bounded by its discharge limit and by
    // what it holds. On a hold or a buy the remainder is zero: the grid took it.
    let shortfall = (uncovered - from_import).max(AcKw::ZERO);
    let from_pack = params
        .battery_to_grid
        .input_for(shortfall)
        .min(params.battery_discharge_max_kw)
        .min(energy_kwh / hours);

    // A purchase then fills whatever room the PV charge left, within the pack's charge
    // limit and the charger's own limit. Only what the pack can actually take is stored,
    // and only that is billed.
    let room_left = (params.battery_charge_max_kw - pv_charge)
        .max(DcKw::ZERO)
        .min((headroom - pv_charge * hours).max(DcKwh::ZERO) / hours)
        .min(params.grid_charge_max_kw);
    let purchase_spare = (bought - purchase_to_load).max(AcKw::ZERO);
    let grid_charge = params
        .grid_to_battery
        .through(purchase_spare)
        .min(room_left);
    let to_pack = pv_charge + grid_charge;

    // What actually crossed the meter: everything delivered minus the plant's own draw. The
    // action's target no longer caps it — the overflow is not something the plant chose.
    let delivered_ac = pv_to_load
        + pv_export
        + pv_overflow
        + params.battery_to_grid.through(from_pack)
        + from_import;
    let ac_out = (delivered_ac - slot.load_kw)
        .max(AcKw::ZERO)
        .min(params.max_power_kw);

    // PV the plant refused this MTU. A no-export block (Import) curtails its whole spill.
    // Otherwise the overflow is what does not fit under the AC rating once the load, the
    // action's export, the pack's discharge and the import have taken their share — the
    // above-cap surplus a full pack cannot store. This is the waste the curtailment price
    // charges, so the DP opens headroom ahead of a peak rather than letting it vanish.
    let other_ac =
        (pv_to_load + pv_export + params.battery_to_grid.through(from_pack) + from_import
            - slot.load_kw)
            .max(AcKw::ZERO);
    let overflow_room = (params.max_power_kw - other_ac).max(AcKw::ZERO);
    let curtailed_kw = match action {
        Action::Import { .. } => spill_ac,
        // `Off` returned above; it cannot reach this arithmetic.
        Action::Idle | Action::Off | Action::Export { .. } => {
            (pv_overflow - overflow_room).max(AcKw::ZERO)
        }
    };

    Flow {
        // The pack's own draw leaves with the commanded flows: it is taken whether the
        // plant trades or not, so it is neither a demand the grid covers nor a sale.
        energy_after_kwh: energy_kwh + to_pack * hours
            - from_pack * hours
            - params.pack_idle_kw * hours,
        ac_out_kwh: ac_out * hours,
        // Everything the meter supplied: the part that went straight to the bus because the
        // site load needed it, plus the part the charger actually took.
        ac_in_kwh: (from_import + params.grid_to_battery.input_for(grid_charge)) * hours,
        curtailed_kwh: curtailed_kw * hours,
    }
}

pub fn soc_of(energy_kwh: DcKwh, capacity_kwh: DcKwh) -> f64 {
    energy_kwh.get() / capacity_kwh.get()
}

pub fn energy_of(soc: f64, capacity_kwh: DcKwh) -> DcKwh {
    capacity_kwh * soc
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixtures follow the Phase 3a defaults: 32 kWh pack, one 12 kW AC interface, 20/80 %
    // SOC bounds, 0.32 kWh energy step, 1.2 kW action step, terminal value 7.974 CZK/kWh
    // (measured 2026-11-03). The base `params()` uses ideal (1.0) efficiency curves so the
    // dispatch tests assert behaviour, not physics; the physics tests set their own.
    const CAPACITY: f64 = 32.0;
    const T0: i64 = 1_767_225_600; // arbitrary fixed origin — only differences matter
    const HOUR: i64 = 3600;
    const Q: i64 = 900;

    fn params() -> Params {
        Params {
            capacity_kwh: DcKwh::new(CAPACITY),
            max_power_kw: AcKw::new(12.0),
            battery_discharge_max_kw: DcKw::new(10.24),
            battery_charge_max_kw: DcKw::new(10.24),
            grid_charge_max_kw: DcKw::new(9.472),
            pack_idle_kw: DcKw::ZERO,
            standby_asleep_pack_kw: None,
            pv_to_battery: EfficiencyCurve::flat(1.0),
            pv_to_grid: EfficiencyCurve::flat(1.0),
            battery_to_grid: EfficiencyCurve::flat(1.0),
            grid_to_battery: EfficiencyCurve::flat(1.0),
            soc_floor: 0.20,
            soc_ceiling: 0.80,
            energy_step_kwh: DcKwh::new(0.32),
            action_step_kw: AcKw::new(1.2),
            reserve_headroom_kwh: DcKwh::ZERO,
            terminal: TerminalValue {
                czk_per_kwh: CzkPerKwh::new(7.974),
            },
        }
    }

    fn hourly(sell: &[f64], pv_kw: f64, load_kw: f64) -> Vec<Slot> {
        sell.iter()
            .enumerate()
            .map(|(i, &price_sell)| Slot {
                mtu: Mtu {
                    start: T0 + i as i64 * HOUR,
                    hours: Hours::new(1.0),
                },
                price_sell: CzkPerKwh::new(price_sell),
                price_buy: CzkPerKwh::new(5.0),
                pv_kw: DcKw::new(pv_kw),
                load_kw: AcKw::new(load_kw),
            })
            .collect()
    }

    fn quarter_hours(count: usize, price_sell: f64) -> Vec<Slot> {
        (0..count)
            .map(|i| Slot {
                mtu: Mtu {
                    start: T0 + i as i64 * Q,
                    hours: Hours::new(0.25),
                },
                price_sell: CzkPerKwh::new(price_sell),
                price_buy: CzkPerKwh::new(5.0),
                pv_kw: DcKw::ZERO,
                load_kw: AcKw::ZERO,
            })
            .collect()
    }

    fn problem(slots: Vec<Slot>, initial_soc: f64, params: Params) -> Problem {
        let initial_energy_kwh = params.capacity_kwh * initial_soc;
        let now = slots.first().map(|slot| slot.mtu.start).unwrap_or(T0);
        Problem {
            slots,
            initial_energy_kwh,
            now,
            params,
            reserve: None,
            duty: None,
        }
    }

    fn floor_kwh(params: &Params) -> DcKwh {
        params.capacity_kwh * params.soc_floor
    }

    fn ceiling_kwh(params: &Params) -> DcKwh {
        params.capacity_kwh * params.soc_ceiling
    }

    fn export_levels(plan: &Plan) -> Vec<AcKw> {
        plan.steps
            .iter()
            .filter_map(|step| match step.action {
                Action::Export { kw } => Some(kw),
                _ => None,
            })
            .collect()
    }

    // Horizon and price plumbing.
    #[test]
    fn horizon_edge_is_the_last_published_mtu() {
        let slots = hourly(&[1.0, 1.0, 1.0, 1.0], 0.0, 0.0);
        let last = slots.last().expect("slots");
        let expected_end = last.mtu.start + (last.mtu.hours.get() * 3600.0) as i64;

        let plan = solve(&problem(slots, 0.5, params())).expect("solve");

        assert_eq!(plan.horizon_end, expected_end);
        assert_eq!(plan.steps.len(), 4);
    }

    #[test]
    fn dst_day_does_not_assume_ninety_six_mtus() {
        // A 23-hour civil day has 92 quarter-hour MTUs, a 25-hour one has 100. Nothing in
        // the solver may assume 96.
        for count in [92usize, 100] {
            let slots = quarter_hours(count, 0.5);
            let plan = solve(&problem(slots, 0.5, params())).expect("solve");

            assert_eq!(plan.steps.len(), count);
            assert_eq!(plan.horizon_end, T0 + count as i64 * Q);
        }
    }

    #[test]
    fn empty_horizon_is_an_error() {
        let err = solve(&problem(Vec::new(), 0.5, params())).expect_err("empty horizon");
        assert!(matches!(err, PlanError::EmptyHorizon), "got {err:?}");
    }

    #[test]
    fn the_first_mtu_is_planned_for_the_part_still_ahead() {
        // The horizon starts at the MTU containing `now`, so a plan computed halfway through
        // it must not count the full quarter hour of export.
        let slots = hourly(&[20.0], 0.0, 0.0);
        let mut full = problem(slots.clone(), 0.70, params());
        full.now = slots[0].mtu.start;
        let mut half = problem(slots, 0.70, params());
        half.now = half.slots[0].mtu.start + 1800; // 30 min into a 1 h MTU

        let full = solve(&full).expect("full");
        let half = solve(&half).expect("half");

        assert!(
            (half.steps[0].ac_kwh.get() - full.steps[0].ac_kwh.get() / 2.0).abs() < 1e-9,
            "half an MTU must move half the AC: {} vs {}",
            half.steps[0].ac_kwh,
            full.steps[0].ac_kwh
        );
        assert!(
            (half.expected_net_czk.get()
                - (full.expected_net_czk.get() - full.steps[0].net_czk.get() / 2.0))
                .abs()
                < 1e-6,
            "the first MTU's revenue must be scaled too: {} vs {}",
            half.expected_net_czk,
            full.expected_net_czk
        );
    }

    #[test]
    fn a_measurement_outside_the_band_is_planned_as_measured() {
        // Below the floor: the plan must know the pack is at 15 %, not lift it to 20 %. It may
        // still not export there, and with a terminal below the buy price it just holds.
        let mut cheap = params();
        cheap.terminal = TerminalValue {
            czk_per_kwh: CzkPerKwh::new(4.0),
        };
        // One MTU: with two, buying at 5 to sell at 20 below the floor is a valid trade and
        // the plan legitimately imports first. The point here is only the starting energy.
        let below =
            solve(&problem(hourly(&[20.0], 0.0, 0.0), 0.15, cheap)).expect("below the floor");
        assert!(
            !below
                .steps
                .iter()
                .any(|step| matches!(step.action, Action::Export { .. })),
            "exported while below the floor: {:?}",
            below.steps
        );
        assert!(
            (below.steps[0].energy_after_kwh - DcKwh::new(4.8))
                .abs()
                .get()
                < 1e-9,
            "the plan did not start from the measured 4.8 kWh: {}",
            below.steps[0].energy_after_kwh
        );

        // Above the ceiling: the extra energy is real and can be sold, so the walk must start
        // at 28.8 kWh rather than pretend the pack is at 25.6.
        // Terminal 7.974, 20.0 CZK MTU: the extra energy is worth selling.
        let above = solve(&problem(hourly(&[20.0; 2], 0.0, 0.0), 0.90, params()))
            .expect("above the ceiling");
        assert!(
            matches!(above.steps[0].action, Action::Export { kw } if kw > AcKw::ZERO),
            "did not sell the energy above the ceiling: {:?}",
            above.steps[0].action
        );
        assert!(
            above.steps[0].energy_after_kwh < DcKwh::new(28.8),
            "the plan started from the ceiling instead of the measured energy"
        );
    }

    // The reserve boundary: one instant, one energy bound, priced by the DP.
    /// Six hourly MTUs with the given sell prices, no PV, no load, and a buy price high
    /// enough that no test can hide an import behind an arbitrage.
    fn days(prices: &[f64]) -> Vec<Slot> {
        prices
            .iter()
            .enumerate()
            .map(|(i, &price_sell)| Slot {
                mtu: Mtu {
                    start: T0 + i as i64 * HOUR,
                    hours: Hours::new(1.0),
                },
                price_sell: CzkPerKwh::new(price_sell),
                price_buy: CzkPerKwh::new(20.0),
                pv_kw: DcKw::ZERO,
                load_kw: AcKw::ZERO,
            })
            .collect()
    }

    fn reserved(
        slots: Vec<Slot>,
        initial_soc: f64,
        params: Params,
        deadline: i64,
        target: DcKwh,
    ) -> Problem {
        let mut problem = problem(slots, initial_soc, params);
        problem.reserve = Some(Reserve {
            deadline,
            max_energy_kwh: target,
        });
        problem
    }

    fn reserve_params(kwh: f64) -> Params {
        let mut params = params();
        params.reserve_headroom_kwh = DcKwh::new(kwh);
        params
    }

    #[test]
    fn without_a_boundary_the_pack_is_held() {
        // 3.0 CZK before the horizon and 6.0 at one slot: both below the terminal 7.974, so
        // the plan banks the energy. This is the control for the tests below.
        let plan = solve(&problem(
            days(&[3.0, 6.0, 5.0, 5.0, 5.0, 5.0]),
            0.75,
            params(),
        ))
        .expect("solve");

        assert!(
            export_levels(&plan).is_empty(),
            "sold without a boundary: {:?}",
            plan.steps
                .iter()
                .map(|step| step.action)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_boundary_sells_the_buffer_in_the_best_mtu_before_the_deadline() {
        // 75 % = 24.0 kWh against a 20.6 kWh target: 3.4 kWh must leave before 03:00, and the
        // level grid puts the first reachable level at 20.48. The best price before the
        // deadline is slot 1 (6.0), so that is where the sale belongs — not the cheapest slot
        // and not the one the clock happens to be in.
        let plan = solve(&reserved(
            days(&[3.0, 6.0, 5.0, 5.0, 5.0, 5.0]),
            0.75,
            reserve_params(5.0),
            T0 + 3 * HOUR,
            DcKwh::new(20.6),
        ))
        .expect("solve");

        assert!(
            matches!(plan.steps[0].action, Action::Idle),
            "sold before the best price: {:?}",
            plan.steps[0].action
        );
        assert!(
            matches!(plan.steps[1].action, Action::Export { .. }),
            "did not sell in the best MTU before the deadline: {:?}",
            plan.steps[1].action
        );
        assert!(
            plan.steps[2].energy_after_kwh <= DcKwh::new(20.48) + DcKwh::new(1e-9),
            "the boundary was not met: {} kWh",
            plan.steps[2].energy_after_kwh
        );
        // The action ladder sells in 1.2 kW rungs, so the compliant landing is 3.6 kW out
        // (20.4 kWh) rather than the 3.4 kWh the target alone asks for.
        let shed = plan.steps[1].battery_out_kwh;
        assert!(
            shed >= DcKwh::new(3.4) && shed <= DcKwh::new(4.0),
            "shed {shed} kWh, not the minimum the boundary needs"
        );
        assert_eq!(
            plan.steps[1].reason.kind(),
            "reserve_headroom",
            "the sale says the price decided it: {}",
            plan.steps[1].reason.describe()
        );
    }

    #[test]
    fn the_boundary_can_be_met_by_not_charging_instead() {
        // PV all afternoon at 6 kW and a boundary on the last slot: the DP may either sell
        // what it stored or refuse to store it, and the cheaper of the two wins. With the
        // terminal above every price it stores and then sells the surplus.
        let mut slots = days(&[3.0, 3.0, 3.0, 3.0, 3.0, 3.0]);
        for slot in &mut slots[..3] {
            slot.pv_kw = DcKw::new(6.0);
        }
        let plan = solve(&reserved(
            slots,
            0.50,
            reserve_params(5.0),
            T0 + 4 * HOUR,
            DcKwh::new(20.6),
        ))
        .expect("solve");

        assert!(
            plan.steps[3].energy_after_kwh <= DcKwh::new(20.48) + DcKwh::new(1e-9),
            "the boundary was not met with PV to spare: {} kWh",
            plan.steps[3].energy_after_kwh
        );
    }

    #[test]
    fn the_boundary_never_buys_its_way_to_the_target() {
        // A pack below the target is a satisfied boundary: buying to reach it would pay for
        // headroom nothing needs.
        let plan = solve(&reserved(
            days(&[9.0, 9.0, 9.0, 9.0, 9.0, 9.0]),
            0.50,
            reserve_params(5.0),
            T0 + 3 * HOUR,
            DcKwh::new(20.6),
        ))
        .expect("solve");

        assert!(
            !plan
                .steps
                .iter()
                .any(|step| matches!(step.action, Action::Import { .. })),
            "bought to reach the reserve target: {:?}",
            plan.steps
                .iter()
                .map(|step| step.action)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_deadline_past_the_horizon_changes_nothing() {
        let plan = solve(&reserved(
            days(&[3.0, 6.0, 5.0, 5.0, 5.0, 5.0]),
            0.75,
            reserve_params(5.0),
            T0 + 24 * HOUR,
            DcKwh::new(20.6),
        ))
        .expect("solve");

        assert!(
            export_levels(&plan).is_empty(),
            "sold for a deadline the horizon never reaches: {:?}",
            plan.steps
                .iter()
                .map(|step| step.action)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_marginal_at_the_boundary_is_a_price_not_the_penalty() {
        // The step that lands on the target reports "nothing more storable here" (0), like the
        // ceiling, instead of the −10¹² the clamped row holds.
        let plan = solve(&reserved(
            days(&[3.0, 6.0, 5.0, 5.0, 5.0, 5.0]),
            0.75,
            reserve_params(5.0),
            T0 + 3 * HOUR,
            DcKwh::new(20.6),
        ))
        .expect("solve");

        // Step 2 starts just under the target, so the forward difference has 0.08 kWh of
        // headroom left to read: the terminal value, not −10¹².
        let marginal = plan.steps[2].marginal_czk_per_kwh.get();
        assert!(
            marginal > 0.0 && marginal < 100.0,
            "the boundary leaked its penalty into the price: {marginal}"
        );
    }

    // Physics and bounds.
    #[test]
    fn never_exports_below_soc_floor() {
        let params = params();
        let floor = floor_kwh(&params);
        let initial_soc = params.soc_floor;

        let plan =
            solve(&problem(hourly(&[20.0; 4], 0.0, 0.0), initial_soc, params)).expect("solve");

        assert!(
            !matches!(plan.steps[0].action, Action::Export { .. }),
            "exported from a pack already at the floor: {:?}",
            plan.steps[0].action
        );
        for step in &plan.steps {
            assert!(
                step.energy_after_kwh >= floor - DcKwh::new(1e-9),
                "energy {:0.4} kWh fell below the floor {floor:0.4}",
                step.energy_after_kwh
            );
        }
    }

    #[test]
    fn never_charges_above_soc_ceiling() {
        let params = params();
        let ceiling = ceiling_kwh(&params);
        let initial_soc = params.soc_ceiling;

        let plan =
            solve(&problem(hourly(&[0.0; 4], 12.0, 0.0), initial_soc, params)).expect("solve");

        for step in &plan.steps {
            assert!(
                step.energy_after_kwh <= ceiling + DcKwh::new(1e-9),
                "energy {:0.4} kWh rose above the ceiling {ceiling:0.4}",
                step.energy_after_kwh
            );
        }
    }

    #[test]
    fn export_respects_max_power_kw() {
        let params = params();
        let max = params.max_power_kw;

        let plan = solve(&problem(hourly(&[20.0; 4], 0.0, 0.0), 0.70, params)).expect("solve");

        let levels = export_levels(&plan);
        assert!(
            !levels.is_empty(),
            "20 CZK/kWh against a 7.974 terminal with a 70 % pack must export"
        );
        for kw in levels {
            assert!(
                kw > AcKw::ZERO && kw <= max + AcKw::new(1e-9),
                "export {kw} outside (0, {max}]"
            );
        }
    }

    #[test]
    fn pack_power_limit_bounds_both_directions() {
        // 200 A at ~51.2 V ≈ 10.24 kW DC per direction is the pack's own limit, not the
        // 12 kW AC interface rating. A command may ask for the full interface and still get
        // only what the pack can move — in both directions.
        let params = params();
        // Fixture sanity only — the two ratings live in different domains, which is why
        // this compares raw numbers instead of the newtypes.
        assert!(params.battery_discharge_max_kw.get() < params.max_power_kw.get());
        let slots = hourly(&[20.0], 0.0, 0.0);
        let slot = &slots[0];

        // Ideal curves: 12 kW commanded from a full pack delivers 10.24 kWh AC per hour.
        let flow = next_energy(
            DcKwh::new(25.0),
            slot,
            Action::Export {
                kw: AcKw::new(12.0),
            },
            &params,
        );
        assert!(
            (flow.ac_out_kwh - AcKwh::new(10.24)).abs().get() < 1e-9,
            "a 12 kW command must deliver only 10.24 kWh AC per hour, got {}",
            flow.ac_out_kwh
        );

        // The limit sits on the DC side: 10.24 kW DC out through a 0.9 path is 9.216 AC,
        // not 10.8 (which is what capping the delivered AC at 12 would have allowed).
        let mut lossy = params.clone();
        lossy.battery_to_grid = EfficiencyCurve::flat(0.9);
        let flow = next_energy(
            DcKwh::new(25.0),
            slot,
            Action::Export {
                kw: AcKw::new(12.0),
            },
            &lossy,
        );
        assert!(
            (flow.ac_out_kwh - AcKwh::new(10.24 * 0.9)).abs().get() < 1e-9,
            "the pack limit must bind before `battery_to_grid`, got {}",
            flow.ac_out_kwh
        );

        // Same bound on the charge side, but the grid charger's 185 A (≈9.47 kW) is below the
        // pack's 10.24 kW, so a 12 kW purchase deposits 9.472 kWh DC per hour and the pack
        // limit is never reached by a grid charge alone.
        let flow = next_energy(
            DcKwh::new(6.4),
            slot,
            Action::Import {
                kw: AcKw::new(12.0),
            },
            &params,
        );
        let deposited = flow.energy_after_kwh - DcKwh::new(6.4);
        assert!(
            (deposited - DcKwh::new(9.472)).abs().get() < 1e-9,
            "a 12 kW purchase must deposit only the charger's 9.472 kWh DC per hour, got {deposited}"
        );
    }

    #[test]
    fn the_grid_charger_limit_is_independent_of_the_pack_limit() {
        // A smaller charger (5 kW) caps the deposit even though the pack could take 10.24.
        let mut params = params();
        params.grid_charge_max_kw = DcKw::new(5.0);
        let slot = hourly(&[0.0], 0.0, 0.0).remove(0);
        let flow = next_energy(
            DcKwh::new(6.4),
            &slot,
            Action::Import {
                kw: AcKw::new(12.0),
            },
            &params,
        );
        let deposited = flow.energy_after_kwh - DcKwh::new(6.4);
        assert!(
            (deposited - DcKwh::new(5.0)).abs().get() < 1e-9,
            "the 5 kW charger must bind before the 10.24 kW pack: got {deposited}"
        );
    }

    #[test]
    fn the_two_battery_rate_limits_are_directional() {
        // `battery_discharge_kw` and `battery_charge_kw` are separate knobs: lowering one
        // must leave the other direction at the pack's rated rate. Both are DC-side caps.
        let mut discharging = params();
        discharging.battery_discharge_max_kw = DcKw::new(5.0);
        let slot = hourly(&[20.0], 0.0, 0.0).remove(0);

        let flow = next_energy(
            DcKwh::new(25.0),
            &slot,
            Action::Export {
                kw: AcKw::new(12.0),
            },
            &discharging,
        );
        assert!(
            (flow.ac_out_kwh - AcKwh::new(5.0)).abs().get() < 1e-9,
            "a 5 kW discharge limit must cap the export, got {}",
            flow.ac_out_kwh
        );

        let flow = next_energy(
            DcKwh::new(6.4),
            &slot,
            Action::Import {
                kw: AcKw::new(12.0),
            },
            &discharging,
        );
        let deposited = flow.energy_after_kwh - DcKwh::new(6.4);
        assert!(
            (deposited - DcKwh::new(9.472)).abs().get() < 1e-9,
            "the discharge knob must not throttle charging: got {deposited}"
        );

        // The charge knob is the mirror image: a 4 kW charge limit leaves discharge alone.
        let mut charging = params();
        charging.battery_charge_max_kw = DcKw::new(4.0);
        let flow = next_energy(
            DcKwh::new(6.4),
            &slot,
            Action::Import {
                kw: AcKw::new(12.0),
            },
            &charging,
        );
        let deposited = flow.energy_after_kwh - DcKwh::new(6.4);
        assert!(
            (deposited - DcKwh::new(4.0)).abs().get() < 1e-9,
            "a 4 kW charge limit must cap the deposit, got {deposited}"
        );
        let flow = next_energy(
            DcKwh::new(25.0),
            &slot,
            Action::Export {
                kw: AcKw::new(12.0),
            },
            &charging,
        );
        assert!(
            (flow.ac_out_kwh - AcKwh::new(10.24)).abs().get() < 1e-9,
            "the charge knob must not throttle discharge, got {}",
            flow.ac_out_kwh
        );
    }

    #[test]
    fn round_trip_efficiency_is_applied_on_both_sides() {
        // Four measured paths, PV on the DC side. The unit charges the pack from PV before it
        // exports (manual §5.7), so a sell MTU runs both legs: PV→pack at `pv_to_battery` and
        // pack→grid at `battery_to_grid`; only DC the pack refuses goes direct at
        // `pv_to_grid`. `Flow` reports the metered AC and the next state, so the net pack
        // change is recovered as `E' - E`.
        let slot = |pv_kw: f64, load_kw: f64| Slot {
            mtu: Mtu {
                start: T0,
                hours: Hours::new(1.0),
            },
            price_sell: CzkPerKwh::new(1.0),
            price_buy: CzkPerKwh::new(5.0),
            pv_kw: DcKw::new(pv_kw),
            load_kw: AcKw::new(load_kw),
        };

        let mut lossy = params();
        lossy.pv_to_battery = EfficiencyCurve::flat(0.95);
        lossy.pv_to_grid = EfficiencyCurve::flat(0.97);
        lossy.battery_to_grid = EfficiencyCurve::flat(0.9);
        lossy.grid_to_battery = EfficiencyCurve::flat(0.9);

        // No PV: the whole 6 kWh export comes out of the pack at `battery_to_grid`.
        let flow = next_energy(
            DcKwh::new(20.0),
            &slot(0.0, 0.0),
            Action::Export { kw: AcKw::new(6.0) },
            &lossy,
        );
        assert!((flow.ac_out_kwh - AcKwh::new(6.0)).abs().get() < 1e-9);
        assert!(flow.ac_in_kwh.abs().get() < 1e-9);
        let pack_out = DcKwh::new(20.0) - flow.energy_after_kwh;
        assert!(
            (pack_out - DcKwh::new(6.0 / 0.9)).abs().get() < 1e-9,
            "pack outflow must carry 0.9: got {pack_out}"
        );

        // PV covers the load, then charges the pack before anything reaches the meter; the
        // export target is met by the pack plus the PV the pack could not take. With 10 kW
        // of PV and 5.6 kWh of headroom, the pack absorbs 5.6 kWh from PV and discharges
        // 3.353 kWh to the grid, so the net pack change is 2.247 kWh.
        let flow = next_energy(
            DcKwh::new(20.0),
            &slot(10.0, 1.0),
            Action::Export { kw: AcKw::new(6.0) },
            &lossy,
        );
        assert!((flow.ac_out_kwh - AcKwh::new(6.0)).abs().get() < 1e-9);
        let spare_dc: f64 = 10.0 - 1.0 / 0.97;
        let pv_charge = (spare_dc * 0.95).min(5.6); // headroom binds
        let spill_dc = spare_dc - pv_charge / 0.95;
        let pv_export = spill_dc * 0.97;
        let pack_out = (7.0 - 1.0 - pv_export) / 0.9;
        let pack_net = flow.energy_after_kwh - DcKwh::new(20.0);
        assert!(
            (pack_net - DcKwh::new(pv_charge - pack_out)).abs().get() < 1e-9,
            "PV charge minus export discharge must be the net pack change: got {pack_net}"
        );

        // PV is short of the export target: the pack still absorbs what PV offers and then
        // covers the rest of the target, so both legs run in the same MTU.
        let flow = next_energy(
            DcKwh::new(20.0),
            &slot(4.0, 1.0),
            Action::Export { kw: AcKw::new(6.0) },
            &lossy,
        );
        assert!((flow.ac_out_kwh - AcKwh::new(6.0)).abs().get() < 1e-9);
        let spare_dc: f64 = 4.0 - 1.0 / 0.97;
        let pack_net = flow.energy_after_kwh - DcKwh::new(20.0);
        let want = spare_dc * 0.95 - 6.0 / 0.9;
        assert!(
            (pack_net - DcKwh::new(want)).abs().get() < 1e-9,
            "PV charge minus the full export discharge must be the net pack change: got {pack_net}"
        );

        // Idle with PV and no load: the pack takes the surplus only up to its ceiling —
        // 20.0 kWh in a 25.6 kWh pack leaves 5.6 kWh of headroom — and the rest goes out
        // through the meter. A hold is a decision about the pack, never about the sun.
        let flow = next_energy(DcKwh::new(20.0), &slot(10.0, 0.0), Action::Idle, &lossy);
        assert!(
            ((flow.energy_after_kwh - DcKwh::new(20.0)) - DcKwh::new(5.6))
                .abs()
                .get()
                < 1e-9,
            "expected to stop at the ceiling, got {}",
            flow.energy_after_kwh
        );
        let absorbed_dc = 5.6 / 0.95;
        let overflow_ac = (10.0 - absorbed_dc) * 0.97;
        assert!(
            (flow.ac_out_kwh - AcKwh::new(overflow_ac)).abs().get() < 1e-9,
            "the overflow must leave through the meter: got {} expected {overflow_ac}",
            flow.ac_out_kwh
        );

        // Import charges through `grid_to_battery`, on top of any PV.
        let flow = next_energy(
            DcKwh::new(20.0),
            &slot(0.0, 0.0),
            Action::Import { kw: AcKw::new(6.0) },
            &lossy,
        );
        assert!((flow.ac_in_kwh - AcKwh::new(6.0)).abs().get() < 1e-9);
        assert!(
            ((flow.energy_after_kwh - DcKwh::new(20.0)) - DcKwh::new(6.0 * 0.9))
                .abs()
                .get()
                < 1e-9
        );

        // Idle, no PV, load 1 kW for 1 h: the **grid** carries the load, not the pack. A
        // hold writes its TOU target at the ceiling, and with the measured SOC below it that
        // target holds the pack (measured 2026-12-06: 76 W imported, 55 W out of the pack).
        // So the meter shows the load and the pack does not move for it.
        let flow = next_energy(DcKwh::new(20.0), &slot(0.0, 1.0), Action::Idle, &lossy);
        assert!(
            (flow.ac_in_kwh - AcKwh::new(1.0)).abs().get() < 1e-9,
            "the hold's load must be imported: got {}",
            flow.ac_in_kwh
        );
        assert!(
            (flow.ac_out_kwh - AcKwh::ZERO).abs().get() < 1e-9,
            "nothing is sold: got {}",
            flow.ac_out_kwh
        );
        assert!(
            (flow.energy_after_kwh - DcKwh::new(20.0)).abs().get() < 1e-9,
            "a hold leaves the pack where it was: got {}",
            flow.energy_after_kwh
        );

        // The same MTU as a sell: now the load does come out of the pack, because a sale
        // runs the plant off the battery.
        let flow = next_energy(
            DcKwh::new(20.0),
            &slot(0.0, 1.0),
            Action::Export { kw: AcKw::new(0.0) },
            &lossy,
        );
        assert!(
            (flow.energy_after_kwh - DcKwh::new(20.0 - 1.0 / 0.9))
                .abs()
                .get()
                < 1e-9,
            "a sell pays for the load in pack-side kWh: got {}",
            flow.energy_after_kwh
        );
    }

    #[test]
    fn efficiency_curve_is_linear_between_knots() {
        let curve = EfficiencyCurve::<DcKw, DcKw>::new(vec![
            (DcKw::new(0.0), 1.0),
            (DcKw::new(6.0), 0.9),
            (DcKw::new(12.0), 0.8),
        ])
        .expect("curve");

        for (kw, want) in [
            (0.0, 1.0),
            (3.0, 0.95),
            (6.0, 0.9),
            (9.0, 0.85),
            (12.0, 0.8),
        ] {
            let got = curve.at(DcKw::new(kw));
            assert!((got - want).abs() < 1e-12, "at({kw}) = {got}, want {want}");
        }
    }

    #[test]
    fn efficiency_curve_clamps_outside_the_end_knots() {
        let curve = EfficiencyCurve::<DcKw, DcKw>::new(vec![
            (DcKw::new(1.0), 0.9),
            (DcKw::new(6.0), 0.8),
            (DcKw::new(12.0), 0.7),
        ])
        .expect("curve");

        assert!((curve.at(DcKw::new(0.0)) - 0.9).abs() < 1e-12);
        assert!((curve.at(DcKw::new(-3.0)) - 0.9).abs() < 1e-12);
        assert!((curve.at(DcKw::new(12.0)) - 0.7).abs() < 1e-12);
        assert!((curve.at(DcKw::new(40.0)) - 0.7).abs() < 1e-12);
    }

    #[test]
    fn efficiency_curve_inverts_its_own_forward_map() {
        // Keyed on the input side, so a required output always costs more input.
        let curve = EfficiencyCurve::<DcKw, DcKw>::new(vec![
            (DcKw::new(0.0), 0.95),
            (DcKw::new(6.0), 0.93),
            (DcKw::new(12.0), 0.88),
        ])
        .expect("curve");

        for output_kw in [0.5, 1.2, 3.0, 6.0, 9.5, 11.9] {
            let input_kw = curve.input_for(DcKw::new(output_kw));
            assert!(
                input_kw >= DcKw::new(output_kw) - DcKw::new(1e-9),
                "input {input_kw} below output {output_kw}"
            );
            let round_trip = curve.through(input_kw);
            assert!(
                (round_trip - DcKw::new(output_kw)).abs().get() < 1e-9,
                "round trip at {output_kw}: got {round_trip}"
            );
        }

        let flat = EfficiencyCurve::<DcKw, DcKw>::flat(0.9);
        assert!(
            (flat.input_for(DcKw::new(9.0)) - DcKw::new(10.0))
                .abs()
                .get()
                < 1e-9
        );
        assert!(flat.input_for(DcKw::new(0.0)).abs().get() < 1e-9);
    }

    #[test]
    fn ladder_is_the_uniform_grid_up_to_the_interface_rating() {
        // Levels only: `k · action_step_kw` up to the inverter's AC rating, no efficiency
        // knots — those shape the routing behind a target, not the candidate set.
        let params = params();
        let ladder = ActionLadder::new(&params);

        for levels in [ladder.export_levels(), ladder.import_levels()] {
            assert_eq!(levels.len(), 11, "0 … 12 kW in 1.2 kW steps");
            assert!(levels[0].abs().get() < 1e-12, "0.0 must be present");
            assert!(
                (levels[10] - AcKw::new(12.0)).abs().get() < 1e-9,
                "top level must reach the rating: {}",
                levels[10]
            );
            for (k, kw) in levels.iter().enumerate() {
                assert!(
                    (*kw - AcKw::new(k as f64 * 1.2)).abs().get() < 1e-9,
                    "level {k} is {kw}, not on the step grid"
                );
                assert!(
                    *kw <= AcKw::new(12.0) + AcKw::new(1e-9),
                    "level {kw} past the rating"
                );
            }
            assert!(
                levels.windows(2).all(|pair| pair[0] < pair[1]),
                "levels must ascend strictly"
            );
        }
    }

    // Dispatch behaviour.
    #[test]
    fn sells_at_the_peak_when_the_pack_can_reach_it() {
        let plan = solve(&problem(
            hourly(&[1.0, 5.0, 9.0, 1.0], 0.0, 0.0),
            0.70,
            params(),
        ))
        .expect("solve");

        assert!(
            matches!(plan.steps[2].action, Action::Export { kw } if kw > AcKw::ZERO),
            "the 9.0 CZK/kWh peak was not sold: {:?}",
            plan.steps[2].action
        );
        for index in [0usize, 1, 3] {
            assert!(
                !matches!(plan.steps[index].action, Action::Export { .. }),
                "MTU {index} sold below the 7.974 terminal, got {:?}",
                plan.steps[index].action
            );
        }
    }

    #[test]
    fn a_full_pack_holds_the_battery_but_still_sells_the_surplus() {
        let params = params();
        let initial_soc = params.soc_ceiling;

        let plan =
            solve(&problem(hourly(&[0.5; 4], 10.0, 1.0), initial_soc, params)).expect("solve");

        // The decision is about the pack, which is already full: nothing to charge, nothing
        // to discharge, so the action is a hold. The money says the surplus left anyway —
        // holding must not curtail it.
        assert!(
            plan.steps[0].ac_kwh.get() > 1e-9,
            "PV surplus against a full pack must leave: {:?}",
            plan.steps[0]
        );
        assert!(
            plan.steps[0].net_czk.get() > 1e-9,
            "the surplus is sold, not thrown away: {:?}",
            plan.steps[0]
        );
    }

    #[test]
    fn a_grid_charge_block_curtails_its_surplus() {
        // The one action that runs the plant in a no-export mode: a purchase must not be
        // credited with selling the PV it is curtailing.
        let slot = Slot {
            mtu: Mtu {
                start: T0,
                hours: Hours::new(1.0),
            },
            price_sell: CzkPerKwh::new(1.0),
            price_buy: CzkPerKwh::new(5.0),
            pv_kw: DcKw::new(10.0),
            load_kw: AcKw::new(1.0),
        };

        // 25.0 kWh in a 25.6 kWh pack: 0.6 kWh of headroom, so almost all the PV spills.
        let flow = next_energy(
            DcKwh::new(25.0),
            &slot,
            Action::Import { kw: AcKw::new(6.0) },
            &params(),
        );
        assert!(
            flow.ac_out_kwh.abs().get() < 1e-9,
            "a buy curtails its surplus, got {}",
            flow.ac_out_kwh
        );

        // The same state held instead still sells it.
        let held = next_energy(DcKwh::new(25.0), &slot, Action::Idle, &params());
        assert!(
            held.ac_out_kwh.get() > 1.0,
            "a hold sells the same surplus, got {}",
            held.ac_out_kwh
        );
    }

    /// A 16 kW array against the 12 kW interface, one hour, plant load 0.117 kW.
    fn saturating_slot() -> Slot {
        Slot {
            mtu: Mtu {
                start: T0,
                hours: Hours::new(1.0),
            },
            price_sell: CzkPerKwh::new(5.0),
            price_buy: CzkPerKwh::new(5.0),
            pv_kw: DcKw::new(16.0),
            load_kw: AcKw::new(0.117),
        }
    }

    #[test]
    fn pv_above_the_export_cap_curtailed_against_a_full_pack() {
        // 25.6 kWh = the 80 % ceiling of a 32 kWh pack: no headroom, so the DC sink is shut
        // and everything above the 12 kW AC rating is refused. 16 kW − 0.117 load ≈ 15.88
        // spills, 12 exports, ~3.88 curtails.
        let flow = next_energy(
            DcKwh::new(25.6),
            &saturating_slot(),
            Action::Idle,
            &params(),
        );
        assert!(
            (flow.ac_out_kwh.get() - 12.0).abs() < 1e-6,
            "export pins at the interface rating, got {}",
            flow.ac_out_kwh
        );
        assert!(
            flow.curtailed_kwh.get() > 3.0,
            "the above-cap surplus must be counted as curtailed, got {}",
            flow.curtailed_kwh
        );
    }

    #[test]
    fn headroom_absorbs_the_above_cap_surplus() {
        // 16 kWh (50 %): 9.6 kWh of headroom under the ceiling. The pack takes 9.6 kW of the
        // 15.88 kW spill, leaving 6.28 kW to export — under the 12 kW cap, so nothing curtails.
        let flow = next_energy(
            DcKwh::new(16.0),
            &saturating_slot(),
            Action::Idle,
            &params(),
        );
        assert!(
            flow.curtailed_kwh.get() < 1e-9,
            "headroom absorbs the surplus, got {}",
            flow.curtailed_kwh
        );
        assert!(
            (flow.energy_after_kwh.get() - 25.6).abs() < 1e-6,
            "the pack fills to the ceiling, got {}",
            flow.energy_after_kwh
        );
    }

    #[test]
    fn curtailment_shadow_price_charges_the_refused_pv() {
        let slot = saturating_slot();
        let flow = next_energy(DcKwh::new(25.6), &slot, Action::Idle, &params());
        let free = money(&slot, &flow, CzkPerKwh::ZERO);
        let charged = money(&slot, &flow, CzkPerKwh::new(8.0));
        let penalty = free - charged;
        assert!(
            (penalty.get() - 8.0 * flow.curtailed_kwh.get()).abs() < 1e-6,
            "the penalty is price × curtailed, got {penalty}"
        );
        assert!(
            penalty.get() > 20.0,
            "wasting ~3.9 kWh costs real money, got {penalty}"
        );
    }

    #[test]
    fn the_curtailment_shadow_price_tracks_the_later_peak_in_the_objective() {
        // A full pack at a saturating MTU refuses ~3.9 kWh. No within-MTU action can reduce
        // that (discharging during saturation only steals export capacity from PV), so the
        // plan holds — but the objective still feels the refusal at the best later sell price.
        // Raising the later peak must raise the penalty, exactly price × curtailed.
        let p = params();
        let full = p.capacity_kwh * p.soc_ceiling;
        let saturating = saturating_slot();
        let peak = |sell: f64| Slot {
            mtu: Mtu {
                start: T0 + HOUR,
                hours: Hours::new(1.0),
            },
            price_sell: CzkPerKwh::new(sell),
            price_buy: CzkPerKwh::new(5.0),
            pv_kw: DcKw::new(0.0),
            load_kw: AcKw::new(0.117),
        };
        let net0 = |sell1: f64, expected_price: f64| {
            let plan = solve(&Problem {
                slots: vec![saturating.clone(), peak(sell1)],
                initial_energy_kwh: full,
                now: T0,
                params: p.clone(),
                reserve: None,
                duty: None,
            })
            .expect("solve");
            let step = &plan.steps[0];
            let flow = next_energy(full, &saturating, step.action, &p);
            // net = price_sell·ac_out − price_buy·ac_in − shadow·curtailed; both prices are 5.
            let expected = 5.0 * step.ac_kwh.get() - expected_price * flow.curtailed_kwh.get();
            assert!(
                (step.net_czk.get() - expected).abs() < 1e-6,
                "net {} != 5·ac − {expected_price}·curtailed = {expected}",
                step.net_czk
            );
            step.net_czk
        };
        let low = net0(6.0, 7.974); // later peak below the terminal: shadow floors at terminal
        let high = net0(15.0, 15.0); // later peak above it: shadow rides the peak
        assert!(
            high < low,
            "a higher later peak must raise the curtailment penalty: {high} vs {low}"
        );
    }

    #[test]
    fn curtailment_price_floors_at_the_terminal_when_no_higher_sell_is_ahead() {
        let slots = hourly(&[3.0, 4.0], 0.0, 0.0); // every sell below the 7.974 terminal
        let p = params();
        assert_eq!(best_later_price(&slots[1..], &p), p.terminal.czk_per_kwh);
        assert_eq!(best_later_price(&slots[2..], &p), p.terminal.czk_per_kwh);
    }

    #[test]
    fn curtailment_price_tracks_a_higher_sell_ahead() {
        let slots = hourly(&[3.0, 12.0], 0.0, 0.0);
        let p = params();
        // A 12.0 peak ahead beats the terminal: a refused kWh is priced at that peak, so the
        // shadow price rises and falls with the published curve rather than sitting at a knob.
        assert_eq!(best_later_price(&slots[1..], &p), CzkPerKwh::new(12.0));
        // Past the peak, only the terminal remains.
        assert_eq!(best_later_price(&slots[2..], &p), p.terminal.czk_per_kwh);
    }

    #[test]
    fn holds_energy_when_a_later_mtu_pays_more() {
        let plan = solve(&problem(hourly(&[1.0, 9.0], 0.0, 0.0), 0.70, params())).expect("solve");

        assert!(
            !matches!(plan.steps[0].action, Action::Export { .. }),
            "sold at 1.0 with a 9.0 MTU next: {:?}",
            plan.steps[0].action
        );
        assert!(
            matches!(plan.steps[1].action, Action::Export { kw } if kw > AcKw::ZERO),
            "did not sell the 9.0 MTU: {:?}",
            plan.steps[1].action
        );
    }

    #[test]
    fn slow_discharge_beats_burst_when_power_efficiency_is_concave() {
        // η falls faster at high power (0.98 → 0.95 → 0.80 across 0…12 kW), so spreading
        // the same energy across three equally-priced MTUs loses less than dumping it.
        let mut params = params();
        params.battery_to_grid = EfficiencyCurve::new(vec![
            (DcKw::new(0.0), 0.98),
            (DcKw::new(6.0), 0.95),
            (DcKw::new(12.0), 0.80),
        ])
        .expect("curve");
        let max = params.max_power_kw;

        let plan = solve(&problem(hourly(&[9.0; 3], 0.0, 0.0), 0.70, params)).expect("solve");

        let levels = export_levels(&plan);
        assert!(
            levels.len() >= 2,
            "dumped the pack in a single MTU: {levels:?}"
        );
        for kw in levels {
            assert!(
                kw < max - AcKw::new(1e-9),
                "exported at the power cap: {kw}"
            );
        }
    }

    #[test]
    fn buys_only_when_the_spread_clears_efficiency_and_fees() {
        // Terminal pinned below the 5.0 buy price, so the tail alone never justifies
        // importing; then one MTU that pays well above buy.
        let mut params = params();
        params.terminal = TerminalValue {
            czk_per_kwh: CzkPerKwh::new(4.0),
        };
        let initial_soc = params.soc_floor;

        let no_spread = solve(&problem(
            hourly(&[4.0; 4], 0.0, 0.0),
            initial_soc,
            params.clone(),
        ))
        .expect("solve");
        assert!(
            !no_spread
                .steps
                .iter()
                .any(|step| matches!(step.action, Action::Import { .. })),
            "imported at 5.0 to sell at 4.0: {:?}",
            no_spread.steps
        );

        let spread = solve(&problem(
            hourly(&[4.0, 12.0], 0.0, 0.0),
            initial_soc,
            params,
        ))
        .expect("solve");
        assert!(
            matches!(spread.steps[0].action, Action::Import { kw } if kw > AcKw::ZERO),
            "did not buy at 5.0 before a 12.0 MTU: {:?}",
            spread.steps[0].action
        );
    }

    // Explanation.
    #[test]
    fn marginal_value_is_monotone_in_energy() {
        let slots = hourly(&[9.0; 4], 0.0, 0.0);
        let horizon = slots.len();
        let table = build_value_table(&problem(slots, 0.70, params())).expect("value table");

        let levels = table.levels();
        assert!(levels.len() >= 2, "energy grid too coarse");
        let low = levels[0];
        let high = *levels.last().expect("levels");

        for index in 0..horizon {
            let m_low = table.marginal(index, low);
            let m_high = table.marginal(index, high);

            assert!(m_low.get().is_finite() && m_high.get().is_finite());
            assert!(
                m_low > CzkPerKwh::ZERO,
                "a stored kWh is worth nothing at {index}"
            );
            assert!(
                m_high <= m_low + CzkPerKwh::new(1e-9),
                "marginal value rises with energy at MTU {index}: {m_low} → {m_high}"
            );
        }
    }

    #[test]
    fn every_step_carries_a_reason_consistent_with_its_action() {
        let plan = solve(&problem(
            hourly(&[1.0, 5.0, 9.0, 1.0], 0.0, 0.0),
            0.70,
            params(),
        ))
        .expect("solve");

        for (index, step) in plan.steps.iter().enumerate() {
            assert!(
                step.net_czk.get().is_finite()
                    && step.marginal_czk_per_kwh.get().is_finite()
                    && step.battery_out_kwh.get().is_finite()
                    && step.energy_after_kwh.get().is_finite(),
                "step {index} carries a non-finite field"
            );

            let consistent = match (step.action, step.reason) {
                (Action::Idle, Reason::Idle | Reason::HoldForLater { .. }) => true,
                (Action::Idle, Reason::PvCannotBeStored { .. }) => true,
                (
                    Action::Export { kw },
                    Reason::PriceAboveStoredValue { .. } | Reason::PvCannotBeStored { .. },
                ) => kw > AcKw::ZERO,
                (Action::Import { kw }, Reason::BuyBelowFutureValue { .. }) => kw > AcKw::ZERO,
                _ => false,
            };
            assert!(
                consistent,
                "step {index}: {:?} explained by {:?}",
                step.action, step.reason
            );
        }
    }

    // The sleep, as measured on the plant (six December nights and the 2026-11-27/28 off
    // window): awake costs 76 W of import and 55 W out of the pack, asleep costs 22 W out
    // of the pack and no import at all.
    fn standby_params() -> Params {
        Params {
            pack_idle_kw: DcKw::new(0.055),
            standby_asleep_pack_kw: Some(DcKw::new(0.022)),
            ..params()
        }
    }

    /// The same model with the terminal value below the night buy price, so the horizon does
    /// not end in a terminal arbitrage: buying against `T` is a buy, not a sleep.
    fn night_params() -> Params {
        Params {
            terminal: TerminalValue {
                czk_per_kwh: CzkPerKwh::new(4.0),
            },
            ..standby_params()
        }
    }

    /// Dark hours with the plant's own AC draw and a night import price.
    fn night_hours(count: usize, price_sell: f64, price_buy: f64) -> Vec<Slot> {
        (0..count)
            .map(|i| Slot {
                mtu: Mtu {
                    start: T0 + i as i64 * HOUR,
                    hours: Hours::new(1.0),
                },
                price_sell: CzkPerKwh::new(price_sell),
                price_buy: CzkPerKwh::new(price_buy),
                pv_kw: DcKw::ZERO,
                load_kw: AcKw::new(0.076),
            })
            .collect()
    }

    #[test]
    fn a_dark_night_sleeps_and_saves_the_import_it_stops_paying() {
        let plan = solve(&problem(night_hours(8, 3.0, 6.0), 0.5, night_params())).expect("solve");
        let actions: Vec<Action> = plan.steps.iter().map(|step| step.action).collect();
        assert!(
            actions.iter().all(|action| *action == Action::Off),
            "every dark hour should sleep: {actions:?}"
        );
        let first = &plan.steps[0];
        assert!(
            first.ac_kwh.is_zero(),
            "a sleep imports nothing: {}",
            first.ac_kwh
        );
        assert!(
            (first.battery_out_kwh.get() - 0.022).abs() < 1e-9,
            "only the pack's own draw leaves: {}",
            first.battery_out_kwh
        );
        assert!(
            first.net_czk.get().abs() < 1e-9,
            "a sleep costs no meter money: {}",
            first.net_czk
        );

        // The same night awake is a hold, and a hold pays for its import.
        let awake = solve(&problem(
            night_hours(8, 3.0, 6.0),
            0.5,
            Params {
                terminal: TerminalValue {
                    czk_per_kwh: CzkPerKwh::new(4.0),
                },
                ..params()
            },
        ))
        .expect("solve");
        assert!(
            awake.steps.iter().all(|step| step.action == Action::Idle),
            "without a sleep the night is a hold"
        );
        assert!(
            (awake.steps[0].net_czk.get() + 0.076 * 6.0).abs() < 1e-9,
            "a hold pays 76 W at the night price: {}",
            awake.steps[0].net_czk
        );
    }

    #[test]
    fn a_hold_pays_its_import_and_leaves_the_pack_to_its_own_draw() {
        let flow = next_energy(
            DcKwh::new(16.0),
            &night_hours(1, 3.0, 6.0)[0],
            Action::Idle,
            &standby_params(),
        );
        assert!(
            (flow.ac_in_kwh.get() - 0.076).abs() < 1e-9,
            "the hold imports the load: {}",
            flow.ac_in_kwh
        );
        assert!(
            (flow.energy_after_kwh.get() - (16.0 - 0.055)).abs() < 1e-9,
            "only its own draw leaves the pack: {}",
            flow.energy_after_kwh
        );
    }

    #[test]
    fn the_sleep_refuses_the_pv_and_takes_only_its_own_draw() {
        let mut slot = night_hours(1, 3.0, 6.0)[0].clone();
        slot.pv_kw = DcKw::new(2.0);
        let flow = next_energy(DcKwh::new(16.0), &slot, Action::Off, &standby_params());
        assert!(flow.ac_out_kwh.is_zero());
        assert!(flow.ac_in_kwh.is_zero());
        assert!(
            (flow.curtailed_kwh.get() - 2.0).abs() < 1e-9,
            "the array's whole output is refused: {}",
            flow.curtailed_kwh
        );
        assert!((flow.energy_after_kwh.get() - (16.0 - 0.022)).abs() < 1e-9);
    }

    #[test]
    fn a_sale_keeps_the_plant_awake() {
        // Buy one hour, sell the next: the pack is worked, so neither MTU may sleep.
        let plan = solve(&problem(night_hours(2, 9.0, 6.0), 0.5, night_params())).expect("solve");
        let actions: Vec<Action> = plan.steps.iter().map(|step| step.action).collect();
        assert!(
            actions.iter().all(|action| *action != Action::Off),
            "a 9 CZK/kWh hour is not a night to sleep through: {actions:?}"
        );
        assert!(
            matches!(plan.steps[1].action, Action::Export { .. }),
            "the sale lands in the 9 CZK hour: {:?}",
            plan.steps[1].action
        );
    }

    #[test]
    fn forecast_pv_keeps_the_plant_awake() {
        let mut slots = night_hours(3, 3.0, 6.0);
        for slot in &mut slots {
            slot.pv_kw = DcKw::new(1.0);
        }
        let plan = solve(&problem(slots, 0.5, night_params())).expect("solve");
        assert!(
            !matches!(plan.steps[0].action, Action::Off),
            "a kWh of PV is worth more later than the standby it would cost to keep the unit up"
        );
    }

    #[test]
    fn the_sleep_is_offered_only_when_the_plant_has_a_model_for_it() {
        assert!(!action_set(&params()).contains(&Action::Off));
        assert!(action_set(&standby_params()).contains(&Action::Off));
        assert_eq!(Action::Off.kind(), "off");
        assert_eq!(Action::Off.signed_kw(), 0.0);
    }

    // --- periodic full-charge duty -----------------------------------------------------

    /// The duty's effective ceiling: 100 %, so the level grid reaches capacity.
    fn duty_params() -> Params {
        Params {
            soc_ceiling: 1.0,
            ..params()
        }
    }

    fn with_duty(mut problem: Problem, penalty_czk: f64) -> Problem {
        problem.duty = Some(FullChargeDuty {
            penalty_czk: Czk::new(penalty_czk),
        });
        problem
    }

    #[test]
    fn a_pack_at_99_percent_is_not_topped_and_buys_the_last_percent() {
        // The operator completes on telemetry 100 %, and 99 % is a 17–59 min absorption
        // plateau, not an anchor. The hinge must therefore require the full pack: from
        // 99 % the DP buys the last 0.32 kWh when the penalty covers it.
        let plan = solve(&with_duty(
            problem(hourly(&[1.0], 0.0, 0.0), 0.99, duty_params()),
            100.0,
        ))
        .expect("solve");
        let step = &plan.steps[0];
        assert!(
            matches!(step.action, Action::Import { .. }),
            "99 % must not satisfy the duty: {:?}",
            step.action
        );
        assert!(
            (step.energy_after_kwh.get() - CAPACITY).abs() < 1e-9,
            "must land at 100 %, got {}",
            step.energy_after_kwh
        );
    }

    #[test]
    fn the_hinge_buys_the_top_only_when_the_penalty_covers_it() {
        // Headroom from 80 % is 6.4 kWh; buy 10, terminal 4. Filling costs 64 CZK and adds
        // 25.6 CZK of salvage, so the penalty crosses break-even at 38.4 CZK.
        let mut params = duty_params();
        params.terminal = TerminalValue {
            czk_per_kwh: CzkPerKwh::new(4.0),
        };
        let mut slots = hourly(&[1.0], 0.0, 0.0);
        for slot in &mut slots {
            slot.price_buy = CzkPerKwh::new(10.0);
        }

        let small = solve(&with_duty(
            problem(slots.clone(), 0.80, params.clone()),
            30.0,
        ))
        .expect("solve");
        assert!(
            matches!(small.steps[0].action, Action::Idle),
            "a penalty below the cost of the top forfeits in the table: {:?}",
            small.steps[0].action
        );
        assert!((small.steps[0].energy_after_kwh.get() - 25.6).abs() < 1e-9);
        assert!(
            small.expected_net_czk.get().abs() < 1e-9,
            "no cash is spent"
        );

        let big = solve(&with_duty(problem(slots, 0.80, params), 40.0)).expect("solve");
        assert!(
            matches!(big.steps[0].action, Action::Import { .. }),
            "a penalty above the cost pays for the top: {:?}",
            big.steps[0].action
        );
        assert!(big.steps[0].energy_after_kwh.get() >= CAPACITY - 1e-9);
    }

    #[test]
    fn once_topped_the_pack_may_sell_down_without_losing_the_hinge() {
        // Touch full from PV in the first hour, then sell in the second. With the flag
        // sticky this is worth the sale at 12; if the flag reset, the 100 CZK penalty would
        // make a sale that only gains ~20 CZK look bad and the pack would hold.
        let mut params = duty_params();
        params.terminal = TerminalValue {
            czk_per_kwh: CzkPerKwh::new(10.0),
        };
        let mut slots = hourly(&[1.0, 12.0], 0.0, 0.0);
        slots[0].pv_kw = DcKw::new(10.0);
        let plan = solve(&with_duty(problem(slots, 0.80, params), 100.0)).expect("solve");
        let actions: Vec<Action> = plan.steps.iter().map(|step| step.action).collect();
        assert!(
            matches!(actions[0], Action::Idle),
            "PV charges the pack for free: {actions:?}"
        );
        assert!(
            matches!(actions[1], Action::Export { .. }),
            "a topped pack sells down: {actions:?}"
        );
        assert!(
            plan.steps[1].energy_after_kwh.get() < 25.6,
            "the sale leaves the pack below the normal band: {}",
            plan.steps[1].energy_after_kwh
        );
    }

    #[test]
    fn a_pv_charge_that_fills_the_pack_counts_as_topped_despite_pack_idle() {
        // The live model subtracts the pack's own 55 W after charging, so a charge that
        // fills the last headroom lands at capacity - 0.055 kWh. Restoring that draw is
        // what "the charge filled the pack" means; without it a real PV top would never
        // satisfy the hinge and the duty would never plan to sell afterwards.
        let mut params = duty_params();
        params.pack_idle_kw = DcKw::new(0.055);
        params.terminal = TerminalValue {
            czk_per_kwh: CzkPerKwh::new(10.0),
        };
        let mut slots = hourly(&[1.0, 12.0], 0.0, 0.0);
        slots[0].pv_kw = DcKw::new(10.0);
        for slot in &mut slots {
            slot.price_buy = CzkPerKwh::new(20.0);
        }
        let plan = solve(&with_duty(problem(slots, 0.80, params), 100.0)).expect("solve");
        let actions: Vec<Action> = plan.steps.iter().map(|step| step.action).collect();
        assert!(
            (plan.steps[0].energy_after_kwh.get() - (CAPACITY - 0.055)).abs() < 1e-9,
            "got {}",
            plan.steps[0].energy_after_kwh
        );
        assert!(
            matches!(actions[0], Action::Idle),
            "no paid top is needed when PV fills the pack: {actions:?}"
        );
        assert!(
            matches!(actions[1], Action::Export { .. }),
            "the pack counts as topped despite the idle draw: {actions:?}"
        );
    }

    #[test]
    fn the_duty_rejects_a_bad_penalty_or_a_lowered_ceiling() {
        let slots = hourly(&[1.0], 0.0, 0.0);
        let normal = problem(slots, 0.5, params());
        assert!(
            matches!(
                build_value_table(&with_duty(normal.clone(), 100.0)),
                Err(PlanError::InvalidParams(_))
            ),
            "a duty with the normal 80 % ceiling cannot reach full"
        );
        assert!(
            matches!(
                build_value_table(&with_duty(normal.clone(), -1.0)),
                Err(PlanError::InvalidParams(_))
            ),
            "a negative penalty is a wiring error"
        );
        assert!(
            matches!(
                build_value_table(&with_duty(normal.clone(), f64::NAN)),
                Err(PlanError::InvalidParams(_))
            ),
            "a non-finite penalty is a wiring error"
        );

        // A zero penalty is the off switch for the hinge: no requirement on the ceiling.
        let plain = solve(&normal).expect("solve");
        let zero = solve(&with_duty(normal, 0.0)).expect("solve");
        let a: Vec<Action> = plain.steps.iter().map(|s| s.action).collect();
        let b: Vec<Action> = zero.steps.iter().map(|s| s.action).collect();
        assert_eq!(a, b);
    }

    #[test]
    fn a_pack_already_at_full_starts_topped() {
        let plan = solve(&with_duty(
            problem(hourly(&[1.0], 0.0, 0.0), 1.0, duty_params()),
            100.0,
        ))
        .expect("solve");
        assert!(
            matches!(plan.steps[0].action, Action::Idle),
            "a full pack with no headroom and a low sell price holds: {:?}",
            plan.steps[0].action
        );
        assert!((plan.steps[0].energy_after_kwh.get() - CAPACITY).abs() < 1e-9);
    }
}
