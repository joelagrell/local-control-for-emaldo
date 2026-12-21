# Custom features — what we actually want from the fork

Function-focused list of everything we added on top of upstream `local-control-for-emaldo`
(first on `v0.11.0`, then ported to `v0.27.0`). Use it to re-apply the work on a newer upstream
(latest is `v0.33.1`, 2026-12-20) or to turn items into upstream pull requests.

Hardware: Emaldo Power Core 2.0 (`PC1-BAK15-HS10`), 3 inverters (one per phase), 3-phase 20 A main
fuse, EV gun on the inverter RS485 bus, Tibber/B-sensor grid meter, Home Assistant over MQTT.

Where it lives: `main` = v0.11 (`evgun.rs`), `feat/upstream-0.27-port` = v0.27 (`ev_ctrl.rs`), `feat/upstream-0.33.1-port` = v0.33.1 (see "Status on v0.33.1" below).
Per-fork history: `CHANGELOG_v0.11.md`, `CHANGELOG_v0.27.md`, `CHANGELOG_v0.33.md`.

Legend — **PR**: ✅ good small upstream PR · 🟡 needs design discussion · ⛔ fork-specific.
**Check upstream**: an upstream PR since `v0.27.0` may already cover part of it — diff before porting.

---

## 1. Control quality (the reason for the fork)

### 1.1 Closed-loop house following — PR 🟡
Discharge slots (and slot 101 "Cover the house") follow the real grid meter to ≈ 0 W import/export.
- 2 s policy loop; reads the freshest 1 s B-sensor sample one tick after a write, a 3-sample average in steady state.
- Ceiling from the *demanded* power, never from the lagging CAN battery power (CAN lags ~5 s) — a freshly confirmed step is never chopped.
- Fast back-off on export (`grid < -25 W`), damped fine trim, two-stage steady-state deadband (±8 W, 16 s).
- Post-wake anti-windup (only inside the post-wake grace window — see 4.2).
- **v0.27 only — `FollowLoop`:** waits for the effect of its last write and for the grid to settle, learns plant gain, backs off on ringing. Stable for plant gain 0.7–3× and dead time ≤ ~6 s. Reason: v0.27's loop oscillated live (`docs/FORK_INCIDENT_2026-12-17.md`).
- Check upstream: PR #47 ("steady discharge inside a quarter, damped house-following").

### 1.2 Per-phase asymmetric control — PR 🟡
Each inverter is its own phase; the battery setpoint is shared by where the load is, not equally.
- Discharge: `allocate_per_phase_discharge` against a 3-phase net budget (skewed house load ends near `[+2, 0, +7] W`).
- Charge: per-phase water-filling against fuse headroom; hard cut on spike.
- `phase_map` = `[0,1,2]` (slot indexing can't shift).
- Check upstream: PR #40 (`phase-balance`), PR #41 (slot netting).

### 1.3 Main-fuse protection — PR 🟡
- Per-phase `fuse_limit_a` + `fuse_margin_a` (live: 20.5 A / margin), joint with EV.
- `1.20×` hard spike cutoff + 6 s hold; emergency `0 W` bypasses rate-limits.
- Stale-meter fail-safe (15 s / 30 s).
- Battery power subtracted per phase before the EV gets headroom.

### 1.4 Derate as a cap — v0.27 only, PR ✅
Discharge derate (cell-voltage based) acts as a **power cap** in follow mode, not as a loop gain.
Config note: `policy.derate.cell_derate_high_mv` 3300 is high for LFP; ~3150 suggested.

---

## 2. Sleep / wake (inverters off when idle, safely)

### 2.1 Graceful sleep and wake — PR ✅ (self-contained, valuable)
- Sleep: `0 W` unload, verify `0x0FD8 == 0` and `|battery| <= 300 W` (max 6 s, 3 s emergency) **before** the contactors open; then detach bus, clear verified cache.
- Wake: quiet parallel Modbus probe (35 s boot window), `0 W` clamp, policy writes nothing until `3/3` inverters answer (`ready_for_setpoints`).
- Telemetry: `sleep.waking`, `sleep.draining`, `sleep.grace_remaining_secs`; EV poll muted while waking/draining.
- Sleep state synced from sysfs on start.
- Check upstream: PR #50 ("require verified zero at startup, after Sleep and on reattachment").

### 2.2 Anti-pendling grace — PR ✅
`min_toggle_cooldown_secs = 30` between sleep/wake toggles; bypassed on ≤ 3 % SoC emergency, EV start, dead-man.

### 2.3 Sleep on every idle slot + smart pre-wake — PR 🟡
Sleep on all idle / min-SoC / target-reached slots (`min_slots = 1`), wake ahead of the next active slot. EV-aware (no sleep while the car needs the AC output).

### 2.4 Target latch and taper end — PR ✅
- `TargetLatch` per slot block with `2.5 %` hysteresis: once a charge/discharge target is reached, BMS SoC rebound (+0.33 %) does not wake the inverters again.
- Taper end at `99.67 %` (`<= 250 W` for `120 s`) so the last percent does not keep the system awake.
- Latch survives `IdleSleep` replans.

### 2.5 Automatic top-balance — PR 🟡
Forces a `100 %` BMS top-balance window when `pack_soc_spread >= 8 %`.

---

## 3. Metering and bus

### 3.1 Fast, correct grid metering — PR ✅
- B-sensor `1 s`; 30 s eMMC write throttle for `meter-counters.json`.
- **3-phase vector-sum net metering** (no phantom import/export when phases cancel).
- `SignalFilter`: median-of-3 + 3-sample average with fast-step bypass; runs *before* `derive_load` (`dirty_signals`).
- Pure house load (EV subtracted); DST-safe midnight rollover.
- Daily energy ("Today": house, EV, grid in/out, battery chg/dis, solar).

### 3.2 Bus speed and robustness — PR ✅
- Parallel 3-thread Modbus read/write (≈0.6 s write, ≈0.2 s read); auto-skip of the dead `0x0FAF` block.
- Single `/dev/mcu1` owner; quiet RTU settle after writes; sleep silence.
- `verified` cache cleared on `partial:`/`error:` so failed writes retry.
- Auto `0x0FD3 = 1` (AC output enable); `power_scale = 1`.
- `charge_limit_w` / `discharge_limit_w` `0` = `10 800 W` everywhere (max 10 800 in HA/UI).
- Check upstream: PR #63 (invalidate stale power confirmation after queued/incomplete writes).

### 3.3 BAK SOC hundredths — already upstream (PR #54, merged). Nothing to port.

---

## 4. EV charging

### 4.1 EV-gun driver and regulator — PR 🟡
- Start/stop, `6..16 A`, CP state, per-phase V/A, temperatures (v0.11 `evgun.rs`; v0.27 uses upstream `ev_ctrl.rs`/`ev.rs`).
- IEC 61851 regulator: 6 A floor, fast down / slow up, thermal gG-fuse window, stale-meter fail-safe.
- Start gated on a **verified** `max_current` write.
- Modes: `off` (actively blocks), `now`, `schedule` (96 quarter-hour slots), `solar`.
- "Don't discharge into the car" option.

### 4.2 EV reservation only while the car ramps — PR ✅ (bug fix)
Bug: the fuse balancer reserved the full target current (16 A/phase) for a full/unplugged car, throttling battery charge to ~1.5 kW in overlapping EV+charge slots.
Fix: reserve only the **unmet** part (`target − measured`) while the car is really active (gun state `0x02`) **and** inside the ramp window (`ramp_until`: v0.11 `ramp_up_secs + 15 s`, v0.27 config `hardware.ev_ramp_reserve_secs`, default 45 s, editable in the EV settings), armed on the rising edge or on a raised target. After the window the measured grid current already contains the car.
New serde-skipped `EvState.ramp_until`; test `ev_reservation_only_while_car_is_ramping`.

### 4.3 Joint EV + battery balancing — PR 🟡
EV and battery share the 3-phase fuse headroom (battery subtraction per phase; EV-aware inverter sleep).

---

## 5. Web UI

### 5.1 Save only changed fields — PR ✅ (bug fix)
Bug: Settings / EV / Plan "save" PUT the whole config from page-open time and silently reverted schedule, EV mode and overrides edited elsewhere (caused a missed night charge).
Fix: `putConfig(c, base)` + `diffLeaves` in `web/app.js` send only changed leaves as dotted keys (the server already merges dotted keys); empty patch → no write.

### 5.2 Overview additions — PR 🟡
Today card with daily kWh; hero flow with the EV node; Solar/EV info cards; dynamic currency in UI/logs/MQTT; Day Schedule dropdown matches `slot_label` by prefix and keeps custom slot codes.

---

## 6. Home Assistant / MQTT — PR 🟡
- EV entities (enabled, mode, max current, status, current, relay temperature), per-phase grid currents L1–L3, `fuse_limit` number (`set_fuse_limit` command), per-pack temperature sensors, `inverter_sleep` as plain ON/OFF.
- EV command names differ on purpose: `main` uses `set_ev_*`, v0.27 keeps upstream's `ev_switch` / `ev_set_current` / `ev_mode`.
- MQTT publish throttled to 0.5 Hz; limit entities max 10 800 W.
- Gotcha: when switching between forks, HA keeps the other fork's retained discovery topics. Clear them (unique-ID prefix `emaldo-local`) or the UI shows dead entities and unknown commands.

---

## 7. v0.27-only robustness fixes

| Fix | PR | Note |
|---|---|---|
| Poll-thread deadlock in `poll.rs::read_once` (`family` re-locked while the guard was alive → poll thread frozen after first auto-probe) | ✅ | Upstream `v0.27.0` bug; check whether still present in `v0.33.1`. One-line fix: `let cached = *self.family.lock().unwrap();` |
| Degraded bank (silent inverter) reported after 60 s and every 10 min | ✅ | Log-only |
| Readiness gate no longer waits 45 s (opens in 2 s) | ✅ | |

---

## Status on v0.33.1 (branch `feat/upstream-0.33.1-port`, 2026-12-21)

| Section | On v0.33.1 |
|---|---|
| 1.1 House following | Fork loop re-implemented in `HouseFollower::track` (v0.11 method: 88 % start, wait + gain by answering inverters, anti-windup); scheduled discharge and `auto` follow the house. HIL-verified, not live |
| 1.2 Per-phase asymmetric | `phasebal.rs` rewritten to the fork method (discharge per phase load, charge within per-phase fuse room) |
| 1.3 Main-fuse protection | Upstream `FuseGuard` made per-phase (caps per phase, faster ramp, EV reserve from "waking"); fork's 1.2x spike cutoff dropped; EV reservation re-added in `fuse.rs` (4.2) |
| 1.4 Derate as cap | Not ported (derate scales the follower output) |
| 2.1 / 2.2 Graceful sleep/wake + grace | Ported (`sleep.rs`), works with upstream `inhibit()` |
| 2.3 / 2.4 Idle sleep, target latch | Ported as `idle_sleep.rs` (upstream never sleeps in schedule overrides) |
| 2.5 Top-balance on spread | Ported (`policy.rs`) |
| 3.1 / 3.2 Metering, bus | Ported; merged with upstream front-of-meter car netting and fast-only sweep |
| 3.3 SOC hundredths | Upstream |
| 4.1 EV driver and modes | Upstream modes + Charge now. Fork's manual quarter-hour schedule re-added as mode `slots` (config `hardware.ev_schedule_slots/_repeat/_until`, grid editor on the EV charging tab); `off/now` dropped (Manual / Charge now cover them). Verified `max_current` + wake-on-auto-start kept |
| 4.2 EV ramp reservation | Ported into `fuse::allowed_charge_w` |
| 5.1 Save only changed fields | Ported (`putConfig`) |
| 6 HA | Grid currents, `fuse_limit`, pack temps ported; EV select = upstream's |
| 7 Robustness | Poll deadlock fix still needed on v0.33.1 (ported); degraded-bank notes ported |

PR candidates that stand alone against upstream: poll deadlock one-liner, `putConfig` diff, graceful sleep/wake (+ readiness gate), `idle_sleep.rs`, EV ramp reservation, spread top-balance.

---

## Porting checklist for a newer upstream
1. Rebase/branch from the new tag; **diff against upstream PRs since `v0.27.0`** (#40, #41, #47, #50, #63 overlap with sections 1–3) and drop what upstream now covers.
2. Port in this order (highest value / lowest risk first): 5.1 → 4.2 → 2.1/2.2/2.4 → 3.1/3.2 → 1.3 → 1.1/1.2 → 4.1/4.3 → 5.2/6.
3. Required live config: `hardware.ev_phases = 3`, `policy.fuse_limit_a = 20.5`, `hardlimits.json`, `derate.proactive_current_limit = false`.
4. Cross-build: device is Debian 11 → zig cross-linker against GLIBC 2.31 (`build_lce_v027.py`, outside repo).
5. Verify with `plant_bench/` (HIL), then a **supervised** live window; nothing deployed without backup of `lce` + `config.json`.
6. Regression checks that caught real bugs: EV full car + battery charge slot (4.2), stale web page save (5.1), wake with a silent inverter (2.1), slow plant response (1.1).

## Not done in either fork
- Solar-smart sleep (Open-Meteo wake at ≥ 200–250 W, PV verification), 24 h meter verification, PV dip when the EV starts (`0x0FD9`).
