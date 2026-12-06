//! Fold compact subbyte, byte and halfword coefficient rows on AArch64.

use super::{F128, F256Unreduced, FastField, Polys, SplitEqGhash};
use crate::packed::aggregate_kernel::KaratsubaDot;
use crate::packed::aggregate_stream64::Coordinates;
use core::arch::aarch64::*;
use rayon::prelude::*;
use std::sync::OnceLock;

mod subbyte_matrix;

pub(super) const MIN_SUBBYTE_ROWS: usize = 64;

pub(super) fn fold_subbyte_rows(bytes: &[u8], row_bytes: usize, eq: &SplitEqGhash) -> Vec<F128> {
    subbyte_matrix::fold(bytes, row_bytes, eq)
}

/// Evaluate each quartic parent before folding the rows. The four
/// coefficients then share one multiplication by the row weight.
pub(super) fn evaluate_k16_columns<const COUNT: usize>(
    polys: &Polys,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    const COLUMNS: usize = 8;
    const DEGREE: usize = 4;
    const ROW_BYTES: usize = COLUMNS * DEGREE * 2;

    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    let basis: Vec<_> = powers[..DEGREE]
        .iter()
        .flat_map(|&power| field.base.basis().iter().map(move |&b| power * b))
        .collect();
    let tables = crate::field::linear_tables(&basis);
    let tables: &[[[F128; 256]; 2]; DEGREE] = tables.as_chunks::<2>().0.try_into().unwrap();
    let zero = || [F128::ZERO; COUNT];
    let mut columns = polys
        .bytes
        .par_chunks_exact(ROW_BYTES * eq.lo.len())
        .zip_eq(&eq.hi)
        .filter(|(_, high)| !high.is_zero())
        .map(|(block, &high)| {
            // SAFETY: each weight and map entry contains two initialized u64 limbs.
            unsafe {
                let mut products = [KaratsubaDot::zero(); COUNT];
                for (row, weight) in block.as_chunks::<ROW_BYTES>().0.iter().zip(&eq.lo) {
                    let weight = vld1q_u64((weight as *const F128).cast());
                    let cross = veorq_u64(weight, vextq_u64::<1>(weight, weight));
                    for (word, sum) in row.as_chunks::<8>().0.iter().zip(&mut products) {
                        let word = u64::from_le_bytes(*word);
                        let part = |i: usize| {
                            let low = ((word >> (16 * i)) as u8) as usize;
                            let high = ((word >> (16 * i + 8)) as u8) as usize;
                            let lo = vld1q_u64((&tables[i][0][low] as *const F128).cast());
                            let hi = vld1q_u64((&tables[i][1][high] as *const F128).cast());
                            veorq_u64(lo, hi)
                        };
                        let lo = veorq_u64(part(0), part(1));
                        let hi = veorq_u64(part(2), part(3));
                        sum.add(veorq_u64(lo, hi), weight, cross);
                    }
                }
                products.map(|product| product.reduce() * high)
            }
        })
        .reduce(zero, |a, b| std::array::from_fn(|i| a[i] + b[i]));
    // The constant contribution of the monic term is z^4 times the sum
    // of all equality weights, which is one.
    columns
        .iter_mut()
        .for_each(|value| *value += powers[DEGREE]);
    columns.to_vec()
}

pub(super) fn columns<const BYTES: usize, const OMIT_LAST_COEFFICIENT: bool>(
    polys: &Polys,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
    mut top: Option<&mut [F256Unreduced]>,
) -> Vec<F128> {
    let columns = 16 / BYTES;
    // FastField has one canonical embedding for each field degree. The
    // embedded subfield lies entirely in the constant coordinate of F128/K64.
    static EMBEDDING: [OnceLock<[[u64; 256]; 2]>; 2] = [const { OnceLock::new() }; 2];
    let coordinates = Coordinates::shared();
    let embedding = EMBEDDING[BYTES - 1].get_or_init(|| {
        let mut tables = [[0; 256]; 2];
        for (part, table) in tables[..BYTES].iter_mut().enumerate() {
            *table = field.embedding[part].map(|entry| {
                let [lo, hi] = coordinates.coordinates(entry);
                debug_assert_eq!(hi, 0);
                lo
            });
        }
        tables
    });
    // Keep the larger low table on one worker. With more workers, leave
    // enough high blocks to share the independent dot products.
    let worker_bits = rayon::current_num_threads().next_power_of_two().ilog2() as usize;
    let low_bits = point.len().saturating_sub(worker_bits).clamp(8, 10);
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(low_bits));
    let weights: Vec<_> = eq.lo.iter().map(|&w| coordinates.coordinates(w)).collect();
    let row_bytes = columns * polys.stride;
    let coefficient_count = row_bytes / BYTES;
    debug_assert_eq!(polys.bits, 8 * BYTES);
    debug_assert_eq!(polys.stride, BYTES * polys.degree);
    let zeros = || vec![F128::ZERO; coefficient_count];
    let coefficients = polys
        .bytes
        .par_chunks_exact(row_bytes * weights.len())
        .zip_eq(&eq.hi)
        .fold(zeros, |mut sums, (block, &high)| {
            if !high.is_zero() {
                let count = coefficient_count - usize::from(OMIT_LAST_COEFFICIENT);
                let (stripes, remainder) = sums[..count].as_chunks_mut::<4>();
                for (stripe, out) in stripes.iter_mut().enumerate() {
                    let folded = fold_stripe::<BYTES, 4>(
                        block,
                        row_bytes,
                        stripe * 4 * BYTES,
                        &weights,
                        embedding,
                    );
                    for (dst, value) in out.iter_mut().zip(folded) {
                        *dst += high * coordinates.compose(value);
                    }
                }
                if OMIT_LAST_COEFFICIENT {
                    let folded = fold_stripe::<BYTES, 3>(
                        block,
                        row_bytes,
                        stripes.len() * 4 * BYTES,
                        &weights,
                        embedding,
                    );
                    for (dst, value) in remainder.iter_mut().zip(folded) {
                        *dst += high * coordinates.compose(value);
                    }
                }
            }
            sums
        })
        .reduce(zeros, |mut a, b| {
            for (dst, value) in a.iter_mut().zip(b) {
                *dst += value;
            }
            a
        });
    coefficients
        .chunks_exact(polys.degree)
        .enumerate()
        .map(|(column, coeffs)| {
            if let Some(top) = &mut top {
                top[column] ^= coeffs[polys.degree - 1].mul_unreduced(F128::ONE);
            }
            super::super::evaluate_aggregated_coefficients(coeffs.iter().copied(), powers)
        })
        .collect()
}

fn fold_stripe<const BYTES: usize, const COUNT: usize>(
    block: &[u8],
    row_bytes: usize,
    start: usize,
    weights: &[[u64; 2]],
    embedding: &[[u64; 256]; 2],
) -> [[u128; 2]; COUNT] {
    // SAFETY: each weight holds two u64 lanes. Every stripe covers
    // COUNT coefficients within a complete input row.
    unsafe {
        let mut accum = [[vdupq_n_u64(0); 2]; COUNT];
        for (row, weight) in block.chunks_exact(row_bytes).zip(weights) {
            let w = vld1q_u64(weight.as_ptr());
            let bytes = &row[start..start + COUNT * BYTES];
            for (dst, coefficient) in accum.iter_mut().zip(bytes.chunks_exact(BYTES)) {
                let mut a = embedding[0][coefficient[0] as usize];
                if BYTES == 2 {
                    a ^= embedding[1][coefficient[1] as usize];
                }
                let lo = vmull_p64(a, vgetq_lane_u64::<0>(w));
                let hi = vmull_high_p64(
                    vreinterpretq_p64_u64(vdupq_n_u64(a)),
                    vreinterpretq_p64_u64(w),
                );
                dst[0] = veorq_u64(dst[0], core::mem::transmute::<u128, uint64x2_t>(lo));
                dst[1] = veorq_u64(dst[1], core::mem::transmute::<u128, uint64x2_t>(hi));
            }
        }
        accum.map(|pair| pair.map(|value| core::mem::transmute::<uint64x2_t, u128>(value)))
    }
}
