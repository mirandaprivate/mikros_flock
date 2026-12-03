//! Fixed additive-coset transform for four independent K8 rows.

use super::Domain;
#[cfg(target_feature = "avx512vbmi")]
use super::Polys;
use std::{arch::x86_64::*, sync::OnceLock};

#[repr(C, align(64))]
struct Stage {
    exchange: [u8; 64],
    inverse: [u8; 64],
    forward: [u8; 64],
    high: __mmask64,
}

pub(in super::super) struct Plan {
    lower: [Stage; 3],
    top: u8,
}

impl Plan {
    pub(in super::super) fn get(domain: &Domain) -> &'static Self {
        static PLAN: OnceLock<Plan> = OnceLock::new();
        PLAN.get_or_init(|| Self::new(domain))
    }

    fn new(domain: &Domain) -> Self {
        assert_eq!((domain.field.base.bits, domain.kappa), (8, 16));
        let lower = std::array::from_fn(|level| {
            let half = 1 << level;
            let count = 16 / (2 * half);
            let weights = &domain.coset_twiddles[level];
            Stage {
                exchange: std::array::from_fn(|lane| ((lane % 16) ^ half) as u8),
                inverse: std::array::from_fn(|lane| weights[lane % 16 / (2 * half)] as u8),
                forward: std::array::from_fn(|lane| {
                    weights[count + lane % 16 / (2 * half)] as u8 ^ u8::from(lane & half != 0)
                }),
                high: (0..64).fold(0, |mask, lane| mask | (u64::from(lane & half != 0) << lane)),
            }
        });
        Self {
            lower,
            top: domain.coset_twiddles[3][1] as u8,
        }
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    pub(super) fn leaves(&self, bytes: &[u8; 128]) -> (__m512i, __m512i) {
        // SAFETY: The array contains two complete 64-byte vectors.
        let (low, high) = unsafe {
            (
                _mm512_loadu_si512(bytes.as_ptr().cast()),
                _mm512_loadu_si512(bytes.as_ptr().add(64).cast()),
            )
        };
        let left = _mm512_setr_epi64(0, 1, 4, 5, 8, 9, 12, 13);
        let right = _mm512_add_epi64(left, _mm512_set1_epi64(2));
        (
            self.transform(_mm512_permutex2var_epi64(low, left, high)),
            self.transform(_mm512_permutex2var_epi64(low, right, high)),
        )
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    pub(super) fn transform(&self, mut values: __m512i) -> __m512i {
        // SAFETY: All interpolation constants are 64-byte SIMD tables.
        let load = |bytes: &[u8; 64]| unsafe { _mm512_loadu_si512(bytes.as_ptr().cast()) };
        for stage in &self.lower {
            let sum = _mm512_xor_si512(values, _mm512_shuffle_epi8(values, load(&stage.exchange)));
            let low = _mm512_xor_si512(values, _mm512_gf2p8mul_epi8(sum, load(&stage.inverse)));
            values = _mm512_mask_blend_epi8(stage.high, low, sum);
        }
        let sum = _mm512_xor_si512(values, _mm512_shuffle_epi32::<0x4e>(values));
        values = _mm512_xor_si512(
            values,
            _mm512_gf2p8mul_epi8(sum, _mm512_set1_epi8(self.top as i8)),
        );
        for stage in self.lower.iter().rev() {
            let swapped = _mm512_shuffle_epi8(values, load(&stage.exchange));
            let left = _mm512_mask_blend_epi8(stage.high, values, swapped);
            let right = _mm512_mask_blend_epi8(stage.high, swapped, values);
            values = _mm512_xor_si512(left, _mm512_gf2p8mul_epi8(right, load(&stage.forward)));
        }
        values
    }

    /// Transpose the coefficients into complete columns, then map each
    /// coefficient polynomial to the adjacent coset in one SIMD register.
    #[cfg(target_feature = "avx512vbmi")]
    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    pub(in super::super) fn coefficients<const DEGREE: usize>(
        &self,
        prev: &Polys,
        row: usize,
    ) -> [[u128; DEGREE]; 2] {
        debug_assert_eq!((prev.bits, prev.degree, prev.stride), (8, DEGREE, DEGREE));
        let row_bytes = 32 * DEGREE;
        let input = &prev.bytes[row * row_bytes..][..row_bytes];
        let indexes = const { coefficient_indices::<DEGREE>() };
        // SAFETY: The index table is one vector. Each call below loads a
        // complete 64-byte section of the checked input row. All transformed
        // registers have the layout and valid bit patterns of [u128; 4].
        unsafe {
            let index = _mm512_loadu_si512(indexes.as_ptr().cast());
            let load = |offset: usize| _mm512_loadu_si512(input.as_ptr().add(offset).cast());
            if DEGREE == 2 {
                let coefficients = std::mem::transmute::<_, [u128; 4]>(
                    self.transform(_mm512_permutexvar_epi8(index, load(0))),
                );
                [
                    std::array::from_fn(|i| coefficients[i]),
                    std::array::from_fn(|i| coefficients[2 + i]),
                ]
            } else if DEGREE == 4 {
                [0, 64].map(|side| {
                    let coefficients = std::mem::transmute::<_, [u128; 4]>(
                        self.transform(_mm512_permutexvar_epi8(index, load(side))),
                    );
                    std::array::from_fn(|i| coefficients[i])
                })
            } else {
                assert_eq!(DEGREE, 8);
                let upper = _mm512_add_epi8(index, _mm512_set1_epi8(4));
                [0, 128].map(|side| {
                    let (lo, hi) = (load(side), load(side + 64));
                    let coefficients = [index, upper].map(|index| {
                        std::mem::transmute::<_, [u128; 4]>(
                            self.transform(_mm512_permutex2var_epi8(lo, index, hi)),
                        )
                    });
                    std::array::from_fn(|i| coefficients[i / 4][i % 4])
                })
            }
        }
    }
}

#[cfg(target_feature = "avx512vbmi")]
const fn coefficient_indices<const DEGREE: usize>() -> [u8; 64] {
    let mut index = [0; 64];
    let mut i = 0;
    while i < 64 {
        let column = i % 16;
        let coefficient = i / 16;
        index[i] = if DEGREE == 2 {
            (32 * (coefficient / 2) + column * 2 + coefficient % 2) as u8
        } else {
            (column * DEGREE + coefficient) as u8
        };
        i += 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        field::FastField,
        packed::{
            Polys,
            small_samples::{CosetPlan, coset_words},
        },
    };

    #[test]
    fn k8_gfni_coset_matches_lookup() {
        let domain = Domain::new(FastField::for_width(8).unwrap());
        let reference = CosetPlan::new(&domain);
        let plan = Plan::new(&domain);
        let prev = Polys::generate(256, 1, 8, |i, out| {
            let seed = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            out[0] = u128::from((seed ^ (seed >> 13)) as u8);
        });
        let mask = !(0xffu128 << 120);
        for (batch, pair_bytes) in prev.bytes.as_chunks::<128>().0.iter().enumerate() {
            // SAFETY: This test is built only on the matching native target.
            let (a, b) = unsafe { plan.leaves(pair_bytes) };
            let a = unsafe { std::mem::transmute::<_, [u128; 4]>(a) };
            let b = unsafe { std::mem::transmute::<_, [u128; 4]>(b) };
            for lane in 0..4 {
                let [[left], [right]] =
                    coset_words::<1, 1, 1>(&prev, 16, 4 * batch + lane, &reference);
                assert_eq!(a[lane] & mask, left);
                assert_eq!(b[lane] & mask, right);
            }
        }
    }

    #[cfg(target_feature = "avx512vbmi")]
    #[test]
    fn k8_higher_cosets_match_lookup() {
        fn check<const DEGREE: usize>(plan: &Plan, reference: &CosetPlan) {
            let prev = Polys::generate(256, DEGREE, 8, |i, coefficients| {
                for (j, coefficient) in coefficients.iter_mut().enumerate() {
                    let seed = ((i * DEGREE + j) as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    *coefficient = u128::from((seed ^ (seed >> 18)) as u8);
                }
            });
            let mask = (1u128 << 120) - 1;
            for row in 0..prev.count / 32 {
                // SAFETY: The test is built only on the matching native target.
                let actual = unsafe { plan.coefficients::<DEGREE>(&prev, row) };
                let expected = coset_words::<1, DEGREE, DEGREE>(&prev, 16, row, reference);
                assert_eq!(actual.map(|side| side.map(|x| x & mask)), expected);
            }
        }
        let domain = Domain::new(FastField::for_width(8).unwrap());
        let reference = CosetPlan::new(&domain);
        let plan = Plan::new(&domain);
        check::<2>(&plan, &reference);
        check::<4>(&plan, &reference);
        check::<8>(&plan, &reference);
    }
}
