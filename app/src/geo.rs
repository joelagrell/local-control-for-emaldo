// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Address -> latitude/longitude via OpenStreetMap Nominatim (keyless, no
// account). Used for onboarding: the user types an address and the PV
// forecast / sunrise calculations get the coordinates without them finding
// lat/long by hand.
//
// Nominatim's usage policy requires an identifying User-Agent and at most one
// request per second. `https_get` already sends a UA; the caller must not poll
// this per tick — it is meant for a one-shot lookup when a config is saved.

use serde::Deserialize;

pub const HOST: &str = "nominatim.openstreetmap.org";

pub fn build_path(query: &str) -> String {
    // Minimal percent-encoding for the query parameter (space + reserved).
    let mut enc = String::new();
    for b in query.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                enc.push(b as char)
            }
            b' ' => enc.push_str("%20"),
            _ => enc.push_str(&format!("%{b:02X}")),
        }
    }
    format!("/search?q={enc}&format=jsonv2&limit=1&addressdetails=0")
}

#[derive(Deserialize)]
struct RawHit {
    lat: String,
    lon: String,
    #[serde(default)]
    display_name: Option<String>,
}

/// A resolved location.
#[derive(Clone, Debug, PartialEq)]
pub struct Location {
    pub latitude: f64,
    pub longitude: f64,
    pub display_name: String,
}

/// Parse a Nominatim JSON response (array of hits) into the first result.
pub fn parse(body: &str) -> Result<Option<Location>, String> {
    let hits: Vec<RawHit> = serde_json::from_str(body.trim()).map_err(|e| format!("json: {e}"))?;
    let Some(h) = hits.into_iter().next() else {
        return Ok(None);
    };
    let latitude = h.lat.parse::<f64>().map_err(|_| "bad lat".to_string())?;
    let longitude = h.lon.parse::<f64>().map_err(|_| "bad lon".to_string())?;
    Ok(Some(Location {
        latitude,
        longitude,
        display_name: h.display_name.unwrap_or_default(),
    }))
}

/// Live lookup (blocking HTTPS). Read-only; not for per-tick use.
pub fn geocode(query: &str) -> Result<Option<Location>, String> {
    if query.trim().is_empty() {
        return Ok(None);
    }
    let body = crate::prices::https_get(HOST, 443, &build_path(query))?;
    parse(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_encodes_spaces() {
        let p = build_path("Rådhuspladsen 1, København");
        assert!(p.starts_with("/search?q="));
        assert!(p.contains("%20"));
        assert!(!p.contains(' '));
        assert!(p.contains("format=jsonv2"));
    }

    #[test]
    fn parse_reads_first_hit() {
        let body = r#"[{"lat":"55.6761","lon":"12.5683","display_name":"Copenhagen, Denmark"}]"#;
        let loc = parse(body).unwrap().unwrap();
        assert!((loc.latitude - 55.6761).abs() < 1e-6);
        assert!((loc.longitude - 12.5683).abs() < 1e-6);
        assert!(loc.display_name.contains("Copenhagen"));
    }

    #[test]
    fn parse_empty_is_none() {
        assert!(parse("[]").unwrap().is_none());
    }
}
