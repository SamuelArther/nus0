//! The RSP's reciprocal and reciprocal-square-root helper.
//!
//! The vector unit has no divide instruction. Instead it has VRCP ("reciprocal",
//! 1/x) and VRSQ ("reciprocal square root", 1/sqrt(x)). Inside the chip there's a
//! little ROM with two tables of 512 entries each, and the answer is built from
//! one table entry plus some shifting.
//!
//! We don't copy the tables from anywhere: we compute them from the formula
//! that describes them, and a test checks a few known entries.
//!
//! How to read a table entry: every entry is the part *after the point* of a
//! number between 1.0 and 2.0, in 16 bits. The hidden "1." in front is added
//! back when the entry is used (that's the `0x10000 |` you'll see below).

use std::sync::OnceLock;

/// The two tables, built once the first time anybody asks for them.
struct Tables {
    rcp: [u16; 512],
    rsq: [u16; 512],
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut rcp = [0u16; 512];
        let mut rsq = [0u16; 512];
        for i in 0..512u64 {
            // Reciprocal: entry i stands for the input 1 + i/512 (somewhere in 1.0..2.0).
            // 2 / (1 + i/512) is between 1.0 and 2.0, and we keep the part after
            // the point, rounded the way the chip rounds it.
            let v = (((1u64 << 34) / (i + 512)) + 1) >> 8;
            rcp[i as usize] = (v - 0x10000).min(0xFFFF) as u16;

            // Reciprocal square root: the first 256 entries stand for inputs
            // 1.0..2.0 and the next 256 for inputs 2.0..4.0 (that's how odd
            // powers of two get handled). `x` is the input times 256.
            let x = if i < 256 { 256 + i } else { 2 * i };
            // 2^21 / sqrt(x) is (2 / sqrt(input)) in 16-bit fixed point; rounded down.
            let v = ((1u64 << 42) / x).isqrt();
            rsq[i as usize] = (v - 0x10000).min(0xFFFF) as u16;
        }
        Tables { rcp, rsq }
    })
}

/// Entry `i` of the reciprocal table (for tests and the curious).
pub fn rcp_rom(i: usize) -> u16 {
    tables().rcp[i & 511]
}

/// Entry `i` of the reciprocal-square-root table.
pub fn rsq_rom(i: usize) -> u16 {
    tables().rsq[i & 511]
}

/// Work out 1/x (or 1/sqrt(x) when `sqrt` is true) the way the RSP does.
///
/// `input` is a signed 32-bit number. The answer is 32 bits in fixed point:
/// for an input of 1 it is about 0x7FFF_FFFF ("almost 1.0" with 31 bits after the point).
pub fn reciprocal(input: i32, sqrt: bool) -> u32 {
    // Zero has no reciprocal: the chip answers with the biggest positive number.
    if input == 0 {
        return 0x7FFF_FFFF;
    }
    // -32768 is a special case the chip handles on its own.
    if input == -32768 {
        return 0xFFFF_0000;
    }
    // Work with the size of the number (its "absolute value"). For negative numbers
    // the chip flips all the bits; for most of them it then adds 1 (the normal way
    // to negate), but for really big negative numbers (below -32768) it doesn't.
    let negative = input < 0;
    let mut x = input as u32;
    if negative {
        x = !x;
        if input > -32768 {
            x = x.wrapping_add(1);
        }
    }
    // `shift` = how many zero bits are on the left of the number. Pushing the
    // number left by that much puts its top 1 bit at bit 31.
    let shift = x.leading_zeros();
    let normalized = (x as u64) << shift;
    let result = if sqrt {
        // The 8 bits right under the top 1 bit pick the entry; whether the number
        // has an odd or even number of bits picks which half of the table.
        let half = if shift & 1 == 0 { 256 } else { 0 };
        let index = (((normalized >> 23) & 0xFF) as usize) | half;
        let value = (0x10000u64 | rsq_rom(index) as u64) << 14;
        (value >> ((31 - shift) >> 1)) as u32
    } else {
        // The 9 bits right under the top 1 bit pick the entry.
        let index = ((normalized >> 22) & 0x1FF) as usize;
        let value = (0x10000u64 | rcp_rom(index) as u64) << 14;
        (value >> (31 - shift)) as u32
    };
    // A negative input gives a negative answer (flipping all the bits).
    if negative { !result } else { result }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_spot_checks() {
        // A few entries everyone agrees on: the first, some middle ones, the last.
        assert_eq!(rcp_rom(0), 0xFFFF);
        assert_eq!(rcp_rom(1), 0xFF00);
        assert_eq!(rcp_rom(2), 0xFE01);
        assert_eq!(rcp_rom(256), 0x5555); // 2/1.5 - 1 = 0.3333
        assert_eq!(rcp_rom(511), 0x0040);
        assert_eq!(rsq_rom(0), 0xFFFF);
        assert_eq!(rsq_rom(256), 0x6A09); // 2/sqrt(2) - 1 = 0.41421
        assert_eq!(rsq_rom(511), 0x0040);
    }

    #[test]
    fn reciprocal_basics() {
        assert_eq!(reciprocal(0, false), 0x7FFF_FFFF);
        assert_eq!(reciprocal(1, false), 0x7FFF_C000);
        assert_eq!(reciprocal(2, false), 0x3FFF_E000);
        assert_eq!(reciprocal(-1, false), !0x7FFF_C000);
        assert_eq!(reciprocal(4, true), 0x3FFF_E000);
    }
}
