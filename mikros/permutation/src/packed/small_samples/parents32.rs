//! Monic K32 products for full column groups, computed four at a time.

use super::{FastField, Polys, write_parent32};
use crate::field::simd32::reduce;
use rayon::prelude::*;
use std::arch::x86_64::*;

pub(super) fn prepare(prev: &Polys, field: &FastField, active: usize) -> Polys {
    assert!(matches!(prev.degree, 1 | 2));
    assert_eq!(prev.stride, 4 * prev.degree);
    let count = prev.count / 2;
    assert!(active <= count);
    let stride = 2 * prev.stride;
    let mut bytes = vec![0; count * stride];

    // A 64-byte SIMD block contains two pairs of linear rows, or one pair
    // of quadratic rows. Each block produces exactly 64 bytes of parents.
    let active_bytes = active * stride;
    let full_bytes = active_bytes / 64 * 64;
    let (full, tail) = bytes[..active_bytes].split_at_mut(full_bytes);
    let (modulus, reciprocal) = field.reduction_constants32();
    let tile_bytes = 16 * 1024;
    full.par_chunks_mut(tile_bytes)
        .zip(prev.bytes[..full_bytes].par_chunks(tile_bytes))
        .for_each(|(out, input)| {
            // SAFETY: the module is enabled only for the declared CPU features.
            // Both slices are equally long and contain complete 64-byte blocks.
            unsafe {
                if prev.degree == 1 {
                    multiply_blocks::<1>(input, out, modulus, reciprocal);
                } else {
                    multiply_blocks::<2>(input, out, modulus, reciprocal);
                }
            }
        });

    // A partially active group is handled node-by-node. Inactive suffix bytes
    // keep the same zero coefficient representation as the scalar path.
    for (offset, out) in tail.chunks_exact_mut(stride).enumerate() {
        let node = full_bytes / stride + offset;
        let a = (node / 4 * 8 + node % 4) * prev.stride;
        let b = a + 4 * prev.stride;
        write_parent32(
            &prev.bytes[a..a + prev.stride],
            &prev.bytes[b..b + prev.stride],
            out,
            prev.degree,
            field,
        );
    }

    Polys {
        count,
        degree: 2 * prev.degree,
        bits: prev.bits,
        stride,
        bytes,
    }
}

#[target_feature(enable = "avx512f,vpclmulqdq")]
unsafe fn multiply_blocks<const DEGREE: usize>(
    input: &[u8],
    out: &mut [u8],
    modulus: u32,
    reciprocal: u32,
) {
    let modulus = _mm512_set1_epi64(i64::from(modulus));
    let reciprocal = _mm512_set1_epi64(i64::from(reciprocal));
    for (src, dst) in input.chunks_exact(64).zip(out.chunks_exact_mut(64)) {
        // SAFETY: both slices are complete blocks and the required CPU
        // features are enabled for this function.
        unsafe {
            let values = _mm512_loadu_si512(src.as_ptr().cast());
            let parents = multiply_block::<DEGREE>(values, modulus, reciprocal);
            _mm512_storeu_si512(dst.as_mut_ptr().cast(), parents);
        }
    }
}

pub(in crate::packed) fn fill_layers(
    leaves: &[u8],
    first: &mut [u8],
    second: &mut [u8],
    field: &FastField,
) {
    assert_eq!(leaves.len(), first.len());
    assert_eq!(leaves.len(), second.len());
    assert!(leaves.len().is_multiple_of(64));
    let (modulus, reciprocal) = field.reduction_constants32();
    // SAFETY: the compiled module requires these CPU features, and all
    // slices are equal-length sequences of complete SIMD blocks.
    unsafe { fill_layers_native(leaves, first, second, modulus, reciprocal) };
}

#[target_feature(enable = "avx512f,vpclmulqdq")]
unsafe fn fill_layers_native(
    leaves: &[u8],
    first: &mut [u8],
    second: &mut [u8],
    modulus: u32,
    reciprocal: u32,
) {
    let modulus = _mm512_set1_epi64(i64::from(modulus));
    let reciprocal = _mm512_set1_epi64(i64::from(reciprocal));
    for ((input, first), second) in leaves
        .chunks_exact(64)
        .zip(first.chunks_exact_mut(64))
        .zip(second.chunks_exact_mut(64))
    {
        // SAFETY: each block is 64 bytes and both stores go to disjoint
        // output layers. The first layer stays in registers for the second.
        unsafe {
            let leaves = _mm512_loadu_si512(input.as_ptr().cast());
            let parents = multiply_block::<1>(leaves, modulus, reciprocal);
            _mm512_storeu_si512(first.as_mut_ptr().cast(), parents);
            let grandparents = multiply_block::<2>(parents, modulus, reciprocal);
            _mm512_storeu_si512(second.as_mut_ptr().cast(), grandparents);
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,vpclmulqdq")]
pub(in crate::packed) unsafe fn multiply_block<const DEGREE: usize>(
    values: __m512i,
    modulus: __m512i,
    reciprocal: __m512i,
) -> __m512i {
    let indices = |values: [i32; 16]| {
        // SAFETY: values contains exactly 64 readable bytes.
        unsafe { _mm512_loadu_si512(values.as_ptr().cast()) }
    };
    // Each lane is a column. Its low and high qwords hold two row pairs for
    // degree one, or the constant and linear coefficients for degree two.
    let left = if DEGREE == 1 {
        indices([0, 0, 8, 0, 1, 0, 9, 0, 2, 0, 10, 0, 3, 0, 11, 0])
    } else {
        indices([0, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0, 7, 0])
    };
    let right = _mm512_add_epi32(left, _mm512_set1_epi32(if DEGREE == 1 { 4 } else { 8 }));
    let interleave_rows = indices([0, 16, 4, 20, 8, 24, 12, 28, 2, 18, 6, 22, 10, 26, 14, 30]);

    let a = _mm512_maskz_permutexvar_epi32(0x5555, left, values);
    let b = _mm512_maskz_permutexvar_epi32(0x5555, right, values);
    let sum = _mm512_xor_si512(a, b);
    // SAFETY: this function enables every feature used by `reduce`.
    let p0 = unsafe { reduce(_mm512_clmulepi64_epi128::<0x00>(a, b), modulus, reciprocal) };
    let p1 = unsafe { reduce(_mm512_clmulepi64_epi128::<0x11>(a, b), modulus, reciprocal) };

    if DEGREE == 1 {
        let products = _mm512_unpacklo_epi64(p0, p1);
        _mm512_permutex2var_epi32(products, interleave_rows, sum)
    } else {
        let a01 = _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a));
        let b01 = _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b));
        // Monic quadratic product, using one Karatsuba cross product.
        let cross = unsafe {
            reduce(
                _mm512_clmulepi64_epi128::<0x00>(a01, b01),
                modulus,
                reciprocal,
            )
        };
        let middle = _mm512_xor_si512(cross, _mm512_xor_si512(p0, p1));
        let low = _mm512_unpacklo_epi32(p0, middle);
        let high =
            _mm512_unpacklo_epi32(_mm512_xor_si512(p1, sum), _mm512_shuffle_epi32::<0x4e>(sum));
        _mm512_unpacklo_epi64(low, high)
    }
}
