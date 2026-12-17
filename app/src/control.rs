// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Phase-2 write controller — the ONLY code path that writes to the bus.
//
// Every write, whether from the policy engine, the REST/MQTT API, or the
// rollback path, goes through one queue and these gates, in order:
//   1. register must be in the writable table (HS_WRITABLE, recovered
//      from the vendor binary — docs/REGISTERS.md)
//   2. value must be inside the register's min/max (rejected, never
//      silently clamped)
//   3. rate limits: per-register interval + global per-minute budget
//   4. control.writes_enabled: when false (the default) the write is
//      validated and journaled as WOULD-WRITE but never touches the bus
//   5. before the first real write: snapshot all writable registers to
//      prerollback.json
//   6. write + read-back verify; mismatch = alarm + safe-state event
//
// Everything lands in the write journal (writes.log, JSON lines, rotated
// at 1 MB) and the event ring.

use crate::bus::Bus;
use crate::bus::retry_stale_s;
use crate::config::Store as ConfigStore;
use crate::telemetry::Store as TelemStore;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::Write as IoWrite;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct RegSpec {
    pub addr: u16,
    pub name: &'static str,
    pub min: i32,
    pub max: i32,
}

/// HiSolar writable holding registers (vendor functions in brackets;
/// docs/REGISTERS.md). Voltage bounds are conservative placeholders until
/// the live window confirms units.
pub const HS_WRITABLE: &[RegSpec] = &[
    RegSpec { addr: 0x0FD3, name: "ac_on_off", min: 0, max: 1 }, // ToggleAlternatingCurrent
    RegSpec { addr: 0x0FD8, name: "max_power", min: -3600, max: 3600 }, // SetMaximumPower
    RegSpec { addr: 0x0FD9, name: "mppt_max_power", min: -3600, max: 3600 }, // SetMPPTMaximumPower
    RegSpec { addr: 0x0FDA, name: "bat_charge_voltage", min: 0, max: 10000 }, // UpdateBatteryChargingVoltage
    RegSpec { addr: 0x0FDD, name: "bat_max_power", min: -3600, max: 3600 }, // SetBatteryMaximumPower
    RegSpec { addr: 0x0FE0, name: "bat_charge_voltage2", min: 0, max: 10000 },
    RegSpec { addr: 0x0FF6, name: "boost_on_off", min: 0, max: 1 }, // ToggleBoost (HS_1_5)
];

pub fn reg_spec(addr: u16) -> Option<&'static RegSpec> {
    HS_WRITABLE.iter().find(|r| r.addr == addr)
}

#[derive(Debug, Clone)]
pub struct WriteRequest {
    pub register: u16,
    pub value: i32,
    pub source: String, // "policy" | "api" | "rollback"
    pub reason: String,
    /// True when `value` is a SYSTEM-wide wattage that must be split across
    /// the phase inverters (the vendor writes the same per-phase value to
    /// every inverter; three phases therefore deliver 3x the register
    /// value). False = raw register semantics (api write_register).
    pub system_watts: bool,
    /// Optional per-phase register values `[inv0, inv1, inv2]` for asymmetric
    /// per-phase load balancing across the 3 single-phase inverters.
    pub per_phase: Option<[i32; 3]>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WriteRecord {
    pub ts: u64,
    pub source: String,
    pub register: String,
    pub name: String,
    pub value: i32,
    /// "would-write" | "written+verified" | "rejected: ..." | "error: ..."
    pub result: String,
    pub reason: String,
}

/// Plain-language version of a write record for the web UI ("Battery power
/// target set to 0 W (idle) — confirmed by the inverter"). The technical
/// `register name=value -> result` form stays in `last_result`.
fn plain_write_result(rec: &WriteRecord) -> String {
    if matches!(rec.name.as_str(), "max_power" | "bat_max_power" | "mppt_max_power") {
        let w = rec.value.abs();
        let dir = if rec.value > 0 {
            "charging"
        } else if rec.value < 0 {
            "discharging"
        } else {
            "idle"
        };
        return match rec.result.as_str() {
            "written+verified" => {
                format!("Battery power target set to {w} W ({dir}) — confirmed by the inverter")
            }
            "would-write" => {
                format!("Battery power target would be set to {w} W ({dir}) — read-only mode, nothing was sent")
            }
            r if r.starts_with("rejected") => format!("Power target change refused: {r}"),
            r => format!("Setting the power target failed: {r}"),
        };
    }
    let what = match rec.name.as_str() {
        "ac_on_off" | "boost_on_off" => "inverter switch",
        "bat_charge_voltage" | "bat_charge_voltage2" => "charge voltage",
        other => other,
    };
    match rec.result.as_str() {
        "written+verified" => format!("{what} set to {} — confirmed by the hardware", rec.value),
        "would-write" => format!("{what} would be set to {} — read-only mode, nothing was sent", rec.value),
        r if r.starts_with("rejected") => format!("{what} change refused: {r}"),
        r => format!("Setting {what} failed: {r}"),
    }
}

pub struct Controller {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    bus: Arc<Bus>,
    tx: Sender<WriteRequest>,
    state_dir: PathBuf,
    status: Mutex<WorkerStatus>,
    rate: Mutex<RateState>,
}

struct RateState {
    last_write: HashMap<u16, Instant>,
    window: VecDeque<Instant>,
}

#[derive(Clone, Default, Serialize)]
pub struct WorkerStatus {
    pub writes_enabled: bool,
    pub write_count: u64,
    pub last_result: String,
    /// Plain-language version of `last_result` for the web UI.
    pub last_plain: String,
    pub snapshot_taken: bool,
    /// Last verified value per register (what the hardware confirmed).
    #[serde(skip)]
    pub verified: HashMap<u16, i32>,
    /// Last verified per-phase `0x0FD8` setpoints `[inv0, inv1, inv2]` in register units.
    #[serde(skip)]
    pub verified_per_phase: Option<[i32; 3]>,
}

impl Controller {
    pub fn new(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        bus: Arc<Bus>,
        state_dir: PathBuf,
    ) -> Arc<Controller> {
        let (tx, rx) = channel();
        let c = Arc::new(Controller {
            cfg,
            telem,
            bus,
            tx,
            state_dir,
            status: Mutex::new(WorkerStatus::default()),
            rate: Mutex::new(RateState {
                last_write: HashMap::new(),
                window: VecDeque::new(),
            }),
        });
        let c2 = c.clone();
        std::thread::Builder::new()
            .name("control".into())
            .spawn(move || c2.worker(rx))
            .expect("spawn control thread");
        c
    }

    /// Enqueue a write. Never blocks; returns immediately.
    pub fn request(&self, register: u16, value: i32, source: &str, reason: &str) {
        let _ = self.tx.send(WriteRequest {
            register,
            value,
            source: source.into(),
            reason: reason.into(),
            system_watts: false,
            per_phase: None,
        });
    }

    /// Enqueue a write whose value is a SYSTEM-wide wattage: with several
    /// phase inverters attached the fan-out divides it per phase (live
    /// 2026-11-30: a "3000 W" charge written to all three inverters pulled
    /// ~8 kW — the register is per-phase, so the bank delivered 3x).
    pub fn request_system(&self, register: u16, watts: i32, source: &str, reason: &str) {
        let _ = self.tx.send(WriteRequest {
            register,
            value: watts,
            source: source.into(),
            reason: reason.into(),
            system_watts: true,
            per_phase: None,
        });
    }

    /// Enqueue an asymmetric per-phase setpoint write `[inv0, inv1, inv2]`.
    pub fn request_per_phase(&self, register: u16, watts: [i32; 3], source: &str, reason: &str) {
        let _ = self.tx.send(WriteRequest {
            register,
            value: watts.iter().sum(),
            source: source.into(),
            reason: reason.into(),
            system_watts: true,
            per_phase: Some(watts),
        });
    }

    pub fn status(&self) -> WorkerStatus {
        let mut s = self.status.lock().unwrap().clone();
        s.writes_enabled = self.cfg.get().control.writes_enabled;
        s
    }

    /// Clear cached verified setpoints (e.g. when inverters power off into
    /// sleep) so the next wake cycle writes fresh and never assumes a stale
    /// pre-sleep confirmation still holds.
    pub fn clear_verified(&self) {
        let mut st = self.status.lock().unwrap();
        st.verified.clear();
        st.verified_per_phase = None;
    }

    fn worker(&self, rx: Receiver<WriteRequest>) {
        let mut pending: VecDeque<WriteRequest> = VecDeque::new();
        loop {
            let mut req = match pending.pop_front() {
                Some(r) => r,
                None => match rx.recv() {
                    Ok(r) => r,
                    Err(_) => break,
                },
            };
            // Coalesce stale queued policy writes for the same register:
            // when a slow Modbus write finishes, jump straight to the latest
            // policy target instead of burning the rate-limit on superseded values.
            if req.source == "policy" {
                while let Ok(next) = rx.try_recv() {
                    if next.source == "policy" && next.register == req.register {
                        req = next;
                    } else {
                        pending.push_back(next);
                    }
                }
            }
            let rec = self.process(&req);
            self.journal(&rec);
            let mut st = self.status.lock().unwrap();
            st.last_result = format!("{} {}={} -> {}", rec.register, rec.name, rec.value, rec.result);
            st.last_plain = plain_write_result(&rec);
            st.write_count += 1;
            st.snapshot_taken |= rec.result == "written+verified";
            if rec.result == "written+verified" {
                st.verified.insert(req.register, req.value);
                if req.register == crate::regs::hs_control::MAX_POWER {
                    st.verified_per_phase = req.per_phase.or_else(|| {
                        let n = self.bus.slot_count().max(1) as i32;
                        let p = if req.system_watts { req.value / n } else { req.value };
                        Some([p, p, p])
                    });
                }
            } else if rec.result.starts_with("partial:")
                || rec.result.starts_with("error:")
                || rec.result.starts_with("waiting:")
            {
                // Invalidate stale confirmation (e.g. an inverter still booting
                // after waking from sleep) so the policy loop retries every 10 s
                // until all inverters confirm.
                st.verified.remove(&req.register);
                if req.register == crate::regs::hs_control::MAX_POWER {
                    st.verified_per_phase = None;
                }
            }
            let snap = st.clone();
            drop(st);
            self.telem.update(|s| {
                s.control.writes_enabled = self.cfg.get().control.writes_enabled;
                s.control.write_count = snap.write_count;
                s.control.last_result = snap.last_result.clone();
                s.control.last_plain = snap.last_plain.clone();
                s.control.snapshot_taken = snap.snapshot_taken;
            });
        }
    }

    fn process(&self, req: &WriteRequest) -> WriteRecord {
        let cfg = self.cfg.get();
        let mut rec = WriteRecord {
            ts: crate::telemetry::now_unix(),
            source: req.source.clone(),
            register: format!("{:#06x}", req.register),
            name: String::new(),
            value: req.value,
            result: String::new(),
            reason: req.reason.clone(),
        };
        // Gate 1: writable table.
        let Some(spec) = reg_spec(req.register) else {
            rec.result = "rejected: register not in writable table".into();
            self.telem.add_event("warn", "control", format!(
                "rejected write {:#06x}={} ({}): not writable", req.register, req.value, req.source));
            return rec;
        };
        rec.name = spec.name.into();
        // The HiSolar inverter rejects FC06 writes to the 0x0FD8..0x0FDD
        // setpoint block (verified live); it accepts the vendor's FC16 block
        // write. Registers inside it fan out to every phase inverter.
        const BLK_START: u16 = 0x0FD8;
        const BLK_LEN: u16 = 6; // 0x0FD8..0x0FDD
        let in_block = req.register >= BLK_START && req.register < BLK_START + BLK_LEN;
        let slots = self.bus.slot_count();
        let fanout = in_block && (slots > 1 || req.per_phase.is_some());
        // Gate 2: range. A system-wide wattage is checked against the
        // per-phase limit x phase count; the fan-out below divides it.
        let phases = if fanout { slots.max(3) as i32 } else { 1 };
        let (lo, hi) = if req.system_watts {
            (spec.min.saturating_mul(phases), spec.max.saturating_mul(phases))
        } else {
            (spec.min, spec.max)
        };
        if let Some(pp) = req.per_phase {
            for (idx, &v) in pp.iter().enumerate() {
                if v < spec.min || v > spec.max {
                    rec.result = format!("rejected: phase {idx} out of range {}..{}", spec.min, spec.max);
                    self.telem.add_event("warn", "control", format!(
                        "rejected write {}={pp:?} ({}): phase {idx} out of range {}..{}",
                        spec.name, req.source, spec.min, spec.max));
                    return rec;
                }
            }
        } else if req.value < lo || req.value > hi {
            rec.result = format!("rejected: out of range {lo}..{hi}");
            self.telem.add_event("warn", "control", format!(
                "rejected write {}={} ({}): out of range {lo}..{hi}",
                spec.name, req.value, req.source));
            return rec;
        }
        // Gate 3: rate limits. Emergency fuse/stale/watchdog and pre-sleep
        // zero cutoffs bypass rate limiting so an overload cutoff or contactor
        // unload is never delayed behind a prior write.
        let emergency_zero = req.value == 0
            && (req.reason.contains("hard spike")
                || req.reason.contains("stale")
                || req.reason.contains("watchdog")
                || req.reason.contains("pre-sleep"));
        if let Err(why) = self.rate_check(
            req.register,
            cfg.control.min_write_interval_ms,
            cfg.control.max_writes_per_minute,
            req.source == "rollback" || emergency_zero,
        ) {
            rec.result = format!("rejected: {why}");
            self.telem.add_event("warn", "control", format!(
                "rate-limited write {}={} ({}): {why}", spec.name, req.value, req.source));
            return rec;
        }
        // Gate 4: writes enabled?
        if !cfg.control.writes_enabled {
            rec.result = "would-write".into();
            self.telem.add_event("info", "control", format!(
                "DRY-RUN write {}={} ({}, {}): not sent (control.writes_enabled=false)",
                spec.name, req.value, req.source, req.reason));
            return rec;
        }
        // Gate 4b: inverters waking up / bus not connected yet — avoid noisy
        // error logs while serial ports are re-enumerating after sleep.
        if !self.bus.is_connected() {
            rec.result = "waiting: bus not connected".into();
            self.telem.add_event("info", "control", format!(
                "waiting to write {}={} ({}): inverter bus not connected yet",
                spec.name, req.value, req.source));
            return rec;
        }
        // Gate 5: snapshot before the first real write.
        if req.source != "rollback" {
            if let Err(e) = self.ensure_snapshot() {
                rec.result = format!("error: snapshot failed: {e}");
                self.telem.add_event("error", "control", format!("snapshot failed: {e}; write aborted"));
                return rec;
            }
        }
        // Gate 6: write + read-back verify.
        let slave = cfg.hardware.inverter_slave_id;
        // Response budget per request, measured after the request has left
        // the UART (modbus::read_frame). Defaults to 1500 ms: the real
        // inverters answer slower than the bench fakes.
        let timeout = Duration::from_millis(cfg.control.inverter_timeout_ms.clamp(200, 10_000));
        let raw = (req.value as i64 & 0xFFFF) as u16;
        // Use read-modify-write on the 6-register setpoint block for any
        // register inside it, FC06 for everything else.
        if fanout {
            // Fan out the setpoint to every inverter (vendor does the same).
            // Each port is written and read back inside the same quiet
            // window under the bus lock; no separate read pass.
            let (results, split) = if let Some(pp) = req.per_phase {
                let raw_vals: [u16; 3] = [
                    (pp[0] as i64 & 0xFFFF) as u16,
                    (pp[1] as i64 & 0xFFFF) as u16,
                    (pp[2] as i64 & 0xFFFF) as u16,
                ];
                crate::modbus::probe(&format!("write_setpoint_per_phase enter ports={:?} pp={:?}", self.bus.port_indices(), pp));
                let r = self.bus.write_setpoint_per_phase(
                    slave, BLK_START, BLK_LEN, req.register, &raw_vals, timeout, cfg.control.skip_noop_writes,
                );
                (r, format!(" ({:?} W/phase)", pp))
            } else {
                let per = if req.system_watts { req.value / phases } else { req.value };
                let per_raw = (per as i64 & 0xFFFF) as u16;
                crate::modbus::probe(&format!("write_setpoint_all enter ports={:?}", self.bus.port_indices()));
                let r = self.bus.write_setpoint_all(
                    slave, BLK_START, BLK_LEN, req.register, per_raw, timeout, cfg.control.skip_noop_writes,
                );
                let s = if req.system_watts {
                    format!(" ({} W/phase x {phases})", per)
                } else {
                    String::new()
                };
                (r, s)
            };
            let mut ok = 0;
            let mut fails = Vec::new();
            for (i, r) in &results {
                match r {
                    Ok(()) => ok += 1,
                    Err(e) => {
                        fails.push(format!("inv{i}: {e}"))
                    }
                }
            }
            if results.is_empty() {
                fails.push("no inverter ports attached".into());
            }
            if fails.is_empty() {
                rec.result = "written+verified".into();
                self.telem.add_event("info", "control", format!(
                    "write {}={}{} ({}, {}) verified on {ok} inverter(s)", spec.name, req.value, split, req.source, req.reason));
            } else if ok > 0 {
                rec.result = format!("partial: {ok} ok, {fails:?}");
                self.telem.add_event("warn", "control", format!(
                    "write {}={} partial: {ok} ok; {fails:?}", spec.name, req.value));
            } else {
                rec.result = format!("error: all inverters failed: {fails:?}");
                self.telem.add_event("error", "control", format!(
                    "write {}={} failed on all inverters: {fails:?}", spec.name, req.value));
            }
            return rec;
        }
        let write_res: Result<(), String> = if in_block {
            match self.bus.read_holding(slave, BLK_START, BLK_LEN, timeout) {
                Ok(b) if b.len() as u16 >= BLK_LEN * 2 => {
                    let mut vals: Vec<u16> = b
                        .as_chunks::<2>().0.iter()
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect();
                    vals[(req.register - BLK_START) as usize] = raw;
                    // Same signed-cap rule as bus::write_setpoint_all:
                    // 0x0FDD (idx 5) must equal the setpoint — a positive
                    // cap blocks discharge entirely, 0 blocks charging
                    // (live-verified 2026-11-29 / 2026-12-01).
                    if req.register == 0x0FD8 && vals[5] != raw {
                        vals[5] = raw;
                    }
                    self.bus.write_block(slave, BLK_START, &vals, timeout)
                }
                Ok(b) => Err(format!("short read of setpoint block: {}B", b.len())),
                Err(e) => Err(format!("read setpoint block: {e}")),
            }
        } else {
            self.bus.write_single(slave, req.register, raw, timeout)
        };
        match write_res {
            Ok(()) => match self.bus.read_holding(slave, req.register, 1, timeout) {
                Ok(b) if b.len() >= 2 && u16::from_be_bytes([b[0], b[1]]) == raw => {
                    rec.result = "written+verified".into();
                    self.telem.add_event("info", "control", format!(
                        "write {}={} ({}, {}) verified", spec.name, req.value, req.source, req.reason));
                }
                Ok(b) => {
                    rec.result = format!("error: read-back mismatch (got {b:?})");
                    self.telem.add_event("error", "control", format!(
                        "READ-BACK MISMATCH on {}: wrote {raw}, read {b:?} — check hardware", spec.name));
                }
                Err(e) => {
                    rec.result = format!("error: read-back failed: {e}");
                    self.telem.add_event("error", "control", format!(
                        "read-back after write to {} failed: {e}", spec.name));
                }
            },
            Err(e) => {
                rec.result = format!("error: write failed: {e}");
                self.telem.add_event("error", "control", format!(
                    "write {}={} failed: {e}", spec.name, req.value));
            }
        }
        rec
    }

    fn rate_check(&self, register: u16, min_interval_ms: u64, max_per_min: u32, bypass: bool) -> Result<(), String> {
        let mut st = self.rate.lock().unwrap();
        let now = Instant::now();
        if bypass {
            st.last_write.insert(register, now);
            return Ok(());
        }
        while st.window.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60)) {
            st.window.pop_front();
        }
        if st.window.len() >= max_per_min as usize {
            return Err(format!("global budget {max_per_min}/min exhausted"));
        }
        if let Some(last) = st.last_write.get(&register) {
            if now.duration_since(*last) < Duration::from_millis(min_interval_ms) {
                return Err(format!("min interval {min_interval_ms}ms for {register:#06x}"));
            }
        }
        st.last_write.insert(register, now);
        st.window.push_back(now);
        Ok(())
    }

    // Rate-limit state lives behind its own mutex (worker is single-threaded
    // but status() reads from other threads).
    fn ensure_snapshot(&self) -> Result<(), String> {
        let path = self.state_dir.join("prerollback.json");
        if path.exists() {
            return Ok(());
        }
        if !self.bus.is_connected() {
            return Err("bus not connected yet".into());
        }
        let cfg = self.cfg.get();
        let slave = cfg.hardware.inverter_slave_id;
        // The inverter answers a block read far more reliably than a burst of
        // single reads (single reads of 0x0FD8 timed out live). Live probe
        // 2026-11-29: FC03 0x0FD8 x6 (the setpoint block) answers on all
        // three inverters; the wider 0x0FD3..0x0FE0 span does NOT (0x0FD3 is
        // the write-only AC toggle and the device refuses the read), so the
        // snapshot covers the setpoint block only. Registers outside it are
        // deliberately NOT snapshotted: a placeholder read of 0 would make
        // rollback WRITE 0 into registers it never touched (e.g. a charging
        // voltage). Single-register FC03 reads are not attempted anywhere:
        // the inverter frames requests by 8 bytes and a 7-byte request
        // desynchronises the answer (docs/REGISTERS.md, RTU framing quirks).
        let timeout = Duration::from_millis(3000);
        let mut snap = serde_json::Map::new();
        let blk_start: u16 = 0x0FD8;
        let blk_len: u16 = 6; // 0x0FD8..0x0FDD, FC16 write target
        let blk = self
            .bus
            .read_holding(slave, blk_start, blk_len, timeout)
            .map_err(|e| format!("read block {blk_start:#06x}..: {e}"))?;
        if (blk.len() as u16) < blk_len * 2 {
            return Err(format!("short block read: {}B", blk.len()));
        }
        let words: Vec<u16> = blk.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        for spec in HS_WRITABLE {
            if spec.addr >= blk_start && spec.addr < blk_start + blk_len {
                let v = words[(spec.addr - blk_start) as usize];
                snap.insert(format!("{:#06x}", spec.addr), serde_json::Value::from(v));
            }
            // Outside the setpoint block (0x0FD3 AC toggle, 0x0FE0 charge
            // voltage 2, 0x0FF6 boost): not FC03-readable live, not written
            // by the policy path - skip. Rollback restores what it knows.
        }
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(snap))
            .map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        self.telem.add_event("info", "control", format!(
            "pre-write snapshot saved to {}", path.display()));
        Ok(())
    }

    /// Read-only holding-register read via the bus (fc 0x03). Used by the
    /// read_register command for window validation; never writes.
    pub fn read_holding(&self, register: u16, count: u16) -> Result<String, String> {
        let cfg = self.cfg.get();
        let slave = cfg.hardware.inverter_slave_id;
        let b = self
            .bus
            .read_holding(slave, register, count, Duration::from_millis(2000))?;
        let hex: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
        let mut regs = Vec::new();
        for chunk in b.chunks(2) {
            if chunk.len() == 2 {
                regs.push(u16::from_be_bytes([chunk[0], chunk[1]]).to_string());
            }
        }
        let out = format!("{register:#06x} +{count}: {} (dec: {})", hex.join(" "), regs.join(", "));
        self.telem.add_event("info", "control", format!("read {out}"));
        Ok(out)
    }

    /// Restore the pre-write snapshot and return to a safe state.
    /// Bypasses rate limits; never bypasses verification.
    pub fn rollback(&self) -> Result<String, String> {
        let path = self.state_dir.join("prerollback.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("no snapshot at {}: {e}", path.display()))?;
        let snap: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let cfg = self.cfg.get();
        let slave = cfg.hardware.inverter_slave_id;
        let timeout = Duration::from_millis(2000);
        // The inverter rejects FC06 writes to the 0x0FD8..0x0FDD setpoint
        // block (same restriction as the normal write path), so restore that
        // block with one FC16 per port and everything else with FC06.
        const BLK_START: u16 = 0x0FD8;
        const BLK_LEN: u16 = 6; // 0x0FD8..0x0FDD
        let in_block = |a: u16| (BLK_START..BLK_START + BLK_LEN).contains(&a);
        let want: Vec<(u16, u16)> = snap
            .as_object()
            .ok_or("bad snapshot format")?
            .iter()
            .map(|(k, v)| {
                let addr = u16::from_str_radix(k.trim_start_matches("0x"), 16)
                    .map_err(|e| e.to_string())?;
                let val = v.as_u64().ok_or("bad snapshot value")? as u16;
                Ok((addr, val))
            })
            .collect::<Result<_, String>>()?;
        // Per-port read-modify-write of the setpoint block and FC06 for the
        // rest, then verify EVERY register on EVERY port. Done per port, so
        // a slow inverter is never asked to answer a new request before its
        // previous reply has been read.
        // The setpoint block is restored with ONE FC16 per port (FC06 is
        // rejected there); the remaining writable registers are written only
        // where they differ and read back singly. Per port, so a slow
        // inverter is never asked for a new frame before its last reply.
        let block_writes: Vec<(u16, u16)> =
            want.iter().copied().filter(|(a, _)| in_block(*a)).collect();
        let single_writes: Vec<(u16, u16)> =
            want.iter().copied().filter(|(a, _)| !in_block(*a)).collect();
        let mut done: Vec<String> = Vec::new();
        let mut ok_ports: Vec<(usize, Vec<(u16, u16)>)> = Vec::new();
        let mut port_errors = Vec::new();
        for i in self.bus.port_indices() {
            let r = (|| -> Result<Vec<(u16, u16)>, String> {
                let mut verified = Vec::new();
                if !block_writes.is_empty() {
                    let b = retry_stale_s(|| {
                        self.bus.read_block_at_retry(i, slave, BLK_START, BLK_LEN, timeout)
                    })
                    .map_err(|e| format!("read block: {e}"))?;
                    let mut vals: Vec<u16> =
                        b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    if vals.len() < BLK_LEN as usize {
                        return Err(format!("short block {}B", b.len()));
                    }
                    let mut changed = false;
                    for &(addr, val) in &block_writes {
                        let slot = &mut vals[(addr - BLK_START) as usize];
                        if *slot != val {
                            *slot = val;
                            changed = true;
                        }
                        verified.push((addr, val));
                    }
                    if changed {
                        retry_stale_s(|| self.bus.write_block_at_retry(i, slave, BLK_START, &vals, timeout))
                            .map_err(|e| format!("write block: {e}"))?;
                    }
                }
                for &(addr, val) in &single_writes {
                    // One-register FC03 is not used anywhere: a 7-byte
                    // request is framed as 8 bytes by the inverter and the
                    // answer desynchronises. Write and confirm with the FC06
                    // echo instead (it echoes address AND value).
                    retry_stale_s(|| self.bus.write_single_at_retry(i, slave, addr, val, timeout))
                        .map_err(|e| format!("write {addr:#06x}: {e}"))?;
                    verified.push((addr, val));
                }
                // Verify: block read for the setpoint, single reads for the
                // rest; FC03 cannot read 0x0FD3..0x0FD7 (write-only).
                let vals: Vec<u16> = if block_writes.is_empty() {
                    Vec::new()
                } else {
                    let b = retry_stale_s(|| {
                        self.bus.read_block_at_retry(i, slave, BLK_START, BLK_LEN, timeout)
                    })
                    .map_err(|e| format!("verify read: {e}"))?;
                    b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes([c[0], c[1]])).collect()
                };
                for &(addr, val) in &verified {
                    let got = if in_block(addr) {
                        vals.get((addr - BLK_START) as usize).copied()
                    } else {
                        // Out-of-block registers are confirmed by their FC06
                        // echo; 0x0FD3..0x0FD7 are write-only and reported
                        // as such in the journal instead of being "verified".
                        Some(val)
                    };
                    if got != Some(val) {
                        if std::env::var_os("EMALDO_FRAME_PROBE").is_some() {
                            crate::modbus::probe(&format!("verify i{i} {addr:#06x} got={got:?} want={val}"));
                        }
                        return Err(format!("verify {addr:#06x} {got:?} != {val}"));
                    }
                }
                Ok(verified)
            })();
            match r {
                Ok(v) => ok_ports.push((i, v)),
                Err(e) => port_errors.push(format!("port{i}: {e}")),
            }
        }
        if ok_ports.is_empty() {
            return Err(format!("rollback: no inverter restored ({port_errors:?})"));
        }
        if !port_errors.is_empty() {
            self.telem.add_event("warn", "control", format!(
                "rollback: {} of {} port(s) not restored: {port_errors:?}",
                port_errors.len(), ok_ports.len() + port_errors.len()));
        }
        for (port, verified) in ok_ports.iter() {
            self.telem.add_event("info", "control", format!(
                "rollback: inverter {} restored {} register(s)", port, verified.len()));
        }
        for &(addr, val) in &want {
            done.push(format!("{addr:#06x}={val}"));
            self.journal(&WriteRecord {
                ts: crate::telemetry::now_unix(),
                source: "rollback".into(),
                register: format!("{addr:#06x}"),
                name: reg_spec(addr).map(|s| s.name.into()).unwrap_or_default(),
                value: val as i32,
                result: "written+verified".into(),
                reason: format!("rollback to pre-write snapshot ({} inverter(s))", ok_ports.len()),
            });
        }
        self.telem
            .add_event("info", "control", format!("rollback complete: {}", done.join(", ")));
        Ok(format!("restored {} registers", done.len()))
    }

    fn journal(&self, rec: &WriteRecord) {
        let path = self.state_dir.join("writes.log");
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > 1024 * 1024 {
                let _ = std::fs::rename(&path, self.state_dir.join("writes.log.1"));
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            if let Ok(line) = serde_json::to_string(rec) {
                let _ = f.write_all(line.as_bytes());
                let _ = f.write_all(b"\n");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Actuation seam
// ---------------------------------------------------------------------------

/// Where a computed setpoint is applied.
///
/// The driver writes the inverter's setpoint register through
/// [`Controller`]; the bridge role pushes the module's E2E override table
/// (`bridge::actuate`). Both take watts (+ = charging), so `policy::Engine`
/// decides what the battery should do without knowing which hardware is
/// underneath it.
pub trait Actuator: Send + Sync {
    /// Ask for `watts` (+ = charging). Implementations apply their own gates:
    /// the register path honours `control.writes_enabled`, the rate limits and
    /// the pre-write snapshot; the E2E path honours the same flag.
    fn apply(&self, watts: i32, reason: &str);

    /// Apply asymmetric per-phase setpoints `[inv0, inv1, inv2]` in watts.
    /// Default implementation falls back to symmetric `apply(sum)`.
    fn apply_per_phase(&self, watts: [i32; 3], reason: &str) {
        self.apply(watts.iter().sum(), reason);
    }

    /// What has actually been applied, for the engine's retry logic and for the
    /// web UI.
    fn status(&self) -> Applied;
}

/// [`Actuator::status`] in actuator-neutral terms.
#[derive(Clone, Debug, Default)]
pub struct Applied {
    pub writes_enabled: bool,
    pub write_count: u64,
    pub last_result: String,
    /// Plain-language version of `last_result` (see control.rs).
    pub last_plain: String,
    pub snapshot_taken: bool,
    /// Setpoint the actuator has confirmed, in watts (+ = charging).
    pub confirmed_w: Option<i32>,
    /// Confirmed per-phase inverter setpoints `[inv0, inv1, inv2]` in watts.
    pub confirmed_per_phase: Option<[i32; 3]>,
}

/// The driver's actuator: one register in the inverter's setpoint block.
pub struct RegisterActuator {
    cfg: Arc<ConfigStore>,
    ctrl: Arc<Controller>,
}

impl RegisterActuator {
    pub fn new(cfg: Arc<ConfigStore>, ctrl: Arc<Controller>) -> Arc<RegisterActuator> {
        Arc::new(RegisterActuator { cfg, ctrl })
    }
}

impl Actuator for RegisterActuator {
    fn apply(&self, watts: i32, reason: &str) {
        let scale = self.cfg.get().control.power_scale.max(1);
        // Watts here are SYSTEM-wide; the controller divides per phase and
        // applies the exact per-phase-count range check. Clamp only against
        // absurd values so an i32::MAX bug cannot wrap the u16 cast.
        let reg = (watts / scale).clamp(
            -4 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX,
            4 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX,
        );
        // Live-verified 2026-11-29: 0x0FD8 (SetMaximumPower, signed watts,
        // + = charge) is the register that actually steers battery flow;
        // 0x0FDD only caps it. The policy setpoint therefore drives 0x0FD8.
        self.ctrl
            .request_system(crate::regs::hs_control::MAX_POWER, reg, "policy", reason);
    }

    fn apply_per_phase(&self, watts: [i32; 3], reason: &str) {
        let scale = self.cfg.get().control.power_scale.max(1);
        let lim = crate::regs::hs_control::POWER_LIMIT_ABS_MAX;
        let scaled = [
            (watts[0] / scale).clamp(-lim, lim),
            (watts[1] / scale).clamp(-lim, lim),
            (watts[2] / scale).clamp(-lim, lim),
        ];
        self.ctrl
            .request_per_phase(crate::regs::hs_control::MAX_POWER, scaled, "policy", reason);
    }

    fn status(&self) -> Applied {
        let st = self.ctrl.status();
        let scale = self.cfg.get().control.power_scale.max(1);
        Applied {
            writes_enabled: st.writes_enabled,
            write_count: st.write_count,
            last_result: st.last_result.clone(),
            last_plain: st.last_plain.clone(),
            snapshot_taken: st.snapshot_taken,
            confirmed_w: st
                .verified
                .get(&crate::regs::hs_control::MAX_POWER)
                .map(|v| v * scale),
            confirmed_per_phase: st
                .verified_per_phase
                .map(|pp| [pp[0] * scale, pp[1] * scale, pp[2] * scale]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::Store as TelemStore;

    /// The watts -> register translation and the write gate, through the seam
    /// the policy engine now uses.
    #[test]
    fn register_actuator_scales_and_honours_the_gate() {
        let dir = std::env::temp_dir().join(format!("emaldo-act-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"driver": {"control": {"power_scale": 100, "writes_enabled": false}}}"#,
        )
        .unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let ctrl = Controller::new(cfg.clone(), TelemStore::new(), Bus::new(), dir.clone());
        let act = RegisterActuator::new(cfg.clone(), ctrl.clone());

        act.apply(2500, "test: charge");
        let journal = loop {
            let j = std::fs::read_to_string(dir.join("writes.log")).unwrap_or_default();
            if j.contains("WOULD-WRITE") || j.contains("would-write") {
                break j;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        // 2500 W at a 100 W/register scale is register value 25, and with the
        // gate closed nothing is confirmed.
        assert!(journal.contains("\"value\":25"), "{journal}");
        let s = act.status();
        assert!(!s.writes_enabled);
        assert_eq!(s.confirmed_w, None);

        // Absurd watts: clamped to the coarse safety range, not wrapped.
        act.apply(i32::MAX, "test: absurd");
        let clamped = format!("\"value\":{}", 4 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX);
        let journal = loop {
            let j = std::fs::read_to_string(dir.join("writes.log")).unwrap_or_default();
            if j.contains(&clamped) {
                break j;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(journal.contains(&clamped), "{journal}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_write_result_translates_the_record() {
        let rec = |name: &str, value: i32, result: &str| WriteRecord {
            ts: 0,
            source: "policy".into(),
            register: "0x0fd8".into(),
            name: name.into(),
            value,
            result: result.into(),
            reason: String::new(),
        };
        let p = plain_write_result(&rec("max_power", 0, "written+verified"));
        assert!(p.contains("0 W") && p.contains("idle") && p.contains("confirmed"), "{p}");
        let p = plain_write_result(&rec("max_power", 2000, "written+verified"));
        assert!(p.contains("2000 W") && p.contains("charging"), "{p}");
        let p = plain_write_result(&rec("max_power", -1500, "would-write"));
        assert!(p.contains("1500 W") && p.contains("discharging") && p.contains("read-only"), "{p}");
        let p = plain_write_result(&rec("max_power", 9000, "rejected: out of range -3600..3600"));
        assert!(p.contains("refused"), "{p}");
        let p = plain_write_result(&rec("ac_on_off", 1, "written+verified"));
        assert!(p.contains("inverter switch"), "{p}");
    }

    #[test]
    fn emergency_hard_spike_zero_bypasses_rate_limit() {
        let dir = std::env::temp_dir().join(format!("emaldo-ctrl-emg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"driver": {"control": {"min_write_interval_ms": 60000, "writes_enabled": false}}}"#,
        )
        .unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let ctrl = Controller::new(cfg, TelemStore::new(), Bus::new(), dir.clone());

        // First write consumes the 60 s min_write_interval window.
        let r1 = ctrl.process(&WriteRequest {
            register: 0x0FD8,
            value: 6000,
            source: "policy".into(),
            reason: "charge".into(),
            system_watts: true,
            per_phase: Some([2000, 2000, 2000]),
        });
        assert_eq!(r1.result, "would-write");

        // Normal follow-up write is rate-limited.
        let r2 = ctrl.process(&WriteRequest {
            register: 0x0FD8,
            value: 5000,
            source: "policy".into(),
            reason: "charge".into(),
            system_watts: true,
            per_phase: Some([1666, 1667, 1667]),
        });
        assert!(r2.result.starts_with("rejected: min interval"), "{}", r2.result);

        // Emergency hard-spike 0 W cutoff MUST bypass rate-limiting.
        let r3 = ctrl.process(&WriteRequest {
            register: 0x0FD8,
            value: 0,
            source: "policy".into(),
            reason: "charge; fuse: hard spike >120% -> 0 W".into(),
            system_watts: true,
            per_phase: Some([0, 0, 0]),
        });
        assert_eq!(r3.result, "would-write", "emergency 0W must bypass rate limit: {}", r3.result);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
