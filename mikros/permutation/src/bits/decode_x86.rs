//! Decode 64 rows at once with a register-wide bit transpose.

use super::PackedBits;
#[cfg(any(not(target_feature = "gfni"), test))]
use flock_core::zerocheck::univariate_skip_optimized::bit_transpose_64bytes;
use rayon::prelude::*;
use std::arch::x86_64::*;

const GROUPS: usize = 64;

pub(super) fn decode<const STRIDE: usize>(bits: &PackedBits, dest: &mut [u8]) {
    dest.par_chunks_mut(8 * GROUPS * STRIDE)
        .enumerate()
        .with_min_len(4)
        .for_each(|(tile, dest)| decode_aligned_tile::<STRIDE>(bits, tile * GROUPS, dest));
}

#[cfg(all(target_feature = "gfni", target_feature = "vpclmulqdq"))]
pub(crate) fn decode_k16_tile(bits: &PackedBits, first_row: usize, dest: &mut [u8]) {
    debug_assert!(bits.width() <= 16 && bits.rows().is_multiple_of(64));
    debug_assert!(first_row.is_multiple_of(64) && dest.len().is_multiple_of(128));
    debug_assert!(first_row + dest.len() / 2 <= bits.rows());
    for (tile, dest) in dest.chunks_mut(16 * GROUPS).enumerate() {
        decode_aligned_tile::<2>(bits, first_row / 8 + tile * GROUPS, dest);
    }
}

fn decode_aligned_tile<const STRIDE: usize>(
    bits: &PackedBits,
    first_group: usize,
    dest: &mut [u8],
) {
    let column_bytes = bits.rows() / 8;
    let groups = dest.len() / (8 * STRIDE);
    let mut planes = [[[0u8; GROUPS]; 8]; STRIDE];
    for (column, plane) in planes.iter_mut().flatten().take(bits.width()).enumerate() {
        let offset = column * column_bytes + first_group;
        plane[..groups].copy_from_slice(&bits.bytes()[offset..offset + groups]);
    }
    // SAFETY: The module requires AVX-512F/BW/VBMI, and the slice
    // contains only complete 64-row blocks.
    unsafe { decode_tile(&planes, dest) }
}

const fn interleave_indices(bytes_per_lane: usize, upper: bool) -> [u8; 64] {
    let mut indices = [0; 64];
    let mut byte = 0;
    while byte < indices.len() {
        let row = byte / (2 * bytes_per_lane) + if upper { 32 / bytes_per_lane } else { 0 };
        let component = byte % (2 * bytes_per_lane);
        let source = component / bytes_per_lane;
        indices[byte] = (source * 64 + row * bytes_per_lane + component % bytes_per_lane) as u8;
        byte += 1;
    }
    indices
}

const INTERLEAVE: [[[u8; 64]; 2]; 3] = [
    [interleave_indices(1, false), interleave_indices(1, true)],
    [interleave_indices(2, false), interleave_indices(2, true)],
    [interleave_indices(4, false), interleave_indices(4, true)],
];

#[cfg(target_feature = "gfni")]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
fn transpose(input: &[[u8; 8]; 8]) -> __m512i {
    // SAFETY: the input is one complete register.
    transpose_register(unsafe { _mm512_loadu_si512(input.as_ptr().cast()) })
}

#[cfg(target_feature = "gfni")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
fn transpose_register(input: __m512i) -> __m512i {
    const fn gather_indices() -> [u8; 64] {
        let mut indices = [0; 64];
        let mut i = 0;
        while i < 64 {
            // The affine instruction reads matrix bytes in reverse bit order.
            indices[i] = ((7 - i % 8) * 8 + i / 8) as u8;
            i += 1;
        }
        indices
    }
    const GATHER: [u8; 64] = gather_indices();
    // SAFETY: The constant contains one full register.
    let indices = unsafe { _mm512_loadu_si512(GATHER.as_ptr().cast()) };
    let matrix = _mm512_permutexvar_epi8(indices, input);
    let one_hot = _mm512_set1_epi64(0x8040_2010_0804_0201u64 as i64);
    _mm512_gf2p8affine_epi64_epi8::<0>(one_hot, matrix)
}

#[cfg(target_feature = "gfni")]
pub(super) fn decode_subbyte<const WIDTH: usize, const PLANES: usize>(
    bits: &PackedBits,
    dest: &mut [u8],
) {
    let stride = bits.rows() / 8;
    let planes: [&[u8]; PLANES] =
        std::array::from_fn(|column| &bits.bytes()[column * stride..(column + 1) * stride]);
    // Each tile reads consecutive bytes from the same source planes.
    let tile_bytes = GROUPS * WIDTH;
    dest.par_chunks_mut(tile_bytes)
        .enumerate()
        .with_min_len(4)
        .for_each(|(tile, dest)| {
            let first = tile * GROUPS;
            debug_assert!(dest.len().is_multiple_of(8 * WIDTH));
            for (block, dest) in dest.chunks_exact_mut(8 * WIDTH).enumerate() {
                let offset = first + block * 8;
                // SAFETY: Each valid plane has eight bytes at this offset.
                // The caller supplies complete 64-row blocks, and this
                // module is compiled with all the native instructions.
                unsafe { decode_subbyte_block::<WIDTH, PLANES>(&planes, offset, dest) };
            }
        });
}

#[cfg(target_feature = "gfni")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
unsafe fn decode_subbyte_block<const WIDTH: usize, const PLANES: usize>(
    planes: &[&[u8]; PLANES],
    offset: usize,
    dest: &mut [u8],
) {
    let plane = |column: usize| {
        planes.get(column).map_or(0, |data| {
            i64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
        })
    };
    let packed = _mm512_setr_epi64(plane(0), plane(1), plane(2), plane(3), 0, 0, 0, 0);
    let rows = transpose_register(packed);
    // The transposed rows each occupy one byte. Merge adjacent rows
    // with weighted additions, then narrow to the packed byte layout.
    // Products fit in the selected lanes without saturation or carries.
    if WIDTH == 4 {
        let nibbles = _mm512_maddubs_epi16(rows, _mm512_set1_epi16(0x1001));
        // SAFETY: 64 four-bit rows occupy 32 output bytes.
        unsafe { _mm256_storeu_si256(dest.as_mut_ptr().cast(), _mm512_cvtepi16_epi8(nibbles)) };
    } else {
        let pairs = _mm512_maddubs_epi16(rows, _mm512_set1_epi16(0x0401));
        let quartets = _mm512_madd_epi16(pairs, _mm512_set1_epi32(0x0010_0001));
        // SAFETY: 64 two-bit rows occupy 16 output bytes.
        unsafe { _mm_storeu_si128(dest.as_mut_ptr().cast(), _mm512_cvtepi32_epi8(quartets)) };
    }
}

#[cfg(not(target_feature = "gfni"))]
#[target_feature(enable = "avx512f,avx512bw")]
fn transpose(input: &[[u8; 8]; 8]) -> __m512i {
    let mut output = [0u8; 64];
    bit_transpose_64bytes(input.as_flattened().try_into().unwrap(), &mut output);
    // SAFETY: The transpose initializes a complete register.
    unsafe { _mm512_loadu_si512(output.as_ptr().cast()) }
}

#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
unsafe fn decode_tile<const STRIDE: usize>(planes: &[[[u8; GROUPS]; 8]; STRIDE], dest: &mut [u8]) {
    // SAFETY: Each index table is one full SIMD register.
    let interleave = INTERLEAVE.each_ref().map(|pair| {
        pair.each_ref()
            .map(|idx| unsafe { _mm512_loadu_si512(idx.as_ptr().cast()) })
    });
    for (block, out) in dest.chunks_exact_mut(64 * STRIDE).enumerate() {
        let mut columns = planes.each_ref().map(|byte_planes| {
            let input: [[u8; 8]; 8] = std::array::from_fn(|bit| {
                byte_planes[bit][8 * block..8 * block + 8]
                    .try_into()
                    .unwrap()
            });
            // SAFETY: The calling function requires AVX-512F/BW/VBMI.
            // When the selected transpose also requires GFNI, the build enables it.
            unsafe { transpose(&input) }
        });
        // Combine adjacent byte streams, then adjacent two- and four-byte streams.
        for (stage, &[lo, hi]) in interleave.iter().take(STRIDE.ilog2() as usize).enumerate() {
            let width = 1 << stage;
            for group in columns.chunks_exact_mut(2 * width) {
                let mut result = [_mm512_setzero_si512(); 8];
                let (left, right) = group.split_at(width);
                for (i, (&left, &right)) in left.iter().zip(right).enumerate() {
                    result[2 * i] = _mm512_permutex2var_epi8(left, lo, right);
                    result[2 * i + 1] = _mm512_permutex2var_epi8(left, hi, right);
                }
                group.copy_from_slice(&result[..2 * width]);
            }
        }
        for (column, dst) in columns.into_iter().zip(out.chunks_exact_mut(64)) {
            // SAFETY: Each destination has exactly 64 writable bytes.
            unsafe { _mm512_storeu_si512(dst.as_mut_ptr().cast(), column) }
        }
    }
}

#[cfg(all(test, target_feature = "gfni"))]
mod tests {
    use super::*;

    #[test]
    fn gfni_transpose_matches_shared_transpose_on_every_input_bit() {
        for bit in 0..512 {
            let mut input = [[0u8; 8]; 8];
            input.as_flattened_mut()[bit / 8] = 1 << (bit % 8);
            let mut expected = [0u8; 64];
            let mut actual = [0u8; 64];
            bit_transpose_64bytes(input.as_flattened().try_into().unwrap(), &mut expected);
            // SAFETY: The compiled test requires all features of the transpose
            // and the store has one complete output register.
            unsafe { _mm512_storeu_si512(actual.as_mut_ptr().cast(), transpose(&input)) };
            assert_eq!(actual, expected, "input bit {bit}");
        }
    }

    #[test]
    fn gfni_subbyte_rows_match_portable_for_partial_tiles() {
        fn check<const WIDTH: usize, const PLANES: usize>() {
            for n in [1024, 1088, 4160] {
                let bits = PackedBits::from_fn_parallel(n, PLANES, |i| {
                    let mix = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    u128::from(mix ^ (mix >> 25) ^ (mix >> 43)) & ((1 << PLANES) - 1)
                })
                .unwrap();
                let mut portable = vec![0; n * WIDTH / 8];
                let mut native = vec![0xff; portable.len()];
                super::super::decode_subbyte_groups::<WIDTH, PLANES>(&bits, &mut portable);
                decode_subbyte::<WIDTH, PLANES>(&bits, &mut native);
                assert_eq!(native, portable, "input bits={PLANES}, rows={n}");
            }
        }
        check::<2, 2>();
        check::<4, 3>();
        check::<4, 4>();
    }
}
