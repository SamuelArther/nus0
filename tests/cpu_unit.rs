//! Small CPU tests: hand-assembled programs run on the VR4300 model, checking
//! the tricky rules (delay slots, branch-likely, 32-bit sign extension,
//! unaligned loads/stores, HI/LO, traps, exceptions).
//!
//! Each program is put in RDRAM at 0x1000 and run from 0xA000_1000 (uncached,
//! so the caches don't matter). The test runs until it reaches a `break` loop.

use nus0::bus::Bus;
use nus0::cpu::cop0;
use nus0::cpu::Cpu;
use nus0::pif::{Eeprom, Pif};

const BASE: u64 = 0xFFFF_FFFF_A000_1000;

/// Little helpers that build MIPS instructions, so the tests read like assembly.
mod asm {
    pub fn r(op: u32, rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
    }
    pub fn i(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | imm as u32
    }
    pub fn lui(rt: u32, imm: u16) -> u32 { i(0x0F, 0, rt, imm) }
    pub fn ori(rt: u32, rs: u32, imm: u16) -> u32 { i(0x0D, rs, rt, imm) }
    pub fn addiu(rt: u32, rs: u32, imm: i16) -> u32 { i(0x09, rs, rt, imm as u16) }
    pub fn addi(rt: u32, rs: u32, imm: i16) -> u32 { i(0x08, rs, rt, imm as u16) }
    pub fn beq(rs: u32, rt: u32, off: i16) -> u32 { i(0x04, rs, rt, off as u16) }
    pub fn beql(rs: u32, rt: u32, off: i16) -> u32 { i(0x14, rs, rt, off as u16) }
    pub fn bne(rs: u32, rt: u32, off: i16) -> u32 { i(0x05, rs, rt, off as u16) }
    pub fn sw(rt: u32, base: u32, off: i16) -> u32 { i(0x2B, base, rt, off as u16) }
    pub fn lw(rt: u32, base: u32, off: i16) -> u32 { i(0x23, base, rt, off as u16) }
    pub fn lwl(rt: u32, base: u32, off: i16) -> u32 { i(0x22, base, rt, off as u16) }
    pub fn lwr(rt: u32, base: u32, off: i16) -> u32 { i(0x26, base, rt, off as u16) }
    pub fn swl(rt: u32, base: u32, off: i16) -> u32 { i(0x2A, base, rt, off as u16) }
    pub fn dsll32(rd: u32, rt: u32, sa: u32) -> u32 { r(0, 0, rt, rd, sa, 0x3C) }
    pub fn sra(rd: u32, rt: u32, sa: u32) -> u32 { r(0, 0, rt, rd, sa, 0x03) }
    pub fn srl(rd: u32, rt: u32, sa: u32) -> u32 { r(0, 0, rt, rd, sa, 0x02) }
    pub fn addu(rd: u32, rs: u32, rt: u32) -> u32 { r(0, rs, rt, rd, 0, 0x21) }
    pub fn mult(rs: u32, rt: u32) -> u32 { r(0, rs, rt, 0, 0, 0x18) }
    pub fn div(rs: u32, rt: u32) -> u32 { r(0, rs, rt, 0, 0, 0x1A) }
    pub fn mfhi(rd: u32) -> u32 { r(0, 0, 0, rd, 0, 0x10) }
    pub fn mflo(rd: u32) -> u32 { r(0, 0, 0, rd, 0, 0x12) }
    pub fn teq(rs: u32, rt: u32) -> u32 { r(0, rs, rt, 0, 0, 0x34) }
    pub fn jr(rs: u32) -> u32 { r(0, rs, 0, 0, 0, 0x08) }
    pub fn jal_to(target: u64) -> u32 { (0x03 << 26) | ((target as u32 >> 2) & 0x03FF_FFFF) }
    pub const NOP: u32 = 0;
    /// A `break` instruction: our tests stop when they get here.
    pub const STOP: u32 = 0x0000_000D;
}
use asm::*;

struct Machine {
    cpu: Cpu,
    bus: Bus,
}

impl Machine {
    fn new(program: &[u32]) -> Machine {
        let mut bus = Bus::new(vec![0; 0x10_0000], 0x80_0000, Pif::new(Eeprom::None));
        for (k, w) in program.iter().enumerate() {
            let a = 0x1000 + k * 4;
            bus.rdram[a..a + 4].copy_from_slice(&w.to_be_bytes());
        }
        let mut cpu = Cpu::new();
        // Kernel mode, normal exception vectors, FPU on.
        cpu.cop0.status = cop0::SR_CU0 | cop0::SR_CU1 | cop0::SR_FR;
        cpu.pc = BASE;
        cpu.next_pc = BASE + 4;
        Machine { cpu, bus }
    }

    /// Run until the CPU reaches a STOP (or an exception vector), at most `n` steps.
    fn run(&mut self, n: usize) {
        for _ in 0..n {
            let at = self.cpu.pc;
            if at >> 32 == 0xFFFF_FFFF && (at as u32 & 0x1FFF_FFFF) == 0x180 {
                return; // an exception happened
            }
            let p = (at as u32 & 0x1FFF_FFFF) as usize;
            if p + 4 <= self.bus.rdram.len()
                && u32::from_be_bytes(self.bus.rdram[p..p + 4].try_into().unwrap()) == STOP
            {
                return;
            }
            let c = self.cpu.step(&mut self.bus);
            self.bus.tick(c);
        }
        panic!("program didn't finish");
    }

    fn reg(&self, r: usize) -> u64 {
        self.cpu.gpr[r]
    }
}

#[test]
fn delay_slot_runs_after_taken_branch() {
    // t0 = 1; beq zero,zero,+2; t0 += 10 (delay slot, runs); t0 += 100 (skipped); STOP
    let mut m = Machine::new(&[
        addiu(8, 0, 1),
        beq(0, 0, 2),
        addiu(8, 8, 10),
        addiu(8, 8, 100),
        STOP,
    ]);
    m.run(100);
    assert_eq!(m.reg(8), 11);
}

#[test]
fn branch_likely_skips_delay_slot_when_not_taken() {
    // beql with t0 != 0 is not taken, so its delay slot must NOT run.
    let mut m = Machine::new(&[
        addiu(8, 0, 1),
        beql(8, 0, 2),
        addiu(9, 0, 55), // delay slot: skipped
        addiu(10, 0, 7),
        STOP,
    ]);
    m.run(100);
    assert_eq!(m.reg(9), 0);
    assert_eq!(m.reg(10), 7);
}

#[test]
fn jal_link_is_after_delay_slot() {
    let target = BASE + 4 * 4;
    let mut m = Machine::new(&[jal_to(target), NOP, STOP, NOP, addu(9, 31, 0), jr(31), NOP]);
    m.run(100);
    assert_eq!(m.reg(9), BASE + 8, "ra points past the delay slot");
}

#[test]
fn results_of_32_bit_ops_are_sign_extended() {
    // 0x7FFFFFFF + 1 with ADDU gives 0x80000000, sign-extended to 64 bits.
    let mut m = Machine::new(&[lui(8, 0x7FFF), ori(8, 8, 0xFFFF), addiu(9, 0, 1), addu(10, 8, 9), STOP]);
    m.run(100);
    assert_eq!(m.reg(10), 0xFFFF_FFFF_8000_0000);
}

#[test]
fn sra_and_srl_on_64_bit_values() {
    // t0 = 0x00000001_00000000 + 0x80000000 style values: SRA uses bits 63:32 too,
    // SRL only the low 32 bits. Both results are sign-extended from bit 31.
    let mut m = Machine::new(&[
        addiu(8, 0, 1),
        dsll32(8, 8, 0), // t0 = 0x00000001_00000000
        ori(8, 8, 0x8000),
        sra(9, 8, 4),  // (t0 >> 4) low 32 = 0x10000800 -> positive
        srl(10, 8, 4), // low word 0x00008000 >> 4 = 0x800
        STOP,
    ]);
    m.run(100);
    assert_eq!(m.reg(9), 0x1000_0800);
    assert_eq!(m.reg(10), 0x800);
}

#[test]
fn mult_and_div_fill_hi_lo() {
    let mut m = Machine::new(&[
        addiu(8, 0, -7),
        addiu(9, 0, 3),
        mult(8, 9),
        mflo(10),
        mfhi(11),
        div(8, 9),
        mflo(12),
        mfhi(13),
        STOP,
    ]);
    m.run(100);
    assert_eq!(m.reg(10) as i64, -21);
    assert_eq!(m.reg(11) as i64, -1);
    assert_eq!(m.reg(12) as i64, -2, "quotient rounds toward zero");
    assert_eq!(m.reg(13) as i64, -1, "remainder keeps the dividend's sign");
}

#[test]
fn lwl_lwr_load_an_unaligned_word() {
    // Store 0x11223344 and 0x55667788 at 0x2000, then load the word at 0x2001.
    let mut m = Machine::new(&[
        lui(4, 0xA000),
        ori(4, 4, 0x2000),
        lui(8, 0x1122),
        ori(8, 8, 0x3344),
        sw(8, 4, 0),
        lui(8, 0x5566),
        ori(8, 8, 0x7788),
        sw(8, 4, 4),
        lwl(9, 4, 1),
        lwr(9, 4, 4),
        STOP,
    ]);
    m.run(100);
    assert_eq!(m.reg(9), 0x2233_4455);
}

#[test]
fn lwr_keeps_upper_bits_unless_whole_word() {
    let mut m = Machine::new(&[
        lui(4, 0xA000),
        ori(4, 4, 0x2000),
        lui(8, 0x8899),
        ori(8, 8, 0xAABB),
        sw(8, 4, 0),
        addiu(9, 0, -1), // t1 = all ones
        lwr(9, 4, 1),    // loads 2 bytes into the low end; bits 63:32 stay
        STOP,
    ]);
    m.run(100);
    assert_eq!(m.reg(9), 0xFFFF_FFFF_FFFF_8899);
}

#[test]
fn swl_stores_the_left_part() {
    let mut m = Machine::new(&[
        lui(4, 0xA000),
        ori(4, 4, 0x2000),
        sw(0, 4, 0),
        lui(8, 0xAABB),
        ori(8, 8, 0xCCDD),
        swl(8, 4, 2), // bytes 2,3 <- AA,BB
        lw(9, 4, 0),
        STOP,
    ]);
    m.run(100);
    assert_eq!(m.reg(9), 0x0000_AABB);
}

#[test]
fn addi_overflow_raises_exception_and_keeps_register() {
    let mut m = Machine::new(&[lui(8, 0x7FFF), ori(8, 8, 0xFFFF), addiu(9, 0, 5), addi(9, 8, 1), STOP]);
    m.run(100);
    assert_eq!(m.reg(9), 5, "the destination isn't written on overflow");
    assert_eq!((m.cpu.cop0.cause >> 2) & 31, 12, "Cause = overflow");
    assert_eq!(m.cpu.cop0.epc, BASE + 12);
    assert!(m.cpu.cop0.status & cop0::SR_EXL != 0);
}

#[test]
fn exception_in_delay_slot_sets_bd_and_epc_to_branch() {
    let mut m = Machine::new(&[addiu(8, 0, 1), bne(8, 0, 4), teq(0, 0), NOP, STOP]);
    m.run(100);
    assert_eq!((m.cpu.cop0.cause >> 2) & 31, 13, "Cause = trap");
    assert!(m.cpu.cop0.cause & 0x8000_0000 != 0, "BD bit");
    assert_eq!(m.cpu.cop0.epc, BASE + 4, "EPC points at the branch");
}

#[test]
fn unaligned_load_is_an_address_error() {
    let mut m = Machine::new(&[lui(4, 0xA000), ori(4, 4, 0x2001), lw(9, 4, 0), STOP]);
    m.run(100);
    assert_eq!((m.cpu.cop0.cause >> 2) & 31, 4, "Cause = AdEL");
    assert_eq!(m.cpu.cop0.bad_vaddr, 0xFFFF_FFFF_A000_2001);
}

#[test]
fn count_runs_at_half_the_cpu_clock() {
    let mut prog = vec![NOP; 200];
    prog.push(STOP);
    let mut m = Machine::new(&prog);
    m.run(1000);
    let count = m.cpu.cop0.count() as u64;
    assert_eq!(count, m.cpu.cycles / 2);
}
