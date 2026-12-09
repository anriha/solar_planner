//! `PlannerActor`: once a minute, turn telemetry + the horizon + directives into a plan.
//!
//! # Contract
//!
//! * One [`Tick`] is one planning cycle: read the directives, read the measured state of
//!   charge, make sure the horizon is fresh, solve, publish.
//! * **The solve never waits on the network.** The horizon refreshes on its own schedule;
//!   a stale window is a legal input, and a failed refresh only costs freshness.
//! * The plan is published through `StateActor`, so it rides on every WebSocket frame.
//!   Withdrawing it (`Update::Plan(None)`) is how "the planner is off" is expressed.
//! * Device facts (pack capacity, pack power limit) are constants here: they change when
//!   the hardware does, not when a policy does. Policy lives in [`Directives`], and so do
//!   the four measured efficiency curves — they are measurements of this plant, retunable
//!   from HA one point at a time.

use kameo::Actor;
use kameo::actor::ActorRef;
use kameo::message::Message;
use kameo::prelude::Context;
use std::collections::BTreeMap;
use thiserror::Error;

use crate::bus::{BusActor, WriteRegister};
use crate::decode::Value;
use crate::directives::{Directives, DirectivesActor, GetCurrent, PathCurve};
use crate::planner::actuator::{self, ActuatorParams};
use crate::planner::forecast::PvSource;
use crate::planner::governor::{self, GovernorParams};
use crate::planner::horizon::{HorizonActor, HorizonError, HorizonParams};
use crate::planner::price::PriceSource;
use crate::planner::reserve;
use crate::planner::{
    Action, BOOTSTRAP_TERMINAL_CZK_PER_KWH, CAPACITY_KWH, EfficiencyCurve, Params, Plan, PlanError,
    Problem, Share, TerminalValue, solve,
};
use crate::state::{GetState, StateActor, Update};
use crate::telemetry::{ExtractError, PlanningSignals};
use crate::units::{AcKw, CzkPerKwh, DcKw, DcKwh, Quantity};

/// Reg 128's 185 A at the same ~51.2 V; the grid charger is below the pack's own limit.
/// The pack's two rates are **policy** now (`Directives::battery_discharge_kw` /
/// `battery_charge_kw`), not constants; this charger ceiling is still hardware.
const GRID_CHARGE_MAX_KW: f64 = 9.472;
/// The plant's own **AC** draw while the inverter is awake: what the meter carries,
/// measured 76 W over six December nights (register 607; the 8-hour import counter agrees
/// at 0.600 kWh). The pack's own 55 W is separate ([`PACK_IDLE_KW`]) — it does not cross
/// the meter. The on-site computer sits on another supply and keeps running while the
/// plant sleeps, so it is not part of this number.
const PLANT_LOAD_KW: f64 = 0.076;
/// The pack's own draw while the inverter is awake, kW DC. Measured median 55 W (register
/// 590) and 0.4–0.5 kWh per 8-hour night on the discharge counter.
const PACK_IDLE_KW: f64 = 0.055;
/// The pack's own draw while the inverter is asleep, kW DC. Measured 22 W over the
/// 2026-11-27/28 off window, with the grid meter and the load port both at zero.
const STANDBY_ASLEEP_PACK_KW: f64 = 0.022;
/// Measured PV above which a planned sleep is vetoed, W. The array's first light is tens of
/// watts, so this only fires when the forecast said dark and the plant disagrees by an
/// order of magnitude — the case a sleeping unit cannot see for itself.
const SLEEP_PV_VETO_W: f64 = 200.0;
/// Bootstrap terminal value, used until the price cache has produced a measured one.
const TERMINAL_CZK_PER_KWH: f64 = BOOTSTRAP_TERMINAL_CZK_PER_KWH;

/// How often the actor re-plans.
pub const PLANNER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the actuator may keep executing an old plan when solves stop succeeding. A
/// healthy planner produces one every minute; ten minutes of silence means something is
/// wrong, and the inverter is put in the safe state instead of following a stale schedule.
pub const DISARM_AFTER_SECS: i64 = 600;

#[derive(Debug, Error)]
pub enum PlannerError {
    #[error("the planner is disabled by directives")]
    Disabled,
    #[error("the planner is disarmed by directives")]
    Disarmed,
    #[error("state actor unavailable")]
    State,
    #[error("directives actor unavailable")]
    Directives,
    #[error("no battery reading yet: {0}")]
    Signals(#[from] ExtractError),
    #[error(transparent)]
    Horizon(#[from] HorizonError),
    #[error(transparent)]
    Solve(#[from] PlanError),
}

/// Device physics + the directives' policy, as the DP wants it.
///
/// `terminal` is passed in rather than computed here: it is a statistic over the price
/// history, which the horizon owns, and deriving it from anything else would mean a second
/// copy of the rule.
///
/// The four curves come from [`Directives`] as editable `(power, η)` points, so a
/// measurement corrected from HA is what the next solve prices — no rebuild, no restart.
/// The two pack rates are policy too: the plan is bounded by what the operator says the
/// battery may move, which is how a pack-protecting `battery_discharge_kw` reaches the DP.
pub fn device_params(directives: &Directives, terminal: TerminalValue) -> Params {
    Params {
        capacity_kwh: DcKwh::new(CAPACITY_KWH),
        max_power_kw: AcKw::new(directives.max_power_kw),
        battery_discharge_max_kw: DcKw::new(directives.battery_discharge_kw),
        battery_charge_max_kw: DcKw::new(directives.battery_charge_kw),
        grid_charge_max_kw: DcKw::new(GRID_CHARGE_MAX_KW),
        pack_idle_kw: DcKw::new(PACK_IDLE_KW),
        // The same switch the operator uses to forbid sleeping: no number, no Off action.
        standby_asleep_pack_kw: directives
            .standby_enabled
            .then(|| DcKw::new(STANDBY_ASLEEP_PACK_KW)),
        pv_to_battery: curve(&directives.pv_to_battery),
        pv_to_grid: curve(&directives.pv_to_grid),
        battery_to_grid: curve(&directives.battery_to_grid),
        grid_to_battery: curve(&directives.grid_to_battery),
        soc_floor: directives.soc_floor.get() / 100.0,
        soc_ceiling: directives.soc_ceiling.get() / 100.0,
        energy_step_kwh: DcKwh::new(directives.energy_step_kwh),
        action_step_kw: AcKw::new(directives.action_step_kw),
        reserve_headroom_kwh: DcKwh::new(directives.reserve_headroom_kwh),
        share: sharing(directives),
        terminal,
    }
}

/// The sharing regime from policy, or `None` while it is off (the winter default).
///
/// The key arrives as a percentage because that is what the entity shows; the solver wants a
/// fraction. `Directives::apply` keeps it in `(0, 100]`, so the division cannot produce the
/// zero or negative key [`crate::planner::validate_params`] rejects.
fn sharing(directives: &Directives) -> Option<Share> {
    directives.sharing_enabled.then(|| Share {
        value: CzkPerKwh::new(directives.share_value_czk.get()),
        key: directives.share_key_pct.get() / 100.0,
    })
}

/// Directives hold the curve as percent pairs; the solver wants fractions. Infallible:
/// `Directives::apply` and the file loader both reject a curve that would fail here.
fn curve<I: Quantity, O: Quantity>(path: &PathCurve) -> EfficiencyCurve<I, O> {
    let points = path
        .fractions()
        .into_iter()
        .map(|(kw, efficiency)| (I::from_f64(kw), efficiency))
        .collect();
    EfficiencyCurve::new(points).expect("directives are validated on the way in")
}

/// The terminal value to solve with before the price cache has measured one.
pub fn bootstrap_terminal() -> TerminalValue {
    TerminalValue {
        czk_per_kwh: CzkPerKwh::new(TERMINAL_CZK_PER_KWH),
    }
}

/// The actuator's slice of policy: the SOC band it may write into the TOU targets, the pack
/// charge rate its current register may not exceed, and the sleep trim.
pub fn actuator_params(directives: &Directives) -> ActuatorParams {
    ActuatorParams {
        soc_floor_pct: directives.soc_floor.get(),
        soc_ceiling_pct: directives.soc_ceiling.get(),
        battery_charge_kw: directives.battery_charge_kw,
        min_off_min: directives.standby_min_off_min,
        wake_lead_s: directives.standby_wake_lead_s,
    }
}

/// The governor's slice of policy: the ceiling it enforces on the measured SOC.
///
/// The headroom reserve is not here. It is a deadline in the DP (`params::reserve_headroom_kwh`
/// plus [`crate::planner::reserve::boundary`]), because opening headroom is a sale the solver
/// schedules against prices and a per-tick rule cannot.
pub fn governor_params(directives: &Directives) -> GovernorParams {
    GovernorParams {
        soc_ceiling_pct: directives.soc_ceiling.get(),
    }
}

/// The horizon's slice of policy: what selling nets, what buying costs, what the plant
/// draws on its own. The buy side is `spot × (1 + VAT) + the two charges` — only the
/// commodity is quoted net, the charges are the ceník's final numbers (2026-11-10) — so
/// nothing here may collapse back into a single price.
pub fn horizon_params(directives: &Directives) -> HorizonParams {
    HorizonParams {
        sell_fee: CzkPerKwh::new(directives.sell_fee_czk.get()),
        buy_vat_pct: directives.buy_vat_pct.get(),
        buy_distribution: CzkPerKwh::new(directives.buy_distribution_czk.get()),
        buy_seller_fee: CzkPerKwh::new(directives.buy_seller_fee_czk.get()),
        load_kw: AcKw::new(PLANT_LOAD_KW),
        forecast_calibration: directives.forecast_calibration,
    }
}

/// Whether this cycle may put anything on the bus.
///
/// The one place that decides it, so "the planner looked at the inverter but did not
/// touch it" is a property of two inputs rather than of a call site tucked into `cycle`.
pub fn writes_allowed(directives: &Directives, link_ok: bool) -> bool {
    directives.actuator_enabled && link_ok
}

/// Whether the inverter's switch reads as off. An unreadable register counts as **on**: the
/// safe reading, because it forbids a sleep the planner cannot verify.
fn switch_off(observed: &BTreeMap<String, Value>) -> bool {
    matches!(observed.get("inverter_onoff"), Some(Value::Number(raw)) if *raw == 0.0)
}

/// The array's measured DC output, W. Strings the bridge has not decoded yet contribute
/// nothing, so a half-filled snapshot can never talk the planner out of a sleep.
fn measured_pv_w(observed: &BTreeMap<String, Value>) -> f64 {
    ["pv1_power", "pv2_power"]
        .iter()
        .filter_map(|name| match observed.get(*name) {
            Some(Value::Number(w)) => Some(*w),
            _ => None,
        })
        .sum()
}

/// What one tick decided to write, plus why a planned sleep was overridden.
struct TickCommand {
    desired: actuator::Desired,
    /// The measured PV, W, that vetoed the plan's sleep this tick; `None` when the plan was
    /// followed. Carried so the actor can log the veto once per episode: a wrong forecast
    /// lasts until the next refresh (up to `FORECAST_TTL`), and a line per tick would bury
    /// every other message the planner writes.
    pv_veto_w: Option<f64>,
}

/// The registers this tick wants, given the plan and the measured state.
///
/// Pure, so the two overrides of the solved plan are testable without a bus.
///
/// 1. **The governor** keys on the measured SOC. A hold or a buy at the ceiling is replaced
///    by the spill: the plant does not honour the plan's ceiling, a hold charges PV to
///    BMS-full behind it (measured 2026-11-15, 80 → 100 % in 67 minutes). A sell drains the
///    pack, which is always allowed; a sleep cannot charge it at all, so the spill has
///    nothing to stop and the sleep is exempt.
/// 2. **The PV veto** keys on the measured array. A planned sleep with PV above
///    [`SLEEP_PV_VETO_W`] becomes a hold, because a unit that is up and producing is
///    evidence the forecast was wrong, and curtailing that output is not what the sleep was
///    for. The sleep's spill exemption does not survive the substitution: at or above the
///    ceiling the veto is the spill, since a hold there charges PV past it.
///
/// Both overrides leave the published plan as the solved intent: what the plant does is the
/// override, and the gap between the two is a plan-vs-actual deviation for the ledger.
fn tick_command(
    plan: &Plan,
    observed: &BTreeMap<String, Value>,
    directives: &Directives,
    now: i64,
    soc_pct: f64,
) -> TickCommand {
    let params = actuator_params(directives);
    let ceiling_policy = governor_params(directives);
    let plan_leaves_ceiling = match plan.steps.first().map(|step| step.action) {
        Some(Action::Export { kw }) => kw.get() > 0.0,
        Some(Action::Off) => true,
        _ => false,
    };
    let mut desired = match governor::decide(soc_pct, plan_leaves_ceiling, &ceiling_policy) {
        governor::Govern::Spill => {
            eprintln!("[governor] SOC {soc_pct:.1}% at ceiling; spill (hold + export surplus)");
            actuator::spill_desired(now, &params)
        }
        governor::Govern::FollowPlan => {
            actuator::desired_with(plan, now, &params, switch_off(observed))
        }
    };
    let pv_w = measured_pv_w(observed);
    let pv_veto_w = (desired.sleep && pv_w > SLEEP_PV_VETO_W).then_some(pv_w);
    if pv_veto_w.is_some() {
        desired = actuator::desired_vetoed(plan, now, &params);
        // The vetoed command is a hold, which leaves the ceiling no more than any other
        // hold: ask the governor again with the sleep's exemption gone.
        if matches!(
            governor::decide(soc_pct, false, &ceiling_policy),
            governor::Govern::Spill
        ) {
            desired = actuator::spill_desired(now, &params);
        }
    }
    TickCommand { desired, pv_veto_w }
}

/// One planning cycle.
pub struct Tick;

#[derive(Actor)]
pub struct PlannerActor<P: PriceSource, F: PvSource> {
    horizon: HorizonActor<P, F>,
    state: ActorRef<StateActor>,
    directives: ActorRef<DirectivesActor>,
    /// `None` means dry-run: plan, publish, write nothing.
    bus: Option<ActorRef<BusActor>>,
    /// When the last plan was produced successfully. The dead-man disarms the inverter when
    /// this goes stale (see [`DISARM_AFTER_SECS`]).
    last_plan_at: Option<i64>,
    /// True while the previous cycle was allowed to write. A true→false transition is a
    /// deliberate stop and disarms.
    armed: bool,
    /// True while the reserve boundary is armed in the solve. Transition-only logging: a
    /// boundary that lapses because the priced horizon stops before the next PV window is a
    /// silent hole in the invariant, so it says so once.
    reserve_armed: bool,
    /// True while the previous tick overrode a planned sleep on measured PV. Transition-only
    /// logging, for the same reason the reserve uses one.
    pv_veto: bool,
}

impl<P: PriceSource, F: PvSource> PlannerActor<P, F> {
    pub fn new(
        horizon: HorizonActor<P, F>,
        state: ActorRef<StateActor>,
        directives: ActorRef<DirectivesActor>,
        bus: Option<ActorRef<BusActor>>,
    ) -> Self {
        Self {
            horizon,
            state,
            directives,
            bus,
            last_plan_at: None,
            armed: false,
            reserve_armed: false,
            pv_veto: false,
        }
    }

    /// Write one target list to the bus, stopping at the first refusal.
    ///
    /// Only registers that disagree with the inverter's readback are written unless `force`
    /// is set — a register the snapshot does not know about is an error, never an excuse to
    /// write every tick.
    ///
    /// A refused **slot start time** does not stop the batch: the inverter floors those to
    /// its 5-minute grid, so a start it cannot store leaves the previous one in force, and
    /// that slot is left exactly as it was while the rest of the plan still lands. Disarming
    /// on one is what made `max_sell_power` flip 10800 ↔ 0 about every other minute
    /// (2026-11-06). Every other register is money or mode and still stops the batch.
    async fn write_targets(
        &self,
        targets: &[actuator::Target],
        observed: &BTreeMap<String, Value>,
        force: bool,
    ) -> bool {
        let Some(bus) = &self.bus else {
            return false;
        };
        let writes = if force {
            targets
                .iter()
                .map(|target| (target.name.clone(), target.write.clone()))
                .collect()
        } else {
            match actuator::writes_for(targets, observed) {
                Ok(writes) => writes,
                Err(error) => {
                    eprintln!("[planner] {error}; not writing");
                    return false;
                }
            }
        };
        if writes.is_empty() {
            return true;
        }
        let mut applied = 0;
        // The slot whose start was refused; its remaining registers are skipped too, so the
        // slot keeps the settings it already had instead of a new schedule at an old start.
        let mut skip: Option<usize> = None;
        for (name, value) in writes {
            if skip.is_some() && skip == actuator::slot_of(&name) {
                continue;
            }
            if let Err(error) = bus
                .ask(WriteRegister {
                    name: name.clone(),
                    value,
                })
                .await
            {
                if actuator::is_slot_time(&name) {
                    eprintln!(
                        "[planner] write {name} refused ({error}); leaving that slot as it was"
                    );
                    skip = actuator::slot_of(&name);
                    continue;
                }
                eprintln!("[planner] write {name} refused ({error}); stopping the batch");
                return false;
            }
            applied += 1;
        }
        eprintln!("[planner] applied {applied} register change(s)");
        true
    }

    /// Pushes the plan onto the inverter. Fail closed: a refused money or mode write is
    /// followed by a [`Self::disarm`], not by leaving the mode where the batch happened to
    /// stop. A refused slot start is not one of those — see [`Self::write_targets`].
    async fn apply(
        &mut self,
        plan: &Plan,
        observed: &BTreeMap<String, Value>,
        directives: &Directives,
        now: i64,
        soc_pct: f64,
    ) -> bool {
        let command = tick_command(plan, observed, directives, now, soc_pct);
        if let Some(pv_w) = command.pv_veto_w
            && !self.pv_veto
        {
            let what = if command.desired.sell_from_pack {
                "the ceiling spill"
            } else {
                "a hold that sells the surplus"
            };
            eprintln!("[planner] measured PV {pv_w:.0} W while the plan sleeps; running {what}");
        }
        self.pv_veto = command.pv_veto_w.is_some();
        let desired = command.desired;
        if desired.charge_current_limited {
            eprintln!(
                "[planner] grid charge {:.1} kW exceeds the {:.1} A charge limit; commanding {} A",
                desired.charge_requested_kw,
                f64::from(desired.charge_limit_a),
                desired.charge_current_a
            );
        }
        let ok = self
            .write_targets(&actuator::targets(&desired), observed, false)
            .await;
        if !ok {
            self.disarm(observed).await;
        }
        ok
    }

    /// Put the inverter in the safe state: hold the pack at 100 %, sell nothing, charge
    /// nothing from the grid. Idempotent; diff-filtered so a repeated call is silent.
    ///
    /// This is the **only** thing that runs when the actuator is switched off, the planner is
    /// disabled or disarmed, the plan has gone stale, the process is shutting down, or a
    /// write was refused. Without it the inverter would keep executing the last schedule —
    /// including `selling_first` — until something else happened to touch it.
    async fn disarm(&self, observed: &std::collections::BTreeMap<String, crate::decode::Value>) {
        let targets = actuator::disarm_targets();
        if !self.write_targets(&targets, observed, false).await {
            // The diff-filtered pass may have failed on a register the snapshot disagrees
            // with; write the safe globals unconditionally before giving up.
            let globals = actuator::disarm_globals();
            let _ = self.write_targets(&globals, observed, true).await;
        }
    }

    /// Disarm when no plan has been produced for [`DISARM_AFTER_SECS`], but only when the
    /// actuator switch is on (a report-only deploy must not touch the registers).
    async fn disarm_if_stale(&mut self, now: i64) {
        let last = self.last_plan_at.unwrap_or(0);
        if now - last < DISARM_AFTER_SECS {
            return;
        }
        let Ok(directives) = self.directives.ask(GetCurrent).await else {
            return;
        };
        if !directives.actuator_enabled {
            return;
        }
        let Ok(payload) = self.state.ask(GetState).await else {
            return;
        };
        if payload.link_ok {
            eprintln!("[planner] no plan for {}s; disarming", now - last);
            self.disarm(&payload.values).await;
            self.armed = false;
        }
    }

    /// Plans once and publishes the result. Returns the plan so the driver can log it.
    pub async fn cycle(&mut self, now: i64) -> Result<Plan, PlannerError> {
        let directives = self
            .directives
            .ask(GetCurrent)
            .await
            .map_err(|_| PlannerError::Directives)?;
        let payload = self
            .state
            .ask(GetState)
            .await
            .map_err(|_| PlannerError::State)?;

        if !directives.planner_enabled {
            // Withdraw the plan rather than leaving a stale one on screen. "Planner off" is
            // a stronger statement than "actuator off": nobody is deciding, so the plant is
            // put in the safe state rather than left on the last schedule.
            if payload.link_ok {
                self.disarm(&payload.values).await;
            }
            self.armed = false;
            let _ = self.state.tell(Update::Plan(None)).send().await;
            return Err(PlannerError::Disabled);
        }

        // An explicit, operator-visible disarmed state. It overrides the actuator switch on
        // purpose: this is how the plant is put in a known state by hand.
        if directives.disarm {
            if payload.link_ok {
                self.disarm(&payload.values).await;
            }
            self.armed = false;
            let _ = self.state.tell(Update::Plan(None)).send().await;
            return Err(PlannerError::Disarmed);
        }

        // Directives are live: the horizon takes the policy half on every cycle.
        self.horizon.set_params(horizon_params(&directives));

        // The horizon owns its own refresh, its own budget and its own per-source commits;
        // a failure here leaves the previous window in place.
        if self.horizon.needs_refresh(now)
            && let Some(report) = self.horizon.refresh(now).await
        {
            // One line per failing feed: they fail for different reasons (OTE publication
            // lag vs a forecast.solar 429) and the fix differs.
            if let Err(error) = &report.prices {
                eprintln!("[planner] price refresh failed, serving the cached window: {error}");
            }
            if let Err(error) = &report.forecast {
                eprintln!("[planner] forecast refresh failed, serving the cached window: {error}");
            }
        }

        let slots = self.horizon.build(now)?;

        let signals = PlanningSignals::extract_values(&payload.values)?;

        let params = device_params(
            &directives,
            self.horizon.terminal().unwrap_or_else(bootstrap_terminal),
        );
        // The headroom deadline comes from the forecast's own timing, so it is computed here
        // rather than in the solver: the solver gets one instant and one energy bound.
        let initial_energy_kwh = params.capacity_kwh * signals.soc_fraction();
        let reserve = reserve::boundary(&slots, now, initial_energy_kwh, &params);
        if reserve.is_some() != self.reserve_armed && !params.reserve_headroom_kwh.is_zero() {
            match &reserve {
                Some(boundary) => {
                    let zone =
                        crate::planner::price::prague().expect("the Prague zone is compiled in");
                    let by = jiff::Timestamp::from_second(boundary.deadline)
                        .expect("planner timestamps are in range")
                        .to_zoned(zone);
                    eprintln!(
                        "[planner] reserve armed: {:.1} kWh or less by {:02}:{:02} ({:.1} kWh of headroom)",
                        boundary.max_energy_kwh,
                        by.hour(),
                        by.minute(),
                        params.reserve_headroom_kwh
                    )
                }
                None => eprintln!(
                    "[planner] reserve configured but no unopened PV window inside the horizon; not armed"
                ),
            }
            self.reserve_armed = reserve.is_some();
        }
        let problem = Problem {
            slots,
            initial_energy_kwh,
            now,
            params,
            reserve,
        };
        let plan = solve(&problem)?;

        // Publish first: the plan is useful to look at even if a write is refused.
        let _ = self
            .state
            .tell(Update::Plan(Some(plan.clone())))
            .send()
            .await;

        // Two independent stops, both fail closed: the directive is off (the deploy
        // default), or the last poll did not land — a write shaped by a stale SOC and
        // compared against a stale register image is worse than no write. Switching the
        // actuator off is an instruction to stop, so it disarms on the transition.
        if writes_allowed(&directives, payload.link_ok) {
            self.armed = self
                .apply(
                    &plan,
                    &payload.values,
                    &directives,
                    now,
                    signals.soc_fraction() * 100.0,
                )
                .await;
        } else {
            if self.armed && payload.link_ok {
                self.disarm(&payload.values).await;
            }
            self.armed = false;
            if !payload.link_ok {
                eprintln!("[planner] link down, not writing");
            }
        }

        self.last_plan_at = Some(now);
        Ok(plan)
    }
}

impl<P: PriceSource, F: PvSource> Message<Tick> for PlannerActor<P, F> {
    type Reply = ();

    async fn handle(&mut self, _msg: Tick, _ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        let now = crate::telemetry::unix_now() as i64;
        match self.cycle(now).await {
            Ok(plan) => eprintln!(
                "[planner] {} steps to {}, expected {:.2} CZK",
                plan.steps.len(),
                plan.horizon_end,
                plan.expected_net_czk.get()
            ),
            Err(PlannerError::Disabled) | Err(PlannerError::Disarmed) => {}
            Err(error) => {
                eprintln!("[planner] no plan this tick: {error}");
                self.disarm_if_stale(now).await;
            }
        }
    }
}

/// The driver: one `Tick` per [`PLANNER_INTERVAL`], like the bus' own ticker.
pub async fn drive<P: PriceSource, F: PvSource>(
    planner: ActorRef<PlannerActor<P, F>>,
    interval: std::time::Duration,
) -> anyhow::Result<()> {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        planner
            .tell(Tick)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("planner actor died"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directives::Percent;
    use crate::planner::{Mtu, PlanStep, Reason};
    use crate::units::{AcKwh, Czk, Hours};

    /// 2026-11-04T00:00 Prague, the same fixture instant the actuator tests use.
    const T0: i64 = 1_793_746_800;

    /// A plan of one 15-minute MTU per action.
    fn plan(actions: Vec<Action>) -> Plan {
        Plan {
            computed_at: T0,
            steps: actions
                .into_iter()
                .enumerate()
                .map(|(index, action)| PlanStep {
                    mtu: Mtu {
                        start: T0 + index as i64 * 900,
                        hours: Hours::new(0.25),
                    },
                    price_sell: CzkPerKwh::new(5.0),
                    price_buy: CzkPerKwh::new(3.0),
                    pv_kw: DcKw::ZERO,
                    home_kw: AcKw::ZERO,
                    action,
                    battery_out_kwh: DcKwh::ZERO,
                    ac_kwh: AcKwh::ZERO,
                    shared_kwh: AcKwh::ZERO,
                    energy_after_kwh: DcKwh::ZERO,
                    net_czk: Czk::ZERO,
                    marginal_czk_per_kwh: CzkPerKwh::new(5.0),
                    reason: Reason::Idle,
                })
                .collect(),
            expected_net_czk: Czk::ZERO,
            horizon_end: T0 + 86_400,
        }
    }

    /// The measured snapshot the decision reads back: the switch on, the array making `pv_w`.
    fn observed(pv_w: f64) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("inverter_onoff".to_string(), Value::Number(1.0)),
            ("pv1_power".to_string(), Value::Number(pv_w)),
            ("pv2_power".to_string(), Value::Number(0.0)),
        ])
    }

    // Each case removes exactly one of the two reasons a write may happen, so a guard that
    // quietly loses either one turns one of these red.
    #[test]
    fn a_write_needs_both_the_switch_and_a_live_link() {
        let mut directives = Directives::default();
        assert!(
            !directives.actuator_enabled,
            "a fresh deploy must not write"
        );
        assert!(
            !writes_allowed(&directives, true),
            "the default deploy plans and reports only"
        );

        directives.actuator_enabled = true;
        assert!(
            writes_allowed(&directives, true),
            "switched on with a live link"
        );
        assert!(
            !writes_allowed(&directives, false),
            "a dead link never writes, even with the switch on"
        );
    }

    // The PV veto through the decision the actor applies. Three regimes: a hold below the
    // ceiling, the spill at it, and the plan followed because the array is dark.
    #[test]
    fn a_pv_vetoed_sleep_below_the_ceiling_runs_a_selling_hold() {
        let command = tick_command(
            &plan(vec![Action::Off]),
            &observed(320.0),
            &Directives::default(),
            T0,
            50.0,
        );
        assert_eq!(command.pv_veto_w, Some(320.0));
        assert!(!command.desired.sleep, "the unit stays awake");
        assert!(command.desired.sell_surplus, "the surplus may leave");
        assert_eq!(
            command.desired.max_sell_w, 12_000,
            "the export cap is the interface rating, not zero"
        );
        assert!(!command.desired.sell_from_pack, "a hold never sells the pack");
    }

    #[test]
    fn a_pv_vetoed_sleep_at_the_ceiling_spills() {
        // The case the veto exists for: a full pack on a morning the forecast called dark.
        // A hold there charges PV past the ceiling, so the veto is the spill instead.
        let command = tick_command(
            &plan(vec![Action::Off]),
            &observed(320.0),
            &Directives::default(),
            T0,
            85.0,
        );
        assert_eq!(command.pv_veto_w, Some(320.0));
        assert!(command.desired.sell_from_pack, "the spill is selling_first");
        assert!(command.desired.sell_surplus);
        assert_eq!(command.desired.max_sell_w, 12_000);
        assert!(
            command
                .desired
                .blocks
                .iter()
                .all(|block| block.soc == 80 && block.power_w == 0),
            "every slot at the ceiling with a 0 W cap: {:?}",
            command.desired.blocks
        );
    }

    #[test]
    fn a_dark_sleep_is_kept_and_an_awake_plan_is_never_vetoed() {
        let dark = tick_command(
            &plan(vec![Action::Off]),
            &observed(80.0),
            &Directives::default(),
            T0,
            50.0,
        );
        assert_eq!(dark.pv_veto_w, None);
        assert!(dark.desired.sleep);

        // Awake plant, PV up: the plan is not a sleep, so there is nothing to veto.
        let awake = tick_command(
            &plan(vec![Action::Idle]),
            &observed(320.0),
            &Directives::default(),
            T0,
            50.0,
        );
        assert_eq!(awake.pv_veto_w, None);
        assert!(!awake.desired.sleep);
        assert_eq!(awake.desired.max_sell_w, 12_000, "a hold sells its surplus");
    }

    /// The model treats a hold as grid-fed *because* the actuator writes the hold's TOU
    /// target at the ceiling: below it the target holds the pack and the meter carries the
    /// load. A fractional directive is where the two could drift, since the register takes
    /// whole percent and the solver keeps the fraction.
    #[test]
    fn the_written_hold_target_is_the_model_ceiling_rounded() {
        let directives = Directives {
            soc_ceiling: Percent::try_from(79.6).expect("in range"),
            ..Directives::default()
        };
        let params = device_params(&directives, bootstrap_terminal());
        let hold = actuator::desired(&plan(vec![Action::Idle]), T0, &actuator_params(&directives));
        let written = f64::from(hold.blocks[0].soc) / 100.0;
        assert_eq!(written, (params.soc_ceiling * 100.0).round() / 100.0);
        assert_eq!(written, 0.8, "79.6 % is written as the whole percent 80");
    }
}
