//! Our own floating point math, done with whole numbers.
//!
//! Why not just use the PC's floats? Because the N64's FPU has rules the PC
//! doesn't: four rounding modes chosen by the game, "sticky" flags for every
//! inexact/overflow/underflow, and VR4300 quirks (it refuses to work with tiny
//! "denormal" numbers and certain NaNs, and asks software to handle them instead).
//! Doing the math exactly with integers lets us get every bit right.
//!
//! A float is: sign, exponent, mantissa. Its value = 1.mantissa * 2^(exponent - bias).
//! We "unpack" a float into a whole number `m` and a power of two `e` (value = m * 2^e),
//! do the math exactly (128-bit integers are big enough), then "round and pack" it back.

/// The FPU's flag bits, in the same order as FCSR's Cause field.
pub const INEXACT: u32 = 1 << 0;
pub const UNDERFLOW: u32 = 1 << 1;
pub const OVERFLOW: u32 = 1 << 2;
pub const DIVZERO: u32 = 1 << 3;
pub const INVALID: u32 = 1 << 4;
/// "Unimplemented operation": the VR4300 gives up and asks software to do it.
pub const UNIMPL: u32 = 1 << 5;

/// The rounding modes (FCSR bits 0-1).
pub const RN: u32 = 0; // to nearest (ties to even)
pub const RZ: u32 = 1; // toward zero
pub const RP: u32 = 2; // toward +infinity
pub const RM: u32 = 3; // toward -infinity

/// A float format: single (32-bit) or double (64-bit).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fmt {
    pub exp_bits: u32,
    pub man_bits: u32,
}

pub const SINGLE: Fmt = Fmt { exp_bits: 8, man_bits: 23 };
pub const DOUBLE: Fmt = Fmt { exp_bits: 11, man_bits: 52 };

/// How the FPU is set up for this instruction.
#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub rm: u32,
    /// May tiny results be flushed to zero? (FCSR.FS set, and underflow and
    /// inexact exceptions both disabled.) If not, tiny results are "unimplemented".
    pub flush: bool,
}

/// What kind of number a float is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Zero,
    Normal,
    Denormal,
    Inf,
    /// NaN with the top mantissa bit set (n64brew calls this the quiet NaN).
    QNan,
    /// NaN with the top mantissa bit clear.
    SNan,
}

impl Fmt {
    #[inline]
    pub fn bias(self) -> i32 {
        (1 << (self.exp_bits - 1)) - 1
    }
    #[inline]
    pub fn sign_bit(self) -> u64 {
        1 << (self.exp_bits + self.man_bits)
    }
    #[inline]
    fn exp_max(self) -> u64 {
        (1 << self.exp_bits) - 1
    }
    #[inline]
    fn man_mask(self) -> u64 {
        (1 << self.man_bits) - 1
    }
    #[inline]
    pub fn sign(self, x: u64) -> bool {
        x & self.sign_bit() != 0
    }
    #[inline]
    fn exp(self, x: u64) -> u64 {
        (x >> self.man_bits) & self.exp_max()
    }
    pub fn class(self, x: u64) -> Class {
        let e = self.exp(x);
        let m = x & self.man_mask();
        if e == 0 {
            if m == 0 { Class::Zero } else { Class::Denormal }
        } else if e == self.exp_max() {
            if m == 0 {
                Class::Inf
            } else if m >> (self.man_bits - 1) != 0 {
                Class::QNan
            } else {
                Class::SNan
            }
        } else {
            Class::Normal
        }
    }
    /// The NaN the VR4300 makes when an operation is invalid.
    pub fn default_nan(self) -> u64 {
        if self == SINGLE { 0x7FBF_FFFF } else { 0x7FF7_FFFF_FFFF_FFFF }
    }
    pub fn inf(self, sign: bool) -> u64 {
        (self.exp_max() << self.man_bits) | if sign { self.sign_bit() } else { 0 }
    }
    pub fn zero(self, sign: bool) -> u64 {
        if sign { self.sign_bit() } else { 0 }
    }
    /// The largest finite number.
    fn max_finite(self, sign: bool) -> u64 {
        ((self.exp_max() - 1) << self.man_bits) | self.man_mask() | if sign { self.sign_bit() } else { 0 }
    }
    /// The smallest normal number (1.0 * 2^(1-bias)).
    fn min_normal(self, sign: bool) -> u64 {
        (1 << self.man_bits) | if sign { self.sign_bit() } else { 0 }
    }
    /// A normal number as (sign, m, e) with value = m * 2^e.
    #[inline]
    fn unpack(self, x: u64) -> (bool, u128, i32) {
        let m = (x & self.man_mask()) | (1 << self.man_bits);
        let e = self.exp(x) as i32 - self.bias() - self.man_bits as i32;
        (self.sign(x), m as u128, e)
    }
}

/// The result of an operation: the bits and the flags it raised.
pub type Out = (u64, u32);

/// Round the exact value (-1)^sign * (m + a bit more if `sticky`) * 2^e into the format.
pub fn round_pack(f: Fmt, sign: bool, mut m: u128, mut e: i32, mut sticky: bool, c: Ctx) -> Out {
    if m == 0 {
        // Only possible for exact zeros; callers handle those, but be safe.
        return (f.zero(sign), 0);
    }
    let p = f.man_bits + 1; // precision: how many bits the mantissa holds (with the hidden 1)
    let len = 128 - m.leading_zeros();
    let mut half = false;
    if len > p {
        let sh = len - p;
        let rem = m & ((1u128 << sh) - 1);
        half = (rem >> (sh - 1)) & 1 == 1;
        sticky |= rem & ((1u128 << (sh - 1)) - 1) != 0;
        m >>= sh;
        e += sh as i32;
    } else {
        m <<= p - len;
        e -= (p - len) as i32;
    }
    let inexact = half || sticky;
    let up = match c.rm {
        RN => half && (sticky || m & 1 == 1),
        RZ => false,
        RP => inexact && !sign,
        _ => inexact && sign,
    };
    if up {
        m += 1;
        if m >> p != 0 {
            m >>= 1;
            e += 1;
        }
    }
    // Exponent of the leading 1 bit.
    let big_e = e + p as i32 - 1;
    let bias = f.bias();
    if big_e > bias {
        // Too big: overflow. Depending on rounding it becomes infinity or the biggest number.
        let to_inf = match c.rm {
            RN => true,
            RZ => false,
            RP => !sign,
            _ => sign,
        };
        let v = if to_inf { f.inf(sign) } else { f.max_finite(sign) };
        return (v, OVERFLOW | INEXACT);
    }
    if big_e < 1 - bias {
        // Too small for a normal number. The VR4300 won't make denormals:
        // it either flushes (if allowed) or gives up.
        if !c.flush {
            return (0, UNIMPL);
        }
        let v = match c.rm {
            RP if !sign => f.min_normal(false),
            RM if sign => f.min_normal(true),
            _ => f.zero(sign),
        };
        return (v, UNDERFLOW | INEXACT);
    }
    let bits = (((big_e + bias) as u64) << f.man_bits) | (m as u64 & f.man_mask()) | if sign { f.sign_bit() } else { 0 };
    (bits, if inexact { INEXACT } else { 0 })
}

/// Check the inputs of a calculating instruction. Returns Some(result) if the
/// answer is already decided (unimplemented, or NaN in -> invalid).
fn check_inputs(f: Fmt, xs: &[u64]) -> Option<Out> {
    for &x in xs {
        match f.class(x) {
            Class::Denormal | Class::SNan => return Some((0, UNIMPL)),
            _ => {}
        }
    }
    for &x in xs {
        if f.class(x) == Class::QNan {
            return Some((f.default_nan(), INVALID));
        }
    }
    None
}

pub fn add(f: Fmt, a: u64, b: u64, c: Ctx) -> Out {
    if let Some(r) = check_inputs(f, &[a, b]) {
        return r;
    }
    let (ca, cb) = (f.class(a), f.class(b));
    let (sa, sb) = (f.sign(a), f.sign(b));
    if ca == Class::Inf || cb == Class::Inf {
        if ca == Class::Inf && cb == Class::Inf && sa != sb {
            return (f.default_nan(), INVALID); // inf - inf
        }
        return (if ca == Class::Inf { a } else { b }, 0);
    }
    if ca == Class::Zero && cb == Class::Zero {
        let sign = if sa == sb { sa } else { c.rm == RM };
        return (f.zero(sign), 0);
    }
    if ca == Class::Zero {
        return (b, 0);
    }
    if cb == Class::Zero {
        return (a, 0);
    }
    let (mut sa, mut ma, mut ea) = f.unpack(a);
    let (mut sb, mut mb, mut eb) = f.unpack(b);
    if ea < eb {
        std::mem::swap(&mut sa, &mut sb);
        std::mem::swap(&mut ma, &mut mb);
        std::mem::swap(&mut ea, &mut eb);
    }
    let diff = (ea - eb) as u32;
    if diff > 70 {
        // b is far too small to matter except as a "little bit more/less".
        let big = ma << 3;
        if sa == sb {
            return round_pack(f, sa, big, ea - 3, true, c);
        }
        return round_pack(f, sa, big - 1, ea - 3, true, c);
    }
    let va = (ma << diff) as i128;
    let vb = mb as i128;
    let sum = if sa { -va } else { va } + if sb { -vb } else { vb };
    if sum == 0 {
        return (f.zero(c.rm == RM), 0);
    }
    round_pack(f, sum < 0, sum.unsigned_abs(), eb, false, c)
}

pub fn sub(f: Fmt, a: u64, b: u64, c: Ctx) -> Out {
    // a - b = a + (-b), but NaN checks must see the original b.
    if let Some(r) = check_inputs(f, &[a, b]) {
        return r;
    }
    add(f, a, b ^ f.sign_bit(), c)
}

pub fn mul(f: Fmt, a: u64, b: u64, c: Ctx) -> Out {
    if let Some(r) = check_inputs(f, &[a, b]) {
        return r;
    }
    let (ca, cb) = (f.class(a), f.class(b));
    let sign = f.sign(a) != f.sign(b);
    if ca == Class::Inf || cb == Class::Inf {
        if ca == Class::Zero || cb == Class::Zero {
            return (f.default_nan(), INVALID); // inf * 0
        }
        return (f.inf(sign), 0);
    }
    if ca == Class::Zero || cb == Class::Zero {
        return (f.zero(sign), 0);
    }
    let (_, ma, ea) = f.unpack(a);
    let (_, mb, eb) = f.unpack(b);
    round_pack(f, sign, ma * mb, ea + eb, false, c)
}

pub fn div(f: Fmt, a: u64, b: u64, c: Ctx) -> Out {
    if let Some(r) = check_inputs(f, &[a, b]) {
        return r;
    }
    let (ca, cb) = (f.class(a), f.class(b));
    let sign = f.sign(a) != f.sign(b);
    match (ca, cb) {
        (Class::Inf, Class::Inf) | (Class::Zero, Class::Zero) => return (f.default_nan(), INVALID),
        (Class::Inf, _) => return (f.inf(sign), 0),
        (_, Class::Inf) => return (f.zero(sign), 0),
        (_, Class::Zero) => return (f.inf(sign), DIVZERO),
        (Class::Zero, _) => return (f.zero(sign), 0),
        _ => {}
    }
    let (_, ma, ea) = f.unpack(a);
    let (_, mb, eb) = f.unpack(b);
    let k = f.man_bits + 4;
    let n = ma << k;
    let q = n / mb;
    let r = n % mb;
    round_pack(f, sign, q, ea - eb - k as i32, r != 0, c)
}

/// Whole-number square root (rounded down).
fn isqrt(n: u128) -> u128 {
    if n == 0 {
        return 0;
    }
    // Start from the float estimate, then fix it up exactly.
    let mut x = (n as f64).sqrt() as u128;
    while x * x > n {
        x -= 1;
    }
    while (x + 1) * (x + 1) <= n {
        x += 1;
    }
    x
}

pub fn sqrt(f: Fmt, a: u64, c: Ctx) -> Out {
    if let Some(r) = check_inputs(f, &[a]) {
        return r;
    }
    match f.class(a) {
        Class::Zero => return (a, 0),
        Class::Inf if !f.sign(a) => return (a, 0),
        _ => {}
    }
    if f.sign(a) {
        return (f.default_nan(), INVALID);
    }
    let (_, mut m, mut e) = f.unpack(a);
    if e & 1 != 0 {
        m <<= 1;
        e -= 1;
    }
    // Make room for plenty of result bits: shift left by an even amount.
    m <<= 72;
    e -= 72;
    let r = isqrt(m);
    round_pack(f, false, r, e / 2, r * r != m, c)
}

/// ABS and NEG: exact, but still follow the NaN/denormal input rules.
pub fn abs(f: Fmt, a: u64) -> Out {
    if let Some(r) = check_inputs(f, &[a]) {
        return r;
    }
    (a & !f.sign_bit(), 0)
}

pub fn neg(f: Fmt, a: u64) -> Out {
    if let Some(r) = check_inputs(f, &[a]) {
        return r;
    }
    (a ^ f.sign_bit(), 0)
}

/// Convert between single and double.
pub fn convert(from: Fmt, to: Fmt, a: u64, c: Ctx) -> Out {
    if let Some((v, fl)) = check_inputs(from, &[a]) {
        return if fl & UNIMPL != 0 { (v, fl) } else { (to.default_nan(), fl) };
    }
    let s = from.sign(a);
    match from.class(a) {
        Class::Zero => (to.zero(s), 0),
        Class::Inf => (to.inf(s), 0),
        _ => {
            let (s, m, e) = from.unpack(a);
            round_pack(to, s, m, e, false, c)
        }
    }
}

/// Convert a whole number to a float.
pub fn from_int(to: Fmt, v: i64, c: Ctx) -> Out {
    if v == 0 {
        return (0, 0);
    }
    round_pack(to, v < 0, v.unsigned_abs() as u128, 0, false, c)
}

/// Convert a float to a whole number with rounding mode `rm`. `limit` is the
/// biggest allowed size: results must satisfy -limit <= x < limit for W
/// (limit = 2^31), or -limit < x < limit for L (limit = 2^53: the VR4300
/// can't convert bigger doubles to longs and gives "unimplemented").
pub fn to_int(f: Fmt, a: u64, rm: u32, long: bool) -> (i64, u32) {
    match f.class(a) {
        Class::Zero => return (0, 0),
        Class::Normal => {}
        _ => return (0, UNIMPL), // NaN, infinity, denormal: all unimplemented
    }
    let (sign, m, e) = f.unpack(a);
    let (mag, inexact) = if e >= 0 {
        if e > 70 {
            return (0, UNIMPL);
        }
        (m << e, false)
    } else {
        let sh = (-e) as u32;
        if sh >= 120 {
            // Tiny: rounds to 0 or 1.
            let up = match rm {
                RP => !sign,
                RM => sign,
                _ => false,
            };
            (up as u128, true)
        } else {
            let q = m >> sh;
            let rem = m & ((1u128 << sh) - 1);
            let half = 1u128 << (sh - 1);
            let inexact = rem != 0;
            let up = match rm {
                RN => rem > half || (rem == half && q & 1 == 1),
                RZ => false,
                RP => inexact && !sign,
                _ => inexact && sign,
            };
            (q + up as u128, inexact)
        }
    };
    let ok = if long {
        mag < (1u128 << 53)
    } else if sign {
        mag <= (1u128 << 31)
    } else {
        mag < (1u128 << 31)
    };
    if !ok {
        return (0, UNIMPL);
    }
    let v = if sign { -(mag as i64) } else { mag as i64 };
    (v, if inexact { INEXACT } else { 0 })
}

/// Compare two floats. `cond` is the low 4 bits of the C.cond instruction.
/// Returns (condition result, flags).
pub fn compare(f: Fmt, a: u64, b: u64, cond: u32) -> (bool, u32) {
    // Compares are the one place where denormals and "signaling" NaNs are fine.
    let (ca, cb) = (f.class(a), f.class(b));
    let nan = |c| matches!(c, Class::QNan | Class::SNan);
    if nan(ca) || nan(cb) {
        // Unordered. Quiet NaNs always raise invalid on the VR4300; the other NaNs
        // only for the "signaling" compares (cond bit 3). (n64brew: COP1 Comparisons)
        let signal = ca == Class::QNan || cb == Class::QNan || cond & 8 != 0;
        return (cond & 1 != 0, if signal { INVALID } else { 0 });
    }
    // Ordered compare of real numbers (+0 == -0).
    let key = |x: u64| -> i128 {
        let mag = (x & !f.sign_bit()) as i128;
        if f.sign(x) { -mag } else { mag }
    };
    let (ka, kb) = (key(a), key(b));
    let r = ((cond & 2 != 0) && ka == kb) || ((cond & 4 != 0) && ka < kb);
    (r, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    const NEAR: Ctx = Ctx { rm: RN, flush: false };

    fn f(x: f32) -> u64 {
        x.to_bits() as u64
    }
    fn d(x: f64) -> u64 {
        x.to_bits()
    }

    #[test]
    fn basic_math_matches_ieee() {
        // For round-to-nearest, normal results must match the PC exactly.
        let vals = [1.0f64, 3.0, 0.1, -7.25, 1e300, 1e-300, 123456.789, -0.5, 2.0f64.powi(60)];
        for &a in &vals {
            for &b in &vals {
                let (r, _) = add(DOUBLE, d(a), d(b), NEAR);
                if (a + b).is_normal() {
                    assert_eq!(r, d(a + b), "{a} + {b}");
                }
                let (r, _) = mul(DOUBLE, d(a), d(b), NEAR);
                if (a * b).is_normal() && (a * b).is_finite() {
                    assert_eq!(r, d(a * b), "{a} * {b}");
                }
                let (r, _) = div(DOUBLE, d(a), d(b), NEAR);
                if (a / b).is_normal() {
                    assert_eq!(r, d(a / b), "{a} / {b}");
                }
                let (r, _) = add(SINGLE, f(a as f32), f(b as f32), NEAR);
                let want = a as f32 + b as f32;
                if want.is_normal() {
                    assert_eq!(r, f(want), "{a} + {b} (single)");
                }
            }
            if a > 0.0 {
                assert_eq!(sqrt(DOUBLE, d(a), NEAR).0, d(a.sqrt()));
                assert_eq!(sqrt(SINGLE, f(a as f32), NEAR).0, f((a as f32).sqrt()));
            }
        }
    }

    #[test]
    fn rounding_modes_to_int() {
        assert_eq!(to_int(DOUBLE, d(4.5), RN, false), (4, INEXACT));
        assert_eq!(to_int(DOUBLE, d(5.5), RN, false), (6, INEXACT));
        assert_eq!(to_int(DOUBLE, d(-4.4), RM, false), (-5, INEXACT));
        assert_eq!(to_int(DOUBLE, d(4.4), RP, false), (5, INEXACT));
        assert_eq!(to_int(DOUBLE, d(2147483648.0), RN, false).1, UNIMPL);
        assert_eq!(to_int(DOUBLE, d(-2147483648.0), RN, false), (-2147483648, 0));
        assert_eq!(to_int(DOUBLE, d(9007199254740992.0), RN, true).1, UNIMPL);
    }

    #[test]
    fn tiny_results_flush_or_trap() {
        let tiny = d(f64::MIN_POSITIVE);
        let half = d(0.5);
        assert_eq!(mul(DOUBLE, tiny, half, NEAR).1, UNIMPL);
        let flush = Ctx { rm: RN, flush: true };
        assert_eq!(mul(DOUBLE, tiny, half, flush), (0, UNDERFLOW | INEXACT));
        let ceil = Ctx { rm: RP, flush: true };
        assert_eq!(mul(DOUBLE, tiny, half, ceil), (d(f64::MIN_POSITIVE), UNDERFLOW | INEXACT));
    }
}
