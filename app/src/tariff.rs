// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Buy/sell price model: turns a raw spot price (EUR/kWh) into the price the
// house actually pays for importing a kWh and receives for exporting one.
//
//   import = spot + import_markup + spot * vat
//   export = (spot - export_fee).max(export_floor) * (1 or vs. vat, per flags)
//
// `markup` bundles the fixed per-kWh layers a retailer/grid adds on top of the
// spot price: netselskab tariff, systemtarif, elafgift (energy tax), and the
// retailer's own margin. `vat` is the Danish 25 %; it applies to the taxable
// part of the import price (markup + spot), while the elafgift refund and
// feed-in revenue differ per retailer — so both are plain flags/numbers the
// user can set to match their bill, not hard-coded assumptions.
//
// The country presets only pre-fill *typical* values so a new install is not
// silently wrong; the user is expected to type their actual netselskab and
// retailer markup. No network calls: all values are static/configured.

use serde::{Deserialize, Serialize};

/// Price layers. All EUR/kWh except the percentage fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TariffConfig {
    /// Enabled: apply the markup/VAT/export model. Off: import == export ==
    /// spot (the historical behaviour).
    pub enabled: bool,
    /// Country preset used only to seed defaults in the UI / docs:
    /// "dk" | "se" | "fi" | "custom".
    pub preset: String,
    /// Flat per-kWh cost added to the spot price on import (before VAT):
    /// grid tariff + energy tax + retailer margin.
    ///
    /// Sweden (Kraftringen Nät + Bixia spotpåslag): grid transfer fee
    /// 0.20 SEK/kWh, energy tax 0.36 SEK/kWh, Bixia margin ~0.05 SEK/kWh →
    /// ~0.61 SEK/kWh ≈ 0.056 EUR/kWh. VAT (25 %) is added separately by the
    /// price model; the markup itself is quoted before VAT.
    pub import_markup_eur_kwh: f64,
    /// Fraction of the spot (ex VAT) charged as part of the *flat* import
    /// markup, e.g. Kraftringen's transfer fee has a 5 % spot component.
    #[serde(default)]
    pub import_markup_spot_share: f64,
    /// Fraction of the spot (ex VAT) charged as part of the *hourly* grid
    /// tariff (see `hourly_grid_eur`).
    #[serde(default)]
    pub hourly_grid_share: f64,
    /// VAT/tax rate applied on top of (spot + import markup), e.g. 0.25 for
    /// Denmark. 0 disables.
    pub vat_rate: f64,
    /// Whether VAT is added to the import price. Some business setups recover
    /// it; households do not. Default true.
    pub vat_on_import: bool,
    /// Fixed fee per kWh subtracted from the spot price on export (grid
    /// operator handling). 0 = none.
    pub export_fee_eur_kwh: f64,
    /// Floor the export price may not fall below after the fee (e.g. a
    /// guaranteed minimum feed-in). May be negative to model a cost to export.
    pub export_floor_eur_kwh: f64,
    /// Whether VAT is added to feed-in revenue. Households typically do not
    /// pay VAT on sold energy, so this defaults to false.
    pub vat_on_export: bool,
    /// Optional hourly grid-tariff overlay (EUR/kWh), typically fetched from
    /// Energi Data Service for DK. Index = local hour (0..23). When set and
    /// `enabled`, it replaces the flat `import_markup_eur_kwh` on import.
    /// Empty = use the flat markup.
    #[serde(default)]
    pub hourly_grid_eur: Vec<f64>,
    /// Per-kWh charges added on top of `hourly_grid_eur` while it is set:
    /// everything except the netselskab tariff (in DK: Energinet's system and
    /// transmission tariffs, elafgift, the retailer's margin). Without the
    /// hourly overlay the flat `import_markup_eur_kwh` already covers them.
    pub hourly_extra_eur_kwh: f64,
}

impl Default for TariffConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: "custom".into(),
            import_markup_eur_kwh: 0.0,
            import_markup_spot_share: 0.0,
            hourly_grid_share: 0.0,
            vat_rate: 0.0,
            vat_on_import: true,
            export_fee_eur_kwh: 0.0,
            export_floor_eur_kwh: 0.0,
            vat_on_export: false,
            hourly_grid_eur: Vec::new(),
            hourly_extra_eur_kwh: 0.0,
        }
    }
}

impl TariffConfig {
    /// Import price (EUR/kWh, VAT-inclusive) for a spot price, using the flat
    /// markup. Callers that know the local hour should prefer
    /// `import_price_at` so an hourly grid-tariff overlay applies.
    pub fn import_price(&self, spot: f64) -> f64 {
        self.import_price_at(spot, None)
    }

    /// Import price at a given local hour (0..23), applying the hourly grid
    /// tariff when configured. `hour = None` uses the flat markup.
    pub fn import_price_at(&self, spot: f64, hour: Option<usize>) -> f64 {
        if !self.enabled {
            return spot;
        }
        // The price feed quotes the Nordic spot *with* 25 % VAT, and on top
        // of the spot a Swedish household pays, per kWh:
        //   - the grid owner's transfer fee (Kraftringen: 0.20 SEK + 5 % of the
        //     spot, both incl. VAT), and
        //   - the retailer's spot markup (Bixia).
        // `import_markup` and `hourly_grid_eur` are quoted *excl.* VAT, so
        // they are grossed up once together with the spot's own share. Spot-
        // proportional parts are split out: `hourly_grid_share` is the
        // fraction of the spot (incl. VAT) that the hourly table covers, and
        // the flat model takes it from `import_markup_spot_share`.
        let vat = if self.vat_on_import { self.vat_rate.max(0.0) } else { 0.0 };
        let spot_ex = spot / (1.0 + vat);
        let (flat, share) = match hour {
            Some(h) if self.hourly_grid_eur.len() == 24 => {
                // The hourly grid tariff replaces the flat markup; the other
                // per-kWh charges come from `hourly_extra_eur_kwh`.
                (
                    self.hourly_grid_eur[h.min(23)] + self.hourly_extra_eur_kwh,
                    self.hourly_grid_share,
                )
            }
            _ => (self.import_markup_eur_kwh, self.import_markup_spot_share),
        };
        (spot_ex + flat + share * spot_ex) * (1.0 + vat)
    }

    /// Export price (EUR/kWh received) for a spot price.
    pub fn export_price(&self, spot: f64) -> f64 {
        if !self.enabled {
            return spot;
        }
        let base = (spot - self.export_fee_eur_kwh).max(self.export_floor_eur_kwh);
        if self.vat_on_export {
            base * (1.0 + self.vat_rate.max(0.0))
        } else {
            base
        }
    }

    /// Sensible starting values for a country, applied by the UI when the
    /// preset changes. These are rough guides, not billing advice; the user
    /// overrides them with their own netselskab/retailer numbers.
    pub fn preset_values(preset: &str) -> Self {
        match preset {
            // Denmark, 2026 rates (DKK/kWh ex VAT): Energinet system tariff
            // 0.072 + transmission tariff 0.043 + elafgift 0.008 (cut to the
            // EU minimum for 2026-27) = 0.123, plus a mean netselskab tariff
            // of ~0.25; 25 % VAT. The retailer's margin is the user's own.
            "dk" => Self {
                enabled: true,
                preset: "dk".into(),
                import_markup_eur_kwh: 0.05,
                import_markup_spot_share: 0.0,
                hourly_grid_share: 0.0,
                vat_rate: 0.25,
                vat_on_import: true,
                export_fee_eur_kwh: 0.01,
                export_floor_eur_kwh: 0.0,
                vat_on_export: false,
                hourly_grid_eur: Vec::new(),
                hourly_extra_eur_kwh: 0.0165,
            },
            // Sweden: energy tax + grid tariff; 25 % VAT.
            "se" => Self {
                enabled: true,
                preset: "se".into(),
                // Kraftringen Nät: 0.20 SEK transfer + 0.36 SEK energy tax
                // + ~0.05 SEK Bixia margin ≈ 0.61 SEK ≈ 0.056 EUR (before
                // VAT), of which the transfer fee adds 5 % of the spot.
                import_markup_eur_kwh: 0.056,
                import_markup_spot_share: 0.05,
                hourly_grid_share: 0.0,
                vat_rate: 0.25,
                vat_on_import: true,
                export_fee_eur_kwh: 0.01,
                export_floor_eur_kwh: 0.0,
                vat_on_export: false,
                hourly_grid_eur: Vec::new(),
                hourly_extra_eur_kwh: 0.0,
            },
            // Finland: energy tax + grid tariff; 25.5 % VAT.
            "fi" => Self {
                enabled: true,
                preset: "fi".into(),
                import_markup_eur_kwh: 0.40,
                import_markup_spot_share: 0.0,
                hourly_grid_share: 0.0,
                vat_rate: 0.255,
                vat_on_import: true,
                export_fee_eur_kwh: 0.01,
                export_floor_eur_kwh: 0.0,
                vat_on_export: false,
                hourly_grid_eur: Vec::new(),
                hourly_extra_eur_kwh: 0.0,
            },
            _ => Self::default(),
        }
    }
}

/// Resolve every (start, spot) slot into import/export prices, for callers
/// that want both directions in one shot (e.g. a future backtest).
pub fn resolve(slots: &[(i64, f64)], t: &TariffConfig) -> Vec<(i64, f64, f64)> {
    slots
        .iter()
        .map(|(s, spot)| (*s, t.import_price(*spot), t.export_price(*spot)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_is_passthrough() {
        let t = TariffConfig::default();
        assert_eq!(t.import_price(0.30), 0.30);
        assert_eq!(t.export_price(0.30), 0.30);
    }

    #[test]
    fn import_adds_markup_and_vat() {
        let mut t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.80,
            vat_rate: 0.25,
            ..Default::default()
        };
        // The feed's spot carries 25 % VAT: (0.30 / 1.25 + 0.80) * 1.25
        assert!((t.import_price(0.30) - 1.30).abs() < 1e-9);
        // Without VAT on import the feed spot is taken as-is.
        t.vat_on_import = false;
        assert!((t.import_price(0.30) - 1.10).abs() < 1e-9);
        // A spot-proportional grid charge is added on the ex-VAT spot.
        t.vat_on_import = true;
        t.import_markup_spot_share = 0.05;
        // (0.24 + 0.80 + 0.05 * 0.24) * 1.25
        assert!((t.import_price(0.30) - 1.315).abs() < 1e-9);
    }

    #[test]
    fn export_subtracts_fee_and_floors() {
        let t = TariffConfig {
            enabled: true,
            export_fee_eur_kwh: 0.05,
            export_floor_eur_kwh: 0.02,
            ..Default::default()
        };
        assert!((t.export_price(0.30) - 0.25).abs() < 1e-9);
        // Spot below the floor+fee clamps at the floor.
        assert!((t.export_price(0.01) - 0.02).abs() < 1e-9);
    }

    #[test]
    fn presets_are_enabled_with_vat() {
        let dk = TariffConfig::preset_values("dk");
        assert!(dk.enabled);
        assert!((dk.vat_rate - 0.25).abs() < 1e-9);
        assert!(dk.import_markup_eur_kwh > 0.0);
        let se = TariffConfig::preset_values("se");
        assert!(se.enabled);
        let fi = TariffConfig::preset_values("fi");
        assert!((fi.vat_rate - 0.255).abs() < 1e-9);
    }

    #[test]
    fn resolve_maps_each_slot() {
        let t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.10,
            ..Default::default()
        };
        let out = resolve(&[(0, 0.20), (900, 0.40)], &t);
        assert_eq!(out.len(), 2);
        assert!((out[0].1 - 0.30).abs() < 1e-9); // import
        assert!((out[0].2 - 0.20).abs() < 1e-9); // export passthrough (no fee)
    }

    #[test]
    fn hourly_grid_tariff_overrides_markup() {
        // An hourly profile (e.g. DK grid tariff) replaces the flat markup.
        let mut hourly = vec![0.05f64; 24];
        hourly[17] = 0.40; // evening peak
        let t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.10,
            hourly_grid_eur: hourly,
            ..Default::default()
        };
        // Hour 17 uses its hourly value; a cheap hour uses its own.
        assert!((t.import_price_at(0.20, Some(17)) - 0.60).abs() < 1e-9);
        assert!((t.import_price_at(0.20, Some(3)) - 0.25).abs() < 1e-9);
        // Without an hour, the flat markup applies.
        assert!((t.import_price(0.20) - 0.30).abs() < 1e-9);
        // A malformed (non-24) hourly list falls back to the flat markup.
        let t2 = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.10,
            hourly_grid_eur: vec![0.05, 0.06],
            ..Default::default()
        };
        assert!((t2.import_price_at(0.20, Some(1)) - 0.30).abs() < 1e-9);
    }

    #[test]
    fn hourly_grid_tariff_keeps_the_other_charges() {
        // DK: the netselskab tariff comes hourly from Energi Data Service,
        // but system/transmission tariffs and elafgift still apply.
        let mut hourly = vec![0.0103f64; 24];
        hourly[18] = 0.0928;
        let t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.05,
            vat_rate: 0.25,
            hourly_grid_eur: hourly,
            hourly_extra_eur_kwh: 0.0165,
            ..Default::default()
        };
        // (0.10 / 1.25 + 0.0928 + 0.0165) * 1.25
        assert!((t.import_price_at(0.10, Some(18)) - 0.236625).abs() < 1e-9);
        // The hourly share adds a fraction of the spot as well.
        let mut th = t.clone();
        th.hourly_grid_share = 0.05;
        // (0.08 + 0.1093 + 0.05 * 0.08) * 1.25
        assert!((th.import_price_at(0.10, Some(18)) - 0.241625).abs() < 1e-9);
        // An old config without the field keeps its old prices.
        let old: TariffConfig = serde_json::from_str(
            r#"{"enabled":true,"hourly_grid_eur":[0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1]}"#,
        )
        .unwrap();
        assert!((old.import_price_at(0.10, Some(3)) - 0.20).abs() < 1e-9);
    }

    #[test]
    fn dk_preset_is_in_eur_not_dkk() {
        // The non-spot part of a Danish kWh is ~0.1-0.9 DKK (0.01-0.12 EUR)
        // ex VAT; 0.85 EUR would be ~6.3 DKK.
        let dk = TariffConfig::preset_values("dk");
        assert!(dk.import_markup_eur_kwh > 0.01 && dk.import_markup_eur_kwh < 0.15);
        assert!(dk.hourly_extra_eur_kwh > 0.0 && dk.hourly_extra_eur_kwh < dk.import_markup_eur_kwh);
    }
}
