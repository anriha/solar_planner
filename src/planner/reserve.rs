//! The solar-window reserve: one deadline, not a control law.
//!
//! # The invariant
//!
//! At the **start of a PV window** the pack is no fuller than `capacity · ceiling −
//! reserve_headroom_kwh`, so a peak the forecast missed still finds room under the DC charge
//! sink instead of being curtailed. That is one number at one instant. Between the measurement
//! and that instant nothing else is fixed: the sale that opens the headroom is the DP's
//! decision, priced against every MTU in the interval, so it lands in the best-priced one
//! rather than in whichever tick first noticed the excess.
//!
//! This module therefore answers two questions for the solver and nothing else: *when* is the
//! next window, and *how much* may be in the pack then. It writes no register and commands no
//! action.
//!
//! # Why the window start
//!
//! The forecast's magnitude is unreliable; its timing is sun geometry and is right. The
//! window is the span of MTUs whose forecast PV reaches [`WINDOW_FRACTION`] of that day's
//! peak, so it tracks the real solar day across the seasons without a knob, and the fraction
//! ignores the sunrise and sunset sliver that cannot saturate the interface. The deadline is
//! the start of the first such window that has **not** opened yet: a window already open has
//! nothing left to prepare for, and the next one is the one that can catch the pack full.
//!
//! # What this replaced
//!
//! A governor arm that discharged at the pack's rated power the moment the measured SOC
//! crossed the target. Measured 2026-11-28: 31 one-minute sales at the midday price, 4.27 kWh
//! sold at 4.4 CZK/kWh, to reopen 0.2 kWh of headroom that the plan's own hold refilled
//! between bursts. A stock target needs a deadline and a price; a per-tick rule can carry
//! neither.

use jiff::Timestamp;

use crate::planner::price::prague;
use crate::planner::{Params, Reserve, Slot};
use crate::units::{DcKw, DcKwh, Hours};

/// Forecast PV at or above this fraction of the day's peak marks the window open.
pub const WINDOW_FRACTION: f64 = 0.05;

/// The start of the first PV window that has not opened yet, from the forecast's own timing.
///
/// `None` when the horizon carries no meaningful PV at all (deep winter, an empty forecast)
/// or when every window it contains is already open — neither leaves anything to prepare
/// for.
pub fn next_window_start(slots: &[Slot], now: i64) -> Option<i64> {
    let zone = prague().ok()?;
    let mut index = 0;

    while index < slots.len() {
        let day = day_of(slots[index].mtu.start, &zone)?;
        let mut end = index;
        while end < slots.len() && day_of(slots[end].mtu.start, &zone)? == day {
            end += 1;
        }

        let peak = slots[index..end]
            .iter()
            .map(|slot| slot.pv_kw.get())
            .fold(0.0_f64, f64::max);
        if peak > 0.0 {
            let threshold = WINDOW_FRACTION * peak;
            let mut open: Option<i64> = None;
            for slot in &slots[index..end] {
                let above = slot.pv_kw.get() >= threshold;
                match (above, open) {
                    // A window opens here: the first one still ahead of the clock is the
                    // deadline; one that opened earlier today is not.
                    (true, None) => {
                        open = Some(slot.mtu.start);
                        if slot.mtu.start > now {
                            return open;
                        }
                    }
                    (false, Some(_)) => open = None,
                    _ => {}
                }
            }
        }

        index = end;
    }

    None
}

/// The reserve boundary for this horizon, or `None` when the reserve is off or the deadline
/// falls outside it.
///
/// The target energy is `capacity · ceiling − reserve_headroom_kwh`, raised when the horizon
/// before the deadline cannot physically shed that much: a boundary the plant cannot reach
/// would clamp the value table into nonsense, and the honest answer to "too late to open the
/// headroom" is "sell as fast as the pack allows".
pub fn boundary(
    slots: &[Slot],
    now: i64,
    initial_energy_kwh: DcKwh,
    params: &Params,
) -> Option<Reserve> {
    boundary_with(slots, now, initial_energy_kwh, params, false)
}

/// The same deadline, armed even when the configured reserve is zero.
///
/// Used after a full-charge duty has completed: the pack has just touched 100 %, the
/// normal ceiling is back at its band, and the excess above that band should be sold in
/// the best-priced MTU before the next PV window instead of sitting at full on the
/// terminal-value economics. With `reserve_headroom_kwh == 0` the target is the normal
/// ceiling itself; a configured reserve tightens it as usual.
pub fn drain_boundary(
    slots: &[Slot],
    now: i64,
    initial_energy_kwh: DcKwh,
    params: &Params,
) -> Option<Reserve> {
    boundary_with(slots, now, initial_energy_kwh, params, true)
}

fn boundary_with(
    slots: &[Slot],
    now: i64,
    initial_energy_kwh: DcKwh,
    params: &Params,
    force: bool,
) -> Option<Reserve> {
    if params.reserve_headroom_kwh <= DcKwh::ZERO && !force {
        return None;
    }
    let deadline = next_window_start(slots, now)?;
    let index = slots.iter().position(|slot| slot.mtu.start >= deadline)?;
    // The deadline is this MTU: there is no MTU left to schedule a sale in, and a boundary
    // on the current state cannot change a plan.
    if index == 0 {
        return None;
    }

    let configured = params.capacity_kwh * params.soc_ceiling - params.reserve_headroom_kwh;
    // One energy step of slack: the solver snaps the target down onto its level grid, which
    // lowers it by up to a step, and that must not put it beyond what the pack can shed.
    let reachable =
        reachable_min(&slots[..index], now, initial_energy_kwh, params) + params.energy_step_kwh;

    Some(Reserve {
        deadline,
        max_energy_kwh: configured.max(reachable),
    })
}

/// The lowest energy the pack can be at when the MTU after `slots` starts.
///
/// Sum of the per-MTU discharge limits, each capped by the pack rate and by the AC interface
/// (the pack cannot shed DC faster than the meter may take AC). Deliberately a bound in one
/// direction: it ignores load, PV and efficiency, so it can only over-estimate the energy
/// left and therefore only relax the target.
fn reachable_min(slots: &[Slot], now: i64, from: DcKwh, params: &Params) -> DcKwh {
    let rate = params
        .battery_discharge_max_kw
        .min(DcKw::new(params.max_power_kw.get()));
    let mut shed = DcKwh::ZERO;
    for slot in slots {
        // Only the part of the MTU still ahead of the clock can be sold: the horizon starts
        // at the MTU that contains `now`, and on a stale window the first one may be spent.
        let end = slot.mtu.start + (slot.mtu.hours.get() * 3600.0).round() as i64;
        let seconds = end
            .saturating_sub(now)
            .clamp(0, (slot.mtu.hours.get() * 3600.0) as i64);
        shed += rate * Hours::new(seconds as f64 / 3600.0);
    }
    (from - shed).max(DcKwh::ZERO)
}

fn day_of(start: i64, zone: &jiff::tz::TimeZone) -> Option<jiff::civil::Date> {
    Some(
        Timestamp::from_second(start)
            .ok()?
            .to_zoned(zone.clone())
            .date(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::{EfficiencyCurve, Mtu, TerminalValue};
    use crate::units::{AcKw, CzkPerKwh, Hours};

    const DAY: i64 = 86_400;
    /// 2026-11-28T00:00 Prague (CET) = 2026-11-27T23:00Z.
    const MIDNIGHT: i64 = 1_795_820_400;

    fn params(reserve_kwh: f64) -> Params {
        Params {
            capacity_kwh: DcKwh::new(32.0),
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
            terminal: TerminalValue {
                czk_per_kwh: CzkPerKwh::new(7.974),
            },
            reserve_headroom_kwh: DcKwh::new(reserve_kwh),
        }
    }

    fn slot(start: i64, pv_kw: f64) -> Slot {
        Slot {
            mtu: Mtu {
                start,
                hours: Hours::new(0.25),
            },
            price_sell: CzkPerKwh::new(4.0),
            price_buy: CzkPerKwh::new(8.0),
            pv_kw: DcKw::new(pv_kw),
            load_kw: AcKw::new(0.117),
        }
    }

    /// One civil day of quarter hours: full forecast PV from 09:00 to 16:00, zero outside.
    fn day(start: i64, peak_kw: f64) -> Vec<Slot> {
        (0..96)
            .map(|i| {
                let minute = i * 15;
                let sunny = (9 * 60..16 * 60).contains(&minute);
                slot(start + minute * 60, if sunny { peak_kw } else { 0.0 })
            })
            .collect()
    }

    #[test]
    fn the_deadline_is_the_first_sunny_mtu_of_the_day() {
        let slots = day(MIDNIGHT, 10.0);
        assert_eq!(
            next_window_start(&slots, MIDNIGHT),
            Some(MIDNIGHT + 9 * 3600)
        );
    }

    #[test]
    fn a_window_already_open_means_the_next_one() {
        // 13:00: today's window opened at 09:00, so the deadline is tomorrow's.
        let mut slots = day(MIDNIGHT, 10.0);
        slots.extend(day(MIDNIGHT + DAY, 10.0));
        let now = MIDNIGHT + 13 * 3600;

        assert_eq!(
            next_window_start(&slots, now),
            Some(MIDNIGHT + DAY + 9 * 3600)
        );
    }

    #[test]
    fn a_horizon_without_meaningful_pv_has_no_window() {
        let slots: Vec<Slot> = (0..96).map(|i| slot(MIDNIGHT + i * 900, 0.0)).collect();
        assert_eq!(next_window_start(&slots, MIDNIGHT), None);
    }

    #[test]
    fn the_target_is_the_ceiling_minus_the_reserve() {
        let boundary = boundary(
            &day(MIDNIGHT, 10.0),
            MIDNIGHT,
            DcKwh::new(6.4),
            &params(5.0),
        )
        .expect("a boundary");

        assert_eq!(boundary.deadline, MIDNIGHT + 9 * 3600);
        assert!(
            (boundary.max_energy_kwh - DcKwh::new(20.6)).abs().get() < 1e-9,
            "target {} kWh",
            boundary.max_energy_kwh
        );
    }

    #[test]
    fn a_drain_boundary_arms_at_zero_headroom_to_the_normal_band() {
        // After a full-charge duty completes the configured reserve may be zero, and the
        // excess above the normal band still has to be sold before the next PV window.
        let slots = day(MIDNIGHT, 10.0);
        assert!(
            boundary(&slots, MIDNIGHT, DcKwh::new(25.6), &params(0.0)).is_none(),
            "the ordinary reserve stays off at zero headroom"
        );
        let drain = drain_boundary(&slots, MIDNIGHT, DcKwh::new(25.6), &params(0.0))
            .expect("the drain boundary arms regardless of headroom");
        assert_eq!(drain.deadline, MIDNIGHT + 9 * 3600);
        assert!(
            (drain.max_energy_kwh - DcKwh::new(25.6)).abs().get() < 1e-9,
            "the drain returns the pack to the normal 80 % band, got {}",
            drain.max_energy_kwh
        );
    }

    #[test]
    fn an_unreachable_target_is_raised_to_what_the_pack_can_shed() {
        // 80 % at 08:45 with a 09:00 deadline: one MTU of 10.24 kW × 0.25 h = 2.56 kWh, so
        // 25.6 − 2.56 = 23.04 kWh is the lowest it can be, not 20.56. The step of slack is
        // what the solver's snap-down eats.
        let now = MIDNIGHT + 8 * 3600 + 45 * 60;
        let boundary =
            boundary(&day(MIDNIGHT, 10.0), now, DcKwh::new(25.6), &params(5.0)).expect("boundary");

        assert!(
            (boundary.max_energy_kwh - DcKwh::new(23.36)).abs().get() < 1e-9,
            "target {} kWh",
            boundary.max_energy_kwh
        );
    }

    #[test]
    fn a_zero_reserve_or_a_deadline_past_the_horizon_arms_nothing() {
        let slots = day(MIDNIGHT, 10.0);
        assert!(boundary(&slots, MIDNIGHT, DcKwh::new(6.4), &params(0.0)).is_none());

        // A horizon that ends tonight carries no window to prepare for.
        let tonight: Vec<Slot> = (0..24).map(|i| slot(MIDNIGHT + i * 900, 0.0)).collect();
        assert!(boundary(&tonight, MIDNIGHT, DcKwh::new(6.4), &params(5.0)).is_none());
    }
}
