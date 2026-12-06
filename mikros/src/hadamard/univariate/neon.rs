//! ARM backend for the existing evaluation-form binary Hadamard aggregate.
//!
//! This keeps the two 128-point continuations in NEON registers and reuses
//! FLOCK's AES-GF256 vector multiplication. The field-coordinate weights,
//! 255-point domain and XOR accumulation are exactly the portable algorithm.

use std::arch::aarch64::{uint8x16_t, vdupq_n_u8, veorq_u8, vextq_u8, vld1q_u8, vst1q_u8};

use flock_field::{F128, gf2_8::neon::gf8_mul_vec16};

use super::{SAMPLES, domain::domain, field::field};
use rayon::prelude::*;

#[cfg(test)]
std::thread_local! {
    static TENSOR_LOW_BITS_OVERRIDE: std::cell::Cell<Option<usize>> = const {
        std::cell::Cell::new(None)
    };
}

#[inline]
fn tensor_low_bits() -> usize {
    #[cfg(test)]
    if let Some(value) = TENSOR_LOW_BITS_OVERRIDE.with(|slot| slot.get()) {
        return value;
    }
    4
}

#[cfg(test)]
fn with_tensor_low_bits<T>(value: usize, run: impl FnOnce() -> T) -> T {
    assert!((3..=8).contains(&value));
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TENSOR_LOW_BITS_OVERRIDE.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(TENSOR_LOW_BITS_OVERRIDE.with(|slot| slot.replace(Some(value))));
    run()
}

/// Aggregate a caller-supplied tensor; unlike aggregate_block's arbitrary
/// weights, these factors explicitly state the highest-bit-first row order.
/// No factor is inverted or normalized, so zero and zero-sum pairs are valid.
pub(super) fn aggregate_groups_tensor(
    a: &[&[u8]],
    b: &[&[u8]],
    high_first: &[[F128; 2]],
) -> Vec<Vec<[u8; 16]>> {
    assert!(!a.is_empty() && a.len() == b.len());
    let split = high_first.len().saturating_sub(tensor_low_bits());
    let mut low = Vec::new();
    let mut high = Vec::new();
    crate::packing::weights::fill_tensor(&high_first[split..], &mut low);
    crate::packing::weights::fill_tensor(&high_first[..split], &mut high);
    let rows = low.len() * high.len();
    assert!(a.iter().chain(b).all(|source| source.len() == rows * 16));
    // Every low weight is challenge dependent and prepared online. The default
    // four-bit split caches at most 16 maps (64 KiB) across all high blocks and
    // independent groups; test-only sweeps retain the larger split candidates.
    let f = field();
    let tables: Vec<_> = low
        .iter()
        .map(|&weight| {
            if weight.is_zero() {
                return None;
            }
            let images: [F128; 8] = std::array::from_fn(|bit| f.embed(1 << bit) * weight);
            let mut table = Box::new([F128::ZERO; 256]);
            for value in 1usize..256 {
                table[value] = table[value & (value - 1)] + images[value.trailing_zeros() as usize];
            }
            Some(table)
        })
        .collect();
    let _ = domain();
    let empty = || vec![vec![F128::ZERO; SAMPLES]; a.len()];
    let sums = (0..a.len() * high.len())
        .into_par_iter()
        .fold(empty, |mut sums, task| {
            let group = task / high.len();
            let block = task % high.len();
            let scale = high[block];
            if scale.is_zero() {
                return sums;
            }
            let mut values = vec![F128::ZERO; SAMPLES];
            for (offset, table) in tables.iter().enumerate() {
                let Some(table) = table else {
                    continue;
                };
                let row = block * low.len() + offset;
                let a: &[u8; 16] = a[group][row * 16..row * 16 + 16].try_into().unwrap();
                let b: &[u8; 16] = b[group][row * 16..row * 16 + 16].try_into().unwrap();
                let mut columns = u128::from_le_bytes(*a) & u128::from_le_bytes(*b);
                while columns != 0 {
                    values[columns.trailing_zeros() as usize] += low[offset];
                    columns &= columns - 1;
                }
                // SAFETY: each source row has sixteen initialized bytes. The
                // fused continuation and product stores cover exactly 128 bytes;
                // final point 255 is discarded, matching the original domain.
                let products = unsafe {
                    let [left, right] = continuation_pair(a, b);
                    let mut products = [0u8; 128];
                    for lane in 0..8 {
                        vst1q_u8(
                            products.as_mut_ptr().add(lane * 16),
                            gf8_mul_vec16(left[lane], right[lane]),
                        );
                    }
                    products
                };
                for (sum, &product) in values[128..].iter_mut().zip(&products) {
                    *sum += table[product as usize];
                }
            }
            for (sum, value) in sums[group].iter_mut().zip(values) {
                *sum += if scale == F128::ONE {
                    value
                } else {
                    value * scale
                };
            }
            sums
        })
        .reduce(empty, |mut left, right| {
            for (left, right) in left.iter_mut().zip(right) {
                for (left, right) in left.iter_mut().zip(right) {
                    *left += right;
                }
            }
            left
        });
    sums.into_iter()
        .map(|group| group.into_iter().map(|value| f.decompose(value)).collect())
        .collect()
}

/// Both source rows are complete 16-byte binary rows. The public table has
/// exactly 256 entries of 128 bytes; fixed chunk permutations implement the
/// same compressed continuation as FLOCK's `apply_neon_unchecked`.
#[inline]
unsafe fn continuation_pair(a: &[u8; 16], b: &[u8; 16]) -> [[uint8x16_t; 8]; 2] {
    // SAFETY: aarch64 guarantees NEON; all offsets remain in a full 128-byte
    // lookup entry, and each fixed permutation selects one of its eight lanes.
    unsafe {
        let base = domain().continuation_table_ptr();
        let a0 = base.add(a[0] as usize * 128);
        let b0 = base.add(b[0] as usize * 128);
        let mut left = std::array::from_fn(|lane| vld1q_u8(a0.add(lane * 16)));
        let mut right = std::array::from_fn(|lane| vld1q_u8(b0.add(lane * 16)));
        macro_rules! chunk {
            ($chunk:literal) => {{
                let ap = base.add(a[$chunk] as usize * 128);
                let bp = base.add(b[$chunk] as usize * 128);
                macro_rules! lane {
                    ($lane:literal) => {{
                        let av = vld1q_u8(ap.add(($lane ^ ($chunk >> 1)) * 16));
                        let bv = vld1q_u8(bp.add(($lane ^ ($chunk >> 1)) * 16));
                        if $chunk & 1 != 0 {
                            left[$lane] = veorq_u8(left[$lane], vextq_u8::<8>(av, av));
                            right[$lane] = veorq_u8(right[$lane], vextq_u8::<8>(bv, bv));
                        } else {
                            left[$lane] = veorq_u8(left[$lane], av);
                            right[$lane] = veorq_u8(right[$lane], bv);
                        }
                    }};
                }
                lane!(0);
                lane!(1);
                lane!(2);
                lane!(3);
                lane!(4);
                lane!(5);
                lane!(6);
                lane!(7);
            }};
        }
        chunk!(1);
        chunk!(2);
        chunk!(3);
        chunk!(4);
        chunk!(5);
        chunk!(6);
        chunk!(7);
        chunk!(8);
        chunk!(9);
        chunk!(10);
        chunk!(11);
        chunk!(12);
        chunk!(13);
        chunk!(14);
        chunk!(15);
        [left, right]
    }
}

/// Process complete binary rows with their online field-coordinate weights.
pub(super) fn aggregate_block(a: &[u8], b: &[u8], weights: &[F128]) -> Vec<[u8; 16]> {
    assert_eq!(a.len(), b.len());
    assert_eq!(a.len(), weights.len() * 16);
    let f = field();
    let mut sums = vec![0u128; SAMPLES];
    let mut weighted = [0u128; 256];
    // Batch conversion remains online and uses the field module's existing
    // implementation; only the current fixed-size tile is retained.
    for ((a, b), weights) in a
        .chunks(64 * 16)
        .zip(b.chunks(64 * 16))
        .zip(weights.chunks(64))
    {
        let mut coordinates = [[0u8; 16]; 64];
        f.decompose_block(weights, &mut coordinates[..weights.len()]);
        for ((a, b), coordinates) in a.chunks_exact(16).zip(b.chunks_exact(16)).zip(coordinates) {
            let a: &[u8; 16] = a.try_into().expect("complete binary row");
            let b: &[u8; 16] = b.try_into().expect("complete binary row");
            let weight_bits = u128::from_le_bytes(coordinates);
            // Binary H samples only select whether this row's weight is added.
            let mut mask = u128::from_le_bytes(*a) & u128::from_le_bytes(*b);
            while mask != 0 {
                sums[mask.trailing_zeros() as usize] ^= weight_bits;
                mask &= mask - 1;
            }
            // SAFETY: source and coordinate arrays contain full 16-byte vectors;
            // every continuation/product store stays inside its 128-byte array.
            let products = unsafe {
                let value = vld1q_u8(coordinates.as_ptr());
                let basis: [u128; 8] = std::array::from_fn(|bit| {
                    let mut image = [0; 16];
                    vst1q_u8(
                        image.as_mut_ptr(),
                        gf8_mul_vec16(value, vdupq_n_u8(1 << bit)),
                    );
                    u128::from_le_bytes(image)
                });
                for value in 1usize..256 {
                    weighted[value] =
                        weighted[value & (value - 1)] ^ basis[value.trailing_zeros() as usize];
                }
                let [left, right] = continuation_pair(a, b);
                let mut products = [0u8; 128];
                for lane in 0..8 {
                    vst1q_u8(
                        products.as_mut_ptr().add(lane * 16),
                        gf8_mul_vec16(left[lane], right[lane]),
                    );
                }
                products
            };
            // Point 255 is outside the unchanged certificate domain.
            for (sum, value) in sums[128..].iter_mut().zip(products) {
                *sum ^= weighted[usize::from(value)];
            }
        }
    }
    sums.into_iter().map(u128::to_le_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_field::test_rng::Rng;

    #[test]
    fn explicit_tensor_aggregate_matches_arbitrary_factor_oracle_and_workers() {
        let mut rng = Rng::new(0xa641_5445_4e01);
        for log in [0, 1, 6, 8, 9] {
            let rows = 1 << log;
            let mut a = vec![0; rows * 16];
            let mut b = a.clone();
            rng.fill_bytes(&mut a);
            rng.fill_bytes(&mut b);
            for pattern in 0..4 {
                let mut factors: Vec<_> = (0..log).map(|_| [rng.f128(), rng.f128()]).collect();
                if log > 0 {
                    match pattern {
                        1 => factors[0] = [F128::ZERO; 2],
                        2 => factors.iter_mut().enumerate().for_each(|(i, pair)| {
                            *pair = if i % 2 == 0 {
                                [F128::ZERO, F128::ONE]
                            } else {
                                [F128::ONE, F128::ZERO]
                            };
                        }),
                        3 => {
                            factors[0] = [F128::new(13, 17); 2];
                            if log > 1 {
                                factors[log - 1] = [F128::ZERO, F128::new(19, 23)];
                            }
                        }
                        _ => (),
                    }
                }
                // Independent highest-index-bit formula, with no normalization
                // and no tensor generation/low-high splitting helper.
                let weights: Vec<_> = (0..rows)
                    .map(|row| {
                        factors
                            .iter()
                            .enumerate()
                            .fold(F128::ONE, |value, (axis, pair)| {
                                value * pair[(row >> (log - 1 - axis)) & 1]
                            })
                    })
                    .collect();
                let expected = super::super::lookup_block(&a, &b, &weights, false);
                for threads in [1, 4] {
                    let actual = rayon::ThreadPoolBuilder::new()
                        .num_threads(threads)
                        .build()
                        .unwrap()
                        .install(|| aggregate_groups_tensor(&[&a, &b], &[&b, &a], &factors));
                    assert_eq!(
                        actual,
                        [expected.clone(), expected.clone()],
                        "log={log}, pattern={pattern}, threads={threads}"
                    );
                }
            }
        }
    }

    #[test]
    fn tensor_low_split_sweep_matches_arbitrary_factor_scalar_oracle() {
        let mut rng = Rng::new(0xa641_5445_4e04);
        let row_log = 9;
        let rows = 1 << row_log;
        let mut a = vec![0; rows * 16];
        let mut b = a.clone();
        rng.fill_bytes(&mut a);
        rng.fill_bytes(&mut b);
        for pattern in 0..4 {
            let mut factors: Vec<_> = (0..row_log).map(|_| [rng.f128(), rng.f128()]).collect();
            match pattern {
                1 => factors[0] = [F128::ZERO; 2],
                2 => factors.iter_mut().enumerate().for_each(|(axis, pair)| {
                    *pair = if axis % 2 == 0 {
                        [F128::ZERO, F128::ONE]
                    } else {
                        [F128::ONE, F128::ZERO]
                    };
                }),
                3 => {
                    factors[0] = [F128::new(13, 17); 2];
                    factors[row_log - 1] = [F128::ZERO, F128::new(19, 23)];
                }
                _ => (),
            }
            let weights: Vec<_> = (0..rows)
                .map(|row| {
                    factors
                        .iter()
                        .enumerate()
                        .fold(F128::ONE, |value, (axis, pair)| {
                            value * pair[(row >> (row_log - 1 - axis)) & 1]
                        })
                })
                .collect();
            let expected = super::super::lookup_block(&a, &b, &weights, false);
            for low_bits in 3..=8 {
                for threads in [1, 4] {
                    let actual = rayon::ThreadPoolBuilder::new()
                        .num_threads(threads)
                        .build()
                        .unwrap()
                        .install(|| {
                            with_tensor_low_bits(low_bits, || {
                                aggregate_groups_tensor(&[&a], &[&b], &factors)
                            })
                        });
                    assert_eq!(
                        actual,
                        [expected.clone()],
                        "low_bits={low_bits}, pattern={pattern}, threads={threads}"
                    );
                }
            }
        }
    }

    #[test]
    fn tensor_aggregate_preserves_binary_shared_proof_bytes_claims_and_transcript() {
        use flock_transcript::challenger::{Challenger, FsChallenger};
        let mut rng = Rng::new(0xa641_5445_4e02);
        for row_log in [0usize, 6, 9] {
            let mut a = vec![0; (1 << row_log) * 16];
            let mut b = a.clone();
            rng.fill_bytes(&mut a);
            rng.fill_bytes(&mut b);
            let c: Vec<_> = a.iter().zip(&b).map(|(&a, &b)| a & b).collect();
            let log_n = row_log + 7;
            for threads in [1, 4] {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap()
                    .install(|| {
                        let outputs: Vec<_> = [false, true]
                            .into_iter()
                            .map(|enabled| {
                                super::super::with_tensor_aggregate_override(enabled, || {
                                    let mut prover =
                                        FsChallenger::new(b"binary-neon-tensor-proof-parity");
                                    let (proofs, claims) =
                                        crate::hadamard::prove_batch_shared_rows(
                                            &[&a, &b],
                                            &[&b, &a],
                                            &[&c, &c],
                                            log_n,
                                            super::super::Kernel::PairAggregate,
                                            &mut prover,
                                        )
                                        .unwrap();
                                    let mut verifier =
                                        FsChallenger::new(b"binary-neon-tensor-proof-parity");
                                    assert_eq!(
                                        crate::hadamard::verify_batch_shared_rows(
                                            &proofs,
                                            log_n,
                                            &mut verifier
                                        )
                                        .unwrap(),
                                        claims
                                    );
                                    let successor = prover.sample_f128();
                                    assert_eq!(successor, verifier.sample_f128());
                                    crate::hadamard::check_claims(&a, &b, &c, log_n, &claims[0])
                                        .unwrap();
                                    crate::hadamard::check_claims(&b, &a, &c, log_n, &claims[1])
                                        .unwrap();
                                    (bincode::serialize(&proofs).unwrap(), claims, successor)
                                })
                            })
                            .collect();
                        assert_eq!(
                            outputs[0], outputs[1],
                            "row_log={row_log}, threads={threads}"
                        );
                    });
            }
        }
    }

    #[test]
    #[ignore = "whole binary proof phase profile; run separately without other benchmarks"]
    fn microbench_binary_tensor_prover_phases() {
        use flock_transcript::challenger::{Challenger, FsChallenger};
        use std::{hint::black_box, time::Instant};
        let mut rng = Rng::new(0xa641_5445_4e03);
        let mut a = vec![0; (1 << 13) * 16];
        let mut b = a.clone();
        rng.fill_bytes(&mut a);
        rng.fill_bytes(&mut b);
        let c: Vec<_> = a.iter().zip(&b).map(|(&a, &b)| a & b).collect();
        let _ = domain();
        let _ = field();
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
            let mut expected = None;
            for round in 0..8 {
                for enabled in if round % 2 == 0 { [false,true] } else { [true,false] } {
                    super::super::with_tensor_aggregate_override(enabled, || {
                        let mut prover = FsChallenger::new(b"binary-neon-tensor-phase-micro");
                        let start = Instant::now();
                        let (proof,claims,profile) = crate::hadamard::prove_profiled(black_box(&a),black_box(&b),black_box(&c),20,super::super::Kernel::PairAggregate,&mut prover).unwrap();
                        let total_ms = start.elapsed().as_secs_f64()*1000.0;
                        crate::hadamard::check_claims(&a,&b,&c,20,&claims).unwrap();
                        let receipt = (bincode::serialize(&proof).unwrap(),prover.sample_f128());
                        assert_eq!(expected.get_or_insert(receipt.clone()),&receipt);
                        if round != 0 { eprintln!("{}",serde_json::json!({"factored_tensor":enabled,"round":round,"total_ms":total_ms,"profile":profile})); }
                    });
                }
            }
        });
    }

    #[test]
    #[ignore = "single-thread low-tensor cache sweep; no concurrent benchmarks"]
    fn microbench_binary_tensor_split_sweep() {
        use flock_transcript::challenger::{Challenger, FsChallenger};
        use std::{hint::black_box, time::Instant};
        let mut rng = Rng::new(0xa641_5445_4e03);
        let mut a = vec![0; (1 << 13) * 16];
        let mut b = a.clone();
        rng.fill_bytes(&mut a);
        rng.fill_bytes(&mut b);
        let c: Vec<_> = a.iter().zip(&b).map(|(&a, &b)| a & b).collect();
        let _ = domain();
        let _ = field();
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
            super::super::with_tensor_aggregate_override(true, || {
                let mut expected = None;
                let mut samples: [Vec<[f64;9]>;6] = std::array::from_fn(|_| Vec::new());
                for round in 0..10 {
                    let order = if round % 2 == 0 { [3,4,5,6,7,8] } else { [8,7,6,5,4,3] };
                    for low_bits in order {
                        with_tensor_low_bits(low_bits, || {
                            let mut prover = FsChallenger::new(b"binary-neon-tensor-phase-micro");
                            let start = Instant::now();
                            let (proof,claims,profile) = crate::hadamard::prove_profiled(black_box(&a),black_box(&b),black_box(&c),20,super::super::Kernel::PairAggregate,&mut prover).unwrap();
                            let total_ms = start.elapsed().as_secs_f64()*1000.0;
                            // All variants prove exactly the same statement.
                            // Serialization, source authentication and receipt
                            // comparison remain outside every prover timer.
                            crate::hadamard::check_claims(&a,&b,&c,20,&claims).unwrap();
                            let receipt = (bincode::serialize(&proof).unwrap(),claims,prover.sample_f128());
                            assert_eq!(expected.get_or_insert(receipt.clone()),&receipt);
                            if round >= 2 {
                                samples[low_bits - 3].push([total_ms,profile.setup_ms,profile.small_field_aggregate_ms,profile.interpolate_quotient_ms,profile.c_pack_project_ms,profile.transcript_challenge_ms,profile.ab_pack_ms,profile.inner_product_ms,profile.terminal_claims_ms]);
                            }
                        });
                    }
                }
                for (index,samples) in samples.iter().enumerate() {
                    let low_bits = index + 3;
                    let medians: [f64;9] = std::array::from_fn(|phase| {
                        let mut values: Vec<_> = samples.iter().map(|row| row[phase]).collect();
                        values.sort_by(f64::total_cmp);
                        (values[3]+values[4])/2.0
                    });
                    eprintln!("{}",serde_json::json!({"low_bits":low_bits,"low_table_capacity_kib":(1usize << low_bits)*4,"samples":samples.len(),"warmups":2,"proof_claims_transcript_identical":true,"total_ms_median":medians[0],"profile_ms_median":{"setup":medians[1],"aggregate":medians[2],"quotient":medians[3],"c_pack_project":medians[4],"transcript_challenge":medians[5],"ab_pack":medians[6],"inner_product":medians[7],"terminal_claims":medians[8]}}));
                }
            });
        });
    }

    #[test]
    fn neon_continuation_pair_matches_portable_for_basis_and_random_rows() {
        let mut rng = Rng::new(0xA641_0071);
        for round in 0..160 {
            let mut a = [0u8; 16];
            let mut b = [0u8; 16];
            if round < 128 {
                a[round / 8] = 1 << (round % 8);
                b[round / 8] = !(1 << (round % 8));
            } else {
                rng.fill_bytes(&mut a);
                rng.fill_bytes(&mut b);
            }
            // SAFETY: the arrays provide two complete binary rows.
            let got = unsafe { continuation_pair(&a, &b) };
            for (actual, input) in got.into_iter().zip([a, b]) {
                let mut bytes = [0; 128];
                for (lane, value) in actual.into_iter().enumerate() {
                    // SAFETY: each store covers one of eight complete chunks.
                    unsafe { vst1q_u8(bytes.as_mut_ptr().add(lane * 16), value) };
                }
                assert_eq!(&bytes[..127], &domain().eval_row(&input)[128..]);
            }
        }
    }

    #[test]
    fn neon_aggregate_matches_lookup_on_weight_and_tile_boundaries() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let mut rng = Rng::new(0xA641_0072);
        for rows in [0, 1, 7, 63, 64, 65, 129, 2047, 2048, 2049] {
            let mut a = vec![0u8; rows * 16];
            let mut b = a.clone();
            rng.fill_bytes(&mut a);
            rng.fill_bytes(&mut b);
            let mut weights = rng.f128_vec(rows);
            for (index, weight) in weights.iter_mut().enumerate() {
                if index % 7 == 0 {
                    *weight = F128::ZERO;
                }
                if index % 11 == 0 {
                    *weight = F128::ONE;
                }
            }
            let actual = aggregate_block(&a, &b, &weights);
            assert_eq!(
                actual,
                super::super::lookup_block(&a, &b, &weights, false),
                "rows={rows}"
            );
            assert_eq!(
                actual,
                pool.install(|| super::super::aggregate_tiled_weights(
                    &a,
                    &b,
                    super::super::Kernel::Lookup,
                    |start, out| out.copy_from_slice(&weights[start..start + out.len()])
                )),
                "tiled rows={rows}"
            );
        }
    }

    #[test]
    fn neon_public_aggregation_dispatch_matches_lookup_with_one_and_four_threads() {
        use super::super::{Kernel, aggregate, aggregate_tiled_weights};
        let mut rng = Rng::new(0xA641_0074);
        for rows in [1, 63, 64, 65, 2047, 2048, 2049] {
            let mut a = vec![0u8; rows * 16];
            let mut b = a.clone();
            rng.fill_bytes(&mut a);
            rng.fill_bytes(&mut b);
            let weights = rng.f128_vec(rows);
            let expected = super::super::lookup_block(&a, &b, &weights, false);
            for threads in [1, 4] {
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                pool.install(|| {
                    for kernel in [Kernel::Native, Kernel::PairAggregate] {
                        assert_eq!(
                            aggregate(&a, &b, &weights, kernel),
                            expected,
                            "rows={rows}, threads={threads}, kernel={kernel:?}"
                        );
                        assert_eq!(
                            aggregate_tiled_weights(&a, &b, kernel, |start, out| {
                                out.copy_from_slice(&weights[start..start + out.len()]);
                            }),
                            expected,
                            "tiled rows={rows}, threads={threads}, kernel={kernel:?}"
                        );
                    }
                });
            }
        }
    }

    /// Run sequentially in a dedicated one-thread pool; public table setup is
    /// excluded equally, input-derived coordinate conversion remains included.
    #[test]
    #[ignore = "microbenchmark; run separately with --ignored --nocapture"]
    fn microbench_neon_aggregate_vs_lookup() {
        use std::{hint::black_box, time::Instant};
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let mut rng = Rng::new(0xA641_0073);
        let rows = 2048;
        let mut a = vec![0u8; rows * 16];
        let mut b = a.clone();
        rng.fill_bytes(&mut a);
        rng.fill_bytes(&mut b);
        let weights = rng.f128_vec(rows);
        let _ = field();
        let _ = domain();
        pool.install(|| {
            let expected = super::super::lookup_block(&a, &b, &weights, true);
            assert_eq!(aggregate_block(&a, &b, &weights), expected);
            let mut samples = [Vec::new(), Vec::new()];
            for round in 0..9 {
                for method in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = Instant::now();
                    let got = if method == 0 {
                        super::super::lookup_block(
                            black_box(&a),
                            black_box(&b),
                            black_box(&weights),
                            true,
                        )
                    } else {
                        aggregate_block(black_box(&a), black_box(&b), black_box(&weights))
                    };
                    black_box(got);
                    if round > 0 {
                        samples[method].push(start.elapsed().as_secs_f64() * 1000.0);
                    }
                }
            }
            for values in &mut samples {
                values.sort_by(f64::total_cmp);
            }
            let medians = samples.map(|values| (values[3] + values[4]) / 2.0);
            eprintln!(
                "NEON aggregate rows={rows} portable_ms={:.6} neon_ms={:.6} speedup={:.3}",
                medians[0],
                medians[1],
                medians[0] / medians[1]
            );
        });
    }
}
