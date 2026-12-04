# The SDP/UMS starter for the Emaldo Power Core

The board is an i.MX6ULL that boots from the eMMC. When the eMMC cannot boot —
or `/etc` has been wiped by a factory reset and networking no longer comes up —
the unit can still be started from a USB host over the SoC's **Serial Download
Protocol**, which needs no SSH and no working rootfs.

This directory holds everything required to rebuild that starter. The 214 MB
U-Boot tree itself is not tracked; `build.sh` recreates it from upstream.

## What is here

| File | Origin |
|---|---|
| `0001-imx6ull-cdc-acm-console.patch` | the only local change, on `v2024.01` (`eeba2815`): USB CDC-ACM console through the DM ChipIdea UDC. Serial console over the USB-C port without a UART pad. |
| `2021.04-vendordcd_defconfig`, `-ums_defconfig` | 2021.04 EVK build with the *vendor* DDR calibration table - the one that matches this board's single 256 MiB DDR part |
| `2021.04-vendordcd.config`, `2021.04-upstreamdcd.config` | full `.config` of each build, for diffing |
| `2024.01-ums.config`, `2024.01-ums_defconfig` | the 2024.01 variant |
| `hashes.txt` | sha256 of every image that was built, so a rebuild can be checked |
| `ddr-region.bin` | 0x200-byte raw dump of the vendor image's DDR region (file offset 0x500): `{addr32 BE, value32 BE}` MMDC pairs at `0x021b0000` — the source data the *vendordcd* builds carry verbatim |

## Build

    ./build.sh 2021.04-vendordcd     # the one that works on this board
    ./build.sh 2024.01-ums           # 2024.01 + the CDC-ACM console

Cross toolchain: `gcc-arm-linux-gnueabihf`. The **2021.04** host tools need
32-bit multilib (`gcc-multilib`, `lib32z1-dev`) or they fail to link. The
**2024.01** tools build against the host OpenSSL; the local patch carries an
OpenSSL 4 ENGINE-stub fix so they link on a modern host (`rsa-sign.c` no longer
needs the ENGINE API that OpenSSL ≥ 3 removed).

The build pins `SOURCE_DATE_EPOCH` / `KBUILD_BUILD_TIMESTAMP` so a rebuild is
byte-for-byte reproducible; `hashes.txt` records the resulting sha256 (plus the
older, timestamped image hash for reference). The 2024.01-ums image is also
checked into the takeover tutorial as `docs/takeover/images/u-boot-2024.01-ums.imx`.

## Why the vendor DCD matters

The board's DDR is a single 256 MiB part: 8 banks, 14 row bits, 16-bit bus.
The upstream EVK DDR table describes a different part (512 MiB, different
geometry), so an EVK-configured image hangs in `imx_usb` before U-Boot prints
anything. The vendor DCD is the correct table; `hashes.txt` and
`docs/RECOVERY_HARDWARE.md` record the byte-level difference (two MMDC words).

## Use

    lsusb | grep -i freescale              # expect 15a2:0080 while in SDP
    imx_usb u-boot-2021.04-vendordcd.imx   # loads it into RAM and starts it

The board then exposes the eMMC as a UMS block device; mount it on a Linux host
and restore. The U-Boot console over the same USB-C port is on
`/dev/ttyACM0` at 115200.

## Not here

The full U-Boot git tree and its 214 MB build output. Everything is
reproducible with `build.sh`; the sha256 list proves the result. (The ready-to-use
2024.01-ums image is shipped for end users in the takeover tutorial at
`docs/takeover/images/u-boot-2024.01-ums.imx`, not here.)
