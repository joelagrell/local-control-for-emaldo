// SPDX-License-Identifier: GPL-3.0-only
//
// Fork add-on: sleeping the inverters on every idle slot, and the target latch
// that keeps a reached charge/discharge target from waking them again.
//
// Upstream only sleeps in an optimizer plan's Sleep slots and never during a
// schedule override. The fork also sleeps on idle overrides, at the min-SoC
// floor and on charge/discharge slots whose target is reached. The BMS SoC
// rebounds ~0.33 % when the load comes off, so a reached target is latched
// with 2.5 % hysteresis; otherwise the unit chatters between sleep and wake.

use crate::optimizer::{Intent, Plan};
use crate::policy::{discharge_floor, schedule_slot};
use crate::telemetry::State;
use std::time::{Duration, Instant};

/// Emergency sleep SoC threshold (%): non-charging modes may immediately sleep
/// bypassing the global toggle cooldown; charging modes may wake immediately.
pub const EMERGENCY_SLEEP_SOC: f64 = 3.0;
const FULL_SOC_HARD: f64 = 99.9;
const FULL_SOC_TAPER_MIN: f64 = 99.3;
const FULL_TAPER_MAX_POWER_W: f64 = 250.0;
const FULL_TAPER_HOLD: Duration = Duration::from_secs(120);
const REARM_HYSTERESIS_PCT: f64 = 2.5;

/// Per-pack SoC spread (percentage points) that opens a 100 % top-balance window.
pub const SPREAD_OPEN_PCT: u16 = 8;
/// The window closes when the packs are this close again (or the bank is full).
pub const SPREAD_CLOSE_PCT: u16 = 3;

/// Maximum per-pack SoC spread across CAN battery packs, or 0 when fewer than
/// 2 packs report a non-zero SoC.
pub fn pack_soc_spread(st: &State) -> u16 {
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

/// True when the current slot is an active discharge slot whose SoC is still
/// above both the reserve floor and any slot-specific target SoC.
pub fn is_active_discharge_slot(
    cfg: &crate::config::PolicyConfig,
    st: &State,
    now_i: i64,
    plan: Option<&Plan>,
) -> bool {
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

/// Logical slot block identity for target-latching across contiguous 15-min
/// slots of the same intent/target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotBlockKey {
    IdleSleep,
    ChargeToFull,
    ChargeTarget(u8),
    DischargeTarget(u8),
    CoverHouse,
    Other,
}

impl SlotBlockKey {
    pub fn is_charging(self) -> bool {
        matches!(self, Self::ChargeToFull | Self::ChargeTarget(_))
    }
}

pub fn current_slot_block(
    cfg: &crate::config::PolicyConfig,
    now_i: i64,
    plan: Option<&Plan>,
) -> SlotBlockKey {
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
pub struct TargetLatch {
    /// Last non-idle active block. Preserved across `IdleSleep` so optimizer
    /// replans at 100% (`ChargeToFull -> IdleSleep -> ChargeToFull` on 0.33%
    /// voltage relaxation) never wipe an active latch.
    last_active_block: Option<SlotBlockKey>,
    latched: bool,
    taper_since: Option<Instant>,
    taper_completed: bool,
}

impl TargetLatch {
    pub fn step(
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
pub fn should_sleep_idle(
    cfg: &crate::config::PolicyConfig,
    st: &State,
    now_i: i64,
    plan: Option<&Plan>,
    setpoint_w: i32,
    latched: bool,
    block_key: SlotBlockKey,
) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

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

        let (l, _) = latch.step(SlotBlockKey::ChargeToFull, 100.0, 500.0, 5.0, false, t0);
        assert!(l);

        // BMS voltage relaxation drops SoC to 99.33% -> stays latched.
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

        // Top-balancing taper at 99.67% with <= 250 W for 120 s latches cleanly.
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

        // A block change resets the latch; sleeping at 99.33% is not a taper.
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
        let mut c = crate::config::PolicyConfig::default();
        c.mode = "optimize".into();
        c.sleep.enabled = true;
        c.sleep.prewake_secs = 60;
        c.reserve_percent = 4.0;
        c.override_repeat = true;
        c.override_slots = vec![0x00u8; 96];
        let now_i = 1_797_511_500i64;
        let cur_idx = crate::policy::local_quarter_index(now_i);
        c.override_slots[cur_idx] = (256u16 - 70) as u8;

        let mut latch = TargetLatch::default();
        let t0 = Instant::now();
        let block = current_slot_block(&c, now_i + 120, None);
        assert_eq!(block, SlotBlockKey::DischargeTarget(70));

        let (latched, _) = latch.step(block, 70.0, -900.0, 4.0, false, t0);
        assert!(latched);
        let (latched, _) = latch.step(block, 70.33, 0.0, 4.0, true, t0 + Duration::from_secs(60));
        assert!(latched, "0.33% discharge rebound must stay latched");

        let mut s_rebound = State::default();
        s_rebound.battery.soc_percent = 70.33;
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
    fn slot_101_cover_house_counts_as_an_active_discharge() {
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
