//! The bus: everything the CPU can reach, by physical address.
//!
//! Physical memory map (n64brew "Memory map"):
//!   0x0000_0000..0x03EF_FFFF  RDRAM (4 MB, or 8 MB with the Expansion Pak)
//!   0x03F0_0000..0x03FF_FFFF  RDRAM chip registers
//!   0x0400_0000..0x0403_FFFF  RSP DMEM + IMEM (8 KB, mirrored)
//!   0x0404_0000..0x040F_FFFF  RSP registers
//!   0x0410_0000                DP (RDP) command registers
//!   0x0430_0000                MI   0x0440_0000  VI   0x0450_0000  AI
//!   0x0460_0000                PI   0x0470_0000  RI   0x0480_0000  SI
//!   0x0500_0000..0x1FBF_FFFF  the cartridge bus (ROM at 0x1000_0000)
//!   0x1FC0_0000..0x1FC0_07FF  PIF boot ROM + 64 bytes of PIF RAM at the end
//!
//! The bus also keeps time: `tick` moves the VI, AI, PI, SI and RSP along.

use crate::ai::Ai;
use crate::mi::{self, Mi};
use crate::pi::Pi;
use crate::pif::Pif;
use crate::rdp::Rdp;
use crate::rsp::Rsp;
use crate::si::Si;
use crate::vi::Vi;

pub struct Bus {
    pub rdram: Vec<u8>,
    /// The RDRAM chips' own registers (stored, not simulated).
    pub rdram_regs: [u32; 256],
    /// State of the pseudo-random RDRAM refresh delays (see refresh_wait).
    refresh_lfsr: u16,
    /// RI registers: MODE, CONFIG, CURRENT_LOAD, SELECT, REFRESH, LATENCY, ERROR, BANK_STATUS.
    pub ri: [u32; 8],
    pub rsp: Rsp,
    pub rdp: Rdp,
    pub mi: Mi,
    pub vi: Vi,
    pub ai: Ai,
    pub pi: Pi,
    pub si: Si,
    pub pif: Pif,
    /// CPU cycles that have gone by.
    pub now: u64,
    /// RSP time owed, in CPU cycles (the RSP runs at 2/3 of the CPU's speed).
    rsp_debt: u64,
    /// Set when the VI finishes a frame (the main loop clears it).
    pub frame_done: bool,
    /// The VI, AI, PI, SI, RDP and RSP have been moved along up to this CPU cycle
    /// (see `tick`: they can lag behind `now` while nothing is happening).
    synced: u64,
    /// The first CPU cycle at which one of them could do something. Until then
    /// `tick` only counts time. 0 = work it out again at the next tick.
    horizon: u64,
}

impl Bus {
    pub fn new(rom: Vec<u8>, rdram_size: usize, pif: Pif) -> Bus {
        let mut vi = Vi::new();
        vi.line_countdown = vi.cycles_per_line();
        Bus {
            rdram: vec![0; rdram_size],
            rdram_regs: [0; 256],
            refresh_lfsr: 0xACE1,
            ri: [0; 8],
            rsp: Rsp::new(),
            rdp: Rdp::new(),
            mi: Mi::new(),
            vi,
            ai: Ai::new(),
            pi: Pi::new(rom),
            si: Si::new(),
            pif,
            now: 0,
            rsp_debt: 0,
            frame_done: false,
            synced: 0,
            horizon: 0,
        }
    }

    /// The CPU's interrupt line from the MI.
    #[inline]
    pub fn irq_line(&self) -> bool {
        self.mi.irq_line()
    }

    /// Copy the RSP's interrupt line into the MI.
    #[inline]
    fn sync_sp(&mut self) {
        if self.rsp.interrupt {
            self.mi.intr |= mi::SP;
        } else {
            self.mi.intr &= !mi::SP;
        }
    }

    /// How many extra CPU cycles the CPU waits for an uncached READ of this address.
    /// RDRAM: 31 (n64-systemtest measured an uncached LW at 32 cycles in total).
    /// While the VI is scanning out a picture it shares RDRAM with the CPU, which
    /// costs about one more cycle, or four if the address is in the same 1 MB
    /// RDRAM chip as the picture the VI is reading. The other numbers are estimates.
    #[inline]
    pub fn access_cycles(&mut self, paddr: u32) -> u64 {
        match paddr {
            0x0000_0000..=0x03EF_FFFF => {
                let same_chip = (paddr ^ self.vi.origin) & 0x0070_0000 == 0;
                31 + self.vi_busy() * if same_chip { 4 } else { 1 } + self.refresh_wait()
            }
            0x03F0_0000..=0x04FF_FFFF => 20,
            0x0500_0000..=0x1FBF_FFFF => 40,
            0x1FC0_0000..=0x1FC0_07FF => 60,
            _ => 20,
        }
    }

    /// How many extra cycles filling a cache line of `bytes` bytes from this address costs.
    /// A data cache miss (16 bytes) was measured at 41 cycles in total for the LW
    /// (n64-systemtest). The instruction cache's 32-byte lines take 5 more: that's
    /// what makes PeterLemon's ExceptionCompareDisabled runs 4 and 5 come out the
    /// same as on hardware (0x52 and 0x45 Count ticks; run 4 goes through three
    /// instruction cache misses in the exception handler, run 5 through two).
    #[inline]
    pub fn fill_cycles(&mut self, paddr: u32, bytes: usize) -> u64 {
        let base = if bytes > 16 { 45 } else { 40 };
        match paddr {
            0x0000_0000..=0x03EF_FFFF => base + self.vi_busy() + self.refresh_wait(),
            _ => self.access_cycles(paddr) + bytes as u64 / 4 * 2,
        }
    }

    /// RDRAM has to stop now and then to refresh its memory cells, and an access
    /// that arrives then has to wait. On hardware this makes the SAME load take a
    /// few cycles longer once in a while (n64-systemtest: an uncached LW is
    /// usually 32 cycles but averages about 33-34, with rare ones up to ~90).
    /// We don't know the exact refresh schedule, so we use a fixed pseudo-random
    /// sequence (always the same, so runs are repeatable): about one access in 7
    /// waits 1 to 20 extra cycles.
    fn refresh_wait(&mut self) -> u64 {
        // 16-bit Galois LFSR.
        let mut x = self.refresh_lfsr;
        let bit = x & 1;
        x >>= 1;
        if bit != 0 {
            x ^= 0xB400;
        }
        self.refresh_lfsr = x;
        if x % 7 == 0 { 1 + (x >> 3) as u64 % 20 } else { 0 }
    }

    /// 1 if the VI is busy reading the frame buffer, else 0.
    #[inline]
    fn vi_busy(&self) -> u64 {
        (self.vi.ctrl & 3 != 0) as u64
    }

    // ------------------------------------------------------------------
    // 32-bit register-style access (everything except RDRAM works in words)
    // ------------------------------------------------------------------

    /// RDRAM is about to be read or written by something other than the RDP: if
    /// the RDP is drawing on its own thread, let it finish there first.
    #[inline]
    pub fn ram(&mut self, addr: u32, len: usize, write: bool) {
        self.rdp.ram_access(&mut self.rdram, addr, len, write);
    }

    pub fn read32(&mut self, paddr: u32) -> u32 {
        let a = paddr & !3;
        if (a as usize) < self.rdram.len() {
            self.ram(a, 4, false);
            let i = a as usize;
            return u32::from_be_bytes([self.rdram[i], self.rdram[i + 1], self.rdram[i + 2], self.rdram[i + 3]]);
        }
        // Anything that isn't RDRAM belongs to a part that keeps time: bring it up to date.
        self.sync();
        match a {
            0x0000_0000..=0x03EF_FFFF => 0, // past the installed RDRAM: no mirroring, reads 0
            0x03F0_0000..=0x03FF_FFFF => self.rdram_regs[((a >> 2) & 0xFF) as usize],
            0x0400_0000..=0x0403_FFFF => self.rsp.read_mem(a & 0x1FFF),
            0x0404_0000..=0x040F_FFFF => self.rsp.read_reg(a),
            0x0410_0000..=0x041F_FFFF => self.rdp.read(a),
            0x0430_0000..=0x043F_FFFF => self.mi.read(a),
            0x0440_0000..=0x044F_FFFF => self.vi.read(a),
            0x0450_0000..=0x045F_FFFF => self.ai.read(a),
            0x0460_0000..=0x046F_FFFF => self.pi.read_reg(a, &self.mi),
            0x0470_0000..=0x047F_FFFF => self.ri[((a >> 2) & 7) as usize],
            0x0480_0000..=0x048F_FFFF => self.si_read(a),
            0x0500_0000..=0x1FBF_FFFF => self.pi.cart_read32(a),
            0x1FC0_07C0..=0x1FC0_07FF => {
                let o = (a & 0x3F) as usize;
                u32::from_be_bytes([self.pif.ram[o], self.pif.ram[o + 1], self.pif.ram[o + 2], self.pif.ram[o + 3]])
            }
            // PIF boot ROM: only there with a genuine pifdata.bin (boot.rs); else 0
            0x1FC0_0000..=0x1FC0_07BF => self.pif.rom_word(paddr - 0x1FC0_0000),
            0x1FD0_0000..=0x7FFF_FFFF => self.pi.cart_read32(a),
            _ => 0,
        }
    }

    pub fn write32(&mut self, paddr: u32, v: u32) {
        let a = paddr & !3;
        if (a as usize) < self.rdram.len() {
            self.rdram_write(a, 4, v as u64);
            return;
        }
        self.sync();
        match a {
            0x0000_0000..=0x03EF_FFFF => {}
            0x03F0_0000..=0x03FF_FFFF => self.rdram_regs[((a >> 2) & 0xFF) as usize] = v,
            0x0400_0000..=0x0403_FFFF => self.rsp.write_mem(a & 0x1FFF, v),
            0x0404_0000..=0x040F_FFFF => {
                self.rsp.write_reg(a, v, &mut self.rdram);
                self.sync_sp();
            }
            0x0410_0000..=0x041F_FFFF => {
                let dmem = &self.rsp.mem[..0x1000];
                if self.rdp.write(a, v, &mut self.rdram, dmem) {
                    self.mi.raise(mi::DP);
                }
            }
            0x0430_0000..=0x043F_FFFF => self.mi.write(a, v),
            0x0440_0000..=0x044F_FFFF => {
                if self.vi.write(a, v) {
                    self.mi.clear(mi::VI);
                }
            }
            0x0450_0000..=0x045F_FFFF => {
                let (started, clear) = self.ai.write(a, v);
                if started {
                    self.mi.raise(mi::AI);
                }
                if clear {
                    self.mi.clear(mi::AI);
                }
            }
            0x0460_0000..=0x046F_FFFF => {
                // A DMA (it happens right away) reads or writes RDRAM from DRAM_ADDR.
                match (a >> 2) & 0xF {
                    2 => self.ram(self.pi.dram_addr & !7, (v & 0xFF_FFFF) as usize + 24, false),
                    3 => self.ram(self.pi.dram_addr & !7, (v & 0xFF_FFFF) as usize + 24, true),
                    _ => {}
                }
                self.pi.write_reg(a, v, &mut self.rdram, &mut self.mi)
            }
            0x0470_0000..=0x047F_FFFF => {
                let r = ((a >> 2) & 7) as usize;
                self.ri[r] = v;
            }
            0x0480_0000..=0x048F_FFFF => self.si_write(a, v),
            0x0500_0000..=0x1FBF_FFFF | 0x1FD0_0000..=0x7FFF_FFFF => self.pi.cart_write32(a, v),
            0x1FC0_07C0..=0x1FC0_07FF => {
                let o = (a & 0x3F) as usize;
                self.pif.ram[o..o + 4].copy_from_slice(&v.to_be_bytes());
                self.pif.command_written();
            }
            _ => {}
        }
    }

    fn si_read(&mut self, a: u32) -> u32 {
        match (a >> 2) & 7 {
            0 => self.si.dram_addr,
            6 => self.si.status(self.mi.intr & mi::SI != 0),
            _ => 0,
        }
    }

    fn si_write(&mut self, a: u32, v: u32) {
        match (a >> 2) & 7 {
            0 => self.si.dram_addr = v & 0xFF_FFFF,
            1 => {
                self.pif.now = self.now; // for the cartridge clock
                self.si.start_read(&mut self.pif)
            }
            4 => {
                self.ram(self.si.dram_addr & 0xFF_FFF8, 64, false);
                self.si.start_write(&mut self.pif, &self.rdram)
            }
            6 => self.mi.clear(mi::SI),
            _ => {}
        }
    }

    /// Write to RDRAM, honoring MI "repeat mode" (fills a pattern, used to clear memory fast).
    fn rdram_write(&mut self, a: u32, size: usize, v: u64) {
        let i = a as usize;
        if self.mi.mode & (1 << 7) != 0 {
            self.ram(a & !0x7FF, 0x800, true);
            // Repeat mode: the store's data is repeated as a pattern. The length
            // (RepeatCount+1) counts from the 8-byte boundary below the address, and
            // the writing wraps around inside the same 2 KB block (tested on hardware).
            let count = (self.mi.mode & 0x7F) as usize + 1;
            let pattern: [u8; 8] = if size == 8 {
                v.to_be_bytes()
            } else {
                // Narrow stores put the whole register, shifted into place, on the bus.
                let w = ((v as u32) << (8 * ((4 - size.min(4)) - (i & 3)))).to_be_bytes();
                [w[0], w[1], w[2], w[3], w[0], w[1], w[2], w[3]]
            };
            let base8 = i & !7;
            let block = i & !0x7FF;
            for k in (i & 7)..count {
                let o = block | ((base8 + k) & 0x7FF);
                if o < self.rdram.len() {
                    self.rdram[o] = pattern[k & 7];
                }
            }
            self.mi.mode &= !(1 << 7);
            return;
        }
        self.ram(a, size, true);
        for k in 0..size {
            if i + k < self.rdram.len() {
                self.rdram[i + k] = (v >> (8 * (size - 1 - k))) as u8;
            }
        }
    }

    // ------------------------------------------------------------------
    // Any-size access, as the CPU does it
    // ------------------------------------------------------------------

    /// Is this physical address on the cartridge bus (ROM, SRAM, ...)?
    #[inline]
    fn is_cart(paddr: u32) -> bool {
        matches!(paddr, 0x0500_0000..=0x1FBF_FFFF | 0x1FD0_0000..=0x7FFF_FFFF)
    }

    pub fn read8(&mut self, paddr: u32) -> u8 {
        if (paddr as usize) < self.rdram.len() {
            self.ram(paddr, 1, false);
            return self.rdram[paddr as usize];
        }
        if Self::is_cart(paddr) {
            self.sync();
            return self.pi.cart_read8(paddr);
        }
        let w = self.read32(paddr);
        (w >> (8 * (3 - (paddr & 3)))) as u8
    }

    pub fn read16(&mut self, paddr: u32) -> u16 {
        let i = paddr as usize;
        if i + 1 < self.rdram.len() {
            self.ram(paddr, 2, false);
            return u16::from_be_bytes([self.rdram[i], self.rdram[i + 1]]);
        }
        if Self::is_cart(paddr) {
            self.sync();
            return self.pi.cart_read16(paddr);
        }
        let w = self.read32(paddr);
        (w >> (8 * (2 - (paddr & 2)))) as u16
    }

    pub fn read64(&mut self, paddr: u32) -> u64 {
        let hi = self.read32(paddr) as u64;
        let lo = self.read32(paddr + 4) as u64;
        (hi << 32) | lo
    }

    /// A byte/halfword store. RDRAM masks it to the right bytes; everything else
    /// sees a full 32-bit write of the register shifted into place (so the other
    /// bytes of the word get the register's other bytes, as on hardware).
    pub fn write8(&mut self, paddr: u32, reg: u64) {
        if (paddr as usize) < self.rdram.len() {
            self.rdram_write(paddr, 1, reg);
            return;
        }
        let w = (reg as u32) << (8 * (3 - (paddr & 3)));
        self.write32(paddr, w);
    }

    pub fn write16(&mut self, paddr: u32, reg: u64) {
        if (paddr as usize) + 1 < self.rdram.len() {
            self.rdram_write(paddr, 2, reg);
            return;
        }
        let w = (reg as u32) << (8 * (2 - (paddr & 2)));
        self.write32(paddr, w);
    }

    pub fn write64(&mut self, paddr: u32, v: u64) {
        if (paddr as usize) + 7 < self.rdram.len() {
            self.rdram_write(paddr, 8, v);
            return;
        }
        // Outside RDRAM the bus is only 32 bits wide: a 64-bit store only
        // delivers its upper half, to the given address. (Tested on hardware.)
        self.write32(paddr, (v >> 32) as u32);
    }

    /// Fill a cache line from memory.
    pub fn read_block(&mut self, paddr: u32, buf: &mut [u8]) {
        let i = paddr as usize;
        if i + buf.len() <= self.rdram.len() {
            self.ram(paddr, buf.len(), false);
            buf.copy_from_slice(&self.rdram[i..i + buf.len()]);
            return;
        }
        for (k, chunk) in buf.chunks_exact_mut(4).enumerate() {
            chunk.copy_from_slice(&self.read32(paddr + k as u32 * 4).to_be_bytes());
        }
    }

    /// Write a cache line back to memory.
    pub fn write_block(&mut self, paddr: u32, buf: &[u8]) {
        let i = paddr as usize;
        if i + buf.len() <= self.rdram.len() && self.mi.mode & (1 << 7) == 0 {
            self.ram(paddr, buf.len(), true);
            self.rdram[i..i + buf.len()].copy_from_slice(buf);
            return;
        }
        for (k, chunk) in buf.chunks_exact(4).enumerate() {
            self.write32(paddr + k as u32 * 4, u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
    }

    // ------------------------------------------------------------------
    // Time
    // ------------------------------------------------------------------

    /// Let `cycles` CPU cycles go by for everything on the bus.
    ///
    /// Most of the time nothing happens on the bus for a while: no scanline ends, no
    /// sample is due, no DMA finishes, the RSP isn't due to run. Then we only count
    /// the time, and the parts catch up later in one go (`sync`), which gives exactly
    /// the same result: everything they do in a quiet stretch is plain counting.
    /// The instruction during which something does happen is run exactly as before,
    /// on its own. And before the CPU touches any of their registers, they catch up.
    #[inline]
    pub fn tick(&mut self, cycles: u64) {
        self.now += cycles;
        if self.now >= self.horizon {
            self.tick_events(cycles);
        }
    }

    /// Every CPU cycle before this one is quiet on the bus (0 = not worked out yet).
    #[inline]
    pub fn quiet_until(&self) -> u64 {
        self.horizon
    }

    /// Bring every part up to `now` (only counting: nothing can happen in a quiet
    /// stretch), and make the next `tick` work out the next event again.
    #[inline]
    pub fn sync(&mut self) {
        if self.now > self.synced {
            let quiet = self.now - self.synced;
            self.synced = self.now;
            self.run_parts(quiet);
        }
        self.horizon = 0;
    }

    /// The instruction that just ran (`cycles` long) may make something happen.
    #[inline(never)]
    fn tick_events(&mut self, cycles: u64) {
        let start = self.now - cycles;
        if start > self.synced {
            self.run_parts(start - self.synced);
        }
        self.synced = self.now;
        self.run_parts(cycles);
        self.horizon = self.now.saturating_add(self.quiet_cycles());
    }

    /// How many CPU cycles from now nothing can happen on the bus (0 = something
    /// may happen in the next instruction). Each part's rule matches its `tick`.
    fn quiet_cycles(&self) -> u64 {
        // VI: the scanline ends when line_countdown reaches 0.
        let mut q = self.vi.line_countdown.ceil().max(0.0) as u64;
        // AI: the next sample period ends.
        q = q.min(self.ai.quiet_cycles());
        q = q.min(self.pi.quiet_cycles());
        q = q.min(self.si.quiet_cycles());
        q = q.min(self.rdp.quiet_cycles());
        // RSP: it runs once it's owed 16 RSP cycles; during a DMA, every instruction.
        let busy = self.rsp.status() & (crate::rsp::STATUS_DMA_BUSY | crate::rsp::STATUS_DMA_FULL) != 0;
        if busy {
            q = 0;
        } else if !self.rsp.halted() {
            q = q.min((3 * 16 - self.rsp_debt.min(3 * 16)).div_ceil(2));
        }
        q
    }

    /// Move every part along by `cycles` CPU cycles.
    fn run_parts(&mut self, cycles: u64) {
        // VI: one scanline at a time.
        self.vi.line_countdown -= cycles as f64;
        while self.vi.line_countdown <= 0.0 {
            self.vi.line_countdown += self.vi.cycles_per_line();
            let (irq, frame) = self.vi.next_line();
            if irq {
                self.mi.raise(mi::VI);
            }
            if frame {
                self.frame_done = true;
            }
        }

        // AI: plays the samples that are due (and starts the next buffer).
        if self.rdp.drawing_pending() {
            for (addr, len) in self.ai.ram_ranges() {
                self.ram(addr, len, false);
            }
        }
        if self.ai.tick(cycles, &self.rdram) {
            self.mi.raise(mi::AI);
        }

        if self.pi.tick(cycles) {
            self.mi.raise(mi::PI);
        }
        if let Some(addr) = self.si.pending_write() {
            self.ram(addr, 64, true);
        }
        if self.si.tick(cycles, &self.pif, &mut self.rdram) {
            self.mi.raise(mi::SI);
        }
        // RDP: the DP interrupt comes when the work before a SYNC_FULL is done.
        if self.rdp.tick(cycles) {
            self.mi.raise(mi::DP);
        }

        // RSP: runs at 62.5 MHz (2 RSP cycles for every 3 CPU cycles). Its DMA
        // engine keeps going even while the RSP itself is halted.
        let busy = self.rsp.status() & (crate::rsp::STATUS_DMA_BUSY | crate::rsp::STATUS_DMA_FULL) != 0;
        if !self.rsp.halted() || busy {
            self.rsp_debt += cycles * 2;
            if self.rsp_debt >= 3 * 16 || busy {
                let rsp_cycles = (self.rsp_debt / 3) as u32;
                self.rsp_debt %= 3;
                if rsp_cycles > 0 {
                    let ev = self.rsp.step_with_dp(rsp_cycles, &mut self.rdram, &mut self.rdp);
                    if ev.dp_written && self.rdp.process(&mut self.rdram, &self.rsp.mem[..0x1000]) {
                        self.mi.raise(mi::DP);
                    }
                    self.sync_sp();
                }
            }
        } else {
            self.rsp_debt = 0;
        }
    }
}

// (`horizon` is worked out again after loading.)
crate::snap!(Bus { rdram, rdram_regs, refresh_lfsr, ri, rsp, rdp, mi, vi, ai, pi, si, pif, now, rsp_debt, frame_done, synced }
    skip { horizon });
