// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Shared Modbus bus. The HiSolar unit has up to three inverters, one per
// CH9344 port (A=USB3, B=USB0, C=USB2 per the vendor CLI flags), each an
// independent Modbus RTU slave-1 line. The poller owns the connection
// lifecycle (attach on connect, detach on loss); the controller fails
// cleanly with "bus not connected" when a port is down.
//
// A single `Bus` can hold several ports: index 0 is the *primary* (the
// one the poller reads for telemetry and the controller writes by
// default); `all_*` methods fan out to every attached inverter for
// setpoints, since the vendor app writes the same setpoint to all three.

use crate::modbus::{self, ModbusError};
use crate::serial::SerialPort;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Per-port decoded blocks plus per-port errors from one poll sweep.
pub type SweepResult = (Vec<(String, String)>, Vec<(usize, String)>);

pub struct Bus {
    ports: Mutex<Vec<Option<SerialPort>>>,
    /// Latched `true` after a full poll sweep succeeds on the slow block
    /// (`0x0FA0`) while every responding inverter fails the optional fast
    /// block (`0x0FAF`), avoiding repeated 2 s timeouts holding the bus lock.
    skip_fast_block: AtomicBool,
}

impl Bus {
    pub fn new() -> Arc<Bus> {
        Arc::new(Bus {
            ports: Mutex::new(Vec::new()),
            skip_fast_block: AtomicBool::new(false),
        })
    }

    /// Attach the single (primary) port, replacing everything.
    pub fn attach(&self, port: SerialPort) {
        self.skip_fast_block.store(false, Ordering::Relaxed);
        *self.ports.lock().unwrap() = vec![Some(port)];
    }

    /// Attach a set of ports (index 0 = primary). Missing ones are skipped
    /// by the caller (pass only successfully opened ports in order).
    #[allow(dead_code)]
    pub fn attach_all(&self, ports: Vec<SerialPort>) {
        self.skip_fast_block.store(false, Ordering::Relaxed);
        *self.ports.lock().unwrap() = ports.into_iter().map(Some).collect();
    }

    /// Attach fixed-index port slots (1:1 with `hardware.inverter_ports`), keeping
    /// `None` at any slot that has not booted yet so phase-to-inverter mapping
    /// (`phase_map`) never shifts onto the wrong grid phase.
    pub fn attach_slots(&self, slots: Vec<Option<SerialPort>>) {
        self.skip_fast_block.store(false, Ordering::Relaxed);
        *self.ports.lock().unwrap() = slots;
    }

    /// Attach a newly woken inverter port into its fixed slot `idx`.
    pub fn set_slot(&self, idx: usize, port: SerialPort) {
        self.skip_fast_block.store(false, Ordering::Relaxed);
        let mut guard = self.ports.lock().unwrap();
        if idx >= guard.len() {
            guard.resize_with(idx + 1, || None);
        }
        guard[idx] = Some(port);
    }

    /// Total number of configured slots (connected + pending).
    pub fn slot_count(&self) -> usize {
        self.ports.lock().unwrap().len()
    }

    pub fn detach(&self) {
        self.ports.lock().unwrap().clear();
    }

    #[allow(dead_code)] // window tooling
    pub fn is_connected(&self) -> bool {
        self.ports.lock().unwrap().iter().any(|p| p.is_some())
    }

    /// Number of attached ports.
    /// Indices of the attached ports (primary first), so callers can walk
    /// them one at a time.
    pub fn port_indices(&self) -> Vec<usize> {
        let guard = self.ports.lock().unwrap();
        guard
            .iter()
            .enumerate()
            .filter(|(_, p)| p.is_some())
            .map(|(i, _)| i)
            .collect()
    }

    pub fn len(&self) -> usize {
        self.ports.lock().unwrap().iter().filter(|p| p.is_some()).count()
    }

    fn with_port<T>(
        &self,
        f: impl FnOnce(&mut SerialPort) -> Result<T, ModbusError>,
    ) -> Result<T, String> {
        let mut guard = self.ports.lock().unwrap();
        let port = guard
            .iter_mut()
            .find_map(|p| p.as_mut())
            .ok_or_else(|| "bus not connected".to_string())?;
        f(port).map_err(|e| e.to_string())
    }

    /// Run `f` against port `idx` (primary-first order). Per-port helpers
    /// below take the same lock as everything else, so an op is atomic
    /// against the poller; `read_block_all` returns port indices that the
    /// write helpers can be pointed at one at a time.
    fn with_port_at<T>(
        &self,
        idx: usize,
        f: impl FnOnce(&mut SerialPort) -> Result<T, ModbusError>,
    ) -> Result<T, String> {
        let mut guard = self.ports.lock().unwrap();
        let port = guard
            .get_mut(idx)
            .and_then(|p| p.as_mut())
            .ok_or_else(|| format!("bus port {idx} not connected"))?;
        f(port).map_err(|e| e.to_string())
    }

    pub fn read_holding(
        &self,
        slave: u8,
        addr: u16,
        count: u16,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        self.with_port(|p| modbus::read_registers(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout))
    }

    pub fn write_single(
        &self,
        slave: u8,
        addr: u16,
        value: u16,
        timeout: Duration,
    ) -> Result<(), String> {
        self.with_port(|p| modbus::write_single_register(p, slave, addr, value, timeout))
    }

    pub fn write_block(
        &self,
        slave: u8,
        addr: u16,
        values: &[u16],
        timeout: Duration,
    ) -> Result<(), String> {
        self.with_port(|p| modbus::write_multiple_registers(p, slave, addr, values, timeout))
    }

    /// Read the slow (+ optional fast) input blocks on EVERY attached inverter
    /// concurrently via `std::thread::scope`. Returns one `(slow, fast)` hex
    /// pair per port index (in port order), and a list of per-port errors.
    ///
    /// If the optional `fast` block (`0x0FAF`) fails on every port that answered
    /// `slow` (`0x0FA0`), `skip_fast_block` is latched so subsequent sweeps do
    /// not hold the bus lock for a 2 s timeout on unsupported firmware.
    pub fn read_all_inverters(
        &self,
        slave: u8,
        slow: (u16, u16),
        fast: (u16, u16),
        timeout: Duration,
    ) -> SweepResult {
        let skip_fast = self.skip_fast_block.load(Ordering::Relaxed);
        let mut guard = self.ports.lock().unwrap();
        let mut out = Vec::with_capacity(guard.len());
        let mut errs = Vec::new();
        let mut slow_ok = 0usize;
        let mut fast_ok = 0usize;

        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(guard.len());
            for (i, slot) in guard.iter_mut().enumerate() {
                let Some(port) = slot.as_mut() else {
                    continue;
                };
                let handle = s.spawn(move || {
                    // Per port: one quiet-wait, then slow (and optional fast)
                    // block back to back on this independent UART.
                    //
                    // FC03, not FC04: the HiSolar inverter is read by the vendor
                    // firmware through an RTU client that only implements
                    // FC03/06/16 (docs/REGISTERS.md, binary-verified).
                    retry_stale_port(port, |port| {
                        let a = modbus::read_registers_quiet(
                            port,
                            modbus::FC_READ_HOLDING,
                            slave,
                            slow.0,
                            slow.1,
                            timeout,
                        );
                        match a {
                            Err(e) => Err(e),
                            Ok(sb) => {
                                let f = if skip_fast {
                                    None
                                } else {
                                    Some(modbus::read_registers(
                                        port,
                                        modbus::FC_READ_HOLDING,
                                        slave,
                                        fast.0,
                                        fast.1,
                                        timeout,
                                    ))
                                };
                                Ok((sb, f))
                            }
                        }
                    })
                });
                handles.push((i, handle));
            }

            for (i, h) in handles {
                let pair = match h.join() {
                    Ok(r) => r,
                    Err(_) => {
                        errs.push((i, "reader thread panicked".into()));
                        continue;
                    }
                };
                match pair {
                    Ok((sb, Some(Ok(fb)))) => {
                        slow_ok += 1;
                        fast_ok += 1;
                        out.push((hex(&sb), hex(&fb)));
                    }
                    Ok((sb, Some(Err(fe)))) => {
                        slow_ok += 1;
                        // Slow block in, fast block not: report the port as read
                        // with an empty fast window. Live 2026-11-29: the
                        // 0x0FAF x18 tier answers neither FC03 nor FC04 on this
                        // unit - auto-skipped on subsequent sweeps.
                        errs.push((i, format!("fast block: {fe}")));
                        out.push((hex(&sb), String::new()));
                    }
                    Ok((sb, None)) => {
                        slow_ok += 1;
                        out.push((hex(&sb), String::new()));
                    }
                    Err(e) => {
                        errs.push((i, e.to_string()));
                    }
                }
            }
        });

        if !skip_fast && slow_ok > 0 && fast_ok == 0 {
            self.skip_fast_block.store(true, Ordering::Relaxed);
        }
        (out, errs)
    }

    /// FC03 block read from one port by index.
    #[allow(dead_code)]
    pub fn read_block_at(
        &self,
        idx: usize,
        slave: u8,
        addr: u16,
        count: u16,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        // Quiet first: called standalone (controller), so the port may have
        // a poll reply still arriving from the last cycle.
        self.with_port_at(idx, |p| modbus::read_registers_quiet(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout))
    }

    /// FC16 block write to one port by index.
    pub fn read_block_at_retry(
        &self,
        idx: usize,
        slave: u8,
        addr: u16,
        count: u16,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        self.with_port_at(idx, |p| {
            retry_stale_port(p, |p| modbus::read_registers_fast(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout))
        })
    }

    /// `write_block_at` with the port-level stale retry (drain + re-ask).
    pub fn write_block_at_retry(
        &self,
        idx: usize,
        slave: u8,
        addr: u16,
        values: &[u16],
        timeout: Duration,
    ) -> Result<(), String> {
        self.with_port_at(idx, |p| {
            retry_stale_port(p, |p| modbus::write_multiple_registers(p, slave, addr, values, timeout))
        })
    }

    /// `write_single_at` with the port-level stale retry.
    pub fn write_single_at_retry(
        &self,
        idx: usize,
        slave: u8,
        addr: u16,
        value: u16,
        timeout: Duration,
    ) -> Result<(), String> {
        self.with_port_at(idx, |p| {
            retry_stale_port(p, |p| modbus::write_single_register(p, slave, addr, value, timeout))
        })
    }

    #[allow(dead_code)]
    pub fn write_block_at(
        &self,
        idx: usize,
        slave: u8,
        addr: u16,
        values: &[u16],
        timeout: Duration,
    ) -> Result<(), String> {
        self.with_port_at(idx, |p| modbus::write_multiple_registers(p, slave, addr, values, timeout))
    }

    /// FC06 single write to one port by index.
    #[allow(dead_code)]
    pub fn write_single_at(
        &self,
        idx: usize,
        slave: u8,
        addr: u16,
        value: u16,
        timeout: Duration,
    ) -> Result<(), String> {
        self.with_port_at(idx, |p| modbus::write_single_register(p, slave, addr, value, timeout))
    }

    /// FC03 single-register read from one port by index.
    ///
    /// NOT used for a single register: a 1-register request is 7 bytes and
    /// the inverter frames it as 8, which desynchronises the answer. Kept
    /// for multi-register callers only.
    #[allow(dead_code)]
    pub fn read_holding_at(
        &self,
        idx: usize,
        slave: u8,
        addr: u16,
        count: u16,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        self.with_port_at(idx, |p| modbus::read_registers_quiet(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout))
    }

    /// Write FC16 `0x0FD3 = 1` (`ToggleAlternatingCurrent`) to every attached
    /// inverter concurrently so the built-in EV-gun board receives AC power.
    /// Returns `(ok_count, per_port_errors)`.
    pub fn enable_ac_output_all(
        &self,
        slave: u8,
        timeout: Duration,
    ) -> (usize, Vec<(usize, String)>) {
        const REG_TOGGLE_AC: u16 = 0x0FD3;
        let mut guard = self.ports.lock().unwrap();
        let mut ok = 0usize;
        let mut errs = Vec::new();
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(guard.len());
            for (i, slot) in guard.iter_mut().enumerate() {
                let Some(port) = slot.as_mut() else {
                    errs.push((i, "port not connected yet".into()));
                    continue;
                };
                let handle = s.spawn(move || {
                    retry_stale_port(port, |p| {
                        modbus::write_multiple_registers(p, slave, REG_TOGGLE_AC, &[1u16], timeout)
                    })
                });
                handles.push((i, handle));
            }
            for (i, h) in handles {
                match h.join() {
                    Ok(Ok(())) => ok += 1,
                    Ok(Err(e)) => errs.push((i, e.to_string())),
                    Err(_) => errs.push((i, "ac-enable thread panicked".into())),
                }
            }
        });
        (ok, errs)
    }

    /// Write an FC16 block to the setpoint on EVERY attached inverter in
    /// parallel (one scoped thread per independent UART port): FC03 block
    /// read -> FC16 write. The whole fan-out runs under the single bus lock,
    /// so the poller can never interleave its own frames with an in-flight
    /// write on any port. Returns per-port results `(index, ok|error)` in
    /// port order.
    #[allow(clippy::too_many_arguments)]
    pub fn write_setpoint_all(
        &self,
        slave: u8,
        blk_start: u16,
        blk_len: u16,
        reg: u16,
        value: u16,
        timeout: Duration,
        skip_noop: bool,
    ) -> Vec<(usize, Result<(), String>)> {
        let n = self.slot_count().max(1);
        let vals = vec![value; n];
        self.write_setpoint_per_phase(slave, blk_start, blk_len, reg, &vals, timeout, skip_noop)
    }

    /// Write an FC16 setpoint block with per-port values (`values[i]` for port `i`)
    /// concurrently across all connected inverter UARTs via `std::thread::scope`.
    #[allow(clippy::too_many_arguments)]
    pub fn write_setpoint_per_phase(
        &self,
        slave: u8,
        blk_start: u16,
        blk_len: u16,
        reg: u16,
        values: &[u16],
        timeout: Duration,
        skip_noop: bool,
    ) -> Vec<(usize, Result<(), String>)> {
        let mut guard = self.ports.lock().unwrap();
        let mut out = Vec::with_capacity(guard.len());
        let idx = (reg - blk_start) as usize;
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(guard.len());
            for (i, slot) in guard.iter_mut().enumerate() {
                let Some(port) = slot.as_mut() else {
                    out.push((i, Err("port not connected yet".into())));
                    continue;
                };
                let value = values.get(i).copied().unwrap_or(0);
                let handle = s.spawn(move || -> Result<(), String> {
                    let b = retry_stale_port(port, |p| {
                        modbus::read_registers_quiet(
                            p,
                            modbus::FC_READ_HOLDING,
                            slave,
                            blk_start,
                            blk_len,
                            timeout,
                        )
                    })
                    .map_err(|e| format!("read block: {e}"))?;
                    if (b.len() as u16) < blk_len * 2 {
                        return Err(format!("short block {}B", b.len()));
                    }
                    let mut vals: Vec<u16> = b
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect();
                    if idx >= vals.len() {
                        return Err("reg outside block".into());
                    }
                    // 0x0FDD (idx 5, SetBatteryMaximumPower) is a SIGNED hard
                    // cap on battery power: the inverter clamps flow to the
                    // cap's direction and magnitude. Live-verified 2026-12-01:
                    // 0x0FD8=-3000 with 0x0FDD=+3000 produced NO discharge at
                    // all; the same setpoint with 0x0FDD=-3000 exported 2.66 kW
                    // on the written phase (and 0x0FDD=0 blocks charging, live
                    // 2026-11-29). So the cap must mirror the setpoint's sign:
                    // write it equal to the setpoint on every setpoint write.
                    let cap_idx = 5usize; // 0x0FDD
                    let want_cap = reg == 0x0FD8
                        && blk_start == 0x0FD8
                        && vals.len() > cap_idx
                        && vals[cap_idx] != value;
                    if skip_noop && vals[idx] == value && !want_cap {
                        // Already set: skipping the FC16 avoids a no-op write
                        // the inverter may not acknowledge. The block read just
                        // proved the value, so report it as verified.
                        return Ok(());
                    }
                    vals[idx] = value;
                    if want_cap {
                        vals[cap_idx] = value;
                    }
                    retry_stale_port(port, |p| {
                        modbus::write_multiple_registers(p, slave, blk_start, &vals, timeout)
                    })
                    .map_err(|e| format!("write: {e}"))?;
                    // The 8-byte FC16 echo (validated in write_multiple_registers)
                    // carries the exact block address and count that was written,
                    // so it IS the inverter's acknowledgement of this block. No
                    // second single-register read is issued: a one-register FC03
                    // request is 7 bytes and the device frames it as 8, which
                    // desynchronises the answer (the previous stale-SOC symptom).
                    Ok(())
                });
                handles.push((i, handle));
            }
            for (i, h) in handles {
                let res = h
                    .join()
                    .unwrap_or_else(|_| Err("writer thread panicked".into()));
                out.push((i, res));
            }
        });
        out
    }
}

/// Re-ask a request once when the answer had to be re-synchronised
/// (`ModbusError::Stale`), i.e. a late reply to an earlier frame was still
/// on the wire. A stale *write* echo is fine to repeat (the value is the
/// same); the read-back that follows confirms it either way.
#[allow(dead_code)]
pub fn retry_stale<T>(mut f: impl FnMut() -> Result<T, ModbusError>) -> Result<T, ModbusError> {
    match f() {
        Err(ModbusError::Stale) => {
            std::thread::sleep(modbus::frame_gap());
            f()
        }
        r => r,
    }
}

/// Variant for the per-port helpers: on `Stale` the port's late input is
/// drained first, then the request is repeated once or twice. A bounded
/// burst (the setpoint block read-modify-write) can leave its last answer
/// unread (e.g. when it stops early), and the next request would otherwise
/// find that answer in front of its own and keep being reset.
pub fn retry_stale_port<T>(
    port: &mut SerialPort,
    mut f: impl FnMut(&mut SerialPort) -> Result<T, ModbusError>,
) -> Result<T, ModbusError> {
    let mut tries = 0;
    loop {
        match f(port) {
            Err(ModbusError::Stale) if tries < 2 => {
                tries += 1;
                modbus::drain_input(port);
                std::thread::sleep(modbus::frame_gap());
            }
            r => return r,
        }
    }
}

/// String-flavoured `retry_stale` for the per-port helpers (which report
/// `String` errors).
pub fn retry_stale_s<T>(mut f: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    match f() {
        Err(e) if e.contains("stale") => {
            std::thread::sleep(modbus::frame_gap());
            f()
        }
        r => r,
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_bus_reports_disconnected() {
        let b = Bus::new();
        assert!(!b.is_connected());
        assert_eq!(b.len(), 0);
        assert!(b.read_holding(1, 0x0FA0, 1, Duration::from_millis(10)).is_err());
    }

    #[test]
    fn fanout_on_empty_is_empty() {
        let b = Bus::new();
        let (reads, errs) = b.read_all_inverters(1, (0x0FA0, 1), (0x0FAF, 1), Duration::from_millis(10));
        assert!(reads.is_empty() && errs.is_empty());
        assert!(b.write_setpoint_all(1, 0x0FD8, 6, 0x0FDD, 300, Duration::from_millis(10), true).is_empty());
    }
}