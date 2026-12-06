//! Register-resident GHASH for weighted dense sumcheck blocks.

use core::arch::aarch64::{
    uint64x2_t, vdupq_n_u64, veorq_u64, vextq_u64, vgetq_lane_u64, vld1q_u64, vmull_p64, vst1q_u64,
    vzip1q_u64, vzip2q_u64,
};
use flock_field::gf2_128::aarch64::{WideNeon, mul_q, wide_mul_unreduced_q};

use super::{DenseInput, F128};

struct Products<const INTERLEAVED: bool>;

impl<const INTERLEAVED: bool> Products<INTERLEAVED> {
    /// Return the two factors at one row. Slice geometry is checked before
    /// the loop so that the loads need no per-row bounds branch.
    #[inline(always)]
    unsafe fn read(a: *const F128, b: *const F128, row: usize) -> (uint64x2_t, uint64x2_t) {
        // SAFETY: the window contains this complete row. In the interleaved
        // case a contains both factors and the unused b pointer is never read.
        unsafe {
            if INTERLEAVED {
                (load(a.add(2 * row)), load(a.add(2 * row + 1)))
            } else {
                (load(a.add(row)), load(b.add(row)))
            }
        }
    }
}

#[inline(always)]
unsafe fn load(value: *const F128) -> uint64x2_t {
    // SAFETY: the pointer designates one initialized F128, with two u64 limbs.
    unsafe { vld1q_u64(value.cast()) }
}

struct FoldMultiplier {
    low: uint64x2_t,
    high: uint64x2_t,
}

impl FoldMultiplier {
    #[inline]
    fn new(r: F128) -> Self {
        let shifted = r * F128::new(0, 1);
        // SAFETY: both loads read complete initialized elements and NEON is
        // part of aarch64. Each vector pairs r's limb with the shifted limb.
        unsafe {
            let r = load(&r);
            let shifted = load(&shifted);
            Self {
                low: vzip1q_u64(r, shifted),
                high: vzip2q_u64(r, shifted),
            }
        }
    }

    #[inline(always)]
    unsafe fn affine(&self, lo: uint64x2_t, hi: uint64x2_t) -> uint64x2_t {
        // SAFETY: all coefficients are initialized and the AArch64 module
        // builds only when PMULL is enabled.
        unsafe {
            let input = veorq_u64(lo, hi);
            let a0 = vgetq_lane_u64::<0>(input);
            let a1 = vgetq_lane_u64::<1>(input);
            let clmul = |a, b| core::mem::transmute::<u128, uint64x2_t>(vmull_p64(a, b));
            // r*a = r*a0 + (r*X^64 mod P)*a1. The four products are
            // independent, and only the high half of p1 needs reduction.
            let product = |r| {
                veorq_u64(
                    clmul(a0, vgetq_lane_u64::<0>(r)),
                    clmul(a1, vgetq_lane_u64::<1>(r)),
                )
            };
            let p0 = product(self.low);
            let p1 = product(self.high);
            let reduced = clmul(vgetq_lane_u64::<1>(p1), 0x87);
            let shifted = vextq_u64::<1>(vdupq_n_u64(0), p1);
            veorq_u64(veorq_u64(lo, p0), veorq_u64(shifted, reduced))
        }
    }
}

#[inline(always)]
unsafe fn accumulate<const RECOVER_ONE: bool>(
    sums: &mut [WideNeon; 3],
    (a0, b0): (uint64x2_t, uint64x2_t),
    (a1, b1): (uint64x2_t, uint64x2_t),
    w: uint64x2_t,
) {
    // SAFETY: all vector operations use the enabled NEON and PMULL features.
    unsafe {
        sums[0].xor_assign(wide_mul_unreduced_q(mul_q(a0, b0), w));
        if !RECOVER_ONE {
            sums[1].xor_assign(wide_mul_unreduced_q(mul_q(a1, b1), w));
        }
        sums[2].xor_assign(wide_mul_unreduced_q(
            mul_q(veorq_u64(a0, a1), veorq_u64(b0, b1)),
            w,
        ));
    }
}

fn dense_message<const INTERLEAVED: bool, const RECOVER_ONE: bool>(
    a: &[F128],
    b: &[F128],
    weights: &[F128],
) -> [F128; 3] {
    // SAFETY: the caller took an exact window of two factor rows per weight.
    unsafe {
        let mut sums = [WideNeon::zero(); 3];
        for (i, w) in weights.iter().enumerate() {
            accumulate::<RECOVER_ONE>(
                &mut sums,
                Products::<INTERLEAVED>::read(a.as_ptr(), b.as_ptr(), 2 * i),
                Products::<INTERLEAVED>::read(a.as_ptr(), b.as_ptr(), 2 * i + 1),
                load(w),
            );
        }
        sums.map(|s| s.reduce())
    }
}

pub(super) fn message<const RECOVER_ONE: bool>(
    input: DenseInput<'_>,
    start: usize,
    weights: &[F128],
) -> [F128; 3] {
    let end = start + weights.len();
    match input {
        DenseInput::Interleaved(values) => {
            dense_message::<true, RECOVER_ONE>(&values[4 * start..4 * end], &[], weights)
        }
        DenseInput::Separate(a, b) => dense_message::<false, RECOVER_ONE>(
            &a[2 * start..2 * end],
            &b[2 * start..2 * end],
            weights,
        ),
    }
}

/// Accumulate the leading quadratic coefficient when the preceding
/// layer's two boundary evaluations supply the endpoint coefficients.
pub(super) fn message_infinity(input: DenseInput<'_>, start: usize, weights: &[F128]) -> F128 {
    let end = start + weights.len();
    match input {
        DenseInput::Interleaved(children) => {
            dense_infinity::<true>(&children[4 * start..4 * end], &[], weights)
        }
        DenseInput::Separate(a, b) => {
            dense_infinity::<false>(&a[2 * start..2 * end], &b[2 * start..2 * end], weights)
        }
    }
}

fn dense_infinity<const INTERLEAVED: bool>(
    a: &[F128],
    b: &[F128],
    weights: &[F128],
) -> F128 {
    // SAFETY: the caller slices exactly two factors per input row for every
    // weight and the module requires PMULL.
    unsafe {
        let mut sum = WideNeon::zero();
        for (i, weight) in weights.iter().enumerate() {
            let (a0, b0) = Products::<INTERLEAVED>::read(a.as_ptr(), b.as_ptr(), 2 * i);
            let (a1, b1) = Products::<INTERLEAVED>::read(a.as_ptr(), b.as_ptr(), 2 * i + 1);
            let a = veorq_u64(a0, a1);
            let b = veorq_u64(b0, b1);
            sum.xor_assign(wide_mul_unreduced_q(mul_q(a, b), load(weight)));
        }
        sum.reduce()
    }
}

fn dense_fold<const INTERLEAVED: bool, const RECOVER_ONE: bool>(
    a: &[F128],
    b: &[F128],
    out_a: &mut [F128],
    out_b: &mut [F128],
    challenge: F128,
    weights: &[F128],
) -> [F128; 3] {
    // SAFETY: the caller sliced both input layouts to four rows per weight
    // and checked two output rows per weight. Each vector store replaces an
    // initialized F128 without aliasing either input or the other witness.
    unsafe {
        let r = FoldMultiplier::new(challenge);
        let mut sums = [WideNeon::zero(); 3];
        for (i, w) in weights.iter().enumerate() {
            let at = |offset| Products::<INTERLEAVED>::read(a.as_ptr(), b.as_ptr(), 4 * i + offset);
            let ((a0, b0), (a1, b1), (a2, b2), (a3, b3)) = (at(0), at(1), at(2), at(3));
            let (a0, a1) = (r.affine(a0, a1), r.affine(a2, a3));
            let (b0, b1) = (r.affine(b0, b1), r.affine(b2, b3));
            vst1q_u64(out_a.as_mut_ptr().add(2 * i).cast(), a0);
            vst1q_u64(out_a.as_mut_ptr().add(2 * i + 1).cast(), a1);
            vst1q_u64(out_b.as_mut_ptr().add(2 * i).cast(), b0);
            vst1q_u64(out_b.as_mut_ptr().add(2 * i + 1).cast(), b1);
            accumulate::<RECOVER_ONE>(&mut sums, (a0, b0), (a1, b1), load(w));
        }
        sums.map(|s| s.reduce())
    }
}

pub(super) fn fold<const RECOVER_ONE: bool>(
    input: DenseInput<'_>,
    start: usize,
    out_a: &mut [F128],
    out_b: &mut [F128],
    r: F128,
    weights: &[F128],
) -> [F128; 3] {
    assert_eq!(out_a.len(), 2 * weights.len());
    assert_eq!(out_a.len(), out_b.len());
    let end = start + out_a.len();
    match input {
        DenseInput::Interleaved(values) => dense_fold::<true, RECOVER_ONE>(
            &values[4 * start..4 * end],
            &[],
            out_a,
            out_b,
            r,
            weights,
        ),
        DenseInput::Separate(a, b) => dense_fold::<false, RECOVER_ONE>(
            &a[2 * start..2 * end],
            &b[2 * start..2 * end],
            out_a,
            out_b,
            r,
            weights,
        ),
    }
}

/// Fold a mutable prefix forward. By the time each destination is written,
/// all four source rows for its message contribution are already in registers.
pub(super) fn fold_in_place<const RECOVER_ONE: bool>(
    a: &mut [F128],
    b: &mut [F128],
    start: usize,
    challenge: F128,
    weights: &[F128],
) -> [F128; 3] {
    assert_eq!(a.len(), b.len());
    assert!(2 * start + 4 * weights.len() <= a.len());
    let (a, b) = (a.as_mut_ptr(), b.as_mut_ptr());
    // SAFETY: both arrays are independently borrowed. Source positions
    // advance twice as fast as the destinations, and the current group is
    // read before any store, so future inputs always retain their values.
    unsafe {
        let r = FoldMultiplier::new(challenge);
        let mut sums = [WideNeon::zero(); 3];
        for (i, w) in weights.iter().enumerate() {
            let dst = start + 2 * i;
            let src = 2 * dst;
            let fold = |values: *mut F128, offset| {
                r.affine(
                    load(values.add(src + offset)),
                    load(values.add(src + offset + 1)),
                )
            };
            let (a0, a1) = (fold(a, 0), fold(a, 2));
            let (b0, b1) = (fold(b, 0), fold(b, 2));
            vst1q_u64(a.add(dst).cast(), a0);
            vst1q_u64(a.add(dst + 1).cast(), a1);
            vst1q_u64(b.add(dst).cast(), b0);
            vst1q_u64(b.add(dst + 1).cast(), b1);
            accumulate::<RECOVER_ONE>(&mut sums, (a0, b0), (a1, b1), load(w));
        }
        sums.map(|s| s.reduce())
    }
}
