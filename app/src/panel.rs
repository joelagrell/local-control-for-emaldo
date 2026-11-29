// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Userspace driver for the 400x300 1-bpp e-ink panel (Pervasive Displays
// SE0420NQN23, driver IC UC8276) on spi3.0.
//
// Why this exists instead of /dev/fb0: the built-in vendor fbtft variant
// (fb_uc8276, kernel 5.4.70, reverse-engineered 2026-11-29 — full notes in
// docs/PANEL_UC8276.md) submits its update and then waits for the BUSY line
// to return to idle (HIGH) with a ~2.7 s cap (message text says ">2s"). A
// full-class waveform takes ~4.5 s, so it always gives up mid-waveform and
// the next update lands while the controller is still busy (BUSY LOW) and
// is dropped → framebuffer/glass desync (black bars, 392 "get busy signal
// timeout" occurrences on the unit).
//
// This backend talks to the same pins via spidev + sysfs GPIO and does what
// the panel actually requires:
//   - never submit while BUSY is asserted,
//   - after activation, wait for BUSY to assert AND release (waveform done),
//   - diff updates use the vendor's own waveform LUT set (the exact tables
//     it programs into LUT regs 0x20-0x24, dumped from the live kernel),
//   - an intentional full refresh replays the vendor's own re-init +
//     longer-range LUT set — its recovery sequence — to clear ghosting.
//
// Command stream per update (replayed 1:1 from fbtft debug captures of the
// working vendor path):
//   diff: 0x13 <frame bytes> ; LUT0..4 (regs 0x20,0x21,0x24,0x22,0x23) ;
//         0x17 0xA5           (update trigger)
//   full: HW reset pulse; 0x00,0x01,0x06,0x60,0x82,0x30,0x50,0xE3,0x61
//         (panel init, 400x300); 0x13 <frame>; LUT set "full"; 0x17 0xA5
// BUSY is gpio-31 (the DT `rd` line), raw HIGH while busy (DT flag 0, no
// active-low inversion — confirmed from the vendor dtb and live polling).
// /run/screen_state ('0' ok / '1' busy failure) is maintained for the
// vendor app, which reads it to decide whether a refresh succeeded.

use std::fs::{self, OpenOptions};
use std::io;
use std::time::{Duration, Instant};

pub const XRES: usize = 400;
pub const YRES: usize = 300;
pub const STRIDE: usize = 50; // bytes per row at 1 bpp
pub const FRAME: usize = STRIDE * YRES; // 15000 bytes

// Pin numbers from the live kernel (/sys/kernel/debug/gpio + the vendor
// dtb node uc_8276@0: reset-gpios, dc-gpios, rd-gpios all flag 0).
const GPIO_RESET: u32 = 30;
const GPIO_DC: u32 = 46;
const GPIO_BUSY: u32 = 31; // raw LOW = controller busy, raw HIGH = idle

const SPIDEV_PATH: &str = "/dev/spidev3.0";
// The DT line setup: SPI mode 0, spi-max-frequency 10 MHz (0x989680).
const SPIDEV_MAX_WRITE: usize = 420;

// One LUT register payload = 56 bytes (0x38), as the vendor driver sends.
const LUT_LEN: usize = 56;

const LUT_DIFF: [[u8; LUT_LEN]; 5] = [
    [
        0x01, 0x16, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x16, 0x82, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x16, 0x02, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x16, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x96, 0x02, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x96, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x56, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x0f, 0x0f, 0x0f,
        0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
];

const LUT_FULL: [[u8; LUT_LEN]; 5] = [
    [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x14, 0x82, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x54, 0x42, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x54, 0x42, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x94, 0x82, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x94, 0x82, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x54, 0x42, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x14, 0x02, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
];


// Panel re-init sequence, exactly as captured from the vendor driver's
// recovery path (its fb[0]==0x20 mode): (register, args).
const INIT_SEQ: &[(u8, &[u8])] = &[
    (0x00, &[0x3F, 0xCA]),
    (0x01, &[0x03, 0x10, 0x3F, 0x3F, 0x03]),
    (0x06, &[0xE7, 0xE7, 0x3D]),
    (0x60, &[0x22]),
    (0x82, &[0x00]),
    (0x30, &[0x09]),
    (0x50, &[0x17]),
    (0xE3, &[0x88]),
    (0x61, &[0x01, 0x90, 0x01, 0x2C]), // resolution 400 x 300
];

/// Owns the panel: SPI device + three GPIOs. All operations serialize on
/// the caller's thread (display thread only), BUSY handling included.
pub struct Panel {
    spi: std::fs::File,
}

fn step(what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

fn gpio_export(n: u32) -> io::Result<()> {
    match fs::write("/sys/class/gpio/export", format!("{}", n)) {
        Ok(()) => Ok(()),
        // Already exported (e.g. our own earlier run) is fine.
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) || e.raw_os_error() == Some(libc::EINVAL) => {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn gpio_set_dir(n: u32, dir: &str) -> io::Result<()> {
    fs::write(format!("/sys/class/gpio/gpio{}/direction", n), dir)
}

fn gpio_write(n: u32, v: u8) -> io::Result<()> {
    fs::write(format!("/sys/class/gpio/gpio{}/value", n), if v != 0 { "1" } else { "0" })
}

fn gpio_read(n: u32) -> io::Result<u8> {
    let s = fs::read_to_string(format!("/sys/class/gpio/gpio{}/value", n))?;
    Ok(s.trim().parse::<u8>().unwrap_or(0))
}

impl Panel {
    /// Bring up the panel bus ownership (idempotent): unbind the built-in
    /// fb_uc8276 driver from spi3.0, rebind it to spidev, export the three
    /// control GPIOs. Requires root; called from the display thread.
    pub fn open() -> io::Result<Panel> {
        let dev = std::path::Path::new("/sys/bus/spi/devices/spi3.0");
        if !dev.exists() {
            // "No such device (os error 19)" in the telemetry event: no
            // spi3.0 slave on the bus at all.
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        // Hand the device to spidev if the framebuffer driver still holds it.
        if fs::read_link(dev.join("driver"))
            .map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
            .ok()
            .flatten()
            .as_deref()
            != Some("spidev")
        {
            fs::write(dev.join("driver_override"), "spidev")?;
            if dev.join("driver").exists() {
                let _ = fs::write("/sys/bus/spi/drivers/fb_uc8276/unbind", "spi3.0");
            }
            let _ = fs::write("/sys/bus/spi/drivers/spidev/unbind", "spi3.0");
            fs::write("/sys/bus/spi/drivers/spidev/bind", "spi3.0")
                .map_err(|e| step("spidev bind", e))?;
            // udev/mdev can lag the bind by a moment.
            for _ in 0..200 {
                if std::path::Path::new(SPIDEV_PATH).exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let spi = OpenOptions::new()
            .read(true)
            .write(true)
            .open(SPIDEV_PATH)
            .map_err(|e| step(SPIDEV_PATH, e))?;
        // No SPI_IOC_WR_MODE / WR_MAX_SPEED_HZ on purpose: this vendor
        // kernel ships a patched spidev whose ioctl switch has no MODE
        // cases (disassembled spidev_ioctl @ 0x806f0ff8: request nr 0
        // falls through to ENOIOCTLCMD -> EINVAL). The settings we need —
        // SPI mode 0, 10 MHz — are what the DT node already gave the
        // device (spi-max-frequency 0x989680, no spi-cpol/cpha), which is
        // exactly how fb_uc8276 ran on the same line.
        gpio_export(GPIO_RESET).map_err(|e| step("export reset", e))?;
        gpio_set_dir(GPIO_RESET, "out").map_err(|e| step("dir reset", e))?;
        gpio_write(GPIO_RESET, 1).map_err(|e| step("reset inactive", e))?; // RES is active low
        gpio_export(GPIO_DC).map_err(|e| step("export dc", e))?;
        gpio_set_dir(GPIO_DC, "out").map_err(|e| step("dir dc", e))?;
        gpio_write(GPIO_DC, 0).map_err(|e| step("dc low", e))?;
        gpio_export(GPIO_BUSY).map_err(|e| step("export busy", e))?;
        gpio_set_dir(GPIO_BUSY, "in").map_err(|e| step("dir busy", e))?;

        Ok(Panel { spi })
    }

    fn dc(&self, v: u8) -> io::Result<()> {
        gpio_write(GPIO_DC, v)
    }

    fn spi_write(&self, buf: &[u8]) -> io::Result<()> {
        use std::io::Write;
        // This vendor kernel's spidev rejects any write longer than 420
        // bytes with EMSGSIZE (disassembled spidev_write @ 0x806f0bdc:
        // global limit 0x1a4 @ 0x8123fb6c). DC is a sideband GPIO (not a
        // clocked 9th bit), so CS gaps between chunks are harmless: the
        // controller reads each byte against the DC pin level.
        let mut f = &self.spi;
        for chunk in buf.chunks(SPIDEV_MAX_WRITE) {
            f.write_all(chunk)?;
        }
        Ok(())
    }

    fn cmd(&self, c: u8) -> io::Result<()> {
        self.dc(0)?;
        self.spi_write(&[c])
    }

    fn data(&self, buf: &[u8]) -> io::Result<()> {
        self.dc(1)?;
        self.spi_write(buf)
    }

    fn busy(&self) -> io::Result<bool> {
        // Raw LOW means the controller is processing (busy); HIGH means idle.
        Ok(gpio_read(GPIO_BUSY)? == 0)
    }

    /// Wait until the controller is NOT busy. Errors only on GPIO failure.
    fn wait_idle(&self, cap: Duration) -> io::Result<bool> {
        let t = Instant::now();
        while self.busy()? {
            if t.elapsed() >= cap {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(true)
    }

    /// After activation: BUSY must assert (controller took the command),
    /// then release (waveform complete). Never treat release-before-assert
    /// as success for an activation — that is the wedged-controller case.
    fn wait_complete(&mut self, assert_cap: Duration, done_cap: Duration) -> io::Result<bool> {
        let t = Instant::now();
        while !self.busy()? {
            if t.elapsed() >= assert_cap {
                return Ok(false); // controller never acknowledged
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let t = Instant::now();
        while self.busy()? {
            if t.elapsed() >= done_cap {
                return Ok(false); // waveform did not finish
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(true)
    }

    fn reset_pulse(&self) -> io::Result<()> {
        // UC8276: RES low >= 10 ms asserts reset. Datasheet-style pulse;
        // the vendor driver's own delays are larger but this is sufficient
        // and was verified live.
        gpio_write(GPIO_RESET, 0)?;
        std::thread::sleep(Duration::from_millis(20));
        gpio_write(GPIO_RESET, 1)?;
        Ok(())
    }

    fn init_cmds(&self) -> io::Result<()> {
        for (reg, args) in INIT_SEQ {
            self.cmd(*reg)?;
            self.data(args)?;
        }
        Ok(())
    }

    fn write_luts(&self, set: &[[u8; LUT_LEN]; 5]) -> io::Result<()> {
        // Vendor register order: 0x20, 0x21, 0x24, 0x22, 0x23.
        const REGS: [u8; 5] = [0x20, 0x21, 0x24, 0x22, 0x23];
        for (reg, lut) in REGS.iter().zip(set.iter()) {
            self.cmd(*reg)?;
            self.data(lut)?;
        }
        Ok(())
    }

    fn write_state_file(ok: bool) {
        let _ = fs::write("/run/screen_state", if ok { "0" } else { "1" });
    }

    /// One submission: never starts while BUSY is asserted, and waits for
    /// the waveform to complete before returning. `full` replays the
    /// vendor's re-init sequence + its longer-range LUT set first.
    pub fn update(&mut self, frame: &[u8], mut full: bool) -> io::Result<bool> {
        if frame.len() != FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("frame must be {} bytes, got {}", FRAME, frame.len()),
            ));
        }
        if !self.wait_idle(Duration::from_secs(8))? {
            // Busy at submission time: recover exactly like the vendor's
            // 0x20 mode — hardware reset plus its init sequence — and force
            // this update through the full path (the vendor 0x20 stream is
            // reset + init + frame + full LUTs + activation).
            self.reset_pulse()?;
            std::thread::sleep(Duration::from_millis(200));
            self.init_cmds()?;
            full = true;
        }

        if full {
            self.reset_pulse()?;
            std::thread::sleep(Duration::from_millis(120));
            self.init_cmds()?;
        }

        // New frame into panel RAM (the panel diffs it against its own copy
        // from the previous update — 0x10 old-plane is never written, the
        // controller carries it internally, exactly as the vendor driver).
        self.cmd(0x13)?;
        self.data(frame)?;

        self.write_luts(if full { &LUT_FULL } else { &LUT_DIFF })?;

        // Update trigger, as the vendor driver sends it.
        self.cmd(0x17)?;
        self.data(&[0xA5])?;

        let ok = self.wait_complete(Duration::from_millis(600), Duration::from_secs(8))?;
        Panel::write_state_file(ok);
        if !ok {
            // Do not leave a half-finished waveform behind: next caller
            // starts from the reset-recovery path.
            let _ = self.reset_pulse();
        }
        Ok(ok)
    }
}

/// Standalone hardware diagnostic: `emaldo-local panel-probe`.
/// Logs every BUSY transition (ms from start) while running a full-paper
/// update, then two diff updates, with idle gaps in between. Used to see
/// exactly how the controller reacts to each submission; run with the
/// driver service stopped so nothing else touches the panel.
pub fn probe() -> i32 {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;
    let t0 = Instant::now();
    let mut p = match Panel::open() {
        Ok(p) => p,
        Err(e) => {
            println!("open failed: {e}");
            return 1;
        }
    };
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let sampler = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            let mut last = match gpio_read(GPIO_BUSY) {
                Ok(v) => v != 0,
                Err(e) => {
                    println!("busy read failed: {e}");
                    return;
                }
            };
            println!("t={}ms busy={}", t.elapsed().as_millis(), last as u8);
            while !stop.load(Ordering::Relaxed) {
                if let Ok(v) = gpio_read(GPIO_BUSY) {
                    let b = v != 0;
                    if b != last {
                        println!("t={}ms busy={}", t.elapsed().as_millis(), b as u8);
                        last = b;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };
    let frame = vec![0x00u8; FRAME];
    for (name, full, gap) in [("full", true, 3000u64), ("diff", false, 3000), ("diff2", false, 0)] {
        println!("t={}ms starting {name}", t0.elapsed().as_millis());
        let r = p.update(&frame, full);
        println!(
            "t={}ms {name}: {}",
            t0.elapsed().as_millis(),
            match &r {
                Ok(true) => "ok".to_string(),
                Ok(false) => "waveform-not-complete".to_string(),
                Err(e) => format!("error {e}"),
            }
        );
        if gap > 0 {
            std::thread::sleep(Duration::from_millis(gap));
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    println!("probe done, screen_state={:?}", fs::read_to_string("/run/screen_state"));
    0
}

#[cfg(test)]
mod tests {    use super::*;

    #[test]
    fn lut_tables_have_vendor_lead_bytes() {
        // Byte-identical heads to the dmesg-captured streams (diff set) and
        // the ctl-0x01 capture (full set). The LUT entries in the kernel's
        // .data live at a 44-byte stride but every write sends 56 bytes, so
        // the last 12 bytes of each payload are the head of the next entry —
        // the payload is a verbatim dump of the kernel's own reads, overlap
        // included, hence the second pattern at [44..].
        assert_eq!(&LUT_DIFF[0][..6], &[0x01, 0x16, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[1][..6], &[0x01, 0x16, 0x82, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[2][..6], &[0x01, 0x16, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[2][44..50], &[0x01, 0x96, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[3][..6], &[0x01, 0x96, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[4][..6], &[0x01, 0x56, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[4][44..51], &[0x01, 0x0f, 0x0f, 0x0f, 0x01, 0x01, 0x01]);
        assert_eq!(&LUT_FULL[0][..6], &[0x01, 0x14, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[1][..6], &[0x01, 0x14, 0x82, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[1][44..50], &[0x01, 0x54, 0x42, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[2][..6], &[0x01, 0x54, 0x42, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[3][..6], &[0x01, 0x94, 0x82, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[4][..6], &[0x01, 0x54, 0x42, 0x00, 0x00, 0x01]);
    }

    #[test]
    fn init_seq_sets_400x300_resolution() {
        let res = INIT_SEQ.iter().find(|(r, _)| *r == 0x61).expect("0x61 present");
        assert_eq!(res.1, &[0x01, 0x90, 0x01, 0x2C]); // 400 x 300
    }

    #[test]
    fn frame_geometry_matches_fb0() {
        // 400x300 1bpp stride 50 — identical to fb0 so the Canvas/shadow
        // code above both backends is geometry-agnostic.
        assert_eq!(FRAME, 15000);
        assert_eq!(STRIDE, 50);
    }
}
