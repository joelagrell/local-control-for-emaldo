# Incident 2026-12-17 — v0.27 oscillation on the battery

Scope: why `feat/upstream-0.27-port` swung between 0 and -1800 W every 8 s on `192.168.50.247`
and was rolled back to `main`. Evidence: `emaldo_cloud_dump/v027_incident_20261217/`
(`writes.log*`, `driver-stderr.log`, `history-20261217.jsonl`, `config_redacted.json`).
No deploy was made as part of this analysis.

## What the logs show
- `07:59` wake after the night: `USB3` (inverter 0, L1) did not answer, the bank attached with
  **2 of 3 inverters**. Every discharge write afterwards says `x 2` / `verified on 2 inverter(s)`
  (2 406 writes, `08:00-10:26`).
- Writes every tick (2 s) with the pattern `-1670 → -424 → -1818 → 0 → -1695 …` (period 8 s).
  Implied grid readings alternated ±1 500-2 000 W: a limit cycle, not noise.
- `global budget 20/min exhausted` rejected 331 writes; each rejection leaves the last accepted
  value in force (often the `0`), so 5-min averages showed `bat ≈ -120 W` against `sp ≈ -1000 W`
  and 1.1 kW import. 987-1 199 writes/h versus ~100/h on `main`.
- `silent serial nodes ignored: USB3` once, then **no** `answers now` and no `read cycle` warning for 2.5 h.
- Discharge never ran with 3 inverters under v0.27 (only charging), so the loop had never been
  exercised on the real plant before.

## Root causes
1. **Poll-thread self-deadlock (upstream v0.27.0 bug, `poll.rs::read_once`).**
   `match *self.family.lock().unwrap() { None => { … *self.family.lock().unwrap() = Some(f) } }`
   keeps the first guard alive for the whole `match`; the second `lock()` waits for itself. With
   `inverter_family = "auto"` the poll thread froze for good after the first successful probe.
   Consequences: the silent inverter was never re-probed (`poll_loop` is where re-probing lives),
   no inverter read cycles, and every readiness check that depends on `read_once` (our graceful
   wake gate) fell back to its 45 s timeout. Found with `gdb` (`poll` thread in
   `Mutex::lock_contended`, `poll.rs:970`). Never seen in HIL because the bench only drives a
   healthy bank and nothing waited for the poller.
2. **Control loop with no margin against plant dead time / gain.** The discharge loop acts every
   1-2 ticks with gain 0.9 (fast-step bypass after 1 tick). `plant_bench/sim_follow_loop_v027.py`
   shows it is stable only while the plant answers within ~1 tick with gain ≈ 1: with dead time
   ≥ 5 s, or gain ≥ 2, it limit-cycles, and `gain 2 / dead time 3 s` reproduces the exact
   `0 → -783 → -1766 → -1536` shape. A degraded 2-inverter bank on the real plant lands outside
   that margin; 3 healthy inverters (and the bench, τ = 0.65 s, gain 1) do not.
3. **Anti-windup rule applied at all times.** `effective_prev = 0 when prev < -150 && battery_w > -50`
   was meant for the post-wake warm-up but also fired whenever the CAN battery power lagged, which
   produced the `0 W` steps of the cycle.
4. **Write budget burned by the oscillation** (20/min), turning each rejection into a stale setpoint.
5. **Degraded bank was silent.** One uniform total is written to the answering inverters, per-phase
   control and confirmation (`confirmed_per_phase`) are lost, and nothing was logged.
6. **Derate as gain (minor).** `cell_derate_high_mv = 3300` scaled the follow loop's output
   (0.94-0.99 here, 0.75-0.9 further down an LFP plateau at 3.2 V), leaving a standing import of
   `(1-f)/f` of the load.

## Why the HIL bench missed it
Bench (`hil_plant_diff_3way.py`): 3 healthy inverters, `τ = 0.65 s`, gain 1, `mode = auto`,
`derate`/`sleep` off, no CAN, 20-30 s per scenario, binaries judged on mean grid error only. It never
had a silent inverter, a slow or strong plant, an auto-probe lock, or anything that waits for the
poller. Follow-ups listed in `CUSTOM_LCE_ROADMAP.md`.

## Fixes (this branch)
| # | Fix | Where |
|---|-----|-------|
| 1 | Release the `family` guard before storing the probe result; regression test (fails without the fix) | `poll.rs` |
| 2 | `FollowLoop`: waits for the effect of a write (≥ 25 % of the expected grid change, dead time over) and for the grid to settle (max 8 ticks), learns plant gain `k_hat` (divides the loop gain), halves the gain when write deltas alternate, uses the instant sample during steps | `policy.rs` |
| 3 | Cold-start anti-windup only during the 25 s post-ready window | `policy.rs` |
| 4 | Pacing keeps writes ≈ 1 per 2-4 ticks; a stronger/slower plant no longer burns the budget | `policy.rs` |
| 5 | Degraded bank reported after 60 s and every 10 min, "complete again" when it recovers; total-only confirmation counts as verified | `poll.rs`, `policy.rs` |
| 6 | In follow mode the discharge derate is a power cap, not a gain | `policy.rs` |

## Evidence the fix works
- `sim_follow_loop_v027.py`: baseline unstable in 31/60 plant cases (gain 0.7-3 × dead time 0-10 s ×
  τ 1/3 s), new loop in 5/60 (all dead time ≥ 8 s and gain ≥ 1.5). Load step +1.5 kW: back within
  ±100 W in ~9 s (baseline 7 s on a perfect plant, unstable from 4 s dead time).
- Unit tests: `follow_loop_is_stable_when_the_plant_is_stronger_and_slower_than_assumed` (the old
  pacing must reproduce the oscillation, the new one must converge), gain learning, effect gating,
  anti-windup scope, and the lock regression. 575/575 pass.
- HIL re-run with the fixed binary (`plant_bench/results/tier1_hil_results_v027_follow_loop_fix.json`):
  discharge, load steps, charge fuse balancing, hard spike and joint EV scenarios all stay within
  the old v0.27/v0.11 envelopes; readiness opens after 2 s (was 45 s).

## Not verified / open
- Why `USB3` was silent at the 07:59 wake (slow inverter boot vs hardware): the graceful-wake gate
  and a working re-probe now cover it, but it has not been seen on hardware again.
- The plant's real gain/dead time in the degraded state was inferred from the model, not measured.
- Not deployed. First live step should be a supervised discharge window with the log open.
- `main` (v0.11) has the same loop pacing as the pre-fix v0.27 (stable on 3 healthy inverters);
  porting `FollowLoop` there is optional.
