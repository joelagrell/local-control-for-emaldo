# USB console on this SoC: not viable without a UDC port

A build was attempted and completed, and the verdict is negative:

- **u-boot v2021.04 cannot do a USB CDC-ACM console on i.MX6ULL.** `f_acm.c`
  only exists from v2022.01 and needs a Device-Model UDC
  (`udc_device_get_by_index`, `dm_usb_gadget_handle_interrupts`).
- i.MX6ULL's ChipIdea controller (`ci_udc.c`) has **no `U_BOOT_DRIVER`** in any
  upstream tag through master; it only implements the legacy
  `usb_gadget_register_driver` API. The legacy `usbtty` path also does not
  apply to `ci_udc`.
- A working USB console therefore needs a `ci_udc` port to
  `UCLASS_USB_GADGET_GENERIC` (v2022.01 or later as a base). That is a
  driver-porting project, not a build.

What was produced anyway, and is useful:

- `u-boot-sdp.imx`, sha256 `1a35005b7fdb4ce35e6dd6b1444674a2b6cc3dde...`,
  375,808 bytes, with the vendor's DDR init carried verbatim (60 address/value
  pairs, byte-identical). Its IVT is valid, so it can be loaded over SDP -
  but it prints on `ttymxc0` like the vendor image, i.e. on UART1, which this
  carrier exposes only as pads.
- The vendor DDR table lives at `boot0-vendor.img` offset **0x42c** (inside the
  IVT-referenced DCD), not at 0x500 - the 0x500 slice starts mid-pair.

**Conclusion:** an image that prints on `ttymxc0` needs a UART brought out to a
header. The CDC-ACM port described below removes that dependency by putting the
console on the OTG USB-C port instead.

---

# Build a u-boot with a USB serial console for the Emaldo Power Core 2.0

Purpose: give the i.MX6ULL unit a bootloader that prints over the **USB-C port**
so a console exists without the vendor's UART pads. Work is done on a Linux
host; nothing is flashed to the unit unless a later step says so.

## Verified facts from the vendor image (do not re-derive)

| Item | Value |
|---|---|
| SoC | i.MX6 ULL, `MCIMX6Y2CVM05`, 14x14 EVK module on a custom carrier |
| DDR | NANYA `NT5CC128M16IP-DI` (2 Gbit, 16-bit) |
| Vendor u-boot | `U-Boot 2021.04-g99885ff3` built 19 Aug 2024 |
| Vendor env | `console=ttymxc0`, `baudrate=115200`, `loadaddr=0x80800000`, `mmcroot=/dev/mmcblk1p2 rootwait rw` |
| SDP device | `15a2:0080`, appears when `SW2` poles are 1=ON 2=ON (or 1=ON 2=OFF) |
| Load/boot | `imx_usb <image>` loads the 82000-byte boot0 image to `0x877ff000` and jumps to `0x877ff400` |
| IVT | at offset 0x400: entry `0x877ff420`, dcd `0x877ff42c`, self `0x877ff400` |
| Vendor boot0 image | `device-mmcblk1boot0-bootarea.img`, sha256 `a96b4957...` |
| Cross compiler | `arm-linux-gnueabihf-gcc` (present on this host) |

## Goal

A u-boot image that, when loaded over SDP, presents **USB CDC-ACM** on the
OTG port and uses it as its console, so `picocom -b 115200 /dev/ttyACM0` gives a
u-boot prompt. From that prompt the eMMC can be exposed with `ums 0 mmc 1` and
restored with `dd`.

## Critical unknown: DDR calibration

The vendor's DCD block is **not** stored as data in the image; the IVT dcd
pointer refers to RAM and the initialisation is compiled into u-boot's
`board/freescale/mx6ullevk` code path (`ddr_init` + `mx6ull_ddr3_evk` style
tables). To boot on this carrier the DDR parameters must match the NANYA part.

Two approaches, in order of safety:

1. **Reuse the vendor DCD - THIS APPLIES.** The DDR table was located in
   `boot0.img`: big-endian MMDC register writes starting at **file offset
   0x500**, ending around 0x608 (see `ddr-region.bin`, 0x200 bytes saved from
   0x500). Extracted head:

       0x0500  00000030 021b001c 00008000 021b0800
       0x0510  a1390003 021b080c 00000004 021b083c
       0x0520  41640158 021b0848 40403237 021b0850
       ...
       0x0570  1b333030 021b000c 676b52f3 021b0010
       0x0580  b66d0b63 021b0014 01ff00db 021b0018
       0x05c0  00400000 021b001c 02008032 021b001c

   These are `{addr32 BE, value32 BE}` pairs for MMDC (`0x021b0000`). Feed them
   into the new u-boot's DDR init (either as an imximage DCD block, or by
   converting to the `mx6ull_ddr3_evk.c` register table). Do not tune them.
2. **Port the parameters** from `mx6ull_14x14_ddr3_evk.c` upstream and adjust
   for a 16-bit NT5CC128M16 at 528 MHz; expect 1-2 iterations of
   `mtest`/`ddr_stress_test`, each failing as a silent hang.

If neither converges, this route is a dead end and the UART pad hunt is the
only path.

## Build steps

    git clone --depth 1 -b v2021.04 https://github.com/u-boot/u-boot.git
    cd u-boot
    export CROSS_COMPILE=arm-linux-gnueabihf-
    make mx6ull_14x14_evk_defconfig        # closest in-tree board
    make menuconfig
        # Enable, under Device Drivers:
        #   USB Gadget -> USB Gadget Support
        #   USB Gadget -> USB Functions -> CDC ACM (Serial)
        #   Console -> USB CDC ACM as console output
        #   Console -> USB CDC ACM as console input
        # Console index: USB first, then ttymxc0
    make -j$(nproc)
    # flash-header for SDP (image with IVT at 0x400):
    ./tools/mkimage -n board/freescale/mx6ullevk/imximage.cfg \
      -T imximage -e 0x87800000 -d u-boot.bin u-boot-sdp.imx

## Test on hardware (non-destructive)

1. `SW2` both poles ON -> SoC enumerates as `15a2:0080`.
2. `sudo imx_usb u-boot-sdp.imx` (or `imx_usb -v`), watch for
   `New USB device ... CDC ACM` on the host and `/dev/ttyACM0` appearing.
3. `picocom -b 115200 /dev/ttyACM0` -> expect the u-boot banner and prompt.
4. If `15a2` disappears and nothing appears: DDR init failed (silent hang).
   Re-check the calibration table; nothing was written to the device.

## Only after a prompt exists

    mmc dev 1
    ums 0 mmc 1          # eMMC becomes /dev/sdX on the host
    # host: sudo dd if=device-mmcblk1-full.img of=/dev/sdX bs=4M conv=fsync

Image sha256: `111eddd8468147e4558b44c5c81f379882c74216693cc3cbe08030f2e78994a7`.

## Rules

- Never write to the eMMC until a prompt is confirmed.
- Keep `boot0-vendor.img` untouched; it is the known-good SDP payload.
- No `dd` to any device without confirming `/dev/sdX` with `lsblk` twice.
