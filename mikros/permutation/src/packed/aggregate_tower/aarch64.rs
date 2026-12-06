//! Fold four K32 weight coordinates without moving their product sums
//! out of the vector registers until the low block is complete.

mod even_odd;

pub(in crate::packed) use even_odd::EvenOddWeights;
pub(super) use even_odd::first_six_by_parity;

use super::FourWeights;
use std::arch::aarch64::*;
use std::mem::transmute;

fn columns<const WIDTH: usize, const COUNT: usize>(
    rows: &[[[[u8; 4]; WIDTH]; 4]],
    weights: &[FourWeights],
    first: usize,
) -> [[u64; 4]; COUNT] {
    debug_assert!(first + COUNT <= WIDTH && rows.len() == weights.len());
    // SAFETY: this module targets AES/PMULL, and the two loads cover
    // exactly one row's coordinates in each group of four.
    unsafe {
        let zero = vdupq_n_u64(0);
        let mut sums = [[zero; 2]; COUNT];
        for (rows, weights) in rows.iter().zip(weights) {
            for (i, row) in rows.iter().enumerate() {
                let weight = weights
                    .pairs
                    .each_ref()
                    .map(|pair| vld1q_u64(pair.as_ptr().add(2 * i)));
                for (j, sum) in sums.iter_mut().enumerate() {
                    let a = u64::from(u32::from_le_bytes(row[first + j]));
                    let aa = vreinterpretq_p64_u64(vdupq_n_u64(a));
                    for (sum, w) in sum.iter_mut().zip(weight) {
                        let lo =
                            transmute::<u128, uint64x2_t>(vmull_p64(a, vgetq_lane_u64::<0>(w)));
                        let hi = transmute::<u128, uint64x2_t>(vmull_high_p64(
                            aa,
                            vreinterpretq_p64_u64(w),
                        ));
                        *sum = veorq_u64(*sum, vzip1q_u64(lo, hi));
                    }
                }
            }
        }
        // All independent 32×32 carryless products fit their 64-bit lanes.
        sums.map(|sum| transmute::<[uint64x2_t; 2], [u64; 4]>(sum))
    }
}

pub(super) fn aggregate<const WIDTH: usize>(
    bytes: &[u8],
    weights: &[FourWeights],
    out: &mut [[u64; 4]],
) {
    let (values, _) = bytes.as_chunks::<4>();
    let (rows, _) = values.as_chunks::<WIDTH>();
    let (groups, _) = rows.as_chunks::<4>();
    for (group, out) in out.chunks_exact_mut(4).enumerate() {
        out.copy_from_slice(&columns::<WIDTH, 4>(groups, weights, 4 * group));
    }
}
