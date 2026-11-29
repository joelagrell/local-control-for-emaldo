# Port task: USB CDC-ACM console for the i.MX6ULL Emaldo unit

Goal: a u-boot image that, once loaded over SDP (`imx_usb`), exposes a
**USB CDC-ACM** port on the unit's USB-C connector and uses it as its console.
That turns `/dev/ttyACM0` into a u-boot prompt, from which `ums 0 mmc 1`
exposes the eMMC and the known-good image can be written.

## Verified inputs (do not re-derive)

| Item | Value |
|---|---|
| SoC | i.MX6 ULL, `MCIMX6Y2CVM05` |
| DDR | NANYA `NT5CC128M16IP-DI`, 16 bit |
| Vendor u-boot | `U-Boot 2021.04-g99885ff3`, built 2024-08-19 |
| Vendor env | `console=ttymxc0`, `baudrate=115200`, `loadaddr=0x80800000`, `mmcroot=/dev/mmcblk1p2 rootwait rw` |
| Vendor DDR DCD | `boot0-vendor.img` offset **0x42c**, 60 addr/value pairs, big-endian MMDC writes |
| SDP | `15a2:0080`; load address `0x877ff000`, jump `0x877ff400` |
| Existing build | `u-boot-sdp.imx` (375808 B) boots over SDP but prints on `ttymxc0` |

## Why a port is needed

- `f_acm.c` (USB function ACM) exists from u-boot v2022.01 and requires the
  Device-Model UDC API: `udc_device_get_by_index()`,
  `dm_usb_gadget_handle_interrupts()`.
- `drivers/usb/gadget/ci_udc.c` (the i.MX ChipIdea controller used by
  i.MX6ULL) has **no `U_BOOT_DRIVER`** in any upstream tag through master; it
  only implements the legacy `usb_gadget_register_driver()` API.
- So no u-boot version, new or old, can bind `f_acm` to this controller.

## Work items

1. Base tree: u-boot v2022.01 or later (v2024.01 if `f_acm` is stable there).
   Board: `mx6ull_14x14_evk` as the closest in-tree configuration; keep the
   vendor DDR table (convert `docs/ddr-region.bin` pairs into an imximage DCD
   block, as the previous build did) instead of upstream defaults.
2. Port `ci_udc.c` to `UCLASS_USB_GADGET_GENERIC`:
   - add `struct udevice_id` + `U_BOOT_DRIVER` entry,
   - implement `udc_probe`/`udc_ep_enable`/`udc_ep_disable`/`udc_submit_urb`
     wrappers over the existing queue-head code,
   - wire the interrupt (`dm_usb_gadget_handle_interrupts`).
3. Board glue: USB OTG mode select on the carrier (device mode, VBUS detect
   may be absent on this board - if so, force device mode in the board file).
4. Config: `CONFIG_USB_GADGET_DOWNLOAD`, `CONFIG_USB_FUNCTION_ACM`,
   `CONFIG_CONSOLE_USB` (or the equivalent console choice),
   `CONFIG_SYS_CONSOLE_IS_IN_ENV` off.
5. Produce `u-boot-sdp.imx` with the IVT at offset 0 (as the previous build)
   and document the exact `mkimage` command.

## Test procedure (operator, on hardware)

1. `SW2` poles both ON -> `15a2:0080` appears.
2. `sudo imx_usb u-boot-sdp.imx`
3. Expect the SoC to disconnect from SDP and a **new `/dev/ttyACM0`** to appear.
4. `picocom -b 115200 /dev/ttyACM0` -> u-boot banner and prompt.
5. If `15a2` disappears and no ACM device appears: the port failed; the unit is
   untouched (nothing was written).

## Acceptance

- `u-boot-sdp.imx` builds reproducibly with a recorded commit and config diff.
- `BUILD_REPORT.md` states precisely which of the five work items are complete,
  what compiles, and what could only be verified on hardware.
- No claim of "works" without a hardware run; state the unverified parts.

## Hard limits

- Do not run `imx_usb`, SDP, or anything touching the device; that is the
  operator's step.
- Do not write to any block device anywhere.
- The unit is a live battery; all hardware interaction is manual and outside
  this task.

## Build result

`~/emaldo-recovery/uboot-port/u-boot-sdp.imx`, 461824 B, sha256
`bc17ce365e4ef9a5a22b78e1baa583b148176b03f2ef56d3046232397a4d1e2d`
*u-boot v2024.01 + port commit `eeba2815`*.

Implemented: ci_udc as a DM UDC driver (`UCLASS_USB_GADGET_GENERIC`, probe via
`usb_setup_ehci_gadget()` + `usb_add_gadget_udc()`, IRQ wired, legacy path kept
under `!DM_USB_GADGET`); f_acm UDC probe ordering; g_dnl function switching so
`ums` can take the port from the console; board DTS forcing `usbotg1`
`dr_mode="peripheral"`; new `mx6ull_14x14_evk_acm_defconfig` with
`CONFIG_CONSOLE_USB`.

Statically verified on the host: IVT at offset 0 (`d1 00 20 40`), entry
`0x87800000`, self `0x877ff400`, DCD at `0x2c` with **60 pairs byte-identical to
the vendor's** (re-checked independently here), DTB `dr_mode=peripheral`, ci_udc
and ACM/UMS symbols present.

Unverified (needs hardware): SDP re-enumeration, OTG device-mode PHY/clock
bring-up on this carrier, `/dev/ttyACM0`, the banner, and the `ums` hand-over.
Known limitation: once `ums` takes the port the ACM console does not return;
power-cycle after writing.

### Test (operator)
1. `SW2` poles both ON -> `15a2:0080`
2. `sudo imx_usb ~/emaldo-recovery/uboot-port/u-boot-sdp.imx`
3. Expect a new `/dev/ttyACM0`; `picocom -b 115200 /dev/ttyACM0`
4. Nothing written to the unit unless `ums`/`dd` is run afterwards.

## Hardware result: the image does not run

Loaded over SDP with `SW2` both ON:

    imx_usb u-boot-sdp.imx -> loaded 461824 B to 877ff400, "jumping to 0x877ff400"
    then: 15a2:0080 STILL PRESENT, no /dev/ttyACM0

The SoC stayed in ROM/SDP, so the image never took over USB. With the vendor
`boot0.img` the same procedure makes `15a2` disappear, which is the signature of
a successful jump.

Cause (measured, not guessed): the vendor DCD block declares `len = 59456`,
i.e. a 59448-byte body, of which **only 34 pairs are MMDC register writes**
(272 bytes). The other ~59 KB is data/code the vendor's DDR bring-up depends on.
Both built images carried only 60 pairs (~480 bytes) and therefore cannot
initialise this carrier's DDR - the SoC halts before u-boot starts.

**Correction to the cause above.** The DCD is NOT the problem: both images carry
a byte-identical DCD header (`d2 01 e8 40 cc 01 e4 04 02 0c 40 68 ...`) and the
same IVT self-pointer `0x877ff400`. The "missing 0x021b5bf8 pair" was MMDC code,
not a register write - the earlier pair-count comparison read an instruction
stream as data.

What is actually observed:
- ported image: `imx_usb` reports "succeeding ... jumping", then `15a2:0080`
  stays present and no ACM appears.
- a later reload of the **vendor** image then also failed with
  `do_command err=-7`, so the SoC was left in a half-initialised ROM state by
  the failed jump. That is a ROM-state artefact, not a property of either image.

So the ported u-boot is either crashing before it configures USB, or the
device-mode bring-up on this carrier does not work. Neither can be seen from
the host. Next steps if pursued: (a) power-cycle to get a clean ROM and confirm
the vendor image still loads (proves the chain), (b) then retest the ported
image and, if it still stays in SDP, bisect with a stock v2024.01 EVK image
(no ci_udc port) to see whether *any* newer u-boot survives on this board.

Nothing was written to the unit in this test; the load is RAM-only.

## Test protocol (mandatory): power-cycle between images

Observed twice: after a failed jump the SoC stays in a half-initialised ROM and
every further `imx_usb` transfer fails with `do_command err=-7`. That makes the
next result meaningless.

Therefore, for each image under test:

1. Power off (switch by `USB1`), wait 3 s, power on, `SW2` both ON.
2. Confirm `15a2:0080` is present.
3. Load the image with `imx_usb -v`.
4. Record: transfer OK/err, then whether `15a2` disappears.
5. Power-cycle again before testing the *next* image, whatever the outcome.

Never compare two images in one ROM session.

## Bisect result (clean ROM sessions, one image each)

| Image | Transfer | After jump |
|---|---|---|
| vendor `boot0-vendor.img` | succeeds | **leaves SDP**, u-boot runs |
| porter `u-boot-sdp.imx` (ci_udc) | succeeds | stays in SDP |
| **stock `v2024.01` `u-boot-dtb.imx`** | succeeds | **stays in SDP** |

Conclusion: the ci_udc port is **not** the cause. Stock u-boot from the same tree
fails identically, so *any* u-boot newer than the vendor's 2021.04 build does not
survive on this carrier. The vendor image differs in something structural -
candidates: DDR init that differs from the EVK's (the vendor file is 4 MiB with
532480-byte boot_data vs 424960 stock), a different `CONFIG_SYS_TEXT_BASE`, or
code that depends on the carrier's SPI-NOR/eMMC/nand layout.

Next step if this route is pursued: build v2024.01 with the **vendor's exact**
`CONFIG_SYS_TEXT_BASE`, memory map and DDR init, taken from the vendor image -
i.e. reconstruct their board config rather than using the EVK's. That is a
research task before it is a build task.
