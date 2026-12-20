# Changelog — v0.27 fork (`feat/upstream-0.27-port`)

Fork of [`johanneswilm/local-control-for-emaldo`](https://github.com/johanneswilm/local-control-for-emaldo) built on upstream **`v0.27.0`** (`e0ebe7c`), with our custom control, metering and EV changes ported on top.
The stable v0.11 line lives on `main` — see `CHANGELOG_v0.11.md` there.

**Status:** built and tested (`579/579` tests, `cargo fmt --check` OK, ARMv7 binary builds), **not in production and NOT deployed**. Deployed live `2026-12-16`, rolled back to `main` on `2026-12-17` after heavy back-and-forth oscillation. Root causes found and fixed 2026-12-18 (see `docs/FORK_INCIDENT_2026-12-17.md`); needs a supervised live window before it replaces `main`.

---

## 2026-12-21 — Parity with `main` fixes (not deployed)
- **Last parity gaps closed** (`discovery.rs`, `commands.rs`, `config.rs`, `ev_ctrl.rs`, `web/`): HA sensors for grid current L1–L3 (`meter/current_l{1,2,3}_a`), HA number `fuse_limit` + `set_fuse_limit` command (0..63 A), per-pack temperature sensors (`pack/<cab>_<pos>/temp_c`, only once a pack reports), and the EV ramp-reserve window is now config `hardware.ev_ramp_reserve_secs` (default 45, 0 = never reserve; field in the EV settings page). EV HA commands deliberately keep upstream's names. +1 test (`pack_temp_*`), `579/579` pass, fmt OK, ARMv7 builds.
- **EV reservation** (`policy.rs`, `ev_ctrl.rs`, `telemetry.rs`, `ev.rs`; from `main` `1ce47cf`): the fuse balancer reserved the full `ev.target_current_a` per phase whenever the session was `starting`/`charging`, even if the car was full/unplugged and drew nothing → battery charge throttled to ~1.5 kW during EV slots. Now it needs the gun to report the car active (`ev.ready`, state `0x02`) and `now <= ev.ramp_until`. `publish_reading` arms `ramp_until = now + 45 s` (`ev::RAMP_RESERVE_SECS`) on the rising edge of ready or when the target is raised; cleared when not ready. New `EvState.ramp_until` (serde-skipped). +1 test `ev_reservation_only_while_car_is_ramping`.
- **Upstream PR #54** (cherry-pick of `main` `ab8a643`, clean): bank SOC from BAK hundredths, capacity-weighted, divided once (`can.rs`, `can_poll.rs`, `CanBattery.soc_hundredths`). +2 tests.
- **Web UI lost-update fix** (`web/app.js`; from `main` `275e8af`): new `putConfig(c, base)` sends only the changed leaves as dotted-key patches (`web.rs` already merges them into the live config). Used by Settings, EV settings, Plan apply and the setup wizard, so a page opened hours ago can no longer revert schedule/EV mode/markers. The old "copy a few policy keys from fresh" workaround in `saveSettings` was removed (superseded).

## 2026-12-18 — Oscillation root causes fixed (not deployed)
- **Poll-thread deadlock** (upstream `v0.27.0` bug): `read_once` re-locked `family` while the match guard was alive, freezing the poll thread after the first auto-probe → no re-probe of a silent inverter, no read cycles. Fixed + regression test.
- **`FollowLoop`** (`policy.rs`): discharge loop waits for the effect of its last write and for the grid to settle, learns plant gain, backs off on ringing. Stable for plant gain 0.7-3× and dead time up to ~6 s (old loop: unstable from ~4-5 s / 2×). Model: `plant_bench/sim_follow_loop_v027.py`.
- Cold-start anti-windup only in the 25 s post-ready window (it zeroed the setpoint whenever CAN battery power lagged).
- Degraded bank (silent inverter) reported after 60 s and every 10 min; total-only confirmation counts as verified.
- Discharge derate is a power cap in follow mode, not a gain.
- HIL re-run: parity with old v0.27/v0.11 on all scenarios; readiness opens in 2 s (was 45 s).
- Config note (live `config.json`, not changed): `policy.derate.cell_derate_high_mv = 3300` is high for LFP (3.2-3.3 V plateau); consider ~3150.

## 2026-12-18 — Port of graceful sleep/wake + latch fix from v0.11 (`main` `12fe589`, `e36eb71`)
- Graceful pre-sleep unload (`0 W` via safety source, verified `0x0FD8 == 0` and `|battery| <= 300 W`, max 6 s / 3 s emergency) before the contactors open, then `bus.detach()` + `clear_verified()`.
- Graceful wake: parallel quiet port probe (35 s boot window), `0 W` clamp + status sweep, `ready_for_setpoints()` gate. Policy writes nothing until `3/3` inverters answer (`inverters ready`).
- Anti-pendling grace `min_toggle_cooldown_secs = 30` (was `300`), reported once as `grace period to activate/before sleep`.
- Latch fix: `should_sleep_idle` takes `latched` + `block_key`, so a latched target stays asleep at `0 W` on `+0.33 %` BMS rebound; `TargetLatch` keeps its latch across `IdleSleep` replans (`last_active_block`).
- EV (`ev_ctrl.rs`): no EV poll or false `offline` while `sleep.waking` / `sleep.draining`.
- Telemetry: `sleep.waking`, `sleep.draining`, `sleep.grace_remaining_secs`.
- Adapted to v0.27 structure: `Poller` now takes the `SleepController`; BST/auto-family probing and `attach_all` kept; `evgun.rs` does not exist here (replaced by `ev_ctrl.rs`).
- Replaces the old "6 s post-wake Modbus window" from Fas 5.9 (superseded by the readiness gate).
- New build script: `build_lce_v027.py` (outside the repo, in `c:\dev\emaldoLocal`).

## Upstream `v0.27.0` (kept as-is)
- Planners: `Simple`, `Patient`, improved `DP` / `Quick`, outdoor-temperature forecast (`outtemp.rs`).
- Protection: `derate.rs`, `hardlimits.rs` (`hardlimits.json`), `reserve.rs`, `boost.rs`, `slotnet.rs`, `savings.rs`.
- Dual-family support (Power Core + BST), external PV (`extpv.rs`), IoT button, OTLP logging, new SPA Web UI, multi-user, change-only MQTT.

## 2026-12-17 — Fas 5.9 + Day Schedule fix (`4a25e8d`, `297578b`)
- `25 s` post-wake `bat_scale` ramp-grace.
- `6 s` quiet post-wake Modbus window; EV poll muted on `sleep:` transitions.
- Automatic `100 %` top-balance window when `pack_soc_spread >= 8 %`.
- Day Schedule `slot_label` prefix match and custom slot preservation.

## 2026-12-16/17 — Fas 5.8 (`956fff5`)
- `TargetLatch` per slot block (`2.5 %`) + `99.67 %` taper end.
- Global `300 s` sleep cooldown with emergency bypass.
- `slot 101` ("Cover the house") uses the closed `discharge_follow_guarded` loop.
- `derate.rs` temperature fallback (`temp_min_c -> temp_c` / `NaN`) before CAN reports.
- EV: 96-slot `ev_schedule_slots`, modes `off` / `now` / `schedule` / `solar`, no more `0x0FD3` spam in `Phase::Waking`, MCU `0x1004` no longer overwrites `running`.
- `hardlimits.rs` allows `min_soc_percent` down to `2.0 %`.
- Cross-build with `zig 0.13.0` against GLIBC 2.31 (device is Debian 11); live `hardlimits.json` and `derate.proactive_current_limit = false`.

## 2026-12-14 — Port of fork features onto v0.27.0 (`fdd4045`)
- **Metering** (`meter.rs`, `timectl.rs`): `1 s` B-sensor, 30 s eMMC throttle, 3-phase vector-sum net metering, DST-safe midnight, `180 W` step reset, per-phase `power_w_avg`, `TodayEnergy`.
- **Bus** (`bus.rs`, `poll.rs`): parallel 3-thread Modbus, `0x0FAF` auto-skip, quiet RTU settle, single `/dev/mcu1` owner, sleep silence, auto `0x0FD3 = 1`.
- **Control** (`control.rs`): write coalescing, `confirmed_per_phase`, `apply_per_phase`, `verified` cache cleared on errors.
- **Policy** (`policy.rs`, `sleep.rs`): `2 s` closed discharge loop (`discharge_follow_guarded`), per-phase discharge and charge balancing, `1.20×` fuse-spike guard + 6 s hold, extended smart sleep, sysfs startup sync.
- **EV** (`ev.rs`, `ev_ctrl.rs`): per-phase fuse headroom, verified `max_current` before start, sleep silence.
- **Telemetry/config** (`telemetry.rs`, `can.rs`, `config.rs`, `discovery.rs`): `SignalFilter` wiring + `dirty_signals`, pure house load, `MAX_BATTERY_POWER_W = 10 800`, `phase_map` compatibility, dynamic currency in HA.

---

## Tested
- 3-way plant/HIL diff (`plant_bench/`): near-parity with `main` on discharge (`±7..9 W`), asymmetric charge and the `1.20×` spike.
- Vanilla `v0.27.0` showed `-8.2 kW` on slot 251, `~-341 W` DC/AC export bias, `~2.6 kW` slower charging, no `0x0FD3 = 1`, and L3 overload (`2 809 s > 20.5 A`).

## Not done yet
- **HIL bench gaps:** add scenarios for a silent inverter (2 of 3 on the bus), a slower/stronger plant, `mode = optimize`, derate on, and a poller-dependent readiness check; judge on stability, not only mean grid error.
- **Supervised live test** of the fixed loop (not yet done; nothing deployed since the rollback).
- **Unconfirmed:** why `USB3` was silent at the 07:59 wake (slow boot vs hardware), and the real plant gain/dead time in the degraded state (inferred from the model).
- **Parity with `main`:** complete as of 2026-12-21 (audited; HA gaps and ramp config closed the same day). EV HA commands intentionally keep upstream's names (`ev_switch`/`ev_set_current`/`ev_mode`). New `main` changes must be ported here too.
- **Upstream is at `v0.33.1`** (2026-12-20). Function list for re-porting / upstream PRs: `docs/CUSTOM_FEATURES.md`.
- **Check before the next deploy:** `hardlimits.json` defaults, `hardware.ev_phases = 3`, `policy.fuse_limit_a = 20.5`, backup of `lce` and `config.json`.
