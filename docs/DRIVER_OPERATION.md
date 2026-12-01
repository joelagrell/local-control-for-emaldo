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

    emaldo-mode driver

(on the box; `/usr/local/bin/emaldo-mode` stops the vendor side in the
right order, disables it at boot, and enables + starts the driver). The
manual sequence it replaces:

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

    emaldo-mode vendor

stops + disables the driver, then starts the bridge first (it holds the
vendor REST/e2e ports so the app's first login stays on the box), then
`monitor`, then `monitor-dog`. The manual sequence:

    systemctl stop  emaldo-local-driver
    systemctl reset-failed monitor
    systemctl start emaldo-local     # bridge, before the app
    systemctl start monitor
    systemctl start monitor-dog

`emaldo-mode status` prints the enabled/active state of all four units.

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

Enabled at boot: `emaldo-access`, `emaldo-local-driver`. The vendor
stack (`emaldo-local`, `monitor`, `monitor-dog`) is disabled; a reboot
keeps the driver in control. Flipping the default is `emaldo-mode
driver|vendor` on the box. This supersedes the earlier vendor-first
default (`DECISIONS.md` D4, revisited in D6): the driver has been the
day-to-day owner since 2026-12-01 and the boot path was verified by
reboot (the driver comes up active and re-asserts
`write max_power=0 … verified on 3 inverter(s)` from cold). Recovery if
the driver ever wedges at boot: the box stays reachable via the bootp
path regardless of which stack owns the hardware.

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
nothing). The sidecar's converter-power switch (`con_power` sysfs) was
long thought unreachable because the MCU link was "dead"; the link is
alive at the Din level and `con_power` has been tested live with a
dead-man restore. The switch works, but it gates the battery-CAN-side
power, **not** the bleed: with `con_power=0` the house meter stays flat
at ~560 W while the remaining packs keep discharging ~1.6 A each. The
bleed is the always-on housekeeping of the power electronics, not
something a register or the sidecar can switch off.

Telemetry events are mirrored to stderr, appended by the unit file to
`/root/emaldo-local/driver-stderr.log`: probe results, `serial connected 3
port(s)`, snapshot and write events are readable there without the web
login.

## The MCU link (sidecar)

The housekeeping MCU (sidecar, STM32F1-class RT-Thread, firmware 1.0.4)
is reached on live through the **kernel module `mcu_driver.ko`**, which
claims **UART2** (`serial@21e8000`, alias `serial1`, compatible
`fsl,lora-uart`) — there is no `/dev/ttymxc1` node. `/dev/ttymxc2` is
UART3 (the vendor app's default `--mcu` path); nothing answers Bmtp
there either. Baud **115200** (dmesg: `imx_uart_set_clk ... baud =
115200`). The module exposes `/dev/mcu1` (raw byte device) plus
`/sys/class/mcu/mcu1/*` attributes. RE'd from `/root/bin/mcu_driver.ko`
(symbols intact):

- **Din protocol** (not Bmtp): frames of type `0xF0`/`0xF1` with a
  length, payload, 16-bit length echo and an XOR checksum
  (`Din_data_packing`, `STR_Calcxor`). Query commands: `Din_get_version`,
  `Din_get_temperature`, `Din_get_mcu_mode`, `Din_get_status`,
  `Din_get_IO_status`. IO set: `Din_set_io(cmd, value)` where **cmd
  `0xC7` (199) = con_power**; the IO-status report prints
  `mask = N, status = X` in dmesg for each bit (masks 188–204 seen:
  188–191 status group, 198/199/204 power group).
- **The open gate.** Every sysfs show/store first checks a
  userspace-open counter; without a process holding `/dev/mcu1` open,
  writes are dropped and dmesg logs `no user open driver`. This — not a
  dead link — is why the earlier `echo 0 > con_power` "succeeded" but
  never took effect. For manual access: `exec 8<>/dev/mcu1` first.
  The driver holds its own gate fd (`mcu_gate` in `app/src/poll.rs`)
  whenever `inverter_switches` is on and `mcu_protocol` is off — a
  cold boot with nothing else opening the port used to leave its
  `inverter_N=1` re-asserts dropped until this was added.
- **Reads are filtered.** The RX path parses Din response frames for its
  own sysfs cache and does **not** deliver them to readers of
  `/dev/mcu1` (and blocking reads are never woken — use non-blocking
  reads if probing). Only non-Din bytes — i.e. a real Bmtp response —
  would reach userspace. The vendor app's Bmtp write path is raw
  passthrough, so Bmtp could in principle work; it just gets no answers.
- **Keepalive.** While the port is open, an RX-timeout keepalive sends
  Din temperature/mode queries and, after ~100 silent cycles, queues a
  reset ("keep live failed mcu rst" → `mcu_rst`). With the driver
  running, its gate fd keeps this keepalive active (it can revive a
  crashed MCU); with the whole stack stopped, nothing does.
- **`mcu_rst`** pulses a GPIO (`rst-gpio` in the DT node) high for
  35–500 ms. On this unit the pulse has **no observable effect** (Din
  answers continue through it; no boot banner). Treat it as inert.
- **`con_power` semantics (live-tested, dead-man armed):**
  writes are ACKed by the MCU (`mask = 199, status = 0/1`), but
  `con_power=0` drops the whole battery-side CAN bus (flexcan bus-off),
  while the inverters stay reachable over Modbus and the house meter
  stays flat — it gates pack-side comms/AUX power, not the converter
  bleed. It also made pack 3 open its contactor; the BAK BMS did not
  reclose it on its own (not on module reboot either) but a full
  physical power cycle did. On reclose the high-SOC pack shows a
  sustained multi-amp equalization current into its parallel siblings
  (~3 A at ~150 mV difference) that tapers only as the voltages
  converge — hours, not seconds — and is visible with the driver at
  `max_power=0`; it is normal, not a fault.
- **OTA path.** Two channels exist: the kernel module embeds a full
  **ymodem sender** (`ymodem_send`, `ymodem_updata`) over the Din UART,
  plus `Din_updata_mode` / `Din_poweroff` commands; and the vendor
  `/root/bin/ota` CLI drives the sidecar/cabinet update over
  **`/dev/ttymxc2`** (cloud-router `ww33_send` request family) — UART3
  is the sidecar's second UART (vendor Bmtp + ymodem bootloader live
  there; UART2/Din is the kernel driver's link). The sidecar firmware
  carries a ymodem receiver (`ota_task`, `FLASHStatus`) so the MCU
  itself writes the received image to flash. Untested on live.
  ⚠ Recovery risk: a failed flash has **no remote recovery** — `mcu_rst`
  is inert on this unit, so the bootloader cannot be re-entered from
  Linux; a bricked sidecar also controls `iot_pwr` (the module's own
  rail). Flashing anything requires a physical-access recovery plan.
  For the original goal this is moot: `con_power` does not gate the
  bleed (see `DECISIONS.md` D5), so a custom "scheduled power-down"
  firmware cannot reduce the housekeeping draw.

The sidecar firmware (`sidecar-1.0.4.bin`, md5-matched to the vendor
CDN) is itself only the **first 36.6 KB of the real image**: its
vector table and const tables reference code up to `0x0800F525+`
(`main()` thread entry at `0x0800F20C`), i.e. ~25 KB of the firmware
(including the Bmtp server and the `con_pwr`/`iot_pwr` implementations)
is not in the artifact. The manifest's `min_version 1.0.3` marks it an
incremental image over whatever the chip already holds.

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
  is an MCU Bmtp command, not a register). While the driver owns the
  ports, do NOT run anything else that opens them (`--state-dump`,
  `--rs485-probe`, an external Modbus tool): a second open of a live
  CH9344 node wedges the port, the driver's hot re-probe then times out
  and drops the inverter to "silent serial nodes ignored" — seen live
  as 3→2 inverters after a `--state-dump`, recovered by restarting the
  driver.
- **`mcu_protocol` stays false on live.** The sidecar's Bmtp app layer
  is silent (0x1000 timeouts on both `/dev/mcu1` and `/dev/ttymxc2`)
  while its Din IO layer answers at 115200; enabling it only logs a
  connect/timeout pair every few seconds. See "The MCU link (sidecar)"
  above for the full picture and the open-gate trap.
- **Never write MCU sysfs without an opener:** `exec 8<>/dev/mcu1`
  first, or the write is dropped with `no user open driver`. (The
  driver keeps its own opener; this rule is for shells and probes.)
- **`con_power=0` drops the battery CAN bus** (pack-side comms/AUX
  rail) and can open a pack contactor; it does not affect the inverter
  bleed. Always arm a dead-man restore and watch flexcan state.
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
