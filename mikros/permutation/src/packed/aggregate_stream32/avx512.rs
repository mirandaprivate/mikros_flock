//! Four-row Lagrange product tiles in the K32 polynomial basis.

use super::aggregate_tower::Weights;
use crate::field::{FastField, simd32};
use flock_field::F128;
use std::arch::x86_64::*;

pub(super) fn fill_prefix<const DEGREE: usize>(
    input: &[u8],
    output: &mut [u8],
    field: &FastField,
) -> usize {
    let input_stride = 32 * DEGREE;
    let output_stride = 12 * (2 * DEGREE - 1);
    let rows = input.len() / input_stride;
    assert_eq!(output.len(), rows * output_stride);
    let batches = rows / 4;
    if batches != 0 {
        // SAFETY: this module is only compiled with the required features.
        // `batches` complete groups of four rows fit in both slices.
        unsafe { fill::<DEGREE>(input, output, batches, field) };
    }
    batches * 4
}

#[cfg(test)]
mod tests {
    use super::super::Scratch;
    use super::*;
    use crate::packed::Polys;
    use flock_field::test_rng::Rng;

    fn check_tiles<const DEGREE: usize>() {
        let field = FastField::for_width(32).unwrap();
        let mut rng = Rng::new(0x1877_24d0);
        for rows in 1..=9 {
            let count = 8 * (rows + 1);
            let child = Polys {
                count,
                degree: DEGREE,
                bits: 32,
                stride: 4 * DEGREE,
                bytes: (0..count * DEGREE)
                    .flat_map(|_| (rng.next_u64() as u32).to_le_bytes())
                    .collect(),
            };
            let mut scalar = Scratch::new(rows, DEGREE, false);
            let mut native = Scratch::new(rows, DEGREE, false);
            scalar.fill::<true, DEGREE>(&child, 1, None, field, false);
            native.fill::<true, DEGREE>(&child, 1, None, field, true);
            assert_eq!(
                native.products.bytes, scalar.products.bytes,
                "degree {DEGREE}, rows {rows}"
            );
        }
    }

    #[test]
    fn native_matches_scalar_tile_with_offset_and_tail() {
        check_tiles::<1>();
        check_tiles::<2>();
    }

    #[test]
    fn fused_degree_one_dot_matches_separately_reduced_terms() {
        let field = FastField::for_width(32).unwrap();
        let mut rng = Rng::new(0xf3a2_69b1);
        for rows in [4, 8, 32, 256] {
            let count = 8 * rows;
            let children = Polys {
                count,
                degree: 1,
                bits: 32,
                stride: 4,
                bytes: (0..count)
                    .flat_map(|_| (rng.next_u64() as u32).to_le_bytes())
                    .collect(),
            };
            let weights: Vec<_> = (0..rows)
                .map(|_| F128::new(rng.next_u64(), rng.next_u64()))
                .collect();
            let tower = super::super::aggregate_tower::prepare(&weights).unwrap();
            let mut expected = Scratch::new(rows, 1, false);
            expected.fill::<true, 1>(&children, 0, None, field, false);
            let expected = std::array::from_fn(|channel| {
                weights
                    .iter()
                    .enumerate()
                    .fold(F128::ZERO, |sum, (row, &weight)| {
                        sum + field.embed(expected.products.coefficient(row * 3 + channel, 0))
                            * weight
                    })
            });
            assert_eq!(
                degree_one_tower_dot(&children.bytes, &tower, field),
                expected
            );
        }
    }

    #[test]
    fn hadamard_k32_matches_direct_scalar_interpolation() {
        let domain = crate::packed::domain(32).unwrap();
        let field = domain.base;
        let mut rng = Rng::new(0xbf96_34f8);
        let a = rng.f128_vec(256);
        let b = rng.f128_vec(256);
        let mut rows = [[F128::ZERO; 2]; 8];
        for pair in &mut rows {
            *pair = [rng.f128(), rng.f128()];
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for sparse in [false, true] {
            if sparse {
                rows[0][0] = F128::ZERO;
                rows[7][0] = rows[7][1];
            }
            let mut columns = [F128::ZERO; 4];
            let mut samples = [F128::ZERO; 3];
            for (i, (&a, &b)) in a.iter().zip(&b).enumerate() {
                use crate::field::raw;
                let digit = |word: F128, column| (raw(word) >> (32 * column)) & u32::MAX as u128;
                let weight = rows
                    .iter()
                    .enumerate()
                    .fold(F128::ONE, |weight, (bit, pair)| {
                        weight * pair[(i >> bit) & 1]
                    });
                for (column, sum) in columns.iter_mut().enumerate() {
                    *sum +=
                        field.embed(field.multiply(digit(a, column), digit(b, column))) * weight;
                }
                for (sum, scales) in samples.iter_mut().zip(&domain.off_weights) {
                    let interpolate = |word| {
                        scales
                            .iter()
                            .enumerate()
                            .fold(0, |value, (column, &scale)| {
                                value ^ field.multiply(digit(word, column), scale)
                            })
                    };
                    *sum += field.embed(field.multiply(interpolate(a), interpolate(b))) * weight;
                }
            }
            let result = pool
                .install(|| super::super::hadamard(&a, &b, &rows, &domain))
                .unwrap();
            assert_eq!(
                result,
                (columns.to_vec(), domain.quotient(&columns, &samples))
            );
        }
    }
}

// Each 128-bit lane holds four original columns of one child. Compute the five
// polarization forms in parallel, with one copy of each value in every dword
// of its lane. The two shuffles below put all four left or right rows in the
// low dword of distinct 128-bit lanes for carryless products.
#[inline]
#[target_feature(enable = "avx512f")]
fn forms(value: __m512i, modulus: __m512i) -> [__m512i; 5] {
    let times_x = |value| {
        let top = _mm512_srai_epi32::<31>(value);
        _mm512_xor_si512(
            _mm512_slli_epi32::<1>(value),
            _mm512_and_si512(modulus, top),
        )
    };
    let adjacent = _mm512_xor_si512(value, _mm512_shuffle_epi32::<0xb1>(value));
    let s = _mm512_xor_si512(adjacent, _mm512_shuffle_epi32::<0x4e>(adjacent));
    let difference = _mm512_xor_si512(
        _mm512_shuffle_epi32::<0x55>(value),
        _mm512_shuffle_epi32::<0xff>(value),
    );
    let shifted = times_x(_mm512_shuffle_epi32::<0xaa>(adjacent));
    let t = _mm512_xor_si512(difference, shifted);
    let u = _mm512_xor_si512(difference, times_x(shifted));
    [s, t, u, _mm512_xor_si512(s, t), _mm512_xor_si512(s, u)]
}

#[inline]
#[target_feature(enable = "avx512f")]
fn child_forms(first: __m512i, second: __m512i, modulus: __m512i) -> [[__m512i; 5]; 2] {
    let first = forms(first, modulus);
    let second = forms(second, modulus);
    // The product must see only the low dword. In the high dword of its low
    // qword, the repeated value would otherwise change the field polynomial.
    let mask = _mm512_set1_epi64(i64::from(u32::MAX));
    let left = std::array::from_fn(|i| {
        _mm512_and_si512(_mm512_shuffle_i32x4::<0x88>(first[i], second[i]), mask)
    });
    let right = std::array::from_fn(|i| {
        _mm512_and_si512(_mm512_shuffle_i32x4::<0xdd>(first[i], second[i]), mask)
    });
    [left, right]
}

#[inline]
#[target_feature(enable = "avx512f,vpclmulqdq")]
fn high_terms([a, b]: [[__m512i; 5]; 2]) -> [__m512i; 3] {
    let [s, t, u, st, su] = std::array::from_fn(|i| _mm512_clmulepi64_epi128::<0x00>(a[i], b[i]));
    [
        _mm512_xor_si512(_mm512_xor_si512(su, s), _mm512_xor_si512(u, t)),
        _mm512_xor_si512(st, _mm512_xor_si512(s, t)),
        s,
    ]
}

#[inline]
#[target_feature(enable = "avx512f")]
fn horizontal_xor(value: __m512i) -> u128 {
    let low = _mm_xor_si128(
        _mm512_castsi512_si128(value),
        _mm512_extracti32x4_epi32::<1>(value),
    );
    let high = _mm_xor_si128(
        _mm512_extracti32x4_epi32::<2>(value),
        _mm512_extracti32x4_epi32::<3>(value),
    );
    // SAFETY: both values are 128 bits in the same x86 byte order.
    unsafe { std::mem::transmute::<__m128i, u128>(_mm_xor_si128(low, high)) }
}

pub(super) fn hadamard_block(
    a: &[F128],
    b: &[F128],
    weights: &Weights,
    field: &FastField,
) -> [F128; 7] {
    assert_eq!(a.len(), b.len());
    assert_eq!(a.len(), 4 * weights.four_row_pairs().len());
    // SAFETY: Both slices and the weights contain the same number of exact
    // four-row tiles. The module requires AVX-512F and VPCLMULQDQ.
    let (columns, terms) = unsafe {
        let modulus = _mm512_set1_epi32(field.reduction_constants32().0 as i32);
        (
            hadamard_products::<4, false>(a, b, weights, modulus),
            hadamard_products::<3, true>(a, b, weights, modulus),
        )
    };
    let [a, b, c, d] = columns.map(|p| weights.compose_wide(p));
    let [p4, p5, p6] = terms.map(|p| weights.compose_wide(p));
    [a, b, c, d, p4, p5, p6]
}

/// `HIGH` weights the high product terms, otherwise weights the ordinary
/// node products. Both scans touch the same cache-resident block, allowing
/// each scan to keep its coordinate sums in registers.
#[target_feature(enable = "avx512f,vpclmulqdq")]
unsafe fn hadamard_products<const CHANNELS: usize, const HIGH: bool>(
    a: &[F128],
    b: &[F128],
    weights: &Weights,
    modulus: __m512i,
) -> [[u128; 4]; CHANNELS] {
    let mask = _mm512_set1_epi64(i64::from(u32::MAX));
    let low_word = |v| _mm512_and_si512(v, mask);
    let columns = |v| {
        [
            low_word(v),
            low_word(_mm512_shuffle_epi32::<0x55>(v)),
            low_word(_mm512_shuffle_epi32::<0xaa>(v)),
            low_word(_mm512_shuffle_epi32::<0xff>(v)),
        ]
    };
    let mut sums = [[_mm512_setzero_si512(); 4]; CHANNELS];
    for ((a, b), pair) in a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .zip(weights.four_row_pairs())
    {
        // SAFETY: Each operand and weight coordinate pair holds 64 bytes.
        let (a, b, weight01, weight23) = unsafe {
            (
                _mm512_loadu_si512(a.as_ptr().cast()),
                _mm512_loadu_si512(b.as_ptr().cast()),
                _mm512_loadu_si512(pair[0].as_ptr().cast()),
                _mm512_loadu_si512(pair[1].as_ptr().cast()),
            )
        };
        let terms = if HIGH {
            let terms = high_terms([a, b].map(|v| forms(v, modulus).map(low_word)));
            std::array::from_fn::<_, CHANNELS, _>(|i| terms[i])
        } else {
            let a = columns(a);
            let b = columns(b);
            std::array::from_fn::<_, CHANNELS, _>(|i| _mm512_clmulepi64_epi128::<0x00>(a[i], b[i]))
        };
        for (sum, term) in sums.iter_mut().zip(terms) {
            let products = [
                _mm512_clmulepi64_epi128::<0x00>(term, weight01),
                _mm512_clmulepi64_epi128::<0x10>(term, weight01),
                _mm512_clmulepi64_epi128::<0x00>(term, weight23),
                _mm512_clmulepi64_epi128::<0x10>(term, weight23),
            ];
            for (acc, product) in sum.iter_mut().zip(products) {
                *acc = _mm512_xor_si512(*acc, product);
            }
        }
    }
    sums.map(|products| products.map(|value| horizontal_xor(value)))
}

/// Aggregate the degree-one quotient directly from four-row product tiles.
/// Each lane multiplies a raw K32-by-K32 product by one K32 weight
/// coordinate. Reduction is linear and can wait until the sum is complete.
pub(super) fn degree_one_tower_dot(
    input: &[u8],
    weights: &Weights,
    field: &FastField,
) -> [F128; 3] {
    let pairs = weights.four_row_pairs();
    assert_eq!(input.len(), pairs.len() * 128);
    // SAFETY: the module is compiled with AVX-512F and VPCLMULQDQ.
    // The assertion ensures every four-row and weight tile is complete.
    let products = unsafe { degree_one_tower_products(input, pairs, field) };
    products.map(|product| weights.compose_wide(product))
}

#[target_feature(enable = "avx512f,vpclmulqdq")]
unsafe fn degree_one_tower_products<'a>(
    input: &[u8],
    weights: impl Iterator<Item = &'a [[u64; 8]; 2]>,
    field: &FastField,
) -> [[u128; 4]; 3] {
    let lane_modulus = _mm512_set1_epi32(field.reduction_constants32().0 as i32);
    let mut sums = [[_mm512_setzero_si512(); 4]; 3];
    for (input, pair) in input.as_chunks::<128>().0.iter().zip(weights) {
        // SAFETY: the 128-byte input and both 64-byte weight slices are complete.
        let (first, second, weight01, weight23) = unsafe {
            (
                _mm512_loadu_si512(input.as_ptr().cast()),
                _mm512_loadu_si512(input.as_ptr().add(64).cast()),
                _mm512_loadu_si512(pair[0].as_ptr().cast()),
                _mm512_loadu_si512(pair[1].as_ptr().cast()),
            )
        };
        let terms = high_terms(child_forms(first, second, lane_modulus));
        for (sum, term) in sums.iter_mut().zip(terms) {
            let products = [
                _mm512_clmulepi64_epi128::<0x00>(term, weight01),
                _mm512_clmulepi64_epi128::<0x10>(term, weight01),
                _mm512_clmulepi64_epi128::<0x00>(term, weight23),
                _mm512_clmulepi64_epi128::<0x10>(term, weight23),
            ];
            for (acc, product) in sum.iter_mut().zip(products) {
                *acc = _mm512_xor_si512(*acc, product);
            }
        }
    }
    sums.map(|products| {
        products.map(|value| {
            let low = _mm_xor_si128(
                _mm512_castsi512_si128(value),
                _mm512_extracti32x4_epi32::<1>(value),
            );
            let high = _mm_xor_si128(
                _mm512_extracti32x4_epi32::<2>(value),
                _mm512_extracti32x4_epi32::<3>(value),
            );
            // SAFETY: both values are 128 bits, in the same x86 byte order.
            unsafe { std::mem::transmute::<__m128i, u128>(_mm_xor_si128(low, high)) }
        })
    })
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw")]
fn pack_three([a, b, c]: [__m512i; 3]) -> __m512i {
    // Keep just the low qword of each lane. The reduced residues already
    // have zero in the second dword. Then insert the second and third words.
    let a = _mm512_maskz_mov_epi32(0x1111, a);
    let b = _mm512_maskz_mov_epi32(0x1111, b);
    let c = _mm512_maskz_mov_epi32(0x1111, c);
    _mm512_or_si512(
        a,
        _mm512_or_si512(_mm512_bslli_epi128::<4>(b), _mm512_bslli_epi128::<8>(c)),
    )
}

#[target_feature(enable = "avx512f,avx512bw,vpclmulqdq")]
unsafe fn fill<const DEGREE: usize>(
    input: &[u8],
    output: &mut [u8],
    batches: usize,
    field: &FastField,
) {
    debug_assert!(matches!(DEGREE, 1 | 2));
    let (modulus, reciprocal) = field.reduction_constants32();
    let lane_modulus = _mm512_set1_epi32(modulus as i32);
    let modulus = _mm512_set1_epi64(i64::from(modulus));
    let reciprocal = _mm512_set1_epi64(i64::from(reciprocal));
    let power_order = _mm512_setr_epi32(0, 2, 4, 6, 1, 3, 5, 7, 8, 10, 12, 14, 9, 11, 13, 15);
    let scatter_index = _mm512_setr_epi32(0, 1, 2, 0, 9, 10, 11, 0, 18, 19, 20, 0, 27, 28, 29, 0);
    // SAFETY: this kernel enables AVX-512F and VPCLMULQDQ.
    let reduce = |value| unsafe { simd32::reduce(value, modulus, reciprocal) };
    for block in 0..batches {
        let input = &input[block * 128 * DEGREE..][..128 * DEGREE];
        let output_stride = 48 * (2 * DEGREE - 1);
        let output = &mut output[block * output_stride..][..output_stride];
        // SAFETY: a complete degree-one tile contains two ZMM inputs and a
        // degree-two tile contains four. Offsets are whole register strides.
        let load = |register: usize| unsafe {
            _mm512_loadu_si512(input.as_ptr().add(register * 64).cast())
        };
        if DEGREE == 1 {
            let terms = high_terms(child_forms(load(0), load(1), lane_modulus));
            // SAFETY: this branch stores 12 consecutive words (four rows).
            unsafe {
                _mm512_mask_compressstoreu_epi32(
                    output.as_mut_ptr().cast(),
                    0x7777,
                    pack_three(terms.map(reduce)),
                );
            }
        } else {
            // Each input register is one row in [A, B] order with pairs of
            // fingerprint coefficients. Put each power in its own 128-bit
            // lane, and combine adjacent rows like the degree-one layout.
            let rows: [__m512i; 4] =
                std::array::from_fn(|r| _mm512_permutexvar_epi32(power_order, load(r)));
            let [a0, b0] = child_forms(
                _mm512_shuffle_i32x4::<0x88>(rows[0], rows[1]),
                _mm512_shuffle_i32x4::<0x88>(rows[2], rows[3]),
                lane_modulus,
            );
            let [a1, b1] = child_forms(
                _mm512_shuffle_i32x4::<0xdd>(rows[0], rows[1]),
                _mm512_shuffle_i32x4::<0xdd>(rows[2], rows[3]),
                lane_modulus,
            );
            let lo = high_terms([a0, b0]);
            let hi = high_terms([a1, b1]);
            let mid = high_terms([
                std::array::from_fn(|i| _mm512_xor_si512(a0[i], a1[i])),
                std::array::from_fn(|i| _mm512_xor_si512(b0[i], b1[i])),
            ]);
            for channel in 0..3 {
                let cross =
                    _mm512_xor_si512(mid[channel], _mm512_xor_si512(lo[channel], hi[channel]));
                let packed = pack_three([lo[channel], cross, hi[channel]].map(reduce));
                // SAFETY: indices address three consecutive words of the
                // chosen channel in each of four separate nine-word rows.
                unsafe {
                    _mm512_mask_i32scatter_epi32::<4>(
                        output.as_mut_ptr().add(channel * 12).cast(),
                        0x7777,
                        scatter_index,
                        packed,
                    );
                }
            }
        }
    }
}
