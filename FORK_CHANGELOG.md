# Fork Changelog (`joelagrell/local-control-for-emaldo`)

Summary of all custom changes built on top of upstream `v0.11.0` (`42c4838`, upgrading from the initial `v0.10.0` deployment on Emaldo Power Core 2.0 `PC1-BAK15-HS10`).

---

## Built-in EV Charger (`EV-gun`) & Joint 3-Phase Load Balancing (Fas 3–5)
- **EV-gun serial driver (`evgun.rs`, `serial.rs::open_plain`, `--ev-probe`):**
  - Full read/write support for the built-in Emaldo EV charger on `/dev/ttyCH9344USB4` (`9600` baud 8N1 plain UART, `TIOCSRS485` cleared, vendor swapped CRC16 `[crc_hi, crc_lo]`).
  - Automatic inverter AC output enable (`bus.rs::enable_ac_output_all`, Modbus FC16 `0x0FD3 = 1` / `ToggleAlternatingCurrent`) on startup and wake so the EV-gun board receives AC power.
  - Reads HW/SW versions, state, IEC 61851 CP status, max ampere, relay/PCB temperatures, and per-phase L1/L2/L3 voltage & current; actuates start/stop and dynamic current (`6..=16 A`).
- **IEC 61851 regulator & thermal melting-fuse protection (`evgun.rs`):**
  - Enforces 6 A minimum, fast ramp-down (`2 s`), slow ramp-up hysteresis (`30 s`), 2-stage stale B-sensor fail-safe (`>15 s` → 50 %, `>30 s` → pause), immediate pause on `>120 %` hard spike, and a configurable thermal gG melting-fuse hold window (`120 s` at `6 A`) on moderate `100–120 %` overloads.
  - Supports modes `off` (actively blocks charging), `now`, `schedule` (96 quarter-hour slots + `repeat_daily`), and `solar` (PV surplus).
- **Joint 3-phase EV + battery load balancing (`evgun.rs`, `policy.rs`):**
  - EV charger scales symmetrically across all 3 phases against `fuse_limit_a - fuse_margin_a`; battery charging asymmetrically water-fills the remaining per-phase headroom and proactively reserves pending EV ramp-up current.
- **Smart EV-aware inverter sleep (`policy.rs::ev_needs_inverters`):**
  - Allows the car to stay plugged in 24/7 without preventing inverter sleep; inverters wake automatically only for `now`, active/pre-wake EV schedule slots, solar surplus, or active charging.

## Per-Phase Battery Load Balancing & Fast 1 s B-Sensor (Fas 2 + 5.5)
- **1 s B-sensor polling & 3-phase net metering (`meter.rs`):** Lowered `meter_interval_secs` from `15 s` → `2 s` → **`1 s`** (exact 1 s loop cadence with `>=200 ms` quiet guard) with signed per-phase power (`power_w[0..2]`), 3-sample (`~3 s`) rolling average `net_w_avg` with fast `>300 W` step reset, **3-phase vector-sum net metering** (`import_w = net.max(0)`, `export_w = (-net).max(0)`, matching utility smart meters / Tibber Pulse without phantom phase-cancellation import+export), and 30 s eMMC flash-wear throttling on `meter-counters.json` (plus immediate write on day rollover).
- **Parallel 3-thread Modbus bus I/O & `0x0FAF` auto-skip (`bus.rs`, `control.rs`, `policy.rs`):** Parallelized `write_setpoint_per_phase`, `read_all_inverters`, and `enable_ac_output_all` concurrently across all 3 inverter UARTs (`USB3`/`USB0`/`USB2`) via `std::thread::scope` (~0.6 s writes, ~0.2 s reads instead of ~1.8–6.5 s sequential). Auto-skips the unsupported `0x0FAF` fast block after the first failed sweep (`Bus::skip_fast_block`, reset on re-attach) so polling no longer locks the bus for ~6 s and causes `rate-limited` write drops during rapid load ramps. Includes configurable `hardware.phase_map` (`[0, 1, 2]` live-verified), `policy.fuse_limit_a` (e.g. `20.5 A`), `policy.fuse_margin_a` (`1.0 A`), `1.20×` hard spike cutoff with 6 s post-spike hold, emergency `0 W` rate-limit bypass (`control.rs`), ramp-lag `bat_scale` guard + `+600 W/phase` smooth upward ramp-up, and `15 s / 30 s` stale meter fail-safe.

## Inverter Sleep, Adaptive House-Load Following & Signal Filtering (Fas 1 + 5.5)
- **Inverter sleep on all idle/min-SoC/charge-target slots (`policy.rs`, `poll.rs`, `sleep.rs`):**
  - Sleeps on all quiet 15-min slots (`min_slots = 1`, including `mode=idle`, scheduled `idle`, discharge at min-SoC floor, and charge at target SoC), with smart `prewake_secs`, silenced Modbus polling during sleep + faster 5 s reconnect on wake, and startup sysfs switch sync (`sleep.rs::any_off`) so restarting `lce-driver` mid-sleep keeps `sleeping=true` (zero serial probe timeout spam) and wakes inverters automatically if the current slot is active.
- **Adaptive closed-loop house-load following (`policy.rs`):**
  - Real-time house-load following in all `discharge` slots (both optimizer and Day Schedule when `sell_from_battery=false`), preferring B-sensor over invalid MCU readings.
  - **Asymmetric per-phase discharge ("3-phase net-budget + per-phase allocation", `policy.rs`, `meter.rs`, `control.rs`):** Computes the total 3-phase discharge budget via `discharge_follow_guarded` (so 2-MPPT solar surplus on L1+L2 covering L3 yields `0 W` and never wastes battery) and distributes it asymmetrically across the 3 inverters (`allocate_per_phase_discharge`) using a single-layer 3-sample per-phase moving average (`meter.power_w_avg[0..2]`), `control.rs::confirmed_per_phase` invariant phase-demand reconstruction (preventing oscillation), consistent sign (`<= 0`), per-phase EV exclusion, and `-3600 W`/phase spillover. Live-verified on `[90, 159, 1154] W` house load -> **`[+2, 0, +7] W`** grid per phase (`[-84, -148, -1192] W/phase`, `0.11 Wh` total export across wake + 60 s run).
  - Excludes active `vehicle_w` when *"Don't discharge into the car"* is enabled, runs a **2 s** policy loop with `|grid| > 350 W` 1-tick fast-step bypass (`min_write_interval_ms = 1500`), waits `>= 2` ticks (`~4 s`) on small trims to settle writes without rate-limit churn, uses adaptive damping (`α = 0.90` on `>400 W` steps, `α = 0.85` fast export back-off, `α = 0.65` fine trim) with a `±15 W` inner deadband, and guards against post-sleep integrator windup (`discharge_follow_guarded`) while inverters complete their ~15 s AC grid-sync warm-up.
- **Signal filtering & pure house load (`telemetry.rs::SignalFilter`, `derive_load`):**
  - **Median-of-3 + 3-sample moving average** (with 2-sample `>400 W` step-confirm bypass) on `battery.power_w`, `grid.net_w`, and `pv.power_w`, plus **Median-of-3 only** on derived `load.net_w` (eliminating 1-tick `0 W` dropouts without double-filtering lag). `derive_load` subtracts `vehicle_w` (and `evgun.rs` triggers recompute on EV updates) so EV charging is never mixed into house load (Web UI, HA, history). Raw per-phase `meter.current_a` stays unfiltered for `>120 %` spike protection.

## Web UI, Home Assistant MQTT & Bugfixes
- **Web UI (`web/index.html`, `web/app.js`):**
  - Dynamic currency (`SEK/kWh`, `SEK/MWh`, `SEK`) across charts, settings, backtest, logs, and MQTT.
  - Hero SVG updated with animated **EV** node & power flow; new Overview info cards for **Solar / MPPT** and **EV Charger (L1/L2/L3)**; expanded **Today** card with daily kWh counters for house, EV charger, grid (in/out/diff), battery (charge/discharge/diff), and solar PV (1 s integration in `meter.rs` + one-time `history.jsonl` seed + local-midnight rollover); quick EV control card with synced *"Don't discharge into the car"* toggle; 96-slot **EV Charging Schedule**; and inline explanations in Settings.
  - Fixed Day Schedule dropdown prefix matching (`slot_label`) so custom slot codes are preserved.
- **Home Assistant MQTT Discovery (`discovery.rs`, `commands.rs`, `main.rs`):**
  - Dynamic discovery refresh after boot; `mqtt-pub` throttled to max `0.5 Hz` (`2 s`, immediate on discovery/mode/sleep/EV transitions) to protect HA recorder DB size; bare non-JSON MQTT command payload fallback (`ON`/`OFF`/mode strings).
  - Added EV controls & sensors (`ev_enabled`, `ev_mode`, `ev_max_current`, `ev_power`, `ev_state`, `ev_current`, `ev_relay_temp`), per-phase grid currents (`grid_current_l1/l2/l3`), `main_fuse_limit`, and individual battery pack temperatures.
  - Raised `charge_limit` / `discharge_limit` max to `10800 W` (fixing `Unknown` feedback in HA); fixed `inverter_sleep` to publish unquoted `ON`/`OFF`; dynamic currency unit on `optimizer_est_saving`.
- **Reliability fixes:** Default `power_scale = 1`, cleared stale `verified` cache on `partial:`/`error:` inverter writes for automatic retry, coalesced policy writes, and converted Open-Meteo azimuth `0..360°` → `-180..180°` (fixing HTTP 400 solar forecast errors).
