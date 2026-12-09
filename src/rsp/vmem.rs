//! Vector loads and stores: moving data between DMEM and the vector registers.
//!
//! The instruction (LWC2 for loads, SWC2 for stores) has:
//! - `base`: a scalar register holding an address
//! - `vt`: the vector register
//! - `op` (bits 15..11): which kind of load/store
//! - `e` (bits 10..7): the "element", which byte of the vector register to start at
//! - `offset` (bits 6..0): a signed number, multiplied by the access size and added to base
//!
//! DMEM is only 4 KB, so every address wraps around at 0x1000.
//! These have lots of odd corner cases (what happens when the address isn't
//! lined up, or `e` isn't 0); they're all here exactly as the hardware does them.

use super::vu::Vu;

/// Read one DMEM byte (wrapping inside the 4 KB).
fn rd(dmem: &[u8], addr: u32) -> u8 {
    dmem[(addr & 0xFFF) as usize]
}

/// Write one DMEM byte (wrapping inside the 4 KB).
fn wr(dmem: &mut [u8], addr: u32, value: u8) {
    dmem[(addr & 0xFFF) as usize] = value;
}

/// Split a vector load/store instruction into its parts and work out the address.
/// Returns (op, vt, e, address).
fn decode(instr: u32, base_value: u32) -> (u32, usize, usize, u32) {
    let op = (instr >> 11) & 31;
    let vt = ((instr >> 16) & 31) as usize;
    let e = ((instr >> 7) & 15) as usize;
    // The offset is 7 bits, signed: sign-extend it by shifting up and back down.
    let offset = (((instr & 0x7F) << 25) as i32) >> 25;
    // How much the offset is multiplied by depends on the access size.
    let scale = match op {
        0 => 1,          // byte
        1 => 2,          // short
        2 => 4,          // long (32 bits)
        3 => 8,          // double (64 bits)
        6 | 7 => 8,      // packed (8 bytes)
        _ => 16,         // quad (16 bytes) and the rest
    };
    let addr = base_value.wrapping_add((offset * scale) as u32);
    (op, vt, e, addr)
}

/// LWC2: a vector load.
pub fn load(vu: &mut Vu, dmem: &[u8], instr: u32, base_value: u32) {
    let (op, vt, e, addr) = decode(instr, base_value);
    match op {
        // LBV / LSV / LLV / LDV: copy 1/2/4/8 bytes into the register starting at
        // byte `e`. Bytes that would go past the end of the register are dropped.
        0..=3 => {
            let size = 1usize << op;
            for i in 0..size {
                if e + i > 15 {
                    break;
                }
                vu.set_byte(vt, e + i, rd(dmem, addr.wrapping_add(i as u32)));
            }
        }
        // LQV: bytes from `addr` up to the next 16-byte boundary, into the
        // register starting at byte `e` (the "left" part of a 16-byte block).
        4 => {
            let end = (addr & !15).wrapping_add(16);
            let count = end.wrapping_sub(addr) as usize;
            for i in 0..count {
                if e + i > 15 {
                    break;
                }
                vu.set_byte(vt, e + i, rd(dmem, addr.wrapping_add(i as u32)));
            }
        }
        // LRV: the bytes from the 16-byte boundary below `addr` up to `addr`
        // (the "right" part), lined up against the right end of the register.
        5 => {
            let start = addr & !15;
            let count = (addr & 15) as usize;
            for k in 0..count {
                let b = 16 - count + e + k;
                if b < 16 {
                    vu.set_byte(vt, b, rd(dmem, start.wrapping_add(k as u32)));
                }
            }
        }
        // LPV / LUV / LHV / LFV: 8-bit values, one per lane. They read from a
        // 16-byte window starting at the 8-byte boundary below `addr`, wrapping
        // round inside that window.
        //   LPV: byte goes in the top 8 bits of the lane (bits 15..8)
        //   LUV: byte goes in bits 14..7 (so it's always positive)
        //   LHV: like LUV but every other byte
        //   LFV: every fourth byte, and only half the register gets written
        6..=8 => {
            let window = addr & !7;
            let start = (addr & 7).wrapping_sub(e as u32);
            let (stride, shift) = match op {
                6 => (1, 8),
                7 => (1, 7),
                _ => (2, 7),
            };
            for i in 0..8u32 {
                let b = rd(dmem, window.wrapping_add(start.wrapping_add(i * stride) & 15));
                vu.vr[vt][i as usize] = (b as u16) << shift;
            }
        }
        9 => {
            let window = addr & !7;
            let start = (addr & 7).wrapping_sub(e as u32);
            // Build a whole temporary register, then copy 8 of its bytes in.
            let mut tmp = [0u16; 8];
            for i in 0..4u32 {
                let a = rd(dmem, window.wrapping_add(start.wrapping_add(i * 4) & 15));
                let b = rd(dmem, window.wrapping_add(start.wrapping_add(i * 4 + 8) & 15));
                tmp[i as usize] = (a as u16) << 7;
                tmp[i as usize + 4] = (b as u16) << 7;
            }
            for b in e..(e + 8).min(16) {
                let v = if b & 1 == 0 { (tmp[b >> 1] >> 8) as u8 } else { tmp[b >> 1] as u8 };
                vu.set_byte(vt, b, v);
            }
        }
        // LWV doesn't exist on the hardware: it does nothing.
        10 => {}
        // LTV: "load transposed". Fills one lane in each of 8 registers: a
        // diagonal across a group of 8 registers. Register i of the group gets
        // lane (i - e/2), from 2 bytes of a 16-byte window that starts at the
        // 8-byte boundary below `addr`. The low 3 bits of the address are
        // ignored, but bit 3 rotates the window by 8 bytes, and an odd `e`
        // shifts it by one byte. (Worked out from real-hardware results.)
        11 => {
            let group = vt & !7;
            let window = addr & !7;
            for i in 0..8usize {
                let lane = (i.wrapping_sub(e >> 1)) & 7;
                let at = (addr & 8) + (2 * i + (e & 1)) as u32;
                let hi = rd(dmem, window.wrapping_add(at & 15));
                let lo = rd(dmem, window.wrapping_add((at + 1) & 15));
                vu.vr[group + i][lane] = ((hi as u16) << 8) | lo as u16;
            }
        }
        // Other numbers do nothing.
        _ => {}
    }
}

/// SWC2: a vector store.
pub fn store(vu: &Vu, dmem: &mut [u8], instr: u32, base_value: u32) {
    let (op, vt, e, addr) = decode(instr, base_value);
    match op {
        // SBV / SSV / SLV / SDV: always store the full 1/2/4/8 bytes, taking
        // register bytes from `e`, wrapping round inside the register.
        0..=3 => {
            let size = 1u32 << op;
            for i in 0..size {
                wr(dmem, addr.wrapping_add(i), vu.byte(vt, (e + i as usize) & 15));
            }
        }
        // SQV: store up to the next 16-byte boundary.
        4 => {
            let end = (addr & !15).wrapping_add(16);
            let count = end.wrapping_sub(addr) as usize;
            for i in 0..count {
                wr(dmem, addr.wrapping_add(i as u32), vu.byte(vt, (e + i) & 15));
            }
        }
        // SRV: store from the 16-byte boundary below `addr` up to `addr`.
        5 => {
            let start = addr & !15;
            let count = (addr & 15) as usize;
            for k in 0..count {
                let b = (16 - count + e + k) & 15;
                wr(dmem, start.wrapping_add(k as u32), vu.byte(vt, b));
            }
        }
        // SPV / SUV: 8 lanes -> 8 bytes. SPV takes bits 15..8 of each lane, SUV
        // bits 14..7. With `e` = 8..15 the two swap their behaviour (the hardware
        // walks the lanes as "lane, then lane again with the other shift").
        6 | 7 => {
            for i in 0..8usize {
                let j = (e + i) & 15;
                let lane = vu.vr[vt][j & 7];
                let top = (j < 8) == (op == 6);
                let v = if top { lane >> 8 } else { lane >> 7 };
                wr(dmem, addr.wrapping_add(i as u32), v as u8);
            }
        }
        // SHV: bits 14..7 of each lane, into every other byte of a 16-byte window.
        8 => {
            let window = addr & !7;
            let start = addr & 7;
            for i in 0..8usize {
                let b = (e + i * 2) & 15;
                let v = (vu.byte(vt, b) << 1) | (vu.byte(vt, (b + 1) & 15) >> 7);
                wr(dmem, window.wrapping_add(start.wrapping_add((i * 2) as u32) & 15), v);
            }
        }
        // SFV: 4 lanes -> every fourth byte. Which 4 lanes depends on `e`, and
        // most values of `e` store zeros (this is how the chip really behaves).
        9 => {
            let window = addr & !7;
            let start = addr & 7;
            let lanes: Option<[usize; 4]> = match e {
                0 | 15 => Some([0, 1, 2, 3]),
                1 => Some([6, 7, 4, 5]),
                4 => Some([1, 2, 3, 0]),
                5 => Some([7, 4, 5, 6]),
                8 => Some([4, 5, 6, 7]),
                11 => Some([3, 0, 1, 2]),
                12 => Some([5, 6, 7, 4]),
                _ => None,
            };
            for i in 0..4usize {
                let v = match lanes {
                    Some(l) => (vu.vr[vt][l[i]] >> 7) as u8,
                    None => 0,
                };
                wr(dmem, window.wrapping_add(start.wrapping_add((i * 4) as u32) & 15), v);
            }
        }
        // SWV: store the whole register "rotated" by `e` into a 16-byte window.
        10 => {
            let window = addr & !7;
            let start = addr & 7;
            for k in 0..16usize {
                wr(dmem, window.wrapping_add(start.wrapping_add(k as u32) & 15), vu.byte(vt, (e + k) & 15));
            }
        }
        // STV: "store transposed": one lane from each of 8 registers (a diagonal).
        11 => {
            let group = vt & !7;
            let window = addr & !7;
            let start = addr & 7;
            for i in 0..8usize {
                let reg = group + ((e >> 1) + i) % 8;
                let lane = vu.vr[reg][i];
                let at = start.wrapping_add((i * 2) as u32);
                wr(dmem, window.wrapping_add(at & 15), (lane >> 8) as u8);
                wr(dmem, window.wrapping_add(at.wrapping_add(1) & 15), lane as u8);
            }
        }
        _ => {}
    }
}
