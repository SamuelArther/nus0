//! The N64's main CPU: a NEC VR4300, a 64-bit MIPS III processor running at 93.75 MHz.
//!
//! The big ideas (MIPS rules that real games depend on):
//! - 32 general registers, each 64 bits wide. Register 0 is always zero.
//! - Branch delay slot: the instruction right AFTER a jump/branch always runs
//!   (except "branch likely" instructions, which skip it when the branch isn't taken).
//! - Most 32-bit instructions (like ADDU) make a 32-bit answer and then
//!   "sign-extend" it to 64 bits: bit 31 is copied into bits 32-63.
//! - Exceptions (errors, syscalls, interrupts) jump to a handler address and
//!   remember where to come back to (EPC).
//! - Addresses are "virtual": COP0 turns them into physical (real) addresses,
//!   either with a fixed rule (kseg0/kseg1) or through the TLB.
//!
//! Files:
//! - this file: registers, the step loop, exceptions, memory access, caches
//! - exec.rs: what every instruction does
//! - cop0.rs: the control registers and the TLB
//! - fpu.rs: COP1, the floating point unit
//! - softfloat.rs: our own exact float math (all four rounding modes)
//! - cache.rs: the instruction and data caches

pub mod cache;
pub mod cop0;
mod exec;
pub mod fpu;
pub mod softfloat;

use crate::bus::Bus;
use cache::{Caches, DCACHE_LINE, ICACHE_LINE};
use cop0::{Cop0, Exc};

/// What kind of memory access, for exceptions (loads and stores fail differently).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Fetch,
    Load,
    Store,
}

/// Why an address couldn't be turned into a physical address.
#[derive(Clone, Copy, Debug)]
pub enum Fault {
    /// Not allowed in this mode, or not a real address.
    Address,
    /// No TLB entry matches. (Uses the special fast "refill" handler.)
    TlbMiss,
    /// The TLB entry matches but isn't marked valid.
    TlbInvalid,
    /// Writing to a TLB page that isn't marked writable ("dirty").
    TlbModified,
}

/// "No FPU register" for Cpu::fpu_dest.
pub const NO_FPR: u8 = 0xFF;

/// When the CPU writes to RDRAM without the cache (or a cache line gets written
/// back), the new bytes reach memory a couple of cycles AFTER the instruction.
/// Meanwhile the instruction fetcher, which runs ahead of the rest of the CPU, can
/// still read the OLD bytes. This only matters for programs that change their own
/// code right before running it (n64-systemtest checks exactly that), so we keep
/// a copy of the old bytes until the moment the write "lands".
pub struct LateWrite {
    /// First byte (always 8-aligned).
    pub paddr: u32,
    /// What memory held before the write.
    pub old: [u8; 16],
    pub len: u8,
    /// How many cycles after the END of the writing instruction it lands.
    pub delay: u8,
    /// The CPU cycle when it lands (0 until the writing instruction has finished).
    pub ready: u64,
}

/// A remembered address translation for one 4 KB page (see `Cpu::translate`).
#[derive(Clone, Copy)]
pub struct Xlat {
    /// Virtual address >> 12 (u64::MAX = nothing remembered).
    vpage: u64,
    /// The physical address of the page, and whether it's cached.
    ppage: u32,
    cached: bool,
    /// What the translation depended on: Status, the ASID and Config's K0 field...
    key: u64,
    /// ...and the TLB's contents.
    tlb_gen: u64,
}

impl Xlat {
    const NONE: Xlat = Xlat { vpage: u64::MAX, ppage: 0, cached: false, key: 0, tlb_gen: 0 };
}

/// Every instruction that can fail returns this. `Err` means "an exception
/// happened and the CPU has already been sent to the handler".
pub type Res<T> = Result<T, ()>;

pub struct Cpu {
    /// The 32 general purpose registers.
    pub gpr: [u64; 32],
    pub hi: u64,
    pub lo: u64,
    /// The instruction to run next.
    pub pc: u64,
    /// The one after that (a branch changes this, which is how the delay slot works).
    pub next_pc: u64,
    /// Is the instruction at `pc` sitting in a branch delay slot?
    pub delay_slot: bool,
    /// The instruction running right now, and whether it's in a delay slot (for exceptions).
    pub cur_pc: u64,
    pub cur_delay: bool,

    pub cop0: Cop0,
    pub fpu: fpu::Fpu,
    pub caches: Caches,

    /// Total CPU cycles so far.
    pub cycles: u64,
    /// Cycles used by the instruction running now (1 + any waiting).
    pub step_cycles: u64,
    /// Pipeline interlocks. A load's data arrives one cycle late, so if the very next
    /// instruction uses that register, the CPU waits one cycle. This remembers which
    /// register the last instruction loaded (0 = none).
    pub load_dest: u8,
    /// The same for FPU results: which FPU register (fd) the last FPU math
    /// instruction wrote, or NO_FPR.
    pub fpu_dest: u8,
    /// Memory writes that the instruction fetcher can't see yet (see LateWrite).
    pub late_writes: Vec<LateWrite>,
    /// Set by MTC0 Status: the next instruction runs before an interrupt can be
    /// taken. (PeterLemon's ExceptionCompareDisabled run 5 turns the timer
    /// interrupt on with MTC0 Status and matches hardware only with this.)
    pub irq_hold: bool,
    /// An instruction cache invalidate waits until the next instruction has been
    /// fetched, because the fetcher already runs one instruction ahead.
    pending_icache_inval: Option<(usize, Option<u32>)>,
    /// The last successful translation for fetches, loads and stores (by `Access`).
    xlat: [Xlat; 3],
    /// Where the last "b ." / "j ." ran (u64::MAX = none): see `skip_idle_loop`.
    pub idle_at: u64,
    /// How many cycles `skip_idle_loop` has skipped (for `nus0 bench`).
    pub idle_skipped: u64,
    /// Print each instruction as it runs (the --trace option).
    pub trace: bool,
    trace_out: Option<std::io::BufWriter<std::io::Stderr>>,
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Cpu {
    pub fn new() -> Cpu {
        Cpu {
            gpr: [0; 32],
            hi: 0,
            lo: 0,
            pc: 0xFFFF_FFFF_BFC0_0000,
            next_pc: 0xFFFF_FFFF_BFC0_0004,
            delay_slot: false,
            cur_pc: 0,
            cur_delay: false,
            cop0: Cop0::new(),
            fpu: fpu::Fpu::new(),
            caches: Caches::new(),
            cycles: 0,
            step_cycles: 0,
            load_dest: 0,
            fpu_dest: NO_FPR,
            late_writes: Vec::new(),
            irq_hold: false,
            pending_icache_inval: None,
            xlat: [Xlat::NONE; 3],
            idle_at: u64::MAX,
            idle_skipped: 0,
            trace: false,
            trace_out: None,
        }
    }

    /// Jump straight to an address (used by the boot code and tests).
    pub fn jump_to(&mut self, addr: u64) {
        self.pc = addr;
        self.next_pc = addr.wrapping_add(4);
        self.delay_slot = false;
    }

    /// Run one instruction (or take an interrupt). Returns how many CPU cycles it took.
    pub fn step(&mut self, bus: &mut Bus) -> u64 {
        self.step_cycles = 1;

        // Interrupts: the MI's line goes into Cause bit 10 (IP2).
        if bus.mi.irq_line() {
            self.cop0.cause |= 1 << 10;
        } else {
            self.cop0.cause &= !(1 << 10);
        }
        let st = self.cop0.status;
        let hold = std::mem::take(&mut self.irq_hold);
        if !hold && st & cop0::SR_IE != 0
            && st & (cop0::SR_EXL | cop0::SR_ERL) == 0
            && (st & self.cop0.cause & 0xFF00) != 0
        {
            self.cur_pc = self.pc;
            self.cur_delay = self.delay_slot;
            self.exception(Exc::Interrupt, 0x180, 0);
            self.finish_step(bus);
            return self.step_cycles;
        }

        let pc = self.pc;
        self.cur_pc = pc;
        self.cur_delay = self.delay_slot;
        self.delay_slot = false;
        if let Some((idx, _)) = self.pending_icache_inval {
            // The fetcher runs one instruction ahead: if the next instruction comes
            // from the very line that was just invalidated, it was already fetched
            // from the old line. Otherwise the invalidate counts right away.
            if Caches::i_index(pc) != idx {
                self.apply_icache_inval();
            }
        }

        match self.fetch_fast(bus, pc) {
            Ok(instr) => {
                if self.trace {
                    use std::io::Write;
                    let out = self.trace_out.get_or_insert_with(|| std::io::BufWriter::new(std::io::stderr()));
                    // The last column is the CPU cycle counter (Count = this / 2).
                    let _ = writeln!(out, "{:08X}: {:08X}  {:<32} @{}", pc as u32, instr, crate::disasm::disasm(instr, pc), self.cop0.count2);
                }
                self.pc = self.next_pc;
                self.next_pc = self.pc.wrapping_add(4);
                // The fetch for this instruction already happened, so now an
                // invalidate from the instruction before finally takes effect.
                self.apply_icache_inval();
                // Interlocks: wait a cycle if a result we need isn't ready yet.
                let ld = std::mem::take(&mut self.load_dest);
                if ld != 0 && reads_gpr(instr, ld as u32) {
                    self.step_cycles += 1;
                }
                let fd = std::mem::replace(&mut self.fpu_dest, NO_FPR);
                if fd != NO_FPR && reads_fpr(instr, fd as u32) {
                    self.step_cycles += 1;
                }
                if self.execute(instr, bus).is_ok() {
                    self.load_dest = load_result_reg(instr);
                    self.fpu_dest = fpu_result_reg(instr);
                }
                self.gpr[0] = 0;
            }
            Err(()) => {}
        }
        self.finish_step(bus);
        self.step_cycles
    }

    /// Games wait for the next interrupt in an idle loop: a branch to itself with a
    /// NOP in its delay slot ("b ." or "j ."), run from the instruction cache. Each
    /// time round takes exactly 2 cycles and changes nothing but time: the cycle
    /// counters, Count and Random. So when the CPU is at the top of such a loop, we
    /// can let many rounds go by at once, stopping safely before anything could be
    /// different: before the bus's next event (`Bus::quiet_until`, which covers every
    /// interrupt from the MI), before Count reaches Compare, and before `end` (the CPU
    /// cycle where the caller stops). Then normal steps take over. The result is
    /// exactly what running every round one by one gives.
    pub fn skip_idle_loop(&mut self, bus: &mut Bus, end: u64) {
        let a = self.pc;
        if a != self.idle_at || self.delay_slot {
            return;
        }
        if self.trace
            || self.irq_hold
            || self.pending_icache_inval.is_some()
            || !self.late_writes.is_empty()
            || self.load_dest != 0
            || self.fpu_dest != NO_FPR
            || self.reverse_endian()
        {
            return;
        }
        // No interrupt may be taken: the MI's line (Cause IP2) can't change before
        // the bus's next event, and the timer is dealt with below.
        let st = self.cop0.status;
        let mut cause = self.cop0.cause;
        if bus.mi.irq_line() {
            cause |= 1 << 10;
        } else {
            cause &= !(1 << 10);
        }
        if st & cop0::SR_IE != 0 && st & (cop0::SR_EXL | cop0::SR_ERL) == 0 && st & cause & 0xFF00 != 0 {
            return;
        }
        // Both instructions must be instruction cache hits: the branch to itself,
        // then a NOP.
        for (k, va) in [a, a.wrapping_add(4)].into_iter().enumerate() {
            let Ok((paddr, true)) = self.translate(va, Access::Fetch) else { return };
            let line = &self.caches.i[Caches::i_index(va)];
            if !(line.valid && line.tag == Caches::tag(paddr)) {
                return;
            }
            let o = (paddr as usize) & (ICACHE_LINE - 4);
            let w = u32::from_be_bytes([line.data[o], line.data[o + 1], line.data[o + 2], line.data[o + 3]]);
            let ok = match k {
                0 => w == 0x1000_FFFF || (w >> 26 == 0x02 && (a.wrapping_add(4) & !0x0FFF_FFFF) | (((w & 0x03FF_FFFF) as u64) << 2) == a),
                _ => w == 0,
            };
            if !ok {
                return;
            }
        }
        // How many cycles may go by: every round must end before the bus's next
        // event and before `end`...
        let now = bus.now;
        let mut room = bus.quiet_until().min(end).saturating_sub(now + 1);
        // ...and Count must stay short of Compare (it goes up 1 every 2 cycles).
        let count = (self.cop0.count2.wrapping_sub(1) >> 1) as u32;
        let to_compare = match self.cop0.compare.wrapping_sub(count) {
            0 => 1u64 << 32,
            d => d as u64,
        };
        room = room.min(2 * to_compare.saturating_sub(2));
        let rounds = room / 2;
        if rounds == 0 {
            return;
        }
        let n = rounds * 2;
        self.cop0.cause = cause;
        self.cycles += n;
        self.idle_skipped += n;
        self.cop0.count2 = self.cop0.count2.wrapping_add(n);
        self.cop0.skip_random(n);
        bus.tick(n);
    }

    fn apply_icache_inval(&mut self) {
        if let Some((idx, tag)) = self.pending_icache_inval.take() {
            let line = &mut self.caches.i[idx];
            line.valid = false;
            if let Some(t) = tag {
                line.tag = t;
            }
        }
    }

    /// End of an instruction: move the timers along.
    #[inline]
    fn finish_step(&mut self, _bus: &mut Bus) {
        let c = self.step_cycles;
        self.cycles += c;
        if !self.late_writes.is_empty() {
            let now = self.cycles;
            for w in self.late_writes.iter_mut() {
                if w.ready == 0 {
                    w.ready = now + w.delay as u64;
                }
            }
            self.late_writes.retain(|w| w.ready > now);
        }
        self.cop0.tick_random();
        // Count goes up at half the CPU clock. Did it pass Compare? The timer
        // interrupt shows up in Cause one cycle after Count reaches Compare
        // (n64-systemtest "Compare (signalling 2)" counts the cycles).
        let old = (self.cop0.count2.wrapping_sub(1) >> 1) as u32;
        self.cop0.count2 = self.cop0.count2.wrapping_add(c);
        let new = (self.cop0.count2.wrapping_sub(1) >> 1) as u32;
        if new != old {
            let target = self.cop0.compare;
            if target.wrapping_sub(old).wrapping_sub(1) < new.wrapping_sub(old) {
                self.cop0.cause |= 1 << 15; // IP7: the timer interrupt
            }
        }
    }

    // ------------------------------------------------------------------
    // Exceptions
    // ------------------------------------------------------------------

    /// Go to an exception handler. `offset` is 0x000 (TLB refill), 0x080 (64-bit
    /// TLB refill) or 0x180 (everything else). `ce` = which coprocessor (for CopUnusable).
    pub fn exception(&mut self, exc: Exc, offset: u64, ce: u32) {
        // Taking an exception throws away the instructions already in the pipeline
        // and refills it from the handler. Measured on hardware (n64-systemtest):
        // exceptions found while decoding (BREAK, SYSCALL, reserved and coprocessor
        // unusable) cost 3 extra cycles; ones found later (overflow, traps, address
        // and TLB errors, FPU) cost 4.
        self.step_cycles += match exc {
            Exc::Breakpoint | Exc::Syscall | Exc::Reserved | Exc::CopUnusable | Exc::Interrupt => 3,
            _ => 4,
        };
        self.load_dest = 0;
        self.fpu_dest = NO_FPR;
        let c0 = &mut self.cop0;
        let mut offset = offset;
        if c0.status & cop0::SR_EXL == 0 {
            // Remember where to come back to. In a delay slot we must re-run the branch.
            if self.cur_delay {
                c0.epc = self.cur_pc.wrapping_sub(4);
                c0.cause |= 1 << 31;
            } else {
                c0.epc = self.cur_pc;
                c0.cause &= !(1 << 31);
            }
        } else {
            // Already inside a handler: refills go to the general handler instead.
            offset = 0x180;
        }
        c0.cause = (c0.cause & !(0x3000_007C)) | ((exc as u32) << 2) | ((ce & 3) << 28);
        c0.status |= cop0::SR_EXL;
        let base = if c0.status & cop0::SR_BEV != 0 { 0xFFFF_FFFF_BFC0_0200 } else { 0xFFFF_FFFF_8000_0000 };
        self.jump_to(base + offset);
    }

    /// An address couldn't be used: fill in the COP0 registers and take the exception.
    pub fn address_exception(&mut self, fault: Fault, vaddr: u64, access: Access) {
        let load = access != Access::Store;
        match fault {
            Fault::Address => {
                // Address errors fill in the same registers as TLB problems.
                self.cop0.set_tlb_fault(vaddr);
                self.exception(if load { Exc::AddrLoad } else { Exc::AddrStore }, 0x180, 0);
            }
            Fault::TlbMiss | Fault::TlbInvalid => {
                self.cop0.set_tlb_fault(vaddr);
                let offset = match fault {
                    Fault::TlbMiss => {
                        if self.cop0.addr64() { 0x080 } else { 0x000 }
                    }
                    _ => 0x180,
                };
                self.exception(if load { Exc::TlbLoad } else { Exc::TlbStore }, offset, 0);
            }
            Fault::TlbModified => {
                self.cop0.set_tlb_fault(vaddr);
                self.exception(Exc::TlbModified, 0x180, 0);
            }
        }
    }

    // ------------------------------------------------------------------
    // Address translation
    // ------------------------------------------------------------------

    /// Turn a virtual address into (physical address, cached?).
    ///
    /// The answer is the same for every address in a 4 KB page (no TLB page is
    /// smaller), and it only depends on Status, the ASID in EntryHi, Config's K0
    /// field and the TLB. So the last answer for each kind of access is remembered,
    /// with those, and used again while none of them has changed.
    #[inline]
    pub fn translate(&mut self, vaddr: u64, access: Access) -> Result<(u32, bool), Fault> {
        let key = self.cop0.status as u64 | (self.cop0.entry_hi & 0xFF) << 32 | ((self.cop0.config & 7) as u64) << 40;
        let x = &self.xlat[access as usize];
        if x.vpage == vaddr >> 12 && x.key == key && x.tlb_gen == self.cop0.tlb_gen {
            return Ok((x.ppage | (vaddr as u32 & 0xFFF), x.cached));
        }
        let r = self.translate_uncached(vaddr, access);
        if let Ok((paddr, cached)) = r {
            self.xlat[access as usize] =
                Xlat { vpage: vaddr >> 12, ppage: paddr & !0xFFF, cached, key, tlb_gen: self.cop0.tlb_gen };
        }
        r
    }

    /// `translate` without remembering.
    fn translate_uncached(&mut self, vaddr: u64, access: Access) -> Result<(u32, bool), Fault> {
        let ksu = self.cop0.ksu();
        let k0_cached = (self.cop0.config & 7) != 2;
        if !self.cop0.addr64() {
            // 32-bit mode: the address must be a properly sign-extended 32-bit number.
            if (vaddr as i32 as i64 as u64) != vaddr {
                return Err(Fault::Address);
            }
            let a = vaddr as u32;
            match ksu {
                0 => match a >> 29 {
                    4 => Ok((a - 0x8000_0000, k0_cached)), // kseg0: cached, no TLB
                    5 => Ok((a - 0xA000_0000, false)),     // kseg1: uncached, no TLB
                    0..=3 if self.cop0.status & cop0::SR_ERL != 0 => Ok((a, false)),
                    _ => self.tlb_translate(vaddr, access),
                },
                1 => {
                    if a < 0x8000_0000 || (a >> 29) == 6 {
                        self.tlb_translate(vaddr, access)
                    } else {
                        Err(Fault::Address)
                    }
                }
                _ => {
                    if a < 0x8000_0000 {
                        self.tlb_translate(vaddr, access)
                    } else {
                        Err(Fault::Address)
                    }
                }
            }
        } else {
            // 64-bit mode.
            const LIMIT: u64 = 1 << 40; // the VR4300 has 40-bit virtual addresses
            let region = vaddr >> 62;
            match ksu {
                0 => match region {
                    0 => {
                        if vaddr >= LIMIT {
                            Err(Fault::Address)
                        } else if self.cop0.status & cop0::SR_ERL != 0 && vaddr < 0x8000_0000 {
                            Ok((vaddr as u32, false))
                        } else {
                            self.tlb_translate(vaddr, access)
                        }
                    }
                    1 => {
                        if vaddr & 0x3FFF_FFFF_FFFF_FFFF >= LIMIT {
                            Err(Fault::Address)
                        } else {
                            self.tlb_translate(vaddr, access)
                        }
                    }
                    2 => {
                        // xkphys: the physical address is right there in the low bits.
                        if vaddr & 0x07FF_FFFF_0000_0000 != 0 {
                            Err(Fault::Address)
                        } else {
                            let cache = (vaddr >> 59) & 7;
                            Ok((vaddr as u32, cache != 2))
                        }
                    }
                    _ => {
                        if vaddr >= 0xFFFF_FFFF_8000_0000 {
                            let a = vaddr as u32;
                            match a >> 29 {
                                4 => Ok((a - 0x8000_0000, k0_cached)),
                                5 => Ok((a - 0xA000_0000, false)),
                                _ => self.tlb_translate(vaddr, access),
                            }
                        } else if vaddr.wrapping_sub(0xC000_0000_0000_0000) < 0xFF_8000_0000 {
                            self.tlb_translate(vaddr, access)
                        } else {
                            Err(Fault::Address)
                        }
                    }
                },
                1 => {
                    let ok = match region {
                        0 | 1 => vaddr & 0x3FFF_FFFF_FFFF_FFFF < LIMIT,
                        3 => (0xFFFF_FFFF_C000_0000..0xFFFF_FFFF_E000_0000).contains(&vaddr),
                        _ => false,
                    };
                    if ok { self.tlb_translate(vaddr, access) } else { Err(Fault::Address) }
                }
                _ => {
                    if vaddr < LIMIT { self.tlb_translate(vaddr, access) } else { Err(Fault::Address) }
                }
            }
        }
    }

    /// Look an address up in the TLB.
    fn tlb_translate(&mut self, vaddr: u64, access: Access) -> Result<(u32, bool), Fault> {
        let Some(i) = self.cop0.tlb_find(vaddr) else {
            return Err(Fault::TlbMiss);
        };
        let e = &self.cop0.tlb[i];
        // Each entry covers two pages; this bit picks the even or odd one.
        let odd_bit = (e.mask >> 1) + 0x1000;
        let lo = e.lo[(vaddr & odd_bit != 0) as usize];
        if lo & 2 == 0 {
            return Err(Fault::TlbInvalid);
        }
        if access == Access::Store && lo & 4 == 0 {
            return Err(Fault::TlbModified);
        }
        let offset_mask = odd_bit - 1;
        let pfn = ((lo as u64 >> 6) & 0xF_FFFF) << 12;
        let paddr = ((pfn & !offset_mask) | (vaddr & offset_mask)) as u32;
        let cached = ((lo >> 3) & 7) != 2;
        Ok((paddr, cached))
    }

    // ------------------------------------------------------------------
    // Instruction fetch
    // ------------------------------------------------------------------

    /// `fetch`, with the usual case done right here: an aligned address in the page
    /// fetched from last time (cached, not reverse-endian), and an instruction cache hit.
    #[inline(always)]
    fn fetch_fast(&mut self, bus: &mut Bus, vaddr: u64) -> Res<u32> {
        let x = &self.xlat[Access::Fetch as usize];
        let key = self.cop0.status as u64 | (self.cop0.entry_hi & 0xFF) << 32 | ((self.cop0.config & 7) as u64) << 40;
        if vaddr & 3 == 0
            && x.vpage == vaddr >> 12
            && x.key == key
            && x.tlb_gen == self.cop0.tlb_gen
            && x.cached
            && self.cop0.status & cop0::SR_RE == 0
        {
            let paddr = x.ppage | (vaddr as u32 & 0xFFF);
            let line = &self.caches.i[Caches::i_index(vaddr)];
            if line.valid && line.tag == Caches::tag(paddr) {
                let o = (paddr as usize) & (ICACHE_LINE - 4);
                return Ok(u32::from_be_bytes([line.data[o], line.data[o + 1], line.data[o + 2], line.data[o + 3]]));
            }
        }
        self.fetch(bus, vaddr)
    }

    #[inline(never)]
    fn fetch(&mut self, bus: &mut Bus, vaddr: u64) -> Res<u32> {
        if vaddr & 3 != 0 {
            self.address_exception(Fault::Address, vaddr, Access::Fetch);
            return Err(());
        }
        let (paddr, cached) = match self.translate(vaddr, Access::Fetch) {
            Ok(t) => t,
            Err(f) => {
                self.address_exception(f, vaddr, Access::Fetch);
                return Err(());
            }
        };
        // In reverse-endian user mode, the two instructions of each 8 bytes swap places.
        let paddr = if self.reverse_endian() { paddr ^ 4 } else { paddr };
        if !cached {
            self.step_cycles += bus.access_cycles(paddr);
            let mut w = bus.read32(paddr).to_be_bytes();
            self.undo_late_writes(paddr & !3, &mut w);
            return Ok(u32::from_be_bytes(w));
        }
        let idx = Caches::i_index(vaddr);
        let tag = Caches::tag(paddr);
        if !(self.caches.i[idx].valid && self.caches.i[idx].tag == tag) {
            // Miss: fill the whole 32-byte line from memory.
            let base = paddr & !(ICACHE_LINE as u32 - 1);
            let mut data = [0u8; ICACHE_LINE];
            bus.read_block(base, &mut data);
            self.undo_late_writes(base, &mut data);
            let line = &mut self.caches.i[idx];
            line.data = data;
            line.valid = true;
            line.tag = tag;
            self.step_cycles += bus.fill_cycles(paddr, ICACHE_LINE);
        }
        let line = &self.caches.i[idx];
        let o = (paddr as usize) & (ICACHE_LINE - 4);
        Ok(u32::from_be_bytes([line.data[o], line.data[o + 1], line.data[o + 2], line.data[o + 3]]))
    }

    /// Fill the instruction cache line for `vaddr` now if it's cached code that
    /// isn't in the cache yet (used for the pipeline's look-ahead; see
    /// `cop0_read`). Does nothing for uncached code or addresses that would fault.
    pub(crate) fn icache_fill_early(&mut self, bus: &mut Bus, vaddr: u64) {
        if vaddr & 3 != 0 {
            return;
        }
        let Ok((paddr, true)) = self.translate(vaddr, Access::Fetch) else { return };
        let paddr = if self.reverse_endian() { paddr ^ 4 } else { paddr };
        let idx = Caches::i_index(vaddr);
        if self.caches.i[idx].valid && self.caches.i[idx].tag == Caches::tag(paddr) {
            return;
        }
        let _ = self.fetch(bus, vaddr);
    }

    /// Look at the instruction word at `vaddr` without any side effects (no cache
    /// fill, no exception). None if the address can't be read.
    pub fn peek_instruction(&mut self, bus: &mut Bus, vaddr: u64) -> Option<u32> {
        if vaddr & 3 != 0 {
            return None;
        }
        let (paddr, cached) = self.translate(vaddr, Access::Fetch).ok()?;
        if cached {
            let line = &self.caches.i[Caches::i_index(vaddr)];
            if line.valid && line.tag == Caches::tag(paddr) {
                let o = (paddr as usize) & (ICACHE_LINE - 4);
                return Some(u32::from_be_bytes([line.data[o], line.data[o + 1], line.data[o + 2], line.data[o + 3]]));
            }
        }
        if (paddr as usize) < bus.rdram.len() {
            return Some(bus.read32(paddr));
        }
        None
    }

    // ------------------------------------------------------------------
    // Data memory access
    // ------------------------------------------------------------------

    /// Status.RE: user-mode programs see memory as little-endian.
    #[inline]
    pub fn reverse_endian(&self) -> bool {
        self.cop0.status & cop0::SR_RE != 0 && self.cop0.ksu() == 2
    }

    /// Translate a data address, taking the exception if it fails.
    #[inline]

    pub fn data_addr(&mut self, vaddr: u64, size: u64, access: Access) -> Res<(u32, bool)> {
        if vaddr & (size - 1) != 0 {
            self.address_exception(Fault::Address, vaddr, access);
            return Err(());
        }
        match self.translate(vaddr, access) {
            Ok(t) => {
                self.check_watch(t.0, access)?;
                if self.reverse_endian() && size < 8 {
                    // Reverse-endian user mode: flip the byte's place inside its 8-byte
                    // group, so memory looks little-endian to the program.
                    return Ok((t.0 ^ (8 - size as u32), t.1));
                }
                Ok(t)
            }
            Err(f) => {
                self.address_exception(f, vaddr, access);
                Err(())
            }
        }
    }

    /// The Watch registers: a debugging trap on one physical address.
    #[inline]
    fn check_watch(&mut self, paddr: u32, access: Access) -> Res<()> {
        let w = self.cop0.watch_lo;
        if w & 3 == 0 {
            return Ok(());
        }
        let hit = match access {
            Access::Load => w & 2 != 0,
            Access::Store => w & 1 != 0,
            Access::Fetch => false,
        };
        // WatchHi holds physical address bits 32-35; ours are always 0.
        let same = (paddr & 0xFFFF_FFF8) == (w & 0xFFFF_FFF8) && self.cop0.watch_hi & 0xF == 0;
        if hit && same && self.cop0.status & cop0::SR_EXL == 0 {
            self.exception(Exc::Watch, 0x180, 0);
            return Err(());
        }
        Ok(())
    }

    /// Make sure the data cache line for this address holds it (filling it if needed).
    fn dcache_line(&mut self, bus: &mut Bus, vaddr: u64, paddr: u32) -> usize {
        let idx = Caches::d_index(vaddr);
        let tag = Caches::tag(paddr);
        let line = &mut self.caches.d[idx];
        if !(line.valid && line.tag == tag) {
            if line.valid && line.dirty {
                let old = (line.tag << 12) | ((idx as u32) << 4 & 0xFF0);
                let data = line.data;
                self.write_back(bus, old, &data);
                self.step_cycles += 4;
            }
            let line = &mut self.caches.d[idx];
            bus.read_block(paddr & !(DCACHE_LINE as u32 - 1), &mut line.data);
            line.valid = true;
            line.dirty = false;
            line.tag = tag;
            self.step_cycles += bus.fill_cycles(paddr, DCACHE_LINE);
        }
        idx
    }

    /// Read `size` bytes (1, 2, 4 or 8) from a physical address, through the cache if `cached`.
    pub fn read_phys(&mut self, bus: &mut Bus, vaddr: u64, paddr: u32, cached: bool, size: usize) -> u64 {
        if cached {
            let idx = self.dcache_line(bus, vaddr, paddr);
            let d = &self.caches.d[idx].data;
            let o = (paddr as usize) & (DCACHE_LINE - 1);
            let mut v = 0u64;
            for i in 0..size {
                v = (v << 8) | d[o + i] as u64;
            }
            v
        } else {
            self.step_cycles += bus.access_cycles(paddr);
            match size {
                1 => bus.read8(paddr) as u64,
                2 => bus.read16(paddr) as u64,
                4 => bus.read32(paddr) as u64,
                _ => bus.read64(paddr),
            }
        }
    }

    /// Write `size` bytes to a physical address (through the cache if `cached`).
    pub fn write_phys(&mut self, bus: &mut Bus, vaddr: u64, paddr: u32, cached: bool, size: usize, value: u64) {
        if cached {
            let idx = self.dcache_line(bus, vaddr, paddr);
            let line = &mut self.caches.d[idx];
            let o = (paddr as usize) & (DCACHE_LINE - 1);
            for i in 0..size {
                line.data[o + i] = (value >> (8 * (size - 1 - i))) as u8;
            }
            line.dirty = true;
        } else {
            // Uncached writes go into the CPU's write buffer, so the CPU doesn't wait
            // for them (n64-systemtest: four in a row take one cycle each). They
            // reach memory two cycles after the instruction ends.
            self.remember_late_write(bus, paddr & !7, 8, 2);
            match size {
                1 => bus.write8(paddr, value),
                2 => bus.write16(paddr, value),
                4 => bus.write32(paddr, value as u32),
                _ => bus.write64(paddr, value),
            }
        }
    }

    /// Write a data cache line back to memory. The new bytes land one cycle after
    /// this instruction ends (the fetcher may still see the old ones until then).
    pub(crate) fn write_back(&mut self, bus: &mut Bus, paddr: u32, data: &[u8]) {
        self.remember_late_write(bus, paddr, data.len(), 1);
        bus.write_block(paddr, data);
    }

    /// Before writing to RDRAM, keep a copy of the old bytes (see LateWrite).
    fn remember_late_write(&mut self, bus: &mut Bus, paddr: u32, len: usize, delay: u8) {
        let i = paddr as usize;
        if i + len > bus.rdram.len() {
            return;
        }
        bus.ram(paddr, len, false);
        let mut old = [0u8; 16];
        old[..len].copy_from_slice(&bus.rdram[i..i + len]);
        self.late_writes.push(LateWrite { paddr, old, len: len as u8, delay, ready: 0 });
    }

    /// Put back the old bytes of writes that haven't landed yet into freshly
    /// fetched instruction bytes (`buf` holds memory starting at `paddr`).
    fn undo_late_writes(&self, paddr: u32, buf: &mut [u8]) {
        let now = self.cycles;
        // Newest first, so where writes overlap the oldest unlanded one wins.
        for w in self.late_writes.iter().rev() {
            if w.ready <= now {
                continue;
            }
            for k in 0..w.len as u32 {
                let a = w.paddr + k;
                if a >= paddr && a < paddr + buf.len() as u32 {
                    buf[(a - paddr) as usize] = w.old[k as usize];
                }
            }
        }
    }

    /// The data cache line that holds `vaddr` right now, if it's the easy case: an
    /// aligned access in the page last used for this kind of access, cached, no watch
    /// trap set, not reverse-endian, and a cache hit. (Anything else takes the
    /// normal way, which gives the same answer in these cases.)
    #[inline(always)]
    fn dcache_hit(&self, vaddr: u64, size: usize, access: Access) -> Option<(usize, usize)> {
        let x = &self.xlat[access as usize];
        let key = self.cop0.status as u64 | (self.cop0.entry_hi & 0xFF) << 32 | ((self.cop0.config & 7) as u64) << 40;
        if vaddr & (size as u64 - 1) != 0
            || x.vpage != vaddr >> 12
            || x.key != key
            || x.tlb_gen != self.cop0.tlb_gen
            || !x.cached
            || self.cop0.watch_lo & 3 != 0
            || self.cop0.status & cop0::SR_RE != 0
        {
            return None;
        }
        let paddr = x.ppage | (vaddr as u32 & 0xFFF);
        let idx = Caches::d_index(vaddr);
        let line = &self.caches.d[idx];
        if line.valid && line.tag == Caches::tag(paddr) {
            Some((idx, (paddr as usize) & (DCACHE_LINE - 1)))
        } else {
            None
        }
    }

    /// Load from a virtual address (aligned access).
    #[inline]
    pub fn load(&mut self, bus: &mut Bus, vaddr: u64, size: usize) -> Res<u64> {
        if let Some((idx, o)) = self.dcache_hit(vaddr, size, Access::Load) {
            let d = &self.caches.d[idx].data;
            let mut v = 0u64;
            for i in 0..size {
                v = (v << 8) | d[o + i] as u64;
            }
            self.cop0.latch = v;
            return Ok(v);
        }
        let (p, c) = self.data_addr(vaddr, size as u64, Access::Load)?;
        let v = self.read_phys(bus, vaddr, p, c, size);
        // The value also passes through the CPU's internal data latch, which is
        // what reading an unused COP0 register returns (see cop0.rs).
        self.cop0.latch = v;
        Ok(v)
    }

    /// Store to a virtual address (aligned access).
    #[inline]
    pub fn store(&mut self, bus: &mut Bus, vaddr: u64, size: usize, value: u64) -> Res<()> {
        if let Some((idx, o)) = self.dcache_hit(vaddr, size, Access::Store) {
            let line = &mut self.caches.d[idx];
            for i in 0..size {
                line.data[o + i] = (value >> (8 * (size - 1 - i))) as u8;
            }
            line.dirty = true;
            self.cop0.latch = value;
            return Ok(());
        }
        let (p, c) = self.data_addr(vaddr, size as u64, Access::Store)?;
        self.write_phys(bus, vaddr, p, c, size, value);
        self.cop0.latch = value;
        Ok(())
    }

    // ------------------------------------------------------------------
    // The CACHE instruction
    // ------------------------------------------------------------------

    pub fn cache_op(&mut self, bus: &mut Bus, op: u32, vaddr: u64) -> Res<()> {
        let which = op & 3; // 0 = instruction cache, 1 = data cache
        let kind = op >> 2;
        if vaddr & 3 != 0 {
            // CACHE needs a word-aligned address like a load does.
            self.address_exception(Fault::Address, vaddr, Access::Load);
            return Err(());
        }
        // "Index" operations pick a line by address bits only and don't need a
        // valid mapping... but the VR4300 still translates the address, so a bad
        // address still causes an exception.
        let (paddr, _cached) = match self.translate(vaddr, Access::Load) {
            Ok(t) => t,
            Err(f) => {
                self.address_exception(f, vaddr, Access::Load);
                return Err(());
            }
        };
        let tag = Caches::tag(paddr);
        // CACHE takes 6 cycles (measured: n64-systemtest, D-cache Index_Load_Tag).
        self.step_cycles += 5;
        // A line that has to be written back to memory (done at the end).
        let mut write_back: Option<(u32, [u8; DCACHE_LINE])> = None;
        match which {
            0 => {
                let idx = Caches::i_index(vaddr);
                let line = &mut self.caches.i[idx];
                match kind {
                    0 => {
                        // Index_Invalidate. Real hardware quirk (n64-systemtest): the
                        // line also picks up the tag of the address used.
                        self.pending_icache_inval = Some((idx, Some(tag)));
                    }
                    1 => {
                        // Index_Load_Tag
                        self.cop0.tag_lo = ((line.tag & 0xF_FFFF) << 8) | if line.valid { 0x80 } else { 0 };
                    }
                    2 => {
                        // Index_Store_Tag
                        let t = self.cop0.tag_lo;
                        line.tag = (t >> 8) & 0xF_FFFF;
                        line.valid = t & 0x80 != 0;
                    }
                    4 => {
                        // Hit_Invalidate
                        if line.valid && line.tag == tag {
                            self.pending_icache_inval = Some((idx, None));
                        }
                    }
                    5 => {
                        // Fill
                        bus.read_block(paddr & !(ICACHE_LINE as u32 - 1), &mut line.data);
                        line.valid = true;
                        line.tag = tag;
                    }
                    6 => {
                        // Hit_Write_Back: the instruction cache can write itself back too
                        if line.valid && line.tag == tag {
                            let data = line.data;
                            let base = paddr & !(ICACHE_LINE as u32 - 1);
                            self.write_back(bus, base, &data[..16]);
                            self.write_back(bus, base + 16, &data[16..]);
                        }
                    }
                    _ => {}
                }
            }
            1 => {
                // Data cache. Some things real hardware does that tests showed us:
                // - the "dirty" flag is separate from "valid": invalidating a line keeps
                //   it, and Index_Store_Tag doesn't change it either;
                // - a line is only written back if it is valid AND dirty.
                let idx = Caches::d_index(vaddr);
                let line = &mut self.caches.d[idx];
                let line_addr = (line.tag << 12) | (((idx as u32) << 4) & 0xFF0);
                let hit = line.valid && line.tag == tag;
                match kind {
                    0 => {
                        // Index_Write_Back_Invalidate
                        if line.valid {
                            if line.dirty {
                                write_back = Some((line_addr, line.data));
                            }
                            line.tag = tag; // like the I-cache (but only for valid lines here)
                        }
                        line.valid = false;
                    }
                    1 => {
                        // Index_Load_Tag
                        self.cop0.tag_lo = ((line.tag & 0xF_FFFF) << 8) | if line.valid { 0xC0 } else { 0 };
                    }
                    2 => {
                        // Index_Store_Tag
                        let t = self.cop0.tag_lo;
                        line.tag = (t >> 8) & 0xF_FFFF;
                        line.valid = t & 0x80 != 0;
                    }
                    3 => {
                        // Create_Dirty_Exclusive: claim the line without reading RAM.
                        if !hit {
                            if line.valid && line.dirty {
                                write_back = Some((line_addr, line.data));
                            }
                            line.valid = true;
                            line.dirty = false;
                            line.tag = tag;
                        }
                    }
                    4 => {
                        // Hit_Invalidate (throws away changes!)
                        if hit {
                            line.valid = false;
                        }
                    }
                    5 => {
                        // Hit_Write_Back_Invalidate
                        if hit {
                            if line.dirty {
                                write_back = Some((line_addr, line.data));
                            }
                            line.valid = false;
                        }
                    }
                    6 => {
                        // Hit_Write_Back
                        if hit && line.dirty {
                            write_back = Some((line_addr, line.data));
                            line.dirty = false;
                        }
                    }
                    _ => {}
                }
            }
            _ => {} // caches 2 and 3 don't exist on the VR4300
        }
        if let Some((addr, data)) = write_back {
            self.write_back(bus, addr, &data);
        }
        Ok(())
    }
}

// ----------------------------------------------------------------------
// Pipeline interlock helpers
// ----------------------------------------------------------------------
//
// The VR4300 decides "do I have to wait?" by looking at the register NUMBERS
// written in the instruction's bits, not at what the instruction really uses.
// n64-systemtest measured this: for example LUI doesn't read rs at all, but if
// the (unused) rs bits name the register a load just wrote, it still waits.

/// Does this instruction's encoding name GPR `r` as a source (rs or rt bits)?
fn reads_gpr(i: u32, r: u32) -> bool {
    let op = i >> 26;
    let rs = (i >> 21) & 31;
    let rt = (i >> 16) & 31;
    match op {
        // J and JAL have no register fields at all.
        0x02 | 0x03 => false,
        // COP1 moves (MFC1, CFC1, MTC1, ...) only check rt; FPU math has no GPRs.
        0x11 => rs < 0x10 && rs != 0x08 && rt == r,
        // FPU loads/stores: rt is an FPU register, only the base (rs) counts.
        0x31 | 0x35 | 0x39 | 0x3D => rs == r,
        _ => rs == r || rt == r,
    }
}

/// Does this FPU math instruction name FPU register `f` as fs or ft?
fn reads_fpr(i: u32, f: u32) -> bool {
    i >> 26 == 0x11 && (i >> 21) & 31 >= 0x10 && ((i >> 11) & 31 == f || (i >> 16) & 31 == f)
}

/// If this instruction loads a GPR whose value arrives late, which one (0 = none)?
/// That's every load, and MFC0/DMFC0.
fn load_result_reg(i: u32) -> u8 {
    let op = i >> 26;
    let rt = ((i >> 16) & 31) as u8;
    match op {
        0x1A | 0x1B | 0x20..=0x27 | 0x30 | 0x34 | 0x37 => rt,
        0x10 if (i >> 21) & 31 <= 1 => rt,
        _ => 0,
    }
}

/// If this is FPU math (not a compare), the FPU register it writes (fd), else NO_FPR.
fn fpu_result_reg(i: u32) -> u8 {
    if i >> 26 == 0x11 && (i >> 21) & 31 >= 0x10 && i & 0x3F < 0x30 {
        ((i >> 6) & 31) as u8
    } else {
        NO_FPR
    }
}

crate::snap!(LateWrite { paddr, old, len, delay, ready });
crate::snap!(Cpu { gpr, hi, lo, pc, next_pc, delay_slot, cur_pc, cur_delay, cop0, fpu, caches, cycles, step_cycles, load_dest,
    fpu_dest, late_writes, irq_hold, pending_icache_inval } skip { xlat, idle_at, idle_skipped, trace, trace_out });

impl Default for LateWrite {
    fn default() -> Self {
        LateWrite { paddr: 0, old: [0; 16], len: 0, delay: 0, ready: 0 }
    }
}

/// Writes still on their way to RDRAM: each one is its own piece.
impl crate::state::Snap for Vec<LateWrite> {
    fn save(&self, out: &mut Vec<u8>) {
        crate::state::save_each(self.iter(), out);
    }
    fn load(&mut self, data: &[u8]) {
        self.clear();
        for (_, d) in crate::state::pieces(data) {
            let mut w = LateWrite::default();
            crate::state::Snap::load(&mut w, d);
            self.push(w);
        }
    }
}

/// A waiting instruction cache invalidate: (line, new tag or u64::MAX for none).
impl crate::state::Snap for Option<(usize, Option<u32>)> {
    fn save(&self, out: &mut Vec<u8>) {
        if let Some((idx, tag)) = self {
            crate::state::Snap::save(&(*idx as u64, tag.map_or(u64::MAX, |t| t as u64)), out);
        }
    }
    fn load(&mut self, data: &[u8]) {
        if data.is_empty() {
            *self = None;
            return;
        }
        let mut t = (0u64, 0u64);
        crate::state::Snap::load(&mut t, data);
        *self = Some((t.0 as usize, (t.1 != u64::MAX).then_some(t.1 as u32)));
    }
}
