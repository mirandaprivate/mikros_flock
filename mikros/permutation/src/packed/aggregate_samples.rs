//! Fused coefficient aggregation for generic one-shot packed layers.
use super::{
    Domain, Polys, aggregate_coefficients, binary_fingerprint, evaluate_aggregated_coefficients,
    subbyte_samples, subbyte_weights::Accumulator, supplementary_product,
};
use flock_core::zerocheck::univariate_skip::SplitEqGhash;
use flock_field::{F128, F256Unreduced};
use rayon::prelude::*;
use std::sync::OnceLock;

/// One fingerprint is used for all levels and both sides of the proof.
#[derive(Default)]
pub(super) struct FingerprintTables(OnceLock<Vec<[F128; 256]>>);

#[cfg(all(test, target_arch = "aarch64"))]
std::thread_local! {
    static ARM_FINGERPRINT_MINIMUM: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Form one supplementary product at a time. Each job retains only its
/// coefficient sums, independently of the number of input rows.
pub(super) fn aggregate(
    children: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    fingerprint_tables: &FingerprintTables,
) -> Vec<F128> {
    #[cfg(target_arch = "aarch64")]
    if matches!(children.bits, 8 | 16) && children.degree <= 2 {
        // Interpolate all supplementary nodes together, then fold coefficient
        // bits against the same online equality weights. This reuses the
        // existing bounded tile implementation and public CosetPlan instead
        // of repeating a small-field interpolation for each node and row.
        return super::small_samples::aggregate_streamed(children, domain, point, powers);
    }
    let rows = children.count / (2 * domain.kappa);
    let degree = 2 * children.degree;
    let count = domain.off_weights.len() * degree;
    let eq = SplitEqGhash::with_n_hi(point, point.len() / 2);
    debug_assert_eq!(rows, eq.lo.len() * eq.hi.len());
    let blocks_per_job = eq.hi.len().div_ceil(rayon::current_num_threads());
    if subbyte_samples::enabled(children) {
        // At the architecture-specific crossover, evaluating the interpolated
        // children avoids materializing long products. Short ARM layers use
        // the NEON coefficient convolution; native GFNI retains its policy.
        if use_fingerprint_products(children) {
            return aggregate_fingerprint(children, domain, &eq, powers, fingerprint_tables);
        }
        let plan = subbyte_samples::Plan::new(children, domain);
        let kappa = domain.kappa;
        let coefficients = accumulate_packed_subbyte(
            children.bits,
            point,
            &eq,
            kappa * degree,
            domain.field.base.basis(),
            || plan.scratch(),
            |scratch, row| scratch.fill_coefficient_major(&plan, row),
        );
        let mut samples = vec![powers[degree]; kappa - 1];
        evaluate_sample_stripes(&mut samples, &coefficients, kappa, powers);
        return samples;
    }
    let coefficients = eq
        .hi
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, high_weights)| {
            let mut sums = vec![F256Unreduced::ZERO; count];
            let mut product = vec![0; degree];
            for (block, &high) in high_weights.iter().enumerate() {
                let start = (job * blocks_per_job + block) * eq.lo.len();
                for (offset, &low) in eq.lo.iter().enumerate() {
                    let weight = low * high;
                    if weight.is_zero() {
                        continue;
                    }
                    for (lagrange, sample) in
                        domain.off_weights.iter().zip(sums.chunks_exact_mut(degree))
                    {
                        supplementary_product(
                            children,
                            domain,
                            start + offset,
                            lagrange,
                            &mut product,
                        );
                        for (coefficient, &value) in sample.iter_mut().zip(&product) {
                            if value != 0 {
                                *coefficient ^= domain.field.embed(value).mul_unreduced(weight);
                            }
                        }
                    }
                }
            }
            sums
        })
        .reduce(
            || vec![F256Unreduced::ZERO; count],
            |mut left, right| {
                for (sum, value) in left.iter_mut().zip(right) {
                    *sum ^= value;
                }
                left
            },
        );
    coefficients
        .chunks_exact(degree)
        .map(|sample| {
            evaluate_aggregated_coefficients(
                sample.iter().copied().map(F256Unreduced::reduce),
                powers,
            )
        })
        .collect()
}

fn use_fingerprint_products(children: &Polys) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let minimum_degree = if children.bits == 2 { 8 } else { 4 };
        children.degree >= minimum_degree
            && std::is_x86_feature_detected!("avx2")
            && !std::is_x86_feature_detected!("gfni")
    }
    #[cfg(target_arch = "aarch64")]
    {
        #[cfg(test)]
        if let Some(degree) = ARM_FINGERPRINT_MINIMUM.with(|value| value.get()) {
            return children.degree >= degree;
        }
        // Whole-proof sweeps on M3 favor coefficients below degree eight and
        // fingerprint products above it. Require hardware wide-field multiply.
        cfg!(target_feature = "aes") && children.degree >= 8
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = children;
        false
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod arm_tuning_tests {
    use super::ARM_FINGERPRINT_MINIMUM;
    use crate::{
        bits::PackedBits,
        field::{SmallField, raw},
        packed, permutation,
    };
    use flock_core::challenger::{Challenger, FsChallenger};
    use flock_field::test_rng::Rng;
    use std::{hint::black_box, time::Instant};

    #[test]
    #[ignore = "whole permutation fingerprint/coset strategy comparison; run sequentially"]
    fn microbench_arm_fingerprint_degree_sweep() {
        let n = 1 << 20;
        let mut order_rng = Rng::new(97 ^ 0xe871_9739_b055_8619);
        let order = order_rng.permutation(n);
        let modes = [usize::MAX, 2, 4, 8, 16, 32];
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .stack_size(8 << 20)
            .build()
            .unwrap()
            .install(|| {
                for bits in [1, 2, 4] {
                    let field = SmallField::for_width(bits).unwrap();
                    let mut rng = Rng::new(97);
                    let left: Vec<_> = (0..n).map(|_| raw(rng.f128()) & field.mask()).collect();
                    let right: Vec<_> = order.iter().map(|&i| left[i]).collect();
                    let mut binding = blake3::Hasher::new();
                    for side in [&left, &right] {
                        for value in side {
                            binding.update(&value.to_le_bytes());
                        }
                    }
                    let digest = binding.finalize();
                    let source = permutation::prepare(
                        PackedBits::from_fn_parallel(n, bits, |i| left[i]).unwrap(),
                        PackedBits::from_fn_parallel(n, bits, |i| right[i]).unwrap(),
                    )
                    .unwrap();
                    let mut samples: [Vec<f64>; 6] = std::array::from_fn(|_| Vec::new());
                    let mut expected = None;
                    for round in 0..7 {
                        let indices: Vec<_> = if round % 2 == 0 {
                            (0..6).collect()
                        } else {
                            (0..6).rev().collect()
                        };
                        for index in indices {
                            ARM_FINGERPRINT_MINIMUM.with(|value| value.set(Some(modes[index])));
                            crate::tree_pool::clear_all();
                            flock_core::scratch::clear();
                            let mut prover =
                                FsChallenger::new(b"mikros-untagged-permutation-n20-v1");
                            prover.observe_bytes(digest.as_bytes());
                            let mut verifier = prover.clone();
                            let start = Instant::now();
                            let prepared = packed::prepare_bounded(black_box(&source)).unwrap();
                            let (proof, claims, _) =
                                packed::prove_bounded_compact(prepared, &mut prover).unwrap();
                            let elapsed = start.elapsed().as_secs_f64() * 1000.;
                            assert_eq!(
                                packed::verify(source.statement(), &proof, &mut verifier).unwrap(),
                                claims
                            );
                            let successor = prover.sample_f128();
                            assert_eq!(successor, verifier.sample_f128());
                            let receipt = (bincode::serialize(&proof).unwrap(), successor);
                            assert_eq!(expected.get_or_insert(receipt.clone()), &receipt);
                            if round >= 2 {
                                samples[index].push(elapsed);
                            }
                        }
                    }
                    ARM_FINGERPRINT_MINIMUM.with(|value| value.set(None));
                    for (mode, mut values) in modes.into_iter().zip(samples) {
                        values.sort_by(f64::total_cmp);
                        eprintln!(
                            "fingerprint_sweep bits={bits} minimum_degree={} median_ms={:.6}",
                            mode, values[2]
                        );
                    }
                }
            });
    }
}

fn aggregate_fingerprint(
    children: &Polys,
    domain: &Domain,
    eq: &SplitEqGhash,
    powers: &[F128],
    fingerprint_tables: &FingerprintTables,
) -> Vec<F128> {
    let kappa = domain.kappa;
    let degree = children.degree;
    if children.bits == 1 && degree >= 16 {
        let plan = binary_fingerprint::Plan::new(children, domain, powers);
        return aggregate_fingerprint_rows(
            eq,
            kappa,
            || plan.scratch(),
            |scratch, row, a, b| {
                plan.evaluate(2 * row, scratch, a);
                plan.evaluate(2 * row + 1, scratch, b);
            },
        );
    }
    let plan = subbyte_samples::Plan::new(children, domain);
    let constant = powers[degree];
    let tables = &fingerprint_tables.0.get_or_init(|| {
        let basis: Vec<_> = powers[..kappa / 2]
            .iter()
            .flat_map(|&power| {
                domain
                    .field
                    .base
                    .basis()
                    .iter()
                    .map(move |&bit| bit * power)
            })
            .collect();
        crate::field::linear_tables(&basis)
    })[..degree];

    aggregate_fingerprint_rows(
        eq,
        kappa,
        || plan.scratch(),
        |scratch, row, a, b| {
            let (left, right) = scratch.interpolate_pair(&plan, row);
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            ))]
            match (kappa, degree) {
                (32, 8) => return evaluate_coset_arm::<32, 8>(tables, constant, left, right, a, b),
                (32, 16) => {
                    return evaluate_coset_arm::<32, 16>(tables, constant, left, right, a, b);
                }
                (64, 8) => return evaluate_coset_arm::<64, 8>(tables, constant, left, right, a, b),
                (64, 16) => {
                    return evaluate_coset_arm::<64, 16>(tables, constant, left, right, a, b);
                }
                (64, 32) => {
                    return evaluate_coset_arm::<64, 32>(tables, constant, left, right, a, b);
                }
                _ => {}
            }
            a.fill(constant);
            b.fill(constant);
            // Consume one 4 KiB coefficient table before moving to the
            // next. Both coefficient and accumulator rows are dense.
            for ((table, left), right) in tables
                .iter()
                .zip(left.chunks_exact(kappa))
                .zip(right.chunks_exact(kappa))
            {
                for (value, &coefficient) in a.iter_mut().zip(left) {
                    *value += table[coefficient as usize];
                }
                for (value, &coefficient) in b.iter_mut().zip(right) {
                    *value += table[coefficient as usize];
                }
            }
        },
    )
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
/// Keep four evaluation columns per child in registers across all
/// coefficients, then write their accumulated values once.
fn evaluate_coset_arm<const COLUMNS: usize, const DEGREE: usize>(
    tables: &[[F128; 256]],
    constant: F128,
    left: &[u8],
    right: &[u8],
    a: &mut [F128],
    b: &mut [F128],
) {
    use core::arch::aarch64::{veorq_u64, vld1q_u64, vst1q_u64};

    let left: &[[u8; COLUMNS]; DEGREE] = left.as_chunks::<COLUMNS>().0.try_into().unwrap();
    let right: &[[u8; COLUMNS]; DEGREE] = right.as_chunks::<COLUMNS>().0.try_into().unwrap();
    let tables: &[[F128; 256]; DEGREE] = tables.try_into().unwrap();
    assert_eq!((a.len(), b.len()), (COLUMNS, COLUMNS));
    // SAFETY: the checked shape supplies COLUMNS initialized, writable F128s
    // per side. Every byte indexes one full F128 in its coefficient map.
    unsafe {
        let constant = vld1q_u64((&constant as *const F128).cast());
        for first in (0..COLUMNS).step_by(4) {
            let mut sums_a = [constant; 4];
            let mut sums_b = [constant; 4];
            for d in 0..DEGREE {
                let table = tables[d].as_ptr();
                for lane in 0..4 {
                    let column = first + lane;
                    let x = vld1q_u64(table.add(usize::from(left[d][column])).cast());
                    let y = vld1q_u64(table.add(usize::from(right[d][column])).cast());
                    sums_a[lane] = veorq_u64(sums_a[lane], x);
                    sums_b[lane] = veorq_u64(sums_b[lane], y);
                }
            }
            for lane in 0..4 {
                vst1q_u64(a.as_mut_ptr().add(first + lane).cast(), sums_a[lane]);
                vst1q_u64(b.as_mut_ptr().add(first + lane).cast(), sums_b[lane]);
            }
        }
    }
}

fn aggregate_fingerprint_rows<S>(
    eq: &SplitEqGhash,
    kappa: usize,
    scratch: impl Fn() -> S + Sync,
    evaluate: impl Fn(&mut S, usize, &mut [F128], &mut [F128]) + Sync,
) -> Vec<F128> {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if kappa == 32 {
        return aggregate_fingerprint_k4_arm(eq, scratch, evaluate);
    }
    let blocks_per_job = eq.hi.len().div_ceil(rayon::current_num_threads());
    eq.hi
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, high_weights)| {
            let mut sums = vec![F256Unreduced::ZERO; kappa - 1];
            let mut scratch = scratch();
            let mut left_values = [F128::ZERO; 128];
            let mut right_values = [F128::ZERO; 128];
            for (block, &high) in high_weights.iter().enumerate() {
                let start = (job * blocks_per_job + block) * eq.lo.len();
                for (offset, &low) in eq.lo.iter().enumerate() {
                    let weight = low * high;
                    if weight.is_zero() {
                        continue;
                    }
                    let a = &mut left_values[..kappa];
                    let b = &mut right_values[..kappa];
                    evaluate(&mut scratch, start + offset, a, b);
                    for ((sum, &a), &b) in sums.iter_mut().zip(a.iter()).zip(b.iter()) {
                        *sum ^= (a * b).mul_unreduced(weight);
                    }
                }
            }
            sums
        })
        .reduce(
            || vec![F256Unreduced::ZERO; kappa - 1],
            |mut left, right| {
                for (sum, value) in left.iter_mut().zip(right) {
                    *sum ^= value;
                }
                left
            },
        )
        .into_iter()
        .map(F256Unreduced::reduce)
        .collect()
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
fn aggregate_fingerprint_k4_arm<S>(
    eq: &SplitEqGhash,
    scratch: impl Fn() -> S + Sync,
    evaluate: impl Fn(&mut S, usize, &mut [F128], &mut [F128]) + Sync,
) -> Vec<F128> {
    use flock_field::gf2_128::aarch64::{WideNeon, mul_q, wide_mul_unreduced_q};
    use std::arch::aarch64::vld1q_u64;

    const COLUMNS: usize = 32;
    const SAMPLES: usize = COLUMNS - 1;
    let blocks_per_job = eq.hi.len().div_ceil(rayon::current_num_threads());
    eq.hi
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, high_weights)| {
            let mut sums = [F256Unreduced::ZERO; SAMPLES];
            let mut scratch = scratch();
            let mut left = [F128::ZERO; COLUMNS];
            let mut right = [F128::ZERO; COLUMNS];
            // SAFETY: each F128 is a pair of initialized u64s. The output
            // buffers cover all columns; the quotient uses all but the last.
            unsafe {
                let mut products = [WideNeon::zero(); SAMPLES];
                for (block, &high) in high_weights.iter().enumerate() {
                    if high.is_zero() {
                        continue;
                    }
                    products.fill(WideNeon::zero());
                    let start = (job * blocks_per_job + block) * eq.lo.len();
                    for (offset, weight) in eq.lo.iter().enumerate() {
                        if weight.is_zero() {
                            continue;
                        }
                        let w = vld1q_u64((weight as *const F128).cast());
                        evaluate(&mut scratch, start + offset, &mut left, &mut right);
                        for ((sum, a), b) in products.iter_mut().zip(&left).zip(&right) {
                            let a = vld1q_u64((a as *const F128).cast());
                            let b = vld1q_u64((b as *const F128).cast());
                            sum.xor_assign(wide_mul_unreduced_q(mul_q(a, b), w));
                        }
                    }
                    for (sum, &product) in sums.iter_mut().zip(&products) {
                        *sum ^= product.reduce().mul_unreduced(high);
                    }
                }
            }
            sums
        })
        .reduce(
            || [F256Unreduced::ZERO; SAMPLES],
            |mut left, right| {
                for (sum, value) in left.iter_mut().zip(right) {
                    *sum ^= value;
                }
                left
            },
        )
        .into_iter()
        .map(F256Unreduced::reduce)
        .collect()
}

pub(super) fn reuse_highest_coefficient(children: &Polys) -> bool {
    children.degree == 1
        || (cfg!(target_arch = "aarch64") && children.degree <= 4)
        || (cfg!(all(target_arch = "x86_64", target_feature = "gfni"))
            && matches!(children.bits, 1 | 2))
}

pub(super) fn columns_and_samples(
    children: &Polys,
    parent: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    let degree = 2 * children.degree;
    let retained = degree - 1;
    debug_assert_eq!(parent.degree, degree);
    let coefficients = aggregate_coefficients(parent, domain.kappa, domain.base, point);
    let scalar_columns = || {
        coefficients
            .chunks_exact(degree)
            .map(|column| evaluate_aggregated_coefficients(column.iter().copied(), powers))
            .collect()
    };
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq",
        target_feature = "sse4.1"
    ))]
    let columns = if children.bits == 1 && degree >= 16 {
        evaluate_binary_columns(&coefficients, degree, powers)
    } else {
        scalar_columns()
    };
    #[cfg(not(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq",
        target_feature = "sse4.1"
    )))]
    let columns = scalar_columns();

    // The highest stored coefficient of a monic product is the sum of
    // the two highest stored child coefficients. Both interpolation and
    // aggregation commute with this sum.
    let mut top: Vec<_> = coefficients
        .chunks_exact(degree)
        .map(|c| c[retained])
        .collect();
    domain.expand_extension_coset(&mut top);
    let eq = SplitEqGhash::with_n_hi(point, point.len() / 2);
    let plan = subbyte_samples::Plan::new(children, domain);
    let kappa = domain.kappa;
    let mut samples: Vec<_> = top
        .into_iter()
        .take(kappa - 1)
        .map(|value| powers[degree] + value * powers[retained])
        .collect();
    if children.degree == 1 {
        // The ARM K1 and K4 leaf folds can load complete 16-byte vectors.
        // The final coset lane is dropped when adding the constants below.
        let full =
            cfg!(target_arch = "aarch64") && point.len() >= 6 && matches!(children.bits, 1 | 4);
        let count = if full { kappa } else { kappa - 1 };
        let constants = accumulate_packed_subbyte(
            children.bits,
            point,
            &eq,
            count,
            domain.field.base.basis(),
            || plan.scratch(),
            |scratch, row| &scratch.fill_leaf_constants(&plan, row)[..count],
        );
        for (sample, value) in samples.iter_mut().zip(constants) {
            *sample += value;
        }
    } else {
        let count = retained * kappa;
        let sums = accumulate_packed_subbyte(
            children.bits,
            point,
            &eq,
            count,
            domain.field.base.basis(),
            || plan.scratch(),
            |scratch, row| &scratch.fill_coefficient_major(&plan, row)[..count],
        );
        evaluate_sample_stripes(&mut samples, &sums, kappa, powers);
    }
    (columns, samples)
}

/// Binary upper layers share a long vector of powers across 128 columns.
/// Accumulate four unreduced products at once and reduce once per column.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq",
    target_feature = "sse4.1"
))]
fn evaluate_binary_columns(coefficients: &[F128], degree: usize, powers: &[F128]) -> Vec<F128> {
    use flock_field::gf2_128::x86_64::{WideGhashX4, f128x4_loadu};
    use std::arch::x86_64::{_mm512_shuffle_epi32, _mm512_xor_si512};

    debug_assert!(degree.is_multiple_of(4) && coefficients.len().is_multiple_of(degree));
    let leading = powers[degree];
    let powers: Vec<_> = powers[..degree]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|group| {
            // SAFETY: The build enables AVX-512F and the group has four values.
            unsafe {
                let value = f128x4_loadu(group.as_ptr());
                let limbs = _mm512_xor_si512(value, _mm512_shuffle_epi32::<0x4e>(value));
                (value, limbs)
            }
        })
        .collect();
    coefficients
        .chunks_exact(degree)
        .map(|column| {
            // SAFETY: The native build enables the instructions and every
            // group has four initialized field elements.
            unsafe {
                let mut dot = WideGhashX4::zero();
                for (group, &(value, limbs)) in column.as_chunks::<4>().0.iter().zip(&powers) {
                    dot.mul_acc_karatsuba(f128x4_loadu(group.as_ptr()), value, limbs);
                }
                leading + dot.fold_karatsuba().reduce()
            }
        })
        .collect()
}

fn evaluate_sample_stripes(
    samples: &mut [F128],
    coefficients: &[F128],
    kappa: usize,
    powers: &[F128],
) {
    debug_assert!(coefficients.len().is_multiple_of(kappa));
    debug_assert_eq!(samples.len() + 1, kappa);
    debug_assert_eq!(powers[0], F128::ONE);
    let (constant, higher) = coefficients.split_at(kappa);
    for (sample, &coefficient) in samples.iter_mut().zip(constant) {
        *sample += coefficient;
    }
    for (stripe, &power) in higher.chunks_exact(kappa).zip(&powers[1..]) {
        #[allow(unused_mut)]
        let mut first_scalar = 0;
        #[cfg(all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ))]
        {
            use flock_field::gf2_128::x86_64::{f128x4_loadu, f128x4_set, ghash_mul_x4};
            use std::arch::x86_64::{_mm512_storeu_si512, _mm512_xor_si512};
            // SAFETY: The build enables both instructions and both buffers
            // contain at least four readable or writable elements per step.
            unsafe {
                let power = f128x4_set(power, power, power, power);
                while first_scalar + 4 <= samples.len() {
                    let sample = samples.as_mut_ptr().add(first_scalar);
                    let coeff = f128x4_loadu(stripe.as_ptr().add(first_scalar));
                    let acc = f128x4_loadu(sample);
                    let sum = _mm512_xor_si512(acc, ghash_mul_x4(coeff, power));
                    _mm512_storeu_si512(sample.cast(), sum);
                    first_scalar += 4;
                }
            }
        }
        for (sample, &coefficient) in samples[first_scalar..]
            .iter_mut()
            .zip(&stripe[first_scalar..])
        {
            *sample += coefficient * power;
        }
    }
}

fn factor_weights(bits: usize, count: usize, single_block: bool) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        // Large upper K1 arrays widen too many outputs for batched row weights.
        (matches!(bits, 2 | 4) || (bits == 1 && (count <= 512 || single_block)))
            && std::is_x86_feature_detected!("gfni")
            && std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512bw")
    }
    #[cfg(target_arch = "aarch64")]
    {
        // Pairing rows shares NEON accumulator traffic; split/join is paid
        // once per low block instead of once for every equality weight.
        matches!(bits, 2 | 4) || (bits == 1 && (count <= 512 || single_block))
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (bits, count, single_block);
        false
    }
}

fn accumulate_packed_subbyte<S>(
    bits: usize,
    point: &[F128],
    eq: &SplitEqGhash,
    count: usize,
    basis: &[F128],
    scratch: impl Fn() -> S + Sync,
    fill: impl for<'a> Fn(&'a mut S, usize) -> &'a [u8] + Sync,
) -> Vec<F128> {
    if point.len() >= 6 {
        // Keep one block per worker when the row count permits. Binary
        // upper layers use more coefficients per row, so amortize lifting
        // their aggregate by allowing a wider equality tile.
        let max_low_log = if bits == 1 { 12 } else { 10 };
        let parallel_bits = rayon::current_num_threads().next_power_of_two().ilog2() as usize;
        let n_hi = parallel_bits
            .min(point.len() - 6)
            .max(point.len().saturating_sub(max_low_log));
        if factor_weights(bits, count, n_hi == 0) {
            let factored = SplitEqGhash::with_n_hi(point, n_hi);
            let pair_rows = matches!(bits, 1 | 2 | 4);
            if cfg!(target_arch = "aarch64") && bits == 4 && count == 32 {
                return accumulate_factored_rows::<S, true>(
                    &factored, count, pair_rows, scratch, fill,
                );
            }
            return accumulate_factored(&factored, count, pair_rows, scratch, fill);
        }
    }
    accumulate_subbyte(eq, count, basis, scratch, fill)
}

pub(super) fn accumulate_factored<S>(
    eq: &SplitEqGhash,
    count: usize,
    pair_rows: bool,
    scratch: impl Fn() -> S + Sync,
    fill: impl for<'a> Fn(&'a mut S, usize) -> &'a [u8] + Sync,
) -> Vec<F128> {
    accumulate_factored_rows::<S, false>(eq, count, pair_rows, scratch, fill)
}

fn accumulate_factored_rows<S, const QUAD: bool>(
    eq: &SplitEqGhash,
    count: usize,
    pair_rows: bool,
    scratch: impl Fn() -> S + Sync,
    fill: impl for<'a> Fn(&'a mut S, usize) -> &'a [u8] + Sync,
) -> Vec<F128> {
    use super::subbyte_weight_tower::Accumulator as Tower;

    // l(i,j) = l_lo(i) l_hi(j). Split l_lo only once and apply l_hi
    // to the completed coefficient sums, outside the row loop.
    let low: Vec<_> = eq
        .lo
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, weight)| !weight.is_zero())
        .map(|(i, weight)| (i, Tower::weight_coordinates(weight)))
        .collect();
    let accumulate_low = |inner: &mut Tower,
                          first: &mut S,
                          second: &mut Option<S>,
                          extra: &mut Option<[S; 2]>,
                          start| {
        if let Some(second) = second.as_mut() {
            let rows = if let Some([third, fourth]) = extra.as_mut() {
                let (quads, tail) = low.as_chunks::<4>();
                for &[(a, wa), (b, wb), (c, wc), (d, wd)] in quads {
                    inner.add_quad_coordinates(
                        [
                            fill(first, start + a),
                            fill(second, start + b),
                            fill(third, start + c),
                            fill(fourth, start + d),
                        ],
                        [wa, wb, wc, wd],
                    );
                }
                tail
            } else {
                &low
            };
            let (pairs, tail) = rows.as_chunks::<2>();
            for &[(a, wa), (b, wb)] in pairs {
                inner.add_pair_coordinates(fill(first, start + a), wa, fill(second, start + b), wb);
            }
            if let &[(offset, coordinates)] = tail {
                inner.add_coordinates(fill(first, start + offset), coordinates);
            }
        } else {
            for &(offset, coordinates) in &low {
                inner.add_coordinates(fill(first, start + offset), coordinates);
            }
        }
    };
    if eq.hi.as_slice() == [F128::ONE] {
        // The full row tensor already fits in the low block. Keep the
        // wide upper binary layers in that one accumulator and join once.
        let mut inner = Tower::new(count);
        accumulate_low(
            &mut inner,
            &mut scratch(),
            &mut pair_rows.then(&scratch),
            &mut QUAD.then(|| [scratch(), scratch()]),
            0,
        );
        return inner.into_sums();
    }
    let blocks_per_job = eq.hi.len().div_ceil(rayon::current_num_threads());
    let sum = eq
        .hi
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, high_weights)| {
            let mut sums = vec![F256Unreduced::ZERO; count];
            let (mut first, mut second) = (scratch(), pair_rows.then(&scratch));
            let mut extra = QUAD.then(|| [scratch(), scratch()]);
            for (block, &high) in high_weights.iter().enumerate() {
                if high.is_zero() {
                    continue;
                }
                let start = (job * blocks_per_job + block) * eq.lo.len();
                let mut inner = Tower::new(count);
                accumulate_low(&mut inner, &mut first, &mut second, &mut extra, start);
                for (sum, coefficient) in sums.iter_mut().zip(inner.into_sums()) {
                    *sum ^= coefficient.mul_unreduced(high);
                }
            }
            sums
        })
        .reduce(
            || vec![F256Unreduced::ZERO; count],
            |mut left, right| {
                for (sum, value) in left.iter_mut().zip(right) {
                    *sum ^= value;
                }
                left
            },
        );
    sum.into_iter().map(F256Unreduced::reduce).collect()
}

fn accumulate_subbyte<S>(
    eq: &SplitEqGhash,
    count: usize,
    basis: &[F128],
    scratch: impl Fn() -> S + Sync,
    fill: impl for<'a> Fn(&'a mut S, usize) -> &'a [u8] + Sync,
) -> Vec<F128> {
    let blocks_per_job = eq.hi.len().div_ceil(rayon::current_num_threads());
    eq.hi
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, high_weights)| {
            let mut sums = Accumulator::new(count, true);
            let mut scratch = scratch();
            for (block, &high) in high_weights.iter().enumerate() {
                let start = (job * blocks_per_job + block) * eq.lo.len();
                for (offset, &low) in eq.lo.iter().enumerate() {
                    let weight = low * high;
                    if weight.is_zero() {
                        continue;
                    }
                    sums.add(fill(&mut scratch, start + offset), weight, basis);
                }
            }
            sums.into_sums()
        })
        .reduce(
            || vec![F128::ZERO; count],
            |mut left, right| {
                for (sum, value) in left.iter_mut().zip(right) {
                    *sum += value;
                }
                left
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::FastField;

    #[test]
    fn factored_weights_match_full_row_weights() {
        let field = FastField::for_width(8).unwrap();
        let mut point: Vec<_> = (0..10)
            .map(|i: u64| F128::new(i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i ^ (1 << 17)))
            .collect();
        for sparse in [false, true] {
            if sparse {
                point[1] = F128::ZERO;
                point[9] = F128::ONE;
            }
            let eq = SplitEqGhash::with_n_hi(&point, 2);
            for count in [31, 128, 512] {
                let byte_at = |row: usize, column: usize| {
                    let mixed = (row as u64 ^ (column as u64 + 1).rotate_left(27))
                        .wrapping_mul(0x94d0_49bb_1331_11eb);
                    (mixed >> 23) as u8
                };
                let expected: Vec<_> = (0..count)
                    .map(|column| {
                        eq.hi
                            .iter()
                            .enumerate()
                            .fold(F128::ZERO, |sum, (block, &high)| {
                                eq.lo.iter().enumerate().fold(sum, |sum, (offset, &low)| {
                                    let byte = byte_at(block * eq.lo.len() + offset, column);
                                    sum + field.embed(u128::from(byte)) * (low * high)
                                })
                            })
                    })
                    .collect();
                let actual = accumulate_factored(
                    &eq,
                    count,
                    true,
                    || vec![0; count],
                    |scratch, row| {
                        for (column, value) in scratch.iter_mut().enumerate() {
                            *value = byte_at(row, column);
                        }
                        scratch
                    },
                );
                assert_eq!(actual, expected);
            }
        }
    }
}
