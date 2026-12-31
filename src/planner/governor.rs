//! The governor: a measured-state safety filter between the plan and the bus.
//!
//! # Why it exists
//!
//! The DP treats `soc_ceiling` as a hard bound, but the plant does not honour it: a hold
//! runs `zero_export_load`, where the TOU target gates grid charge and the discharge floor
//! **not PV charge**, so the pack charges to BMS-full behind a commanded hold (measured
//! 2026-11-15: 80 → 100 % in 67 minutes). The ceiling was a property of the *plan*, which
//! inherits the forecast's error, not of the *closed loop*. The governor makes it a
//! closed-loop invariant: it keys on the **measured** SOC, so it is symmetric to forecast
//! error — an under-forecast peak that arrives unannounced is spilled just as an
//! over-forecast one is.
//!
//! # The spill primitive (validated by history, not a probe)
//!
//! `selling_first` with every slot at the ceiling and a 0 W discharge cap holds the pack
//! and exports PV surplus. Measured 2026-11-07 with all six slots at 100 % and 0 W: the pack
//! sat flat at 21 % while PV produced 12.35 kW and the meter took 11.90 kW — the mode sells
//! the PV and never charges the pack. Writing **all six** targets equal removes the
//! next-slot lookahead that dumped the pack on 2026-11-02 (current target 100, next slot 20,
//! pack drained to 20 before the boundary). With no lower target to find, the pack holds.
//!
//! # What is deliberately *not* here
//!
//! The solar-window headroom reserve. It used to live here as `ReserveSell`: sell at the
//! pack's rated power whenever the measured SOC sat above `ceiling − reserve` inside the
//! forecast's solar window. That is a stock with a deadline, and a per-tick rule can carry
//! neither a deadline nor a price — measured 2026-11-28, it limit-cycled (31 one-minute sales
//! at the midday price to reopen 0.2 kWh that the plan refilled between bursts). The reserve
//! is now a boundary in the DP (`crate::planner::reserve`), where the sale is scheduled
//! against every MTU before the window opens. What stays here is the one decision that is
//! genuinely instantaneous: the pack has reached the ceiling and something must stop it
//! charging past.

/// What the governor does with the plan's current command.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Govern {
    /// The plan stands.
    FollowPlan,
    /// Hold the pack at the ceiling and export PV surplus (`selling_first`, all slots at
    /// the ceiling, 0 W discharge). Replaces a hold or a buy that would charge past it.
    Spill,
}

/// The governor's slice of policy, from [`crate::directives::Directives`].
#[derive(Debug, Clone, Copy)]
pub struct GovernorParams {
    pub soc_ceiling_pct: f64,
    /// False while the full-charge duty is active: the spill holds the pack with a 0 W
    /// discharge cap in `selling_first`, a mode in which the pack never charges. That is
    /// right at the normal ceiling and wrong while the plant must be allowed to reach
    /// BMS-full.
    pub spill_enabled: bool,
}

/// Engage spill half a percent below the ceiling. A 60 s tick at the pack's charge rate
/// moves ~0.4 % SOC, so this catches the pack before it crosses the ceiling rather than
/// after. Stateless hysteresis: spill holds the pack (0 W discharge), so it does not flap at
/// the boundary, and a planned sell still drains it.
const SPILL_MARGIN_PCT: f64 = 0.5;

/// Decide from the measured SOC and whether the plan already moves the pack away from the
/// ceiling.
///
/// `plan_leaves_ceiling` is true when the plan's current MTU commands a positive export or a
/// sleep. A sell drains the pack, which is always allowed (it moves SOC away from the
/// ceiling, never past it), and a sleep cannot charge it at all: the spill exists to stop a
/// hold charging past the ceiling, and there is no hold to stop when the unit is dark. The
/// governor only overrides commands that would charge or hold at the ceiling.
pub fn decide(soc_pct: f64, plan_leaves_ceiling: bool, p: &GovernorParams) -> Govern {
    if p.spill_enabled && soc_pct >= p.soc_ceiling_pct - SPILL_MARGIN_PCT && !plan_leaves_ceiling {
        return Govern::Spill;
    }
    Govern::FollowPlan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> GovernorParams {
        GovernorParams {
            soc_ceiling_pct: 80.0,
            spill_enabled: true,
        }
    }

    fn duty_params() -> GovernorParams {
        GovernorParams {
            soc_ceiling_pct: 100.0,
            spill_enabled: false,
        }
    }

    #[test]
    fn below_the_ceiling_follows_the_plan() {
        assert_eq!(decide(50.0, false, &params()), Govern::FollowPlan);
        // Even well above the target the reserve used to keep: no reserve lives here now.
        assert_eq!(decide(64.5, false, &params()), Govern::FollowPlan);
    }

    #[test]
    fn at_the_ceiling_a_hold_spills() {
        assert_eq!(decide(80.0, false, &params()), Govern::Spill);
        // The margin catches the pack just below the ceiling before a tick overshoots.
        assert_eq!(decide(79.6, false, &params()), Govern::Spill);
    }

    #[test]
    fn at_the_ceiling_a_planned_sell_is_allowed() {
        // A sell drains the pack, so it never charges past the ceiling.
        assert_eq!(decide(80.0, true, &params()), Govern::FollowPlan);
    }

    #[test]
    fn above_the_ceiling_a_hold_spills_to_stop_further_charge() {
        assert_eq!(decide(99.0, false, &params()), Govern::Spill);
    }

    #[test]
    fn a_suppressed_spill_lets_a_hold_charge_to_bms_full() {
        // While the duty is active the ceiling is 100 and the governor must not convert
        // the hold to `selling_first` at 99.5 % (or at the normal ceiling): that is the
        // mode in which the pack never charges.
        assert_eq!(decide(99.5, false, &duty_params()), Govern::FollowPlan);
        assert_eq!(decide(100.0, false, &duty_params()), Govern::FollowPlan);
        assert_eq!(decide(80.0, false, &duty_params()), Govern::FollowPlan);
    }
}
