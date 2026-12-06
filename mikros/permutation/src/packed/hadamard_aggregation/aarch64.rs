//! Row-wise ARM Hadamard interpolation with factored, online row weights.
//!
//! Fixed nibble maps interpolate all adjacent-coset points together. Low tensor
//! weights are cached only after the challenge and reused across high blocks;
//! this is the same unnormalized sum, with no inversion or changed transcript.

use super::super::{
    Domain, domain,
    small_samples::{byte_products, coset_plan},
};
use crate::field::raw;
use flock_core::pcs::functional::row_weights;
use flock_field::{F128, F256Unreduced, gf2_8::neon::gf8_mul_vec16};
use rayon::prelude::*;
use std::{
    arch::aarch64::{vdupq_n_u8, veorq_u8, vld1q_u8, vst1q_u8},
    sync::OnceLock,
};

struct Plan {
    kappa: usize,
    // [physical input nibble][nibble value][coset position], padded to kappa.
    maps: Vec<u8>,
    // One source byte holds 1, 2 or 4 actual subfield coordinates.
    lift: [[u8; 4]; 256],
}

#[derive(Clone, Copy, Debug)]
#[cfg(test)]
enum WeightLayout {
    LegacyBoxes,
    ContiguousBytes,
    ContiguousNibbles,
}

#[derive(Clone, Copy, Debug)]
#[cfg(test)]
struct WeightTuning {
    low_bits: usize,
    layout: WeightLayout,
}

#[cfg(test)]
std::thread_local! {
    static WEIGHT_TUNING_OVERRIDE: std::cell::Cell<Option<WeightTuning>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
fn with_weight_tuning<T>(value: WeightTuning, run: impl FnOnce() -> T) -> T {
    assert!((4..=8).contains(&value.low_bits));
    assert!(!matches!(value.layout, WeightLayout::LegacyBoxes) || value.low_bits == 8);
    struct Restore(Option<WeightTuning>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WEIGHT_TUNING_OVERRIDE.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(WEIGHT_TUNING_OVERRIDE.with(|slot| slot.replace(Some(value))));
    run()
}

impl Plan {
    fn new(domain: &Domain) -> Option<Self> {
        let bits = domain.base.base.bits;
        if !matches!(bits, 2 | 4 | 8)
            || domain.field.base.bits != 8
            || domain.field.multiply(0x80, 2) != 0x1b
        {
            return None;
        }
        let kappa = domain.kappa;
        let products = byte_products(domain.field);
        let mut maps = vec![0; 32 * 16 * kappa];
        for nibble in 0..32 {
            let images: [[u8; 64]; 4] = std::array::from_fn(|bit| {
                let input_bit = 4 * nibble + bit;
                let column = input_bit / bits;
                let digit = domain.lift(1 << (input_bit % bits)) as usize;
                let mut values = [0; 64];
                for (out, weights) in values.iter_mut().zip(&domain.off_weights) {
                    *out = products[weights[column] as usize][digit];
                }
                values
            });
            for value in 1usize..16 {
                let previous = (value & (value - 1)) * kappa;
                let current = value * kappa;
                let table = &mut maps[nibble * 16 * kappa..(nibble + 1) * 16 * kappa];
                for i in 0..kappa {
                    table[current + i] =
                        table[previous + i] ^ images[value.trailing_zeros() as usize][i];
                }
            }
        }
        let lift = std::array::from_fn(|byte| {
            std::array::from_fn(|digit| {
                if digit < 8 / bits {
                    domain.lift((byte >> (digit * bits)) as u128 & domain.base.base.mask()) as u8
                } else {
                    0
                }
            })
        });
        Some(Self { kappa, maps, lift })
    }

    fn products(&self, a: F128, b: F128, out: &mut [u8]) {
        assert_eq!(out.len(), 2 * self.kappa);
        match self.kappa {
            16 => self.products_width::<16>(a, b, out),
            32 => self.products_width::<32>(a, b, out),
            64 => self.products_width::<64>(a, b, out),
            _ => unreachable!("ARM Hadamard supports K2/K4/K8"),
        }
    }

    #[inline]
    fn products_width<const K: usize>(&self, a: F128, b: F128, out: &mut [u8]) {
        let a = raw(a).to_le_bytes();
        let b = raw(b).to_le_bytes();
        let mut original_a = [0; 64];
        let mut original_b = [0; 64];
        for byte in 0..16 {
            for digit in 0..K / 16 {
                original_a[byte * (K / 16) + digit] = self.lift[a[byte] as usize][digit];
                original_b[byte * (K / 16) + digit] = self.lift[b[byte] as usize][digit];
            }
        }
        // SAFETY: aarch64 guarantees NEON, and the selected field is AES
        // GF256. Every nibble table entry and source lane has K initialized
        // bytes, and out contains exactly 2*K writable bytes. The unused last
        // coset point is zero-padded and discarded after aggregation.
        unsafe {
            let mut left = [vdupq_n_u8(0); 4];
            let mut right = [vdupq_n_u8(0); 4];
            for byte in 0..16 {
                let lo = byte * 2 * 16 * K;
                let hi = lo + 16 * K;
                let al = self.maps.as_ptr().add(lo + (a[byte] as usize & 15) * K);
                let ah = self.maps.as_ptr().add(hi + (a[byte] as usize >> 4) * K);
                let bl = self.maps.as_ptr().add(lo + (b[byte] as usize & 15) * K);
                let bh = self.maps.as_ptr().add(hi + (b[byte] as usize >> 4) * K);
                for lane in 0..K / 16 {
                    let offset = lane * 16;
                    left[lane] = veorq_u8(
                        left[lane],
                        veorq_u8(vld1q_u8(al.add(offset)), vld1q_u8(ah.add(offset))),
                    );
                    right[lane] = veorq_u8(
                        right[lane],
                        veorq_u8(vld1q_u8(bl.add(offset)), vld1q_u8(bh.add(offset))),
                    );
                }
            }
            for lane in 0..K / 16 {
                let offset = lane * 16;
                vst1q_u8(
                    out.as_mut_ptr().add(offset),
                    gf8_mul_vec16(
                        vld1q_u8(original_a.as_ptr().add(offset)),
                        vld1q_u8(original_b.as_ptr().add(offset)),
                    ),
                );
                vst1q_u8(
                    out.as_mut_ptr().add(K + offset),
                    gf8_mul_vec16(left[lane], right[lane]),
                );
            }
        }
    }
}

fn plan(bits: usize) -> Option<&'static Plan> {
    static PLANS: [OnceLock<Option<Plan>>; 3] = [const { OnceLock::new() }; 3];
    let index = match bits {
        2 => 0,
        4 => 1,
        8 => 2,
        _ => return None,
    };
    PLANS[index]
        .get_or_init(|| Plan::new(domain(bits).ok()?.as_ref()))
        .as_ref()
}

pub(super) fn warmup(bits: usize) {
    if bits == 16 {
        let domain = domain(bits).expect("Hadamard field width");
        let _ = coset_plan::<2>(&domain);
        return;
    }
    let _ = plan(bits);
}

// The challenge-dependent low-row maps are built online, at most 256 maps.
// Reusing them in every high block saves per-row F128-to-tower conversion and
// repeated 256-entry weight-table construction, while retaining absolute scale.
#[cfg(test)]
fn low_tables(weights: &[F128], basis: &[F128]) -> Vec<Option<Box<[F128; 256]>>> {
    weights
        .iter()
        .map(|&weight| {
            if weight.is_zero() {
                return None;
            }
            let images: [F128; 8] = std::array::from_fn(|bit| basis[bit] * weight);
            let mut table = Box::new([F128::ZERO; 256]);
            for value in 1usize..256 {
                table[value] = table[value & (value - 1)] + images[value.trailing_zeros() as usize];
            }
            Some(table)
        })
        .collect()
}

pub(super) fn evaluations(
    a: &[F128],
    b: &[F128],
    bits: usize,
    rows: &[[F128; 2]],
) -> Option<Vec<F128>> {
    if bits == 16 {
        return evaluations_word(a, b, rows);
    }
    #[cfg(test)]
    if let Some(tuning) = WEIGHT_TUNING_OVERRIDE.with(|slot| slot.get()) {
        return match tuning.layout {
            WeightLayout::LegacyBoxes => evaluations_legacy(a, b, bits, rows),
            WeightLayout::ContiguousBytes => {
                evaluations_contiguous::<256>(a, b, bits, rows, tuning.low_bits)
            }
            WeightLayout::ContiguousNibbles => {
                evaluations_contiguous::<32>(a, b, bits, rows, tuning.low_bits)
            }
        };
    }
    // The M3 sweep favored sixteen contiguous byte maps. At most 64 KiB
    // of table payload is rebuilt online and reused across the high blocks.
    evaluations_contiguous::<256>(a, b, bits, rows, 4)
}

/// Read each source row once. The public coset map yields all seven off-node
/// evaluations together; accumulate the two coordinate bytes separately using
/// the tensor weights shared by all blocks.
fn evaluations_word(a: &[F128], b: &[F128], rows: &[[F128; 2]]) -> Option<Vec<F128>> {
    let d = domain(16).ok()?;
    let plan = coset_plan::<2>(&d);
    let field = d.field;
    let n_lo = rows.len().min(3);
    let low = row_weights(&rows[..n_lo]);
    let high = row_weights(&rows[n_lo..]);
    let basis = field.base.basis();
    let low_bytes = contiguous_tables::<256>(&low, &basis[..8]);
    let high_bytes = contiguous_tables::<256>(&low, &basis[8..]);
    let block = |index: usize| {
        let mut values = [F128::ZERO; 15];
        for (lo, hi) in low_bytes.iter().zip(&high_bytes) {
            let input = index * low.len() + lo.offset;
            let left = raw(a[input]);
            let right = raw(b[input]);
            let [left_coset, right_coset] = plan.pair(left, right);
            let add_product = |sum: &mut F128, a: u16, b: u16| {
                let product = field.multiply16(a, b);
                *sum += lo.table[(product & 255) as usize] + hi.table[(product >> 8) as usize];
            };
            for (node, sum) in values[..8].iter_mut().enumerate() {
                let shift = 16 * node;
                add_product(sum, (left >> shift) as u16, (right >> shift) as u16);
            }
            for (node, sum) in values[8..].iter_mut().enumerate() {
                let shift = 16 * node;
                add_product(
                    sum,
                    (left_coset >> shift) as u16,
                    (right_coset >> shift) as u16,
                );
            }
        }
        values
    };
    if high.as_slice() == [F128::ONE] {
        return Some(block(0).to_vec());
    }
    let blocks_per_job = high.len().div_ceil(rayon::current_num_threads());
    let zeros = [F256Unreduced::ZERO; 15];
    let sums = high
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, weights)| {
            let mut sums = zeros;
            for (index, &weight) in weights.iter().enumerate() {
                if !weight.is_zero() {
                    for (sum, value) in sums.iter_mut().zip(block(job * blocks_per_job + index)) {
                        *sum ^= value.mul_unreduced(weight);
                    }
                }
            }
            sums
        })
        .reduce(
            || zeros,
            |left, right| std::array::from_fn(|i| left[i] ^ right[i]),
        );
    Some(sums.into_iter().map(F256Unreduced::reduce).collect())
}

#[cfg(test)]
fn evaluations_legacy(
    a: &[F128],
    b: &[F128],
    bits: usize,
    rows: &[[F128; 2]],
) -> Option<Vec<F128>> {
    let plan = plan(bits)?;
    let count = 2 * plan.kappa;
    let n_lo = rows.len().min(8);
    let low = row_weights(&rows[..n_lo]);
    let high = row_weights(&rows[n_lo..]);
    let d = domain(bits).ok()?;
    let tables = low_tables(&low, d.field.base.basis());
    let block = |index: usize| {
        let mut values = vec![F128::ZERO; count];
        let mut products = [0; 128];
        for (offset, table) in tables.iter().enumerate() {
            let Some(table) = table else {
                continue;
            };
            let row = index * low.len() + offset;
            plan.products(a[row], b[row], &mut products[..count]);
            for (sum, &product) in values.iter_mut().zip(&products) {
                *sum += table[product as usize];
            }
        }
        values
    };
    if high.as_slice() == [F128::ONE] {
        let mut values = block(0);
        values.pop();
        return Some(values);
    }
    let blocks_per_job = high.len().div_ceil(rayon::current_num_threads());
    let sums = high
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, weights)| {
            let mut sums = vec![F256Unreduced::ZERO; count];
            for (index, &weight) in weights.iter().enumerate() {
                if weight.is_zero() {
                    continue;
                }
                let values = block(job * blocks_per_job + index);
                for (sum, value) in sums.iter_mut().zip(values) {
                    *sum ^= value.mul_unreduced(weight);
                }
            }
            sums
        })
        .reduce(
            || vec![F256Unreduced::ZERO; count],
            |mut a, b| {
                for (a, b) in a.iter_mut().zip(b) {
                    *a ^= b;
                }
                a
            },
        );
    let mut values: Vec<_> = sums.into_iter().map(F256Unreduced::reduce).collect();
    values.pop();
    Some(values)
}

struct WeightedRow<const ENTRIES: usize> {
    offset: usize,
    table: [F128; ENTRIES],
}

fn contiguous_tables<const ENTRIES: usize>(
    weights: &[F128],
    basis: &[F128],
) -> Vec<WeightedRow<ENTRIES>> {
    assert!(matches!(ENTRIES, 32 | 256));
    // Reserve once rather than growing/reallocating a large cache or keeping
    // one malloc allocation per row. Vec length exposes only initialized rows.
    let mut tables = Vec::with_capacity(weights.len());
    for (offset, &weight) in weights.iter().enumerate() {
        if weight.is_zero() {
            continue;
        }
        let images: [F128; 8] = std::array::from_fn(|bit| basis[bit] * weight);
        let mut table = [F128::ZERO; ENTRIES];
        if ENTRIES == 32 {
            for half in 0..2 {
                for value in 1usize..16 {
                    table[16 * half + value] = table[16 * half + (value & (value - 1))]
                        + images[4 * half + value.trailing_zeros() as usize];
                }
            }
        } else {
            for value in 1usize..256 {
                table[value] = table[value & (value - 1)] + images[value.trailing_zeros() as usize];
            }
        }
        tables.push(WeightedRow { offset, table });
    }
    tables
}

fn evaluations_contiguous<const ENTRIES: usize>(
    a: &[F128],
    b: &[F128],
    bits: usize,
    rows: &[[F128; 2]],
    low_bits: usize,
) -> Option<Vec<F128>> {
    let plan = plan(bits)?;
    let count = 2 * plan.kappa;
    let n_lo = rows.len().min(low_bits);
    let low = row_weights(&rows[..n_lo]);
    let high = row_weights(&rows[n_lo..]);
    let d = domain(bits).ok()?;
    let tables = contiguous_tables::<ENTRIES>(&low, d.field.base.basis());
    let block = |index: usize| {
        let mut values = vec![F128::ZERO; count];
        let mut products = [0; 128];
        for row in &tables {
            let input = index * low.len() + row.offset;
            plan.products(a[input], b[input], &mut products[..count]);
            for (sum, &product) in values.iter_mut().zip(&products) {
                let product = product as usize;
                *sum += if ENTRIES == 32 {
                    row.table[product & 15] + row.table[16 + (product >> 4)]
                } else {
                    row.table[product]
                };
            }
        }
        values
    };
    if high.as_slice() == [F128::ONE] {
        let mut values = block(0);
        values.pop();
        return Some(values);
    }
    let blocks_per_job = high.len().div_ceil(rayon::current_num_threads());
    let sums = high
        .par_chunks(blocks_per_job)
        .enumerate()
        .map(|(job, weights)| {
            let mut sums = vec![F256Unreduced::ZERO; count];
            for (index, &weight) in weights.iter().enumerate() {
                if weight.is_zero() {
                    continue;
                }
                let values = block(job * blocks_per_job + index);
                for (sum, value) in sums.iter_mut().zip(values) {
                    *sum ^= value.mul_unreduced(weight);
                }
            }
            sums
        })
        .reduce(
            || vec![F256Unreduced::ZERO; count],
            |mut left, right| {
                for (left, right) in left.iter_mut().zip(right) {
                    *left ^= right;
                }
                left
            },
        );
    let mut values: Vec<_> = sums.into_iter().map(F256Unreduced::reduce).collect();
    values.pop();
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_field::test_rng::Rng;

    fn compact_tunings() -> Vec<WeightTuning> {
        let mut tunings = vec![WeightTuning {
            low_bits: 8,
            layout: WeightLayout::LegacyBoxes,
        }];
        for low_bits in 4..=8 {
            tunings.push(WeightTuning {
                low_bits,
                layout: WeightLayout::ContiguousBytes,
            });
            tunings.push(WeightTuning {
                low_bits,
                layout: WeightLayout::ContiguousNibbles,
            });
        }
        tunings
    }

    #[test]
    fn compact_hadamard_weight_caches_match_scalar_with_arbitrary_zero_and_parallel_factors() {
        let mut rng = Rng::new(0xa641_4841_4403);
        for bits in [2, 4, 8] {
            let d = domain(bits).unwrap();
            for log in [0usize, 4, 8, 9] {
                let a = rng.f128_vec(1 << log);
                let b = rng.f128_vec(1 << log);
                for pattern in 0..4 {
                    let mut factors: Vec<_> = (0..log).map(|_| [rng.f128(), rng.f128()]).collect();
                    if log > 0 {
                        match pattern {
                            1 => factors[0] = [F128::ZERO; 2],
                            2 => factors.iter_mut().enumerate().for_each(|(axis, pair)| {
                                *pair = if axis % 2 == 0 {
                                    [F128::ZERO, F128::ONE]
                                } else {
                                    [F128::ONE, F128::ZERO]
                                }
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
                    let mut expected = vec![F128::ZERO; 2 * d.kappa];
                    for row in 0..a.len() {
                        // Independent low-index-bit factor formula; no
                        // normalization, low/high splitting, or cache helper.
                        let weight = factors
                            .iter()
                            .enumerate()
                            .fold(F128::ONE, |value, (axis, pair)| {
                                value * pair[(row >> axis) & 1]
                            });
                        for (sum, value) in expected
                            .iter_mut()
                            .zip(reference_products(a[row], b[row], &d))
                        {
                            *sum += d.field.embed(value.into()) * weight;
                        }
                    }
                    expected.pop();
                    let expected_bytes = bincode::serialize(&expected).unwrap();
                    for tuning in compact_tunings() {
                        for threads in [1, 4] {
                            let actual = rayon::ThreadPoolBuilder::new()
                                .num_threads(threads)
                                .build()
                                .unwrap()
                                .install(|| {
                                    with_weight_tuning(tuning, || {
                                        evaluations(&a, &b, bits, &factors).unwrap()
                                    })
                                });
                            assert_eq!(
                                actual, expected,
                                "bits={bits}, log={log}, pattern={pattern}, tuning={tuning:?}, threads={threads}"
                            );
                            assert_eq!(bincode::serialize(&actual).unwrap(), expected_bytes);
                        }
                    }
                }
            }
        }
    }

    /// This isolates the online certificate aggregation, without relocating
    /// any row/weight work. All candidates consume identical inputs/factors
    /// and emit byte-identical certificate evaluations. Full proof receipts
    /// are checked with the existing standalone worker after selecting a
    /// production default; these component bytes are not a complete proof.
    #[test]
    #[ignore = "single-thread Hadamard 2/4/8 online weight-cache sweep"]
    fn microbench_hadamard_weight_cache_sweep() {
        use std::{hint::black_box, mem::size_of, time::Instant};
        let mut rng = Rng::new(0xa641_4841_4404);
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
            for bits in [2usize,4,8] {
                let d = domain(bits).unwrap();
                let log_rows = 20 - d.kappa.ilog2() as usize;
                let a = rng.f128_vec(1 << log_rows);
                let b = rng.f128_vec(1 << log_rows);
                let factors: Vec<_> = (0..log_rows).map(|_| {let x=rng.f128();[F128::ONE+x,x]}).collect();
                let mut inputs = blake3::Hasher::new();
                for &word in a.iter().chain(&b) {inputs.update(&raw(word).to_le_bytes());}
                for pair in &factors {for &value in pair {inputs.update(&raw(value).to_le_bytes());}}
                let input_hash = inputs.finalize();
                let _ = plan(bits).unwrap();
                let expected = evaluations_legacy(&a,&b,bits,&factors).unwrap();
                let expected_bytes = bincode::serialize(&expected).unwrap();
                let certificate_hash = blake3::hash(&expected_bytes);
                let tunings = compact_tunings();
                let mut samples: Vec<Vec<f64>> = vec![Vec::new();tunings.len()];
                for round in 0..9 {
                    let order: Vec<_> = if round % 2 == 0 {(0..tunings.len()).collect()}else{(0..tunings.len()).rev().collect()};
                    for index in order {
                        let tuning = tunings[index];
                        with_weight_tuning(tuning, || {
                            let start = Instant::now();
                            let actual = evaluations(black_box(&a),black_box(&b),bits,black_box(&factors)).unwrap();
                            let elapsed = start.elapsed().as_secs_f64()*1000.0;
                            black_box(&actual);
                            assert_eq!(actual,expected);
                            assert_eq!(bincode::serialize(&actual).unwrap(),expected_bytes);
                            if round >= 2 {samples[index].push(elapsed);}
                        });
                    }
                }
                for (tuning,mut samples) in tunings.into_iter().zip(samples) {
                    samples.sort_by(f64::total_cmp);
                    let low_rows = 1usize << tuning.low_bits.min(log_rows);
                    let (layout,entries,capacity,allocations) = match tuning.layout {
                        WeightLayout::LegacyBoxes => ("legacy-boxes",256,low_rows*(size_of::<[F128;256]>()+size_of::<Option<Box<[F128;256]>>>()),low_rows+1),
                        WeightLayout::ContiguousBytes => ("contiguous-bytes",256,low_rows*size_of::<WeightedRow<256>>(),1),
                        WeightLayout::ContiguousNibbles => ("contiguous-nibbles",32,low_rows*size_of::<WeightedRow<32>>(),1),
                    };
                    eprintln!(
                        "hadamard_weight_cache_sweep bits={} logical_values={} packed_rows={} low_bits={} layout={} samples={} warmups=2 prover_certificate_ms_median={:.9} table_payload_kib={} cache_capacity_kib={:.6} cache_allocations_upper_bound={} capacity_is_not_rss=true inputs_and_factors_blake3={} certificate_evaluations_blake3={} certificate_bytes_identical=true",
                        bits,1usize<<20,a.len(),tuning.low_bits,layout,samples.len(),samples[3],
                        low_rows*entries*size_of::<F128>()/1024,capacity as f64/1024.0,allocations,
                        input_hash.to_hex(),certificate_hash.to_hex(),
                    );
                }
            }
        });
    }

    fn reference_products(a: F128, b: F128, d: &Domain) -> Vec<u8> {
        let coordinate = |word: F128, col: usize| {
            d.lift((raw(word) >> (d.base.base.bits * col)) & d.base.base.mask())
        };
        let mut out: Vec<_> = (0..d.kappa)
            .map(|col| d.field.multiply(coordinate(a, col), coordinate(b, col)) as u8)
            .collect();
        for weights in &d.off_weights {
            let interpolate = |word| {
                weights.iter().enumerate().fold(0, |sum, (col, &weight)| {
                    sum ^ d.field.multiply(coordinate(word, col), weight)
                })
            };
            out.push(d.field.multiply(interpolate(a), interpolate(b)) as u8);
        }
        out.push(0);
        out
    }

    #[test]
    fn hadamard_neon_products_match_scalar_for_every_input_bit_and_dense_rows() {
        let mut rng = Rng::new(0xa641_4841_4401);
        for bits in [2, 4, 8] {
            let d = domain(bits).unwrap();
            let plan = plan(bits).unwrap();
            for index in 0..164 {
                let a = if index < 128 {
                    crate::field::from_raw(1u128 << index)
                } else {
                    rng.f128()
                };
                let b = if index < 128 {
                    crate::field::from_raw(u128::MAX)
                } else {
                    rng.f128()
                };
                let mut got = vec![0; 2 * d.kappa];
                plan.products(a, b, &mut got);
                assert_eq!(
                    got,
                    reference_products(a, b, &d),
                    "bits={bits}, input={index}"
                );
            }
        }
    }

    #[test]
    fn hadamard_neon_factoring_preserves_arbitrary_zero_boolean_and_parallel_weights() {
        let mut rng = Rng::new(0xa641_4841_4402);
        for bits in [2, 4, 8] {
            let d = domain(bits).unwrap();
            for log in [0, 1, 6, 8, 9] {
                let a = rng.f128_vec(1 << log);
                let b = rng.f128_vec(1 << log);
                for sparse in [false, true] {
                    let mut factors: Vec<_> = (0..log).map(|_| [rng.f128(), rng.f128()]).collect();
                    if sparse && log != 0 {
                        factors[0] = [F128::ZERO, F128::ONE];
                    }
                    if sparse && log > 1 {
                        factors[1] = [F128::new(3, 7); 2];
                    }
                    let weights = row_weights(&factors);
                    let mut expected = vec![F128::ZERO; 2 * d.kappa];
                    for row in 0..a.len() {
                        for (out, value) in expected
                            .iter_mut()
                            .zip(reference_products(a[row], b[row], &d))
                        {
                            *out += d.field.embed(value.into()) * weights[row];
                        }
                    }
                    expected.pop();
                    for threads in [1, 4] {
                        let actual = rayon::ThreadPoolBuilder::new()
                            .num_threads(threads)
                            .build()
                            .unwrap()
                            .install(|| evaluations(&a, &b, bits, &factors).unwrap());
                        assert_eq!(
                            actual, expected,
                            "bits={bits}, log={log}, sparse={sparse}, threads={threads}"
                        );
                    }
                }
            }
        }
    }
}
