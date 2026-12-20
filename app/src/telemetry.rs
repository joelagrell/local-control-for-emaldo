// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Live device state, an event ring, and fan-out to subscribers (MQTT
// publisher, web SSE). Field semantics follow the hermes/Modbus map
// (docs/REGISTERS.md); unvalidated registers stay at their zero value and
// are additionally exposed raw under `raw` for the web UI.

use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Default, Serialize)]
pub struct PowerReading {
    pub import_w: f64,
    pub export_w: f64,
    /// + = importing
    pub net_w: f64,
    /// True when `net_w` was computed by `derive_load` (energy balance), not
    /// read directly. Derived values are recomputed on every update; direct
    /// readings are kept.
    #[serde(default)]
    pub derived: bool,
    /// Who produced this value: "mcu" (inverter/MCU power path), "meter"
    /// (b-sensor mirror), "sim". The meter only mirrors into `grid` while no
    /// fresher MCU/inverter reading exists (meter.rs).
    #[serde(default)]
    pub source: String,
    /// When `source` last wrote this value (UNIX s; 0 = never).
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BatteryState {
    pub soc_percent: f64,
    /// + = charging
    pub power_w: f64,
    pub voltage_v: f64,
    pub current_a: f64,
    pub temp_c: f64,
    pub soh_percent: f64,
    pub cycle_count: u32,
    pub remaining_wh: f64,
    pub capacity_wh: f64,
    pub modules: u32,
    /// Any pack reports its charge MOS open (BAK state block 6): the bank
    /// accepts no charge current until the MOS is re-asserted closed.
    pub charge_blocked: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct InverterState {
    pub index: u32,
    pub running: bool,
    pub mode: String,
    pub power_w: f64,
    pub frequency_hz: f64,
    pub dc_temp_c: f64,
    pub faults: Vec<String>,
}

/// Housekeeping-MCU sysfs snapshot (/sys/class/mcu/mcu1/*). Values are the
/// raw file contents; the encoding is vendor-specific and still being
/// validated (docs/REGISTERS.md).
#[derive(Clone, Debug, Default, Serialize)]
pub struct McuState {
    pub present: bool,
    pub inverter: Vec<String>,
    pub mcu_status: String,
    pub con_power: String,
    /// Additional read-only nodes (temperature, mcu_version, ...).
    pub extra: std::collections::BTreeMap<String, String>,
}

/// Phase-2 policy engine state (updated each policy tick).
#[derive(Clone, Debug, Default, Serialize)]
pub struct PolicyInfo {
    pub mode: String,
    /// Current computed setpoint in watts (+ = charge).
    pub setpoint_w: i32,
    pub reason: String,
    /// Plain-language version of `reason` for the web UI ("Charging —
    /// electricity is cheap right now"). Generated in policy.rs.
    #[serde(default)]
    pub summary: String,
    /// Measured housekeeping bleed (W the battery loses at setpoint 0,
    /// EMA). Feeds the optimizer's hold decisions; see policy.rs.
    #[serde(default)]
    pub self_consumption_w: f64,
    /// Cost-aware plan (present when mode = "optimize").
    pub plan: crate::optimizer::Plan,
    /// Active planner id ("greedy" | "dp" | a third-party id), from the
    /// config. Lets consumers tell "quick" from "optimal" when mode is
    /// optimize.
    #[serde(default)]
    pub planner: String,
    /// Confirmed per-phase battery power allocation mapped to grid phases
    /// `[L1, L2, L3]` in watts (`+` = charge, `-` = discharge). Used by the EV
    /// fuse regulator so asymmetric battery charge on L1/L2 is never subtracted
    /// as phantom house-load headroom on an uncharged heavy phase (e.g. L3).
    #[serde(default)]
    pub per_phase_w: [i32; 3],
}

/// Inverter sleep state (sleep.rs), driven by the optimizer's sleep slots.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SleepInfo {
    pub enabled: bool,
    /// Inverters are currently asserted off.
    pub sleeping: bool,
    /// Inverters have been switched on and are booting / waiting for Modbus ready.
    #[serde(default)]
    pub waking: bool,
    /// Pre-sleep drain: clamping setpoint to 0 W and waiting for confirmation before opening contactors.
    #[serde(default)]
    pub draining: bool,
    /// Remaining seconds in the anti-pendling grace period when a toggle is deferred (0 = none).
    #[serde(default)]
    pub grace_remaining_secs: u64,
    pub reason: String,
    pub since: u64,
}

/// Phase-2 write controller status.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ControlInfo {
    pub writes_enabled: bool,
    pub write_count: u64,
    pub last_result: String,
    /// Plain-language version of `last_result` for the web UI.
    #[serde(default)]
    pub last_plain: String,
    pub snapshot_taken: bool,
}

/// Read-only SocketCAN view of the DIN cabinet/BMS bus. Filled by the
/// listener in can.rs; battery entries are reassembled type-7 reports.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CanState {
    pub enabled: bool,
    pub iface: String,
    pub frames: u64,
    pub messages: u64,
    pub batteries: Vec<CanBattery>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CanBattery {
    pub cabinet: u8,
    pub position: u8,
    pub cell_count: u8,
    pub cell_min_mv: u16,
    pub cell_max_mv: u16,
    pub cell_avg_mv: u16,
    /// Decoded from the vendor BAK TLV (bak.parseBatteryBasicData).
    pub voltage_mv: u16,
    pub current_ma: i32,
    pub soc_percent: u16,
    /// Keep the BAK resolution internally without changing the pack API or MQTT keys.
    #[serde(skip)]
    pub soc_hundredths: Option<u16>,
    pub full_charge: u16,
    pub discharges: u16,
    pub health_percent: u16,
    pub temp_min_c: f64,
    pub temp_max_c: f64,
    /// BAK state block 6: charge MOS open — the pack refuses all charge
    /// current (discharge unaffected). Set by the packs after a power
    /// cycle until the vendor app / our poller re-asserts it closed.
    #[serde(default)]
    pub charge_mos_open: bool,
    /// BAK state block 6: pack is currently taking charge current.
    #[serde(default)]
    pub charging: bool,
    pub last_seen: u64,
}

/// Day-ahead price summary (Nordpool). Cached slots live in the price file;
/// this is the compact view for the UI / MQTT.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PricesState {
    pub enabled: bool,
    pub area: String,
    pub currency: String,
    pub today: String,
    pub tomorrow: Option<String>,
    pub updated_at: u64,
    pub today_mean_eur_mwh: Option<f64>,
    pub tomorrow_mean_eur_mwh: Option<f64>,
    pub slots: usize,
    /// Quarter-hour slots for the next 48 h. While tomorrow's day-ahead is
    /// unpublished, the tail is today's curve shifted +24 h, flagged
    /// `estimated`.
    pub next_slots: Vec<PriceSlot>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PriceSlot {
    pub start: u64,
    pub local_hhmm: String,
    pub eur_kwh: f64,
    /// Extrapolated from today (day-ahead not yet published), not confirmed.
    pub estimated: bool,
}

/// Own-model PV forecast summary.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SolarState {
    pub enabled: bool,
    pub latitude: f64,
    pub longitude: f64,
    pub kwp: f64,
    pub updated_at: u64,
    pub current_w: f64,
    pub peak_w: f64,
    pub today_kwh: f64,
    pub next_hours: Vec<SolarSlot>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SolarSlot {
    pub start: u64,
    pub local_hhmm: String,
    pub power_w: f64,
}

/// Grid/load energy meter (b-sensor) state and daily counters.
#[derive(Clone, Debug, Default, Serialize)]
pub struct MeterState {
    pub available: bool,
    pub updated_at: u64,
    pub voltage_v: [f64; 3],
    pub current_a: [f64; 3],
    /// Signed active power per phase, W (+ = import, - = export).
    #[serde(default)]
    pub power_w: [i32; 3],
    /// Grid import/export at the meter, W.
    pub import_w: f64,
    pub export_w: f64,
    /// Signed net (+ = import).
    pub net_w: f64,
    /// Smoothed net grid power over the last ~3 s (3 B-sensor samples), W (+ = import).
    #[serde(default)]
    pub net_w_avg: f64,
    /// Smoothed per-phase active power [L1, L2, L3] over the last ~3 s (3 B-sensor samples), W.
    /// Single filter layer (untouched by `SignalFilter`), resets on >300 W step.
    #[serde(default)]
    pub power_w_avg: [f64; 3],
    /// True once `power_w_avg` has been populated by at least one live B-sensor sample
    /// (distinguishes genuine `[0.0, 0.0, 0.0]` balanced phases from uninitialized default).
    #[serde(default)]
    pub power_w_avg_ready: bool,
    pub freq_hz: f64,
    /// Local day the counters cover.
    pub day: String,
    pub import_kwh: f64,
    pub export_kwh: f64,
}

/// Integrated daily energy counters (kWh, local midnight rollover) shown on the
/// Overview "Today" card.
#[derive(Clone, Debug, Default, Serialize)]
pub struct TodayEnergy {
    pub day: String,
    pub house_kwh: f64,
    pub ev_kwh: f64,
    pub grid_import_kwh: f64,
    pub grid_export_kwh: f64,
    /// `grid_import_kwh - grid_export_kwh` (+ = net imported).
    pub grid_net_kwh: f64,
    pub bat_charge_kwh: f64,
    pub bat_discharge_kwh: f64,
    /// `bat_charge_kwh - bat_discharge_kwh` (+ = net charged).
    pub bat_net_kwh: f64,
    pub pv_kwh: f64,
}

/// Built-in EV charger ("EV-gun") live telemetry & controller state.
#[derive(Clone, Debug, Default, Serialize)]
pub struct EvState {
    pub enabled: bool,
    pub online: bool,
    pub hw_version: String,
    pub sw_version: String,
    /// Raw EV-gun state (`0` = idle, `2` = charging).
    pub raw_state: u8,
    /// Raw IEC 61851 CP status (`3` = connected/ready, `5` = connected/paused, `6` = charging).
    pub cp_status: u8,
    /// Human-readable status: `"offline"` | `"disconnected"` | `"connected"` | `"paused"` | `"charging"`.
    pub status: String,
    pub plugged_in: bool,
    pub charging: bool,
    /// Currently configured max current reported by the EV-gun (`6..=16` A).
    pub max_ampere: u8,
    /// Target current computed by the load balancer (`0` = paused/blocked, `6..=16` = active).
    pub target_ampere: u8,
    /// Per-phase voltage (V) and current (A) reported by the EV-gun.
    pub voltage_v: [f64; 3],
    pub current_a: [f64; 3],
    /// Total EV charging power (W).
    pub power_w: f64,
    pub relay_temp_c: f64,
    pub pcb_temp_c: f64,
    /// Active EV mode (`"off"` | `"now"` | `"schedule"` | `"solar"`).
    pub mode: String,
    /// Human-readable reason for the current EV control decision.
    pub reason: String,
    pub updated_at: u64,
    /// Unix time until which the unmet part of `target_ampere` is reserved for the
    /// battery balancer. Armed when the car really starts drawing (or the target
    /// is raised while charging); never by the slot start or by start commands.
    #[serde(skip)]
    pub ramp_until: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct State {
    pub updated_at: u64,
    pub grid: PowerReading,
    pub battery: BatteryState,
    pub inverters: Vec<InverterState>,
    pub pv: PvState,
    pub load: PowerReading,
    /// Total inverter -> AC line output ("keep-on"/backup circuits), summed
    /// over all inverters. Vendor channel `KeepOn` = hermes
    /// `RetrieveOutputToLine`, register 0x0FBF of the 0x0FA0 block
    /// (docs/REGISTERS.md).
    #[serde(default)]
    pub keepon_w: f64,
    /// EV charging load (W) from the built-in EV-gun driver (`ev.power_w`).
    #[serde(default)]
    pub vehicle_w: f64,
    #[serde(default)]
    pub ev: EvState,
    pub mcu: McuState,
    pub can: CanState,
    pub prices: PricesState,
    pub solar: SolarState,
    pub meter: MeterState,
    #[serde(default)]
    pub today: TodayEnergy,
    pub faults: Vec<String>,
    pub policy: PolicyInfo,
    pub control: ControlInfo,
    #[serde(default)]
    pub sleep: SleepInfo,
    /// Raw register windows keyed by block name (e.g. "0x0fa0"),
    /// hex-encoded, for the web UI's raw-registers view and map validation.
    pub raw: BTreeMap<String, String>,
    /// Internal per-update bitmask indicating which physical power channels
    /// received a fresh hardware sample during `Store::update` (`SIG_*`).
    #[serde(skip)]
    pub(crate) dirty_signals: u8,
}

pub const SIG_BAT: u8 = 1 << 0;
pub const SIG_GRID: u8 = 1 << 1;
pub const SIG_LOAD: u8 = 1 << 2;
pub const SIG_PV: u8 = 1 << 3;
pub const SIG_VEH: u8 = 1 << 4;

#[derive(Clone, Debug, Default, Serialize)]
pub struct PvState {
    pub power_w: f64,
    pub mppts: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub time: u64,
    pub level: String,
    pub source: String,
    pub message: String,
}

/// Fill `state.load` from the energy balance when there is no direct inverter
/// load reading (0): pure household consumption = PV + grid(net,+import)
/// − battery (+charge ⇒ subtract, discharging ⇒ add) − vehicle (EV charging).
/// Call after battery, grid, or EV updates so all terms are current.
pub fn derive_load(st: &mut State) {
    // Recompute whenever load is not a direct inverter reading. A real
    // reading (derived=false and non-zero) is kept.
    if !st.load.derived && st.load.net_w != 0.0 {
        return;
    }
    let inv = st.pv.power_w + st.grid.net_w - st.battery.power_w - st.vehicle_w;
    // Sanity: the balance can only go this wrong when one input is stale or
    // misdecoded (a frozen grid value plus an 8 kW charge spike produced
    // -7.6 kW "load" live). Keep the previous value instead of publishing
    // nonsense; the next consistent update recomputes.
    if !(-2000.0..=50000.0).contains(&inv) {
        return;
    }
    st.load.net_w = inv;
    st.load.derived = true;
}

/// "Addition": the household load left over once the known sinks are
/// subtracted, per the owner's balance
/// Addition = Solar + Grid + Battery − (Vehicle + KeepOn) under this
/// driver's signs (+grid import, +battery charge ⇒ consumption terms move
/// load, charge is a sink): Addition = PV + Grid − Battery − Vehicle −
/// KeepOn. With `load` derived by `derive_load` this is
/// load − vehicle − keepon.
#[cfg(test)]
pub fn addition_w(st: &State) -> f64 {
    st.pv.power_w + st.grid.net_w - st.battery.power_w - st.vehicle_w - st.keepon_w
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 3-sample Median-of-3 + 3-sample Moving Average signal filter with fast
/// 2-sample step-confirm bypass. Eliminates single-sample `0 W` dropouts and
/// CAN/meter race glitches while keeping smooth values for Web UI, HA sensors,
/// and closed-loop control (instantaneous per-phase `meter.current_a` stays
/// unfiltered for >120% hard fuse spike protection).
#[derive(Clone, Debug, Default)]
pub struct SignalFilter {
    raw: [f64; 3],
    raw_len: usize,
    raw_idx: usize,
    ma: [f64; 3],
    ma_len: usize,
    ma_idx: usize,
    last_out: f64,
}

impl SignalFilter {
    pub fn push(&mut self, sample: f64) -> f64 {
        if !sample.is_finite() {
            return self.last_out;
        }
        if self.raw_len == 0 {
            self.raw = [sample; 3];
            self.raw_len = 1;
            self.raw_idx = 1;
            self.ma = [sample; 3];
            self.ma_len = 1;
            self.ma_idx = 1;
            self.last_out = sample;
            return sample;
        }
        let prev_raw = self.raw[(self.raw_idx + 2) % 3];
        self.raw[self.raw_idx] = sample;
        self.raw_idx = (self.raw_idx + 1) % 3;
        if self.raw_len < 3 {
            self.raw_len += 1;
        }
        // Median of the last 3 raw samples (or average of 2 when warming up).
        let med = if self.raw_len < 3 {
            (self.raw[0] + self.raw[1]) / 2.0
        } else {
            let mut s = self.raw;
            s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            s[1]
        };
        // Fast step-confirm bypass: if 2 consecutive raw samples agree on a real
        // >400 W jump away from the moving average, snap the MA window so real
        // load/charge steps aren't lagged.
        if (sample - self.last_out).abs() > 400.0
            && (prev_raw - self.last_out).abs() > 400.0
            && (sample - self.last_out).signum() == (prev_raw - self.last_out).signum()
        {
            self.ma = [med; 3];
            self.ma_len = 3;
            self.ma_idx = 0;
            self.last_out = (med * 10.0).round() / 10.0;
            return self.last_out;
        }
        self.ma[self.ma_idx] = med;
        self.ma_idx = (self.ma_idx + 1) % 3;
        if self.ma_len < 3 {
            self.ma_len += 1;
        }
        let avg = self.ma[..self.ma_len].iter().sum::<f64>() / self.ma_len as f64;
        self.last_out = (avg * 10.0).round() / 10.0;
        self.last_out
    }

    /// Median-of-3 only (no second moving average) — used for derived `load_w`
    /// whose inputs (`grid_w`, `battery_w`, `pv_w`) are already moving-averaged,
    /// avoiding double-filtering lag while still eliminating 1-tick async glitches.
    pub fn push_median_only(&mut self, sample: f64) -> f64 {
        if !sample.is_finite() {
            return self.last_out;
        }
        if self.raw_len == 0 {
            self.raw = [sample; 3];
            self.raw_len = 1;
            self.raw_idx = 1;
            self.last_out = (sample * 10.0).round() / 10.0;
            return self.last_out;
        }
        self.raw[self.raw_idx] = sample;
        self.raw_idx = (self.raw_idx + 1) % 3;
        if self.raw_len < 3 {
            self.raw_len += 1;
        }
        let med = if self.raw_len < 3 {
            (self.raw[0] + self.raw[1]) / 2.0
        } else {
            let mut s = self.raw;
            s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            s[1]
        };
        self.last_out = (med * 10.0).round() / 10.0;
        self.last_out
    }
}

#[derive(Clone, Debug, Default)]
struct SignalFilters {
    battery_w: SignalFilter,
    grid_w: SignalFilter,
    load_w: SignalFilter,
    pv_w: SignalFilter,
}

struct Inner {
    state: State,
    filters: SignalFilters,
    events: Vec<Event>,
    subs: Vec<SyncSender<State>>,
}

pub struct Store {
    inner: Mutex<Inner>,
}

impl Store {
    pub fn new() -> Arc<Store> {
        Arc::new(Store {
            inner: Mutex::new(Inner {
                state: State::default(),
                filters: SignalFilters::default(),
                events: Vec::new(),
                subs: Vec::new(),
            }),
        })
    }

    pub fn update(&self, f: impl FnOnce(&mut State)) -> State {
        let (st, subs) = {
            let mut g = self.inner.lock().unwrap();
            let prev_bat = g.state.battery.power_w;
            let prev_grid = g.state.grid.net_w;
            let prev_load = g.state.load.net_w;
            let prev_pv = g.state.pv.power_w;
            let prev_veh = g.state.vehicle_w;
            g.state.dirty_signals = 0;
            f(&mut g.state);
            let dirty = g.state.dirty_signals;
            g.state.dirty_signals = 0;

            let bat_updated =
                (dirty & SIG_BAT != 0) || (g.state.battery.power_w - prev_bat).abs() > 1e-6;
            let grid_updated =
                (dirty & SIG_GRID != 0) || (g.state.grid.net_w - prev_grid).abs() > 1e-6;
            let pv_updated =
                (dirty & SIG_PV != 0) || (g.state.pv.power_w - prev_pv).abs() > 1e-6;
            let veh_updated =
                (dirty & SIG_VEH != 0) || (g.state.vehicle_w - prev_veh).abs() > 1e-6;

            // Filter primary measured signals BEFORE deriving household load so
            // a rejected 1-tick `0 W` battery/grid dropout never leaks into
            // `load.net_w`, and genuine repeated samples flush old dropouts out
            // of the 3-sample median window even when `new_raw == prev_filtered`.
            if bat_updated {
                let raw = g.state.battery.power_w;
                g.state.battery.power_w = g.filters.battery_w.push(raw);
            }
            if grid_updated {
                let raw = g.state.grid.net_w;
                g.state.grid.net_w = g.filters.grid_w.push(raw);
            }
            if pv_updated {
                let raw = g.state.pv.power_w;
                g.state.pv.power_w = g.filters.pv_w.push(raw);
            }

            let direct_load_updated = (dirty & SIG_LOAD != 0)
                || (!g.state.load.derived && (g.state.load.net_w - prev_load).abs() > 1e-6);
            if direct_load_updated {
                let raw = g.state.load.net_w;
                g.state.load.net_w = g.filters.load_w.push_median_only(raw);
            } else if g.state.load.derived
                && (bat_updated || grid_updated || pv_updated || veh_updated)
            {
                derive_load(&mut g.state);
                let raw = g.state.load.net_w;
                g.state.load.net_w = g.filters.load_w.push_median_only(raw);
            }
            g.state.updated_at = now_unix();
            (g.state.clone(), g.subs.clone())
        };
        for s in subs {
            let _ = s.try_send(st.clone()); // slow consumer: drop, next update follows
        }
        st
    }

    pub fn current(&self) -> State {
        self.inner.lock().unwrap().state.clone()
    }

    /// Buffered(1) subscription; the channel disconnects when the receiver
    /// is dropped.
    pub fn subscribe(&self) -> Receiver<State> {
        let (tx, rx) = sync_channel(1);
        self.inner.lock().unwrap().subs.push(tx);
        rx
    }

    /// Append to the in-memory ring AND to stderr. The systemd unit sends
    /// stderr to `driver-stderr.log`, so every event is readable with
    /// `journalctl`-style tailing (and by anyone with SSH) without the web
    /// login — the ring alone made live debugging blind.
    pub fn add_event(&self, level: &str, source: &str, msg: impl Into<String>) {
        let msg = msg.into();
        eprintln!("{level} [{}] {msg}", source);
        let mut g = self.inner.lock().unwrap();
        g.events.push(Event {
            time: now_unix(),
            level: level.into(),
            source: source.into(),
            message: msg,
        });
        if g.events.len() > 200 {
            let drop = g.events.len() - 200;
            g.events.drain(..drop);
        }
    }

    pub fn events(&self) -> Vec<Event> {
        self.inner.lock().unwrap().events.clone()
    }
}


#[cfg(test)]
mod derive_load_tests {
    use super::*;

    #[test]
    fn load_accounts_for_battery_disregarding_order() {
        let mut st = State::default();
        // Meter/grid updates first, battery not yet known (0).
        st.grid.net_w = 579.0;
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 579.0); // grid only, so far
        // Battery arrives later (discharging -163.65 W). Derived load must
        // RECOMPUTE (this was the bug: it stayed 579).
        st.battery.power_w = -163.65;
        derive_load(&mut st);
        assert!((st.load.net_w - (579.0 + 163.65)).abs() < 0.01, "load {}", st.load.net_w);
    }

    #[test]
    fn direct_reading_is_kept() {
        let mut st = State::default();
        st.load.net_w = 500.0;
        st.load.derived = false; // direct inverter reading
        st.grid.net_w = 1000.0;
        st.battery.power_w = -200.0;
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 500.0); // not overwritten
    }

    #[test]
    fn charging_battery_is_subtracted() {
        let mut st = State::default();
        st.grid.net_w = 1000.0;
        st.battery.power_w = 400.0; // charging from grid
        derive_load(&mut st);
        assert!((st.load.net_w - 600.0).abs() < 0.01, "{}", st.load.net_w);
    }

    #[test]
    fn ev_charging_is_subtracted() {
        let mut st = State::default();
        st.grid.net_w = 7084.0;
        st.battery.power_w = 0.0;
        st.pv.power_w = 0.0;
        st.vehicle_w = 5447.0;
        derive_load(&mut st);
        assert!((st.load.net_w - 1637.0).abs() < 0.01, "{}", st.load.net_w);
    }

    #[test]
    fn addition_is_the_balance_residual() {
        // Live-like window: grid import 2021 W, battery charging 1222 W,
        // no PV, no keep-on, no EV => addition = household 799 W.
        let mut st = State::default();
        st.grid.net_w = 2021.0;
        st.battery.power_w = 1222.0;
        assert!((addition_w(&st) - 799.0).abs() < 0.01, "{}", addition_w(&st));
        // Keep-on and vehicle sinks subtract out.
        st.keepon_w = 150.0;
        st.vehicle_w = 3600.0;
        assert!((addition_w(&st) - (799.0 - 150.0 - 3600.0)).abs() < 0.01);
        // With PV producing, addition grows.
        st.keepon_w = 0.0;
        st.vehicle_w = 0.0;
        st.pv.power_w = 800.0;
        st.grid.net_w = -100.0; // exporting
        assert!((addition_w(&st) - (800.0 - 100.0 - 1222.0)).abs() < 0.01);
    }

    #[test]
    fn signal_filter_kills_zero_dropout_and_tracks_real_step() {
        let mut f = SignalFilter::default();
        // Steady 2000 W
        assert_eq!(f.push(2000.0), 2000.0);
        assert_eq!(f.push(2000.0), 2000.0);
        assert_eq!(f.push(2000.0), 2000.0);
        // Single-tick 0 W dropout glitch -> median keeps 2000 W with zero dip!
        assert_eq!(f.push(0.0), 2000.0);
        assert_eq!(f.push(2000.0), 2000.0);
        assert_eq!(f.push(2000.0), 2000.0);
        // Real drop to 0 W (2 consecutive samples) -> snaps immediately on sample 2
        assert_eq!(f.push(0.0), 2000.0);
        assert_eq!(f.push(0.0), 0.0);
        // Normal jitter smoothed by moving average
        let v1 = f.push(100.0);
        let v2 = f.push(130.0);
        let v3 = f.push(115.0);
        assert!(v1 >= 0.0 && v2 > v1 && (v3 - 76.7).abs() < 20.0, "{v1} {v2} {v3}");
    }

    #[test]
    fn store_flushes_rejected_dropout_and_filters_before_derive_load() {
        let store = Store::new();
        // Seed steady-state: house = 1500 W (grid = 0 W, battery = -1500 W discharging)
        for _ in 0..3 {
            store.update(|s| {
                s.grid.net_w = 0.0;
                s.battery.power_w = -1500.0;
                s.load.derived = true;
                s.dirty_signals |= SIG_GRID | SIG_BAT;
            });
        }
        assert_eq!(store.current().battery.power_w, -1500.0);
        assert_eq!(store.current().load.net_w, 1500.0);

        // Tick 4: 1-tick `0 W` raw battery dropout (even if caller called derive_load inside closure!).
        // Store::update must reject the `0 W` battery dropout FIRST and keep derived load at 1500 W.
        let st_drop1 = store.update(|s| {
            s.battery.power_w = 0.0;
            s.dirty_signals |= SIG_BAT;
            derive_load(s); // would have set load = 0 W if unfiltered!
        });
        assert_eq!(st_drop1.battery.power_w, -1500.0);
        assert_eq!(st_drop1.load.net_w, 1500.0);

        // Ticks 5 & 6: battery reports -1500 W again (same as prev_filtered = -1500 W!).
        // With SIG_BAT set, Store::update MUST still push -1500 W so the `0 W` dropout
        // is flushed out of the 3-sample median buffer.
        for _ in 0..2 {
            store.update(|s| {
                s.battery.power_w = -1500.0;
                s.dirty_signals |= SIG_BAT;
            });
        }

        // Tick 7: a second single-tick `0 W` dropout arrives -> must ALSO be rejected!
        let st_drop2 = store.update(|s| {
            s.battery.power_w = 0.0;
            s.dirty_signals |= SIG_BAT;
        });
        assert_eq!(st_drop2.battery.power_w, -1500.0);
        assert_eq!(st_drop2.load.net_w, 1500.0);
    }
}
