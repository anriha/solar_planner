//! The house-import profile: what the flat behind its own meter is expected to import in an
//! MTU, which is what makes the sharing revenue per bucket meaningful.
//!
//! # Why a profile and not a forecast
//!
//! Sharing allocates `min(export, house import)` per 15-minute MTU automatically, so the
//! planner's only use for the house is pricing: an exported kWh the house absorbs is worth
//! the avoided energy component, not the market price. The house load is a known shape with
//! a known seasonal level, and sharing runs for a short window, so it is fitted once and
//! shipped as data (`model/house/fit.py` writes it) instead of pulled as a feed.
//!
//! # Contract
//!
//! * One 96-slot row of mean kW, indexed by **Prague wall clock** on the quarter hour. A DST
//!   day is 92 or 100 MTUs; the lookup follows the clock.
//! * The row is the trailing window's average day: the shape and the level the house has
//!   right now, not a seasonal model. A year of history would blur in a previous boiler
//!   stage and a mild autumn, neither of which is the load sharing is about to see.
//! * A missing or malformed profile is a boot error, never a silent zero: the embedded copy
//!   is a compile-time artifact and the tests pin it, so a broken one cannot ship.
//!
//! The profile is a snapshot of the days around the fit, not policy: a refit is a rebuild and
//! a deploy, and it belongs before a sharing window moves.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::Deserialize;
use thiserror::Error;

use crate::units::AcKw;

/// The embedded profile, fitted by `model/house/fit.py`.
const EMBEDDED: &str = include_str!("../../maps/house_profile.json");

/// Quarter hours in a civil day.
const SLOTS: usize = 96;

/// The document version this reader understands.
const VERSION: u32 = 3;

/// Sanity bound on a fitted value: a flat that pulls more than this in one MTU is a data
/// error, and a profile that says so must fail to load rather than price a plan.
const MAX_KW: f64 = 25.0;

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("house profile is not valid JSON: {0}")]
    Json(String),
    #[error("house profile version {0} is not {VERSION}")]
    Version(u32),
    #[error("the Prague zone is not available: {0}")]
    Zone(String),
    #[error("house profile has {slots} slots, expected {SLOTS}")]
    Slots { slots: usize },
    #[error("house profile slot {slot} is {value}, not a finite 0..={MAX_KW} kW value")]
    Value { slot: usize, value: f64 },
}

#[derive(Debug, Deserialize)]
struct Document {
    version: u32,
    /// Defaulted so an older document shape reaches the version check instead of failing as
    /// a missing field; the error then says which version was found.
    #[serde(default)]
    kw: Vec<f64>,
}

/// The fitted house-import profile, ready to answer [`HouseProfile::at`].
#[derive(Debug, Clone)]
pub struct HouseProfile {
    kw: Vec<AcKw>,
    zone: TimeZone,
}

impl HouseProfile {
    /// The profile compiled into the binary.
    ///
    /// Panics on a broken profile on purpose: the tests pin the embedded file, so a malformed
    /// one is a build defect, and a silently zero house input would misprice every shared
    /// kWh instead of failing where it can be seen.
    pub fn embedded() -> Self {
        Self::parse(EMBEDDED).expect("the embedded house profile is valid")
    }

    pub fn parse(json: &str) -> Result<Self, ProfileError> {
        let doc: Document =
            serde_json::from_str(json).map_err(|error| ProfileError::Json(error.to_string()))?;
        if doc.version != VERSION {
            return Err(ProfileError::Version(doc.version));
        }
        Ok(Self {
            kw: values(&doc.kw)?,
            zone: TimeZone::get("Europe/Prague")
                .map_err(|error| ProfileError::Zone(error.to_string()))?,
        })
    }

    /// Expected house import at `start` (unix seconds), kW AC.
    ///
    /// A timestamp outside the representable range reads as zero; every caller passes an
    /// MTU start, so that branch is a defence, not a case the planner plans on.
    pub fn at(&self, start: i64) -> AcKw {
        let Ok(stamp) = Timestamp::from_second(start) else {
            return AcKw::ZERO;
        };
        let local = stamp.to_zoned(self.zone.clone());
        let slot = local.hour().max(0) as usize * 4 + local.minute().max(0) as usize / 15;
        self.kw[slot.min(SLOTS - 1)]
    }
}

fn values(raw: &[f64]) -> Result<Vec<AcKw>, ProfileError> {
    if raw.len() != SLOTS {
        return Err(ProfileError::Slots { slots: raw.len() });
    }
    raw.iter()
        .enumerate()
        .map(|(slot, value)| {
            if !value.is_finite() || *value < 0.0 || *value > MAX_KW {
                return Err(ProfileError::Value {
                    slot,
                    value: *value,
                });
            }
            Ok(AcKw::new(*value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_local(table: &HouseProfile, month: i8, day: i8, hour: i8, minute: i8) -> AcKw {
        let stamp = jiff::civil::date(2026, month, day)
            .at(hour, minute, 0, 0)
            .to_zoned(table.zone.clone())
            .expect("a valid civil time")
            .timestamp()
            .as_second();
        table.at(stamp)
    }

    #[test]
    fn the_embedded_profile_loads_and_is_a_house_day() {
        let table = HouseProfile::embedded();
        assert_eq!(table.kw.len(), SLOTS);
        let daily_kwh: f64 = table.kw.iter().map(|kw| kw.get() * 0.25).sum();
        assert!(
            (30.0..=80.0).contains(&daily_kwh),
            "a fitted day should be a flat's heating-season use, got {daily_kwh} kWh"
        );
    }

    #[test]
    fn a_winter_midday_reads_its_slot_by_wall_clock() {
        let table = HouseProfile::embedded();
        // 12:00 Prague is slot 48 of the day; the fitted noon is a heating load.
        let value = at_local(&table, 12, 3, 12, 0);
        assert!(
            (1.0..4.0).contains(&value.get()),
            "December noon should be a heating load, got {value} kW"
        );
        // The same instant fifteen minutes earlier is a different slot, not the same one.
        assert_ne!(
            at_local(&table, 12, 3, 12, 0),
            at_local(&table, 12, 3, 11, 45)
        );
    }

    #[test]
    fn a_previous_document_shape_is_refused() {
        for version in [1, 2] {
            let json = format!(r#"{{"version":{version},"months":{{}}}}"#);
            assert!(matches!(
                HouseProfile::parse(&json),
                Err(ProfileError::Version(_))
            ));
        }
    }

    #[test]
    fn a_short_profile_is_refused() {
        let json = r#"{"version":3,"kw":[1.0,2.0]}"#;
        assert!(matches!(
            HouseProfile::parse(json),
            Err(ProfileError::Slots { slots: 2 })
        ));
    }

    #[test]
    fn a_value_outside_the_bound_is_refused() {
        let mut doc: serde_json::Value =
            serde_json::from_str(EMBEDDED).expect("the embedded profile parses");
        doc["kw"][0] = serde_json::json!(999.0);
        let text = serde_json::to_string(&doc).expect("serializes");
        assert!(matches!(
            HouseProfile::parse(&text),
            Err(ProfileError::Value { .. })
        ));
    }
}
