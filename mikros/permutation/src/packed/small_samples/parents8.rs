//! SIMD parent rows in the protocol's AES-field coefficient basis.

use super::{FastField, Polys, convolve_bytes, parents16::byte_indices};
use rayon::prelude::*;
use std::arch::x86_64::*;

const COLUMNS: usize = 16;
const TILE_BYTES: usize = 16 * 1024;

pub(super) fn prepare(prev: &Polys, field: &FastField, active: usize) -> Polys {
    let count = prev.count / 2;
    let stride = 2 * prev.stride;
    let mut bytes = vec![0; count * stride];
    let row_bytes = COLUMNS * stride;
    let full_bytes = active / COLUMNS * row_bytes;
    let (full, tail) = bytes[..active * stride].split_at_mut(full_bytes);
    let matrix = reduction_matrix(field);
    full.par_chunks_mut(TILE_BYTES)
        .zip(prev.bytes[..full_bytes].par_chunks(TILE_BYTES))
        .for_each(|(out, input)| {
            // SAFETY: the module is guarded by the full SIMD feature set.
            // All slices consist of complete pairs of rows.
            unsafe {
                match prev.degree {
                    1 => fill_linear(input, out),
                    2 => fill::<2>(input, out, matrix),
                    4 => fill::<4>(input, out, matrix),
                    8 => fill::<8>(input, out, matrix),
                    _ => unreachable!("unsupported K8 tree level"),
                }
            }
        });
    if !tail.is_empty() {
        let (left, right) = prev.bytes[full_bytes..full_bytes + row_bytes].split_at(row_bytes / 2);
        for ((out, a), b) in tail
            .chunks_exact_mut(stride)
            .zip(left.chunks_exact(prev.stride))
            .zip(right.chunks_exact(prev.stride))
        {
            if prev.degree == 1 {
                out[0] = field.multiply(a[0].into(), b[0].into()) as u8;
                out[1] = a[0] ^ b[0];
            } else {
                convolve_bytes::<1>(a, b, out, field);
            }
        }
    }
    Polys {
        count,
        degree: 2 * prev.degree,
        bits: 8,
        stride,
        bytes,
    }
}

pub(in crate::packed) fn prepare_layers(leaves: &Polys, field: &FastField) -> [Polys; 4] {
    debug_assert_eq!((leaves.bits, leaves.degree, leaves.stride), (8, 1, 1));
    assert!(leaves.bytes.len().is_multiple_of(256));
    let mut layers: [Polys; 4] = std::array::from_fn(|level| {
        let degree = 2 << level;
        Polys {
            count: leaves.count / degree,
            degree,
            bits: 8,
            stride: degree,
            bytes: vec![0; leaves.bytes.len()],
        }
    });
    let [first, second, third, fourth] = &mut layers;
    let matrix = reduction_matrix(field);
    leaves
        .bytes
        .par_chunks(TILE_BYTES)
        .zip(first.bytes.par_chunks_mut(TILE_BYTES))
        .zip(second.bytes.par_chunks_mut(TILE_BYTES))
        .zip(third.bytes.par_chunks_mut(TILE_BYTES))
        .zip(fourth.bytes.par_chunks_mut(TILE_BYTES))
        .for_each(|((((input, first), second), third), fourth)| {
            // SAFETY: every tile covers whole row pairs in all four levels.
            unsafe {
                fill_linear(input, first);
                fill::<2>(first, second, matrix);
                fill::<4>(second, third, matrix);
                fill::<8>(third, fourth, matrix);
            }
        });
    layers
}

fn reduction_matrix(field: &FastField) -> i64 {
    let mut image = field.multiply_by_x(1 << 7) as u8;
    debug_assert_eq!(image, 0x1b);
    let mut matrix = 0u64;
    for input in 0..8 {
        for out in 0..8 {
            matrix |= u64::from(image >> out & 1) << (8 * (7 - out) + input);
        }
        image = field.multiply_by_x(u128::from(image)) as u8;
    }
    matrix as i64
}

// One packed AES multiply emits all four products for each of 16 columns.
// The two middle products share a coefficient; the monic terms are XORs.
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
unsafe fn fill_quadratic(input: &[u8], output: &mut [u8]) {
    let left = byte_indices(|i| 2 * (i / 4) + (i % 4) / 2);
    let right = byte_indices(|i| 2 * (i / 4) + i % 2);
    let ordered = byte_indices(|i| {
        let first = 4 * ((i % 16) / 4);
        [first, first + 1, first + 3, 0xff][i % 4]
    });
    let cross = byte_indices(|i| if i % 4 == 1 { (i % 16) + 1 } else { 0xff });
    let monic = byte_indices(|i| 2 * (i / 4) + i % 2);
    for (src, dst) in input.chunks_exact(64).zip(output.chunks_exact_mut(64)) {
        // SAFETY: Each row pair holds two complete 32-byte children and
        // a 64-byte destination.
        unsafe {
            let a = _mm512_castsi256_si512(_mm256_loadu_si256(src.as_ptr().cast()));
            let b = _mm512_castsi256_si512(_mm256_loadu_si256(src.as_ptr().add(32).cast()));
            let product = _mm512_gf2p8mul_epi8(
                _mm512_permutexvar_epi8(left, a),
                _mm512_permutexvar_epi8(right, b),
            );
            let terms = _mm512_ternarylogic_epi64::<0x96>(
                _mm512_shuffle_epi8(product, ordered),
                _mm512_shuffle_epi8(product, cross),
                _mm512_maskz_permutexvar_epi8(0xcccc_cccc_cccc_cccc, monic, _mm512_xor_si512(a, b)),
            );
            _mm512_storeu_si512(dst.as_mut_ptr().cast(), terms);
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,gfni")]
unsafe fn fill_linear(input: &[u8], output: &mut [u8]) {
    let (input, input_tail) = input.as_chunks::<128>();
    let (output, output_tail) = output.as_chunks_mut::<128>();
    let a_rows = _mm512_setr_epi64(0, 1, 4, 5, 8, 9, 12, 13);
    let b_rows = _mm512_add_epi64(a_rows, _mm512_set1_epi64(2));
    let first_rows = _mm512_setr_epi64(0, 1, 8, 9, 2, 3, 10, 11);
    let last_rows = _mm512_add_epi64(first_rows, _mm512_set1_epi64(4));
    for (src, dst) in input.iter().zip(output) {
        // SAFETY: Each batch holds exactly four complete A/B row pairs and
        // has two vector slots for their interleaved constant/linear terms.
        unsafe {
            let lo = _mm512_loadu_si512(src.as_ptr().cast());
            let hi = _mm512_loadu_si512(src.as_ptr().add(64).cast());
            let a = _mm512_permutex2var_epi64(lo, a_rows, hi);
            let b = _mm512_permutex2var_epi64(lo, b_rows, hi);
            let product = _mm512_gf2p8mul_epi8(a, b);
            let sum = _mm512_xor_si512(a, b);
            let lo = _mm512_unpacklo_epi8(product, sum);
            let hi = _mm512_unpackhi_epi8(product, sum);
            let first = _mm512_permutex2var_epi64(lo, first_rows, hi);
            let last = _mm512_permutex2var_epi64(lo, last_rows, hi);
            _mm512_storeu_si512(dst.as_mut_ptr().cast(), first);
            _mm512_storeu_si512(dst.as_mut_ptr().add(64).cast(), last);
        }
    }
    for (src, dst) in input_tail
        .chunks_exact(32)
        .zip(output_tail.chunks_exact_mut(32))
    {
        // SAFETY: both inputs and outputs consist of two complete vectors.
        unsafe {
            let a = _mm_loadu_si128(src.as_ptr().cast());
            let b = _mm_loadu_si128(src.as_ptr().add(16).cast());
            let product = _mm_gf2p8mul_epi8(a, b);
            let sum = _mm_xor_si128(a, b);
            _mm_storeu_si128(dst.as_mut_ptr().cast(), _mm_unpacklo_epi8(product, sum));
            _mm_storeu_si128(
                dst.as_mut_ptr().add(16).cast(),
                _mm_unpackhi_epi8(product, sum),
            );
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni,vpclmulqdq")]
unsafe fn fill<const DEGREE: usize>(input: &[u8], output: &mut [u8], matrix: i64) {
    if DEGREE == 2 {
        // SAFETY: The degree-two row pairs contain exactly 64 bytes.
        unsafe { fill_quadratic(input, output) };
        return;
    }
    let low_index = byte_indices(|i| 2 * (i % 32));
    let high_index = byte_indices(|i| 2 * (i % 32) + 1);
    let matrix = _mm512_set1_epi64(matrix);
    let reduce = |product| {
        let low = _mm512_permutexvar_epi8(low_index, product);
        let high = _mm512_permutexvar_epi8(high_index, product);
        _mm512_xor_si512(low, _mm512_gf2p8affine_epi64_epi8::<0>(high, matrix))
    };
    let child_bytes = COLUMNS * DEGREE;
    let spread = byte_indices(|i| {
        let lanes = if DEGREE == 8 { 16 } else { 8 };
        (i / lanes) * DEGREE + (i % lanes) / 2
    });
    let monic = byte_indices(|i| (i / (2 * DEGREE)) * DEGREE + i % DEGREE);
    let join = _mm512_setr_epi64(0, 8, 1, 9, 2, 10, 3, 11);
    for (src, dst) in input
        .chunks_exact(2 * child_bytes)
        .zip(output.chunks_exact_mut(2 * child_bytes))
    {
        let (left, right) = src.split_at(child_bytes);
        for ((left, right), out) in left
            .chunks_exact(32)
            .zip(right.chunks_exact(32))
            .zip(dst.chunks_exact_mut(64))
        {
            // SAFETY: each group has 32 bytes per child and space for
            // their monic product.
            unsafe {
                let load = |bytes: &[u8]| {
                    _mm512_castsi256_si512(_mm256_loadu_si256(bytes.as_ptr().cast()))
                };
                let [a, b] = [load(left), load(right)];
                let sum = _mm512_xor_si512(a, b);
                let mask = 0x5555_5555_5555_5555;
                let a = _mm512_maskz_permutexvar_epi8(mask, spread, a);
                let b = _mm512_maskz_permutexvar_epi8(mask, spread, b);
                let low = _mm512_clmulepi64_epi128::<0x00>(a, b);
                let high = _mm512_clmulepi64_epi128::<0x11>(a, b);
                if DEGREE == 4 {
                    let product = _mm512_permutex2var_epi64(reduce(low), join, reduce(high));
                    let monic = _mm512_maskz_permutexvar_epi8(0xf0f0_f0f0_f0f0_f0f0, monic, sum);
                    _mm512_storeu_si512(out.as_mut_ptr().cast(), _mm512_xor_si512(product, monic));
                } else {
                    let a = _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a));
                    let b = _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b));
                    let middle = _mm512_ternarylogic_epi64::<0x96>(
                        _mm512_clmulepi64_epi128::<0x00>(a, b),
                        low,
                        high,
                    );
                    let low = reduce(_mm512_xor_si512(low, _mm512_bslli_epi128::<8>(middle)));
                    let high = reduce(_mm512_xor_si512(high, _mm512_bsrli_epi128::<8>(middle)));
                    let result = _mm512_permutex2var_epi64(low, join, _mm512_xor_si512(high, sum));
                    _mm512_storeu_si512(out.as_mut_ptr().cast(), result);
                }
            }
        }
    }
}
