// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// B-sensor (energy meter) reader + grid/load energy counters.
//
// The meter is on the CH9344 adapter (/dev/ttyCH9344USB1 @ 9600, slave 1).
// Holding block 0x61 (12 regs) decodes as:
//   regs 0..2   voltage L1..L3   (0.1 V)
//   regs 3..5   current L1..L3   (0.01 A)
//   regs 6..8   active power L1..L3, i16 (W), + = import
//   regs 9..11  reactive power L1..L3, i16 (var)
// (Verified against the live unit 2026-11-25.)
//
// The vendor app holds the port continuously, so the driver samples it in a
// short windowed burst: open, read once, close. When the open fails (app has
// it) the sample is skipped and the previous value is kept.
//
// Grid import/export *energy* counters are integrated in the driver from the
// power samples (trapezoid by dt), because the meter's kWh register layout is
// not reliably known; integration also tolerates the vendor's own polling.

use crate::modbus;
use crate::rs485::open_raw;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};

pub const REG_POWER_BLOCK: u16 = 0x0061;
#[allow(dead_code)]
pub const REG_POWER_COUNT: u16 = 12; // 0x61..0x6C (V/I/P block)

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MeterReading {
    pub at: u64,
    pub voltage_v: [f64; 3],
    pub current_a: [f64; 3],
    /// Active power per phase, W (+ = import).
    pub power_w: [i32; 3],
    pub total_w: i32,
    /// Positive = import from grid.
    pub import_w: i32,
    pub export_w: i32,
    /// Grid frequency (from 0x0077, x0.01 Hz), 0 if not read.
    pub freq_hz: f64,
    /// Meter-reported total power (0x006A, signed), if read.
    pub total_reg_w: i32,
}

fn s16(x: u16) -> i32 {
    x as i16 as i32
}

/// Decode a 12-register power block (big-endian u16s).
pub fn decode_block(at: u64, regs: &[u16]) -> Option<MeterReading> {
    if regs.len() < 12 {
        return None;
    }
    let mut r = MeterReading {
        at,
        ..Default::default()
    };
    for i in 0..3 {
        r.voltage_v[i] = regs[i] as f64 / 10.0;
        r.current_a[i] = regs[3 + i] as f64 / 100.0;
        r.power_w[i] = s16(regs[6 + i]);
    }
    // 3-phase net metering (vector sum L1+L2+L3), matching Swedish/European
    // utility smart meters & Tibber Pulse so symmetric battery discharge
    // against asymmetric single-phase house loads does not accumulate
    // phantom simultaneous import + export.
    r.total_w = r.power_w.iter().sum();
    r.import_w = r.total_w.max(0);
    r.export_w = (-r.total_w).max(0);
    Some(r)
}

/// One windowed read of the meter. Returns None if the port is busy (vendor
/// app owns it) or the device does not answer.
pub fn read_once(port: &str, baud: u32, slave: u8, timeout_ms: u64) -> Option<MeterReading> {
    let mut p = open_raw(port, baud).ok()?;
    // Read 0x0061..0x0077 (23 regs): V/I/P, total power (0x6A), freq (0x77).
    let regs = modbus::read_registers(
        &mut p,
        modbus::FC_READ_HOLDING,
        slave,
        REG_POWER_BLOCK,
        23,
        Duration::from_millis(timeout_ms),
    )
    .ok()?;
    let words: Vec<u16> = regs
        .as_chunks::<2>().0.iter()
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    let mut r = decode_block(crate::telemetry::now_unix(), &words)?;
    // TotalPower at 0x6A -> index 9; GridFrequency at 0x77 -> index 22.
    if words.len() >= 10 {
        r.total_reg_w = s16(words[9]);
        if r.total_reg_w != 0 {
            r.import_w = r.total_reg_w.max(0);
            r.export_w = (-r.total_reg_w).max(0);
        }
    }
    if words.len() >= 23 {
        r.freq_hz = words[22] as f64 / 100.0;
    }
    Some(r)
}

/// Persistent daily energy counters (Wh). Rolled at local midnight.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Counters {
    /// Local date the counters belong to (YYYY-MM-DD).
    pub day: String,
    pub import_wh: f64,
    pub export_wh: f64,
    pub last_at: u64,
    /// Most recent reading (also shown in the UI / MQTT).
    pub reading: MeterReading,
    /// Daily house consumption (Wh, excluding EV charging).
    #[serde(default)]
    pub house_wh: f64,
    /// Daily EV charger consumption (Wh).
    #[serde(default)]
    pub ev_wh: f64,
    /// Daily battery energy charged (Wh).
    #[serde(default)]
    pub bat_charge_wh: f64,
    /// Daily battery energy discharged (Wh).
    #[serde(default)]
    pub bat_discharge_wh: f64,
    /// Daily solar PV production (Wh).
    #[serde(default)]
    pub pv_wh: f64,
    /// Last UNIX timestamp used for flow integration.
    #[serde(default)]
    pub flow_last_at: u64,
}

impl Counters {
    fn roll_if_needed(&mut self, now: u64, offset: i64) {
        let d = crate::timectl::date_string(now as i64, offset);
        if self.day != d {
            self.day = d;
            self.import_wh = 0.0;
            self.export_wh = 0.0;
            self.last_at = 0;
            self.house_wh = 0.0;
            self.ev_wh = 0.0;
            self.bat_charge_wh = 0.0;
            self.bat_discharge_wh = 0.0;
            self.pv_wh = 0.0;
            self.flow_last_at = 0;
        }
    }

    /// Integrate a new reading (trapezoid between last and current power).
    pub fn integrate(&mut self, r: &MeterReading, offset: i64) {
        self.roll_if_needed(r.at, offset);
        if self.last_at > 0 && r.at > self.last_at {
            let dt_h = (r.at - self.last_at) as f64 / 3600.0;
            // Cap dt to avoid a huge jump after a long gap (e.g. port busy).
            let dt_h = dt_h.min(0.25);
            let prev = &self.reading;
            let imp = (prev.import_w as f64 + r.import_w as f64) / 2.0;
            let exp = (prev.export_w as f64 + r.export_w as f64) / 2.0;
            self.import_wh += imp * dt_h;
            self.export_wh += exp * dt_h;
        }
        self.last_at = r.at;
        self.reading = r.clone();
    }

    /// Integrate house, EV, battery charge/discharge, and solar PV flows (Wh)
    /// over `dt` since the previous sample, rolling over at local midnight.
    pub fn integrate_flows(
        &mut self,
        now: u64,
        offset: i64,
        load_w: f64,
        ev_w: f64,
        bat_w: f64,
        pv_w: f64,
    ) {
        self.roll_if_needed(now, offset);
        if self.flow_last_at > 0 && now > self.flow_last_at {
            let dt_h = ((now - self.flow_last_at) as f64 / 3600.0).min(0.25);
            self.house_wh += load_w.max(0.0) * dt_h;
            self.ev_wh += ev_w.max(0.0) * dt_h;
            self.bat_charge_wh += bat_w.max(0.0) * dt_h;
            self.bat_discharge_wh += (-bat_w).max(0.0) * dt_h;
            self.pv_wh += pv_w.max(0.0) * dt_h;
        }
        self.flow_last_at = now;
    }

    /// On first boot after upgrading from an older `meter-counters.json` that
    /// only tracked grid import/export, seed today's house/EV/battery/PV Wh
    /// from today's 5-minute `history.jsonl` samples so the Overview "Today"
    /// card is immediately populated.
    pub fn seed_flows_from_history(&mut self, dir: &Path, now: u64, offset: i64) {
        let today = crate::timectl::date_string(now as i64, offset);
        if self.day != today {
            self.roll_if_needed(now, offset);
        }
        if self.house_wh > 0.0
            || self.ev_wh > 0.0
            || self.bat_charge_wh > 0.0
            || self.bat_discharge_wh > 0.0
            || self.pv_wh > 0.0
        {
            return;
        }
        let dt_h = crate::history::SAMPLE_SECS as f64 / 3600.0;
        for s in crate::history::load(dir) {
            if crate::timectl::date_string(s.t, offset) != today {
                continue;
            }
            self.house_wh += s.load.max(0.0) * dt_h;
            self.ev_wh += s.veh.max(0.0) * dt_h;
            self.bat_charge_wh += s.bat.max(0.0) * dt_h;
            self.bat_discharge_wh += (-s.bat).max(0.0) * dt_h;
            self.pv_wh += s.pv.max(0.0) * dt_h;
        }
        self.flow_last_at = now;
    }

    fn path(dir: &Path) -> std::path::PathBuf {
        dir.join("meter-counters.json")
    }

    pub fn load(dir: &Path) -> Counters {
        std::fs::read_to_string(Self::path(dir))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn store(&self, dir: &Path) {
        if let Ok(t) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(Self::path(dir), t);
        }
    }
}

/// Minimum interval between persisting `meter-counters.json` to eMMC flash
/// (except immediately on local day rollover), so 1 s polling does not wear
/// flash with 86 400 writes/day.
const COUNTER_STORE_INTERVAL: Duration = Duration::from_secs(30);

/// Background sampler: reads the meter every `interval_secs` (windowed),
/// integrates energy, and publishes grid/load + counters into telemetry.
pub fn start(
    dir: std::path::PathBuf,
    port: String,
    baud: u32,
    slave: u8,
    interval_secs: u64,
    tz_offset: i64,
    telem: std::sync::Arc<crate::telemetry::Store>,
) {
    std::thread::Builder::new()
        .name("meter".into())
        .spawn(move || {
            let mut counters = Counters::load(&dir);
            counters.seed_flows_from_history(&dir, crate::telemetry::now_unix(), tz_offset);
            let mut misses = 0u32;
            let mut avg_win: std::collections::VecDeque<f64> =
                std::collections::VecDeque::with_capacity(3);
            let mut phase_avg_win: [std::collections::VecDeque<f64>; 3] =
                std::array::from_fn(|_| std::collections::VecDeque::with_capacity(3));
            let mut last_store: Option<Instant> = None;
            let mut last_day = counters.day.clone();
            let period = Duration::from_secs(interval_secs.max(1));
            loop {
                let tick = Instant::now();
                match read_once(&port, baud, slave, 400) {
                    Some(r) => {
                        if misses >= 3 {
                            telem.add_event("info", "meter", format!("{port} available again"));
                        }
                        misses = 0;
                        counters.integrate(&r, tz_offset);
                        let raw_net = if r.total_reg_w != 0 {
                            r.total_reg_w as f64
                        } else {
                            r.total_w as f64
                        };
                        let net_w_avg = push_grid_avg(&mut avg_win, raw_net);
                        let power_w_avg: [f64; 3] = std::array::from_fn(|i| {
                            push_grid_avg(&mut phase_avg_win[i], r.power_w[i] as f64)
                        });
                        publish(&telem, &mut counters, &r, net_w_avg, power_w_avg, tz_offset);
                        let day_changed = counters.day != last_day;
                        if day_changed
                            || last_store.is_none_or(|t| t.elapsed() >= COUNTER_STORE_INTERVAL)
                        {
                            counters.store(&dir);
                            last_store = Some(Instant::now());
                            last_day = counters.day.clone();
                        }
                    }
                    None => {
                        misses += 1;
                        if misses == 3 {
                            telem.add_event(
                                "warn",
                                "meter",
                                format!("{port} not answering (vendor app owns it?) — keeping last counters"),
                            );
                        }
                    }
                }
                let sleep_for = period
                    .saturating_sub(tick.elapsed())
                    .max(Duration::from_millis(200));
                std::thread::sleep(sleep_for);
            }
        })
        .expect("spawn meter sampler");
}

/// Rolling 3-sample moving average (~3 s at 1 s B-sensor polling) of net grid
/// power. Resets immediately on a >180 W step so medium and large appliance
/// steps/ramp-downs get 1-tick response while small measurement jitter is smoothed.
fn push_grid_avg(win: &mut std::collections::VecDeque<f64>, sample: f64) -> f64 {
    if !win.is_empty() {
        let cur_avg = win.iter().sum::<f64>() / win.len() as f64;
        if (sample - cur_avg).abs() > 180.0 {
            win.clear();
        }
    }
    if win.len() >= 3 {
        win.pop_front();
    }
    win.push_back(sample);
    win.iter().sum::<f64>() / win.len() as f64
}

fn publish(
    telem: &crate::telemetry::Store,
    c: &mut Counters,
    r: &MeterReading,
    net_w_avg: f64,
    power_w_avg: [f64; 3],
    tz_offset: i64,
) {
    telem.update(|st| {
        let net_w = if r.total_reg_w != 0 { r.total_reg_w as f64 } else { r.total_w as f64 };
        st.meter = crate::telemetry::MeterState {
            available: true,
            updated_at: r.at,
            voltage_v: r.voltage_v,
            current_a: r.current_a,
            power_w: r.power_w,
            import_w: r.import_w as f64,
            export_w: r.export_w as f64,
            net_w,
            net_w_avg,
            power_w_avg,
            power_w_avg_ready: true,
            freq_hz: r.freq_hz,
            day: c.day.clone(),
            import_kwh: c.import_wh / 1000.0,
            export_kwh: c.export_wh / 1000.0,
        };
        // Always mirror the RS485 b-sensor into the main grid view: when
        // polling it is the authoritative 1 W-resolution grid meter (unlike
        // MCU snapshots which have grid_valid=false / grid_w=0 when no
        // internal CT is fitted).
        st.grid.import_w = r.import_w as f64;
        st.grid.export_w = r.export_w as f64;
        st.grid.net_w = net_w;
        st.grid.source = "meter".into();
        st.grid.updated_at = r.at;
        st.load.derived = true;
        st.dirty_signals |= crate::telemetry::SIG_GRID;
        // Integrate daily flows directly from the instantaneous 1 s B-sensor
        // vector-sum `net_w` and already-filtered battery/PV channels so energy
        // conservation holds without double-median bias.
        let raw_house_w = (st.pv.power_w + net_w - st.battery.power_w - st.vehicle_w).max(0.0);
        c.integrate_flows(
            r.at,
            tz_offset,
            raw_house_w,
            st.vehicle_w,
            st.battery.power_w,
            st.pv.power_w,
        );
        st.today = crate::telemetry::TodayEnergy {
            day: c.day.clone(),
            house_kwh: c.house_wh / 1000.0,
            ev_kwh: c.ev_wh / 1000.0,
            grid_import_kwh: c.import_wh / 1000.0,
            grid_export_kwh: c.export_wh / 1000.0,
            grid_net_kwh: (c.import_wh - c.export_wh) / 1000.0,
            bat_charge_kwh: c.bat_charge_wh / 1000.0,
            bat_discharge_kwh: c.bat_discharge_wh / 1000.0,
            bat_net_kwh: (c.bat_charge_wh - c.bat_discharge_wh) / 1000.0,
            pv_kwh: c.pv_wh / 1000.0,
        };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_live_block() {
        // regs from the live 0x61 read
        let regs = [2327u16, 2332, 2325, 255, 238, 308, 65501, 65493, 586, 507, 65048, 65180];
        let r = decode_block(1000, &regs).unwrap();
        assert!((r.voltage_v[0] - 232.7).abs() < 0.01);
        assert!((r.current_a[2] - 3.08).abs() < 0.01);
        assert_eq!(r.power_w, [-35, -43, 586]);
        assert_eq!(r.total_w, 508);
        assert_eq!(r.import_w, 508);
        assert_eq!(r.export_w, 0);
    }

    #[test]
    fn integration_and_rollover() {
        let mut c = Counters::default();
        let r1 = MeterReading {
            at: 1_000,
            import_w: 1000,
            export_w: 0,
            ..Default::default()
        };
        c.integrate(&r1, 3600);
        assert_eq!(c.import_wh, 0.0); // first sample sets baseline only
        let r2 = MeterReading {
            at: 1_000 + 1800, // 0.5 h later
            import_w: 1000,
            export_w: 0,
            ..Default::default()
        };
        c.integrate(&r2, 3600);
        // 0.5 h gap but dt is capped at 0.25 h -> 250 Wh
        assert!((c.import_wh - 250.0).abs() < 1.0, "wh {}", c.import_wh);
        // Export branch
        let r3 = MeterReading {
            at: 1_000 + 1800 + 3600,
            import_w: 0,
            export_w: 2000,
            ..Default::default()
        };
        c.integrate(&r3, 3600);
        assert!(c.export_wh > 0.0);
    }

    #[test]
    fn dt_cap_avoids_gaps() {
        let mut c = Counters::default();
        c.integrate(
            &MeterReading {
                at: 10_000,
                import_w: 1000,
                ..Default::default()
            },
            3600,
        );
        // 5 h gap: capped to 0.25 h
        c.integrate(
            &MeterReading {
                at: 10_000 + 5 * 3600,
                import_w: 1000,
                ..Default::default()
            },
            3600,
        );
        assert!(c.import_wh <= 250.0 + 1.0, "wh {}", c.import_wh);
    }

    #[test]
    fn publish_overrides_mcu_grid_and_derives_load() {
        let telem = crate::telemetry::Store::new();
        telem.update(|s| {
            s.grid.source = "mcu".into();
            s.grid.net_w = 0.0;
            s.grid.updated_at = 1000;
            s.battery.power_w = -800.0;
            s.load.net_w = 0.0;
            s.load.derived = false;
        });
        let r = MeterReading {
            at: 1002,
            import_w: 900,
            export_w: 0,
            total_w: 900,
            total_reg_w: 900,
            ..Default::default()
        };
        let mut c = Counters::default();
        publish(&telem, &mut c, &r, 900.0, [300.0, 300.0, 300.0], 0);
        let st = telem.current();
        assert_eq!(st.grid.source, "meter");
        assert_eq!(st.grid.net_w, 900.0);
        assert_eq!(st.meter.net_w_avg, 900.0);
        // house load = pv(0) + grid(900) - battery(-800) = 1700 W
        assert_eq!(st.load.net_w, 1700.0);
        assert!(st.load.derived);
    }

    #[test]
    fn today_flows_integrate_and_roll_at_midnight() {
        let mut c = Counters::default();
        // 2026-12-13 12:00:00 UTC (midday, well away from midnight)
        let t0 = 1797163200u64;
        c.integrate_flows(t0, 0, 1500.0, 0.0, 3000.0, 600.0);
        c.integrate_flows(t0 + 360, 0, 1500.0, 4500.0, 3000.0, 600.0); // 0.1 h
        assert!((c.house_wh - 150.0).abs() < 1e-6);
        assert!((c.ev_wh - 450.0).abs() < 1e-6);
        assert!((c.bat_charge_wh - 300.0).abs() < 1e-6);
        assert!((c.bat_discharge_wh - 0.0).abs() < 1e-6);
        assert!((c.pv_wh - 60.0).abs() < 1e-6);

        // Next 360 s (0.1 h) discharging -2000 W
        c.integrate_flows(t0 + 720, 0, 1000.0, 0.0, -2000.0, 0.0);
        assert!((c.bat_charge_wh - 300.0).abs() < 1e-6);
        assert!((c.bat_discharge_wh - 200.0).abs() < 1e-6);
        assert!(((c.bat_charge_wh - c.bat_discharge_wh) - 100.0).abs() < 1e-6);

        // Next day (rollover resets all daily counters cleanly)
        c.integrate_flows(t0 + 86400, 0, 500.0, 0.0, 0.0, 0.0);
        assert_eq!(c.house_wh, 0.0);
        assert_eq!(c.ev_wh, 0.0);
        assert_eq!(c.bat_charge_wh, 0.0);
        assert_eq!(c.bat_discharge_wh, 0.0);
        assert_eq!(c.pv_wh, 0.0);
    }

    #[test]
    fn grid_avg_smooths_jitter_and_resets_on_large_step() {
        let mut win = std::collections::VecDeque::new();
        assert!((push_grid_avg(&mut win, 100.0) - 100.0).abs() < 1e-6);
        assert!((push_grid_avg(&mut win, 130.0) - 115.0).abs() < 1e-6);
        assert!((push_grid_avg(&mut win, 100.0) - 110.0).abs() < 1e-6);
        // Window caps at 3 samples
        assert!((push_grid_avg(&mut win, 130.0) - 120.0).abs() < 1e-6);
        // Medium step (>180 W) resets window immediately
        assert!((push_grid_avg(&mut win, 340.0) - 340.0).abs() < 1e-6);
        assert_eq!(win.len(), 1);
        // Large step (>180 W) resets window immediately
        assert!((push_grid_avg(&mut win, 1800.0) - 1800.0).abs() < 1e-6);
        assert_eq!(win.len(), 1);
    }

    #[test]
    fn midnight_rollover_resets_last_at_cleanly() {
        let mut c = Counters::default();
        // 2026-12-13 23:59:59 UTC
        let r_prev = MeterReading {
            at: 1797206399,
            import_w: 3600,
            ..Default::default()
        };
        c.integrate(&r_prev, 0);
        // 2026-12-14 00:00:00 UTC: first sample of new day must establish baseline (0 Wh),
        // not credit the previous day's interval onto the new day.
        let r_new0 = MeterReading {
            at: 1797206400,
            import_w: 3600,
            ..Default::default()
        };
        c.integrate(&r_new0, 0);
        assert_eq!(c.day, "2026-12-14");
        assert_eq!(c.import_wh, 0.0);
        // 1 second later at 3600 W -> 1.0 Wh
        let r_new1 = MeterReading {
            at: 1797206401,
            import_w: 3600,
            ..Default::default()
        };
        c.integrate(&r_new1, 0);
        assert!((c.import_wh - 1.0).abs() < 1e-6);
    }
}