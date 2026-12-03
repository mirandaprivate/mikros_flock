//! Compute monic K2 and K4 parent rows in their compact layout.
use super::Polys;
use crate::field::FastField;
use rayon::prelude::*;
use std::{arch::x86_64::*, sync::OnceLock};

const COLUMNS: usize = 32;
const TILE_BYTES: usize = 4096;

struct Matrices {
    embed: i64,
    extract: i64,
    reduce: i64,
}

fn matrices() -> &'static Matrices {
    static MATRICES: OnceLock<Matrices> = OnceLock::new();
    MATRICES.get_or_init(|| {
        let k4 = FastField::for_width(4).unwrap();
        let k8 = FastField::for_width(8).unwrap();
        let image: [u8; 4] = std::array::from_fn(|bit| {
            let target = k4.embed(1 << bit);
            (0..=u8::MAX)
                .find(|&value| k8.embed(u128::from(value)) == target)
                .expect("K4 is a subfield of K8")
        });
        let embed = affine_matrix(|bit| image.get(bit).copied().unwrap_or(0));
        let mut extract = 0u64;
        for bit in 0..4 {
            let row = (0..=u8::MAX)
                .find(|mask| {
                    image
                        .iter()
                        .enumerate()
                        .all(|(j, &value)| (value & mask).count_ones() & 1 == u32::from(j == bit))
                })
                .expect("embedded K4 basis is linearly independent");
            extract |= u64::from(row) << (8 * (7 - bit));
        }
        let mut power = 1;
        let reduce = affine_matrix(|_| {
            let coefficient = power;
            power = k4.multiply_by_x(power);
            coefficient as u8
        });
        Matrices {
            embed,
            extract: extract as i64,
            reduce,
        }
    })
}

fn affine_matrix(mut image: impl FnMut(usize) -> u8) -> i64 {
    let mut matrix = 0u64;
    for input in 0..8 {
        let value = image(input);
        for output in 0..8 {
            matrix |= u64::from((value >> output) & 1) << (8 * (7 - output) + input);
        }
    }
    matrix as i64
}

pub(super) fn fill<const WIDTH: usize>(input: &[u8], output: &mut [u8]) {
    assert_eq!(input.len(), output.len());
    assert!(matches!(WIDTH, 4 | 8 | 16 | 32 | 64));
    let row_bytes = COLUMNS * WIDTH / 4;
    assert!(input.len().is_multiple_of(row_bytes));
    // SAFETY: The module is gated on the full native ISA. Each input chunk
    // holds two complete child rows and its destination holds one parent row.
    unsafe {
        if WIDTH <= 8 {
            fill_short::<WIDTH>(input, output, matrices());
        } else {
            fill_wide::<WIDTH, 4>(input, output, matrices().reduce);
        }
    }
}

fn allocate_layers<const LEVELS: usize>(leaves: &Polys) -> [Polys; LEVELS] {
    std::array::from_fn(|level| {
        let degree = 2 << level;
        Polys {
            count: leaves.count / degree,
            degree,
            bits: leaves.bits,
            stride: (degree * leaves.bits).div_ceil(8),
            bytes: vec![0; leaves.bytes.len()],
        }
    })
}

pub(super) fn prepare_layers_k2(leaves: &Polys) -> [Polys; 6] {
    debug_assert_eq!((leaves.bits, leaves.degree), (2, 1));
    // The highest layer consumes 64 leaf rows, or 1024 bytes.
    assert!(leaves.bytes.len().is_multiple_of(1024));
    let mut layers = allocate_layers(leaves);
    let [first, second, third, fourth, fifth, sixth] = &mut layers;
    let reduction = k2_reduction();
    leaves
        .bytes
        .par_chunks(TILE_BYTES)
        .zip(first.bytes.par_chunks_mut(TILE_BYTES))
        .zip(second.bytes.par_chunks_mut(TILE_BYTES))
        .zip(third.bytes.par_chunks_mut(TILE_BYTES))
        .zip(fourth.bytes.par_chunks_mut(TILE_BYTES))
        .zip(fifth.bytes.par_chunks_mut(TILE_BYTES))
        .zip(sixth.bytes.par_chunks_mut(TILE_BYTES))
        .for_each(
            |((((((input, first), second), third), fourth), fifth), sixth)| {
                // SAFETY: The native compile-time feature gate and complete
                // highest-layer groups cover every stage in this tile.
                unsafe {
                    fill_linear_k2(input, first, reduction);
                    fill_quadratic_k2(first, second, reduction);
                    fill_wide::<8, 2>(second, third, reduction);
                    fill_wide::<16, 2>(third, fourth, reduction);
                    fill_wide::<32, 2>(fourth, fifth, reduction);
                    fill_wide::<64, 2>(fifth, sixth, reduction);
                }
            },
        );
    layers
}

pub(super) fn prepare_layers(leaves: &Polys) -> [Polys; 5] {
    debug_assert_eq!((leaves.bits, leaves.degree), (4, 1));
    // The highest layer consumes 32 leaf rows for each output row. Its
    // 512-byte group divides the tile and any final partial tile.
    assert!(leaves.bytes.len().is_multiple_of(512));
    let mut layers = allocate_layers(leaves);
    let [first, second, third, fourth, fifth] = &mut layers;
    let matrices = matrices();
    leaves
        .bytes
        .par_chunks(TILE_BYTES)
        .zip(first.bytes.par_chunks_mut(TILE_BYTES))
        .zip(second.bytes.par_chunks_mut(TILE_BYTES))
        .zip(third.bytes.par_chunks_mut(TILE_BYTES))
        .zip(fourth.bytes.par_chunks_mut(TILE_BYTES))
        .zip(fifth.bytes.par_chunks_mut(TILE_BYTES))
        .for_each(|(((((input, first), second), third), fourth), fifth)| {
            // SAFETY: The compile-time features gate this module, and each
            // tile contains complete parent-row groups at every level.
            unsafe {
                fill_linear_pairs(input, first, matrices);
                fill_short::<8>(first, second, matrices);
                fill_wide::<16, 4>(second, third, matrices.reduce);
                fill_wide::<32, 4>(third, fourth, matrices.reduce);
                fill_wide::<64, 4>(fourth, fifth, matrices.reduce);
            }
        });
    layers
}

pub(super) fn fill_k2<const WIDTH: usize>(input: &[u8], output: &mut [u8]) {
    assert_eq!(input.len(), output.len());
    assert!(matches!(WIDTH, 8 | 16 | 32 | 64));
    assert!(input.len().is_multiple_of(16 * WIDTH));
    // SAFETY: Native features gate this module and the lengths contain full
    // 64-column row pairs. The output matches the compressed input length.
    unsafe { fill_wide::<WIDTH, 2>(input, output, k2_reduction()) };
}

fn k2_reduction() -> i64 {
    static REDUCTION: OnceLock<i64> = OnceLock::new();
    *REDUCTION.get_or_init(|| {
        let field = FastField::for_width(2).unwrap();
        let square = field.multiply_by_x(2);
        let powers = [1, 2, square, field.multiply_by_x(square)];
        // Fold two adjacent raw GF(4) products to two compact coefficients.
        affine_matrix(|i| (powers[i % 4] << (2 * (i / 4))) as u8)
    })
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn byte_indices(mut index: impl FnMut(usize) -> usize) -> __m512i {
    let lanes: [u8; 64] = std::array::from_fn(|i| index(i) as u8);
    // SAFETY: The temporary control array is exactly one register.
    unsafe { _mm512_loadu_si512(lanes.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn expand_nibbles(packed: __m512i, index: __m512i) -> __m512i {
    let selected = _mm512_permutexvar_epi8(index, packed);
    let joined = _mm512_mask_blend_epi8(
        0xaaaa_aaaa_aaaa_aaaa,
        selected,
        _mm512_srli_epi16::<4>(selected),
    );
    _mm512_and_si512(joined, _mm512_set1_epi8(15))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw")]
fn compact_nibbles(expanded: __m512i) -> __m256i {
    // Each pair is at most 15 + 16*15, below maddubs' saturation bound.
    let pairs = _mm512_maddubs_epi16(expanded, _mm512_set1_epi16(0x1001));
    _mm512_cvtepi16_epi8(pairs)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
unsafe fn fill_linear_k2(input: &[u8], output: &mut [u8], reduction: i64) {
    let digit = |shift| {
        affine_matrix(|bit| match bit.checked_sub(shift) {
            Some(0) => 1,
            Some(1) => 2,
            _ => 0,
        })
    };
    // Each 16-byte group extracts the same two-bit coefficient from every
    // input byte. Restore the original node order just before packing.
    let d0 = digit(0);
    let d1 = digit(2);
    let d2 = digit(4);
    let d3 = digit(6);
    let project = _mm512_setr_epi64(d0, d0, d1, d1, d2, d2, d3, d3);
    let left = byte_indices(|i| i % 16);
    let right = _mm512_add_epi8(left, _mm512_set1_epi8(16));
    let order = byte_indices(|i| (i % 4) * 16 + i / 4);
    let reduction = _mm512_set1_epi64(reduction);
    for (src, dst) in input.chunks_exact(32).zip(output.chunks_exact_mut(32)) {
        // SAFETY: Both slices contain a complete pair's compact bytes.
        unsafe {
            let src = _mm512_castsi256_si512(_mm256_loadu_si256(src.as_ptr().cast()));
            let unpack = |index| {
                let spread = _mm512_permutexvar_epi8(index, src);
                _mm512_gf2p8affine_epi64_epi8::<0>(spread, project)
            };
            let (a, b) = (unpack(left), unpack(right));
            // Multiplying two two-bit polynomials never invokes AES reduction.
            let product = _mm512_gf2p8mul_epi8(a, b);
            let constant = _mm512_gf2p8affine_epi64_epi8::<0>(product, reduction);
            let linear = _mm512_slli_epi16::<2>(_mm512_xor_si512(a, b));
            let ordered = _mm512_permutexvar_epi8(order, _mm512_xor_si512(constant, linear));
            _mm256_storeu_si256(dst.as_mut_ptr().cast(), compact_nibbles(ordered));
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
unsafe fn fill_quadratic_k2(input: &[u8], output: &mut [u8], reduction: i64) {
    let left = byte_indices(|i| i / 2);
    let right = _mm512_add_epi8(left, _mm512_set1_epi8(32));
    let mask = _mm512_set1_epi8(3);
    let reduction = _mm512_set1_epi64(reduction);
    let reduce = |v| _mm512_gf2p8affine_epi64_epi8::<0>(v, reduction);
    for (src, dst) in input.chunks_exact(64).zip(output.chunks_exact_mut(64)) {
        // SAFETY: Both slices span one complete vector.
        unsafe {
            let src = _mm512_loadu_si512(src.as_ptr().cast());
            let split = |word| {
                [
                    _mm512_and_si512(word, mask),
                    _mm512_and_si512(_mm512_srli_epi16::<2>(word), mask),
                ]
            };
            let [a0, a1] = split(expand_nibbles(src, left));
            let [b0, b1] = split(expand_nibbles(src, right));
            let xor0 = _mm512_xor_si512(a0, b0);
            let xor1 = _mm512_xor_si512(a1, b1);
            let low = _mm512_gf2p8mul_epi8(a0, b0);
            let high = _mm512_gf2p8mul_epi8(a1, b1);
            // The mixed product needs no field reductions before the XOR.
            let mixed = _mm512_gf2p8mul_epi8(_mm512_xor_si512(a0, a1), _mm512_xor_si512(b0, b1));
            let cross = _mm512_ternarylogic_epi64::<0x96>(mixed, low, high);
            let low = reduce(_mm512_xor_si512(low, _mm512_slli_epi16::<4>(cross)));
            let high = _mm512_ternarylogic_epi64::<0x96>(high, xor0, _mm512_slli_epi16::<4>(xor1));
            let coefficients = _mm512_xor_si512(low, _mm512_slli_epi16::<4>(reduce(high)));
            _mm512_storeu_si512(dst.as_mut_ptr().cast(), coefficients);
        }
    }
}

/// Turn two adjacent pairs of compact linear rows into quadratic rows.
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
unsafe fn fill_linear_pairs(input: &[u8], output: &mut [u8], matrices: &Matrices) {
    debug_assert_eq!(input.len(), output.len());
    debug_assert!(input.len().is_multiple_of(64));
    let left = byte_indices(|i| 32 * (i / 32) + (i % 32) / 2);
    let right = _mm512_add_epi8(left, _mm512_set1_epi8(16));
    let embed = _mm512_set1_epi64(matrices.embed);
    let extract = _mm512_set1_epi64(matrices.extract);
    for (src, dst) in input.chunks_exact(64).zip(output.chunks_exact_mut(64)) {
        // SAFETY: Both slices span one complete vector.
        unsafe {
            let src = _mm512_loadu_si512(src.as_ptr().cast());
            let a = expand_nibbles(src, left);
            let b = expand_nibbles(src, right);
            let a_embedded = _mm512_gf2p8affine_epi64_epi8::<0>(a, embed);
            let b_embedded = _mm512_gf2p8affine_epi64_epi8::<0>(b, embed);
            let constant = _mm512_gf2p8affine_epi64_epi8::<0>(
                _mm512_gf2p8mul_epi8(a_embedded, b_embedded),
                extract,
            );
            let linear = _mm512_slli_epi16::<4>(_mm512_xor_si512(a, b));
            _mm512_storeu_si512(dst.as_mut_ptr().cast(), _mm512_xor_si512(constant, linear));
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
unsafe fn fill_short<const WIDTH: usize>(input: &[u8], output: &mut [u8], matrices: &Matrices) {
    let child_bytes = COLUMNS * WIDTH / 8;
    let embed = _mm512_set1_epi64(matrices.embed);
    let extract = _mm512_set1_epi64(matrices.extract);
    let spread = byte_indices(|byte| byte / 2);
    let interleave = byte_indices(|byte| byte / 2 + 64 * (byte & 1));
    let nibble = _mm512_set1_epi8(15);
    let embed = |v| _mm512_gf2p8affine_epi64_epi8::<0>(v, embed);
    let extract = |v| _mm512_gf2p8affine_epi64_epi8::<0>(v, extract);
    let product = _mm512_gf2p8mul_epi8;
    for (src, out) in input
        .chunks_exact(2 * child_bytes)
        .zip(output.chunks_exact_mut(2 * child_bytes))
    {
        let (left, right) = src.split_at(child_bytes);
        if WIDTH == 4 {
            // SAFETY: A child holds 16 bytes and the parent holds 32 bytes.
            unsafe {
                let decode = |bytes: &[u8]| {
                    expand_nibbles(
                        _mm512_castsi128_si512(_mm_loadu_si128(bytes.as_ptr().cast())),
                        spread,
                    )
                };
                let (a, b) = (decode(left), decode(right));
                let constant = extract(product(embed(a), embed(b)));
                let linear = _mm512_slli_epi16::<4>(_mm512_xor_si512(a, b));
                let packed = _mm512_xor_si512(constant, linear);
                _mm256_storeu_si256(out.as_mut_ptr().cast(), _mm512_castsi512_si256(packed));
            }
        } else {
            // SAFETY: A child holds 32 bytes and the parent holds 64 bytes.
            unsafe {
                let load = |bytes: &[u8]| {
                    _mm512_castsi256_si512(_mm256_loadu_si256(bytes.as_ptr().cast()))
                };
                let (a, b) = (load(left), load(right));
                let split = |v| {
                    [
                        _mm512_and_si512(v, nibble),
                        _mm512_and_si512(_mm512_srli_epi16::<4>(v), nibble),
                    ]
                };
                let ([a0, a1], [b0, b1]) = (split(a), split(b));
                let [a0e, a1e, b0e, b1e] = [a0, a1, b0, b1].map(embed);
                let low = product(a0e, b0e);
                let high = product(a1e, b1e);
                let mixed = product(_mm512_xor_si512(a0e, a1e), _mm512_xor_si512(b0e, b1e));
                let cross = extract(_mm512_ternarylogic_epi64::<0x96>(low, high, mixed));
                let low = _mm512_xor_si512(extract(low), _mm512_slli_epi16::<4>(cross));
                let high = _mm512_ternarylogic_epi64::<0x96>(extract(high), a0, b0);
                let high = _mm512_xor_si512(high, _mm512_slli_epi16::<4>(_mm512_xor_si512(a1, b1)));
                _mm512_storeu_si512(
                    out.as_mut_ptr().cast(),
                    _mm512_permutex2var_epi8(low, interleave, high),
                );
            }
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni,vpclmulqdq")]
unsafe fn fill_wide<const WIDTH: usize, const BITS: usize>(
    input: &[u8],
    output: &mut [u8],
    matrix: i64,
) {
    let columns = 128 / BITS;
    let child_bytes = columns * WIDTH / 8;
    let group_bytes = WIDTH.min(32);
    let expand = byte_indices(|byte| match WIDTH {
        8 => byte / 8,
        16 => 2 * (byte / 8) + (byte % 4) / 2,
        _ => byte / 2,
    });
    let matrix = _mm512_set1_epi64(matrix);
    let reduce = |v| _mm512_gf2p8affine_epi64_epi8::<0>(v, matrix);
    let with_monic = |product, monic| {
        if BITS == 2 {
            reduce(_mm512_xor_si512(product, monic))
        } else {
            _mm512_xor_si512(reduce(product), monic)
        }
    };
    let join = _mm512_setr_epi64(0, 8, 1, 9, 2, 10, 3, 11);
    let join = |a, b| {
        _mm512_permutex2var_epi64(
            _mm512_castsi256_si512(compact_nibbles(a)),
            join,
            _mm512_castsi256_si512(compact_nibbles(b)),
        )
    };
    for (src, dst) in input
        .chunks_exact(2 * child_bytes)
        .zip(output.chunks_exact_mut(2 * child_bytes))
    {
        let (left, right) = src.split_at(child_bytes);
        for ((a, b), out) in left
            .chunks_exact(group_bytes)
            .zip(right.chunks_exact(group_bytes))
            .zip(dst.chunks_exact_mut(2 * group_bytes))
        {
            // SAFETY: Inputs and outputs are complete fixed-size groups.
            unsafe {
                let decode = |bytes: &[u8]| {
                    let input = match WIDTH {
                        8 => _mm512_castsi128_si512(_mm_loadl_epi64(bytes.as_ptr().cast())),
                        16 => _mm512_castsi128_si512(_mm_loadu_si128(bytes.as_ptr().cast())),
                        _ => _mm512_castsi256_si512(_mm256_loadu_si256(bytes.as_ptr().cast())),
                    };
                    let value = expand_nibbles(input, expand);
                    if BITS == 2 {
                        // The two K2 digits in this nibble move to disjoint
                        // four-bit lanes, so their products do not overlap.
                        let lo = _mm512_and_si512(value, _mm512_set1_epi8(3));
                        let hi =
                            _mm512_and_si512(_mm512_slli_epi16::<2>(value), _mm512_set1_epi8(0x30));
                        _mm512_or_si512(lo, hi)
                    } else {
                        value
                    }
                };
                let (a, b) = (decode(a), decode(b));
                let sum = _mm512_xor_si512(a, b);
                if WIDTH <= 16 {
                    // Low bytes hold the widened child coefficients. The
                    // repeated copy immediately above them is the monic term.
                    let (low, next): (u64, u64) = if WIDTH == 8 {
                        (0x0000_ffff, 0xffff_0000)
                    } else {
                        (0xffff_ffff, 0xffff_ffff_0000_0000u64)
                    };
                    let low = _mm512_set1_epi64(low as i64);
                    let monic = _mm512_and_si512(_mm512_set1_epi64(next as i64), sum);
                    let (a, b) = (_mm512_and_si512(a, low), _mm512_and_si512(b, low));
                    let even = _mm512_clmulepi64_epi128::<0x00>(a, b);
                    let odd = _mm512_clmulepi64_epi128::<0x11>(a, b);
                    let packed =
                        compact_nibbles(with_monic(_mm512_unpacklo_epi64(even, odd), monic));
                    if WIDTH == 8 {
                        // Take the live low 16 bits of every 32-bit slot.
                        let tight = _mm512_cvtepi32_epi16(_mm512_castsi256_si512(packed));
                        _mm_storeu_si128(out.as_mut_ptr().cast(), _mm256_castsi256_si128(tight));
                    } else {
                        _mm256_storeu_si256(out.as_mut_ptr().cast(), packed);
                    }
                } else {
                    let low = _mm512_clmulepi64_epi128::<0x00>(a, b);
                    let high = _mm512_clmulepi64_epi128::<0x11>(a, b);
                    let result = if WIDTH == 32 {
                        join(
                            with_monic(low, _mm512_bslli_epi128::<8>(sum)),
                            with_monic(high, _mm512_maskz_mov_epi64(0xaa, sum)),
                        )
                    } else {
                        let mixed_a = _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a));
                        let mixed_b = _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b));
                        let cross = _mm512_ternarylogic_epi64::<0x96>(
                            _mm512_clmulepi64_epi128::<0x00>(mixed_a, mixed_b),
                            low,
                            high,
                        );
                        let low = reduce(_mm512_xor_si512(low, _mm512_bslli_epi128::<8>(cross)));
                        let high = _mm512_xor_si512(high, _mm512_bsrli_epi128::<8>(cross));
                        join(low, with_monic(high, sum))
                    };
                    _mm512_storeu_si512(out.as_mut_ptr().cast(), result);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_field::test_rng::Rng;

    #[test]
    fn tiled_k2_parent_layers_match_the_separate_layers() {
        const COLUMNS: usize = 64;
        let field = FastField::for_width(2).unwrap();
        let mut rng = Rng::new(0x4b32_7469_6c65);
        for count in [4096, 16384, 20480, 65536] {
            let values: Vec<_> = (0..count).map(|_| rng.next_u64() & 3).collect();
            let leaves = Polys::generate(count, 1, 2, |node, coefficient| {
                coefficient[0] = u128::from(values[node]);
            });
            let expected = prepare_layers_k2(&leaves);
            let mut separate = leaves;
            for layer in expected {
                let next = super::super::prepare(&separate, COLUMNS, separate.count / 2, field);
                assert_eq!(next.count, layer.count);
                assert_eq!(next.degree, layer.degree);
                assert_eq!(next.stride, layer.stride);
                assert_eq!(
                    next.bytes, layer.bytes,
                    "count={count}, degree={}",
                    layer.degree
                );
                separate = next;
            }
        }
    }

    #[test]
    fn tiled_k4_parent_layers_match_the_separate_layers() {
        let field = FastField::for_width(4).unwrap();
        let mut rng = Rng::new(0x4b34_7469_6c65);
        for count in [1024, 8192, 9216, 32768] {
            let values: Vec<_> = (0..count).map(|_| rng.next_u64() & 15).collect();
            let leaves = Polys::generate(count, 1, 4, |node, coefficient| {
                coefficient[0] = u128::from(values[node]);
            });
            let expected = prepare_layers(&leaves);
            let mut separate = leaves;
            for layer in expected {
                let next = super::super::prepare(&separate, COLUMNS, separate.count / 2, field);
                assert_eq!(next.count, layer.count);
                assert_eq!(next.degree, layer.degree);
                assert_eq!(next.stride, layer.stride);
                assert_eq!(
                    next.bytes, layer.bytes,
                    "count={count}, degree={}",
                    layer.degree
                );
                separate = next;
            }
        }
    }

    fn compare<const WIDTH: usize, const BITS: usize>() {
        let field = FastField::for_width(BITS).unwrap();
        let degree = WIDTH / BITS;
        let columns = 128 / BITS;
        let count = (1 << 16) / degree;
        let mut rng = Rng::new(0x4b34_7061_7265_6e74);
        let values: Vec<_> = (0..count).map(|_| u128::from(rng.next_u64())).collect();
        let child = |node, i| (values[node] >> (BITS * i)) & field.base.mask();
        let input = Polys::generate(count, degree, BITS, |node, coefficients| {
            for (i, coefficient) in coefficients.iter_mut().enumerate() {
                *coefficient = child(node, i);
            }
        });
        let expected = Polys::generate(count / 2, 2 * degree, BITS, |node, coefficients| {
            let left = 2 * (node / columns) * columns + node % columns;
            let right = left + columns;
            coefficients.fill(0);
            for i in 0..degree {
                coefficients[degree + i] = child(left, i) ^ child(right, i);
            }
            for i in 0..degree {
                for j in 0..degree {
                    coefficients[i + j] ^= field.base.multiply(child(left, i), child(right, j));
                }
            }
        });
        let mut output = vec![u8::MAX; input.bytes.len()];
        for (src, dst) in input
            .bytes
            .chunks(16 * 1024)
            .zip(output.chunks_mut(16 * 1024))
        {
            if BITS == 2 {
                fill_k2::<WIDTH>(src, dst);
            } else {
                fill::<WIDTH>(src, dst);
            }
        }
        assert_eq!(output, expected.bytes, "bits={BITS}, degree={degree}");
    }

    #[test]
    fn native_k4_parent_rows_match_schoolbook_at_all_degrees() {
        compare::<4, 4>();
        compare::<8, 4>();
        compare::<16, 4>();
        compare::<32, 4>();
        compare::<64, 4>();
    }

    #[test]
    fn native_k2_parent_rows_match_schoolbook_at_all_native_degrees() {
        compare::<8, 2>();
        compare::<16, 2>();
        compare::<32, 2>();
        compare::<64, 2>();
    }
}
