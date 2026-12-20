// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Phase-2 policy engine. Owns the app-level control state (mode, reserve,
// limits, override slots — the state the vendor kept in leveldb) and
// translates it into battery power setpoints, which it sends to the
// control queue. The engine only COMPUTES; every actual bus write goes
// through control.rs and its gates (writes_enabled=false by default).
//
// Setpoint semantics:
//   mode auto      -> no policy writes (hardware left alone)
//   mode idle      -> battery power 0
//   mode charge    -> +charge_limit_w (until override_high SOC)
//   mode discharge -> -discharge_limit_w (until reserve_percent SOC)
//   override slot  -> e2e semantics (PROTOCOL.md §8): 0x80 no override,
//                     0 idle, 1..100 charge-to-N%, 129..255 discharge-to-
//                     (256-N)%; 96 slots x 15 min, local time. Local
//                     extension: 101 = cover the house (grid net toward 0).
//   reserve        -> discharge clamped to 0 at/below reserve_percent
//   absolute min   -> at/below absolute_min_percent the battery is defended
//                     under all circumstances: discharge clamps to 0 and any
//                     non-charging setpoint becomes a hold (+bleed) so the
//                     housekeeping drain stops too (mode auto excepted)
//   grid_limit     -> basic anti-reflux: discharge reduced by export excess
//   watchdog       -> telemetry stale while non-auto: setpoint 0 + alarm

use crate::control::Actuator;
use crate::telemetry::Store as TelemStore;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The two config sections the policy loop reads, so both roles can run the
/// same engine: the driver takes them from its TOML store, the bridge role from
/// the `policy` / `control` sections of its `config.json`.
pub trait PolicySource: Send + Sync {
    fn policy(&self) -> crate::config::PolicyConfig;
    fn control(&self) -> crate::config::ControlConfig;
    /// Clear a one-shot override table whose 24 h deadline has passed.
    /// Returns true when a table was actually cleared. Sources without a
    /// writable override keep the default.
    fn expire_override(&self, now: u64) -> bool {
        let _ = now;
        false
    }
    /// Persist the end of a balancing (full-charge) window. Sources without
    /// a writable optimizer section keep the default.
    fn mark_full_charge(&self, now: u64) -> bool {
        let _ = now;
        false
    }
    /// Directory holding `history.jsonl`, for the learned load forecast.
    /// Sources without a history directory return None (no forecast).
    fn history_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Location and PV strings for external planners. Sources without a
    /// solar section return None.
    fn site(&self) -> Option<lce_planner_api::Site> {
        None
    }
    /// Maps meter phase index [L1, L2, L3] -> inverter port index (0..2).
    fn phase_map(&self) -> [usize; 3] {
        [0, 1, 2]
    }
    /// Built-in EV charger configuration (used to wake inverters only when EV
    /// charging is requested/scheduled, allowing sleep when plugged in idle).
    fn ev(&self) -> crate::config::EvConfig {
        crate::config::EvConfig::default()
    }
}

/// What external planners get beyond the policy and telemetry: the history
/// directory (for `history` and their `state_dir`) and the site.
#[derive(Clone, Debug, Default)]
pub struct PlannerContext {
    pub history_dir: Option<std::path::PathBuf>,
    pub site: Option<lce_planner_api::Site>,
}

/// Site for external planners, from the solar section (None while PV is off).
pub fn site_of(s: &crate::config::SolarConfig) -> Option<lce_planner_api::Site> {
    if !s.enabled {
        return None;
    }
    Some(lce_planner_api::Site {
        latitude: s.latitude,
        longitude: s.longitude,
        pv_strings: s
            .strings
            .iter()
            .filter(|x| x.kwp() > 0.0)
            .map(|x| lce_planner_api::PvString {
                kwp: x.kwp(),
                tilt_deg: x.tilt_deg,
                azimuth_deg: x.azimuth_deg,
            })
            .collect(),
    })
}

/// Recorded history in the contract's shape.
fn planner_history(dir: &std::path::Path) -> Vec<lce_planner_api::Sample> {
    crate::history::load(dir)
        .into_iter()
        .map(|s| lce_planner_api::Sample {
            t: s.t,
            soc: s.soc,
            bat: s.bat,
            grid: s.grid,
            pv: s.pv,
            load: s.load,
            price: s.price,
        })
        .collect()
}

/// `<history dir>/planners/<id>/`, created on first use. Characters outside
/// [A-Za-z0-9_-] in the id (a sidecar URL) become `_`.
fn planner_state_dir(dir: &std::path::Path, id: &str) -> Option<String> {
    let safe: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let p = dir.join("planners").join(safe);
    std::fs::create_dir_all(&p).ok()?;
    Some(p.to_string_lossy().into_owned())
}

pub struct Engine {
    src: Arc<dyn PolicySource>,
    telem: Arc<TelemStore>,
    act: Arc<dyn Actuator>,
    sleep: Option<Arc<crate::sleep::SleepController>>,
}

impl Engine {
    pub fn new(
        src: Arc<dyn PolicySource>,
        telem: Arc<TelemStore>,
        act: Arc<dyn Actuator>,
        sleep: Option<Arc<crate::sleep::SleepController>>,
    ) -> Arc<Engine> {
        let e = Arc::new(Engine { src, telem, act, sleep });
        let e2 = e.clone();
        std::thread::Builder::new()
            .name("policy".into())
            .spawn(move || e2.run())
            .expect("spawn policy thread");
        e
    }

    fn run(&self) {
        let mut last_sent: Option<i32> = None;
        let mut last_sent_phases: Option<[i32; 3]> = None;
        let mut prev_meter_w: [i32; 3] = [0, 0, 0];
        let mut spike_hold_until: u64 = 0;
        let mut ticks_since_send: u32 = u32::MAX;
        // Measured housekeeping bleed (W the battery loses at setpoint 0),
        // EMA over ~20 ticks. Fed to the optimizer for hold decisions.
        let mut bleed_ema: f64 = 0.0;
        // Replan cache: the plan is recomputed only when its inputs move
        // (slot boundary, new prices/forecast, SOC drift, config change),
        // not on every 5 s tick — the per-tick recompute used to rewrite a
        // slightly different setpoint every 30 s.
        let mut plan_cache: Option<(PlanKey, crate::optimizer::Plan)> = None;
        // Last tick's balancing-window state, for the open/close events.
        let mut bal_prev = false;
        // Target-reached latch + 99.67% top-balance taper completion (anti-flutter).
        let mut target_latch = TargetLatch::default();
        // Fas 5.9: track inverter readiness transitions for smooth post-wake
        // ramp-grace (25 s bat_scale floor) and automatic 100% BMS top-balance
        // window when pack SoC spread >= 8%.
        let mut prev_ready = self
            .sleep
            .as_ref()
            .map(|s| s.ready_for_setpoints())
            .unwrap_or(true);
        let mut wake_at: Option<Instant> = None;
        let mut spread_bal_active = false;
        loop {
            std::thread::sleep(Duration::from_secs(2));
            ticks_since_send = ticks_since_send.saturating_add(1);
            let mut cfg = self.src.policy();
            let control = self.src.control();
            if !cfg.enabled {
                continue;
            }
            let st = self.telem.current();
            let now = crate::telemetry::now_unix();

            // One-shot schedule override: past its 24 h deadline every
            // slot has run exactly once — clear the table. schedule_slot
            // already ignores it, so this tick computes correctly either
            // way; the clear just keeps the stored config honest.
            if !cfg.override_slots.is_empty()
                && !cfg.override_repeat
                && cfg.override_until != 0
                && now >= cfg.override_until
                && self.src.expire_override(now)
            {
                self.telem.add_event(
                    "info",
                    "policy",
                    "one-shot schedule override expired after 24 h — cleared",
                );
                // In auto mode an empty table writes nothing, so the last
                // slot's setpoint would keep running — but only when the
                // effective default is idle (0x80). If override_default is an
                // active action (e.g. 101 cover-the-house), the next tick
                // simply drives that instead, so no stop is needed.
                if cfg.mode == "auto" && cfg.override_default == 0x80 {
                    self.act.apply(0, "one-shot override expired: stop setpoint");
                    last_sent = None;
                    last_sent_phases = None;
                }
            }

            // Balancing charge bookkeeping: compute_optimized reads the same
            // window; the persisted stamp is written here.
            let (bal_active, bal_mark) = full_charge_window(
                cfg.optimizer.full_charge_interval_days,
                cfg.optimizer.full_charge_last,
                now as i64,
                st.battery.soc_percent,
            );
            if bal_mark && self.src.mark_full_charge(now) {
                self.telem.add_event(
                    "info",
                    "policy",
                    format!(
                        "balancing (full-charge) bookkeeping stamped; next window in {} day(s)",
                        cfg.optimizer.full_charge_interval_days
                    ),
                );
                plan_cache = None;
            }
            if bal_active && !bal_prev {
                self.telem.add_event(
                    "info",
                    "policy",
                    "balancing charge window open: charge cap 100% for up to 24 h",
                );
            }
            bal_prev = bal_active;

            // Fas 5.9.3: Automatic 100% BMS top-balance window when pack SoC
            // spread >= 8% is detected while max_soc_percent < 100%.
            let spread = pack_soc_spread(&st);
            if cfg.optimizer.max_soc_percent < 100.0 {
                if !spread_bal_active && spread >= 8 {
                    spread_bal_active = true;
                    plan_cache = None;
                    self.telem.add_event(
                        "info",
                        "policy",
                        format!(
                            "pack SoC spread {spread}% >= 8%: opening temporary 100% top-balance window"
                        ),
                    );
                } else if spread_bal_active && (st.battery.soc_percent >= 99.3 || spread <= 3) {
                    spread_bal_active = false;
                    plan_cache = None;
                    self.telem.add_event(
                        "info",
                        "policy",
                        format!(
                            "pack SoC spread balanced (spread {spread}%, soc {:.1}%): closing temporary 100% window",
                            st.battery.soc_percent
                        ),
                    );
                }
                if spread_bal_active {
                    cfg.optimizer.max_soc_percent = 100.0;
                }
            } else if spread_bal_active {
                spread_bal_active = false;
            }

            // Watchdog: stale telemetry with an active policy is unsafe.
            let stale = now.saturating_sub(st.updated_at) > control.watchdog_secs;
            if stale && cfg.mode != "auto" {
                self.telem.add_event("error", "policy", format!(
                    "watchdog: telemetry stale {}s with mode={} — setpoint 0",
                    now.saturating_sub(st.updated_at), cfg.mode));
                if last_sent != Some(0) {
                    last_sent = Some(0);
                    last_sent_phases = None;
                    ticks_since_send = 0;
                    self.act.apply(0, "watchdog: stale telemetry");
                }
                self.update_policy_state("watchdog", 0);
                plan_cache = None;
                continue;
            }

            // Bleed measurement. Two sampling windows, both skipped while
            // sleeping (a powered-down inverter loses nothing, and 0-samples
            // would drag the EMA toward zero — that poisoning once left the
            // defence hold at 50 W against a ~200 W bleed):
            //   * setpoint 0: whatever the battery loses is the bleed;
            //   * hold-range setpoints (0 < h <= 600 W, i.e. the defence or
            //     optimizer hold): the setpoint that would zero the battery
            //     is h - power_w, which self-corrects the EMA when the hold
            //     is undersized (low-power conversion losses make the true
            //     zero-crossing higher than the setpoint-0 bleed).
            // Upward corrections weigh more so an undersized hold heals fast.
            let sleeping = self.sleep.as_ref().map(|s| s.sleeping()).unwrap_or(false);
            let ready = self
                .sleep
                .as_ref()
                .map(|s| s.ready_for_setpoints())
                .unwrap_or(true);
            if !ready {
                wake_at = None;
            } else if !prev_ready {
                wake_at = Some(Instant::now());
            }
            prev_ready = ready;
            let post_wake_grace =
                wake_at.is_some_and(|t| t.elapsed() < Duration::from_secs(25));
            if ready && st.battery.modules > 0 {
                let sample = match last_sent {
                    Some(0) => Some(-st.battery.power_w),
                    Some(h) if h > 0 && h <= 600 => Some(h as f64 - st.battery.power_w),
                    _ => None,
                };
                if let Some(bleed) = sample {
                    if (0.0..1500.0).contains(&bleed) {
                        bleed_ema = if bleed_ema <= 0.0 {
                            bleed
                        } else if bleed > bleed_ema {
                            bleed_ema * 0.7 + bleed * 0.3
                        } else {
                            bleed_ema * 0.95 + bleed * 0.05
                        };
                    }
                }
            }

            let setpoint_w;
            let reason;
            // For the plain-language summary in optimize mode: the current
            // slot's intent and price (the reason string alone doesn't say).
            let mut opt_now: Option<(crate::optimizer::Intent, f64)> = None;
            let mut active_plan: Option<crate::optimizer::Plan> = None;
            if cfg.mode == "optimize" {
                // Don't act until we have a real SOC (CAN/battery present);
                // otherwise the optimizer sees 0% and only wants to charge.
                if st.battery.modules == 0 && st.battery.capacity_wh == 0.0 {
                    self.update_policy_state("warming up: no battery data yet", 0);
                    last_sent = None;
                    last_sent_phases = None;
                    plan_cache = None;
                    continue;
                }
                let key = PlanKey::new(&cfg, &st, now);
                let plan = match &plan_cache {
                    Some((k, p)) if *k == key => p.clone(),
                    _ => {
                        // Learned load profile and PV calibration for the DP
                        // planner, rebuilt only when the plan itself recomputes
                        // (not per tick).
                        let forecast = self
                            .src
                            .history_dir()
                            .map(|d| crate::loadforecast::from_dir(&d));
                        let solar_cal = self
                            .src
                            .history_dir()
                            .map(|d| crate::solarcal::learn_dir(&d));
                        let ctx = PlannerContext {
                            history_dir: self.src.history_dir(),
                            site: self.src.site(),
                        };
                        let (_, _, p) = compute_optimized_with_load(
                            &cfg,
                            &st,
                            forecast.as_ref(),
                            solar_cal.as_ref(),
                            &ctx,
                        );
                        plan_cache = Some((key, p.clone()));
                        p
                    }
                };
                let (w, r) = current_action(&plan, &cfg, &st);
                let now_i = now as i64;
                opt_now = plan
                    .slots
                    .iter()
                    .find(|s| s.start <= now_i && s.start + 900 > now_i)
                    .map(|s| (s.intent, s.price))
                    .or(Some((plan.now_intent, 0.0)));
                // A schedule override is a hard constraint: the active
                // slot's action beats the optimizer's plan.
                let (w, r) = match schedule_slot(&cfg, now as i64)
                    .and_then(|s| override_setpoint(&cfg, &st, s))
                {
                    Some((ow, or)) => (ow, or),
                    None => (w, r),
                };
                setpoint_w = w;
                reason = r;
                active_plan = Some(plan.clone());
                self.telem.update(|s| s.policy.plan = plan);
            } else {
                plan_cache = None;
                let (w, r) = compute_setpoint(&cfg, &st);
                setpoint_w = w;
                reason = r;
            }
            // Target-latch + 99.67% top-balance taper completion (eliminates
            // 100% sleep/wake relay chatter on 0.33% BMS voltage relaxation and
            // prevents getting stuck oscillating at 99.67% balancing taper).
            let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
            let block_key = current_slot_block(&cfg, now as i64, active_plan.as_ref());
            let (latched, latch_reason) = if have_battery {
                target_latch.step(
                    block_key,
                    st.battery.soc_percent,
                    st.battery.power_w,
                    discharge_floor(&cfg),
                    sleeping,
                    Instant::now(),
                )
            } else {
                (false, None)
            };
            let (mut setpoint_w, mut reason) = (setpoint_w, reason);
            if latched {
                setpoint_w = 0;
                if let Some(lr) = latch_reason {
                    reason = lr.to_string();
                }
            }
            // Sleep mode: whenever no charging/discharging is active in the
            // current 15-min slot (idle mode, scheduled idle, resting plan
            // slot, reached/latched target, or discharge halted at min-SoC floor),
            // switch the inverters off unless the pre-wake window before an
            // active next slot has begun. Emergency sleep at SoC <= 3.0% in
            // non-charging modes always sleeps and bypasses toggle cooldown.
            let ev_cfg = self.src.ev();
            let ev_awake = ev_needs_inverters(&ev_cfg, &st, now as i64, cfg.sleep.prewake_secs);
            let emergency_sleep = self.sleep.is_some()
                && cfg.sleep.enabled
                && have_battery
                && !ev_awake
                && !block_key.is_charging()
                && st.battery.soc_percent <= EMERGENCY_SLEEP_SOC;
            let want_sleep = if emergency_sleep {
                true
            } else if self.sleep.is_some() && cfg.sleep.enabled && !ev_awake {
                should_sleep_latched(
                    &cfg,
                    &st,
                    now as i64,
                    active_plan.as_ref(),
                    setpoint_w,
                    latched,
                    block_key,
                )
            } else {
                false
            };
            let sleep_bypass_cooldown = emergency_sleep
                || ev_awake
                || (block_key.is_charging()
                    && have_battery
                    && st.battery.soc_percent <= EMERGENCY_SLEEP_SOC);
            // Absolute-minimum defence, applied to whatever the mode/plan
            // produced. Mode "auto" is hands-off (no writes at all); the
            // watchdog above still wins with setpoint 0.
            let (setpoint_w, reason) = if cfg.mode == "auto" {
                (setpoint_w, reason)
            } else {
                defend_absolute_min(&cfg, &st, bleed_ema, setpoint_w, reason)
            };
            // Sleeping replaces whatever the defence produced: a sleeping
            // battery loses nothing, so it needs no grid-paid hold — sleep
            // IS the absolute-min defence while it lasts.
            let (setpoint_w, reason) = if want_sleep {
                let msg = if emergency_sleep {
                    format!(
                        "sleep: emergency sleep: SoC {:.1}% <= {:.1}%",
                        st.battery.soc_percent, EMERGENCY_SLEEP_SOC
                    )
                } else if let Some(lr) = latch_reason {
                    format!("sleep: {lr}, inverters off")
                } else if st.battery.soc_percent <= discharge_floor(&cfg) {
                    "sleep: min SoC reached, inverters off".to_string()
                } else {
                    "sleep: idle slot, inverters off".to_string()
                };
                (0, msg)
            } else {
                (setpoint_w, reason)
            };
            // Per-phase fuse load balancing for charging (when fuse_limit_a > 0):
            // distributes battery charge asymmetrically across the 3 phases up to
            // (fuse_limit_a - fuse_margin_a), with 15 s / 30 s stale fail-safe,
            // 1.20x melting-fuse hard spike guard + 6 s post-spike hold, and
            // smooth +600 W/phase upward ramp-up (instant downward throttle).
            let mut per_phase_target: Option<[i32; 3]> = None;
            let pending_meter_w: [i32; 3];
            let (setpoint_w, reason) = if !want_sleep && !latched && ready && setpoint_w > 0 && cfg.fuse_limit_a > 0.0 {
                let (_, mut meter_w, note) = balance_charge_per_phase(
                    &cfg,
                    self.src.phase_map(),
                    &st,
                    now,
                    setpoint_w,
                    prev_meter_w,
                    post_wake_grace,
                );
                if note == Some("fuse: hard spike >120% -> 0 W") {
                    spike_hold_until = now.saturating_add(6);
                    prev_meter_w = [0, 0, 0];
                    pending_meter_w = [0, 0, 0];
                    per_phase_target = Some([0, 0, 0]);
                    (0, format!("{reason}; fuse: hard spike >120% -> 0 W"))
                } else if now < spike_hold_until {
                    prev_meter_w = [0, 0, 0];
                    pending_meter_w = [0, 0, 0];
                    per_phase_target = Some([0, 0, 0]);
                    (0, format!("{reason}; fuse: post-spike hold 0 W"))
                } else {
                    // Asymmetric ramp-up cap: downward throttle is instant, while
                    // upward increases are capped at +600 W/phase per write so
                    // charging ramps back smoothly without overshooting appliances.
                    const MAX_UP_STEP_W: i32 = 600;
                    let hw_map = self.src.phase_map();
                    for p in 0..3 {
                        let cap_up = prev_meter_w[p].max(0).saturating_add(MAX_UP_STEP_W);
                        if meter_w[p] > cap_up {
                            meter_w[p] = cap_up;
                        }
                    }
                    let mut inv_w = [0i32; 3];
                    for p in 0..3 {
                        inv_w[hw_map[p].min(2)] = meter_w[p];
                    }
                    let total_w: i32 = inv_w.iter().sum();
                    pending_meter_w = meter_w;
                    per_phase_target = Some(inv_w);
                    let r = match note {
                        Some(n) => format!("{reason}; {n}"),
                        None => reason,
                    };
                    (total_w, r)
                }
            } else {
                prev_meter_w = [0, 0, 0];
                pending_meter_w = [0, 0, 0];
                (setpoint_w, reason)
            };
            if let Some(sc) = &self.sleep {
                sc.set_desired_with_bypass(want_sleep, &reason, sleep_bypass_cooldown);
            }
            let cs = self.act.status();
            // Closed-loop damped discharge load-following: st.grid.net_w
            // (2 s B-sensor) is much faster than st.battery.power_w (5-10 s
            // CAN/MCU), so `grid - battery` oscillates with 180 deg phase lag.
            // Adjust smoothly from the confirmed inverter setpoint using
            // live grid error alone, holding while a write is still settling.
            let verified_prev = if let Some(sent_pp) = last_sent_phases {
                cs.confirmed_per_phase == Some(sent_pp)
            } else {
                match last_sent {
                    Some(sent) => cs.confirmed_w == Some(sent),
                    None => true,
                }
            };
            let mut active_discharge_follow = false;
            let setpoint_w = if !want_sleep
                && !latched
                && ready
                && !cfg.optimizer.sell_from_battery
                && st.meter.available
                && now.saturating_sub(st.meter.updated_at) <= 15
                && is_active_discharge_slot(&cfg, &st, now as i64, active_plan.as_ref())
            {
                active_discharge_follow = true;
                let base_sp = cs.confirmed_w.filter(|&w| w <= 0).unwrap_or(0);
                // Post-write freshness: 1 policy tick (~2 s) after a write, older
                // samples in `net_w_avg` / `power_w_avg` pre-date the new setpoint.
                // Read the freshest 1 s B-sensor snapshot directly at tick 1, and
                // use the smoothed 3-sample average in steady state (>= 4 s).
                let raw_grid = if ticks_since_send <= 1 {
                    st.meter.net_w
                } else if st.meter.net_w_avg != 0.0 || st.grid.net_w == 0.0 {
                    st.meter.net_w_avg
                } else {
                    st.grid.net_w
                };
                // Respect "Don't discharge into the car" in real-time load
                // following: exclude active EV charging power so the battery
                // covers only the house load and never drains into the car.
                let ev_exclude_w = if cfg.optimizer.ev_no_discharge && st.vehicle_w > 100.0 {
                    st.vehicle_w
                } else {
                    0.0
                };
                let grid_signal = raw_grid - ev_exclude_w;
                // Wait 2 policy ticks (4 s) for small trims so the inverter
                // ramp + B-sensor settle cleanly, but react after 1 tick (2 s)
                // on large import jumps (> +300 W) and medium export (< -120 W)
                // so appliance ramp-downs shed excess discharge twice as fast.
                let fast_step = grid_signal > 300.0 || grid_signal < -120.0;
                let hold_settle = if fast_step {
                    ticks_since_send < 1
                } else {
                    ticks_since_send < 2 || (!verified_prev && ticks_since_send < 3)
                };
                if hold_settle {
                    if last_sent_phases.is_some() {
                        per_phase_target = last_sent_phases;
                    }
                    last_sent.unwrap_or(0)
                } else {
                    let sp_w = discharge_follow_guarded(
                        base_sp,
                        grid_signal,
                        st.battery.power_w,
                        eff_discharge_limit_w(&cfg),
                    );
                    if sp_w < 0 {
                        let has_phase_avg = ticks_since_send >= 2
                            && (st.meter.power_w_avg_ready
                                || st.meter.power_w_avg.iter().any(|&v| v != 0.0));
                        let mut phase_grid_w = if has_phase_avg {
                            st.meter.power_w_avg
                        } else {
                            [
                                st.meter.power_w[0] as f64,
                                st.meter.power_w[1] as f64,
                                st.meter.power_w[2] as f64,
                            ]
                        };
                        if cfg.optimizer.ev_no_discharge && st.vehicle_w > 100.0 {
                            for p in 0..3 {
                                let ev_p = (st.ev.voltage_v[p] * st.ev.current_a[p]).max(0.0);
                                phase_grid_w[p] -= ev_p;
                            }
                        }
                        // During post-sleep grid-sync warm-up (battery_w ≈ 0 W),
                        // no AC power is flowing yet: pass [0, 0, 0] so phase
                        // demand reconstruction stays anchored on live grid.
                        let prev_inv_sp = if st.battery.power_w > -50.0 {
                            [0, 0, 0]
                        } else {
                            cs.confirmed_per_phase.unwrap_or([0, 0, 0])
                        };
                        let inv_w = allocate_per_phase_discharge(
                            sp_w,
                            phase_grid_w,
                            prev_inv_sp,
                            self.src.phase_map(),
                            crate::regs::hs_control::POWER_LIMIT_ABS_MAX,
                        );
                        per_phase_target = Some(inv_w);
                    } else {
                        per_phase_target = Some([0, 0, 0]);
                    }
                    sp_w
                }
            } else {
                setpoint_w
            };
            // Clamp policy output to 0 W whenever sleep is desired OR the
            // inverters are not yet Modbus-ready (sleeping, grace period to
            // activate, pre-sleep draining, or waking/booting). SleepController
            // owns the pre-sleep 0 W unload write and contactor switches.
            let (setpoint_w, reason) = if !want_sleep && !ready {
                let sleep_msg = self.telem.current().sleep.reason;
                let msg = if !sleep_msg.is_empty() {
                    sleep_msg
                } else if sleeping {
                    "grace period to activate".to_string()
                } else {
                    "waking inverters (waiting for Modbus ready)".to_string()
                };
                (0, msg)
            } else {
                (setpoint_w, reason)
            };
            let hw_map = self.src.phase_map();
            let grid_per_phase_w = if want_sleep || !ready {
                [0, 0, 0]
            } else if let Some(inv_pp) = cs.confirmed_per_phase {
                std::array::from_fn(|p| inv_pp[hw_map[p].min(2)])
            } else if let Some(cw) = cs.confirmed_w {
                let each = cw / 3;
                [each, each, each]
            } else {
                [0, 0, 0]
            };
            let summary = plain_summary(&cfg, &st, setpoint_w, &reason, opt_now);
            self.telem.update(|s| {
                s.policy.mode = cfg.mode.clone();
                s.policy.planner = cfg.optimizer.planner.clone();
                s.policy.setpoint_w = setpoint_w;
                s.policy.per_phase_w = grid_per_phase_w;
                s.policy.reason = reason.clone();
                s.policy.summary = summary;
                s.policy.self_consumption_w = bleed_ema;
                s.control.writes_enabled = cs.writes_enabled;
                s.control.write_count = cs.write_count;
                s.control.last_result = cs.last_result.clone();
                s.control.last_plain = cs.last_plain.clone();
                s.control.snapshot_taken = cs.snapshot_taken;
            });
            if cfg.mode == "auto"
                && cfg.override_slots.is_empty()
                && cfg.override_default == 0x80
            {
                last_sent = None; // hands off; next non-auto tick writes fresh
                last_sent_phases = None;
                continue;
            }
            if want_sleep || !ready {
                // No policy setpoint writes while sleeping, draining to sleep,
                // waiting out a grace period, or booting after wake. Clearing
                // `last_sent` makes the first ready tick write fresh.
                last_sent = None;
                last_sent_phases = None;
                prev_meter_w = [0, 0, 0];
                continue;
            }
            let reg = setpoint_w;
            // Send on change; refresh every keepalive_secs as a keepalive;
            // and retry every ~10 s while writes are enabled but the last
            // sent attempt has not been verified (rate-limited, bus reconnect,
            // or externally changed hardware).
            let verified = if let Some(sent_pp) = last_sent_phases {
                cs.confirmed_per_phase == Some(sent_pp)
            } else {
                match last_sent {
                    Some(sent) => cs.confirmed_w == Some(sent),
                    None => cs.confirmed_w == Some(reg),
                }
            };
            let retry_ticks = if reg == 0 { 1 } else { 5 };
            let retry = control.writes_enabled && !verified && ticks_since_send >= retry_ticks;
            let keepalive_ticks = (control.keepalive_secs / 2).max(1) as u32;
            if let Some(inv_w) = per_phase_target {
                if active_discharge_follow {
                    // Two-stage write deadband: keep 20 W / 40 W per-phase for the
                    // first 16 s (8 ticks) after a write to prevent transient chatter,
                    // then tighten to 8 W / 15 W in quiet steady state so slow drift
                    // (e.g. +10..+28 W heat-pump pressure creep) trims cleanly to ±5 W.
                    let (total_db, phase_db) = if ticks_since_send >= 8 {
                        (8, 15)
                    } else {
                        (20, 40)
                    };
                    let changed = match last_sent_phases {
                        None => true,
                        Some(prev) => {
                            (inv_w == [0, 0, 0] && prev != [0, 0, 0])
                                || (inv_w != [0, 0, 0] && prev == [0, 0, 0])
                                || (reg - last_sent.unwrap_or(0)).abs() >= total_db
                                || (0..3).any(|i| (inv_w[i] - prev[i]).abs() >= phase_db)
                        }
                    };
                    if changed || ticks_since_send >= keepalive_ticks || retry {
                        last_sent = Some(reg);
                        last_sent_phases = Some(inv_w);
                        ticks_since_send = 0;
                        self.act.apply_per_phase(inv_w, &reason);
                    }
                } else {
                    let (urgent_drop, minor_change) = match last_sent_phases {
                        None => (true, false),
                        Some(prev) => {
                            // Emergency 0 W (hard spike / stale) or any >= 150 W
                            // downward throttle fires immediately; smaller or upward
                            // trims wait 4 policy ticks (~8 s) to avoid hitting
                            // min_write_interval_ms while 3-inverter FC16 writes settle.
                            let urgent = (inv_w == [0, 0, 0] && prev != [0, 0, 0])
                                || (0..3).any(|i| prev[i] - inv_w[i] >= 150);
                            let minor = (0..3).any(|i| (inv_w[i] - prev[i]).abs() >= 50);
                            (urgent, minor)
                        }
                    };
                    let ready_for_minor = minor_change && ticks_since_send >= 4;
                    if urgent_drop || ready_for_minor || ticks_since_send >= keepalive_ticks || retry {
                        last_sent = Some(reg);
                        last_sent_phases = Some(inv_w);
                        prev_meter_w = pending_meter_w;
                        ticks_since_send = 0;
                        self.act.apply_per_phase(inv_w, &reason);
                    }
                }
            } else {
                let deadband = if active_discharge_follow {
                    if ticks_since_send >= 8 { 8 } else { 20 }
                } else {
                    50
                };
                let changed = match last_sent {
                    None => true,
                    Some(prev) => {
                        (reg == 0 && prev != 0)
                            || (reg != 0 && prev == 0)
                            || (reg - prev).abs() >= deadband
                    }
                };
                if changed || ticks_since_send >= keepalive_ticks || retry {
                    last_sent = Some(reg);
                    last_sent_phases = None;
                    ticks_since_send = 0;
                    self.act.apply(reg, &reason);
                }
            }
        }
    }

    fn update_policy_state(&self, mode: &str, setpoint: i32) {
        self.telem.update(|s| {
            s.policy.mode = mode.into();
            s.policy.setpoint_w = setpoint;
            if setpoint == 0 {
                s.policy.per_phase_w = [0, 0, 0];
            }
        });
    }
}

/// Cache key for the optimizer plan: replan only when an input that can
/// change the plan has moved. SOC is bucketed to 2 % so normal drift inside
/// a slot does not churn the setpoint; the per-tick reserve clamp in
/// `current_action` still protects the floor between replans.
#[derive(Clone, Copy, PartialEq)]
struct PlanKey {
    slot: i64,
    prices_at: u64,
    solar_at: u64,
    soc_bucket: i32,
    charge_limit_w: i32,
    discharge_limit_w: i32,
    reserve_milli: i32,
    sleep_min: u32,
    balancing: bool,
}

impl PlanKey {
    fn new(cfg: &crate::config::PolicyConfig, st: &crate::telemetry::State, now: u64) -> PlanKey {
        PlanKey {
            slot: now as i64 / 900,
            prices_at: st.prices.updated_at,
            solar_at: st.solar.updated_at,
            soc_bucket: (st.battery.soc_percent / 2.0) as i32,
            charge_limit_w: cfg.charge_limit_w,
            discharge_limit_w: cfg.discharge_limit_w,
            reserve_milli: (cfg.reserve_percent * 1000.0) as i32,
            sleep_min: if cfg.sleep.enabled { cfg.sleep.min_slots } else { 0 },
            balancing: full_charge_window(
                cfg.optimizer.full_charge_interval_days,
                cfg.optimizer.full_charge_last,
                now as i64,
                st.battery.soc_percent,
            )
            .0,
        }
    }
}

/// The SOC floor no discharge may cross: the user reserve, but never
/// below the absolute minimum.
fn discharge_floor(p: &crate::config::PolicyConfig) -> f64 {
    p.reserve_percent.max(p.absolute_min_percent)
}

/// System-wide hardware power ceiling when `charge_limit_w` or `discharge_limit_w`
/// is `0` ("0 = no policy limit"): 3 single-phase inverters × 3600 W = 10 800 W.
pub const DEFAULT_UNLIMITED_POWER_W: i32 = 3 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX;

pub fn eff_charge_limit_w(p: &crate::config::PolicyConfig) -> i32 {
    if p.charge_limit_w > 0 {
        p.charge_limit_w
    } else {
        DEFAULT_UNLIMITED_POWER_W
    }
}

pub fn eff_discharge_limit_w(p: &crate::config::PolicyConfig) -> i32 {
    if p.discharge_limit_w > 0 {
        p.discharge_limit_w
    } else {
        DEFAULT_UNLIMITED_POWER_W
    }
}

fn ev_exclude_watts(p: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> f64 {
    if p.optimizer.ev_no_discharge && st.vehicle_w > 100.0 {
        st.vehicle_w
    } else {
        0.0
    }
}

/// Local quarter-hour index (0..95) of a unix timestamp. The schedule
/// table is local time and repeats daily.
pub fn local_quarter_index(t: i64) -> usize {
    unsafe {
        let tt = t as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&tt, &mut tm);
        ((tm.tm_hour * 60 + tm.tm_min) / 15) as usize
    }
}

/// Balancing-charge window (the vendor's `full_charge_interval`): every
/// `interval_days` a 24 h window opens in which the optimizer's charge cap
/// rises to 100%, so the BMS can balance near the top of the pack — under a
/// permanent 95% cap balancing would never run. The raw SOC stalling just
/// below 100% (charge taper) ends the window early via the soc target.
/// Returns (active, mark): `mark` asks the caller to persist `last = now` —
/// on the first-ever tick (start counting), when the target is reached, or
/// when the window has run its 24 h.
fn full_charge_window(interval_days: u32, last: i64, now: i64, soc: f64) -> (bool, bool) {
    if interval_days == 0 {
        return (false, false);
    }
    if last == 0 {
        return (false, true);
    }
    let start = last + interval_days as i64 * 86_400;
    if now < start {
        return (false, false);
    }
    if now >= start + 86_400 || soc >= 99.0 {
        return (false, true);
    }
    (true, false)
}

/// The schedule override active at `t`, if any (0x80 = no override;
/// empty table = no schedule). A one-shot table (`!override_repeat`)
/// only applies before its `override_until` deadline.
fn schedule_slot(p: &crate::config::PolicyConfig, t: i64) -> Option<u8> {
    if p.override_slots.is_empty() {
        return None;
    }
    if !p.override_repeat && p.override_until != 0 && t >= p.override_until as i64 {
        return None;
    }
    let v = *p.override_slots.get(local_quarter_index(t))?;
    if v == 0x80 {
        None
    } else {
        Some(v)
    }
}

/// Setpoint for an override slot (e2e semantics, PROTOCOL.md §8):
/// 0 = idle, 1..=100 = charge to N%, 129..=255 = discharge to (256-N)%.
/// None for the invalid 101..=127 range (the caller keeps its own
/// action). The discharge side honours the same floor as every other
/// discharge; the absolute-min defence wraps the result afterwards.
/// Per-phase asymmetric battery charge balancer against `policy.fuse_limit_a`.
/// Returns `(inverter_port_w, meter_phase_w, optional_note)`.
///
/// Safety rules (adapted for thermal gG/Diazed melting fuses):
/// - Meter stale > 30 s (or unavailable): `[0, 0, 0]`.
/// - Meter stale > 15 s: halve allowed charge (`50 %`).
/// - Hard spike (`max(grid_a) > 1.20 * fuse_limit_a`): immediately `[0, 0, 0]`.
/// - Normal / moderate load: asymmetric water-filling up to
///   `target_a = fuse_limit_a - fuse_margin_a` per phase (max `3600 W` / inverter),
///   routing meter phases L1..L3 to inverter ports via `hw_phase_map`.
fn balance_charge_per_phase(
    cfg: &crate::config::PolicyConfig,
    hw_phase_map: [usize; 3],
    st: &crate::telemetry::State,
    now: u64,
    desired_total_w: i32,
    prev_meter_w: [i32; 3],
    post_wake_grace: bool,
) -> ([i32; 3], [i32; 3], Option<&'static str>) {
    const MAX_INV_W: i32 = 3600;
    if desired_total_w <= 0 || cfg.fuse_limit_a <= 0.0 {
        let per = (desired_total_w / 3).clamp(-MAX_INV_W, MAX_INV_W);
        return ([per, per, per], [per, per, per], None);
    }

    let age = now.saturating_sub(st.meter.updated_at);
    if !st.meter.available || age > 30 {
        return ([0, 0, 0], [0, 0, 0], Some("fuse: meter stale >30s -> 0 W"));
    }
    if age > 15 {
        let prev_sum = prev_meter_w.iter().sum::<i32>().max(0);
        let cap = if prev_sum > 0 { prev_sum / 2 } else { desired_total_w / 2 };
        let per = (cap / 3).clamp(0, MAX_INV_W);
        let mut inv_w = [0i32; 3];
        for p in 0..3 {
            inv_w[hw_phase_map[p].min(2)] = per;
        }
        return (inv_w, [per, per, per], Some("fuse: meter stale >15s -> 50%"));
    }

    let mut voltages = [230.0f64; 3];
    let mut house_a = [0.0f64; 3];
    let hard_spike_a = cfg.fuse_limit_a * 1.20;
    // Only reserve while the car has really started (or just been given a higher
    // target): a plugged-in but full car, or one not yet plugged in, draws nothing
    // and must not shrink the battery's headroom.
    let ev_reserved_a = if st.ev.enabled
        && st.ev.charging
        && now <= st.ev.ramp_until
        && st.ev.target_ampere >= crate::evgun::MIN_AMPS
    {
        st.ev.target_ampere as f64
    } else {
        0.0
    };
    let prev_sum = prev_meter_w.iter().map(|&w| w.max(0)).sum::<i32>() as f64;
    // Ramp-lag protection: when fresh live battery telemetry is available, never
    // subtract assumed `prev_meter_w` that is not actually flowing yet (prevents
    // underestimating house load and rebounding back to 10 kW mid-ramp). During
    // the 25 s post-wake inverter grid-sync grace (when CAN `battery.power_w`
    // lags near 0 W), floor `bat_scale` at 0.85 while all phases remain safely
    // below `target_a + 1 A` so simultaneous wake + EV start ramps smoothly.
    let raw_bat_scale = if prev_sum > 0.0
        && st.battery.modules > 0
        && st.updated_at > 0
        && now.saturating_sub(st.updated_at) <= 15
    {
        (st.battery.power_w.max(0.0) / prev_sum).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let target_a_est = (cfg.fuse_limit_a - cfg.fuse_margin_a.max(0.0)).max(1.0);
    let max_raw_grid_a = st.meter.current_a.iter().copied().fold(0.0f64, f64::max);
    let bat_scale = if post_wake_grace
        && st.battery.power_w < 100.0
        && max_raw_grid_a <= target_a_est + 1.0
    {
        raw_bat_scale.max(0.85)
    } else {
        raw_bat_scale
    };
    for p in 0..3 {
        let v = if st.meter.voltage_v[p] > 180.0 {
            st.meter.voltage_v[p]
        } else {
            230.0
        };
        voltages[p] = v;
        let grid_a = if st.meter.power_w[p] >= 0 {
            st.meter.current_a[p].max(st.meter.power_w[p] as f64 / v)
        } else {
            st.meter.power_w[p] as f64 / v
        };
        if grid_a > hard_spike_a {
            return ([0, 0, 0], [0, 0, 0], Some("fuse: hard spike >120% -> 0 W"));
        }
        let bat_a = (prev_meter_w[p].max(0) as f64 * bat_scale) / v;
        // Proactively reserve any pending EV ramp-up current above what the meter
        // already sees so battery charging yields immediately to the EV charger.
        let ev_actual_a = if st.ev.charging {
            st.ev.current_a[p].max(0.0)
        } else {
            0.0
        };
        let extra_ev_a = (ev_reserved_a - ev_actual_a).max(0.0);
        house_a[p] = grid_a - bat_a + extra_ev_a;
    }

    let target_a = (cfg.fuse_limit_a - cfg.fuse_margin_a.max(0.0)).max(1.0);
    let mut headroom_w = [0i32; 3];
    for p in 0..3 {
        let avail_a = (target_a - house_a[p]).max(0.0);
        headroom_w[p] = (avail_a * voltages[p]).floor().clamp(0.0, MAX_INV_W as f64) as i32;
    }

    // Water-filling distribution: share evenly across phases that still have
    // spare headroom, redistributing any capped phase's share to the others.
    let mut meter_w = [0i32; 3];
    let mut remaining = desired_total_w.min(headroom_w.iter().sum());
    for _ in 0..4 {
        if remaining <= 0 {
            break;
        }
        let open: Vec<usize> = (0..3).filter(|&p| meter_w[p] < headroom_w[p]).collect();
        if open.is_empty() {
            break;
        }
        let share = (remaining / open.len() as i32).max(1);
        let mut moved = 0i32;
        for &p in &open {
            if remaining <= 0 {
                break;
            }
            let add = share.min(headroom_w[p] - meter_w[p]).min(remaining);
            meter_w[p] += add;
            remaining -= add;
            moved += add;
        }
        if moved == 0 {
            break;
        }
    }

    let mut inv_w = [0i32; 3];
    for p in 0..3 {
        inv_w[hw_phase_map[p].min(2)] = meter_w[p];
    }
    let throttled = meter_w.iter().sum::<i32>() < desired_total_w
        || meter_w.iter().any(|&w| w != meter_w[0]);
    let note = if throttled {
        Some("fuse: per-phase balanced")
    } else {
        None
    };
    (inv_w, meter_w, note)
}

/// Closed-loop adaptive damped discharge controller driven directly by the fast
/// 2 s B-sensor `grid_w` (+ = importing, - = exporting) and the currently
/// confirmed inverter setpoint `prev_sp` (<= 0 while discharging).
/// - Inner ±25 W deadband avoids tiny Modbus churn when already locked on.
/// - Faster back-off (`alpha = 0.85`) on export (`grid_w < -25 W`) stops
///   wasting battery energy to the grid when a big load turns off.
/// - Faster lock-on (`alpha = 0.80`) on big import steps (`grid_w > 400 W`),
///   critically damped (`alpha = 0.65`) for fine trims (`25..=400 W`).
fn discharge_follow_target(prev_sp: i32, grid_w: f64, limit_w: i32) -> i32 {
    let limit = limit_w.max(0);
    if limit == 0 {
        return 0;
    }
    if prev_sp >= 0 {
        // Cold start from idle/charge: jump to 88% of current import so we
        // lock on within 1-2 ticks without overshooting into export.
        if grid_w <= 7.0 {
            return 0;
        }
        -((grid_w * 0.88).round() as i32).min(limit)
    } else {
        if grid_w.abs() <= 7.0 {
            return prev_sp.clamp(-limit, 0);
        }
        let alpha = if grid_w.abs() > 400.0 || grid_w < -120.0 {
            0.90
        } else if grid_w < -7.0 {
            0.85
        } else {
            0.75
        };
        let delta = (grid_w * alpha).round() as i32;
        (prev_sp - delta).clamp(-limit, 0)
    }
}

/// Anti-windup wrapper around `discharge_follow_target`:
/// 1. After waking from sleep, HiSolar Modbus responds ~12-15 s before the AC
///    grid-sync relays close (`battery_w ≈ 0 W`). Stacking `grid_w` onto
///    `prev_sp` during warm-up winds `0x0FD8` up to `-10 kW` and dumps massive
///    export the instant the relays close. When `prev_sp < -150` while
///    `battery_w > -50.0`, compute from `0` (cold-start) so the setpoint holds
///    steady at ~88 % of current house import with zero windup or extra writes.
/// 2. Caps discharge magnitude to `grid_w + (-battery_w).max(0) + 300 W`
///    (physical demand ceiling + margin) so partial ramp lag or BMS throttling
///    cannot wind up the integrator either.
fn discharge_follow_guarded(prev_sp: i32, grid_w: f64, battery_w: f64, limit_w: i32) -> i32 {
    let effective_prev = if prev_sp < -150 && battery_w > -50.0 {
        0
    } else {
        prev_sp
    };
    let raw_cap = ((grid_w + (-battery_w).max(0.0)).max(0.0) + 300.0).round() as i32;
    // Never chop an already-confirmed setpoint downward when slow CAN
    // `battery_w` (~5 s lag) hasn't caught up to a fresh step yet; instead
    // freeze further upward windup at `|effective_prev|` until CAN confirms,
    // while export back-off (`grid_w < -15 W`) moves freely toward 0 W.
    let demand_cap = raw_cap.max((-effective_prev).max(0));
    let eff_limit = limit_w.max(0).min(demand_cap);
    discharge_follow_target(effective_prev, grid_w, eff_limit)
}

/// Distribute a 3-phase net discharge budget `total_sp_w` (`<= 0`) asymmetrically
/// across the 3 single-phase inverters `[inv0, inv1, inv2]` to match each phase's
/// underlying house load without oscillation:
/// - Reconstructs invariant per-phase demand `est_demand[p] = max(0, grid[p] + |prev_sp[p]|)`
///   so compensated phases (`grid[p] ≈ 0`) keep their allocation cleanly instead of
///   bouncing back to 0 W.
/// - Enforces consistent sign (`<= 0`) across all 3 phases (required by HiSolar
///   firmware) and respects `per_phase_cap_w` (3600 W/inverter) with automatic
///   spillover to remaining phases when a single heavy phase exceeds 3600 W.
/// - Because `total_sp_w` comes from the 3-phase net controller, 2-MPPT solar
///   surplus on L1+L2 that covers L3 yields `total_sp_w == 0` -> `[0, 0, 0]`.
fn allocate_per_phase_discharge(
    total_sp_w: i32,
    phase_grid_w: [f64; 3],
    prev_inv_sp: [i32; 3],
    phase_map: [usize; 3],
    per_phase_cap_w: i32,
) -> [i32; 3] {
    let cap_i = per_phase_cap_w.max(0);
    if total_sp_w >= 0 || cap_i == 0 {
        return [0, 0, 0];
    }
    let target_total = (-total_sp_w).min(cap_i * 3);
    let total_need = target_total as f64;
    let cap = cap_i as f64;

    // Map confirmed inverter setpoints back to grid phases [L1, L2, L3].
    let mut prev_grid_sp = [0i32; 3];
    for p in 0..3 {
        prev_grid_sp[p] = prev_inv_sp[phase_map[p].min(2)];
    }
    let mut est_demand = [0.0f64; 3];
    for p in 0..3 {
        let prev_supply = (-prev_grid_sp[p]).max(0) as f64;
        est_demand[p] = (phase_grid_w[p] + prev_supply).max(0.0);
    }

    let sum_dem: f64 = est_demand.iter().sum();
    let mut alloc = [0.0f64; 3];
    if sum_dem > 1.0 {
        for p in 0..3 {
            alloc[p] = (total_need * (est_demand[p] / sum_dem)).min(cap);
        }
    } else {
        let each = (total_need / 3.0).min(cap);
        alloc = [each, each, each];
    }

    // Spillover if any phase hit per_phase_cap_w (e.g. >3600 W on L3).
    for _ in 0..2 {
        let rem = total_need - alloc.iter().sum::<f64>();
        if rem <= 0.5 {
            break;
        }
        let headroom: [f64; 3] = std::array::from_fn(|p| (cap - alloc[p]).max(0.0));
        let open = headroom.iter().filter(|&&h| h > 0.5).count();
        if open == 0 {
            break;
        }
        let share = rem / open as f64;
        for p in 0..3 {
            if headroom[p] > 0.5 {
                alloc[p] += share.min(headroom[p]);
            }
        }
    }

    let mut grid_w = [0i32; 3];
    for p in 0..3 {
        grid_w[p] = (alloc[p].round() as i32).clamp(0, cap_i);
    }
    // Absorb ±1..2 W integer rounding residual on a phase with room so sum == target_total.
    let mut diff = target_total - grid_w.iter().sum::<i32>();
    while diff != 0 {
        let mut moved = false;
        // Prefer adjusting the largest active phase.
        let mut order = [0usize, 1, 2];
        order.sort_by(|&a, &b| grid_w[b].cmp(&grid_w[a]));
        for p in order {
            if diff > 0 && grid_w[p] < cap_i {
                grid_w[p] += 1;
                diff -= 1;
                moved = true;
                break;
            } else if diff < 0 && grid_w[p] > 0 {
                grid_w[p] -= 1;
                diff += 1;
                moved = true;
                break;
            }
        }
        if !moved {
            break;
        }
    }

    let mut inv_w = [0i32; 3];
    for p in 0..3 {
        inv_w[phase_map[p].min(2)] = -grid_w[p];
    }
    inv_w
}

/// True when the current slot is an active discharge slot whose SoC is still
/// above both the reserve floor and any slot-specific target SoC.
fn is_active_discharge_slot(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    now_i: i64,
    plan: Option<&crate::optimizer::Plan>,
) -> bool {
    use crate::optimizer::Intent;
    let soc = st.battery.soc_percent;
    let floor = discharge_floor(cfg);
    if let Some(slot) = schedule_slot(cfg, now_i) {
        if slot == 101 {
            return soc > floor;
        }
        if slot >= 129 {
            let target = (256 - slot as u32) as f64;
            return soc > target && soc > floor;
        }
        return false;
    }
    if cfg.mode == "auto" && cfg.override_slots.is_empty() && cfg.override_default == 101 {
        return soc > floor;
    }
    if cfg.mode == "discharge" {
        return soc > floor;
    }
    if cfg.mode == "optimize" {
        if let Some(p) = plan {
            let cur_intent = p
                .slots
                .iter()
                .find(|s| s.start <= now_i && s.start + 900 > now_i)
                .map(|s| s.intent)
                .unwrap_or(p.now_intent);
            return cur_intent == Intent::Discharge && soc > floor;
        }
    }
    false
}

/// Decide whether the inverters should be powered off (sleep) in the
/// current tick: true whenever sleep is enabled, battery telemetry is
/// present, mode is not hands-off `"auto"`, and no charging or discharging
/// is active (`setpoint_w == 0`) — including `mode = "idle"`, scheduled
/// `idle` overrides, resting optimizer slots, AND `discharge` slots halted
/// at the min-SoC floor. Stays awake during `prewake_secs` before a next
/// 15-min slot that will actually be active.
/// Returns true only when the EV charger actively needs inverter AC power
/// (`0x0FD3`) right now or within `prewake_secs` of a scheduled EV slot.
/// Plugging a car in while `mode == "off"` or outside scheduled EV slots does
/// NOT block inverter sleep — the battery strategy sleeps normally to save
/// ~170 W standby, and wakes automatically when an EV slot or `now` starts.
fn ev_needs_inverters(
    ev: &crate::config::EvConfig,
    st: &crate::telemetry::State,
    now_i: i64,
    prewake_secs: u64,
) -> bool {
    if !ev.enabled {
        return false;
    }
    if st.ev.charging || st.ev.target_ampere >= crate::evgun::MIN_AMPS {
        return true;
    }
    match ev.mode.trim().to_ascii_lowercase().as_str() {
        "now" => true,
        "schedule" => {
            if crate::evgun::ev_schedule_active(ev, now_i) {
                return true;
            }
            let slot_end = now_i - now_i.rem_euclid(900) + 900;
            slot_end - now_i <= prewake_secs as i64
                && crate::evgun::ev_schedule_active(ev, slot_end)
        }
        "solar" => (-st.meter.net_w_avg + st.vehicle_w.max(0.0)) >= 4000.0,
        _ => false,
    }
}

/// Maximum per-pack SoC spread (percentage points) across CAN battery packs,
/// or 0 when fewer than 2 packs report a non-zero SoC.
fn pack_soc_spread(st: &crate::telemetry::State) -> u16 {
    let mut min_s = u16::MAX;
    let mut max_s = 0u16;
    let mut count = 0usize;
    for b in &st.can.batteries {
        if b.soc_percent > 0 {
            min_s = min_s.min(b.soc_percent);
            max_s = max_s.max(b.soc_percent);
            count += 1;
        }
    }
    if count >= 2 {
        max_s.saturating_sub(min_s)
    } else {
        0
    }
}

/// Emergency sleep SoC threshold (%): non-charging modes may immediately sleep
/// bypassing the global toggle cooldown; charging modes may wake immediately.
const EMERGENCY_SLEEP_SOC: f64 = 3.0;
const FULL_SOC_HARD: f64 = 99.9;
const FULL_SOC_TAPER_MIN: f64 = 99.3;
const FULL_TAPER_MAX_POWER_W: f64 = 250.0;
const FULL_TAPER_HOLD: Duration = Duration::from_secs(120);
const REARM_HYSTERESIS_PCT: f64 = 2.5;

/// Logical slot block identity for target-latching across contiguous 15-min
/// slots of the same intent/target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotBlockKey {
    IdleSleep,
    ChargeToFull,
    ChargeTarget(u8),
    DischargeTarget(u8),
    CoverHouse,
    Other,
}

impl SlotBlockKey {
    fn is_charging(self) -> bool {
        matches!(self, Self::ChargeToFull | Self::ChargeTarget(_))
    }
}

fn current_slot_block(
    cfg: &crate::config::PolicyConfig,
    now_i: i64,
    plan: Option<&crate::optimizer::Plan>,
) -> SlotBlockKey {
    use crate::optimizer::Intent;
    if let Some(slot) = schedule_slot(cfg, now_i) {
        return match slot {
            0x00 => SlotBlockKey::IdleSleep,
            100 => SlotBlockKey::ChargeToFull,
            1..=99 => SlotBlockKey::ChargeTarget(slot),
            101 => SlotBlockKey::CoverHouse,
            129..=255 => SlotBlockKey::DischargeTarget((256 - slot as u32) as u8),
            _ => SlotBlockKey::Other,
        };
    }
    match cfg.mode.as_str() {
        "idle" => SlotBlockKey::IdleSleep,
        "charge" => {
            if cfg.override_high >= 100 {
                SlotBlockKey::ChargeToFull
            } else {
                SlotBlockKey::ChargeTarget(cfg.override_high)
            }
        }
        "discharge" => SlotBlockKey::DischargeTarget(discharge_floor(cfg).round() as u8),
        "auto" if cfg.override_slots.is_empty() && cfg.override_default == 101 => {
            SlotBlockKey::CoverHouse
        }
        "optimize" => {
            let intent = plan
                .and_then(|p| {
                    p.slots
                        .iter()
                        .find(|s| s.start <= now_i && s.start + 900 > now_i)
                        .map(|s| s.intent)
                        .or(Some(p.now_intent))
                })
                .unwrap_or(Intent::Idle);
            match intent {
                Intent::Sleep | Intent::Idle => SlotBlockKey::IdleSleep,
                Intent::Charge => {
                    let max_soc = if cfg.optimizer.max_soc_percent > 0.0 {
                        cfg.optimizer.max_soc_percent
                    } else {
                        100.0
                    };
                    if max_soc >= 99.5 {
                        SlotBlockKey::ChargeToFull
                    } else {
                        SlotBlockKey::ChargeTarget(max_soc.round() as u8)
                    }
                }
                Intent::Discharge => {
                    SlotBlockKey::DischargeTarget(discharge_floor(cfg).round() as u8)
                }
                Intent::SelfUse => SlotBlockKey::CoverHouse,
                Intent::Hold => SlotBlockKey::Other,
            }
        }
        _ => SlotBlockKey::Other,
    }
}

/// Per-block target latch + `ChargeToFull` taper detector.
#[derive(Debug, Default)]
struct TargetLatch {
    /// Last non-idle active block. Preserved across `IdleSleep` so optimizer
    /// replans at 100% (`ChargeToFull -> IdleSleep -> ChargeToFull` on 0.33%
    /// voltage relaxation) never wipe an active latch.
    last_active_block: Option<SlotBlockKey>,
    latched: bool,
    taper_since: Option<Instant>,
    taper_completed: bool,
}

impl TargetLatch {
    fn step(
        &mut self,
        block: SlotBlockKey,
        soc_pct: f64,
        battery_power_w: f64,
        floor_pct: f64,
        is_sleeping: bool,
        now: Instant,
    ) -> (bool, Option<&'static str>) {
        if block == SlotBlockKey::IdleSleep {
            self.taper_since = None;
            return (false, None);
        }
        if self.last_active_block != Some(block) {
            self.last_active_block = Some(block);
            self.latched = false;
            self.taper_since = None;
            self.taper_completed = false;
        }
        match block {
            SlotBlockKey::ChargeToFull => {
                if soc_pct >= FULL_SOC_HARD {
                    self.latched = true;
                    self.taper_since = None;
                } else if !self.latched {
                    let in_taper = soc_pct >= FULL_SOC_TAPER_MIN
                        && battery_power_w <= FULL_TAPER_MAX_POWER_W
                        && !is_sleeping;
                    if in_taper {
                        let since = *self.taper_since.get_or_insert(now);
                        if now.saturating_duration_since(since) >= FULL_TAPER_HOLD {
                            self.latched = true;
                            self.taper_completed = true;
                        }
                    } else {
                        self.taper_since = None;
                    }
                } else if soc_pct <= FULL_SOC_HARD - REARM_HYSTERESIS_PCT {
                    self.latched = false;
                    self.taper_completed = false;
                    self.taper_since = None;
                }
                if self.latched {
                    let why = if self.taper_completed {
                        "full charge taper complete (latched)"
                    } else {
                        "charge target 100% reached (latched)"
                    };
                    (true, Some(why))
                } else {
                    (false, None)
                }
            }
            SlotBlockKey::ChargeTarget(n) => {
                let target = n as f64;
                if soc_pct >= target {
                    self.latched = true;
                } else if self.latched && soc_pct <= target - REARM_HYSTERESIS_PCT {
                    self.latched = false;
                }
                if self.latched {
                    (true, Some("charge target reached (latched)"))
                } else {
                    (false, None)
                }
            }
            SlotBlockKey::DischargeTarget(t) => {
                let target = (t as f64).max(floor_pct);
                if soc_pct <= target {
                    self.latched = true;
                } else if self.latched && soc_pct >= target + REARM_HYSTERESIS_PCT {
                    self.latched = false;
                }
                if self.latched {
                    (true, Some("discharge target reached (latched)"))
                } else {
                    (false, None)
                }
            }
            SlotBlockKey::IdleSleep | SlotBlockKey::CoverHouse | SlotBlockKey::Other => {
                (false, None)
            }
        }
    }
}

#[cfg(test)]
fn should_sleep(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    now_i: i64,
    plan: Option<&crate::optimizer::Plan>,
    setpoint_w: i32,
) -> bool {
    should_sleep_latched(cfg, st, now_i, plan, setpoint_w, false, SlotBlockKey::Other)
}

fn should_sleep_latched(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    now_i: i64,
    plan: Option<&crate::optimizer::Plan>,
    setpoint_w: i32,
    latched: bool,
    block_key: SlotBlockKey,
) -> bool {
    use crate::optimizer::Intent;
    if !cfg.sleep.enabled || cfg.mode == "auto" || setpoint_w != 0 {
        return false;
    }
    let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
    if !have_battery {
        return false;
    }
    // Never power off the inverters mid-slot during an active discharge or
    // cover-the-house slot while above the SoC floor/target — even if real-time
    // house load momentarily drops to 0 W (e.g. PV surplus or brief dip).
    // Sleep during discharge only when halted at the min-SoC floor or latched target.
    if !latched && is_active_discharge_slot(cfg, st, now_i, plan) {
        return false;
    }
    let slot_end = now_i - now_i.rem_euclid(900) + 900;
    let mut prewake = false;
    if slot_end - now_i <= cfg.sleep.prewake_secs as i64 {
        let same_latched_next =
            latched && current_slot_block(cfg, slot_end, plan) == block_key;
        if !same_latched_next {
            if let Some(s) = schedule_slot(cfg, slot_end) {
                prewake = match s {
                    0x00 | 0x80 | 102..=127 => false,
                    1..=100 => st.battery.soc_percent < s as f64,
                    101 => st.battery.soc_percent > discharge_floor(cfg),
                    _ => {
                        let target = (256 - s as u32) as f64;
                        st.battery.soc_percent > target && st.battery.soc_percent > discharge_floor(cfg)
                    }
                };
            } else if cfg.mode == "optimize" {
                if let Some(p) = plan {
                    prewake = p
                        .slots
                        .iter()
                        .find(|s| s.start >= slot_end)
                        .map(|n| match n.intent {
                            Intent::Charge => {
                                let max_soc = if cfg.optimizer.max_soc_percent > 0.0 {
                                    cfg.optimizer.max_soc_percent
                                } else {
                                    100.0
                                };
                                st.battery.soc_percent < max_soc
                            }
                            Intent::Hold => true,
                            Intent::SelfUse => n.power_w > 0.0,
                            Intent::Discharge => st.battery.soc_percent > discharge_floor(cfg),
                            Intent::Sleep | Intent::Idle => false,
                        })
                        .unwrap_or(false);
                }
            } else if cfg.mode == "charge" {
                prewake = st.battery.soc_percent < cfg.override_high as f64;
            }
        }
    }
    !prewake
}

fn override_setpoint(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    slot: u8,
) -> Option<(i32, String)> {
    let soc = st.battery.soc_percent;
    match slot {
        0x00 => Some((0, "schedule override: idle".into())),
        1..=100 => {
            let n = slot as f64;
            if soc < n {
                Some((eff_charge_limit_w(p), format!("schedule override: charge to {n:.0}% (soc {soc:.0}%)")))
            } else {
                Some((0, format!("schedule override: charge target {n:.0}% reached (soc {soc:.0}%)")))
            }
        }
        101 => {
            if soc > discharge_floor(p) {
                Some((
                    -eff_discharge_limit_w(p),
                    format!("schedule override: cover the house (soc {soc:.0}%)"),
                ))
            } else {
                Some((
                    0,
                    format!("schedule override: cover the house at floor (soc {soc:.0}%)"),
                ))
            }
        }
        102..=127 => None,
        _ => {
            let target = (256 - slot as u32) as f64;
            let dis_lim = eff_discharge_limit_w(p);
            if soc > target && soc > discharge_floor(p) {
                let w = if !p.optimizer.sell_from_battery && st.meter.available {
                    let house = st.grid.net_w - st.battery.power_w - ev_exclude_watts(p, st);
                    -((house.max(0.0).round() as i32).min(dis_lim))
                } else {
                    -dis_lim
                };
                Some((
                    w,
                    format!("schedule override: discharge to {target:.0}% (soc {soc:.0}%)"),
                ))
            } else {
                Some((0, format!("schedule override: discharge target {target:.0}% (soc {soc:.0}%)")))
            }
        }
    }
}

/// Absolute-minimum defence: at/below `absolute_min_percent` the battery
/// must not lose another watt, whatever the mode or plan produced. The
/// bleed is not register-controllable, so the only way to stop the drain
/// is a hold setpoint that buys it from the grid — any non-charging
/// setpoint is therefore raised to +bleed (measured EMA, config override,
/// or a conservative 200 W while unmeasured). Called for every mode
/// except "auto" (hands off); the watchdog wins before this is reached.
fn defend_absolute_min(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    bleed_ema: f64,
    w: i32,
    reason: String,
) -> (i32, String) {
    let floor = p.absolute_min_percent;
    let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
    if floor <= 0.0 || !have_battery || st.battery.soc_percent > floor || w > 0 {
        return (w, reason);
    }
    let bleed = if p.optimizer.self_consumption_w > 0.0 {
        p.optimizer.self_consumption_w
    } else {
        bleed_ema
    };
    let hold = (if bleed > 0.0 { bleed.ceil() as i32 } else { 200 }).max(50);
    (
        hold,
        format!(
            "absolute-min defence: soc={:.1}% <= {floor:.0}%, hold +{hold}W (was: {reason})",
            st.battery.soc_percent
        ),
    )
}

/// One-sentence, plain-language explanation of what the battery is doing and
/// why. The web UI shows this; the technical `reason` string stays available
/// for the logs, MQTT and the UI's advanced view. `opt_now` is the optimize
/// plan's current-slot intent and price (None in the other modes).
fn plain_summary(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    setpoint_w: i32,
    reason: &str,
    opt_now: Option<(crate::optimizer::Intent, f64)>,
) -> String {
    use crate::optimizer::Intent;
    let soc = st.battery.soc_percent;
    let power = |w: i32| {
        let a = (w.abs() as f64) / 1000.0;
        if w.abs() >= 1000 {
            format!("{a:.1} kW")
        } else {
            format!("{} W", w.abs())
        }
    };
    let cur = if st.prices.currency.is_empty() {
        "EUR"
    } else {
        st.prices.currency.as_str()
    };
    let price_note = |p: f64| {
        if p > 0.0 {
            format!(" ({p:.2} {cur}/kWh)")
        } else {
            String::new()
        }
    };

    if reason.starts_with("watchdog") {
        return "Safety stop: no fresh data from the battery, so its power is held at 0.".into();
    }
    if reason.starts_with("sleep:") {
        return "Sleeping: the inverters are switched off, so the battery loses no energy at all. It wakes for the next planned slot.".into();
    }
    if reason.starts_with("absolute-min defence") {
        return format!(
            "The battery is at its protected minimum ({soc:.0}%). It is held there with {} from the grid so it cannot drain any further.",
            power(setpoint_w)
        );
    }
    if let Some(rest) = reason.strip_prefix("schedule override: ") {
        if rest == "idle" {
            return "Your schedule says: keep the battery idle in this quarter-hour.".into();
        }
        if let Some(n) = rest.strip_prefix("charge to ").and_then(|r| r.split('%').next()) {
            return if setpoint_w > 0 {
                format!("Your schedule says: charge the battery to {n}% (now at {soc:.0}%), charging at {}.", power(setpoint_w))
            } else {
                format!("Your schedule's charge target ({n}%) is already reached — the battery rests.")
            };
        }
        if let Some(n) = rest.strip_prefix("discharge to ").and_then(|r| r.split('%').next()) {
            return if setpoint_w < 0 {
                format!("Your schedule says: use stored energy until the battery reaches {n}% (now at {soc:.0}%).")
            } else {
                format!("Your schedule's discharge target ({n}%) is already reached — the battery rests.")
            };
        }
        if rest.starts_with("charge target") || rest.starts_with("discharge target") {
            return "Your schedule's target for this quarter-hour is already reached — the battery rests.".into();
        }
    }
    match cfg.mode.as_str() {
        "auto" => "Auto mode: this software is not steering the battery; it follows its own built-in behaviour.".into(),
        "idle" => "Idle: the battery is held at 0 W — neither charging nor discharging.".into(),
        "charge" => {
            if setpoint_w > 0 {
                format!("Charging at {} (manual mode) until the battery reaches {}%.", power(setpoint_w), cfg.override_high)
            } else {
                format!("Charge target ({}%) reached — the battery rests.", cfg.override_high)
            }
        }
        "discharge" => {
            if setpoint_w < 0 {
                format!("Discharging at {} (manual mode) down to the {}% reserve.", power(setpoint_w), cfg.reserve_percent)
            } else {
                format!("The battery is at its {}% reserve — discharging is paused.", cfg.reserve_percent.max(cfg.absolute_min_percent))
            }
        }
        "optimize" => match opt_now {
            Some((Intent::Charge, p)) => {
                if setpoint_w > 0 {
                    format!("Cost optimizer: charging at {} — electricity is cheap right now{}.", power(setpoint_w), price_note(p))
                } else {
                    "Cost optimizer: the battery is full enough for now — resting this quarter-hour.".into()
                }
            }
            Some((Intent::Discharge, p)) => {
                if setpoint_w < 0 {
                    format!("Cost optimizer: powering the home from the battery — electricity is expensive right now{}.", price_note(p))
                } else {
                    format!("Cost optimizer: discharging is planned, but paused — the battery is at its {}% floor.", cfg.reserve_percent.max(cfg.absolute_min_percent))
                }
            }
            Some((Intent::Hold, _)) => {
                "Cost optimizer: buying the battery's small standby drain from the grid — cheaper than letting it drain and recharging later.".into()
            }
            Some((Intent::SelfUse, _)) => {
                "Cost optimizer: no slot worth charging or discharging in right now; the battery rests.".into()
            }
            _ => "Cost optimizer: the battery rests this quarter-hour; charging and discharging are planned for when prices are better.".into(),
        },
        _ => reason.to_string(),
    }
}


/// The cached plan's action for the current slot, with the reserve clamp
/// applied fresh every tick (SOC may have crossed the floor since the plan
/// was computed).
fn current_action(
    plan: &crate::optimizer::Plan,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> (i32, String) {
    let now = crate::telemetry::now_unix() as i64;
    let cur = plan
        .slots
        .iter()
        .find(|s| s.start <= now && s.start + 900 > now);
    let (w, intent) = match cur {
        Some(s) => (s.power_w as i32, s.intent),
        None => (plan.now_power_w, plan.now_intent),
    };
    let mut w = follow_house(intent, w, policy, st);
    if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
        w = 0;
    }
    if w > 0 && intent == crate::optimizer::Intent::Charge {
        let max_soc = if policy.optimizer.max_soc_percent > 0.0 {
            policy.optimizer.max_soc_percent
        } else {
            100.0
        };
        if st.battery.soc_percent >= max_soc {
            w = 0;
        }
    }
    (w, plan.reason.clone())
}

/// Execute the current slot against what the house does now, not only the
/// forecast the plan was built on (house = grid.net_w - battery.power_w, as
/// in the `selfuse` override):
///   * Discharge with selling off: cover the house, up to the discharge
///     limit. A fixed setpoint exports when the house draws less than
///     forecast, which `sell_from_battery = false` forbids, and imports when
///     it draws more. Not capped at the planned power: capping delivers
///     min(actual, forecast), less than the plan on a spiky load, and the
///     next replan sees the real SOC anyway.
///   * SelfUse: store the measured PV surplus, up to the charge limit and
///     below `max_soc_percent`. Never discharges and never imports: when the
///     sun falls short of the forecast, the slot stores less than planned
///     rather than buying the rest (a planned grid top-up is a Charge). With
///     `pv_routing` on, a SelfUse slot planned at 0 W is a planned PV export
///     and keeps 0 W.
/// Other intents keep the planned setpoint.
#[allow(clippy::doc_lazy_continuation)]
fn follow_house(
    intent: crate::optimizer::Intent,
    w: i32,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> i32 {
    use crate::optimizer::Intent;
    let raw_balance = st.grid.net_w - st.battery.power_w;
    let house = raw_balance - ev_exclude_watts(policy, st);
    match intent {
        Intent::Discharge if w < 0 && !policy.optimizer.sell_from_battery => {
            -((house.max(0.0).round() as i32).min(eff_discharge_limit_w(policy)))
        }
        Intent::SelfUse if w <= 0 && policy.optimizer.pv_routing => 0,
        Intent::SelfUse => {
            if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
                return 0;
            }
            let surplus = (-raw_balance).max(0.0).round() as i32;
            surplus.min(eff_charge_limit_w(policy))
        }
        _ => w,
    }
}

/// Run the cost-aware optimizer and return (setpoint W, reason, plan).
pub fn compute_optimized(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> (i32, String, crate::optimizer::Plan) {
    compute_optimized_with_load(policy, st, None, None, &PlannerContext::default())
}

/// Like `compute_optimized` but with optional learned inputs for the DP
/// planner: a house-load forecast and a PV forecast calibration (greedy
/// ignores both — it uses the current load and the raw PV forecast).
pub fn compute_optimized_with_load(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    ctx: &PlannerContext,
) -> (i32, String, crate::optimizer::Plan) {
    compute_plan(policy, st, forecast, solar_cal, None, ctx)
}

/// Compute a plan for a specific planner ("greedy" | "dp"), ignoring the one in
/// config. Used by the Plan page preview so the user can see what each model
/// would do *before* applying it. Returns None when no plan can be built.
/// `forecast`/`solar_cal` are the learned inputs the live engine would use.
pub fn preview_plan_with_inputs(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    planner: &str,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    ctx: &PlannerContext,
) -> Option<crate::optimizer::Plan> {
    let (_, _reason, plan) = compute_plan(policy, st, forecast, solar_cal, Some(planner), ctx);
    if plan.slots.is_empty() {
        return None;
    }
    Some(plan)
}

fn compute_plan(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    planner_override: Option<&str>,
    ctx: &PlannerContext,
) -> (i32, String, crate::optimizer::Plan) {
    let o = &policy.optimizer;
    let planner = planner_override.unwrap_or(o.planner.as_str());
    let now = crate::telemetry::now_unix() as i64;
    // A balancing window raises the cap to 100% so the BMS balances at the
    // top; the phantom-charge fix keeps the unreachable last percent from
    // gluing a token charge onto the current slot.
    let (balancing, _) =
        full_charge_window(o.full_charge_interval_days, o.full_charge_last, now, st.battery.soc_percent);
    // The planner reasons over the price the house actually pays to import a
    // kWh (spot + tariff + VAT) when the tariff model is enabled; otherwise
    // this is the raw spot. Export pricing is handled where sales are planned.
    // An hourly grid tariff (e.g. from Energi Data Service) applies by local
    // hour when configured.
    let prices: Vec<(i64, f64)> = st
        .prices
        .next_slots
        .iter()
        .map(|s| (s.start as i64, o.tariff.import_price_at(s.eur_kwh, Some(local_hour(s.start as i64)))))
        .collect();
    // Import/export triples for the DP planner.
    let price_triples: Vec<(i64, f64, f64)> = st
        .prices
        .next_slots
        .iter()
        .map(|s| {
            (
                s.start as i64,
                o.tariff.import_price_at(s.eur_kwh, Some(local_hour(s.start as i64))),
                o.tariff.export_price(s.eur_kwh),
            )
        })
        .collect();
    let pv_raw: Vec<(i64, f64)> = st
        .solar
        .next_hours
        .iter()
        .map(|s| {
            let demo = std::env::var("EMALDO_DEV_PV_AT").ok().and_then(|v| v.parse::<i64>().ok());
            let w = match demo {
                Some(t) if (s.start as i64 - t).abs() < 450 => 6000.0,
                Some(_) => 0.0,
                None => s.power_w,
            };
            (s.start as i64, w)
        })
        .collect();
    // Learned correction of the raw physics forecast, when available.
    let pv: Vec<(i64, f64)> = pv_raw
        .iter()
        .map(|&(t, w)| (t, solar_cal.map(|c| c.apply(t, w)).unwrap_or(w)))
        .collect();
    let load_w = if st.load.net_w > 0.0 {
        st.load.net_w
    } else if st.meter.available {
        st.meter.import_w
    } else {
        0.0
    };
    let capacity_wh = if o.capacity_wh > 0.0 {
        o.capacity_wh
    } else if st.battery.capacity_wh > 0.0 {
        st.battery.capacity_wh
    } else {
        15000.0
    };
    let forced_idle: Vec<i64> = prices
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| schedule_slot(policy, *s) == Some(0x00))
        .collect();
    let floor_percent = policy
        .reserve_percent
        .max(policy.absolute_min_percent - o.reserve_margin_percent);
    let max_soc_percent = if balancing { 100.0 } else { o.max_soc_percent };
    let charge_limit_w = eff_charge_limit_w(policy) as f64;
    let discharge_limit_w = eff_discharge_limit_w(policy) as f64;
    let self_consumption_w = if o.self_consumption_w > 0.0 {
        o.self_consumption_w
    } else {
        st.policy.self_consumption_w
    };
    let estimated_from = st
        .prices
        .next_slots
        .iter()
        .find(|s| s.estimated)
        .map(|s| s.start as i64);

    // Only trust a forecast that actually learned something from the
    // history; otherwise both planners fall back to the current load.
    let load_series: Vec<(i64, f64)> = match forecast {
        Some(f) if f.learned => prices.iter().map(|(s, _)| (*s, f.at(*s))).collect(),
        _ => Vec::new(),
    };

    // DP planner when selected; any failure falls back to greedy, which is
    // always safe to run.
    //
    // External planners (third-party models registered behind a cargo feature,
    // see `planners.rs` and docs/PLANNER_PLUGINS.md): if the configured id is
    // registered but not one of the built-ins, dispatch through the contract.
    // The built-ins keep their inline paths below so behaviour is unchanged.
    if !planner.eq_ignore_ascii_case("greedy")
        && !planner.eq_ignore_ascii_case("dp")
        && (crate::planners::is_registered(planner) || crate::planners::is_sidecar(planner))
    {
        let load_series: Vec<(i64, f64)> = match forecast {
            Some(f) if f.learned => prices.iter().map(|(s, _)| (*s, f.at(*s))).collect(),
            _ => Vec::new(),
        };
        let ev_slots: Vec<i64> = if o.ev_no_discharge && st.vehicle_w > 500.0 {
            vec![now - now.rem_euclid(900)]
        } else {
            Vec::new()
        };
        let pin = lce_planner_api::PlannerInput {
            prices: price_triples.clone(),
            pv: pv.clone(),
            load: load_series,
            load_now_w: load_w,
            soc: st.battery.soc_percent,
            capacity_wh,
            reserve_percent: floor_percent,
            reserve_margin_percent: o.reserve_margin_percent,
            max_soc_percent,
            charge_limit_w,
            discharge_limit_w,
            round_trip_eff: o.round_trip_eff,
            min_spread: o.min_spread_eur_kwh,
            wear_eur_per_kwh: o.wear_eur_per_kwh,
            self_consumption_w,
            sell_from_battery: o.sell_from_battery,
            // Filled from policy.optimizer.pv_routing once the host has the
            // switch (follow-house change); until then PV surplus is stored.
            pv_routing: false,
            forced_idle: forced_idle.clone(),
            ev_slots,
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled { policy.sleep.min_slots } else { 0 },
            history: ctx.history_dir.as_deref().map(planner_history).unwrap_or_default(),
            estimated_from,
            pv_raw: pv_raw.clone(),
            site: ctx.site.clone(),
            state_dir: ctx.history_dir.as_deref().and_then(|d| planner_state_dir(d, planner)),
        };
        let (plan, used) = crate::planners::run(planner, &pin);
        if !plan.slots.is_empty() {
            let mut w = plan.now_power_w;
            if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
                w = 0;
            }
            let reason = format!("[{}] {}", used, plan.reason);
            return (w, reason, plan);
        }
        // Empty result → fall through to greedy below.
    }
    if planner.eq_ignore_ascii_case("dp") {
        // The car's charge draw is only known live, so only the current slot
        // is marked when it is drawing a meaningful EV load.
        let ev_slots: Vec<i64> = if o.ev_no_discharge && st.vehicle_w > 500.0 {
            vec![now - now.rem_euclid(900)]
        } else {
            Vec::new()
        };
        let dp_in = crate::dp::Inputs {
            prices: &price_triples,
            pv: &pv,
            load: &load_series,
            load_w,
            soc: st.battery.soc_percent,
            capacity_wh,
            reserve_percent: floor_percent,
            reserve_margin_percent: o.reserve_margin_percent,
            max_soc_percent,
            charge_limit_w,
            discharge_limit_w,
            round_trip_eff: o.round_trip_eff,
            min_spread: o.min_spread_eur_kwh,
            wear_eur_per_kwh: o.wear_eur_per_kwh,
            self_consumption_w,
            forced_idle: &forced_idle,
            ev_slots: &ev_slots,
            sell_from_battery: o.sell_from_battery,
            estimated_from,
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled { policy.sleep.min_slots } else { 0 },
        };
        if let Some(plan) = crate::dp::plan(&dp_in) {
            let mut w = plan.now_power_w;
            if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
                w = 0;
            }
            return (w, plan.reason.clone(), plan);
        }
    }

    let inputs = crate::optimizer::Inputs {
        prices: &prices,
        pv: &pv,
        load: &load_series,
        load_w,
        soc: st.battery.soc_percent,
        capacity_wh,        // The planner's floor (reserve + margin) must never sit below the
        // defended absolute minimum, or the plan would schedule discharges
        // the per-tick defence then refuses.
        reserve_percent: policy
            .reserve_percent
            .max(policy.absolute_min_percent - o.reserve_margin_percent),
        reserve_margin_percent: o.reserve_margin_percent,
        max_soc_percent: if balancing { 100.0 } else { o.max_soc_percent },
        charge_limit_w,
        discharge_limit_w,
        round_trip_eff: o.round_trip_eff,
        min_spread: o.min_spread_eur_kwh,
        self_consumption_w: if o.self_consumption_w > 0.0 {
            o.self_consumption_w
        } else {
            st.policy.self_consumption_w
        },
        // Schedule slots forced to idle are hard constraints: the planner
        // must not spend energy there (charge-to/discharge-to overrides
        // are enforced live per tick instead — they depend on the SOC at
        // the time, which the plan cannot know).
        forced_idle: &forced_idle,
        estimated_from: st
            .prices
            .next_slots
            .iter()
            .find(|s| s.estimated)
            .map(|s| s.start as i64),
        sell_from_battery: o.sell_from_battery,
        sleep_min_slots: if policy.sleep.enabled { policy.sleep.min_slots } else { 0 },
        now,
        slot_secs: 900,
    };
    let plan = crate::optimizer::plan(&inputs);
    let mut w = plan.now_power_w;
    // Reserve clamp always wins.
    if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
        w = 0;
    }
    (w, plan.reason.clone(), plan)
}

/// Map an override slot code to the action string for `compute_setpoint`.
/// Shared by the table lookup and the `override_default` fallback so both
/// interpret 0x00 / 1..=100 / 101 / 129..=255 identically.
fn action_for_slot(p: &crate::config::PolicyConfig, slot: u8, soc: f64) -> String {
    match slot {
        0x80 => p.mode.clone(), // no override: keep the static mode
        0x00 => "idle".into(),
        1..=100 => if soc < slot as f64 { "charge" } else { "idle" }.into(),
        101 => "selfuse".into(),
        102..=127 => p.mode.clone(), // invalid per spec
        _ => {
            let target = 256 - slot as u32;
            if soc > target as f64 { "discharge" } else { "idle" }.into()
        }
    }
}

/// Compute the desired battery power setpoint in watts (+ = charge).
/// Returns (setpoint, human-readable reason).
pub fn compute_setpoint(p: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> (i32, String) {
    let soc = st.battery.soc_percent;

    // Resolve the effective action: override slot beats the static mode.
    let mut action = p.mode.clone();
    let mut slot_note = String::new();
    if !p.override_slots.is_empty() {
        let (h, m) = local_hour_min();
        let idx = ((h * 60 + m) / 15) as usize;
        if idx < p.override_slots.len() {
            let slot = p.override_slots[idx];
            slot_note = format!(" slot[{idx}]={slot:#04x};");
            match slot {
                // 0x80 = "no override". In auto mode this falls back to the
                // configured override_default (idle or cover-the-house);
                // otherwise the static mode decides.
                0x80 => {
                    if p.mode == "auto" && p.override_default != 0x80 {
                        action = action_for_slot(p, p.override_default, soc);
                    }
                }
                0x00 => action = "idle".into(),
                1..=100 => {
                    action = if soc < slot as f64 { "charge".into() } else { "idle".into() };
                }
                // 101 = "cover the house" (local extension, outside the
                // vendor's 1..=100/129..=255 space): discharge what the
                // house imports, store a PV export — grid net toward 0.
                101 => action = "selfuse".into(),
                102..=127 => {} // invalid per spec: keep mode
                _ => {
                    let target = 256 - slot as u32;
                    action = if soc > target as f64 { "discharge".into() } else { "idle".into() };
                }
            }
        }
    } else if p.mode == "auto" && p.override_default != 0x80 {
        // Empty table in auto: the configured default (e.g. cover the house)
        // instead of idling. This is what lets a controller hand back to
        // "cover the house" without a daily 96-slot table.
        action = action_for_slot(p, p.override_default, soc);
    }

    let chg_lim = eff_charge_limit_w(p);
    let dis_lim = eff_discharge_limit_w(p);
    let mut w: i32 = match action.as_str() {
        "charge" => {
            if soc >= p.override_high as f64 {
                0
            } else {
                chg_lim
            }
        }
        "discharge" => {
            if soc <= discharge_floor(p) {
                0
            } else if !p.optimizer.sell_from_battery && st.meter.available {
                let house = st.grid.net_w - st.battery.power_w - ev_exclude_watts(p, st);
                -((house.max(0.0).round() as i32).min(dis_lim))
            } else {
                -dis_lim
            }
        }
        "selfuse" => {
            // Cover only the house's own demand. grid.net_w already includes
            // the battery's current power, so subtracting battery.power_w
            // gives the house load independent of what the battery is doing —
            // otherwise the setpoint feeds back on itself and oscillates
            // (swinging between −limit and 0, or sitting near half).
            //   house = grid.net_w − battery.power_w   (+ = import)
            // To reach 0 W at the grid the battery must supply `house`:
            //   battery_power = −house = battery.power_w − grid.net_w
            let raw_balance = st.grid.net_w - st.battery.power_w;
            let house = if raw_balance > 0.0 {
                (raw_balance - ev_exclude_watts(p, st)).max(0.0)
            } else {
                raw_balance
            };
            let want = -house.round() as i32;
            want.clamp(-dis_lim, chg_lim)
        }
        "idle" => 0,
        _ => 0, // auto handled by caller
    };

    // Reserve clamp applies to any discharge.
    if w < 0 && soc <= discharge_floor(p) {
        w = 0;
    }
    // The high-SOC clamp applies to any charging action.
    if w > 0 && soc >= p.override_high as f64 {
        w = 0;
    }
    // Basic anti-reflux: exporting more than grid_limit while discharging
    // -> reduce discharge by the excess.
    if w < 0 && p.grid_limit_w > 0 {
        let export = st.grid.export_w;
        if export > p.grid_limit_w as f64 {
            let excess = (export - p.grid_limit_w as f64) as i32;
            w = (w + excess).min(0);
        }
    }
    (w, format!("mode={action};{slot_note} soc={soc:.1}%"))
}

fn local_hour_min() -> (u32, u32) {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour as u32, tm.tm_min as u32)
    }
}

/// Local hour (0..23) of a UNIX timestamp, for hourly grid tariffs.
fn local_hour(ts: i64) -> usize {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour.clamp(0, 23) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PolicyConfig;
    use crate::telemetry::State;

    fn cfg_with(mode: &str) -> PolicyConfig {
        PolicyConfig {
            mode: mode.into(),
            charge_limit_w: 2000,
            discharge_limit_w: 1500,
            reserve_percent: 20.0,
            ..Default::default()
        }
    }

    fn state_with_soc(soc: f64) -> State {
        let mut s = State::default();
        s.battery.soc_percent = soc;
        s
    }

    #[test]
    fn planner_history_and_state_dir_come_from_the_history_dir() {
        let dir = std::env::temp_dir().join(format!("lce-planner-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let t = now - now.rem_euclid(300);
        std::fs::write(
            dir.join("history.jsonl"),
            format!(
                "{{\"t\":{},\"soc\":55.0,\"bat\":-300.0,\"grid\":100.0,\"pv\":0.0,\"load\":400.0,\"price\":0.2}}\n",
                t
            ),
        )
        .unwrap();
        let h = planner_history(&dir);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].load, 400.0);
        let sd = planner_state_dir(&dir, "http://127.0.0.1:8099").unwrap();
        assert!(sd.ends_with("http___127_0_0_1_8099"), "{sd}");
        assert!(std::path::Path::new(&sd).is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn site_is_only_offered_with_pv_configured() {
        let mut s = crate::config::SolarConfig { enabled: false, ..Default::default() };
        assert!(site_of(&s).is_none());
        s.enabled = true;
        let site = site_of(&s).unwrap();
        assert_eq!(site.latitude, s.latitude);
        assert_eq!(site.pv_strings.len(), s.strings.iter().filter(|x| x.kwp() > 0.0).count());
    }

    #[test]
    fn plain_summary_translates_the_reason() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        let s = state_with_battery(50.0);
        // optimize intents
        let sum = plain_summary(&c, &s, 2000, "optimize: soc=50% ...", Some((Intent::Charge, 0.05)));
        assert!(sum.contains("charging") && sum.contains("cheap") && sum.contains("0.05"), "{sum}");
        let sum = plain_summary(&c, &s, -1500, "optimize: ...", Some((Intent::Discharge, 0.42)));
        assert!(sum.contains("expensive") && sum.contains("0.42"), "{sum}");
        let sum = plain_summary(&c, &s, 200, "optimize: ...", Some((Intent::Hold, 0.10)));
        assert!(sum.contains("standby drain"), "{sum}");
        // discharge planned but clamped at the floor
        let sum = plain_summary(&c, &s, 0, "optimize: ...", Some((Intent::Discharge, 0.42)));
        assert!(sum.contains("paused"), "{sum}");
        // schedule override beats the mode
        let sum = plain_summary(&c, &s, 2000, "schedule override: charge to 80% (soc 50%)", None);
        assert!(sum.contains("schedule") && sum.contains("80%"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "schedule override: idle", None);
        assert!(sum.contains("idle"), "{sum}");
        // absolute-min defence and watchdog
        let sum = plain_summary(&c, &s, 200, "absolute-min defence: soc=19.0% <= 20%, hold +200W (was: idle)", None);
        assert!(sum.contains("protected minimum"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "watchdog: stale telemetry", None);
        assert!(sum.contains("Safety stop"), "{sum}");
        // plain modes
        c.mode = "auto".into();
        assert!(plain_summary(&c, &s, 0, "mode=auto; soc=50.0%", None).contains("not steering"));
        c.mode = "idle".into();
        assert!(plain_summary(&c, &s, 0, "mode=idle; soc=50.0%", None).contains("neither charging nor discharging"));
        c.mode = "charge".into();
        assert!(plain_summary(&c, &s, 2000, "mode=charge; soc=50.0%", None).contains("72%"));
    }

    #[test]
    fn modes() {
        assert_eq!(compute_setpoint(&cfg_with("idle"), &state_with_soc(50.0)).0, 0);
        assert_eq!(compute_setpoint(&cfg_with("charge"), &state_with_soc(50.0)).0, 2000);
        assert_eq!(compute_setpoint(&cfg_with("discharge"), &state_with_soc(50.0)).0, -1500);
    }

    #[test]
    fn reserve_and_high_clamps() {
        assert_eq!(compute_setpoint(&cfg_with("discharge"), &state_with_soc(15.0)).0, 0);
        assert_eq!(compute_setpoint(&cfg_with("charge"), &state_with_soc(80.0)).0, 0); // high=72
    }

    #[test]
    fn override_slots() {
        let mut c = cfg_with("auto");
        c.override_slots = vec![0x80; 96];
        // force slot 0 by testing the slot logic via a full-day table:
        c.override_slots[0] = 60; // charge when soc < 60
        // slot index depends on local time; test all slots instead:
        c.override_slots = vec![60; 96];
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, 2000);
        assert_eq!(compute_setpoint(&c, &state_with_soc(70.0)).0, 0);
        c.override_slots = vec![(256u16 - 30) as u8; 96]; // discharge when soc > 30
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, -1500);
        assert_eq!(compute_setpoint(&c, &state_with_soc(25.0)).0, 0);
        c.override_slots = vec![0x00; 96]; // idle
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, 0);
    }

    #[test]
    fn anti_reflux() {
        let mut c = cfg_with("discharge");
        c.grid_limit_w = 500;
        let mut s = state_with_soc(50.0);
        s.grid.export_w = 1200.0;
        // excess 700 reduces discharge 1500 -> 800
        assert_eq!(compute_setpoint(&c, &s).0, -800);
        s.grid.export_w = 200.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1500);
    }

    fn state_with_battery(soc: f64) -> State {
        let mut s = state_with_soc(soc);
        s.battery.modules = 3;
        s.battery.capacity_wh = 15000.0;
        s
    }

    #[test]
    fn absolute_min_defends_with_hold() {
        let c = cfg_with("idle"); // absolute_min defaults to 10
        // Below the floor an idle setpoint becomes a hold at the measured bleed.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(8.0), 170.0, 0, "idle".into());
        assert_eq!(w, 170);
        assert!(r.contains("absolute-min defence"), "{r}");
        // A discharge setpoint is raised too (clamp zeroes it, defence holds).
        let (w, _) = defend_absolute_min(&c, &state_with_battery(8.0), 170.0, -1500, "discharge".into());
        assert_eq!(w, 170);
        // Between absolute min (10) and the reserve (15) only the reserve
        // applies: no defence hold.
        assert_eq!(defend_absolute_min(&c, &state_with_battery(12.0), 170.0, 0, "idle".into()).0, 0);
        // Bleed not yet measured: conservative fallback.
        assert_eq!(defend_absolute_min(&c, &state_with_battery(8.0), 0.0, 0, "idle".into()).0, 200);
        // Config override beats the EMA.
        let mut c2 = cfg_with("idle");
        c2.optimizer.self_consumption_w = 250.0;
        assert_eq!(defend_absolute_min(&c2, &state_with_battery(8.0), 170.0, 0, "idle".into()).0, 250);
    }

    #[test]
    fn absolute_min_leaves_charge_and_above_floor_alone() {
        let c = cfg_with("idle");
        // Charging setpoints pass through untouched.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(8.0), 170.0, 3000, "charge".into());
        assert_eq!((w, r.as_str()), (3000, "charge"));
        // Above the floor nothing changes.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(50.0), 170.0, 0, "idle".into());
        assert_eq!((w, r.as_str()), (0, "idle"));
        // No battery data: never invent a hold.
        let (w, _) = defend_absolute_min(&c, &state_with_soc(0.0), 170.0, 0, "idle".into());
        assert_eq!(w, 0);
        // Floor 0 disables the defence.
        let mut c3 = cfg_with("idle");
        c3.absolute_min_percent = 0.0;
        assert_eq!(defend_absolute_min(&c3, &state_with_battery(0.0), 170.0, 0, "idle".into()).0, 0);
    }

    #[test]
    fn discharge_floor_is_the_higher_of_reserve_and_absolute_min() {
        let mut c = cfg_with("discharge");
        c.reserve_percent = 5.0; // absolute_min stays 10 -> floor 10
        assert_eq!(compute_setpoint(&c, &state_with_soc(8.0)).0, 0);
        assert_eq!(compute_setpoint(&c, &state_with_soc(15.0)).0, -1500);
        c.reserve_percent = 20.0; // reserve above absolute_min still wins
        assert_eq!(compute_setpoint(&c, &state_with_soc(15.0)).0, 0);
    }

    #[test]
    fn schedule_slot_lookup() {
        let p = |slots: Vec<u8>| {
            let mut c = cfg_with("optimize");
            c.override_slots = slots;
            c
        };
        assert_eq!(schedule_slot(&p(vec![]), 1_000_000), None);
        assert_eq!(schedule_slot(&p(vec![0x80; 96]), 1_000_000), None);
        // All-idle table matches at any time of day.
        assert_eq!(schedule_slot(&p(vec![0x00; 96]), 1_000_000), Some(0x00));
        assert_eq!(schedule_slot(&p(vec![60u8; 96]), 1_000_000), Some(60));
    }

    #[test]
    fn one_shot_override_expires() {
        let mut c = cfg_with("optimize");
        c.override_slots = vec![60u8; 96];
        c.override_until = 2_000_000;
        // Before the deadline the table applies ...
        assert_eq!(schedule_slot(&c, 1_999_999), Some(60));
        // ... at and after it the table is inert ...
        assert_eq!(schedule_slot(&c, 2_000_000), None);
        assert_eq!(schedule_slot(&c, 3_000_000), None);
        // ... unless it is marked repeating, which ignores the deadline.
        c.override_repeat = true;
        assert_eq!(schedule_slot(&c, 3_000_000), Some(60));
    }

    #[test]
    fn full_charge_window_cycle() {
        let day = 86_400i64;
        // Disabled: never active, never stamps.
        assert_eq!(full_charge_window(0, 0, 1_000_000, 50.0), (false, false));
        // First ever tick: stamp "now" so counting starts, no balancing yet.
        assert_eq!(full_charge_window(14, 0, 1_000_000, 50.0), (false, true));
        let last = 1_000_000;
        // Before the interval is over: idle.
        assert_eq!(full_charge_window(14, last, last + 13 * day, 50.0), (false, false));
        // Window open: active, no stamp.
        assert_eq!(full_charge_window(14, last, last + 14 * day, 96.0), (true, false));
        assert_eq!(full_charge_window(14, last, last + 14 * day + day - 1, 96.0), (true, false));
        // Target reached inside the window: close and stamp.
        assert_eq!(full_charge_window(14, last, last + 14 * day + 3600, 99.0), (false, true));
        // 24 h over without reaching the target: close and stamp anyway.
        assert_eq!(full_charge_window(14, last, last + 15 * day, 97.5), (false, true));
        // After the stamp the cycle restarts from the new last.
        assert_eq!(full_charge_window(14, last + 15 * day, last + 15 * day + day, 96.0), (false, false));
    }

    #[test]
    fn selfuse_slot_covers_the_house() {
        let mut c = cfg_with("auto");
        c.override_slots = vec![101u8; 96];
        let mut s = state_with_soc(50.0);
        // Importing: discharge what the house draws.
        s.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &s).0, -800);
        // Exporting (PV surplus): store it.
        s.grid.net_w = -600.0;
        assert_eq!(compute_setpoint(&c, &s).0, 600);
        // Clamped by the discharge limit ...
        s.grid.net_w = 5000.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1500);
        // ... by the reserve ...
        let mut low = state_with_soc(15.0);
        low.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &low).0, 0);
        // ... and by the high-SOC clamp (default override_high = 72).
        let mut full = state_with_soc(80.0);
        full.grid.net_w = -600.0;
        assert_eq!(compute_setpoint(&c, &full).0, 0);
        // 102 stays invalid per spec: the mode (auto) is kept, w = 0 here.
        c.override_slots = vec![102u8; 96];
        let mut s2 = state_with_soc(50.0);
        s2.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &s2).0, 0);
    }

    #[test]
    fn follow_house_discharge_covers_the_house_only() {
        use crate::optimizer::Intent;
        let c = cfg_with("optimize"); // selling off by default
        let mut s = state_with_soc(60.0);
        // Planned -1200 W, the house draws 400 W (battery idle): cover 400.
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -400);
        // Already discharging 400 W, grid at 0: stays at -400 (no feedback).
        s.grid.net_w = 0.0;
        s.battery.power_w = -400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -400);
        // The house draws more than planned: covered, up to the limit (1500).
        s.grid.net_w = 1400.0;
        s.battery.power_w = 0.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -1400);
        s.grid.net_w = 2500.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -1500);
        // PV covers the house: nothing to discharge.
        s.grid.net_w = -300.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), 0);
        // Selling on: the planned setpoint stands.
        let mut sell = cfg_with("optimize");
        sell.optimizer.sell_from_battery = true;
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &sell, &s), -1200);
    }

    #[test]
    fn follow_house_selfuse_stores_the_measured_surplus() {
        use crate::optimizer::Intent;
        let c = cfg_with("optimize"); // charge limit 2000
        let mut s = state_with_soc(60.0);
        // Exporting 900 W with the battery idle: store it, even at 0 W planned.
        s.grid.net_w = -900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 900);
        // Already storing 900 W, grid at 0: stays (no feedback).
        s.grid.net_w = 0.0;
        s.battery.power_w = 900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 900);
        // Less sun than planned: store what there is, never import the rest.
        assert_eq!(follow_house(Intent::SelfUse, 1500, &c, &s), 900);
        // More sun than the charge limit: capped.
        s.grid.net_w = -3000.0;
        s.battery.power_w = 0.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 2000);
        // Importing: SelfUse never discharges.
        s.grid.net_w = 700.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 0);
        // At the SOC cap: nothing.
        let mut full = state_with_soc(c.optimizer.max_soc_percent);
        full.grid.net_w = -900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &full), 0);
        assert_eq!(follow_house(Intent::SelfUse, 800, &c, &full), 0);
        // Other intents are untouched.
        assert_eq!(follow_house(Intent::Charge, 2000, &c, &s), 2000);
        assert_eq!(follow_house(Intent::Idle, 0, &c, &s), 0);
    }

    #[test]
    fn follow_house_pv_routing_exports_where_the_plan_stores_nothing() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.optimizer.pv_routing = true;
        let mut s = state_with_soc(60.0);
        s.grid.net_w = -900.0;
        // Planned 0 W: the plan keeps the room for later PV; export now.
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 0);
        // Planned to store: follow the measured surplus as before.
        assert_eq!(follow_house(Intent::SelfUse, 500, &c, &s), 900);
        // Discharge still covers the house.
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -400);
    }

    #[test]
    fn selfuse_uses_house_load_not_raw_grid() {
        // The setpoint must target the house demand, excluding the battery's
        // own contribution — otherwise it oscillates. House = grid − battery.
        // Here the battery is already discharging 800 W and the house draws
        // 1000 W, so the grid reads 200 W import: the target is still −1000
        // (the house), not −200 (which would starve the house), and it is
        // stable if fed back (grid → 0 with battery at −1000).
        let mut c = cfg_with("auto");
        c.override_slots = vec![101u8; 96];
        let mut s = state_with_soc(60.0);
        s.grid.net_w = 200.0;
        s.battery.power_w = -800.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1000);
        // Feeding the result back (battery −1000, house 1000) yields grid 0,
        // and the target stays −1000 — no oscillation.
        s.grid.net_w = 0.0;
        s.battery.power_w = -1000.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1000);
    }

    #[test]
    fn override_default_cover_house_in_auto() {
        // Empty table + auto + override_default=101 → cover the house, not idle.
        let mut c = cfg_with("auto");
        c.override_default = 101;
        let mut s = state_with_soc(60.0);
        s.grid.net_w = 700.0;
        assert_eq!(compute_setpoint(&c, &s).0, -700);
        // 0x80 slot in auto also falls back to the default.
        c.override_slots = vec![0x80u8; 96];
        assert_eq!(compute_setpoint(&c, &s).0, -700);
        // Default 0x80 keeps the old hands-off (idle) behaviour: w = 0.
        c.override_default = 0x80;
        c.override_slots.clear();
        assert_eq!(compute_setpoint(&c, &s).0, 0);
    }

    #[test]
    fn override_setpoint_semantics() {
        let c = cfg_with("optimize"); // charge 2000, discharge 1500, reserve 20
        let s = |soc| state_with_soc(soc);
        // idle
        assert_eq!(override_setpoint(&c, &s(50.0), 0x00).unwrap().0, 0);
        // charge to 80%
        assert_eq!(override_setpoint(&c, &s(50.0), 80).unwrap().0, 2000);
        assert_eq!(override_setpoint(&c, &s(85.0), 80).unwrap().0, 0);
        // discharge to 30% (256-30 = 226)
        assert_eq!(override_setpoint(&c, &s(50.0), 226).unwrap().0, -1500);
        assert_eq!(override_setpoint(&c, &s(25.0), 226).unwrap().0, 0);
        // ... and never through the reserve/absolute-min floor
        assert_eq!(override_setpoint(&c, &s(19.0), 226).unwrap().0, 0);
        // invalid range keeps the caller's action
        assert!(override_setpoint(&c, &s(50.0), 110).is_none());
    }
}

#[cfg(test)]
mod opt_tests {
    use super::*;
    use crate::config::PolicyConfig;
    use crate::telemetry::{PriceSlot, State};

    fn st_with(soc: f64) -> State {
        let mut s = State::default();
        s.battery.soc_percent = soc;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        let now = crate::telemetry::now_unix() as i64;
        // 96 slots: cheap first 8h, expensive next 8h.
        s.prices.next_slots = (0..96)
            .map(|i| PriceSlot {
                start: (now + i * 900) as u64,
                local_hhmm: String::new(),
                eur_kwh: if i < 32 { 0.10 } else if i < 64 { 0.35 } else { 0.12 },
                estimated: false,
            })
            .collect();
        s
    }

    fn cfg_opt() -> PolicyConfig {
        PolicyConfig {
            enabled: true,
            mode: "optimize".into(),
            reserve_percent: 20.0,
            charge_limit_w: 3000,
            discharge_limit_w: 3000,
            ..Default::default()
        }
    }

    #[test]
    fn sidecar_receives_history_estimates_raw_pv_site_and_state_dir() {
        use std::io::{BufRead, Read, Write};
        let dir = std::env::temp_dir().join(format!("lce-sidecar-input-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let t = now - now.rem_euclid(300);
        std::fs::write(
            dir.join("history.jsonl"),
            format!("{{\"t\":{t},\"soc\":55.0,\"bat\":-300.0,\"grid\":100.0,\"pv\":0.0,\"load\":400.0,\"price\":0.2}}
"),
        )
        .unwrap();
        let mut s = st_with(50.0);
        for p in s.prices.next_slots.iter_mut().skip(48) {
            p.estimated = true;
        }
        let est = s.prices.next_slots[48].start as i64;
        let pv_t = s.prices.next_slots[0].start;
        s.solar.next_hours =
            vec![crate::telemetry::SolarSlot { start: pv_t, local_hhmm: String::new(), power_w: 2000.0 }];
        let site = lce_planner_api::Site {
            latitude: 55.3,
            longitude: 10.3,
            pv_strings: vec![lce_planner_api::PvString { kwp: 8.75, tilt_deg: 27.0, azimuth_deg: 173.0 }],
        };

        // A stub sidecar: capture the request body, answer 500 so the host
        // falls back to greedy.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/plan", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (c, _) = listener.accept().unwrap();
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(20)));
            let mut r = std::io::BufReader::new(c);
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).unwrap();
            let _ = r.get_mut().write_all(b"HTTP/1.1 500 stub
Content-Length: 0
Connection: close

");
            String::from_utf8(body).unwrap()
        });
        let ctx = PlannerContext { history_dir: Some(dir.clone()), site: Some(site.clone()) };
        let plan = preview_plan_with_inputs(&cfg_opt(), &s, &url, None, None, &ctx);
        assert!(plan.is_some(), "the greedy fallback still plans");
        let body = server.join().unwrap();
        let pin: lce_planner_api::PlannerInput = serde_json::from_str(&body).expect("PlannerInput json");
        assert_eq!(pin.history.len(), 1);
        assert_eq!(pin.history[0].load, 400.0);
        assert_eq!(pin.estimated_from, Some(est));
        assert_eq!(pin.pv_raw, vec![(pv_t as i64, 2000.0)]);
        assert_eq!(pin.site, Some(site));
        let sd = pin.state_dir.expect("state_dir");
        assert!(std::path::Path::new(&sd).is_dir() && sd.contains("planners"), "{sd}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optimizer_emits_nonzero_setpoint_when_price_spread() {
        // At 50% with cheap/expensive slots we expect a plan; the current
        // slot may be charge/discharge/idle depending on time, but the plan
        // must contain both a charge and a discharge and a nonzero magnitude.
        let c = cfg_opt();
        let s = st_with(50.0);
        let (w, reason, plan) = compute_optimized(&c, &s);
        assert!(!plan.slots.is_empty(), "plan empty: {reason}");
        let has_charge = plan.slots.iter().any(|x| x.intent == crate::optimizer::Intent::Charge);
        let has_discharge = plan.slots.iter().any(|x| x.intent == crate::optimizer::Intent::Discharge);
        assert!(has_charge && has_discharge, "charge={has_charge} discharge={has_discharge}");
        // reason mentions optimize
        assert!(reason.contains("optimize"));
        let _ = w;
    }

    #[test]
    fn optimizer_never_plans_through_the_reserve() {
        let c = cfg_opt();
        // Floor = max(reserve 20, absolute_min 10 − margin 0) = 20%. Start
        // midway between the floor and 100% so there is room to sell down to
        // it; discharges are power-clamped per slot and stop at the floor.
        let floor = 0.20;
        let s = st_with(floor * 100.0 + 45.0);
        let (_w, _r, plan) = compute_optimized(&c, &s);
        let mut wh = 15000.0 * s.battery.soc_percent / 100.0;
        for slot in &plan.slots {
            wh += slot.power_w * 0.25;
            assert!(wh >= 15000.0 * floor - 1.0, "floor crossed at {:?}", slot);
        }
    }

    /// Invariant under both planners: whenever the pack is below the
    /// optimizer cap and there are cheap non-solar slots inside the sale
    /// blocks' window, the plan must CHARGE — not just sleep. Sleep is for
    /// slots that need no energy flow; waking up to buy a cheap night block
    /// is the whole point of the cost optimizer.
    #[test]
    fn both_planners_charge_on_cheap_non_solar_slots() {
        let mut c = cfg_opt();
        c.sleep.enabled = true;    // default on: sleep is allowed in the test
        let mut s = st_with(40.0); // room below the 95% cap
        s.pv.power_w = 0.0;        // no solar in the forecast
        for planner in ["greedy", "dp"] {
            let plan = preview_plan_with_inputs(&c, &s, planner, None, None, &PlannerContext::default())
                .unwrap_or_else(|| panic!("{planner}: no plan"));
            let charge: f64 = plan
                .slots
                .iter()
                .filter(|x| matches!(x.intent, crate::optimizer::Intent::Charge | crate::optimizer::Intent::SelfUse))
                .map(|x| x.power_w.max(0.0) * 0.25)
                .sum();
            assert!(charge > 100.0, "{planner}: only {charge:.0} Wh planned to charge; slots={:?}", plan.slots.iter().map(|x| (x.price, x.intent)).take(40).collect::<Vec<_>>());
            // And charging is not swallowed by the sleep pass: the plan must
            // contain a charge slot, not only idle/hold/sleep (what a user
            // reads as "it never charges, it only sleeps").
            let kinds: Vec<&str> = plan.slots.iter().map(|x| match x.intent {
                crate::optimizer::Intent::Charge => "charge",
                crate::optimizer::Intent::SelfUse => "selfuse",
                crate::optimizer::Intent::Discharge => "discharge",
                crate::optimizer::Intent::Hold => "hold",
                crate::optimizer::Intent::Sleep => "sleep",
                crate::optimizer::Intent::Idle => "idle",
            }).collect();
            assert!(
                kinds.iter().any(|k| *k == "charge" || *k == "selfuse"),
                "{planner}: plan has no charge slot at all ({:?})",
                kinds.iter().take(96).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn preview_returns_a_plan_for_greedy_and_dp() {
        // The Plan-page preview must produce a plan for both models without
        // applying anything (config is untouched).
        let c = cfg_opt();
        let s = st_with(50.0);
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default()).expect("greedy plan");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default()).expect("dp plan");
        assert!(!g.slots.is_empty() && !d.slots.is_empty());
        assert!(g.reason.contains("optimize"), "greedy reason: {}", g.reason);
        assert!(d.reason.starts_with("dp"), "dp reason: {}", d.reason);
    }

    #[test]
    fn preview_greedy_and_dp_differ_on_a_spread() {
        // The whole point of the Plan-page model switch: the two models must
        // produce different schedules on the same input. Use a day with two
        // peaks and a cheap night so the DP's global optimum differs from the
        // greedy bars.
        let now = crate::telemetry::now_unix() as i64;
        let mut s = State::default();
        s.battery.soc_percent = 60.0;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        s.prices.next_slots = (0..192)
            .map(|i| {
                let p = match i {
                    0..=23 => 0.08,    // cheap night
                    24..=39 => 0.55,   // morning peak
                    40..=151 => 0.20,  // flat day
                    152..=167 => 0.70, // evening peak (best)
                    _ => 0.30,
                };
                PriceSlot { start: (now + i * 900) as u64, local_hhmm: String::new(), eur_kwh: p, estimated: false }
            })
            .collect();
        let c = cfg_opt();
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default()).expect("greedy");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default()).expect("dp");
        let sig = |p: &crate::optimizer::Plan| -> Vec<(i64, i32)> {
            p.slots.iter().map(|s| (s.start, s.power_w as i32)).collect()
        };
        assert_ne!(sig(&g), sig(&d), "greedy and dp produced identical plans");
    }

    #[test]
    fn should_sleep_on_idle_mode_schedule_idle_and_min_soc() {
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let mut s = st_with(50.0);
        s.battery.modules = 3;
        let now_i: i64 = 1_700_000_100; // well before slot end

        // 1. mode = "idle" sleeps immediately
        let mut c = cfg_opt();
        c.mode = "idle".into();
        c.sleep.enabled = true;
        assert!(should_sleep(&c, &s, now_i, None, 0));

        // 2. mode = "auto" never sleeps
        c.mode = "auto".into();
        assert!(!should_sleep(&c, &s, now_i, None, 0));

        // 3. optimize mode with Day Schedule 0x00 forced-idle override sleeps
        c.mode = "optimize".into();
        c.override_slots = vec![0x00; 96];
        c.override_repeat = true;
        assert!(should_sleep(&c, &s, now_i, None, 0));

        // 4. discharge halted at min-SoC floor sleeps even if planner says Discharge
        c.override_slots.clear();
        c.reserve_percent = 10.0;
        s.battery.soc_percent = 10.0; // at floor
        let slot_start = now_i - now_i.rem_euclid(900);
        let plan = Plan {
            slots: vec![
                PlanSlot { start: slot_start, price: 3.0, pv_w: 0.0, intent: Intent::Discharge, power_w: -1000.0, estimated: false },
                PlanSlot { start: slot_start + 900, price: 3.2, pv_w: 0.0, intent: Intent::Discharge, power_w: -1000.0, estimated: false },
            ],
            now_intent: Intent::Discharge,
            now_power_w: -1000,
            ..Default::default()
        };
        // current_action clamps w to 0 at floor -> should_sleep returns true even in prewake window
        let prewake_now = slot_start + 900 - 20;
        assert!(should_sleep(&c, &s, prewake_now, Some(&plan), 0));

        // 5. prewake wakes before an active Charge slot
        let plan_chg = Plan {
            slots: vec![
                PlanSlot { start: slot_start, price: 2.5, pv_w: 0.0, intent: Intent::Sleep, power_w: 0.0, estimated: false },
                PlanSlot { start: slot_start + 900, price: 1.5, pv_w: 0.0, intent: Intent::Charge, power_w: 4000.0, estimated: false },
            ],
            now_intent: Intent::Sleep,
            now_power_w: 0,
            ..Default::default()
        };
        assert!(!should_sleep(&c, &s, prewake_now, Some(&plan_chg), 0));
        assert!(should_sleep(&c, &s, slot_start + 100, Some(&plan_chg), 0));
    }

    #[test]
    fn scheduled_discharge_follows_realtime_house_load() {
        let mut c = cfg_opt();
        c.discharge_limit_w = 8000;
        c.reserve_percent = 7.0;
        c.optimizer.sell_from_battery = false;

        let mut s = st_with(50.0);
        s.meter.available = true;
        // Heat pump + house drawing 1700 W while battery is currently supplying 460 W (-460 W)
        // -> grid shows 1240 W import -> true house = 1240 - (-460) = 1700 W
        s.grid.net_w = 1240.0;
        s.battery.power_w = -460.0;

        // Day Schedule discharge down to 10% (256 - 10 = 246)
        let (w, _) = override_setpoint(&c, &s, 246).unwrap();
        assert_eq!(w, -1700, "scheduled discharge must cover 1700 W real-time house load");

        // With sell_from_battery = true, discharge uses full discharge_limit_w
        c.optimizer.sell_from_battery = true;
        let (w_sell, _) = override_setpoint(&c, &s, 246).unwrap();
        assert_eq!(w_sell, -8000);
    }

    #[test]
    fn plain_summary_uses_configured_currency() {
        use crate::optimizer::Intent;
        let c = cfg_opt();
        let mut s = st_with(50.0);
        s.prices.currency = "SEK".into();
        let sum = plain_summary(&c, &s, -1500, "dp: ...", Some((Intent::Discharge, 2.88)));
        assert!(sum.contains("2.88 SEK/kWh"), "expected SEK/kWh in: {sum}");
    }

    #[test]
    fn sleep_at_charge_target_and_wake_only_if_soc_below_target() {
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let now_i: i64 = 1_700_000_100;
        let slot_start = now_i - now_i.rem_euclid(900);
        let prewake_now = slot_start + 900 - 20;

        let mut c = cfg_opt();
        c.mode = "optimize".into();
        c.sleep.enabled = true;
        c.optimizer.max_soc_percent = 100.0;

        let mut s = st_with(100.0);
        s.battery.modules = 3;

        let plan_chg = Plan {
            slots: vec![
                PlanSlot { start: slot_start, price: 1.5, pv_w: 0.0, intent: Intent::Charge, power_w: 4000.0, estimated: false },
                PlanSlot { start: slot_start + 900, price: 1.5, pv_w: 0.0, intent: Intent::Charge, power_w: 4000.0, estimated: false },
            ],
            now_intent: Intent::Charge,
            now_power_w: 4000,
            ..Default::default()
        };

        // 1. At 100% SoC during a planned Charge slot -> current_action clamps to 0 W -> sleeps!
        let (w_full, _) = current_action(&plan_chg, &c, &s);
        assert_eq!(w_full, 0);
        assert!(should_sleep(&c, &s, slot_start + 100, Some(&plan_chg), w_full));
        // Even in prewake window, stays asleep if still at 100% SoC!
        assert!(should_sleep(&c, &s, prewake_now, Some(&plan_chg), 0));

        // 2. If SoC drops below 100% (e.g. 98%) before next Charge slot -> wakes in prewake window!
        s.battery.soc_percent = 98.0;
        assert!(!should_sleep(&c, &s, prewake_now, Some(&plan_chg), 0));

        // 3. Same for scheduled charge override (slot = 80 -> charge to 80%):
        c.override_slots = vec![80; 96];
        c.override_repeat = true;
        s.battery.soc_percent = 80.0;
        assert_eq!(override_setpoint(&c, &s, 80).unwrap().0, 0);
        assert!(should_sleep(&c, &s, prewake_now, None, 0));
        s.battery.soc_percent = 78.0;
        assert!(!should_sleep(&c, &s, prewake_now, None, 0));

        // 4. Default power_scale is 1 (1 W/unit on real Power Core 2.0 HiSolar hardware)
        assert_eq!(crate::config::ControlConfig::default().power_scale, 1);
    }

    #[test]
    fn balance_charge_asymmetric_waterfilling_respects_fuse_limit() {
        let mut c = cfg_opt();
        c.fuse_limit_a = 20.5;
        c.fuse_margin_a = 1.0; // continuous target = 19.5 A/phase

        let mut s = st_with(40.0);
        s.meter.available = true;
        s.meter.updated_at = 1_000;
        s.meter.voltage_v = [230.0, 230.0, 230.0];
        // L1 heavily loaded (14 A house), L2 & L3 lightly loaded (1 A each)
        s.meter.current_a = [14.0, 1.0, 1.0];
        s.meter.power_w = [3220, 230, 230];

        let (inv_w, meter_w, note) = balance_charge_per_phase(&c, [0, 1, 2], &s, 1_002, 8000, [0, 0, 0], false);
        assert_eq!(inv_w, meter_w);
        // L1 headroom: (19.5 - 14.0) * 230 = 1265 W
        assert_eq!(meter_w[0], 1265);
        // Remaining 6735 W splits across L2 & L3 (~3367/3368 W each, <= 3600 W)
        assert_eq!(meter_w.iter().sum::<i32>(), 8000);
        assert!(meter_w[1] <= 3600 && meter_w[2] <= 3600);
        assert!(note.is_some());
    }

    #[test]
    fn ev_reservation_only_while_car_is_ramping() {
        let mut c = cfg_opt();
        c.fuse_limit_a = 20.5;
        c.fuse_margin_a = 1.0; // target 19.5 A/phase

        let mut s = st_with(40.0);
        s.meter.available = true;
        s.meter.updated_at = 1_040;
        s.meter.voltage_v = [230.0, 230.0, 230.0];
        s.meter.current_a = [2.0, 2.0, 2.0];
        s.meter.power_w = [460, 460, 460];
        s.ev.enabled = true;
        s.ev.target_ampere = 16;

        let run = |s: &State, now: u64| {
            balance_charge_per_phase(&c, [0, 1, 2], s, now, 10_800, [0, 0, 0], false)
                .1
                .iter()
                .sum::<i32>()
        };

        // Plugged-in but full car: gun is told to start, nothing flows -> no reservation.
        s.ev.charging = false;
        s.ev.ramp_until = 0;
        assert_eq!(run(&s, 1_002), 10_800);

        // Car just started: its 16 A are reserved (headroom 17.5 - 16 = 1.5 A/phase).
        s.ev.charging = true;
        s.ev.ramp_until = 1_045;
        assert_eq!(run(&s, 1_002), 3 * ((1.5f64 * 230.0) as i32));

        // Window expired while the car still draws less than its target: no phantom load.
        assert_eq!(run(&s, 1_046), 10_800);
    }

    #[test]
    fn balance_charge_hard_spike_zeros_immediately() {
        let mut c = cfg_opt();
        c.fuse_limit_a = 20.0; // hard spike > 24.0 A (120%)
        c.fuse_margin_a = 1.0;

        let mut s = st_with(40.0);
        s.meter.available = true;
        s.meter.updated_at = 1_000;
        s.meter.voltage_v = [230.0, 230.0, 230.0];
        s.meter.current_a = [24.5, 2.0, 2.0];
        s.meter.power_w = [5635, 460, 460];

        let (inv_w, meter_w, note) = balance_charge_per_phase(&c, [0, 1, 2], &s, 1_002, 6000, [2000, 2000, 2000], true);
        assert_eq!(inv_w, [0, 0, 0]);
        assert_eq!(meter_w, [0, 0, 0]);
        assert_eq!(note, Some("fuse: hard spike >120% -> 0 W"));
    }

    #[test]
    fn balance_charge_ramp_lag_does_not_overestimate_headroom() {
        let mut c = cfg_opt();
        c.fuse_limit_a = 20.5;
        c.fuse_margin_a = 1.0; // target 19.5 A

        let mut s = st_with(40.0);
        s.updated_at = 1_001;
        s.battery.modules = 3;
        // Prev setpoint asked for 6000 W (2000 W/phase), but inverter has not
        // ramped up yet (actual battery charge = 0 W) while house pulls 15 A/phase.
        s.battery.power_w = 0.0;
        s.meter.available = true;
        s.meter.updated_at = 1_001;
        s.meter.voltage_v = [230.0, 230.0, 230.0];
        s.meter.current_a = [15.0, 15.0, 15.0];
        s.meter.power_w = [3450, 3450, 3450];

        let (inv_w, _, _) = balance_charge_per_phase(&c, [0, 1, 2], &s, 1_002, 10800, [2000, 2000, 2000], false);
        // True headroom per phase is (19.5 - 15.0) * 230 = 1035 W, NOT (19.5 - 6.3) * 230 = 3036 W!
        for p in 0..3 {
            assert!(inv_w[p] <= 1050, "phase {p} overshot headroom: {}", inv_w[p]);
        }
    }

    #[test]
    fn balance_charge_stale_meter_two_stage_failsafe() {
        let mut c = cfg_opt();
        c.fuse_limit_a = 20.5;
        c.fuse_margin_a = 1.0;

        let mut s = st_with(40.0);
        s.meter.available = true;
        s.meter.updated_at = 1_000;
        s.meter.voltage_v = [230.0, 230.0, 230.0];

        // 16 s stale (>15 s, <=30 s) -> halve previous 6000 W -> 3000 W (1000 W/phase)
        let (inv16, _, note16) = balance_charge_per_phase(&c, [0, 1, 2], &s, 1_016, 6000, [2000, 2000, 2000], false);
        assert_eq!(inv16, [1000, 1000, 1000]);
        assert_eq!(note16, Some("fuse: meter stale >15s -> 50%"));

        // 31 s stale (>30 s) -> 0 W
        let (inv31, _, note31) = balance_charge_per_phase(&c, [0, 1, 2], &s, 1_031, 6000, [1000, 1000, 1000], false);
        assert_eq!(inv31, [0, 0, 0]);
        assert_eq!(note31, Some("fuse: meter stale >30s -> 0 W"));
    }

    #[test]
    fn balance_charge_respects_phase_map_permutation() {
        let mut c = cfg_opt();
        c.fuse_limit_a = 20.0;
        c.fuse_margin_a = 1.0; // target 19 A

        let mut s = st_with(40.0);
        s.meter.available = true;
        s.meter.updated_at = 1_000;
        s.meter.voltage_v = [230.0, 230.0, 230.0];
        // Only meter L1 is loaded (15 A -> 920 W headroom); L2/L3 free
        s.meter.current_a = [15.0, 0.0, 0.0];
        s.meter.power_w = [3450, 0, 0];

        // phase_map [2, 0, 1] -> L1 maps to inv2, L2 -> inv0, L3 -> inv1
        let (inv_w, meter_w, _) = balance_charge_per_phase(&c, [2, 0, 1], &s, 1_001, 6000, [0, 0, 0], false);
        assert_eq!(meter_w[0], 920);
        assert_eq!(inv_w[2], 920);
        assert_eq!(inv_w[0], meter_w[1]);
        assert_eq!(inv_w[1], meter_w[2]);
    }

    #[test]
    fn should_sleep_stays_awake_during_active_discharge_zero_load_but_sleeps_at_floor() {
        use crate::optimizer::{Intent, Plan, PlanSlot};

        let now_i = 1_796_616_000i64; // exact 15-min slot boundary
        let mut s_mid = st_with(60.0);
        s_mid.battery.modules = 3;
        let mut s_floor = st_with(10.0);
        s_floor.battery.modules = 3;

        // 1. Manual mode = "discharge", reserve = 10%
        let mut c = cfg_opt();
        c.mode = "discharge".into();
        c.sleep.enabled = true;
        c.reserve_percent = 10.0;
        assert!(
            !should_sleep(&c, &s_mid, now_i, None, 0),
            "active manual discharge above floor must NOT sleep on temporary 0 W load"
        );
        assert!(
            should_sleep(&c, &s_floor, now_i, None, 0),
            "manual discharge at min-SoC floor must sleep"
        );

        // 2. Scheduled override discharge to 5% (0xfb = 251 -> 256 - 251 = 5%)
        let mut c_sched = cfg_opt();
        c_sched.sleep.enabled = true;
        c_sched.reserve_percent = 10.0;
        c_sched.override_slots = vec![0xfbu8; 96];
        c_sched.override_repeat = true;
        assert!(
            !should_sleep(&c_sched, &s_mid, now_i, None, 0),
            "active scheduled discharge above floor/target must NOT sleep on temporary 0 W load"
        );
        assert!(
            should_sleep(&c_sched, &s_floor, now_i, None, 0),
            "scheduled discharge at reserve floor must sleep"
        );

        // 3. Optimize mode with Intent::Discharge slot
        let mut c_opt = cfg_opt();
        c_opt.sleep.enabled = true;
        c_opt.reserve_percent = 10.0;
        let plan = Plan {
            now_intent: Intent::Discharge,
            slots: vec![PlanSlot {
                start: now_i,
                intent: Intent::Discharge,
                power_w: -1000.0,
                price: 2.0,
                pv_w: 0.0,
                estimated: false,
            }],
            ..Default::default()
        };
        assert!(
            !should_sleep(&c_opt, &s_mid, now_i, Some(&plan), 0),
            "active optimize discharge above floor must NOT sleep on temporary 0 W load"
        );
        assert!(
            should_sleep(&c_opt, &s_floor, now_i, Some(&plan), 0),
            "optimize discharge at min-SoC floor must sleep"
        );
    }

    #[test]
    fn discharge_follow_target_converges_smoothly_without_oscillation() {
        // Simulate a 1700 W house load with 5% inverter conversion loss
        // (AC delivered = 0.95 * |sp|): grid = 1700 - 0.95 * |sp|.
        let house = 1700.0;
        let mut sp = 0i32;
        let mut prev_err = house;
        for _ in 0..6 {
            let ac_out = (-sp) as f64 * 0.95;
            let grid_w = house - ac_out;
            sp = discharge_follow_target(sp, grid_w, 8000);
            let new_err = (house - (-sp) as f64 * 0.95).abs();
            assert!(new_err <= prev_err + 1.0, "must converge monotonically: sp={sp}, err={new_err}");
            prev_err = new_err;
        }
        assert!(prev_err < 20.0, "should converge within 20 W of house load, got err={prev_err}");

        // Sudden load drop (house drops to 400 W -> exporting ~1300 W)
        let grid_export = 400.0 - (-sp) as f64 * 0.95;
        assert!(grid_export < -1000.0);
        let sp_after_drop = discharge_follow_target(sp, grid_export, 8000);
        assert!(sp_after_drop > sp && sp_after_drop <= 0, "must back off smoothly: {sp} -> {sp_after_drop}");

        // Steady-state fine trim: +18 W import produces a -14 W trim (alpha=0.75),
        // which crosses the 8 W steady-state write gate after 16 s instead of sitting at +18 W.
        assert_eq!(discharge_follow_target(-1500, 18.0, 8000), -1514);
        assert_eq!(discharge_follow_target(-1500, 6.0, 8000), -1500);

        // Clamps to discharge limit
        assert_eq!(discharge_follow_target(0, 12000.0, 5000), -5000);
    }

    #[test]
    fn discharge_follow_anti_windup_during_inverter_warmup() {
        // After wake from sleep, inverters take ~15 s to close AC relays
        // (battery_w = 0 W) while Modbus already accepts setpoints. Repeated
        // ticks against a 1600 W house load must hold steady at -1408 W instead
        // of winding up toward -10 kW.
        let mut sp = 0i32;
        for _ in 0..8 {
            sp = discharge_follow_guarded(sp, 1600.0, 0.0, 10800);
            assert_eq!(sp, -1408, "must hold cold-start setpoint during warm-up");
        }

        // Partial ramp / BMS cap (only -500 W flowing while 1100 W still
        // imported): ceiling prevents integrator windup past demand + 300 W.
        let capped = discharge_follow_guarded(-1800, 1100.0, -500.0, 10800);
        assert!(
            capped >= -1900 && capped < 0,
            "must cap discharge magnitude to physical demand + margin, got {capped}"
        );

        // Once AC relays close (-1650 W flowing, +180 W grid remaining), normal
        // closed-loop fine trim resumes smoothly.
        let trimmed = discharge_follow_guarded(-1408, 180.0, -1650.0, 10800);
        assert!(
            trimmed < -1408 && trimmed > -1600,
            "must fine-trim cleanly after relays close, got {trimmed}"
        );
    }

    #[test]
    fn discharge_follow_guarded_never_chops_confirmed_setpoint_on_can_lag() {
        // Reproduces live 2026-12-14 14:51:41 heat-pump start: setpoint jumped
        // to -2057 W, fast 1 s B-sensor already dropped to +291 W, while 5 s
        // lagged CAN `battery_w` still read -758.5 W (raw_cap = 1350 W).
        // Must HOLD -2057 W (neither chopping down to -1352 W nor winding up
        // further until CAN catches up).
        let held = discharge_follow_guarded(-2057, 291.0, -758.5, 10800);
        assert_eq!(held, -2057, "must not chop confirmed setpoint on CAN lag");

        // Export back-off must still fire immediately at alpha=0.90 when load drops.
        let backed = discharge_follow_guarded(-2057, -390.0, -758.5, 10800);
        assert_eq!(backed, -1706, "must back off export cleanly without over-chopping");
    }

    #[test]
    fn per_phase_discharge_matches_asymmetric_load_without_oscillation() {
        // House load: L1=100 W, L2=100 W, L3=1500 W (total 1700 W).
        // Simulate 6 ticks with 5% inverter conversion loss (AC out = 0.95 * |sp|).
        let house = [100.0, 100.0, 1500.0];
        let mut inv_sp = [0i32; 3];
        let mut prev_l3 = 0i32;
        for tick in 0..6 {
            let phase_grid: [f64; 3] =
                std::array::from_fn(|p| house[p] - (-inv_sp[p]) as f64 * 0.95);
            let total_grid: f64 = phase_grid.iter().sum();
            let bat_w: f64 = inv_sp.iter().sum::<i32>() as f64;
            let total_sp = discharge_follow_guarded(inv_sp.iter().sum(), total_grid, bat_w, 10800);
            inv_sp = allocate_per_phase_discharge(total_sp, phase_grid, inv_sp, [0, 1, 2], 3600);
            // Consistent sign: all phases <= 0
            assert!(inv_sp.iter().all(|&w| w <= 0), "all phases must be <= 0: {inv_sp:?}");
            // Monotonic convergence on L3 without oscillation
            if tick > 0 {
                assert!(
                    inv_sp[2] <= prev_l3 + 25,
                    "L3 must not oscillate back toward 0: prev={prev_l3}, cur={}",
                    inv_sp[2]
                );
            }
            prev_l3 = inv_sp[2];
        }
        // Final phase grid errors should be tiny across all 3 phases!
        for p in 0..3 {
            let err = (house[p] - (-inv_sp[p]) as f64 * 0.95).abs();
            assert!(err < 40.0, "phase {p} error too large: err={err}, inv_sp={inv_sp:?}");
        }
        assert!(inv_sp[2] < -1450 && inv_sp[0] > -200 && inv_sp[1] > -200, "got {inv_sp:?}");
    }

    #[test]
    fn per_phase_discharge_respects_2mppt_solar_surplus_and_3600w_cap() {
        // Case 1: 2-MPPT solar exporting -1500 W on L1 and -1500 W on L2 while
        // L3 imports +2500 W -> 3-phase net is -500 W (surplus). Net controller
        // outputs 0 W -> allocator MUST return [0, 0, 0] (no wasted discharge).
        let sp_surplus = discharge_follow_guarded(0, -500.0, 0.0, 10800);
        assert_eq!(sp_surplus, 0);
        assert_eq!(
            allocate_per_phase_discharge(sp_surplus, [-1500.0, -1500.0, 2500.0], [0, 0, 0], [0, 1, 2], 3600),
            [0, 0, 0]
        );

        // Case 2: Partial cloud -> L1=-500 W, L2=-500 W, L3=+2500 W (net +1500 W).
        // Total net budget = -1320 W -> all -1320 W goes to L3, L1/L2 stay 0 W!
        assert_eq!(
            allocate_per_phase_discharge(-1320, [-500.0, -500.0, 2500.0], [0, 0, 0], [0, 1, 2], 3600),
            [0, 0, -1320]
        );

        // Case 3: Heavy single-phase load L3=4500 W, L1/L2=0 W -> L3 caps at
        // -3600 W and remaining -900 W spills evenly to L1/L2 ([-450, -450, -3600]).
        let capped =
            allocate_per_phase_discharge(-4500, [0.0, 0.0, 4500.0], [0, 0, 0], [0, 1, 2], 3600);
        assert_eq!(capped, [-450, -450, -3600]);
        assert_eq!(capped.iter().sum::<i32>(), -4500);
    }

    #[test]
    fn zero_power_limits_default_to_10800w_and_respect_ev_no_discharge() {
        let mut c = PolicyConfig {
            mode: "charge".into(),
            charge_limit_w: 0,    // 0 = no policy limit -> 10800 W
            discharge_limit_w: 0, // 0 = no policy limit -> 10800 W
            reserve_percent: 15.0,
            ..Default::default()
        };
        let mut s = st_with(50.0);
        assert_eq!(compute_setpoint(&c, &s).0, 10800);
        assert_eq!(override_setpoint(&c, &s, 80).unwrap().0, 10800);

        // Discharge with EV drawing 5500 W + house 1200 W (grid = 6700 W) and ev_no_discharge = true:
        // fallback helpers must exclude EV load and cover only the 1200 W house!
        c.mode = "discharge".into();
        c.optimizer.ev_no_discharge = true;
        c.optimizer.sell_from_battery = false;
        s.meter.available = true;
        s.grid.net_w = 6700.0;
        s.battery.power_w = 0.0;
        s.vehicle_w = 5500.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1200);
        assert_eq!(override_setpoint(&c, &s, (256u16 - 20) as u8).unwrap().0, -1200);
        assert_eq!(
            follow_house(crate::optimizer::Intent::Discharge, -3000, &c, &s),
            -1200
        );

        // Solar EV mode: while EV is drawing 4200 W of a 4500 W PV surplus (grid net = -300 W),
        // ev_needs_inverters must stay true so inverters don't shut off EV AC power!
        let mut ev = crate::config::EvConfig::default();
        ev.enabled = true;
        ev.mode = "solar".into();
        s.meter.net_w_avg = -300.0;
        s.ev.charging = false; // e.g. 1-tick start transition before raw_state flips to 2
        s.vehicle_w = 4200.0;
        assert!(ev_needs_inverters(&ev, &s, 1_000_000, 60));
    }

    #[test]
    fn target_latch_prevents_100pct_flutter_and_completes_99_67_taper() {
        let mut latch = TargetLatch::default();
        let t0 = Instant::now();

        // 1. Reaching 100.0% latches immediately.
        let (l, _) = latch.step(SlotBlockKey::ChargeToFull, 100.0, 500.0, 5.0, false, t0);
        assert!(l);

        // BMS voltage relaxation drops SoC to 99.33% -> stays latched (no flutter!).
        let (l, _) = latch.step(
            SlotBlockKey::ChargeToFull,
            99.33,
            0.0,
            5.0,
            true,
            t0 + Duration::from_secs(5),
        );
        assert!(l, "0.67% voltage relaxation must NOT break latch");

        // Drops past 2.5% hysteresis (<= 97.4%) -> rearms.
        let (l, _) = latch.step(
            SlotBlockKey::ChargeToFull,
            97.3,
            0.0,
            5.0,
            true,
            t0 + Duration::from_secs(10),
        );
        assert!(!l, "2.5% hysteresis should rearm");

        // 2. Top-balancing taper at 99.67% with <= 250 W for 120 s latches cleanly.
        let (l, _) = latch.step(
            SlotBlockKey::ChargeToFull,
            99.67,
            180.0,
            5.0,
            false,
            t0 + Duration::from_secs(20),
        );
        assert!(!l, "taper just started");
        let (l, why) = latch.step(
            SlotBlockKey::ChargeToFull,
            99.67,
            150.0,
            5.0,
            false,
            t0 + Duration::from_secs(141),
        );
        assert!(l, "taper >= 120 s at 99.67% <= 250 W must latch");
        assert!(why.unwrap().contains("taper"));

        // 3. Active slot mode change resets latch, and sleeping at 99.33% does NOT false-trigger taper.
        let (l, _) = latch.step(
            SlotBlockKey::DischargeTarget(50),
            99.33,
            0.0,
            5.0,
            true,
            t0 + Duration::from_secs(150),
        );
        assert!(!l);
        let (l, _) = latch.step(
            SlotBlockKey::ChargeToFull,
            99.33,
            0.0,
            5.0,
            true,
            t0 + Duration::from_secs(400),
        );
        assert!(!l, "sleeping inverter at 0 W must NOT count as taper");
    }

    #[test]
    fn latched_discharge_target_stays_asleep_and_zero_on_bms_soc_rebound() {
        // Reproduces live 2026-12-17 13:47–13:52: Discharge to 70% followed by
        // Idle next slot; BMS unloaded voltage recovery bumps SoC 70.0% -> 70.33%.
        let mut c = cfg_opt();
        c.sleep.enabled = true;
        c.sleep.prewake_secs = 60;
        c.reserve_percent = 4.0;
        c.override_repeat = true;
        c.override_slots = vec![0x00u8; 96]; // Idle default
        let now_i = 1_797_511_500i64; // arbitrary 15-min slot start
        let cur_idx = local_quarter_index(now_i);
        c.override_slots[cur_idx] = (256u16 - 70) as u8; // Discharge to 70%

        let mut latch = TargetLatch::default();
        let t0 = Instant::now();
        let block = current_slot_block(&c, now_i + 120, None);
        assert_eq!(block, SlotBlockKey::DischargeTarget(70));

        // 1. Hit 70.0% -> latches.
        let (latched, _) = latch.step(block, 70.0, -900.0, 4.0, false, t0);
        assert!(latched);

        // 2. After sleeping, BMS voltage recovery bumps SoC to 70.33% (> 70.0%).
        let (latched, _) = latch.step(block, 70.33, 0.0, 4.0, true, t0 + Duration::from_secs(60));
        assert!(latched, "0.33% discharge rebound must stay latched");

        let mut s_rebound = st_with(70.33);
        s_rebound.battery.modules = 3;
        // Must stay asleep mid-slot AND inside the 60 s pre-wake window before Idle!
        assert!(
            should_sleep_latched(&c, &s_rebound, now_i + 180, None, 0, latched, block),
            "latched discharge target must stay asleep on +0.33% BMS rebound"
        );
        assert!(
            should_sleep_latched(&c, &s_rebound, now_i + 870, None, 0, latched, block),
            "latched discharge target followed by Idle must NOT pre-wake"
        );

        // 3. Optimizer replan ChargeToFull -> IdleSleep -> ChargeToFull at 100% -> 99.33% keeps latch.
        let mut opt_latch = TargetLatch::default();
        assert!(opt_latch.step(SlotBlockKey::ChargeToFull, 100.0, 200.0, 4.0, false, t0).0);
        assert!(!opt_latch.step(SlotBlockKey::IdleSleep, 100.0, 0.0, 4.0, true, t0 + Duration::from_secs(2)).0);
        assert!(
            opt_latch.step(SlotBlockKey::ChargeToFull, 99.33, 0.0, 4.0, true, t0 + Duration::from_secs(10)).0,
            "visiting IdleSleep during optimizer replan must not wipe 100% charge latch"
        );
    }

    #[test]
    fn slot_101_cover_house_uses_active_discharge_follow() {
        let mut cfg = crate::config::PolicyConfig::default();
        cfg.mode = "auto".into();
        cfg.reserve_percent = 5.0;
        cfg.override_slots = vec![101u8; 96];
        let mut st = State::default();
        st.battery.soc_percent = 50.0;
        assert!(is_active_discharge_slot(&cfg, &st, 1_700_000_000, None));
        st.battery.soc_percent = 5.0;
        assert!(!is_active_discharge_slot(&cfg, &st, 1_700_000_000, None));
    }

    #[test]
    fn pack_soc_spread_and_post_wake_grace() {
        let mut st = State::default();
        assert_eq!(pack_soc_spread(&st), 0);
        st.can.batteries.push(crate::telemetry::CanBattery {
            soc_percent: 72,
            ..Default::default()
        });
        st.can.batteries.push(crate::telemetry::CanBattery {
            soc_percent: 82,
            ..Default::default()
        });
        assert_eq!(pack_soc_spread(&st), 10);

        // Post-wake grace prevents bat_scale=0 sawtooth when CAN battery_w lags at 46 W.
        let mut c = PolicyConfig::default();
        c.fuse_limit_a = 20.5;
        c.fuse_margin_a = 1.0;
        st.meter.available = true;
        st.meter.updated_at = 1002;
        st.meter.voltage_v = [230.0; 3];
        st.meter.current_a = [10.0, 10.0, 10.0];
        st.meter.power_w = [2300, 2300, 2300];
        st.battery.modules = 3;
        st.battery.power_w = 46.0;
        st.updated_at = 1002;
        let (no_grace, _, _) =
            balance_charge_per_phase(&c, [0, 1, 2], &st, 1002, 10_800, [1800, 1800, 1800], false);
        let (with_grace, _, _) =
            balance_charge_per_phase(&c, [0, 1, 2], &st, 1002, 10_800, [1800, 1800, 1800], true);
        assert!(
            with_grace[0] > no_grace[0],
            "post-wake grace should preserve headroom: with={with_grace:?} vs without={no_grace:?}"
        );
    }
}
