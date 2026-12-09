//! COP1: the VR4300's floating point unit (FPU).
//!
//! 32 registers of 64 bits each, plus FCSR (the control/status register:
//! rounding mode, exception flags/enables/causes, the compare condition bit).
//!
//! Status.FR picks between two register setups:
//! - FR=1 ("full mode"): 32 independent 64-bit registers.
//! - FR=0 ("half mode", what most games use): only the 16 even registers hold
//!   doubles, and 32-bit moves to an odd register reach the HIGH half of the
//!   even register below it. Using odd registers for math is undefined, but we
//!   copy what the real chip does (documented on n64brew).

use super::cop0::{self, Exc};
use super::softfloat::{self as sf, Ctx, DOUBLE, Fmt, SINGLE};
use super::{Access, Cpu, Res};
use crate::bus::Bus;

pub const FCSR_COND: u32 = 1 << 23;
pub const FCSR_FS: u32 = 1 << 24;
/// FCSR bits that CTC1 can change.
pub const FCSR_MASK: u32 = 0x0183_FFFF;

pub struct Fpu {
    pub regs: [u64; 32],
    pub fcsr: u32,
    /// Not really FPU: the leftover value on the bus from MTC2/MFC2 (there's no COP2).
    pub cop2_latch: u64,
}

impl Default for Fpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Fpu {
    pub fn new() -> Fpu {
        Fpu { regs: [0; 32], fcsr: 0, cop2_latch: 0 }
    }
}

#[inline]
fn ft(i: u32) -> usize {
    ((i >> 16) & 31) as usize
}
#[inline]
fn fs(i: u32) -> usize {
    ((i >> 11) & 31) as usize
}
#[inline]
fn fd(i: u32) -> usize {
    ((i >> 6) & 31) as usize
}
#[inline]
fn rt(i: u32) -> usize {
    ((i >> 16) & 31) as usize
}

impl Cpu {
    #[inline]
    fn fr(&self) -> bool {
        self.cop0.status & cop0::SR_FR != 0
    }

    /// Is the FPU switched on (Status.CU1)? If not: Coprocessor Unusable.
    #[inline]
    fn need_cop1(&mut self) -> Res<()> {
        if self.cop0.status & cop0::SR_CU1 != 0 {
            Ok(())
        } else {
            self.exception(Exc::CopUnusable, 0x180, 1);
            Err(())
        }
    }

    // ---- register access, following the FR rules ----

    /// 32-bit move (MFC1/LWC1 style).
    fn fpr_read_move32(&self, i: usize) -> u32 {
        if self.fr() {
            self.fpu.regs[i] as u32
        } else {
            (self.fpu.regs[i & !1] >> ((i & 1) * 32)) as u32
        }
    }

    fn fpr_write_move32(&mut self, i: usize, v: u32) {
        if self.fr() {
            self.fpu.regs[i] = (self.fpu.regs[i] & 0xFFFF_FFFF_0000_0000) | v as u64;
        } else {
            let sh = (i & 1) * 32;
            let r = &mut self.fpu.regs[i & !1];
            *r = (*r & !(0xFFFF_FFFFu64 << sh)) | ((v as u64) << sh);
        }
    }

    /// 64-bit move (DMFC1/LDC1 style).
    fn fpr_move64_index(&self, i: usize) -> usize {
        if self.fr() { i } else { i & !1 }
    }

    /// Read an fs operand. In half mode the chip ignores the lowest bit of fs
    /// (for singles AND doubles), but uses ft exactly as written.
    fn fpr_fs(&self, i: usize, f: Fmt) -> u64 {
        let v = self.fpu.regs[self.fpr_move64_index(i)];
        if f == SINGLE { v & 0xFFFF_FFFF } else { v }
    }

    /// Read an ft operand.
    fn fpr_ft(&self, i: usize, f: Fmt) -> u64 {
        let v = self.fpu.regs[i];
        if f == SINGLE { v & 0xFFFF_FFFF } else { v }
    }

    /// Write a result into fd. 32-bit results clear the top half of the register.
    fn fpr_set(&mut self, i: usize, v: u64, f: Fmt) {
        self.fpu.regs[i] = if f == SINGLE { v & 0xFFFF_FFFF } else { v };
    }

    fn fctx(&self) -> Ctx {
        let c = self.fpu.fcsr;
        let enables = (c >> 7) & 0x1F;
        Ctx { rm: c & 3, flush: c & FCSR_FS != 0 && enables & (sf::UNDERFLOW | sf::INEXACT) == 0 }
    }

    /// Record an operation's flags in FCSR. Returns Err (after taking the
    /// Floating Point exception) if the result must NOT be written.
    fn fpu_flags(&mut self, flags: u32) -> Res<()> {
        let c = &mut self.fpu.fcsr;
        *c = (*c & !(0x3F << 12)) | (flags << 12);
        let enables = (*c >> 7) & 0x1F;
        if flags & sf::UNIMPL != 0 || flags & enables != 0 {
            self.exception(Exc::FloatingPoint, 0x180, 0);
            return Err(());
        }
        *c |= (flags & 0x1F) << 2;
        Ok(())
    }

    // ---- loads and stores ----

    pub(super) fn lwc1(&mut self, i: u32, bus: &mut Bus) -> Res<()> {
        self.need_cop1()?;
        let v = self.load(bus, self.ea(i), 4)? as u32;
        self.fpr_write_move32(ft(i), v);
        Ok(())
    }

    pub(super) fn ldc1(&mut self, i: u32, bus: &mut Bus) -> Res<()> {
        self.need_cop1()?;
        let v = self.load(bus, self.ea(i), 8)?;
        let idx = self.fpr_move64_index(ft(i));
        self.fpu.regs[idx] = v;
        Ok(())
    }

    pub(super) fn swc1(&mut self, i: u32, bus: &mut Bus) -> Res<()> {
        self.need_cop1()?;
        let v = self.fpr_read_move32(ft(i));
        self.store(bus, self.ea(i), 4, v as u64)
    }

    pub(super) fn sdc1(&mut self, i: u32, bus: &mut Bus) -> Res<()> {
        self.need_cop1()?;
        let v = self.fpu.regs[self.fpr_move64_index(ft(i))];
        let addr = self.ea(i);
        let (p, c) = self.data_addr(addr, 8, Access::Store)?;
        self.write_phys(bus, addr, p, c, 8, v);
        Ok(())
    }

    // ---- the COP1 instructions ----

    pub(super) fn cop1(&mut self, i: u32, bus: &mut Bus) -> Res<()> {
        self.need_cop1()?;
        let fmt_field = (i >> 21) & 31;
        match fmt_field {
            0x00 => {
                // MFC1
                let v = self.fpr_read_move32(fs(i));
                self.gpr[rt(i)] = v as i32 as i64 as u64;
            }
            0x01 => {
                // DMFC1
                let v = self.fpu.regs[self.fpr_move64_index(fs(i))];
                self.gpr[rt(i)] = v;
            }
            0x02 => {
                // CFC1: read a control register
                let v = match fs(i) {
                    0 => 0x0000_0A00, // implementation/revision number
                    31 => self.fpu.fcsr,
                    _ => 0,
                };
                self.gpr[rt(i)] = v as i32 as i64 as u64;
            }
            0x04 => {
                let v = self.gpr[rt(i)] as u32;
                self.fpr_write_move32(fs(i), v);
            }
            0x05 => {
                let idx = self.fpr_move64_index(fs(i));
                self.fpu.regs[idx] = self.gpr[rt(i)];
            }
            0x06 => {
                // CTC1: writing FCSR can fire an exception right away if a
                // cause bit is set together with its enable bit.
                if fs(i) == 31 {
                    let v = self.gpr[rt(i)] as u32 & FCSR_MASK;
                    self.fpu.fcsr = v;
                    let cause = (v >> 12) & 0x3F;
                    let enables = ((v >> 7) & 0x1F) | sf::UNIMPL;
                    if cause & enables != 0 {
                        // Pipeline quirk: by the time this exception is taken, the NEXT
                        // instruction has been decoded, and if it is a coprocessor
                        // instruction its number lands in Cause.CE.
                        let next = self.peek_instruction(bus, self.pc);
                        let ce = match next.map(|n| n >> 26) {
                            Some(op @ 0x10..=0x13) => op & 3,
                            _ => 0,
                        };
                        self.exception(Exc::FloatingPoint, 0x180, ce);
                        return Err(());
                    }
                }
            }
            0x08 if rt(i) > 3 => return self.fpu_flags(sf::UNIMPL),
            0x08 => {
                // BC1F / BC1T / BC1FL / BC1TL
                let cond = self.fpu.fcsr & FCSR_COND != 0;
                let want = (i >> 16) & 1 != 0;
                let likely = (i >> 17) & 1 != 0;
                let target = self.pc.wrapping_add((i as i16 as i64 as u64) << 2);
                if likely {
                    if cond == want {
                        self.delay_slot = true;
                        self.next_pc = target;
                    } else {
                        self.pc = self.next_pc;
                        self.next_pc = self.pc.wrapping_add(4);
                        self.step_cycles += 1; // the skipped delay slot still costs a cycle
                    }
                } else {
                    self.delay_slot = true;
                    if cond == want {
                        self.next_pc = target;
                    }
                }
            }
            0x10 => return self.fpu_math(i, SINGLE),
            0x11 => return self.fpu_math(i, DOUBLE),
            0x14 => return self.fpu_int_convert(i, false),
            0x15 => return self.fpu_int_convert(i, true),
            // Unknown COP1 encodings: the FPU says "unimplemented" (not reserved instruction).
            _ => return self.fpu_flags(sf::UNIMPL),
        }
        Ok(())
    }

    /// Arithmetic on singles or doubles.
    fn fpu_math(&mut self, i: u32, f: Fmt) -> Res<()> {
        let ctx = self.fctx();
        let a = self.fpr_fs(fs(i), f);
        let b = self.fpr_ft(ft(i), f);
        let funct = i & 0x3F;
        let (result, out_fmt): (sf::Out, Fmt) = match funct {
            0x00 => (sf::add(f, a, b, ctx), f),
            0x01 => (sf::sub(f, a, b, ctx), f),
            0x02 => (sf::mul(f, a, b, ctx), f),
            0x03 => (sf::div(f, a, b, ctx), f),
            0x04 => (sf::sqrt(f, a, ctx), f),
            0x05 => (sf::abs(f, a), f),
            0x06 => {
                // MOV: just copies all 64 bits (even MOV.S), touches no flags at all.
                self.fpu.regs[fd(i)] = self.fpu.regs[self.fpr_move64_index(fs(i))];
                return Ok(());
            }
            0x07 => (sf::neg(f, a), f),
            0x08..=0x0F => {
                // ROUND/TRUNC/CEIL/FLOOR to L (0x08-0x0B) or W (0x0C-0x0F)
                self.step_cycles += to_int_cycles(f, a, funct < 0x0C) - 1;
                let rm = match funct & 3 {
                    0 => sf::RN,
                    1 => sf::RZ,
                    2 => sf::RP,
                    _ => sf::RM,
                };
                let long = funct < 0x0C;
                return self.fpu_to_int(i, f, a, rm, long);
            }
            0x20 => {
                // CVT.S
                if f == SINGLE {
                    (( 0, sf::UNIMPL), SINGLE)
                } else {
                    (sf::convert(f, SINGLE, a, ctx), SINGLE)
                }
            }
            0x21 => {
                if f == DOUBLE {
                    ((0, sf::UNIMPL), DOUBLE)
                } else {
                    (sf::convert(f, DOUBLE, a, ctx), DOUBLE)
                }
            }
            0x24 => {
                self.step_cycles += to_int_cycles(f, a, false) - 1;
                return self.fpu_to_int(i, f, a, ctx.rm, false);
            }
            0x25 => {
                self.step_cycles += to_int_cycles(f, a, true) - 1;
                return self.fpu_to_int(i, f, a, ctx.rm, true);
            }
            0x30..=0x3F => {
                let (r, flags) = sf::compare(f, a, b, funct & 0xF);
                // The signaling compares (bit 3) raise invalid on ANY NaN; the others only on
                // quiet NaNs, but signaling NaNs are already "unimplemented", so it's the same.
                self.fpu_flags(flags)?;
                if r {
                    self.fpu.fcsr |= FCSR_COND;
                } else {
                    self.fpu.fcsr &= !FCSR_COND;
                }
                return Ok(());
            }
            _ => ((0, sf::UNIMPL), f),
        };
        let (v, flags) = result;
        self.step_cycles += math_cycles(funct, f, a, b, flags, ctx.flush) - 1;
        self.fpu_flags(flags)?;
        self.fpr_set(fd(i), v, out_fmt);
        Ok(())
    }

    fn fpu_to_int(&mut self, i: u32, f: Fmt, a: u64, rm: u32, long: bool) -> Res<()> {
        let (v, flags) = sf::to_int(f, a, rm, long);
        self.fpu_flags(flags)?;
        if long {
            self.fpu.regs[fd(i)] = v as u64;
        } else {
            self.fpr_set(fd(i), v as u32 as u64, SINGLE);
        }
        Ok(())
    }

    /// CVT.S/CVT.D from a whole number (W = 32-bit, L = 64-bit).
    fn fpu_int_convert(&mut self, i: u32, long: bool) -> Res<()> {
        let ctx = self.fctx();
        let funct = i & 0x3F;
        let src = if long {
            self.fpr_fs(fs(i), DOUBLE) as i64
        } else {
            self.fpr_fs(fs(i), SINGLE) as u32 as i32 as i64
        };
        let to = match funct {
            0x20 => SINGLE,
            0x21 => DOUBLE,
            _ => {
                // Everything else (W->W, arithmetic on integers, ...) is unimplemented.
                // Instructions that do math get 1 cycle further before noticing.
                if matches!(funct, 0x00..=0x04 | 0x08..=0x0F | 0x24 | 0x25) {
                    self.step_cycles += 1;
                }
                return self.fpu_flags(sf::UNIMPL);
            }
        };
        // The VR4300 can only convert longs in the range -2^55 .. 2^55-1.
        if long && !(-(1i64 << 55)..(1i64 << 55)).contains(&src) {
            self.step_cycles += 1;
            return self.fpu_flags(sf::UNIMPL);
        }
        // Converting a whole number takes 5 cycles; zero is a 2-cycle shortcut.
        self.step_cycles += if src == 0 { 1 } else { 4 };
        let (v, flags) = sf::from_int(to, src, ctx);
        self.fpu_flags(flags)?;
        self.fpr_set(fd(i), v, to);
        Ok(())
    }
}

// ----------------------------------------------------------------------
// How long FPU instructions take
// ----------------------------------------------------------------------
//
// All of these numbers come from n64-systemtest's measurements on a real N64.
// The FPU spots "easy" inputs (zero, infinity, NaN, denormal) early and finishes
// in 2 cycles; everything else takes the full time.

/// The exponent bits of a float.
fn exponent(f: Fmt, v: u64) -> u64 {
    (v >> f.man_bits) & ((1u64 << f.exp_bits) - 1)
}

/// Zero, infinity, NaN or denormal: an "easy" input.
fn special(f: Fmt, v: u64) -> bool {
    let e = exponent(f, v);
    e == 0 || e == (1u64 << f.exp_bits) - 1
}

/// Total cycles for ADD/SUB/MUL/DIV/SQRT/ABS/MOV/NEG/CVT/compares.
fn math_cycles(funct: u32, f: Fmt, a: u64, b: u64, flags: u32, flush: bool) -> u64 {
    let single = f == SINGLE;
    let either = special(f, a) || special(f, b);
    match funct {
        0x00 | 0x01 => if either { 2 } else { 3 },
        0x02 => {
            // Multiplying by a power of two (ft's fraction bits all zero) is just an
            // exponent change: also a shortcut. So is a result too tiny that gets
            // flushed to zero.
            let man_b = b & ((1u64 << f.man_bits) - 1);
            if either || man_b == 0 || (flush && flags & sf::UNDERFLOW != 0) {
                2
            } else if single {
                5
            } else {
                8
            }
        }
        0x03 => if either { 2 } else if single { 29 } else { 58 },
        0x04 => {
            let negative = a >> (f.exp_bits + f.man_bits) & 1 != 0;
            if special(f, a) || negative { 2 } else if single { 29 } else { 58 }
        }
        // CVT.S.D has to round: 2 cycles. CVT.D.S is exact: 1.
        0x20 => if single { 1 } else { 2 },
        _ => 1,
    }
}

/// Total cycles for float -> whole number (CVT.W/L, ROUND, TRUNC, CEIL, FLOOR).
fn to_int_cycles(f: Fmt, a: u64, long: bool) -> u64 {
    let e = exponent(f, a);
    if e == 0 && a & ((1u64 << f.man_bits) - 1) == 0 {
        return 5; // zero is NOT a shortcut here
    }
    if special(f, a) {
        return 2;
    }
    // Way too big to fit (>= 2^32 for W, >= 2^53 for L): a shortcut too.
    let bias = (1u64 << (f.exp_bits - 1)) - 1;
    let limit = if long { 53 } else { 32 };
    if e >= bias + limit { 2 } else { 5 }
}

crate::snap!(Fpu { regs, fcsr, cop2_latch });
