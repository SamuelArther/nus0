//! The RSP's scalar unit ("SU"): a cut-down 32-bit MIPS CPU.
//!
//! What's different from the main CPU:
//! - registers are 32 bits, and there are no 64-bit instructions
//! - no multiply or divide, no exceptions, no "likely" branches, no LWL/LWR/SWL/SWR
//! - ADD/ADDI/SUB never trap on overflow (they act just like ADDU/ADDIU/SUBU)
//! - the program counter is only 12 bits: it wraps round inside the 4 KB IMEM
//! - loads and stores only see DMEM (4 KB, wrapping), and they work at ANY
//!   address, even ones that aren't lined up (LW at address 1 is fine)
//! - BREAK stops the RSP (sets HALT and BROKE) and may interrupt the CPU
//! - COP0 is the SP/DP registers; COP2 is the vector unit
//!
//! Instructions the RSP doesn't have just do nothing.

use super::{DpRegs, Rsp, RspEvents, MEM_SIZE, STATUS_BROKE, STATUS_HALT, STATUS_INTR_BREAK};
use super::vmem;

impl Rsp {
    /// Read `size` bytes of DMEM at `addr` (big-endian, wrapping round at 4 KB).
    fn load(&self, addr: u32, size: u32) -> u32 {
        let mut v = 0u32;
        for i in 0..size {
            v = (v << 8) | self.mem[(addr.wrapping_add(i) & 0xFFF) as usize] as u32;
        }
        v
    }

    /// Write the low `size` bytes of `value` to DMEM at `addr`.
    fn store(&mut self, addr: u32, size: u32, value: u32) {
        for i in 0..size {
            let shift = 8 * (size - 1 - i);
            self.mem[(addr.wrapping_add(i) & 0xFFF) as usize] = (value >> shift) as u8;
        }
    }

    /// Set a register (writes to r0 are thrown away).
    fn set(&mut self, r: usize, value: u32) {
        if r != 0 {
            self.gpr[r] = value;
        }
    }

    /// Make the next-next instruction come from `target`. (The instruction right
    /// after the branch, the "delay slot", still runs first.)
    fn branch(&mut self, target: u32) {
        self.next_pc = target & 0xFFC;
    }

    /// Fetch, decode and run one instruction.
    #[inline(always)]
    pub(super) fn execute_one<D: DpRegs + ?Sized>(&mut self, dp: &mut D, ev: &mut RspEvents) {
        let here = self.pc;
        let a = MEM_SIZE + here as usize;
        let instr = u32::from_be_bytes([self.mem[a], self.mem[a + 1], self.mem[a + 2], self.mem[a + 3]]);
        self.pc = self.next_pc;
        self.next_pc = (self.next_pc + 4) & 0xFFC;

        let op = instr >> 26;
        let rs = ((instr >> 21) & 31) as usize;
        let rt = ((instr >> 16) & 31) as usize;
        let rd = ((instr >> 11) & 31) as usize;
        let sa = (instr >> 6) & 31;
        let imm = instr & 0xFFFF;
        let simm = imm as i16 as i32 as u32; // sign-extended immediate
        let s = self.gpr[rs];
        let t = self.gpr[rt];
        // Where a branch goes: the instruction after this one, plus offset * 4.
        let branch_target = here.wrapping_add(4).wrapping_add(simm << 2);
        // The "return address" saved by JAL/JALR/BLTZAL/BGEZAL: skip the delay slot.
        let link = (here + 8) & 0xFFC;

        match op {
            0x00 => match instr & 0x3F {
                0x00 => self.set(rd, t << sa),                          // SLL
                0x02 => self.set(rd, t >> sa),                          // SRL
                0x03 => self.set(rd, ((t as i32) >> sa) as u32),        // SRA
                0x04 => self.set(rd, t << (s & 31)),                    // SLLV
                0x06 => self.set(rd, t >> (s & 31)),                    // SRLV
                0x07 => self.set(rd, ((t as i32) >> (s & 31)) as u32),  // SRAV
                0x08 => self.branch(s),                                 // JR
                0x09 => {
                    // JALR
                    self.branch(s);
                    self.set(rd, link);
                }
                0x0D => {
                    // BREAK: stop, remember we broke, maybe interrupt the CPU.
                    self.status |= STATUS_HALT | STATUS_BROKE;
                    ev.broke = true;
                    if self.status & STATUS_INTR_BREAK != 0 {
                        self.interrupt = true;
                    }
                }
                0x20 | 0x21 => self.set(rd, s.wrapping_add(t)),         // ADD, ADDU
                0x22 | 0x23 => self.set(rd, s.wrapping_sub(t)),         // SUB, SUBU
                0x24 => self.set(rd, s & t),                            // AND
                0x25 => self.set(rd, s | t),                            // OR
                0x26 => self.set(rd, s ^ t),                            // XOR
                0x27 => self.set(rd, !(s | t)),                         // NOR
                0x2A => self.set(rd, ((s as i32) < (t as i32)) as u32), // SLT
                0x2B => self.set(rd, (s < t) as u32),                   // SLTU
                _ => {}                                                 // not on the RSP
            },
            0x01 => {
                // REGIMM: BLTZ, BGEZ, BLTZAL, BGEZAL. The "AL" ones always save
                // the return address, even when they don't branch.
                let taken = match rt {
                    0x00 | 0x10 => (s as i32) < 0,
                    0x01 | 0x11 => (s as i32) >= 0,
                    _ => false,
                };
                if rt == 0x10 || rt == 0x11 {
                    self.set(31, link);
                }
                if taken {
                    self.branch(branch_target);
                }
            }
            0x02 => self.branch((instr & 0x3FF) << 2), // J
            0x03 => {
                // JAL
                self.branch((instr & 0x3FF) << 2);
                self.set(31, link);
            }
            0x04 => {
                if s == t {
                    self.branch(branch_target); // BEQ
                }
            }
            0x05 => {
                if s != t {
                    self.branch(branch_target); // BNE
                }
            }
            0x06 => {
                if (s as i32) <= 0 {
                    self.branch(branch_target); // BLEZ
                }
            }
            0x07 => {
                if (s as i32) > 0 {
                    self.branch(branch_target); // BGTZ
                }
            }
            0x08 | 0x09 => self.set(rt, s.wrapping_add(simm)),         // ADDI, ADDIU
            0x0A => self.set(rt, ((s as i32) < (simm as i32)) as u32), // SLTI
            0x0B => self.set(rt, (s < simm) as u32),                   // SLTIU
            0x0C => self.set(rt, s & imm),                             // ANDI
            0x0D => self.set(rt, s | imm),                             // ORI
            0x0E => self.set(rt, s ^ imm),                             // XORI
            0x0F => self.set(rt, imm << 16),                           // LUI
            0x10 => {
                // COP0: the SP registers (0..7) and the RDP's registers (8..15).
                let reg = (rd & 15) as u32;
                match rs {
                    0x00 => {
                        // MFC0
                        let v = if reg < 8 { self.read_cop0(reg) } else { dp.read_dp(reg - 8) };
                        self.set(rt, v);
                    }
                    0x04 => {
                        // MTC0
                        if reg < 8 {
                            self.write_cop0(reg, t);
                        } else {
                            dp.write_dp(reg - 8, t);
                            ev.dp_written = true;
                        }
                    }
                    _ => {}
                }
            }
            0x12 => {
                // COP2: the vector unit.
                if instr & (1 << 25) != 0 {
                    self.vu.execute(instr);
                } else {
                    let e = ((instr >> 7) & 15) as usize;
                    match rs {
                        0x00 => {
                            let v = self.vu.mfc2(rd, e);
                            self.set(rt, v);
                        }
                        0x02 => {
                            let v = self.vu.cfc2(rd);
                            self.set(rt, v);
                        }
                        0x04 => self.vu.mtc2(rd, e, t),
                        0x06 => self.vu.ctc2(rd, t),
                        _ => {}
                    }
                }
            }
            0x20 => {
                let v = self.load(s.wrapping_add(simm), 1) as i8 as i32 as u32; // LB
                self.set(rt, v);
            }
            0x21 => {
                let v = self.load(s.wrapping_add(simm), 2) as i16 as i32 as u32; // LH
                self.set(rt, v);
            }
            0x23 | 0x27 => {
                // LW (and LWU, which is the same thing with 32-bit registers)
                let v = self.load(s.wrapping_add(simm), 4);
                self.set(rt, v);
            }
            0x24 => {
                let v = self.load(s.wrapping_add(simm), 1); // LBU
                self.set(rt, v);
            }
            0x25 => {
                let v = self.load(s.wrapping_add(simm), 2); // LHU
                self.set(rt, v);
            }
            0x28 => self.store(s.wrapping_add(simm), 1, t), // SB
            0x29 => self.store(s.wrapping_add(simm), 2, t), // SH
            0x2B => self.store(s.wrapping_add(simm), 4, t), // SW
            0x32 => vmem::load(&mut self.vu, &self.mem[..MEM_SIZE], instr, s), // LWC2
            0x3A => vmem::store(&self.vu, &mut self.mem[..MEM_SIZE], instr, s), // SWC2
            _ => {} // not on the RSP
        }
    }
}
