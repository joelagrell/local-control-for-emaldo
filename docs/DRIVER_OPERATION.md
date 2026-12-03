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
driver|vendor` on the box (rationale in `DECISIONS.md` D4/D6). The
driver comes up active from cold and re-asserts `write max_power=0 …
verified on 3 inverter(s)` on start. Recovery if the driver ever wedges
at boot: the box stays reachable via the bootp path regardless of which
stack owns the hardware.

## Configuration the driver needs

`hardware.*` and `mqtt.*` are read from the **`driver` sub-object** of
`/root/emaldo-local/config.json`, not the top level. `driver_table()` in
`app/src/config.rs` falls back to the whole document when no `driver` key
exists, but on this unit the object exists, so the values must be nested:

    "driver": {
      "hardware": { "can_poll": true, "can_listen": true, "mcu_protocol": true, ... },
      "mqtt":     { "broker_url": "mqtt://<broker>:1883", ... }
    }

A top-level `hardware` block is ignored by the driver role: a config
with only top-level keys silently leaves MCU polling (and everything
else in that block) off.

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
| `set_override` / day schedule | **yes** — own 96-slot table (`/api/v1/schedule`, Schedule tab, MQTT `set_override`); hard constraints, honoured in every mode incl. optimize | **yes** — via the vendor e2e override table |
| Work mode / reserve / charge / discharge / grid limits | **yes** — the optimizer and the MQTT commands (`set_mode`, `set_charge_limit`, `set_reserve`, …) drive `0x0FD8`, `written+verified` on all three inverters | via vendor protocol |
| Vendor cloud | blocked | blocked (bridge pins it to the unit) |
| Survives reboot without a person | yes — enabled at boot | yes |
| Custom schedulers, price/solar forecast | **yes** — on-box optimizer with Nordpool prices + PV forecast | bridge side only |

### Reading of that table

The driver is the day-to-day **controller** on this unit: the optimizer
and the MQTT commands steer the battery, grid power comes from the
b-sensor, and the battery is read directly over CAN. What it does not
replace: the REST/e2e API that Home Assistant's Emaldo integration
speaks (that needs the bridge in front of the vendor app). There is
also no PV hardware on this unit.

The control loop is closed end to end: the optimizer's setpoint drives
`0x0FD8 max_power` (signed watts, + = charge) through the FC16 setpoint
block on all three inverters (`written+verified` in
`state/writes.log`), and the battery physically follows — `mode=charge`
charges at the set power, `mode=discharge` reverses it, `mode=optimize`
returns to idle between slots. `0x0FDD` is a signed hard cap that must
mirror the setpoint's sign — see `REGISTERS.md`. Discharge setpoints
physically discharge, and excess over house load exports at the meter.
Because the inverter **latches** the setpoint register, a stopped
driver must not leave a live command behind: the unit runs
`emaldo-local --zero-setpoint` as `ExecStopPost=` (between crash
restarts too) and `ExecStartPre=`.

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
see `docs/DECISIONS.md` D3. The planner also subtracts the expected
bleed between now and each future slot from that slot's discharge
budget, so it never schedules energy the pack will have bled away by
the time the slot arrives (conservative: bleed in hold/PV slots is
grid-paid, which only grows the real budget). And the floor itself is
defended: at/below `policy.absolute_min_percent` the engine holds the
battery at +bleed in every mode, so the bleed cannot drain the pack
through the configured minimum. Turning the inverters off does not help:
`0x0FD3` (AC output off) has no observable effect on this unit — it
echoes and reads back, but gates nothing: the bleed continues unchanged
(~178 W) and charge commands flow identically with AC "off". The
sidecar's converter-power switch (`con_power` sysfs) does work — the
MCU link is alive at the Din level — but it gates the battery-CAN-side
power, **not** the bleed: with `con_power=0` the house meter stays flat
at ~560 W while the remaining packs keep discharging ~1.6 A each. The
bleed is the always-on housekeeping of the power electronics, not
something a register or the sidecar can switch off.

The magnitude is a vendor-specified, industry-wide pattern, not a
defect of this unit: Emaldo's own help center states "approximately
**150 W** throughout the day" as normal self-consumption (plus up to
200 W per battery briefly for heat films in cold weather), and markets
the battery-side draw as transparency compared to brands that hide the
same draw on the grid side ([Emaldo help center](https://help.emaldo.com/hc/en-150/articles/23831086382876-What-is-the-self-consumption-of-the-Emaldo-unit)).
Comparable 3-phase all-in-one systems land in the same band: Sigenergy
owners measure ~60 W inverter + 35 W per 8 kWh module (~165–170 W for
inverter + 3 modules, i.e. the same as this unit's 166 W) and ~300 W on
a 20 kW stack ([Whirlpool thread](https://forums.whirlpool.net.au/archive/988lww5y));
FoxESS H3 owners report 150–200 W when running vs 18 W cold standby
([foxess_modbus discussion](https://github.com/nathanmarlor/foxess_modbus/discussions/627)).
Small single-phase hybrids are far lower (15–55 W typical, Victron ~18 W).

**The vendor firmware does have a low-power mode, and its switches work
on this unit.** The module's Go binary (present unchanged in iot
v2.35.3 and v2.35.7) contains a full controller at
`internal/inverter/lowpowermode`: a state machine
(`Activate`/`Deactivate`/`Run`, statuses pending/activated/deactivated)
whose `turnOffInv`/`turnOnInv` call
`hermes.ToggleInverters` → `peripherals/sidecar.(*Sidecar).ToggleInverter`
→ a per-inverter write to the housekeeping MCU. On the live box those
switches are exposed by the kernel driver as
**`/sys/class/mcu/mcu1/inverter_0`, `inverter_1`, `inverter_2`**
(1 = on; distinct from `con_power`, which gates pack-side comms power).
The vendor controller is gated by a per-product feature flag
(`product.(*features).LowPowerMode`) and the reserve mode, and its log
strings show the vendor's own preconditions ("need discharging",
"enough time for preparing, postpone") — it has never run here.

Live-verified behaviour of the switches:

- **The ~170–210 W bleed is 100 % the three inverters.** With all three
  `inverter_*` nodes at 0, every pack's CAN current reads exactly
  0.00 A and battery power is 0 W — held for over a minute. Nothing
  else draws from the packs.
- **The house does not lose power** with all inverters off; the loads
  are grid-fed straight through. (Backup/KeepOn output is dead while
  off — irrelevant on units without backup circuits.)
- **A single write auto-reverts after ~15–20 s** (something re-powers
  the inverters); keeping them off needs periodic re-writes — which is
  exactly why the vendor controller is a `Run` loop with timers. A
  3-second re-write cadence held them off indefinitely in the test.
- **Wake is clean**: back to 1, the inverters boot, answer Modbus again
  within ~15–25 s, and the driver re-asserts its setpoint by itself.
- While off, no charge/discharge is possible and the b-sensor still
  reports house load; the driver's Modbus polls simply show the
  inverters gone and recover on their own.

This makes a real driver sleep mode possible, and the driver implements
it (optimize mode, `policy.sleep`, on by default): the planner marks
eligible quarter-hours as `sleep` slots — idle or hold slots with no PV
to harvest (a sleeping inverter cannot run its MPPT), in runs of at
least `min_slots` (default 4, i.e. one hour) so short naps don't pay an
inverter boot for a few minutes of savings and the day stays at 1–3
off/on cycles. The run-based conversion means a sleep night is ONE
cycle, not one per slot, and re-asserting an already-off switch does
not cycle the relay (verified: the packs sat at a flat 0.00 A through
66 s of 3-second re-writes). During a sleep slot the sleep
controller (`sleep.rs`) writes the `inverter_*` nodes to 0 and
re-asserts them every `reassert_secs` (3 s), because a single write
auto-reverts after ~15–20 s. Hard constraints keep the unit awake
regardless of the plan: an active schedule-override slot, the 60 s
pre-wake window before the next non-sleep slot, mode ≠ optimize, and
the stale-telemetry watchdog. The absolute-min floor deliberately does
NOT block sleep: a sleeping battery loses nothing at all, so below the
floor sleep IS the defence (the grid-paid hold only runs in awake
slots — and its size self-corrects, see below). A
dead-man switch in the controller wakes the inverters if the policy
loop stops updating it for 30 s, and `control.writes_enabled=false`
turns every switch into a journaled DRY-RUN. While asleep no setpoint
writes are attempted (the first awake tick re-sends), the bleed EMA is
not sampled (0 W samples would poison it), the web UI shows the sleep
state and the plan's sleep bands, and MQTT publishes
`sleep/sleeping` plus a "Inverter sleep" binary sensor. Expected
saving at the measured bleed: ~4–5 kWh/day in PV-less months.

The bleed estimate itself is measured in two windows: at setpoint 0
(whatever the battery loses) and at hold-range setpoints (the setpoint
that would zero the battery is `h − power_w`, which self-corrects the
hold when low-power conversion losses make the true zero-crossing
higher than the setpoint-0 bleed; upward corrections weigh more so an
undersized hold heals within minutes).

Telemetry events are mirrored to stderr, appended by the unit file to
`/root/emaldo-local/driver-stderr.log`: probe results, `serial connected 3
port(s)`, snapshot and write events are readable there without the web
login.

## Charge path: the BAK charge MOS

The packs' BMS has separate charge and discharge MOSFETs, and **the
charge MOS does not survive a pack power cycle**: after a power cycle
the packs sit with the charge path open — discharge keeps working, but
every charge setpoint verifies while 0 W flows — until the vendor
canapp's close command `7E 00 D3 01 05 <chk> 0D` is sent (`D3 06` opens
it; frame format in `emulator/fake_bak.py`).

The driver handles this itself: the CAN poller decodes BAK state
block 6, publishes `battery/charge_blocked` to MQTT, raises an error
event per pack when the open state appears, and — when
`control.writes_enabled` is on — re-asserts `D3 05` to the affected
pack (rate-limited to once a minute) until the state clears. With
writes disabled it alarms but does not transmit.

Recognizing the open charge path:

- Setpoint +3000 W `written+verified`, but battery power reads exactly
  0 W (not even the bleed — the electronics run off the grid) and SOC
  stays flat through the whole charge window.
- Discharge setpoints work normally (the discharge MOS is separate).
- Inverter register `0x0FB4` (battery V ×10) reads the **charger
  open-circuit voltage ≈ 55.6–55.8 V** (charging-voltage register
  `0x0FDA` = 560) instead of the pack voltage (~52.4 V) — the charger
  sits at its set voltage behind an open switch. This register is the
  cheapest charge-path diagnostic; no CAN needed.
- CAN truth: BAK basic-data **block 6 (state), byte[2] = 0x10**
  ("ChargeMOS −1" in the app's decode; bit map in `emulator/README.md`).
  Protection block 10 stays clean, cells balanced, temps normal.

Manual recovery (for the writes-disabled case): send the tunnel frame
`7E 00 D3 01 05 FE 0D` (type-7 DIN, single page, src 0) to each pack
address (17/18/19). The packs answer with an echo, block 6 byte[2]
flips to 0x40 (charging), and charge current flows within seconds.
There is no `cansend` on the box; a small SocketCAN C program compiled
with the on-box gcc does the job.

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
  dead link — is why a bare `echo 0 > con_power` "succeeds" but never
  takes effect. For manual access: `exec 8<>/dev/mcu1` first.
  The driver holds its own gate fd (`mcu_gate` in `app/src/poll.rs`)
  whenever `inverter_switches` is on and `mcu_protocol` is off;
  without it, a cold boot with nothing else opening the port leaves
  its `inverter_N=1` re-asserts dropped.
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
  bleed. It can also open pack 3's contactor, and the BAK BMS does not
  reclose it on its own (a module reboot does not either) — only a full
  physical power cycle does. Pack 3's contactor gates the converter's
  DC feed: while it is open the bleed is zero on all packs, and once it
  recloses the full ~165 W (3.0–3.1 A, matching the battery display's
  own reading) flows **through pack 3 alone** (packs 1–2 idle). A flat
  multi-amp per-pack current lasting tens of minutes is this bleed, not
  pack balancing.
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
  firmware cannot reduce the housekeeping draw. The artifact being
  partial is **by vendor design, not a bad download**: the manifest only
  ever serves `latest` (`sidecar` is 1.0.4 over `min_version 1.0.3`),
  the R2 bucket has no listing, the box caches no images, and
  `/root/bin/ota` is push-only — the missing
  ~25 KB exists only in the MCU's flash, and no Din/Bmtp/ymodem command
  offers a memory readout. The one remaining way to the full image is
  physical: an SWD debug connection to the sidecar MCU (subject to
  STM32 readout protection). The `cabinet` image is the same RT-Thread
  codebase (identical reset vector) and is the best available reference
  for what the missing region implements.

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
  and drops the inverter to "silent serial nodes ignored" — the bank
  shows 3→2 inverters; restarting the driver recovers all three.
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
  `--can-poll` coexist with the running service on SocketCAN. The full
  telemetry is also on the HA Mosquitto broker under
  `emaldo/powercore/#` — any MQTT client with the broker credentials
  (from the `mqtt` config section) can subscribe from another host, and
  `emaldo/powercore/cmd/#` accepts the command set in
  `app/src/commands.rs`.

## Known faults

- **Battery silently stops charging after a pack power cycle** — the BAK
  charge MOS stays open until `7E D3 01 05` is sent. The driver detects
  and re-asserts this itself while `control.writes_enabled` is on (see
  "Charge path: the BAK charge MOS"); with writes off it only alarms.
  Diagnostic: `0x0FB4` reads ~55.8 V (charger open-circuit) instead of
  pack voltage, or `battery/charge_blocked` on MQTT.
- **`monitor` fails** if stopped directly rather than through `monitor-dog`;
  `systemctl reset-failed monitor` before starting it again.
- **`emaldo-access`** restart-loops when the NAS refuses the 2210 forward; the
  direct SSH path is unaffected.
