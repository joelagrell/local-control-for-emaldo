# The e-ink panel: SE0420NQN23 / UC8276 on spi3.0

Reverse-engineering record from 2026-11-29, all facts confirmed live on the
unit unless marked otherwise. Method: kernel text/data dumps through
`/dev/mem` (CONFIG_STRICT_DEVMEM unset on this 5.4.70 vendor kernel),
`/proc/kallsyms`, Capstone disassembly of the built-in driver, the vendor
dtb from the boot FAT partition, fbtft sysfs debug hex captures, and GPIO
polling. This is the ground truth behind `app/src/panel.rs`.

## Hardware / devicetree

- Panel: Pervasive Displays 4.2" 400x300 1 bpp, driver IC UltraChip
  **UC8276**. Framebuffer geometry: 400x300, stride 50, 15000 bytes
  (fb0 advertises 15001 with a padding byte).
- DT node `uc_8276@0` on spi3.0: `compatible = "UltraChip,uc8276"`,
  `spi-max-frequency = <0x989680>` (10 MHz, mode 0 — no spi-cpol/cpha),
  `buswidth = <8>`, `bpp = <1>`, `txbuflen = <0x3a98>` (15000).
- Control pins (DT phandles resolved; all flags 0, no active-low
  inversion at the gpiod layer):
  - `reset-gpios` → **gpio-30** (RES, active low; idle HIGH)
  - `dc-gpios` → **gpio-46** (data/command sideband pin, not a clocked bit)
  - `rd-gpios` → **gpio-31** (the BUSY line — see polarity below)
- Kernel driver: built-in vendor variant of notro's fbtft, `fb_uc8276`
  (`fbtft_update_display` @ 0x809044f4, `write_vmem` @ 0x80905f0c,
  `reset` @ 0x80905ea8 in the dump taken this date).
- Ink polarity on the **controller's RAM plane** (the `0x13` payload):
  a **cleared bit is dark, a set bit is white** — an all-zero frame driven
  through a full refresh produced a black field, an all-0xFF frame clean
  white paper (verified live 2026-11-29). The earlier fb0-era note "set
  bit = dark" was an artifact of desynced (dropped) updates and is
  retracted; `app/src/panel.rs` + the spidev renderer use the corrected
  plane encoding.

## BUSY line polarity (this is where the vendor docs/code mislead)

Raw levels on gpio-31:

- **LOW = busy** (controller processing: RAM write phase and waveform).
- **HIGH = idle**, and also the level while the controller sits in reset or
  shortly after a hardware reset.

Evidence: after the vendor recovery sequence the line idles HIGH; during
waveforms sampled by 50-100 ms polling it drops LOW for the waveform
duration (diff ~0.7 s, full-class ~4.5 s); a hardware reset pulse drives it
LOW while RES is held. `fb_uc8276`'s post-activation loop waits for the
line to return HIGH with a ~2.7 s cap before logging
`Hardware exception, get busy signal timeout (>2s), screen refresh failed`
(the ">2s" text is stale; the measured cap is ~2.7 s).

## fb_uc8276 (the /dev/fb0 path)

- Trigger: **fb_deferred_io page faults** on the mmap + a delayed worker
  (`fps=1` → ~1 s after the write). fsync/msync on the fd/mapping are not
  the trigger and do not change behavior; every dirty-page flush runs a
  whole update regardless of how little changed.
- `write_vmem(par, offset, len)` reads **fb[0] as a mode byte** selecting
  the waveform set for the whole update:
  - `0x00`: diff — `0x13 + frame bytes [1..15000] + LUT set "diff" + 0x17 0xA5`
  - `0x01`/`0x02`: full-class (longer-range LUT set), same stream shape
  - `0x10`: alternate LUT set (registers partially shorter, 42-byte writes)
  - `0xFF`: border only — `0x07 + 0xA5`
  - `0x20`: **recovery**: HW reset, then the init commands below, then the
    `0x01`-style stream. This is the sequence that reliably clears a wedged
    or ghosted panel; our full refresh reproduces it.
- Quirk: the frame payload for 0x13 **skips byte 0** (14950 bytes sent);
  byte 0's pixels are stale as a result. Our backend sends all 15000.
- LUT programming: five register writes — `0x20, 0x21, 0x24, 0x22, 0x23` —
  each **56 bytes**, from static tables in kernel `.data`.
- After activation (`0x17 0xA5`) it waits BUSY→HIGH (~2.7 s cap) and never
  waits past the cap. Full waveforms (~4.5 s) always exceed it: the update
  "fails", the panel keeps driving, and the next update (defio fires ~1 s
  after any write) lands while BUSY is LOW and is ignored → glass vs
  framebuffer desync = the black-bar failure mode. The vendor app's log
  shows 392 such timeouts over this unit's life.
- `/run/screen_state`: the driver reads one byte at update start and writes
  back `'0'` (success) or `'1'` (busy timeout). The vendor Go app polls it
  to decide whether a refresh happened. Our userspace driver maintains the
  same file for compatibility.

## Init commands (the 0x20 recovery sequence, exact)

HW reset (RES low pulse ≥10 ms), then:

| cmd | data |
|-----|------|
| 0x00 | 3F CA |
| 0x01 | 03 10 3F 3F 03 |
| 0x06 | E7 E7 3D |
| 0x60 | 22 |
| 0x82 | 00 |
| 0x30 | 09 |
| 0x50 | 17 |
| 0xE3 | 88 |
| 0x61 | 01 90 01 2C (400 x 300) |

A hardware reset without re-sending these commands leaves the controller
un-initialized: subsequent plain diff updates then never assert BUSY (the
panel does nothing). Recovery must be reset + these commands (the vendor's
0x20 mode, and `Panel::update`'s busy-timeout path, both do exactly this).

## Waveform LUT tables

Dumped from the live kernel `.data` at 0x8126a000 (20 table pointers).
Entries are packed at irregular strides (0x2c/0x38) while every write
sends 56 bytes, so each 56-byte payload verbatim includes the head of the
following entry — reproduce the byte ranges, not "logical" tables.
`app/src/panel.rs` embeds both sets verbatim (generated from the dump;
tests assert the captured lead/trail patterns):

- diff set (used for mode 0x00): pointers 0x8126a008, 0x040, 0x06c, 0x098,
  0x0d0 → registers 0x20, 0x21, 0x24, 0x22, 0x23; leads `01 16 02`,
  `01 16 82`, `01 16 02`, `01 96 02`, `01 56 02`.
- full set (mode 0x01): 0x8126a208, 0x240, 0x26c, 0x298, 0x2d0; leads
  `01 14 02`, `01 14 82`, `01 54 42`, `01 94 82`, `01 54 42`.
- The 0x10 set uses partly 42-byte payloads (visible in the wire capture);
  our backend does not use that set.

Waveform durations measured on the idle→busy→idle edges: diff ≈ 0.7 s
(paper→paper), real content diffs ≈ 1-2.4 s, full-class ≈ 4.5 s.

## The vendor-patched spidev (two traps)

`spidev` is available on the bus, but this kernel's copy is patched:

1. **`SPI_IOC_WR_MODE` / `SPI_IOC_RD_MODE` are gone.** The ioctl switch in
   `spidev_ioctl` (0x806f0ff8) has no request-nr-0 cases; unknown requests
   return `ENOIOCTLCMD` → VFS turns it into **EINVAL**. Do not set mode or
   max-speed via ioctl; the DT line setup (mode 0, 10 MHz) is already what
   the device uses — the same setting `fb_uc8276` ran with.
2. **Writes are capped at 420 bytes** (`spidev_write` @ 0x806f0bdc checks a
   global `0x1a4` @ 0x8123fb6c, returns **EMSGSIZE**). The 15000-byte RAM
   payload must be chunked; because DC is a sideband GPIO, CS gaps between
   chunks are invisible to the controller (each byte is interpreted against
   the DC pin level anyway). `app/src/panel.rs` chunks at 420.

## Userspace backend (`app/src/panel.rs`, `display_backend: "spidev"`)

- Bring-up is idempotent: `driver_override=spidev`, unbind `fb_uc8276`,
  bind `spidev`, export gpios 30/46/31. Requires root; `/dev/fb0`
  disappears while it runs — the bridge role must stay on the fb backend
  (the vendor app needs fb0).
- Every update: wait BUSY→HIGH (idle) before submitting; after
  `0x17 0xA5` wait for BUSY LOW (acknowledged) then HIGH (waveform done),
  with generous caps (600 ms / 8 s) — no artificial 2.7 s cliff.
- A busy-at-submission condition recovers with the vendor's own move:
  reset + init commands + this update forced through the full stream.
- `display_full_every` (default 900 s, 0=off) schedules the periodic
  de-ghosting full refresh; the fb backend ignores it (and logs why — the
  ~4.5 s waveform cannot be driven safely through a 2.7 s-capped driver).
- `emaldo-local panel-probe` is a standalone diagnostic: it opens the panel
  (service stopped) and logs every BUSY transition while running a full
  and two diff updates.
