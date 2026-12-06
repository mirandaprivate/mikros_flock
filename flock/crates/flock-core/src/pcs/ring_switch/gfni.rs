//! Contract the weight and witness bit matrices directly over F2.
//!
//! For eight words, bit `j` of each transposed witness byte marks row `j`.
//! An affine GFNI operation maps that byte to the eight bits of one output
//! weight byte: each output bit is the parity against one column of the
//! eight weights. XORing the products over the groups yields the same F128
//! bit-plane sums as the subset tables.

use core::arch::x86_64::*;

use rayon::prelude::*;

use crate::{bits::transpose_8_u64s_to_64_bytes, field::F128};

const GROUP: usize = 8;
const FIELD_BYTES: usize = 16;
const COLUMN_COUNT: usize = 128;

/// One GFNI matrix per output byte for each group of eight weights.
fn prepare(weights: &[F128]) -> Vec<[u64; FIELD_BYTES]> {
    weights
        .chunks_exact(GROUP)
        .map(|group| {
            let lows = std::array::from_fn(|lane| group[lane].lo);
            let highs = std::array::from_fn(|lane| group[lane].hi);
            let mut masks = [0; COLUMN_COUNT];
            transpose_8_u64s_to_64_bytes(&lows, &mut masks[..64]);
            transpose_8_u64s_to_64_bytes(&highs, &mut masks[64..]);
            // GFNI takes the parity against matrix byte 7-i for output
            // bit i. Read the masks in that order within each quadword.
            let (rows, _) = masks.as_chunks::<8>();
            std::array::from_fn(|byte| u64::from_be_bytes(rows[byte]))
        })
        .collect()
}

/// Reinterleave the 16 output byte planes into 64 contiguous F128 columns.
/// AVX-512 unpacks operate independently in each 128-bit lane. After the
/// four levels, lane l of register c is the word for column 16*l + c.
#[inline]
#[target_feature(enable = "avx512f,avx512bw")]
fn store_columns(planes: [__m512i; FIELD_BYTES], out: &mut [F128]) {
    debug_assert_eq!(out.len(), 64);
    let mut pairs = planes;
    for i in (0..FIELD_BYTES).step_by(2) {
        pairs[i] = _mm512_unpacklo_epi8(planes[i], planes[i + 1]);
        pairs[i + 1] = _mm512_unpackhi_epi8(planes[i], planes[i + 1]);
    }
    let mut quads = pairs;
    for i in (0..FIELD_BYTES).step_by(4) {
        for j in 0..2 {
            quads[i + 2 * j] = _mm512_unpacklo_epi16(pairs[i + j], pairs[i + 2 + j]);
            quads[i + 2 * j + 1] = _mm512_unpackhi_epi16(pairs[i + j], pairs[i + 2 + j]);
        }
    }
    let mut octets = quads;
    for i in (0..FIELD_BYTES).step_by(8) {
        for j in 0..4 {
            octets[i + 2 * j] = _mm512_unpacklo_epi32(quads[i + j], quads[i + 4 + j]);
            octets[i + 2 * j + 1] = _mm512_unpackhi_epi32(quads[i + j], quads[i + 4 + j]);
        }
    }
    for j in 0..8 {
        let low = _mm512_unpacklo_epi64(octets[j], octets[8 + j]);
        let high = _mm512_unpackhi_epi64(octets[j], octets[8 + j]);
        for (column, packed) in [(2 * j, low), (2 * j + 1, high)] {
            let lanes = [
                _mm512_castsi512_si128(packed),
                _mm512_extracti32x4_epi32::<1>(packed),
                _mm512_extracti32x4_epi32::<2>(packed),
                _mm512_extracti32x4_epi32::<3>(packed),
            ];
            for (lane, value) in lanes.into_iter().enumerate() {
                // SAFETY: each of the four 16-byte stores lands within a
                // distinct F128 of the validated 64-element output.
                unsafe { _mm_storeu_si128(out.as_mut_ptr().add(16 * lane + column).cast(), value) };
            }
        }
    }
}

/// Process 64 bit coordinates at once to keep all 16 output byte accumulators
/// in registers. Offsets 0 and 1 address the same interleaved input block.
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
fn contract<const STRIDE: usize, const OFFSET: usize>(
    words: &[F128],
    matrices: &[[u64; FIELD_BYTES]],
    layout: (usize, usize),
) -> [F128; COLUMN_COUNT] {
    let (stride, offset) = if STRIDE == 0 { layout } else { (STRIDE, OFFSET) };
    debug_assert_eq!(words.len(), stride * GROUP * matrices.len());
    let mut result = [F128::ZERO; COLUMN_COUNT];
    for (half, out) in result.chunks_exact_mut(64).enumerate() {
        let mut accumulators = [_mm512_setzero_si512(); FIELD_BYTES];
        for (words, matrices) in words.chunks_exact(stride * GROUP).zip(matrices) {
            let lanes = std::array::from_fn(|lane| {
                let word = words[stride * lane + offset];
                if half == 0 { word.lo } else { word.hi }
            });
            let masks = if STRIDE == 0 {
                transpose_masks(&lanes)
            } else {
                let mut masks = [0u8; 64];
                transpose_8_u64s_to_64_bytes(&lanes, &mut masks);
                // SAFETY: masks holds exactly 64 initialized bytes.
                unsafe { _mm512_loadu_si512(masks.as_ptr().cast()) }
            };
            for (acc, &matrix) in accumulators.iter_mut().zip(matrices) {
                let matrix = _mm512_set1_epi64(matrix as i64);
                *acc = _mm512_xor_si512(*acc, _mm512_gf2p8affine_epi64_epi8::<0>(masks, matrix));
            }
        }
        store_columns(accumulators, out);
    }
    result
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
fn transpose_masks(lanes: &[u64; GROUP]) -> __m512i {
    const fn gather_indices() -> [u8; 64] {
        let mut indices = [0; 64];
        let mut i = 0;
        while i < 64 {
            // The affine instruction takes matrix rows in reverse bit order.
            indices[i] = ((7 - i % 8) * 8 + i / 8) as u8;
            i += 1;
        }
        indices
    }
    const GATHER: [u8; 64] = gather_indices();
    // SAFETY: Both arrays occupy exactly one full vector.
    let (input, indices) = unsafe {
        (_mm512_loadu_si512(lanes.as_ptr().cast()), _mm512_loadu_si512(GATHER.as_ptr().cast()))
    };
    let matrix = _mm512_permutexvar_epi8(indices, input);
    let one_hot = _mm512_set1_epi64(0x8040_2010_0804_0201u64 as i64);
    _mm512_gf2p8affine_epi64_epi8::<0>(one_hot, matrix)
}

pub(super) fn fold_interleaved(
    words: &[F128],
    eq_lo: &[F128],
    eq_hi: &[F128],
    skip_zero: bool,
) -> (Vec<F128>, Vec<F128>) {
    debug_assert!(eq_lo.len().is_multiple_of(GROUP));
    let matrices = prepare(eq_lo);
    let zero_banks = || ([F128::ZERO; COLUMN_COUNT], [F128::ZERO; COLUMN_COUNT]);
    let (even, odd) = words
        .par_chunks_exact(2 * eq_lo.len())
        .zip(eq_hi)
        .fold(zero_banks, |(mut even, mut odd), (block, &weight)| {
            if !skip_zero || !weight.is_zero() {
                // SAFETY: the parent module compiles this kernel only for
                // targets with every listed feature enabled.
                let (a, b) = unsafe {
                    (
                        contract::<2, 0>(block, &matrices, (2, 0)),
                        contract::<2, 1>(block, &matrices, (2, 1)),
                    )
                };
                for column in 0..COLUMN_COUNT {
                    even[column] += weight * a[column];
                    odd[column] += weight * b[column];
                }
            }
            (even, odd)
        })
        .reduce(zero_banks, |(mut a, mut b), (c, d)| {
            for column in 0..COLUMN_COUNT {
                a[column] += c[column];
                b[column] += d[column];
            }
            (a, b)
        });
    (even.to_vec(), odd.to_vec())
}

pub(super) fn fold_strided(words: &[F128], stride: usize, eq_lo: &[F128], eq_hi: &[F128]) -> Vec<F128> {
    let matrices = prepare(eq_lo);
    let zeros = || vec![F128::ZERO; stride * COLUMN_COUNT];
    words
        .par_chunks_exact(stride * eq_lo.len())
        .zip(eq_hi)
        .fold(zeros, |mut sums, (block, &high)| {
            if !high.is_zero() {
                for (bank, sums) in sums.chunks_exact_mut(COLUMN_COUNT).enumerate() {
                    // SAFETY: The parent enables the native features. The
                    // validated dense block contains every bank of every row.
                    let folded = unsafe { contract::<0, 0>(block, &matrices, (stride, bank)) };
                    for (sum, value) in sums.iter_mut().zip(folded) {
                        *sum += high * value;
                    }
                }
            }
            sums
        })
        .reduce(zeros, |mut sums, other| {
            for (sum, value) in sums.iter_mut().zip(other) {
                *sum += value;
            }
            sums
        })
}
