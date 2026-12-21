# Changelog — v0.33 fork (`feat/upstream-0.33.1-port`)

Fork of [`johanneswilm/local-control-for-emaldo`](https://github.com/johanneswilm/local-control-for-emaldo) built on upstream **`v0.33.1`** (`fbd5d1d`, 2026-12-20), with only the custom features that upstream still lacks.
Older lines: `main` = v0.11 (`CHANGELOG_v0.11.md`), `feat/upstream-0.27-port` = v0.27 (`CHANGELOG_v0.27.md`). Function list for further re-ports: `docs/CUSTOM_FEATURES.md`.

**Status:** `864/864` tests pass, `cargo fmt --check` OK, no compiler warnings, ARMv7 binary builds. HIL bench run against the v0.11 / v0.27 fork binaries (see below). Hardware state: see the end of this file.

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

---

## 2026-12-21 — First port onto v0.33.1

Method: `git merge` of the v0.27 branch onto the tag (true merge base = `v0.27.0`), then for every conflict keep upstream's newer design and re-apply only what the fork still adds. `policy.rs` was taken verbatim from upstream and our features re-hooked on its new `EngineState` / `tick()`; the fork's own policy code lives in `idle_sleep.rs` so the next bump conflicts less.

### Dropped — upstream now covers it
| Fork feature | Upstream replacement |
|---|---|
| `FollowLoop` + 2 s discharge loop, anti-windup, derate-as-cap | `HouseFollower` (PR #47) with the fork's `policy.follow` profiles (2 s / 0.4 with 3 inverters); the 5 s / 0.3 default was too slow on the HIL plant |
| Asymmetric per-phase discharge/charge allocation | `phasebal.rs` (`policy.phase_balance`) |
| Per-phase fuse protection + spike hold | `fuse::FuseGuard` (per phase, down at once, ramp up 1 kW / 10 s, stale meter = no charge) |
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

### Needed live config (unchanged from v0.27)
`hardware.ev_phases = 3`, `policy.fuse_guard = {enabled, main_fuse_a = 21, limit_percent = 96}` (≈ 20.2 A; the guard takes whole amps, so 20.5 A is not expressible), `policy.fuse_limit_a = 20.5`, `policy.phase_balance = {enabled: true, gain: 0.7, inverter_phases: [0,1,2]}` (off by default!), `policy.sleep.enabled = true`, `hardlimits.json`, `derate.proactive_current_limit = false`.

### Open before a live window
- The loop profile (`policy.follow`) is tuned on the HIL plant only; watch the first live hours (events "control loop tuned for …").
- Derate is applied after the follower (scales its output). Fine while derate is idle; revisit if the cell voltage derate fires.
- Policy tick is 5 s (was 2 s). Charging is still protected per phase by `FuseGuard` (reductions at once on every meter sample); the fork's 1.2x hard-spike cutoff is gone.
- Check the live values of `policy.phase_balance` and `policy.fuse_guard` after the first start; upstream defaults differ (`main_fuse_a = 16`, `limit_percent = 80`).
- `ev_mode` in HA is upstream's `auto|manual` select; Charge now / Scheduled live in the web UI.
