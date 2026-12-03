//! Carryless products of compact binary parent polynomials.
use std::arch::x86_64::*;

const COLUMNS: usize = 128;

pub(super) fn fill<const WIDTH: usize>(input: &[u8], output: &mut [u8]) {
    assert_eq!(input.len(), output.len());
    assert!(matches!(WIDTH, 1 | 2 | 4 | 8 | 16 | 32 | 64));
    let parent_row_bytes = 2 * COLUMNS * WIDTH / 8;
    assert!(input.len().is_multiple_of(parent_row_bytes));
    // SAFETY: The native target gate supplies all required instructions.
    // Both slices contain only complete 128-column parent rows.
    unsafe {
        match WIDTH {
            1 => fill_bits(input, output),
            2 | 4 => fill_subbyte::<WIDTH>(input, output, parent_row_bytes),
            _ => fill_rows::<WIDTH>(input, output, parent_row_bytes),
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn fill_bits(input: &[u8], output: &mut [u8]) {
    const ROW_BYTES: usize = 2 * COLUMNS / 8;
    let spread_table = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        0, 1, 4, 5, 16, 17, 20, 21, 64, 65, 68, 69, 80, 81, 84, 85,
    ));
    let low_nibbles = _mm256_set1_epi16(0x000f);
    let high_nibbles = _mm256_set1_epi16(0x0f00);
    let spread = |packed: __m128i| {
        let words = _mm256_cvtepu8_epi16(packed);
        let nibbles = _mm256_or_si256(
            _mm256_and_si256(words, low_nibbles),
            _mm256_and_si256(_mm256_slli_epi16::<4>(words), high_nibbles),
        );
        _mm256_shuffle_epi8(spread_table, nibbles)
    };
    for (src, dst) in input
        .chunks_exact(ROW_BYTES)
        .zip(output.chunks_exact_mut(ROW_BYTES))
    {
        // SAFETY: A complete row holds two 16-byte children and has
        // a 32-byte destination. The two binary coefficients interleave.
        unsafe {
            let a = _mm_loadu_si128(src.as_ptr().cast());
            let b = _mm_loadu_si128(src.as_ptr().add(16).cast());
            let constant = spread(_mm_and_si128(a, b));
            let linear = _mm256_slli_epi16::<1>(spread(_mm_xor_si128(a, b)));
            _mm256_storeu_si256(dst.as_mut_ptr().cast(), _mm256_or_si256(constant, linear));
        }
    }
}

#[inline]
#[target_feature(enable = "avx2,avx512f,avx512bw,avx512vbmi,gfni")]
unsafe fn fill_subbyte<const WIDTH: usize>(
    input: &[u8],
    output: &mut [u8],
    parent_row_bytes: usize,
) {
    let shifts = _mm512_set1_epi64(if WIDTH == 2 {
        0x0e0c_0a08_0604_0200
    } else {
        0x1c18_1410_0c08_0400
    });
    let mask = _mm512_set1_epi8((1 << WIDTH) - 1);
    let group_bytes = 8 * WIDTH;
    for (src, dst) in input
        .chunks_exact(parent_row_bytes)
        .zip(output.chunks_exact_mut(parent_row_bytes))
    {
        let (left, right) = src.split_at(parent_row_bytes / 2);
        for ((left, right), parent) in left
            .chunks_exact(group_bytes)
            .zip(right.chunks_exact(group_bytes))
            .zip(dst.chunks_exact_mut(2 * group_bytes))
        {
            // SAFETY: Each source holds 64 packed polynomials. Both the
            // selected loads and the compacted output fit these slices.
            unsafe {
                let unpack = |bytes: &[u8]| {
                    let words = if WIDTH == 2 {
                        _mm512_cvtepu16_epi64(_mm_loadu_si128(bytes.as_ptr().cast()))
                    } else {
                        _mm512_cvtepu32_epi64(_mm256_loadu_si256(bytes.as_ptr().cast()))
                    };
                    _mm512_and_si512(_mm512_multishift_epi64_epi8(shifts, words), mask)
                };
                let (a, b) = (unpack(left), unpack(right));
                // These products have degree at most six, so GFNI performs
                // their carryless multiplication without modular reduction.
                let product = _mm512_gf2p8mul_epi8(a, b);
                let sum = _mm512_xor_si512(a, b);
                if WIDTH == 2 {
                    let result = _mm512_xor_si512(product, _mm512_slli_epi16::<2>(sum));
                    // Each pair of adjacent nibbles forms one output byte.
                    let packed = _mm512_maddubs_epi16(result, _mm512_set1_epi16(0x1001));
                    _mm256_storeu_si256(parent.as_mut_ptr().cast(), _mm512_cvtepi16_epi8(packed));
                } else {
                    let result = _mm512_xor_si512(product, _mm512_slli_epi16::<4>(sum));
                    _mm512_storeu_si512(parent.as_mut_ptr().cast(), result);
                }
            }
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,vpclmulqdq")]
unsafe fn fill_rows<const WIDTH: usize>(input: &[u8], output: &mut [u8], parent_row_bytes: usize) {
    let first = _mm512_setr_epi64(0, 1, 8, 9, 2, 3, 10, 11);
    let second = _mm512_setr_epi64(4, 5, 12, 13, 6, 7, 14, 15);
    for (src, dst) in input
        .chunks_exact(parent_row_bytes)
        .zip(output.chunks_exact_mut(parent_row_bytes))
    {
        let (left, right) = src.split_at(parent_row_bytes / 2);
        for ((left, right), dst) in left
            .chunks_exact(WIDTH)
            .zip(right.chunks_exact(WIDTH))
            .zip(dst.chunks_exact_mut(2 * WIDTH))
        {
            // SAFETY: Each group holds eight inputs from both children.
            // The selected loads and stores match its exact byte lengths.
            unsafe {
                let load = |bytes: &[u8]| match WIDTH {
                    8 => _mm512_cvtepu8_epi64(_mm_loadl_epi64(bytes.as_ptr().cast())),
                    16 => _mm512_cvtepu16_epi64(_mm_loadu_si128(bytes.as_ptr().cast())),
                    32 => _mm512_cvtepu32_epi64(_mm256_loadu_si256(bytes.as_ptr().cast())),
                    _ => _mm512_loadu_si512(bytes.as_ptr().cast()),
                };
                let (a, b) = (load(left), load(right));
                let sum = _mm512_xor_si512(a, b);
                let even = _mm512_clmulepi64_epi128::<0x00>(a, b);
                let odd = _mm512_clmulepi64_epi128::<0x11>(a, b);
                if WIDTH == 64 {
                    // Carryless products already occupy one 128-bit lane.
                    // Put the two monic terms in the upper qwords, then
                    // restore the original even/odd polynomial order.
                    let even = _mm512_xor_si512(even, _mm512_bslli_epi128::<8>(sum));
                    let odd = _mm512_xor_si512(odd, _mm512_maskz_mov_epi64(0xaa, sum));
                    _mm512_storeu_si512(
                        dst.as_mut_ptr().cast(),
                        _mm512_permutex2var_epi64(even, first, odd),
                    );
                    _mm512_storeu_si512(
                        dst.as_mut_ptr().add(64).cast(),
                        _mm512_permutex2var_epi64(even, second, odd),
                    );
                } else {
                    let monic = match WIDTH {
                        8 => _mm512_slli_epi64::<8>(sum),
                        16 => _mm512_slli_epi64::<16>(sum),
                        _ => _mm512_slli_epi64::<32>(sum),
                    };
                    let parent = _mm512_xor_si512(_mm512_unpacklo_epi64(even, odd), monic);
                    match WIDTH {
                        8 => {
                            _mm_storeu_si128(dst.as_mut_ptr().cast(), _mm512_cvtepi64_epi16(parent))
                        }
                        16 => _mm256_storeu_si256(
                            dst.as_mut_ptr().cast(),
                            _mm512_cvtepi64_epi32(parent),
                        ),
                        _ => _mm512_storeu_si512(dst.as_mut_ptr().cast(), parent),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::Polys;
    use flock_field::test_rng::Rng;

    fn compare<const WIDTH: usize>() {
        let count = (1 << 18) / WIDTH;
        let mut rng = Rng::new(0x4b31_7061_7265_6e74);
        let values: Vec<_> = (0..count).map(|_| rng.next_u64()).collect();
        let coefficient = |node: usize, bit| u128::from((values[node] >> bit) & 1);
        let source = Polys::generate(count, WIDTH, 1, |node, out| {
            for (bit, value) in out.iter_mut().enumerate() {
                *value = coefficient(node, bit);
            }
        });
        let expected = Polys::generate(count / 2, 2 * WIDTH, 1, |node, out| {
            let left = 2 * (node / COLUMNS) * COLUMNS + node % COLUMNS;
            let right = left + COLUMNS;
            out.fill(0);
            for i in 0..WIDTH {
                out[WIDTH + i] = coefficient(left, i) ^ coefficient(right, i);
            }
            for i in 0..WIDTH {
                for j in 0..WIDTH {
                    out[i + j] ^= coefficient(left, i) & coefficient(right, j);
                }
            }
        });
        let mut output = vec![u8::MAX; source.bytes.len()];
        for (src, dst) in source
            .bytes
            .chunks(16 * 1024)
            .zip(output.chunks_mut(16 * 1024))
        {
            fill::<WIDTH>(src, dst);
        }
        assert_eq!(output, expected.bytes, "degree={WIDTH}");
    }

    #[test]
    fn native_k1_parent_rows_match_schoolbook_at_all_native_degrees() {
        compare::<1>();
        compare::<2>();
        compare::<4>();
        compare::<8>();
        compare::<16>();
        compare::<32>();
        compare::<64>();
    }
}
