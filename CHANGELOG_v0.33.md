# Changelog — v0.33 fork (`feat/upstream-0.33.1-port`)

Fork of [`johanneswilm/local-control-for-emaldo`](https://github.com/johanneswilm/local-control-for-emaldo) built on upstream **`v0.33.1`** (`fbd5d1d`, 2026-12-20), with only the custom features that upstream still lacks.
Older lines: `main` = v0.11 (`CHANGELOG_v0.11.md`), `feat/upstream-0.27-port` = v0.27 (`CHANGELOG_v0.27.md`). Function list for further re-ports: `docs/CUSTOM_FEATURES.md`.

**Status:** `872/872` tests pass, `cargo fmt --check` OK, no compiler warnings, ARMv7 builds. HIL quick run OK (rms 4/3/2 W). The newest section below ("15:30") is deployed together with the wake retry; see `GEMINI.md` for the deployed commit.

---

## 2026-12-21 (16:10) — follower plant model (pulse compensation)

- **Plant measured live** (`scratch/mqtt_events.py` + `plant_id.py`, 15 min of natural steps, 3 inverters): the bank follows the setpoint with a gain of about 1.0 and an offset of about -200 W (inverter losses, which the grid loop absorbs), dead time about 2 s and time constant about 1 s (as seen through MQTT with 1 Hz batching, so a little too slow).
- **`FollowProfile.lag_delay_ms` / `lag_tau_ms`** (3 inverters: 1200 / 900 ms; 0 = off, and for 2 and 1 inverters): at each correction the loop subtracts the undelivered part of its own last step from the grid error (`HouseFollower::track`, `LoopParams::delivered`). A short load pulse is then not corrected twice. The cautious end of the measured values was chosen on the simulation (`plant_bench/sim_pulses.py`): on a plant as slow as measured it improves rms 435 → 418 W and within ±50 W 60 → 64 %; on a plant that is slow by 3 s / 1.5 s 28 → 38 %; on a faster plant (1 s) it costs about 9 points; real trace neutral. HIL steps unchanged (rms 3-4 W). Test `the_plant_model_discounts_the_part_of_the_last_step_not_yet_delivered`.
- Live config needs `lag_delay_ms`/`lag_tau_ms` in `policy.follow.inverters_3` (the section is stored in full, so the new defaults do not reach it); set by the deploy. Baseline before: grid rms 184 W, 92.4 % within ±50 W over 15 min (`scratch/ev_plant_1.csv`, 14 load steps > 300 W/s).
- Web: EV settings save, max-current cap and the always-visible EV schedule card are in the section below.
- **Deployed 16:12 (`8dff48f`).** 15 min of calm load afterwards: grid rms 6 W, 100 % within ±50 W (no load steps in that window, so the pulse gain is not yet confirmed live; compare with `scratch/mqtt_events.py` + `grid_stats.py` once a pulsing load runs). Rollback: set the two lag fields to 0.

---

## 2026-12-21 (15:30) — EV settings save, max-current cap, schedule card always visible

- **Web: "Save built-in charger settings" saved nothing (found live).** `evSaveConfig` edited the object it then diffed against, so `putConfig` saw no change and the page still said "saved". It now works on a copy. This is why *Max current cap* seemed not to bite.
- **`ev_max_current_a` now caps every EV current.** It was applied only to the auto modes' start decision; manual Start, Charge now, the slider, and the running-session tick used only the fuse headroom. New `amps_ceiling` (fuse headroom and cap, also without a fuse) is used by `desired_amps`, manual start/set-current, the start after wake and the manual tick. Never below `ev_min_current_a`. Test `the_max_current_cap_limits_every_ceiling_even_without_a_fuse`.
- **Web: the EV quarter-hour schedule card is always shown** on the EV charging tab (with a note when the mode is not "Quarter-hour schedule"); before it appeared only after selecting and saving that mode, which looked like a missing feature.
- Wake retry (`49bc5fd`) deployed in the same build.

## 2026-12-21 (14:30) — derate sawtooth, override planning, EV node, wake retry

- **Follower sawtooth from the derate (found live, fixed, deployed).** A 2 % low-cell derate (`cell_derate_high_mv` 3300, cell 3292 mV) was fed back into the follower by `clamp_to`, so the setpoint shrank by 2 % every tick (+20 W/tick) until the 3 s correction jumped it back -50 W: grid error ±50-100 W instead of ~10 W, hundreds of rate-limited writes (`min interval 1500 ms`). A derate factor is now left to the loop (`derate_feeds_back`: only blocks and absolute caps are fed back); fuse guard / hard-limit cuts are still fed back before the derate. Test `a_derate_factor_does_not_shrink_the_follower_setpoint_every_tick` (fails with the old behaviour). Live after deploy: `derate: no limit`, setpoint steady (-509, -515, -502 W), grid -9 W. Config: `cell_derate_high_mv` 3300 → 3150 (LFP; v0.11 had no derate section at all).
- **Planner: "discharge to N %" overrides drain at the house pace unless selling** (see `docs/PLANNER_CHANGES.md`, item 3). The plan assumed the full 10.8 kW and "emptied" the pack in a quarter. Test `dpp_discharge_override_drains_at_the_house_pace_unless_selling`; `dpp_plans_around_forced_charge_and_discharge` now expects house pace.
- **Web: the EV node vanished from the Overview when the car was idle.** The SSE state frames had no `devices`, so every frame set "no EV". `handle_sse` now adds `devices`; `renderDriverState` ignores a frame without them.
- **Wake retry (committed after the deploy, not deployed).** If after the 45 s wait only part of the bank answers (seen 09:13: 1/3 for 16 min, gain 0.35), the switches are power-cycled once per wake before settling for the degraded bank; the setpoint gate is still closed then, so no current flows through the contactors. `wake_retry_due`, test `a_partly_silent_bank_is_power_cycled_once_per_wake`. Not tried on hardware.
- **The 13:25 dead-man was the hands-off `auto` mode:** with `mode = auto`, empty override table and `override_default = 0x80` the policy writes nothing (by design), so the dead-man zeroes the latched setpoint after 120 s. For `auto` to follow the house set `override_default` to 101 ("cover the house").

---

## 2026-12-21 (afternoon) — planner phantom charge fixed, EV quarter-hour schedule back

- **DP planner: idle quarters were planned as "Charge 243 W" (upstream bug, found live).** In a quarter where the inverters can sleep the plan rests at the same pack energy, but the setpoint was computed against the energy *after* the bleed, so the difference (= the measured bleed, 243 W) came out as a charge. Every idle quarter showed up as "Charge 243 W" at the day's top price (what the Plan tab showed), the plan never became `Sleep` (only `Idle` slots are relabelled) and the policy wrote +243 W: the inverters stayed awake (battery 0 W, grid +243 W) instead of sleeping. Fix in `dp.rs`: a rest slot inside a sleep run is 0 W; a rest slot under a trace of forecast PV (`SelfUse`, 0 W, < 50 W) is also sleepable. Test `dpp_resting_inside_a_sleep_run_is_sleep_not_a_bleed_sized_charge`. Replay of the live data (`scratch/plan_snapshot_20261221_1345/`): "charge 18.7 kWh" in the plan before the fix, 5.4 kWh (real charges only) after; the energy plan and its cost are unchanged.
- **Why the plan still barely discharges at today's prices:** spot 1.4-1.95 SEK/kWh, i.e. ~0.6 SEK/kWh spread after VAT, against 7 % round trip, `min_spread_eur_kwh = 0.2` and the 150 W awake cost per slot (`idle_cost_w = doze_pv_w`): a 1 kW house discharge barely clears them, so the DP rests. A tuning choice, not a bug: lower `min_spread_eur_kwh` (try 0.1) or use a schedule override to discharge more.
- **EV quarter-hour schedule ported back (mode `slots`).** The fork's manual 96-slot EV schedule: config `hardware.ev_schedule_slots` (96 flags, local time), `ev_schedule_repeat`, `ev_schedule_until` (one-shot = valid 24 h); `ev_charge_mode = "slots"` (select option "Quarter-hour schedule", MQTT `ev_mode` accepts `slots`). Charge only inside flagged quarters; outside them an automatic session is stopped. The grid editor (Night 00-06 / All on / Clear all / Repeat daily) is on the **EV charging** tab and shows when the mode is `slots`; it saves only the changed keys. Test `slots_mode_charges_only_in_flagged_quarters_in_local_time`.
- **Follower on pulsed loads (analysis, nothing changed):** over 3 h of discharge the grid error was rms 11-15 W and 99-100 % within ±50 W; the bad stretches were big on/off steps of 0.7-0.9 kW and the EV session (rms 166 W, excursions ±0.8-2 kW for ~3 s). On a short pulse the second correction (3 s after the first) lands while the first step is still ramping, which over-corrects. `plant_bench/sim_pulses.py`: discounting the undelivered part of the last step (`HoldPred`) helps a lot on a slow plant (±50 W share 27 → 46-54 %, delay 3 s / tau 1.5 s) and costs a few points on a fast one; the right assumed delay/tau needs a measured plant step response (live, supervised). Not shipped.
- **Observed 2026-12-21:** (a) 09:13 wake: only 1/3 inverters answered for 42 s (`ready 1/3`, `STOP_ZERO`), recovered by itself, same family as the earlier "silent after sleep" incident; (b) 13:25 `dead-man: no setpoint decision for 120 s` after config edits at 13:23 (policy silent for ~11 min until the 13:36 edits).

---

## 2026-12-21 (night) — the v0.11 loop, per-phase method and measurement path ported

- **House-following loop = the v0.11 method** (`HouseFollower::track`, sample and hold): the setpoint starts at 88 % of the house estimate (the battery reading is DC), then each step waits `settle` seconds for the inverters to deliver it and corrects `gain` of the grid error that is left (dead band 7 W). Anything that cuts the setpoint downstream (derate, fuse guard, hard limit, absolute-min hold) is fed back (`clamp_to`) so the loop does not wind up. The 1 s policy tick runs right after each new meter sample.
- **Parameters by answering inverters** (`policy.follow.inverters_3 / _2 / _1`, tick 1 s in all): 3 = gain 0.85, wait 3 s; 2 = 0.6, 4 s; 1 = 0.35, 6 s. Fewer inverters switch at once (and restart the loop from the estimate: the plant just changed); going back up needs 3 ticks in a row. Event on every change. Optional `fast_settle_ms` (shorter wait for errors > 300 W) rang on the HIL plant, off by default.
- **`auto` mode follows the house too:** discharge slots and "cover the house" (101) use the same loop (EV excluded with `ev_no_discharge`). Mode `auto` with `override_default = 0x80` stays hands-off.
- **Per-phase split = the v0.11 method** (`phasebal.rs` rewritten; `policy.phase_balance` now **on by default**): discharge: each inverter covers its own phase (share ∝ phase load = import + what that inverter delivers), re-evaluated once per meter sample after a 2 s wait; charge: equal thirds, each phase limited by the room the fuse guard leaves it. With a silent inverter: equal split over the answering ones.
- **Fuse guard per phase** (`fuse.rs`): with a split, each phase's cap = its own battery draw + its fuse headroom; total = sum of the caps (a heavy L3 no longer limits L1/L2). Ramp-up 1 kW per 3 s (was 10 s). A session that is *waking* the inverters reserves the EV's target current at once.
- **Measurement path:** the follower steers on the meter's own fast average (`meter.net_w_avg`: median-of-3, a step over 180 W passes at once) instead of `grid.net_w`, whose median/mean filter holds a real step back one sample; the policy ticks within ~0.2 s of a new meter sample. The meter is read every 1 s (13 reads/s would add nothing: the loop is gated by the inverters, not the meter).
- **Fix: scheduled discharge covers the house** (earlier today): upstream fires a fixed `-discharge_limit` for "discharge to N %" overrides (an export). With `sell_from_battery = false` they follow the house.
- Keepalive and retry are counted in seconds, not 5 s ticks.

### HIL bench (`hil_plant_diff_v033.py`, results in `plant_bench/results/tier1_hil_*_v033.json`)
Same PTY plant, healthy bank unless noted, rms grid W after settling (lower = better):

| Scenario | v0.11 fork | v0.27 fork | v0.33 (this) | upstream 5 s / 0.3 |
|---|---|---|---|---|
| Scheduled discharge, skewed load (H1a) | 6 | 12 | 3 | — |
| +1.5 kW step (H2a) | 10 | 10 | 3 | 471 |
| −2.35 kW step (H2b) | 16 | 14 | 2 | 696 |
| Full charge vs fuse (H3), grid kW / max A per phase | 9.9 / 18.6 | 9.9 / 18.6 | 11.7 / 19.2 (limit 20.2) | — |
| L3 spike 5.5 kW (H4), max A L1/L2 | 17 | 15 | 17 (L3 charge 0) | — |
| EV 16 A + battery (H5), max A | 19.5 | 19.7 | 19.1 | — |
| 1 inverter silent, settled (H6) | 1.6 kW import | 1.5 kW | 0.05 kW | — |
| 1 inverter silent, +1.5 kW step (H6b) | does not follow | does not follow | follows, < 100 W after ~20 s | — |

Gain 1.0 or settle 2 s rings (peaks −1000…−2900 W); 0.85 / 3 s was the best. Offline model (`plant_bench/sim_follower_compare.py`, real 4.5 h trace): the 3-inverter set is unstable at plant gain 2 (hence the slower sets), the 1-inverter set is stable up to gain 2 / dead time 8 s.

### Notes
- `phase_balance` gain (now default 1.0) is the share of the change toward the measured split taken per sample.
- Known limit: the fork's hard 1.2x spike cutoff is gone; the guard reacts per meter sample instead, per phase.

### Live verification (2026-12-21 night, 192.168.50.247, build `62a9b05`)
Run over MQTT commands (`scratch/live_mqtt.py`) with the schedule temporarily replaced by one-shot tables and restored byte-for-byte afterwards. **The battery is back on the v0.11 binary**; v0.33 + its config are staged in `/root/emaldo-local/staging/` (`lce-v033`, `config.v033.json`).

| Test | Result |
|---|---|
| Discharge, house only (4.1) | grid mean 0 W, rms 6 W (−14…+13 W) over 120 s; battery covers 640 W; per-phase split follows the phase loads (131/156/103 W) |
| Discharge while the car charges 10.6 kW | battery −1.06 kW = the house only, the car is excluded (`ev_no_discharge`) |
| Battery charge to 10.8 kW (4.2) | ramps 1 kW / 3 s, no sawtooth after the fix, max 13.4 A per phase (limit 20.2 A); at 90 % SoC the BMS itself limits to ~6 kW |
| EV 10 A alone, battery idle (4.3) | inverters woken by the EV start (ready in 3 s), car 6.5 kW, 9.4–9.7 A per phase, battery 0 |
| EV 10 A + battery 10.8 kW (4.4) | grid 11.1 kW, max 16.4 / 16.4 / 17.8 A; EV raised to 16 A: battery yields to 0.4 kW, max 16.8 / 19.2 / 18.1 A (never above 20.2 A) |

Found live and fixed: (1) the fuse cap sawed ±1 kW while charging ramped (it leaned on the lagging DC battery reading); with a per-phase split it now drops only on a real overload. (2) **After the first planned sleep the inverters stayed silent for 10 minutes** although the MCU switches read "on" (v0.33 and, started afterwards, also v0.11 failed to attach); toggling the switches by hand (`echo 0/1 > /sys/class/mcu/mcu1/inverter_N` **with the driver running**: the MCU ignores writes without an open `/dev/mcu1`) brought them back. Not reproduced in two later controlled sleep/wake cycles (ready in 2–3 s). The poller now power-cycles the switches after 75 s of silence (`SleepController::power_cycle`, at most every 4 min) — **untested on hardware**. (3) A malformed MQTT payload (`set_override` with broken JSON) is treated as an empty table and **clears the schedule**: always send payloads from a file (`live_mqtt.py cmd <name> @file.json`, which refuses invalid JSON).

To switch the battery to v0.33 (backups exist: `backups/lce-v011-live-20261221`, `backups/config.json.pre-v033-444c693`):
`systemctl stop lce-driver; cp staging/lce-v033 lce; cp staging/config.v033.json config.json; systemctl start lce-driver`. Back: copy the two backups back the same way.

---

## 2026-12-21 — First port onto v0.33.1

Method: `git merge` of the v0.27 branch onto the tag (true merge base = `v0.27.0`), then for every conflict keep upstream's newer design and re-apply only what the fork still adds. `policy.rs` was taken verbatim from upstream and our features re-hooked on its new `EngineState` / `tick()`; the fork's own policy code lives in `idle_sleep.rs` so the next bump conflicts less.

### Dropped — upstream now covers it
| Fork feature | Upstream replacement |
|---|---|
| `FollowLoop` + 2 s discharge loop, anti-windup, derate-as-cap | re-implemented as the v0.11 sample-and-hold loop in upstream's `HouseFollower` (see the newest section); upstream's 5 s / 0.3 was too slow on the HIL plant |
| Asymmetric per-phase discharge/charge allocation | `phasebal.rs` rewritten to the fork method (`policy.phase_balance`) |
| Per-phase fuse protection + spike hold | `fuse::FuseGuard` made per phase (caps per phase, down at once, ramp 1 kW / 3 s, stale meter = no charge) |
| BAK SOC hundredths | PR #54 (merged upstream) |
| Verified zero after wake/reattach | PR #50 / #63 (`confirmed`, `ZeroCheck`) — fork's `verified_per_phase` kept in step with it |
| EV `off` / `now` / `schedule` / `solar` modes, 96-slot EV schedule | upstream `manual` / `pv_excess` / `cheapest` / `scheduled` + Charge now (timed) + dual charger |
| EV wake on start, EV poll muted while sleeping | kept (see below) |

### Kept / re-applied from the fork
- **Graceful sleep/wake** (`sleep.rs`, `poll.rs`, `control.rs`): `0 W` unload verified before the contactors open, quiet wake probe, readiness gate `ready_for_setpoints()`, 30 s anti-pendling grace, `clear_verified()` on sleep. Upstream's `inhibit()` hold is honoured and bypasses the grace.
- **Idle sleep + target latch** (`idle_sleep.rs`, new): sleep on idle/min-SoC/target-reached slots incl. schedule overrides (upstream never sleeps during an override), smart pre-wake, `TargetLatch` 2.5 % hysteresis, taper end at 99.67 %, emergency sleep ≤ 3 %.
- **Policy gate** (`policy.rs`): no setpoint until the inverters answer 3/3; cooldown bypass for emergency / forced charge; temporary 100 % top-balance when pack SoC spread ≥ 8 %.
- **EV ramp reservation** (`fuse.rs`): the fuse guard reserves the car's *unmet* current per phase only while it ramps (`hardware.ev_ramp_reserve_secs`, default 45); a full or unplugged car reserves nothing.
- **Metering** (`meter.rs`, `telemetry.rs`): 1 s sampling, 3-phase vector sum, daily energy, signal filter before `derive_load`; merged with upstream's front-of-meter car netting.
- **Bus** (`bus.rs`): parallel 3-thread Modbus read/write, auto-skip of the dead `0x0FAF` block (kept out of upstream's fast-only sweep).
- **Poll-thread deadlock fix** (`poll.rs`): upstream `v0.27.0`–`v0.33.1` still re-lock `family` while the guard is alive.
- **EV** (`ev_ctrl.rs`, `ev.rs`): verified `max_current` read-back before start, wake inverters on auto-start, per-phase fuse headroom, no EV poll while sleeping/waking.
- **Web**: `putConfig` sends only changed fields; ramp reserve input in the EV settings.
- **HA**: grid current L1–L3, `fuse_limit` number + `set_fuse_limit`, per-pack temperatures.

### Test adjustments
- Policy test fixture sets `min_toggle_cooldown_secs = 0` and reports the woken inverters ready (the poller does that live); two wake tests tick once more before the first write.
- Duplicate PR #54 tests removed.
- New: `fuse::the_car_is_reserved_only_while_it_ramps`, `idle_sleep::*` (latch, taper, rebound, slot 101).

### Needed live config
Generated from the live v0.11 file by `scratch/make_v033_config.py` (EV keys moved into `hardware.*`, `ev_charge_mode = "manual"`): `hardware.ev_phases = 3`, `policy.fuse_guard = {enabled, main_fuse_a = 21, limit_percent = 96}` (≈ 20.2 A; the guard takes whole amps, so 20.5 A is not expressible), `policy.fuse_limit_a = 20.5`, `policy.phase_balance` on (default now), `policy.sleep.enabled = true`, `control.max_writes_per_minute = 40` (the 1 s loop needs more than 20), `hardlimits.json`, `derate` from the v0.27 deployment (`proactive_current_limit = false`).

### Open
- **Deployed live 2026-12-21 05:39 (`62a9b05`, sha256 `8c5359b5…`)** with the config regenerated from the then-live v0.11 file (`scratch/make_v033_config.py`; the user's current schedule and `charge_limit_w = 10800` kept). Rollback: `systemctl stop lce-driver; cp backups/lce-v011-live-20261221b lce; cp backups/config.json.pre-v033-deploy-20261221 config.json; systemctl start lce-driver`. First wake/follow/sleep cycle verified by hand: wake 3/3 in 2-6 s, grid ≈ 0 W while following the house, schedule restored, drain to verified 0 W, inverters off.
- Run it for a day supervised: the power-cycle self-heal and the daily sleep/wake are the parts not yet proven on hardware.
- Derate is applied after the follower (scales its output). Fine while derate is idle; revisit if the cell voltage derate fires.
- The fork's 1.2x hard-spike cutoff is gone; charging is protected per phase by `FuseGuard` (reductions at once on every meter sample).
- `ev_mode` in HA is upstream's `auto|manual` select; Charge now / Scheduled live in the web UI. The EV controller starts only on command (`ev_charge_mode = manual`).
- **Contactor wear (proposal only, nothing implemented — look at it in a later phase):**
  - *Today:* sleep opens the contactors only after a verified 0,0,0 setpoint and `|battery.power_w| <= 300 W`. Wake writes 0 W until all inverters answer Modbus. The EV wake bypasses the 30 s toggle cooldown, and the gun starts after a fixed 5 s (`WAKING_SETTLE_SECS`) plus the `gate()` health check. Nothing verifies that the inverters carry no current before the car starts drawing 16 A.
  - *Proposal 1 — verified zero before the car starts:* in `Phase::Waking`, start the gun only when (a) `sleep.ready_for_setpoints()` (3/3 inverters on Modbus, so the contactors are closed), (b) the verified setpoint is 0,0,0, and (c) inverter/battery power and the phase currents have stayed at the idle bleed level (a threshold above the ~170-210 W bleed, not literally 0) for 5 s in a row. Give up after the existing 60 s.
  - *Proposal 2 — fewer cycles in flapping modes (`pv_excess`, passing clouds):*
    - raise `min_toggle_cooldown_secs` from 30 s to 300-600 s (config only);
    - keep the inverters awake for a hold time (about 10-15 min) after the last EV session, so a stop/start does not go through sleep;
    - on/off hysteresis for the `pv_excess` session itself (surplus >= floor for 60 s to start, below for ~5 min to stop);
    - a cap on sleep cycles per hour with a cycle counter in HA/telemetry, so an unexpected loop is visible.
  - *Proposal 3 — contactors open only at no load:* before sleep, also require the EV session to be stopped and the car's current to read 0. `power_cycle` (self-heal, silent inverters) cannot verify zero current; keep it rare (now at most once per 240 s).
