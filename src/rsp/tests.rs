//! Small hand-written tests for the RSP: the scalar unit, SP registers and DMA.
//! (The big vector-unit tests compare against real-hardware results in tests/rsp_vectors.rs.)

use super::*;

/// Put a list of instructions into IMEM at 0 and start the RSP there.
fn load_program(rsp: &mut Rsp, code: &[u32]) {
    for (i, w) in code.iter().enumerate() {
        rsp.write_mem(0x1000 + 4 * i as u32, *w);
    }
    rsp.set_pc(0);
    rsp.write_reg(0x0404_0010, 1, &mut []); // clear HALT
}

const BREAK: u32 = 0x0000_000D;
const NOP: u32 = 0;

#[test]
fn addiu_and_break() {
    let mut rsp = Rsp::new();
    // addiu r1, r0, 5 ; addiu r2, r1, -7 ; break
    load_program(&mut rsp, &[0x2401_0005, 0x2422_FFF9, BREAK]);
    let ev = rsp.run_until_halt(&mut [], 10_000);
    assert_eq!(rsp.gpr[1], 5);
    assert_eq!(rsp.gpr[2], (-2i32) as u32);
    assert!(ev.broke && rsp.halted());
    assert_eq!(rsp.status() & STATUS_BROKE, STATUS_BROKE);
    assert_eq!(rsp.pc, 12); // stopped just after the BREAK
    assert!(!rsp.interrupt); // interrupt-on-break was off
}

#[test]
fn break_raises_interrupt_when_asked() {
    let mut rsp = Rsp::new();
    rsp.write_reg(0x0404_0010, 1 << 8, &mut []); // SET_INTR_BREAK
    load_program(&mut rsp, &[BREAK]);
    let ev = rsp.run_until_halt(&mut [], 10_000);
    assert!(ev.interrupt && rsp.interrupt);
    rsp.write_reg(0x0404_0010, 1 << 3, &mut []); // CLR_INTR
    assert!(!rsp.interrupt);
}

#[test]
fn delay_slot_runs() {
    let mut rsp = Rsp::new();
    // 0: j 0x10 ; 4: addiu r1,r0,1 (delay slot) ; 8: addiu r2,r0,2 (skipped) ; c: break
    // 10: addiu r3,r0,3 ; 14: break
    load_program(&mut rsp, &[0x0800_0004, 0x2401_0001, 0x2402_0002, BREAK, 0x2403_0003, BREAK]);
    rsp.run_until_halt(&mut [], 10_000);
    assert_eq!((rsp.gpr[1], rsp.gpr[2], rsp.gpr[3]), (1, 0, 3));
}

#[test]
fn bgezal_always_links() {
    let mut rsp = Rsp::new();
    // 0: addiu r1,r0,-1 ; 4: bgezal r1, +8 (not taken) ; 8: nop ; c: break
    load_program(&mut rsp, &[0x2401_FFFF, 0x0431_0002, NOP, BREAK]);
    rsp.run_until_halt(&mut [], 10_000);
    assert_eq!(rsp.gpr[31], 12);
}

#[test]
fn pc_wraps_in_imem() {
    let mut rsp = Rsp::new();
    rsp.write_mem(0x1FFC, 0x2401_0007); // addiu r1,r0,7 at the very end of IMEM
    rsp.write_mem(0x1000, BREAK);
    rsp.set_pc(0xFFC);
    rsp.write_reg(0x0404_0010, 1, &mut []);
    rsp.run_until_halt(&mut [], 10_000);
    assert_eq!(rsp.gpr[1], 7);
    assert_eq!(rsp.read_reg(0x0408_0000), 4);
}

#[test]
fn unaligned_loads_and_stores_wrap_in_dmem() {
    let mut rsp = Rsp::new();
    for i in 0..4 {
        rsp.write_mem8(0xFFE + i, 0x11 * (i as u8 + 1)); // FFE,FFF,1000->0x000?,...
    }
    // DMEM wraps: bytes at 0xFFE, 0xFFF, 0x000, 0x001
    rsp.write_mem8(0x000, 0x33);
    rsp.write_mem8(0x001, 0x44);
    // addiu r1,r0,0xFFE ; lw r2,0(r1) ; sw r2,0x101(r0) ; lh r3,1(r1) ; break
    load_program(&mut rsp, &[0x2401_0FFE, 0x8C22_0000, 0xAC02_0101, 0x8423_0001, BREAK]);
    rsp.run_until_halt(&mut [], 10_000);
    assert_eq!(rsp.gpr[2], 0x1122_3344);
    assert_eq!(rsp.read_mem(0x100), 0x0011_2233);
    assert_eq!(rsp.read_mem8(0x104), 0x44);
    assert_eq!(rsp.gpr[3], 0x2233);
}

#[test]
fn status_set_and_clear_together_does_nothing() {
    let mut rsp = Rsp::new();
    rsp.write_reg(0x0404_0010, 1 << 10, &mut []); // set sig0
    assert_ne!(rsp.status() & STATUS_SIG0, 0);
    rsp.write_reg(0x0404_0010, (1 << 9) | (1 << 10), &mut []); // both: no change
    assert_ne!(rsp.status() & STATUS_SIG0, 0);
    rsp.write_reg(0x0404_0010, 1 << 9, &mut []);
    assert_eq!(rsp.status() & STATUS_SIG0, 0);
    // sig7 = bit 14
    rsp.write_reg(0x0404_0010, 1 << 24, &mut []);
    assert_eq!(rsp.status() & (1 << 14), 1 << 14);
}

#[test]
fn semaphore() {
    let mut rsp = Rsp::new();
    assert_eq!(rsp.read_reg(0x0404_001C), 0);
    assert_eq!(rsp.read_reg(0x0404_001C), 1);
    rsp.write_reg(0x0404_001C, 0, &mut []);
    assert_eq!(rsp.read_reg(0x0404_001C), 0);
}

#[test]
fn dma_read_with_rows_and_skip() {
    let mut rsp = Rsp::new();
    let mut rdram: Vec<u8> = (0..0x400).map(|i| i as u8).collect();
    rsp.write_reg(0x0404_0000, 0x0103, &mut rdram); // low 3 bits ignored -> 0x100
    rsp.write_reg(0x0404_0004, 0x0021, &mut rdram); // -> 0x20
    // 3 rows (count 2) of 16 bytes (length-1 = 15 -> rounds to 16), skip 8
    let len = (8 << 20) | (2 << 12) | 15;
    rsp.write_reg(0x0404_0008, len, &mut rdram);
    assert_ne!(rsp.status() & STATUS_DMA_BUSY, 0);
    rsp.finish_dma(&mut rdram);
    assert_eq!(rsp.status() & STATUS_DMA_BUSY, 0);
    // Row 0: RDRAM 0x20..0x30 ; row 1: 0x38..0x48 ; row 2: 0x50..0x60
    assert_eq!(rsp.read_mem8(0x100), 0x20);
    assert_eq!(rsp.read_mem8(0x10F), 0x2F);
    assert_eq!(rsp.read_mem8(0x110), 0x38);
    assert_eq!(rsp.read_mem8(0x120), 0x50);
    assert_eq!(rsp.read_mem8(0x12F), 0x5F);
    // Afterwards: addresses point past the end, length reads 0xFF8 with count 0.
    assert_eq!(rsp.read_reg(0x0404_0000), 0x130);
    assert_eq!(rsp.read_reg(0x0404_0004), 0x60); // no skip after the last row
    assert_eq!(rsp.read_reg(0x0404_0008), (8 << 20) | 0xFF8);
    assert_eq!(rsp.read_reg(0x0404_000C), (8 << 20) | 0xFF8);
}

#[test]
fn dma_write_wraps_inside_imem() {
    let mut rsp = Rsp::new();
    let mut rdram = vec![0u8; 0x100];
    rsp.write_mem(0x1FF8, 0xAABB_CCDD);
    rsp.write_mem(0x1000, 0x1122_3344);
    rsp.write_reg(0x0404_0000, 0x1FF8, &mut rdram);
    rsp.write_reg(0x0404_0004, 0x10, &mut rdram);
    rsp.write_reg(0x0404_000C, 15, &mut rdram); // 16 bytes: 0xFF8..0xFFF then 0x000..0x007 of IMEM
    rsp.finish_dma(&mut rdram);
    assert_eq!(&rdram[0x10..0x14], &[0xAA, 0xBB, 0xCC, 0xDD]);
    assert_eq!(&rdram[0x18..0x1C], &[0x11, 0x22, 0x33, 0x44]);
    assert_eq!(rsp.read_reg(0x0404_0000), 0x1008);
}

#[test]
fn dma_double_buffering_and_timing() {
    let mut rsp = Rsp::new();
    let mut rdram = vec![7u8; 0x1000];
    rsp.write_reg(0x0404_0000, 0, &mut rdram);
    rsp.write_reg(0x0404_0004, 0, &mut rdram);
    rsp.write_reg(0x0404_0008, 0xFF, &mut rdram); // 256 bytes
    rsp.write_reg(0x0404_0000, 0x200, &mut rdram);
    rsp.write_reg(0x0404_0008, 0xFF, &mut rdram); // queued behind the first
    assert_eq!(rsp.status() & (STATUS_DMA_BUSY | STATUS_DMA_FULL), STATUS_DMA_BUSY | STATUS_DMA_FULL);
    // The pending address doesn't show until its transfer starts.
    assert_eq!(rsp.read_reg(0x0404_0000), 0);
    // A third one while full is ignored.
    rsp.write_reg(0x0404_0000, 0x400, &mut rdram);
    rsp.write_reg(0x0404_0008, 0xFF, &mut rdram);
    // 256 bytes = 32 words = 48 cycles + 8 setup: not done after 40 cycles.
    rsp.step(40, &mut rdram);
    assert_ne!(rsp.status() & STATUS_DMA_FULL, 0);
    rsp.step(20, &mut rdram);
    assert_eq!(rsp.status() & STATUS_DMA_FULL, 0);
    assert_ne!(rsp.status() & STATUS_DMA_BUSY, 0);
    rsp.step(100, &mut rdram);
    assert_eq!(rsp.status() & STATUS_DMA_BUSY, 0);
    assert_eq!(rsp.read_mem8(0x2FF), 7);
    assert_eq!(rsp.read_mem8(0x400), 0);
}

#[test]
fn rsp_can_drive_dma_and_semaphore_through_cop0() {
    let mut rsp = Rsp::new();
    let mut rdram = vec![0u8; 0x100];
    rdram[0x40..0x48].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    // addiu r1,r0,0x80 ; mtc0 r1,c0 (SPADDR) ; addiu r1,r0,0x40 ; mtc0 r1,c1 (RAMADDR)
    // mtc0 r0,c2 (RDLEN = 8 bytes) ; mfc0 r2,c6 (DMA busy) ; mfc0 r3,c7 ; mfc0 r4,c7 ; break
    load_program(&mut rsp, &[
        0x2401_0080, 0x4081_0000, 0x2401_0040, 0x4081_0800, 0x4080_1000,
        0x4002_3000, 0x4003_3800, 0x4004_3800, BREAK,
    ]);
    rsp.run_until_halt(&mut rdram, 10_000);
    rsp.finish_dma(&mut rdram);
    assert_eq!(rsp.gpr[2], 1);
    assert_eq!((rsp.gpr[3], rsp.gpr[4]), (0, 1));
    assert_eq!(rsp.read_mem(0x80), 0x0102_0304);
}

#[test]
fn mtc0_to_dp_registers_reaches_the_rdp() {
    let mut rsp = Rsp::new();
    let mut dp = DpLatch::default();
    // addiu r1,r0,0x123 ; mtc0 r1,c9 (DPC_END) ; mfc0 r2,c9 ; break
    load_program(&mut rsp, &[0x2401_0123, 0x4081_4800, 0x4002_4800, BREAK]);
    let ev = rsp.step_with_dp(100, &mut [], &mut dp);
    assert!(ev.dp_written);
    assert_eq!(dp.regs[1], 0x123);
    assert_eq!(rsp.gpr[2], 0x123);
}

#[test]
fn single_step_halts_after_each_instruction() {
    let mut rsp = Rsp::new();
    rsp.write_reg(0x0404_0010, 1 << 6, &mut []); // SET_SSTEP
    load_program(&mut rsp, &[0x2401_0001, 0x2402_0002, BREAK]);
    rsp.step(100, &mut []);
    assert_eq!((rsp.gpr[1], rsp.gpr[2]), (1, 0));
    rsp.write_reg(0x0404_0010, 1, &mut []);
    rsp.step(100, &mut []);
    assert_eq!(rsp.gpr[2], 2);
}

/// VCL's "less or equal" in a lane where VCH saw different signs and "equal":
/// without VCE it's only set when vs + vt is exactly 0 (no carry out of 16
/// bits); with VCE it's set when there's no carry or the low 16 bits are 0.
/// These match n64-systemtest, whose expected values come from real hardware.
#[test]
fn vcl_less_or_equal() {
    let mut vu = Vu::new();
    // Lanes:        sum = 0      sum = 0x10000   sum = 0xFFFF   sum = 0x10001
    let s: [u16; 8] = [0x0000, 0x8000, 0x7FFF, 0x8001, 0x0000, 0x8000, 0x7FFF, 0x8001];
    let t: [u16; 8] = [0x0000, 0x8000, 0x8000, 0x8000, 0x0000, 0x8000, 0x8000, 0x8000];
    vu.vr[1] = s;
    vu.vr[2] = t;
    vu.vco = 0x00FF; // every lane: signs differ, "equal" (not-equal bits clear)
    vu.vcc = 0;
    vu.vce = 0xF0; // VCE only in lanes 4..7
    // VCL v3, v1, v2 (COP2 vector op, funct 0x24, e = 0)
    vu.execute(0x4A00_0000 | (2 << 16) | (1 << 11) | (3 << 6) | 0x24);
    // Lanes 0-3 (no VCE): only lane 0 (sum exactly 0). Lanes 4-7 (VCE): sum 0,
    // 0x10000 and 0xFFFF are set, 0x10001 isn't.
    assert_eq!(vu.vcc & 0xFF, 0b0111_0001);
    // Where "less or equal", the result is -vt; otherwise vs.
    assert_eq!(vu.vr[3][0], 0);
    assert_eq!(vu.vr[3][1], 0x8000);
    assert_eq!(vu.vr[3][5], 0x8000u16.wrapping_neg());
    assert_eq!(vu.vr[3][7], 0x8001);
    // VCL clears VCO and VCE.
    assert_eq!((vu.vco, vu.vce), (0, 0));
}
