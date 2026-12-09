//! The RSP ("Reality Signal Processor"): the half of the RCP that runs the game's
//! microcode (little programs for graphics and sound).
//!
//! It is really a small computer of its own:
//! - a 32-bit MIPS CPU called the scalar unit ("SU", see `su.rs`), missing a few
//!   things the big CPU has (no multiply/divide, no 64-bit, no exceptions)
//! - a vector unit ("VU", see `vu.rs` and `vmem.rs`) that does 8 sums at once
//! - 4 KB of DMEM (data) and 4 KB of IMEM (instructions); it can't see RDRAM directly
//! - a DMA engine that copies between RDRAM and DMEM/IMEM
//!
//! How the rest of the emulator talks to it:
//! - `read_mem` / `write_mem` (+ 8/16-bit versions): the CPU touching DMEM/IMEM
//!   (physical 0x0400_0000..0x0400_1FFF)
//! - `read_reg` / `write_reg`: the SP registers (0x0404_0000..0x0404_001C) and SP_PC (0x0408_0000)
//! - `step(cycles, rdram)`: let the RSP (and its DMA engine) run for a number of
//!   RCP cycles (62.5 MHz). Call it even while the RSP is halted, so DMAs finish.
//! - `step_with_dp(cycles, rdram, dp)`: same, but connected to the RDP's command
//!   registers, which the RSP sees as its COP0 registers 8..15.
//! - `interrupt`: the SP's interrupt line into the MI (MI_INTR bit 0).

mod divrom;
mod su;
mod vmem;
pub mod vu;

pub use divrom::{rcp_rom, reciprocal, rsq_rom};
pub use vu::Vu;

/// Size of DMEM and of IMEM.
pub const MEM_SIZE: usize = 0x1000;

// SP_STATUS bits (what you READ back).
pub const STATUS_HALT: u32 = 1 << 0;
pub const STATUS_BROKE: u32 = 1 << 1;
pub const STATUS_DMA_BUSY: u32 = 1 << 2;
pub const STATUS_DMA_FULL: u32 = 1 << 3;
pub const STATUS_IO_BUSY: u32 = 1 << 4;
pub const STATUS_SSTEP: u32 = 1 << 5;
pub const STATUS_INTR_BREAK: u32 = 1 << 6;
/// Signal bit n (0..7) is at bit 7 + n.
pub const STATUS_SIG0: u32 = 1 << 7;

/// The RDP's command registers, as the RSP sees them (COP0 registers 8..15:
/// DPC_START, DPC_END, DPC_CURRENT, DPC_STATUS, DPC_CLOCK, DPC_BUFBUSY,
/// DPC_PIPEBUSY, DPC_TMEM). The bus hands the real RDP in through this.
pub trait DpRegs {
    /// Read DPC register `reg` (0 = DPC_START ... 7 = DPC_TMEM).
    fn read_dp(&mut self, reg: u32) -> u32;
    /// Write DPC register `reg`.
    fn write_dp(&mut self, reg: u32, value: u32);
    /// The RSP runs in batches after the rest of the machine has already moved
    /// ahead. `lag` says how many RSP cycles the instruction about to run is
    /// behind "now", so a DPC_CLOCK read can give the value at that moment.
    fn set_rsp_lag(&mut self, _lag: u32) {}
    /// The RSP's DMA is about to read (or write) 8 bytes of RDRAM at `addr` (so an
    /// RDP drawing on another thread can finish what it's drawing there first).
    fn ram_access(&mut self, _rdram: &mut [u8], _addr: u32, _write: bool) {}
}

/// A stand-in for the RDP when there isn't one: it just remembers what was written.
#[derive(Default, Debug, Clone)]
pub struct DpLatch {
    pub regs: [u32; 8],
}

impl DpRegs for DpLatch {
    fn read_dp(&mut self, reg: u32) -> u32 {
        self.regs[(reg & 7) as usize]
    }
    fn write_dp(&mut self, reg: u32, value: u32) {
        self.regs[(reg & 7) as usize] = value;
    }
}

/// Things that happened during a `step`, for the bus to act on.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct RspEvents {
    /// The SP interrupt was raised (by BREAK with "interrupt on break" on, or by
    /// the RSP writing SET_INTR). The bus should set MI_INTR's SP bit.
    pub interrupt: bool,
    /// The RSP stopped running (BREAK, or it set its own HALT bit).
    pub halted: bool,
    /// The RSP ran a BREAK.
    pub broke: bool,
    /// The RSP wrote one of the RDP's command registers.
    pub dp_written: bool,
    /// A DMA finished.
    pub dma_done: bool,
    /// How many instructions ran.
    pub instructions: u32,
}

/// One DMA job: which way, from where, to where, how much.
#[derive(Debug, Clone, Copy, Default)]
struct DmaJob {
    /// SP side: bit 12 picks IMEM (1) or DMEM (0), bits 11..3 the address.
    spaddr: u32,
    /// RDRAM side (24 bits).
    ramaddr: u32,
    /// The length register: skip (bits 31..20), count (19..12), length-1 (11..0).
    len: u32,
    /// True = DMEM/IMEM -> RDRAM ("write"), false = RDRAM -> DMEM/IMEM ("read").
    to_rdram: bool,
}

/// How long DMAs take. The SP DMA moves about 3.7 bytes per CPU cycle, which is
/// about 5.5 bytes per RCP cycle: we charge 3 half-cycles per 8-byte word
/// (5.33 bytes per cycle), plus a few cycles to get started. These numbers are
/// estimates, not measurements.
const DMA_HALF_CYCLES_PER_WORD: u32 = 3;
const DMA_SETUP_CYCLES: u32 = 8;

pub struct Rsp {
    /// DMEM (0x000..0xFFF) followed by IMEM (0x1000..0x1FFF): 8 KB together.
    pub mem: Box<[u8; 2 * MEM_SIZE]>,
    /// The 32 scalar registers (r0 is always 0).
    pub gpr: [u32; 32],
    /// Address of the next instruction to run (12 bits, inside IMEM).
    pub pc: u32,
    /// Address of the one after that. Branches change this, which is how the
    /// "delay slot" (the instruction after a branch always runs) falls out.
    next_pc: u32,
    /// The vector unit.
    pub vu: Vu,
    /// SP_STATUS bits we store: halt, broke, single-step, interrupt-on-break and
    /// the 8 signals (same bit positions as when you read the register).
    status: u32,
    /// SP_SEMAPHORE: reading it returns the old value and sets it to 1.
    pub semaphore: bool,
    /// The SP interrupt line into the MI (MI_INTR bit 0).
    pub interrupt: bool,
    /// Total RCP cycles run (just for debugging and timing tests).
    pub cycles: u64,

    // ---- DMA engine ----
    /// What the address registers show: the current (or last) transfer's position.
    dma_spaddr: u32,
    dma_ramaddr: u32,
    /// What the length registers show (both RD_LEN and WR_LEN read this).
    dma_len: u32,
    /// Addresses written but not used yet (they're used when a length register is written).
    latch_spaddr: u32,
    latch_ramaddr: u32,
    /// The transfer happening now, and the one waiting behind it ("double-buffered").
    dma_current: Option<DmaJob>,
    dma_pending: Option<DmaJob>,
    /// The row-length field the current transfer started with (to reload for each row).
    dma_row_len: u32,
    /// Timing: half-cycles the DMA engine has saved up, and setup time still to wait.
    dma_credit: u32,
    dma_setup: u32,
}

impl Default for Rsp {
    fn default() -> Self {
        Self::new()
    }
}

impl Rsp {
    pub fn new() -> Rsp {
        Rsp {
            mem: Box::new([0; 2 * MEM_SIZE]),
            gpr: [0; 32],
            pc: 0,
            next_pc: 4,
            vu: Vu::new(),
            status: STATUS_HALT, // the RSP starts out halted
            semaphore: false,
            interrupt: false,
            cycles: 0,
            dma_spaddr: 0,
            dma_ramaddr: 0,
            dma_len: 0,
            latch_spaddr: 0,
            latch_ramaddr: 0,
            dma_current: None,
            dma_pending: None,
            dma_row_len: 0,
            dma_credit: 0,
            dma_setup: 0,
        }
    }

    pub fn halted(&self) -> bool {
        self.status & STATUS_HALT != 0
    }

    pub fn dmem(&self) -> &[u8] {
        &self.mem[..MEM_SIZE]
    }

    pub fn dmem_mut(&mut self) -> &mut [u8] {
        &mut self.mem[..MEM_SIZE]
    }

    pub fn imem(&self) -> &[u8] {
        &self.mem[MEM_SIZE..]
    }

    pub fn imem_mut(&mut self) -> &mut [u8] {
        &mut self.mem[MEM_SIZE..]
    }

    // ---------------- DMEM / IMEM from the CPU's side ----------------
    // `addr` is the offset from 0x0400_0000; the 8 KB repeats ("mirrors") above that.

    pub fn read_mem(&self, addr: u32) -> u32 {
        let a = (addr & 0x1FFC) as usize;
        u32::from_be_bytes([self.mem[a], self.mem[a + 1], self.mem[a + 2], self.mem[a + 3]])
    }

    pub fn write_mem(&mut self, addr: u32, value: u32) {
        let a = (addr & 0x1FFC) as usize;
        self.mem[a..a + 4].copy_from_slice(&value.to_be_bytes());
    }

    pub fn read_mem16(&self, addr: u32) -> u16 {
        let a = (addr & 0x1FFE) as usize;
        u16::from_be_bytes([self.mem[a], self.mem[a + 1]])
    }

    pub fn write_mem16(&mut self, addr: u32, value: u16) {
        let a = (addr & 0x1FFE) as usize;
        self.mem[a..a + 2].copy_from_slice(&value.to_be_bytes());
    }

    pub fn read_mem8(&self, addr: u32) -> u8 {
        self.mem[(addr & 0x1FFF) as usize]
    }

    pub fn write_mem8(&mut self, addr: u32, value: u8) {
        self.mem[(addr & 0x1FFF) as usize] = value;
    }

    // ---------------- SP registers ----------------

    /// Read an SP register. `addr` is the physical address (0x0404_00xx or
    /// 0x0408_000x); only the low bits matter.
    pub fn read_reg(&mut self, addr: u32) -> u32 {
        if addr & 0x000F_0000 == 0x0008_0000 {
            // SP_PC (and SP_IBIST at +4, which we read as 0).
            return if addr & 0x1C == 0 { self.pc & 0xFFC } else { 0 };
        }
        self.read_cop0((addr >> 2) & 7)
    }

    /// Write an SP register. (RDRAM isn't needed: DMAs happen during `step`.
    /// The parameter stays so callers don't have to change.)
    pub fn write_reg(&mut self, addr: u32, value: u32, _rdram: &mut [u8]) {
        if addr & 0x000F_0000 == 0x0008_0000 {
            if addr & 0x1C == 0 {
                self.set_pc(value);
            }
            return;
        }
        self.write_cop0((addr >> 2) & 7, value);
    }

    /// Point the RSP at a new instruction (this also forgets any branch in progress).
    pub fn set_pc(&mut self, value: u32) {
        self.pc = value & 0xFFC;
        self.next_pc = (self.pc + 4) & 0xFFC;
    }

    /// SP_STATUS as it reads back.
    pub fn status(&self) -> u32 {
        let mut s = self.status;
        if self.dma_current.is_some() {
            s |= STATUS_DMA_BUSY;
        }
        if self.dma_pending.is_some() {
            s |= STATUS_DMA_FULL;
        }
        s
    }

    /// Read SP register `reg` (0..7). The RSP sees these same registers as COP0 0..7.
    fn read_cop0(&mut self, reg: u32) -> u32 {
        match reg & 7 {
            0 => self.dma_spaddr,
            1 => self.dma_ramaddr,
            2 | 3 => self.dma_len,
            4 => self.status(),
            5 => self.dma_pending.is_some() as u32,
            6 => self.dma_current.is_some() as u32,
            _ => {
                let old = self.semaphore as u32;
                self.semaphore = true;
                old
            }
        }
    }

    /// Write SP register `reg` (0..7).
    fn write_cop0(&mut self, reg: u32, value: u32) {
        match reg & 7 {
            // The low 3 bits can't be written: DMAs work in 8-byte steps.
            0 => self.latch_spaddr = value & 0x1FF8,
            1 => self.latch_ramaddr = value & 0xFF_FFF8,
            2 => self.queue_dma(value, false),
            3 => self.queue_dma(value, true),
            4 => self.write_status(value),
            // Writing the semaphore frees it (the official docs: a write clears it).
            7 => self.semaphore = false,
            _ => {}
        }
    }

    /// The SP_STATUS write: pairs of "clear"/"set" bits. Setting both bits of a
    /// pair at once does nothing.
    fn write_status(&mut self, v: u32) {
        let mut s = self.status;
        let pair = |clear: u32, set: u32, bit: u32, s: &mut u32| {
            if v & clear != 0 && v & set == 0 {
                *s &= !bit;
            }
            if v & set != 0 && v & clear == 0 {
                *s |= bit;
            }
        };
        pair(1 << 0, 1 << 1, STATUS_HALT, &mut s);
        if v & (1 << 2) != 0 {
            s &= !STATUS_BROKE;
        }
        pair(1 << 5, 1 << 6, STATUS_SSTEP, &mut s);
        pair(1 << 7, 1 << 8, STATUS_INTR_BREAK, &mut s);
        for sig in 0..8 {
            pair(1 << (9 + sig * 2), 1 << (10 + sig * 2), STATUS_SIG0 << sig, &mut s);
        }
        self.status = s;
        // Bits 3/4: clear/set the SP interrupt.
        if v & (1 << 3) != 0 && v & (1 << 4) == 0 {
            self.interrupt = false;
        }
        if v & (1 << 4) != 0 && v & (1 << 3) == 0 {
            self.interrupt = true;
        }
    }

    // ---------------- DMA engine ----------------

    /// A length register was written: start a transfer, or queue it behind the
    /// one that's running. If one is already queued, the write is ignored.
    fn queue_dma(&mut self, len: u32, to_rdram: bool) {
        let job = DmaJob {
            spaddr: self.latch_spaddr,
            ramaddr: self.latch_ramaddr,
            // Length and skip lose their low 3 bits; bits 22..20 of the count don't exist.
            len: len & 0xFF8F_FFF8,
            to_rdram,
        };
        if self.dma_current.is_none() {
            self.start_dma(job);
        } else if self.dma_pending.is_none() {
            self.dma_pending = Some(job);
        }
    }

    fn start_dma(&mut self, job: DmaJob) {
        self.dma_spaddr = job.spaddr;
        self.dma_ramaddr = job.ramaddr;
        self.dma_len = job.len;
        self.dma_row_len = job.len & 0xFF8;
        self.dma_current = Some(job);
        self.dma_credit = 0;
        self.dma_setup = DMA_SETUP_CYCLES * 2;
    }

    /// Move one 8-byte word for the current transfer. Returns true when the
    /// whole transfer is finished.
    fn dma_word<D: DpRegs + ?Sized>(&mut self, rdram: &mut [u8], dp: &mut D) -> bool {
        let Some(job) = self.dma_current else { return false };
        dp.ram_access(rdram, self.dma_ramaddr, job.to_rdram);
        let bank = (self.dma_spaddr & 0x1000) as usize;
        let sp = (self.dma_spaddr & 0xFF8) as usize;
        let ram = self.dma_ramaddr as usize;
        for i in 0..8 {
            let s = bank | ((sp + i) & 0xFFF);
            let r = ram + i;
            if job.to_rdram {
                if r < rdram.len() {
                    rdram[r] = self.mem[s];
                }
            } else {
                // RDRAM that doesn't exist reads as 0.
                self.mem[s] = rdram.get(r).copied().unwrap_or(0);
            }
        }
        // Step the visible registers on, the way the hardware does.
        self.dma_spaddr = (bank as u32) | ((sp as u32 + 8) & 0xFF8);
        self.dma_ramaddr = (self.dma_ramaddr + 8) & 0xFF_FFF8;
        let skip = self.dma_len & 0xFFF0_0000;
        let mut count = (self.dma_len >> 12) & 0xFF;
        let mut length = self.dma_len & 0xFFF;
        if length == 0 {
            // That was the last word of a row. If it was the last row too, we're
            // done, and the length field is left reading 0xFF8 (it went 0 - 8).
            if count == 0 {
                self.dma_len = skip | 0xFF8;
                return true;
            }
            count -= 1;
            length = self.dma_row_len;
            self.dma_ramaddr = (self.dma_ramaddr + (skip >> 20)) & 0xFF_FFF8;
        } else {
            length -= 8;
        }
        self.dma_len = skip | (count << 12) | length;
        false
    }

    /// Run the DMA engine for `cycles` RCP cycles. Returns true if a transfer finished.
    fn dma_run<D: DpRegs + ?Sized>(&mut self, cycles: u32, rdram: &mut [u8], dp: &mut D) -> bool {
        let mut done = false;
        // We count time in half-cycles so a word can cost 1.5 cycles.
        let mut half = cycles.saturating_mul(2);
        while self.dma_current.is_some() && half > 0 {
            // Every transfer starts with some setup time.
            if self.dma_setup > 0 {
                let t = half.min(self.dma_setup);
                self.dma_setup -= t;
                half -= t;
                continue;
            }
            self.dma_credit += half;
            half = 0;
            while self.dma_credit >= DMA_HALF_CYCLES_PER_WORD {
                self.dma_credit -= DMA_HALF_CYCLES_PER_WORD;
                if self.dma_word(rdram, dp) {
                    done = true;
                    // Leftover time goes to the next transfer, if there is one.
                    half = self.dma_credit;
                    self.finish_current_dma();
                    break;
                }
            }
        }
        done
    }

    fn finish_current_dma(&mut self) {
        self.dma_current = None;
        self.dma_credit = 0;
        if let Some(next) = self.dma_pending.take() {
            self.start_dma(next);
        }
    }

    /// Finish every DMA right now (handy for tests and for "fast" emulation).
    pub fn finish_dma(&mut self, rdram: &mut [u8]) {
        while self.dma_current.is_some() {
            if self.dma_word(rdram, &mut DpLatch::default()) {
                self.finish_current_dma();
            }
        }
    }

    // ---------------- Running ----------------

    /// Run for `cycles` RCP cycles with no RDP attached (writes to the RDP's
    /// registers are remembered in a throw-away latch).
    pub fn step(&mut self, cycles: u32, rdram: &mut [u8]) -> RspEvents {
        let mut dp = DpLatch::default();
        self.step_with_dp(cycles, rdram, &mut dp)
    }

    /// Run for `cycles` RCP cycles. The RSP runs one instruction per cycle
    /// while it isn't halted; the DMA engine runs either way.
    pub fn step_with_dp<D: DpRegs + ?Sized>(&mut self, cycles: u32, rdram: &mut [u8], dp: &mut D) -> RspEvents {
        let mut ev = RspEvents::default();
        let mut left = cycles;
        while left > 0 {
            if self.halted() {
                // Nothing to run: just let the DMA engine catch up.
                if self.dma_run(left, rdram, dp) {
                    ev.dma_done = true;
                }
                self.cycles += left as u64;
                break;
            }
            // Run instructions in small batches, keeping the DMA engine in step.
            let batch = left.min(16);
            let mut ran = 0;
            while ran < batch && !self.halted() {
                let before_int = self.interrupt;
                // The RSP and RDP share a clock: this instruction happens
                // `left - ran` cycles before the end of this stretch of time.
                dp.set_rsp_lag(left - ran);
                self.execute_one(dp, &mut ev);
                ev.instructions += 1;
                ran += 1;
                if self.interrupt && !before_int {
                    ev.interrupt = true;
                }
                // Single-step mode: stop after every instruction.
                if self.status & STATUS_SSTEP != 0 {
                    self.status |= STATUS_HALT;
                }
            }
            if self.halted() {
                ev.halted = true;
            }
            if self.dma_run(ran, rdram, dp) {
                ev.dma_done = true;
            }
            self.cycles += ran as u64;
            left -= ran;
        }
        dp.set_rsp_lag(0);
        ev
    }

    /// Run instructions until the RSP halts (or `max_cycles` pass), finishing
    /// DMAs as it goes. Mostly for tests.
    pub fn run_until_halt(&mut self, rdram: &mut [u8], max_cycles: u64) -> RspEvents {
        let mut total = RspEvents::default();
        let mut spent = 0;
        while !self.halted() && spent < max_cycles {
            let ev = self.step(1000, rdram);
            spent += 1000;
            total.interrupt |= ev.interrupt;
            total.halted |= ev.halted;
            total.broke |= ev.broke;
            total.dp_written |= ev.dp_written;
            total.dma_done |= ev.dma_done;
            total.instructions += ev.instructions;
        }
        total
    }
}

#[cfg(test)]
mod tests;

crate::snap!(DmaJob { spaddr, ramaddr, len, to_rdram });
crate::snap!(Rsp { mem, gpr, pc, next_pc, vu, status, semaphore, interrupt, cycles, dma_spaddr, dma_ramaddr, dma_len,
    latch_spaddr, latch_ramaddr, dma_current, dma_pending, dma_row_len, dma_credit, dma_setup });
