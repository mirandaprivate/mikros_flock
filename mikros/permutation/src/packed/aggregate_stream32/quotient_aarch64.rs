//! Accumulate the three unreduced K32 quotient terms in NEON registers.

use super::{aggregate_tower, aggregate_tower::Weights, lagrange_forms};
use core::arch::aarch64::*;
use flock_field::F128;
use std::mem::transmute;

pub(super) struct FingerprintWeights {
    coords: Vec<[[u32; 4]; 3]>,
}

impl FingerprintWeights {
    pub(super) fn prepare(weights: &[F128], powers: &[F128]) -> Option<Self> {
        if weights.len() < 64 {
            return None;
        }
        // Karatsuba reconstruction at z gives low*(1+z), high*(z^2+z)
        // and mixed*z. Absorb these constants into the low equality weights.
        let factors = [F128::ONE + powers[1], powers[2] + powers[1], powers[1]];
        let weighted = factors.map(|factor| {
            let scaled: Vec<_> = weights.iter().map(|&w| w * factor).collect();
            aggregate_tower::prepare(&scaled).expect("the K32 tower has full rank")
        });
        let coords = (0..weights.len())
            .map(|i| std::array::from_fn(|j| weighted[j].coordinates(i)))
            .collect();
        Some(Self { coords })
    }
}

/// Accumulate each unreduced scalar term across the four K32 coordinates.
#[inline(always)]
unsafe fn accumulate(totals: &mut [[uint64x2_t; 4]; 3], raw: [uint64x2_t; 3], w: [u32; 4]) {
    // SAFETY: this module requires PMULL and all operands are initialized.
    unsafe {
        let [w0, w1, w2, w3] = w.map(u64::from);
        let w01 = transmute::<[u64; 2], poly64x2_t>([w0, w1]);
        let w23 = transmute::<[u64; 2], poly64x2_t>([w2, w3]);
        for (total, raw) in totals.iter_mut().zip(raw) {
            let raw = vgetq_lane_u64::<0>(raw);
            let duplicate = vreinterpretq_p64_u64(vdupq_n_u64(raw));
            let products = [
                vmull_p64(raw, w0),
                vmull_high_p64(duplicate, w01),
                vmull_p64(raw, w2),
                vmull_high_p64(duplicate, w23),
            ];
            for (dst, value) in total.iter_mut().zip(products) {
                *dst = veorq_u64(*dst, transmute::<u128, uint64x2_t>(value));
            }
        }
    }
}

#[inline(always)]
unsafe fn vector_weight(w: &[u32; 4]) -> [uint64x2_t; 2] {
    // SAFETY: every weight is one complete initialized 16-byte vector.
    unsafe {
        let w = vld1q_u32(w.as_ptr());
        [vmovl_u32(vget_low_u32(w)), vmovl_high_u32(w)]
    }
}

#[inline(always)]
unsafe fn accumulate_vector(
    totals: &mut [[uint64x2_t; 4]; 3],
    raw: [uint64x2_t; 3],
    [w01, w23]: [uint64x2_t; 2],
) {
    // SAFETY: PMULL is enabled, and each raw base product fits in its low lane.
    unsafe {
        let w01_high = vreinterpretq_p64_u64(w01);
        let w23_high = vreinterpretq_p64_u64(w23);
        let w0 = vgetq_lane_u64::<0>(w01);
        let w2 = vgetq_lane_u64::<0>(w23);
        for (total, raw) in totals.iter_mut().zip(raw) {
            let duplicate = vreinterpretq_p64_u64(vdupq_laneq_u64::<0>(raw));
            let value = vgetq_lane_u64::<0>(raw);
            let products = [
                vmull_p64(value, w0),
                vmull_high_p64(duplicate, w01_high),
                vmull_p64(value, w2),
                vmull_high_p64(duplicate, w23_high),
            ];
            for (dst, value) in total.iter_mut().zip(products) {
                *dst = veorq_u64(*dst, transmute::<u128, uint64x2_t>(value));
            }
        }
    }
}

#[derive(Clone, Copy)]
struct OverlappingWeight([uint64x2_t; 3]);

impl OverlappingWeight {
    #[inline(always)]
    unsafe fn load(coordinates: &[u32; 4]) -> Self {
        // SAFETY: the four coordinates form one complete 16-byte vector.
        unsafe {
            let bytes = vld1q_u8(coordinates.as_ptr().cast());
            Self([
                vreinterpretq_u64_u8(bytes),
                vreinterpretq_u64_u8(vextq_u8::<4>(bytes, bytes)),
                vreinterpretq_u64_u8(vextq_u8::<8>(bytes, bytes)),
            ])
        }
    }
}

/// Three products recover the four unreduced coordinates of a K32 dot.
/// Each input term is at most 64 bits, so the coordinate sums fit 96 bits.
#[derive(Clone, Copy)]
struct OverlappingDot([uint64x2_t; 3]);

impl OverlappingDot {
    #[inline(always)]
    fn zero() -> Self {
        // SAFETY: this module is compiled with NEON and PMULL enabled.
        Self([unsafe { vdupq_n_u64(0) }; 3])
    }

    #[inline(always)]
    unsafe fn add(&mut self, raw: uint64x2_t, weight: OverlappingWeight) {
        // SAFETY: both operands contain initialized packed polynomials.
        unsafe {
            let value = vgetq_lane_u64::<0>(raw);
            for (sum, weight) in self.0.iter_mut().zip(weight.0) {
                let product = vmull_p64(value, vgetq_lane_u64::<0>(weight));
                *sum = veorq_u64(*sum, transmute::<u128, uint64x2_t>(product));
            }
        }
    }

    fn recover(self) -> [u128; 4] {
        // The packed products are M_i = P_i + X^32 P_{i+1}. Each P_i has
        // at most three 32-bit limbs, so the fourth limb of M_i gives the
        // high limb of P_{i+1}. The first limb gives the low limb of P_i.
        // SAFETY: each full vector contains four 32-bit polynomial limbs.
        let [a, b, c] = unsafe {
            self.0
                .map(|product| transmute::<uint64x2_t, [u32; 4]>(product))
        };
        let limbs = |lo, mid, hi| u128::from(lo) | (u128::from(mid) << 32) | (u128::from(hi) << 64);
        let middle2 = b[2] ^ a[3];
        [
            limbs(a[0], a[1] ^ b[0], a[2] ^ b[1] ^ c[0]),
            limbs(b[0], b[1] ^ c[0], a[3]),
            limbs(c[0], middle2, b[3]),
            limbs(c[1] ^ middle2, c[2] ^ b[3], c[3]),
        ]
    }
}

#[inline(always)]
unsafe fn accumulate_overlapping(
    totals: &mut [OverlappingDot; 3],
    raw: [uint64x2_t; 3],
    weight: &[u32; 4],
) {
    // SAFETY: PMULL is enabled and each weight contains four complete coordinates.
    unsafe {
        let weight = OverlappingWeight::load(weight);
        for (total, product) in totals.iter_mut().zip(raw) {
            total.add(product, weight);
        }
    }
}

#[inline(always)]
unsafe fn raw_terms(a: [u32; 5], b: [u32; 5]) -> [uint64x2_t; 3] {
    // SAFETY: five complete K32 products span at most 64 bits apiece.
    unsafe {
        let [s, t, u, st, su] = std::array::from_fn(|i| {
            transmute::<u128, uint64x2_t>(vmull_p64(u64::from(a[i]), u64::from(b[i])))
        });
        // Accumulate p4 + p6 and p5 + p6 to keep the raw p6 product out
        // of the other two dependency chains. Reconstruct after the dot.
        #[cfg(target_feature = "sha3")]
        let fourth_plus_sixth = vreinterpretq_u64_u8(veor3q_u8(
            vreinterpretq_u8_u64(su),
            vreinterpretq_u8_u64(u),
            vreinterpretq_u8_u64(t),
        ));
        #[cfg(not(target_feature = "sha3"))]
        let fourth_plus_sixth = veorq_u64(veorq_u64(su, u), t);
        [fourth_plus_sixth, veorq_u64(st, t), s]
    }
}

fn quotient_terms([fourth_plus_sixth, fifth_plus_sixth, sixth]: [F128; 3]) -> [F128; 3] {
    [fourth_plus_sixth + sixth, fifth_plus_sixth + sixth, sixth]
}

pub(super) fn degree_one(bytes: &[u8], weights: &Weights, modulus: u32) -> Vec<F128> {
    if let Some(compact) = weights.quotient_coordinates() {
        return degree_one_inner::<true>(bytes, weights, compact, modulus);
    }
    degree_one_inner::<false>(bytes, weights, &[], modulus)
}

fn degree_one_inner<const VECTOR: bool>(
    bytes: &[u8],
    weights: &Weights,
    compact: &[[u32; 4]],
    modulus: u32,
) -> Vec<F128> {
    assert!(!VECTOR || compact.len() * 32 == bytes.len());
    // SAFETY: AES enables PMULL, and each row and weight are read at their full
    // initialized size. Unreduced products occupy all 128 bits of a vector.
    unsafe {
        let zero = vdupq_n_u64(0);
        let mut totals = [[zero; 4]; 3];
        for (row, bytes) in bytes.as_chunks::<32>().0.iter().enumerate() {
            let words = bytes.as_chunks::<4>().0;
            let forms = |offset: usize| {
                lagrange_forms(
                    std::array::from_fn(|column| u32::from_le_bytes(words[offset + column])),
                    modulus,
                )
            };
            let terms = raw_terms(forms(0), forms(4));
            if VECTOR {
                accumulate_vector(&mut totals, terms, vector_weight(&compact[row]));
            } else {
                accumulate(&mut totals, terms, weights.coordinates(row));
            }
        }
        quotient_terms(totals.map(|totals| {
            weights.compose_wide(totals.map(|total| transmute::<uint64x2_t, u128>(total)))
        }))
        .to_vec()
    }
}

/// Accumulate the three degree-one quotient terms for each parity of the
/// lowest row coordinate. The same weight is used for both rows in a pair.
pub(super) fn degree_one_by_parity(
    bytes: &[u8],
    weights: &Weights,
    modulus: u32,
) -> [[F128; 3]; 2] {
    let (pairs, tail) = bytes.as_chunks::<64>();
    let compact = weights
        .quotient_coordinates()
        .expect("conditional leaf dots require compact weights");
    assert!(tail.is_empty());
    assert_eq!(pairs.len(), compact.len());
    [
        degree_one_strided::<0>(pairs, weights, compact, modulus),
        degree_one_strided::<1>(pairs, weights, compact, modulus),
    ]
}

#[inline(always)]
fn leaf_interpolants(row: &[u8; 32], modulus: u32) -> [[u32; 5]; 2] {
    let words = row.as_chunks::<4>().0;
    let word = |i| u32::from_le_bytes(words[i]);
    [
        lagrange_forms([word(0), word(1), word(2), word(3)], modulus),
        lagrange_forms([word(4), word(5), word(6), word(7)], modulus),
    ]
}

fn degree_one_strided<const PARITY: usize>(
    pairs: &[[u8; 64]],
    weights: &Weights,
    compact: &[[u32; 4]],
    modulus: u32,
) -> [F128; 3] {
    let mut totals = [OverlappingDot::zero(); 3];
    // SAFETY: the checked input has two complete 32-byte rows per weight.
    // A separate scan per parity bounds the number of live accumulators.
    unsafe {
        for (pair, weight) in pairs.iter().zip(compact) {
            let [a, b] = leaf_interpolants(&pair.as_chunks::<32>().0[PARITY], modulus);
            accumulate_overlapping(&mut totals, raw_terms(a, b), weight);
        }
    }
    quotient_terms(totals.map(|dot| weights.compose_wide(dot.recover())))
}

pub(super) fn degree_two(
    bytes: &[u8],
    weights: &Weights,
    fingerprint: &FingerprintWeights,
    modulus: u32,
) -> [F128; 3] {
    let (rows, tail) = bytes.as_chunks::<64>();
    assert!(tail.is_empty());
    assert_eq!(rows.len(), fingerprint.coords.len());
    let mut totals = [OverlappingDot::zero(); 3];
    // SAFETY: AES enables PMULL; all accesses use fixed-width raw source rows.
    unsafe {
        for (bytes, [w0, w1, w2]) in rows.iter().zip(&fingerprint.coords) {
            let words = bytes.as_chunks::<4>().0;
            let forms = |offset: usize, degree: usize| {
                lagrange_forms(
                    std::array::from_fn(|column| {
                        u32::from_le_bytes(words[offset + 2 * column + degree])
                    }),
                    modulus,
                )
            };
            let [a0, a1] = [forms(0, 0), forms(0, 1)];
            let [b0, b1] = [forms(8, 0), forms(8, 1)];
            let sum = |a: [u32; 5], b: [u32; 5]| std::array::from_fn(|i| a[i] ^ b[i]);
            accumulate_overlapping(&mut totals, raw_terms(a0, b0), w0);
            accumulate_overlapping(&mut totals, raw_terms(a1, b1), w1);
            accumulate_overlapping(&mut totals, raw_terms(sum(a0, a1), sum(b0, b1)), w2);
        }
    }
    quotient_terms(totals.map(|dot| weights.compose_wide(dot.recover())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotient_accumulation_basis_matches_scalar_terms() {
        let field = crate::field::FastField::for_width(32).unwrap();
        let modulus = field.reduction_constants32().0;
        let mut state = 0x1d36_8b12_8192_6f53u64;
        for _ in 0..256 {
            let [a, b]: [[u32; 4]; 2] = std::array::from_fn(|_| {
                std::array::from_fn(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u32
                })
            });
            let [expected, _, _] =
                super::super::high_terms::<1>(&a.map(|x| [x, 0]), &b.map(|x| [x, 0]), modulus);
            // SAFETY: this module requires PMULL; each form is initialized.
            let actual = unsafe {
                raw_terms(lagrange_forms(a, modulus), lagrange_forms(b, modulus))
                    .map(|value| F128::new(vgetq_lane_u64::<0>(value), vgetq_lane_u64::<1>(value)))
            };
            assert_eq!(
                quotient_terms(actual),
                expected.map(|value| F128::new(value, 0))
            );
        }
    }

    #[test]
    fn overlapping_dot_recovers_all_coordinate_products() {
        // SAFETY: PMULL is enabled and every operand is a full polynomial.
        unsafe {
            for bit in 0..95 {
                let raw_bit = bit.min(63);
                for coordinate in 0..4 {
                    let mut weights = [0; 4];
                    weights[coordinate] = 1u32 << (bit - raw_bit);
                    let raw = 1u64 << raw_bit;
                    let mut sum = OverlappingDot::zero();
                    sum.add(vdupq_n_u64(raw), OverlappingWeight::load(&weights));
                    let mut expected = [0; 4];
                    expected[coordinate] = 1u128 << bit;
                    assert_eq!(sum.recover(), expected);
                }
            }
        }
    }

    #[test]
    fn degree_one_parities_match_separate_rows() {
        let field = crate::field::FastField::for_width(32).unwrap();
        let modulus = field.reduction_constants32().0;
        let pairs: Vec<[u8; 64]> = (0..128u64)
            .map(|i| {
                std::array::from_fn(|j| {
                    let x = (64 * i + j as u64).wrapping_mul(0xd6e8_feb8_6659_fd93);
                    (x ^ (x >> 33)) as u8
                })
            })
            .collect();
        let low: Vec<_> = (0..128u64)
            .map(|i| F128::new(i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i.rotate_left(46)))
            .collect();
        let weights = aggregate_tower::prepare_leaf_quotient(&low).unwrap();
        let expected = std::array::from_fn(|parity| {
            let rows: Vec<_> = pairs
                .iter()
                .flat_map(|pair| pair.as_chunks::<32>().0[parity])
                .collect();
            <[F128; 3]>::try_from(degree_one(&rows, &weights, modulus)).unwrap()
        });
        assert_eq!(
            degree_one_by_parity(pairs.as_flattened(), &weights, modulus),
            expected
        );
    }

    #[test]
    fn fingerprint_weights_match_degree_two_coefficient_dots() {
        let field = crate::field::FastField::for_width(32).unwrap();
        let modulus = field.reduction_constants32().0;
        let mut bytes = vec![0u8; 64 * 128];
        for (i, word) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (i as u64).wrapping_mul(0xd6e8_feb8_6659_fd93);
            *word = ((x ^ (x >> 33)) as u32).to_le_bytes();
        }
        let low: Vec<_> = (0..128u64)
            .map(|i| F128::new(i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i.rotate_left(46)))
            .collect();
        let weights = aggregate_tower::prepare(&low).unwrap();
        let coefficients = super::super::quotient_dot::<2, 9, 64>(&bytes, &weights, modulus);
        for z in [F128::ZERO, F128::ONE, F128::new(0x9413_7c12, 0x256b_9123)] {
            let powers = [F128::ONE, z, z.square()];
            let expected: [F128; 3] = std::array::from_fn(|i| {
                coefficients[3 * i..3 * (i + 1)]
                    .iter()
                    .zip(powers)
                    .fold(F128::ZERO, |sum, (&coefficient, power)| {
                        sum + coefficient * power
                    })
            });
            let fingerprint = FingerprintWeights::prepare(&low, &powers).unwrap();
            assert_eq!(
                degree_two(&bytes, &weights, &fingerprint, modulus),
                expected
            );
        }
    }
}
