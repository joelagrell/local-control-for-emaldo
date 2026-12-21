# Changelog — v0.33 fork (`feat/upstream-0.33.1-port`)

Fork of [`johanneswilm/local-control-for-emaldo`](https://github.com/johanneswilm/local-control-for-emaldo) built on upstream **`v0.33.1`** (`fbd5d1d`, 2026-12-20), with only the custom features that upstream still lacks.
Older lines: `main` = v0.11 (`CHANGELOG_v0.11.md`), `feat/upstream-0.27-port` = v0.27 (`CHANGELOG_v0.27.md`). Function list for further re-ports: `docs/CUSTOM_FEATURES.md`.

**Status:** `861/861` tests pass, `cargo fmt --check` OK, no compiler warnings, ARMv7 binary builds. HIL bench run against the v0.11 / v0.27 fork binaries (see below). **Not deployed, not tested on hardware.**

---

## 2026-12-21 (later) — gaps found after the port, loop profiles

- **Fix: scheduled discharge covers the house.** In `optimize` mode a schedule override "discharge to N %" (slots 129–255, the live 186/252 slots) was a fixed `-discharge_limit` in upstream, i.e. up to −10.8 kW and an export. With `sell_from_battery = false` it now runs through the damped follower like a planned discharge (`current_action(…, schedule)`). Selling on keeps the fixed setpoint. Test: `scheduled_discharge_covers_the_house_unless_selling`.
- **Follower keeps the car out of the battery's job:** with `ev_no_discharge` and a car above 100 W, the estimate and the grid error exclude `vehicle_w` (as the fork's loop did).
- **Control-loop profiles by answering inverters** (`policy.follow`, new): 3 inverters = tick 2000 ms / gain 0.4, 2 = 5000 ms / 0.3, 1 = 5000 ms / 0.25. Fewer inverters switch at once; going back up needs 3 ticks in a row. Limits: tick 1000–5000 ms, gain 0.05–0.6. An event is logged on every change. Keepalive is now counted in seconds, not 5 s ticks.
- **Known limit:** `mode = auto` with a discharge slot is still upstream's fixed `-discharge_limit` (live runs `optimize`).

### HIL bench (`hil_plant_diff_v033.py`, results in `plant_bench/results/tier1_hil_*_v033.json`)
Same PTY plant as the v0.27 bench, healthy bank, rms grid W after settling:

| Scenario | v0.11 fork | v0.27 fork | v0.33 2 s / 0.4 (default) | v0.33 5 s / 0.3 (upstream) |
|---|---|---|---|---|
| +1.5 kW step (H2a) | 11 | 10 | 8 | 471 (not within 100 W in 30 s) |
| −2.35 kW step (H2b) | 5 | 15 | 40 | 696 |
| 1 inverter silent, +1.5 kW step (H6b) | does not follow (3.1 kW import) | does not follow | follows, within 100 W after ~34 s | — |
| Charge vs fuse, L3 spike 5.5 kW (H4) | L3 33 A | 33 A | cuts charge to 0, L3 24.9 A | — |

Gains above 0.5 or a 1 s tick ring (peaks −500…−660 W). 2 s / 0.4 was the best compromise.

### Notes
- `phase_balance` is **off by default** upstream. Turn it on (`inverter_phases = [0,1,2]`, gain 0.7) or the three inverters get equal thirds.
- FuseGuard ramps charging up 1 kW / 10 s, so a 10 kW charge needs ~100 s to build. Per-phase cap = the fullest phase × 3, so with a heavy L3 the maximum charge is ~15 % lower than the fork's asymmetric allocation.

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
