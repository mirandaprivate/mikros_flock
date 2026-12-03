//! Four degree-one supplementary rows share one weighted SIMD tile.

use super::{Accumulator, CosetPlan, Domain, F128, Polys, SplitEqGhash, coset_words};
use rayon::prelude::*;
use std::arch::x86_64::*;

#[cfg(target_feature = "avx512vbmi")]
pub(super) mod coset;
pub(super) mod coset8;

type BatchWeights = [__m512i; 16];

pub(super) fn leaf_sums(
    prev: &Polys,
    plan: &CosetPlan,
    domain: &Domain,
    norm: u8,
    eq: &SplitEqGhash,
) -> [F128; 16] {
    assert_eq!((prev.bits, prev.degree), (16, 1));
    #[cfg(target_feature = "avx512vbmi")]
    let native = coset::Plan::get(domain, norm);
    let _ = domain;
    weighted_tiles(eq, |start, weights| {
        // SAFETY: The module enables all features used by the kernel, and
        // each tile owns exactly weights.len() * 4 rows.
        unsafe {
            fold_block(
                prev,
                plan,
                norm,
                start,
                weights,
                #[cfg(target_feature = "avx512vbmi")]
                native,
            )
        }
    })
}

pub(super) fn leaf_sums_k8(prev: &Polys, domain: &Domain, eq: &SplitEqGhash) -> [F128; 16] {
    assert_eq!((prev.bits, prev.degree, domain.kappa), (8, 1, 16));
    let plan = coset8::Plan::get(domain);
    weighted_tiles(eq, |start, weights| {
        // SAFETY: The module is compiled only with GFNI and AVX-512F/BW.
        unsafe { fold_k8_block(prev, plan, start, weights) }
    })
}

pub(super) fn warmup_hadamard8(domain: &Domain) {
    coset8::Plan::get(domain);
}

pub(super) fn hadamard8(a: &[F128], b: &[F128], eq: &SplitEqGhash, domain: &Domain) -> Vec<F128> {
    let plan = coset8::Plan::get(domain);
    let sums = weighted_tiles(eq, |start, weights| {
        // SAFETY: The module is compiled with GFNI and AVX-512F/BW.
        unsafe {
            fold_hadamard(a, b, start, weights, |a, b| {
                let a = _mm512_loadu_si512(a.as_ptr().cast());
                let b = _mm512_loadu_si512(b.as_ptr().cast());
                (
                    _mm512_gf2p8mul_epi8(a, b),
                    _mm512_gf2p8mul_epi8(plan.transform(a), plan.transform(b)),
                )
            })
        }
    });
    sums[..31].to_vec()
}

#[cfg(target_feature = "avx512vbmi")]
pub(super) fn hadamard16(
    a: &[F128],
    b: &[F128],
    eq: &SplitEqGhash,
    domain: &Domain,
    theta: F128,
    norm: u8,
) -> Option<Vec<F128>> {
    let plan = coset::Plan::get(domain, norm)?;
    let sums = weighted_tiles(eq, |start, weights| {
        // SAFETY: The module is compiled with GFNI and AVX-512F/BW, and
        // this function additionally requires VBMI at build time.
        unsafe {
            let norm = _mm512_set1_epi8(norm as i8);
            fold_hadamard(a, b, start, weights, |a, b| {
                let (a, a_coset) = plan.hadamard_rows(a);
                let (b, b_coset) = plan.hadamard_rows(b);
                (
                    multiply_tower16(a, b, norm),
                    multiply_tower16(a_coset, b_coset, norm),
                )
            })
        }
    });
    Some(
        (0..8)
            .map(|i| sums[i] + theta * sums[8 + i])
            .chain((0..7).map(|i| sums[16 + i] + theta * sums[24 + i]))
            .collect(),
    )
}

fn weighted_tiles<const N: usize>(
    eq: &SplitEqGhash,
    fold_tile: impl Fn(usize, &[BatchWeights]) -> [F128; N] + Sync,
) -> [F128; N] {
    assert!(eq.lo.len().is_multiple_of(4));
    // SAFETY: This module is compiled only when the required SIMD features
    // are enabled, and the low table contains complete groups of four.
    let weights = unsafe { prepare_weights(&eq.lo) };
    let rows = eq.lo.len();
    let zero = || [F128::ZERO; N];
    eq.hi
        .par_iter()
        .enumerate()
        .filter(|&(_, high)| !high.is_zero())
        .map(|(block, &high)| {
            let mut sums = fold_tile(block * rows, &weights);
            for value in &mut sums {
                *value *= high;
            }
            sums
        })
        .reduce(zero, |mut left, right| {
            for (sum, value) in left.iter_mut().zip(right) {
                *sum += value;
            }
            left
        })
}

#[target_feature(enable = "gfni,avx512f,avx512bw")]
fn fold_hadamard(
    a: &[F128],
    b: &[F128],
    start: usize,
    weights: &[BatchWeights],
    products: impl Fn(&[F128; 4], &[F128; 4]) -> (__m512i, __m512i),
) -> [F128; 32] {
    let end = start + 4 * weights.len();
    let a = a[start..end].as_chunks::<4>().0;
    let b = b[start..end].as_chunks::<4>().0;
    let mut ordinary = [_mm512_setzero_si512(); 16];
    let mut supplementary = [_mm512_setzero_si512(); 16];
    for ((a, b), weights) in a.iter().zip(b).zip(weights) {
        let (product, coset_product) = products(a, b);
        for ((ordinary, supplementary), &weight) in
            ordinary.iter_mut().zip(&mut supplementary).zip(weights)
        {
            *ordinary = _mm512_xor_si512(*ordinary, _mm512_gf2p8mul_epi8(product, weight));
            *supplementary =
                _mm512_xor_si512(*supplementary, _mm512_gf2p8mul_epi8(coset_product, weight));
        }
    }
    let mut sums = [F128::ZERO; 32];
    sums[..16].copy_from_slice(&finish(ordinary));
    sums[16..].copy_from_slice(&finish(supplementary));
    sums
}

#[target_feature(enable = "gfni,avx512f,avx512bw")]
fn prepare_weights(weights: &[F128]) -> Vec<BatchWeights> {
    weights
        .as_chunks::<4>()
        .0
        .iter()
        .map(|batch| {
            let coordinates = batch.map(Accumulator::weight_coordinates);
            std::array::from_fn(|i| {
                let [a, b, c, d] = coordinates.map(|row| i64::from_le_bytes([row[i]; 8]));
                _mm512_setr_epi64(a, a, b, b, c, c, d, d)
            })
        })
        .collect()
}

#[target_feature(enable = "gfni,avx512f,avx512bw")]
fn fold_block(
    prev: &Polys,
    plan: &CosetPlan,
    norm: u8,
    start: usize,
    weights: &[BatchWeights],
    #[cfg(target_feature = "avx512vbmi")] native: Option<&coset::Plan>,
) -> [F128; 16] {
    let norm = _mm512_set1_epi8(norm as i8);
    let mut sums = [_mm512_setzero_si512(); 16];
    for (batch, weights) in weights.iter().enumerate() {
        let scalar = || {
            let mut a = [0u128; 4];
            let mut b = [0u128; 4];
            for lane in 0..4 {
                let [[left], [right]] =
                    coset_words::<2, 1, 2>(prev, 8, start + 4 * batch + lane, plan);
                a[lane] = left;
                b[lane] = right;
            }
            // SAFETY: Both inputs contain exactly 64 initialized bytes.
            unsafe {
                (
                    _mm512_loadu_si512(a.as_ptr().cast()),
                    _mm512_loadu_si512(b.as_ptr().cast()),
                )
            }
        };
        #[cfg(target_feature = "avx512vbmi")]
        let (a, b) = if let Some(plan) = native {
            // SAFETY: The section's build enables all features used by leaves.
            unsafe { plan.leaves(&prev.bytes.as_chunks::<128>().0[start / 4 + batch]) }
        } else {
            scalar()
        };
        #[cfg(not(target_feature = "avx512vbmi"))]
        let (a, b) = scalar();
        let products = multiply_tower16(a, b, norm);
        for (sum, &weight) in sums.iter_mut().zip(weights) {
            *sum = _mm512_xor_si512(*sum, _mm512_gf2p8mul_epi8(products, weight));
        }
    }
    finish(sums)
}

#[inline]
#[target_feature(enable = "gfni,avx512f,avx512bw")]
fn multiply_tower16(a: __m512i, b: __m512i, norm: __m512i) -> __m512i {
    // Each quarter holds separate byte planes in the normalized quadratic tower.
    let swap = |word| _mm512_shuffle_epi32::<0x4e>(word);
    let diagonal = _mm512_gf2p8mul_epi8(a, b);
    let cross = _mm512_gf2p8mul_epi8(_mm512_xor_si512(a, swap(a)), _mm512_xor_si512(b, swap(b)));
    let reduced = _mm512_gf2p8mul_epi8(swap(diagonal), norm);
    _mm512_xor_si512(
        _mm512_unpacklo_epi64(diagonal, diagonal),
        _mm512_unpacklo_epi64(reduced, cross),
    )
}

#[target_feature(enable = "gfni,avx512f,avx512bw")]
fn fold_k8_block(
    prev: &Polys,
    plan: &coset8::Plan,
    start: usize,
    weights: &[BatchWeights],
) -> [F128; 16] {
    let mut sums = [_mm512_setzero_si512(); 16];
    let rows = &prev.bytes.as_chunks::<128>().0[start / 4..][..weights.len()];
    for (rows, weights) in rows.iter().zip(weights) {
        let (a, b) = plan.leaves(rows);
        let products = _mm512_gf2p8mul_epi8(a, b);
        for (sum, &weight) in sums.iter_mut().zip(weights) {
            *sum = _mm512_xor_si512(*sum, _mm512_gf2p8mul_epi8(products, weight));
        }
    }
    finish(sums)
}

#[target_feature(enable = "avx512f")]
fn finish(sums: [__m512i; 16]) -> [F128; 16] {
    let planes: [[u8; 16]; 16] = sums.map(|plane| {
        let mut bytes = [0; 16];
        let folded = _mm_xor_si128(
            _mm_xor_si128(
                _mm512_castsi512_si128(plane),
                _mm512_extracti32x4_epi32::<1>(plane),
            ),
            _mm_xor_si128(
                _mm512_extracti32x4_epi32::<2>(plane),
                _mm512_extracti32x4_epi32::<3>(plane),
            ),
        );
        // SAFETY: The store writes one vector to a complete output array.
        unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), folded) };
        bytes
    });
    std::array::from_fn(|sample| {
        Accumulator::from_weight_coordinates(planes.map(|plane| plane[sample]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::{FastField, from_raw, raw};
    use flock_core::pcs::functional::row_weights;

    #[test]
    fn hadamard_matches_weighted_scalar_samples() {
        let value = |i: usize| {
            from_raw(((i + 1) as u128).wrapping_mul(0xa595_22ac_0013_5348_f125_d0be_a629_3a89))
        };
        for bits in [8, 16] {
            if bits == 16 && !cfg!(target_feature = "avx512vbmi") {
                continue;
            }
            let domain = Domain::new(FastField::for_width(bits).unwrap());
            let a: Vec<_> = (0..512).map(value).collect();
            let b: Vec<_> = (512..1024).map(|i| value(i) + value(i >> 2)).collect();
            let mut rows: Vec<_> = (0..9).map(|i| [value(2 * i), value(2 * i + 1)]).collect();
            rows[4][0] = rows[4][1];
            rows[6][1] = F128::ZERO;
            let got = super::super::hadamard(&a, &b, &rows, &domain)
                .expect("native Hadamard aggregation supports 8- and 16-bit inputs");

            let mut expected = vec![F128::ZERO; 2 * domain.kappa - 1];
            let mask = (1u128 << bits) - 1;
            for ((&a, &b), weight) in a.iter().zip(&b).zip(row_weights(&rows)) {
                let extract = |x: F128, j| (raw(x) >> (bits * j)) & mask;
                for j in 0..domain.kappa {
                    let product = domain.base.multiply(extract(a, j), extract(b, j));
                    expected[j] += weight * domain.base.embed(product);
                }
                let evaluate = |x: F128, coefficients: &[u128]| {
                    coefficients.iter().enumerate().fold(0, |sum, (j, &c)| {
                        sum ^ domain.field.multiply(extract(x, j), c)
                    })
                };
                for (sum, coefficients) in
                    expected[domain.kappa..].iter_mut().zip(&domain.off_weights)
                {
                    let product = domain
                        .field
                        .multiply(evaluate(a, coefficients), evaluate(b, coefficients));
                    *sum += weight * domain.field.embed(product);
                }
            }
            assert_eq!(got, expected, "{bits} bits");
        }
    }
}
