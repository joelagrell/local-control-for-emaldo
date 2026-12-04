// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// MET Norway cross-check weather source (keyless, no account). The compact
// endpoint gives hourly air temperature and total cloud fraction. It does not
// publish irradiance, so it is not a drop-in PV source — its value is a second
// opinion on air temperature and cloud cover, which the PV model uses for the
// cell-temperature derate and cloud sanity checks.
//
// MET Norway's terms require an identifying User-Agent and forbid aggressive
// polling; `https_get` sends one and the caller caches.

use serde::Deserialize;

pub const HOST: &str = "api.met.no";

pub fn build_path(lat: f64, lon: f64) -> String {
    format!("/weatherapi/locationforecast/2.0/compact?lat={lat:.4}&lon={lon:.4}")
}

/// Hourly point from the compact series.
#[derive(Clone, Copy, Debug, Default)]
pub struct Point {
    pub time: i64,
    pub air_temp_c: f64,
    /// Total cloud fraction 0..100, if present.
    pub cloud_pct: f64,
}

#[derive(Deserialize)]
struct Raw {
    properties: RawProps,
}
#[derive(Deserialize)]
struct RawProps {
    #[serde(default)]
    timeseries: Vec<RawEntry>,
}
#[derive(Deserialize)]
struct RawEntry {
    time: String,
    #[serde(default)]
    data: RawData,
}
#[derive(Deserialize, Default)]
struct RawData {
    #[serde(default)]
    instant: RawInstant,
}
#[derive(Deserialize, Default)]
struct RawInstant {
    #[serde(default)]
    details: serde_json::Value,
}

fn parse_iso_z(s: &str) -> Option<i64> {
    // "2026-12-04T14:00:00Z"
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let n = |a: usize, l: usize| s.get(a..a + l)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0, 4)?, n(5, 2)?, n(8, 2)?);
    let (h, mi, se) = (n(11, 2)?, n(14, 2)?, n(17, 2)?);
    Some(crate::timectl::ymd_to_unix_days(y, mo, d) * 86400 + h * 3600 + mi * 60 + se)
}

/// Parse the compact JSON into hourly points.
pub fn parse(body: &str) -> Result<Vec<Point>, String> {
    let raw: Raw = serde_json::from_str(body).map_err(|e| format!("json: {e}"))?;
    let mut out = Vec::new();
    for e in raw.properties.timeseries {
        let Some(t) = parse_iso_z(&e.time) else { continue };
        let det = &e.data.instant.details;
        out.push(Point {
            time: t,
            air_temp_c: det.get("air_temperature").and_then(|v| v.as_f64()).unwrap_or(f64::NAN),
            cloud_pct: det
                .get("cloud_area_fraction")
                .and_then(|v| v.as_f64())
                .unwrap_or(f64::NAN),
        });
    }
    out.sort_by_key(|p| p.time);
    Ok(out)
}

/// Live fetch (blocking). Read-only; cache the result, do not poll per tick.
pub fn fetch(lat: f64, lon: f64) -> Result<Vec<Point>, String> {
    let body = crate::prices::https_get(HOST, 443, &build_path(lat, lon))?;
    parse(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_has_lat_lon() {
        let p = build_path(55.7, 12.5);
        assert!(p.contains("lat=55.7000"));
        assert!(p.contains("lon=12.5000"));
        assert!(p.contains("compact"));
    }

    #[test]
    fn parse_reads_first_points() {
        let body = r#"{"properties":{"timeseries":[
            {"time":"2026-12-04T14:00:00Z","data":{"instant":{"details":{"air_temperature":5.5,"cloud_area_fraction":100.0}}}},
            {"time":"2026-12-04T15:00:00Z","data":{"instant":{"details":{"air_temperature":5.2,"cloud_area_fraction":80.0}}}}
        ]}}"#;
        let pts = parse(body).unwrap();
        assert_eq!(pts.len(), 2);
        assert!((pts[0].air_temp_c - 5.5).abs() < 1e-9);
        assert!((pts[1].cloud_pct - 80.0).abs() < 1e-9);
        assert!(pts[1].time > pts[0].time);
    }
}
