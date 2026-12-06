// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Danish grid tariffs from Energi Data Service (keyless, no account).
//
// Dataset `DatahubPricelist`, ChargeType `D03` (grid/transport tariff). Each
// record is one netselskab (ChargeOwner) with an hourly Price1..24 profile in
// DKK/kWh and a validity window (ValidFrom/ValidTo). We pick the operator by a
// case-insensitive substring of its name, keep the record valid on the query
// date, and expose the 24 hourly prices in EUR/kWh (PriceN = hour N-1, local
// time). It replaces the flat import markup; the tariff model adds
// `hourly_extra_eur_kwh` (system/transmission tariffs, elafgift, retailer) on
// top.
//
// The API is aggressively rate-limited (HTTP 429 after a few requests), so
// this is fetched at most once per day and cached by the caller.

use serde::Deserialize;

pub const HOST: &str = "api.energidataservice.dk";
/// DKK per EUR. The API returns DKK; the tariff model works in EUR/kWh.
/// Fixed rate: good enough for tariff planning (prices change <2 %/year).
pub const DKK_PER_EUR: f64 = 7.46;

pub fn build_path(owner: &str, date: &str) -> String {
    // Filter to D03 (grid tariff) for owners whose name contains `owner`, and
    // sort newest-valid first so the first hit is the current schedule.
    let filter = format!(
        "{{\"ChargeType\":[\"D03\"],\"ChargeOwner\":[\"{}\"]}}",
        owner.replace('"', ""),
    );
    let enc = urlencode(&filter);
    format!(
        "/dataset/DatahubPricelist?limit=20&sort=ValidFrom%20desc&filter={enc}&start={date}&end={date}"
    )
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    records: Vec<RawRecord>,
}

#[derive(Deserialize)]
struct RawRecord {
    #[serde(rename = "ChargeOwner", default)]
    owner: String,
    #[serde(rename = "ChargeTypeCode", default)]
    code: String,
    #[serde(rename = "ValidFrom", default)]
    valid_from: String,
    #[serde(flatten)]
    prices: std::collections::BTreeMap<String, serde_json::Value>,
}

/// A resolved 24-hour grid tariff in EUR/kWh (index 0 = hour 0..1 local).
#[derive(Clone, Debug, PartialEq)]
pub struct GridTariff {
    pub owner: String,
    pub code: String,
    pub valid_from: String,
    /// EUR/kWh per local hour (24 entries).
    pub eur_kwh: [f64; 24],
}

impl GridTariff {
    /// Mean over the day (EUR/kWh) — a sensible single-number fallback.
    pub fn mean(&self) -> f64 {
        self.eur_kwh.iter().sum::<f64>() / 24.0
    }
}

/// Parse the API response into a GridTariff. Picks the record with the latest
/// ValidFrom <= the query day (the API sorts desc, so the first valid record).
/// Returns None when no record matches the owner.
pub fn parse(body: &str) -> Result<Option<GridTariff>, String> {
    let raw: Raw = serde_json::from_str(body.trim()).map_err(|e| format!("json: {e}"))?;
    let rec = raw.records.into_iter().next();
    let Some(r) = rec else { return Ok(None) };
    let mut eur = [0.0f64; 24];
    for (h, e) in eur.iter_mut().enumerate() {
        let key = format!("Price{}", h + 1);
        let dkk = r.prices.get(&key).and_then(|v| v.as_f64()).unwrap_or(0.0);
        *e = dkk / DKK_PER_EUR;
    }
    Ok(Some(GridTariff {
        owner: r.owner,
        code: r.code,
        valid_from: r.valid_from,
        eur_kwh: eur,
    }))
}

/// Live fetch (blocking). Read once/day and cache; the API rate-limits.
pub fn fetch(owner: &str, date: &str) -> Result<Option<GridTariff>, String> {
    let body = crate::prices::https_get(HOST, 443, &build_path(owner, date))?;
    parse(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"total":1,"records":[{
        "ChargeOwner":"TREFOR El-net Øst A/S","ChargeType":"D03","ChargeTypeCode":"46",
        "ResolutionDuration":"PT1H","Price1":0.14,"Price2":0.56,"Price24":0.42,
        "ValidFrom":"2027-10-01T00:00:00","ValidTo":"2028-01-01T00:00:00"}]}"#;

    #[test]
    fn parse_reads_hourly_dkk_to_eur() {
        let t = parse(SAMPLE).unwrap().unwrap();
        assert_eq!(t.owner, "TREFOR El-net Øst A/S");
        assert!((t.eur_kwh[0] - 0.14 / DKK_PER_EUR).abs() < 1e-9);
        assert!((t.eur_kwh[1] - 0.56 / DKK_PER_EUR).abs() < 1e-9);
        assert!((t.eur_kwh[23] - 0.42 / DKK_PER_EUR).abs() < 1e-9);
        // Missing hours default to zero.
        assert_eq!(t.eur_kwh[10], 0.0);
    }

    #[test]
    fn parse_empty_is_none() {
        assert!(parse(r#"{"total":0,"records":[]}"#).unwrap().is_none());
    }

    #[test]
    fn path_has_owner_and_date() {
        let p = build_path("Radius Elnet A/S", "2026-12-04");
        assert!(p.contains("start=2026-12-04"));
        assert!(p.contains("D03"));
        assert!(p.contains("%22Radius%20Elnet%20A%2FS%22"));
    }
}
