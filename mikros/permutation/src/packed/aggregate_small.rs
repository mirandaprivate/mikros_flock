//! Aggregate compact byte and halfword coefficients without inflating the input.
use super::{Polys, small_samples::transpose_sample_stripe};
use crate::field::{FastField, from_raw};
use flock_core::{
    pcs::ring_switch::{fold_1b_rows_split_interleaved_2way, fold_1b_rows_split_strided},
    zerocheck::univariate_skip::{SplitEqGhash, build_eq},
};
use flock_field::{F128, F256Unreduced};
use rayon::prelude::*;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
mod aarch64;

pub(super) fn direct(
    polys: &Polys,
    columns: usize,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    let degree = polys.degree;
    let mut sums = vec![F256Unreduced::ZERO; columns];
    let mut scales = vec![F128::ZERO; degree];
    let coeff_bytes = polys.bits / 8;
    for (row, weight) in polys
        .bytes
        .chunks_exact(columns * polys.stride)
        .zip(build_eq(point))
    {
        for (scale, &power) in scales.iter_mut().zip(powers) {
            *scale = weight * power;
        }
        for (sum, poly) in sums.iter_mut().zip(row.chunks_exact(polys.stride)) {
            for (raw, &scale) in poly.chunks_exact(coeff_bytes).zip(&scales) {
                let mut value = field.embedding[0][raw[0] as usize];
                if coeff_bytes == 2 {
                    value += field.embedding[1][raw[1] as usize];
                }
                *sum ^= value.mul_unreduced(scale);
            }
        }
    }
    sums.into_iter()
        .map(|sum| powers[degree] + sum.reduce())
        .collect()
}

/// Fold the bit planes by subsets of row weights before applying their
/// extension-field basis and evaluation powers.
pub(super) fn bit_planes(
    polys: &Polys,
    columns: usize,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    bit_planes_with_top(polys, columns, field, point, powers, None)
}

/// Include the highest stored coefficient of each parent column. The same
/// folded bit planes already used for evaluation at Z provide these values.
pub(super) fn bit_planes_with_top(
    polys: &Polys,
    columns: usize,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
    mut top: Option<&mut [F256Unreduced]>,
) -> Vec<F128> {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if polys.bits == 16 && field.base.bits == 16 && columns == 8 && point.len() >= 9 {
        if polys.degree == 4 && top.is_none() {
            return aarch64::evaluate_k16_columns::<8>(polys, field, point, powers);
        }
        return aarch64::columns::<2, false>(polys, field, point, powers, top);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if polys.bits == 8 && field.base.bits == 8 && columns == 16 && point.len() >= 9 {
        return aarch64::columns::<1, false>(polys, field, point, powers, top);
    }
    let row_bytes = columns * polys.stride;
    let poly_bits = polys.degree * polys.bits;
    let scaled_basis: Vec<_> = powers[..polys.degree]
        .iter()
        .flat_map(|&power| field.base.basis().iter().map(move |&base| base * power))
        .collect();
    let mut sums = vec![F256Unreduced::ZERO; columns];
    fold_bit_tiles(polys, row_bytes, point, |start, weights| {
        let mut bit = start;
        for block in weights.chunks_exact(polys.bits) {
            let col = bit / poly_bits;
            let first = bit % poly_bits;
            for (&weight, &basis) in block.iter().zip(&scaled_basis[first..]) {
                sums[col] ^= weight.mul_unreduced(basis);
            }
            if first + polys.bits == poly_bits
                && let Some(top) = &mut top
            {
                for (&weight, &basis) in block.iter().zip(field.base.basis()) {
                    top[col] ^= weight.mul_unreduced(basis);
                }
            }
            bit += polys.bits;
        }
    });
    sums.into_iter()
        .map(|sum| powers[polys.degree] + sum.reduce())
        .collect()
}

/// Fold the terminal leaf parent without the last linear coefficient.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) fn k16_leaf_columns_short(
    polys: &Polys,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
    top: &mut [F256Unreduced; 8],
) -> Vec<F128> {
    debug_assert_eq!((polys.bits, polys.degree), (16, 2));
    aarch64::columns::<2, true>(polys, field, point, powers, Some(top))
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) fn k16_quartic_columns_short(
    polys: &Polys,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    debug_assert_eq!((polys.bits, polys.degree), (16, 4));
    aarch64::evaluate_k16_columns::<7>(polys, field, point, powers)
}

/// Consume the row-major parent directly. Reuse each subset table across
/// both the high blocks and all coefficient stripes of a row.
fn fold_byte_rows(bytes: &[u8], row_bytes: usize, eq: &SplitEqGhash) -> Vec<F128> {
    debug_assert!(row_bytes.is_multiple_of(8) && eq.lo.len().is_multiple_of(8));
    let block_bytes = row_bytes * eq.lo.len();
    debug_assert_eq!(bytes.len(), block_bytes * eq.hi.len());
    let tables: Vec<_> = eq.lo.chunks_exact(8).map(subset_table).collect();
    let zeros = || vec![F128::ZERO; 8 * row_bytes];
    bytes
        .par_chunks_exact(block_bytes)
        .zip(eq.hi.par_iter())
        .fold(
            || (zeros(), zeros()),
            |(mut inner, mut sums), (block, &weight)| {
                if weight.is_zero() {
                    return (inner, sums);
                }
                inner.fill(F128::ZERO);
                for (group, table) in block.chunks_exact(8 * row_bytes).zip(&tables) {
                    for (stripe, accumulators) in inner.chunks_exact_mut(64).enumerate() {
                        let words = std::array::from_fn(|row| {
                            let offset = row * row_bytes + 8 * stripe;
                            u64::from_le_bytes(group[offset..offset + 8].try_into().unwrap())
                        });
                        let masks = transpose_sample_stripe(&words);
                        for (sum, mask) in accumulators.iter_mut().zip(masks) {
                            *sum += table[mask as usize];
                        }
                    }
                }
                for (sum, &value) in sums.iter_mut().zip(&inner) {
                    *sum += weight * value;
                }
                (inner, sums)
            },
        )
        .map(|(_, sums)| sums)
        .reduce(zeros, |mut sums, other| {
            for (sum, value) in sums.iter_mut().zip(other) {
                *sum += value;
            }
            sums
        })
}

pub(super) fn subset_table(weights: &[F128]) -> [F128; 256] {
    debug_assert!(weights.len() <= 8);
    let mut table = [F128::ZERO; 256];
    for mask in 1usize..1 << weights.len() {
        table[mask] = table[mask & (mask - 1)] + weights[mask.trailing_zeros() as usize];
    }
    table
}

/// Fold compact K1/K2/K4 coefficients in their original bit layout. The
/// embedding only touches the resulting bit-plane sums, once per coefficient.
pub(super) fn subbyte_coefficients(
    polys: &Polys,
    columns: usize,
    field: &FastField,
    point: &[F128],
) -> Vec<F128> {
    debug_assert!(matches!(polys.bits, 1 | 2 | 4));
    let row_bytes = columns * polys.degree * polys.bits / 8;
    let basis = field.base.basis();
    let mut coefficients = Vec::with_capacity(columns * polys.degree);
    fold_bit_tiles(polys, row_bytes, point, |_, weights| {
        for weight in weights.chunks_exact(polys.bits) {
            let mut coefficient = weight[0];
            for (&value, &basis) in weight[1..].iter().zip(&basis[1..]) {
                coefficient += value * basis;
            }
            coefficients.push(coefficient);
        }
    });
    debug_assert_eq!(coefficients.len(), columns * polys.degree);
    coefficients
}

fn fold_bit_tiles(
    polys: &Polys,
    row_bytes: usize,
    point: &[F128],
    mut consume: impl FnMut(usize, &[F128]),
) {
    let native_stripes = matches!(polys.bits, 1 | 2 | 4 | 16)
        && row_bytes.is_multiple_of(32)
        && cfg!(all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "avx512vbmi",
            target_feature = "gfni"
        ));
    let low_bits = if native_stripes {
        // The matrices for 1024 low weights occupy 16 KiB. Reuse them
        // across high blocks, with enough high blocks for the worker pool.
        let worker_bits = rayon::current_num_threads().next_power_of_two().ilog2() as usize;
        point.len().saturating_sub(worker_bits).clamp(8, 10)
    } else {
        8
    };
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(low_bits));
    let strided_bytes = cfg!(any(
        target_arch = "aarch64",
        all(
            target_arch = "x86_64",
            target_feature = "avx2",
            not(all(
                target_feature = "avx512f",
                target_feature = "avx512bw",
                target_feature = "avx512vbmi",
                target_feature = "gfni"
            ))
        )
    ));
    if row_bytes.is_multiple_of(8) && eq.lo.len() >= 32 && strided_bytes {
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        let weights = if matches!(polys.bits, 1 | 2 | 4)
            && eq.lo.len() >= aarch64::MIN_SUBBYTE_ROWS
            && rayon::current_num_threads() == 1
        {
            aarch64::fold_subbyte_rows(&polys.bytes, row_bytes, &eq)
        } else {
            fold_byte_rows(&polys.bytes, row_bytes, &eq)
        };
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        )))]
        let weights = fold_byte_rows(&polys.bytes, row_bytes, &eq);
        consume(0, &weights);
        return;
    }
    fold_bit_tiles_with_weights(
        &polys.bytes,
        row_bytes,
        &eq.lo,
        &eq.hi,
        &mut Vec::new(),
        native_stripes,
        consume,
    );
}

/// Fold one group of consecutive high blocks, using the shared low weights.
fn fold_bit_tiles_with_weights(
    bytes: &[u8],
    row_bytes: usize,
    lo: &[F128],
    hi: &[F128],
    packed: &mut Vec<F128>,
    native_stripes: bool,
    mut consume: impl FnMut(usize, &[F128]),
) {
    debug_assert_eq!(bytes.len(), row_bytes * lo.len() * hi.len());
    #[cfg(target_endian = "little")]
    if native_stripes {
        // SAFETY: F128 is two little-endian u64 words, and every bit
        // pattern is valid. align_to checks the allocation's actual alignment.
        let (prefix, words, suffix) = unsafe { bytes.align_to::<F128>() };
        if prefix.is_empty()
            && suffix.is_empty()
            && let Some(weights) = fold_1b_rows_split_strided(words, row_bytes / 16, lo, hi)
        {
            consume(0, &weights);
            return;
        }
    }
    #[cfg(not(target_endian = "little"))]
    let _ = native_stripes;
    for start in (0..row_bytes).step_by(32) {
        let width = (row_bytes - start).min(32);
        packed.clear();
        for row in bytes.chunks_exact(row_bytes) {
            let mut tile = [0u8; 32];
            tile[..width].copy_from_slice(&row[start..start + width]);
            for word in tile.as_chunks::<16>().0 {
                packed.push(from_raw(u128::from_le_bytes(*word)));
            }
        }
        let (left, right) = fold_1b_rows_split_interleaved_2way(packed, lo, hi);
        let mut bit = start * 8;
        for word in [left.as_slice(), right.as_slice()] {
            let active = (row_bytes * 8 - bit).min(word.len());
            consume(bit, &word[..active]);
            bit += active;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_planes_match_direct_aggregation_across_word_boundaries() {
        for bits in [8, 16] {
            let field = FastField::for_width(bits).unwrap();
            let point: Vec<_> = (1..=9).map(|i| F128::new(i * 0x729, i * 0x9371)).collect();
            let z = F128::new(13, 0xa921);
            for degree in [2, 4, 8, 16] {
                let mut powers = vec![F128::ONE];
                for i in 0..degree {
                    powers.push(powers[i] * z);
                }
                for columns in [128 / bits, 128 / bits - 1] {
                    let polys = Polys::generate(512 * columns, degree, bits, |row, coeff| {
                        for (i, value) in coeff.iter_mut().enumerate() {
                            let seed = (row as u64 * 0x97131 + i as u64 * 0x73)
                                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
                            *value = u128::from(seed ^ (seed >> 31)) & field.base.mask();
                        }
                    });
                    assert_eq!(
                        bit_planes(&polys, columns, field, &point, &powers),
                        direct(&polys, columns, field, &point, &powers)
                    );
                }
            }
        }
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    #[test]
    fn k16_column_fold_preserves_top_with_boolean_weights() {
        let field = FastField::for_width(16).unwrap();
        let point: Vec<_> = (0..11)
            .map(|i| match i {
                0 => F128::ZERO,
                8 | 10 => F128::ONE,
                _ => F128::new(i * 0x729, i * 0x9371),
            })
            .collect();
        let z = F128::new(13, 0xa921);
        let powers = [F128::ONE, z, z.square()];
        let rows = 1 << point.len();
        let cols = 8;
        let polys = Polys::generate_prefix(rows * cols, rows * cols - 11, 2, 16, |node, out| {
            let value = (node as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            out[0] = u128::from(value as u16);
            out[1] = u128::from((value >> 39) as u16);
        });
        let mut top = [F256Unreduced::ZERO; 8];
        let actual = bit_planes_with_top(&polys, cols, field, &point, &powers, Some(&mut top));
        assert_eq!(actual, direct(&polys, cols, field, &point, &powers));
        let weights = build_eq(&point);
        for (column, actual) in top.into_iter().enumerate() {
            let expected = weights
                .iter()
                .enumerate()
                .fold(F128::ZERO, |sum, (row, &weight)| {
                    sum + weight * field.embed(polys.coefficient(row * cols + column, 1))
                });
            assert_eq!(actual.reduce(), expected);
        }
    }

    #[test]
    fn subbyte_planes_match_coefficient_dots() {
        let point: Vec<_> = (1..=10)
            .map(|i| match i {
                9 => F128::ONE,
                _ => F128::new(i * 0x485, i * 0x275),
            })
            .collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let weights = build_eq(&point);
        for bits in [1, 2, 4] {
            let field = FastField::for_width(bits).unwrap();
            let columns = 128 / bits;
            for degree in [2, 4, 8] {
                let polys = Polys::generate(weights.len() * columns, degree, bits, |node, out| {
                    for (coefficient, value) in out.iter_mut().enumerate() {
                        let x = ((node * degree + coefficient) as u64)
                            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        *value = (x ^ (x >> 35)) as u128 & field.base.mask();
                    }
                });
                let actual = pool.install(|| subbyte_coefficients(&polys, columns, field, &point));
                for (index, value) in actual.into_iter().enumerate() {
                    let column = index / degree;
                    let coefficient = index % degree;
                    let expected = weights
                        .iter()
                        .enumerate()
                        .fold(F128::ZERO, |sum, (row, &w)| {
                            sum + w * field
                                .embed(polys.coefficient(row * columns + column, coefficient))
                        });
                    assert_eq!(value, expected);
                }
            }
        }
    }
}
