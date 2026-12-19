//! The orthonormal 8x8 DCT in fixed point, factored as Loeffler, Ligtenberg
//! and Moschytz's (as libjpeg's accurate integer DCT is): 12 multiplications
//! a row instead of 64. Each pass works on eight rows at once, as lanes,
//! which the compiler turns into SIMD.
//!
//! The inverse is part of the format: encoder and decoder must reconstruct
//! identically, so it is exact integer arithmetic, wrapping (never in
//! practice) rather than panicking on whatever a damaged stream holds.

/// Coefficients are at most this far from zero once dequantized: the
/// transform of any difference of 8-bit samples is.
pub const MOST_COEFFICIENT: i32 = 2047;

const CONST_BITS: u32 = 13;
const PASS1_BITS: u32 = 2;

const FIX_0_298631336: i32 = 2446;
const FIX_0_390180644: i32 = 3196;
const FIX_0_541196100: i32 = 4433;
const FIX_0_765366865: i32 = 6270;
const FIX_0_899976223: i32 = 7373;
const FIX_1_175875602: i32 = 9633;
const FIX_1_501321110: i32 = 12299;
const FIX_1_847759065: i32 = 15137;
const FIX_1_961570560: i32 = 16069;
const FIX_2_053119869: i32 = 16819;
const FIX_2_562915447: i32 = 20995;
const FIX_3_072711026: i32 = 25172;

/// Forward transform of a residual or block (encoder only).
#[cfg(not(target_arch = "aarch64"))]
pub fn forward(samples: &[i32; 64]) -> [i32; 64] {
    portable::forward(samples)
}

/// Inverse transform, exactly as the format defines it.
#[cfg(not(target_arch = "aarch64"))]
pub fn inverse(coefficients: &[i32; 64]) -> [i32; 64] {
    portable::inverse(coefficients)
}

#[cfg(target_arch = "aarch64")]
pub use neon::{forward, inverse};

/// The transforms one lane at a time, which compilers vectorize as they can.
#[cfg(any(test, not(target_arch = "aarch64")))]
mod portable {
    use super::*;

    type Lanes = [i32; 8];

    #[inline(always)]
    fn lanes(f: impl Fn(usize) -> i32) -> Lanes {
        let mut out = [0; 8];
        for (i, o) in out.iter_mut().enumerate() {
            *o = f(i);
        }
        out
    }

    #[inline(always)]
    fn add(a: Lanes, b: Lanes) -> Lanes {
        lanes(|i| a[i].wrapping_add(b[i]))
    }

    #[inline(always)]
    fn sub(a: Lanes, b: Lanes) -> Lanes {
        lanes(|i| a[i].wrapping_sub(b[i]))
    }

    #[inline(always)]
    fn scale(a: Lanes, k: i32) -> Lanes {
        lanes(|i| a[i].wrapping_mul(k))
    }

    /// Rounds away `bits` fractional bits, as a rounding shift does: exactly,
    /// whatever the value.
    #[inline(always)]
    fn descale(a: Lanes, bits: u32) -> Lanes {
        lanes(|i| ((a[i] as i64 + (1 << (bits - 1))) >> bits) as i32)
    }

    #[inline(always)]
    fn transpose(rows: [Lanes; 8]) -> [Lanes; 8] {
        let mut out = [[0; 8]; 8];
        for r in 0..8 {
            for c in 0..8 {
                out[r][c] = rows[c][r];
            }
        }
        out
    }

    /// The odd half of both directions' butterflies: from the four odd inputs
    /// (in the inverse's order 7, 5, 3, 1), the four sums each output takes.
    #[inline(always)]
    fn odd_part(a: Lanes, b: Lanes, c: Lanes, d: Lanes) -> [Lanes; 4] {
        let z1 = add(a, d);
        let z2 = add(b, c);
        let z3 = add(a, c);
        let z4 = add(b, d);
        let z5 = scale(add(z3, z4), FIX_1_175875602);
        let a = scale(a, FIX_0_298631336);
        let b = scale(b, FIX_2_053119869);
        let c = scale(c, FIX_3_072711026);
        let d = scale(d, FIX_1_501321110);
        let z1 = scale(z1, -FIX_0_899976223);
        let z2 = scale(z2, -FIX_2_562915447);
        let z3 = add(scale(z3, -FIX_1_961570560), z5);
        let z4 = add(scale(z4, -FIX_0_390180644), z5);
        [add(add(a, z1), z3), add(add(b, z2), z4), add(add(c, z2), z3), add(add(d, z1), z4)]
    }

    /// One direction of the inverse: `rows[k]` holds frequency `k` of eight
    /// lanes; returns their samples, with `bits` fractional bits rounded away.
    #[inline(always)]
    fn inverse_pass(rows: [Lanes; 8], bits: u32) -> [Lanes; 8] {
        let z1 = scale(add(rows[2], rows[6]), FIX_0_541196100);
        let tmp2 = add(z1, scale(rows[6], -FIX_1_847759065));
        let tmp3 = add(z1, scale(rows[2], FIX_0_765366865));
        let tmp0 = lanes(|i| rows[0][i].wrapping_add(rows[4][i]).wrapping_shl(CONST_BITS));
        let tmp1 = lanes(|i| rows[0][i].wrapping_sub(rows[4][i]).wrapping_shl(CONST_BITS));
        let tmp10 = add(tmp0, tmp3);
        let tmp13 = sub(tmp0, tmp3);
        let tmp11 = add(tmp1, tmp2);
        let tmp12 = sub(tmp1, tmp2);
        let [o0, o1, o2, o3] = odd_part(rows[7], rows[5], rows[3], rows[1]);
        [
            descale(add(tmp10, o3), bits),
            descale(add(tmp11, o2), bits),
            descale(add(tmp12, o1), bits),
            descale(add(tmp13, o0), bits),
            descale(sub(tmp13, o0), bits),
            descale(sub(tmp12, o1), bits),
            descale(sub(tmp11, o2), bits),
            descale(sub(tmp10, o3), bits),
        ]
    }

    /// One direction of the forward transform: `rows[n]` holds sample `n` of
    /// eight lanes; returns their frequencies, with PASS1_BITS more precision
    /// after the first pass and orthonormally scaled after the second.
    #[inline(always)]
    fn forward_pass(rows: [Lanes; 8], first: bool) -> [Lanes; 8] {
        let tmp0 = add(rows[0], rows[7]);
        let tmp7 = sub(rows[0], rows[7]);
        let tmp1 = add(rows[1], rows[6]);
        let tmp6 = sub(rows[1], rows[6]);
        let tmp2 = add(rows[2], rows[5]);
        let tmp5 = sub(rows[2], rows[5]);
        let tmp3 = add(rows[3], rows[4]);
        let tmp4 = sub(rows[3], rows[4]);
        let tmp10 = add(tmp0, tmp3);
        let tmp13 = sub(tmp0, tmp3);
        let tmp11 = add(tmp1, tmp2);
        let tmp12 = sub(tmp1, tmp2);
        let z1 = scale(add(tmp12, tmp13), FIX_0_541196100);
        let [o7, o5, o3, o1] = odd_part(tmp4, tmp5, tmp6, tmp7);
        // Pass 1 keeps PASS1_BITS more; pass 2 removes them, and the factor
        // of 8 the factored transform leaves, for orthonormal coefficients.
        let (dc_shift, bits) = if first { (PASS1_BITS as i32, CONST_BITS - PASS1_BITS) } else { (-((PASS1_BITS + 3) as i32), CONST_BITS + PASS1_BITS + 3) };
        let shifted = |a: Lanes| if dc_shift >= 0 { lanes(|i| a[i] << dc_shift) } else { descale(a, (-dc_shift) as u32) };
        [
            shifted(add(tmp10, tmp11)),
            descale(o1, bits),
            descale(add(z1, scale(tmp13, FIX_0_765366865)), bits),
            descale(o3, bits),
            shifted(sub(tmp10, tmp11)),
            descale(o5, bits),
            descale(add(z1, scale(tmp12, -FIX_1_847759065)), bits),
            descale(o7, bits),
        ]
    }

    #[inline(always)]
    fn to_rows(block: &[i32; 64]) -> [Lanes; 8] {
        let mut rows = [[0; 8]; 8];
        for (r, row) in rows.iter_mut().enumerate() {
            row.copy_from_slice(&block[r * 8..r * 8 + 8]);
        }
        rows
    }

    #[inline(always)]
    fn from_rows(rows: [Lanes; 8]) -> [i32; 64] {
        let mut block = [0; 64];
        for (r, row) in rows.iter().enumerate() {
            block[r * 8..r * 8 + 8].copy_from_slice(row);
        }
        block
    }

    pub fn forward(samples: &[i32; 64]) -> [i32; 64] {
        // Down the columns (each row a lane-set of columns), then along the rows.
        let columns = forward_pass(to_rows(samples), true);
        from_rows(transpose(forward_pass(transpose(columns), false)))
    }

    pub fn inverse(coefficients: &[i32; 64]) -> [i32; 64] {
        let columns = inverse_pass(to_rows(coefficients), CONST_BITS - PASS1_BITS);
        from_rows(transpose(inverse_pass(transpose(columns), CONST_BITS + PASS1_BITS + 3)))
    }
}

/// [`forward`] and [`inverse`] with NEON: the same arithmetic, four lanes
/// to a register.
#[cfg(target_arch = "aarch64")]
mod neon {
    use super::*;
    use std::arch::aarch64::*;

    type Row = [int32x4_t; 2];

    // SAFETY (all of this module): NEON is part of every aarch64 target,
    // and loads and stores stay within the 64-element arrays.

    #[inline(always)]
    fn add(a: Row, b: Row) -> Row {
        unsafe { [vaddq_s32(a[0], b[0]), vaddq_s32(a[1], b[1])] }
    }

    #[inline(always)]
    fn sub(a: Row, b: Row) -> Row {
        unsafe { [vsubq_s32(a[0], b[0]), vsubq_s32(a[1], b[1])] }
    }

    #[inline(always)]
    fn scale(a: Row, k: i32) -> Row {
        unsafe { [vmulq_n_s32(a[0], k), vmulq_n_s32(a[1], k)] }
    }

    #[inline(always)]
    fn descale<const BITS: i32>(a: Row) -> Row {
        unsafe { [vrshrq_n_s32::<BITS>(a[0]), vrshrq_n_s32::<BITS>(a[1])] }
    }

    #[inline(always)]
    fn shift_left<const BITS: i32>(a: Row) -> Row {
        unsafe { [vshlq_n_s32::<BITS>(a[0]), vshlq_n_s32::<BITS>(a[1])] }
    }

    #[inline(always)]
    fn load(block: &[i32; 64]) -> [Row; 8] {
        unsafe { std::array::from_fn(|r| [vld1q_s32(block.as_ptr().add(r * 8)), vld1q_s32(block.as_ptr().add(r * 8 + 4))]) }
    }

    #[inline(always)]
    fn store(rows: [Row; 8]) -> [i32; 64] {
        let mut block = [0i32; 64];
        unsafe {
            for (r, row) in rows.iter().enumerate() {
                vst1q_s32(block.as_mut_ptr().add(r * 8), row[0]);
                vst1q_s32(block.as_mut_ptr().add(r * 8 + 4), row[1]);
            }
        }
        block
    }

    #[inline(always)]
    fn transpose_4x4(a: int32x4_t, b: int32x4_t, c: int32x4_t, d: int32x4_t) -> [int32x4_t; 4] {
        unsafe {
            let ab0 = vtrn1q_s32(a, b);
            let ab1 = vtrn2q_s32(a, b);
            let cd0 = vtrn1q_s32(c, d);
            let cd1 = vtrn2q_s32(c, d);
            let w = |x: int32x4_t| vreinterpretq_s64_s32(x);
            [
                vreinterpretq_s32_s64(vtrn1q_s64(w(ab0), w(cd0))),
                vreinterpretq_s32_s64(vtrn1q_s64(w(ab1), w(cd1))),
                vreinterpretq_s32_s64(vtrn2q_s64(w(ab0), w(cd0))),
                vreinterpretq_s32_s64(vtrn2q_s64(w(ab1), w(cd1))),
            ]
        }
    }

    #[inline(always)]
    fn transpose(rows: [Row; 8]) -> [Row; 8] {
        let mut out = rows;
        for (half_out, half_in) in [(0, 0), (1, 1)] {
            let block = transpose_4x4(rows[half_in * 4][half_out], rows[half_in * 4 + 1][half_out], rows[half_in * 4 + 2][half_out], rows[half_in * 4 + 3][half_out]);
            for i in 0..4 {
                out[half_out * 4 + i][half_in] = block[i];
            }
        }
        for (half_out, half_in) in [(0, 1), (1, 0)] {
            let block = transpose_4x4(rows[half_in * 4][half_out], rows[half_in * 4 + 1][half_out], rows[half_in * 4 + 2][half_out], rows[half_in * 4 + 3][half_out]);
            for i in 0..4 {
                out[half_out * 4 + i][half_in] = block[i];
            }
        }
        out
    }

    #[inline(always)]
    fn odd_part(a: Row, b: Row, c: Row, d: Row) -> [Row; 4] {
        let z1 = add(a, d);
        let z2 = add(b, c);
        let z3 = add(a, c);
        let z4 = add(b, d);
        let z5 = scale(add(z3, z4), FIX_1_175875602);
        let a = scale(a, FIX_0_298631336);
        let b = scale(b, FIX_2_053119869);
        let c = scale(c, FIX_3_072711026);
        let d = scale(d, FIX_1_501321110);
        let z1 = scale(z1, -FIX_0_899976223);
        let z2 = scale(z2, -FIX_2_562915447);
        let z3 = add(scale(z3, -FIX_1_961570560), z5);
        let z4 = add(scale(z4, -FIX_0_390180644), z5);
        [add(add(a, z1), z3), add(add(b, z2), z4), add(add(c, z2), z3), add(add(d, z1), z4)]
    }

    #[inline(always)]
    fn inverse_pass<const BITS: i32>(rows: [Row; 8]) -> [Row; 8] {
        let z1 = scale(add(rows[2], rows[6]), FIX_0_541196100);
        let tmp2 = add(z1, scale(rows[6], -FIX_1_847759065));
        let tmp3 = add(z1, scale(rows[2], FIX_0_765366865));
        let tmp0 = shift_left::<{ CONST_BITS as i32 }>(add(rows[0], rows[4]));
        let tmp1 = shift_left::<{ CONST_BITS as i32 }>(sub(rows[0], rows[4]));
        let tmp10 = add(tmp0, tmp3);
        let tmp13 = sub(tmp0, tmp3);
        let tmp11 = add(tmp1, tmp2);
        let tmp12 = sub(tmp1, tmp2);
        let [o0, o1, o2, o3] = odd_part(rows[7], rows[5], rows[3], rows[1]);
        [
            descale::<BITS>(add(tmp10, o3)),
            descale::<BITS>(add(tmp11, o2)),
            descale::<BITS>(add(tmp12, o1)),
            descale::<BITS>(add(tmp13, o0)),
            descale::<BITS>(sub(tmp13, o0)),
            descale::<BITS>(sub(tmp12, o1)),
            descale::<BITS>(sub(tmp11, o2)),
            descale::<BITS>(sub(tmp10, o3)),
        ]
    }

    #[inline(always)]
    fn forward_pass<const FIRST: bool>(rows: [Row; 8]) -> [Row; 8] {
        let tmp0 = add(rows[0], rows[7]);
        let tmp7 = sub(rows[0], rows[7]);
        let tmp1 = add(rows[1], rows[6]);
        let tmp6 = sub(rows[1], rows[6]);
        let tmp2 = add(rows[2], rows[5]);
        let tmp5 = sub(rows[2], rows[5]);
        let tmp3 = add(rows[3], rows[4]);
        let tmp4 = sub(rows[3], rows[4]);
        let tmp10 = add(tmp0, tmp3);
        let tmp13 = sub(tmp0, tmp3);
        let tmp11 = add(tmp1, tmp2);
        let tmp12 = sub(tmp1, tmp2);
        let z1 = scale(add(tmp12, tmp13), FIX_0_541196100);
        let [o7, o5, o3, o1] = odd_part(tmp4, tmp5, tmp6, tmp7);
        let even2 = add(z1, scale(tmp13, FIX_0_765366865));
        let even6 = add(z1, scale(tmp12, -FIX_1_847759065));
        if FIRST {
            [
                shift_left::<{ PASS1_BITS as i32 }>(add(tmp10, tmp11)),
                descale::<{ (CONST_BITS - PASS1_BITS) as i32 }>(o1),
                descale::<{ (CONST_BITS - PASS1_BITS) as i32 }>(even2),
                descale::<{ (CONST_BITS - PASS1_BITS) as i32 }>(o3),
                shift_left::<{ PASS1_BITS as i32 }>(sub(tmp10, tmp11)),
                descale::<{ (CONST_BITS - PASS1_BITS) as i32 }>(o5),
                descale::<{ (CONST_BITS - PASS1_BITS) as i32 }>(even6),
                descale::<{ (CONST_BITS - PASS1_BITS) as i32 }>(o7),
            ]
        } else {
            [
                descale::<{ (PASS1_BITS + 3) as i32 }>(add(tmp10, tmp11)),
                descale::<{ (CONST_BITS + PASS1_BITS + 3) as i32 }>(o1),
                descale::<{ (CONST_BITS + PASS1_BITS + 3) as i32 }>(even2),
                descale::<{ (CONST_BITS + PASS1_BITS + 3) as i32 }>(o3),
                descale::<{ (PASS1_BITS + 3) as i32 }>(sub(tmp10, tmp11)),
                descale::<{ (CONST_BITS + PASS1_BITS + 3) as i32 }>(o5),
                descale::<{ (CONST_BITS + PASS1_BITS + 3) as i32 }>(even6),
                descale::<{ (CONST_BITS + PASS1_BITS + 3) as i32 }>(o7),
            ]
        }
    }

    pub fn forward(samples: &[i32; 64]) -> [i32; 64] {
        let columns = forward_pass::<true>(load(samples));
        store(transpose(forward_pass::<false>(transpose(columns))))
    }

    pub fn inverse(coefficients: &[i32; 64]) -> [i32; 64] {
        let columns = inverse_pass::<{ (CONST_BITS - PASS1_BITS) as i32 }>(load(coefficients));
        store(transpose(inverse_pass::<{ (CONST_BITS + PASS1_BITS + 3) as i32 }>(transpose(columns))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_forward(samples: &[i32; 64]) -> [f64; 64] {
        let basis = |k: usize, n: usize| {
            let scale = if k == 0 { (1.0f64 / 8.0).sqrt() } else { 0.5 };
            scale * ((std::f64::consts::PI * (2 * n + 1) as f64 * k as f64) / 16.0).cos()
        };
        std::array::from_fn(|i| {
            let (v, u) = (i / 8, i % 8);
            let mut sum = 0.0;
            for y in 0..8 {
                for x in 0..8 {
                    sum += basis(v, y) * basis(u, x) * samples[y * 8 + x] as f64;
                }
            }
            sum
        })
    }

    fn random_block(seed: &mut u32) -> [i32; 64] {
        std::array::from_fn(|_| {
            *seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (*seed >> 16) as i32 % 511 - 255
        })
    }

    #[test]
    fn the_forward_transform_is_the_orthonormal_dct_to_within_rounding() {
        let mut seed = 1;
        for _ in 0..1000 {
            let samples = random_block(&mut seed);
            let exact = reference_forward(&samples);
            for (a, b) in forward(&samples).iter().zip(&exact) {
                assert!((*a as f64 - b).abs() <= 1.0, "{a} for {b}");
            }
        }
    }

    #[test]
    fn inverts_the_forward_transform_to_within_a_level() {
        let mut seed = 12345;
        for _ in 0..1000 {
            let samples = random_block(&mut seed);
            let back = inverse(&forward(&samples));
            for (a, b) in samples.iter().zip(&back) {
                assert!((a - b).abs() <= 1, "{a} came back as {b}");
            }
        }
    }

    #[test]
    fn the_simd_transforms_match_the_portable_ones() {
        let mut seed = 99;
        for _ in 0..10000 {
            let samples = random_block(&mut seed);
            assert_eq!(forward(&samples), portable::forward(&samples));
            let coefficients = random_block(&mut seed).map(|c| c * 8);
            assert_eq!(inverse(&coefficients), portable::inverse(&coefficients));
        }
    }

    #[test]
    fn a_flat_block_is_all_dc() {
        let coefficients = forward(&[100; 64]);
        assert_eq!(coefficients[0], 800);
        assert!(coefficients[1..].iter().all(|&c| c == 0));
        assert_eq!(inverse(&coefficients), [100; 64]);
    }
}
