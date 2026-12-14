# Fork Changelog — `feat/upstream-0.27-port` (Upstream `v0.27.0` + Custom Control/Measurement Port)

Base: `upstream/v0.27.0` (`e0ebe7cc5bd79337fce3fd1eebf33ab833d8101f`).
Status: Built & verified (`563/563` unit tests OK, `cargo fmt --check` OK, ARMv7 release binary compiled). **Not deployed to live battery yet** (live battery stays on `main` `f85efa5` until reviewed).

## What Upstream `v0.27.0` Adds (Preserved 100%)
- New planners (`Simple`, `Patient`, improved `DP` / `Quick`, outdoor-temperature load forecast `outtemp.rs`, price-profile horizon extension).
- Battery protection & safety layers: `derate.rs` (temperature/cell-voltage/SOC/current derating), `hardlimits.rs` (`hardlimits.json`), `reserve.rs` (reserve hysteresis recharge), `boost.rs` (manual charge timer), `slotnet.rs` (within-slot balancing), `savings.rs`.
- Dual-family inverter auto-detection (HiSolar Power Core + BST Power Store), external PV inverter support (`extpv.rs`: Growatt / SunSpec), front-panel IoT button (`iot_button.rs`), OTLP log shipping (`logship.rs`), multi-user web accounts & redesigned SPA Web UI, changed-values-only MQTT publishing.

## What Was Ported from Our Fork (`main` `f85efa5`)
1. **1 s B-Sensor + 3-Phase Vector-Sum Net Metering (`meter.rs`, `timectl.rs`, `main.rs`, `telemetry.rs`, `web/app.js`):**
   - Restored configurable `1 s` B-sensor polling (replacing `v0.27.0`'s hardcoded `5 s`) with wall-clock pacing, `>=200 ms` RS485 quiet guard, and `30 s` eMMC flash write throttle on `meter-counters.json`.
   - Switched `decode_block`/`read_once` to 3-phase vector-sum net metering (matching Vattenfall/Tibber Pulse, eliminating ~4.7 kWh/day phantom cross-phase import+export).
   - DST-safe local midnight rollover via `timectl::USE_OS_LOCALTIME` (`libc::localtime_r`) + `last_at = 0` reset.
   - Tightened `net_w_avg` step-reset to `180 W` + added single-layer 3-sample per-phase `power_w_avg` (`>250 W` step reset).
   - Ported `TodayEnergy` daily kWh breakdown (`house`, `EV`, `grid in/out/diff`, `battery chg/dis/diff`, `solar`) into `Counters` + Overview **Today** card.
2. **Parallel 3-Thread Modbus Bus + `0x0FAF` Auto-Skip + Sleep Silence (`bus.rs`, `poll.rs`):**
   - Parallelized `enable_ac_output_all`, `read_all_inverters`, and `write_setpoint_all` across all 3 independent CH9344 UARTs via `std::thread::scope` (preserving deterministic port ordering and BST FC06 support).
   - Added `skip_fast_block` (`AtomicBool`) to skip dead `0x0FAF` reads after first timeout (cutting poll lock from ~6 s to ~0.2 s).
   - Switched `write_setpoint_all` pre-read to `read_registers_quiet` (20 ms RTU settle).
   - Removed duplicate `poll_mcu_tick` call in `poll.rs` (single `/dev/mcu1` owner via `ensure_mcu_thread`).
   - Silenced Modbus probing/polling during inverter sleep with ~2–5 s reconnect and automatic `0x0FD3 = 1` AC output enable on connect/re-attach.
3. **Control Queue Coalescing, `confirmed_per_phase` & Safety Bypass (`control.rs`):**
   - Policy write coalescing in `Controller::worker` (never drops `"safety"`/`"deadman"`/`"api"`/`"mqtt"`/`"rollback"`).
   - Clears stale `verified` / `verified_per_phase` cache on partial/error/rejected writes so policy retries automatically.
   - Records `last_write` timestamp on rate-limit bypasses (`"safety"`/`"deadman"`/`"rollback"`).
   - Added exact `Actuator::apply_per_phase([inv0, inv1, inv2], reason)`.
4. **2 s Closed-Loop Damped Discharge + Asymmetric Per-Phase Charge/Discharge + `1.20×` Fuse Spike Guard (`policy.rs`, `sleep.rs`):**
   - Lowered policy loop from `5 s` to `2 s` with `discharge_follow_guarded`: post-sleep `88%` cold-start anti-windup, CAN-lag-proof ceiling (`demand_cap = raw_cap.max(|effective_prev|)`), 1 s post-write B-sensor freshness (`ticks_since_send <= 1`), `ev_no_discharge` live subtraction, fast 2 s reaction (`> +300 W` / `< -120 W`, `α = 0.90`), and two-stage 16 s steady-state trim (`20 W / 40 W` -> `8 W / 15 W`, `±7 W` inner deadband, `α = 0.75`).
   - Asymmetric per-phase discharge (`allocate_per_phase_discharge`) re-keyed via `resolve_phase_map` (`port -> meter_phase`) with `-3600 W`/phase spillover and 2-MPPT solar net-budget safety.
   - Asymmetric per-phase fuse charging (`balance_charge_per_phase`) supporting both `policy.fuse_limit_a`/`fuse_margin_a` (e.g. `20.5 A` / `1.0 A`) and `fuse_guard`, with **`1.20×` hard melting-fuse spike immediate `apply_safety(0)` + 6 s post-spike hold**, `bat_scale` ramp-lag protection, 15 s (50%) / 30 s (0 W) stale fail-safe, proactive EV current reservation, and `+600 W/phase` smooth ramp-up.
   - Extended smart sleep (`should_sleep_idle`) across `idle`, scheduled `idle`, min-SoC halted `discharge`, and reached-target `charge` slots + `SleepController::new` startup `any_off` sysfs sync.
5. **EV Per-Phase Fuse Protection, Verified Start & Sleep Silence (`ev.rs`, `ev_ctrl.rs`):**
   - Exposed per-phase EV `[V1..V3]` / `[I1..I3]` on `GunStatus` -> `EvState`.
   - Upgraded 3-phase `fuse_headroom_amps` to check worst-loaded individual phase (`grid_a[p] - ev_a[p] - bat_charge_a[p]`) + `1.20×` hard spike cutoff (inheriting `policy.fuse_limit_a` if `ev_grid_fuse_a == 0`).
   - Verified `read_max_current_a() == amps` before `start_charging()`, and skipped `ev::read_once` during inverter sleep when idle.
6. **`SignalFilter` Wiring, Pure House Load, `10 800 W` Ceiling & HA Discovery (`telemetry.rs`, `can.rs`, `can_poll.rs`, `config.rs`, `hardlimits.rs`, `discovery.rs`):**
   - Wired `SignalFilters` + `dirty_signals` bitmask into `telemetry::Store::update` (primary channels filtered before `derive_load`; `load.net_w` median-of-3 only; `can.rs` `bat_updated` gate).
   - Pure house load in `derive_load` (`- st.vehicle_w.max(0.0)`) with `HERO_EV.inLoad = false` in `app.js`.
   - Raised `MAX_BATTERY_POWER_W` and HA MQTT `charge_limit`/`discharge_limit` max to `10 800 W` (3 × 3600 W), added `hardware.phase_map` legacy compatibility, removed duplicate `grid/net_w` MQTT publish, and added dynamic currency (`SEK/kWh`, `SEK`) in HA discovery & `plain_summary`.
