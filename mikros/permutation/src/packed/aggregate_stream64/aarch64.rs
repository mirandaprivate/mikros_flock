//! K64 permutation row products, with reduction deferred to the end of a block.

use super::{Coordinates, FastField, Polys, SplitEqGhash};
use crate::packed::small_samples::write_parent64;
use flock_field::F128;
use rayon::prelude::*;
use std::arch::aarch64::*;
use std::mem::transmute;

type Products = [[u128; 2]; 5];

/// The bottom extension sumcheck already evaluated the two parent columns.
/// The remaining quotient is the weighted dot product of the K64 slopes.
pub(in crate::packed) fn quotient_pair(leaves: [&Polys; 2], point: &[F128]) -> [Vec<F128>; 2] {
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    let tower = Coordinates::shared();
    let weights: Vec<_> = eq
        .lo
        .iter()
        .map(|&weight| tower.coordinates(weight))
        .collect();
    let block_bytes = 32 * weights.len();
    for side in leaves {
        assert_eq!(side.bytes.len(), block_bytes * eq.hi.len());
    }
    let total = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|(_, weight)| !weight.is_zero())
        .fold(
            || [F128::ZERO; 2],
            |mut sums, (block, &weight)| {
                let range = block * block_bytes..(block + 1) * block_bytes;
                for (side, sum) in leaves.iter().zip(&mut sums) {
                    let [lo, hi] = fold_quotient(&side.bytes[range.clone()], &weights);
                    let value = tower.compose(lo) + tower.x64 * tower.compose(hi);
                    *sum += value * weight;
                }
                sums
            },
        )
        .reduce(|| [F128::ZERO; 2], |[a, b], [c, d]| [a + c, b + d]);
    total.map(|value| vec![value])
}

fn fold_quotient(bytes: &[u8], weights: &[[u64; 2]]) -> [[u128; 2]; 2] {
    // SAFETY: This module enables PMULL. Each row consists of four full
    // coefficients, and each 128-bit vector weight has two K64 coordinates.
    unsafe {
        let zero = vdupq_n_u64(0);
        let mut result = [[zero; 2]; 2];
        for (row, weight) in bytes.as_chunks::<32>().0.iter().zip(weights) {
            let slopes = |side| {
                let words = vld1q_u64(row.as_ptr().add(side).cast());
                vgetq_lane_u64::<0>(veorq_u64(words, vextq_u64::<1>(words, words)))
            };
            let raw = multiply(slopes(0), slopes(16));
            let w = vld1q_u64(weight.as_ptr());
            let [first, second] = &mut result;
            let accumulate = |dst: &mut [uint64x2_t; 2], x| {
                let low = multiply(x, vgetq_lane_u64::<0>(w));
                let high = vmull_high_p64(
                    vreinterpretq_p64_u64(vdupq_n_u64(x)),
                    vreinterpretq_p64_u64(w),
                );
                dst[0] = veorq_u64(dst[0], low);
                dst[1] = veorq_u64(dst[1], transmute::<u128, uint64x2_t>(high));
            };
            accumulate(first, vgetq_lane_u64::<0>(raw));
            accumulate(second, vgetq_lane_u64::<1>(raw));
        }
        result.map(|pair| pair.map(|value| transmute::<uint64x2_t, u128>(value)))
    }
}

pub(in crate::packed) fn prepare_parents(prev: &Polys, field: &FastField, active: usize) -> Polys {
    let count = prev.count / 2;
    let stride = 16;
    let active_bytes = active * stride;
    let mut bytes = Polys::k64_buffer(count * stride);
    bytes[active_bytes..].fill(0);
    let complete_bytes = active_bytes / 32 * 32;
    let (complete, tail) = bytes[..active_bytes].split_at_mut(complete_bytes);
    let (modulus, reciprocal) = field.reduction_constants64();
    let input = &prev.bytes[..complete_bytes];
    if rayon::current_num_threads() == 1 || complete_bytes < 32 * 1024 {
        prepare_complete_rows(input, complete, modulus, reciprocal);
    } else {
        complete
            .par_chunks_mut(32 * 1024)
            .zip(input.par_chunks(32 * 1024))
            .for_each(|(out, input)| prepare_complete_rows(input, out, modulus, reciprocal));
    }
    if !tail.is_empty() {
        let a = complete_bytes;
        write_parent64(
            &prev.bytes[a..a + 8],
            &prev.bytes[a + 16..a + 24],
            tail,
            field,
        );
    }
    Polys {
        count,
        degree: 2,
        bits: 64,
        stride,
        bytes,
    }
}

fn prepare_complete_rows(src: &[u8], dst: &mut [u8], modulus: u64, reciprocal: u64) {
    // SAFETY: both loops traverse complete 32-byte rows and use unaligned
    // vector loads/stores. The module enables AES/PMULL.
    unsafe {
        for (src, dst) in src
            .as_chunks::<32>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<32>().0)
        {
            let a = vld1q_u64(src.as_ptr().cast());
            let b = vld1q_u64(src.as_ptr().add(16).cast());
            let slopes = veorq_u64(a, b);
            let p0 = multiply(vgetq_lane_u64::<0>(a), vgetq_lane_u64::<0>(b));
            let p1 = multiply(vgetq_lane_u64::<1>(a), vgetq_lane_u64::<1>(b));
            let residue = |product| {
                let high = vgetq_lane_u64::<1>(product);
                // Reciprocal reduction as in FastField; the low word is the remainder.
                let q = high ^ vgetq_lane_u64::<1>(multiply(high, reciprocal));
                veorq_u64(product, multiply(q, modulus))
            };
            let products = vzip1q_u64(residue(p0), residue(p1));
            vst1q_u64(dst.as_mut_ptr().cast(), vzip1q_u64(products, slopes));
            vst1q_u64(
                dst.as_mut_ptr().add(16).cast(),
                vzip2q_u64(products, slopes),
            );
        }
    }
}

pub(super) fn block(
    leaves: &[u8],
    parents: Option<&[u8]>,
    weights: &[[u64; 2]],
) -> (Products, Products) {
    assert_eq!(leaves.len(), 32 * weights.len());
    if let Some(parents) = parents {
        assert_eq!(parents.len(), leaves.len());
        aggregate::<true>(leaves, parents, weights)
    } else {
        aggregate::<false>(leaves, &[], weights)
    }
}

fn aggregate<const PREPARED: bool>(
    leaves: &[u8],
    parents: &[u8],
    weights: &[[u64; 2]],
) -> (Products, Products) {
    // SAFETY: the target enables AES/PMULL, and every load reads a full
    // 16-byte half of its leaf or parent row with unaligned access.
    unsafe {
        let zero = vdupq_n_u64(0);
        let mut sums = [[zero; 2]; 5];
        let mut high = [[zero; 2]; 5];
        for (row, (leaves, &[lo, hi])) in leaves.as_chunks::<32>().0.iter().zip(weights).enumerate()
        {
            let a = vld1q_u64(leaves.as_ptr().cast());
            let b = vld1q_u64(leaves.as_ptr().add(16).cast());
            let a0 = vgetq_lane_u64::<0>(a);
            let a1 = vgetq_lane_u64::<1>(a);
            let b0 = vgetq_lane_u64::<0>(b);
            let b1 = vgetq_lane_u64::<1>(b);
            if PREPARED {
                let p = parents.as_ptr().add(32 * row);
                let p0 = vld1q_u64(p.cast());
                let p1 = vld1q_u64(p.add(16).cast());
                accumulate(&mut sums[0], vgetq_lane_u64::<0>(p0), lo, hi);
                accumulate(&mut sums[1], vgetq_lane_u64::<1>(p0), lo, hi);
                accumulate(&mut sums[2], vgetq_lane_u64::<0>(p1), lo, hi);
                accumulate(&mut sums[3], vgetq_lane_u64::<1>(p1), lo, hi);
            } else {
                let p0 = multiply(a0, b0);
                let p1 = multiply(a1, b1);
                accumulate_product(&mut sums[0], &mut high[0], p0, lo, hi);
                accumulate(&mut sums[1], a0 ^ b0, lo, hi);
                accumulate_product(&mut sums[2], &mut high[2], p1, lo, hi);
                accumulate(&mut sums[3], a1 ^ b1, lo, hi);
            }
            let quotient = multiply(a0 ^ a1, b0 ^ b1);
            accumulate_product(&mut sums[4], &mut high[4], quotient, lo, hi);
        }
        // The vector and integer types have the same two initialized u64 lanes.
        let raw = |v| transmute::<uint64x2_t, u128>(v);
        (
            sums.map(|pair| pair.map(raw)),
            high.map(|pair| pair.map(raw)),
        )
    }
}

#[inline]
fn accumulate_product(
    sums: &mut [uint64x2_t; 2],
    high: &mut [uint64x2_t; 2],
    product: uint64x2_t,
    lo: u64,
    hi: u64,
) {
    // SAFETY: NEON is available, and product contains a complete PMULL result.
    unsafe {
        accumulate(sums, vgetq_lane_u64::<0>(product), lo, hi);
        accumulate(high, vgetq_lane_u64::<1>(product), lo, hi);
    }
}

#[inline]
fn accumulate(sums: &mut [uint64x2_t; 2], value: u64, lo: u64, hi: u64) {
    // SAFETY: the target supplies NEON and PMULL.
    unsafe {
        sums[0] = veorq_u64(sums[0], multiply(value, lo));
        sums[1] = veorq_u64(sums[1], multiply(value, hi));
    }
}

#[inline]
fn multiply(a: u64, b: u64) -> uint64x2_t {
    // SAFETY: PMULL is enabled and the result initializes both u64 lanes.
    unsafe { transmute::<u128, uint64x2_t>(vmull_p64(a, b)) }
}
