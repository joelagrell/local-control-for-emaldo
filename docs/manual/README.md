# emaldo-local user manual

This manual covers day-to-day operation of the battery system through its
web app: reading the dashboard, understanding what the optimizer is doing,
and changing the settings you are likely to touch. For installation,
recovery and protocol internals see the [documentation index](../).

The web app runs on the battery unit itself and is reachable from the home
network at:

```
http://<battery-address>:8080     plain HTTP, LAN only — no certificate warning
https://<battery-address>:4443    HTTPS (self-signed certificate)
```

Both serve the same app. The HTTP port only accepts connections from the
LAN (loopback and the configured `lan_cidrs`), so it is the convenient
default at home. Use the HTTPS port if you want to install the app to a
phone home screen (service workers require HTTPS) or if you have imported
the certificate into your devices; its certificate is self-signed, so the
browser shows a one-time warning there.

![Login screen](images/login.png)

## 1. Logging in

Enter the admin username and password on the login screen. The first time
the system runs, the same screen offers **first-run setup** to create the
admin account. Sessions last 24 hours; the password can be changed later
under *Settings → Password*.

## 2. Overview tab

The landing page after login.

![Overview tab](images/overview.png)

- **Realtime power** — the live energy-flow diagram: PV (solar), grid,
  battery and house load, with arrows showing the direction energy is
  moving right now.
- **Battery** — state of charge in %, with temperature and remaining
  energy underneath.
- **Power / Today** — current watts per channel and today's kWh counters
  (grid import/export).
- **Connectivity** — which data sources are live (battery CAN bus, grid
  meter, price feed, PV forecast, MQTT).
- **Device tree / battery registers** — the low-level view: per-pack cell
  voltages, temperatures and state, for when you want to look under the
  hood.

## 3. Operating modes

The system always runs one of five modes, set on the **Plan** tab under
*Policy & control* (or from Home Assistant, see §8):

| Mode | What it does |
|---|---|
| **optimize** | Recommended. Plans the day using electricity prices and the PV forecast: charges when energy is cheap, discharges when it is expensive. Everything below about the planner applies to this mode. |
| auto | Hands off — the hardware is left entirely alone. |
| idle | Battery held at 0 W (it still loses its ~170 W housekeeping draw). |
| charge | Charge at the configured limit until 72 % SOC. |
| discharge | Discharge at the configured limit down to the reserve. |

Two floors protect the battery in every mode except `auto`:

- **Reserve (%)** — no *discharge* is ever commanded below this SOC.
- **Absolute min SOC (%)** — defended under **all** circumstances: at or
  below it the battery stops losing energy entirely, because the system
  buys the ~170 W housekeeping draw from the grid instead of letting the
  battery pay it. This is what keeps the battery from slowly bleeding
  through the reserve during a long expensive day.

## 4. The Plan tab — what the optimizer is doing and why

![Plan tab](images/plan.png)

The chart shows the day-ahead electricity price per quarter hour together
with the plan: which slots the battery will charge in, discharge in, or
sit out. The plan is recomputed whenever an input changes (new prices, new
PV forecast, a 15-minute boundary, SOC drift), and the **reason line**
under the chart states the current decision in plain numbers, e.g.:

```
optimize: soc=47% floor=28% cap=100%, 96 slots, charge 3.75 kWh,
discharge 3.75 kWh, bar 0.302 EUR/kWh, hold 3x167W
```

Reading it: with the battery at 47 %, the planner will buy 3.75 kWh in the
cheapest slots and sell 3.75 kWh back in slots above 0.302 EUR/kWh; in 3
cheap slots it holds the battery at +167 W (buying the housekeeping draw
from the grid because that is cheaper than draining the battery and
recharging later at a loss).

Things worth knowing:

- **Prices** come from Nordpool day-ahead for your area (tomorrow's prices
  appear around midday). A restart briefly shows "no price data" until the
  first fetch completes.
- **Charge setpoints are whole-bank watts** — a 3000 W charge limit means
  3 kW total across the three phase inverters.
- **The planner accounts for the housekeeping draw** when it budgets
  future discharges, so it will not plan energy the battery will have bled
  away by the time an expensive slot arrives.
- **A red "READ-ONLY" banner** appears next to *Policy & control* only
  when writes to the hardware are disabled (`--read-only` or
  `control.writes_enabled=false`). Writing is the normal state; no banner
  means the setpoints you see are really being applied.

## 5. History tab

![History tab](images/history.png)

The last 48 hours: SOC, battery power, grid import/export, house load and
electricity price on one timeline. This is the place to verify that the
night looked the way the plan said it would — e.g. charging during the
cheap hours and the SOC rising accordingly.

## 6. Schedule tab

![Schedule tab](images/schedule.png)

A fixed daily schedule of 96 quarter-hour slots (slot 0 = 00:00 local,
repeating every day) that acts as **hard constraints** on top of whatever
mode is active. Each slot is one of:

- **none** — leave the quarter-hour to the mode/optimizer (the default);
- **idle** — battery held at 0 W;
- **charge-low / charge-high / charge-100** — charge until the SOC reaches
  the low marker, the high marker, or 100 %;
- **discharge-low / discharge-high** — discharge until the SOC falls to
  the low/high marker.

In **optimize** mode the active slot beats the plan, and slots forced to
*idle* are excluded from the optimizer's charge/discharge planning
entirely — so "never touch the battery during dinner" is respected by the
planner, not just overridden after the fact. Charge/discharge slots
depend on the SOC at the time, so they are enforced live rather than
pre-planned. All the usual floors still apply: no schedule slot will
discharge through the reserve or the absolute-minimum floor.

Tick **Enabled** and *Save schedule* to activate; untick and save to hand
control fully back to the mode. The high/low markers define what
"charge-low" etc. mean and default to 72 % / 20 %.

## 7. Settings tab

![Settings tab](images/settings.png)

The settings you are likely to touch:

- **Prices** — market area (e.g. `SE4` for southern Sweden) and currency.
- **PV array** — location and panel strings, feeding the solar forecast
  the optimizer plans with.
- **Battery / hardware**
  - *Reserve (%)* — the discharge floor (§3).
  - *Absolute min SOC (%)* — the always-defended floor (§3). Default 20.
  - *Optimizer: min price spread* — minimum price difference (EUR/kWh)
    between charge and discharge before the optimizer bothers cycling the
    battery; protects against trading for pennies and losing to
    conversion losses.
  - *Optimizer: round-trip efficiency* — used to price in conversion
    losses; leave at the default unless you have measured your own.
  - *Optimizer: max charge to SOC (%)* — upper charge target.
- **MQTT / Home Assistant** — broker address and credentials (§8).
- **Password** — change the admin password.

## 8. System tab

![System tab](images/system.png)

Which role the box runs (driver = this software owns the hardware;
bridge = the vendor app owns it), the raw configuration, and the
**Events** log — price fetches, plan changes, every write to the
hardware, and warnings all show up here. This is the first place to look
when something seems off.

When the box runs the bridge role instead, one extra tab appears:
**Logs** (the raw log file of the vendor-facing bridge).

## 9. Home Assistant

With MQTT configured, the system announces itself to Home Assistant
automatically (HA discovery): sensors for SOC, battery/grid/load power,
temperatures, prices and plan state, plus controls for mode and the
charge/discharge/reserve limits. Everything is also available as raw MQTT
topics under `emaldo/powercore/#` — for example
`emaldo/powercore/battery/soc_percent`, `…/plan/reason`, and
`…/battery/charge_blocked`; commands are accepted on
`emaldo/powercore/cmd/<name>` (`set_mode`, `set_charge_limit`,
`set_discharge_limit`, `set_reserve`, `set_grid_limit`, `set_override`
for the schedule table).

## 10. Everyday questions

**The battery loses a few percent overnight even when idle.**
That is the ~170 W housekeeping draw of the power electronics — it exists
in the vendor firmware too and cannot be switched off. In optimize mode
the system decides per slot whether the battery pays it or the grid pays
it directly, whichever is cheaper; at the absolute-min floor the grid
always pays it.

**The battery sat below the reserve — is something broken?**
The reserve only stops *discharging*. The housekeeping draw can still
pull the SOC down slowly; the absolute-min floor (§3) is the hard stop
that defends a minimum under all circumstances. Set it to the level you
want guaranteed.

**The battery refuses to charge (setpoints look fine, 0 W flows).**
After a battery power cycle the packs' charge switch (charge MOS) can be
left open. The system detects this and re-enables charging automatically
within about a minute — watch `battery/charge_blocked` (MQTT) or the
Events log. Details: [Charge path: the BAK charge MOS](../DRIVER_OPERATION.md).

**Where are the logs?**
The **Events** card on the System tab shows price fetches, plan changes,
writes to the hardware and warnings. On the box itself:
`/root/emaldo-local/driver-stderr.log`.

**I forgot the web password — how do I reset it?**
Over SSH on the battery (the reset needs shell access; there is
deliberately no way to do it from the web):

```
systemctl stop emaldo-local-driver
/root/emaldo-local/emaldo-local --config /root/emaldo-local/config.json --reset-web-password
systemctl start emaldo-local-driver
```

The stored password is cleared and the web app offers the first-run
setup screen again on the next visit, where you set a new one (min 10
characters). Stop the service first: a running driver holds the config
in memory and a later save would undo the reset. Your MQTT/prices/PV
settings survive — only the password is cleared.

**"no price data" in the reason line.**
Transient after a restart, or the price feed is unreachable; the last good
prices are cached and the feed retries automatically.

---

*Screenshots: the images under [`images/`](images/) are referenced from
this manual; the capture checklist lives in that folder's README.*
