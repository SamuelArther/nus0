//! COP0: the VR4300's "system control coprocessor".
//!
//! It isn't a math unit. It's a bank of control registers that run the CPU itself:
//! - what mode we're in (kernel/supervisor/user, 32-bit or 64-bit addresses),
//! - which interrupts are allowed (Status) and which are waiting (Cause),
//! - where to come back to after an exception (EPC / ErrorEPC),
//! - the Count/Compare timer,
//! - the TLB: 32 entries that turn "virtual" addresses into real RAM addresses.

/// Register numbers (what MFC0/MTC0 use).
pub const INDEX: usize = 0;
pub const RANDOM: usize = 1;
pub const ENTRY_LO0: usize = 2;
pub const ENTRY_LO1: usize = 3;
pub const CONTEXT: usize = 4;
pub const PAGE_MASK: usize = 5;
pub const WIRED: usize = 6;
pub const BAD_VADDR: usize = 8;
pub const COUNT: usize = 9;
pub const ENTRY_HI: usize = 10;
pub const COMPARE: usize = 11;
pub const STATUS: usize = 12;
pub const CAUSE: usize = 13;
pub const EPC: usize = 14;
pub const PRID: usize = 15;
pub const CONFIG: usize = 16;
pub const LLADDR: usize = 17;
pub const WATCH_LO: usize = 18;
pub const WATCH_HI: usize = 19;
pub const XCONTEXT: usize = 20;
pub const PARITY_ERROR: usize = 26;
pub const CACHE_ERROR: usize = 27;
pub const TAG_LO: usize = 28;
pub const TAG_HI: usize = 29;
pub const ERROR_EPC: usize = 30;

// Status register bits.
pub const SR_IE: u32 = 1 << 0; // interrupts enabled
pub const SR_EXL: u32 = 1 << 1; // inside an exception handler
pub const SR_ERL: u32 = 1 << 2; // inside an error handler (reset, NMI, cache error)
pub const SR_UX: u32 = 1 << 5; // user mode uses 64-bit addresses
pub const SR_SX: u32 = 1 << 6; // supervisor mode uses 64-bit addresses
pub const SR_KX: u32 = 1 << 7; // kernel mode uses 64-bit addresses
pub const SR_BEV: u32 = 1 << 22; // exception vectors in the boot ROM area
pub const SR_FR: u32 = 1 << 26; // FPU has 32 full registers (instead of 16 pairs)
pub const SR_RE: u32 = 1 << 25; // reverse endian in user mode
pub const SR_CU0: u32 = 1 << 28;
pub const SR_CU1: u32 = 1 << 29;
pub const SR_CU2: u32 = 1 << 30;
pub const SR_CU3: u32 = 1 << 31;

/// Exception codes (Cause bits 2-6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Exc {
    Interrupt = 0,
    TlbModified = 1,
    TlbLoad = 2,  // TLB miss/invalid on a load or instruction fetch
    TlbStore = 3, // TLB miss/invalid on a store
    AddrLoad = 4, // address error on a load or instruction fetch
    AddrStore = 5,
    BusInstr = 6,
    BusData = 7,
    Syscall = 8,
    Breakpoint = 9,
    Reserved = 10,
    CopUnusable = 11,
    Overflow = 12,
    Trap = 13,
    FloatingPoint = 15,
    Watch = 23,
}

/// One TLB entry. A TLB entry maps an even/odd PAIR of virtual pages to two
/// physical pages (that's why there are two "EntryLo" halves).
#[derive(Clone, Copy, Default, Debug)]
pub struct TlbEntry {
    /// Page size mask (bits 24:13 of PageMask). 0 = 4 KB pages, 0x1FFE000 = 16 MB pages.
    pub mask: u64,
    /// Region (bits 63:62), virtual page pair number (bits 39:13) and ASID (bits 7:0).
    pub hi: u64,
    /// The two physical halves: PFN (29:6), cache mode C (5:3), dirty/writable D (2), valid V (1).
    pub lo: [u32; 2],
    /// Global: matches any ASID (address space ID).
    pub global: bool,
}

impl TlbEntry {
    /// Which bits of a virtual address must match this entry.
    #[inline]
    pub fn vpn_mask(&self) -> u64 {
        0xC000_00FF_FFFF_E000 & !self.mask
    }
}

pub struct Cop0 {
    pub index: u32,
    pub wired: u32,
    /// Random counts down from 31 to Wired once per instruction, then wraps.
    pub random: u32,
    /// Instructions left before Random starts moving again (after a Wired write).
    pub random_hold: u8,
    pub entry_lo0: u64,
    pub entry_lo1: u64,
    pub context: u64,
    pub page_mask: u32,
    pub bad_vaddr: u64,
    /// Count goes up by one every TWO CPU cycles. We keep it as a 33-bit
    /// "half-cycle" counter so odd cycles aren't lost: Count = count2 >> 1.
    pub count2: u64,
    pub entry_hi: u64,
    pub compare: u32,
    pub status: u32,
    pub cause: u32,
    pub epc: u64,
    pub config: u32,
    pub lladdr: u32,
    pub watch_lo: u32,
    pub watch_hi: u32,
    pub xcontext: u64,
    pub parity_error: u32,
    pub tag_lo: u32,
    pub tag_hi: u32,
    pub error_epc: u64,
    /// The VR4300 quirk: reading an unused COP0 register (7, 21-25, 31) returns
    /// whatever value last went over the CPU's internal data bus: the last value
    /// written to ANY COP0 register, or the last value loaded or stored.
    /// Proof for the load/store part: PeterLemon's COP0Register screenshots
    /// (real hardware) show 0x008000FF (a green pixel, the last thing its
    /// "PASS" printer stored) for the unused registers read right after a PASS,
    /// and 0 for the ones read right after loading a 0.
    pub latch: u64,
    /// The LL/SC "link" bit: set by LL, cleared by ERET. SC only stores if it's still set.
    pub llbit: bool,
    pub tlb: [TlbEntry; 32],
    /// Goes up every time a TLB entry is written (so remembered translations know
    /// they're out of date; see Cpu::translate).
    pub tlb_gen: u64,
}

impl Default for Cop0 {
    fn default() -> Self {
        Self::new()
    }
}

impl Cop0 {
    pub fn new() -> Cop0 {
        Cop0 {
            index: 0,
            wired: 0,
            random: 31,
            random_hold: 0,
            entry_lo0: 0,
            entry_lo1: 0,
            context: 0,
            page_mask: 0,
            bad_vaddr: 0,
            count2: 0,
            entry_hi: 0,
            compare: 0,
            // Power-on: ERL and BEV set (we're "inside" the reset exception, vectors in ROM).
            status: SR_ERL | SR_BEV,
            cause: 0,
            epc: 0,
            config: 0x7006_E463,
            lladdr: 0,
            watch_lo: 0,
            watch_hi: 0,
            xcontext: 0,
            parity_error: 0,
            tag_lo: 0,
            tag_hi: 0,
            error_epc: 0,
            latch: 0,
            llbit: false,
            tlb: [TlbEntry::default(); 32],
            tlb_gen: 0,
        }
    }

    #[inline]
    pub fn count(&self) -> u32 {
        (self.count2 >> 1) as u32
    }

    /// Read a COP0 register (MFC0 gives the low 32 bits sign-extended, DMFC0 all 64).
    pub fn read(&self, reg: usize) -> u64 {
        match reg {
            INDEX => (self.index & 0x8000_003F) as u64,
            RANDOM => self.random as u64,
            ENTRY_LO0 => self.entry_lo0,
            ENTRY_LO1 => self.entry_lo1,
            CONTEXT => self.context,
            PAGE_MASK => self.page_mask as u64,
            WIRED => self.wired as u64,
            BAD_VADDR => self.bad_vaddr,
            COUNT => self.count() as u64,
            ENTRY_HI => self.entry_hi,
            COMPARE => self.compare as u64,
            STATUS => self.status as u64,
            CAUSE => self.cause as u64,
            EPC => self.epc,
            PRID => 0x0B22,
            CONFIG => self.config as u64,
            LLADDR => self.lladdr as u64,
            WATCH_LO => self.watch_lo as u64,
            WATCH_HI => self.watch_hi as u64,
            XCONTEXT => self.xcontext,
            PARITY_ERROR => self.parity_error as u64,
            CACHE_ERROR => 0,
            TAG_LO => self.tag_lo as u64,
            TAG_HI => self.tag_hi as u64,
            ERROR_EPC => self.error_epc,
            _ => self.latch,
        }
    }

    /// Write a COP0 register. Each register only lets some bits be changed.
    /// Returns true if the write changed something the CPU must re-check right away
    /// (interrupt enables, Compare).
    pub fn write(&mut self, reg: usize, v: u64) {
        self.latch = v;
        match reg {
            INDEX => self.index = v as u32 & 0x8000_003F,
            RANDOM => {} // read only
            ENTRY_LO0 => self.entry_lo0 = v & 0x3FFF_FFFF,
            ENTRY_LO1 => self.entry_lo1 = v & 0x3FFF_FFFF,
            CONTEXT => self.context = (self.context & 0x7F_FFFF) | (v & !0x7F_FFFF),
            PAGE_MASK => self.page_mask = v as u32 & 0x01FF_E000,
            WIRED => {
                self.wired = v as u32 & 0x3F;
                self.random = 31; // writing Wired resets Random to the top
                // ...but the write lands late in the pipeline: the next two
                // instructions don't move Random yet (n64-systemtest).
                self.random_hold = 2;
            }
            BAD_VADDR => {} // read only
            COUNT => self.count2 = (v as u32 as u64) << 1,
            ENTRY_HI => self.entry_hi = v & 0xC000_00FF_FFFF_E0FF,
            COMPARE => {
                self.compare = v as u32;
                self.cause &= !(1 << 15); // writing Compare acknowledges the timer interrupt
            }
            STATUS => self.status = v as u32 & 0xFF57_FFFF,
            CAUSE => self.cause = (self.cause & !0x300) | (v as u32 & 0x300),
            EPC => self.epc = v,
            PRID => {}
            CONFIG => self.config = (self.config & !0x0F00_800F) | (v as u32 & 0x0F00_800F),
            LLADDR => self.lladdr = v as u32,
            WATCH_LO => self.watch_lo = v as u32 & 0xFFFF_FFFB,
            WATCH_HI => self.watch_hi = v as u32 & 0xF,
            XCONTEXT => self.xcontext = (self.xcontext & 0x1_FFFF_FFFF) | (v & !0x1_FFFF_FFFF),
            PARITY_ERROR => self.parity_error = v as u32 & 0xFF,
            CACHE_ERROR => {}
            TAG_LO => self.tag_lo = v as u32,
            TAG_HI => self.tag_hi = 0, // always reads 0 on the VR4300
            ERROR_EPC => self.error_epc = v,
            _ => {}
        }
    }

    /// Kernel mode = not user/supervisor, or inside an exception/error.
    #[inline]
    pub fn ksu(&self) -> u32 {
        if self.status & (SR_EXL | SR_ERL) != 0 { 0 } else { (self.status >> 3) & 3 }
    }

    /// Is the current mode using 64-bit addressing?
    #[inline]
    pub fn addr64(&self) -> bool {
        match self.ksu() {
            0 => self.status & SR_KX != 0,
            1 => self.status & SR_SX != 0,
            _ => self.status & SR_UX != 0,
        }
    }

    /// Are 64-bit integer instructions allowed? (Always in kernel mode; in
    /// user/supervisor mode only when that mode's 64-bit bit is set.)
    #[inline]
    pub fn ops64(&self) -> bool {
        match self.ksu() {
            0 => true,
            1 => self.status & SR_SX != 0,
            _ => self.status & SR_UX != 0,
        }
    }

    /// Move Random down by one; when it reaches Wired it jumps back to 31.
    /// (Random is really a 6-bit counter, so with Wired > 31 it runs through 0..63.)
    #[inline]
    pub fn tick_random(&mut self) {
        if self.random_hold > 0 {
            self.random_hold -= 1;
            return;
        }
        self.random = if self.random == self.wired { 31 } else { self.random.wrapping_sub(1) & 63 };
    }

    /// `tick_random` called `n` times. Random only has 64 values, so after a few
    /// steps it goes round a loop: walk to the loop, then jump round it.
    pub fn skip_random(&mut self, mut n: u64) {
        while n > 0 && self.random_hold > 0 {
            self.tick_random();
            n -= 1;
        }
        // Walk at most 128 steps, remembering when we saw each value.
        let mut seen = [u64::MAX; 64];
        let mut step = 0u64;
        while n > 0 {
            let r = (self.random & 63) as usize;
            if seen[r] != u64::MAX {
                // Back at a value we had `len` steps ago: the rest goes round the loop.
                let len = step - seen[r];
                n %= len;
                seen = [u64::MAX; 64];
                if n == 0 {
                    break;
                }
            } else {
                seen[r] = step;
            }
            self.tick_random();
            step += 1;
            n -= 1;
        }
    }

    /// Search the TLB for the entry matching `vaddr` and the current ASID.
    #[inline]
    pub fn tlb_find(&self, vaddr: u64) -> Option<usize> {
        let asid = self.entry_hi & 0xFF;
        for (i, e) in self.tlb.iter().enumerate() {
            let m = e.vpn_mask();
            if (vaddr & m) == (e.hi & m) && (e.global || (e.hi & 0xFF) == asid) {
                return Some(i);
            }
        }
        None
    }

    // ---- the TLB instructions ----

    /// TLBR: copy TLB entry [Index] into EntryHi/EntryLo0/EntryLo1/PageMask.
    pub fn tlbr(&mut self) {
        let e = self.tlb[(self.index & 0x1F) as usize];
        self.page_mask = e.mask as u32;
        self.entry_hi = e.hi & !e.mask;
        let g = e.global as u64;
        self.entry_lo0 = (e.lo[0] as u64 & !1) | g;
        self.entry_lo1 = (e.lo[1] as u64 & !1) | g;
    }

    /// TLBWI / TLBWR: write EntryHi/EntryLo0/EntryLo1/PageMask into TLB entry `i`.
    pub fn tlbw(&mut self, i: usize) {
        // PageMask bits work in pairs (4K, 16K, 64K ...): the TLB only keeps the
        // upper bit of each pair and copies it into the lower one.
        let upper = self.page_mask as u64 & 0x0155_4000;
        self.tlb_gen += 1;
        let e = &mut self.tlb[i & 0x1F];
        e.mask = upper | (upper >> 1);
        e.hi = self.entry_hi & !e.mask & 0xC000_00FF_FFFF_E0FF;
        e.lo = [self.entry_lo0 as u32 & 0x03FF_FFFE, self.entry_lo1 as u32 & 0x03FF_FFFE];
        e.global = (self.entry_lo0 & self.entry_lo1 & 1) != 0;
    }

    /// TLBP: find the entry matching EntryHi; put its number in Index or set the "probe failed" bit.
    pub fn tlbp(&mut self) {
        let hi = self.entry_hi;
        let asid = hi & 0xFF;
        let mut found = None;
        for (i, e) in self.tlb.iter().enumerate() {
            let m = e.vpn_mask();
            if (hi & m) == (e.hi & m) && (e.global || (e.hi & 0xFF) == asid) {
                found = Some(i);
                break;
            }
        }
        match found {
            Some(i) => self.index = i as u32,
            None => self.index = 0x8000_0000,
        }
    }

    /// Fill in BadVAddr, Context, XContext and EntryHi after a TLB problem with `vaddr`.
    pub fn set_tlb_fault(&mut self, vaddr: u64) {
        self.bad_vaddr = vaddr;
        self.context = (self.context & !0x7F_FFF0) | ((vaddr >> 9) & 0x7F_FFF0);
        self.xcontext = (self.xcontext & !0x1_FFFF_FFF0)
            | ((vaddr >> 9) & 0x7FFF_FFF0)
            | (((vaddr >> 62) & 3) << 31);
        self.entry_hi = (self.entry_hi & 0xFF) | (vaddr & 0xC000_00FF_FFFF_E000);
    }
}

crate::snap!(TlbEntry { mask, hi, lo, global });
crate::snap_list!(TlbEntry; [TlbEntry; 32]);
crate::snap!(Cop0 { index, wired, random, random_hold, entry_lo0, entry_lo1, context, page_mask, bad_vaddr, count2, entry_hi,
    compare, status, cause, epc, config, lladdr, watch_lo, watch_hi, xcontext, parity_error, tag_lo, tag_hi, error_epc,
    latch, llbit, tlb } skip { tlb_gen });
