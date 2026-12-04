// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Cost-optimal battery planner (dynamic programming) — the alternate planner
// selected by `[optimizer] planner = "dp"`. Pure, deterministic, unit-testable.
//
// Where the greedy planner (`optimizer.rs`) uses price bars and funding rules,
// this one treats the horizon as a shortest-path problem over pack energy:
//
//   state  = pack energy after slot k, discretised to GRID_WH steps
//   action = buy from grid / sell to grid / rest
//   cost   = price * grid energy (signed) + wear * throughput
//
// The house's net load (load minus PV) is charged to the grid whatever the
// battery does, so it is a constant of the plan and does not influence the
// choice; what matters is the grid energy the battery buys or sells. The DP
// finds the plan with the minimum total cost over the whole horizon, so a
// cheap slot can fund a peak two days out and the reserve floor / SOC cap are
// genuine state limits rather than heuristics. Output shape mirrors the greedy
// planner's (`optimizer::Plan`) so the policy engine can use either. The
// caller falls back to greedy when this returns `None` (no prices, bad input).

use crate::optimizer::{Intent, Plan, PlanSlot};

/// Discretisation of the pack-energy state, Wh. 100 Wh keeps the terminal
/// rounding error a small fraction of a 15 kWh pack and the state grid
/// tractable for a 48 h horizon (~192 slots).
pub const GRID_WH: f64 = 100.0;

pub struct Inputs<'a> {
    /// (start unix, import price EUR/kWh, export price EUR/kWh). Import is
    /// what the house pays to buy a kWh (spot + tariff + VAT); export is what
    /// it receives for selling one.
    pub prices: &'a [(i64, f64, f64)],
    /// (start unix, PV W) — may be empty.
    pub pv: &'a [(i64, f64)],
    /// (start unix, load W) — may be empty (falls back to `load_w`).
    pub load: &'a [(i64, f64)],
    /// Current load (W) used when the forecast is empty.
    pub load_w: f64,
    pub soc: f64,
    pub capacity_wh: f64,
    pub reserve_percent: f64,
    pub reserve_margin_percent: f64,
    pub max_soc_percent: f64,
    pub charge_limit_w: f64,
    pub discharge_limit_w: f64,
    pub round_trip_eff: f64,
    /// Minimum profit (EUR/kWh) a cycle must clear on top of wear.
    pub min_spread: f64,
    /// Wear cost EUR/kWh per unit of grid energy moved (applied per cycle).
    pub wear_eur_per_kwh: f64,
    /// Housekeeping bleed, W (battery loses this at rest).
    pub self_consumption_w: f64,
    /// Slots the schedule pins to idle (hard constraint).
    pub forced_idle: &'a [i64],
    /// Slots where the car is charging and the battery must not discharge
    /// (the grid may still charge the battery from surplus PV).
    pub ev_slots: &'a [i64],
    /// Allow the battery to export energy to the grid for profit. Off by
    /// default: discharge serves the house only, and any surplus is not sold.
    pub sell_from_battery: bool,
    /// Slots at/after this start carry estimated prices (flagged in output).
    pub estimated_from: Option<i64>,
    pub now: i64,
    pub slot_secs: i64,
    /// Run length (slots) of battery-idle, PV-free slots that the solver marks
    /// as Sleep (inverters off). 0 disables sleep — same condition the greedy
    /// planner uses.
    pub sleep_min_slots: u32,
}

fn nearest(series: &[(i64, f64)], t: i64, default: f64) -> f64 {
    series
        .iter()
        .filter(|(s, _)| (*s - t).abs() < 3600)
        .max_by_key(|(s, _)| -*s)
        .map(|(_, v)| *v)
        .unwrap_or(default)
}

/// Build the DP-optimal plan. Returns `None` when the input is unusable, so
/// the caller can fall back to the greedy planner.
pub fn plan(inp: &Inputs) -> Option<Plan> {
    let eta = inp.round_trip_eff.clamp(0.5, 1.0);
    let floor = (inp.reserve_percent + inp.reserve_margin_percent).clamp(0.0, 100.0);
    let cap = inp.max_soc_percent.clamp(floor, 100.0);
    let cap_wh = if inp.capacity_wh > 0.0 { inp.capacity_wh } else { return None };
    let slot_h = inp.slot_secs as f64 / 3600.0;
    if slot_h <= 0.0 {
        return None;
    }

    let mut future: Vec<(i64, f64, f64)> = inp
        .prices
        .iter()
        .copied()
        .filter(|(s, _, _)| *s + inp.slot_secs > inp.now)
        .collect();
    future.sort_by_key(|(s, _, _)| *s);
    if future.is_empty() {
        return None;
    }

    let n = future.len();
    let starts: Vec<i64> = future.iter().map(|(s, _, _)| *s).collect();
    let import: Vec<f64> = future.iter().map(|(_, i, _)| *i).collect();
    let export: Vec<f64> = future.iter().map(|(_, _, e)| *e).collect();
    let pv: Vec<f64> = starts.iter().map(|&t| nearest(inp.pv, t, 0.0).max(0.0)).collect();
    let load: Vec<f64> = starts.iter().map(|&t| nearest(inp.load, t, inp.load_w).max(0.0)).collect();
    let forced: Vec<bool> = starts.iter().map(|s| inp.forced_idle.contains(s)).collect();
    let ev: Vec<bool> = starts.iter().map(|s| inp.ev_slots.contains(s)).collect();

    // Pack-energy state bands: index j in [0, S] is floor_wh + j*band Wh.
    let floor_wh = cap_wh * floor / 100.0;
    let cap_wh_full = cap_wh * cap / 100.0;
    let span = (cap_wh_full - floor_wh).max(0.0);
    if span <= 0.0 {
        return None;
    }
    let steps = (span / GRID_WH).ceil().max(1.0) as usize;
    let band = span / steps as f64;
    let energy_of = |j: usize| -> f64 { floor_wh + j as f64 * band };
    let index_of = |e: f64| -> usize {
        if band <= 0.0 {
            return 0;
        }
        (((e - floor_wh) / band).round().clamp(0.0, steps as f64)) as usize
    };

    let start_idx = index_of(cap_wh * inp.soc / 100.0);
    let bleed_wh = inp.self_consumption_w.max(0.0) * slot_h;
    // Extra cost per kWh of throughput so a cycle must beat wear + min_spread.
    let margin = inp.wear_eur_per_kwh.max(0.0) + inp.min_spread.max(0.0);

    // Backwards value iteration: value_next[j] = min cost from slot k+1 to the
    // end at state j. arg[k][j] = (next_state, battery power W) for the chosen
    // action, so the forward pass can reconstruct the plan.
    let inf = f64::INFINITY;
    let mut value_next = vec![0.0f64; steps + 1];
    let mut arg: Vec<Vec<(u16, i32)>> = vec![vec![(0, 0); steps + 1]; n];

    for k in (0..n).rev() {
        let imp = import[k];
        let exp = export[k];
        // House net demand (W, + = import needed). This is served from the
        // battery first; whatever is left is grid import, and any battery
        // surplus beyond it is grid export.
        let house_w = (load[k] - pv[k]).max(0.0);
        let mut value_cur = vec![inf; steps + 1];
        for j in 0..=steps {
            let e_now = energy_of(j);
            if forced[k] {
                let j2 = index_of((e_now - bleed_wh).max(floor_wh));
                value_cur[j] = value_next[j2];
                arg[k][j] = (j2 as u16, 0);
                continue;
            }
            let mut best = inf;
            let mut best_to = j as u16;
            let mut best_w = 0i32;
            let mut consider = |target_j: usize, net_w: f64| {
                // Battery-side grid energy (Wh): buys to charge, gives up to
                // discharge, after round-trip losses.
                let delta = energy_of(target_j) - e_now;
                let grid_e = if delta >= 0.0 { delta / eta } else { delta * eta };
                // Split the discharge: first offset house import (save the
                // import price), then — only when selling is enabled — export
                // the remainder at the export price.
                let dis_wh = (-grid_e).max(0.0);
                let to_house_wh = dis_wh.min(house_w * slot_h);
                let to_grid_wh = dis_wh - to_house_wh;
                // Export beyond the house is only allowed when selling is
                // explicitly enabled; otherwise the discharge option is not
                // usable at all (the plan must serve the house, not the grid).
                if to_grid_wh > 1.0 && !inp.sell_from_battery {
                    return;
                }
                let buy_wh = grid_e.max(0.0);
                let cost = buy_wh / 1000.0 * imp
                    - to_house_wh / 1000.0 * imp
                    - to_grid_wh / 1000.0 * exp;
                let throughput = grid_e.abs() / 1000.0;
                let c = cost + throughput * margin + value_next[target_j];
                if c < best {
                    best = c;
                    best_to = target_j as u16;
                    best_w = net_w as i32;
                }
            };
            // Rest, bleeding down (bleed is a loss, not a grid flow).
            let e_rest = (e_now - bleed_wh).max(floor_wh);
            consider(index_of(e_rest), -(bleed_wh / slot_h));
            // Charge at full power (capped by room and the power limit).
            let room_in = (cap_wh_full - e_now).max(0.0) / eta;
            let step_in = (inp.charge_limit_w * slot_h).min(room_in + band);
            consider(index_of((e_now + step_in * eta).min(cap_wh_full)), step_in / slot_h);
            // Discharge at full power (capped by available energy and limit).
            // In an EV-charging slot the battery must not discharge: the car's
            // pack dwarfs the house pack and dumping house energy into it is
            // not worth it. Charging from surplus PV is still allowed above.
            if !ev[k] {
                let avail_out = (e_now - floor_wh).max(0.0) * eta;
                let mut step_out = (inp.discharge_limit_w * slot_h).min(avail_out + band);
                // With selling off, a discharge may only serve the house, so
                // cap it at the house demand (plus a slot's worth of the bleed).
                if !inp.sell_from_battery {
                    step_out = step_out.min(house_w * slot_h + band);
                }
                consider(index_of((e_now - step_out / eta).max(floor_wh)), -step_out / slot_h);
            }
            value_cur[j] = best;
            arg[k][j] = (best_to, best_w);
        }
        value_next = value_cur;
    }

    // Forward replay from the current state.
    let mut slots: Vec<PlanSlot> = Vec::with_capacity(n);
    let mut j = start_idx;
    for k in 0..n {
        let (to, w) = arg[k][j];
        let to = to as usize;
        let pv_k = pv[k];
        let load_k = load[k];
        let surplus = pv_k > load_k;
        let intent = if forced[k] {
            Intent::Idle
        } else if w > 1 && surplus {
            Intent::SelfUse
        } else if w > 1 {
            Intent::Charge
        } else if w < -1 {
            Intent::Discharge
        } else if pv_k > 0.0 {
            Intent::SelfUse
        } else {
            Intent::Idle
        };
        slots.push(PlanSlot {
            start: starts[k],
            price: import[k],
            pv_w: pv_k,
            intent,
            power_w: w as f64,
            estimated: inp.estimated_from.is_some_and(|f| starts[k] >= f),
        });
        j = to;
    }

    // Sleep pass: long runs of battery-idle, PV-free slots are marked Sleep
    // (inverters off), the same condition the greedy planner uses. DP does not
    // model the standby draw, so this only re-labels idle runs; the energy plan
    // is unchanged (sleep slots carry 0 W).
    if inp.sleep_min_slots > 0 {
        let eligible = |s: &PlanSlot| {
            matches!(s.intent, Intent::Idle) && s.pv_w < 50.0 && !inp.forced_idle.contains(&s.start)
        };
        let mut i = 0;
        while i < slots.len() {
            if !eligible(&slots[i]) {
                i += 1;
                continue;
            }
            let mut j2 = i;
            while j2 < slots.len() && eligible(&slots[j2]) {
                j2 += 1;
            }
            if j2 - i >= inp.sleep_min_slots as usize {
                for s in slots.iter_mut().take(j2).skip(i) {
                    s.intent = Intent::Sleep;
                    s.power_w = 0.0;
                }
            }
            i = j2;
        }
    }

    let now = inp.now;
    let cur = slots
        .iter()
        .find(|s| s.start <= now && s.start + inp.slot_secs > now)
        .or_else(|| slots.first());
    let (now_power, now_intent) = match cur {
        Some(s) => (s.power_w as i32, s.intent),
        None => (0, Intent::Idle),
    };
    let charged: f64 = slots.iter().filter(|s| s.power_w > 0.0).map(|s| s.power_w * slot_h).sum();
    let discharged: f64 = slots.iter().filter(|s| s.power_w < 0.0).map(|s| -s.power_w * slot_h).sum();
    let reason = format!(
        "dp: soc={:.0}% floor={:.0}% cap={:.0}%, {} slots, charge {:.2} kWh, discharge {:.2} kWh, cost {:.3} EUR",
        inp.soc,
        floor,
        cap,
        slots.len(),
        charged / 1000.0,
        discharged / 1000.0,
        value_next[start_idx]
    );
    Some(Plan {
        slots,
        now_power_w: now_power,
        now_intent,
        reason,
        est_saving_eur: -value_next[start_idx].max(0.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(now: i64) -> Vec<(i64, f64, f64)> {
        (0..96)
            .map(|i| {
                let p = if i < 32 { 0.10 } else if i < 64 { 0.40 } else { 0.15 };
                (now + i * 900, p, p)
            })
            .collect()
    }

    fn inp<'a>(now: i64, prices: &'a [(i64, f64, f64)], pv: &'a [(i64, f64)]) -> Inputs<'a> {
        Inputs {
            prices,
            pv,
            load: &[],
            load_w: 500.0,
            soc: 50.0,
            capacity_wh: 15000.0,
            reserve_percent: 10.0,
            reserve_margin_percent: 2.0,
            max_soc_percent: 100.0,
            charge_limit_w: 3000.0,
            discharge_limit_w: 3000.0,
            round_trip_eff: 0.9,
            min_spread: 0.0,
            wear_eur_per_kwh: 0.0,
            self_consumption_w: 0.0,
            forced_idle: &[],
            ev_slots: &[],
            sell_from_battery: false,
            estimated_from: None,
            now,
            slot_secs: 900,
            sleep_min_slots: 0,
        }
    }

    fn trajectory(p: &Plan, soc: f64, capacity_wh: f64) -> Vec<f64> {
        let mut wh = capacity_wh * soc / 100.0;
        p.slots
            .iter()
            .map(|s| {
                wh += s.power_w * 0.25;
                wh * 100.0 / capacity_wh
            })
            .collect()
    }

    #[test]
    fn dpp_charges_cheap_discharges_expensive() {
        let now = 1_000_000;
        let prices = base(now);
        let mut i = inp(now, &prices, &[]);
        i.sell_from_battery = true; // arbitrage discharges beyond house load
        let p = plan(&i).expect("plan");
        assert!(p.slots.iter().any(|s| s.intent == Intent::Charge), "{}", p.reason);
        assert!(p.slots.iter().any(|s| s.intent == Intent::Discharge), "{}", p.reason);
        let max_charge = p.slots.iter().filter(|s| s.intent == Intent::Charge).map(|s| s.price).fold(0.0, f64::max);
        let min_disch = p.slots.iter().filter(|s| s.intent == Intent::Discharge).map(|s| s.price).fold(f64::MAX, f64::min);
        assert!(max_charge < min_disch, "charge {max_charge} disc {min_disch}");
    }

    #[test]
    fn dpp_respects_reserve() {
        let now = 1_000_000;
        let prices = base(now);
        let mut i = inp(now, &prices, &[]);
        i.soc = 11.0;
        let p = plan(&i).expect("plan");
        let t = trajectory(&p, i.soc, i.capacity_wh);
        assert!(t.iter().all(|&x| x >= 12.0 - 2.0), "floor crossed: {t:?}");
    }

    #[test]
    fn dpp_flat_prices_rest() {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96).map(|i| (now + i * 900, 0.20, 0.20)).collect();
        let p = plan(&inp(now, &prices, &[])).expect("plan");
        assert_eq!(p.now_intent, Intent::Idle, "{}", p.reason);
    }

    #[test]
    fn dpp_forced_idle_is_respected() {
        let now = 1_000_000;
        let prices = base(now);
        let idle: Vec<i64> = (0..96).map(|i| now + i * 900).collect();
        let mut i = inp(now, &prices, &[]);
        i.forced_idle = &idle;
        let p = plan(&i).expect("plan");
        assert!(p.slots.iter().all(|s| s.intent == Intent::Idle));
    }

    #[test]
    fn dpp_picks_the_pricier_block_when_budget_is_scarce() {
        // Full pack, a cheap-ish morning peak and a pricier evening peak. The
        // optimal plan must spend the budget on the evening peak.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = match i {
                    20..=35 => 0.60,
                    60..=75 => 0.75,
                    _ => 0.55,
                };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 60.0;
        i.sell_from_battery = true;
        let p = plan(&i).expect("plan");
        let discharged: Vec<f64> = p.slots.iter().filter(|s| s.intent == Intent::Discharge).map(|s| s.price).collect();
        assert!(!discharged.is_empty(), "no discharge: {}", p.reason);
        assert!(discharged.iter().all(|&pr| pr >= 0.75), "budget leaked: {discharged:?} ({})", p.reason);
    }

    #[test]
    fn dpp_no_prices_is_none() {
        let now = 1_000_000;
        assert!(plan(&inp(now, &[], &[])).is_none());
    }

    #[test]
    fn dpp_marks_long_idle_pv_free_runs_as_sleep() {
        // Flat, low house load and no PV: the optimal plan simply rests, so a
        // long idle run must be labelled Sleep once sleep is enabled.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96).map(|i| (now + i as i64 * 900, 0.20, 0.20)).collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.load_w = 100.0; // small, flat load; nothing to arbitrage
        i.sleep_min_slots = 4;
        let p = plan(&i).expect("plan");
        let sleeps = p.slots.iter().filter(|s| s.intent == Intent::Sleep).count();
        assert!(sleeps >= 32, "expected sleep runs, got {sleeps} ({})", p.reason);
        // Sleep slots carry no power.
        assert!(p.slots.iter().filter(|s| s.intent == Intent::Sleep).all(|s| s.power_w == 0.0));
    }

    #[test]
    fn dpp_no_sleep_when_disabled() {
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96).map(|i| (now + i as i64 * 900, 0.20, 0.20)).collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 50.0;
        i.load_w = 100.0;
        i.sleep_min_slots = 0;
        let p = plan(&i).expect("plan");
        assert!(p.slots.iter().all(|s| s.intent != Intent::Sleep));
    }

    #[test]
    fn dpp_wear_cost_suppresses_thin_arbitrage() {
        let now = 1_000_000;
        // A small spread (0.10 -> 0.14) that round-trip losses already eat.
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 48 { 0.10 } else { 0.14 };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let mut i = inp(now, &prices, &[]);
        i.sell_from_battery = true;
        i.soc = 10.0;
        // No wear: the DP still cycles for the thin spread.
        i.wear_eur_per_kwh = 0.0;
        let p0 = plan(&i).expect("plan");
        let cycles0 = p0.slots.iter().filter(|s| s.intent == Intent::Discharge).count();
        // Heavy wear: the same spread no longer pays, so no cycling.
        i.wear_eur_per_kwh = 0.50;
        let p1 = plan(&i).expect("plan");
        let cycles1 = p1.slots.iter().filter(|s| s.intent == Intent::Discharge).count();
        assert!(cycles0 > 0, "expected arbitrage without wear: {}", p0.reason);
        assert_eq!(cycles1, 0, "wear did not suppress thin arbitrage: {}", p1.reason);
    }

    #[test]
    fn dpp_export_gated_by_sell_flag() {
        // Cheap night, an expensive block with house load served from the pack,
        // and a huge pack so the discharge far exceeds the house demand. With
        // selling off, the plan must not discharge more than the house uses.
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 32 { 0.05 } else { 0.90 };
                (now + i as i64 * 900, p, 0.05)
            })
            .collect();
        let load: Vec<(i64, f64)> = (0..96).map(|i| (now + i as i64 * 900, 400.0)).collect();
        let mut i = inp(now, &prices, &[]);
        i.load = &load;
        i.soc = 10.0;
        i.capacity_wh = 60000.0; // big pack, plenty to dump
        i.charge_limit_w = 3000.0;
        i.discharge_limit_w = 3000.0;

        // Selling off: total discharge energy ≤ house need in the expensive block.
        i.sell_from_battery = false;
        let p = plan(&i).expect("plan");
        let dis_wh: f64 = p.slots.iter().filter(|s| s.power_w < 0.0).map(|s| -s.power_w * 0.25).sum();
        // House need over the expensive half (64 slots x 400 W x 0.25 h) plus
        // the tail; the pack must not export meaningfully beyond ~house use.
        let house_wh = 400.0 * 0.25 * 96.0;
        assert!(dis_wh <= house_wh + 200.0, "exported with selling off: {dis_wh} Wh ({})", p.reason);

        // Selling on: the plan may now dump far more at the export price.
        i.sell_from_battery = true;
        let p2 = plan(&i).expect("plan");
        let dis_wh2: f64 = p2.slots.iter().filter(|s| s.power_w < 0.0).map(|s| -s.power_w * 0.25).sum();
        assert!(dis_wh2 > house_wh + 500.0, "selling on did not export: {dis_wh2} Wh ({})", p2.reason);
    }

    #[test]
    fn dpp_does_not_discharge_in_ev_slots() {
        // Expensive slots during which the car charges: the battery must not
        // discharge there, but may still charge (here charging is cheap early).
        let now = 1_000_000;
        let prices: Vec<(i64, f64, f64)> = (0..96)
            .map(|i| {
                let p = if i < 32 { 0.10 } else { 0.60 };
                (now + i as i64 * 900, p, p)
            })
            .collect();
        let ev: Vec<i64> = (32..64).map(|i| now + i as i64 * 900).collect();
        let mut i = inp(now, &prices, &[]);
        i.soc = 80.0;
        i.ev_slots = &ev;
        let p = plan(&i).expect("plan");
        for s in &p.slots {
            if ev.contains(&s.start) {
                assert!(s.power_w >= -1.0, "discharged in EV slot at {:.3}: {}", s.price, p.reason);
            }
        }
    }
}
