//! Periodic full-charge duty: when the pack last touched 100 %, and whether one is due.
//!
//! The duty is a **correctness** feature, not a balancing routine. The planner carries
//! the pack's energy as `capacity × reported SOC`; the BMS's coulomb counter re-anchors
//! only at a known full point, so a pack that lives between 20 and 80 % drifts: on
//! 2026-12-30 it reported 11–13 % while the cells hit the 46 V shutdown threshold and
//! the register collapsed to 0 %. Touching 100 % periodically re-anchors the counter.
//!
//! What lives here is only the bookkeeping the solver cannot do: the persisted instant
//! of the last observed full pack, the due test, and the status projected to HA/metrics.
//! Completion is read from **telemetry** (the register reads 100 %), never inferred from
//! a plan, and the DP's `(energy, topped)` state in `planner` is a separate, planning-
//! only flag.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The register's full reading, percent. `battery_soc` is a whole-percent `u16`, so 100
/// is the only value that means the pack is full; 99 % is still 1 % short of the anchor.
pub const FULL_SOC_PCT: f64 = 100.0;

/// The persisted record beside `directives.json`.
///
/// Missing file or `null` means "never observed full": the first due check fires, which
/// is the honest state for a fresh install or an upgraded one whose pack has not been
/// full since the feature existed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FullChargeState {
    #[serde(default)]
    pub last_full_at: Option<i64>,
}

impl FullChargeState {
    /// Path of the record that sits beside the directives file.
    pub fn state_path(directives_path: &Path) -> PathBuf {
        directives_path.with_file_name("full_charge.json")
    }

    /// Load the record. `None` when the file does not exist; a corrupt or unreadable file
    /// is an error the caller turns into "never topped" (the file is a fact cache, not
    /// policy — losing it can only cause one earlier top, bounded by the age-scaled
    /// penalty).
    pub fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let state: Option<Self> = serde_json::from_str(&raw)
                    .map_err(|e| anyhow::anyhow!("full-charge state {path:?}: {e}"))?;
                Ok(Some(state.unwrap_or_default()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::anyhow!("reading {path:?}: {e}")),
        }
    }

    /// Atomic write: tmp file + rename within the same directory/filesystem.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Whether a duty is due: the interval is enabled and the last observed full pack is
/// absent or older than the interval. Wall-clock seconds, not calendar days; a DST shift
/// moves the due instant by an hour, which is irrelevant for a weekly top.
pub fn due(interval_days: f64, last_full_at: Option<i64>, now: i64) -> bool {
    interval_days > 0.0
        && last_full_at
            .is_none_or(|at| now.saturating_sub(at) >= (interval_days * 86_400.0).round() as i64)
}

/// Age of the anchor in seconds; a missing anchor counts as three intervals, so a fresh
/// install or a lost state file is treated as a long-overdue pack rather than as age zero.
pub fn age_seconds(interval_days: f64, last_full_at: Option<i64>, now: i64) -> i64 {
    if interval_days <= 0.0 || !interval_days.is_finite() {
        return 0;
    }
    match last_full_at {
        Some(at) => now.saturating_sub(at).max(0),
        None => (interval_days * 3.0 * 86_400.0).round() as i64,
    }
}

/// The terminal shadow penalty for not topping at this age, CZK.
///
/// `base_penalty_czk` is the willingness to pay at one interval (`age == T`); the penalty
/// grows quadratically with age: `B * (age / T)^2`, so two weeks cost 4B, three weeks 9B,
/// and a missing anchor is pinned at 3T = 9B. An existing older anchor keeps growing. The
/// caller applies it only while the duty is due; a zero or non-finite base disables it.
pub fn penalty_czk(
    interval_days: f64,
    base_penalty_czk: f64,
    last_full_at: Option<i64>,
    now: i64,
) -> f64 {
    if interval_days <= 0.0
        || !interval_days.is_finite()
        || !base_penalty_czk.is_finite()
        || base_penalty_czk <= 0.0
    {
        return 0.0;
    }
    let x = age_seconds(interval_days, last_full_at, now) as f64 / (interval_days * 86_400.0);
    base_penalty_czk * x * x
}

/// Progress of the age-scaled penalty toward the three-interval reference, as a fraction.
///
/// `P(age) / (9B) = (age / T)^2 / 9`: 0 while the duty is inactive, `1/9` at one interval,
/// `4/9` at two, `1` at three, and above 1 for an older anchor. A missing anchor counts as
/// three intervals, so it reads 1. A zero or non-finite base, or a disabled interval,
/// yields 0. Not clamped: a gauge can cap the bar at 100 % while the raw value still shows
/// how far past three intervals the anchor is.
pub fn penalty_progress(
    interval_days: f64,
    base_penalty_czk: f64,
    last_full_at: Option<i64>,
    now: i64,
) -> f64 {
    if !due(interval_days, last_full_at, now) {
        return 0.0;
    }
    let penalty = penalty_czk(interval_days, base_penalty_czk, last_full_at, now);
    if penalty <= 0.0 || !base_penalty_czk.is_finite() || base_penalty_czk <= 0.0 {
        return 0.0;
    }
    penalty / (9.0 * base_penalty_czk)
}

/// The duty's state for one planning cycle, projected to `/state`, metrics and HA.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FullChargeStatus {
    /// Due and not yet complete: the effective ceiling is 100 %, the governor spill is
    /// suppressed and a planned sale is held while a full observation is pending
    /// confirmation, from the first SOC register at 100 % until both confirm.
    pub active: bool,
    /// The ceiling this cycle's solve and TOU targets used.
    pub effective_ceiling_pct: f64,
    /// Configured interval; 0 turns the duty off.
    pub interval_days: f64,
    /// Base penalty at one interval, CZK: the operator's B in `B * (age / T)^2`.
    pub penalty_czk: f64,
    /// Penalty applied to a not-topped terminal row this cycle, CZK; 0 when not active.
    pub effective_penalty_czk: f64,
    /// Fraction of the three-interval penalty reference (9B) reached this cycle: 0 while
    /// inactive, 1/9 at one interval, 4/9 at two, 1 at three (also the missing-anchor
    /// value), above 1 when older. Not clamped; a zero base yields 0.
    pub penalty_progress: f64,
    /// Unix seconds of the last telemetry observation at 100 %.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_full_at: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_file_sits_beside_the_directives_file() {
        assert_eq!(
            FullChargeState::state_path(Path::new("/home/x/solar-bridge/directives.json")),
            PathBuf::from("/home/x/solar-bridge/full_charge.json")
        );
        assert_eq!(
            FullChargeState::state_path(Path::new("directives.json")),
            PathBuf::from("full_charge.json")
        );
        assert_eq!(
            FullChargeState::state_path(Path::new("/etc/solar/plan.json")),
            PathBuf::from("/etc/solar/full_charge.json")
        );
    }

    #[test]
    fn a_missing_file_is_none_and_a_roundtrip_preserves_the_instant() {
        let dir = tempfile::tempdir().unwrap();
        let path = FullChargeState::state_path(&dir.path().join("directives.json"));
        assert_eq!(FullChargeState::load(&path).unwrap(), None);

        let state = FullChargeState {
            last_full_at: Some(1_798_700_000),
        };
        state.save(&path).unwrap();
        assert_eq!(FullChargeState::load(&path).unwrap(), Some(state));
        assert!(
            !dir.path().join("full_charge.json.tmp").exists(),
            "atomic write leaves no residue"
        );
    }

    #[test]
    fn null_or_an_empty_object_is_never_topped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("full_charge.json");
        for raw in ["null", "{}", r#"{"last_full_at":null}"#] {
            std::fs::write(&path, raw).unwrap();
            let loaded = FullChargeState::load(&path).unwrap().unwrap();
            assert_eq!(loaded.last_full_at, None, "{raw}");
        }
    }

    #[test]
    fn corrupt_or_unknown_fields_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("full_charge.json");
        for raw in ["not json", r#"{"last_full_at":1,"typo":true}"#] {
            std::fs::write(&path, raw).unwrap();
            assert!(FullChargeState::load(&path).is_err(), "{raw}");
        }
    }

    #[test]
    fn due_needs_an_enabled_interval_and_an_old_or_missing_full() {
        let now = 1_798_700_000;
        let week = 7 * 86_400;
        // Interval 0 is off, even with no record.
        assert!(!due(0.0, Some(now - 100 * week), now));
        assert!(!due(0.0, None, now));

        // No record means never topped: due as soon as the interval is on.
        assert!(due(7.0, None, now));

        // Just short of the interval is not due; at the boundary it is.
        assert!(!due(7.0, Some(now - week + 1), now));
        assert!(due(7.0, Some(now - week), now));
        assert!(due(7.0, Some(now - week - 1), now));

        // A record from the future (clock stepped back) waits until the interval elapses.
        assert!(!due(7.0, Some(now + 3_600), now));
        assert!(due(7.0, Some(now + 3_600), now + 3_600 + week));

        // Fractional days are accepted and rounded to whole seconds.
        assert!(due(0.5, Some(now - 43_200), now));
        assert!(!due(0.5, Some(now - 43_199), now));
    }

    #[test]
    fn a_missing_anchor_counts_as_three_intervals() {
        let now = 1_798_700_000;
        let week = 7 * 86_400;
        assert_eq!(age_seconds(7.0, None, now), 3 * week);
        assert_eq!(age_seconds(7.0, Some(now - 3600), now), 3600);
        assert_eq!(age_seconds(7.0, Some(now + 3600), now), 0);
        assert_eq!(age_seconds(0.0, None, now), 0);
        assert_eq!(age_seconds(0.0, Some(now - week), now), 0);
    }

    #[test]
    fn the_penalty_is_quadratic_in_age_and_nine_b_when_missing() {
        let now = 1_798_700_000;
        let day = 86_400;
        let b = 30.0;
        let at = |age_days: f64| now - (age_days * day as f64) as i64;
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;

        assert!(close(penalty_czk(7.0, b, Some(at(7.0)), now), 30.0));
        assert!(close(penalty_czk(7.0, b, Some(at(14.0)), now), 120.0));
        assert!(close(penalty_czk(7.0, b, Some(at(21.0)), now), 270.0));
        assert!(close(
            penalty_czk(7.0, b, Some(at(8.0)), now),
            b * (8.0_f64 / 7.0_f64).powi(2)
        ));
        assert!(close(penalty_czk(7.0, b, None, now), 270.0));

        // A future anchor (clock stepped back) has no age and therefore no penalty.
        assert_eq!(penalty_czk(7.0, b, Some(now + 3600), now), 0.0);
        // Interval 0 is off; a zero base disables the hinge.
        assert_eq!(penalty_czk(0.0, b, Some(at(30.0)), now), 0.0);
        assert_eq!(penalty_czk(7.0, 0.0, Some(at(30.0)), now), 0.0);
    }

    #[test]
    fn the_progress_is_zero_inactive_and_reaches_one_at_three_intervals() {
        let now = 1_798_700_000;
        let day = 86_400;
        let b = 30.0;
        let at = |age_days: f64| now - (age_days * day as f64) as i64;
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;

        assert_eq!(penalty_progress(7.0, b, Some(at(6.99)), now), 0.0);
        assert!(close(
            penalty_progress(7.0, b, Some(at(7.0)), now),
            1.0 / 9.0
        ));
        assert!(close(
            penalty_progress(7.0, b, Some(at(14.0)), now),
            4.0 / 9.0
        ));
        assert!(close(penalty_progress(7.0, b, Some(at(21.0)), now), 1.0));
        assert!(close(penalty_progress(7.0, b, None, now), 1.0));
        assert!(
            penalty_progress(7.0, b, Some(at(28.0)), now) > 1.0,
            "an older anchor keeps growing past the three-week reference"
        );
        assert_eq!(penalty_progress(0.0, b, Some(at(21.0)), now), 0.0);
        assert_eq!(penalty_progress(7.0, 0.0, Some(at(21.0)), now), 0.0);
    }
}
