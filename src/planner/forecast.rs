//! forecast.solar: the client and the published-interval → MTU split.
//!
//! # Contract
//!
//! PV is **DC** energy for one MTU — array output before any conversion. `Slot::pv_kw` is
//! DC on purpose: every AC-side number is produced by a `Params` efficiency path. One
//! array: 16.5 kWp, azimuth 200°, tilt 37°. The calibration ratio is applied when the
//! horizon is assembled, so the DP only ever sees calibrated numbers.

use std::collections::BTreeMap;
use std::future::Future;

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use thiserror::Error;

use crate::planner::Mtu;
use crate::units::{DcKwh, Hours};

/// The estimate endpoint; the site is appended as path segments.
const ESTIMATE: &str = "https://api.forecast.solar/estimate";

/// The day-ahead MTU length. The forecast is coarser — one value per published interval —
/// and every interval is spread onto this grid.
const MTU_SECS: i64 = 900;

/// Forecast PV for one MTU, DC, already calibrated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PvPoint {
    pub mtu: Mtu,
    pub dc_kwh: DcKwh,
}

/// Where PV forecasts come from.
pub trait PvSource: Send + Sync + 'static {
    fn fetch(
        &self,
        from: Date,
        to: Date,
    ) -> impl Future<Output = Result<Vec<PvPoint>, ForecastError>> + Send;
}

#[derive(Debug, Error)]
pub enum ForecastError {
    #[error("forecast.solar request failed: {0}")]
    Network(String),
    #[error("forecast.solar answered HTTP {0}")]
    Http(u16),
    /// The free tier's 12-requests-per-hour budget is spent. `retry_at` is the server's own
    /// `x-ratelimit-retry-at` header in unix seconds when it sent a parseable one; the
    /// horizon must not attempt again before it, because the next call is guaranteed to 429.
    #[error("forecast.solar rate limit reached (HTTP 429); retry at {retry_at:?}")]
    RateLimited { retry_at: Option<i64> },
    #[error("could not parse the forecast response: {0}")]
    Parse(String),
}

/// The plant's array, as forecast.solar needs it. Boot config, not policy.
#[derive(Debug, Clone, Copy)]
pub struct Site {
    pub latitude: f64,
    pub longitude: f64,
    /// Panel tilt from horizontal, degrees.
    pub declination: f64,
    /// Compass bearing, degrees — 0 north, 180 south.
    pub azimuth: f64,
    pub kwp: f64,
}

impl Site {
    /// forecast.solar measures azimuth from south: 0 = south, −90 = east, +90 = west.
    /// A compass bearing of 200° is therefore sent as 20°.
    fn api_azimuth(&self) -> f64 {
        self.azimuth - 180.0
    }
}

/// The real forecast.solar client.
pub struct ForecastSolar {
    http: reqwest::Client,
    site: Site,
}

impl ForecastSolar {
    pub fn new(http: reqwest::Client, site: Site) -> Self {
        Self { http, site }
    }
}

impl PvSource for ForecastSolar {
    fn fetch(
        &self,
        _from: Date,
        _to: Date,
    ) -> impl Future<Output = Result<Vec<PvPoint>, ForecastError>> + Send {
        let site = self.site;
        async move {
            // The estimate endpoint has no date range: it always answers with its own
            // horizon, and the horizon module decides which MTUs matter.
            let url = format!(
                "{ESTIMATE}/{:.4}/{:.4}/{:.2}/{:.2}/{:.2}",
                site.latitude,
                site.longitude,
                site.declination,
                site.api_azimuth(),
                site.kwp
            );

            let response = self
                .http
                .get(url)
                .send()
                .await
                .map_err(|e| ForecastError::Network(e.to_string()))?;
            let status = response.status();
            // Read before `.text()` consumes the response: the 429 carries the only
            // authoritative answer to "when may I ask again".
            let retry_at = retry_at(response.headers());
            let body = response
                .text()
                .await
                .map_err(|e| ForecastError::Network(e.to_string()))?;

            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(ForecastError::RateLimited { retry_at });
            }
            if !status.is_success() {
                return Err(ForecastError::Http(status.as_u16()));
            }

            parse_estimate(&body)
        }
    }
}

/// The `x-ratelimit-retry-at` header as unix seconds.
///
/// forecast.solar sends an RFC 3339 stamp with a local offset
/// (`2026-11-06T13:23:24+01:00`). A missing or unparseable header is `None`, not an error:
/// the horizon still backs off on its own floor.
pub fn retry_at(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let raw = headers.get("x-ratelimit-retry-at")?.to_str().ok()?;
    raw.trim()
        .parse::<Timestamp>()
        .ok()
        .map(|stamp| stamp.as_second())
}

/// Turns `result.watt_hours_period` into quarter-hour MTUs.
///
/// The API publishes **Wh per interval, keyed by the interval's end**. Its documentation is
/// explicit — the value is "for the period from last timestamp to the timestamp in the key" —
/// and the body bears it out: `watt_hours_period[k]` is exactly
/// `watt_hours[k] - watt_hours[previous]`. The key at `08:00` therefore carries the energy of
/// `07:00..08:00`, not of `08:00..09:00`.
///
/// So the stamps are taken as instants, in order, and each value is spread over the MTUs its
/// interval actually covers, pro rata by overlap. A full hour becomes four equal quarters;
/// the sunrise and sunset keys are partial intervals and land only on the edge MTUs they
/// touch, which is why the minutes of a stamp are kept rather than floored. The energy is
/// conserved: the points sum to the day's total.
pub fn parse_estimate(json: &str) -> Result<Vec<PvPoint>, ForecastError> {
    let doc: serde_json::Value =
        serde_json::from_str(json).map_err(|e| ForecastError::Parse(e.to_string()))?;
    let periods = doc
        .get("result")
        .and_then(|result| result.get("watt_hours_period"))
        .and_then(|periods| periods.as_object())
        .ok_or_else(|| ForecastError::Parse("no result.watt_hours_period".to_string()))?;

    let zone = TimeZone::get("Europe/Prague")
        .map_err(|e| ForecastError::Parse(format!("no Prague tz: {e}")))?;

    // Instant and Wh for every key. The order is the meaning: a key's interval starts at its
    // predecessor, so the vector must be sorted even when the object's order already is.
    let mut stamps = periods
        .iter()
        .map(|(stamp, value)| {
            let wh = value
                .as_f64()
                .ok_or_else(|| ForecastError::Parse(format!("non-numeric value at {stamp:?}")))?;
            Ok((instant(stamp, &zone)?, wh))
        })
        .collect::<Result<Vec<(i64, f64)>, ForecastError>>()?;
    stamps.sort_by_key(|(at, _)| *at);

    // Accumulated per MTU before conversion, so a boundary key and the hour before it add up
    // instead of one overwriting the other.
    let mut kwh: BTreeMap<i64, f64> = BTreeMap::new();
    for pair in stamps.windows(2) {
        let (from, _) = pair[0];
        let (to, wh) = pair[1];
        let span = to - from;
        if span <= 0 {
            continue;
        }
        let mut mtu = from - from.rem_euclid(MTU_SECS);
        while mtu < to {
            let overlap = (to.min(mtu + MTU_SECS) - from.max(mtu)).max(0);
            if overlap > 0 {
                *kwh.entry(mtu).or_insert(0.0) += wh / 1000.0 * overlap as f64 / span as f64;
            }
            mtu += MTU_SECS;
        }
    }

    // The first key opens no interval, so its value has no span to sit in. The API sends zero
    // there (it is sunrise), but a nonzero one is placed in the MTU containing it rather than
    // dropped silently.
    if let Some((at, wh)) = stamps.first().copied() {
        if wh != 0.0 {
            let mtu = at - at.rem_euclid(MTU_SECS);
            *kwh.entry(mtu).or_insert(0.0) += wh / 1000.0;
        }
    }

    Ok(kwh
        .into_iter()
        .map(|(start, dc_kwh)| PvPoint {
            mtu: Mtu {
                start,
                hours: Hours::new(0.25),
            },
            dc_kwh: DcKwh::new(dc_kwh),
        })
        .collect())
}

/// The instant of one published key, seconds included.
///
/// The regular keys are whole local hours; the first and last of a day are the sunrise and
/// sunset instants and carry odd minutes (`"2026-12-09 15:54:01"`). Those are the interval
/// boundaries, so the seconds are part of the datum.
fn instant(stamp: &str, zone: &TimeZone) -> Result<i64, ForecastError> {
    let bad = || ForecastError::Parse(format!("bad stamp {stamp:?}"));
    let text = stamp.trim();
    let (date, time) = text.split_once(' ').ok_or_else(bad)?;

    let mut parts = date.split('-');
    let year: i16 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let month: i8 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let day: i8 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;

    let mut clock = time.split(':');
    let hour: i8 = clock.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let minute: i8 = clock
        .next()
        .map_or(Ok(0), |m| m.parse().map_err(|_| bad()))?;
    let second: i8 = clock
        .next()
        .map_or(Ok(0), |s| s.parse().map_err(|_| bad()))?;

    let date = Date::new(year, month, day).map_err(|_| bad())?;
    date.at(hour, minute, second, 0)
        .to_zoned(zone.clone())
        .map(|zoned| zoned.timestamp().as_second())
        .map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ESTIMATE_BODY: &str = r#"{"result":{"watts":{},"watt_hours_period":{"2026-11-06 07:00:25":0,"2026-11-06 08:00:00":400,"2026-11-06 09:00:00":1200},"watt_hours":{},"watt_hours_day":{}},"message":{"code":0,"type":"info","text":"ok"}}"#;

    /// 2026-11-06T08:00 Prague (CET, UTC+1).
    const HOUR_8: i64 = 1_793_948_400;

    fn at(points: &[PvPoint], start: i64) -> Option<f64> {
        points
            .iter()
            .find(|point| point.mtu.start == start)
            .map(|point| point.dc_kwh.get())
    }

    #[test]
    fn each_value_belongs_to_the_interval_ending_at_its_key() {
        // 07:00:25 is sunrise (0 Wh), 08:00 carries 400 Wh for 07:00:25..08:00, and 09:00
        // carries 1200 Wh for 08:00..09:00.
        let points = parse_estimate(ESTIMATE_BODY).expect("the captured body parses");

        let total = points.iter().map(|point| point.dc_kwh.get()).sum::<f64>();
        assert!(
            (total - 1.6).abs() < 1e-12,
            "the points sum to the published energy, got {total}"
        );

        for quarter in 0..4 {
            let start = HOUR_8 + quarter * 900;
            let kwh = at(&points, start).expect("the 08:00..09:00 interval");
            assert!(
                (kwh - 0.3).abs() < 1e-12,
                "1200 Wh over four quarters is 0.3 kWh each, got {kwh}"
            );
            assert_eq!(
                points
                    .iter()
                    .find(|point| point.mtu.start == start)
                    .expect("the point exists")
                    .mtu
                    .hours
                    .get(),
                0.25
            );
        }

        let before = (0..4)
            .map(|quarter| {
                at(&points, HOUR_8 - 3600 + quarter * 900).expect("the 07:00..08:00 interval")
            })
            .sum::<f64>();
        assert!(
            (before - 0.4).abs() < 1e-12,
            "the 400 Wh belongs to the hour before its key, got {before}"
        );
        let sunrise = at(&points, HOUR_8 - 3600).expect("the sunrise quarter");
        assert!(
            (sunrise - 0.4 * 875.0 / 3575.0).abs() < 1e-12,
            "the sunrise sliver is pro rata over 875 s of 3575 s, got {sunrise}"
        );

        assert!(
            at(&points, HOUR_8 + 3600).is_none(),
            "the last key opens no interval, so nothing is placed in 09:00..10:00"
        );
        assert!(
            points
                .windows(2)
                .all(|pair| pair[1].mtu.start - pair[0].mtu.start == 900),
            "the points are one contiguous quarter-hour grid"
        );
    }

    #[test]
    fn a_partial_interval_and_the_hour_before_it_both_survive() {
        // The 2026-12-09 shape: the last whole-hour key and the sunset key fall in the same
        // wall-clock hour. Flooring both let the sunset sliver overwrite the full hour.
        const T15: i64 = 1_796_824_800; // 2026-12-09T15:00 Prague (CET, UTC+1)
        let body = r#"{"result":{"watt_hours_period":{"2026-12-09 13:00:00":1387,"2026-12-09 14:00:00":1144,"2026-12-09 15:00:00":713,"2026-12-09 15:54:01":204}}}"#;

        let points = parse_estimate(body).expect("the captured body parses");

        for quarter in 0..4 {
            let kwh = at(&points, T15 - 3600 + quarter * 900).expect("14:00..15:00");
            assert!(
                (kwh - 0.17825).abs() < 1e-9,
                "713 Wh over four quarters is 0.17825 kWh each, got {kwh}"
            );
        }

        // 204 Wh cover 15:00..15:54:01 = 3241 s: three whole quarters and 541 s of a fourth.
        let full = 0.204 * 900.0 / 3241.0;
        let tail = 0.204 * 541.0 / 3241.0;
        for quarter in 0..3 {
            let kwh = at(&points, T15 + quarter * 900).expect("a whole sunset quarter");
            assert!((kwh - full).abs() < 1e-9, "got {kwh}");
        }
        let kwh = at(&points, T15 + 2700).expect("the partial sunset quarter");
        assert!(
            (kwh - tail).abs() < 1e-9,
            "the last quarter holds only the 541 s the sun was up, got {kwh}"
        );

        let total = points.iter().map(|point| point.dc_kwh.get()).sum::<f64>();
        assert!(
            (total - 3.448).abs() < 1e-9,
            "no interval is dropped or counted twice, got {total}"
        );
    }

    #[test]
    fn a_stamp_keeps_its_minutes_and_seconds() {
        let zone = TimeZone::get("Europe/Prague").expect("a zone");

        assert_eq!(
            instant("2026-11-06 07:00:25", &zone).expect("a sunrise stamp"),
            HOUR_8 - 3600 + 25,
            "a sunrise or sunset stamp is an instant, not an hour label"
        );
        assert_eq!(
            instant("2026-11-06 08:00", &zone).expect("minutes and seconds are optional"),
            HOUR_8
        );
        assert!(instant("soon", &zone).is_err());
    }

    #[test]
    fn a_forecast_of_zero_still_covers_its_intervals() {
        // Zero is a value, not an absence: the horizon must not read a dark day as "nothing
        // fetched yet" and go back to the network on every tick.
        let body =
            r#"{"result":{"watt_hours_period":{"2026-12-09 08:00:00":0,"2026-12-09 09:00:00":0}}}"#;

        let points = parse_estimate(body).expect("zero is a value");

        assert_eq!(points.len(), 4, "08:00..09:00 is four MTUs");
        assert!(
            points.iter().all(|point| point.dc_kwh.is_zero()),
            "every quarter is zero"
        );
    }

    /// The body the API served for this site on 2026-12-09. Kept because the shape is the
    /// evidence: the day's largest period is keyed 12:00, and solar noon here is 11:48, so the
    /// maximum belongs to the hour *ending* at its key.
    #[test]
    fn the_live_body_peaks_in_the_hour_ending_at_its_key() {
        let zone = TimeZone::get("Europe/Prague").expect("a zone");
        let points = parse_estimate(include_str!(
            "../../tests/fixtures/forecast_estimate_2026-12-09.json"
        ))
        .expect("the captured body parses");

        let midnight = instant("2026-12-09 00:00:00", &zone).expect("midnight");
        let today = points
            .iter()
            .filter(|point| point.mtu.start < midnight + 86_400)
            .copied()
            .collect::<Vec<_>>();

        let total = today.iter().map(|point| point.dc_kwh.get()).sum::<f64>();
        assert!(
            (total - 7.78).abs() < 1e-9,
            "the day's published 7780 Wh survives the split, got {total}"
        );

        let peak = today
            .iter()
            .max_by(|a, b| a.dc_kwh.get().total_cmp(&b.dc_kwh.get()))
            .expect("a non-empty day");
        assert_eq!(
            peak.mtu.start,
            instant("2026-12-09 12:00:00", &zone).expect("noon") - 900,
            "1437 Wh is the period 11:45..12:00, not 12:00..12:15"
        );

        // The sunset period 15:00..15:54:01 covers three whole quarters and 541 s of a fourth.
        let tail = at(
            &today,
            instant("2026-12-09 15:45:00", &zone).expect("evening"),
        )
        .expect("the partial sunset quarter");
        assert!(
            (tail - 0.204 * 541.0 / 3241.0).abs() < 1e-9,
            "the last quarter holds only the daylight it had, got {tail}"
        );
    }

    #[test]
    fn azimuth_is_sent_relative_to_south() {
        let site = Site {
            latitude: 50.08,
            longitude: 14.45,
            declination: 37.0,
            azimuth: 200.0,
            kwp: 16.5,
        };
        assert!(
            (site.api_azimuth() - 20.0).abs() < 1e-9,
            "200° compass is 20° west of south"
        );
    }

    #[test]
    fn a_body_without_a_period_map_is_an_error() {
        let err = parse_estimate(r#"{"result":{}}"#).expect_err("no periods");
        assert!(matches!(err, ForecastError::Parse(_)), "got {err:?}");
    }

    fn headers(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                value.parse().expect("header value"),
            );
        }
        map
    }

    #[test]
    fn the_retry_time_is_the_servers_own_clock() {
        // Verbatim from the Pi's 429 on 2026-11-06, which is 12:23:24 UTC.
        let map = headers(&[("x-ratelimit-retry-at", "2026-11-06T13:23:24+01:00")]);

        assert_eq!(
            retry_at(&map),
            Some(1_793_967_804),
            "a local-offset RFC 3339 stamp is the server's instant, not ours"
        );
    }

    #[test]
    fn an_absent_or_unreadable_retry_time_is_none() {
        assert_eq!(retry_at(&headers(&[])), None, "no header, no promise");
        assert_eq!(
            retry_at(&headers(&[("x-ratelimit-retry-at", "soon")])),
            None,
            "an unparseable header must not stop the horizon from backing off"
        );
    }
}
