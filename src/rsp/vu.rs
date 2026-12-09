//! The RSP's vector unit ("VU", also called COP2): the part that does 8 sums at once.
//!
//! - 32 vector registers (v0..v31). Each one is 128 bits = 8 "lanes" of 16 bits.
//!   Lane 0 is the left-most (it's stored first in memory: the N64 is big-endian).
//! - An accumulator: 8 lanes of 48 bits each. Multiply instructions add into it,
//!   so you can build up a big sum without losing precision. People talk about
//!   its three 16-bit slices: ACC_HI (bits 47..32), ACC_MD (31..16), ACC_LO (15..0).
//! - Three flag registers:
//!   - VCO ("carry out"): low 8 bits = a carry per lane, high 8 bits = "not equal" per lane
//!   - VCC ("compare code"): low 8 bits = a compare result per lane, high 8 bits = a clip result
//!   - VCE ("compare extension"): 8 bits, used by the clip instructions
//! - DIV_IN / DIV_OUT: two hidden 16-bit registers that let VRCP/VRSQ work on 32 bits.

use super::divrom;

/// Keep only the low 48 bits (the accumulator is 48 bits wide).
const ACC_MASK: u64 = (1 << 48) - 1;

pub struct Vu {
    /// The 32 vector registers, 8 lanes each.
    pub vr: [[u16; 8]; 32],
    /// The accumulator, one 48-bit number per lane (kept in the low 48 bits).
    pub acc: [u64; 8],
    pub vco: u16,
    pub vcc: u16,
    pub vce: u8,
    pub div_in: u16,
    pub div_out: u16,
    /// Did a VRCPH/VRSQH just load DIV_IN? (Then the next VRCPL/VRSQL uses it.)
    pub div_in_loaded: bool,
}

impl Default for Vu {
    fn default() -> Self {
        Self::new()
    }
}

/// Which lane of vt each lane sees, for each element field (see `Vu::broadcast`).
const BROADCAST: [[u8; 8]; 16] = {
    let mut t = [[0u8; 8]; 16];
    let mut e = 0;
    while e < 16 {
        let mut i = 0;
        while i < 8 {
            t[e][i] = match e {
                0 | 1 => i,
                2 | 3 => (i & !1) | (e & 1),
                4..=7 => (i & !3) | (e & 3),
                _ => e & 7,
            } as u8;
            i += 1;
        }
        e += 1;
    }
    t
};

/// Turn a 48-bit accumulator lane into a normal signed number.
fn acc_signed(a: u64) -> i64 {
    ((a << 16) as i64) >> 16
}

/// "Signed clamp": squash a number into the signed 16-bit range -32768..32767.
fn clamp_s16(v: i64) -> u16 {
    v.clamp(-32768, 32767) as i16 as u16
}

impl Vu {
    pub fn new() -> Vu {
        Vu {
            vr: [[0; 8]; 32],
            acc: [0; 8],
            vco: 0,
            vcc: 0,
            vce: 0,
            div_in: 0,
            div_out: 0,
            div_in_loaded: false,
        }
    }

    // ---- Looking at a register byte by byte ----
    // Byte 0 is the top half of lane 0, byte 1 the bottom half of lane 0, and so on.

    pub fn byte(&self, reg: usize, b: usize) -> u8 {
        let lane = self.vr[reg][(b >> 1) & 7];
        if b & 1 == 0 { (lane >> 8) as u8 } else { lane as u8 }
    }

    pub fn set_byte(&mut self, reg: usize, b: usize, value: u8) {
        let lane = &mut self.vr[reg][(b >> 1) & 7];
        if b & 1 == 0 {
            *lane = (*lane & 0x00FF) | ((value as u16) << 8);
        } else {
            *lane = (*lane & 0xFF00) | value as u16;
        }
    }

    // ---- Accumulator slices ----

    fn acc_hi(&self, i: usize) -> u16 {
        (self.acc[i] >> 32) as u16
    }
    fn acc_md(&self, i: usize) -> u16 {
        (self.acc[i] >> 16) as u16
    }
    fn acc_lo(&self, i: usize) -> u16 {
        self.acc[i] as u16
    }
    /// Replace just ACC_LO of a lane (lots of instructions do this).
    fn set_acc_lo(&mut self, i: usize, v: u16) {
        self.acc[i] = (self.acc[i] & !0xFFFF) | v as u64;
    }

    /// The "element" field picks which lanes of vt each lane sees ("broadcast").
    ///  e = 0,1  : normal, lane i sees lane i
    ///  e = 2,3  : pairs   (0,0,2,2,4,4,6,6) or (1,1,3,3,5,5,7,7)
    ///  e = 4..7 : quads   (0,0,0,0,4,4,4,4) ... (3,3,3,3,7,7,7,7)
    ///  e = 8..15: every lane sees lane e-8
    #[inline]
    pub fn broadcast(&self, vt: usize, e: u32) -> [u16; 8] {
        let src = &self.vr[vt];
        let lanes = &BROADCAST[(e & 15) as usize];
        std::array::from_fn(|i| src[lanes[i] as usize])
    }

    /// Carry out one vector computation instruction (COP2 with bit 25 set).
    pub fn execute(&mut self, instr: u32) {
        let funct = instr & 0x3F;
        let vd = ((instr >> 6) & 31) as usize;
        let vs = ((instr >> 11) & 31) as usize;
        let vt = ((instr >> 16) & 31) as usize;
        let e = (instr >> 21) & 15;
        let s = self.vr[vs];
        let t = self.broadcast(vt, e);
        let mut d = [0u16; 8];

        match funct {
            // ---------------- Multiplies ----------------
            // VMULF / VMULU: signed fractions times signed fractions, doubled, rounded.
            0x00 | 0x01 => {
                for i in 0..8 {
                    let prod = (s[i] as i16 as i64) * (t[i] as i16 as i64) * 2 + 0x8000;
                    self.acc[i] = prod as u64 & ACC_MASK;
                    d[i] = if funct == 0 { self.clamp_signed(i) } else { self.clamp_unsigned(i) };
                }
            }
            // VRNDP / VRNDN: "round" - add vt (shifted up 16 if vs is odd) when the
            // accumulator is positive (VRNDP) or negative (VRNDN).
            0x02 | 0x0A => {
                for i in 0..8 {
                    let mut value = t[i] as i16 as i64;
                    if vs & 1 != 0 {
                        value <<= 16;
                    }
                    let a = acc_signed(self.acc[i]);
                    let add = if funct == 0x02 { a >= 0 } else { a < 0 };
                    if add {
                        self.acc[i] = (a + value) as u64 & ACC_MASK;
                    }
                    d[i] = self.clamp_signed(i);
                }
            }
            // VMULQ: an integer multiply for MPEG video; negative answers get 31
            // added (so the later shift rounds toward zero).
            0x03 => {
                for i in 0..8 {
                    let mut prod = (s[i] as i16 as i64) * (t[i] as i16 as i64);
                    if prod < 0 {
                        prod += 31;
                    }
                    self.acc[i] = (prod << 16) as u64 & ACC_MASK;
                    d[i] = self.clamp_q(i);
                }
            }
            // VMACQ: no multiply at all! It nudges ACC_HI:MD so bit 5 ends up set
            // ("oddification" for MPEG), then gives the same output as VMULQ.
            0x0B => {
                for i in 0..8 {
                    let mut v = acc_signed(self.acc[i]) >> 16;
                    if v & 0x20 == 0 {
                        if v < 0 {
                            v += 32;
                        } else if v >= 32 {
                            v -= 32;
                        }
                    }
                    self.acc[i] = ((v << 16) as u64 & ACC_MASK) | (self.acc[i] & 0xFFFF);
                    d[i] = self.clamp_q(i);
                }
            }
            // VMUDL / VMADL: unsigned * unsigned, keep only the top 16 bits of the product.
            0x04 | 0x0C => {
                for i in 0..8 {
                    let prod = ((s[i] as u64) * (t[i] as u64)) >> 16;
                    self.accumulate(i, prod as i64, funct == 0x04);
                    d[i] = self.clamp_low(i);
                }
            }
            // VMUDM / VMADM: signed vs * unsigned vt.
            0x05 | 0x0D => {
                for i in 0..8 {
                    let prod = (s[i] as i16 as i64) * (t[i] as i64);
                    self.accumulate(i, prod, funct == 0x05);
                    d[i] = self.clamp_signed(i);
                }
            }
            // VMUDN / VMADN: unsigned vs * signed vt.
            0x06 | 0x0E => {
                for i in 0..8 {
                    let prod = (s[i] as i64) * (t[i] as i16 as i64);
                    self.accumulate(i, prod, funct == 0x06);
                    d[i] = self.clamp_low(i);
                }
            }
            // VMUDH / VMADH: signed * signed, the product goes in the top 32 bits.
            0x07 | 0x0F => {
                for i in 0..8 {
                    let prod = (s[i] as i16 as i64) * (t[i] as i16 as i64);
                    self.accumulate(i, prod << 16, funct == 0x07);
                    d[i] = self.clamp_signed(i);
                }
            }
            // VMACF / VMACU: like VMULF / VMULU but adding, and without the rounding.
            0x08 | 0x09 => {
                for i in 0..8 {
                    let prod = (s[i] as i16 as i64) * (t[i] as i16 as i64) * 2;
                    self.accumulate(i, prod, false);
                    d[i] = if funct == 0x08 { self.clamp_signed(i) } else { self.clamp_unsigned(i) };
                }
            }

            // ---------------- Adds and subtracts ----------------
            // VADD: vs + vt + carry; the answer is clamped, ACC_LO gets the wrapped sum.
            0x10 => {
                for i in 0..8 {
                    let carry = ((self.vco >> i) & 1) as i32;
                    let sum = s[i] as i16 as i32 + t[i] as i16 as i32 + carry;
                    self.set_acc_lo(i, sum as u16);
                    d[i] = clamp_s16(sum as i64);
                }
                self.vco = 0;
            }
            // VSUB: vs - vt - carry.
            0x11 => {
                for i in 0..8 {
                    let carry = ((self.vco >> i) & 1) as i32;
                    let diff = s[i] as i16 as i32 - t[i] as i16 as i32 - carry;
                    self.set_acc_lo(i, diff as u16);
                    d[i] = clamp_s16(diff as i64);
                }
                self.vco = 0;
            }
            // VABS: vt with the sign of vs (zero if vs is zero).
            0x13 => {
                for i in 0..8 {
                    let sv = s[i] as i16;
                    let tv = t[i] as i16;
                    let (acc_value, out) = if sv < 0 {
                        if tv == -32768 {
                            // -(-32768) doesn't fit: ACC_LO wraps, the register clamps.
                            (0x8000u16, 0x7FFFu16)
                        } else {
                            let n = (tv as i32).wrapping_neg() as u16;
                            (n, n)
                        }
                    } else if sv == 0 {
                        (0, 0)
                    } else {
                        (tv as u16, tv as u16)
                    };
                    self.set_acc_lo(i, acc_value);
                    d[i] = out;
                }
            }
            // VADDC: unsigned add; the 17th bit becomes the lane's carry in VCO.
            0x14 => {
                let mut vco = 0u16;
                for i in 0..8 {
                    let sum = s[i] as u32 + t[i] as u32;
                    self.set_acc_lo(i, sum as u16);
                    d[i] = sum as u16;
                    if sum > 0xFFFF {
                        vco |= 1 << i;
                    }
                }
                self.vco = vco;
            }
            // VSUBC: unsigned subtract; borrow -> carry bit, "not equal" -> high VCO bit.
            0x15 => {
                let mut vco = 0u16;
                for i in 0..8 {
                    let diff = s[i] as i32 - t[i] as i32;
                    self.set_acc_lo(i, diff as u16);
                    d[i] = diff as u16;
                    if diff < 0 {
                        vco |= 1 << i;
                    }
                    if diff != 0 {
                        vco |= 1 << (i + 8);
                    }
                }
                self.vco = vco;
            }
            // VSAR: read one slice of the accumulator (e = 8 HI, 9 MD, 10 LO; else zero).
            0x1D => {
                for i in 0..8 {
                    d[i] = match e {
                        8 => self.acc_hi(i),
                        9 => self.acc_md(i),
                        10 => self.acc_lo(i),
                        _ => 0,
                    };
                }
            }

            // ---------------- Compares and selects ----------------
            // VLT / VEQ / VNE / VGE: compare each lane, put the result in VCC, and
            // pick vs (if true) or vt (if false) as the answer.
            0x20..=0x23 => {
                let mut vcc = 0u16;
                for i in 0..8 {
                    let sv = s[i] as i16;
                    let tv = t[i] as i16;
                    let carry = (self.vco >> i) & 1 != 0;
                    let not_equal = (self.vco >> (i + 8)) & 1 != 0;
                    let result = match funct {
                        0x20 => sv < tv || (sv == tv && carry && not_equal),
                        0x21 => sv == tv && !not_equal,
                        0x22 => sv != tv || not_equal,
                        _ => sv > tv || (sv == tv && !(carry && not_equal)),
                    };
                    if result {
                        vcc |= 1 << i;
                    }
                    let pick = if result { s[i] } else { t[i] };
                    self.set_acc_lo(i, pick);
                    d[i] = pick;
                }
                self.vcc = vcc;
                self.vco = 0;
            }
            0x24 => self.vcl(&s, &t, &mut d),
            0x25 => self.vch(&s, &t, &mut d),
            0x26 => self.vcr(&s, &t, &mut d),
            // VMRG: pick vs where the VCC compare bit is set, else vt.
            // (It also clears VCO, which the old documents don't mention.)
            0x27 => {
                for i in 0..8 {
                    let pick = if (self.vcc >> i) & 1 != 0 { s[i] } else { t[i] };
                    self.set_acc_lo(i, pick);
                    d[i] = pick;
                }
                self.vco = 0;
            }

            // ---------------- Logic ----------------
            0x28..=0x2D => {
                for i in 0..8 {
                    let v = match funct {
                        0x28 => s[i] & t[i],
                        0x29 => !(s[i] & t[i]),
                        0x2A => s[i] | t[i],
                        0x2B => !(s[i] | t[i]),
                        0x2C => s[i] ^ t[i],
                        _ => !(s[i] ^ t[i]),
                    };
                    self.set_acc_lo(i, v);
                    d[i] = v;
                }
            }

            // ---------------- Single-lane instructions ----------------
            // These work on one lane: one number in, one number out to vd[de].
            // `de` comes from the vs field. Which lane of vt gets read differs
            // (both rules come from real-hardware results):
            // - VMOV reads lane `de` of vt AFTER the usual `e` broadcast
            //   (so e=0 gives vt[de], e=2 gives vt[de rounded down to even]...).
            // - the divide ops just read lane `e & 7`.
            0x30..=0x36 => {
                let de = vs & 7;
                let input = if funct == 0x33 {
                    self.broadcast(vt, e)[de]
                } else {
                    self.vr[vt][(e & 7) as usize]
                };
                let mut out = self.vr[vd];
                match funct {
                    // VRCP / VRSQ: 16-bit input.
                    0x30 | 0x34 => {
                        let r = divrom::reciprocal(input as i16 as i32, funct == 0x34);
                        out[de] = r as u16;
                        self.div_out = (r >> 16) as u16;
                        self.div_in_loaded = false;
                    }
                    // VRCPL / VRSQL: 32-bit input if a VRCPH/VRSQH loaded the top half.
                    0x31 | 0x35 => {
                        let x = if self.div_in_loaded {
                            ((self.div_in as u32) << 16 | input as u32) as i32
                        } else {
                            input as i16 as i32
                        };
                        let r = divrom::reciprocal(x, funct == 0x35);
                        out[de] = r as u16;
                        self.div_out = (r >> 16) as u16;
                        self.div_in_loaded = false;
                    }
                    // VRCPH / VRSQH: hand out the top half of the last answer, and
                    // remember the top half of the next input.
                    0x32 | 0x36 => {
                        out[de] = self.div_out;
                        self.div_in = input;
                        self.div_in_loaded = true;
                    }
                    // VMOV: just copy the lane.
                    _ => out[de] = input,
                }
                // All of these also load ACC_LO with (broadcast) vt.
                for i in 0..8 {
                    self.set_acc_lo(i, t[i]);
                }
                self.vr[vd] = out;
                return;
            }

            // VNOP and VNULL do nothing at all.
            0x37 | 0x3F => return,

            // Everything else is a "reserved" instruction. On real hardware they all
            // do the same thing: ACC_LO gets vs + vt (wrapping), and vd becomes zero.
            _ => {
                for i in 0..8 {
                    self.set_acc_lo(i, s[i].wrapping_add(t[i]));
                }
            }
        }
        self.vr[vd] = d;
    }

    /// Add (or, when `replace`, set) a product into one accumulator lane.
    fn accumulate(&mut self, i: usize, value: i64, replace: bool) {
        let base = if replace { 0 } else { acc_signed(self.acc[i]) };
        self.acc[i] = (base.wrapping_add(value)) as u64 & ACC_MASK;
    }

    /// Clamp ACC bits 47..16 to signed 16 bits.
    fn clamp_signed(&self, i: usize) -> u16 {
        clamp_s16(acc_signed(self.acc[i]) >> 16)
    }

    /// Clamp ACC bits 47..16 to "unsigned": negative -> 0, too big (over 0x7FFF) -> 0xFFFF.
    fn clamp_unsigned(&self, i: usize) -> u16 {
        let v = acc_signed(self.acc[i]) >> 16;
        if v < 0 {
            0
        } else if v > 0x7FFF {
            0xFFFF
        } else {
            v as u16
        }
    }

    /// The clamp used by VMUDL/VMADL/VMUDN/VMADN: if ACC bits 47..16 fit in a
    /// signed 16-bit number we hand back ACC_LO, otherwise 0 (too negative)
    /// or 0xFFFF (too positive).
    fn clamp_low(&self, i: usize) -> u16 {
        let v = acc_signed(self.acc[i]) >> 16;
        if v < -32768 {
            0
        } else if v > 32767 {
            0xFFFF
        } else {
            self.acc_lo(i)
        }
    }

    /// VMULQ/VMACQ output: ACC bits 47..17 clamped to signed 16 bits, low 4 bits cleared.
    fn clamp_q(&self, i: usize) -> u16 {
        clamp_s16(acc_signed(self.acc[i]) >> 17) & !0xF
    }

    /// VCH ("clip test high"): the first half of a clip test.
    /// For each lane it checks whether vs is outside the range -|vt|..|vt|.
    fn vch(&mut self, s: &[u16; 8], t: &[u16; 8], d: &mut [u16; 8]) {
        let (mut vco, mut vcc, mut vce) = (0u16, 0u16, 0u8);
        for i in 0..8 {
            let sv = s[i] as i16 as i32;
            let tv = t[i] as i16 as i32;
            let sign = (sv ^ tv) < 0; // different signs?
            let (le, ge, ext, equal, out);
            if sign {
                // Different signs: compare vs with -vt by adding.
                let sum = sv + tv;
                le = sum <= 0;
                ge = tv < 0;
                ext = sum == -1;
                equal = sum == 0;
                out = if le { (-tv) as u16 } else { s[i] };
            } else {
                // Same sign: compare vs with vt by subtracting.
                let diff = sv - tv;
                le = tv < 0;
                ge = diff >= 0;
                ext = false;
                equal = diff == 0;
                out = if ge { t[i] } else { s[i] };
            }
            if sign {
                vco |= 1 << i;
            }
            if !equal && !ext {
                vco |= 1 << (i + 8);
            }
            if le {
                vcc |= 1 << i;
            }
            if ge {
                vcc |= 1 << (i + 8);
            }
            if ext {
                vce |= 1 << i;
            }
            self.set_acc_lo(i, out);
            d[i] = out;
        }
        self.vco = vco;
        self.vcc = vcc;
        self.vce = vce;
    }

    /// VCL ("clip test low"): the second half, for the low 16 bits of 32-bit
    /// numbers. It uses the flags VCH left behind; compares here are unsigned.
    fn vcl(&mut self, s: &[u16; 8], t: &[u16; 8], d: &mut [u16; 8]) {
        let mut vcc = self.vcc;
        for i in 0..8 {
            let sign = (self.vco >> i) & 1 != 0;
            let not_equal = (self.vco >> (i + 8)) & 1 != 0;
            let ext = (self.vce >> i) & 1 != 0;
            let sv = s[i] as u32;
            let tv = t[i] as u32;
            let out;
            if sign {
                if !not_equal {
                    // vs + vt as 17 bits. Without VCE the lane is "less or equal"
                    // only if the sum is exactly 0 (no carry); with VCE also when
                    // it's below 0x10000 (no carry) or its low 16 bits are 0.
                    // (Checked against n64-systemtest, which runs on real hardware.)
                    let sum = sv + tv;
                    let carry = sum > 0xFFFF;
                    let zero = sum & 0xFFFF == 0;
                    let le = if ext { zero || !carry } else { zero && !carry };
                    vcc = (vcc & !(1 << i)) | ((le as u16) << i);
                }
                let le = (vcc >> i) & 1 != 0;
                out = if le { (tv as u16).wrapping_neg() } else { s[i] };
            } else {
                if !not_equal {
                    let ge = sv >= tv;
                    vcc = (vcc & !(1 << (i + 8))) | ((ge as u16) << (i + 8));
                }
                let ge = (vcc >> (i + 8)) & 1 != 0;
                out = if ge { t[i] } else { s[i] };
            }
            self.set_acc_lo(i, out);
            d[i] = out;
        }
        self.vcc = vcc;
        self.vco = 0;
        self.vce = 0;
    }

    /// VCR ("clip test, ones' complement"): like VCH, but -vt is just "all bits flipped".
    fn vcr(&mut self, s: &[u16; 8], t: &[u16; 8], d: &mut [u16; 8]) {
        let mut vcc = 0u16;
        for i in 0..8 {
            let sv = s[i] as i16 as i32;
            let tv = t[i] as i16 as i32;
            let sign = (sv ^ tv) < 0;
            let (le, ge, out);
            if sign {
                le = sv + tv + 1 <= 0;
                ge = tv < 0;
                out = if le { !t[i] } else { s[i] };
            } else {
                le = tv < 0;
                ge = sv - tv >= 0;
                out = if ge { t[i] } else { s[i] };
            }
            if le {
                vcc |= 1 << i;
            }
            if ge {
                vcc |= 1 << (i + 8);
            }
            self.set_acc_lo(i, out);
            d[i] = out;
        }
        self.vcc = vcc;
        self.vco = 0;
        self.vce = 0;
    }

    // ---- Moves between the scalar unit and the vector unit ----

    /// MFC2: read 2 bytes of a register starting at byte `e` (wrapping round), sign-extended.
    pub fn mfc2(&self, vs: usize, e: usize) -> u32 {
        let hi = self.byte(vs, e & 15) as u16;
        let lo = self.byte(vs, (e + 1) & 15) as u16;
        ((hi << 8) | lo) as i16 as i32 as u32
    }

    /// MTC2: write 2 bytes starting at byte `e`. At byte 15 only one byte fits.
    pub fn mtc2(&mut self, vs: usize, e: usize, value: u32) {
        let e = e & 15;
        self.set_byte(vs, e, (value >> 8) as u8);
        if e < 15 {
            self.set_byte(vs, e + 1, value as u8);
        }
    }

    /// CFC2: read a flag register (0 = VCO, 1 = VCC, 2 or 3 = VCE), sign-extended.
    pub fn cfc2(&self, reg: usize) -> u32 {
        let v = match reg & 3 {
            0 => self.vco,
            1 => self.vcc,
            _ => self.vce as u16,
        };
        v as i16 as i32 as u32
    }

    /// CTC2: write a flag register.
    pub fn ctc2(&mut self, reg: usize, value: u32) {
        match reg & 3 {
            0 => self.vco = value as u16,
            1 => self.vcc = value as u16,
            _ => self.vce = value as u8,
        }
    }
}

crate::snap!(Vu { vr, acc, vco, vcc, vce, div_in, div_out, div_in_loaded });
