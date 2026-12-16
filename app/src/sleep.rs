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

use crate::config::Store as ConfigStore;
use crate::telemetry::Store as TelemStore;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the policy loop may stay silent before we wake the inverters.
const DEADMAN_SECS: u64 = 30;

struct Desired {
    sleep: bool,
    reason: String,
    at: Instant,
    bypass_cooldown: bool,
}

pub struct SleepController {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    desired: Mutex<Desired>,
    /// Currently asserted state (what we last drove the switches to).
    sleeping: Mutex<bool>,
    last_write: Mutex<Instant>,
    /// Timestamp of the last actual sleep <-> wake relay transition (not
    /// periodic re-asserts), used for global toggle cooldown protection.
    last_toggle: Mutex<Option<Instant>>,
    /// Read-only notice is emitted once per sleep request, not per tick.
    dryrun_noted: Mutex<bool>,
}

impl SleepController {
    /// True if any `inverter_*` sysfs node under `mcu_dir` currently reads `"0"`.
    fn any_off(mcu_dir: &str) -> bool {
        let nodes = Self::nodes(mcu_dir);
        !nodes.is_empty()
            && nodes.iter().any(|p| {
                std::fs::read_to_string(p)
                    .map(|s| s.trim() == "0")
                    .unwrap_or(false)
            })
    }

    pub fn new(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<SleepController> {
        let sc = cfg.get().policy.sleep;
        let init_off = Self::any_off(&sc.mcu_dir);
        if init_off {
            telem.update(|s| {
                s.sleep.enabled = sc.enabled;
                s.sleep.sleeping = true;
            });
        }
        let c = Arc::new(SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: init_off,
                reason: if init_off {
                    "startup: inverters already off".into()
                } else {
                    String::new()
                },
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(init_off),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            dryrun_noted: Mutex::new(false),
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

    /// The policy loop's per-tick verdict. Must be called regularly; the
    /// dead-man switch wakes the inverters when updates stop.
    #[allow(dead_code)]
    pub fn set_desired(&self, sleep: bool, reason: &str) {
        self.set_desired_with_bypass(sleep, reason, false);
    }

    /// True if sleep is currently desired or already asserted.
    #[allow(dead_code)]
    pub fn is_desired_sleep(&self) -> bool {
        self.desired.lock().unwrap().sleep || self.sleeping()
    }

    /// Like [`Self::set_desired`], with an optional cooldown bypass for
    /// safety-critical transitions (e.g. emergency sleep at SoC <= 3 % or
    /// charging wake at SoC <= 3 %).
    pub fn set_desired_with_bypass(&self, sleep: bool, reason: &str, bypass_cooldown: bool) {
        let mut d = self.desired.lock().unwrap();
        d.sleep = sleep;
        d.reason = reason.into();
        d.at = Instant::now();
        d.bypass_cooldown = bypass_cooldown;
    }

    /// True while the inverters are asserted off.
    pub fn sleeping(&self) -> bool {
        *self.sleeping.lock().unwrap()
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
        let want = want && !silent && !ev_busy;
        let mut sleeping = self.sleeping.lock().unwrap();
        let reason = if silent {
            "dead-man: policy silent".to_string()
        } else {
            reason
        };
        let bypass_cooldown = policy_bypass || silent || !sc.enabled || ev_busy;
        let cooldown = Duration::from_secs(sc.min_toggle_cooldown_secs);
        let cooldown_ok = bypass_cooldown
            || self
                .last_toggle
                .lock()
                .unwrap()
                .is_none_or(|t| t.elapsed() >= cooldown);

        match (want, *sleeping) {
            (true, false) => {
                if !sc.enabled || !cooldown_ok {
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
                if self.drive(&sc.mcu_dir, false) {
                    *sleeping = true;
                    *self.last_toggle.lock().unwrap() = Some(Instant::now());
                    self.telem.update(|s| {
                        s.sleep.sleeping = true;
                        s.sleep.since = crate::telemetry::now_unix();
                        s.sleep.reason = reason.clone();
                    });
                    self.telem
                        .add_event("info", "sleep", format!("inverters off ({reason})"));
                }
            }
            (true, true) => {
                let due =
                    self.last_write.lock().unwrap().elapsed().as_secs() >= sc.reassert_secs.max(1);
                if due {
                    self.drive(&sc.mcu_dir, false);
                }
            }
            (false, true) => {
                if !cooldown_ok {
                    return;
                }
                if self.drive(&sc.mcu_dir, true) {
                    *sleeping = false;
                    *self.last_toggle.lock().unwrap() = Some(Instant::now());
                    self.telem.update(|s| {
                        s.sleep.sleeping = false;
                        s.sleep.reason = String::new();
                    });
                    let why = if silent {
                        "policy silent (dead-man)"
                    } else if !sc.enabled {
                        "sleep disabled"
                    } else if ev_busy {
                        "EV charging"
                    } else {
                        "slot ended"
                    };
                    self.telem
                        .add_event("info", "sleep", format!("inverters on ({why})"));
                }
            }
            (false, false) => {
                *self.dryrun_noted.lock().unwrap() = false;
            }
        }
        let sleeping_now = *sleeping;
        drop(sleeping);
        self.telem.update(|s| {
            s.sleep.enabled = sc.enabled;
            s.sleep.sleeping = sleeping_now;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let c = SleepController {
            cfg: cfg.clone(),
            telem: telem.clone(),
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            dryrun_noted: Mutex::new(false),
        };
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
    fn deadman_wakes_when_policy_goes_silent() {
        let (dir, cfg, telem) = fixture("deadman");
        let mcu = dir.join("mcu");
        let c = SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: true,
                reason: "t".into(),
                at: Instant::now() - Duration::from_secs(DEADMAN_SECS + 5),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            dryrun_noted: Mutex::new(false),
        };
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_never_touches_the_switches() {
        let (dir, cfg, telem) = fixture("ro");
        let mut c = cfg.get();
        c.control.writes_enabled = false;
        cfg.save(&c).unwrap();
        let mcu = dir.join("mcu");
        let c = SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: true,
                reason: "t".into(),
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            dryrun_noted: Mutex::new(false),
        };
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_hardware_off_state_on_startup_until_policy_decides() {
        let (dir, cfg, telem) = fixture("startup-off");
        let mcu = dir.join("mcu");
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "0").unwrap();
        }
        assert!(SleepController::any_off(mcu.to_str().unwrap()));
        let init_off = SleepController::any_off(mcu.to_str().unwrap());
        let c = SleepController {
            cfg,
            telem: telem.clone(),
            desired: Mutex::new(Desired {
                sleep: init_off,
                reason: "startup".into(),
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(init_off),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            dryrun_noted: Mutex::new(false),
        };
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        assert!(telem.current().sleep.sleeping);
        // Policy decides active slot -> wakes cleanly.
        c.set_desired(false, "active slot");
        c.tick();
        assert!(!c.sleeping());
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_cooldown_blocks_flutter_but_allows_emergency_bypass() {
        let (dir, cfg, telem) = fixture("cooldown");
        let mut cfg_val = cfg.get();
        cfg_val.policy.sleep.enabled = true;
        cfg_val.policy.sleep.min_toggle_cooldown_secs = 300;
        cfg.save(&cfg_val).unwrap();
        let mcu = dir.join("mcu");
        let c = SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
                bypass_cooldown: false,
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            last_toggle: Mutex::new(None),
            dryrun_noted: Mutex::new(false),
        };
        // First transition to sleep succeeds immediately.
        c.set_desired(true, "charge target reached");
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        // Immediate wake request (0.33% SoC bounce) is blocked by 300s cooldown.
        c.set_desired(false, "soc dipped to 99.33%");
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        // Emergency bypass (e.g. charging at 3% SoC) wakes immediately.
        c.set_desired_with_bypass(false, "emergency charge at 3%", true);
        c.tick();
        assert!(!c.sleeping());
        assert_eq!(state(&mcu), ["1", "1", "1"]);

        // Normal sleep right after wake is blocked by cooldown...
        c.set_desired(true, "idle");
        c.tick();
        assert!(!c.sleeping());

        // ...but emergency sleep (SoC <= 3% non-charging) bypasses cooldown!
        c.set_desired_with_bypass(true, "emergency sleep: SoC <= 3.0%", true);
        c.tick();
        assert!(c.sleeping());
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
