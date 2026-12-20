# Changelog — v0.11 fork (`main`)

Fork of [`johanneswilm/local-control-for-emaldo`](https://github.com/johanneswilm/local-control-for-emaldo) built on upstream **`v0.11.0`** (`42c4838`).
Target hardware: Emaldo Power Core 2.0 (`PC1-BAK15-HS10`), 3 × inverter, 20 A main fuse.
The v0.27 port lives on branch `feat/upstream-0.27-port` — see `CHANGELOG_v0.27.md` there.

**Status:** live on the battery (`lce-driver.service`) · `320/320` tests · latest code commit `1ce47cf` (static ARMv7 build from `build_lce.py`).

---

## 2026-12-20 — EV fake load throttled battery charging (`1ce47cf`)
- Symptom: with an EV slot and a battery charge slot at the same time, the battery only charged at ~1–1.7 kW (night 19→20 dec, 23:45–02:00) although the car was full and drew 0 A; it jumped to 7.5 kW when the EV slot ended.
- Root cause: `fuse_balance` in `policy.rs` reserved the full `ev.target_ampere` (16 A/phase) whenever the EV gun was enabled and `target_ampere >= 6`, subtracting only measured current if `ev.charging`. A full/unplugged car never reaches `raw_state == 2` (the gun was re-sent "charging started at 16 A" ~3 570 times), so 16 A/phase of phantom load ate the 21 A headroom.
- Fix: the reservation now requires `ev.charging` (`raw_state == 2`) and `now <= ev.ramp_until`. `evgun.rs` arms `ramp_until = now + ramp_up_secs + 15 s` on the rising edge of charging and when the target is raised while charging; it is cleared when charging stops. Anchored to the car really starting (not to the slot start or start commands), so plugging in mid-slot works and a car drawing less than its target no longer holds a permanent reservation. New field `EvState.ramp_until` (serde-skipped). +1 test `ev_reservation_only_while_car_is_ramping`, `320/320` pass.
- Deployed; previous binary backed up as `lce-v011-ab8a643`, config as `config.json.pre-evreserve`. Not yet verified against a real EV+battery overlap.

---

## 2026-12-18 (kväll) — Upstream PR #54: BAK SOC in hundredths (`ab8a643`)
- Ported [local-control-for-emaldo#54](https://github.com/local-control-for-emaldo/local-control-for-emaldo/pull/54) (merged upstream). BAK record 3 is SOC in 0.01 %; the old parser did integer `/100` per pack before averaging, so the bank SOC was truncated (e.g. 16.99/16.11/17.00 → 16.33 instead of 16.70 %; ~55 Wh error on 15 kWh, and 14.90 % read as 14 %).
- `BakData.soc_hundredths` carries the raw value; `CanBattery.soc_hundredths: Option<u16>` (serde-skipped, per-pack API/MQTT unchanged) feeds `apply_bank`, which weights by `full_charge × voltage_mv` (51.2 V fallback) and divides once. `capacity_wh`/`remaining_wh` follow.
- Applied cleanly to both paths (`can.rs` passive + `can_poll.rs` active); only the test hunk was re-placed. +2 tests (`bank_soc_precision_*`), `319/319` pass. Deployed; previous binary backed up as `lce-v011-275e8af`, config as `config.json.pre-socprec`.

## 2026-12-18 — Web UI lost-update fix (missed night charge)
- Root cause of the missed night charge: the schedule saved at ~22:30 CET was overwritten at 02:47 CET by a Settings save from a page opened earlier. Settings / EV quick-apply / EV schedule / "don't discharge into the car" PUT the whole page-open config, reverting `override_slots`, `override_high` and `ev.mode`. The engine itself woke correctly on a charge slot (verified by simulating the policy chain against the real config).
- `putConfig()` in `web/app.js` now diffs against the loaded config and sends only changed leaves as dotted-key patches (server merges into the live config). Plan apply diffs against its freshly fetched base.
- Observed: HA sent `ev_switch start`, which the driver doesn't know (`unknown command "ev_switch"`). Cause: stale v0.27 MQTT entities (`switch.*_ev_charging`) still retained on the broker. Resolved by the cleanup below.
- Live charge test (16:07–16:11 CET, slot temporarily set to "charge to 100 %" via `set_override`, then the schedule restored byte-identical): inverters woke, charged at ~8.6–9.7 kW with per-phase currents 17.9/16.7/18.3 A (< 20.5 A), SoC 2 → 4.7 %.
- HA cleanup: cleared 181 retained v0.27 discovery topics (kept the 41 the v0.11 driver publishes). HA registry went 222 → 41 `emaldo-local` entries. Backup of registry + topic list: `emaldo_cloud_dump/ha_cleanup_20261218/`.

## 2026-12-17 — Graceful sleep/wake, latch fix
- Graceful sleep: `0 W` unload (verified `0x0FD8 == 0`, `|battery| <= 300 W`) before the contactors open, then bus detach.
- Graceful wake: quiet parallel Modbus probe, `0 W` clamp until `3/3` inverters are healthy (`inverters ready`).
- Anti-pendling grace: `min_toggle_cooldown_secs = 30` (bypassed on `<= 3 %` emergency, EV, dead-man).
- `TargetLatch` per slot block (`2.5 %` hysteresis) + `99.67 %` taper end (`<= 250 W` for `120 s`).
- Latched targets stay asleep at `0 W` on BMS SoC rebound (`e36eb71`).
- `slot 101` ("Cover the house") uses the closed discharge loop.
- `25 s` post-wake `bat_scale` ramp-grace; `6 s` quiet post-wake Modbus window; EV poll muted during sleep.
- Automatic `100 %` BMS top-balance window when `pack_soc_spread >= 8 %`.

## 2026-12-14 — Audit & discharge hardening
- Per-phase asymmetric discharge (`allocate_per_phase_discharge`) with 3-phase net budget; live grid `[+2, 0, +7] W` on a skewed house load.
- Discharge loop: CAN-lag-safe `demand_cap`, 1 s post-write freshness, fast export back-off, two-stage `±8 W` steady-state trim.
- Fixed inverter port slot indexing (`phase_map` can't shift), single `/dev/mcu1` owner, quiet RTU settle on writes.
- `SignalFilter` runs before `derive_load` (`dirty_signals`); DST-safe midnight rollover; sleep state synced from sysfs on start.
- Per-phase battery subtraction in the EV fuse balancer; EV start gated on verified `max_ampere`.
- `charge_limit_w` / `discharge_limit_w` `0` = `10 800 W`.

## 2026-12-13 — Speed & metering
- B-sensor `1 s`; 30 s eMMC write throttle on `meter-counters.json`.
- Parallel 3-thread Modbus read/write (~0.6 s writes, ~0.2 s reads); auto-skip of dead `0x0FAF` block.
- Policy loop `2 s`; MQTT publish throttled to `0.5 Hz`.
- 3-phase vector-sum net metering (no phantom import/export).
- Overview **Today** card with daily kWh (house, EV, grid, battery, solar).
- Pure house load (EV subtracted); `1.20×` hard fuse-spike cutoff + 6 s hold + emergency `0 W` rate-limit bypass.
- Post-wake anti-windup in `discharge_follow_guarded`.

## 2026-12-08 — EV charger & load balancing
- EV-gun driver (`evgun.rs`): start/stop, `6..16 A`, CP state, per-phase V/A, temperatures. AC output enabled via `0x0FD3 = 1`.
- IEC 61851 regulator: 6 A floor, fast down / slow up ramp, thermal gG-fuse window, stale-meter fail-safe.
- Modes `off` (actively blocks), `now`, `schedule` (96 slots), `solar`.
- Joint 3-phase EV + battery balancing; smart EV-aware inverter sleep.
- Web UI: EV card, EV schedule, Solar/EV info cards, *"Don't discharge into the car"*.
- HA MQTT: EV entities, per-phase grid currents, `main_fuse_limit`, pack temperatures, limit max `10 800 W`.
- `SignalFilter`: median-of-3 + 3-sample average (+ fast step bypass).

## 2026-12-07 — Fas 1 & 2
- Inverter sleep on all idle / min-SoC / target-reached slots (`min_slots = 1`, smart pre-wake).
- Real-time house-load following in all `discharge` slots.
- Dynamic currency in Web UI, logs and MQTT.
- B-sensor `2 s`, per-phase writes (`phase_map = [0, 1, 2]`), per-phase fuse balancing (`fuse_limit_a`, `fuse_margin_a`), 15 s / 30 s stale fail-safe.
- Fixes: `power_scale = 1`, `verified` cache cleared on `partial:`/`error:`, Open-Meteo azimuth, Day Schedule dropdown, `inverter_sleep` ON/OFF payload.

---

## Not done yet
- **Fas 6:** solar-smart sleep (Open-Meteo wake at `>= 200–250 W`, PV verification, `solarcal.rs` shading calibration).
- **Fas 7:** long-term verification and documentation (1 s meter over 24 h, load transients, co-run vs Tibber Pulse).
- **Fas 8:** PV/MPPT investigation (PV dip when the EV starts, `0x0FD9`).
- **v0.27 port:** see `CHANGELOG_v0.27.md` on `feat/upstream-0.27-port`.
