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
    /// Set once a HiSolar sweep confirms all responding inverters time out on
    /// the optional fast block (`0x0FAF`), cutting poll lock time from ~6 s to
    /// ~0.2 s. Reset on attach/detach.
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
    pub fn attach_all(&self, ports: Vec<SerialPort>) {
        self.skip_fast_block.store(false, Ordering::Relaxed);
        *self.ports.lock().unwrap() = ports.into_iter().map(Some).collect();
    }

    /// Add one more port after the others (a port that was silent when the
    /// bus was attached and answers now). Returns the number of ports held.
    pub fn attach_more(&self, port: SerialPort) -> usize {
        let mut guard = self.ports.lock().unwrap();
        guard.push(Some(port));
        guard.len()
    }

    pub fn detach(&self) {
        self.skip_fast_block.store(false, Ordering::Relaxed);
        self.ports.lock().unwrap().clear();
    }

    #[allow(dead_code)] // window tooling
    pub fn is_connected(&self) -> bool {
        self.ports.lock().unwrap().iter().any(|p| p.is_some())
    }

    /// Write FC16 `0x0FD3 = 1` (`ToggleAlternatingCurrent`) to every attached
    /// inverter so the built-in EV-gun board receives AC power. This is the AC
    /// *output* stage — distinct from the MCU sysfs `inverter_*` run switches —
    /// and is what actually powers the gun (ported from Joel Agrell's fork,
    /// `enable_ac_output_all`). Returns `(ok_count, per_port_errors)`.
    #[allow(dead_code)]
    pub fn enable_ac_output_all(
        &self,
        slave: u8,
        timeout: std::time::Duration,
    ) -> (usize, Vec<(usize, String)>) {
        const REG_TOGGLE_AC: u16 = crate::regs::hs_control::AC_ON_OFF;
        let mut guard = self.ports.lock().unwrap();
        let results: Vec<(usize, Result<(), String>)> = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (i, slot) in guard.iter_mut().enumerate() {
                let Some(port) = slot.as_mut() else {
                    continue;
                };
                handles.push((
                    i,
                    s.spawn(move || {
                        retry_stale_port(port, |p| {
                            modbus::write_multiple_registers(
                                p,
                                slave,
                                REG_TOGGLE_AC,
                                &[1u16],
                                timeout,
                            )
                        })
                        .map_err(|e| format!("{e:?}"))
                    }),
                ));
            }
            handles
                .into_iter()
                .map(|(i, h)| (i, h.join().unwrap_or_else(|_| Err("thread panic".into()))))
                .collect()
        });
        let mut ok = 0usize;
        let mut errs = Vec::new();
        for (i, res) in results {
            match res {
                Ok(()) => ok += 1,
                Err(e) => errs.push((i, e)),
            }
        }
        (ok, errs)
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

    /// Device paths of the attached ports, in attach order ("" for a closed
    /// slot). The controller re-keys the phase map (phasebal.rs) with these:
    /// a port re-attached by the re-probe lands at the end of this list, not
    /// at its `hardware.inverter_ports` position.
    pub fn port_paths(&self) -> Vec<String> {
        self.ports
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.as_ref().map(|p| p.path.clone()).unwrap_or_default())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.ports
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.is_some())
            .count()
    }

    fn with_port<T>(
        &self,
        f: impl FnOnce(&mut SerialPort) -> Result<T, ModbusError>,
    ) -> Result<T, String> {
        let mut guard = self.ports.lock().unwrap();
        let port = guard
            .first_mut()
            .and_then(|p| p.as_mut())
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
        self.with_port(|p| {
            modbus::read_registers(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout)
        })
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

    /// Read the slow + fast input blocks on EVERY attached inverter in parallel
    /// across their independent UARTs. Returns one `(slow, fast)` hex pair per
    /// responding port (in slot order) and per-port errors.
    pub fn read_all_inverters(
        &self,
        slave: u8,
        slow: (u16, u16),
        fast: (u16, u16),
        timeout: Duration,
    ) -> SweepResult {
        let mut guard = self.ports.lock().unwrap();
        let skip_fast = self.skip_fast_block.load(Ordering::Relaxed);
        let raw_results: Vec<(usize, Result<(Vec<u8>, Option<Result<Vec<u8>, ModbusError>>), ModbusError>)> =
            std::thread::scope(|s| {
                let mut handles = Vec::new();
                for (i, slot) in guard.iter_mut().enumerate() {
                    let Some(port) = slot.as_mut() else {
                        continue;
                    };
                    handles.push((
                        i,
                        s.spawn(move || {
                            retry_stale_port(port, |port| {
                                let sb = modbus::read_registers_quiet(
                                    port,
                                    modbus::FC_READ_HOLDING,
                                    slave,
                                    slow.0,
                                    slow.1,
                                    timeout,
                                )?;
                                if skip_fast {
                                    Ok((sb, None))
                                } else {
                                    let fb = modbus::read_registers(
                                        port,
                                        modbus::FC_READ_HOLDING,
                                        slave,
                                        fast.0,
                                        fast.1,
                                        timeout,
                                    );
                                    Ok((sb, Some(fb)))
                                }
                            })
                        }),
                    ));
                }
                handles
                    .into_iter()
                    .map(|(i, h)| {
                        (
                            i,
                            h.join().unwrap_or_else(|_| Err(ModbusError::Timeout)),
                        )
                    })
                    .collect()
            });
        let mut out = Vec::new();
        let mut errs = Vec::new();
        let mut slow_ok = 0usize;
        let mut fast_ok = 0usize;
        for (i, pair) in raw_results {
            match pair {
                Ok((sb, None)) => {
                    slow_ok += 1;
                    out.push((hex(&sb), String::new()));
                }
                Ok((sb, Some(Ok(fb)))) => {
                    slow_ok += 1;
                    fast_ok += 1;
                    out.push((hex(&sb), hex(&fb)));
                }
                Ok((sb, Some(Err(fe)))) => {
                    slow_ok += 1;
                    errs.push((i, format!("fast block: {fe}")));
                    out.push((hex(&sb), String::new()));
                }
                Err(e) => {
                    errs.push((i, e.to_string()));
                }
            }
        }
        // If every responding inverter failed the optional 0x0FAF fast block,
        // stop polling it on future sweeps so we don't hold the bus lock for
        // 2 s on every poll cycle.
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
        self.with_port_at(idx, |p| {
            modbus::read_registers_quiet(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout)
        })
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
            retry_stale_port(p, |p| {
                modbus::read_registers_fast(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout)
            })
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
            retry_stale_port(p, |p| {
                modbus::write_multiple_registers(p, slave, addr, values, timeout)
            })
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
            retry_stale_port(p, |p| {
                modbus::write_single_register(p, slave, addr, value, timeout)
            })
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
        self.with_port_at(idx, |p| {
            modbus::write_multiple_registers(p, slave, addr, values, timeout)
        })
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
        self.with_port_at(idx, |p| {
            modbus::write_single_register(p, slave, addr, value, timeout)
        })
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
        self.with_port_at(idx, |p| {
            modbus::read_registers_quiet(p, modbus::FC_READ_HOLDING, slave, addr, count, timeout)
        })
    }

    /// Write an FC16 block to the setpoint on EVERY attached inverter,
    /// one port at a time: quiet line -> FC03 block read -> FC16 write ->
    /// quiet line -> FC03 read-back, with the RTU inter-frame gap between
    /// frames. The whole fan-out runs under the single bus lock, so the
    /// poller can never interleave its own frames with an in-flight write
    /// on the same port. The per-port verify read doubles as the next
    /// port's "line is quiet" settle. Returns per-port results
    /// (index, ok|error).
    #[allow(clippy::too_many_arguments)]
    pub fn write_setpoint_all(
        &self,
        slave: u8,
        blk_start: u16,
        blk_len: u16,
        reg: u16,
        value: u16,
        per_port: Option<&[u16]>,
        timeout: Duration,
        skip_noop: bool,
    ) -> Vec<(usize, Result<(), String>)> {
        let mut guard = self.ports.lock().unwrap();
        let idx = (reg - blk_start) as usize;
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (i, slot) in guard.iter_mut().enumerate() {
                let Some(port) = slot.as_mut() else {
                    continue;
                };
                // A per-port list (the per-phase split) beats the common value.
                let val_i = per_port.and_then(|v| v.get(i).copied()).unwrap_or(value);
                handles.push((
                    i,
                    s.spawn(move || -> Result<(), String> {
                        // Use read_registers_quiet (20 ms RTU settle) before
                        // reading the setpoint block so a write never collides
                        // with a trailing poll reply on the CH9344 UART.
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
                        let cap_idx = 5usize; // 0x0FDD
                        let want_cap = reg == 0x0FD8
                            && blk_start == 0x0FD8
                            && vals.len() > cap_idx
                            && vals[cap_idx] != val_i;
                        if skip_noop && vals[idx] == val_i && !want_cap {
                            return Ok(());
                        }
                        vals[idx] = val_i;
                        if want_cap {
                            vals[cap_idx] = val_i;
                        }
                        retry_stale_port(port, |p| {
                            modbus::write_multiple_registers(p, slave, blk_start, &vals, timeout)
                        })
                        .map_err(|e| format!("write: {e}"))?;
                        Ok(())
                    }),
                ));
            }
            handles
                .into_iter()
                .map(|(i, h)| (i, h.join().unwrap_or_else(|_| Err("thread panic".into()))))
                .collect()
        })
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
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_bus_reports_disconnected() {
        let b = Bus::new();
        assert!(!b.is_connected());
        assert_eq!(b.len(), 0);
        assert!(b
            .read_holding(1, 0x0FA0, 1, Duration::from_millis(10))
            .is_err());
    }

    #[test]
    fn fanout_on_empty_is_empty() {
        let b = Bus::new();
        let (reads, errs) =
            b.read_all_inverters(1, (0x0FA0, 1), (0x0FAF, 1), Duration::from_millis(10));
        assert!(reads.is_empty() && errs.is_empty());
        assert!(b
            .write_setpoint_all(
                1,
                0x0FD8,
                6,
                0x0FDD,
                300,
                None,
                Duration::from_millis(10),
                true
            )
            .is_empty());
    }

    /// The phase map is re-keyed by these paths (phasebal.rs): a port
    /// re-attached later lands at the end, so the order must survive.
    #[test]
    fn port_paths_follow_the_attach_order() {
        let (master_a, path_a) = crate::ptytest::open_pty();
        let (master_b, path_b) = crate::ptytest::open_pty();
        let a = SerialPort::open(&path_a, 9600).expect("open pty a");
        let b = Bus::new();
        b.attach_all(vec![a]);
        assert_eq!(b.port_paths(), vec![path_a.clone()]);
        let b_port = SerialPort::open(&path_b, 9600).expect("open pty b");
        assert_eq!(b.attach_more(b_port), 2);
        assert_eq!(b.port_paths(), vec![path_a, path_b]);
        b.detach();
        assert!(b.port_paths().is_empty());
        drop(master_a);
        drop(master_b);
    }
}
