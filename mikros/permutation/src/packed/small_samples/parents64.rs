//! Four K64 monic linear products per 64-byte block.

use super::{FastField, Polys, write_parent64};
use rayon::prelude::*;
use std::arch::x86_64::*;

pub(super) fn prepare(prev: &Polys, field: &FastField, active: usize) -> Polys {
    let count = prev.count / 2;
    let stride = 16;
    let mut bytes = Polys::k64_buffer(count * stride);
    bytes[active * stride..].fill(0);
    let full_bytes = active * stride / 64 * 64;
    let (full, tail) = bytes[..active * stride].split_at_mut(full_bytes);
    let (modulus, reciprocal) = field.reduction_constants64();
    let tile_bytes = 16 * 1024;
    full.par_chunks_mut(tile_bytes)
        .zip(prev.bytes[..full_bytes].par_chunks(tile_bytes))
        .for_each(|(out, input)| {
            // SAFETY: The build enables the necessary features, and both
            // slices consist of complete blocks in the parent layout.
            unsafe { multiply_blocks(input, out, modulus, reciprocal) }
        });
    for (offset, out) in tail.chunks_exact_mut(stride).enumerate() {
        let node = full_bytes / stride + offset;
        let a = (node / 2 * 4 + node % 2) * 8;
        write_parent64(
            &prev.bytes[a..a + 8],
            &prev.bytes[a + 16..a + 24],
            out,
            field,
        );
    }
    Polys {
        count,
        stride,
        bytes,
        degree: 2,
        bits: 64,
    }
}

#[target_feature(enable = "avx512f,vpclmulqdq")]
unsafe fn multiply_blocks(input: &[u8], out: &mut [u8], modulus: u64, reciprocal: u64) {
    let modulus = _mm512_set1_epi64(modulus as i64);
    let reciprocal = _mm512_set1_epi64(reciprocal as i64);
    for (src, dst) in input.chunks_exact(64).zip(out.chunks_exact_mut(64)) {
        // SAFETY: src and dst hold exactly one SIMD vector.
        unsafe {
            let values = _mm512_loadu_si512(src.as_ptr().cast());
            _mm512_storeu_si512(
                dst.as_mut_ptr().cast(),
                multiply_register(values, modulus, reciprocal),
            );
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,vpclmulqdq")]
pub(in crate::packed) fn multiply_register(
    input: __m512i,
    modulus: __m512i,
    reciprocal: __m512i,
) -> __m512i {
    let interleave = _mm512_setr_epi64(0, 2, 1, 3, 4, 6, 5, 7);
    let values = _mm512_permutexvar_epi64(interleave, input);
    let sum = _mm512_xor_si512(values, _mm512_shuffle_epi32::<0x4e>(values));
    let product = _mm512_clmulepi64_epi128::<0x01>(values, values);
    // Same reciprocal reduction as FastField::reduce_product64_reciprocal.
    // The quotient occupies the high word of each lane.
    let quotient = _mm512_xor_si512(
        product,
        _mm512_clmulepi64_epi128::<0x01>(product, reciprocal),
    );
    let reduced = _mm512_xor_si512(product, _mm512_clmulepi64_epi128::<0x01>(quotient, modulus));
    _mm512_mask_mov_epi64(reduced, 0xaa, sum)
}
