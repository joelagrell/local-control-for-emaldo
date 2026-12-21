# Upgrading the fork to a newer upstream tag — playbook

Lessons from the v0.27 → v0.33.1 port (2026-12-21). Read before the next bump.

## What was done and how it went
`git merge` of the previous fork branch onto the new tag: 14 files, 45 conflict hunks; `policy.rs` taken verbatim from upstream (it was refactored into `EngineState` / `tick()`) and the fork features re-hooked by hand. Roughly half a day of work and **one missed behaviour** that tests did not show: a scheduled discharge slot lost its house-following (upstream fires a fixed `-discharge_limit`). It was found by reading `override_setpoint`, then confirmed on the HIL bench.

## Was that the most efficient way?
Partly.
- **Good:** the true merge base (`v0.27.0`) made conflicts local; taking upstream's design wherever upstream had solved the same problem removed ~40 % of the fork code.
- **Weak:** merging the *old fork branch* drags every old edit into the conflict resolution, including those upstream has since replaced. A feature-by-feature port from `docs/CUSTOM_FEATURES.md` onto the clean tag would have touched fewer lines, but loses git history and is easy to get subtly wrong too.
- **What actually prevents misses is a behaviour check, not the merge method:** run the HIL bench (below) with the *previous* fork binary next to the new build and compare the same scenarios.

## Recommended procedure for the next bump
1. `git fetch upstream --tags`; read upstream's release notes/PRs for the features in `docs/CUSTOM_FEATURES.md` (many get fixed upstream; drop those).
2. Branch from the tag, `git merge` the last fork branch. For files upstream refactored, take upstream's version and re-hook; keep fork code in its own modules (`idle_sleep.rs` pattern) so hooks are a few lines.
3. Build the new x86 binary (`python build_lce_v033.py x86`-style script, copy of the build script with new paths) into `/root/lce-hil-bins/`.
4. **Run the HIL bench** (`hil_plant_diff_v033.py`, `HIL_VARIANTS=...`) with the old fork, the live version and the new build. Look at: scheduled discharge (H1a/H2), charge vs fuse (H3/H4), degraded bank (H6). Compare rms grid, time to within 100 W, export Ws, max phase amps.
5. Checklist of behaviours that depend on *code paths*, not on tests: schedule override discharge/charge, `mode=auto` slots, EV on a house meter (`ev_no_discharge`), sleep during overrides, degraded bank.
6. Update `CHANGELOG_v0.NN.md`, `CUSTOM_FEATURES.md` status table, `GEMINI.md`; then a supervised live window.

## Long term
Send the generic pieces upstream (poll deadlock one-liner, `putConfig` diff, graceful sleep/wake + readiness gate, `idle_sleep.rs`, EV ramp reservation, spread top-balance, follow profiles by answering inverters). Every merged PR is one less thing to re-port.
