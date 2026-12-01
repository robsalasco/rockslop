//! YP3 (SmartLink SL6801) boot ROM recovery mode, USB 301a:2800.
//!
//! The ROM speaks USB mass storage BOT with vendor CDBs (0xC0 | cmd);
//! protocol from smtlink_dump.c (Smartlink firmware dumper). Everything
//! that touches flash goes through the rockbox-yp3 service payload
//! (payloads/yp3/svc.c, loaded at 0x806000) exactly as yp3dev/yp3.py does:
//! the ROM's own flash commands hang in the watchdog-return ROM state.

use super::bot::{Bot, Data, Pipe};
use super::usb::Link;
use crate::err;
use std::time::Duration;

pub const VID: u16 = 0x301a;
pub const PID_ROM: u16 = 0x2800;
pub const PID_STOCK: u16 = 0x2801;
pub const PID_ROCKBOX: u16 = 0x0001; // VID 0x1209

pub const FLASH_SIZE: u32 = 2 * 1024 * 1024;
pub const SECTOR: u32 = 4096;
/// The payload refuses writes outside this (bootloader + partition table
/// below, settings/calibration above).
pub const WRITABLE: (u32, u32) = (0xE000, 0x1FC000);
pub const CPUID: u32 = 0x410F_C241;
/// P25Q16H (docs/hardware.md); RDID bytes 85 60 15
pub const JEDEC: [u8; 3] = [0x85, 0x60, 0x15];
pub const CHARGE_LIMIT_MV: u32 = 4180;

const CMD_WRITERAM: u8 = 9;
const CMD_RUNRAM: u8 = 10;
const LOAD: u32 = 0x806000;
const ENTRY: u32 = 0x806001;
const ARGS: u32 = 0x806c00;
const RESULT: u32 = 0x806c40;
const STAGE: u32 = 0x807000;
const SVC_MAGIC: u32 = 0x5653_3359;
const REPLY_MAGIC: u32 = 0x5052_3359;
// ROM reply buffer: descriptor 0x800de8 + 8; the tiny reader sits after it
const TINY_AT: u32 = 0x800de8 + 8 + 64;

const SVC: &[u8] = include_bytes!("../../payloads/yp3/svc.bin");

/// smtlink_dump.c read_mem for the 6801: copy `len` bytes from the address
/// in the CDB to the reply buffer (memcpy at ROM 0xb2a).
const TINY: [u16; 10] = [0xf8d4, 0x2210, 0xf8d4, 0x1219, 0x80e2, 0xf640, 0x332b, 0xf104, 0x0008, 0x4718];

#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(u32)]
pub enum Op {
    Info = 0,
    Read32 = 1,
    Write32 = 2,
    PmuRead = 3,
    PmuWrite = 4,
    Boot = 5,
    ResetToRom = 6,
    FlashCrc = 7,
    FlashSector = 8,
    FlashRead = 9,
    Jedec = 10,
}

const STATUS: [&str; 12] = [
    "ok",
    "bad_args",
    "spi_busy",
    "spi_timeout",
    "flash_state",
    "wel",
    "wip_timeout",
    "verify",
    "stage_crc",
    "pmu",
    "pmu_flags",
    "unchanged",
];

pub struct Yp3 {
    bot: Bot,
    tiny_loaded: bool,
    svc_loaded: bool,
    pub serial: Option<String>,
}

fn cdb(cmd: u8, len: u32, addr: u32) -> [u8; 16] {
    let mut c = [0u8; 16];
    c[0] = 0xc0;
    c[1] = cmd;
    c[2..6].copy_from_slice(&len.to_le_bytes());
    c[6..10].copy_from_slice(&addr.to_le_bytes());
    c
}

pub fn crc32(d: &[u8]) -> u32 {
    crc32fast::hash(d)
}

/// A sector write the payload reported as failed (the simulator's failure
/// demo raises it too).
pub fn sector_failed(addr: u32, why: &str) -> String {
    err!(E315, "sector 0x{addr:06x}: {why}")
}

impl Yp3 {
    pub fn open() -> Result<Yp3, String> {
        let pipe = match Link::open(VID, PID_ROM) {
            Ok(link) => Pipe::Usb(link),
            // Windows, no WinUSB: through Windows' own disk driver
            #[cfg(windows)]
            Err(_) if super::spt::reachable(VID, PID_ROM) => Pipe::Disk(super::spt::Disk::open(VID, PID_ROM)?),
            Err(e) => return Err(e),
        };
        let mut bot = Bot::new(pipe, false, true);
        bot.drain();
        let serial = bot.serial();
        Ok(Yp3 { bot, tiny_loaded: false, svc_loaded: false, serial })
    }

    /// SCSI INQUIRY: vendor/product string ("SMTLINK DEVICE 2.00").
    pub fn inquiry(&mut self) -> Result<String, String> {
        let mut c = [0u8; 16];
        c[0] = 0x12;
        c[4] = 0x24;
        let d = self.bot.exec(&c, 6, Data::In(0x24), Duration::from_secs(2))?;
        Ok(String::from_utf8_lossy(&d[8..]).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string())
    }

    pub fn write_mem(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        for (i, chunk) in data.chunks(1024).enumerate() {
            let a = addr + (i * 1024) as u32;
            self.bot.exec(&cdb(CMD_WRITERAM, chunk.len() as u32, a), 16, Data::Out(chunk), Duration::from_secs(2))?;
        }
        Ok(())
    }

    /// RAM read, 64 bytes per ROM transaction.
    pub fn read_mem(&mut self, addr: u32, n: usize) -> Result<Vec<u8>, String> {
        if !self.tiny_loaded {
            let code: Vec<u8> = TINY.iter().flat_map(|h| h.to_le_bytes()).collect();
            self.write_mem(TINY_AT, &code)?;
            self.tiny_loaded = true;
        }
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let k = (n - out.len()).min(64);
            let a = addr + out.len() as u32;
            let d = self.bot.exec(&cdb(CMD_RUNRAM, a, TINY_AT | 1), 16, Data::In(k), Duration::from_secs(2))?;
            out.extend_from_slice(&d);
        }
        Ok(out)
    }

    fn load_svc(&mut self) -> Result<(), String> {
        if !self.svc_loaded {
            self.write_mem(LOAD, SVC)?;
            let back = self.read_mem(LOAD, SVC.len())?;
            if back != SVC {
                return Err(err!(E230, "payload did not read back from RAM"));
            }
            self.svc_loaded = true;
        }
        Ok(())
    }

    /// Run one payload op; (status, the 16 reply words).
    pub fn call(&mut self, op: Op, a: [u32; 3], stage: Option<&[u8]>, timeout: Duration) -> Result<(&'static str, [u32; 16]), String> {
        self.load_svc()?;
        let mut args = Vec::with_capacity(128);
        for w in [SVC_MAGIC, op as u32, a[0], a[1], a[2]] {
            args.extend_from_slice(&w.to_le_bytes());
        }
        args.resize(128, 0); // also clears RESULT
        self.write_mem(ARGS, &args)?;
        if let Some(s) = stage {
            self.write_mem(STAGE, s)?;
        }
        let mut raw = self.bot.exec(&cdb(CMD_RUNRAM, 0, ENTRY), 16, Data::In(64), timeout)?;
        let words = |r: &[u8]| -> [u32; 16] {
            let mut w = [0u32; 16];
            for i in 0..16 {
                w[i] = u32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().unwrap());
            }
            w
        };
        let mut w = words(&raw);
        if w[0] != REPLY_MAGIC || w[1] != op as u32 {
            // the RESULT mirror is authoritative (yp3dev reads it)
            raw = self.read_mem(RESULT, 64)?;
            w = words(&raw);
            if w[0] != REPLY_MAGIC || w[1] != op as u32 {
                return Err(err!(E231, "{op:?}: bad payload reply"));
            }
        }
        let st = STATUS.get(w[2] as usize).copied().unwrap_or("unknown");
        Ok((st, w))
    }

    pub fn ok(&mut self, op: Op, a: [u32; 3]) -> Result<[u32; 16], String> {
        let (st, w) = self.call(op, a, None, Duration::from_secs(5))?;
        if st != "ok" {
            return Err(err!(E232, "{op:?}: {st}"));
        }
        Ok(w)
    }

    pub fn info(&mut self) -> Result<[u32; 16], String> {
        self.ok(Op::Info, [0; 3])
    }

    pub fn jedec(&mut self) -> Result<[u8; 3], String> {
        let w = self.ok(Op::Jedec, [0; 3])?;
        let b = w[3].to_le_bytes();
        Ok([b[0], b[1], b[2]])
    }

    pub fn pmu_read(&mut self, idx: u32) -> Result<u32, String> {
        Ok(self.ok(Op::PmuRead, [idx, 0, 0])?[3])
    }

    pub fn pmu_write(&mut self, idx: u32, v: u32) -> Result<(), String> {
        self.ok(Op::PmuWrite, [idx, v, 0]).map(|_| ())
    }

    /// Battery mV (stock method; None when no conversion ran) and charge
    /// enable; charging is switched off at CHARGE_LIMIT_MV, or without a
    /// reading, since nothing in ROM USB stops it.
    pub fn battery_guard(&mut self) -> Result<(Option<u32>, bool, bool), String> {
        let r47 = self.pmu_read(0x47)?;
        self.pmu_write(0x47, r47 | 0x10)?;
        std::thread::sleep(Duration::from_millis(50));
        let raw = self.pmu_read(0x2e)?;
        self.pmu_write(0x47, r47 & !0x10)?;
        let mv = battery_mv(raw);
        let charge = self.pmu_read(0x17)?;
        let mut stopped = false;
        if charge & 4 != 0 && mv.is_none_or(|m| m >= CHARGE_LIMIT_MV) {
            self.pmu_write(0x17, charge & !4)?;
            stopped = true;
        }
        Ok((mv, charge & 4 != 0 && !stopped, stopped))
    }

    /// Stop charging regardless (before leaving the player in ROM USB).
    pub fn charge_off(&mut self) -> Result<(), String> {
        let charge = self.pmu_read(0x17)?;
        if charge & 4 != 0 {
            self.pmu_write(0x17, charge & !4)?;
        }
        Ok(())
    }

    /// CRC32 of `count` sectors from `start` (computed on the player).
    pub fn flash_crcs(&mut self, start: u32, count: u32) -> Result<Vec<u32>, String> {
        let mut out = Vec::new();
        let mut s = start;
        while s < start + count {
            let n = (start + count - s).min(256);
            let (st, _) = self.call(Op::FlashCrc, [s * SECTOR, n, 0], None, Duration::from_secs(8))?;
            if st != "ok" {
                return Err(err!(E320, "flash CRC: {st}"));
            }
            let raw = self.read_mem(STAGE, n as usize * 4)?;
            out.extend(raw.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())));
            s += n;
        }
        Ok(out)
    }

    pub fn read_sector(&mut self, addr: u32) -> Result<Vec<u8>, String> {
        self.ok(Op::FlashRead, [addr, SECTOR, 0])?;
        self.read_mem(STAGE, SECTOR as usize)
    }

    /// Erase + program + verify one sector on the player. Ok(false) if it
    /// already matched.
    pub fn write_sector(&mut self, addr: u32, data: &[u8]) -> Result<bool, String> {
        assert_eq!(data.len(), SECTOR as usize);
        if addr < WRITABLE.0 || addr >= WRITABLE.1 {
            return Err(err!(E310, "refusing to write protected sector 0x{addr:06x}"));
        }
        let (st, _) = self.call(Op::FlashSector, [addr, crc32(data), 0], Some(data), Duration::from_secs(8))?;
        match st {
            "ok" => Ok(true),
            "unchanged" => Ok(false),
            e => Err(sector_failed(addr, e)),
        }
    }

    /// Reset into the flashed image (clears the recovery reason). The
    /// player drops off USB, so no reply is expected.
    /// Into Rockbox, a later unit's PMU state is first set to what
    /// Rockbox's early boot accepts (pmu_boot_fix); says whether it was.
    pub fn boot(&mut self, into_rockbox: bool) -> Result<bool, String> {
        self.load_svc()?;
        let mut fixed = false;
        if into_rockbox {
            let (f23, f00, f20) = (self.pmu_read(0x23)?, self.pmu_read(0x00)?, self.pmu_read(0x20)?);
            for (reg, v) in pmu_boot_fix(f23, f00, f20) {
                self.pmu_write(reg, v)?;
                fixed = true;
            }
        }
        let mut args = Vec::new();
        for w in [SVC_MAGIC, Op::Boot as u32, 0, 0, 0] {
            args.extend_from_slice(&w.to_le_bytes());
        }
        args.resize(128, 0);
        self.write_mem(ARGS, &args)?;
        // A reply means the PMU flags looked wrong and it did not reset.
        match self.bot.exec(&cdb(CMD_RUNRAM, 0, ENTRY), 16, Data::In(64), Duration::from_millis(2500)) {
            Ok(r) => {
                let w = |i: usize| u32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().unwrap());
                // the payload replies with PMU 0x23, 0x00, 0x20 in words 3..5
                Err(err!(
                    E330,
                    "reset refused: {} (PMU 23={:02x} 00={:02x} 20={:02x})",
                    STATUS.get(w(2) as usize).unwrap_or(&"?"),
                    w(3),
                    w(4),
                    w(5)
                ))
            }
            Err(_) => Ok(fixed),
        }
    }
}

/// Later units (stock yp3_2.0.43 with a smaller FIRM area) leave download
/// mode, entered from stock, with PMU 0x00=48 and 0x20=3c. Rockbox's early
/// boot (recovery-flags-yp3.c) accepts only 0x00 in {08, 09} and 0x20=2f,
/// else it returns to the loader and the player stays dark; the payload's
/// reset refuses them too. The writes, as (register, value), that bring
/// exactly that state to what Rockbox expects: 0x20=2f is what Rockbox
/// writes itself at every boot (reset bit clear), 0x08 what the reset
/// leaves in 0x00 anyway. Any other state: none.
pub fn pmu_boot_fix(f23: u32, f00: u32, f20: u32) -> Vec<(u32, u32)> {
    if (f23 == 0 || f23 == 0xc0) && f00 == 0x48 && f20 == 0x3c {
        vec![(0x20, 0x2f), (0x00, 0x08)]
    } else {
        Vec::new()
    }
}

/// PMU 0x2e's 7-bit code in mV (2800 + 14.173 per step, Rockbox's
/// power-yp3.c). Code 0 is no reading: download mode entered from the
/// stock firmware never runs the conversion and 0x2e stays 0x80.
fn battery_mv(raw: u32) -> Option<u32> {
    match raw & 0x7f {
        0 => None,
        code => Some(2800 + code * 14173 / 1000),
    }
}

/// The partition table's first entry (count words, then FIRM: name, start,
/// size), as the package's expect line covers it.
pub const TABLE: (u32, u32) = (0xD000, 0x1C);
/// The FIRM size Rockbox's package.py expects (FIRM_END - FIRM_START).
const PKG_FIRM_SIZE: u32 = 0x192B18;

/// Some yp3_2.0.43 units have a smaller FIRM size in their table
/// (0x174270). Rockbox leaves the table alone and does not read it, and
/// the bootloader checks no CRC of it. If the size is the one thing that
/// differs from `want`, the end of this unit's FIRM area.
pub fn firm_size_variant(table: &[u8], want: &[u8; 32]) -> Option<u32> {
    if table.len() != TABLE.1 as usize {
        return None;
    }
    let mut t = table.to_vec();
    t[0x18..0x1C].copy_from_slice(&PKG_FIRM_SIZE.to_le_bytes());
    if crate::pkg::sha256(&t) != *want {
        return None;
    }
    let word = |o: usize| u32::from_le_bytes(table[o..o + 4].try_into().unwrap());
    Some(word(0x14) + word(0x18))
}

/// Every (offset, size) inside the FIRM area that starts at 0xE000 and
/// ends at `firm_end`.
pub fn image_fits(segs: &[(u32, u32)], firm_end: u32) -> bool {
    segs.iter().all(|&(o, n)| o >= WRITABLE.0 && o + n <= firm_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PMU 0x2e reads 0x80 in download mode entered from stock firmware:
    /// no conversion ran. Its 7-bit code 0 is no reading, not 2.80 V.
    #[test]
    fn a_zero_battery_code_is_no_reading() {
        assert_eq!(battery_mv(0x80), None);
        assert_eq!(battery_mv(0x00), None);
    }

    /// This unit's table at 0xD000 (yp3_2.0.43, FIRM 0xE000+0x174270) and
    /// the package's expect line for it (FIRM 0xE000+0x192B18).
    const UNIT_TABLE: &str = "030000000300000000000000000000004649524d00e0000070421700";
    const PKG_TABLE: &str = "3b8c6abe37c52ede4ade536275ee0cb772b68861ed78b27246c7728fefc66661";

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// A table that differs from the package's only in the FIRM size is
    /// known: the end of this unit's FIRM area comes back.
    #[test]
    fn a_smaller_firm_size_is_the_only_accepted_difference() {
        let want: [u8; 32] = unhex(PKG_TABLE).try_into().unwrap();
        let t = unhex(UNIT_TABLE);
        assert_eq!(firm_size_variant(&t, &want), Some(0xE000 + 0x174270));
        // anything else different: unknown
        let mut other = t.clone();
        other[0] = 4;
        assert_eq!(firm_size_variant(&other, &want), None);
        let mut moved = t.clone();
        moved[0x15] = 0xf0;
        assert_eq!(firm_size_variant(&moved, &want), None);
        assert_eq!(firm_size_variant(&t[..0x18], &want), None);
    }

    /// Later units leave download mode (from stock) at 0x00=48, 0x20=3c,
    /// which Rockbox's early boot refuses: those two get the values it
    /// expects. Any other state is left alone.
    #[test]
    fn only_the_stock_pmu_state_of_later_units_is_rewritten() {
        let fix = vec![(0x20, 0x2f), (0x00, 0x08)];
        assert_eq!(pmu_boot_fix(0x00, 0x48, 0x3c), fix);
        assert_eq!(pmu_boot_fix(0xc0, 0x48, 0x3c), fix);
        // after Rockbox ran, or the state the port was built on: nothing
        assert_eq!(pmu_boot_fix(0x00, 0x88, 0x2f), vec![]);
        assert_eq!(pmu_boot_fix(0x00, 0x08, 0x2f), vec![]);
        // anything else unknown: nothing
        assert_eq!(pmu_boot_fix(0x40, 0x48, 0x3c), vec![]);
        assert_eq!(pmu_boot_fix(0x00, 0x48, 0x3d), vec![]);
        assert_eq!(pmu_boot_fix(0x00, 0x49, 0x3c), vec![]);
    }

    /// The image must stay inside the unit's own FIRM area.
    #[test]
    fn the_image_must_fit_the_firm_area() {
        assert!(image_fits(&[(0xE000, 0x142000)], 0x182270));
        assert!(!image_fits(&[(0xE000, 0x142000), (0x180000, 0x3000)], 0x182270));
        assert!(!image_fits(&[(0xD000, 0x1000)], 0x182270));
    }

    /// mV = 2800 + 14.173 * code, as Rockbox's power-yp3.c.
    #[test]
    fn a_battery_code_converts_to_millivolts() {
        assert_eq!(battery_mv(0x4c), Some(3877));
        assert_eq!(battery_mv(0xcc), Some(3877));
        assert_eq!(battery_mv(0x7f), Some(4599));
    }
}
