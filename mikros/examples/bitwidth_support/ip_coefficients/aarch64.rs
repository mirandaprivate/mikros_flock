//! Widen each source digit and accumulate unreduced correlations with PMULL.

use super::{F128, F256Unreduced};
use core::{arch::aarch64::*, mem::transmute};

const REVERSE_U32: [u8; 16] = [12, 13, 14, 15, 8, 9, 10, 11, 4, 5, 6, 7, 0, 1, 2, 3];

#[inline]
fn spread_u32(word: uint64x2_t) -> [uint64x2_t; 2] {
    // SAFETY: aarch64 includes NEON and every lane of each vector is live.
    unsafe {
        let input = vreinterpretq_u32_u64(word);
        let zero = vdupq_n_u32(0);
        [
            vreinterpretq_u64_u32(vzip1q_u32(input, zero)),
            vreinterpretq_u64_u32(vzip2q_u32(input, zero)),
        ]
    }
}

#[inline]
fn multiply(a: u64, b: u64) -> uint64x2_t {
    // SAFETY: the module is compiled only with AES/PMULL enabled. Both
    // representations contain the same 128 result bits.
    unsafe { transmute::<u128, uint64x2_t>(vmull_p64(a, b)) }
}

pub(super) fn accumulate<const B: usize>(a: &[F128], b: &[F128]) -> [F256Unreduced; 3] {
    debug_assert!(B == 32 || B == 64);
    // SAFETY: target features are enabled for this module. Vector loads read
    // exactly one initialized F128, and the constant shuffle reads 16 bytes.
    unsafe {
        let zero = vdupq_n_u64(0);
        let mut sums = [[zero; 3]; 3];
        let order = vld1q_u8(REVERSE_U32.as_ptr());
        for (a, b) in a.iter().zip(b) {
            let av = vld1q_u64((a as *const F128).cast());
            let bv = vld1q_u64((b as *const F128).cast());
            if B == 64 {
                let (a0, a1) = (vgetq_lane_u64::<0>(av), vgetq_lane_u64::<1>(av));
                let (b0, b1) = (vgetq_lane_u64::<1>(bv), vgetq_lane_u64::<0>(bv));
                sums[0][0] = veorq_u64(sums[0][0], multiply(a0, b0));
                sums[1][0] = veorq_u64(sums[1][0], multiply(a0 ^ a1, b0 ^ b1));
                sums[2][0] = veorq_u64(sums[2][0], multiply(a1, b1));
                continue;
            }
            let reversed = vqtbl1q_u8(vreinterpretq_u8_u64(bv), order);
            let [a0, a1] = spread_u32(av);
            let [b0, b1] = spread_u32(vreinterpretq_u64_u8(reversed));
            for (acc, (a, b)) in
                sums.iter_mut()
                    .zip([(a0, b0), (veorq_u64(a0, a1), veorq_u64(b0, b1)), (a1, b1)])
            {
                let (a0, a1) = (vgetq_lane_u64::<0>(a), vgetq_lane_u64::<1>(a));
                let (b0, b1) = (vgetq_lane_u64::<0>(b), vgetq_lane_u64::<1>(b));
                acc[0] = veorq_u64(acc[0], multiply(a0, b0));
                acc[1] = veorq_u64(acc[1], multiply(a1, b1));
                acc[2] = veorq_u64(acc[2], multiply(a0 ^ a1, b0 ^ b1));
            }
        }
        sums.map(|[lo, hi, mixed]| {
            let cross = veorq_u64(veorq_u64(lo, hi), mixed);
            let [r0, r1] = transmute::<uint64x2_t, [u64; 2]>(lo);
            if B == 64 {
                return F256Unreduced {
                    r0,
                    r1,
                    r2: 0,
                    r3: 0,
                };
            }
            let [r2, r3] = transmute::<uint64x2_t, [u64; 2]>(hi);
            let [c0, c1] = transmute::<uint64x2_t, [u64; 2]>(cross);
            F256Unreduced {
                r0,
                r1: r1 ^ c0,
                r2: r2 ^ c1,
                r3,
            }
        })
    }
}
