use core::ops::{Add, Neg, Sub};
use core::ops::{AddAssign, Mul};
use zeroize::Zeroize;

const LOW_51_BIT_MASK: u64 = (1_u64 << 51) - 1;

#[inline(always)]
fn ct_mask_u64(choice: u8) -> u64 {
    debug_assert!(choice <= 1);
    u64::from(choice).wrapping_neg()
}

#[inline(always)]
fn ct_eq_bytes(a: &[u8; 32], b: &[u8; 32]) -> u8 {
    let mut diff = 0_u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    ((u16::from(diff).wrapping_sub(1)) >> 8) as u8 & 1
}

#[inline(always)]
fn ct_eq_u16(a: u16, b: u16) -> u8 {
    (((a ^ b).wrapping_sub(1)) >> 15) as u8 & 1
}

/// Portable radix-2^51 element of GF(2^255 - 19) using safe u64 limbs and u128 products.
#[derive(Copy, Clone, Debug)]
pub(super) struct Fe51([u64; 5]);

impl Zeroize for Fe51 {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

/// Edwards `2*d = 2*(-121665/121666) mod p`.
const EDWARDS_D2: Fe51 = Fe51([
    1_859_910_466_990_425,
    932_731_440_258_426,
    1_072_319_116_312_658,
    1_815_898_335_770_999,
    633_789_495_995_903,
]);

/// Nonnegative square root of `-1 mod p`.
const SQRT_M1: Fe51 = Fe51([
    1_718_705_420_411_056,
    234_908_883_556_509,
    2_233_514_472_574_048,
    2_117_202_627_021_982,
    765_476_049_583_133,
]);

/// Curve25519 Montgomery constant `A = 486662`.
const MONTGOMERY_A: Fe51 = Fe51([486_662, 0, 0, 0, 0]);

/// `-486662 mod p`.
const MONTGOMERY_A_NEG: Fe51 = Fe51([
    2_251_799_813_198_567,
    2_251_799_813_685_247,
    2_251_799_813_685_247,
    2_251_799_813_685_247,
    2_251_799_813_685_247,
]);

/// `A^2 = 486662^2 mod p`.
const MONTGOMERY_A_SQ: Fe51 = MONTGOMERY_A.mul_const(&MONTGOMERY_A);

/// `-(A + 2) * A^2 mod p`, used to fuse Elligator2 and birational Edwards decompression.
const NEG_A_PLUS_2_TIMES_A_SQ: Fe51 = MONTGOMERY_A
    .add_const(&Fe51::TWO)
    .mul_const(&MONTGOMERY_A_SQ)
    .neg_const();

/// `1 - sqrt(-1) mod p`, satisfying `(1 - sqrt(-1))^2 = -2 * sqrt(-1) mod p`.
const ONE_MINUS_SQRT_M1: Fe51 = Fe51::ONE.sub_const(&SQRT_M1);

impl Fe51 {
    pub(super) const ZERO: Self = Self([0, 0, 0, 0, 0]);
    pub(super) const ONE: Self = Self([1, 0, 0, 0, 0]);
    const TWO: Self = Self([2, 0, 0, 0, 0]);

    #[inline(always)]
    const fn reduce(mut limbs: [u64; 5]) -> Self {
        let c0 = limbs[0] >> 51;
        let c1 = limbs[1] >> 51;
        let c2 = limbs[2] >> 51;
        let c3 = limbs[3] >> 51;
        let c4 = limbs[4] >> 51;

        limbs[0] &= LOW_51_BIT_MASK;
        limbs[1] &= LOW_51_BIT_MASK;
        limbs[2] &= LOW_51_BIT_MASK;
        limbs[3] &= LOW_51_BIT_MASK;
        limbs[4] &= LOW_51_BIT_MASK;

        limbs[0] += c4 * 19;
        limbs[1] += c0;
        limbs[2] += c1;
        limbs[3] += c2;
        limbs[4] += c3;

        Self(limbs)
    }

    #[inline(always)]
    const fn add_const(&self, rhs: &Self) -> Self {
        Self([
            self.0[0] + rhs.0[0],
            self.0[1] + rhs.0[1],
            self.0[2] + rhs.0[2],
            self.0[3] + rhs.0[3],
            self.0[4] + rhs.0[4],
        ])
    }

    #[inline(always)]
    const fn sub_const(&self, rhs: &Self) -> Self {
        Self::reduce([
            (self.0[0] + 36_028_797_018_963_664) - rhs.0[0],
            (self.0[1] + 36_028_797_018_963_952) - rhs.0[1],
            (self.0[2] + 36_028_797_018_963_952) - rhs.0[2],
            (self.0[3] + 36_028_797_018_963_952) - rhs.0[3],
            (self.0[4] + 36_028_797_018_963_952) - rhs.0[4],
        ])
    }

    #[inline(always)]
    const fn neg_const(&self) -> Self {
        Self::reduce([
            36_028_797_018_963_664 - self.0[0],
            36_028_797_018_963_952 - self.0[1],
            36_028_797_018_963_952 - self.0[2],
            36_028_797_018_963_952 - self.0[3],
            36_028_797_018_963_952 - self.0[4],
        ])
    }

    #[inline(always)]
    const fn mul_const(&self, rhs: &Self) -> Self {
        #[inline(always)]
        const fn m(x: u64, y: u64) -> u128 {
            (x as u128) * (y as u128)
        }

        let a = &self.0;
        let b = &rhs.0;

        debug_assert!(a[0] < (1 << 54) && b[0] < (1 << 54));
        debug_assert!(a[1] < (1 << 54) && b[1] < (1 << 54));
        debug_assert!(a[2] < (1 << 54) && b[2] < (1 << 54));
        debug_assert!(a[3] < (1 << 54) && b[3] < (1 << 54));
        debug_assert!(a[4] < (1 << 54) && b[4] < (1 << 54));

        let b1_19 = b[1] * 19;
        let b2_19 = b[2] * 19;
        let b3_19 = b[3] * 19;
        let b4_19 = b[4] * 19;

        let c0 = m(a[0], b[0]) + m(a[4], b1_19) + m(a[3], b2_19) + m(a[2], b3_19) + m(a[1], b4_19);
        let mut c1 = m(a[1], b[0]) + m(a[0], b[1]) + m(a[4], b2_19) + m(a[3], b3_19) + m(a[2], b4_19);
        let mut c2 = m(a[2], b[0]) + m(a[1], b[1]) + m(a[0], b[2]) + m(a[4], b3_19) + m(a[3], b4_19);
        let mut c3 = m(a[3], b[0]) + m(a[2], b[1]) + m(a[1], b[2]) + m(a[0], b[3]) + m(a[4], b4_19);
        let mut c4 = m(a[4], b[0]) + m(a[3], b[1]) + m(a[2], b[2]) + m(a[1], b[3]) + m(a[0], b[4]);

        let mut out = [0_u64; 5];

        c1 += ((c0 >> 51) as u64) as u128;
        out[0] = (c0 as u64) & LOW_51_BIT_MASK;

        c2 += ((c1 >> 51) as u64) as u128;
        out[1] = (c1 as u64) & LOW_51_BIT_MASK;

        c3 += ((c2 >> 51) as u64) as u128;
        out[2] = (c2 as u64) & LOW_51_BIT_MASK;

        c4 += ((c3 >> 51) as u64) as u128;
        out[3] = (c3 as u64) & LOW_51_BIT_MASK;

        let carry = (c4 >> 51) as u64;
        out[4] = (c4 as u64) & LOW_51_BIT_MASK;

        out[0] += carry * 19;
        out[1] += out[0] >> 51;
        out[0] &= LOW_51_BIT_MASK;

        Self(out)
    }

    /// Load a field element from the low 255 bits of `bytes`, masking bit 255.
    #[inline]
    pub(super) fn from_bytes(bytes: &[u8; 32]) -> Self {
        let load8 = |offset: usize| -> u64 {
            u64::from(bytes[offset])
                | (u64::from(bytes[offset + 1]) << 8)
                | (u64::from(bytes[offset + 2]) << 16)
                | (u64::from(bytes[offset + 3]) << 24)
                | (u64::from(bytes[offset + 4]) << 32)
                | (u64::from(bytes[offset + 5]) << 40)
                | (u64::from(bytes[offset + 6]) << 48)
                | (u64::from(bytes[offset + 7]) << 56)
        };

        Self([
            load8(0) & LOW_51_BIT_MASK,
            (load8(6) >> 3) & LOW_51_BIT_MASK,
            (load8(12) >> 6) & LOW_51_BIT_MASK,
            (load8(19) >> 1) & LOW_51_BIT_MASK,
            (load8(24) >> 12) & LOW_51_BIT_MASK,
        ])
    }

    /// Serialize canonically modulo `p = 2^255 - 19`.
    #[inline]
    pub(super) fn to_bytes(self) -> [u8; 32] {
        let mut limbs = Self::reduce(self.0).0;

        let mut q = (limbs[0] + 19) >> 51;
        q = (limbs[1] + q) >> 51;
        q = (limbs[2] + q) >> 51;
        q = (limbs[3] + q) >> 51;
        q = (limbs[4] + q) >> 51;

        limbs[0] += 19 * q;

        limbs[1] += limbs[0] >> 51;
        limbs[0] &= LOW_51_BIT_MASK;
        limbs[2] += limbs[1] >> 51;
        limbs[1] &= LOW_51_BIT_MASK;
        limbs[3] += limbs[2] >> 51;
        limbs[2] &= LOW_51_BIT_MASK;
        limbs[4] += limbs[3] >> 51;
        limbs[3] &= LOW_51_BIT_MASK;
        limbs[4] &= LOW_51_BIT_MASK;

        let mut s = [0_u8; 32];
        s[0] = limbs[0] as u8;
        s[1] = (limbs[0] >> 8) as u8;
        s[2] = (limbs[0] >> 16) as u8;
        s[3] = (limbs[0] >> 24) as u8;
        s[4] = (limbs[0] >> 32) as u8;
        s[5] = (limbs[0] >> 40) as u8;
        s[6] = ((limbs[0] >> 48) | (limbs[1] << 3)) as u8;
        s[7] = (limbs[1] >> 5) as u8;
        s[8] = (limbs[1] >> 13) as u8;
        s[9] = (limbs[1] >> 21) as u8;
        s[10] = (limbs[1] >> 29) as u8;
        s[11] = (limbs[1] >> 37) as u8;
        s[12] = ((limbs[1] >> 45) | (limbs[2] << 6)) as u8;
        s[13] = (limbs[2] >> 2) as u8;
        s[14] = (limbs[2] >> 10) as u8;
        s[15] = (limbs[2] >> 18) as u8;
        s[16] = (limbs[2] >> 26) as u8;
        s[17] = (limbs[2] >> 34) as u8;
        s[18] = (limbs[2] >> 42) as u8;
        s[19] = ((limbs[2] >> 50) | (limbs[3] << 1)) as u8;
        s[20] = (limbs[3] >> 7) as u8;
        s[21] = (limbs[3] >> 15) as u8;
        s[22] = (limbs[3] >> 23) as u8;
        s[23] = (limbs[3] >> 31) as u8;
        s[24] = (limbs[3] >> 39) as u8;
        s[25] = ((limbs[3] >> 47) | (limbs[4] << 4)) as u8;
        s[26] = (limbs[4] >> 4) as u8;
        s[27] = (limbs[4] >> 12) as u8;
        s[28] = (limbs[4] >> 20) as u8;
        s[29] = (limbs[4] >> 28) as u8;
        s[30] = (limbs[4] >> 36) as u8;
        s[31] = (limbs[4] >> 44) as u8;

        debug_assert_eq!(s[31] & 0b1000_0000, 0);
        s
    }

    #[inline]
    pub(super) fn pow2k(&self, mut k: u32) -> Self {
        debug_assert!(k > 0);

        #[inline(always)]
        fn m(x: u64, y: u64) -> u128 {
            u128::from(x) * u128::from(y)
        }

        let mut a = self.0;
        loop {
            debug_assert!(a[0] < (1 << 54));
            debug_assert!(a[1] < (1 << 54));
            debug_assert!(a[2] < (1 << 54));
            debug_assert!(a[3] < (1 << 54));
            debug_assert!(a[4] < (1 << 54));

            let a3_19 = 19 * a[3];
            let a4_19 = 19 * a[4];

            let c0 = m(a[0], a[0]) + 2 * (m(a[1], a4_19) + m(a[2], a3_19));
            let mut c1 = m(a[3], a3_19) + 2 * (m(a[0], a[1]) + m(a[2], a4_19));
            let mut c2 = m(a[1], a[1]) + 2 * (m(a[0], a[2]) + m(a[4], a3_19));
            let mut c3 = m(a[4], a4_19) + 2 * (m(a[0], a[3]) + m(a[1], a[2]));
            let mut c4 = m(a[2], a[2]) + 2 * (m(a[0], a[4]) + m(a[1], a[3]));

            c1 += u128::from((c0 >> 51) as u64);
            a[0] = (c0 as u64) & LOW_51_BIT_MASK;

            c2 += u128::from((c1 >> 51) as u64);
            a[1] = (c1 as u64) & LOW_51_BIT_MASK;

            c3 += u128::from((c2 >> 51) as u64);
            a[2] = (c2 as u64) & LOW_51_BIT_MASK;

            c4 += u128::from((c3 >> 51) as u64);
            a[3] = (c3 as u64) & LOW_51_BIT_MASK;

            let carry = (c4 >> 51) as u64;
            a[4] = (c4 as u64) & LOW_51_BIT_MASK;

            a[0] += carry * 19;
            a[1] += a[0] >> 51;
            a[0] &= LOW_51_BIT_MASK;

            k -= 1;
            if k == 0 {
                break;
            }
        }
        Self(a)
    }

    #[inline(always)]
    pub(super) fn square(&self) -> Self {
        self.pow2k(1)
    }

    #[inline(always)]
    pub(super) fn square2(&self) -> Self {
        let mut sq = self.pow2k(1);
        for limb in &mut sq.0 {
            *limb *= 2;
        }
        sq
    }

    #[inline(always)]
    pub(super) fn ct_eq(&self, other: &Self) -> u8 {
        ct_eq_bytes(&self.to_bytes(), &other.to_bytes())
    }

    #[inline(always)]
    pub(super) fn is_zero_u8(&self) -> u8 {
        ct_eq_bytes(&self.to_bytes(), &[0_u8; 32])
    }

    #[inline(always)]
    pub(super) fn is_negative_u8(&self) -> u8 {
        self.to_bytes()[0] & 1
    }

    /// Returns `when_zero` if `choice == 0` and `when_one` if `choice == 1` in constant time.
    #[inline(always)]
    pub(super) fn ct_select(when_zero: &Self, when_one: &Self, choice: u8) -> Self {
        let mask = ct_mask_u64(choice);
        Self([
            when_zero.0[0] ^ (mask & (when_zero.0[0] ^ when_one.0[0])),
            when_zero.0[1] ^ (mask & (when_zero.0[1] ^ when_one.0[1])),
            when_zero.0[2] ^ (mask & (when_zero.0[2] ^ when_one.0[2])),
            when_zero.0[3] ^ (mask & (when_zero.0[3] ^ when_one.0[3])),
            when_zero.0[4] ^ (mask & (when_zero.0[4] ^ when_one.0[4])),
        ])
    }

    #[inline(always)]
    pub(super) fn ct_assign(&mut self, other: &Self, choice: u8) {
        *self = Self::ct_select(self, other, choice);
    }

    #[inline(always)]
    pub(super) fn ct_negate(&mut self, choice: u8) {
        let neg = -&*self;
        self.ct_assign(&neg, choice);
    }

    fn pow22501(&self) -> (Self, Self) {
        let t0 = self.square();
        let t1 = t0.pow2k(2);
        let t2 = self * &t1;
        let t3 = &t0 * &t2;
        let t4 = t3.square();
        let t5 = &t2 * &t4;
        let t6 = t5.pow2k(5);
        let t7 = &t6 * &t5;
        let t8 = t7.pow2k(10);
        let t9 = &t8 * &t7;
        let t10 = t9.pow2k(20);
        let t11 = &t10 * &t9;
        let t12 = t11.pow2k(10);
        let t13 = &t12 * &t7;
        let t14 = t13.pow2k(50);
        let t15 = &t14 * &t13;
        let t16 = t15.pow2k(100);
        let t17 = &t16 * &t15;
        let t18 = t17.pow2k(50);
        let t19 = &t18 * &t13;
        (t19, t3)
    }

    pub(super) fn invert(&self) -> Self {
        let (t19, t3) = self.pow22501();
        let t20 = t19.pow2k(5);
        &t20 * &t3
    }

    fn pow_p58(&self) -> Self {
        let (t19, _) = self.pow22501();
        let t20 = t19.pow2k(2);
        self * &t20
    }

    /// Constant-time square-root ratio matching `curve25519_dalek::field::FieldElement::sqrt_ratio_i`.
    pub(super) fn sqrt_ratio_i(u: &Self, v: &Self) -> (u8, Self) {
        let v3 = &v.square() * v;
        let v7 = &v3.square() * v;
        let mut r = &(u * &v3) * &(u * &v7).pow_p58();
        let check = v * &r.square();

        let neg_u = -u;
        let correct_sign_sqrt = check.ct_eq(u);
        let flipped_sign_sqrt = check.ct_eq(&neg_u);
        let flipped_sign_sqrt_i = check.ct_eq(&(&neg_u * &SQRT_M1));

        let r_prime = &SQRT_M1 * &r;
        r.ct_assign(&r_prime, flipped_sign_sqrt | flipped_sign_sqrt_i);

        let r_is_negative = r.is_negative_u8();
        r.ct_negate(r_is_negative);

        let was_nonzero_square = correct_sign_sqrt | flipped_sign_sqrt;
        (was_nonzero_square, r)
    }
}

impl AddAssign<&Fe51> for Fe51 {
    #[inline(always)]
    fn add_assign(&mut self, rhs: &Fe51) {
        for (lhs, &r) in self.0.iter_mut().zip(rhs.0.iter()) {
            *lhs += r;
        }
    }
}

impl Add<&Fe51> for &Fe51 {
    type Output = Fe51;

    #[inline(always)]
    fn add(self, rhs: &Fe51) -> Fe51 {
        self.add_const(rhs)
    }
}

impl Sub<&Fe51> for &Fe51 {
    type Output = Fe51;

    #[inline(always)]
    fn sub(self, rhs: &Fe51) -> Fe51 {
        self.sub_const(rhs)
    }
}

impl Neg for &Fe51 {
    type Output = Fe51;

    #[inline(always)]
    fn neg(self) -> Fe51 {
        self.neg_const()
    }
}

impl Mul<&Fe51> for &Fe51 {
    type Output = Fe51;

    #[inline(always)]
    fn mul(self, rhs: &Fe51) -> Fe51 {
        self.mul_const(rhs)
    }
}

/// Stack-only Montgomery batch inversion over `N` nonzero field elements.
pub(super) fn batch_invert<const N: usize>(inputs: &mut [Fe51; N]) {
    if N == 0 {
        return;
    }
    let mut scratch = [Fe51::ONE; N];
    let mut acc = Fe51::ONE;
    for (input, slot) in inputs.iter().zip(scratch.iter_mut()) {
        *slot = acc;
        acc = &acc * input;
    }
    assert_eq!(acc.is_zero_u8(), 0);
    acc = acc.invert();
    for (input, slot) in inputs.iter_mut().rev().zip(scratch.iter().rev()) {
        let tmp = &acc * input;
        *input = &acc * slot;
        acc = tmp;
    }
}

#[derive(Copy, Clone, Debug)]
pub(super) struct ProjPoint {
    pub(super) x: Fe51,
    pub(super) y: Fe51,
    pub(super) z: Fe51,
}

#[derive(Copy, Clone, Debug)]
struct CompletedPoint {
    x: Fe51,
    y: Fe51,
    z: Fe51,
    t: Fe51,
}

#[derive(Copy, Clone, Debug)]
pub(super) struct ExtPoint {
    x: Fe51,
    y: Fe51,
    z: Fe51,
    t: Fe51,
}

#[derive(Copy, Clone, Debug)]
struct ProjNielsPoint {
    y_plus_x: Fe51,
    y_minus_x: Fe51,
    z: Fe51,
    t2d: Fe51,
}

#[derive(Copy, Clone, Debug)]
struct AffineNielsPoint {
    y_plus_x: Fe51,
    y_minus_x: Fe51,
    xy2d: Fe51,
}

impl Zeroize for AffineNielsPoint {
    fn zeroize(&mut self) {
        self.y_plus_x.zeroize();
        self.y_minus_x.zeroize();
        self.xy2d.zeroize();
    }
}

impl AffineNielsPoint {
    const IDENTITY: Self = Self {
        y_plus_x: Fe51::ONE,
        y_minus_x: Fe51::ONE,
        xy2d: Fe51::ZERO,
    };

    #[inline(always)]
    fn ct_assign(&mut self, other: &Self, choice: u8) {
        self.y_plus_x.ct_assign(&other.y_plus_x, choice);
        self.y_minus_x.ct_assign(&other.y_minus_x, choice);
        self.xy2d.ct_assign(&other.xy2d, choice);
    }

    #[inline(always)]
    fn ct_negate(&mut self, choice: u8) {
        let swapped_plus = Fe51::ct_select(&self.y_plus_x, &self.y_minus_x, choice);
        let swapped_minus = Fe51::ct_select(&self.y_minus_x, &self.y_plus_x, choice);
        self.y_plus_x = swapped_plus;
        self.y_minus_x = swapped_minus;
        self.xy2d.ct_negate(choice);
    }
}

impl ProjPoint {
    #[inline]
    fn double(&self) -> CompletedPoint {
        let xx = self.x.square();
        let yy = self.y.square();
        let zz2 = self.z.square2();
        let x_plus_y = &self.x + &self.y;
        let x_plus_y_sq = x_plus_y.square();
        let yy_plus_xx = &yy + &xx;
        let yy_minus_xx = &yy - &xx;

        CompletedPoint {
            x: &x_plus_y_sq - &yy_plus_xx,
            y: yy_plus_xx,
            z: yy_minus_xx,
            t: &zz2 - &yy_minus_xx,
        }
    }
}

impl CompletedPoint {
    #[inline(always)]
    fn to_projective(self) -> ProjPoint {
        ProjPoint {
            x: &self.x * &self.t,
            y: &self.y * &self.z,
            z: &self.z * &self.t,
        }
    }

    #[inline(always)]
    fn to_extended(self) -> ExtPoint {
        ExtPoint {
            x: &self.x * &self.t,
            y: &self.y * &self.z,
            z: &self.z * &self.t,
            t: &self.x * &self.y,
        }
    }
}

impl ExtPoint {
    #[inline(always)]
    fn to_projective(self) -> ProjPoint {
        ProjPoint {
            x: self.x,
            y: self.y,
            z: self.z,
        }
    }

    #[inline(always)]
    fn to_projective_niels(self) -> ProjNielsPoint {
        ProjNielsPoint {
            y_plus_x: &self.y + &self.x,
            y_minus_x: &self.y - &self.x,
            z: self.z,
            t2d: &self.t * &EDWARDS_D2,
        }
    }
}

impl Add<&ProjNielsPoint> for &ExtPoint {
    type Output = CompletedPoint;

    #[inline]
    fn add(self, other: &ProjNielsPoint) -> CompletedPoint {
        let y_plus_x = &self.y + &self.x;
        let y_minus_x = &self.y - &self.x;
        let pp = &y_plus_x * &other.y_plus_x;
        let mm = &y_minus_x * &other.y_minus_x;
        let tt2d = &self.t * &other.t2d;
        let zz = &self.z * &other.z;
        let zz2 = &zz + &zz;

        CompletedPoint {
            x: &pp - &mm,
            y: &pp + &mm,
            z: &zz2 + &tt2d,
            t: &zz2 - &tt2d,
        }
    }
}

impl Add<&AffineNielsPoint> for &ExtPoint {
    type Output = CompletedPoint;

    #[inline(always)]
    fn add(self, other: &AffineNielsPoint) -> CompletedPoint {
        let y_plus_x = &self.y + &self.x;
        let y_minus_x = &self.y - &self.x;
        let pp = &y_plus_x * &other.y_plus_x;
        let mm = &y_minus_x * &other.y_minus_x;
        let txy2d = &self.t * &other.xy2d;
        let z2 = &self.z + &self.z;

        CompletedPoint {
            x: &pp - &mm,
            y: &pp + &mm,
            z: &z2 + &txy2d,
            t: &z2 - &txy2d,
        }
    }
}

/// Precomputed `[1P, 2P, ..., 8P]` table in affine Niels coordinates.
#[derive(Copy, Clone, Debug)]
pub(super) struct AffineNielsTable([AffineNielsPoint; 8]);

impl Zeroize for AffineNielsTable {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl AffineNielsTable {
    pub(super) fn from_xy_and_inv_z(xy: &[(Fe51, Fe51); 8], z_inv: &[Fe51]) -> Self {
        debug_assert_eq!(z_inv.len(), 8);
        let mut points = [AffineNielsPoint::IDENTITY; 8];
        for ((point, &(px, py)), recip) in points.iter_mut().zip(xy.iter()).zip(z_inv.iter()) {
            let x = &px * recip;
            let y = &py * recip;
            let xy2d = &(&x * &y) * &EDWARDS_D2;
            *point = AffineNielsPoint {
                y_plus_x: &y + &x,
                y_minus_x: &y - &x,
                xy2d,
            };
        }
        Self(points)
    }

    /// Constant-time lookup of `digit * P` for `-8 <= digit <= 8`.
    #[inline]
    fn select(&self, digit: i8) -> AffineNielsPoint {
        debug_assert!((-8..=8).contains(&digit));
        let xmask = i16::from(digit) >> 7;
        let xabs = ((i16::from(digit) + xmask) ^ xmask) as u16;

        let mut selected = AffineNielsPoint::IDENTITY;
        for (idx, entry) in self.0.iter().enumerate() {
            let eq = ct_eq_u16(xabs, (idx + 1) as u16);
            selected.ct_assign(entry, eq);
        }

        let neg_choice = (xmask & 1) as u8;
        selected.ct_negate(neg_choice);
        selected
    }
}

/// Fused IETF VRF-03 Elligator2 (`sign_bit = 0`), birational map `y = (u - 1)/(u + 1)`,
/// nonnegative `x` decompression, and cofactor clearing `[8]P` using a single `pow_p58` call.
pub(super) fn hash_to_curve_vrf03(hash_prefix: &[u8; 32]) -> ExtPoint {
    let r_0 = Fe51::from_bytes(hash_prefix);
    let r2 = r_0.square2();
    let w = &Fe51::ONE + &r2;
    let w_sq = w.square();
    let inner = &w_sq - &(&MONTGOMERY_A_SQ * &r2);
    let n = &MONTGOMERY_A_NEG * &inner;
    let u_num = &NEG_A_PLUS_2_TIMES_A_SQ * &w;

    let (was_sq, s) = Fe51::sqrt_ratio_i(&u_num, &n);
    let s_alt = &(&ONE_MINUS_SQRT_M1 * &r_0) * &s;
    let mut x = Fe51::ct_select(&s_alt, &s, was_sq);
    let x_neg = x.is_negative_u8();
    x.ct_negate(x_neg);

    let u_proj = Fe51::ct_select(&(&MONTGOMERY_A_NEG * &r2), &MONTGOMERY_A_NEG, was_sq);
    let y_0 = &u_proj - &w;
    let z_0 = &u_proj + &w;
    let x_0 = &x * &z_0;

    let mut p = ProjPoint { x: x_0, y: y_0, z: z_0 };
    p = p.double().to_projective();
    p = p.double().to_projective();
    p.double().to_extended()
}

/// Build projective `(X, Y)` pairs and nonzero `Z` denominators for `[1H, 2H, ..., 8H]`.
pub(super) fn build_table_proj(h: &ExtPoint) -> ([(Fe51, Fe51); 8], [Fe51; 8]) {
    let p1_niels = h.to_projective_niels();
    let p2 = h.to_projective().double().to_extended();
    let p3 = (&p2 + &p1_niels).to_projective();
    let p4 = p2.to_projective().double().to_extended();
    let p5 = (&p4 + &p1_niels).to_projective();
    let p6 = p3.double().to_extended();
    let p7 = (&p6 + &p1_niels).to_projective();
    let p8 = p4.to_projective().double().to_projective();

    let xy = [
        (h.x, h.y),
        (p2.x, p2.y),
        (p3.x, p3.y),
        (p4.x, p4.y),
        (p5.x, p5.y),
        (p6.x, p6.y),
        (p7.x, p7.y),
        (p8.x, p8.y),
    ];
    let z = [h.z, p2.z, p3.z, p4.z, p5.z, p6.z, p7.z, p8.z];
    (xy, z)
}

/// Recode a 255-bit little-endian scalar (`bytes[31] <= 127`) into 64 signed radix-16 digits.
pub(super) fn scalar_to_radix_16(bytes: &[u8; 32]) -> [i8; 64] {
    debug_assert!(bytes[31] <= 127);
    let mut output = [0_i8; 64];
    for (idx, &byte) in bytes.iter().enumerate() {
        output[2 * idx] = (byte & 15) as i8;
        output[2 * idx + 1] = ((byte >> 4) & 15) as i8;
    }
    for i in 0..63 {
        let carry = (output[i] + 8) >> 4;
        output[i] -= carry << 4;
        output[i + 1] += carry;
    }
    output
}

/// Constant-time variable-base `[scalar]H` followed by cofactor clearing `[8]([scalar]H)`.
pub(super) fn scalar_mul_cofactor_proj(table: &AffineNielsTable, scalar_digits: &[i8; 64]) -> ProjPoint {
    let first = table.select(scalar_digits[63]);
    let mut tmp1 = CompletedPoint {
        x: &first.y_plus_x - &first.y_minus_x,
        y: &first.y_plus_x + &first.y_minus_x,
        z: Fe51::TWO,
        t: Fe51::TWO,
    };
    for &digit in scalar_digits[..63].iter().rev() {
        let mut tmp2 = tmp1.to_projective();
        tmp1 = tmp2.double();
        tmp2 = tmp1.to_projective();
        tmp1 = tmp2.double();
        tmp2 = tmp1.to_projective();
        tmp1 = tmp2.double();
        tmp2 = tmp1.to_projective();
        tmp1 = tmp2.double();
        let tmp3 = tmp1.to_extended();
        tmp1 = &tmp3 + &table.select(digit);
    }
    let mut gamma = tmp1.to_projective();
    gamma = gamma.double().to_projective();
    gamma = gamma.double().to_projective();
    gamma.double().to_projective()
}

/// Compress projective `(X : Y : Z)` given `z_inv = Z^{-1} mod p`.
#[inline]
pub(super) fn compress_from_inv_z(px: &Fe51, py: &Fe51, z_inv: &Fe51) -> [u8; 32] {
    let x = px * z_inv;
    let y = py * z_inv;
    let mut s = y.to_bytes();
    s[31] ^= x.is_negative_u8() << 7;
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use curve25519_dalek::edwards::EdwardsPoint;
    use sha2::{Digest, Sha512};

    const A_BYTES: [u8; 32] = [
        0x04, 0xfe, 0xdf, 0x98, 0xa7, 0xfa, 0x0a, 0x68, 0x84, 0x92, 0xbd, 0x59, 0x08, 0x07, 0xa7, 0x03, 0x9e, 0xd1,
        0xf6, 0xf2, 0xe1, 0xd9, 0xe2, 0xa4, 0xa4, 0x51, 0x47, 0x36, 0xf3, 0xc3, 0xa9, 0x17,
    ];
    const ASQ_BYTES: [u8; 32] = [
        0x75, 0x97, 0x24, 0x9e, 0xe6, 0x06, 0xfe, 0xab, 0x24, 0x04, 0x56, 0x68, 0x07, 0x91, 0x2d, 0x5d, 0x0b, 0x0f,
        0x3f, 0x1c, 0xb2, 0x6e, 0xf2, 0xe2, 0x63, 0x9c, 0x12, 0xba, 0x73, 0x0b, 0xe3, 0x62,
    ];
    const AINV_BYTES: [u8; 32] = [
        0x96, 0x1b, 0xcd, 0x8d, 0x4d, 0x5e, 0xa2, 0x3a, 0xe9, 0x36, 0x37, 0x93, 0xdb, 0x7b, 0x4d, 0x70, 0xb8, 0x0d,
        0xc0, 0x55, 0xd0, 0x4c, 0x1d, 0x7b, 0x90, 0x71, 0xd8, 0xe9, 0xb6, 0x18, 0xe6, 0x30,
    ];
    const AP58_BYTES: [u8; 32] = [
        0x6a, 0x4f, 0x24, 0x89, 0x1f, 0x57, 0x60, 0x36, 0xd0, 0xbe, 0x12, 0x3c, 0x8f, 0xf5, 0xb1, 0x59, 0xe0, 0xf0,
        0xb8, 0x1b, 0x20, 0xd2, 0xb5, 0x1f, 0x15, 0x21, 0xf9, 0xe3, 0xe1, 0x61, 0x21, 0x55,
    ];

    #[test]
    fn fe51_constants_canonical_encoding_and_batch_invert_match_sage_vectors() {
        let a = Fe51::from_bytes(&A_BYTES);
        assert_eq!((&a * &a).to_bytes(), ASQ_BYTES);
        assert_eq!(a.square().to_bytes(), ASQ_BYTES);
        assert_eq!(a.square2().to_bytes(), (&a.square() + &a.square()).to_bytes());
        assert_eq!(a.invert().to_bytes(), AINV_BYTES);
        assert_eq!((&a * &a.invert()).to_bytes(), Fe51::ONE.to_bytes());
        assert_eq!(a.pow_p58().to_bytes(), AP58_BYTES);

        assert_eq!(SQRT_M1.square().to_bytes(), (-&Fe51::ONE).to_bytes());
        assert_eq!(
            ONE_MINUS_SQRT_M1.square().to_bytes(),
            (-&(&Fe51::TWO * &SQRT_M1)).to_bytes()
        );
        assert_eq!((&MONTGOMERY_A + &MONTGOMERY_A_NEG).to_bytes(), [0_u8; 32]);

        // High bit (bit 255) is masked in from_bytes, and 2^255 - 18 reduces canonically to 1.
        let mut with_high = A_BYTES;
        with_high[31] |= 0x80;
        assert_eq!(Fe51::from_bytes(&with_high).to_bytes(), A_BYTES);

        let noncanonical_one = [
            0xee, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
        ];
        assert_eq!(Fe51::from_bytes(&noncanonical_one).to_bytes(), Fe51::ONE.to_bytes());

        let noncanonical_zero = [
            0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
        ];
        assert_eq!(Fe51::from_bytes(&noncanonical_zero).to_bytes(), [0_u8; 32]);

        let list = [
            a,
            Fe51::from_bytes(&AP58_BYTES),
            Fe51::from_bytes(&ASQ_BYTES),
            Fe51::from_bytes(&AINV_BYTES),
            &a + &a,
            Fe51::ONE,
        ];
        let mut inverted = list;
        batch_invert(&mut inverted);
        for (orig, inv) in list.iter().zip(inverted.iter()) {
            assert_eq!(inv.to_bytes(), orig.invert().to_bytes());
        }
        let mut empty: [Fe51; 0] = [];
        batch_invert(&mut empty);
    }

    #[test]
    fn fused_hash_to_curve_matches_dalek_across_hashes_and_boundary_prefixes() {
        for idx in 0_u32..512 {
            let msg = idx.to_le_bytes();
            let digest = Sha512::digest(&msg);
            let prefix: [u8; 32] = digest[..32].try_into().unwrap();
            let fused = hash_to_curve_vrf03(&prefix);
            let fused_bytes = compress_from_inv_z(&fused.x, &fused.y, &fused.z.invert());
            let expected = EdwardsPoint::hash_from_bytes::<Sha512>(&msg).compress().to_bytes();
            assert_eq!(fused_bytes, expected, "mismatch at msg {idx}");
        }

        // Direct Elligator2 boundary prefixes (0, 1, p - 1, p, 2^255 - 1, 0xff..ff).
        let p_minus_one = [
            0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
        ];
        let mut one = [0_u8; 32];
        one[0] = 1;
        let mut high_bit_zero = [0_u8; 32];
        high_bit_zero[31] = 0x80;
        for boundary in [
            [0_u8; 32],
            one,
            high_bit_zero,
            p_minus_one,
            [0x7f_u8; 32],
            [0xff_u8; 32],
        ] {
            let h = hash_to_curve_vrf03(&boundary);
            assert_eq!(h.z.is_zero_u8(), 0);
            let z_inv = h.z.invert();
            let x = &h.x * &z_inv;
            let y = &h.y * &z_inv;
            let edwards_d = &EDWARDS_D2 * &Fe51::TWO.invert();
            let lhs = &y.square() - &x.square();
            let rhs = &Fe51::ONE + &(&edwards_d * &(&x.square() * &y.square()));
            assert_eq!(lhs.to_bytes(), rhs.to_bytes());
        }
        // r_0 = 0 maps to Montgomery u = 0 -> Edwards (0, -1) of order 2 -> [8](0, -1) = (0, 1).
        let zero_point = hash_to_curve_vrf03(&[0_u8; 32]);
        let mut expected_identity = [0_u8; 32];
        expected_identity[0] = 1;
        assert_eq!(
            compress_from_inv_z(&zero_point.x, &zero_point.y, &zero_point.z.invert()),
            expected_identity
        );
    }
}
