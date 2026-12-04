// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Contract for pluggable battery planning models ("planners").
//
// A planner decides, over the next 24–48 h, when the battery should charge or
// discharge. Third parties may implement this trait in their own crates (or as
// an out-of-process service speaking the JSON form of `PlannerInput`/`Plan`),
// and the host (`local-control-for-emaldo`) will run them. The host owns the
// hardware, validates every returned `Plan`, and always keeps the greedy
// planner as the fallback — so a planner only ever *proposes* a plan; it never
// drives the battery.
//
// Design goals:
//   * one tiny, stable surface (this file) that third-party crates depend on;
//   * pure planners (`PlannerInput -> Plan`), easy to test and reason about;
//   * serialisable so the same contract works over HTTP and for the web UI.

use serde::{Deserialize, Serialize};

/// What the battery should do in a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    #[default]
    Idle,
    Charge,
    Discharge,
    /// Charge from surplus PV rather than from the grid.
    SelfUse,
    /// Buy the housekeeping bleed from the grid (net battery ~0) instead of
    /// letting the pack drain and replacing it later at round-trip loss.
    Hold,
    /// Switch the inverters off for the slot (policy.sleep); only in runs of at
    /// least `sleep_min_slots` PV-free idle slots.
    Sleep,
}

/// One planned slot.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlanSlot {
    /// Slot start (UNIX seconds).
    pub start: i64,
    /// Electricity price used for planning, EUR/kWh.
    pub price: f64,
    /// Forecast PV power for the slot, W.
    pub pv_w: f64,
    /// Planned intent.
    pub intent: Intent,
    /// Planned battery power for the slot, W (+ = charge, − = discharge).
    pub power_w: f64,
    /// True when `price` is an estimate (tomorrow extrapolated), not a
    /// published day-ahead price.
    #[serde(default)]
    pub estimated: bool,
}

/// A complete plan. This is the sole output of a planner.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    pub slots: Vec<PlanSlot>,
    /// Action for the current slot, W (+ = charge). The host applies this.
    pub now_power_w: i32,
    /// Intent for the current slot.
    pub now_intent: Intent,
    /// Human-readable explanation (shown in the UI and logs).
    pub reason: String,
    /// Rough expected saving vs. doing nothing, EUR.
    #[serde(default)]
    pub est_saving_eur: f64,
}

/// A sample of recorded history, offered to planners that learn from it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Sample {
    pub t: i64,
    pub soc: f64,
    pub bat: f64,
    pub grid: f64,
    pub pv: f64,
    pub load: f64,
    pub price: f64,
}

/// Everything a planner may use to build a `Plan`.
///
/// Prices are given as the *resolved* buy/sell prices so a planner does not
/// need to know the host's tariff model: `prices[i] = (start, import, export)`
/// in EUR/kWh.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlannerInput {
    /// (start unix, import EUR/kWh, export EUR/kWh), time-sorted, future only.
    pub prices: Vec<(i64, f64, f64)>,
    /// (start unix, PV W); may be empty when no PV forecast is available.
    pub pv: Vec<(i64, f64)>,
    /// (start unix, house load W); may be empty (use `load_now_w`).
    pub load: Vec<(i64, f64)>,
    /// Current house load, W.
    pub load_now_w: f64,

    pub soc: f64,
    pub capacity_wh: f64,
    /// Planning floor = reserve + margin, %.
    pub reserve_percent: f64,
    pub reserve_margin_percent: f64,
    pub max_soc_percent: f64,
    pub charge_limit_w: f64,
    pub discharge_limit_w: f64,
    pub round_trip_eff: f64,
    /// Minimum profit (EUR/kWh) a cycle must clear on top of wear.
    pub min_spread: f64,
    /// Wear cost per kWh of throughput, EUR/kWh.
    pub wear_eur_per_kwh: f64,
    /// Housekeeping bleed at rest, W (0 = unknown).
    pub self_consumption_w: f64,

    /// Allow exporting battery energy to the grid for profit.
    pub sell_from_battery: bool,
    /// Slot starts the schedule pins to idle (hard constraint).
    pub forced_idle: Vec<i64>,
    /// Slot starts where the car is charging (no battery discharge).
    pub ev_slots: Vec<i64>,

    pub now: i64,
    pub slot_secs: i64,
    /// Runs of battery-idle, PV-free slots of at least this length may become
    /// `Sleep` (inverters off). 0 disables sleep.
    pub sleep_min_slots: u32,

    /// Recent history, for planners that learn (may be empty).
    #[serde(default)]
    pub history: Vec<Sample>,
}

/// Errors a planner may return. The host falls back to the greedy planner when
/// a planner fails, so these never stop the control loop.
#[derive(Clone, Debug)]
pub struct PlannerError(pub String);

impl std::fmt::Display for PlannerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for PlannerError {}
impl From<String> for PlannerError {
    fn from(s: String) -> Self {
        PlannerError(s)
    }
}
impl From<&str> for PlannerError {
    fn from(s: &str) -> Self {
        PlannerError(s.to_string())
    }
}

/// A pluggable planning model.
pub trait Planner: Send + Sync {
    /// Stable id used in config and the HTTP API, e.g. "greedy", "dp".
    fn id(&self) -> &'static str;
    /// Human-readable label for the UI.
    fn label(&self) -> &'static str;
    /// Build a plan from the inputs. Must be pure: no hardware side effects.
    fn plan(&self, input: &PlannerInput) -> Result<Plan, PlannerError>;
}

/// Why a returned `Plan` was rejected by the host.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanError {
    /// No slots at all.
    Empty,
    /// Slots are not time-ordered.
    Unordered,
    /// A slot's power exceeds the configured limits (+ small tolerance).
    OverLimit { slot: usize, w: f64 },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::Empty => write!(f, "plan has no slots"),
            PlanError::Unordered => write!(f, "plan slots are not time-ordered"),
            PlanError::OverLimit { slot, w } => {
                write!(f, "slot {slot} power {w:.0} W exceeds limits")
            }
        }
    }
}

/// Validate a plan before the host will apply it. Checks the cheap invariants a
/// buggy planner most often breaks: non-empty, ordered, within power limits.
/// The SOC-floor defence still happens in the host's policy engine — this is a
/// first line of defence, not the last.
pub fn validate(plan: &Plan, input: &PlannerInput) -> Result<(), PlanError> {
    if plan.slots.is_empty() {
        return Err(PlanError::Empty);
    }
    // 10 % tolerance for rounding in the planner's own discretisation.
    let charge_cap = input.charge_limit_w.max(0.0) * 1.1 + 1.0;
    let discharge_cap = input.discharge_limit_w.max(0.0) * 1.1 + 1.0;
    let mut prev = i64::MIN;
    for (i, s) in plan.slots.iter().enumerate() {
        if s.start <= prev && prev != i64::MIN {
            return Err(PlanError::Unordered);
        }
        prev = s.start;
        let w = s.power_w;
        if w > charge_cap || -w > discharge_cap {
            return Err(PlanError::OverLimit { slot: i, w });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> PlannerInput {
        PlannerInput {
            prices: vec![(0, 0.2, 0.2), (900, 0.3, 0.3)],
            pv: vec![],
            load: vec![],
            load_now_w: 400.0,
            soc: 50.0,
            capacity_wh: 15000.0,
            reserve_percent: 20.0,
            reserve_margin_percent: 3.0,
            max_soc_percent: 95.0,
            charge_limit_w: 3000.0,
            discharge_limit_w: 3000.0,
            round_trip_eff: 0.9,
            min_spread: 0.03,
            wear_eur_per_kwh: 0.0,
            self_consumption_w: 0.0,
            sell_from_battery: false,
            forced_idle: vec![],
            ev_slots: vec![],
            now: 0,
            slot_secs: 900,
            sleep_min_slots: 0,
            history: vec![],
        }
    }

    fn slot(start: i64, w: f64) -> PlanSlot {
        PlanSlot {
            start,
            power_w: w,
            ..Default::default()
        }
    }

    #[test]
    fn empty_plan_is_rejected() {
        let p = Plan::default();
        assert_eq!(validate(&p, &input()), Err(PlanError::Empty));
    }

    #[test]
    fn ordered_within_limits_is_ok() {
        let p = Plan { slots: vec![slot(0, 3000.0), slot(900, -3000.0)], ..Default::default() };
        assert!(validate(&p, &input()).is_ok());
    }

    #[test]
    fn over_limit_is_rejected() {
        let p = Plan { slots: vec![slot(0, 9000.0)], ..Default::default() };
        assert!(matches!(validate(&p, &input()), Err(PlanError::OverLimit { .. })));
    }

    #[test]
    fn unordered_is_rejected() {
        let p = Plan { slots: vec![slot(900, 0.0), slot(0, 0.0)], ..Default::default() };
        assert_eq!(validate(&p, &input()), Err(PlanError::Unordered));
    }

    #[test]
    fn json_roundtrips() {
        let p = Plan {
            slots: vec![slot(0, 1000.0)],
            now_power_w: 1000,
            reason: "x".into(),
            ..Default::default()
        };
        let s = serde_json::to_string(&p).unwrap();
        let back: Plan = serde_json::from_str(&s).unwrap();
        assert_eq!(back.slots.len(), 1);
        assert_eq!(back.now_power_w, 1000);
    }
}
