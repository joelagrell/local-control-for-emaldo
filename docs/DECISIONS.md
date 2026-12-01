# Architecture decisions

Why the system is shaped the way it is. One entry per decision: context,
decision, consequences. Implementation detail belongs in the other docs;
this file records only the *why*.

## D1 — One binary, two roles (2026-11-26)

**Context.** The replacement software had two approaches: a *bridge* that
answers the vendor REST/E2E protocol locally so the stock Go app keeps
controlling the hardware without cloud egress, and a *driver* that controls
the hardware itself (Modbus/CAN/MCU/meter). The obvious structure looked
like a shared core crate plus two binaries.

**Decision.** Do **not** split the tree. Ship one static ARMv7 binary,
`emaldo-local`, running in one of two roles chosen by the leading command
word (`run|mode|certs|…` → bridge, `driver`/driver flags → driver):
`mode = "bridge"` or `mode = "driver"`. One config file, one web UI, one
telemetry model (`telemetry::State`), one MQTT publisher, one set of
systemd units.

**Consequences.**

- No cross-crate interface work as capabilities move — bridge-only modules
  (`api`, `relay`, `e2e`, `vendor`, `vpinner`, the `[vendor]` config
  section) retire one by one when the driver reaches parity, without
  touching a public interface.
- The bridge role keeps a self-contained stack (`bridge::config`,
  `bridge::state`) inside `app/src/bridge/`; what it learns over E2E is
  mapped into the shared `telemetry::State` for MQTT/HA and served from the
  shared web document.
- One process owns relay + UI + control writes, so panics stay *unwind*
  (never `abort`) and request handlers/long-lived threads run under
  `catch_unwind`.
- Role switching is one command (`mode set <bridge|driver>`, same code the
  UI button calls): back up vendor state, install/remove the egress pins,
  restart the affected units, print the exact rollback line.

**Status.** Fully landed. The merge plan that drove this (`docs/SINGLE_APP_PLAN.md`)
was removed after all milestones shipped; the bugs it recorded are in
`CHANGES.md`.

## D2 — Policy setpoints are whole-bank watts, split per phase (2026-12-01)

**Context.** The three inverters are phases of one M3P3 system on one
battery bank, and the vendor writes the same setpoint value to every
phase — so the bank delivers *phases × register value*. The driver
initially passed the configured wattage through to each phase, which
made `charge_limit_w=3000` pull ~8 kW on a 16 A / 11 kW subscription.

**Decision.** Every limit and setpoint in the policy/config layer
(`charge_limit_w`, `discharge_limit_w`, the optimizer's slot powers)
means **whole-bank watts**. The controller's fan-out divides by the
attached phase count (`Controller::request_system`, journal "N W/phase
x 3") and range-checks system watts against per-phase limit × phase
count. The raw `write_register` API keeps per-register semantics — an
operator writing a register directly means that register.

**Consequences.**

- Config values are hardware-independent: the same config means the
  same bank power on a 1-phase bench (divide by 1) and the 3-phase unit.
- The signed-cap mirror (0x0FDD = setpoint, `REGISTERS.md`) is applied
  per phase after the split, so each phase's cap matches its own
  setpoint.
- `confirmed_w` and the retry logic compare in system watts, so the
  policy loop's view stays consistent.

## D3 — Buy the housekeeping bleed from the grid in cheap slots (2026-12-01)

**Context.** The power electronics draw ~170–210 W from the battery
around the clock at setpoint 0 (~5 kWh/day, a third of the bank per
day). The bleed is not register-controllable — no sleep/standby exists
in the HiSolar writable set — so the only choice is *who pays it*: the
battery (and gets recharged later at round-trip loss), or the grid
directly.

**Decision.** The policy engine measures the bleed live (EMA of
−battery power at setpoint 0, `policy.self_consumption_w`, with a
config override) and the optimizer gets a `Hold` intent: in slots
priced below `cheapest_future_slot / round_trip_eff` (and in PV-surplus
slots) it sets a small positive setpoint ≈ the bleed, so the battery
nets ~0 and the grid pays the housekeeping directly. In expensive slots
the battery pays, as it should — that energy is already stored.

**Consequences.**

- Holding is only assigned to slots left `Idle` after charge planning;
  the cheapest slots are taken by `Charge` first, so on days with a
  single pronounced price dip no hold slots appear (observed live).
- The bar moves with the horizon: when tomorrow's prices publish, the
  comparison is against tomorrow's cheapest energy, not today's.
- The measured EMA doubles as the self-consumption figure for the
  dashboard/MQTT, and as the calibration input for the round-trip
  efficiency tuning.

## D4 — Vendor stack stays the boot default until the driver proves a clean week (2026-12-01)

**Context.** `emaldo-local-driver` is not enabled at boot, so a reboot
returns to the vendor stack — a deliberate safe default from before the
driver controlled the hardware. Self-reliance argues for booting the
driver; caution argues that the driver just had its first week of real
control after the grid/capacity/setpoint/cap fixes.

**Decision.** Keep the vendor stack as the boot default until the
week-long monitoring of the fixed driver (deployed 2026-12-01) has been
reviewed. If the week is clean, enable `emaldo-local-driver` at boot and
disable `monitor`/`monitor-dog`; the bridge stays disabled either way.

**Consequences.**

- A reboot during the monitoring week silently returns control to the
  vendor app — acceptable, since that is the known-good fallback, but it
  must be checked after any power event during the week.
- The review checklist for the week is in the analysis plan (first real
  discharge/export events, bleed trend, hold engagement, plan accuracy);
  the boot flip is the only intended follow-up change.

*Revisited same day: superseded by D6.*

## D5 — con_power is not the bleed switch; Hold + arbitrage remains the mitigation (2026-12-01)

**Context.** The sidecar MCU's `con_power` switch was the last software
avenue for the ~170–210 W idle bleed after the 0x0FD3 AC-toggle test
failed. The MCU link was believed dead; kernel-module RE plus a live
retest with the port held open (`exec 8<>/dev/mcu1`, dead-man restore
armed) showed the Din link alive and the write ACKed.

**Decision.** Rule con_power out. Evidence from the live test: with
`con_power=0` (a) the battery-side CAN bus went flexcan bus-off,
(b) the three inverters stayed reachable and verified over Modbus,
(c) the house meter stayed flat at ~560 W while the two remaining packs
kept discharging ~1.6 A each. The switch gates pack-side comms/AUX
power, not the converter housekeeping; the bleed continues unchanged.
(It also knocked pack 3's contactor open — see `ISSUES.md` — which
further discourages using it as a routine control.)

**Consequences.**

- No software switch for the bleed exists on this unit: 0x0FD3 (no-op),
  con_power (comms power only), LTE/heat-film/house-load (ruled out
  earlier). The bleed is a hardware constant of the power electronics.
- `docs/DRIVER_OPERATION.md` "Housekeeping bleed" is updated; the
  `policy.self_consumption_w` EMA + Hold intent (D3) remains the correct
  mitigation.
- Side-effect discovery kept for the future: `con_power=0` is a
  battery-CAN kill switch. It has no current use in driver operation.

## D6 — Driver is the boot default; emaldo-mode switches stacks (2026-12-01)

**Context.** D4 kept the vendor stack as the boot default until a clean
monitoring week. The day the monitoring started, the MCU-link work
showed the driver is now the operational owner in practice, and every
reboot silently flipping back to the vendor app (with its cloud logins
and setpoint behaviour) is itself a risk — during the con_power test the
first manual `systemctl start emaldo-local-driver` after a power event
was a recurring footgun. The original caution (a broken driver owning
the hardware at boot) is covered by the failsafe already in the driver
unit (`--zero-setpoint` on pre-start/stop) and by the bootp recovery
path, which does not depend on the module's software.

**Decision.** Enable `emaldo-local-driver` at boot; disable
`emaldo-local` (bridge), `monitor`, and `monitor-dog`. Install
`/usr/local/bin/emaldo-mode` on the box with `driver` / `vendor` /
`status` subcommands so the default can be flipped in one command,
vendor mode still starting the bridge before the app so the module's
login stays on the box. Verified by reboot: the driver comes up active
from cold and logs `write max_power=0 … verified on 3 inverter(s)`.

**Consequences.**

- A power event no longer changes which stack owns the hardware; both
  directions of the flip are one command and persist across reboots.
- The bridge-first installer (`app/deploy/install.sh`) still enables
  and starts the bridge as its final step; after a fresh install run
  `emaldo-mode driver` to restore the default.
- The vendor stack remains fully functional as the fallback: `emaldo-mode
  vendor` restores exactly the D4-era boot state.
