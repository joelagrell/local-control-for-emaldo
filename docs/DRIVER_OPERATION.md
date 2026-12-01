# Running the driver: what to stop, and what it can do

The driver and the vendor stack cannot share the hardware. This records the
conflict, the exact sequence for handing the machine over, and an honest
comparison of what each side can do.

## The rule: one owner at a time

`/dev/mcu1` is a single char device, and `can0` is polled by whoever holds the
bus. Two claimants run the module the same way, so they cannot coexist:

| Claimant | Units | Owns |
|---|---|---|
| vendor stack | `monitor.service`, `monitor-dog.service` (`/root/bin/app`) | MCU, CAN, display, cloud |
| our driver | `emaldo-local-driver.service` | MCU, CAN, display, MQTT |
| our bridge | `emaldo-local.service` | vendor REST/e2e front, DNS, web UI. **No hardware.** |

`emaldo-local-driver.service` declares `Conflicts=emaldo-local.service
monitor.service`, so starting it stops the other two automatically. That is
intended, but do not rely on it: `monitor-dog` has `Restart=always`, so if it is
still active it resurrects `/root/bin/app` within 10 s and the two processes
then fight over the device.

**Stop the supervisor first, then the app. Never the other way round.**

## Switching to the driver

    systemctl stop  monitor-dog      # must be first: Restart=always
    systemctl stop  monitor          # stops the vendor app
    systemctl stop  emaldo-local     # stops the bridge (ports 443, 1050/1051)
    pkill -x app                     # any orphan the supervisor left behind
    systemctl start emaldo-local-driver

Verify:

    systemctl is-active emaldo-local-driver          # active
    pgrep -x app                                    # nothing
    pgrep -f "emaldo-local run"                     # nothing: bridge is down
    timeout 4 candump can0 | wc -l                  # >0 once can_poll is on

## Switching back to the vendor stack

    systemctl stop  emaldo-local-driver
    systemctl reset-failed monitor
    systemctl start monitor
    systemctl start monitor-dog
    systemctl start emaldo-local     # bridge, if HA uses the REST/e2e path

`monitor-dog` is a chain loader: it re-reads `monitor` each cycle, so starting
`monitor` before `monitor-dog` avoids a race where the dog sees a dead chain.

## What must be stopped, in order

| Order | Unit | Why |
|---|---|---|
| 1 | `monitor-dog.service` | `Restart=always` resurrects the app within 10 s |
| 2 | `monitor.service` | supervises `/root/bin/app`, the MCU owner |
| 3 | `emaldo-local.service` | the bridge holds 443/1050/1051 and the web port 4443 |

The driver binds 4443 as well. If the bridge is left running the driver exits
with `web: bind 0.0.0.0:4443: Address already in use`, which looks like a crash
but is a port conflict.

## Boot behaviour

Enabled at boot: `emaldo-access`, `emaldo-local`, `monitor`, `monitor-dog`.
`emaldo-local-driver` is **not** enabled, so a reboot returns to the vendor
stack. That is the safe default: the vendor app controls the inverter unless a
person explicitly hands over. The rationale and the condition for revisiting
it are in `docs/DECISIONS.md` D4.

## Configuration the driver needs

`hardware.*` and `mqtt.*` are read from the **`driver` sub-object** of
`/root/emaldo-local/config.json`, not the top level. `driver_table()` in
`app/src/config.rs` falls back to the whole document when no `driver` key
exists, but on this unit the object exists, so the values must be nested:

    "driver": {
      "hardware": { "can_poll": true, "can_listen": true, "mcu_protocol": true, ... },
      "mqtt":     { "broker_url": "mqtt://<broker>:1883", ... }
    }

A top-level `hardware` block is ignored by the driver role and is the reason
several earlier attempts at enabling MCU polling did nothing.

## Capability: driver versus vendor app + bridge

"Vendor + bridge" is the shop configuration: the vendor app owns the hardware
and our bridge stands in front of its cloud path, serving the REST/e2e API the
Home Assistant integration expects.

| Capability | Our driver | Vendor app + bridge |
|---|---|---|
| Battery SOC per pack | **yes** (CAN, capacity-weighted average) | yes (own display only) |
| Pack current, 16 cell voltages, 6 temperatures | **yes** | display shows a summary |
| Health, cycle count | **yes** | internal only |
| Grid / PV / load power | grid: **yes** (b-sensor on `/dev/ttyCH9344USB1`, `meter_enabled`); battery: CAN (gauge fields `0x0FB4/5/6` in the `0x0FA0` block verified as cross-check, see docs/REGISTERS.md); no PV hardware on this unit; load derived | vendor display shows them |
| E-ink display | **yes** (`display_backend=spidev`: userspace UC8276 driver, busy-gated diffs + periodic full refreshes, see docs/PANEL_UC8276.md). Right column is live: KeepOn = summed inverter line/backup output (`0x0FBF`, row shown only when the web-UI "UPS / KeepOn installed" checkbox sets `hardware.display_ups_installed` — with no backup circuits the register only carries ~1 W standby noise, matching the vendor panel showing 0), Vehicle = EV-gun load (0: no gun answers on this unit), Addition = balance residual `PV+Grid−Battery−Vehicle−KeepOn`. Values are magnitudes; direction is shown by filled arrows on the Grid and Battery rows and beside the centre pack glyph: up = energy leaves the house (battery charging, grid selling), down = energy enters (discharging, import); none below 50 W | correct, vendor-rendered |
| MQTT + HA discovery | **yes** — sensors *and* controls | bridge could publish |
| HA-native REST/e2e API (`/bmt/*`) | **no** | **yes** — the Emaldo integration needs this |
| `set_override` from the optimizer | **no** — needs the bridge's e2e path | **yes** |
| Work mode / reserve / charge / discharge / grid limits | optimizer writes land live (`written+verified` on all three inverters); MQTT command handlers reach the same path but are not yet exercised | via vendor protocol |
| Vendor cloud | blocked | blocked (bridge pins it to the unit) |
| Survives reboot without a person | no — not enabled at boot | yes |
| Custom schedulers, price/solar forecast | bridge side only | bridge side only |

### Reading of that table

The driver is the better **observer**: it reads the battery directly over CAN,
publishes to MQTT, and needs no vendor involvement. It is not yet a replacement
**controller**: grid and PV power are missing, the REST/e2e API that Home
Assistant's integration speaks is absent, and the optimizer's `set_override`
cannot reach it.

What is proven now: the loop is closed end to end. The
optimizer's setpoint drives `0x0FD8 max_power` (signed watts, + = charge)
through the FC16 setpoint block on all three inverters
(`written+verified` in `state/writes.log`), and the **battery physically
follows**: `mode=charge` (+3000 W) produced **+44/+47/+57 A** pack
currents; `mode=discharge` (−3000 W) reversed them; `mode=optimize`
returns them to idle. (`0x0FDD` is a signed hard cap that must mirror
the setpoint's sign — see `REGISTERS.md`. Discharge setpoints
physically discharge, and excess over house load exports at the meter —
live-verified at 2.66 kW on one phase.) What is still
open: the MQTT command handlers (`set_mode`, `set_charge_limit`), which
reach the same validated write path but have not yet been exercised
against hardware. Because the inverter **latches** the setpoint register,
a stopped driver must not leave a live command behind: the unit runs
`emaldo-local --zero-setpoint` as `ExecStopPost=` (between crash
restarts too) and `ExecStartPre=`, verified live on all three inverters.

**Setpoints are system watts, split per phase.** The FC16
fan-out writes the same value to every phase inverter, so the bank
delivers *phases × register value*. Policy setpoints go through
`Controller::request_system` and are divided by the attached phase count
(journal: "N W/phase x 3"); `charge_limit_w`/`discharge_limit_w` mean
whole-bank watts. Raw `write_register` keeps per-register semantics.
An unchanged setpoint is re-sent only every `control.keepalive_secs`
(default 300), and the optimizer plan is recomputed per 15-min slot /
input change instead of every policy tick.

## Housekeeping bleed

The power electronics (three inverters, BMS, module) draw ~170–210 W
from the battery around the clock at setpoint 0 (~5 kWh/day) — measured
from CAN at idle, and the reason the battery sags whenever nothing is
scheduled. It is not register-controllable: the HiSolar writable set
0x0FD3..0x0FF6 has no sleep/standby. Battery heating is ruled out as a
contributor: the unit lives in a heated garage (pack temps 15–27 °C),
so the heat films never run and no cold-weather capacity derating
applies to planning. The policy engine tracks the bleed
as an EMA (`policy.self_consumption_w`, overridable via
`policy.optimizer.self_consumption_w`), and the optimizer's `Hold`
intent buys it from the grid in slots priced below cheapest/η (and in
PV-surplus slots) instead of round-tripping it through the battery —
see `docs/DECISIONS.md` D3. Turning the inverters off does not help:
`0x0FD3` (AC output off) was tested live on all three inverters for
10 minutes — the bleed continued unchanged (~178 W) and a +1500 W
charge command flowed identically with AC "off", so the register has
no observable effect on this unit (it echoes and reads back, but gates
nothing). The sidecar's converter-power switch (`con_power` sysfs) is
equally unreachable: writes return success but never take effect
because the MCU link is dead on this unit. The bleed is the always-on
housekeeping of the power electronics, not something a register can
switch off.

Telemetry events are mirrored to stderr, appended by the unit file to
`/root/emaldo-local/driver-stderr.log`: probe results, `serial connected 3
port(s)`, snapshot and write events are readable there without the web
login.

## Decisions and traps (why the operation looks like this)

- **Vendor-app detection** compares `/proc/<pid>/exe` to `/root/bin/app`
  exactly — `pgrep -f /root/bin/app` matches any process that merely
  mentions the path (probes, scripts) and flips the role decision at
  random.
- **CH9344 node numbering is not stable.** The kernel can expose eight
  `ttyCH9344USB*` nodes for one 4-port chip. `HardwareConfig::resolve`
  maps the profile onto the *present* nodes by relative layout; a port
  is kept only if it answers Modbus. The liveness probe is FC03
  `0x0FD8 x6` — a single-register FC03 is refused by the framing quirk
  (`REGISTERS.md`), and a probe of `0x1012` is meaningless over RTU (it
  is an MCU Bmtp command, not a register).
- **`mcu_protocol` stays false on live.** The MCU link carries no
  inverter telemetry on this unit; enabling it only logs a
  connect/timeout pair every few seconds.
- **Live observation without the web login:** telemetry events go to
  stderr (`/root/emaldo-local/driver-stderr.log`), and `--can-probe` /
  `--can-poll` coexist with the running service on SocketCAN. A raw
  MQTT subscriber against the HA broker is refused by the broker, so
  watching values via MQTT from another host does not work.

## Known faults

- **`monitor` fails** if stopped directly rather than through `monitor-dog`;
  `systemctl reset-failed monitor` before starting it again.
- **`emaldo-access`** restart-loops when the NAS refuses the 2210 forward; the
  direct SSH path is unaffected.
