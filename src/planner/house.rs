//! The house-import table: what the flat behind its own meter is expected to import in an
//! MTU, which is what makes the sharing revenue per bucket meaningful.
//!
//! # Why a table and not a forecast
//!
//! Sharing allocates `min(export, house import)` per 15-minute MTU automatically, so the
//! planner's only use for the house is pricing: an exported kWh the house absorbs is worth
//! the avoided energy component, not the market price. The house load is a known shape with
//! a known seasonal level, and sharing runs for a short window, so it is fitted once and
//! shipped as data (`model/house/fit.py` writes it) instead of pulled as a feed.
//!
//! # Contract
//!
//! * `month × regime × 96` mean kW, indexed by **Prague wall clock** on the quarter hour.
//!   A DST day is 92 or 100 MTUs; the lookup follows the clock, not the absolute offset.
//! * `regime` is the operator's `heating_enabled` directive, not an inference: the heating
//!   is a human fact, and the March 2026 measurement failed at 31 % overprediction when it
//!   was assumed from temperature.
//! * A missing or malformed table is a boot error, never a silent zero: the embedded copy
//!   is a compile-time artifact and the tests pin it, so a broken one cannot ship.
//!
//! The table is static data, not policy: changing it is a refit and a rebuild, which is the
//! right frequency for a house's load shape.

use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::Deserialize;
use thiserror::Error;

use crate::units::AcKw;

/// The embedded table, fitted by `model/house/fit.py`.
const EMBEDDED: &str = include_str!("../../maps/house_profile.json");

/// Quarter hours in a civil day.
const SLOTS: usize = 96;

/// Sanity bound on a fitted value: a flat that pulls more than this in one MTU is a data
/// error, and a table that says so must fail to load rather than price a plan.
const MAX_KW: f64 = 25.0;

/// Which load regime the table row describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Regime {
    /// Space heating off: base load, hot water and behaviour.
    Base,
    /// Space heating on. Selected by `Directives::heating_enabled`.
    Heating,
}

impl Regime {
    fn field(self) -> &'static str {
        match self {
            Regime::Base => "base",
            Regime::Heating => "heating",
        }
    }
}

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("house profile is not valid JSON: {0}")]
    Json(String),
    #[error("house profile version {0} is not 1")]
    Version(u32),
    #[error("house profile has {0} months, expected 12")]
    Months(usize),
    #[error("the Prague zone is not available: {0}")]
    Zone(String),
    #[error("house profile has no month {month:02}")]
    MissingMonth { month: u8 },
    #[error("house profile month {month:02} {regime} has {slots} slots, expected {SLOTS}")]
    Slots {
        month: u8,
        regime: &'static str,
        slots: usize,
    },
    #[error(
        "house profile month {month:02} {regime} slot {slot} is {value}, not a finite 0..={MAX_KW} kW value"
    )]
    Value {
        month: u8,
        regime: &'static str,
        slot: usize,
        value: f64,
    },
}

#[derive(Debug, Deserialize)]
struct Document {
    version: u32,
    months: BTreeMap<String, Row>,
}

#[derive(Debug, Deserialize)]
struct Row {
    base: Vec<f64>,
    heating: Vec<f64>,
}

/// One month's rows, both regimes.
#[derive(Debug, Clone)]
struct Month {
    base: Vec<AcKw>,
    heating: Vec<AcKw>,
}

impl Month {
    fn get(&self, regime: Regime) -> &[AcKw] {
        match regime {
            Regime::Base => &self.base,
            Regime::Heating => &self.heating,
        }
    }
}

/// The fitted house-import table, ready to answer `HouseProfile::at`.
#[derive(Debug, Clone)]
pub struct HouseProfile {
    /// January first.
    months: [Month; 12],
    zone: TimeZone,
}

impl HouseProfile {
    /// The table compiled into the binary.
    ///
    /// Panics on a broken table on purpose: the tests pin the embedded file, so a malformed
    /// one is a build defect, and a silently zero house input would misprice every shared
    /// kWh instead of failing where it can be seen.
    pub fn embedded() -> Self {
        Self::parse(EMBEDDED).expect("the embedded house profile is valid")
    }

    pub fn parse(json: &str) -> Result<Self, ProfileError> {
        let doc: Document =
            serde_json::from_str(json).map_err(|error| ProfileError::Json(error.to_string()))?;
        if doc.version != 1 {
            return Err(ProfileError::Version(doc.version));
        }
        if doc.months.len() != 12 {
            return Err(ProfileError::Months(doc.months.len()));
        }

        let mut months = Vec::with_capacity(12);
        for month in 1..=12u8 {
            let key = format!("{month:02}");
            let row = doc
                .months
                .get(&key)
                .ok_or(ProfileError::MissingMonth { month })?;
            months.push(Month {
                base: values(month, Regime::Base, &row.base)?,
                heating: values(month, Regime::Heating, &row.heating)?,
            });
        }

        Ok(Self {
            months: months
                .try_into()
                .unwrap_or_else(|_| unreachable!("twelve months were pushed")),
            zone: TimeZone::get("Europe/Prague")
                .map_err(|error| ProfileError::Zone(error.to_string()))?,
        })
    }

    /// Expected house import at `start` (unix seconds), kW AC.
    ///
    /// A timestamp outside the representable range reads as zero; every caller passes an
    /// MTU start, so that branch is a defence, not a case the planner plans on.
    pub fn at(&self, start: i64, regime: Regime) -> AcKw {
        let Ok(stamp) = Timestamp::from_second(start) else {
            return AcKw::ZERO;
        };
        let local = stamp.to_zoned(self.zone.clone());
        let month = (local.month() as usize).clamp(1, 12) - 1;
        let slot = local.hour().max(0) as usize * 4 + local.minute().max(0) as usize / 15;
        self.months[month].get(regime)[slot.min(SLOTS - 1)]
    }
}

fn values(month: u8, regime: Regime, raw: &[f64]) -> Result<Vec<AcKw>, ProfileError> {
    if raw.len() != SLOTS {
        return Err(ProfileError::Slots {
            month,
            regime: regime.field(),
            slots: raw.len(),
        });
    }
    raw.iter()
        .enumerate()
        .map(|(slot, value)| {
            if !value.is_finite() || *value < 0.0 || *value > MAX_KW {
                return Err(ProfileError::Value {
                    month,
                    regime: regime.field(),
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
        table.at(stamp, Regime::Heating)
    }

    #[test]
    fn the_embedded_table_loads_and_is_the_full_shape() {
        let table = HouseProfile::embedded();
        assert_eq!(table.months.len(), 12);
        for month in &table.months {
            assert_eq!(month.base.len(), SLOTS);
            assert_eq!(month.heating.len(), SLOTS);
        }
    }

    #[test]
    fn a_winter_midday_reads_the_heating_row_by_wall_clock() {
        let table = HouseProfile::embedded();
        // 12:00 Prague is slot 48 of the day; the heating row at noon is ~2 kW.
        let value = at_local(&table, 1, 15, 12, 0);
        assert!(
            (1.0..4.0).contains(&value.get()),
            "January noon should be a heating load, got {value} kW"
        );
        // The same instant fifteen minutes earlier is a different slot, not the same one.
        assert_ne!(
            at_local(&table, 1, 15, 12, 0),
            at_local(&table, 1, 15, 11, 45)
        );
    }

    #[test]
    fn a_malformed_row_is_refused() {
        let json = r#"{"version":1,"months":{}}"#;
        assert!(matches!(
            HouseProfile::parse(json),
            Err(ProfileError::Months(0))
        ));
    }

    #[test]
    fn a_value_outside_the_bound_is_refused() {
        let mut doc: serde_json::Value =
            serde_json::from_str(EMBEDDED).expect("the embedded table parses");
        doc["months"]["01"]["heating"][0] = serde_json::json!(999.0);
        let text = serde_json::to_string(&doc).expect("serializes");
        assert!(matches!(
            HouseProfile::parse(&text),
            Err(ProfileError::Value { .. })
        ));
    }
}
