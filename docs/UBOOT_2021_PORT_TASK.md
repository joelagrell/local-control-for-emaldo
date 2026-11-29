# Task: get a USB console running on the Power Core 2.0 (i.MX6ULL)

## Situation

The unit's UART console (`ttymxc0`, 115200) is not broken out on any reachable
pad. Its network stack is broken. Flashing needs a shell. The only viable route
is a u-boot that prints over the USB-C OTG port.

## What is already known (all verified on hardware)

| Item | Value |
|---|---|
| SoC module | `IMX6ULL-V1.2 202`, SoC `MCIMX6Y2CVM05`, DDR `NT5CC128M16IP-DI` |
| Carrier | `PCLAB/V1.1` with an STM32; the eMMC is on the SoM (not reachable) |
| Vendor u-boot | `U-Boot 2021.04-g99885ff3`, **`Board: MX6ULL 14x14 EVK`**, Linaro GCC 6.5, NXP fork |
| Vendor env | `console=ttymxc0`, `baudrate=115200`, `loadaddr=0x80800000` |
| SDP | `15a2:0080` appears with `SW2` poles both ON; `imx_usb <image>` loads at `0x877ff000` |
| Vendor image | `~/emaldo-recovery/boot0-vendor.img` (4 MiB, boot_data size 532480) |
| IVT/DCD in all images | self `0x877ff400`, dcd `0x877ff42c`, entry `0x87800000`, identical headers |
| Vendor DDR writes | 36 MMDC pairs at file offset 0x504 upward, big-endian `addr,value` |
| Stock v2024.01 EVK build | `~/emaldo-recovery/uboot-port/build-stock/u-boot-dtb.imx` |
| ci_udc port build | `~/emaldo-recovery/uboot-port/u-boot-sdp.imx` (461824 B) |

## Measured outcome

On a **clean ROM** (power cycle before every load, one image per session):

| image | transfer | after jump |
|---|---|---|
| vendor boot0 | ok | leaves SDP (runs) |
| stock v2024.01 EVK | ok | **stays in SDP** (does not run) |
| ci_udc port build | ok | stays in SDP |

So no upstream u-boot newer than the vendor's survives, and the ci_udc port was
never exercised. After a failed jump the ROM must be power-cycled or every
transfer fails with `do_command err=-7`.

## The task

Make a u-boot that runs on this board **and** prints over USB. Two directions;
pick based on evidence, and say why:

1. **Vendor-base route (preferred):** the vendor image is a stock NXP EVK build
   of 2021.04. Determine why a v2024.01 EVK build of the same board config dies.
   Prime suspects: DDR init differing from the vendor's (compare the DCD *and*
   the `mx6ull_ddr3_evk.c` / `ddr3_evk` tables in both trees), or
   `CONFIG_SYS_TEXT_BASE`/memory map. Diff the two builds at source level where
   possible, and test hypotheses by rebuilding with the vendor's exact values.
2. Then enable the USB CDC-ACM console path on whichever base works. In
   2021.04 that branch does not exist, so either backport the v2022.01+
   `USB_FUNCTION_ACM` + DM UDC stack, or port `ci_udc` to the DM API (the
   previous attempt is in `~/emaldo-recovery/uboot-port/` with a build report).

## Hard constraints

- Never run `imx_usb` or touch hardware; the operator loads images.
- Never write to a block device.
- Do not claim success without a hardware run; state exactly what is unverified.
- If the source-level answer cannot be found, say so and give the smallest next
  experiment the operator can run (a specific image + what to observe).

## Acceptance

A build whose static properties check out (IVT, DDR table matching the vendor,
symbols present) **and** a short ordered list of images for the operator to try,
each with the observation that distinguishes success from failure.
