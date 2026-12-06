//! Cache-sized batches of monic products in the existing K16 basis.

use super::{FastField, Polys, convolve_bytes};
use crate::bits::{PackedBits, decode_k16_tile};
use rayon::prelude::*;
use std::{arch::x86_64::*, sync::OnceLock};

const COLUMNS: usize = 8;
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
                    1 => fill::<1>(input, out, matrix),
                    2 => fill::<2>(input, out, matrix),
                    4 => fill::<4>(input, out, matrix),
                    _ => unreachable!("unsupported K16 tree level"),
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
                let a = u16::from_le_bytes(a.try_into().unwrap());
                let b = u16::from_le_bytes(b.try_into().unwrap());
                out[..2].copy_from_slice(&field.multiply16(a, b).to_le_bytes());
                out[2..].copy_from_slice(&(a ^ b).to_le_bytes());
            } else {
                convolve_bytes::<2>(a, b, out, field);
            }
        }
    }
    Polys {
        count,
        degree: 2 * prev.degree,
        bits: 16,
        stride,
        bytes,
    }
}

/// Produce all three compact parent layers while each input tile is hot.
/// A tile is divisible by the full input group of the highest level.
pub(in crate::packed) fn prepare_layers(leaves: &Polys, field: &FastField) -> [Polys; 3] {
    debug_assert_eq!((leaves.bits, leaves.degree, leaves.stride), (16, 1, 2));
    assert!(leaves.bytes.len().is_multiple_of(128));
    let mut layers: [Polys; 3] = std::array::from_fn(|level| {
        let degree = 2 << level;
        Polys {
            count: leaves.count / degree,
            degree,
            bits: 16,
            stride: 2 * degree,
            bytes: vec![0; leaves.bytes.len()],
        }
    });
    let [first, second, third] = &mut layers;
    let matrix = reduction_matrix(field);
    leaves
        .bytes
        .par_chunks(TILE_BYTES)
        .zip(first.bytes.par_chunks_mut(TILE_BYTES))
        .zip(second.bytes.par_chunks_mut(TILE_BYTES))
        .zip(third.bytes.par_chunks_mut(TILE_BYTES))
        .for_each(|(((input, first), second), third)| {
            fill_layers(input, first, second, third, matrix)
        });
    layers
}

/// Keep the just-decoded source coefficients in cache for the first product.
pub(in crate::packed) fn prepare_aligned(source: &PackedBits, field: &FastField) -> [Polys; 4] {
    let rows = source.rows();
    debug_assert!(rows.is_power_of_two() && rows >= 1024);
    let mut layers = std::array::from_fn(|level| Polys {
        count: rows >> level,
        degree: 1 << level,
        bits: 16,
        stride: 2 << level,
        bytes: vec![0; 2 * rows],
    });
    let [leaves, first, second, third] = &mut layers;
    let matrix = reduction_matrix(field);
    leaves
        .bytes
        .par_chunks_mut(TILE_BYTES)
        .zip(first.bytes.par_chunks_mut(TILE_BYTES))
        .zip(second.bytes.par_chunks_mut(TILE_BYTES))
        .zip(third.bytes.par_chunks_mut(TILE_BYTES))
        .enumerate()
        .for_each(|(tile, (((leaves, first), second), third))| {
            decode_k16_tile(source, tile * (TILE_BYTES / 2), leaves);
            fill_layers(leaves, first, second, third, matrix);
        });
    layers
}

fn fill_layers(
    input: &[u8],
    first: &mut [u8],
    second: &mut [u8],
    third: &mut [u8],
    matrix: &[[u64; 2]; 2],
) {
    // SAFETY: the module requires all these SIMD features, and each tile
    // covers whole row pairs at all three levels.
    unsafe {
        fill::<1>(input, first, matrix);
        fill::<2>(first, second, matrix);
        fill::<4>(second, third, matrix);
    }
}

fn reduction_matrix(field: &FastField) -> &'static [[u64; 2]; 2] {
    static MATRICES: OnceLock<[[u64; 2]; 2]> = OnceLock::new();
    MATRICES.get_or_init(|| {
        // The binary-linear remainder of X^16 times the high word gives
        // two GFNI maps per output byte in the protocol's polynomial basis.
        let mut image = field.multiply_by_x(1 << 15) as u16;
        let mut maps = [[0u64; 2]; 2];
        for input in 0..16 {
            for out in 0..16 {
                maps[input / 8][out / 8] |=
                    u64::from(image >> out & 1) << (8 * (7 - out % 8) + input % 8);
            }
            image = field.multiply_by_x(u128::from(image)) as u16;
        }
        maps
    })
}

struct Reduction {
    select_low: __m512i,
    select_high: [__m512i; 2],
    interleave: __m512i,
    matrix: [__m512i; 2],
}

impl Reduction {
    #[inline]
    #[target_feature(enable = "avx512f,avx512vbmi,gfni")]
    fn new(matrix: &[[u64; 2]; 2]) -> Self {
        Self {
            select_low: byte_indices(|i| 4 * (i % 16) + (i / 16) % 2),
            select_high: std::array::from_fn(|byte| byte_indices(|i| 4 * (i % 16) + 2 + byte)),
            interleave: byte_indices(|i| (i % 32) / 2 + (i % 2) * 16),
            matrix: matrix.map(|[lo, hi]| {
                _mm512_setr_epi64(lo as i64, lo as i64, hi as i64, hi as i64, 0, 0, 0, 0)
            }),
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512vbmi,gfni")]
    fn apply(&self, product: __m512i) -> __m512i {
        let high0 = _mm512_permutexvar_epi8(self.select_high[0], product);
        let high1 = _mm512_permutexvar_epi8(self.select_high[1], product);
        let r0 = _mm512_gf2p8affine_epi64_epi8::<0>(high0, self.matrix[0]);
        let r1 = _mm512_gf2p8affine_epi64_epi8::<0>(high1, self.matrix[1]);
        let lo = _mm512_permutexvar_epi8(self.select_low, product);
        let remainder = _mm512_ternarylogic_epi64::<0x96>(lo, r0, r1);
        _mm512_permutexvar_epi8(self.interleave, remainder)
    }
}

#[inline]
pub(super) fn byte_indices(index: impl Fn(usize) -> usize) -> __m512i {
    let bytes: [u8; 64] = std::array::from_fn(|i| index(i) as u8);
    // SAFETY: both types are exactly one SIMD register and accept all bytes.
    unsafe { std::mem::transmute(bytes) }
}

#[inline]
fn halfword_indices(index: impl Fn(usize) -> usize) -> __m512i {
    let words: [u16; 32] = std::array::from_fn(|i| index(i) as u16);
    // SAFETY: both types are exactly one SIMD register and accept all bytes.
    unsafe { std::mem::transmute(words) }
}

/// One lane carries the Kronecker-substituted coefficients of one node.
/// Four independent carryless products share each VPCLMUL instruction.
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni,vpclmulqdq")]
unsafe fn fill<const DEGREE: usize>(input: &[u8], output: &mut [u8], matrix: &[[u64; 2]; 2]) {
    let reduction = Reduction::new(matrix);
    let child_bytes = COLUMNS * DEGREE * 2;
    let nodes = if DEGREE == 1 { 8 } else { 4 };
    let group_bytes = nodes * DEGREE * 2;
    let spread = if DEGREE == 1 {
        halfword_indices(|i| i / 4)
    } else {
        halfword_indices(|i| (i / 8) * DEGREE + (i % 8) / 2)
    };
    let interleave = halfword_indices(|i| {
        let node = i / 2;
        if i % 2 == 0 {
            (node / 2) * 4 + node % 2
        } else {
            32 + node
        }
    });
    let monic = halfword_indices(|i| 2 * (i / 4) + (i % 2));
    let join = _mm512_setr_epi64(0, 8, 1, 9, 2, 10, 3, 11);
    for (src, dst) in input
        .chunks_exact(2 * child_bytes)
        .zip(output.chunks_exact_mut(2 * child_bytes))
    {
        let (left, right) = src.split_at(child_bytes);
        for ((left, right), out) in left
            .chunks_exact(group_bytes)
            .zip(right.chunks_exact(group_bytes))
            .zip(dst.chunks_exact_mut(2 * group_bytes))
        {
            // SAFETY: both inputs are 16 bytes for degrees 1 and 2, or
            // 32 bytes for degree 4. Output groups include all 2*d terms.
            unsafe {
                let load = |bytes: &[u8]| {
                    if DEGREE == 4 {
                        _mm512_castsi256_si512(_mm256_loadu_si256(bytes.as_ptr().cast()))
                    } else {
                        _mm512_castsi128_si512(_mm_loadu_si128(bytes.as_ptr().cast()))
                    }
                };
                let [a, b] = [load(left), load(right)];
                let sum = _mm512_xor_si512(a, b);
                let mask = match DEGREE {
                    1 => 0x1111_1111,
                    2 => 0x0505_0505,
                    4 => 0x5555_5555,
                    _ => unreachable!(),
                };
                let a = _mm512_maskz_permutexvar_epi16(mask, spread, a);
                let b = _mm512_maskz_permutexvar_epi16(mask, spread, b);
                let low = _mm512_clmulepi64_epi128::<0x00>(a, b);
                if DEGREE == 1 {
                    let high = _mm512_clmulepi64_epi128::<0x11>(a, b);
                    let products = reduction.apply(_mm512_unpacklo_epi32(low, high));
                    let result = _mm512_permutex2var_epi16(products, interleave, sum);
                    _mm256_storeu_si256(out.as_mut_ptr().cast(), _mm512_castsi512_si256(result));
                } else if DEGREE == 2 {
                    let products = reduction.apply(low);
                    let monic = _mm512_maskz_permutexvar_epi16(0xcccc, monic, sum);
                    let result = _mm512_xor_si512(products, monic);
                    _mm256_storeu_si256(out.as_mut_ptr().cast(), _mm512_castsi512_si256(result));
                } else {
                    let high = _mm512_clmulepi64_epi128::<0x11>(a, b);
                    let a = _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a));
                    let b = _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b));
                    let middle = _mm512_ternarylogic_epi64::<0x96>(
                        _mm512_clmulepi64_epi128::<0x00>(a, b),
                        low,
                        high,
                    );
                    let low =
                        reduction.apply(_mm512_xor_si512(low, _mm512_bslli_epi128::<8>(middle)));
                    let high =
                        reduction.apply(_mm512_xor_si512(high, _mm512_bsrli_epi128::<8>(middle)));
                    let result = _mm512_permutex2var_epi64(low, join, _mm512_xor_si512(high, sum));
                    _mm512_storeu_si512(out.as_mut_ptr().cast(), result);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::small_samples::{Domain, parents8, prepare_parents};
    use flock_field::test_rng::Rng;

    #[test]
    fn tiled_native_parents_match_reference_across_tiles() {
        for bits in [8, 16] {
            let field = FastField::for_width(bits).unwrap();
            let domain = Domain::new(field);
            let count = 1 << 16;
            let leaves =
                Polys::generate_prefix(count, count - 123, 1, bits, |idx, coefficients| {
                    let mut rng = Rng::new(idx as u64 + 0xa7fe_3139_6ca4_b50b);
                    coefficients[0] = u128::from(rng.next_u64()) & field.base.mask();
                });
            let layers = if bits == 8 {
                parents8::prepare_layers(&leaves, field)
                    .into_iter()
                    .collect::<Vec<_>>()
            } else {
                prepare_layers(&leaves, field).into_iter().collect()
            };
            let mut previous = leaves;
            for actual in layers {
                let expected = prepare_parents(&previous, &domain, previous.count / 2, false);
                assert_eq!(
                    actual.bytes, expected.bytes,
                    "width {bits}, degree {}",
                    actual.degree
                );
                previous = expected;
            }
        }
    }
}
