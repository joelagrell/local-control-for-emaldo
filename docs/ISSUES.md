# Open issues

Only problems that are **not yet resolved** are listed here. Fixed items are
not kept in this file: their mechanics are folded into the current-state docs
(`REGISTERS.md`, `PANEL_UC8276.md`, `DRIVER_OPERATION.md`) and the change
history lives in `CHANGES.md`.

## 1. Vehicle / EV-gun channel has no live data source
- The panel's Vehicle value and the `vehicle_w` telemetry field stay 0.
- This unit has a built-in EV charger, but it has never been used while we
  have been connected: the vendor's EV-charger port `/dev/ttyCH9344USB4`
  answers nothing to Modbus FC03/FC04, and the vendor's own logs report
  `ev gun is not connected`.
- The vendor's evgun HAL talks a proprietary Hello/keepalive protocol driven
  through the MCU link, and the MCU link is silent on this unit
  (`REGISTERS.md` "Live result on the MCU link").
- Current stance: 0 is the honest live value (no EV attached); `vehicle_w`
  must not silently fake anything (see `app/src/telemetry.rs`).
- Plan for when the charger is used (expected within weeks): hand the unit
  back to the vendor stack (`DRIVER_OPERATION.md` "Switching back to the
  vendor stack") and follow what happens live while it charges — which port
  carries the gun traffic and which values appear — then add the correct
  live source to our app based on that observation.

## 2. Unvalidated fields in the 0x0FA0 gauge block
- `0x0FB2` (constant ≈ −1550, purpose unknown), `0x0FBE` (temperature-ish,
  scale unconfirmed), `0x0FA5..0x0FAD` (names unknown), and the SOC candidate
  at byte 0x36 are still unvalidated. See the checklist in `REGISTERS.md`.
  None of them feed live control; battery/grid truth is CAN + b-sensor.

## 3. Sidecar Bmtp layer dead (Din layer alive)
- The sidecar MCU answers Din queries/IO writes via `mcu_driver.ko`
  (see `DRIVER_OPERATION.md` "The MCU link (sidecar)"), but Bmtp is
  silent on both `/dev/mcu1` and `/dev/ttymxc2` (0x1000 timeouts).
  Likely a hung/crashed Bmtp task in the firmware region beyond the
  shipped OTA artifact; `mcu_rst` (GPIO pulse) is inert on this unit,
  so there is no remote recovery for it.
- Impact: no inverter telemetry via the MCU path, no vendor-app
  power tiles; `mcu_protocol` stays false. Mitigation already in place:
  live read paths are CAN + b-sensor.

## 4. Sidecar OTA artifact is a partial image (blocks blind firmware RE)
- `sidecar-1.0.4.bin` (vendor CDN, md5-verified) covers only
  `0x08000000..0x08008F38`; the vector table, the function-pointer
  tables at `0x8A28`/`0x8EAC` and the `main()` entry point
  (`0x0800F20C`) reference code up to `0x0800F525+` that is not
  shipped. The Bmtp server, `con_pwr`/`iot_pwr` GPIO logic and the
  command dispatch live in the missing ~25 KB.
- The kernel `mcu_driver.ko` does contain a full ymodem sender +
  `Din_updata_mode`, and the vendor `/root/bin/ota` CLI pushes sidecar
  images over `/dev/ttymxc2` (UART3, the sidecar's second UART), so the
  module→sidecar update channel exists. A custom firmware effort must
  author a complete, self-contained flash image (the shipped artifact is
  only a prefix) and has **no remote recovery**: `mcu_rst` is inert, so
  a bricked sidecar needs physical access — and it controls `iot_pwr`,
  the module's own rail. Combined with `con_power` not gating the bleed
  (D5), custom firmware is currently unjustified.

## 5. Driver never asserts the BAK charge MOS (charging dies on pack power cycle)
- The packs open their charge MOS on power cycle and only the vendor
  canapp closes it (`7E D3 01 05`); the driver's CAN poller is
  read-mostly and sends no MOS commands, so after any pack power cycle
  charging silently stays disabled (setpoints verify, 0 W flows).
  Mechanics, symptoms and the recovery frame are in
  `DRIVER_OPERATION.md` "Charge path: the BAK charge MOS".
- Follow-ups: decode block 6 in `can_poll` (only blocks 1–5/8/9 are
  parsed today), surface ChargeMOS state in telemetry/MQTT, alarm on
  the open state, and re-assert `D3 05` (at driver start and when the
  open state is seen) — the same thing the vendor app does.
- Also unexplained: `0x0FD9` (SetMPPTMaximumPower) read 0 on all three
  inverters (3600 in the live-verified 2026-11-29 block). Cause
  unknown; restored to 3600. PV-relevant only.

## 6. MQTT command topics are swallowed by the no-op subscription handler
- `main.rs` subscribes `emaldo/powercore/cmd/#` with a no-op handler and
  relies on the global `set_on_message` hook for dispatch, but
  `mqtt.rs` message routing prefers a matching per-topic subscription
  handler and only falls back to `on_message` when none matches
  (`subs.iter().find(...).or_else(on_message)`). Every cmd message
  therefore hits the no-op and `commands::dispatch` never runs — the
  set_mode/set_charge_limit/... handlers have never fired live
  (confirmed 2026-12-03: published commands produced no event and no
  mode change). Fix: route cmd topics to the dispatcher in the
  subscription handler itself, or check `on_message` first.

## 7. Optimizer: the plan does not model the bleed
- The plan computes charge/discharge energy from the current SOC only
  and never models the ~170 W housekeeping bleed between now and future
  slots. Replanning every slot makes the charge target self-correct as
  SOC falls, so the practical error is small, but `est_saving` and the
  discharge-energy budget assume energy that may have bled away.
  (The floor itself is defended: `policy.absolute_min_percent`, see
  `app/README.md`.)

## Notes
- Load is derived when no direct reading exists: `load = PV + grid(net) −
  battery(+charge)` (`telemetry::derive_load`), recomputed on every CAN/grid
  update so it never uses a stale battery value. Values outside
  −2 kW..50 kW are rejected as stale-input artifacts.
