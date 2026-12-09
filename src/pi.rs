//! PI: the Parallel Interface. The road to the cartridge.
//!
//! The cartridge ROM appears in the CPU's memory at 0x1000_0000. The CPU can
//! read it directly (slowly, 32 bits at a time) or ask the PI to copy a big
//! chunk into RDRAM with DMA, which is how games load almost everything.
//!
//! Also here: the "ISViewer" debug port at 0x13FF_0000. Development kits had a
//! board there that printed text; test ROMs (like n64-systemtest) use it to tell
//! us their results. Whatever they print goes to our stdout.

use crate::mi;

pub const ISV_BASE: u32 = 0x13FF_0000;
pub const ISV_SIZE: usize = 0x1_0000;

pub struct Pi {
    pub dram_addr: u32,
    pub cart_addr: u32,
    pub rd_len: u32,
    pub wr_len: u32,
    /// Domain timing: [domain][LAT, PWD, PGS, RLS].
    pub dom: [[u32; 4]; 2],
    /// DMA running: CPU cycles until it finishes.
    pub dma_countdown: u64,
    pub dma_busy: bool,
    /// A CPU write to the cartridge bus is "in flight" for this many cycles.
    pub io_countdown: u64,
    pub rom: Vec<u8>,
    /// The ISViewer buffer (64 KB at 0x13FF_0000).
    pub isv: Box<[u8; ISV_SIZE]>,
    /// Everything printed through the ISViewer.
    pub isv_text: Vec<u8>,
    /// Print ISViewer text to stdout as it arrives.
    pub isv_echo: bool,
    /// The last value written to the cart bus (reads during a write return it).
    pub latch: u32,
    /// The cartridge's save chip on the bus at 0x0800_0000 (SRAM or FlashRAM).
    pub backup: Backup,
}

/// What the cartridge has at 0x0800_0000 (PI "domain 2") to keep saves in.
/// (EEPROM saves don't live here: they're reached through the PIF.)
pub enum Backup {
    None,
    /// Battery-backed SRAM: plain memory. 32 KB (256 Kbit), 96 KB (768 Kbit,
    /// three 32 KB banks picked by address bits 18-19) or 128 KB (1 Mbit).
    Sram { data: Vec<u8>, banked: bool },
    /// 128 KB of FlashRAM: a chip you talk to with commands.
    Flash(Flash),
}

/// FlashRAM, as n64brew.dev's "Flash" page describes it. We act like the
/// Matsushita MN63F8MPN chip (byte addressed; programming can only clear bits).
/// Erasing and programming take time, like on the real chip: while it works,
/// the status register shows a "busy" bit, and the OK bit only comes on at the end.
pub struct Flash {
    /// 8 sectors x 128 pages x 128 bytes.
    pub data: Vec<u8>,
    mode: FlashMode,
    /// The 128-byte page buffer for "program page".
    buffer: [u8; 128],
    status: u8,
    /// Set by "sector erase setup" / "chip erase setup": what "erase" will do.
    erase: Option<EraseKind>,
    /// The command register is 32 bits but the bus carries 16 at a time.
    cmd_high: u16,
    /// The erase or program the chip is busy with, and CPU cycles until it's done.
    job: Option<(FlashJob, u64)>,
}

#[derive(Clone, Copy, Debug)]
enum FlashJob {
    Erase(EraseKind),
    Program(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FlashMode {
    ReadArray,
    Status,
    SiliconId,
    LoadPage,
}

#[derive(Clone, Copy, Debug)]
enum EraseKind {
    Sector(usize),
    Chip,
}

/// Status register bits.
const FLASH_ERASE_OK: u8 = 0x08;
const FLASH_PROGRAM_OK: u8 = 0x04;
const FLASH_ERASE_BUSY: u8 = 0x02;
const FLASH_PROGRAM_BUSY: u8 = 0x01;
// (Bit 7, "ready", is left at 0: the save code in Nintendo's own library
// counts 0x08 and 0x48 as "erase went fine", so real chips report those.)

/// How long the jobs take, in CPU cycles (93.75 million per second). n64brew
/// gives these times for the MN63F8MPN: under 280 ms to erase a sector, under
/// 300 ms to erase the whole chip, under 300 us to program a page. We use
/// those numbers (nobody has published exact measurements).
const FLASH_SECTOR_ERASE_CYCLES: u64 = 93_750_000 * 280 / 1000;
const FLASH_CHIP_ERASE_CYCLES: u64 = 93_750_000 * 300 / 1000;
const FLASH_PROGRAM_CYCLES: u64 = 93_750_000 * 300 / 1_000_000;
/// The chip's ID: flash type 0x1111_8001, maker 0x0032 (Matsushita), device 0x00F1.
const FLASH_ID: [u8; 8] = [0x11, 0x11, 0x80, 0x01, 0x00, 0x32, 0x00, 0xF1];
/// The command register's address (flash offset 0x1_0000).
const FLASH_CIR: u32 = 0x0801_0000;

impl Flash {
    pub fn new() -> Flash {
        Flash {
            data: vec![0xFF; 0x2_0000],
            mode: FlashMode::ReadArray,
            buffer: [0xFF; 128],
            status: 0,
            erase: None,
            cmd_high: 0,
            job: None,
        }
    }

    /// Advance time: finish the erase / program when its time is up.
    pub fn tick(&mut self, cycles: u64) {
        let Some((job, left)) = self.job else { return };
        if left > cycles {
            self.job = Some((job, left - cycles));
            return;
        }
        self.job = None;
        match job {
            FlashJob::Erase(kind) => {
                // Erasing sets all the bits back to 1.
                let range = match kind {
                    EraseKind::Sector(s) => s * 0x4000..(s + 1) * 0x4000,
                    EraseKind::Chip => 0..self.data.len(),
                };
                self.data[range].fill(0xFF);
                self.status = (self.status & !FLASH_ERASE_BUSY) | FLASH_ERASE_OK;
            }
            FlashJob::Program(page) => {
                // This chip can only clear bits, so programming is an AND.
                // Then the page buffer is all 1s again.
                let base = page * 128;
                for (d, b) in self.data[base..base + 128].iter_mut().zip(self.buffer.iter()) {
                    *d &= *b;
                }
                self.buffer = [0xFF; 128];
                self.status = (self.status & !FLASH_PROGRAM_BUSY) | FLASH_PROGRAM_OK;
            }
        }
    }

    /// Start an erase or program. The chip switches to status mode by itself
    /// so the game can watch the busy bit.
    fn start(&mut self, job: FlashJob) {
        let (busy, cycles) = match job {
            FlashJob::Erase(EraseKind::Sector(_)) => (FLASH_ERASE_BUSY, FLASH_SECTOR_ERASE_CYCLES),
            FlashJob::Erase(EraseKind::Chip) => (FLASH_ERASE_BUSY, FLASH_CHIP_ERASE_CYCLES),
            FlashJob::Program(_) => (FLASH_PROGRAM_BUSY, FLASH_PROGRAM_CYCLES),
        };
        self.status |= busy;
        self.job = Some((job, cycles));
        self.mode = FlashMode::Status;
    }

    fn read16(&self, addr: u32) -> u16 {
        let o = (addr & 0x1_FFFE) as usize;
        match self.mode {
            FlashMode::ReadArray => u16::from_be_bytes([self.data[o], self.data[o + 1]]),
            // "00 <STATUS>": the status byte in the low half of every 16 bits.
            FlashMode::Status | FlashMode::LoadPage => self.status as u16,
            FlashMode::SiliconId => u16::from_be_bytes([FLASH_ID[o & 7], FLASH_ID[(o & 7) + 1]]),
        }
    }

    fn write16(&mut self, addr: u32, v: u16) {
        if addr & !1 == FLASH_CIR {
            self.cmd_high = v;
            return;
        }
        if addr & !1 == FLASH_CIR + 2 {
            self.command(((self.cmd_high as u32) << 16) | v as u32);
            return;
        }
        match self.mode {
            FlashMode::LoadPage => {
                // Data for the page buffer (usually a 128-byte DMA).
                let o = (addr & 0x7E) as usize;
                self.buffer[o..o + 2].copy_from_slice(&v.to_be_bytes());
            }
            // On this chip, writing anything in status mode clears the OK bits.
            FlashMode::Status => self.status &= !(FLASH_ERASE_OK | FLASH_PROGRAM_OK),
            _ => {}
        }
    }

    fn command(&mut self, cmd: u32) {
        let page = (cmd & 0x3FF) as usize;
        match cmd >> 24 {
            0x3C => self.erase = Some(EraseKind::Chip),
            0x4B => self.erase = Some(EraseKind::Sector(page / 128)),
            // While an erase or program is running, the chip can't start
            // another one; those commands are ignored.
            0x78 if self.job.is_none() => {
                // Erase (only after a setup command).
                if let Some(kind) = self.erase.take() {
                    self.start(FlashJob::Erase(kind));
                }
            }
            0xB4 => self.mode = FlashMode::LoadPage,
            0xA5 if self.job.is_none() => self.start(FlashJob::Program(page)),
            0xD2 => self.mode = FlashMode::Status,
            0xE1 => self.mode = FlashMode::SiliconId,
            0xF0 => self.mode = FlashMode::ReadArray,
            _ => {}
        }
    }
}

impl Default for Flash {
    fn default() -> Flash {
        Flash::new()
    }
}

impl Backup {
    /// The save memory as one block of bytes (for saving to a file), if any.
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Backup::None => None,
            Backup::Sram { data, .. } => Some(data),
            Backup::Flash(f) => Some(&f.data),
        }
    }

    pub fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        match self {
            Backup::None => None,
            Backup::Sram { data, .. } => Some(data),
            Backup::Flash(f) => Some(&mut f.data),
        }
    }

    /// Where in the SRAM a bus address lands.
    fn sram_offset(addr: u32, len: usize, banked: bool) -> usize {
        let a = addr as usize & 0x7_FFFF;
        if banked {
            // Bank number in address bits 18-19, 32 KB per bank.
            (((a >> 18) % 3) * 0x8000 + (a & 0x7FFF)) % len
        } else {
            a % len
        }
    }

    fn read16(&self, addr: u32) -> Option<u16> {
        match self {
            Backup::None => None,
            Backup::Sram { data, banked } => {
                let o = Self::sram_offset(addr & !1, data.len(), *banked);
                Some(u16::from_be_bytes([data[o], data[o + 1]]))
            }
            Backup::Flash(f) => Some(f.read16(addr)),
        }
    }

    fn write16(&mut self, addr: u32, v: u16) {
        match self {
            Backup::None => {}
            Backup::Sram { data, banked } => {
                let o = Self::sram_offset(addr & !1, data.len(), *banked);
                data[o..o + 2].copy_from_slice(&v.to_be_bytes());
            }
            Backup::Flash(f) => f.write16(addr, v),
        }
    }
}

impl Pi {
    pub fn new(rom: Vec<u8>) -> Pi {
        Pi {
            dram_addr: 0,
            cart_addr: 0,
            rd_len: 0x7F,
            wr_len: 0x7F,
            dom: [[0; 4]; 2],
            dma_countdown: 0,
            dma_busy: false,
            io_countdown: 0,
            rom,
            isv: Box::new([0; ISV_SIZE]),
            isv_text: Vec::new(),
            isv_echo: true,
            latch: 0,
            backup: Backup::None,
        }
    }

    /// Which timing domain a PI bus address uses (0 = domain 1, 1 = domain 2).
    fn domain(addr: u32) -> usize {
        match addr {
            0x0500_0000..=0x05FF_FFFF | 0x0800_0000..=0x0FFF_FFFF => 1,
            _ => 0,
        }
    }

    /// Is the ISViewer at this address? (Only if the ROM doesn't reach that far.)
    fn is_isv(&self, addr: u32) -> bool {
        (ISV_BASE..ISV_BASE + ISV_SIZE as u32).contains(&addr) && self.rom.len() <= (ISV_BASE - 0x1000_0000) as usize
    }

    /// Read 16 bits from the PI bus (what one bus cycle carries).
    fn bus_read16(&self, addr: u32) -> u16 {
        let addr = addr & !1;
        if (0x0800_0000..0x1000_0000).contains(&addr) {
            if let Some(v) = self.backup.read16(addr) {
                return v;
            }
        }
        if (0x1000_0000..0x1FC0_0000).contains(&addr) {
            if self.is_isv(addr) {
                let o = (addr - ISV_BASE) as usize;
                return u16::from_be_bytes([self.isv[o], self.isv[o + 1]]);
            }
            let o = (addr - 0x1000_0000) as usize;
            if o + 1 < self.rom.len() {
                return u16::from_be_bytes([self.rom[o], self.rom[o + 1]]);
            }
        }
        // Nothing answers: "open bus" returns the low 16 bits of the address.
        addr as u16
    }

    fn bus_write16(&mut self, addr: u32, v: u16) {
        let addr = addr & !1;
        if self.is_isv(addr) {
            let o = (addr - ISV_BASE) as usize;
            self.isv[o..o + 2].copy_from_slice(&v.to_be_bytes());
        }
        if (0x0800_0000..0x1000_0000).contains(&addr) {
            self.backup.write16(addr, v);
        }
        // ROM ignores writes.
    }

    /// A CPU read of the cartridge bus (always a 32-bit word = two bus reads).
    pub fn cart_read32(&mut self, addr: u32) -> u32 {
        if self.io_countdown > 0 {
            // A write is still going out on the bus: the next read sees the
            // written value instead (and that "uses it up").
            self.io_countdown = 0;
            return self.latch;
        }
        let a = addr & !3;
        // The cartridge bus is 16 bits wide, so a word is two reads, at a and
        // a + 2. They use the PI's own address counter (the one PI_CART_ADDR
        // shows), which moves on 2 bytes per read: afterwards it reads a + 4.
        // (Hardware proof: PeterLemon's DMAAlignment-PI-ROM-FROM checks that
        // PI_CART_ADDR is 0x1000000C at the start, which is where IPL3's last
        // read, of the entry point at 0x10000008, leaves it.)
        self.cart_addr = a + 4;
        // FlashRAM in silicon ID mode: CPU reads only ever see the first word.
        let a = match &self.backup {
            Backup::Flash(f) if f.mode == FlashMode::SiliconId && (0x0800_0000..0x1000_0000).contains(&a) => a & !7,
            _ => a,
        };
        ((self.bus_read16(a) as u32) << 16) | self.bus_read16(a + 2) as u32
    }

    /// A 16-bit CPU read (LH) from the cartridge bus. On real hardware this is
    /// "broken": halfwords at addresses 2, 6, 10... can't be reached, you get
    /// the first half of the NEXT word instead. (Tested on hardware by n64-systemtest.)
    pub fn cart_read16(&mut self, addr: u32) -> u16 {
        let word = ((addr & !1) + 3) & !3;
        (self.cart_read32(word) >> 16) as u16
    }

    /// An 8-bit CPU read (LB): same quirk as 16-bit reads.
    pub fn cart_read8(&mut self, addr: u32) -> u8 {
        let h = self.cart_read16(addr);
        if addr & 1 == 0 { (h >> 8) as u8 } else { h as u8 }
    }

    /// A CPU write to the cartridge bus.
    pub fn cart_write32(&mut self, addr: u32, v: u32) {
        let a = addr & !3;
        if self.is_isv(a) {
            self.bus_write16(a, (v >> 16) as u16);
            self.bus_write16(a + 2, v as u16);
            if a == ISV_BASE + 0x14 {
                // Writing the length register prints that many bytes of the buffer.
                let len = (v as usize).min(ISV_SIZE - 0x20);
                let text = self.isv[0x20..0x20 + len].to_vec();
                if self.isv_echo {
                    use std::io::Write;
                    let mut out = std::io::stdout();
                    let _ = out.write_all(&text);
                    let _ = out.flush();
                }
                self.isv_text.extend_from_slice(&text);
            }
            return;
        }
        if self.io_countdown > 0 {
            // The bus is still busy with the last write: this one is dropped.
            return;
        }
        self.latch = v;
        self.io_countdown = 200; // about how long hardware keeps it (CPU cycles)
        self.bus_write16(a, (v >> 16) as u16);
        self.bus_write16(a + 2, v as u16);
    }

    pub fn status(&self) -> u32 {
        (self.dma_busy as u32) | (((self.io_countdown > 0) as u32) << 1)
    }

    pub fn read_reg(&self, addr: u32, mi: &mi::Mi) -> u32 {
        match (addr >> 2) & 0xF {
            0 => self.dram_addr,
            1 => self.cart_addr,
            2 => self.rd_len,
            3 => self.wr_len,
            4 => self.status() | if mi.intr & mi::PI != 0 { 8 } else { 0 },
            r @ 5..=12 => {
                let d = ((r - 5) / 4) as usize;
                self.dom[d][((r - 5) % 4) as usize]
            }
            _ => 0,
        }
    }

    /// Write a PI register. DMAs copy their data right away; the "busy" time
    /// and the interrupt at the end are timed.
    pub fn write_reg(&mut self, addr: u32, v: u32, rdram: &mut [u8], mi: &mut mi::Mi) {
        match (addr >> 2) & 0xF {
            0 => self.dram_addr = v & 0xFF_FFFE,
            1 => self.cart_addr = v & !1,
            2 => {
                self.rd_len = v & 0xFF_FFFF;
                self.dma_to_cart(rdram);
            }
            3 => {
                self.wr_len = v & 0xFF_FFFF;
                self.dma_from_cart(rdram);
            }
            4 => {
                if v & 1 != 0 {
                    // Reset the DMA controller.
                    self.dma_busy = false;
                    self.dma_countdown = 0;
                }
                if v & 2 != 0 {
                    mi.clear(mi::PI);
                }
            }
            r @ 5..=12 => {
                let d = ((r - 5) / 4) as usize;
                let k = ((r - 5) % 4) as usize;
                let mask = [0xFF, 0xFF, 0xF, 0x3][k];
                self.dom[d][k] = v & mask;
            }
            _ => {}
        }
    }

    /// How long a DMA of `bytes` takes, in CPU cycles, using the domain's timing.
    fn dma_cycles(&self, cart: u32, bytes: u32) -> u64 {
        let d = self.dom[Self::domain(cart)];
        let (lat, pwd, pgs, rls) = (d[0] as u64, d[1] as u64, d[2] as u64, d[3] as u64);
        let page = 1u64 << (pgs + 2);
        let words = (bytes as u64).div_ceil(2);
        let pages = (bytes as u64).div_ceil(page).max(1);
        let rcp = 14 + pages * (lat + 1 + 4) + words * (pwd + 1 + rls + 1);
        rcp * 3 / 2 // RCP clock is 2/3 of the CPU clock
    }

    /// Cartridge -> RDRAM, in blocks of up to 128 bytes like the real PI.
    fn dma_from_cart(&mut self, rdram: &mut [u8]) {
        // The PI copies in blocks of up to 128 bytes that never cross a 2 KB RDRAM
        // page. When the RDRAM address isn't a multiple of 8 ("misaligned" by m),
        // the first block loses its last m bytes (they're read from the cart but
        // never written). These rules were measured on real hardware by
        // n64-systemtest's PI DMA tests.
        let n = self.wr_len + 1;
        let dram = self.dram_addr & 0xFF_FFFF;
        let cart = self.cart_addr;
        let m = dram & 7;
        let page_left = |pos: u32| 0x800 - ((dram + pos) & 0x7FF);
        let first_max = (128 - m).min(page_left(0));
        // A tiny first block (the page ends within this 8-byte group) behaves a bit
        // differently: the "lost bytes" problem moves on to the next block too.
        let tiny = first_max <= 8;
        // Odd lengths get rounded up to even once the transfer reaches the end of
        // the first block (smaller ones are exact, thanks to byte masks).
        let threshold = if tiny { first_max } else { first_max - 2 };
        let rom = if n >= threshold { (n + 1) & !1 } else { n };

        let mut write = |pos: u32, data: u32, count: u32, pi: &mut Self| {
            for k in 0..count {
                let c = cart + data + k;
                let w = pi.bus_read16(c & !1);
                let byte = if c & 1 == 0 { (w >> 8) as u8 } else { w as u8 };
                let a = ((dram + pos + k) & 0xFF_FFFF) as usize;
                if a < rdram.len() {
                    rdram[a] = byte;
                }
            }
        };

        let mut pos; // how far into RDRAM we've got
        if rom < first_max {
            write(0, 0, rom.saturating_sub(m), self);
            pos = rom.saturating_sub(m);
        } else {
            write(0, 0, first_max.saturating_sub(m), self);
            pos = first_max;
            let mut data = first_max;
            let mut quirk = tiny;
            while data < rom {
                if quirk {
                    // The block after a tiny first block also loses m bytes, and
                    // everything after it lands m bytes further along.
                    let count = (128 - m).min(rom - data);
                    write(pos, data, count, self);
                    data += count;
                    pos += if data < rom { 128 } else { count };
                    quirk = false;
                } else {
                    let count = 128.min(page_left(pos)).min(rom - data);
                    write(pos, data, count, self);
                    data += count;
                    pos += count;
                }
            }
        }
        self.dram_addr = (dram + pos + 7) & 0xFF_FFF8;
        self.cart_addr = cart + ((rom + 1) & !1);
        self.wr_len = if n < 8 { 0x7F - m } else { 0x7F };
        self.dma_busy = true;
        self.dma_countdown = self.dma_cycles(self.cart_addr, n);
    }

    /// RDRAM -> cartridge (only the ISViewer listens for now).
    fn dma_to_cart(&mut self, rdram: &mut [u8]) {
        let len = (self.rd_len + 1 + 1) & !1;
        for i in (0..len).step_by(2) {
            let a = ((self.dram_addr + i) & 0xFF_FFFE) as usize;
            let w = if a + 1 < rdram.len() { u16::from_be_bytes([rdram[a], rdram[a + 1]]) } else { 0 };
            self.bus_write16(self.cart_addr + i, w);
        }
        self.dram_addr = (self.dram_addr + len + 7) & 0xFF_FFF8;
        self.cart_addr += len;
        self.rd_len = 0x7F;
        self.dma_busy = true;
        self.dma_countdown = self.dma_cycles(self.cart_addr, len);
    }

    /// Advance time. Returns true when a DMA just finished (PI interrupt).
    /// How many CPU cycles `tick` can be given without a DMA or a FlashRAM job finishing.
    pub fn quiet_cycles(&self) -> u64 {
        let mut q = u64::MAX;
        if let Backup::Flash(f) = &self.backup {
            if let Some((_, left)) = f.job {
                q = left; // it finishes once `cycles` reaches `left`
            }
        }
        if self.dma_busy {
            q = q.min(self.dma_countdown);
        }
        q
    }

    pub fn tick(&mut self, cycles: u64) -> bool {
        if let Backup::Flash(f) = &mut self.backup {
            f.tick(cycles);
        }
        if self.io_countdown > 0 {
            self.io_countdown = self.io_countdown.saturating_sub(cycles);
        }
        if self.dma_busy {
            if self.dma_countdown <= cycles {
                self.dma_busy = false;
                self.dma_countdown = 0;
                return true;
            }
            self.dma_countdown -= cycles;
        }
        false
    }
}

// The ROM itself isn't in a save state (it's the cartridge, which doesn't change),
// and isv_echo is a setting of ours, not part of the console.
crate::snap!(Pi { dram_addr, cart_addr, rd_len, wr_len, dom, dma_countdown, dma_busy, io_countdown, isv, isv_text, latch,
    backup } skip { rom, isv_echo });
crate::snap!(Flash { data, mode, buffer, status, erase, cmd_high, job });
crate::snap_enum!(FlashMode { ReadArray, Status, SiliconId, LoadPage });

/// The save memory: which kind it is comes with the cartridge, so only its contents are kept.
impl crate::state::Snap for Backup {
    fn save(&self, out: &mut Vec<u8>) {
        use crate::state::piece;
        match self {
            Backup::None => {}
            Backup::Sram { data, banked } => {
                piece(out, "sram", |o| data.save(o));
                piece(out, "banked", |o| banked.save(o));
            }
            Backup::Flash(f) => piece(out, "flash", |o| f.save(o)),
        }
    }
    fn load(&mut self, data: &[u8]) {
        use crate::state::{find, pieces};
        let list = pieces(data);
        match self {
            Backup::None => {}
            Backup::Sram { data, banked } => {
                if let Some(d) = find(&list, "sram") {
                    data.load(d);
                }
                if let Some(d) = find(&list, "banked") {
                    banked.load(d);
                }
            }
            Backup::Flash(f) => {
                if let Some(d) = find(&list, "flash") {
                    f.load(d);
                }
            }
        }
    }
}

/// An erase: 0 = the whole chip, 1 + n = sector n.
fn erase_code(e: EraseKind) -> u64 {
    match e {
        EraseKind::Chip => 0,
        EraseKind::Sector(s) => 1 + s as u64,
    }
}
fn erase_from(c: u64) -> EraseKind {
    if c == 0 { EraseKind::Chip } else { EraseKind::Sector(c as usize - 1) }
}

impl crate::state::Snap for Option<EraseKind> {
    fn save(&self, out: &mut Vec<u8>) {
        if let Some(e) = self {
            crate::state::Snap::save(&erase_code(*e), out);
        }
    }
    fn load(&mut self, data: &[u8]) {
        let mut c = u64::MAX;
        crate::state::Snap::load(&mut c, data);
        *self = if c == u64::MAX { None } else { Some(erase_from(c)) };
    }
}

/// A job the chip is busy with: (0 = erase / 1 = program, which, cycles left).
impl crate::state::Snap for Option<(FlashJob, u64)> {
    fn save(&self, out: &mut Vec<u8>) {
        if let Some((job, left)) = self {
            let (kind, which) = match job {
                FlashJob::Erase(e) => (0u8, erase_code(*e)),
                FlashJob::Program(p) => (1u8, *p as u64),
            };
            crate::state::Snap::save(&(kind, which, *left), out);
        }
    }
    fn load(&mut self, data: &[u8]) {
        if data.is_empty() {
            *self = None;
            return;
        }
        let mut t = (0u8, 0u64, 0u64);
        crate::state::Snap::load(&mut t, data);
        let job = if t.0 == 0 { FlashJob::Erase(erase_from(t.1)) } else { FlashJob::Program(t.1 as usize) };
        *self = Some((job, t.2));
    }
}
