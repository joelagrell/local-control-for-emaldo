# Boot-time networking faults on the Power Core 2.0

Reference for the failure modes that leave this unit without a usable network,
and for the safety rules that keep `emaldo-local` from causing them. Written so
the platform behaves predictably; it describes the system, not a particular
unit's history.

## Symptom: radios up, no address

- Vendor app and e-ink run; the display shows live values.
- Wi-Fi associates (BLE `get_wifi_rssi` = `status:1`, -64..-69 dBm) and
  `get_wifi_list` shows the stored network with `auth:true`.
- `get_wifi_ip` returns `{"cmd":"get_wifi_ip","status":0}` on every read: no
  address on any interface.
- `eth0` has link (100 Mbps) but the peer receives **0 frames**; a DHCP server
  armed before power-on sees no DISCOVER.

The radios are fine and the IP layer never comes up. That signature means
something took over interface bring-up before the vendor's own stack.

## Cause: a unit ordered before `network-pre.target`

The vendor brings interfaces up through `netctl` / `ifmonitor` / `wpa-action`.
A `DefaultDependencies=no` unit ordered **before** them, whose `ExecStart`
manipulates routes or `pppd`, leaves both interfaces with no IP layer while
their radios stay up:

    After=local-fs.target sysinit.target
    Before=network-pre.target network.target monitor.service emaldo-local.service

`ip route replace prohibit ...` plus a `pppd` stop, run in that window, is
enough. The vendor stack then never regains ownership.

## The rule

**Never order a unit before the network stack it depends on.** A guard belongs
on the service that needs it, after networking is up:

    # emaldo-local.service
    [Service]
    ExecStartPre=/root/emaldo-local/netguard.sh

`netguard.sh` does only `ip route replace prohibit <vendor/doh addrs>`; it must
never touch `ppp0`, `dhclient`, or DNS. That form is removable with one
`systemctl edit`, cannot delay boot, and cannot strand the box.

The protections that matter are on disk and survive reboots: `/etc/hosts`
(vendor names -> the box), `dhclient.conf` (`prepend domain-name-servers
127.0.0.1`), `resolv.conf`, and the vendor app's `base_url`. The bridge
re-asserts egress blocks at every start, so no boot-order unit is required.

## Clearing the fault

    systemctl disable --now emaldo-netguard.service
    rm -f /etc/systemd/system/multi-user.target.wants/emaldo-netguard.service
    rm -f /etc/systemd/system/emaldo-netguard.service
    systemctl daemon-reload
    systemctl restart netctl wpa_supplicant
    ip -4 addr show wlan0    # expect a 192.0.2.x lease

## What a factory reset does not clear

The vendor reset clears `/root` state, not `/etc/systemd/system`. A unit
installed there survives a reset and keeps breaking boot after it. Check
`systemctl list-unit-files --state=enabled` after any reset; the expected set is
`emaldo-access`, `emaldo-local`, `monitor`, `monitor-dog`.

`emaldo-driver.service` is not wanted alongside the bridge: it points at
`/root/emaldo-driver.toml`, which no longer exists now that config is JSON-only,
and it `Conflicts=` with the bridge.

For what the reset *does* clear, see `FACTORY_RESET_RESTORE.md`.

## Access channels

| channel | notes |
|---|---|
| SSH 192.0.2.10:59282 | primary, when the network is up |
| BLE | control and telemetry; `get_wifi_ip` is the fastest health check |
| USB-C serial | SoC console, 115200 8N1; see `RECOVERY_SERIAL.md` |
| UMS | eMMC as a block device; see `RECOVERY_HARDWARE.md` |

## BLE surface

`get_wifi_rssi`, `get_wifi_list`, `get_wifi_ip`, `get_wifi_state` and
`set_network` answer without the IP stack, which makes them the right tools for
distinguishing "radio broken" from "IP layer broken". `set_network` returns
`err_code:104` while a unit holds bring-up, so a failing `set_network` plus a
`status:0` `get_wifi_ip` is the signature above rather than a credentials
problem.
