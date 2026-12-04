// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// House-load forecast learned from the recorded history (`history.jsonl`).
//
// The planner needs a per-slot consumption estimate for the whole horizon, not
// just "now". This builds a simple, robust profile: for each (weekday,
// quarter-hour) bucket it takes the median recorded load over the retained
// history, then smooths across quarters to avoid a spiky forecast. With too
// little data for a bucket it falls back, in order, to: the same bucket on any
// weekday, the mean of the neighbouring quarters, and finally a flat default.
//
// Deliberately simple (median of a few hundred samples) so it is explainable,
// cheap on the module, and robust to EV-charging outliers — a car charge is a
// rare, large spike that the median ignores.

use crate::history::Sample;

pub const QUARTERS: usize = 96;
/// Seconds per quarter-hour slot (used by callers that key by time).
#[allow(dead_code)]
pub const SECS_PER_QUARTER: i64 = 900;

/// Minimum samples in a (weekday, quarter) bucket before it is trusted.
const MIN_BUCKET: usize = 4;
/// Flat fallback when there is no usable history (W).
const DEFAULT_LOAD_W: f64 = 400.0;

/// A learned weekly load profile. `weekday_quarter[d][q]` is the forecast
/// consumption in W for day-of-week `d` (0 = Sunday) at quarter `q`.
#[derive(Clone, Debug)]
pub struct LoadForecast {
    pub weekday_quarter: Vec<f64>,
    /// True once any bucket had enough samples to be trusted.
    pub learned: bool,
}

impl LoadForecast {
    /// Forecast load (W) for a UNIX timestamp, using the local clock for the
    /// weekday/quarter bucket (schedule tables are local time elsewhere too).
    pub fn at(&self, ts: i64) -> f64 {
        let (dow, q) = local_dow_quarter(ts);
        self.weekday_quarter[dow * QUARTERS + q]
    }
}

/// Day-of-week (0 = Sunday) and quarter (0..95) of a UNIX timestamp in local
/// time — the same clock the schedule override and tariff presets assume.
fn local_dow_quarter(ts: i64) -> (usize, usize) {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let dow = tm.tm_wday.clamp(0, 6) as usize;
        let q = (((tm.tm_hour * 60 + tm.tm_min) / 15) as usize).min(QUARTERS - 1);
        (dow, q)
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return DEFAULT_LOAD_W;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// Build the profile from history samples. Each sample's `t` keys its bucket;
/// its `load` value is the measurement. Negative loads (net export before the
/// load is isolated) are ignored.
pub fn build(samples: &[Sample]) -> LoadForecast {
    let mut buckets: Vec<Vec<f64>> = vec![Vec::new(); 7 * QUARTERS];
    let mut by_quarter: Vec<Vec<f64>> = vec![Vec::new(); QUARTERS];
    for s in samples {
        if s.load <= 0.0 {
            continue;
        }
        let (dow, q) = local_dow_quarter(s.t);
        buckets[dow * QUARTERS + q].push(s.load);
        by_quarter[q].push(s.load);
    }

    let mut weekday_quarter = vec![f64::NAN; 7 * QUARTERS];
    let mut learned = false;
    for d in 0..7 {
        for q in 0..QUARTERS {
            let b = &buckets[d * QUARTERS + q];
            if b.len() >= MIN_BUCKET {
                weekday_quarter[d * QUARTERS + q] = median(b.clone());
                learned = true;
            }
        }
    }
    // Fill gaps: any-weekday median for that quarter, then neighbour smoothing.
    for d in 0..7 {
        for (q, qv) in by_quarter.iter().enumerate() {
            let idx = d * QUARTERS + q;
            if weekday_quarter[idx].is_nan() && !qv.is_empty() {
                weekday_quarter[idx] = median(qv.clone());
            }
        }
    }
    // Smooth across quarters so a single noisy bucket does not zig-zag.
    for d in 0..7 {
        let row: Vec<f64> = (0..QUARTERS)
            .map(|q| {
                let v = weekday_quarter[d * QUARTERS + q];
                if v.is_nan() { DEFAULT_LOAD_W } else { v }
            })
            .collect();
        for q in 0..QUARTERS {
            let prev = row[(q + QUARTERS - 1) % QUARTERS];
            let cur = row[q];
            let next = row[(q + 1) % QUARTERS];
            weekday_quarter[d * QUARTERS + q] = (prev + 2.0 * cur + next) / 4.0;
        }
    }
    LoadForecast {
        weekday_quarter,
        learned,
    }
}

/// Convenience: build a forecast from a history directory, or return an empty
/// (flat) forecast when there is no usable history.
pub fn from_dir(dir: &std::path::Path) -> LoadForecast {
    let samples = crate::history::load(dir);
    build(&samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: i64, load: f64) -> Sample {
        Sample {
            t,
            soc: 50.0,
            bat: 0.0,
            grid: 0.0,
            pv: 0.0,
            load,
            price: 0.0,
            keepon: 0.0,
            veh: 0.0,
            sp: 0.0,
        }
    }

    #[test]
    fn empty_history_is_flat_default() {
        let f = build(&[]);
        assert!(!f.learned);
        assert!((f.at(1_000_000) - DEFAULT_LOAD_W).abs() < 1e-6);
    }

    #[test]
    fn day_curve_is_learned_and_smoothed() {
        // Four identical weeks of 15-min samples with a strong midday bump,
        // keyed to the local clock so buckets line up in any timezone and
        // each bucket clears the min-sample bar.
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let mut samples = Vec::new();
        for q in 0..(4 * 7 * QUARTERS) {
            let t = base + q as i64 * SECS_PER_QUARTER;
            let (_, qq) = local_dow_quarter(t);
            let load = if (44..=52).contains(&qq) { 1200.0 } else { 300.0 };
            samples.push(sample(t, load));
        }
        let f = build(&samples);
        assert!(f.learned);
        // Midday is clearly higher than night after smoothing.
        let midday = f.weekday_quarter[3 * QUARTERS + 48];
        let night = f.weekday_quarter[3 * QUARTERS + 8];
        assert!(midday > 700.0, "midday {midday}");
        assert!(night < 400.0, "night {night}");
    }

    #[test]
    fn ev_spike_is_ignored_by_median() {
        // A single huge EV charge must not lift the whole bucket: one week of
        // spikes against four weeks of normal load keeps the median low.
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let mut samples = Vec::new();
        for q in 0..(5 * 7 * QUARTERS) {
            let t = base + q as i64 * SECS_PER_QUARTER;
            let (_, qq) = local_dow_quarter(t);
            let spike = q < 7 * QUARTERS && qq == 40;
            samples.push(sample(t, if spike { 7000.0 } else { 350.0 }));
        }
        let f = build(&samples);
        let q40 = f.weekday_quarter[2 * QUARTERS + 40];
        assert!(q40 < 600.0, "ev spike leaked into the profile: {q40}");
    }
}
