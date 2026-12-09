//! What each VR4300 instruction does.
//!
//! An instruction is 32 bits. The top 6 bits (the "opcode") say what kind it is.
//! The rest are fields:
//!   rs = bits 25-21, rt = bits 20-16, rd = bits 15-11, sa = bits 10-6 (shift amount),
//!   funct = bits 5-0, imm = bits 15-0 (a 16-bit number), target = bits 25-0 (for J/JAL).

use super::cop0::{self, Exc};
use super::{Access, Cpu, Res};
use crate::bus::Bus;

#[inline]
fn rs(i: u32) -> usize {
    ((i >> 21) & 31) as usize
}
#[inline]
fn rt(i: u32) -> usize {
    ((i >> 16) & 31) as usize
}
#[inline]
fn rd(i: u32) -> usize {
    ((i >> 11) & 31) as usize
}
#[inline]
fn sa(i: u32) -> u32 {
    (i >> 6) & 31
}
/// The 16-bit immediate, sign-extended to 64 bits.
#[inline]
fn simm(i: u32) -> u64 {
    i as i16 as i64 as u64
}
/// The 16-bit immediate, zero-extended.
#[inline]
fn uimm(i: u32) -> u64 {
    (i & 0xFFFF) as u64
}
/// Sign-extend a 32-bit result to 64 bits (bit 31 copied up).
#[inline]
pub fn sx32(v: u64) -> u64 {
    v as i32 as i64 as u64
}

impl Cpu {
    #[inline]
    fn set(&mut self, r: usize, v: u64) {
        self.gpr[r] = v;
    }

    /// Reserved instruction: the CPU doesn't know this one.
    pub(super) fn reserved(&mut self) -> Res<()> {
        self.exception(Exc::Reserved, 0x180, 0);
        Err(())
    }

    /// 64-bit integer instructions aren't allowed in 32-bit user/supervisor mode.
    #[inline]
    fn need64(&mut self) -> Res<()> {
        if self.cop0.ops64() { Ok(()) } else { self.reserved() }
    }

    /// Is COP0 usable? (Always in kernel mode, otherwise only with Status.CU0.)
    #[inline]
    fn need_cop0(&mut self) -> Res<()> {
        if self.cop0.ksu() == 0 || self.cop0.status & cop0::SR_CU0 != 0 {
            Ok(())
        } else {
            self.exception(Exc::CopUnusable, 0x180, 0);
            Err(())
        }
    }

    /// Take a branch: the delay slot runs, then we go to `target`.
    #[inline]
    fn branch(&mut self, cond: bool, target: u64) {
        self.delay_slot = true;
        if cond {
            self.next_pc = target;
        }
    }

    /// "Branch likely": if NOT taken, the delay slot is skipped completely.
    #[inline]
    fn branch_likely(&mut self, cond: bool, target: u64) {
        if cond {
            self.delay_slot = true;
            self.next_pc = target;
        } else {
            self.pc = self.next_pc;
            self.next_pc = self.pc.wrapping_add(4);
            // The skipped instruction was already in the pipeline: it still costs a cycle.
            self.step_cycles += 1;
        }
    }

    /// Where a PC-relative branch goes: the delay slot's address + offset*4.
    #[inline]
    fn btarget(&self, i: u32) -> u64 {
        self.pc.wrapping_add(simm(i) << 2)
    }

    fn trap(&mut self, cond: bool) -> Res<()> {
        if cond {
            self.exception(Exc::Trap, 0x180, 0);
            return Err(());
        }
        Ok(())
    }

    fn overflow(&mut self) -> Res<()> {
        self.exception(Exc::Overflow, 0x180, 0);
        Err(())
    }

    pub(super) fn execute(&mut self, i: u32, bus: &mut Bus) -> Res<()> {
        let op = i >> 26;
        match op {
            0x00 => self.special(i, bus),
            0x01 => self.regimm(i),
            0x02 | 0x03 => {
                // J / JAL: jump inside the current 256 MB region.
                let target = (self.pc & !0x0FFF_FFFF) | (((i & 0x03FF_FFFF) as u64) << 2);
                if op == 0x03 {
                    self.set(31, self.next_pc);
                } else if target == self.cur_pc {
                    self.idle_at = target; // "j ." : maybe an idle loop (see skip_idle_loop)
                }
                self.branch(true, target);
                Ok(())
            }
            0x04 => {
                if i == 0x1000_FFFF {
                    self.idle_at = self.cur_pc; // "b ." : maybe an idle loop (see skip_idle_loop)
                }
                let c = self.gpr[rs(i)] == self.gpr[rt(i)];
                self.branch(c, self.btarget(i));
                Ok(())
            }
            0x05 => {
                let c = self.gpr[rs(i)] != self.gpr[rt(i)];
                self.branch(c, self.btarget(i));
                Ok(())
            }
            0x06 => {
                let c = (self.gpr[rs(i)] as i64) <= 0;
                self.branch(c, self.btarget(i));
                Ok(())
            }
            0x07 => {
                let c = (self.gpr[rs(i)] as i64) > 0;
                self.branch(c, self.btarget(i));
                Ok(())
            }
            0x08 => {
                // ADDI: add with overflow check (32-bit)
                let a = self.gpr[rs(i)] as i32;
                match a.checked_add(i as i16 as i32) {
                    Some(v) => {
                        self.set(rt(i), v as i64 as u64);
                        Ok(())
                    }
                    None => self.overflow(),
                }
            }
            0x09 => {
                let v = sx32(self.gpr[rs(i)].wrapping_add(simm(i)));
                self.set(rt(i), v);
                Ok(())
            }
            0x0A => {
                let v = ((self.gpr[rs(i)] as i64) < (simm(i) as i64)) as u64;
                self.set(rt(i), v);
                Ok(())
            }
            0x0B => {
                let v = (self.gpr[rs(i)] < simm(i)) as u64;
                self.set(rt(i), v);
                Ok(())
            }
            0x0C => {
                let v = self.gpr[rs(i)] & uimm(i);
                self.set(rt(i), v);
                Ok(())
            }
            0x0D => {
                let v = self.gpr[rs(i)] | uimm(i);
                self.set(rt(i), v);
                Ok(())
            }
            0x0E => {
                let v = self.gpr[rs(i)] ^ uimm(i);
                self.set(rt(i), v);
                Ok(())
            }
            0x0F => {
                self.set(rt(i), sx32(uimm(i) << 16));
                Ok(())
            }
            0x10 => self.cop0_op(i, bus),
            0x11 => self.cop1(i, bus),
            0x12 => self.cop2(i),
            0x14 => {
                let c = self.gpr[rs(i)] == self.gpr[rt(i)];
                self.branch_likely(c, self.btarget(i));
                Ok(())
            }
            0x15 => {
                let c = self.gpr[rs(i)] != self.gpr[rt(i)];
                self.branch_likely(c, self.btarget(i));
                Ok(())
            }
            0x16 => {
                let c = (self.gpr[rs(i)] as i64) <= 0;
                self.branch_likely(c, self.btarget(i));
                Ok(())
            }
            0x17 => {
                let c = (self.gpr[rs(i)] as i64) > 0;
                self.branch_likely(c, self.btarget(i));
                Ok(())
            }
            0x18 => {
                // DADDI
                self.need64()?;
                let a = self.gpr[rs(i)] as i64;
                match a.checked_add(simm(i) as i64) {
                    Some(v) => {
                        self.set(rt(i), v as u64);
                        Ok(())
                    }
                    None => self.overflow(),
                }
            }
            0x19 => {
                self.need64()?;
                let v = self.gpr[rs(i)].wrapping_add(simm(i));
                self.set(rt(i), v);
                Ok(())
            }
            0x1A => self.ldl_ldr(i, bus, true),
            0x1B => self.ldl_ldr(i, bus, false),
            0x20 => {
                let v = self.load(bus, self.ea(i), 1)? as i8 as i64 as u64;
                self.set(rt(i), v);
                Ok(())
            }
            0x21 => {
                let v = self.load(bus, self.ea(i), 2)? as i16 as i64 as u64;
                self.set(rt(i), v);
                Ok(())
            }
            0x22 => self.lwl_lwr(i, bus, true),
            0x23 => {
                let v = sx32(self.load(bus, self.ea(i), 4)?);
                self.set(rt(i), v);
                Ok(())
            }
            0x24 => {
                let v = self.load(bus, self.ea(i), 1)?;
                self.set(rt(i), v);
                Ok(())
            }
            0x25 => {
                let v = self.load(bus, self.ea(i), 2)?;
                self.set(rt(i), v);
                Ok(())
            }
            0x26 => self.lwl_lwr(i, bus, false),
            0x27 => {
                self.need64()?;
                let v = self.load(bus, self.ea(i), 4)?;
                self.set(rt(i), v);
                Ok(())
            }
            0x28 => self.store(bus, self.ea(i), 1, self.gpr[rt(i)]),
            0x29 => self.store(bus, self.ea(i), 2, self.gpr[rt(i)]),
            0x2A => self.swl_swr(i, bus, true),
            0x2B => self.store(bus, self.ea(i), 4, self.gpr[rt(i)]),
            0x2C => self.sdl_sdr(i, bus, true),
            0x2D => self.sdl_sdr(i, bus, false),
            0x2E => self.swl_swr(i, bus, false),
            0x2F => {
                // CACHE
                self.need_cop0()?;
                let addr = self.ea(i);
                self.cache_op(bus, rt(i) as u32, addr)
            }
            0x30 => {
                // LL: load and remember the address for SC
                let addr = self.ea(i);
                let (p, c) = self.data_addr(addr, 4, Access::Load)?;
                let v = sx32(self.read_phys(bus, addr, p, c, 4));
                self.set(rt(i), v);
                self.cop0.lladdr = p >> 4;
                self.cop0.llbit = true;
                Ok(())
            }
            0x31 => self.lwc1(i, bus),
            0x32 | 0x36 | 0x3A | 0x3E => {
                // LWC2/LDC2/SWC2/SDC2: there's no COP2 on the N64
                if self.cop0.status & cop0::SR_CU2 == 0 {
                    self.exception(Exc::CopUnusable, 0x180, 2);
                    return Err(());
                }
                self.reserved()
            }
            0x34 => {
                // LLD
                self.need64()?;
                let addr = self.ea(i);
                let (p, c) = self.data_addr(addr, 8, Access::Load)?;
                let v = self.read_phys(bus, addr, p, c, 8);
                self.set(rt(i), v);
                self.cop0.lladdr = p >> 4;
                self.cop0.llbit = true;
                Ok(())
            }
            0x35 => self.ldc1(i, bus),
            0x37 => {
                self.need64()?;
                let v = self.load(bus, self.ea(i), 8)?;
                self.set(rt(i), v);
                Ok(())
            }
            0x38 => {
                // SC: store only if nothing broke the link since LL
                let addr = self.ea(i);
                let (p, c) = self.data_addr(addr, 4, Access::Store)?;
                if self.cop0.llbit {
                    self.write_phys(bus, addr, p, c, 4, self.gpr[rt(i)]);
                }
                self.set(rt(i), self.cop0.llbit as u64);
                Ok(())
            }
            0x39 => self.swc1(i, bus),
            0x3C => {
                // SCD
                self.need64()?;
                let addr = self.ea(i);
                let (p, c) = self.data_addr(addr, 8, Access::Store)?;
                if self.cop0.llbit {
                    self.write_phys(bus, addr, p, c, 8, self.gpr[rt(i)]);
                }
                self.set(rt(i), self.cop0.llbit as u64);
                Ok(())
            }
            0x3D => self.sdc1(i, bus),
            0x3F => {
                self.need64()?;
                self.store(bus, self.ea(i), 8, self.gpr[rt(i)])
            }
            _ => self.reserved(),
        }
    }

    /// Effective address: base register + signed offset.
    #[inline]
    pub(super) fn ea(&self, i: u32) -> u64 {
        self.gpr[rs(i)].wrapping_add(simm(i))
    }

    fn special(&mut self, i: u32, _bus: &mut Bus) -> Res<()> {
        let s = self.gpr[rs(i)];
        let t = self.gpr[rt(i)];
        let d = rd(i);
        match i & 0x3F {
            0x00 => self.set(d, sx32(t << sa(i))),
            0x02 => self.set(d, sx32(((t as u32) >> sa(i)) as u64)),
            // SRA shifts the whole 64-bit value, then keeps the low 32 bits.
            0x03 => self.set(d, sx32(((t as i64) >> sa(i)) as u64)),
            0x04 => self.set(d, sx32(t << (s & 31))),
            0x06 => self.set(d, sx32(((t as u32) >> (s & 31)) as u64)),
            0x07 => self.set(d, sx32(((t as i64) >> (s & 31)) as u64)),
            0x08 => self.branch(true, s), // JR
            0x09 => {
                // JALR
                self.set(d, self.next_pc);
                self.branch(true, s);
            }
            0x0C => {
                self.exception(Exc::Syscall, 0x180, 0);
                return Err(());
            }
            0x0D => {
                self.exception(Exc::Breakpoint, 0x180, 0);
                return Err(());
            }
            0x0F => {} // SYNC: nothing to wait for
            0x10 => self.set(d, self.hi),
            0x11 => self.hi = s,
            0x12 => self.set(d, self.lo),
            0x13 => self.lo = s,
            0x14 => {
                self.need64()?;
                self.set(d, t << (s & 63));
            }
            0x16 => {
                self.need64()?;
                self.set(d, t >> (s & 63));
            }
            0x17 => {
                self.need64()?;
                self.set(d, ((t as i64) >> (s & 63)) as u64);
            }
            0x18 => {
                // MULT: 32x32 -> 64, split into HI and LO. The VR4300's multiplier really
                // uses all 64 bits of rs and 35 bits of rt (it only matters if a register
                // holds a value that isn't a proper sign-extended 32-bit number).
                let t35 = ((t << 29) as i64) >> 29;
                let p = (s as i64).wrapping_mul(t35) as u64;
                self.lo = sx32(p);
                self.hi = sx32(p >> 32);
                self.step_cycles += 4;
            }
            0x19 => {
                let p = (s as u32 as u64) * (t as u32 as u64);
                self.lo = sx32(p);
                self.hi = sx32(p >> 32);
                self.step_cycles += 4;
            }
            0x1A => {
                // DIV (32-bit, signed). Dividing by zero doesn't trap on MIPS: it gives junk-but-defined answers.
                let n = s as i32;
                let m = t as i32;
                if m == 0 {
                    self.lo = if n < 0 { 1 } else { u64::MAX };
                    self.hi = n as i64 as u64;
                } else if n == i32::MIN && m == -1 {
                    self.lo = n as i64 as u64;
                    self.hi = 0;
                } else {
                    self.lo = (n / m) as i64 as u64;
                    self.hi = (n % m) as i64 as u64;
                }
                self.step_cycles += 36;
            }
            0x1B => {
                let n = s as u32;
                let m = t as u32;
                if m == 0 {
                    self.lo = u64::MAX;
                    self.hi = n as i32 as i64 as u64;
                } else {
                    self.lo = (n / m) as i32 as i64 as u64;
                    self.hi = (n % m) as i32 as i64 as u64;
                }
                self.step_cycles += 36;
            }
            0x1C => {
                self.need64()?;
                let p = (s as i64 as i128) * (t as i64 as i128);
                self.lo = p as u64;
                self.hi = (p >> 64) as u64;
                self.step_cycles += 7;
            }
            0x1D => {
                self.need64()?;
                let p = (s as u128) * (t as u128);
                self.lo = p as u64;
                self.hi = (p >> 64) as u64;
                self.step_cycles += 7;
            }
            0x1E => {
                self.need64()?;
                let n = s as i64;
                let m = t as i64;
                if m == 0 {
                    self.lo = if n < 0 { 1 } else { u64::MAX };
                    self.hi = n as u64;
                } else if n == i64::MIN && m == -1 {
                    self.lo = n as u64;
                    self.hi = 0;
                } else {
                    self.lo = (n / m) as u64;
                    self.hi = (n % m) as u64;
                }
                self.step_cycles += 68;
            }
            0x1F => {
                self.need64()?;
                if t == 0 {
                    self.lo = u64::MAX;
                    self.hi = s;
                } else {
                    self.lo = s / t;
                    self.hi = s % t;
                }
                self.step_cycles += 68;
            }
            0x20 => match (s as i32).checked_add(t as i32) {
                Some(v) => self.set(d, v as i64 as u64),
                None => return self.overflow(),
            },
            0x21 => self.set(d, sx32(s.wrapping_add(t))),
            0x22 => match (s as i32).checked_sub(t as i32) {
                Some(v) => self.set(d, v as i64 as u64),
                None => return self.overflow(),
            },
            0x23 => self.set(d, sx32(s.wrapping_sub(t))),
            0x24 => self.set(d, s & t),
            0x25 => self.set(d, s | t),
            0x26 => self.set(d, s ^ t),
            0x27 => self.set(d, !(s | t)),
            0x2A => self.set(d, ((s as i64) < (t as i64)) as u64),
            0x2B => self.set(d, (s < t) as u64),
            0x2C => {
                self.need64()?;
                match (s as i64).checked_add(t as i64) {
                    Some(v) => self.set(d, v as u64),
                    None => return self.overflow(),
                }
            }
            0x2D => {
                self.need64()?;
                self.set(d, s.wrapping_add(t));
            }
            0x2E => {
                self.need64()?;
                match (s as i64).checked_sub(t as i64) {
                    Some(v) => self.set(d, v as u64),
                    None => return self.overflow(),
                }
            }
            0x2F => {
                self.need64()?;
                self.set(d, s.wrapping_sub(t));
            }
            0x30 => return self.trap((s as i64) >= (t as i64)),
            0x31 => return self.trap(s >= t),
            0x32 => return self.trap((s as i64) < (t as i64)),
            0x33 => return self.trap(s < t),
            0x34 => return self.trap(s == t),
            0x36 => return self.trap(s != t),
            0x38 => {
                self.need64()?;
                self.set(d, t << sa(i));
            }
            0x3A => {
                self.need64()?;
                self.set(d, t >> sa(i));
            }
            0x3B => {
                self.need64()?;
                self.set(d, ((t as i64) >> sa(i)) as u64);
            }
            0x3C => {
                self.need64()?;
                self.set(d, t << (sa(i) + 32));
            }
            0x3E => {
                self.need64()?;
                self.set(d, t >> (sa(i) + 32));
            }
            0x3F => {
                self.need64()?;
                self.set(d, ((t as i64) >> (sa(i) + 32)) as u64);
            }
            _ => return self.reserved(),
        }
        Ok(())
    }

    fn regimm(&mut self, i: u32) -> Res<()> {
        let s = self.gpr[rs(i)];
        let neg = (s as i64) < 0;
        let target = self.btarget(i);
        let imm = simm(i);
        match rt(i) {
            0x00 => self.branch(neg, target),
            0x01 => self.branch(!neg, target),
            0x02 => self.branch_likely(neg, target),
            0x03 => self.branch_likely(!neg, target),
            0x08 => return self.trap((s as i64) >= (imm as i64)),
            0x09 => return self.trap(s >= imm),
            0x0A => return self.trap((s as i64) < (imm as i64)),
            0x0B => return self.trap(s < imm),
            0x0C => return self.trap(s == imm),
            0x0E => return self.trap(s != imm),
            0x10 => {
                self.set(31, self.next_pc);
                self.branch(neg, target);
            }
            0x11 => {
                self.set(31, self.next_pc);
                self.branch(!neg, target);
            }
            0x12 => {
                self.set(31, self.next_pc);
                self.branch_likely(neg, target);
            }
            0x13 => {
                self.set(31, self.next_pc);
                self.branch_likely(!neg, target);
            }
            _ => return self.reserved(),
        }
        Ok(())
    }

    /// MFC0/DMFC0's read. Count is special: the pipeline reads it a couple of
    /// stages late, after this instruction AND the next two have been fetched. If one of
    /// those fetches misses the instruction cache, the whole pipeline waits for
    /// the cache line first, and Count has moved on by the time it's read.
    /// (Seen on hardware in PeterLemon's ExceptionCompareDisabled screenshot:
    /// polling loops whose next code starts a new cache line measure about 25
    /// Count ticks more than loops whose next code is already cached; and a
    /// Count read that itself starts a new cache line measures ~25 ticks less.)
    fn cop0_read(&mut self, bus: &mut Bus, reg: usize) -> u64 {
        if reg != cop0::COUNT {
            return self.cop0.read(reg);
        }
        for a in [self.pc, self.next_pc] {
            self.icache_fill_early(bus, a);
        }
        // step_cycles so far: 1 for this instruction, plus any waiting already
        // done for it (its own cache miss, the look-ahead misses above).
        ((self.cop0.count2 + self.step_cycles - 1) >> 1) as u32 as u64
    }

    fn cop0_op(&mut self, i: u32, bus: &mut Bus) -> Res<()> {
        self.need_cop0()?;
        match rs(i) {
            0x00 => {
                // MFC0
                let v = sx32(self.cop0_read(bus, rd(i)));
                self.set(rt(i), v);
            }
            0x01 => {
                // DMFC0
                self.need64()?;
                // 32-bit-wide registers come back with zeroes on top.
                let v = self.cop0_read(bus, rd(i));
                self.set(rt(i), v);
            }
            0x04 => {
                // MTC0: surprisingly, the whole 64-bit register goes across (same as DMTC0).
                // Writes to COP0 take 2 cycles.
                self.mtc0(rd(i), self.gpr[rt(i)]);
            }
            0x05 => {
                self.need64()?;
                self.mtc0(rd(i), self.gpr[rt(i)]);
            }
            0x10..=0x1F => match i & 0x3F {
                0x01 => self.cop0.tlbr(),
                0x02 => {
                    let idx = (self.cop0.index & 0x1F) as usize;
                    self.cop0.tlbw(idx);
                }
                0x06 => {
                    let idx = (self.cop0.random & 0x1F) as usize;
                    self.cop0.tlbw(idx);
                }
                0x08 => self.cop0.tlbp(),
                0x18 => {
                    // ERET: return from an exception. No delay slot!
                    let c0 = &mut self.cop0;
                    let target = if c0.status & cop0::SR_ERL != 0 {
                        c0.status &= !cop0::SR_ERL;
                        c0.error_epc
                    } else {
                        c0.status &= !cop0::SR_EXL;
                        c0.epc
                    };
                    c0.llbit = false;
                    self.jump_to(target);
                    // The instruction fetched after ERET gets thrown away: 1 lost cycle.
                    self.step_cycles += 1;
                }
                // 0x10 (the old R3000 "RFE") traps; every other unused code does nothing.
                0x10 => return self.reserved(),
                _ => {}
            },
            // CFC0 / CTC0 / BC0: understood by the VR4300 but they do nothing.
            0x02 | 0x06 | 0x08 => {}
            _ => return self.reserved(),
        }
        Ok(())
    }

    /// MTC0/DMTC0. Writes to COP0 take 2 cycles. A Count write lands so that the
    /// value written is what Count holds right after the first of the two cycles.
    fn mtc0(&mut self, reg: usize, v: u64) {
        self.cop0.write(reg, v);
        if reg == cop0::STATUS {
            // A changed Status (turning interrupts on) only counts from the
            // instruction after next: one more instruction runs first.
            self.irq_hold = true;
        }
        self.step_cycles += 1;
        if reg == cop0::COUNT {
            self.cop0.count2 = self.cop0.count2.wrapping_sub(1);
        }
    }

    /// COP2 doesn't exist on the N64, but if Status.CU2 is on, moving values
    /// in and out still "works": they land in a 64-bit latch on the bus.
    fn cop2(&mut self, i: u32) -> Res<()> {
        if self.cop0.status & cop0::SR_CU2 == 0 {
            self.exception(Exc::CopUnusable, 0x180, 2);
            return Err(());
        }
        match rs(i) {
            0x00 => self.set(rt(i), sx32(self.fpu.cop2_latch)),
            0x01 => {
                self.need64()?;
                self.set(rt(i), self.fpu.cop2_latch);
            }
            0x02 => self.set(rt(i), sx32(self.fpu.cop2_latch)),
            0x04 | 0x05 | 0x06 => self.fpu.cop2_latch = self.gpr[rt(i)],
            _ => {
                // Reserved instruction, but the Cause register still says "coprocessor 2".
                self.exception(Exc::Reserved, 0x180, 2);
                return Err(());
            }
        }
        Ok(())
    }

    // ---- unaligned loads and stores ----

    /// Which byte inside the word (mask 3) or doubleword (mask 7) an unaligned
    /// access starts at. In reverse-endian mode a little-endian LWL at byte k works
    /// exactly like a big-endian LWL at byte 3-k (same for the others).
    fn unaligned_k(&self, addr: u64, mask: u64) -> u32 {
        let k = (addr & mask) as u32;
        if self.reverse_endian() { mask as u32 - k } else { k }
    }

    fn lwl_lwr(&mut self, i: u32, bus: &mut Bus, left: bool) -> Res<()> {
        let addr = self.ea(i);
        // Unaligned is fine here: translate the real address, then use its word.
        let (p, c) = self.data_addr(addr, 1, Access::Load)?;
        let word = self.read_phys(bus, addr & !3, p & !3, c, 4) as u32;
        let old = self.gpr[rt(i)] as u32;
        let k = self.unaligned_k(addr, 3);
        let v = if left {
            let sh = k * 8;
            (word << sh) | (old & ((1u64 << sh) - 1) as u32)
        } else {
            let sh = (3 - k) * 8;
            (word >> sh) | (old & !((0xFFFF_FFFFu64 >> sh) as u32))
        };
        // LWL always fills the top byte, so the result is sign-extended. LWR only
        // sign-extends when it loaded the whole word; otherwise bits 63:32 stay as they were.
        let v = if left || k == 3 {
            v as i32 as i64 as u64
        } else {
            (self.gpr[rt(i)] & 0xFFFF_FFFF_0000_0000) | v as u64
        };
        self.set(rt(i), v);
        Ok(())
    }

    fn ldl_ldr(&mut self, i: u32, bus: &mut Bus, left: bool) -> Res<()> {
        self.need64()?;
        let addr = self.ea(i);
        let (p, c) = self.data_addr(addr, 1, Access::Load)?;
        let dw = self.read_phys(bus, addr & !7, p & !7, c, 8);
        let old = self.gpr[rt(i)];
        let k = self.unaligned_k(addr, 7);
        let v = if left {
            let sh = k * 8;
            (dw << sh) | (old & ((1u128 << sh) - 1) as u64)
        } else {
            let sh = (7 - k) * 8;
            (dw >> sh) | (old & !((u64::MAX as u128 >> sh) as u64))
        };
        self.set(rt(i), v);
        Ok(())
    }

    fn swl_swr(&mut self, i: u32, bus: &mut Bus, left: bool) -> Res<()> {
        let addr = self.ea(i);
        let (p, c) = self.data_addr(addr, 1, Access::Store)?;
        let p = p & !3;
        let k = self.unaligned_k(addr, 3);
        let r = self.gpr[rt(i)] as u32;
        let word = self.read_phys(bus, addr & !3, p, c, 4) as u32;
        let v = if left {
            let sh = k * 8;
            let mask = (0xFFFF_FFFFu64 >> sh) as u32;
            (word & !mask) | (r >> sh)
        } else {
            let sh = (3 - k) * 8;
            let mask = ((1u64 << sh) - 1) as u32;
            (word & mask) | ((r as u64) << sh) as u32
        };
        self.write_phys(bus, addr & !3, p, c, 4, v as u64);
        Ok(())
    }

    fn sdl_sdr(&mut self, i: u32, bus: &mut Bus, left: bool) -> Res<()> {
        self.need64()?;
        let addr = self.ea(i);
        let (p, c) = self.data_addr(addr, 1, Access::Store)?;
        let p = p & !7;
        let k = self.unaligned_k(addr, 7);
        let r = self.gpr[rt(i)];
        let dw = self.read_phys(bus, addr & !7, p, c, 8);
        let v = if left {
            let sh = k * 8;
            let mask = (u64::MAX as u128 >> sh) as u64;
            (dw & !mask) | (r >> sh)
        } else {
            let sh = (7 - k) * 8;
            let mask = ((1u128 << sh) - 1) as u64;
            (dw & mask) | ((r as u128) << sh) as u64
        };
        self.write_phys(bus, addr & !7, p, c, 8, v);
        Ok(())
    }
}
