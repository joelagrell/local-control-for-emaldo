# Physical recovery checklist — Power Core 2.0 (i.MX6 ULL 14x14 EVK)

Service documentation for the hardware. Read the safety section first.

## Safety, in this order

1. **Power down the inverter side before opening anything.** The unit carries
   battery voltage. Follow the vendor's own shutdown sequence if it is
   documented on the cabinet; if not, isolate the DC feed at its breaker and
   wait for the panel and LEDs to go dark.
2. eMMC work is safe once the board is unpowered. Nothing here touches the
   battery cells.
3. Do not hot-plug the eMMC or jumper anything while power is applied.

## What is on the board

Console: `ttymxc0` at **115200 8N1**; panel SE0420NQN23; kernel 5.4.70.

| Part | Detail |
|---|---|
| SoC | Freescale i.MX6 ULL, "i.MX6 ULL 14x14 EVK" |
| RAM | 236 MiB + 256 MiB swap |
| eMMC | 4 GB "4FTE4R" (`mmcblk1`), 7,634,944 × 512 B |
| boot areas | `mmcblk1boot0` / `boot1`, 4 MiB each — u-boot 1.0.3 lives here |
| partitions | p1 500 MiB FAT (kernel/DTB), p2 3.1 GiB ext3 root |

## Try in this order — cheapest and least destructive first

### 0. Serial console — three wires, no storage work (BEST FIRST TRY)

The kernel command line is `console=ttymxc0,115200` and
`serial-getty@.service` is **enabled**, so a working login prompt appears on
the debug UART as long as the board boots. This is a full root shell with no
eMMC operation at all.

- Look for a 3- or 4-pin header near the SoC, usually labelled `UART1` /
  `DEBUG` / `CONSOLE`; the EVK reference design routes UART1 to `ttymxc0`.
- Connect a 3.3 V USB-TTL adapter: **GND–GND, RX–TX, TX–RX. Do not connect
  the 3.3 V line** unless you have confirmed the header's pinout; power comes
  from the unit itself.
- Open it at **115200 8N1** (e.g. `picocom -b 115200 /dev/ttyUSB0`), power the
  unit, and watch u-boot and the kernel boot.

Once you have a login prompt:

    systemctl disable --now emaldo-netguard 2>/dev/null
    rm -f /etc/systemd/system/emaldo-netguard.service \
          /etc/systemd/system/multi-user.target.wants/emaldo-netguard.service
    systemctl daemon-reload
    systemctl restart netctl wpa_supplicant
    ip -4 addr show

If the vendor app is stopped after the reset, start the hardware controller
again (its units are `monitor.service` and `monitor-dog.service`):

    systemctl start monitor-dog monitor

Then confirm from the console that `get_wifi_ip` behaviour matches
`ip -4 addr`.

### 1. USB recovery mode (no disassembly beyond a cable)

The 14x14 EVK exposes serial-download (SDP) recovery through its micro-USB OTG
port when the board is booted with the **BOOT_MODE / boot-select jumper set to
USB serial download**. Look for a small header or DIP near the USB OTG port;
the EVK reference design labels it `BOOT_MODE`.

With the board in SDP mode and connected to a Linux host:

    lsusb | grep -i freescale      # expect 15a2:0080 (i.MX6 ULL)
    # the vendor u-boot and kernel are in the backup:
    #   device-boot-p1.img (FAT with kernel + DTB)

If the board enumerates, it can be booted from `imx_usb_loader` into the
vendored u-boot and the image re-flashed without opening the storage.

### 2. eMMC image restore (fastest certain route)

A full eMMC image restores every partition and both boot areas at once, which
is the only route that also repairs u-boot.

- `device-mmcblk1-full.img` is the **complete** eMMC (3.64 GiB).
  sha256 `111eddd8468147e4558b44c5c81f379882c74216693cc3cbe08030f2e78994a7`.
- Restore with the eMMC connected as a block device on a Linux host:

      sudo dd if=device-mmcblk1-full.img of=/dev/mmcblkN bs=4M conv=fsync
      sync

  `N` is whichever device the eMMC appears as — verify twice with `lsblk`
  before writing. Writing to the wrong disk destroys the host's data.

- If you can only extract the storage, mount p2 and copy `device-rootfs.tar`
  back, then restore `boot0`/`boot1` from their images; u-boot in `boot0` is
  what makes the board bootable at all.

### 3. Minimal fix, if the image can be mounted read-write

If the eMMC can be mounted on a host instead of re-flashed, the networking
fault is diagnosable in place:

    mount /dev/mmcblkNp2 /mnt
    cat /mnt/etc/hps/networking/netctl        # vendor bring-up script
    ls  /mnt/etc/systemd/system/              # check for emaldo-netguard.service
    rm -f /mnt/etc/systemd/system/emaldo-netguard.service \
          /mnt/etc/systemd/system/multi-user.target.wants/emaldo-netguard.service

`emaldo-netguard.service` must not be enabled on the unit. Its removal is safe;
every other protection lives in `/etc/hosts`, `/etc/dhcp/dhclient.conf` and
`/etc/resolv.conf` and can stay.

## Verify before it goes back into service

1. Power on with the LAN cable attached to a host running a DHCP server.
2. Expect a lease; then `ssh root@<addr> -p 59282`.
3. Check the box's own view:

       ip -4 addr            # wlan0 or eth0 has an address
       systemctl status netctl wpa_supplicant
       tail -50 /root/emaldo-local/logs/bridge.log   # if the bridge is installed

4. **Power cycle twice** and confirm it comes back both times before trusting
   any change made to it.

## Do not

- Do not install anything ordered before `network.target` on this unit again.
  The guard belongs in `emaldo-local.service` as `ExecStartPre=` after
  `network-online.target`, and must never stop `pppd`.
- Do not factory reset again as a diagnostic; it removed the hardware control
  the unit had.

## What the backups contain

| File | Use |
|---|---|
| `device-mmcblk1-full.img` | whole-disk restore |
| `device-rootfs.tar` | rootfs only (1.7 GB, 31 240 entries) |
| `device-boot-p1.img` | kernel + DTB (FAT) |
| `device-mmcblk1boot0/1-bootarea.img` | u-boot |
| `device-mmcblk1-first1M.img` | partition table |
| `metadata/metadata.txt` | full hardware/packages/units inventory |

Verify each with `SHA256SUMS` in the same directory before use.
