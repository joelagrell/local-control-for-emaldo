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

## Notes
- Load is derived when no direct reading exists: `load = PV + grid(net) −
  battery(+charge)` (`telemetry::derive_load`), recomputed on every CAN/grid
  update so it never uses a stale battery value. Values outside
  −2 kW..50 kW are rejected as stale-input artifacts.
