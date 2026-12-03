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

The web app keeps day-to-day operation simple: the tabs and fields you need
to choose between cost optimization and automatic mode, and to override
individual quarter-hours, are always visible. Everything technical —
diagnostics, raw registers, tuning knobs, the System and Logs tabs — sits
behind the **Advanced** toggle in the navigation bar (the choice is
remembered by the browser).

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
*Policy & control* (or from Home Assistant, see §8). The two you will
actually choose between:

- **Cost optimizer** (recommended) — the system watches the electricity
  price for every quarter hour of the day (and the solar forecast), then
  **charges the battery when energy is cheap and powers your home from it
  when energy is expensive**. You can see its plan and its reasoning on
  the Plan tab.
- **Auto** — the battery just follows its own built-in behaviour, as if
  this software were not there. Nothing is bought or sold based on
  prices. Your charge/discharge limits, the reserve, and any
  [schedule overrides](#6-schedule-tab) still apply.

In short: *cost optimizer* actively trades on electricity prices to lower
your bill; *auto* leaves the battery alone and only enforces the limits
and fixed schedule you set yourself.

Three further modes exist for special situations (visible with the
**Advanced** toggle on):

| Mode | What it does |
|---|---|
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

## 3a. Sleep mode — zero standby drain

The battery's power electronics draw ~170 W around the clock, even when
nothing is happening — that is roughly 4–5 kWh per day. In **cost
optimizer** mode the system can switch the inverters off entirely during
quiet hours (no solar, no charging or discharging planned): the standby
draw drops to **zero**. These *sleep slots* appear as dim blue bands in
the plan chart, and while asleep the status line says so.

You do not have to manage it:

- It only sleeps when **nothing is planned** — a charge, discharge or
  solar slot always wins, and it wakes up about a minute before the next
  planned slot so the inverters are ready in time.
- Below the **absolute min** floor it sleeps too — a sleeping battery
  loses nothing, so sleep *is* the protection there; the grid-paid
  standby hold only runs when the unit has to stay awake (e.g. daylight
  slots). It never sleeps while a
  [schedule override](#6-schedule-tab) is active or in any mode other
  than cost optimizer.
- Waking is automatic and takes about 20 seconds; the house is supplied
  by the grid the whole time (backup/KeepOn circuits, if you have any,
  are off while sleeping — leave sleep mode off in that case).

Sleep mode is on by default; the checkbox *Sleep when idle* under
**Settings → Battery / hardware** turns it off.

## 4. The Plan tab — what the optimizer is doing and why

![Plan tab](images/plan.png)

The chart shows the whole story at a glance: the day-ahead electricity
price per quarter hour, the plan (green bars = charge, orange bars =
discharge, blue-shaded bands marked *sleep* = inverters off), and a
**dashed line with the projected battery level** — so you can see
tonight's cheap charge fill the battery and tomorrow's expensive slots
empty it, all before any of it has happened. The plan covers the full
~2-day horizon: each expensive block is funded by the cheapest slots
before it, so even starting from a nearly empty battery the coming
charge and discharge blocks are all visible. The plan is recomputed
whenever an input changes (new prices, new PV forecast, a 15-minute
boundary, SOC drift). Under the chart, the **status line** states the
current decision in plain language, e.g.:

> Cost optimizer: charging at 3.0 kW — electricity is cheap right now
> (0.05 EUR/kWh).

or, below the protected minimum:

> The battery is at its protected minimum (20%). It is held there with
> 176 W from the grid so it cannot drain any further.

The last command sent to the hardware is translated the same way ("Battery
power target set to 0 W (idle) — confirmed by the inverter"). With the
**Advanced** toggle on, a *Technical details* fold under the status line
shows the raw planner numbers behind the decision, e.g.:

```
optimize: soc=47% floor=28% cap=100%, 96 slots, charge 3.75 kWh,
discharge 3.75 kWh, bar 0.302 EUR/kWh, hold 3x167W
```

Reading the raw line: with the battery at 47 %, the planner will buy
3.75 kWh in the cheapest slots and sell 3.75 kWh back in slots above
0.302 EUR/kWh; in 3 cheap slots it holds the battery at +167 W (buying the
housekeeping draw from the grid because that is cheaper than draining the
battery and recharging later at a loss).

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

A schedule of 96 quarter-hour slots (slot 0 = 00:00 local — a line above
the grid states which day(s) the table applies to, and every slot is
labelled with its exact time range, e.g. `14:00–14:15`) that acts as
**hard constraints** on top of whatever mode is active. By default the
table is **one-shot**: it is valid for 24 hours from the moment it is
saved — every slot runs exactly once — and is then cleared automatically,
so a schedule sent by an external optimizer cannot keep repeating after
the sender goes away. Tick **Repeat daily** to keep the previous
behavior (the table repeats every day until cleared). Each slot is one
of:

- **no override** — leave the quarter-hour to the mode/optimizer (the default);
- **idle (0 W)** — battery held at 0 W;
- **charge to low % / charge to high % / charge to 100 %** — charge until
  the SOC reaches the low marker, the high marker, or 100 %;
- **discharge to low % / discharge to high %** — discharge until the SOC
  falls to the low/high marker.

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
  - *(advanced)* *Optimizer: min price spread* — minimum price difference
    (EUR/kWh) between charge and discharge before the optimizer bothers
    cycling the battery; protects against trading for pennies and losing
    to conversion losses.
  - *(advanced)* *Optimizer: round-trip efficiency* — used to price in
    conversion losses; leave at the default unless you have measured your
    own.
  - *(advanced)* *Optimizer: max charge to SOC (%)* — upper charge target.
- **MQTT / Home Assistant** — broker address and credentials (§8).
- **Password** — change the admin password.

## 8. System tab (advanced)

![System tab](images/system.png)

Visible with the **Advanced** toggle on. Which role the box runs (driver =
this software owns the hardware; bridge = the vendor app owns it), the raw
configuration, and the **Events** log — price fetches, plan changes, every
write to the hardware, and warnings all show up here. This is the first
place to look when something seems off.

The Plan tab's **Diagnostics** card is likewise advanced: its *slave walk*
is a read-only scan of the RS-485 bus that probes each device address
("slave id") to see which inverters/meters answer — useful after rewiring
or when a device seems missing.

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
for the schedule table — one-shot for 24 h by default, add
`"repeat": true` to make it repeat daily).

## 10. Everyday questions

**The battery loses a few percent overnight even when idle.**
That is the ~170 W housekeeping draw of the power electronics — it exists
in the vendor firmware too. In optimize mode with sleep enabled (§3a) the
inverters are switched off in quiet hours and the draw drops to zero;
outside sleep slots the system decides per slot whether the battery pays
the draw or the grid pays it directly, whichever is cheaper, and at the
absolute-min floor the grid always pays it.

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
