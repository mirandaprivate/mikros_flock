//! Adjacent-coset interpolation for four independent eight-point K16 vectors.

use super::super::{Domain, F128, Polys, simd_products};
use crate::field::FastField;
use std::{arch::x86_64::*, sync::OnceLock};

type ByteLanes = [u8; 64];

struct Affine([[u64; 8]; 2]);

impl Affine {
    fn new(matrices: [[u64; 2]; 2]) -> Self {
        Self(matrices.map(|[lo, hi]| [lo, hi, lo, hi, lo, hi, lo, hi]))
    }

    fn product(value: u16, norm: u8) -> Self {
        let field = FastField::for_width(8).unwrap();
        let multiply = |a: u8, b: u8| field.multiply(a.into(), b.into()) as u8;
        let matrix = |scalar: u8| {
            let mut result = 0;
            for input in 0..8 {
                let image = multiply(1 << input, scalar);
                for output in 0..8 {
                    let bit = u64::from(image >> output & 1);
                    result |= bit << (8 * (7 - output) + input);
                }
            }
            result
        };
        // In the normalized tower, θ² = θ + norm. For value = lo + hi θ,
        // the two input planes contribute to both output planes linearly.
        let [lo, hi] = value.to_le_bytes();
        Self::new([
            [matrix(lo), matrix(lo ^ hi)],
            [matrix(multiply(norm, hi)), matrix(hi)],
        ])
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn apply(&self, input: __m512i) -> __m512i {
        // SAFETY: Both arrays hold one complete vector.
        let [same, cross] = self
            .0
            .each_ref()
            .map(|matrix| unsafe { _mm512_loadu_si512(matrix.as_ptr().cast()) });
        _mm512_xor_si512(
            _mm512_gf2p8affine_epi64_epi8::<0>(input, same),
            _mm512_gf2p8affine_epi64_epi8::<0>(_mm512_shuffle_epi32::<0x4e>(input), cross),
        )
    }
}

#[repr(C, align(64))]
struct Product {
    diagonal: ByteLanes,
    cross: ByteLanes,
    norm_high: ByteLanes,
}

impl Product {
    fn new(weights: impl Fn(usize) -> u16, norm: u8) -> Self {
        let aes = FastField::for_width(8).unwrap();
        let pair = |i: usize| weights(i % 8).to_le_bytes();
        Self {
            diagonal: std::array::from_fn(|i| pair(i)[i % 16 / 8]),
            cross: std::array::from_fn(|i| {
                let [lo, hi] = pair(i);
                lo ^ hi
            }),
            norm_high: std::array::from_fn(|i| aes.multiply(pair(i)[1].into(), norm.into()) as u8),
        }
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn multiply(&self, value: __m512i) -> __m512i {
        // SAFETY: All table vectors contain 64 initialized bytes.
        let load = |bytes: &ByteLanes| unsafe { _mm512_loadu_si512(bytes.as_ptr().cast()) };
        let swapped = _mm512_shuffle_epi32::<0x4e>(value);
        let diagonal = _mm512_gf2p8mul_epi8(value, load(&self.diagonal));
        let cross = _mm512_gf2p8mul_epi8(_mm512_xor_si512(value, swapped), load(&self.cross));
        let reduced = _mm512_gf2p8mul_epi8(swapped, load(&self.norm_high));
        _mm512_xor_si512(
            _mm512_unpacklo_epi64(diagonal, diagonal),
            _mm512_unpacklo_epi64(reduced, cross),
        )
    }
}

struct Stage {
    exchange: ByteLanes,
    high: __mmask64,
    inverse: Product,
    forward: Product,
}

pub(in super::super) struct Plan {
    split: Affine,
    lower: [Stage; 2],
    top: Affine,
    leaf_left: ByteLanes,
    leaf_right: ByteLanes,
    quadratic: ByteLanes,
    quartic: ByteLanes,
}

impl Plan {
    pub(in super::super) fn get(domain: &Domain, norm: u8) -> Option<&'static Self> {
        static PLAN: OnceLock<Plan> = OnceLock::new();
        Some(PLAN.get_or_init(|| Self::new(domain, norm)))
    }

    fn new(domain: &Domain, norm: u8) -> Self {
        assert_eq!((domain.base.base.bits, domain.kappa), (16, 8));
        // SAFETY: This module is only compiled with the requisite GFNI and
        // AVX-512 features. SSSE3 is enabled on the same native target.
        let (split, weights) =
            unsafe { simd_products::coset_constants(domain.field, &domain.coset_twiddles) };
        // The packed value ONE remains ONE in the normalized tower basis.
        let lower = std::array::from_fn(|level| {
            let half = 1 << level;
            let blocks = 8 / (2 * half);
            Stage {
                exchange: std::array::from_fn(|lane| ((lane % 16) ^ half) as u8),
                high: (0..64).fold(0, |mask, lane| mask | (u64::from(lane & half != 0) << lane)),
                inverse: Product::new(|column| weights[level][column / (2 * half)], norm),
                forward: Product::new(
                    |column| {
                        weights[level][blocks + column / (2 * half)] ^ u16::from(column & half != 0)
                    },
                    norm,
                ),
            }
        });
        let input_digit = |lane: usize| 2 * (lane % 8) + lane % 16 / 8;
        Self {
            split: Affine::new(split),
            lower,
            top: Affine::product(weights[2][1], norm),
            leaf_left: std::array::from_fn(|lane| (lane / 16 * 32 + input_digit(lane)) as u8),
            leaf_right: std::array::from_fn(|lane| (lane / 16 * 32 + 16 + input_digit(lane)) as u8),
            quadratic: std::array::from_fn(|lane| {
                let q = lane / 16;
                (q % 2 * 32 + q / 2 * 2 + 4 * (lane % 8) + lane % 16 / 8) as u8
            }),
            quartic: std::array::from_fn(|lane| {
                (lane / 16 * 2 + 8 * (lane % 8) + lane % 16 / 8) as u8
            }),
        }
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn tower_coordinates(&self, input: __m512i) -> __m512i {
        self.split.apply(input)
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn transform(&self, input: __m512i) -> __m512i {
        self.expand_tower(self.tower_coordinates(input))
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn expand_tower(&self, mut value: __m512i) -> __m512i {
        for stage in &self.lower {
            // SAFETY: Every exchange table is one full register.
            let index = unsafe { _mm512_loadu_si512(stage.exchange.as_ptr().cast()) };
            let sum = _mm512_xor_si512(value, _mm512_shuffle_epi8(value, index));
            let lo = _mm512_xor_si512(value, stage.inverse.multiply(sum));
            value = _mm512_mask_blend_epi8(stage.high, lo, sum);
        }
        let exchange = _mm512_set1_epi64(0x0302010007060504);
        let sum = _mm512_xor_si512(
            value,
            _mm512_shuffle_epi8(
                value,
                _mm512_add_epi64(
                    exchange,
                    _mm512_setr_epi64(
                        0,
                        0x0808080808080808,
                        0,
                        0x0808080808080808,
                        0,
                        0x0808080808080808,
                        0,
                        0x0808080808080808,
                    ),
                ),
            ),
        );
        value = _mm512_xor_si512(value, self.top.apply(sum));
        for stage in self.lower.iter().rev() {
            // SAFETY: Every exchange table is one full register.
            let index = unsafe { _mm512_loadu_si512(stage.exchange.as_ptr().cast()) };
            let swapped = _mm512_shuffle_epi8(value, index);
            let left = _mm512_mask_blend_epi8(stage.high, value, swapped);
            let right = _mm512_mask_blend_epi8(stage.high, swapped, value);
            value = _mm512_xor_si512(left, stage.forward.multiply(right));
        }
        value
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) fn hadamard_rows(&self, rows: &[F128; 4]) -> (__m512i, __m512i) {
        const BYTE_PLANES: ByteLanes = {
            let mut bytes = [0; 64];
            let mut lane = 0;
            while lane < bytes.len() {
                bytes[lane] = (lane / 16 * 16 + 2 * (lane % 8) + lane % 16 / 8) as u8;
                lane += 1;
            }
            bytes
        };
        // SAFETY: Four F128 words and the shuffle table each contain 64 bytes.
        let ordinary = unsafe {
            let rows = _mm512_loadu_si512(rows.as_ptr().cast());
            let index = _mm512_loadu_si512(BYTE_PLANES.as_ptr().cast());
            self.tower_coordinates(_mm512_permutexvar_epi8(index, rows))
        };
        (ordinary, self.expand_tower(ordinary))
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) fn leaves(&self, bytes: &[u8; 128]) -> (__m512i, __m512i) {
        // SAFETY: Each pointer addresses one complete vector in a bound array.
        let (lo, hi, left, right) = unsafe {
            (
                _mm512_loadu_si512(bytes.as_ptr().cast()),
                _mm512_loadu_si512(bytes.as_ptr().add(64).cast()),
                _mm512_loadu_si512(self.leaf_left.as_ptr().cast()),
                _mm512_loadu_si512(self.leaf_right.as_ptr().cast()),
            )
        };
        (
            self.transform(_mm512_permutex2var_epi8(lo, left, hi)),
            self.transform(_mm512_permutex2var_epi8(lo, right, hi)),
        )
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    pub(in super::super) fn degree_two(&self, prev: &Polys, row: usize) -> [[u128; 2]; 2] {
        let bytes: &[u8; 64] = &prev.bytes.as_chunks::<64>().0[row];
        // SAFETY: The input array and index table are both 64 bytes, and the
        // SIMD vector and [u128; 4] have the same byte size and valid bit patterns.
        let [a0, b0, a1, b1] = unsafe {
            let input = _mm512_loadu_si512(bytes.as_ptr().cast());
            let index = _mm512_loadu_si512(self.quadratic.as_ptr().cast());
            std::mem::transmute::<_, [u128; 4]>(
                self.transform(_mm512_permutexvar_epi8(index, input)),
            )
        };
        [[a0, a1], [b0, b1]]
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    pub(in super::super) fn degree_four(&self, prev: &Polys, row: usize) -> [[u128; 4]; 2] {
        let bytes = &prev.bytes.as_chunks::<128>().0[row];
        // SAFETY: All loads are 64-byte vectors within their arrays. Each
        // resulting vector has the same byte size and bit patterns as [u128; 4].
        unsafe {
            let index = _mm512_loadu_si512(self.quartic.as_ptr().cast());
            [0, 64].map(|start| {
                let input = _mm512_loadu_si512(bytes.as_ptr().add(start).cast());
                std::mem::transmute::<_, [u128; 4]>(
                    self.transform(_mm512_permutexvar_epi8(index, input)),
                )
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::small_samples::{CosetPlan, coset_words};

    #[test]
    fn k16_simd_coset_matches_tower_lookup_at_every_degree() {
        let field = FastField::for_width(16).unwrap();
        let domain = Domain::new(field);
        let mut reference = CosetPlan::new(&domain);
        // SAFETY: This test is built only when the required features are enabled.
        let (_, norm) =
            unsafe { simd_products::convert_coset_to_tower(&mut reference.maps, field) };
        let native = Plan::new(&domain, norm);
        let input = |degree| {
            Polys::generate(64, degree, 16, |i, out| {
                for (coefficient, value) in out.iter_mut().enumerate() {
                    let seed =
                        ((i * degree + coefficient) as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    *value = u128::from((seed ^ (seed >> 19)) as u16);
                }
            })
        };
        // The last point in each byte half is the extra coset point. The
        // protocol needs only the first seven, and the table zeroed the last.
        let used = !(0xffu128 << 56 | 0xffu128 << 120);
        let leaves = input(1);
        for (group, bytes) in leaves.bytes.as_chunks::<128>().0.iter().enumerate() {
            // SAFETY: Instruction availability is enforced at compile time.
            let (a, b) = unsafe { native.leaves(bytes) };
            let a = unsafe { std::mem::transmute::<_, [u128; 4]>(a) };
            let b = unsafe { std::mem::transmute::<_, [u128; 4]>(b) };
            for lane in 0..4 {
                let [[left], [right]] =
                    coset_words::<2, 1, 2>(&leaves, 8, group * 4 + lane, &reference);
                assert_eq!(a[lane] & used, left);
                assert_eq!(b[lane] & used, right);
            }
        }
        let quadratic = input(2);
        let quartic = input(4);
        for row in 0..4 {
            // SAFETY: Instruction availability is enforced at compile time.
            let two = unsafe { native.degree_two(&quadratic, row) };
            let four = unsafe { native.degree_four(&quartic, row) };
            let check_two = coset_words::<2, 2, 4>(&quadratic, 8, row, &reference);
            let check_four = coset_words::<2, 4, 8>(&quartic, 8, row, &reference);
            assert_eq!(two.map(|side| side.map(|word| word & used)), check_two);
            assert_eq!(four.map(|side| side.map(|word| word & used)), check_four);
        }
    }

    #[test]
    fn uniform_tower_multiplication_preserves_each_bit_in_every_lane() {
        for norm in [0, 1, 0x39, 0xff] {
            for multiplier in [0, 1, 0xff, 0x100, 0xff00, 0xffff, 0x923c] {
                let affine = Affine::product(multiplier, norm);
                let reference = Product::new(|_| multiplier, norm);
                for bit in 0..16 {
                    let bytes: ByteLanes = std::array::from_fn(|lane| {
                        let position = (bit + lane % 8 + 3 * (lane / 16)) % 16;
                        if position / 8 == lane % 16 / 8 {
                            1 << (position % 8)
                        } else {
                            0
                        }
                    });
                    // SAFETY: This test is compiled only for the native features,
                    // and each array and SIMD register contains 64 initialized bytes.
                    let (actual, expected): (ByteLanes, ByteLanes) = unsafe {
                        let input = _mm512_loadu_si512(bytes.as_ptr().cast());
                        (
                            std::mem::transmute(affine.apply(input)),
                            std::mem::transmute(reference.multiply(input)),
                        )
                    };
                    assert_eq!(
                        actual, expected,
                        "norm={norm}, multiplier={multiplier}, bit={bit}"
                    );
                }
            }
        }
    }
}
