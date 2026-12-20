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
    /// The manual "charge now" timer. The bridge role has none.
    fn boost(&self) -> Option<&crate::boost::BoostStore> {
        None
    }
    /// The hard safety limits. The bridge role has none.
    fn hard_limits(&self) -> Option<&crate::hardlimits::LimitStore> {
        None
    }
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
    /// Meter phase (`0=L1, 1=L2, 2=L3`) fed by each configured inverter port
    /// in `hardware.inverter_ports` order.
    fn inverter_phases(&self) -> [u8; 3] {
        [0, 1, 2]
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
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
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
        let e = Arc::new(Engine {
            src,
            telem,
            act,
            sleep,
        });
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
        // Paces the closed discharge loop independent of plant speed/gain.
        let mut follow = FollowLoop::default();
        // Measured housekeeping bleed (W the battery loses at setpoint 0),
        // EMA over ~20 ticks. Fed to the optimizer for hold decisions.
        let mut bleed_ema: f64 = 0.0;
        // Main fuse guard: fallback for non-3-phase / symmetric setups.
        let mut fuse_guard = crate::fuse::FuseGuard::default();
        // Recent fuse headroom the planner counts on (fuse.rs).
        let mut charge_room = crate::fuse::ChargeRoom::default();
        // Replan cache: the plan is recomputed only when its inputs move
        // (slot boundary, new prices/forecast, SOC drift, config change).
        let mut plan_cache: Option<(PlanKey, crate::optimizer::Plan)> = None;
        // Last tick's balancing-window state, for the open/close events.
        let mut bal_prev = false;
        // Daylight gate: the single PV-vs-overhead thermostat for the
        // inverter switches.
        let mut pv_gate = DaylightGate::default();
        let mut recharging = false;
        let mut boosting = false;
        let mut reserve_recharge = crate::reserve::ReserveRecharge::default();
        // Per-phase split of the setpoint (phasebal.rs) for fallback modes.
        let mut phases = crate::phasebal::PhaseBalancer::default();
        let mut last_split: Option<[i32; 3]> = None;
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
            let limits = self.src.hard_limits();
            if let Some(limits) = limits {
                limits.current().apply_to_policy(&mut cfg);
            }
            if !cfg.enabled {
                continue;
            }
            let st = self.telem.current();
            let now = crate::telemetry::now_unix();
            charge_room.note(now, crate::fuse::headroom_w(&cfg.fuse_guard, &st, now));
            // A setpoint stays latched in the inverters, so this runs even
            // when the policy is off, asleep or hands-off.
            let latched_w = self.act.status().confirmed_w;
            if limits.is_some_and(|l| l.current().breached(&st, now, latched_w)) {
                self.act
                    .apply_safety(0, "hard limit: battery level limit reached");
                last_sent = None;
            }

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
                    self.act
                        .apply(0, "one-shot override expired: stop setpoint");
                    last_sent = None;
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
            let hard_max_soc = limits.map(|l| l.current().max_soc_percent).unwrap_or(100.0);
            if cfg.optimizer.max_soc_percent < 100.0 && hard_max_soc >= 99.5 {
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
                    cfg.optimizer.max_soc_percent = hard_max_soc.min(100.0);
                }
            } else if spread_bal_active {
                spread_bal_active = false;
            }

            // Watchdog: stale telemetry with an active policy is unsafe.
            let stale = now.saturating_sub(st.updated_at) > control.watchdog_secs;
            if stale && (cfg.mode != "auto" || boosting) {
                self.telem.add_event(
                    "error",
                    "policy",
                    format!(
                        "watchdog: telemetry stale {}s with mode={} — setpoint 0",
                        now.saturating_sub(st.updated_at),
                        cfg.mode
                    ),
                );
                if last_sent != Some(0) {
                    last_sent = Some(0);
                    ticks_since_send = 0;
                    self.act.apply(0, "watchdog: stale telemetry");
                }
                self.update_policy_state("watchdog", 0);
                plan_cache = None;
                continue;
            }

            // Manual "emergency charge" (its own file; see boost.rs).
            let boost_until = self
                .src
                .boost()
                .and_then(|b| b.active_until(now))
                .filter(|_| cfg.enabled);
            // The charge setpoint stays latched in the inverters, and the
            // normal path may not write (auto mode, sleep, policy off).
            if boosting && boost_until.is_none() {
                self.act.apply_safety(0, "manual charge ended");
                last_sent = None;
            }
            boosting = boost_until.is_some();
            self.telem
                .update(|s| s.policy.boost_until = boost_until.unwrap_or(0));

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
            let post_wake_grace = wake_at.is_some_and(|t| t.elapsed() < Duration::from_secs(25));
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
            // Sleep mode: the plan's sleep slots switch the inverters off.
            let mut want_sleep = false;
            // Reason shown while a sleep (planned or doze) replaces the
            // setpoint; the doze overrides it when it fires.
            let mut sleep_why = "planned slot, inverters off".to_string();
            // Sun-up at the site's location, computed in the optimize branch.
            let mut sun_up = false;
            // A non-sleep slot starts within the pre-wake window (the
            // inverters need ~25 s to boot before their slot).
            let mut wake_soon = false;
            // A schedule override is a hard constraint and keeps the unit awake.
            let mut override_active = false;
            // Whether this tick follows the house, and the within-slot
            // balancing offset in its setpoint.
            let mut balance;
            if cfg.mode == "optimize" {
                // Don't act until we have a real SOC (CAN/battery present);
                // otherwise the optimizer sees 0% and only wants to charge.
                if st.battery.modules == 0 && st.battery.capacity_wh == 0.0 {
                    self.update_policy_state("warming up: no battery data yet", 0);
                    last_sent = None;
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
                        let forecast = self.src.history_dir().map(|d| {
                            crate::loadforecast::from_dir_with(&d, &cfg.optimizer.load_temp)
                        });
                        if let Some(f) = &forecast {
                            let info = crate::loadforecast::summarize(
                                f,
                                now as i64,
                                planning_load_w(&st),
                                1.0 + cfg.optimizer.load_margin_percent.max(0.0) / 100.0,
                            );
                            self.telem.update(|s| s.policy.load_forecast = info);
                        }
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
                let (w, r, b) = current_action(&plan, &cfg, &st);
                balance = b;
                let now_i = now as i64;
                opt_now = plan
                    .slots
                    .iter()
                    .find(|s| s.start <= now_i && s.start + 900 > now_i)
                    .map(|s| (s.intent, s.price))
                    .or(Some((plan.now_intent, 0.0)));
                // A schedule override is a hard constraint: the active
                // slot's action beats the optimizer's plan.
                override_active = schedule_slot(&cfg, now as i64).is_some();
                let (w, r) = match schedule_slot(&cfg, now as i64)
                    .and_then(|s| override_setpoint(&cfg, &st, s))
                {
                    Some((ow, or)) => {
                        balance = Balance::default();
                        (ow, or)
                    }
                    None => (w, r),
                };
                // Sleep: only the plan's sleep slots qualify. An active
                // schedule override keeps the unit awake, as does the
                // pre-wake window before the next non-sleep slot (the
                // inverters need ~25 s to boot and answer Modbus again).
                // The absolute-min floor deliberately does NOT block
                // sleep: a sleeping battery loses nothing at all, which
                // is a better defence than the grid-paid hold — the hold
                // only runs in awake slots.
                if self.sleep.is_some() && cfg.sleep.enabled {
                    let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
                    let cur = plan
                        .slots
                        .iter()
                        .find(|s| s.start <= now_i && s.start + 900 > now_i);
                    let mut prewake = false;
                    if let Some(c) = cur {
                        let end = c.start + 900;
                        if end - now_i <= cfg.sleep.prewake_secs as i64 {
                            prewake = plan
                                .slots
                                .iter()
                                .find(|s| s.start >= end)
                                .map(|n| n.intent != crate::optimizer::Intent::Sleep)
                                .unwrap_or(false);
                        }
                    }
                    want_sleep = cur
                        .map(|c| c.intent == crate::optimizer::Intent::Sleep)
                        .unwrap_or(false)
                        && !override_active
                        && have_battery
                        && !prewake;
                }
                sun_up = self
                    .src
                    .site()
                    .map(|s| {
                        crate::solar::sun_position(now as i64, s.latitude, s.longitude).0 < 85.0
                    })
                    .unwrap_or(false);
                // The daylight gate needs the same boot lead time before a
                // non-sleep slot as a planned sleep does.
                wake_soon = plan.slots.iter().any(|s| {
                    s.intent != crate::optimizer::Intent::Sleep
                        && s.start >= now_i
                        && s.start - now_i <= cfg.sleep.prewake_secs as i64
                });
                setpoint_w = w;
                reason = r;
                active_plan = Some(plan.clone());
                self.telem.update(|s| s.policy.plan = plan);
            } else {
                plan_cache = None;
                let (w, r, b) = compute_setpoint_balanced(&cfg, &st, now);
                balance = b;
                setpoint_w = w;
                reason = r;
            }
            let followed_w = setpoint_w;
            // Absolute-minimum defence, applied to whatever the mode/plan
            // produced. Mode "auto" is hands-off (no writes at all); the
            // watchdog above still wins with setpoint 0.
            recharging = cfg.mode != "auto" && recharge_wanted(recharging, &cfg, &st);
            let (setpoint_w, reason) = if cfg.mode == "auto" {
                (setpoint_w, reason)
            } else if recharging {
                emergency_recharge(&cfg, &st, bleed_ema, setpoint_w, reason)
            } else {
                defend_absolute_min(&cfg, &st, bleed_ema, setpoint_w, reason)
            };
            // Let the battery sink a little below the reserve, then bring it back
            // in the cheapest quarter-hours (or at once) instead of trickling.
            // (Ported from Hannes Westman's fork.)
            let reserve_prices: Vec<(u64, f64)> = st
                .prices
                .next_slots
                .iter()
                .map(|s| (s.start, s.eur_kwh))
                .collect();
            let reserve_charge = if cfg.mode == "auto" {
                None
            } else {
                reserve_recharge.step(
                    &cfg.reserve_recharge,
                    &crate::reserve::Inputs {
                        reserve_percent: cfg.reserve_percent,
                        charge_limit_w: cfg.charge_limit(),
                        soc_percent: st.battery.soc_percent,
                        capacity_wh: st.battery.capacity_wh,
                        prices: &reserve_prices,
                        now,
                    },
                )
            };
            let reserving = reserve_charge.is_some();
            let (setpoint_w, reason) = match reserve_charge {
                // A larger charge that the plan already asks for is kept.
                Some(d) if setpoint_w < d.power_w => (d.power_w, d.reason),
                _ => (setpoint_w, reason),
            };
            // A manual charge beats everything the mode, plan or schedule say.
            let (mut setpoint_w, mut reason) = if boosting {
                crate::boost::setpoint(&cfg, &st, &reason)
            } else {
                (setpoint_w, reason)
            };
            // Target-latch + 99.67% top-balance taper completion (eliminates
            // 100% sleep/wake relay chatter on 0.33% BMS voltage relaxation and
            // prevents getting stuck oscillating at 99.67% balancing taper).
            let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
            let block_key = current_slot_block(&cfg, now as i64, active_plan.as_ref());
            let (latched, latch_reason) = if have_battery && !boosting && !recharging && !reserving
            {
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
            if latched {
                setpoint_w = 0;
                if let Some(lr) = latch_reason {
                    reason = lr.to_string();
                }
            }
            // Emergency sleep at SoC <= 3.0% in non-charging modes (always
            // bypasses sleep toggle cooldown; charging modes may wake at <= 3%).
            let emergency_sleep = self.sleep.is_some()
                && cfg.sleep.enabled
                && have_battery
                && !block_key.is_charging()
                && !boosting
                && !recharging
                && !reserving
                && st.battery.soc_percent <= EMERGENCY_SLEEP_SOC;
            if emergency_sleep {
                setpoint_w = 0;
                want_sleep = true;
                sleep_why = format!(
                    "emergency sleep: SoC {:.1}% <= {:.1}%",
                    st.battery.soc_percent, EMERGENCY_SLEEP_SOC
                );
            }
            // Extended smart sleep: also allow sleeping on idle mode, scheduled
            // idle overrides, min-SoC halted discharge, and reached/latched
            // charge slots (never mid-slot during an active discharge while
            // above the SoC floor). Respects smart pre-wake before active slots
            // (skipping pre-wake if the next slot is the same already-latched block).
            if self.sleep.is_some()
                && cfg.sleep.enabled
                && !want_sleep
                && !recharging
                && !boosting
                && !reserving
                && should_sleep_idle(
                    &cfg,
                    &st,
                    now as i64,
                    active_plan.as_ref(),
                    setpoint_w,
                    latched,
                    block_key,
                )
            {
                want_sleep = true;
                sleep_why = if let Some(lr) = latch_reason {
                    format!("{lr}, inverters off")
                } else if st.battery.soc_percent <= discharge_floor(&cfg) {
                    "min SoC reached, inverters off".to_string()
                } else {
                    "idle slot, inverters off".to_string()
                };
            }
            // Both kinds of forced charge need the inverters, so they beat sleep.
            let mut want_sleep = want_sleep && !recharging && !boosting && !reserving;
            let sleep_bypass_cooldown = emergency_sleep
                || boosting
                || recharging
                || (block_key.is_charging()
                    && have_battery
                    && st.battery.soc_percent <= EMERGENCY_SLEEP_SOC);
            // Daylight gate: the single PV-vs-overhead thermostat for the
            // inverter switches. Run beats a planned sleep onto harvestable
            // PV (the measured surplus is stored); Doze switches an idle unit
            // off when PV sits under the inverters' own overhead; Abstain
            // leaves the decision to the plan.
            let idle_now = setpoint_w == 0
                && !recharging
                && !boosting
                && !reserving
                && !override_active
                && cfg.mode == "optimize";
            match pv_gate.decide(
                &cfg.sleep,
                &GateCtx {
                    sun_up,
                    planned_sleep: want_sleep,
                    wake_soon,
                    idle: idle_now,
                },
                st.pv.power_w,
                now,
            ) {
                Gate::Run(why) => {
                    balance = Balance::default();
                    want_sleep = false;
                    setpoint_w = wake_setpoint(&cfg, &st);
                    reason = why;
                }
                Gate::Doze(why) => {
                    want_sleep = true;
                    sleep_why = why;
                }
                Gate::Abstain => {}
            }
            // Sleeping replaces whatever the defence produced: a sleeping
            // battery loses nothing, so it needs no grid-paid hold — sleep
            // IS the absolute-min defence while it lasts.
            let (setpoint_w, reason) = if want_sleep {
                (0, format!("sleep: {sleep_why}"))
            } else {
                (setpoint_w, reason)
            };
            // Resolved inverter-port -> meter-phase mapping (re-keyed onto live
            // bus attach order so a late-reattached port always maps right).
            let inv_phases = self.act.resolve_phase_map(&self.src.inverter_phases());

            // Asymmetric per-phase fuse balancing + 1.20x melting-fuse hard
            // spike cutoff (preferred whenever fuse_limit_a > 0 or fuse_guard
            // is enabled with a meter; falls back to upstream FuseGuard if off).
            let mut per_phase_target: Option<[i32; 3]> = None;
            let mut emergency_spike = false;
            let pending_meter_w: [i32; 3];
            let (fuse_active, fuse_target_a, fuse_hard_spike_a) = if cfg.fuse_limit_a > 0.0 {
                (
                    true,
                    (cfg.fuse_limit_a - cfg.fuse_margin_a.max(0.0)).max(1.0),
                    cfg.fuse_limit_a * 1.20,
                )
            } else if cfg.fuse_guard.enabled {
                (
                    true,
                    cfg.fuse_guard.limit_a().max(1.0),
                    f64::from(cfg.fuse_guard.main_fuse_a) * 1.20,
                )
            } else {
                (false, 0.0, 0.0)
            };
            let wanted_w = setpoint_w;
            let (setpoint_w, reason, mut fuse) =
                if !want_sleep && !latched && ready && setpoint_w > 0 && fuse_active {
                    let (_, mut meter_w, note) = balance_charge_per_phase(
                        fuse_target_a,
                        fuse_hard_spike_a,
                        inv_phases,
                        &st,
                        now,
                        setpoint_w,
                        prev_meter_w,
                        post_wake_grace,
                    );
                    let meter_ok = st.meter.available
                        && now.saturating_sub(st.meter.updated_at) <= 30
                        && st.meter.voltage_v.iter().all(|v| *v >= 150.0);
                    if note == Some("fuse: hard spike >120% -> 0 W") {
                        spike_hold_until = now.saturating_add(6);
                        prev_meter_w = [0, 0, 0];
                        pending_meter_w = [0, 0, 0];
                        per_phase_target = Some([0, 0, 0]);
                        emergency_spike = true;
                        let fs = crate::telemetry::FuseStatus {
                            enabled: true,
                            limit_a: fuse_target_a,
                            meter_ok,
                            phase_a: st.meter.current_a,
                            limiting: true,
                            planning_charge_w: charge_room.planning_w(),
                        };
                        (0, format!("{reason}; fuse: hard spike >120% -> 0 W"), fs)
                    } else if now < spike_hold_until {
                        prev_meter_w = [0, 0, 0];
                        pending_meter_w = [0, 0, 0];
                        per_phase_target = Some([0, 0, 0]);
                        let fs = crate::telemetry::FuseStatus {
                            enabled: true,
                            limit_a: fuse_target_a,
                            meter_ok,
                            phase_a: st.meter.current_a,
                            limiting: true,
                            planning_charge_w: charge_room.planning_w(),
                        };
                        (0, format!("{reason}; fuse: post-spike hold 0 W"), fs)
                    } else {
                        const MAX_UP_STEP_W: i32 = 600;
                        for p in 0..3 {
                            let cap_up = prev_meter_w[p].max(0).saturating_add(MAX_UP_STEP_W);
                            if meter_w[p] > cap_up {
                                meter_w[p] = cap_up;
                            }
                        }
                        let inv_w: [i32; 3] =
                            std::array::from_fn(|port| meter_w[(inv_phases[port] as usize).min(2)]);
                        let total_w: i32 = inv_w.iter().sum();
                        pending_meter_w = meter_w;
                        per_phase_target = Some(inv_w);
                        let r = match note {
                            Some(n) => format!("{reason}; {n}"),
                            None => reason,
                        };
                        let fs = crate::telemetry::FuseStatus {
                            enabled: true,
                            limit_a: fuse_target_a,
                            meter_ok,
                            phase_a: st.meter.current_a,
                            limiting: total_w < wanted_w,
                            planning_charge_w: charge_room.planning_w(),
                        };
                        (total_w, r, fs)
                    }
                } else {
                    prev_meter_w = [0, 0, 0];
                    pending_meter_w = [0, 0, 0];
                    let (w, mut f) = fuse_guard.limit(&cfg.fuse_guard, &st, wanted_w, now);
                    f.planning_charge_w = charge_room.planning_w();
                    if cfg.fuse_limit_a > 0.0 {
                        f.enabled = true;
                        f.limit_a = fuse_target_a;
                    }
                    let r = if w < wanted_w {
                        format!("fuse guard: {wanted_w} W held to {w} W; {reason}")
                    } else {
                        reason
                    };
                    (w, r, f)
                };
            let _ = &mut fuse;
            // Hard limits, after everything that can ask for power.
            let (setpoint_w, reason) = match limits {
                Some(limits) => {
                    let soc = crate::hardlimits::usable_soc(&st, now);
                    match limits.gate(setpoint_w, soc) {
                        (w, Some(why)) => {
                            if w == 0 {
                                per_phase_target = per_phase_target.map(|_| [0, 0, 0]);
                            }
                            (
                                w,
                                format!(
                                    "hard limit ({why}): {setpoint_w} W held to {w} W; {reason}"
                                ),
                            )
                        }
                        (w, None) => (w, reason),
                    }
                }
                None => (setpoint_w, reason),
            };
            if let Some(sc) = &self.sleep {
                sc.set_desired_with_bypass(want_sleep, &reason, sleep_bypass_cooldown);
            }
            let cs = self.act.status();
            // Closed-loop 2 s damped discharge load-following with anti-windup,
            // CAN-lag-proof ceiling, effect-gated pacing (`FollowLoop`), and
            // asymmetric per-phase allocation across the 3 inverters.
            let mut follow_note: Option<(f64, i32)> = None;
            let mut active_discharge_follow = false;
            let setpoint_w = if !want_sleep
                && !latched
                && ready
                && !recharging
                && !boosting
                && !reserving
                && !cfg.optimizer.sell_from_battery
                && st.meter.available
                && now.saturating_sub(st.meter.updated_at) <= 15
                && is_active_discharge_slot(&cfg, &st, now as i64, active_plan.as_ref())
            {
                active_discharge_follow = true;
                let base_sp = cs.confirmed_w.filter(|&w| w <= 0).unwrap_or(0);
                let avg_grid = if st.meter.net_w_avg != 0.0 || st.grid.net_w == 0.0 {
                    st.meter.net_w_avg
                } else {
                    st.grid.net_w
                };
                let ev_exclude_w = if cfg.optimizer.ev_no_discharge && st.vehicle_w > 100.0 {
                    st.vehicle_w
                } else {
                    0.0
                };
                let slot_off = if balance.aim {
                    balance.offset_w as f64
                } else {
                    0.0
                };
                let offset_w = ev_exclude_w + slot_off;
                match follow.gate(
                    ticks_since_send,
                    last_sent.is_some(),
                    st.meter.net_w - offset_w,
                    avg_grid - offset_w,
                ) {
                    None => {
                        if last_sent_phases.is_some() {
                            per_phase_target = last_sent_phases;
                        }
                        last_sent.unwrap_or(0)
                    }
                    Some(grid_signal) => {
                        let dis_cap = match limits {
                            Some(l) => cfg.discharge_limit().min(l.current().max_power_w),
                            None => cfg.discharge_limit(),
                        };
                        let sp_w = discharge_follow_guarded(
                            base_sp,
                            grid_signal,
                            st.battery.power_w,
                            dis_cap,
                            post_wake_grace,
                            follow.scale(),
                        );
                        follow_note = Some((grid_signal, sp_w - base_sp));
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
                                let has_ev_phases = st.ev.current_a.iter().any(|&a| a > 0.05);
                                for p in 0..3 {
                                    let ev_p = if has_ev_phases {
                                        (st.ev.voltage_v[p] * st.ev.current_a[p]).max(0.0)
                                    } else {
                                        st.vehicle_w / 3.0
                                    };
                                    phase_grid_w[p] -= ev_p;
                                }
                            }
                            let prev_inv_sp = if st.battery.power_w > -50.0 {
                                [0, 0, 0]
                            } else {
                                cs.confirmed_per_phase.unwrap_or([0, 0, 0])
                            };
                            let inv_w = allocate_per_phase_discharge(
                                sp_w,
                                phase_grid_w,
                                prev_inv_sp,
                                inv_phases,
                                crate::regs::hs_control::POWER_LIMIT_ABS_MAX,
                            );
                            per_phase_target = Some(inv_w);
                        } else {
                            per_phase_target = Some([0, 0, 0]);
                        }
                        sp_w
                    }
                }
            } else {
                follow.reset();
                setpoint_w
            };
            // Clamp policy output to 0 W whenever the inverters are not yet
            // Modbus-ready (sleeping, grace period to activate, pre-sleep
            // draining, or waking/booting). SleepController owns the pre-sleep
            // 0 W unload write and the contactor switches.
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
            let summary = plain_summary(&cfg, &st, setpoint_w, &reason, opt_now);
            // Anything that replaced the followed setpoint (forced charge,
            // sleep, fuse or hard limit) ends the zero aim for this tick.
            if recharging
                || boosting
                || reserving
                || want_sleep
                || (!active_discharge_follow && setpoint_w != followed_w)
            {
                balance = Balance::default();
            }
            self.telem.update(|s| {
                s.policy.zero_aim = balance.aim || active_discharge_follow;
                s.policy.slot_balance_w = balance.offset_w;
                s.policy.mode = cfg.mode.clone();
                s.policy.planner = cfg.optimizer.planner.clone();
                s.policy.setpoint_w = setpoint_w;
                s.policy.reason = reason.clone();
                s.policy.summary = summary;
                s.policy.self_consumption_w = bleed_ema;
                s.policy.fuse = fuse;
                s.control.writes_enabled = cs.writes_enabled;
                s.control.write_count = cs.write_count;
                s.control.last_result = cs.last_result.clone();
                s.control.last_plain = cs.last_plain.clone();
                s.control.snapshot_taken = cs.snapshot_taken;
            });
            if !boosting
                && cfg.mode == "auto"
                && cfg.override_slots.is_empty()
                && cfg.override_default == 0x80
            {
                last_sent = None;
                last_sent_phases = None;
                continue;
            }
            if want_sleep || !ready {
                // No policy setpoint writes while sleeping, draining to sleep,
                // waiting out a grace period, or booting after wake. Clearing
                // `last_sent` makes the first ready tick write fresh.
                self.act.poke();
                last_sent = None;
                last_sent_phases = None;
                prev_meter_w = [0, 0, 0];
                continue;
            }
            let reg = setpoint_w;
            // Fallback to MCU battery.temp_c (or NaN -> 20 C default) when CAN
            // pack temps have not populated yet so derate.rs never false-blocks
            // charging on uninitialized 0.0 C.
            let (t_min_c, t_max_c) = if st.battery.temp_min_c == 0.0
                && st.battery.temp_max_c == 0.0
                && (st.battery.temp_c > 0.5 || st.battery.modules == 0)
            {
                if st.battery.temp_c > 0.0 {
                    (st.battery.temp_c, st.battery.temp_c)
                } else {
                    (f64::NAN, f64::NAN)
                }
            } else {
                (st.battery.temp_min_c, st.battery.temp_max_c)
            };
            let derate_args = |watts: i32| {
                crate::derate::apply(
                    &cfg.derate,
                    watts,
                    st.battery.soc_percent,
                    t_min_c,
                    t_max_c,
                    st.battery.cell_min_mv,
                    st.battery.charge_blocked,
                    &crate::derate::DerateSource::Policy,
                )
            };
            let verdict = if active_discharge_follow && reg < 0 {
                // A closed house-following loop treats the discharge derate as
                // a power CAP, not a gain: scaling its output by e.g. 0.8 would
                // leave a standing grid import of (1 - f) / f of the load.
                let mut full = crate::derate::apply_current_caps(
                    &cfg.derate,
                    derate_args(-cfg.discharge_limit()),
                    &st,
                    now,
                );
                let cap_w = full.watts.unsigned_abs() as i32;
                full.watts = reg.max(-cap_w);
                full.clamped = full.watts != reg;
                full
            } else {
                crate::derate::apply_current_caps(&cfg.derate, derate_args(reg), &st, now)
            };
            let applied = verdict.watts;
            if verdict.clamped {
                if let Some(ref mut inv_w) = per_phase_target {
                    let sum: i32 = inv_w.iter().sum();
                    if applied == 0 || sum == 0 {
                        *inv_w = [0, 0, 0];
                    } else {
                        let scale = applied as f64 / sum as f64;
                        for w in inv_w.iter_mut() {
                            *w = (*w as f64 * scale).round() as i32;
                        }
                    }
                }
            }
            self.telem.update(|s| {
                s.derate.enabled = cfg.derate.enabled;
                s.derate.level = verdict.level_percent();
                s.derate.charge_percent =
                    (verdict.charge_factor * 100.0).round().clamp(0.0, 100.0) as i32;
                s.derate.discharge_percent =
                    (verdict.discharge_factor * 100.0).round().clamp(0.0, 100.0) as i32;
                s.derate.charge_blocked = verdict.charge_blocked;
                s.derate.discharge_blocked = verdict.discharge_blocked;
                s.derate.requested_w = reg;
                s.derate.applied_w = applied;
                s.derate.limit = verdict.summary();
            });
            if verdict.clamped {
                self.telem.add_event(
                    "warn",
                    "derate",
                    format!(
                        "setpoint derated {} -> {} W: {}",
                        reg,
                        applied,
                        verdict.summary()
                    ),
                );
            }
            let reg = applied;
            self.act.poke();
            let verified = if let Some(sent_pp) = last_sent_phases {
                // A bank that is not fully on the bus (silent inverter) is
                // written as one uniform total and only confirms the total.
                cs.confirmed_per_phase == Some(sent_pp)
                    || (cs.confirmed_per_phase.is_none() && cs.confirmed_w == last_sent)
            } else {
                match last_sent {
                    Some(sent) => cs.confirmed_w == Some(sent),
                    None => cs.confirmed_w == Some(reg),
                }
            };
            let retry_ticks = if reg == 0 { 1 } else { 5 };
            let retry = control.writes_enabled && !verified && ticks_since_send >= retry_ticks;
            let keepalive_ticks = (control.keepalive_secs / 2).max(1) as u32;

            if emergency_spike {
                last_sent = Some(0);
                last_sent_phases = Some([0, 0, 0]);
                prev_meter_w = [0, 0, 0];
                ticks_since_send = 0;
                self.telem
                    .update(|s| s.policy.phase_setpoints_w = vec![0, 0, 0]);
                self.act.apply_safety(0, &reason);
                continue;
            }

            if let Some(inv_w) = per_phase_target {
                let mut meter_phase_sp = [0i32; 3];
                for port in 0..3 {
                    meter_phase_sp[(inv_phases[port] as usize).min(2)] = inv_w[port];
                }
                self.telem
                    .update(|s| s.policy.phase_setpoints_w = meter_phase_sp.to_vec());
                if active_discharge_follow {
                    // Two-stage write deadband: 20 W / 40 W for first 16 s (8
                    // ticks) to prevent transient chatter, then 8 W / 15 W in
                    // quiet steady state so slow drift trims cleanly to ±5 W.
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
                        if let Some((g, d)) = follow_note {
                            follow.on_write(g, d);
                        }
                        last_sent = Some(reg);
                        last_sent_phases = Some(inv_w);
                        ticks_since_send = 0;
                        self.act.apply_per_phase(inv_w, &reason);
                    }
                } else {
                    let (urgent_drop, minor_change) = match last_sent_phases {
                        None => (true, false),
                        Some(prev) => {
                            let urgent = (inv_w == [0, 0, 0] && prev != [0, 0, 0])
                                || (0..3).any(|i| prev[i] - inv_w[i] >= 150);
                            let minor = (0..3).any(|i| (inv_w[i] - prev[i]).abs() >= 50);
                            (urgent, minor)
                        }
                    };
                    let ready_for_minor = minor_change && ticks_since_send >= 4;
                    if urgent_drop
                        || ready_for_minor
                        || ticks_since_send >= keepalive_ticks
                        || retry
                    {
                        last_sent = Some(reg);
                        last_sent_phases = Some(inv_w);
                        prev_meter_w = pending_meter_w;
                        ticks_since_send = 0;
                        if inv_w == [0, 0, 0] && urgent_drop {
                            self.act.apply_safety(0, &reason);
                        } else {
                            self.act.apply_per_phase(inv_w, &reason);
                        }
                    }
                }
            } else {
                let mut split_cfg = cfg.phase_balance;
                split_cfg.inverter_phases = inv_phases;
                let split = phases.step(&split_cfg, &st.meter, reg, now);
                let split_moved = match (split, last_split) {
                    (Some(a), Some(b)) => (0..3).any(|i| (a[i] - b[i]).abs() >= SPLIT_STEP_W),
                    (None, None) => false,
                    _ => true,
                };
                self.telem.update(|s| {
                    s.policy.phase_setpoints_w = match split {
                        Some(o) => o.iter().map(|o| reg / 3 + o).collect(),
                        None => Vec::new(),
                    };
                });
                if last_sent != Some(reg)
                    || ticks_since_send >= keepalive_ticks
                    || retry
                    || split_moved
                {
                    last_sent = Some(reg);
                    last_sent_phases = None;
                    last_split = split;
                    ticks_since_send = 0;
                    match split {
                        Some(offsets) => {
                            self.act.apply_split(reg, offsets, &reason);
                            if split_moved {
                                phases.wrote(now);
                            }
                        }
                        None => self.act.apply(reg, &reason),
                    }
                }
            }
        }
    }

    fn update_policy_state(&self, mode: &str, setpoint: i32) {
        self.telem.update(|s| {
            s.policy.mode = mode.into();
            s.policy.setpoint_w = setpoint;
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
    /// Outdoor-temperature term of the load forecast: its settings and the
    /// age of the temperature forecast.
    load_temp: (bool, i64, i64, u64),
}

impl PlanKey {
    fn new(cfg: &crate::config::PolicyConfig, st: &crate::telemetry::State, now: u64) -> PlanKey {
        PlanKey {
            slot: now as i64 / 900,
            prices_at: st.prices.updated_at,
            solar_at: st.solar.updated_at,
            soc_bucket: (st.battery.soc_percent / 2.0) as i32,
            // Replan when the room under the fuses changes, too.
            charge_limit_w: planning_charge_limit_w(cfg, st),
            discharge_limit_w: cfg.discharge_limit_w,
            reserve_milli: (cfg.reserve_percent * 1000.0) as i32,
            sleep_min: if cfg.sleep.enabled {
                cfg.sleep.min_slots
            } else {
                0
            },
            balancing: full_charge_window(
                cfg.optimizer.full_charge_interval_days,
                cfg.optimizer.full_charge_last,
                now as i64,
                st.battery.soc_percent,
            )
            .0,
            load_temp: {
                let t = &cfg.optimizer.load_temp;
                (
                    t.enabled,
                    (t.w_per_degree * 10.0) as i64,
                    (t.below_c * 10.0) as i64,
                    if t.enabled {
                        crate::outtemp::updated_at()
                    } else {
                        0
                    },
                )
            },
        }
    }
}

/// The SOC floor no discharge may cross: the user reserve, but never
/// below the absolute minimum.
fn discharge_floor(p: &crate::config::PolicyConfig) -> f64 {
    p.reserve_percent.max(p.absolute_min_percent)
}

/// Local quarter-hour index (0..95) of a unix timestamp. The schedule
/// table is local time and repeats daily.
fn local_quarter_index(t: i64) -> usize {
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
                Some((
                    p.charge_limit(),
                    format!("schedule override: charge to {n:.0}% (soc {soc:.0}%)"),
                ))
            } else {
                Some((
                    0,
                    format!("schedule override: charge target {n:.0}% reached (soc {soc:.0}%)"),
                ))
            }
        }
        101 => {
            if soc > discharge_floor(p) {
                Some((
                    -p.discharge_limit(),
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
            if soc > target && soc > discharge_floor(p) {
                Some((
                    -p.discharge_limit(),
                    format!("schedule override: discharge to {target:.0}% (soc {soc:.0}%)"),
                ))
            } else {
                Some((
                    0,
                    format!("schedule override: discharge target {target:.0}% (soc {soc:.0}%)"),
                ))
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
/// Asymmetric per-phase battery charge balancer against `target_a` (continuous
/// limit) and `hard_spike_a` (`1.20x` melting-fuse hard spike cutoff).
/// `inv_phases[port]` is the meter phase (`0=L1, 1=L2, 2=L3`) fed by `port`.
/// Returns `(inverter_port_w, meter_phase_w, optional_note)`.
fn balance_charge_per_phase(
    target_a: f64,
    hard_spike_a: f64,
    inv_phases: [u8; 3],
    st: &crate::telemetry::State,
    now: u64,
    desired_total_w: i32,
    prev_meter_w: [i32; 3],
    post_wake_grace: bool,
) -> ([i32; 3], [i32; 3], Option<&'static str>) {
    const MAX_INV_W: i32 = 3600;
    if desired_total_w <= 0 || target_a <= 0.0 {
        let per = (desired_total_w / 3).clamp(-MAX_INV_W, MAX_INV_W);
        return ([per, per, per], [per, per, per], None);
    }

    let age = now.saturating_sub(st.meter.updated_at);
    if !st.meter.available || age > 30 {
        return ([0, 0, 0], [0, 0, 0], Some("fuse: meter stale >30s -> 0 W"));
    }
    if age > 15 {
        let prev_sum = prev_meter_w.iter().sum::<i32>().max(0);
        let cap = if prev_sum > 0 {
            prev_sum / 2
        } else {
            desired_total_w / 2
        };
        let per = (cap / 3).clamp(0, MAX_INV_W);
        return (
            [per, per, per],
            [per, per, per],
            Some("fuse: meter stale >15s -> 50%"),
        );
    }

    let mut voltages = [230.0f64; 3];
    let mut house_a = [0.0f64; 3];
    // Only reserve while the car has really started (or just been given a higher
    // target): a plugged-in but full car, or one not yet plugged in, draws nothing
    // and must not shrink the battery's headroom.
    let ev_reserved_a = if st.ev.enabled
        && st.ev.ready
        && now <= st.ev.ramp_until
        && (st.ev.session == "charging" || st.ev.session == "starting")
        && st.ev.target_current_a >= crate::ev::MIN_CURRENT_A
    {
        st.ev.target_current_a as f64
    } else {
        0.0
    };
    let prev_sum = prev_meter_w.iter().map(|&w| w.max(0)).sum::<i32>() as f64;
    // Ramp-lag protection: never subtract assumed `prev_meter_w` that is not
    // yet flowing in live `st.battery.power_w`. During the 25 s post-wake
    // inverter grid-sync grace (when CAN `battery.power_w` still lags near 0 W),
    // floor `bat_scale` at 0.85 while all phases are safely below `target_a + 1 A`
    // so simultaneous inverter wake + EV start ramps monotonically without sawtooth.
    let raw_bat_scale = if prev_sum > 0.0
        && st.battery.modules > 0
        && st.updated_at > 0
        && now.saturating_sub(st.updated_at) <= 15
    {
        (st.battery.power_w.max(0.0) / prev_sum).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let max_raw_grid_a = st.meter.current_a.iter().copied().fold(0.0f64, f64::max);
    let bat_scale =
        if post_wake_grace && st.battery.power_w < 100.0 && max_raw_grid_a <= target_a + 1.0 {
            raw_bat_scale.max(0.85)
        } else {
            raw_bat_scale
        };
    let has_ev_phases = st.ev.current_a.iter().any(|&a| a > 0.05);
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
        if hard_spike_a > 0.0 && grid_a > hard_spike_a {
            return ([0, 0, 0], [0, 0, 0], Some("fuse: hard spike >120% -> 0 W"));
        }
        let bat_a = (prev_meter_w[p].max(0) as f64 * bat_scale) / v;
        let ev_actual_a = if has_ev_phases {
            st.ev.current_a[p].max(0.0)
        } else if st.ev.charging_w > 50.0 {
            st.ev.charging_w / (3.0 * v)
        } else {
            0.0
        };
        let extra_ev_a = (ev_reserved_a - ev_actual_a).max(0.0);
        house_a[p] = grid_a - bat_a + extra_ev_a;
    }

    let mut headroom_w = [0i32; 3];
    for p in 0..3 {
        let avail_a = (target_a - house_a[p]).max(0.0);
        headroom_w[p] = (avail_a * voltages[p]).floor().clamp(0.0, MAX_INV_W as f64) as i32;
    }

    // Water-filling across phases with spare headroom.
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

    let inv_w: [i32; 3] = std::array::from_fn(|port| meter_w[(inv_phases[port] as usize).min(2)]);
    let throttled =
        meter_w.iter().sum::<i32>() < desired_total_w || meter_w.iter().any(|&w| w != meter_w[0]);
    let note = if throttled {
        Some("fuse: per-phase balanced")
    } else {
        None
    };
    (inv_w, meter_w, note)
}

/// Closed-loop adaptive damped discharge controller driven directly by the fast
/// 1 s B-sensor `grid_w` (+ = importing, - = exporting) and confirmed setpoint
/// `prev_sp` (<= 0 while discharging). `scale` (<= 1) divides the loop gain
/// when `FollowLoop` has measured a plant that responds more strongly than
/// expected or has started to ring.
fn discharge_follow_target(prev_sp: i32, grid_w: f64, limit_w: i32, scale: f64) -> i32 {
    let limit = limit_w.max(0);
    if limit == 0 {
        return 0;
    }
    if prev_sp >= 0 {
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
        let delta = (grid_w * alpha * scale).round() as i32;
        (prev_sp - delta).clamp(-limit, 0)
    }
}

/// Anti-windup wrapper around `discharge_follow_target`:
/// 1. While `cold_start` (first seconds after the inverters became ready),
///    holds the cold-start 88 % setpoint during the inverters' grid-sync
///    warm-up (`prev_sp < -150 && battery_w > -50.0`) so `0x0FD8` never winds
///    up to -10 kW. Outside that window the rule is off: a lagging CAN
///    `battery_w` must not make a healthy loop forget its setpoint (that
///    produced the 0 W steps of the 2026-12-17 oscillation).
/// 2. Caps magnitude at `max(grid_w + |battery_w| + 300 W, |effective_prev|)` so
///    slow CAN `battery_w` (~5 s lag) never chops a freshly confirmed step while
///    still preventing runaway windup.
fn discharge_follow_guarded(
    prev_sp: i32,
    grid_w: f64,
    battery_w: f64,
    limit_w: i32,
    cold_start: bool,
    scale: f64,
) -> i32 {
    let effective_prev = if cold_start && prev_sp < -150 && battery_w > -50.0 {
        0
    } else {
        prev_sp
    };
    let raw_cap = ((grid_w + (-battery_w).max(0.0)).max(0.0) + 300.0).round() as i32;
    let demand_cap = raw_cap.max((-effective_prev).max(0));
    let eff_limit = limit_w.max(0).min(demand_cap);
    discharge_follow_target(effective_prev, grid_w, eff_limit, scale)
}

/// Effect-gated, gain-adaptive pacing of the closed discharge loop.
///
/// The plain loop (`discharge_follow_guarded` every 1-2 ticks) is only stable
/// while the plant answers within ~1 tick with a gain near 1. Live on
/// 2026-12-17 (two of three inverters on the bus) the answer was slower and
/// stronger, and the loop rang between 0 and -1800 W every 8 s while burning
/// the whole write budget. This gate makes stability independent of the
/// plant: after a write it waits until the grid has actually moved by a
/// quarter of the expected change (dead time over) and settled, learns the
/// observed/expected ratio as plant gain (`k_hat`, divides the loop gain) and
/// backs the gain off further when it sees the write deltas alternate
/// (`osc`). `plant_bench/sim_follow_loop_v027.py` is the Python twin.
#[derive(Debug, Clone)]
struct FollowLoop {
    k_hat: f64,
    osc: f64,
    min_ticks: u32,
    deltas: [i32; 3],
    n_deltas: usize,
    quiet: u32,
    prev_g: Option<f64>,
    g_at_write: Option<f64>,
    cmd_delta: i32,
}

impl Default for FollowLoop {
    fn default() -> Self {
        FollowLoop {
            k_hat: 1.0,
            osc: 1.0,
            min_ticks: 2,
            deltas: [0; 3],
            n_deltas: 0,
            quiet: 0,
            prev_g: None,
            g_at_write: None,
            cmd_delta: 0,
        }
    }
}

impl FollowLoop {
    const MAX_TICKS: u32 = 8;
    const SETTLE_W: f64 = 90.0;
    const WAIT_DELTA_W: i32 = 150;

    /// Drop the per-write state (the loop is not in charge this tick); the
    /// learned plant gain is kept.
    fn reset(&mut self) {
        self.prev_g = None;
        self.g_at_write = None;
        self.cmd_delta = 0;
        self.n_deltas = 0;
        self.quiet = 0;
    }

    /// Loop gain divisor for `discharge_follow_guarded`.
    fn scale(&self) -> f64 {
        self.osc / self.k_hat.max(1.0)
    }

    /// `Some(grid_w)` when the loop may act this tick, `None` to hold.
    /// `ticks` = ticks since the last write, `written` = a write was made
    /// since the loop last started from scratch.
    fn gate(&mut self, ticks: u32, written: bool, net_w: f64, net_avg: f64) -> Option<f64> {
        // The 3 s average lags a load step: trust the instant sample then.
        let g = if ticks <= 1 || (net_w - net_avg).abs() > 300.0 {
            net_w
        } else {
            net_avg
        };
        if !written {
            self.reset();
            self.prev_g = Some(g);
            return Some(g);
        }
        let waiting = self.g_at_write.is_some() && self.cmd_delta.abs() >= Self::WAIT_DELTA_W;
        let settle_w = if waiting {
            Self::SETTLE_W.max(0.15 * f64::from(self.cmd_delta.abs()))
        } else {
            Self::SETTLE_W
        };
        let settled = self.prev_g.is_some_and(|p| (g - p).abs() <= settle_w);
        self.prev_g = Some(g);
        if ticks < self.min_ticks {
            return None;
        }
        if ticks < Self::MAX_TICKS {
            if waiting {
                let moved = g - self.g_at_write.unwrap_or(g);
                // Same sign as the command = the effect has arrived.
                if moved * f64::from(self.cmd_delta) <= 0.0
                    || moved.abs() < 0.25 * f64::from(self.cmd_delta.abs())
                {
                    return None;
                }
            }
            if !settled {
                return None;
            }
        }
        if waiting && ticks <= 12 {
            // The effect showed after `ticks` ticks: the next write may come
            // that early next time.
            self.min_ticks = if ticks <= 2 { 1 } else { 2 };
            let k_obs =
                ((g - self.g_at_write.unwrap_or(g)) / f64::from(self.cmd_delta)).clamp(0.4, 4.0);
            self.k_hat = 0.5 * self.k_hat + 0.5 * k_obs;
        }
        self.g_at_write = None;
        if g.abs() < 60.0 {
            self.quiet += 1;
            if self.quiet >= 3 {
                self.osc = (self.osc + 0.1).min(1.0);
                self.quiet = 0;
            }
        } else {
            self.quiet = 0;
        }
        Some(g)
    }

    /// Record a write of `delta` W made on grid reading `g`.
    fn on_write(&mut self, g: f64, delta: i32) {
        if self.n_deltas == 3 {
            self.deltas.rotate_left(1);
            self.deltas[2] = delta;
        } else {
            self.deltas[self.n_deltas] = delta;
            self.n_deltas += 1;
        }
        if self.n_deltas == 3
            && self.deltas.iter().all(|d| d.abs() > 80)
            && self.deltas[0].signum() != self.deltas[1].signum()
            && self.deltas[1].signum() != self.deltas[2].signum()
        {
            self.osc = (self.osc * 0.6).max(0.3);
        }
        self.g_at_write = Some(g);
        self.cmd_delta = delta;
    }
}

/// Distribute a 3-phase net discharge budget `total_sp_w` (`<= 0`) asymmetrically
/// across the 3 inverters `[inv0, inv1, inv2]`.
/// `inv_phases[port]` is the meter phase (`0=L1, 1=L2, 2=L3`) fed by `port`.
fn allocate_per_phase_discharge(
    total_sp_w: i32,
    phase_grid_w: [f64; 3],
    prev_inv_sp: [i32; 3],
    inv_phases: [u8; 3],
    per_phase_cap_w: i32,
) -> [i32; 3] {
    let cap_i = per_phase_cap_w.max(0);
    if total_sp_w >= 0 || cap_i == 0 {
        return [0, 0, 0];
    }
    let target_total = (-total_sp_w).min(cap_i * 3);
    let total_need = target_total as f64;
    let cap = cap_i as f64;

    let mut prev_grid_sp = [0i32; 3];
    for port in 0..3 {
        prev_grid_sp[(inv_phases[port] as usize).min(2)] = prev_inv_sp[port];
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
    let mut diff = target_total - grid_w.iter().sum::<i32>();
    while diff != 0 {
        let mut moved = false;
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

    std::array::from_fn(|port| -grid_w[(inv_phases[port] as usize).min(2)])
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

/// Extended smart sleep check: allows sleeping on idle mode, scheduled idle
/// overrides, min-SoC halted discharge, and reached-target charge slots while
/// never sleeping mid-slot during an active discharge or within `prewake_secs`
/// of an actually active next slot.
fn should_sleep_idle(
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
    // A latched target (reached discharge floor/target) may sleep even though
    // the discharge slot is still active.
    if !latched && is_active_discharge_slot(cfg, st, now_i, plan) {
        return false;
    }
    let slot_end = now_i - now_i.rem_euclid(900) + 900;
    let mut prewake = false;
    // Skip pre-wake when the next slot continues the same already-latched
    // block (a +0.33% BMS SoC rebound must not wake a latched target).
    let same_latched_next = latched && current_slot_block(cfg, slot_end, plan) == block_key;
    if slot_end - now_i <= cfg.sleep.prewake_secs as i64 && !same_latched_next {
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
    !prewake
}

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
    let hold = hold_power_w(p, bleed_ema);
    (
        hold,
        format!(
            "absolute-min defence: soc={:.1}% <= {floor:.0}%, hold +{hold}W (was: {reason})",
            st.battery.soc_percent
        ),
    )
}

/// Charge power that only offsets the housekeeping bleed.
fn hold_power_w(p: &crate::config::PolicyConfig, bleed_ema: f64) -> i32 {
    let bleed = if p.optimizer.self_consumption_w > 0.0 {
        p.optimizer.self_consumption_w
    } else {
        bleed_ema
    };
    (if bleed > 0.0 {
        bleed.ceil() as i32
    } else {
        200
    })
    .max(50)
}

/// SoC an emergency recharge runs up to.
fn recharge_target_percent(p: &crate::config::PolicyConfig) -> f64 {
    (p.absolute_min_percent + p.emergency_charge_margin_percent.max(0.0))
        .min(p.optimizer.max_soc_percent)
}

/// Whether the opt-in emergency recharge runs on this tick: it starts at or
/// below the absolute minimum and, once `active`, lasts until the target.
/// (Fixes ported from Hannes Westman's fork: latch to the target, keep a
/// larger planned charge, add the bleed to the step.)
fn recharge_wanted(
    active: bool,
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> bool {
    let floor = p.absolute_min_percent;
    let soc = st.battery.soc_percent;
    p.emergency_charge_enabled
        && floor > 0.0
        && st.battery.capacity_wh > 0.0
        && soc < recharge_target_percent(p)
        && (active || soc <= floor)
}

/// Charge towards the target at any price. A larger charge that the mode or
/// plan already asks for is kept.
fn emergency_recharge(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    bleed_ema: f64,
    w: i32,
    reason: String,
) -> (i32, String) {
    let soc = st.battery.soc_percent;
    let target = recharge_target_percent(p);
    let need_wh = (target - soc).max(0.0) / 100.0 * st.battery.capacity_wh;
    let cap_w = p.charge_limit();
    // Close the gap within one 0.25 h slot, on top of the bleed: without it
    // the last steps would be smaller than the drain and never arrive.
    let step_w = ((need_wh * 4.0).ceil() as i32)
        .saturating_add(hold_power_w(p, bleed_ema))
        .min(cap_w);
    if w >= step_w {
        return (w, reason);
    }
    (
        step_w,
        format!(
            "absolute-min emergency recharge: soc={soc:.1}%, charging +{step_w}W to {target:.1}% (was: {reason})"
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
    if reason.starts_with("wake: hourly") {
        return "The plan sleeps here, but the sun is up: the inverters are awake for a moment to check the PV.".into();
    }
    if reason.starts_with("wake: sun up") {
        return "The plan sleeps here, but the sun is up, so the inverters stay on to store any PV.".into();
    }
    if reason.starts_with("wake: PV") {
        return format!(
            "The plan expected no sun, but the PV is producing: the inverters stay on and store the surplus ({}).",
            power(setpoint_w)
        );
    }
    if reason.starts_with("absolute-min emergency recharge") {
        return format!(
            "The battery fell to its protected minimum (now {soc:.0}%): charging at {}, whatever the price, up to {:.0}%.",
            power(setpoint_w),
            recharge_target_percent(cfg)
        );
    }
    if reason.starts_with("manual charge") {
        return if setpoint_w > 0 {
            format!(
                "Emergency charge: charging at {} until the time is up, then back to normal.",
                power(setpoint_w)
            )
        } else {
            "Emergency charge: the battery is not taking more right now; it rests until the time is up.".into()
        };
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
        if let Some(n) = rest
            .strip_prefix("charge to ")
            .and_then(|r| r.split('%').next())
        {
            return if setpoint_w > 0 {
                format!("Your schedule says: charge the battery to {n}% (now at {soc:.0}%), charging at {}.", power(setpoint_w))
            } else {
                format!(
                    "Your schedule's charge target ({n}%) is already reached — the battery rests."
                )
            };
        }
        if let Some(n) = rest
            .strip_prefix("discharge to ")
            .and_then(|r| r.split('%').next())
        {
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

/// Battery discharge (W, positive number) to cover a grid-import spike during
/// EV charging so house + EV stays under `fuse_limit_a − fuse_margin_a`. Zero
/// unless the assist is on, the car is charging, import exceeds the budget and
/// the SOC is above the discharge floor. Bounded by `discharge_limit_w`.
fn ev_fuse_assist(policy: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> i32 {
    if !policy.ev_fuse_assist || policy.fuse_limit_a <= 0.0 || st.ev.charging_w <= 200.0 {
        return 0;
    }
    if st.battery.soc_percent <= discharge_floor(policy) {
        return 0;
    }
    let v = if st.meter.voltage_v[0] > 180.0 {
        st.meter.voltage_v[0]
    } else {
        230.0
    };
    let budget_w = (policy.fuse_limit_a - policy.fuse_margin_a.max(0.0)) * 3.0 * v;
    let excess_w = st.grid.net_w - budget_w;
    if excess_w <= 0.0 {
        return 0;
    }
    (excess_w.round() as i32).min(policy.discharge_limit())
}

/// The cached plan's action for the current slot, with the reserve clamp
/// applied fresh every tick (SOC may have crossed the floor since the plan
/// was computed).
fn current_action(
    plan: &crate::optimizer::Plan,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> (i32, String, Balance) {
    let now = crate::telemetry::now_unix() as i64;
    let cur = plan
        .slots
        .iter()
        .find(|s| s.start <= now && s.start + 900 > now);
    let (w, intent) = match cur {
        Some(s) => (s.power_w as i32, s.intent),
        None => (plan.now_power_w, plan.now_intent),
    };
    let range = zero_aim_range(intent, w, policy, st);
    let mut w = follow_house(intent, w, policy, st);
    // Within-slot balancing, only where the slot follows the house.
    let mut balance = Balance::default();
    if let Some((lo, hi)) = range {
        balance.aim = true;
        let corrected =
            (w + slot_balance_w(&policy.slot_balance, &st.meter, now as u64)).clamp(lo, hi);
        balance.offset_w = corrected - w;
        w = corrected;
    }
    // EV transient fuse assist: cover a spike from the battery so the house
    // stays under the main fuse while the EV ramps down.
    let assist = ev_fuse_assist(policy, st);
    if assist > 0 {
        w = w.min(-assist);
        balance = Balance::default();
    }
    if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
        w = 0;
    }
    (w, plan.reason.clone(), balance)
}

/// What the within-slot balancing did to a setpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Balance {
    /// The setpoint follows the house (grid steered toward zero).
    pub aim: bool,
    /// Offset the balancing added, W (+ = charge more / discharge less).
    pub offset_w: i32,
}

/// Within-slot balancing (`SlotBalanceConfig`): the setpoint offset that
/// spreads the running slot's net grid energy over the time left in it.
/// A positive net (bought so far) gives a negative offset: discharge more, or store
/// less, so the slot sells the same amount back before it ends. 0 outside
/// the window, without a fresh meter, or when the table is not on this slot.
fn slot_balance_w(
    cfg: &crate::config::SlotBalanceConfig,
    meter: &crate::telemetry::MeterState,
    now: u64,
) -> i32 {
    if !cfg.enabled || !meter.available || now.saturating_sub(meter.updated_at) > 30 {
        return 0;
    }
    let start = crate::slotnet::slot_start(now as i64);
    if meter.slot_start != start {
        return 0;
    }
    let elapsed = now as i64 - start;
    let left = crate::slotnet::SLOT_SECS - elapsed;
    if elapsed < cfg.start_after_secs as i64 || left <= cfg.stop_before_secs as i64 || left <= 0 {
        return 0;
    }
    let max = cfg.max_correction_w as f64;
    let w = -meter.slot_net_wh * 3600.0 / left as f64;
    w.clamp(-max, max).round() as i32
}

/// The setpoint range the balancing may use in a slot that follows the house
/// (`follow_house`), or None where the slot's setpoint is not aimed at zero
/// grid: planned charging, selling, idle, hold.
fn zero_aim_range(
    intent: crate::optimizer::Intent,
    w: i32,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> Option<(i32, i32)> {
    use crate::optimizer::Intent;
    match intent {
        // Covering the house: more or less discharge, never charging.
        Intent::Discharge if w < 0 && !policy.optimizer.sell_from_battery => {
            if st.battery.soc_percent <= discharge_floor(policy) {
                return None;
            }
            Some((-policy.discharge_limit(), 0))
        }
        Intent::SelfUse if w <= 0 && policy.optimizer.pv_routing => None,
        // Storing the surplus: more or less charging, never discharging.
        Intent::SelfUse => {
            if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
                return None;
            }
            Some((0, policy.charge_limit()))
        }
        _ => None,
    }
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
    let house = st.grid.net_w - st.battery.power_w;
    match intent {
        Intent::Discharge if w < 0 && !policy.optimizer.sell_from_battery => {
            -((house.max(0.0).round() as i32).min(policy.discharge_limit()))
        }
        Intent::SelfUse if w <= 0 && policy.optimizer.pv_routing => 0,
        Intent::SelfUse => {
            if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
                return 0;
            }
            let surplus = (-house).max(0.0).round() as i32;
            surplus.min(policy.charge_limit())
        }
        _ => w,
    }
}

/// A per-phase split is rewritten when a phase moved at least this far, W.
const SPLIT_STEP_W: i32 = 25;

/// What a tick knows about the world, for the daylight gate.
#[derive(Debug, Clone, Copy)]
struct GateCtx {
    /// Sun above ~5° at the site's location. After dark the gate pins PV at
    /// zero and applies the same doze logic (no probes — nothing to
    /// measure at night).
    sun_up: bool,
    /// The plan (plus overrides) wants the inverters off right now.
    planned_sleep: bool,
    /// A non-sleep slot starts within the pre-wake window.
    wake_soon: bool,
    /// Nothing else to do: no plan activity, no forced charge, no override.
    idle: bool,
}

/// The gate's verdict.
#[derive(Debug)]
enum Gate {
    /// The inverters must run; the caller keeps the unit awake and stores
    /// the measured surplus (`wake_setpoint`).
    Run(String),
    /// The inverters should be off for this tick (PV-underrun doze).
    Doze(String),
    /// The gate has no opinion; the plan's decision stands.
    Abstain,
}

/// One thermostat for the inverter switches. Above `wake_pv_w` the PV is
/// worth running the inverters for; below `doze_pv_w` an idle unit only pays
/// the inverters' own ~170 W overhead for nothing. In between the gate keeps
/// its current state (hysteresis), so clouds and the dawn/dusk edges do not
/// flap the contactors. PV can only be measured while the inverters are on
/// (the MPPTs live in them), so while they are off the gate samples hourly
/// probes; a probe at `wake_pv_w` or above latches awake ("storing the
/// surplus"), and the latch releases below `doze_pv_w`.
///
/// After dark the same logic runs with PV pinned at zero — an idle, awake
/// unit at night only burns the standby draw, so it dozes the same way;
/// probing is skipped (nothing to harvest until dawn, and a work tick or
/// the pre-wake window boots the unit anyway). Work, forced charge and
/// schedule overrides always take the unit back: the gate only ever decides
/// "nothing to do, inverters off", never what the setpoint is.
///
/// This replaces the two mirrored halves this used to be: waking a planned
/// sleep onto strong PV, and dozing an idle unit when PV sinks under the
/// overhead, are the same decision seen from the two states.
#[derive(Debug, Default)]
struct DaylightGate {
    /// Inverters off by this gate (a planned sleep it let pass, or a doze).
    off: bool,
    /// Awake-on-PV latch (set at >= wake_pv_w, released below doze_pv_w).
    on_pv: bool,
    /// First tick the doze conditions all held (idle, PV under doze_pv_w).
    armed_since: Option<u64>,
    /// Awake probing until this instant, re-measuring PV.
    probe_until: u64,
    /// Wall-clock (UTC) hour of the last probe.
    probe_hour: u64,
}

impl DaylightGate {
    fn decide(
        &mut self,
        sc: &crate::config::SleepConfig,
        ctx: &GateCtx,
        pv_w: f64,
        now: u64,
    ) -> Gate {
        if !sc.enabled {
            *self = Self::default();
            return Gate::Abstain;
        }
        // After dark the PV is zero by definition: pin the reading so the
        // doze logic below applies unchanged (idle at night burns the
        // inverters' standby draw for nothing). Probes are skipped in the
        // off-state — nothing to measure until dawn.
        let pv_w = if ctx.sun_up { pv_w } else { 0.0 };
        if self.off {
            // Inverters off: only a probe can find new PV. Work to do (or a
            // slot about to start) boots them and hands back to the plan.
            if !ctx.idle || ctx.wake_soon {
                *self = Self::default();
                return Gate::Abstain;
            }
            if !ctx.sun_up {
                return self.quiet(ctx, pv_w);
            }
            if now < self.probe_until {
                return Gate::Run("probe: measuring PV".into());
            }
            if self.probe_until > 0 {
                // Probe over: the PV reading is from the probe window (the
                // switches go off again with this decision).
                self.probe_until = 0;
                if pv_w >= sc.wake_pv_w {
                    self.off = false;
                    self.on_pv = true;
                    return Gate::Run(format!("wake: PV {pv_w:.0} W, storing the surplus"));
                }
                return self.quiet(ctx, pv_w);
            }
            if now / 3600 != self.probe_hour {
                self.probe_hour = now / 3600;
                self.probe_until = now + sc.probe_secs;
                return Gate::Run("probe: measuring PV".into());
            }
            return self.quiet(ctx, pv_w);
        }
        // Inverters on.
        if !ctx.idle || ctx.wake_soon {
            // Work to do: the plan owns the setpoint.
            self.on_pv = false;
            self.armed_since = None;
            return Gate::Abstain;
        }
        if self.on_pv {
            if pv_w >= sc.doze_pv_w {
                return Gate::Run(format!("wake: PV {pv_w:.0} W, storing the surplus"));
            }
            // Released below the band: sleep on until the next probe finds PV.
            self.on_pv = false;
            self.probe_until = 0;
        }
        if ctx.planned_sleep {
            // After dark the plan's sleep needs no PV watch: nothing to
            // harvest until dawn, and the pre-wake window boots the unit
            // for its next slot.
            if !ctx.sun_up {
                return Gate::Abstain;
            }
            // The plan wants sleep while the sun is up: probe hourly for
            // harvestable PV, unless the daylight mode has already decided.
            match sc.daylight.as_str() {
                "awake" => return Gate::Run("wake: sun up, sleep only after dark".into()),
                "sleep" => return Gate::Abstain,
                _ => {}
            }
            if now / 3600 != self.probe_hour {
                self.probe_hour = now / 3600;
                self.probe_until = now + sc.probe_secs;
            }
            if now < self.probe_until {
                if pv_w >= sc.wake_pv_w {
                    self.on_pv = true;
                    return Gate::Run(format!("wake: PV {pv_w:.0} W, storing the surplus"));
                }
                return Gate::Run("probe: measuring PV".into());
            }
            return Gate::Abstain;
        }
        // Normal awake operation: doze an idle unit whose PV stays under
        // the inverters' overhead. `daylight = "awake"` forbids that while
        // the sun is up; after dark the unit sleeps in every mode.
        if sc.daylight == "awake" && ctx.sun_up {
            return Gate::Run("wake: sun up, sleep only after dark".into());
        }
        if pv_w < sc.doze_pv_w {
            let since = *self.armed_since.get_or_insert(now);
            if now >= since + sc.doze_delay_secs {
                self.off = true;
                self.probe_hour = now / 3600;
                let why = if ctx.sun_up {
                    format!("doze: PV {pv_w:.0} W under the inverters' overhead")
                } else {
                    "doze: night idle, inverters off until there is work".to_string()
                };
                return Gate::Doze(why);
            }
            return Gate::Abstain;
        }
        self.armed_since = None;
        Gate::Abstain
    }

    /// Off-state, no probe running: stay dozing if the gate put the unit
    /// down, otherwise let the planned sleep proceed silently.
    fn quiet(&self, ctx: &GateCtx, pv_w: f64) -> Gate {
        if ctx.planned_sleep {
            Gate::Abstain
        } else {
            Gate::Doze(format!(
                "doze: PV {pv_w:.0} W under the inverters' overhead"
            ))
        }
    }
}
fn wake_setpoint(policy: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> i32 {
    if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
        return 0;
    }
    let house = st.grid.net_w - st.battery.power_w;
    ((-house).max(0.0).round() as i32).min(policy.charge_limit())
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

/// The charge power a plan may count on: the configured limit, or less when
/// the main fuses have not been leaving that much room.
fn planning_charge_limit_w(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> i32 {
    let configured = policy.charge_limit();
    match st.policy.fuse.planning_charge_w {
        Some(room) if policy.fuse_guard.enabled => configured.min(room),
        _ => configured,
    }
}

/// The house load right now, which planners hold flat until a profile has
/// been learned from the history.
fn planning_load_w(st: &crate::telemetry::State) -> f64 {
    if st.load.net_w > 0.0 {
        st.load.net_w
    } else if st.meter.available {
        st.meter.import_w
    } else {
        0.0
    }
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
    let (balancing, _) = full_charge_window(
        o.full_charge_interval_days,
        o.full_charge_last,
        now,
        st.battery.soc_percent,
    );
    // The planner reasons over the price the house actually pays to import a
    // kWh (spot + tariff + VAT) when the tariff model is enabled; otherwise
    // this is the raw spot. Export pricing is handled where sales are planned.
    // An hourly grid tariff (e.g. from Energi Data Service) applies by local
    // hour when configured.
    let prices: Vec<(i64, f64)> = st
        .prices
        .next_slots
        .iter()
        .map(|s| {
            (
                s.start as i64,
                o.tariff
                    .import_price_at(s.eur_kwh, Some(local_hour(s.start as i64))),
            )
        })
        .collect();
    // Import/export triples for the DP planner, with a flag per slot for
    // "estimated" (day-ahead not yet published — today's curve mirrored).
    let (base_triples, estimated_flags): (Vec<(i64, f64, f64)>, Vec<bool>) = st
        .prices
        .next_slots
        .iter()
        .map(|s| {
            (
                (
                    s.start as i64,
                    o.tariff
                        .import_price_at(s.eur_kwh, Some(local_hour(s.start as i64))),
                    o.tariff.export_price(s.eur_kwh),
                ),
                s.estimated,
            )
        })
        .unzip();
    // Price-profile planning: unpublished quarters are filled from the median
    // spot profile of the last N complete published days (instead of today's
    // curve repeated), and the horizon is extended past the last known price
    // so the planner can hold a charge for a cheaper day after tomorrow.
    // Validated in a shadow comparison over 48 winter days against a
    // planning model built around exactly this longer price horizon.
    let profile: &[f64] = if o.price_profile_days > 0 {
        &st.prices.price_profile
    } else {
        &[]
    };
    // The rolling day-after profile is used only by Optimal (dp) and Quick
    // (greedy); Simple/Patient and external planners keep the previous
    // shift-adjusted horizon extension.
    let day_after: &[f64] = if o.price_profile_days > 0 && st.prices.price_day_after.len() == 96 {
        &st.prices.price_day_after
    } else {
        &[]
    };
    let extend_slots = o.price_extend_hours.min(48) as usize * 4;
    let (price_triples, profile_estimated_from) = profile_price_triples(
        base_triples.clone(),
        &estimated_flags,
        profile,
        &[],
        &o.tariff,
        extend_slots,
        local_quarter,
    );
    let (planner_triples, _planner_estimated_from) = profile_price_triples(
        base_triples,
        &estimated_flags,
        profile,
        day_after,
        &o.tariff,
        extend_slots,
        local_quarter,
    );
    // Quick (greedy) reasons on the import price of the same series the
    // Optimal planner uses, so its estimated tomorrow matches Optimal's.
    let greedy_prices: Vec<(i64, f64)> = planner_triples.iter().map(|(s, i, _)| (*s, *i)).collect();
    let pv_raw: Vec<(i64, f64)> = st
        .solar
        .next_hours
        .iter()
        .map(|s| {
            let demo = std::env::var("EMALDO_DEV_PV_AT")
                .ok()
                .and_then(|v| v.parse::<i64>().ok());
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
    let load_w = planning_load_w(st);
    // Plan for more load than forecast (`load_margin_percent`).
    let load_scale = 1.0 + o.load_margin_percent.max(0.0) / 100.0;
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
    // Charge-to / discharge-to overrides: the host runs them whatever the
    // plan says, so planners that can should plan around them.
    let forced_actions: Vec<(i64, u8)> = prices
        .iter()
        .filter_map(|(s, _)| match schedule_slot(policy, *s) {
            Some(c @ (1..=100 | 129..=255)) => Some((*s, c)),
            _ => None,
        })
        .collect();
    // The reserve the planners plan against. Their discharge floor sits
    // `reserve_margin` below it. With the reserve recharge enabled, dipping
    // below the user reserve only triggers a recharge back up (pure churn:
    // the planner sells the energy below the reserve and the reserve buys
    // it again), so the margin is folded into the planner reserve instead
    // and the plan may not cross below the user reserve at all.
    let floor_percent = if policy.reserve_recharge.enabled {
        policy.reserve_percent + o.reserve_margin_percent
    } else {
        policy.reserve_percent
    }
    .max(policy.absolute_min_percent - o.reserve_margin_percent);
    let max_soc_percent = if balancing { 100.0 } else { o.max_soc_percent };
    let charge_limit_w = f64::from(planning_charge_limit_w(policy, st));
    let discharge_limit_w = f64::from(policy.discharge_limit());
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
        .map(|s| s.start as i64)
        .or(profile_estimated_from);

    // Only trust a forecast that actually learned something from the
    // history; otherwise both planners fall back to the current load.
    let load_series: Vec<(i64, f64)> = match forecast {
        Some(f) if f.learned => prices
            .iter()
            .map(|(s, _)| (*s, f.at(*s) * load_scale))
            .collect(),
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
            Some(f) if f.learned => prices
                .iter()
                .map(|(s, _)| (*s, f.at(*s) * load_scale))
                .collect(),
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
            // Scaled like the forecast and like the built-ins' load_w, so
            // a plugin gets the load margin on the current load too.
            load_now_w: load_w * load_scale,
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
            forced: forced_actions.clone(),
            ev_slots,
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled {
                policy.sleep.min_slots
            } else {
                0
            },
            idle_cost_w: policy.sleep.doze_pv_w,
            history: ctx
                .history_dir
                .as_deref()
                .map(planner_history)
                .unwrap_or_default(),
            estimated_from,
            pv_raw: pv_raw.clone(),
            site: ctx.site.clone(),
            state_dir: ctx
                .history_dir
                .as_deref()
                .and_then(|d| planner_state_dir(d, planner)),
            settings: lce_planner_api::resolve_settings(
                &crate::planners::settings_for(planner),
                o.planner_settings.get(planner),
            ),
        };
        let (mut plan, used) = crate::planners::run(planner, &pin);
        overlay_forced(
            &mut plan,
            &forced_actions,
            charge_limit_w,
            discharge_limit_w,
        );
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
            prices: &planner_triples,
            pv: &pv,
            load: &load_series,
            load_w: load_w * load_scale,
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
            forced: &forced_actions,
            ev_slots: &ev_slots,
            sell_from_battery: o.sell_from_battery,
            estimated_from,
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled {
                policy.sleep.min_slots
            } else {
                0
            },
            idle_cost_w: policy.sleep.doze_pv_w,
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
        prices: &greedy_prices,
        pv: &pv,
        load: &load_series,
        load_w: load_w * load_scale,
        soc: st.battery.soc_percent,
        capacity_wh, // The planner's floor (reserve + margin) must never sit below the
        // defended absolute minimum, or the plan would schedule discharges
        // the per-tick defence then refuses.
        // The planner's floor (reserve + margin) must never sit below the
        // defended absolute minimum, or the plan would schedule discharges
        // the per-tick defence then refuses. With the reserve recharge
        // enabled the margin is folded in (see floor_percent above) so the
        // plan never dips below the user reserve.
        reserve_percent: if policy.reserve_recharge.enabled {
            policy.reserve_percent + o.reserve_margin_percent
        } else {
            policy.reserve_percent
        }
        .max(policy.absolute_min_percent - o.reserve_margin_percent),
        reserve_margin_percent: o.reserve_margin_percent,
        max_soc_percent: if balancing { 100.0 } else { o.max_soc_percent },
        charge_limit_w,
        discharge_limit_w: f64::from(policy.discharge_limit()),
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
        forced: &forced_actions,
        estimated_from,
        sell_from_battery: o.sell_from_battery,
        sleep_min_slots: if policy.sleep.enabled {
            policy.sleep.min_slots
        } else {
            0
        },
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

/// The built-in planners simulate the charge-to / discharge-to override
/// slots (`PlannerInput::forced`), and a plugin may. A plugin that ignores them plans
/// its own action there; where that action goes the wrong way, show what the
/// host will really do (full power towards the target). An idle slot is left
/// alone: it is also what a planner shows for a target already reached.
fn overlay_forced(
    plan: &mut crate::optimizer::Plan,
    forced: &[(i64, u8)],
    charge_w: f64,
    discharge_w: f64,
) {
    use crate::optimizer::Intent;
    for s in plan.slots.iter_mut() {
        if let Some((_, c)) = forced.iter().find(|(t, _)| *t == s.start) {
            let up = (1..=100).contains(c);
            let agrees = match s.intent {
                Intent::Idle => true,
                Intent::Charge | Intent::SelfUse => up,
                Intent::Discharge => !up,
                _ => false,
            };
            if agrees {
                continue;
            }
            if up {
                s.intent = crate::optimizer::Intent::Charge;
                s.power_w = charge_w;
            } else {
                s.intent = crate::optimizer::Intent::Discharge;
                s.power_w = -discharge_w;
            }
        }
    }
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
            if soc > target as f64 {
                "discharge"
            } else {
                "idle"
            }
            .into()
        }
    }
}

/// Compute the desired battery power setpoint in watts (+ = charge).
/// Returns (setpoint, human-readable reason).
#[cfg(test)]
pub fn compute_setpoint(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> (i32, String) {
    let (w, reason, _) = compute_setpoint_balanced(p, st, 0);
    (w, reason)
}

/// `compute_setpoint` with the within-slot balancing applied to the
/// cover-the-house action. `now = 0` leaves the balancing out.
fn compute_setpoint_balanced(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    now: u64,
) -> (i32, String, Balance) {
    let soc = st.battery.soc_percent;
    let mut balance = Balance::default();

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
                    action = if soc < slot as f64 {
                        "charge".into()
                    } else {
                        "idle".into()
                    };
                }
                // 101 = "cover the house" (local extension, outside the
                // vendor's 1..=100/129..=255 space): discharge what the
                // house imports, store a PV export — grid net toward 0.
                101 => action = "selfuse".into(),
                102..=127 => {} // invalid per spec: keep mode
                _ => {
                    let target = 256 - slot as u32;
                    action = if soc > target as f64 {
                        "discharge".into()
                    } else {
                        "idle".into()
                    };
                }
            }
        }
    } else if p.mode == "auto" && p.override_default != 0x80 {
        // Empty table in auto: the configured default (e.g. cover the house)
        // instead of idling. This is what lets a controller hand back to
        // "cover the house" without a daily 96-slot table.
        action = action_for_slot(p, p.override_default, soc);
    }

    let mut w: i32 = match action.as_str() {
        "charge" => {
            if soc >= p.override_high as f64 {
                0
            } else {
                p.charge_limit()
            }
        }
        "discharge" => {
            if soc <= discharge_floor(p) {
                0
            } else {
                -p.discharge_limit()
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
            let house = st.grid.net_w - st.battery.power_w;
            let want = -house.round() as i32;
            let (lo, hi) = (-p.discharge_limit(), p.charge_limit());
            let plain = want.clamp(lo, hi);
            let offset = if now > 0 {
                slot_balance_w(&p.slot_balance, &st.meter, now)
            } else {
                0
            };
            let w = (plain + offset).clamp(lo, hi);
            balance = Balance {
                aim: true,
                offset_w: w - plain,
            };
            w
        }
        "idle" => 0,
        _ => 0, // auto handled by caller
    };

    let before_clamps = w;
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
    if w != before_clamps {
        balance = Balance::default();
    }
    (
        w,
        format!("mode={action};{slot_note} soc={soc:.1}%"),
        balance,
    )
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
pub fn local_hour(ts: i64) -> usize {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour.clamp(0, 23) as usize
    }
}

/// Local quarter of day (0..95) of a UNIX timestamp, on the same clock as
/// `local_hour` (so a profile hour and its tariff hour agree).
pub fn local_quarter(ts: i64) -> usize {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour.clamp(0, 23) as usize) * 4 + (tm.tm_min as usize) / 15
    }
}

/// Price-profile planning for the DP horizon (`profile` is the median spot
/// price in EUR/kWh per local quarter, 96 entries).
///
/// 1. Unpublished quarters of the horizon (the mirrored-curve tail) get the
///    profile's value for their quarter of the day, instead of repeating
///    today's curve. A median of recent days tracks the usual daily shape;
///    the mirror repeats whatever today happened to do.
/// 2. Up to `extend_slots` quarters beyond the last known price are planned
///    from the same profile, shifted so the extension's mean price equals the
///    known horizon's mean. The DP can then hold a charge for a cheaper day
///    after tomorrow: its end-of-horizon credit still values stored energy at
///    the mean import price, but the shape of the extension decides *when*
///    that energy is bought.
///
/// `quarter_of` maps a slot start to its local quarter (injected so tests can
/// pin the clock). Returns the triples and the first extension slot's start —
/// its prices are estimates and must be flagged as such.
fn profile_price_triples(
    mut triples: Vec<(i64, f64, f64)>,
    estimated: &[bool],
    profile: &[f64],
    day_after: &[f64],
    tariff: &crate::tariff::TariffConfig,
    extend_slots: usize,
    quarter_of: impl Fn(i64) -> usize,
) -> (Vec<(i64, f64, f64)>, Option<i64>) {
    if profile.len() != 96 || triples.is_empty() {
        return (triples, None);
    }
    for (k, (start, imp, exp)) in triples.iter_mut().enumerate() {
        if !estimated.get(k).copied().unwrap_or(false) {
            continue;
        }
        let q = quarter_of(*start);
        if q >= 96 {
            continue;
        }
        *imp = tariff.import_price_at(profile[q], Some(q / 4));
        *exp = tariff.export_price(profile[q]);
    }
    let first_ext = match triples.last() {
        Some(&(start, ..)) => start + 900,
        None => return (triples, None),
    };
    if extend_slots > 0 {
        // Optimal (dp) and Quick (greedy) extend the horizon with the rolling
        // day-after profile, so a far day stays near the recent median. When
        // it is not present (too few cached days, or a planner we leave as it
        // was) fall back to the level-adjusted profile: mean(known horizon) -
        // mean(raw profile), applied to both price directions, so the
        // extension neither inflates nor deflates carried energy.
        if day_after.len() == 96 {
            // Only calculate up to 2 days into the future. The first
            // extension slot lands on the day after tomorrow, so the
            // rolling day-after fills at most the rest of that local day —
            // a configured longer `price_extend_hours` does not push the
            // estimate into a third day.
            let first_q = quarter_of(first_ext).min(95);
            let cap = 96 - first_q;
            for k in 0..extend_slots.min(cap) {
                let start = first_ext + k as i64 * 900;
                let q = quarter_of(start).min(95);
                let spot = day_after[q];
                triples.push((
                    start,
                    tariff.import_price_at(spot, Some(q / 4)),
                    tariff.export_price(spot),
                ));
            }
            return (triples, Some(first_ext));
        }
        let n = triples.len() as f64;
        let mean_imp = triples.iter().map(|(_, i, _)| i).sum::<f64>() / n;
        let mean_exp = triples.iter().map(|(_, _, e)| e).sum::<f64>() / n;
        let prof_imp = profile.iter().sum::<f64>() / 96.0;
        let shift_imp = mean_imp - prof_imp;
        let shift_exp = mean_exp - prof_imp;
        for k in 0..extend_slots {
            let start = first_ext + k as i64 * 900;
            let q = quarter_of(start).min(95);
            let spot = profile[q];
            triples.push((
                start,
                tariff.import_price_at(spot + shift_imp, Some(q / 4)),
                tariff.export_price(spot + shift_exp),
            ));
        }
        return (triples, Some(first_ext));
    }
    (triples, None)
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
    fn profile_fills_unpublished_quarters_and_extends_the_horizon() {
        let tariff = crate::tariff::TariffConfig::default();
        // A whole number of days: quarter k of the local day has index k.
        let day = 86_400 * 19_000;
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        // 16 published quarters, then 8 the day-ahead has not published yet.
        let triples: Vec<(i64, f64, f64)> = (0..24)
            .map(|k| (day + k * 900, 0.10 + k as f64 * 0.01, 0.05))
            .collect();
        let estimated: Vec<bool> = (0..24).map(|k| k >= 16).collect();
        let profile: Vec<f64> = (0..96).map(|q| 0.01 * q as f64).collect();

        let (out, first_ext) =
            profile_price_triples(triples, &estimated, &profile, &[], &tariff, 8, q_of);
        assert_eq!(out.len(), 32);
        assert_eq!(first_ext, Some(day + 24 * 900));
        // Published quarters keep their prices.
        assert_eq!(out[0], (day, 0.10, 0.05));
        assert_eq!(out[15], (day + 15 * 900, 0.10 + 15.0 * 0.01, 0.05));
        // Unpublished quarters take the profile's price for their quarter.
        for (k, row) in out.iter().enumerate().take(24).skip(16) {
            let q = q_of(day + k as i64 * 900);
            assert_eq!(
                row,
                &(day + k as i64 * 900, 0.01 * q as f64, 0.01 * q as f64)
            );
        }
        // The extension is the level-adjusted profile: its mean equals the
        // known horizon's mean *after* the substitution above, so the
        // end-of-horizon value of stored energy is unchanged and only the
        // extension's shape moves the plan.
        let known_mean = ((0..16).map(|k| 0.10 + k as f64 * 0.01).sum::<f64>()
            + (16..24).map(|k| 0.01 * k as f64).sum::<f64>())
            / 24.0;
        let prof_mean = (0..96).map(|q| 0.01 * q as f64).sum::<f64>() / 96.0;
        let shift_imp = known_mean - prof_mean;
        // The substitution replaced the estimated quarters' export prices with
        // profile-derived ones too, so the export mean accounts for them.
        let known_mean_exp = (16.0 * 0.05 + (16..24).map(|k| 0.01 * k as f64).sum::<f64>()) / 24.0;
        let shift_exp = known_mean_exp - prof_mean;
        for k in 0..8 {
            let q = q_of(day + (24 + k) as i64 * 900);
            let (imp, exp) = (out[24 + k].1, out[24 + k].2);
            assert!(
                (imp - (0.01 * q as f64 + shift_imp)).abs() < 1e-9,
                "imp {imp}"
            );
            assert!(
                (exp - (0.01 * q as f64 + shift_exp)).abs() < 1e-9,
                "exp {exp}"
            );
        }
    }

    #[test]
    fn profile_off_means_unchanged_triples() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let triples = vec![(1000, 0.10, 0.05), (1900, 0.20, 0.05)];
        let estimated = vec![false, true];
        // Wrong profile length (feature off or not warmed up) → untouched.
        let (out, ext) = profile_price_triples(
            triples.clone(),
            &estimated,
            &[0.1; 10],
            &[],
            &tariff,
            8,
            q_of,
        );
        assert_eq!(out, triples);
        assert_eq!(ext, None);
        // Substitution without extension leaves the length alone too.
        let profile: Vec<f64> = (0..96).map(|q| 0.01 * q as f64).collect();
        let (out, ext) =
            profile_price_triples(triples, &estimated, &profile, &[], &tariff, 0, q_of);
        assert_eq!(out.len(), 2);
        assert_eq!(ext, None);
        assert_eq!(out[1].1, profile[q_of(1900)]);
    }

    #[test]
    fn day_after_extension_uses_the_rolling_profile() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let day = 100 * 86_400;
        // One real slot then one estimated (tomorrow) slot.
        let triples = vec![(day, 0.10, 0.05), (day + 900, 0.30, 0.05)];
        let estimated = vec![false, true];
        let profile: Vec<f64> = (0..96).map(|q| 0.01 * q as f64).collect();
        // A day-after profile clearly distinct from the median profile.
        let day_after: Vec<f64> = (0..96).map(|q| 0.02 * q as f64).collect();
        let (out, ext) =
            profile_price_triples(triples, &estimated, &profile, &day_after, &tariff, 4, q_of);
        // Estimated tomorrow quarter is still the raw median profile (rule 1
        // is untouched); only the far extension switches to the rolling shape.
        assert!(
            (out[1].1 - profile[q_of(day + 900)]).abs() < 1e-9,
            "{}",
            out[1].1
        );
        assert_eq!(ext, Some(day + 2 * 900));
        // The four extension slots use day_after[q] with NO horizon-mean shift.
        for k in 0..4 {
            let q = q_of(day + (2 + k) as i64 * 900);
            assert!(
                (out[2 + k].1 - day_after[q]).abs() < 1e-9,
                "imp {}",
                out[2 + k].1
            );
            assert!(
                (out[2 + k].2 - day_after[q]).abs() < 1e-9,
                "exp {}",
                out[2 + k].2
            );
        }
    }

    #[test]
    fn day_after_extension_capped_at_the_end_of_the_far_day() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let day = 300 * 86_400;
        // The last known slot sits mid-local-day, so the first extension
        // slot is at local quarter 41 and the two-days-ahead cap is 96-41.
        let triples = vec![(day + 39 * 900, 0.10, 0.05), (day + 40 * 900, 0.30, 0.05)];
        let estimated = vec![false, true];
        let profile: Vec<f64> = vec![0.1; 96];
        let day_after: Vec<f64> = vec![0.2; 96];
        let (out, ext) = profile_price_triples(
            triples, &estimated, &profile, &day_after, &tariff, 200, q_of,
        );
        assert_eq!(ext, Some(day + 41 * 900));
        // Stops at the end of that local day (quarters 41..=95), not 200.
        assert_eq!(out.len(), 2 + (96 - 41));
        assert_eq!(q_of(out[out.len() - 1].0), 95);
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
        let mut s = crate::config::SolarConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(site_of(&s).is_none());
        s.enabled = true;
        let site = site_of(&s).unwrap();
        assert_eq!(site.latitude, s.latitude);
        assert_eq!(
            site.pv_strings.len(),
            s.strings.iter().filter(|x| x.kwp() > 0.0).count()
        );
    }

    #[test]
    fn plain_summary_translates_the_reason() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        let s = state_with_battery(50.0);
        // optimize intents
        let sum = plain_summary(
            &c,
            &s,
            2000,
            "optimize: soc=50% ...",
            Some((Intent::Charge, 0.05)),
        );
        assert!(
            sum.contains("charging") && sum.contains("cheap") && sum.contains("0.05"),
            "{sum}"
        );
        let sum = plain_summary(
            &c,
            &s,
            -1500,
            "optimize: ...",
            Some((Intent::Discharge, 0.42)),
        );
        assert!(sum.contains("expensive") && sum.contains("0.42"), "{sum}");
        let sum = plain_summary(&c, &s, 200, "optimize: ...", Some((Intent::Hold, 0.10)));
        assert!(sum.contains("standby drain"), "{sum}");
        // discharge planned but clamped at the floor
        let sum = plain_summary(&c, &s, 0, "optimize: ...", Some((Intent::Discharge, 0.42)));
        assert!(sum.contains("paused"), "{sum}");
        // schedule override beats the mode
        let sum = plain_summary(
            &c,
            &s,
            2000,
            "schedule override: charge to 80% (soc 50%)",
            None,
        );
        assert!(sum.contains("schedule") && sum.contains("80%"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "schedule override: idle", None);
        assert!(sum.contains("idle"), "{sum}");
        // absolute-min defence and watchdog
        let sum = plain_summary(
            &c,
            &s,
            200,
            "absolute-min defence: soc=19.0% <= 20%, hold +200W (was: idle)",
            None,
        );
        assert!(sum.contains("protected minimum"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "watchdog: stale telemetry", None);
        assert!(sum.contains("Safety stop"), "{sum}");
        // plain modes
        c.mode = "auto".into();
        assert!(plain_summary(&c, &s, 0, "mode=auto; soc=50.0%", None).contains("not steering"));
        c.mode = "idle".into();
        assert!(plain_summary(&c, &s, 0, "mode=idle; soc=50.0%", None)
            .contains("neither charging nor discharging"));
        c.mode = "charge".into();
        assert!(plain_summary(&c, &s, 2000, "mode=charge; soc=50.0%", None).contains("72%"));
    }

    #[test]
    fn modes() {
        assert_eq!(
            compute_setpoint(&cfg_with("idle"), &state_with_soc(50.0)).0,
            0
        );
        assert_eq!(
            compute_setpoint(&cfg_with("charge"), &state_with_soc(50.0)).0,
            2000
        );
        assert_eq!(
            compute_setpoint(&cfg_with("discharge"), &state_with_soc(50.0)).0,
            -1500
        );
    }

    #[test]
    fn reserve_and_high_clamps() {
        assert_eq!(
            compute_setpoint(&cfg_with("discharge"), &state_with_soc(15.0)).0,
            0
        );
        assert_eq!(
            compute_setpoint(&cfg_with("charge"), &state_with_soc(80.0)).0,
            0
        ); // high=72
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
        let (w, _) = defend_absolute_min(
            &c,
            &state_with_battery(8.0),
            170.0,
            -1500,
            "discharge".into(),
        );
        assert_eq!(w, 170);
        // Between absolute min (10) and the reserve (15) only the reserve
        // applies: no defence hold.
        assert_eq!(
            defend_absolute_min(&c, &state_with_battery(12.0), 170.0, 0, "idle".into()).0,
            0
        );
        // Bleed not yet measured: conservative fallback.
        assert_eq!(
            defend_absolute_min(&c, &state_with_battery(8.0), 0.0, 0, "idle".into()).0,
            200
        );
        // Config override beats the EMA.
        let mut c2 = cfg_with("idle");
        c2.optimizer.self_consumption_w = 250.0;
        assert_eq!(
            defend_absolute_min(&c2, &state_with_battery(8.0), 170.0, 0, "idle".into()).0,
            250
        );
    }

    /// absolute_min 10, margin 1, charge cap 2000, 15 kWh.
    fn recharge_cfg() -> PolicyConfig {
        PolicyConfig {
            emergency_charge_enabled: true,
            ..cfg_with("idle")
        }
    }

    #[test]
    fn emergency_recharge_starts_at_the_floor_and_runs_to_the_target() {
        let c = recharge_cfg();
        assert!(!recharge_wanted(false, &c, &state_with_battery(10.5)));
        assert!(!recharge_wanted(false, &c, &state_with_battery(11.0)));
        assert!(recharge_wanted(false, &c, &state_with_battery(10.0)));
        assert!(recharge_wanted(true, &c, &state_with_battery(10.5)));
        assert!(!recharge_wanted(true, &c, &state_with_battery(11.0)));
    }

    #[test]
    fn emergency_recharge_is_opt_in_and_needs_battery_data() {
        let off = cfg_with("idle");
        assert!(!recharge_wanted(true, &off, &state_with_battery(6.0)));
        assert!(!recharge_wanted(
            false,
            &recharge_cfg(),
            &state_with_soc(0.0)
        ));
        let no_floor = PolicyConfig {
            absolute_min_percent: 0.0,
            ..recharge_cfg()
        };
        assert!(!recharge_wanted(false, &no_floor, &state_with_battery(0.0)));
    }

    #[test]
    fn emergency_recharge_raises_small_setpoints_and_keeps_larger_ones() {
        let c = recharge_cfg();
        let low = state_with_battery(6.0);
        for wanted in [-1500, 0, 900] {
            let (w, r) = emergency_recharge(&c, &low, 170.0, wanted, "plan".into());
            assert_eq!(w, c.charge_limit_w);
            assert!(r.starts_with("absolute-min emergency recharge"), "{r}");
        }
        let (w, r) = emergency_recharge(&c, &low, 170.0, 3500, "charge".into());
        assert_eq!((w, r.as_str()), (3500, "charge"));
    }

    #[test]
    fn emergency_recharge_step_always_exceeds_the_bleed() {
        // 0.1 % of 15 kWh = 15 Wh = 60 W over a slot, plus the 170 W bleed.
        let (w, _) = emergency_recharge(
            &recharge_cfg(),
            &state_with_battery(10.9),
            170.0,
            0,
            "idle".into(),
        );
        assert!((230..=231).contains(&w), "w={w}");
    }

    #[test]
    fn absolute_min_leaves_charge_and_above_floor_alone() {
        let c = cfg_with("idle");
        // Charging setpoints pass through untouched.
        let (w, r) =
            defend_absolute_min(&c, &state_with_battery(8.0), 170.0, 3000, "charge".into());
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
        assert_eq!(
            defend_absolute_min(&c3, &state_with_battery(0.0), 170.0, 0, "idle".into()).0,
            0
        );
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
        assert_eq!(
            full_charge_window(14, last, last + 13 * day, 50.0),
            (false, false)
        );
        // Window open: active, no stamp.
        assert_eq!(
            full_charge_window(14, last, last + 14 * day, 96.0),
            (true, false)
        );
        assert_eq!(
            full_charge_window(14, last, last + 14 * day + day - 1, 96.0),
            (true, false)
        );
        // Target reached inside the window: close and stamp.
        assert_eq!(
            full_charge_window(14, last, last + 14 * day + 3600, 99.0),
            (false, true)
        );
        // 24 h over without reaching the target: close and stamp anyway.
        assert_eq!(
            full_charge_window(14, last, last + 15 * day, 97.5),
            (false, true)
        );
        // After the stamp the cycle restarts from the new last.
        assert_eq!(
            full_charge_window(14, last + 15 * day, last + 15 * day + day, 96.0),
            (false, false)
        );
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
    fn ev_fuse_assist_covers_spikes_during_charging() {
        let mut c = cfg_with("optimize");
        c.ev_fuse_assist = true;
        c.fuse_limit_a = 16.0;
        c.fuse_margin_a = 1.0;
        c.discharge_limit_w = 10000;
        let mut s = state_with_soc(60.0);
        s.meter.voltage_v = [230.0, 230.0, 230.0];
        s.ev.charging_w = 8000.0;
        // Budget = (16-1)*3*230 = 10350 W. Grid 12000 -> excess 1650 W.
        s.grid.net_w = 12000.0;
        assert_eq!(ev_fuse_assist(&c, &s), 1650);
        // Under budget -> no assist.
        s.grid.net_w = 9000.0;
        assert_eq!(ev_fuse_assist(&c, &s), 0);
        // Not charging -> no assist even over budget.
        s.grid.net_w = 12000.0;
        s.ev.charging_w = 0.0;
        assert_eq!(ev_fuse_assist(&c, &s), 0);
    }

    fn balance_cfg() -> crate::config::SlotBalanceConfig {
        crate::config::SlotBalanceConfig {
            enabled: true,
            ..Default::default()
        }
    }

    /// Meter state `elapsed` seconds into a slot with `net_wh` so far.
    fn meter_in_slot(elapsed: u64, net_wh: f64) -> (crate::telemetry::MeterState, u64) {
        let start = 1_800_000_000u64;
        let now = start + elapsed;
        let m = crate::telemetry::MeterState {
            available: true,
            updated_at: now,
            slot_start: start as i64,
            slot_net_wh: net_wh,
            ..Default::default()
        };
        (m, now)
    }

    #[test]
    fn slot_balance_spreads_the_net_over_the_time_left() {
        let c = balance_cfg();
        // 50 Wh bought, 7.5 min left: 400 W more discharge.
        let (m, now) = meter_in_slot(450, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), -400);
        // 20 Wh sold, 10 min left: 120 W less discharge.
        let (m, now) = meter_in_slot(300, -20.0);
        assert_eq!(slot_balance_w(&c, &m, now), 120);
        // Capped.
        let (m, now) = meter_in_slot(840, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), -1000);
        let (m, now) = meter_in_slot(840, -50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 1000);
    }

    #[test]
    fn slot_balance_keeps_to_its_window_and_needs_fresh_data() {
        let c = balance_cfg();
        // Before 5 min into the slot, and in the last 30 s: nothing.
        let (m, now) = meter_in_slot(299, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 0);
        let (m, now) = meter_in_slot(870, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 0);
        let (m, now) = meter_in_slot(869, 50.0);
        assert_ne!(slot_balance_w(&c, &m, now), 0);
        // Off, stale meter, or a table still on the previous slot.
        let (m, now) = meter_in_slot(450, 50.0);
        assert_eq!(
            slot_balance_w(&crate::config::SlotBalanceConfig::default(), &m, now),
            0
        );
        let mut stale = m.clone();
        stale.updated_at = now - 31;
        assert_eq!(slot_balance_w(&c, &stale, now), 0);
        let mut old = m.clone();
        old.slot_start -= 900;
        assert_eq!(slot_balance_w(&c, &old, now), 0);
        let mut gone = m.clone();
        gone.available = false;
        assert_eq!(slot_balance_w(&c, &gone, now), 0);
    }

    #[test]
    fn zero_aim_only_where_the_slot_follows_the_house() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.discharge_limit_w = 3000;
        c.charge_limit_w = 2000;
        let s = state_with_battery(50.0);
        assert_eq!(
            zero_aim_range(Intent::Discharge, -1200, &c, &s),
            Some((-3000, 0))
        );
        assert_eq!(zero_aim_range(Intent::SelfUse, 0, &c, &s), Some((0, 2000)));
        assert_eq!(zero_aim_range(Intent::Charge, 2000, &c, &s), None);
        assert_eq!(zero_aim_range(Intent::Idle, 0, &c, &s), None);
        // Selling keeps the planned power; at the floor nothing discharges.
        let mut sell = c.clone();
        sell.optimizer.sell_from_battery = true;
        assert_eq!(zero_aim_range(Intent::Discharge, -1200, &sell, &s), None);
        let low = state_with_battery(discharge_floor(&c));
        assert_eq!(zero_aim_range(Intent::Discharge, -1200, &c, &low), None);
        let mut routing = c.clone();
        routing.optimizer.pv_routing = true;
        assert_eq!(zero_aim_range(Intent::SelfUse, 0, &routing, &s), None);
    }

    #[test]
    fn cover_the_house_mode_gets_the_slot_offset() {
        let mut c = cfg_with("selfuse");
        c.discharge_limit_w = 3000;
        c.charge_limit_w = 2000;
        c.slot_balance = balance_cfg();
        let mut s = state_with_battery(50.0);
        let (m, now) = meter_in_slot(450, 50.0);
        s.meter = m;
        s.grid.net_w = 800.0; // house 800 W, battery idle
        let (w, _, b) = compute_setpoint_balanced(&c, &s, now);
        assert_eq!(w, -1200);
        assert_eq!(
            b,
            Balance {
                aim: true,
                offset_w: -400
            }
        );
        // The discharge limit still holds.
        s.grid.net_w = 2900.0;
        let (w, _, b) = compute_setpoint_balanced(&c, &s, now);
        assert_eq!(w, -3000);
        assert_eq!(b.offset_w, -100);
        // Without a time the plain setpoint comes back.
        assert_eq!(compute_setpoint(&c, &s).0, -2900);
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
    fn a_zero_power_limit_means_no_limit_in_both_directions() {
        // 0 is the default and "no limit". Without hard limits (bridge role)
        // nothing rewrote it, the planners read it as 3000 W and the code
        // that runs a slot read it as 0 W: a planned discharge delivered
        // nothing and a SelfUse slot stored nothing.
        use crate::optimizer::Intent;
        let max = crate::config::MAX_BATTERY_POWER_W;
        let mut c = cfg_with("optimize");
        c.charge_limit_w = 0;
        c.discharge_limit_w = 0;
        assert_eq!(c.charge_limit(), max);
        assert_eq!(c.discharge_limit(), max);
        let mut s = state_with_soc(60.0);
        // Discharge slot: the house is covered, up to the hardware maximum.
        s.grid.net_w = 2500.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -2500);
        s.grid.net_w = 25_000.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -max);
        assert_eq!(
            zero_aim_range(Intent::Discharge, -1200, &c, &s),
            Some((-max, 0))
        );
        // SelfUse slot: the surplus is stored.
        s.grid.net_w = -1800.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 1800);
        assert_eq!(zero_aim_range(Intent::SelfUse, 0, &c, &s), Some((0, max)));
        // The planner plans with the same figure.
        assert_eq!(planning_charge_limit_w(&c, &s), max);
        // A set limit is used as it is.
        c.charge_limit_w = 2000;
        c.discharge_limit_w = 1500;
        assert_eq!((c.charge_limit(), c.discharge_limit()), (2000, 1500));
    }

    // Daylight gate: one thermostat for the inverter switches. The contexts
    // below cover both halves it replaced — waking a planned sleep onto
    // strong PV, and dozing an idle unit when PV sinks under the overhead.
    const T0: u64 = 1_780_000_000 - 1_780_000_000 % 3600; // top of an hour

    fn asleep_ctx() -> GateCtx {
        GateCtx {
            sun_up: true,
            planned_sleep: true,
            wake_soon: false,
            idle: true,
        }
    }

    #[test]
    fn gate_probes_hourly_in_a_planned_sleep_and_stays_on_pv() {
        let cfg = crate::config::SleepConfig::default(); // probe, 300 W, 120 s
        let mut g = DaylightGate::default();
        let t = T0;
        let ctx = asleep_ctx();
        // Night: no gate opinion.
        let night = GateCtx {
            sun_up: false,
            ..asleep_ctx()
        };
        assert!(
            matches!(g.decide(&cfg, &night, 0.0, t), Gate::Abstain),
            "night"
        );
        // Daylight sleep: the hour's probe wakes for probe_secs, then sleeps.
        assert!(
            matches!(g.decide(&cfg, &ctx, 0.0, t), Gate::Run(_)),
            "probe starts"
        );
        assert!(
            matches!(g.decide(&cfg, &ctx, 100.0, t + 60), Gate::Run(_)),
            "probing"
        );
        assert!(
            matches!(g.decide(&cfg, &ctx, 0.0, t + 125), Gate::Abstain),
            "probe over"
        );
        assert!(matches!(g.decide(&cfg, &ctx, 0.0, t + 1800), Gate::Abstain));
        // Next hour: PV found during the probe keeps it awake past the probe.
        let t2 = t + 3600;
        assert!(
            matches!(g.decide(&cfg, &ctx, 0.0, t2), Gate::Run(_)),
            "next probe"
        );
        match g.decide(&cfg, &ctx, 800.0, t2 + 30) {
            Gate::Run(why) => assert!(why.contains("PV 800 W"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
        // Still above the release threshold (150 W): stays awake.
        assert!(
            matches!(g.decide(&cfg, &ctx, 200.0, t2 + 900), Gate::Run(_)),
            "latched"
        );
        // Below the release threshold: back to sleep until the next probe.
        assert!(
            matches!(g.decide(&cfg, &ctx, 100.0, t2 + 1200), Gate::Abstain),
            "released"
        );
        assert!(matches!(
            g.decide(&cfg, &ctx, 0.0, t2 + 1300),
            Gate::Abstain
        ));
    }

    #[test]
    fn gate_daylight_modes() {
        let mut cfg = crate::config::SleepConfig::default();
        let mut g = DaylightGate::default();
        let ctx = asleep_ctx();
        cfg.daylight = "awake".into();
        match g.decide(&cfg, &ctx, 0.0, T0 + 1800) {
            Gate::Run(why) => assert!(why.contains("sun up"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
        assert!(matches!(g.decide(&cfg, &ctx, 0.0, T0 + 1900), Gate::Run(_)));
        cfg.daylight = "sleep".into();
        assert!(
            matches!(g.decide(&cfg, &ctx, 5000.0, T0), Gate::Abstain),
            "daylight sleep"
        );
        // "awake" also forbids the doze on the idle side.
        let mut g2 = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        cfg.daylight = "awake".into();
        assert!(
            matches!(g2.decide(&cfg, &idle, 0.0, T0), Gate::Run(_)),
            "no doze when awake mode"
        );
    }

    #[test]
    fn gate_doze_only_when_idle_and_sun_up() {
        let cfg = crate::config::SleepConfig::default(); // 150 W doze, 300 s
        let t = T0;
        // Night, upcoming slot, or work to do: no doze. (A fresh gate on a
        // planned sleep probes once — that path has its own test.)
        for ctx in [
            GateCtx {
                sun_up: false,
                ..asleep_ctx()
            },
            GateCtx {
                wake_soon: true,
                ..asleep_ctx()
            },
            GateCtx {
                idle: false,
                ..asleep_ctx()
            },
        ] {
            let mut g = DaylightGate::default();
            assert!(
                matches!(g.decide(&cfg, &ctx, 0.0, t + 3730), Gate::Abstain),
                "{ctx:?}"
            );
        }
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        // PV above the doze threshold: no arming.
        assert!(matches!(g.decide(&cfg, &idle, 200.0, t), Gate::Abstain));
        // Below the threshold but not for long enough: still awake.
        assert!(matches!(g.decide(&cfg, &idle, 100.0, t), Gate::Abstain));
        assert!(matches!(
            g.decide(&cfg, &idle, 100.0, t + 299),
            Gate::Abstain
        ));
        // Five minutes of underrun: doze.
        match g.decide(&cfg, &idle, 100.0, t + 300) {
            Gate::Doze(why) => assert!(why.contains("doze"), "{why}"),
            other => panic!("expected Doze, got {other:?}"),
        }
        assert!(
            matches!(g.decide(&cfg, &idle, 0.0, t + 360), Gate::Doze(_)),
            "keeps dozing"
        );
        // A job appears: wake and disarm; arming then restarts from scratch.
        let busy = GateCtx {
            idle: false,
            ..asleep_ctx()
        };
        assert!(matches!(g.decide(&cfg, &busy, 0.0, t + 400), Gate::Abstain));
        assert!(matches!(g.decide(&cfg, &idle, 0.0, t + 401), Gate::Abstain));
    }

    #[test]
    fn gate_dozes_an_idle_awake_unit_after_dark() {
        // The night half of the thermostat: an awake unit with nothing to do
        // only burns the inverters' standby draw, so it dozes exactly like a
        // PV-underrun doze during the day — but without ever probing.
        let cfg = crate::config::SleepConfig::default(); // 150 W doze, 300 s
        let mut g = DaylightGate::default();
        let night_idle = GateCtx {
            sun_up: false,
            planned_sleep: false,
            wake_soon: false,
            idle: true,
        };
        let t = T0;
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t), Gate::Abstain),
            "arming"
        );
        assert!(matches!(
            g.decide(&cfg, &night_idle, 0.0, t + 299),
            Gate::Abstain
        ));
        match g.decide(&cfg, &night_idle, 0.0, t + 300) {
            Gate::Doze(why) => assert!(why.contains("night idle"), "{why}"),
            other => panic!("expected Doze, got {other:?}"),
        }
        // An hour boundary at night is not a probe: it keeps dozing.
        assert!(matches!(
            g.decide(&cfg, &night_idle, 0.0, t + 900),
            Gate::Doze(_)
        ));
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t + 3700), Gate::Doze(_)),
            "no night probe"
        );
        // Work appears (e.g. a reserve-recharge quarter starts): hand back
        // to the plan and re-arm from scratch once it is over.
        let busy = GateCtx {
            idle: false,
            ..night_idle
        };
        assert!(
            matches!(g.decide(&cfg, &busy, 0.0, t + 3800), Gate::Abstain),
            "work wakes it"
        );
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t + 3801), Gate::Abstain),
            "re-arming"
        );
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t + 4101), Gate::Doze(_)),
            "dozes again"
        );
    }

    #[test]
    fn gate_awake_mode_still_dozes_after_dark() {
        // `daylight = "awake"` only forbids daytime dozing — the mode's own
        // promise is "sleep only after dark".
        let cfg = crate::config::SleepConfig {
            daylight: "awake".into(),
            ..Default::default()
        };
        let mut g = DaylightGate::default();
        let night_idle = GateCtx {
            sun_up: false,
            planned_sleep: false,
            wake_soon: false,
            idle: true,
        };
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, T0), Gate::Abstain),
            "arming"
        );
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, T0 + 300), Gate::Doze(_)),
            "night doze"
        );
        // By day the same mode still refuses the doze.
        let mut g2 = DaylightGate::default();
        let day_idle = GateCtx {
            sun_up: true,
            ..night_idle
        };
        match g2.decide(&cfg, &day_idle, 0.0, T0) {
            Gate::Run(why) => assert!(why.contains("sun up"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn gate_probes_hourly_in_a_doze_and_wakes_on_recovery() {
        let cfg = crate::config::SleepConfig::default(); // probe 120 s
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        let t = T0;
        assert!(matches!(g.decide(&cfg, &idle, 100.0, t), Gate::Abstain));
        assert!(matches!(
            g.decide(&cfg, &idle, 100.0, t + 300),
            Gate::Doze(_)
        ));
        // Steady doze until the next hour's probe.
        assert!(matches!(g.decide(&cfg, &idle, 0.0, t + 900), Gate::Doze(_)));
        // Next hour: wake for the probe window.
        let t2 = t + 3600;
        assert!(
            matches!(g.decide(&cfg, &idle, 0.0, t2), Gate::Run(_)),
            "probe wake"
        );
        assert!(
            matches!(g.decide(&cfg, &idle, 400.0, t2 + 60), Gate::Run(_)),
            "measuring"
        );
        // Probe ends with PV at/above the wake threshold: stay awake on the latch.
        match g.decide(&cfg, &idle, 400.0, t2 + 125) {
            Gate::Run(why) => assert!(why.contains("PV 400 W"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
        assert!(
            matches!(g.decide(&cfg, &idle, 400.0, t2 + 200), Gate::Run(_)),
            "harvesting"
        );
        // Re-arm a doze: probe ends still dark: back to sleep.
        let mut g2 = DaylightGate::default();
        assert!(matches!(g2.decide(&cfg, &idle, 50.0, t2), Gate::Abstain));
        assert!(matches!(
            g2.decide(&cfg, &idle, 50.0, t2 + 300),
            Gate::Doze(_)
        ));
        let t3 = t2 + 3600;
        assert!(
            matches!(g2.decide(&cfg, &idle, 0.0, t3), Gate::Run(_)),
            "probe wake"
        );
        match g2.decide(&cfg, &idle, 180.0, t3 + 125) {
            Gate::Doze(why) => assert!(why.contains("doze"), "{why}"),
            other => panic!("expected Doze, got {other:?}"),
        }
        assert!(matches!(
            g2.decide(&cfg, &idle, 0.0, t3 + 200),
            Gate::Doze(_)
        ));
    }

    #[test]
    fn gate_doze_disabled_by_master_switch() {
        let cfg = crate::config::SleepConfig {
            enabled: false,
            ..Default::default()
        };
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        assert!(matches!(g.decide(&cfg, &idle, 0.0, T0), Gate::Abstain));
        assert!(matches!(
            g.decide(&cfg, &idle, 0.0, T0 + 3600),
            Gate::Abstain
        ));
    }

    #[test]
    fn gate_hands_back_to_the_plan_at_a_planned_sleep_boundary() {
        let cfg = crate::config::SleepConfig::default();
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        let t = T0;
        // Doze by day...
        assert!(
            matches!(g.decide(&cfg, &idle, 50.0, t), Gate::Abstain),
            "arming"
        );
        assert!(matches!(
            g.decide(&cfg, &idle, 50.0, t + 300),
            Gate::Doze(_)
        ));
        // ...the night's planned sleep takes over seamlessly (no state flip).
        let asleep = asleep_ctx();
        assert!(
            matches!(g.decide(&cfg, &asleep, 0.0, t + 3600), Gate::Run(_)),
            "probe continues"
        );
        assert!(
            matches!(g.decide(&cfg, &asleep, 0.0, t + 3800), Gate::Abstain),
            "planned sleep owns it"
        );
    }

    #[test]
    fn wake_setpoint_stores_the_measured_surplus_only() {
        let c = cfg_with("optimize"); // charge limit 2000
        let mut s = state_with_soc(60.0);
        s.grid.net_w = -900.0;
        assert_eq!(wake_setpoint(&c, &s), 900);
        s.grid.net_w = 400.0;
        assert_eq!(wake_setpoint(&c, &s), 0);
        s.grid.net_w = -5000.0;
        assert_eq!(wake_setpoint(&c, &s), 2000);
        let mut full = state_with_soc(c.optimizer.max_soc_percent);
        full.grid.net_w = -900.0;
        assert_eq!(wake_setpoint(&c, &full), 0);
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
                eur_kwh: if i < 32 {
                    0.10
                } else if i < 64 {
                    0.35
                } else {
                    0.12
                },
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
    fn a_planner_gets_its_stored_settings_checked() {
        let s = st_with(50.0);
        let ctx = PlannerContext::default();
        let mut c = cfg_opt();
        let plan =
            preview_plan_with_inputs(&c, &s, "test-settings", None, None, &ctx).expect("plan");
        assert_eq!(
            plan.reason, "terminal_value=Some(Number(1.0))",
            "default when nothing is stored"
        );
        let stored: lce_planner_api::Settings =
            serde_json::from_str(r#"{"terminal_value": 5}"#).unwrap();
        c.optimizer
            .planner_settings
            .insert("test-settings".into(), stored);
        let plan =
            preview_plan_with_inputs(&c, &s, "test-settings", None, None, &ctx).expect("plan");
        assert_eq!(
            plan.reason, "terminal_value=Some(Number(2.0))",
            "clamped to the declared max"
        );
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
        s.solar.next_hours = vec![crate::telemetry::SolarSlot {
            start: pv_t,
            local_hhmm: String::new(),
            power_w: 2000.0,
        }];
        let site = lce_planner_api::Site {
            latitude: 55.3,
            longitude: 10.3,
            pv_strings: vec![lce_planner_api::PvString {
                kwp: 8.75,
                tilt_deg: 27.0,
                azimuth_deg: 173.0,
            }],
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
            let _ = r.get_mut().write_all(
                b"HTTP/1.1 500 stub
Content-Length: 0
Connection: close

",
            );
            String::from_utf8(body).unwrap()
        });
        let ctx = PlannerContext {
            history_dir: Some(dir.clone()),
            site: Some(site.clone()),
        };
        let plan = preview_plan_with_inputs(&cfg_opt(), &s, &url, None, None, &ctx);
        assert!(plan.is_some(), "the greedy fallback still plans");
        let body = server.join().unwrap();
        let pin: lce_planner_api::PlannerInput =
            serde_json::from_str(&body).expect("PlannerInput json");
        assert_eq!(pin.history.len(), 1);
        assert_eq!(pin.history[0].load, 400.0);
        assert_eq!(pin.estimated_from, Some(est));
        assert_eq!(pin.pv_raw, vec![(pv_t as i64, 2000.0)]);
        assert_eq!(pin.site, Some(site));
        let sd = pin.state_dir.expect("state_dir");
        assert!(
            std::path::Path::new(&sd).is_dir() && sd.contains("planners"),
            "{sd}"
        );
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
        let has_charge = plan
            .slots
            .iter()
            .any(|x| x.intent == crate::optimizer::Intent::Charge);
        let has_discharge = plan
            .slots
            .iter()
            .any(|x| x.intent == crate::optimizer::Intent::Discharge);
        assert!(
            has_charge && has_discharge,
            "charge={has_charge} discharge={has_discharge}"
        );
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
        c.sleep.enabled = true; // default on: sleep is allowed in the test
        let mut s = st_with(40.0); // room below the 95% cap
        s.pv.power_w = 0.0; // no solar in the forecast
        for planner in ["greedy", "dp"] {
            let plan =
                preview_plan_with_inputs(&c, &s, planner, None, None, &PlannerContext::default())
                    .unwrap_or_else(|| panic!("{planner}: no plan"));
            let charge: f64 = plan
                .slots
                .iter()
                .filter(|x| {
                    matches!(
                        x.intent,
                        crate::optimizer::Intent::Charge | crate::optimizer::Intent::SelfUse
                    )
                })
                .map(|x| x.power_w.max(0.0) * 0.25)
                .sum();
            assert!(
                charge > 100.0,
                "{planner}: only {charge:.0} Wh planned to charge; slots={:?}",
                plan.slots
                    .iter()
                    .map(|x| (x.price, x.intent))
                    .take(40)
                    .collect::<Vec<_>>()
            );
            // And charging is not swallowed by the sleep pass: the plan must
            // contain a charge slot, not only idle/hold/sleep (what a user
            // reads as "it never charges, it only sleeps").
            let kinds: Vec<&str> = plan
                .slots
                .iter()
                .map(|x| match x.intent {
                    crate::optimizer::Intent::Charge => "charge",
                    crate::optimizer::Intent::SelfUse => "selfuse",
                    crate::optimizer::Intent::Discharge => "discharge",
                    crate::optimizer::Intent::Hold => "hold",
                    crate::optimizer::Intent::Sleep => "sleep",
                    crate::optimizer::Intent::Idle => "idle",
                })
                .collect();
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
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default())
            .expect("greedy plan");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default())
            .expect("dp plan");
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
                PriceSlot {
                    start: (now + i * 900) as u64,
                    local_hhmm: String::new(),
                    eur_kwh: p,
                    estimated: false,
                }
            })
            .collect();
        let c = cfg_opt();
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default())
            .expect("greedy");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default())
            .expect("dp");
        let sig = |p: &crate::optimizer::Plan| -> Vec<(i64, i32)> {
            p.slots
                .iter()
                .map(|s| (s.start, s.power_w as i32))
                .collect()
        };
        assert_ne!(sig(&g), sig(&d), "greedy and dp produced identical plans");
    }

    #[test]
    fn load_margin_plans_for_more_house_load() {
        // With selling off a DP discharge is sized to the house, so a 50 %
        // load margin must show as 50 % larger discharges in the peak.
        let now = crate::telemetry::now_unix() as i64;
        let mut s = State::default();
        s.battery.soc_percent = 80.0;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        s.prices.next_slots = (0..96)
            .map(|i| {
                let p = if (40..56).contains(&i) { 0.60 } else { 0.10 };
                PriceSlot {
                    start: (now + i * 900) as u64,
                    local_hhmm: String::new(),
                    eur_kwh: p,
                    estimated: false,
                }
            })
            .collect();
        let max_dis = |margin: f64| -> f64 {
            let mut c = cfg_opt();
            c.optimizer.load_margin_percent = margin;
            let p = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default())
                .expect("dp");
            p.slots.iter().map(|s| -s.power_w).fold(0.0, f64::max)
        };
        let (base, more) = (max_dis(0.0), max_dis(50.0));
        assert!(base > 400.0 && base < 600.0, "base discharge {base}");
        assert!(
            more > base * 1.35,
            "margin did not raise the discharge: {base} -> {more}"
        );
    }

    #[test]
    fn plugin_planner_gets_the_load_margin_on_the_current_load_too() {
        // Like the built-ins, a registered plugin must see the current load
        // scaled by `load_margin_percent` in `load_now_w` (it used to get the
        // raw load while greedy/dp planned for the margined one).
        let mut s = st_with(50.0);
        s.load.net_w = 2000.0;
        let ctx = PlannerContext::default();
        let mut c = cfg_opt();
        c.optimizer.load_margin_percent = 0.0;
        preview_plan_with_inputs(&c, &s, "test-recorder", None, None, &ctx).expect("plan");
        let rec = crate::planners::take_recorded_plugin_input().expect("plugin was called");
        assert_eq!(rec.load_now_w, 2000.0);
        assert!(
            rec.load.is_empty(),
            "no learned forecast: the current load is the load input"
        );
        c.optimizer.load_margin_percent = 20.0;
        preview_plan_with_inputs(&c, &s, "test-recorder", None, None, &ctx).expect("plan");
        let rec = crate::planners::take_recorded_plugin_input().expect("plugin was called");
        assert_eq!(
            rec.load_now_w, 2400.0,
            "20 % load margin on the plugin's load_now_w"
        );
    }

    #[test]
    fn discharge_follow_anti_windup_and_can_lag_cap() {
        // Post-wake warm-up: prev_sp=-1500, battery_w=0 -> holds cold-start 88%
        // instead of winding up toward -10 kW.
        let sp = discharge_follow_guarded(-1500, 1600.0, 0.0, 10_800, true, 1.0);
        assert_eq!(sp, -1408, "expected 88% cold-start hold, got {sp}");

        // Outside the warm-up window a lagging CAN battery_w (0 W) must NOT make
        // the loop forget its setpoint (that gave the 0 W steps of the
        // 2026-12-17 oscillation).
        let sp = discharge_follow_guarded(-1500, 50.0, 0.0, 10_800, false, 1.0);
        assert!(sp <= -1500, "must keep the setpoint, got {sp}");

        // CAN-lag-proof ceiling: fresh step to -2000 while CAN still reports -800 W
        // and grid already settled to +50 W must NOT chop setpoint back to -1150 W.
        let sp2 = discharge_follow_guarded(-2000, 50.0, -800.0, 10_800, false, 1.0);
        assert!(sp2 <= -2000, "must not chop confirmed setpoint: {sp2}");

        // Steady-state inner deadband ±7 W holds steady; +15 W trims gently.
        assert_eq!(discharge_follow_target(-1500, 5.0, 10_800, 1.0), -1500);
        assert_eq!(discharge_follow_target(-1500, 15.0, 10_800, 1.0), -1511);
        // A reduced loop gain (measured strong plant) takes proportionally smaller steps.
        assert_eq!(discharge_follow_target(-1500, 500.0, 10_800, 0.5), -1725);
    }

    /// Tiny plant for the closed discharge loop: a setpoint takes effect after
    /// `delay_s` and with gain `k`, the house draws `load_w`, the meter shows
    /// `load + battery` (discharge is negative).
    struct FollowPlant {
        load_w: f64,
        k: f64,
        queue: std::collections::VecDeque<(usize, f64)>,
        applied: f64,
        p: f64,
        hist: Vec<f64>,
    }

    impl FollowPlant {
        fn new(k: f64, load_w: f64) -> Self {
            FollowPlant {
                load_w,
                k,
                queue: Default::default(),
                applied: 0.0,
                p: 0.0,
                hist: Vec::new(),
            }
        }

        fn step(&mut self, t: usize) -> f64 {
            while self.queue.front().is_some_and(|(at, _)| *at <= t) {
                self.applied = self.queue.pop_front().unwrap().1;
            }
            self.p += (self.applied * self.k - self.p) * (1.0 - (-1.0f64).exp());
            self.hist.push(self.p);
            self.load_w + self.p
        }

        fn battery_w(&self) -> f64 {
            let n = self.hist.len();
            let lag = 4;
            let a = n.saturating_sub(lag + 3);
            let b = n.saturating_sub(lag).max(a + 1).min(n);
            let s = &self.hist[a..b];
            if s.is_empty() {
                0.0
            } else {
                s.iter().sum::<f64>() / s.len() as f64
            }
        }
    }

    /// Runs the paced loop against a plant for `secs`, returns (mean |grid|
    /// over the last 100 s, writes made).
    fn run_follow_loop(k: f64, delay_s: usize, secs: usize, paced: bool) -> (f64, usize) {
        let mut plant = FollowPlant::new(k, 1100.0);
        let mut fl = FollowLoop::default();
        let mut grid_hist: Vec<f64> = Vec::new();
        let (mut confirmed, mut ticks, mut written) = (0i32, 99u32, false);
        let mut last_sent: Option<i32> = None;
        let (mut writes, mut tail) = (0usize, Vec::new());
        for t in 0..secs {
            let g = plant.step(t);
            grid_hist.push(g);
            if t >= secs - 100 {
                tail.push(g.abs());
            }
            if t % 2 != 0 || t < 6 {
                continue;
            }
            ticks = ticks.saturating_add(1);
            let n = grid_hist.len();
            let avg = grid_hist[n.saturating_sub(3)..].iter().sum::<f64>()
                / grid_hist[n.saturating_sub(3)..].len() as f64;
            let gate = if paced {
                fl.gate(ticks, written, g, avg)
            } else {
                // The pre-fix pacing: 1 tick after a write on a fast step, else 2-3.
                let raw = if ticks <= 1 { g } else { avg };
                let fast = raw > 300.0 || raw < -120.0;
                let hold = if fast {
                    ticks < 1
                } else {
                    ticks < 2 || (ticks < 3 && Some(confirmed) != last_sent)
                };
                (!hold).then_some(raw)
            };
            let Some(grid_signal) = gate else { continue };
            let (cold, scale) = if paced {
                (false, fl.scale())
            } else {
                (true, 1.0)
            };
            let sp = discharge_follow_guarded(
                confirmed,
                grid_signal,
                plant.battery_w(),
                10_800,
                cold,
                scale,
            );
            let db = if ticks >= 8 { 8 } else { 20 };
            if last_sent.is_some_and(|l| (sp - l).abs() < db) && ticks < 150 {
                continue;
            }
            if paced {
                fl.on_write(grid_signal, sp - confirmed);
            }
            confirmed = sp;
            last_sent = Some(sp);
            written = true;
            ticks = 0;
            writes += 1;
            plant.queue.push_back((t + delay_s, f64::from(sp)));
        }
        (tail.iter().sum::<f64>() / tail.len() as f64, writes)
    }

    #[test]
    fn follow_loop_is_stable_when_the_plant_is_stronger_and_slower_than_assumed() {
        // 2026-12-17 live: two of three inverters on the bus, every write
        // answered ~2-3x as strong and a few seconds late. The old pacing
        // rang between 0 and -1800 W every 8 s; the paced loop must converge.
        let (old_err, old_writes) = run_follow_loop(2.0, 4, 300, false);
        assert!(
            old_err > 500.0,
            "model must reproduce the oscillation: {old_err}"
        );
        assert!(old_writes > 60, "and the write storm: {old_writes}");

        for (k, delay) in [(1.0, 0), (1.0, 4), (2.0, 3), (2.0, 4), (3.0, 6)] {
            let (err, writes) = run_follow_loop(k, delay, 300, true);
            assert!(
                err < 60.0,
                "k={k} delay={delay}s: mean |grid| {err:.0} W should be small"
            );
            assert!(writes < 40, "k={k} delay={delay}s: {writes} writes");
        }
    }

    #[test]
    fn follow_loop_learns_plant_gain_and_recovers_loop_gain() {
        let mut fl = FollowLoop::default();
        // A write of -1000 W that moved the grid by only -400 W (k = 0.4):
        // effect is seen, gain is learned and clamped, never raising the loop gain.
        fl.on_write(1000.0, -1000);
        fl.gate(1, true, 600.0, 600.0);
        assert!(fl.gate(2, true, 600.0, 600.0).is_some());
        assert!(fl.scale() <= 1.0);
        // Alternating large steps back the gain off ...
        let mut fl = FollowLoop::default();
        for d in [-900, 800, -850] {
            fl.on_write(0.0, d);
        }
        assert!(
            fl.scale() < 0.7,
            "ringing must lower the gain: {}",
            fl.scale()
        );
        // ... and a quiet grid brings it back.
        fl.on_write(0.0, 0);
        for _ in 0..12 {
            fl.gate(8, true, 10.0, 10.0);
        }
        assert!(fl.scale() > 0.9, "quiet loop restores gain: {}", fl.scale());
    }

    #[test]
    fn follow_loop_waits_for_the_effect_before_the_next_write() {
        let mut fl = FollowLoop::default();
        // First action is immediate (nothing written yet).
        assert_eq!(fl.gate(99, false, 1500.0, 1500.0), Some(1500.0));
        fl.on_write(1500.0, -1500);
        // Dead time: the grid has not moved yet, so the loop holds ...
        assert_eq!(fl.gate(2, true, 1500.0, 1500.0), None);
        assert_eq!(fl.gate(3, true, 1480.0, 1490.0), None);
        // ... until the effect shows and settles, or the wait times out.
        assert!(fl.gate(4, true, 200.0, 250.0).is_none(), "still moving");
        assert!(fl.gate(5, true, 100.0, 120.0).is_some());
        fl.on_write(100.0, -90);
        assert!(fl.gate(FollowLoop::MAX_TICKS, true, 100.0, 100.0).is_some());
    }

    #[test]
    fn allocate_per_phase_discharge_honours_inv_phases_and_spillover() {
        // Skewed load [90, 159, 1154] W with non-trivial port->phase map [2, 0, 1]
        // (port 0 feeds L3, port 1 feeds L1, port 2 feeds L2).
        let inv =
            allocate_per_phase_discharge(-1403, [90.0, 159.0, 1154.0], [0, 0, 0], [2, 0, 1], 3600);
        assert_eq!(inv, [-1154, -90, -159]);
        assert_eq!(inv.iter().sum::<i32>(), -1403);

        // Single heavy phase > 3600 W spills over onto remaining phases.
        let sp =
            allocate_per_phase_discharge(-4500, [200.0, 200.0, 4100.0], [0, 0, 0], [0, 1, 2], 3600);
        assert_eq!(sp[2], -3600);
        assert_eq!(sp.iter().sum::<i32>(), -4500);
    }

    #[test]
    fn balance_charge_per_phase_water_fills_and_cuts_hard_spike() {
        let mut st = State::default();
        st.meter.available = true;
        st.meter.updated_at = 1000;
        st.meter.voltage_v = [230.0; 3];
        // L3 heavily loaded at 15 A; L1/L2 lightly loaded at 2 A.
        st.meter.current_a = [2.0, 2.0, 15.0];
        st.meter.power_w = [460, 460, 3450];
        let (inv_w, meter_w, note) =
            balance_charge_per_phase(19.5, 24.6, [0, 1, 2], &st, 1001, 10_800, [0, 0, 0], false);
        assert_eq!(inv_w, meter_w);
        assert_eq!(inv_w[0], 3600);
        assert_eq!(inv_w[1], 3600);
        assert!(
            inv_w[2] > 900 && inv_w[2] <= 1035,
            "L3 headroom: {:?}",
            inv_w
        );
        assert_eq!(note, Some("fuse: per-phase balanced"));

        // Hard melting-fuse spike > 120% (> 24.6 A) cuts immediately to 0 W.
        st.meter.current_a = [2.0, 2.0, 25.0];
        st.meter.power_w = [460, 460, 5750];
        let (inv_spike, _, note_spike) =
            balance_charge_per_phase(19.5, 24.6, [0, 1, 2], &st, 1002, 10_800, [0, 0, 0], true);
        assert_eq!(inv_spike, [0, 0, 0]);
        assert_eq!(note_spike, Some("fuse: hard spike >120% -> 0 W"));

        // Post-wake grace prevents bat_scale=0 sawtooth when CAN battery_w lags at 46 W.
        st.meter.current_a = [10.0, 10.0, 10.0];
        st.meter.power_w = [2300, 2300, 2300];
        st.battery.modules = 3;
        st.battery.power_w = 46.0;
        st.updated_at = 1002;
        let (no_grace, _, _) = balance_charge_per_phase(
            19.5,
            24.6,
            [0, 1, 2],
            &st,
            1002,
            10_800,
            [1800, 1800, 1800],
            false,
        );
        let (with_grace, _, _) = balance_charge_per_phase(
            19.5,
            24.6,
            [0, 1, 2],
            &st,
            1002,
            10_800,
            [1800, 1800, 1800],
            true,
        );
        assert!(
            with_grace[0] > no_grace[0],
            "post-wake grace should preserve headroom: with={with_grace:?} vs without={no_grace:?}"
        );
    }

    #[test]
    fn ev_reservation_only_while_car_is_ramping() {
        let mut st = State::default();
        st.meter.available = true;
        st.meter.updated_at = 1_040;
        st.meter.voltage_v = [230.0; 3];
        st.meter.current_a = [2.0; 3];
        st.meter.power_w = [460; 3];
        st.ev.enabled = true;
        st.ev.session = "charging".into();
        st.ev.target_current_a = 16;
        let run = |s: &State, now: u64| {
            balance_charge_per_phase(19.5, 24.6, [0, 1, 2], s, now, 10_800, [0, 0, 0], false)
                .1
                .iter()
                .sum::<i32>()
        };

        // Gun not reporting an active car (full / not plugged): nothing reserved.
        st.ev.ready = false;
        st.ev.ramp_until = 0;
        assert_eq!(run(&st, 1_002), 10_800);

        // Car just started: its 16 A are reserved (17.5 - 16 = 1.5 A/phase left).
        st.ev.ready = true;
        st.ev.ramp_until = 1_045;
        assert_eq!(run(&st, 1_002), 3 * ((1.5f64 * 230.0) as i32));

        // Window expired while the car still draws less than its target.
        assert_eq!(run(&st, 1_046), 10_800);
    }

    #[test]
    fn pack_soc_spread_detects_imbalance() {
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
        // Live 2026-12-17: discharge to 70% followed by an idle slot; BMS
        // unloaded voltage recovery bumps SoC 70.0% -> 70.33%.
        let mut c = cfg_opt();
        c.sleep.enabled = true;
        c.sleep.prewake_secs = 60;
        c.reserve_percent = 4.0;
        c.override_repeat = true;
        c.override_slots = vec![0x00u8; 96];
        let now_i = 1_797_511_500i64;
        let cur_idx = local_quarter_index(now_i);
        c.override_slots[cur_idx] = (256u16 - 70) as u8;

        let mut latch = TargetLatch::default();
        let t0 = Instant::now();
        let block = current_slot_block(&c, now_i + 120, None);
        assert_eq!(block, SlotBlockKey::DischargeTarget(70));

        let (latched, _) = latch.step(block, 70.0, -900.0, 4.0, false, t0);
        assert!(latched);
        let (latched, _) = latch.step(block, 70.33, 0.0, 4.0, true, t0 + Duration::from_secs(60));
        assert!(latched, "0.33% discharge rebound must stay latched");

        let mut s_rebound = st_with(70.33);
        s_rebound.battery.modules = 3;
        assert!(
            should_sleep_idle(&c, &s_rebound, now_i + 180, None, 0, latched, block),
            "latched discharge target must stay asleep on +0.33% BMS rebound"
        );
        assert!(
            should_sleep_idle(&c, &s_rebound, now_i + 870, None, 0, latched, block),
            "latched discharge target followed by Idle must NOT pre-wake"
        );

        // Optimizer replan ChargeToFull -> IdleSleep -> ChargeToFull keeps the latch.
        let mut opt_latch = TargetLatch::default();
        assert!(
            opt_latch
                .step(SlotBlockKey::ChargeToFull, 100.0, 200.0, 4.0, false, t0)
                .0
        );
        assert!(
            !opt_latch
                .step(
                    SlotBlockKey::IdleSleep,
                    100.0,
                    0.0,
                    4.0,
                    true,
                    t0 + Duration::from_secs(2)
                )
                .0
        );
        assert!(
            opt_latch
                .step(
                    SlotBlockKey::ChargeToFull,
                    99.33,
                    0.0,
                    4.0,
                    true,
                    t0 + Duration::from_secs(10)
                )
                .0,
            "visiting IdleSleep during an optimizer replan must not wipe the 100% latch"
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
}
