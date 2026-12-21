// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Inverter sleep controller. The policy engine decides per tick whether the
// optimizer's current slot is a sleep slot; this controller owns the actual
// switches: the housekeeping MCU's per-inverter power nodes
// (`<mcu_dir>/inverter_0..N`, see docs/DRIVER_OPERATION.md "Housekeeping
// bleed"). Live-verified behaviour that shapes the design:
//
//   * a single write of 0 auto-reverts ~15-20 s later, so the off state is
//     re-asserted every `reassert_secs` while sleeping;
//   * with all inverters off every pack reads 0.00 A — the whole ~170-210 W
//     housekeeping bleed is the inverters;
//   * wake (write 1) is clean: Modbus answers again in ~15-25 s.
//
// Safety: writes honour `control.writes_enabled` (read-only runs only log
// what they would do), and a dead-man switch wakes the inverters when the
// policy loop stops updating the desired state (30 s without an update).

use crate::bus::Bus;
use crate::config::Store as ConfigStore;
use crate::control::Controller;
use crate::telemetry::Store as TelemStore;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the policy loop may stay silent before we wake the inverters.
const DEADMAN_SECS: u64 = 30;
/// Maximum battery power (W) considered unloaded for safe contactor opening
/// (normal inverter housekeeping bleed at 0 W setpoint is ~170-210 W).
const PRE_SLEEP_UNLOADED_W: f64 = 300.0;
const PRE_SLEEP_MAX_DRAIN_NORMAL: Duration = Duration::from_secs(6);
const PRE_SLEEP_MAX_DRAIN_EMERGENCY: Duration = Duration::from_secs(3);

struct Desired {
    sleep: bool,
    reason: String,
    at: Instant,
    bypass_cooldown: bool,
}

pub struct SleepController {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    bus: Mutex<Option<Arc<Bus>>>,
    ctrl: Mutex<Option<Arc<Controller>>>,
    desired: Mutex<Desired>,
    /// Currently asserted state (what we last drove the switches to).
    sleeping: Mutex<bool>,
    /// True once all woken inverters have answered Modbus and passed health
    /// check (false while sleeping or during post-wake boot).
    inverters_ready: AtomicBool,
    /// Timestamp when `inverters on` was asserted and we began waiting for
    /// Modbus readiness (`None` once ready or sleeping).
    waking_since: Mutex<Option<Instant>>,
    /// Timestamp when pre-sleep 0 W unloading started (`None` when not draining).
    draining_since: Mutex<Option<Instant>>,
    /// Last time a pre-sleep 0 W request was sent to `ctrl`.
    last_drain_req: Mutex<Option<Instant>>,
    /// Tracks whether the one-shot grace-period notice has been logged for
    /// the current deferred target (`Some(true)` = sleep, `Some(false)` = wake).
    deferred_noted: Mutex<Option<bool>>,
    /// Tracks whether the one-shot pre-sleep drain notice has been logged.
    drain_noted: Mutex<bool>,
    last_write: Mutex<Instant>,
    /// Timestamp of the last actual sleep <-> wake relay transition (not
    /// periodic re-asserts), used for anti-pendling grace protection.
    last_toggle: Mutex<Option<Instant>>,
    /// Periodic fallback timer when `telem.mcu` is not populated (bench/tests).
    last_check: Mutex<Instant>,
    /// Read-only notice is emitted once per sleep request, not per tick.
    dryrun_noted: Mutex<bool>,
    /// External keep-awake hold (`inhibit`): any controller that needs the
    /// inverters powered (balancing preparation/activation, maintenance,
    /// diagnostics) can hold them on. Expires after `DEADMAN_SECS` without a
    /// refresh so a wedged caller can never keep the bleed running forever.
    hold_awake: Mutex<Option<(Instant, String)>>,
    /// The switches were already power-cycled once during this wake because
    /// part of the bank stayed silent (cleared when the gate opens).
    wake_cycled: AtomicBool,
}

impl SleepController {
    pub fn new(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<SleepController> {
        let initial_sleeping = {
            let sc = &cfg.get().policy.sleep;
            let off = Self::any_off(&sc.mcu_dir);
            if off {
                telem.update(|s| {
                    s.sleep.enabled = sc.enabled;
                    s.sleep.sleeping = true;
                    s.sleep.waking = false;
                    s.sleep.draining = false;
                    s.sleep.grace_remaining_secs = 0;
                    s.sleep.since = crate::telemetry::now_unix();
                    s.sleep.reason = "inverters already off on startup".into();
                });
            }
            off
        };
        let c = Arc::new(SleepController {
            cfg,
            telem,
            bus: Mutex::new(None),
            ctrl: Mutex::new(None),
            desired: Mutex::new(Desired {
                sleep: initial_sleeping,
                reason: if initial_sleeping {
                    "initial hardware state".into()
                } else {
                    String::new()
                },
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(initial_sleeping),
            inverters_ready: AtomicBool::new(!initial_sleeping),
            waking_since: Mutex::new(None),
            draining_since: Mutex::new(None),
            last_drain_req: Mutex::new(None),
            deferred_noted: Mutex::new(None),
            drain_noted: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            last_check: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            wake_cycled: AtomicBool::new(false),
        });
        let c2 = c.clone();
        std::thread::Builder::new()
            .name("sleep".into())
            .spawn(move || loop {
                c2.tick();
                std::thread::sleep(Duration::from_secs(1));
            })
            .expect("spawn sleep thread");
        c
    }

    /// Attach the live Modbus `Bus` and write `Controller` so sleep can unload
    /// setpoints to 0 W before opening contactors, detach the bus during sleep,
    /// and wait for Modbus readiness on wake.
    pub fn attach_hardware(&self, bus: Arc<Bus>, ctrl: Arc<Controller>, wait_for_bus_probe: bool) {
        *self.bus.lock().unwrap() = Some(bus);
        *self.ctrl.lock().unwrap() = Some(ctrl);
        if wait_for_bus_probe && !self.sleeping() {
            self.inverters_ready.store(false, Ordering::Release);
            *self.waking_since.lock().unwrap() = Some(Instant::now());
            self.telem.update(|s| {
                s.sleep.waking = true;
                s.sleep.reason = "connecting to inverters (waiting for Modbus ready)".into();
            });
        }
    }

    /// The policy loop's per-tick verdict. Must be called regularly; the
    /// dead-man switch wakes the inverters when updates stop.
    #[allow(dead_code)]
    pub fn set_desired(&self, sleep: bool, reason: &str) {
        self.set_desired_with_bypass(sleep, reason, false);
    }

    /// Like [`Self::set_desired`], with an optional cooldown bypass for
    /// safety-critical transitions (emergency sleep <= 3 %, charging wake at
    /// <= 3 %, or active EV charging).
    pub fn set_desired_with_bypass(&self, sleep: bool, reason: &str, bypass_cooldown: bool) {
        let mut d = self.desired.lock().unwrap();
        d.sleep = sleep;
        d.reason = reason.into();
        d.at = Instant::now();
        d.bypass_cooldown = bypass_cooldown;
    }

    /// True if sleep is currently desired or already asserted.
    #[allow(dead_code)]
    pub fn is_desired_sleep(&self) -> bool {
        self.desired.lock().unwrap().sleep || self.sleeping()
    }

    /// True while the inverters are asserted off.
    pub fn sleeping(&self) -> bool {
        *self.sleeping.lock().unwrap()
    }

    /// Hold the inverters awake for up to `DEADMAN_SECS` (refresh each tick
    /// while the need lasts). Useful to any controller whose work requires
    /// live inverters even when the price plan asks for sleep.
    pub fn inhibit(&self, reason: &str) {
        *self.hold_awake.lock().unwrap() = Some((Instant::now(), reason.to_string()));
    }

    /// The reason for an unexpired external keep-awake hold, if any.
    fn awake_hold_reason(&self) -> Option<String> {
        let mut h = self.hold_awake.lock().unwrap();
        match h.as_ref() {
            Some((at, reason)) if at.elapsed().as_secs() <= DEADMAN_SECS => Some(reason.clone()),
            Some(_) => {
                *h = None;
                None
            }
            None => None,
        }
    }

    /// True while waiting for pre-sleep 0 W confirmation / unload before
    /// opening the inverter contactors.
    pub fn is_draining(&self) -> bool {
        self.draining_since.lock().unwrap().is_some()
    }

    /// True after `inverters on` while waiting for Modbus readiness on all
    /// inverters.
    pub fn is_waking(&self) -> bool {
        self.waking_since.lock().unwrap().is_some() && !self.inverters_ready.load(Ordering::Acquire)
    }

    /// Elapsed duration since `inverters on` while waiting for Modbus ready.
    pub fn waking_elapsed(&self) -> Option<Duration> {
        self.waking_since.lock().unwrap().map(|t| t.elapsed())
    }

    /// True only when inverters are powered on, not draining into sleep, and
    /// have answered Modbus cleanly after waking. While false, policy clamps
    /// its target to 0 W and emits no non-zero Modbus setpoint writes.
    pub fn ready_for_setpoints(&self) -> bool {
        !self.sleeping() && !self.is_draining() && self.inverters_ready.load(Ordering::Acquire)
    }

    /// Called by `Poller` once woken inverter ports answer Modbus (`0x0FD8` +
    /// `0x0FA0`) cleanly, opening the setpoint gate for policy and EV-gun.
    pub fn mark_inverters_ready(&self, online: usize, total: usize) {
        if self.sleeping() || self.is_draining() {
            return;
        }
        if !self.inverters_ready.swap(true, Ordering::AcqRel) {
            self.wake_cycled.store(false, Ordering::Release);
            let elapsed = self
                .waking_since
                .lock()
                .unwrap()
                .take()
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0);
            self.telem.update(|s| {
                s.sleep.waking = false;
                s.sleep.draining = false;
                s.sleep.grace_remaining_secs = 0;
                s.sleep.reason.clear();
            });
            self.telem.add_event(
                "info",
                "sleep",
                format!("inverters ready ({online}/{total} online in {elapsed}s)"),
            );
        }
    }

    /// The inverter power nodes present under `mcu_dir`, sorted.
    fn nodes(mcu_dir: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(Path::new(mcu_dir))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| {
                        n.strip_prefix("inverter_")
                            .map(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
                            .unwrap_or(false)
                    })
                    .map(|n| Path::new(mcu_dir).join(n))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// True if any existing `inverter_*` sysfs switch currently reads `"0"`.
    fn any_off(mcu_dir: &str) -> bool {
        Self::nodes(mcu_dir).iter().any(|p| {
            std::fs::read_to_string(p)
                .map(|s| s.trim() == "0")
                .unwrap_or(false)
        })
    }

    /// Drive all switches to `on`/`off`; true when every write succeeded.
    fn drive(&self, mcu_dir: &str, on: bool) -> bool {
        let nodes = Self::nodes(mcu_dir);
        if nodes.is_empty() {
            self.telem.add_event(
                "error",
                "sleep",
                format!("no inverter_* nodes under {mcu_dir}"),
            );
            return false;
        }
        let val: &[u8] = if on { b"1" } else { b"0" };
        let mut ok = true;
        for n in &nodes {
            if let Err(e) = std::fs::write(n, val) {
                self.telem
                    .add_event("error", "sleep", format!("write {}: {e}", n.display()));
                ok = false;
            }
        }
        if ok {
            *self.last_write.lock().unwrap() = Instant::now();
        }
        ok
    }

    /// Self-heal for inverters that stay silent although their switches read
    /// "on" (seen live 2026-12-21 after a wake: no answer for 10 minutes until
    /// the switches were toggled by hand): switch them off, wait, switch them
    /// on and treat it as a fresh wake. Not while sleeping or draining.
    /// Blocks the caller for ~5 s, so it belongs on the poll thread, which has
    /// no bus to serve at that point.
    pub fn power_cycle(&self) -> bool {
        if self.sleeping() || self.is_draining() {
            return false;
        }
        let cfg = self.cfg.get();
        let dir = cfg.policy.sleep.mcu_dir.clone();
        if !cfg.control.writes_enabled || Self::nodes(&dir).is_empty() {
            return false;
        }
        self.telem.add_event(
            "warn",
            "sleep",
            "inverters silent although switched on: power-cycling the switches",
        );
        self.detach_bus_and_clear_verified();
        if !self.drive(&dir, false) {
            return false;
        }
        std::thread::sleep(Duration::from_secs(5));
        let on = self.drive(&dir, true);
        self.inverters_ready.store(false, Ordering::Release);
        *self.waking_since.lock().unwrap() = Some(Instant::now());
        *self.last_toggle.lock().unwrap() = Some(Instant::now());
        self.telem.update(|s| s.sleep.waking = true);
        on
    }

    /// Clear pre-sleep drain tracking state.
    fn clear_drain(&self) {
        *self.draining_since.lock().unwrap() = None;
        *self.last_drain_req.lock().unwrap() = None;
        *self.drain_noted.lock().unwrap() = false;
    }

    /// Detach any attached Modbus bus and invalidate cached verified setpoints
    /// so powered-down inverters never receive writes and a fresh wake always
    /// re-probes cleanly.
    fn detach_bus_and_clear_verified(&self) {
        if let Some(bus) = self.bus.lock().unwrap().as_ref() {
            bus.detach();
        }
        if let Some(ctrl) = self.ctrl.lock().unwrap().as_ref() {
            ctrl.clear_verified();
        }
    }

    /// Request 0 W setpoint unload before opening contactors, returning
    /// `(unloaded_now, elapsed_draining)` when hardware bus is attached and
    /// connected, or `(true, Duration::ZERO)` when no bus is connected.
    fn drive_pre_sleep_zero(&self) -> (bool, Duration) {
        let bus_opt = self.bus.lock().unwrap().clone();
        let ctrl_opt = self.ctrl.lock().unwrap().clone();
        let (Some(bus), Some(ctrl)) = (bus_opt, ctrl_opt) else {
            return (true, Duration::ZERO);
        };
        if !bus.is_connected() {
            return (true, Duration::ZERO);
        }
        let st = ctrl.status();
        let zero_confirmed = st.verified.get(&crate::regs::hs_control::MAX_POWER) == Some(&0)
            || st.verified_per_phase == Some([0, 0, 0]);
        let power_unloaded = self.telem.current().battery.power_w.abs() <= PRE_SLEEP_UNLOADED_W;
        let since = {
            let mut ds = self.draining_since.lock().unwrap();
            *ds.get_or_insert_with(Instant::now)
        };
        if !zero_confirmed {
            let mut last_req = self.last_drain_req.lock().unwrap();
            let due = last_req.is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
            if due {
                *last_req = Some(Instant::now());
                ctrl.request_per_phase(
                    crate::regs::hs_control::MAX_POWER,
                    [0, 0, 0],
                    crate::control::SAFETY_SOURCE,
                    "pre-sleep unload -> 0 W",
                );
            }
        }
        let unloaded = zero_confirmed && power_unloaded;
        if !unloaded {
            let mut noted = self.drain_noted.lock().unwrap();
            if !*noted {
                *noted = true;
                self.telem
                    .add_event("info", "sleep", "draining inverters to 0 W before sleep");
            }
        }
        (unloaded, since.elapsed())
    }

    /// One iteration of the control loop (separate from the thread so tests
    /// can drive it directly).
    fn tick(&self) {
        let (want, reason, silent, policy_bypass) = {
            let d = self.desired.lock().unwrap();
            (
                d.sleep,
                d.reason.clone(),
                d.at.elapsed().as_secs() > DEADMAN_SECS,
                d.bypass_cooldown,
            )
        };
        let cfg = self.cfg.get();
        let sc = &cfg.policy.sleep;
        let writes = cfg.control.writes_enabled;
        // The EV gun is powered from the inverter rail: keep the inverters on
        // only when an EV session is actually active or the EV policy wants to
        // charge (>= 6 A). A plugged-in idle car in off/manual/outside-schedule
        // mode must NOT prevent inverter sleep.
        // (The external OCPP wallbox is wired on the house side: it keeps its
        // grid power through sleep, so its charging does not depend on the
        // inverters and does not hold them on.)
        let ev_busy = {
            let st = self.telem.current();
            let s = st.ev.session.as_str();
            st.ev.available
                && st.ev.enabled
                && (s == "charging"
                    || s == "starting"
                    || s == "waking"
                    || s == "stopping"
                    || st.ev.desired_current_a >= crate::ev::MIN_CURRENT_A)
        };
        let hold = self.awake_hold_reason();
        let want = want && !silent && !ev_busy && hold.is_none();
        let mut sleeping = self.sleeping.lock().unwrap();
        let reason = if silent {
            "dead-man: policy silent".to_string()
        } else if let Some(h) = &hold {
            format!("kept awake: {h}")
        } else {
            reason
        };
        let bypass_cooldown = policy_bypass || silent || !sc.enabled || ev_busy || hold.is_some();
        let cooldown = Duration::from_secs(sc.min_toggle_cooldown_secs);
        let toggle_elapsed = self.last_toggle.lock().unwrap().map(|t| t.elapsed());
        let cooldown_ok = bypass_cooldown || toggle_elapsed.is_none_or(|el| el >= cooldown);
        let grace_rem = if cooldown_ok {
            0
        } else {
            toggle_elapsed
                .map(|el| cooldown.saturating_sub(el).as_secs().max(1))
                .unwrap_or(0)
        };

        match (want, *sleeping) {
            (true, false) => {
                if !sc.enabled {
                    self.clear_drain();
                    *self.deferred_noted.lock().unwrap() = None;
                    return;
                }
                // Even during a grace period before sleep, immediately clamp
                // and request 0 W so the inverters idle safely at 0 W while
                // waiting to open contactors.
                let (unloaded, drain_elapsed) = if writes {
                    self.drive_pre_sleep_zero()
                } else {
                    (true, Duration::ZERO)
                };
                if !cooldown_ok {
                    let mut noted = self.deferred_noted.lock().unwrap();
                    if *noted != Some(true) {
                        *noted = Some(true);
                        self.telem.add_event(
                            "info",
                            "sleep",
                            format!(
                                "grace period before sleep: waiting {grace_rem}s before switching inverters off (clamped to 0 W)"
                            ),
                        );
                    }
                    self.telem.update(|s| {
                        s.sleep.enabled = sc.enabled;
                        s.sleep.sleeping = false;
                        s.sleep.waking = false;
                        s.sleep.draining = true;
                        s.sleep.grace_remaining_secs = grace_rem;
                        s.sleep.reason = format!("grace period before sleep ({grace_rem}s, 0 W)");
                    });
                    return;
                }
                if !writes {
                    let mut noted = self.dryrun_noted.lock().unwrap();
                    if !*noted {
                        *noted = true;
                        self.telem.add_event(
                            "info",
                            "sleep",
                            format!("DRY-RUN: would switch inverters off ({reason})"),
                        );
                    }
                    return;
                }
                let max_drain = if bypass_cooldown {
                    PRE_SLEEP_MAX_DRAIN_EMERGENCY
                } else {
                    PRE_SLEEP_MAX_DRAIN_NORMAL
                };
                if !unloaded && drain_elapsed < max_drain {
                    self.telem.update(|s| {
                        s.sleep.enabled = sc.enabled;
                        s.sleep.sleeping = false;
                        s.sleep.waking = false;
                        s.sleep.draining = true;
                        s.sleep.grace_remaining_secs = 0;
                        s.sleep.reason = "draining to 0 W before sleep".into();
                    });
                    return;
                }
                self.clear_drain();
                *self.deferred_noted.lock().unwrap() = None;
                *self.waking_since.lock().unwrap() = None;
                self.inverters_ready.store(false, Ordering::Release);
                self.detach_bus_and_clear_verified();
                if self.drive(&sc.mcu_dir, false) {
                    *sleeping = true;
                    *self.last_toggle.lock().unwrap() = Some(Instant::now());
                    self.telem.update(|s| {
                        s.sleep.enabled = sc.enabled;
                        s.sleep.sleeping = true;
                        s.sleep.waking = false;
                        s.sleep.draining = false;
                        s.sleep.grace_remaining_secs = 0;
                        s.sleep.since = crate::telemetry::now_unix();
                        s.sleep.reason = reason.clone();
                    });
                    self.telem
                        .add_event("info", "sleep", format!("inverters off ({reason})"));
                }
            }
            (true, true) => {
                self.clear_drain();
                *self.deferred_noted.lock().unwrap() = None;
                let due =
                    self.last_write.lock().unwrap().elapsed().as_secs() >= sc.reassert_secs.max(1);
                if writes && due {
                    self.drive(&sc.mcu_dir, false);
                }
            }
            (false, true) => {
                self.clear_drain();
                if !cooldown_ok {
                    let mut noted = self.deferred_noted.lock().unwrap();
                    if *noted != Some(false) {
                        *noted = Some(false);
                        self.telem.add_event(
                            "info",
                            "sleep",
                            format!(
                                "grace period to activate: waiting {grace_rem}s before waking inverters"
                            ),
                        );
                    }
                    self.telem.update(|s| {
                        s.sleep.enabled = sc.enabled;
                        s.sleep.sleeping = true;
                        s.sleep.waking = false;
                        s.sleep.draining = false;
                        s.sleep.grace_remaining_secs = grace_rem;
                        s.sleep.reason = format!("grace period to activate ({grace_rem}s)");
                    });
                    return;
                }
                *self.deferred_noted.lock().unwrap() = None;
                self.detach_bus_and_clear_verified();
                if writes && self.drive(&sc.mcu_dir, true) {
                    *sleeping = false;
                    *self.last_toggle.lock().unwrap() = Some(Instant::now());
                    let has_bus = self.bus.lock().unwrap().is_some()
                        && cfg.hardware.bus_enabled
                        && !cfg.hardware.simulate;
                    let why = if silent {
                        "policy silent (dead-man)"
                    } else if !sc.enabled {
                        "sleep disabled"
                    } else if ev_busy {
                        "EV charging"
                    } else {
                        "slot ended"
                    };
                    if has_bus {
                        self.inverters_ready.store(false, Ordering::Release);
                        *self.waking_since.lock().unwrap() = Some(Instant::now());
                        self.telem.update(|s| {
                            s.sleep.enabled = sc.enabled;
                            s.sleep.sleeping = false;
                            s.sleep.waking = true;
                            s.sleep.draining = false;
                            s.sleep.grace_remaining_secs = 0;
                            s.sleep.reason = "waking inverters (waiting for Modbus ready)".into();
                        });
                        self.telem.add_event(
                            "info",
                            "sleep",
                            format!("inverters on ({why}; waiting for Modbus ready)"),
                        );
                    } else {
                        self.inverters_ready.store(true, Ordering::Release);
                        *self.waking_since.lock().unwrap() = None;
                        self.telem.update(|s| {
                            s.sleep.enabled = sc.enabled;
                            s.sleep.sleeping = false;
                            s.sleep.waking = false;
                            s.sleep.draining = false;
                            s.sleep.grace_remaining_secs = 0;
                            s.sleep.reason = String::new();
                        });
                        self.telem
                            .add_event("info", "sleep", format!("inverters on ({why})"));
                    }
                }
            }
            (false, false) => {
                self.clear_drain();
                *self.deferred_noted.lock().unwrap() = None;
                *self.dryrun_noted.lock().unwrap() = false;
                // Degraded safety fallback: if Poller already connected >=1 port
                // and >45 s have elapsed since `inverters on`, release the gate.
                if self.is_waking()
                    && self
                        .waking_elapsed()
                        .is_some_and(|d| d >= Duration::from_secs(45))
                {
                    let connected = self
                        .bus
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|b| (b.len(), b.slot_count()))
                        .unwrap_or((0, 0));
                    if connected.0 > 0 {
                        // Part of the bank still silent: switch the inverters
                        // off and on once before settling for a degraded bank
                        // (seen live 2026-12-21 09:13: two of three stayed
                        // silent after a wake and only recovered later). The
                        // setpoint gate is still closed, so nothing flows
                        // through the contactors while they open.
                        let retry = writes
                            && wake_retry_due(
                                connected.0,
                                connected.1,
                                self.wake_cycled.load(Ordering::Acquire),
                            );
                        drop(sleeping);
                        if retry {
                            self.wake_cycled.store(true, Ordering::Release);
                            self.power_cycle();
                            return;
                        }
                        self.mark_inverters_ready(connected.0, connected.1.max(connected.0));
                        return;
                    }
                }
                if writes {
                    // Live-benchmarked 2026-12-14: each sysfs read of `inverter_N`
                    // performs a ~102 ms synchronous UART transaction to the
                    // housekeeping MCU (305 ms for 3 files). Check the 5 s cached
                    // `telem.mcu.inverter` snapshot in RAM (0 ms) first, falling
                    // back to a 30 s sysfs check only when MCU sysfs polling is
                    // absent (e.g. standalone tests).
                    let mcu_snap = self.telem.current().mcu;
                    let cooldown_ok =
                        self.last_write.lock().unwrap().elapsed() >= Duration::from_secs(10);
                    let need_sysfs_check = if mcu_snap.present && !mcu_snap.inverter.is_empty() {
                        cooldown_ok && mcu_snap.inverter.iter().any(|v| v.trim() == "0")
                    } else {
                        let mut lc = self.last_check.lock().unwrap();
                        if cooldown_ok && lc.elapsed() >= Duration::from_secs(30) {
                            *lc = Instant::now();
                            true
                        } else {
                            false
                        }
                    };
                    if need_sysfs_check
                        && Self::any_off(&sc.mcu_dir)
                        && self.drive(&sc.mcu_dir, true)
                    {
                        self.telem
                            .add_event("info", "sleep", "inverters on (hardware was off)");
                    }
                }
            }
        }
        let sleeping_now = *sleeping;
        let waking_now = self.is_waking();
        let draining_now = self.is_draining();
        drop(sleeping);
        self.telem.update(|s| {
            s.sleep.enabled = sc.enabled;
            s.sleep.sleeping = sleeping_now;
            s.sleep.waking = waking_now;
            s.sleep.draining = draining_now;
            s.sleep.grace_remaining_secs = 0;
        });
    }

    /// Test hook: a controller without the 1 s background thread, so tests
    /// drive `tick_for_test` synchronously.
    #[cfg(test)]
    pub(crate) fn new_detached(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
    ) -> Arc<SleepController> {
        Arc::new(SleepController {
            cfg,
            telem,
            bus: Mutex::new(None),
            ctrl: Mutex::new(None),
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(false),
            inverters_ready: AtomicBool::new(true),
            waking_since: Mutex::new(None),
            draining_since: Mutex::new(None),
            last_drain_req: Mutex::new(None),
            deferred_noted: Mutex::new(None),
            drain_noted: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            last_check: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            wake_cycled: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn tick_for_test(&self) {
        self.tick();
    }

    /// Test hook: make the next sleeping tick due to re-assert the switches.
    #[cfg(test)]
    pub(crate) fn force_reassert_due_for_test(&self) {
        *self.last_write.lock().unwrap() = Instant::now() - Duration::from_secs(3600);
    }
}

/// A wake whose bank is only partly answering after the wait gets one
/// power-cycle of the switches; the second time it settles for what answers.
fn wake_retry_due(online: usize, total: usize, already_cycled: bool) -> bool {
    !already_cycled && online > 0 && online < total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partly_silent_bank_is_power_cycled_once_per_wake() {
        assert!(wake_retry_due(1, 3, false));
        assert!(wake_retry_due(2, 3, false));
        assert!(!wake_retry_due(1, 3, true), "only once per wake");
        assert!(!wake_retry_due(3, 3, false), "a healthy bank is left alone");
        assert!(
            !wake_retry_due(0, 3, false),
            "all silent has its own self-heal"
        );
    }

    fn fixture(tag: &str) -> (PathBuf, Arc<ConfigStore>, Arc<TelemStore>) {
        let dir = std::env::temp_dir().join(format!("emaldo-sleep-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mcu = dir.join("mcu");
        std::fs::create_dir_all(&mcu).unwrap();
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "1").unwrap();
        }
        std::fs::write(
            dir.join("config.json"),
            format!(
                r#"{{"driver": {{"control": {{"writes_enabled": true}}, "policy": {{"sleep": {{"mcu_dir": "{}", "min_toggle_cooldown_secs": 0}}}}}}}}"#,
                mcu.display()
            ),
        )
        .unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        (dir, cfg, TelemStore::new())
    }

    fn test_ctrl(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        initial_sleeping: bool,
    ) -> SleepController {
        SleepController {
            cfg,
            telem,
            bus: Mutex::new(None),
            ctrl: Mutex::new(None),
            desired: Mutex::new(Desired {
                sleep: initial_sleeping,
                reason: String::new(),
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(initial_sleeping),
            inverters_ready: AtomicBool::new(!initial_sleeping),
            waking_since: Mutex::new(None),
            draining_since: Mutex::new(None),
            last_drain_req: Mutex::new(None),
            deferred_noted: Mutex::new(None),
            drain_noted: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            last_check: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            wake_cycled: AtomicBool::new(false),
        }
    }

    fn state(mcu: &Path) -> Vec<String> {
        SleepController::nodes(mcu.to_str().unwrap())
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    #[test]
    fn sleeps_reasserts_and_wakes() {
        let (dir, cfg, telem) = fixture("cycle");
        let mcu = dir.join("mcu");
        let c = test_ctrl(cfg.clone(), telem.clone(), false);
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());

        c.set_desired(true, "test sleep");
        c.tick();
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        assert!(c.sleeping());
        assert!(telem.current().sleep.sleeping);

        // External revert (the MCU auto-restore) is corrected on re-assert.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "1").unwrap();
        }
        *c.last_write.lock().unwrap() = Instant::now() - Duration::from_secs(10);
        c.set_desired(true, "test sleep");
        c.tick();
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        c.set_desired(false, "slot ended");
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        assert!(!telem.current().sleep.sleeping);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn silent_inverters_are_power_cycled_and_treated_as_a_fresh_wake() {
        let (dir, cfg, telem) = fixture("powercycle");
        let mcu = dir.join("mcu");
        let c = test_ctrl(cfg, telem.clone(), false);
        assert!(c.power_cycle());
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(c.is_waking());
        assert!(telem
            .events()
            .iter()
            .any(|e| e.message.contains("power-cycling")));
        // Not while the unit sleeps on purpose.
        let c = test_ctrl(c.cfg.clone(), telem, true);
        assert!(!c.power_cycle());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_inhibit_keeps_inverters_awake_and_expires() {
        let (dir, cfg, telem) = fixture("inhibit");
        let mcu = dir.join("mcu");
        let c = SleepController::new_detached(cfg, telem);
        c.set_desired(true, "planned sleep");
        c.inhibit("grid rewards: preparing");
        c.tick_for_test();
        assert!(!c.sleeping(), "inhibit overrides a sleep request");
        assert_eq!(state(&mcu), ["1", "1", "1"]);

        // Let the hold expire while sleep is still desired: inverters turn off.
        *c.hold_awake.lock().unwrap() = Some((
            Instant::now() - Duration::from_secs(DEADMAN_SECS + 1),
            "old".into(),
        ));
        c.set_desired(true, "planned sleep");
        c.tick_for_test();
        assert!(c.sleeping(), "expired inhibit no longer blocks sleep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deadman_wakes_when_policy_goes_silent() {
        let (dir, cfg, telem) = fixture("deadman");
        let mcu = dir.join("mcu");
        let c = test_ctrl(cfg, telem, false);
        *c.desired.lock().unwrap() = Desired {
            sleep: true,
            reason: "t".into(),
            at: Instant::now() - Duration::from_secs(DEADMAN_SECS + 5),
            bypass_cooldown: false,
        };
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_never_touches_the_switches() {
        let (dir, cfg, telem) = fixture("ro");
        let mut cfg_v = cfg.get();
        cfg_v.control.writes_enabled = false;
        cfg.save(&cfg_v).unwrap();
        let mcu = dir.join("mcu");
        let c = test_ctrl(cfg, telem, false);
        c.set_desired(true, "t");
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wakes_inverters_left_off_from_before_restart() {
        let (dir, cfg, telem) = fixture("restart_off");
        let mcu = dir.join("mcu");
        // Simulate driver restarting mid-sleep while inverters are already off.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "0").unwrap();
        }
        assert!(SleepController::any_off(mcu.to_str().unwrap()));
        let initial = SleepController::any_off(mcu.to_str().unwrap());
        let c = test_ctrl(cfg, telem.clone(), initial);
        // Holding initial state before policy decides keeps them off.
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        // Once policy asks for an active slot (want_sleep = false), inverters wake.
        c.set_desired(false, "discharge slot");
        c.tick();
        assert!(!c.sleeping());
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!telem.current().sleep.sleeping);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn awake_branch_uses_cached_mcu_ram_and_heals_when_ram_reports_zero() {
        let (dir, cfg, telem) = fixture("ram_heal");
        let mcu = dir.join("mcu");
        // Populate telem.mcu as live `poll_mcu` does (all 3 inverters reported "1").
        telem.update(|s| {
            s.mcu.present = true;
            s.mcu.inverter = vec!["1".into(), "1".into(), "1".into()];
        });
        let c = test_ctrl(cfg, telem.clone(), false);
        *c.last_check.lock().unwrap() = Instant::now();
        // Corrupt disk file silently while RAM cache still says "1": 1 Hz tick
        // must NOT read sysfs every second when RAM cache reports all "1".
        std::fs::write(mcu.join("inverter_1"), "0").unwrap();
        c.tick();
        assert_eq!(state(&mcu), ["1", "0", "1"]);

        // As soon as 5 s `poll_mcu` refreshes RAM cache with "0", awake tick heals it to "1".
        telem.update(|s| {
            s.mcu.inverter = vec!["1".into(), "0".into(), "1".into()];
        });
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_cooldown_blocks_flutter_but_allows_emergency_bypass() {
        let (dir, cfg, telem) = fixture("cooldown");
        let mut cfg_val = cfg.get();
        cfg_val.policy.sleep.enabled = true;
        cfg_val.policy.sleep.min_toggle_cooldown_secs = 30;
        cfg.save(&cfg_val).unwrap();
        let mcu = dir.join("mcu");
        let c = test_ctrl(cfg, telem.clone(), false);
        // First transition to sleep succeeds immediately.
        c.set_desired(true, "charge target reached");
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        // Immediate wake request is deferred by 30 s grace period and reported cleanly.
        c.set_desired(false, "soc dipped to 99.33%");
        c.tick();
        assert!(c.sleeping());
        assert!(!c.ready_for_setpoints());
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        assert!(telem
            .current()
            .sleep
            .reason
            .contains("grace period to activate"));
        assert!(telem.current().sleep.grace_remaining_secs > 0);

        // Emergency bypass (e.g. charging at 3% SoC or EV wake) wakes immediately.
        c.set_desired_with_bypass(false, "emergency charge at 3%", true);
        c.tick();
        assert!(!c.sleeping());
        assert_eq!(state(&mcu), ["1", "1", "1"]);

        // Normal sleep right after wake is blocked by 30 s grace...
        c.set_desired(true, "idle");
        c.tick();
        assert!(!c.sleeping());
        assert!(telem
            .current()
            .sleep
            .reason
            .contains("grace period before sleep"));

        // ...but emergency sleep (SoC <= 3% non-charging) bypasses grace!
        c.set_desired_with_bypass(true, "emergency sleep: SoC <= 3.0%", true);
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grace_period_30s_logs_once_and_holds_ready_false_until_modbus_ready() {
        let (dir, cfg, telem) = fixture("grace_ready");
        let mut cfg_val = cfg.get();
        cfg_val.policy.sleep.enabled = true;
        cfg_val.policy.sleep.min_toggle_cooldown_secs = 30;
        cfg_val.hardware.bus_enabled = true;
        cfg_val.hardware.simulate = false;
        cfg.save(&cfg_val).unwrap();
        let bus = Bus::new();
        let ctrl = Controller::new(cfg.clone(), telem.clone(), bus.clone(), dir.clone());
        let c = test_ctrl(cfg, telem.clone(), false);
        c.attach_hardware(bus, ctrl, false);

        // Enter sleep cleanly.
        c.set_desired(true, "idle");
        c.tick();
        assert!(c.sleeping());
        assert!(!c.ready_for_setpoints());

        // Request wake twice during grace period -> logs "grace period to activate" only once.
        c.set_desired(false, "manual discharge");
        c.tick();
        c.tick();
        assert!(c.sleeping());
        assert!(!c.ready_for_setpoints());
        let grace_logs = telem
            .events()
            .into_iter()
            .filter(|e| e.source == "sleep" && e.message.contains("grace period to activate"))
            .count();
        assert_eq!(grace_logs, 1, "grace notice must not spam per tick");

        // Simulate grace expiry -> switches on, enters waking state, still NOT ready for setpoints.
        *c.last_toggle.lock().unwrap() = Some(Instant::now() - Duration::from_secs(31));
        c.tick();
        assert!(!c.sleeping());
        assert!(c.is_waking());
        assert!(!c.ready_for_setpoints());
        assert!(telem.current().sleep.waking);

        // Once Poller confirms 3/3 inverters answer Modbus, setpoint gate opens.
        c.mark_inverters_ready(3, 3);
        assert!(!c.is_waking());
        assert!(c.ready_for_setpoints());
        assert!(!telem.current().sleep.waking);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_sleep_drains_to_zero_and_waits_for_unload_before_cutting_power() {
        let (dir, cfg, telem) = fixture("drain");
        let mcu = dir.join("mcu");
        // Simulate active discharge (-1000 W) when sleep is requested.
        telem.update(|s| {
            s.battery.power_w = -1000.0;
        });
        let bus = Bus::new();
        let ctrl = Controller::new(cfg.clone(), telem.clone(), bus.clone(), dir.clone());
        // Without a connected bus, drain completes immediately (no UART to unload).
        let c = test_ctrl(cfg, telem.clone(), false);
        c.attach_hardware(bus.clone(), ctrl, false);
        assert!(!bus.is_connected());
        c.set_desired(true, "idle");
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
