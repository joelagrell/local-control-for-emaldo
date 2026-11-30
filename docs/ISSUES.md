# Known issues

Living list of problems in the replacement driver (`driver/`) found while
running it read-only and in controlled write windows. Each has the symptom,
the evidence, and the current status.

## 1. Battery e-ink display turns off when only our renderer drives it
- **Symptom:** when the driver owns `/dev/fb0` (vendor app not redrawing it),
  the physical e-ink panel on the battery goes blank/off, and long runs show
  black bars / stuck regions ("desync" between framebuffer and glass).
- **Status:** ROOT-CAUSED AND FIXED (2026-11-29). The kernel side is the
  vendor-patched built-in `fb_uc8276` (fbtft) driver on spi3.0, and the full
  reverse-engineering record — command streams, waveform LUT tables, BUSY
  line semantics, the patched spidev's quirks — is in **docs/PANEL_UC8276.md**.
- **The mechanism (all confirmed live on the unit):**
  - The update trigger is fb_deferred_io: any write to the mmap marks pages
    dirty and schedules the worker ~1 s later (fps=1). fsync/msync are not
    special; they do not change the trigger.
  - The driver reads the **first framebuffer byte as a mode byte** selecting
    the waveform LUT set (0x00 diff, 0x01/0x02 full-class, 0x10 alt, 0xFF
    border-only, 0x20 full re-init recovery), sends `0x13 + frame + five
    56-byte LUT registers + 0x17 0xA5`, and waits for BUSY (raw LOW = busy,
    HIGH = idle) to return to idle with a ~2.7 s cap. Diff waveforms fit in
    the cap (~0.7-2.4 s); full waveforms take ~4.5 s and **always** blow it
    ("get busy signal timeout", 392 occurrences on this unit — the black-bar
    failure mode: the next update lands while the controller is still busy
    and is dropped).
  - Ink polarity is standard (set bit = dark). The earlier "panel inverts"
    note was an artifact of the dropped updates, confirmed 2026-11-29 by
    dumping fb0 and comparing with glass.
  - The panel state machine is signalled through `/run/screen_state`
    ('0' ok, '1' busy failure) that the kernel driver updates on every
    refresh; the vendor app reads it.
- **Fix:** the driver now has a userspace UC8276 backend
  (`display_backend: "spidev"`, `app/src/panel.rs`) that owns spi3.0 (it
  unbinds fb_uc8276 at start-up, binds spidev) and drives reset/dc/busy
  GPIOs directly, so every submission is gated on the BUSY line: never
  submit while busy, wait assert→release after activation. Diff updates
  replay the vendor's own LUT set verbatim (tables dumped from the live
  kernel); periodic de-ghosting refreshes (`display_full_every`, default
  900 s) replay the vendor's recovery sequence (HW reset + init commands +
  full LUTs), which is the one sequence that reliably clears ghosting.
  Boot always ends on an intentional full paper refresh. The fb0 backend
  remains for bench/emulator use but cannot de-ghost safely (the ~2.7 s
  cap vs ~4.5 s waveform).
  Also `cat /proc/$(pidof emaldo-driver)/maps | grep fb0` + `ls -l /dev/fb0`
  confirms we hold it. Check the kernel module (`modinfo -F filename` of the
  fb driver, or `/sys/class/graphics/fb0/name`) for an fb_ops fsync/deferred_io.
- **Not a data problem:** telemetry/web/MQTT are unaffected; it is display-only.

## 1b. Pixels stay on the panel after a role switch
- **Symptom:** after the driver role drew the screen, the bridge (vendor app
  drawing) shows its own layout with old pixels in the gaps; nothing repaints
  the panel between role changes. E-ink keeps its image without electrical
  refresh, so leftover content stays for hours.
- **Corrections (2026-11-29):** the earlier "NXP mxc_epdc" note was wrong —
  `/proc/kallsyms` has no `mxc_epdc_fb_*` at all; the driver is fbtft
  `fb_uc8276` built in, and it exposes no custom ioctl (every such guess
  is ENOTTY because there is nothing to call). `/dev/mem` **is** readable
  on this kernel (CONFIG_STRICT_DEVMEM unset) — that is how the driver and
  its LUT tables were recovered; see docs/PANEL_UC8276.md.
- **What is fixed in code:** the boot clear now wipes the *whole* mapping,
  and on the spidev backend (`display_backend`, default on the unit) the
  boot clear is a real controller-level full refresh — reset + init + the
  vendor's full waveform LUT set — plus a periodic
  `display_full_every` de-ghosting refresh. Status: FIXED (2026-11-29).

## 1c. CH9344 node numbering and ghost nodes
- **Seen:** after the vendor app re-plugged the CH9344, `/dev/ttyCH9344USB0..7`
  all existed for one 4-port chip. Probing showed `USB0/1/2` answering real
  Modbus (fn 03, valid CRC), `USB4` returning exception 0x80, `USB3/5/6/7`
  silent. The driver had opened the silent set because the profile hard-codes
  `USB0-3` and its "missing" check never fired once both sets existed.
- **Fix:** `HardwareConfig::resolve` maps the profile onto the *present* nodes
  by relative layout whenever a configured node is missing, and no longer
  assumes four. A node whose port does not answer is reported as a failed
  read instead of being trusted because its path exists.
- **Note:** numbering may return to 0-3 after a battery reboot; the mapping is
  positional, so both work.
- **Still open (live, 14:5x):** all eight nodes exist and all eight point at
  the same USB interface (1-1.4:1.0), i.e. this is one chip whose numbering the
  kernel has duplicated, not two devices. External probes read USB0/1/2 fine
  while the *driver's* own probe calls them silent and keeps only USB3 -
  so the driver's first opens leave those ports unusable for its later reads.
  Next step: probe before opening for use (close immediately), and spread the
  probe over all eight nodes and keep the ones that answer. Status: FIX IN
  PROGRESS, driver not yet reading on the live bus.

## 2. Live inverter setpoint writes time out (control not executed)
- **Symptom:** in service mode (`writes_enabled=true`, `mode=optimize`) the
  controller reaches the write step but logs
  `all inverters failed: inv0/1/2 write timeout` and writes nothing.
- **Context:** a standalone `--write-probe` FC16 block write **succeeded** on
  USB3 earlier (0x0FDD 300 → read-back 300 → restore 0), and the block
  *snapshot* read now succeeds. So reads and one-off writes work; the
  continuous service-path write times out.
- **Suspects:** contention between the 3-port poll loop and the write
  (mutex is shared but timing/inter-round-trip), the write-all fan-out, or the
  inverter rejecting a repeated no-op FC16 with the same value.
- **Status:** ROOT CAUSE FOUND + FIXED on the emulator bench (not yet
  re-verified live). The timeout message was misleading: the writes never
  reached the bus.
  - **Cause:** in service mode `hardware.mcu_protocol` and
    `hardware.bus_enabled` are both true. The poll thread took
    `run_mcu()` first, which loops forever on the MCU Bmtp UART and
    therefore never reached the "open inverter ports / attach to `Bus`"
    code. The `Bus` stayed empty, `ensure_snapshot()` failed with
    "bus not connected yet", and once the snapshot existed every FC16 was
    rejected with `bus not connected` (logged as a per-inverter write
    failure). The write fan-out, FC16 framing and the shared mutex were
    never involved.
  - **Fix:** `poll.rs` only gives the poll thread to the MCU when the bus
    is disabled (`mcu_protocol && !bus_enabled`, live next to the vendor
    app). In service mode the MCU is polled once per bus tick with a
    persistent client (`poll_mcu_tick`), so battery SOC still arrives and
    the bus is attached/open for the controller. `mcu_proto` gained
    path/baud accessors and `read_snapshot_strict`, which reports a dead
    port (write/read error) as `Err` so the client is dropped and reopened
    instead of quietly timing out forever. The startup event claiming
    "mcu_protocol overrides bus_enabled" is corrected.
  - **Rollback:** `rollback()` now restores the setpoint block with one
    FC16 per port (FC06 on the block failed live) and verifies every
    register on every attached inverter instead of only the primary port
    (`bus::read_block_all/write_block_at/write_single_at/read_holding_at`).
  - **Bench evidence (3 fakes @9600 + fake MCU, optimize mode):**
    `writes.log` shows `0x0fdd 300 -> written+verified`, each fake logs
    `WRITE multi 0x0fd8 x6 = [3600, 3600, 0, 0, 0, 300]`, and rollback
    restores `[... 3600]` on all three with `written+verified` per
    register. `cargo test --offline`: 73 passed.
  - **Still to do live:** confirm the MCU and the three inverter TTYs are
    genuinely independent on the hardware (different CH9344 ports) before
    enabling both.

### 2b. Follow-up: the live FC16 write still timed out

- **Symptom:** after the fix above the ports open and the snapshot works,
  but on the live unit every service-mode write still failed:
  `{"register":"0x0fdd","value":0,"result":"error: all inverters failed:
  [\"inv0: write timeout\", \"inv1: write timeout\", \"inv2: write
  timeout\"]"}`. A standalone `--write-probe` FC16 on one port works.
- **Root cause (bench-reproduced, ranked):**
  1. **A one-register FC03 is structurally undecodable.** A 1-register
     read request is 7 bytes; the inverter expects 8-byte requests, so it
     swallows the first CRC byte and answers with shifted framing. On the
     bench the read-back of the write returned another register's value
     (`SOC 900` for `0x0FDD`) - exactly the "stale" symptom. The write
     fan-out verified with that single-register read and also asked for
     `0x0FDD` *immediately after* an FC16, so any late/echo byte mixed in
     made it time out. **This is the main cause.**
  2. **Fixed-size reads on a slow slave.** The old reader expected exactly
     `8` bytes and poked byte 1 after the first chunk; a reply that
     arrives late, split, or with a torn tail in front was mistaken for a
     stale answer (`BadLength`/`timeout`). Timeouts also counted the TX
     time, and there was no TX drain or inter-frame gap.
- **Fix:**
  - `modbus.rs`: self-framing reader (CRC-checked frame anywhere in the
    buffer, leading garbage skipped, torn frames completed inside the
    budget, oversized buffers reset), TX drained before the response
    budget starts, inter-frame gap, explicit `Stale` error, and
    `reject_single()`. A one-register FC03 request is now refused for
    **every** caller (the probe reads an aligned 4/6-register block).
  - `bus.rs`: the setpoint fan-out verifies the read-modify-write with
    the **validated 8-byte FC16 echo** (address + count) instead of a
    second, single-register read; per-port block readers and a
    drain-and-retry on `Stale`; the poll read of one port is contiguous.
  - `control.rs`: rollback restores the setpoint block with one FC16 per
    port and confirms the out-of-block registers with their **FC06 echo**
    (which echoes address and value); nothing reads 0x0FD3..0x0FD7
    (write-only) any more.
  - `config.rs`: `[control] inverter_timeout_ms` (default 1500, measured
    from after TX) and `skip_noop_writes` (default true).
- **Bench (3 slow reference fakes, +300-1500 ms per reply, optimize mode,
  override slots = 10 W to guarantee a non-zero setpoint):**
  `0x0fdd 300 -> written+verified` on all three fakes, and rollback
  `{"ok":true,"result":"restored 7 registers"}` with every register
  `written+verified`. `cargo test --offline`: 85 passed.
- **Live step for the lead (one port, one-shot, no service mode):**
  1. Read-only sanity: `emd2-drv --config <cfg> --state-dump` (uses the
     block read) run twice; the setpoint block must be identical and no
     `read ... FAILED`/`stale` events should appear in the events list.
  2. One-shot FC16 on **one** port with a value that really changes:
     `WRITE_PORT=<port> WRITE_FC=16 WRITE_REG=0x0FDD WRITE_HOLD=300`
     (driver not running on that port; the probe reads back, then writes
     back 0 / the original). Expect `{"step":"read_after",... "300"}` and
     no timeout. If it still times out while `--write-probe` with a
     single port succeeded before, capture `strace -e trace=read,write,ioctl
     -f` of that probe to see the exact request/response bytes.

## 2c. The bus-attach probe could never succeed (driver "sees" silent inverters)

- **Symptom (2026-11-29, live):** `emaldo-local-driver` active, vendor app
  stopped, yet the bus never attached: no `/dev/ttyCH9344USB*` held by the
  driver, telemetry events (unseen — see "observability" below) said
  `probe <port>: opened, no Modbus answer`, and `state/writes.log` filled with
  one `error: snapshot failed: bus not connected yet` every 10 s (3101 lines).
  A one-shot `--write-probe` FC16 on one port still worked, proving the
  inverter answers.
- **Root cause:** the ghost-node liveness check added in `953ce63`
  ("reorganize repo") calls `modbus::read_registers(fc03, slave, 0x1012, 1,
  400ms)`. Two independent bugs:
  1. `count=1` is refused by `reject_single()` (the 2b fix: a 7-byte request
     is framed as 8 by the inverter) **before any byte hits the wire** — the
     probe fails deterministically on every port, every pass, forever.
  2. `0x1012` is the MCU's Bmtp *command*, not a HiSolar Modbus register;
     even a correctly framed read of it is expected to fail on RTU.
- **Fix:** probe with the block the controller actually uses: FC03
  `0x0FD8 x6`, `control.inverter_timeout_ms` budget. Any Modbus answer keeps
  the port (an exception answer also proves a slave is present — a ghost
  node never answers at all).
- **Live verification (2026-11-29, vendor app stopped, `--rs485-probe`):**
  | port | device | FC03 0x0FA0 x43 | FC03 0x0FAF x18 | FC04 0x0FAF x18 | FC03 0x0FD8 x6 | FC03 0x0FD3 x14 |
  |---|---|---|---|---|---|---|
  | USB0/USB2/USB3 | HiSolar A/B/C, slave 1 | **answers** | timeout | timeout | **answers** `[0,3600,560,3600,0,0]` | timeout |
  | USB1 | b-sensor, slave 1 | — | — | — | — | — (0x61/0x6D/0x80/0x17 answer) |
  Consequences fixed in the same commit:
  * the poll's telemetry reads move **FC04 → FC03** (the vendor RTU client
    only implements FC03/06/16), and a failed fast block degrades to
    slow-block-only instead of failing the whole cycle;
  * `ensure_snapshot()` snapshots the answering setpoint block `0x0FD8 x6`
    instead of the non-answering `0x0FD3..0x0FE0` span, and no longer
    fabricates 0 for unreadable registers (a fake 0 would make rollback
    WRITE 0 into registers it never touched);
  * live `control.power_scale` set 10 → **1**: the block values (`3600`
    max-power clamp, `560` charge voltage = 56.0 V) confirm the registers
    are plain watts — at scale 10 a 3000 W plan would have written 300.
- **Result:** `serial connected 3 port(s)`, snapshot saved, and
  `writes.log` now shows `0x0fdd ... written+verified` every policy cycle.
  One-shot FC16 write probe (`0x0FDD 300`, held 20 s, restored to the
  pre-test value): `read_after 300`, `read_held 300`, `restore 0`. Battery
  pack currents were unchanged during the hold (≈ −1 A each), consistent
  with 0x0FDD being a *limit* register whose effect appears only when the
  inverter's own balancing wants to move power — the optimizer's charge/
  discharge plan (nonzero setpoints) is the real exercise. The first
  service write was a transient `partial: inv0 read block: timeout` that
  self-corrected the next cycle.
- **Observability:** telemetry events now also go to **stderr**
  (`add_event` prints them), which the unit file appends to
  `/root/emaldo-local/driver-stderr.log` — no web password needed to watch
  probes, attach, and write results.
- **Status:** FIXED, live-verified 2026-11-29. Driver service now runs with
  the bus attached and writes enabled; `mcu_protocol` set back to false on
  live (the MCU link is silent on this unit; it was logging a
  connect/timeout pair every 3 s).

## 2d. Setpoint register: 0x0FDD caps, 0x0FD8 commands (the optimizer now actually steers)

- **Symptom (2026-11-29, live):** with the bus attached and writes
  `written+verified`, policy `mode=charge` (setpoint +3000 W →
  `0x0FDD=3000`) left pack currents at ≈ −1 A: **the battery never
  charged**. `0x0FDD` (`SetBatteryMaximumPower`) is a *limit*; the flow is
  still the inverter's decision.
- **Finding (binary + live):** the vendor's Go binary (`/root/bin/app`,
  symbols in pclntab) exposes the real control surface:
  `SetMaximumPower(0x0FD8)`, `SetMPPTMaximumPower(0x0FD9)`,
  `SetBatteryMaximumPower(0x0FDD)` — and `BatchSetPowers` writes the block
  **FC16 0x0FD8..0x0FDD**. Live `FC03 0x0FD8 x16` on slave 1 answers
  `[0, 3600, 560, 3600, 0, 3000, 0, 10003, 1, 0,0,0,0,0,0, 1000]`
  (max_power, mppt_max, charge_V 56.0 V, …, 0x0FDD, …).
- **Verified mechanics:**
  * FC06 writes to the 0x0FD8 block are rejected (timeout) — as before.
  * Single FC16 `0x0FD8=3000` times out; **FC16 block writes starting at
    0x0FD8 are accepted** (x6 and x16 both work).
  * `0x0FD8` is **signed watts: + = charge, − = discharge**. Live, one
    inverter port: `+3000` → pack currents flipped −1 A → **+10…+12 A**;
    `−1500` → −6…−8 A; both restored exactly after the hold.
  * The write's FC16 echo is the ack, but the register **applies with a
    delay**: `read_after` (+250 ms) can still show the old value; the new
    value appears at `read_held`. The driver treats the echo as verified
    and its block read-modify-write re-confirms every cycle.
  * The three inverter ports are **phases of one M3P3 system with one
    battery bank**: a write on one port moves all three packs.
- **Fix:** `RegisterActuator` now drives `hs_control::MAX_POWER`
  (0x0FD8) instead of `BAT_MAX_POWER` (0x0FDD). **Correction
  (2026-11-29 evening):** the claim that 0x0FDD=0 "means no extra cap"
  was wrong — 0x0FDD=0 hard-blocks charging (the earlier successful
  +3000 writes worked only because old builds had left 0x0FDD=3000; the
  factory value on this unit is 0). `bus::write_setpoint_all` and the
  single-port RMW in `control.rs` now raise 0x0FDD to the positive
  setpoint inside the same FC16 block (live: FD8=1500 & FDD=3000 →
  +25.3 A / 1.36 kW; FD8=1500 with FDD=0 → nothing).
- **Live end-to-end (driver service, policy mode → 0x0FD8):**
  `mode=charge` → write `0x0fd8=3000 written+verified` → pack currents
  **+44/+47/+57 A ≈ +3 kW charging** (from grid).
  `mode=discharge` → write `0x0fd8=-3000` → currents reverse
  (−9…−16 A observed): discharge settles at ≈ house load because
  **grid export is disabled** in the inverter — the setpoint is honored
  as a target, the physics caps delivery at load. `mode=optimize` →
  writes 0 in this slot (`optimize: soc=57% floor=28% …, 57 slots`) and
  currents return to idle.
- **Traps hit along the way (fixed):**
  * `--write-probe`'s `WRITE_REG` parsed decimal only — `0x0fd8` silently
    fell back to the 0x0FDD default. Now `--rs485-read` accepts 0x hex,
    and a new **`--rs485-read "[fc:]addr:count,..."`** mode reads
    arbitrary blocks for region mapping.
  * `WRITE_FC=16` generalized: the block RMW targets any register in
    `0x0FD8..0x0FE7` (x16 span), with read retries — the inverter
    intermittently times out a 16-register read that follows another
    request (the retry recovered every time).
  * `--write-probe` gained `WRITE_BLOCK="0x0fdd:3000[,reg:val...]"`: one
    FC16 touching several registers (needed because FD8+FDD must change
    together), with the whole pre-snapshot span restored afterwards.
    `WRITE_REG` now accepts `0x` hex (decimal-only parsing silently
    fell back to 0x0FDD in early probes).
  * `vendor_app_running()` used `pgrep -f /root/bin/app`, which matches
    any process whose *command line* merely mentions the path — probe
    invocations and auto-restarting system scripts flipped the role
    decision at random. Now it compares `/proc/<pid>/exe` to
    `/root/bin/app` exactly.
  * The vendor watchdog (`monitor-dog`) can bring the vendor app back;
    confirm the app is really dead (exe match) before bus-exclusive
    probe work.
  * A raw MQTT subscriber against the HA broker is refused (even
    anonymous, and with the driver's own credentials over plain TCP) —
    live observation on the device uses `--can-poll`/`--can-probe`,
    which coexist with the running service on SocketCAN.
- **Status:** FIXED, live-verified 2026-11-29 — decision (optimizer) →
  write (0x0FD8, FC16 block, all phases) → physics (±3 kW observed at the
  packs) works end to end.

## 3. PV power reads 0 / not parsed from inverter (daytime load understated)
- The provisional inverter register map is off by default (`map_unvalidated`),
  so live PV power comes from the inverter block only when enabled. Grid comes
  from the b-sensor, battery from CAN, so overnight the derived load
  (`PV + grid − battery_charge`) is accurate; **during PV production the
  derived load understates** until PV is parsed from the inverter blocks
  (0x0FA0×43). See `REGISTERS.md`.
- The Open-Meteo forecast (`driver/src/solar.rs`) is planner input only, not a
  live power reading, so it does not close this gap.
- **Status:** OPEN (mapping validation pending).

## Notes
- Load is derived when no direct reading exists: `load = PV + grid(net) -
  battery(+charge)` (`telemetry::derive_load`), recomputed on every CAN/grid
  update so it never uses a stale battery value.