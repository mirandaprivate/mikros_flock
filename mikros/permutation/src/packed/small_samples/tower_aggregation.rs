//! Fuse the SIMD supplementary product with tower-coordinate aggregation.
//! Keep the K16 basis conversion in the fixed interpolation table.

use super::{CosetPlan, Domain, Polys, coset_plan, coset_words, simd_products};
use crate::packed::subbyte_weight_tower::Accumulator;
use flock_core::zerocheck::univariate_skip::SplitEqGhash;
use flock_field::F128;
use rayon::prelude::*;
use std::sync::OnceLock;

#[cfg(all(
    target_feature = "gfni",
    target_feature = "avx512f",
    target_feature = "avx512bw"
))]
mod avx512;

#[target_feature(enable = "gfni,ssse3")]
pub(super) fn samples(prev: &Polys, domain: &Domain, point: &[F128], powers: &[F128]) -> Vec<F128> {
    if prev.bits == 8 {
        return aggregate::<1>(
            prev,
            domain,
            point,
            powers,
            coset_plan::<1>(domain),
            F128::ZERO,
            0,
        );
    }
    assert_eq!(prev.bits, 16);
    let (plan, theta, norm) = plan16(domain);
    aggregate::<2>(prev, domain, point, powers, plan, *theta, *norm)
}

#[target_feature(enable = "gfni,ssse3")]
fn plan16(domain: &Domain) -> &'static (CosetPlan, F128, u8) {
    static TABLE: OnceLock<(CosetPlan, F128, u8)> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut plan = CosetPlan::new(domain);
        let (theta, norm) = simd_products::convert_coset_to_tower(&mut plan.maps, domain.field);
        (plan, theta, norm)
    })
}

/// Sum native ordinary and adjacent-coset Hadamard products. Arbitrary
/// tensor factors retain their absolute scale and low-bit-first order.
pub(in crate::packed) fn hadamard(
    a: &[F128],
    b: &[F128],
    rows: &[[F128; 2]],
    domain: &Domain,
) -> Option<Vec<F128>> {
    #[cfg(all(
        target_feature = "gfni",
        target_feature = "avx512f",
        target_feature = "avx512bw"
    ))]
    {
        if a.len() < 64
            || b.len() != a.len()
            || u32::try_from(rows.len())
                .ok()
                .and_then(|n| 1usize.checked_shl(n))
                != Some(a.len())
        {
            return None;
        }
        let bits = domain.base.base.bits;
        if bits != 8 && !(bits == 16 && cfg!(target_feature = "avx512vbmi")) {
            return None;
        }
        let workers = rayon::current_num_threads().next_power_of_two().ilog2() as usize;
        let n_lo = (rows.len().saturating_sub(workers))
            .clamp(2, 9)
            .min(rows.len());
        let (lo, hi) = rows.split_at(n_lo);
        let eq = SplitEqGhash {
            n_lo,
            n_hi: hi.len(),
            lo: flock_core::pcs::functional::row_weights(lo),
            hi: flock_core::pcs::functional::row_weights(hi),
        };
        if bits == 8 {
            return Some(avx512::hadamard8(a, b, &eq, domain));
        }
        #[cfg(target_feature = "avx512vbmi")]
        if std::is_x86_feature_detected!("ssse3") {
            // SAFETY: this build requires GFNI, and SSSE3 was checked above.
            let &(_, theta, norm) = unsafe { plan16(domain) };
            return avx512::hadamard16(a, b, &eq, domain, theta, norm);
        }
    }
    let _ = (a, b, rows, domain);
    None
}

/// Warm the fixed plans and field basis before timing a large aggregate.
pub(in crate::packed) fn warmup_hadamard(domain: &Domain) {
    #[cfg(all(
        target_feature = "gfni",
        target_feature = "avx512f",
        target_feature = "avx512bw"
    ))]
    {
        if domain.base.base.bits == 8 {
            Accumulator::weight_coordinates(F128::ONE);
            avx512::warmup_hadamard8(domain);
        }
        #[cfg(target_feature = "avx512vbmi")]
        if domain.base.base.bits == 16 && std::is_x86_feature_detected!("ssse3") {
            Accumulator::weight_coordinates(F128::ONE);
            // SAFETY: this build requires GFNI, and SSSE3 was checked above.
            let &(_, _, norm) = unsafe { plan16(domain) };
            avx512::coset::Plan::get(domain, norm);
        }
    }
    let _ = domain;
}

#[target_feature(enable = "gfni,ssse3")]
fn aggregate<const BYTES: usize>(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    plan: &CosetPlan,
    theta: F128,
    norm: u8,
) -> Vec<F128> {
    let kappa = domain.kappa;
    let degree = 2 * prev.degree;
    let retained = degree - 1;
    let count = 16 * retained;
    let karatsuba = BYTES == 2 && prev.degree > 1;
    let split = if BYTES == 1 { 8 } else { 9 };
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(split));
    assert_eq!(prev.count, 2 * kappa * eq.lo.len() * eq.hi.len());
    #[cfg(all(
        target_feature = "gfni",
        target_feature = "avx512f",
        target_feature = "avx512bw"
    ))]
    if BYTES == 1 && prev.degree == 1 && eq.lo.len() >= 64 {
        let sums = avx512::leaf_sums_k8(prev, domain, &eq);
        return sums[..kappa - 1]
            .iter()
            .map(|&sum| powers[2] + sum)
            .collect();
    }
    #[cfg(all(
        target_feature = "gfni",
        target_feature = "avx512f",
        target_feature = "avx512bw"
    ))]
    if BYTES == 2 && prev.degree == 1 && eq.lo.len() >= 64 {
        let sums = avx512::leaf_sums(prev, plan, domain, norm, &eq);
        return (0..7)
            .map(|sample| powers[2] + sums[sample] + theta * sums[8 + sample])
            .collect();
    }
    let low: Vec<_> = eq
        .lo
        .iter()
        .copied()
        .map(Accumulator::weight_coordinates)
        .collect();
    #[cfg(all(
        target_feature = "gfni",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi"
    ))]
    let native = if BYTES == 2 && eq.lo.len() >= 64 {
        avx512::coset::Plan::get(domain, norm)
    } else {
        None
    };
    #[cfg(all(
        target_feature = "gfni",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi"
    ))]
    let native_k8 = (BYTES == 1 && prev.degree > 1 && eq.lo.len() >= 64)
        .then(|| avx512::coset8::Plan::get(domain));

    let sums = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|&(_, high)| !high.is_zero())
        .map(|(tile, &high)| {
            let mut scratch = [0u8; 16 * 15];
            let mut acc = Accumulator::new(count);
            for (row, &weight) in low.iter().enumerate() {
                let output = &mut scratch[..count];
                let row = tile * low.len() + row;
                macro_rules! product {
                    ($degree:literal, $stride:literal) => {{
                        let words = coset_words::<BYTES, $degree, $stride>(prev, kappa, row, plan);
                        simd_products::write_tower::<BYTES, $degree>(words, norm, output, karatsuba)
                    }};
                }
                macro_rules! k8_product {
                    ($degree:literal) => {{
                        #[cfg(all(
                            target_feature = "gfni",
                            target_feature = "avx512f",
                            target_feature = "avx512bw",
                            target_feature = "avx512vbmi"
                        ))]
                        if let Some(native) = native_k8 {
                            // SAFETY: This branch requires all the SIMD features
                            // declared by the coefficient transform.
                            let words = unsafe { native.coefficients::<$degree>(prev, row) };
                            simd_products::write_tower::<1, $degree>(words, 0, output, false);
                        } else {
                            product!($degree, $degree);
                        }
                        #[cfg(not(all(
                            target_feature = "gfni",
                            target_feature = "avx512f",
                            target_feature = "avx512bw",
                            target_feature = "avx512vbmi"
                        )))]
                        product!($degree, $degree);
                    }};
                }
                macro_rules! k16_product {
                    ($degree:literal, $stride:literal, $method:ident) => {{
                        #[cfg(all(
                            target_feature = "gfni",
                            target_feature = "avx512f",
                            target_feature = "avx512bw",
                            target_feature = "avx512vbmi"
                        ))]
                        if let Some(native) = native {
                            // SAFETY: This branch is compiled only with the
                            // complete GFNI/VBMI feature set.
                            let words = unsafe { native.$method(prev, row) };
                            simd_products::write_tower::<2, $degree>(
                                words, norm, output, karatsuba,
                            );
                        } else {
                            product!($degree, $stride);
                        }
                        #[cfg(not(all(
                            target_feature = "gfni",
                            target_feature = "avx512f",
                            target_feature = "avx512bw",
                            target_feature = "avx512vbmi"
                        )))]
                        product!($degree, $stride);
                    }};
                }
                match (BYTES, prev.degree) {
                    (1, 1) => product!(1, 1),
                    (1, 2) => k8_product!(2),
                    (1, 4) => k8_product!(4),
                    (1, 8) => k8_product!(8),
                    (2, 1) => product!(1, 2),
                    (2, 2) => k16_product!(2, 4, degree_two),
                    (2, 4) => k16_product!(4, 8, degree_four),
                    _ => unreachable!("unexpected K8/K16 product shape"),
                }
                acc.add_coordinates(output, weight);
            }
            let mut tile = acc.into_sums();
            for coefficient in &mut tile {
                *coefficient *= high;
            }
            tile
        })
        .reduce(
            || vec![F128::ZERO; count],
            |mut left, right| {
                for (sum, value) in left.iter_mut().zip(right) {
                    *sum += value;
                }
                left
            },
        );

    let mut samples = vec![powers[degree]; kappa - 1];
    for (coefficients, &power) in sums.chunks_exact(16).zip(powers) {
        if BYTES == 1 {
            for (sample, &base) in samples.iter_mut().zip(coefficients) {
                *sample += base * power;
            }
        } else {
            let theta_power = theta * power;
            for (sample, (&lo, &hi)) in samples
                .iter_mut()
                .zip(coefficients.iter().zip(&coefficients[8..]))
            {
                *sample += lo * power + hi * theta_power;
            }
        }
    }
    samples
}
