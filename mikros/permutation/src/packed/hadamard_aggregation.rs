//! Reuse the packed grand-product leaf kernels for actual-subfield Hadamard.
#[cfg(target_arch = "x86_64")]
use super::small_samples::tower_aggregation;
use super::{
    aggregate_samples::accumulate_factored, aggregate_stream32, aggregate_stream64, domain,
    subbyte_interpolation::Plan,
};
use crate::field::raw;
use flock_core::{pcs::functional::row_weights, zerocheck::univariate_skip::SplitEqGhash};
use flock_field::F128;
use std::sync::OnceLock;

#[cfg(target_arch = "aarch64")]
mod aarch64;

fn plan(bits: usize) -> Option<&'static Plan> {
    static PLANS: [OnceLock<Option<Plan>>; 2] = [const { OnceLock::new() }; 2];
    let index = match bits {
        2 => 0,
        4 => 1,
        _ => return None,
    };
    PLANS[index]
        .get_or_init(|| {
            if !Plan::native_hadamard_available(bits) {
                return None;
            }
            Some(Plan::new(bits, domain(bits).ok()?.as_ref()))
        })
        .as_ref()
}

/// Initialize the public arithmetic tables for the wide Hadamard certificate.
pub fn warmup_hadamard_wide(bits: usize) {
    match bits {
        32 => aggregate_stream32::warmup_hadamard(),
        64 => aggregate_stream64::warmup_hadamard(),
        _ => (),
    }
}

/// Return the weighted column claims and monomial quotient coefficients.
/// The scalar backend can interpolate the same quotient from supplementary
/// evaluations when the native wide kernels are unavailable.
pub fn hadamard_wide_certificate(
    a: &[F128],
    b: &[F128],
    bits: usize,
    rows: &[[F128; 2]],
) -> Option<(Vec<F128>, Vec<F128>)> {
    match bits {
        32 => aggregate_stream32::hadamard(a, b, rows, domain(bits).ok()?.as_ref()),
        64 => {
            let [c0, c1, h0, _, _] = aggregate_stream64::hadamard::<false>(a, b, &[], rows)?;
            Some((vec![c0, c1], vec![h0]))
        }
        _ => None,
    }
}

/// Produce the K64 certificate and independently aggregate both supplied
/// output columns in the same scan. The caller checks their projection using
/// the transcript's column weights.
pub fn hadamard_k64_certificate_with_output(
    a: &[F128],
    b: &[F128],
    c: &[F128],
    rows: &[[F128; 2]],
) -> Option<[F128; 5]> {
    aggregate_stream64::hadamard::<true>(a, b, c, rows)
}

/// Precompute public interpolation and tower-basis tables for Hadamard.
pub fn warmup_hadamard_small(bits: usize) {
    #[cfg(target_arch = "aarch64")]
    aarch64::warmup(bits);
    #[cfg(target_arch = "x86_64")]
    if matches!(bits, 8 | 16) {
        tower_aggregation::warmup_hadamard(&domain(bits).expect("Hadamard field width"));
    }
    if plan(bits).is_some() {
        super::subbyte_weight_tower::Accumulator::new(0);
    }
}

/// Sum the weighted pointwise products of two packed source interpolants.
///
/// Each word packs `128 / bits` consecutive polynomial-basis coordinates.
/// Row factors are arbitrary low-bit-first pairs, so neither normalization
/// nor inversion of a row factor is required. The result contains products
/// at nodes `0..kappa`, followed by samples at `kappa..2*kappa-1`, in
/// ascending node order. A `None` result lets the caller use its portable
/// kernel for widths, shapes and processors outside the native path.
pub fn hadamard_small_evaluations(
    a: &[F128],
    b: &[F128],
    bits: usize,
    rows: &[[F128; 2]],
) -> Option<Vec<F128>> {
    if a.len() != b.len() || !a.len().is_power_of_two() || rows.len() != a.len().ilog2() as usize {
        return None;
    }
    #[cfg(target_arch = "aarch64")]
    if matches!(bits, 2 | 4 | 8 | 16) {
        return aarch64::evaluations(a, b, bits, rows);
    }
    #[cfg(target_arch = "x86_64")]
    if matches!(bits, 8 | 16) {
        return tower_aggregation::hadamard(a, b, rows, domain(bits).ok()?.as_ref());
    }
    let plan = plan(bits)?;
    let worker_bits = rayon::current_num_threads().next_power_of_two().ilog2() as usize;
    let n_hi = worker_bits
        .min(rows.len().saturating_sub(6))
        .max(rows.len().saturating_sub(10));
    let n_lo = rows.len() - n_hi;
    let weights = SplitEqGhash {
        n_hi,
        n_lo,
        lo: row_weights(&rows[..n_lo]),
        hi: row_weights(&rows[n_lo..]),
    };
    let count = 2 * (128 / bits);
    let mut sums = accumulate_factored(
        &weights,
        count,
        true,
        || [0u8; 128],
        |result, row| {
            let mut inputs = [0; 32];
            inputs[..16].copy_from_slice(&raw(a[row]).to_le_bytes());
            inputs[16..].copy_from_slice(&raw(b[row]).to_le_bytes());
            let result = &mut result[..count];
            plan.native_hadamard_products(&inputs, result);
            result
        },
    );
    sums.pop();
    Some(sums)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::from_raw;

    #[test]
    fn native_hadamard_agrees_with_direct_interpolation_and_arbitrary_weights() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for bits in [2, 4, 8, 16] {
            if !cfg!(target_arch = "aarch64") && plan(bits).is_none() {
                continue;
            }
            let domain = domain(bits).unwrap();
            let kappa = domain.kappa;
            let mask = domain.base.base.mask();
            let source = |seed: u64| {
                (0..256u64)
                    .map(|i| {
                        let lo = (i ^ seed).wrapping_mul(0x94d0_49bb_1331_11eb);
                        let hi = (lo ^ lo.rotate_left(11)).wrapping_mul(0xd134_2543_de82_ef95);
                        F128::new(lo, hi)
                    })
                    .collect::<Vec<_>>()
            };
            let a = source(51);
            let b = source(24);
            for sparse in [false, true] {
                let mut rows = std::array::from_fn::<_, 8, _>(|i| {
                    let i = i as u64;
                    [F128::new(3 * i + 72, 91 + i), F128::new(28 - i, 41 * i)]
                });
                if sparse {
                    rows[0] = [F128::ZERO, from_raw(0x37)];
                    rows[4] = [rows[4][0]; 2];
                }
                let mut expected = vec![F128::ZERO; 2 * kappa - 1];
                for (row, (a, b)) in a.iter().zip(&b).enumerate() {
                    let weight = rows
                        .iter()
                        .enumerate()
                        .fold(F128::ONE, |weight, (i, pair)| weight * pair[(row >> i) & 1]);
                    let coordinate =
                        |word: F128, column| domain.lift((raw(word) >> (bits * column)) & mask);
                    for (column, value) in expected[..kappa].iter_mut().enumerate() {
                        let left = coordinate(*a, column);
                        let right = coordinate(*b, column);
                        *value += weight * domain.field.embed(domain.field.multiply(left, right));
                    }
                    for (sample, coefficients) in
                        expected[kappa..].iter_mut().zip(&domain.off_weights)
                    {
                        let interpolate = |word| {
                            coefficients
                                .iter()
                                .enumerate()
                                .fold(0, |value, (column, &scale)| {
                                    value ^ domain.field.multiply(coordinate(word, column), scale)
                                })
                        };
                        let product = domain.field.multiply(interpolate(*a), interpolate(*b));
                        *sample += weight * domain.field.embed(product);
                    }
                }
                let actual = pool.install(|| hadamard_small_evaluations(&a, &b, bits, &rows));
                assert_eq!(actual, Some(expected));
            }
        }
    }
}
