//! Batched native evaluation of an arbitrary binary-linear coefficient map.
//! Challenge-dependent matrices are built inside `project`; source bytes keep
//! their original physical order. No transformed witness is cached offline.

use flock_field::{F128, F256Unreduced};
use rayon::prelude::*;
use std::mem::MaybeUninit;

#[cfg(any(target_arch = "x86_64", test))]
use crate::bits::transpose8;
use crate::field::linear_tables;

#[cfg(target_arch = "aarch64")]
mod aarch64;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) mod packed_columns;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) mod k8;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) use aarch64::{
    contract_evaluated_k16_children, contract_evaluated_k32_children, mul_projected, multiply_extension_pairs,
    project_cached_k64_children, project_k16_quartics_with_parents, project_k32_coefficients_with_next,
    project_k32_monic_with_next, project_monic_parents, project_shifted_k64_parents,
};

#[cfg(target_arch = "x86_64")]
pub(super) use native::transpose_16x16_byte_lanes;

#[inline(always)]
fn project_row<const BYTES: usize>(
    row: &[u8; BYTES],
    tables: &[[F128; 256]; BYTES],
    constant: F128,
) -> F128 {
    let mut sum0 = constant;
    let mut sum1 = F128::ZERO;
    let mut sum2 = F128::ZERO;
    let mut sum3 = F128::ZERO;
    // Fixed-width rows avoid repacking coefficients into integer words, and
    // independent XOR accumulators allow table reads to overlap.
    for i in (0..BYTES).step_by(4) {
        sum0 += tables[i][row[i] as usize];
        sum1 += tables[i + 1][row[i + 1] as usize];
        sum2 += tables[i + 2][row[i + 2] as usize];
        sum3 += tables[i + 3][row[i + 3] as usize];
    }
    (sum0 + sum1) + (sum2 + sum3)
}

pub(super) fn project_portable<const BYTES: usize>(
    bytes: &[u8],
    basis: &[F128],
    constant: F128,
    a: &mut [MaybeUninit<F128>],
    b: &mut [MaybeUninit<F128>],
) {
    assert_eq!(basis.len(), BYTES * 8);
    let tables = linear_tables(basis);
    project_portable_with_tables::<BYTES>(bytes, &tables, constant, a, b);
}

pub(super) fn project_portable_with_tables<const BYTES: usize>(
    bytes: &[u8],
    tables: &[[F128; 256]],
    constant: F128,
    a: &mut [MaybeUninit<F128>],
    b: &mut [MaybeUninit<F128>],
) {
    let (rows, tail) = bytes.as_chunks::<BYTES>();
    let (pairs, last) = rows.as_chunks::<2>();
    assert!(tail.is_empty() && last.is_empty());
    assert_eq!(pairs.len(), a.len());
    assert_eq!(a.len(), b.len());
    let tables: &[[F128; 256]; BYTES] = tables.try_into().unwrap();
    a.par_iter_mut()
        .zip(b.par_iter_mut())
        .zip(pairs.par_iter())
        .with_min_len(1024)
        .for_each(|((a, b), [even, odd])| {
            a.write(project_row(even, tables, constant));
            b.write(project_row(odd, tables, constant));
        });
}

pub(super) fn project_dense_portable(
    bytes: &[u8],
    basis: &[F128],
    constant: F128,
    out: &mut [MaybeUninit<F128>],
) {
    let (rows, tail) = bytes.as_chunks::<16>();
    assert!(tail.is_empty());
    assert_eq!((rows.len(), basis.len()), (out.len(), 128));
    let tables = linear_tables(basis);
    let tables: &[[F128; 256]; 16] = tables.as_slice().try_into().unwrap();
    out.par_iter_mut()
        .zip(rows.par_iter())
        .with_min_len(1024)
        .for_each(|(out, row)| {
            out.write(project_row(row, tables, constant));
        });
}

// [output byte][input byte within a 16-byte block].
#[cfg(any(target_arch = "x86_64", test))]
type MatrixBlock = [[u64; 16]; 16];

#[cfg(any(target_arch = "x86_64", test))]
fn matrices(basis: &[F128]) -> Vec<MatrixBlock> {
    let mut maps = vec![[[0u64; 16]; 16]; basis.len() / 128];
    for (input, images) in basis.chunks_exact(8).enumerate() {
        let image_bytes: [[u8; 16]; 8] = std::array::from_fn(|bit| {
            let image = images[bit];
            (u128::from(image.lo) | (u128::from(image.hi) << 64)).to_le_bytes()
        });
        for (output, row) in maps[input / 16].iter_mut().enumerate() {
            let columns = u64::from_le_bytes(image_bytes.map(|image| image[output]));
            // GFNI output bit i uses matrix byte 7-i.
            row[input % 16] = transpose8(columns).swap_bytes();
        }
    }
    maps
}

/// One reusable linear map on already transposed 16-byte input coordinates.
#[cfg(target_arch = "x86_64")]
pub(super) struct PlaneProjection(MatrixBlock);

#[cfg(target_arch = "x86_64")]
impl PlaneProjection {
    pub(super) fn new(basis: &[F128; 128]) -> Self {
        Self(matrices(basis)[0])
    }

    /// # Safety
    /// The current CPU must support GFNI, AVX-512F and AVX-512BW.
    pub(super) unsafe fn project(&self, planes: &[[u8; 64]; 16]) -> [F128; 64] {
        // SAFETY: The caller ensures the instruction set is available.
        unsafe { native::project_planes(planes, &self.0) }
    }
}

pub(super) fn available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("gfni")
            && std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512bw")
    }
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::is_aarch64_feature_detected!("neon")
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

#[inline]
pub(super) fn zero_tile(bytes: &[u8]) -> bool {
    let (blocks, remainder) = bytes.as_chunks::<64>();
    blocks.iter().all(|block| *block == [0; 64]) && remainder.iter().all(|&byte| byte == 0)
}

fn skip_zero_tiles(rows: usize) -> bool {
    rows >= 1 << 16
}

/// Initialize all even/odd outputs when the shape and native CPU are supported.
/// Otherwise return false without writing any output. `basis` is ordered by
/// physical input bit: column, polynomial coefficient, then coefficient bit.
pub(super) fn project(
    bytes: &[u8],
    input_bytes: usize,
    basis: &[F128],
    constant: F128,
    a: &mut [MaybeUninit<F128>],
    b: &mut [MaybeUninit<F128>],
) -> bool {
    if !(16..=1024).contains(&input_bytes)
        || !input_bytes.is_multiple_of(16)
        || a.len() != b.len()
        || basis.len() != input_bytes * 8
        || a.len()
            .checked_mul(2)
            .and_then(|n| n.checked_mul(input_bytes))
            != Some(bytes.len())
        || !available()
    {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    let maps = matrices(basis);
    #[cfg(target_arch = "aarch64")]
    let maps = aarch64::Map::new(basis);
    let skip_zero = skip_zero_tiles(2 * a.len());
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    a.par_chunks_mut(1024)
        .zip(b.par_chunks_mut(1024))
        .enumerate()
        .for_each(|(block, (a, b))| {
            let first = 2 * block * 1024 * input_bytes;
            let input = &bytes[first..first + 2 * a.len() * input_bytes];
            if skip_zero && zero_tile(input) {
                a.fill(MaybeUninit::new(constant));
                b.fill(MaybeUninit::new(constant));
                return;
            }
            // SAFETY: available() checked all declared instructions. The input
            // slice covers exactly two rows per even/odd output pair, and each
            // chunk owns all its disjoint initialized output destinations.
            #[cfg(target_arch = "x86_64")]
            unsafe {
                native::chunk(input, input_bytes, basis, &maps, constant, a, b)
            };
            #[cfg(target_arch = "aarch64")]
            unsafe {
                maps.chunk::<false>(input, input_bytes, constant, a, b)
            };
        });
    true
}

/// Initialize one extension-field value per physical input row, retaining row
/// order. When requested, multiply consecutive pairs while each chunk is hot.
/// Unsupported shapes or CPUs return false without writing any output.
pub(super) fn project_dense(
    bytes: &[u8],
    input_bytes: usize,
    basis: &[F128],
    constant: F128,
    out: &mut [MaybeUninit<F128>],
    parents: Option<&mut [MaybeUninit<F128>]>,
) -> bool {
    project_dense_inner(bytes, input_bytes, basis, constant, out, parents, None)
}

/// Generate K64 degree-two coefficients in registers as each GFNI tile consumes them.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
pub(super) fn project_k64_parents(
    leaves: &[u8],
    basis: &[F128],
    constant: F128,
    out: &mut [MaybeUninit<F128>],
    parents: Option<&mut [MaybeUninit<F128>]>,
    reduction: (u64, u64),
) -> bool {
    if !out.len().is_multiple_of(64) {
        return false;
    }
    project_dense_inner(leaves, 16, basis, constant, out, parents, Some(reduction))
}

fn project_dense_inner(
    bytes: &[u8],
    input_bytes: usize,
    basis: &[F128],
    constant: F128,
    out: &mut [MaybeUninit<F128>],
    parents: Option<&mut [MaybeUninit<F128>]>,
    _reduction: Option<(u64, u64)>,
) -> bool {
    if !matches!(input_bytes, 16 | 32)
        || basis.len() != input_bytes * 8
        || out.len().checked_mul(input_bytes) != Some(bytes.len())
        || parents
            .as_ref()
            .is_some_and(|values| values.len().checked_mul(2) != Some(out.len()))
        || !available()
    {
        return false;
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        const CHUNK_ROWS: usize = 2048;
        #[cfg(target_arch = "x86_64")]
        let maps = matrices(basis);
        #[cfg(target_arch = "aarch64")]
        let maps = aarch64::Map::new(basis);
        let skip_zero = skip_zero_tiles(out.len());
        let constant_parent = MaybeUninit::new(constant.square());
        let project_chunk = |block: usize, out: &mut [MaybeUninit<F128>]| {
            let first = block * CHUNK_ROWS * input_bytes;
            let input = &bytes[first..first + out.len() * input_bytes];
            if skip_zero && zero_tile(input) {
                out.fill(MaybeUninit::new(constant));
                return true;
            }
            #[cfg(all(target_feature = "avx512f", target_feature = "vpclmulqdq"))]
            if let Some(reduction) = _reduction {
                // SAFETY: K64 dispatch checked the ISA and complete 64-row tiles.
                // Each 16-byte output is generated from two source words.
                unsafe { native::chunk_dense_k64(input, &maps, constant, out, reduction) };
                return false;
            }
            // SAFETY: available() checked the required ISA. Each input row
            // maps to one output slot, and all parallel output chunks are
            // disjoint. chunk_dense initializes its full output, including tails.
            #[cfg(target_arch = "x86_64")]
            unsafe {
                native::chunk_dense(input, input_bytes, basis, &maps, constant, out)
            };
            #[cfg(target_arch = "aarch64")]
            unsafe {
                maps.chunk::<true>(input, input_bytes, constant, out, &mut [])
            };
            false
        };
        if let Some(parents) = parents {
            out.par_chunks_mut(CHUNK_ROWS)
                .zip(parents.par_chunks_mut(CHUNK_ROWS / 2))
                .enumerate()
                .for_each(|(block, (out, parents))| {
                    if project_chunk(block, out) {
                        parents.fill(constant_parent);
                        return;
                    }
                    // SAFETY: project_chunk initialized every field element in
                    // this chunk. F128 and MaybeUninit<F128> have the same layout.
                    let children = unsafe {
                        std::slice::from_raw_parts(out.as_ptr().cast::<F128>(), out.len())
                    };
                    crate::kernels::multiply_pairs(children, 0, parents);
                });
        } else {
            out.par_chunks_mut(CHUNK_ROWS)
                .enumerate()
                .for_each(|(block, out)| {
                    project_chunk(block, out);
                });
        }
    }
    true
}

/// Project two 128-bit rows per index with independent GFNI maps. Compute
/// the caller's unreduced pair sum while each output tile is in cache.
/// Returns `None` on unsupported hardware or an invalid row shape.
pub fn project_bit_linear_pair(
    a: &[u8],
    b: &[u8],
    a_basis: &[F128; 128],
    b_basis: &[F128; 128],
    accumulate: impl Fn(&[F128], &[F128]) -> [F256Unreduced; 2] + Sync,
) -> Option<((Vec<F128>, Vec<F128>), [F128; 2])> {
    // This fused API still uses the x86 byte-plane GFNI implementation.
    // An available ARM row projector must not imply support for plane maps.
    if !cfg!(target_arch = "x86_64")
        || a.len() != b.len()
        || !a.len().is_multiple_of(16)
        || !available()
    {
        return None;
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (a_basis, b_basis, accumulate);
        None
    }
    #[cfg(target_arch = "x86_64")]
    {
        const TILE: usize = 1024;
        let rows = a.len() / 16;
        let mut a_out = Vec::with_capacity(rows);
        let mut b_out = Vec::with_capacity(rows);
        let a_maps = matrices(a_basis);
        let b_maps = matrices(b_basis);
        let zero = || [F256Unreduced::ZERO; 2];
        let sums = a_out.spare_capacity_mut()[..rows]
            .par_chunks_mut(TILE)
            .zip(b_out.spare_capacity_mut()[..rows].par_chunks_mut(TILE))
            .enumerate()
            .map(|(tile, (a_out, b_out))| {
                let first = tile * TILE * 16;
                let end = first + a_out.len() * 16;
                // SAFETY: ISA was checked before entering the jobs. Both
                // kernels initialize every element of these disjoint tiles.
                unsafe {
                    native::chunk_dense(&a[first..end], 16, a_basis, &a_maps, F128::ZERO, a_out);
                    native::chunk_dense(&b[first..end], 16, b_basis, &b_maps, F128::ZERO, b_out);
                    let a = std::slice::from_raw_parts(a_out.as_ptr().cast::<F128>(), a_out.len());
                    let b = std::slice::from_raw_parts(b_out.as_ptr().cast::<F128>(), b_out.len());
                    accumulate(a, b)
                }
            })
            .reduce(zero, |a, b| [a[0] ^ b[0], a[1] ^ b[1]]);
        // SAFETY: Rayon has joined all jobs and every output is initialized.
        unsafe {
            a_out.set_len(rows);
            b_out.set_len(rows);
        }
        Some(((a_out, b_out), sums.map(F256Unreduced::reduce)))
    }
}

/// Evaluate a binary-linear map of each 128-bit row. When supplied, apply
/// the tensor row weights inside the same tile as the projection.
/// Returns `None` when the native kernel cannot process the input.
pub fn project_bit_linear_dense(
    words: &[F128],
    basis: &[F128; 128],
    weights: Option<&[F128]>,
) -> Option<Vec<F128>> {
    const TILE_ROWS: usize = 1024;
    let rows = words.len();
    if rows < TILE_ROWS || weights.is_some_and(|weights| weights.len() != rows) || !available() {
        return None;
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = basis;
        None
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: On x86_64 F128 stores two little-endian u64s with no padding.
        let bytes = unsafe {
            std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), std::mem::size_of_val(words))
        };
        let maps = matrices(basis);
        let mut out = Vec::with_capacity(rows);
        out.spare_capacity_mut()[..rows]
            .par_chunks_mut(TILE_ROWS)
            .enumerate()
            .for_each(|(tile, out)| {
                let first = tile * TILE_ROWS;
                let end = first + out.len();
                // SAFETY: available() checked the GFNI kernel's ISA, and
                // each tile has exactly one complete input row per output.
                unsafe {
                    native::chunk_dense(
                        &bytes[16 * first..16 * end],
                        16,
                        basis,
                        &maps,
                        F128::ZERO,
                        out,
                    );
                }
                if let Some(weights) = weights {
                    // SAFETY: The dense kernel initialized every destination.
                    let values = unsafe {
                        std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<F128>(), out.len())
                    };
                    scale_rows(values, &weights[first..end]);
                }
            });
        // SAFETY: Rayon has joined all jobs and all rows are initialized.
        unsafe { out.set_len(rows) };
        Some(out)
    }
}

#[cfg(target_arch = "x86_64")]
fn scale_rows(values: &mut [F128], weights: &[F128]) {
    #[cfg(all(target_feature = "avx512f", target_feature = "vpclmulqdq"))]
    {
        use flock_field::gf2_128::x86_64::{f128x4_loadu, ghash_mul_x4};
        use std::arch::x86_64::_mm512_storeu_si512;

        let (values, tail) = values.as_chunks_mut::<4>();
        let (weights, tail_weights) = weights.as_chunks::<4>();
        for (values, weights) in values.iter_mut().zip(weights) {
            // SAFETY: The build enables AVX-512/VPCLMUL and the arrays hold
            // four initialized F128 elements each.
            unsafe {
                let product = ghash_mul_x4(
                    f128x4_loadu(values.as_ptr()),
                    f128x4_loadu(weights.as_ptr()),
                );
                _mm512_storeu_si512(values.as_mut_ptr().cast(), product);
            }
        }
        for (value, &weight) in tail.iter_mut().zip(tail_weights) {
            *value *= weight;
        }
    }
    #[cfg(not(all(target_feature = "avx512f", target_feature = "vpclmulqdq")))]
    for (value, &weight) in values.iter_mut().zip(weights) {
        *value *= weight;
    }
}

#[cfg(target_arch = "x86_64")]
mod native {
    use super::{F128, MatrixBlock, MaybeUninit};
    use std::arch::x86_64::{
        __m512i, _mm_loadu_si128, _mm512_castsi128_si512, _mm512_gf2p8affine_epi64_epi8,
        _mm512_inserti32x4, _mm512_loadu_si512, _mm512_permutex2var_epi64, _mm512_set_epi64,
        _mm512_set1_epi64, _mm512_setzero_si512, _mm512_shuffle_i32x4, _mm512_storeu_si512,
        _mm512_unpackhi_epi8, _mm512_unpackhi_epi16, _mm512_unpackhi_epi32, _mm512_unpackhi_epi64,
        _mm512_unpacklo_epi8, _mm512_unpacklo_epi16, _mm512_unpacklo_epi32, _mm512_unpacklo_epi64,
        _mm512_xor_si512,
    };

    /// Transpose the 16x16 byte matrix independently in each 128-bit lane.
    /// Applying this transpose twice recovers the exact original row ordering.
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw")]
    pub(in crate::packed) unsafe fn transpose_16x16_byte_lanes(
        mut rows: [__m512i; 16],
    ) -> [__m512i; 16] {
        let mut next = [_mm512_setzero_si512(); 16];
        for i in (0..16).step_by(2) {
            next[i] = _mm512_unpacklo_epi8(rows[i], rows[i + 1]);
            next[i + 1] = _mm512_unpackhi_epi8(rows[i], rows[i + 1]);
        }
        rows = next;
        for group in (0..16).step_by(4) {
            for i in 0..2 {
                next[group + 2 * i] = _mm512_unpacklo_epi16(rows[group + i], rows[group + 2 + i]);
                next[group + 2 * i + 1] =
                    _mm512_unpackhi_epi16(rows[group + i], rows[group + 2 + i]);
            }
        }
        rows = next;
        for group in (0..16).step_by(8) {
            for i in 0..4 {
                next[group + 2 * i] = _mm512_unpacklo_epi32(rows[group + i], rows[group + 4 + i]);
                next[group + 2 * i + 1] =
                    _mm512_unpackhi_epi32(rows[group + i], rows[group + 4 + i]);
            }
        }
        rows = next;
        for i in 0..8 {
            next[2 * i] = _mm512_unpacklo_epi64(rows[i], rows[8 + i]);
            next[2 * i + 1] = _mm512_unpackhi_epi64(rows[i], rows[8 + i]);
        }
        next
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    unsafe fn separate(lo: __m512i, hi: __m512i, odd: bool) -> __m512i {
        let indices = if odd {
            _mm512_set_epi64(15, 14, 11, 10, 7, 6, 3, 2)
        } else {
            _mm512_set_epi64(13, 12, 9, 8, 5, 4, 1, 0)
        };
        _mm512_permutex2var_epi64(lo, indices, hi)
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn add_plane_map(planes: &[__m512i; 16], map: &MatrixBlock, converted: &mut [__m512i; 16]) {
        // Four independent result registers keep the 16 source planes
        // live without requiring 16 simultaneous result accumulators.
        for group in (0..16).step_by(4) {
            let mut r0 = converted[group];
            let mut r1 = converted[group + 1];
            let mut r2 = converted[group + 2];
            let mut r3 = converted[group + 3];
            for input in 0..16 {
                let value = planes[input];
                r0 = _mm512_xor_si512(
                    r0,
                    _mm512_gf2p8affine_epi64_epi8::<0>(
                        value,
                        _mm512_set1_epi64(map[group][input] as i64),
                    ),
                );
                r1 = _mm512_xor_si512(
                    r1,
                    _mm512_gf2p8affine_epi64_epi8::<0>(
                        value,
                        _mm512_set1_epi64(map[group + 1][input] as i64),
                    ),
                );
                r2 = _mm512_xor_si512(
                    r2,
                    _mm512_gf2p8affine_epi64_epi8::<0>(
                        value,
                        _mm512_set1_epi64(map[group + 2][input] as i64),
                    ),
                );
                r3 = _mm512_xor_si512(
                    r3,
                    _mm512_gf2p8affine_epi64_epi8::<0>(
                        value,
                        _mm512_set1_epi64(map[group + 3][input] as i64),
                    ),
                );
            }
            converted[group] = r0;
            converted[group + 1] = r1;
            converted[group + 2] = r2;
            converted[group + 3] = r3;
        }
    }

    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    pub(super) fn project_planes(planes: &[[u8; 64]; 16], map: &MatrixBlock) -> [F128; 64] {
        let planes = planes.each_ref().map(|plane| {
            // SAFETY: A plane has 64 fully initialized bytes.
            unsafe { _mm512_loadu_si512(plane.as_ptr().cast()) }
        });
        let mut converted = [_mm512_setzero_si512(); 16];
        add_plane_map(&planes, map, &mut converted);
        // SAFETY: The 16 vectors form a complete 64-row tile. After this
        // transpose, lanes in vector i are rows i, i+16, i+32 and i+48.
        let rows = unsafe { transpose_16x16_byte_lanes(converted) };
        let mut out = [F128::ZERO; 64];
        for group in 0..4 {
            let [a, b, c, d] = rows.as_chunks::<4>().0[group];
            let even_ab = _mm512_shuffle_i32x4::<0x88>(a, b);
            let odd_ab = _mm512_shuffle_i32x4::<0xdd>(a, b);
            let even_cd = _mm512_shuffle_i32x4::<0x88>(c, d);
            let odd_cd = _mm512_shuffle_i32x4::<0xdd>(c, d);
            let sorted = [
                _mm512_shuffle_i32x4::<0x88>(even_ab, even_cd),
                _mm512_shuffle_i32x4::<0x88>(odd_ab, odd_cd),
                _mm512_shuffle_i32x4::<0xdd>(even_ab, even_cd),
                _mm512_shuffle_i32x4::<0xdd>(odd_ab, odd_cd),
            ];
            for (lane, values) in sorted.into_iter().enumerate() {
                // SAFETY: Four outputs fit starting at 16*lane + 4*group.
                unsafe {
                    _mm512_storeu_si512(out.as_mut_ptr().add(16 * lane + 4 * group).cast(), values)
                };
            }
        }
        out
    }

    /// Map a complete 64-row tile. DENSE stores all rows in physical order;
    /// otherwise a and b receive the 32 even and 32 odd rows, respectively.
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    unsafe fn tile<const DENSE: bool, const K64_PARENTS: bool>(
        bytes: *const u8,
        input_bytes: usize,
        maps: &[MatrixBlock],
        constant: F128,
        a: *mut MaybeUninit<F128>,
        b: *mut MaybeUninit<F128>,
        _reduction: (u64, u64),
    ) {
        // SAFETY: caller supplies 64 complete rows of input_bytes bytes. DENSE requires
        // 64 writable outputs in a and never uses b; otherwise each pointer
        // has 32 writable slots. The input loads stay inside those rows, and stores
        // initialize exactly 1024 output bytes in total. No prior output is read.
        unsafe {
            let mut converted = [_mm512_setzero_si512(); 16];
            #[cfg(all(target_feature = "avx512f", target_feature = "vpclmulqdq"))]
            let (modulus, reciprocal) = (
                _mm512_set1_epi64(_reduction.0 as i64),
                _mm512_set1_epi64(_reduction.1 as i64),
            );
            for (block, map) in maps.iter().enumerate() {
                let rows: [__m512i; 16] = std::array::from_fn(|i| {
                    if input_bytes == 16 {
                        let rows = _mm512_loadu_si512(bytes.add(64 * i).cast());
                        #[cfg(all(target_feature = "avx512f", target_feature = "vpclmulqdq"))]
                        if K64_PARENTS {
                            return super::super::small_samples::parents64::multiply_register(
                                rows, modulus, reciprocal,
                            );
                        }
                        rows
                    } else if input_bytes == 32 {
                        // Two loads contain the two halves of four 32-byte
                        // rows. Separate equal halves into four 128-bit lanes.
                        let lo = _mm512_loadu_si512(bytes.add(128 * i).cast());
                        let hi = _mm512_loadu_si512(bytes.add(128 * i + 64).cast());
                        separate(lo, hi, block == 1)
                    } else {
                        // Keep a lane per row as the stride grows, loading
                        // just the current 16-byte block from each row.
                        let first = bytes.add(4 * i * input_bytes + 16 * block);
                        let load = |row| _mm_loadu_si128(first.add(row * input_bytes).cast());
                        let lanes = _mm512_castsi128_si512(load(0));
                        let lanes = _mm512_inserti32x4::<1>(lanes, load(1));
                        let lanes = _mm512_inserti32x4::<2>(lanes, load(2));
                        _mm512_inserti32x4::<3>(lanes, load(3))
                    }
                });
                add_plane_map(&transpose_16x16_byte_lanes(rows), map, &mut converted);
            }
            let rows = transpose_16x16_byte_lanes(converted);
            let shift = _mm512_set_epi64(
                constant.hi as i64,
                constant.lo as i64,
                constant.hi as i64,
                constant.lo as i64,
                constant.hi as i64,
                constant.lo as i64,
                constant.hi as i64,
                constant.lo as i64,
            );
            if DENSE {
                for i in 0..16 {
                    _mm512_storeu_si512(a.add(4 * i).cast(), _mm512_xor_si512(rows[i], shift));
                }
            } else {
                for i in 0..8 {
                    let lo = _mm512_xor_si512(rows[2 * i], shift);
                    let hi = _mm512_xor_si512(rows[2 * i + 1], shift);
                    _mm512_storeu_si512(a.add(4 * i).cast(), separate(lo, hi, false));
                    _mm512_storeu_si512(b.add(4 * i).cast(), separate(lo, hi, true));
                }
            }
        }
    }

    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    pub(super) unsafe fn chunk(
        bytes: &[u8],
        input_bytes: usize,
        basis: &[F128],
        maps: &[MatrixBlock],
        constant: F128,
        a: &mut [MaybeUninit<F128>],
        b: &mut [MaybeUninit<F128>],
    ) {
        let full = a.len() / 32 * 32;
        for pair in (0..full).step_by(32) {
            // SAFETY: one tile consumes 32 pairs within the complete prefixes.
            unsafe {
                tile::<false, false>(
                    bytes.as_ptr().add(2 * pair * input_bytes),
                    input_bytes,
                    maps,
                    constant,
                    a.as_mut_ptr().add(pair),
                    b.as_mut_ptr().add(pair),
                    (0, 0),
                )
            };
        }
        // At most 62 input rows remain. This direct bitwise map is also valid
        // for all-zero matrices and constants and reads no uninitialized tail.
        for pair in full..a.len() {
            for (odd, destination) in [(0, &mut a[pair]), (1, &mut b[pair])] {
                let row =
                    &bytes[(2 * pair + odd) * input_bytes..(2 * pair + odd + 1) * input_bytes];
                let mut value = constant;
                for (byte, &raw) in row.iter().enumerate() {
                    let mut selected = raw;
                    while selected != 0 {
                        let bit = selected.trailing_zeros() as usize;
                        value += basis[byte * 8 + bit];
                        selected &= selected - 1;
                    }
                }
                destination.write(value);
            }
        }
    }

    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    pub(super) unsafe fn chunk_dense(
        bytes: &[u8],
        input_bytes: usize,
        basis: &[F128],
        maps: &[MatrixBlock],
        constant: F128,
        out: &mut [MaybeUninit<F128>],
    ) {
        let full = out.len() / 64 * 64;
        for row in (0..full).step_by(64) {
            // SAFETY: this tile reads 64 complete rows and writes their 64
            // exclusive output slots. The DENSE instantiation never uses b.
            unsafe {
                tile::<true, false>(
                    bytes.as_ptr().add(row * input_bytes),
                    input_bytes,
                    maps,
                    constant,
                    out.as_mut_ptr().add(row),
                    std::ptr::null_mut(),
                    (0, 0),
                )
            };
        }
        // At most 63 rows remain. A direct bitwise map avoids padding and
        // also covers all-zero maps, all-one inputs and arbitrary constants.
        for (row, destination) in out.iter_mut().enumerate().skip(full) {
            let input = &bytes[row * input_bytes..(row + 1) * input_bytes];
            let mut value = constant;
            for (byte, &raw) in input.iter().enumerate() {
                let mut selected = raw;
                while selected != 0 {
                    let bit = selected.trailing_zeros() as usize;
                    value += basis[byte * 8 + bit];
                    selected &= selected - 1;
                }
            }
            destination.write(value);
        }
    }

    #[cfg(all(target_feature = "avx512f", target_feature = "vpclmulqdq"))]
    #[target_feature(enable = "gfni,avx512f,avx512bw,vpclmulqdq")]
    pub(super) unsafe fn chunk_dense_k64(
        bytes: &[u8],
        maps: &[MatrixBlock],
        constant: F128,
        out: &mut [MaybeUninit<F128>],
        reduction: (u64, u64),
    ) {
        for row in (0..out.len()).step_by(64) {
            // SAFETY: caller supplies complete 64-row tiles and one map.
            unsafe {
                tile::<true, true>(
                    bytes.as_ptr().add(row * 16),
                    16,
                    maps,
                    constant,
                    out.as_mut_ptr().add(row),
                    std::ptr::null_mut(),
                    reduction,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::linear_tables;

    fn basis(input_bytes: usize, salt: u64) -> Vec<F128> {
        (0..input_bytes * 8)
            .map(|i| {
                let mut x = (i as u64 + 17).wrapping_mul(0x9e3779b97f4a7c15) ^ salt;
                x ^= x >> 27;
                x = x.wrapping_mul(0x94d049bb133111eb);
                F128::new(x, x.rotate_left(19) ^ 0x8877665544332211)
            })
            .collect()
    }
    fn expected(bytes: &[u8], input_bytes: usize, basis: &[F128], constant: F128) -> Vec<F128> {
        let tables = linear_tables(basis);
        bytes
            .chunks_exact(input_bytes)
            .map(|row| {
                row.iter()
                    .zip(&tables)
                    .fold(constant, |v, (&x, t)| v + t[x as usize])
            })
            .collect()
    }

    fn check_portable<const BYTES: usize>() {
        let basis = basis(BYTES, 67);
        let constant = F128::new(11, 29);
        for rows in [0, 2, 128, 2050] {
            let mut bytes: Vec<_> = (0..rows * BYTES)
                .map(|i| {
                    let x = (i as u64 + 61).wrapping_mul(0xd6e8feb86659fd93);
                    (x ^ (x >> 35)) as u8
                })
                .collect();
            if rows > 0 {
                bytes[0..BYTES].fill(0);
                bytes[(rows - 1) * BYTES..].fill(255);
            }
            let oracle = expected(&bytes, BYTES, &basis, constant);
            let mut a = vec![MaybeUninit::new(F128::ZERO); rows / 2];
            let mut b = vec![MaybeUninit::new(F128::ZERO); rows / 2];
            project_portable::<BYTES>(&bytes, &basis, constant, &mut a, &mut b);
            // SAFETY: the initialized input buffers were fully overwritten.
            let a = unsafe { crate::kernels::initialized_f128(a) };
            let b = unsafe { crate::kernels::initialized_f128(b) };
            for i in 0..rows / 2 {
                assert_eq!([a[i], b[i]], [oracle[2 * i], oracle[2 * i + 1]]);
            }
            if BYTES == 16 {
                let mut values = vec![MaybeUninit::new(F128::ZERO); rows];
                project_dense_portable(&bytes, &basis, constant, &mut values);
                // SAFETY: all rows of the initialized buffer were overwritten.
                let values = unsafe { crate::kernels::initialized_f128(values) };
                assert_eq!(values, oracle);
            }
        }
    }

    #[test]
    fn packed_portable_projection_matches_reference_row_order() {
        check_portable::<16>();
        check_portable::<32>();
    }

    fn check(bytes: &[u8], input_bytes: usize, basis: &[F128], constant: F128) {
        let rows = bytes.len() / input_bytes;
        assert_eq!(rows % 2, 0);
        let pairs = rows / 2;
        let sentinel = F128::new(0x1234_abcd, 0x9876_5432);
        let mut a = vec![MaybeUninit::new(sentinel); pairs + 2];
        let mut b = vec![MaybeUninit::new(sentinel); pairs + 2];
        assert!(project(
            bytes,
            input_bytes,
            basis,
            constant,
            &mut a[1..pairs + 1],
            &mut b[1..pairs + 1]
        ));
        // SAFETY: guards were initialized on creation; successful projection
        // initializes all interior elements while retaining both sentinels.
        let actual_a = unsafe { crate::kernels::initialized_f128(a) };
        let actual_b = unsafe { crate::kernels::initialized_f128(b) };
        assert_eq!(
            (
                actual_a[0],
                actual_a[pairs + 1],
                actual_b[0],
                actual_b[pairs + 1]
            ),
            (sentinel, sentinel, sentinel, sentinel)
        );
        let oracle = expected(bytes, input_bytes, basis, constant);
        for i in 0..pairs {
            assert_eq!(actual_a[i + 1], oracle[2 * i]);
            assert_eq!(actual_b[i + 1], oracle[2 * i + 1]);
        }
    }

    fn check_dense(bytes: &[u8], input_bytes: usize, basis: &[F128], constant: F128) -> Vec<F128> {
        let rows = bytes.len() / input_bytes;
        let sentinel = F128::new(0x1234_abcd, 0x9876_5432);
        let mut guarded = vec![MaybeUninit::new(sentinel); rows + 2];
        let mut parents = rows
            .is_multiple_of(2)
            .then(|| vec![MaybeUninit::new(sentinel); rows / 2 + 2]);
        assert!(project_dense(
            bytes,
            input_bytes,
            basis,
            constant,
            &mut guarded[1..rows + 1],
            parents.as_mut().map(|values| &mut values[1..rows / 2 + 1]),
        ));
        // SAFETY: sentinels were initialized on creation, and successful
        // project_dense initialized every interior output slot.
        let guarded = unsafe { crate::kernels::initialized_f128(guarded) };
        assert_eq!(guarded[0], sentinel);
        assert_eq!(guarded[rows + 1], sentinel);
        let actual = &guarded[1..rows + 1];
        assert_eq!(actual, expected(bytes, input_bytes, basis, constant));
        if let Some(parents) = parents {
            // SAFETY: the projection initialized the parents and both guards
            // were initialized on creation.
            let parents = unsafe { crate::kernels::initialized_f128(parents) };
            assert_eq!(parents[0], sentinel);
            assert_eq!(parents[rows / 2 + 1], sentinel);
            for (&parent, pair) in parents[1..rows / 2 + 1].iter().zip(actual.chunks_exact(2)) {
                assert_eq!(parent, pair[0] * pair[1]);
            }
        }
        actual.to_vec()
    }

    #[test]
    fn packed_dense_native_all_basis_bits_preserve_physical_row_order() {
        if !available() {
            return;
        }
        for input_bytes in [16, 32] {
            let basis = basis(input_bytes, 53);
            let bits = input_bytes * 8;
            let mut bytes = vec![0; bits * input_bytes];
            for row in 0..bits {
                let bit = (row * 73 + 19) % bits;
                bytes[row * input_bytes + bit / 8] = 1 << (bit % 8);
            }
            for constant in [F128::ZERO, F128::ONE, F128::new(19, 37)] {
                let actual = check_dense(&bytes, input_bytes, &basis, constant);
                for row in 0..bits {
                    assert_eq!(actual[row], constant + basis[(row * 73 + 19) % bits]);
                }
            }
        }
    }

    #[test]
    fn packed_dense_native_random_zero_one_tails_and_parallel_boundaries() {
        if !available() {
            return;
        }
        for input_bytes in [16, 32] {
            for rows in [
                0usize, 1, 2, 7, 31, 32, 33, 63, 64, 65, 127, 128, 129, 2047, 2048, 2049, 2050,
                4097, 4098,
            ] {
                let bytes: Vec<_> = (0..rows * input_bytes)
                    .map(|i| {
                        let x = (i as u64 + 113).wrapping_mul(0xd6e8feb86659fd93);
                        (x ^ (x >> 37)) as u8
                    })
                    .collect();
                let general = basis(input_bytes, 71);
                for constant in [F128::ZERO, F128::ONE, F128::new(17, 23)] {
                    check_dense(&bytes, input_bytes, &general, constant);
                }
            }
            for raw in [0u8, 1, 255] {
                let bytes = vec![raw; 129 * input_bytes];
                for image in [F128::ZERO, F128::ONE] {
                    for constant in [F128::ZERO, F128::ONE] {
                        check_dense(&bytes, input_bytes, &vec![image; 8 * input_bytes], constant);
                    }
                }
            }
        }
    }

    #[test]
    fn packed_dense_degree_four_sf32_matches_legacy_polynomial_evaluation() {
        if !available() {
            return;
        }
        let field = crate::field::FastField::for_width(32).unwrap();
        for z in [F128::ZERO, F128::ONE, F128::new(0x2345_6789, 0xabcd_0123)] {
            let old = crate::field::PolynomialEvaluation::new(field.base, 128, z);
            let mut power = F128::ONE;
            let mut basis = Vec::with_capacity(128);
            for _ in 0..4 {
                basis.extend(field.base.basis().iter().map(|&b| b * power));
                power *= z;
            }
            for rows in [0usize, 1, 63, 64, 65, 2048, 2049] {
                let bytes: Vec<_> = (0..rows * 16)
                    .map(|i| {
                        let x = (i as u64 + 97).wrapping_mul(0x94d049bb133111eb);
                        (x ^ (x >> 29)) as u8
                    })
                    .collect();
                let actual = check_dense(&bytes, 16, &basis, power);
                let expected: Vec<_> = bytes
                    .chunks_exact(16)
                    .map(|row| old.evaluate(u128::from_le_bytes(row.try_into().unwrap())))
                    .collect();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn packed_dense_degree_two_sf64_matches_legacy_polynomial_evaluation() {
        if !available() {
            return;
        }
        let field = crate::field::FastField::for_width(64).unwrap();
        for threads in [1, 4] {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| {
                    for z in [F128::ZERO, F128::ONE, F128::new(0x2345_6789, 0xabcd_0123)] {
                        let old = crate::field::PolynomialEvaluation::new(field.base, 128, z);
                        // The K64 parent is c0 + c1 Z + Z^2, with the
                        // two coefficients physically stored as adjacent u64s.
                        let basis: Vec<_> = field
                            .base
                            .basis()
                            .iter()
                            .copied()
                            .chain(field.base.basis().iter().map(|&b| b * z))
                            .collect();
                        for rows in [0usize, 1, 63, 64, 65, 2047, 2048, 2049] {
                            for pattern in [0u8, 1, 2] {
                                let bytes: Vec<_> = (0..rows * 16)
                                    .map(|i| match pattern {
                                        0 => 0,
                                        1 => 255,
                                        _ => {
                                            let x =
                                                (i as u64 + 97).wrapping_mul(0x94d049bb133111eb);
                                            (x ^ (x >> 29)) as u8
                                        }
                                    })
                                    .collect();
                                let actual = check_dense(&bytes, 16, &basis, z * z);
                                for (value, row) in actual.iter().zip(bytes.chunks_exact(16)) {
                                    let word = u128::from_le_bytes(row.try_into().unwrap());
                                    let c0 = u64::from_le_bytes(row[..8].try_into().unwrap());
                                    let c1 = u64::from_le_bytes(row[8..].try_into().unwrap());
                                    let scalar = field.embed(c0 as u128)
                                        + field.embed(c1 as u128) * z
                                        + z * z;
                                    assert_eq!(
                                        *value, scalar,
                                        "threads={threads}, rows={rows}, pattern={pattern}"
                                    );
                                    assert_eq!(*value, old.evaluate(word));
                                }
                            }
                        }
                    }
                });
        }
    }

    #[test]
    fn packed_projection_two_columns_sf64_matches_scalar_leaf_contraction() {
        if !available() {
            return;
        }
        let field = crate::field::FastField::for_width(64).unwrap();
        let domain = super::super::domain::Domain::new(field);
        assert_eq!(domain.kappa, 2);
        for threads in [1, 4] {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| {
                    // x=0/1 select an individual column. These challenges are
                    // excluded by the protocol, but stress zero matrix halves.
                    for x in [F128::ZERO, F128::ONE, F128::new(19, 37)] {
                        let (rho, _) = domain.packing_and_vanishing(x);
                        assert_eq!(rho[0] + rho[1], F128::ONE);
                        let basis: Vec<_> = rho.iter().flat_map(|&weight| {
                            field.base.basis().iter().map(move |&b| b * weight)
                        }).collect();
                        for z in [F128::ZERO, F128::ONE, F128::new(0x7654_3210, 0xfedc_ba98)] {
                            for pairs in [0usize, 1, 31, 32, 33, 1023, 1024, 1025] {
                                for pattern in [0u8, 1, 2] {
                                    let bytes: Vec<_> = (0..2 * pairs * 16).map(|i| match pattern {
                                        0 => 0,
                                        1 => 255,
                                        _ => {
                                            let x = (i as u64 + 113).wrapping_mul(0xd6e8feb86659fd93);
                                            (x ^ (x >> 37)) as u8
                                        }
                                    }).collect();
                                    let sentinel = F128::new(0x1234_abcd, 0x9876_5432);
                                    let mut a = vec![MaybeUninit::new(sentinel); pairs + 2];
                                    let mut b = vec![MaybeUninit::new(sentinel); pairs + 2];
                                    assert!(project(&bytes, 16, &basis, z, &mut a[1..pairs + 1], &mut b[1..pairs + 1]));
                                    // SAFETY: guard elements were initialized, and successful
                                    // dispatch initializes every interior even/odd output.
                                    let a = unsafe { crate::kernels::initialized_f128(a) };
                                    let b = unsafe { crate::kernels::initialized_f128(b) };
                                    assert_eq!((a[0], a[pairs + 1], b[0], b[pairs + 1]), (sentinel, sentinel, sentinel, sentinel));
                                    for (row_index, row) in bytes.chunks_exact(16).enumerate() {
                                        let t0 = u64::from_le_bytes(row[..8].try_into().unwrap());
                                        let t1 = u64::from_le_bytes(row[8..].try_into().unwrap());
                                        // Independent scalar oracle keeps the shift inside
                                        // each column, checking the implicit monic term too.
                                        let scalar = rho[0] * (field.embed(t0 as u128) + z)
                                            + rho[1] * (field.embed(t1 as u128) + z);
                                        let actual = if row_index & 1 == 0 { a[row_index / 2 + 1] } else { b[row_index / 2 + 1] };
                                        assert_eq!(actual, scalar, "threads={threads}, pairs={pairs}, row={row_index}, pattern={pattern}");
                                    }
                                }
                            }
                        }
                    }
                });
        }
    }

    #[test]
    fn packed_dense_unsupported_shapes_do_not_write_outputs() {
        let sentinel = F128::new(17, 23);
        let mut out = [MaybeUninit::new(sentinel); 4];
        for (bytes, input_bytes, basis_len) in [
            (vec![0u8; 96], 24usize, 192usize),
            (vec![0u8; 64], 16, 127),
            (vec![0u8; 63], 16, 128),
            (vec![0u8; 80], 16, 128),
            (vec![0u8; 127], 32, 256),
            (vec![], usize::MAX, 0),
        ] {
            assert!(!project_dense(
                &bytes,
                input_bytes,
                &vec![F128::ZERO; basis_len],
                F128::ZERO,
                &mut out,
                None,
            ));
            // SAFETY: outputs were initialized with sentinels and failed
            // dispatch must not have changed any of them.
            assert!(
                out.iter()
                    .all(|value| unsafe { value.assume_init() } == sentinel)
            );
        }
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    #[test]
    fn k64_cached_shifted_rows_match_scalar_parents_and_column_projection() {
        let field = crate::field::FastField::for_width(64).unwrap();
        for pairs in [0usize, 1, 7, 1025] {
            let mut words: Vec<_> = (0..4 * pairs)
                .map(|i| {
                    let word = (i as u64 + 51).wrapping_mul(0xd6e8_feb8_6659_fd93);
                    word ^ (word >> 29)
                })
                .collect();
            if let Some(first) = words.first_mut() {
                *first = 0;
            }
            let bytes: Vec<_> = words.iter().flat_map(|&word| word.to_le_bytes()).collect();
            for z in [F128::ZERO, F128::new(0x7261, 0x9186)] {
                let mut parents = vec![MaybeUninit::uninit(); 2 * pairs];
                let mut next = vec![MaybeUninit::uninit(); pairs];
                let [mut left, mut right] =
                    std::array::from_fn(|_| vec![MaybeUninit::uninit(); 2 * pairs]);
                project_shifted_k64_parents(
                    &bytes,
                    &field.embedding,
                    z,
                    &mut parents,
                    Some(([&mut left, &mut right], &mut next)),
                );
                // SAFETY: The projection initializes all tree and leaf outputs.
                let (parents, next, shifted) = unsafe {
                    let init = crate::kernels::initialized_f128;
                    (init(parents), init(next), [init(left), init(right)])
                };
                let expected: Vec<_> = words
                    .iter()
                    .map(|&word| field.base.embed(word as u128) + z)
                    .collect();
                for i in 0..pairs {
                    let [a0, a1, b0, b1] = expected.as_chunks::<4>().0[i];
                    assert_eq!(&shifted[0][2 * i..2 * i + 2], &[a0, a1]);
                    assert_eq!(&shifted[1][2 * i..2 * i + 2], &[b0, b1]);
                    assert_eq!(&parents[2 * i..2 * i + 2], &[a0 * b0, a1 * b1]);
                    assert_eq!(next[i], (a0 * b0) * (a1 * b1));
                }
                for weight in [F128::ZERO, F128::ONE, F128::new(9, 23)] {
                    let actual = project_cached_k64_children(shifted.clone(), weight);
                    for (i, &[a0, a1, b0, b1]) in expected.as_chunks::<4>().0.iter().enumerate() {
                        assert_eq!(actual[0][i], (F128::ONE + weight) * a0 + weight * a1);
                        assert_eq!(actual[1][i], (F128::ONE + weight) * b0 + weight * b1);
                    }
                }
            }
        }
    }

    #[test]
    fn packed_projection_gfni_matrices_match_every_input_byte() {
        for input_bytes in [16, 32] {
            let basis = basis(input_bytes, 13);
            let maps = matrices(&basis);
            let tables = linear_tables(&basis);
            for input in 0..input_bytes {
                for x in 0..=255u8 {
                    let mut bytes = [0u8; 16];
                    for output in 0..16 {
                        let matrix = maps[input / 16][output][input % 16];
                        for bit in 0..8 {
                            let mask = (matrix >> (8 * (7 - bit))) as u8;
                            bytes[output] |= ((mask & x).count_ones() as u8 & 1) << bit;
                        }
                    }
                    let value = F128::new(
                        u64::from_le_bytes(bytes[..8].try_into().unwrap()),
                        u64::from_le_bytes(bytes[8..].try_into().unwrap()),
                    );
                    assert_eq!(value, tables[input][x as usize]);
                }
            }
        }
    }

    #[test]
    fn packed_projection_native_all_basis_bits_and_input_halves_match_scalar() {
        if !available() {
            return;
        }
        for input_bytes in [16, 32, 64, 128] {
            let basis = basis(input_bytes, 31);
            let mut bytes = vec![0u8; 2 * input_bytes * 8 * input_bytes];
            for bit in 0..input_bytes * 8 {
                bytes[(2 * bit) * input_bytes + bit / 8] = 1 << (bit % 8);
                let other = (bit + 73) % (input_bytes * 8);
                bytes[(2 * bit + 1) * input_bytes + other / 8] = 1 << (other % 8);
            }
            check(&bytes, input_bytes, &basis, F128::new(19, 37));
        }
    }

    #[test]
    fn packed_projection_native_random_zero_one_tails_and_parallel_boundaries() {
        if !available() {
            return;
        }
        for input_bytes in [16, 32, 64, 128] {
            for pairs in [
                0usize, 1, 7, 15, 16, 31, 32, 33, 63, 64, 65, 1023, 1024, 1025,
            ] {
                let bytes: Vec<_> = (0..2 * pairs * input_bytes)
                    .map(|i| {
                        let x = (i as u64 + 91).wrapping_mul(0xd6e8feb86659fd93);
                        (x ^ (x >> 37)) as u8
                    })
                    .collect();
                let general = basis(input_bytes, 43);
                for constant in [F128::ZERO, F128::ONE, F128::new(17, 23)] {
                    check(&bytes, input_bytes, &general, constant);
                }
            }
            let bytes = vec![255u8; 130 * input_bytes];
            check(
                &bytes,
                input_bytes,
                &vec![F128::ZERO; 8 * input_bytes],
                F128::ONE,
            );
            check(
                &bytes,
                input_bytes,
                &vec![F128::ONE; 8 * input_bytes],
                F128::ZERO,
            );
        }
    }

    #[test]
    fn packed_projection_native_wide_rows_match_scalar() {
        if !available() {
            return;
        }
        for input_bytes in [256, 512, 1024] {
            let basis = basis(input_bytes, 97);
            let bytes: Vec<_> = (0..130 * input_bytes)
                .map(|i| (i as u64).wrapping_mul(0xd6e8feb86659fd93).rotate_left(17) as u8)
                .collect();
            check(&bytes, input_bytes, &basis, F128::new(19, 37));
        }
    }

    #[test]
    fn packed_projection_unsupported_shapes_do_not_write_outputs() {
        let mut a = [MaybeUninit::new(F128::ONE); 1];
        let mut b = a;
        assert!(!project(
            &[0; 48],
            24,
            &[F128::ZERO; 192],
            F128::ZERO,
            &mut a,
            &mut b
        ));
        assert!(!project(
            &[0; 32],
            16,
            &[F128::ZERO; 127],
            F128::ZERO,
            &mut a,
            &mut b
        ));
        assert!(!project(
            &[0; 31],
            16,
            &[F128::ZERO; 128],
            F128::ZERO,
            &mut a,
            &mut b
        ));
        assert_eq!(unsafe { a[0].assume_init() }, F128::ONE);
        assert_eq!(unsafe { b[0].assume_init() }, F128::ONE);
    }

    #[test]
    fn packed_projection_native_zero_tiles_preserve_constants_and_parents() {
        if !available() {
            return;
        }
        for threads in [1, 4] {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| {
                    // Cross the zero-skip threshold and both parallel chunk
                    // sizes. Two nonzero rows force first/last tiles to project.
                    let rows = (1 << 16) + 2050;
                    for input_bytes in [16, 32] {
                        let basis = basis(input_bytes, 137);
                        let constant = F128::new(17, 37);
                        let mut bytes = vec![0; rows * input_bytes];
                        bytes[2047 * input_bytes + 1] = 173;
                        bytes[(rows - 1) * input_bytes + input_bytes - 1] = 255;
                        check(&bytes, input_bytes, &basis, constant);
                        check_dense(&bytes, input_bytes, &basis, constant);
                    }
                });
        }
    }

    #[test]
    fn packed_dense_invalid_parent_shape_keeps_all_outputs_untouched() {
        let sentinel = F128::new(0x4455, 0x6677);
        let mut out = [MaybeUninit::new(sentinel); 4];
        for parent_len in [1, 3] {
            let mut parents = vec![MaybeUninit::new(sentinel); parent_len];
            assert!(!project_dense(
                &[0; 64],
                16,
                &[F128::ZERO; 128],
                F128::ZERO,
                &mut out,
                Some(&mut parents),
            ));
            // SAFETY: all sentinels were initialized before failed dispatch.
            assert!(
                out.iter()
                    .chain(&parents)
                    .all(|v| unsafe { v.assume_init() } == sentinel)
            );
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn packed_projection_neon_byte_and_nibble_candidates_cover_wide_tails_and_guards() {
        if !available() {
            return;
        }
        for input_bytes in [16, 32, 48, 64, 128, 256, 512, 1024] {
            let basis = basis(input_bytes, 163);
            let byte_map = aarch64::Projection::<false>::new(&basis);
            let nibble_map = aarch64::Projection::<true>::new(&basis);
            let constant = F128::new(19, 43);
            let sentinel = F128::new(0x8899, 0xaabb);
            for rows in [0, 1, 2, 3, 4, 5, 17, 18] {
                let bytes: Vec<_> = (0..rows * input_bytes)
                    .map(|i| {
                        let x = (i as u64 + 97).wrapping_mul(0x94d049bb133111eb);
                        (x ^ (x >> 29)) as u8
                    })
                    .collect();
                let oracle = expected(&bytes, input_bytes, &basis, constant);
                for nibbles in [false, true] {
                    let mut out = vec![MaybeUninit::new(sentinel); rows + 2];
                    // SAFETY: NEON is available; the shape exactly covers the
                    // checked rows, while the two sentinel slots remain outside.
                    unsafe {
                        if nibbles {
                            nibble_map.chunk::<true>(
                                &bytes,
                                input_bytes,
                                constant,
                                &mut out[1..rows + 1],
                                &mut [],
                            );
                        } else {
                            byte_map.chunk::<true>(
                                &bytes,
                                input_bytes,
                                constant,
                                &mut out[1..rows + 1],
                                &mut [],
                            );
                        }
                    }
                    // SAFETY: all slots were initialized sentinels and the
                    // interior was completely overwritten by either candidate.
                    let out = unsafe { crate::kernels::initialized_f128(out) };
                    assert_eq!((out[0], out[rows + 1]), (sentinel, sentinel));
                    assert_eq!(&out[1..rows + 1], oracle);
                }
                if rows.is_multiple_of(2) {
                    check(&bytes, input_bytes, &basis, constant);
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    #[ignore = "manual single-thread projection microbenchmark; includes map construction"]
    fn projection_neon_microbenchmark() {
        use std::{hint::black_box, time::Instant};
        fn run<const BYTES: usize>() {
            let rows = 1 << 16;
            let basis = basis(BYTES, 179);
            let constant = F128::new(23, 53);
            let bytes: Vec<_> = (0..rows * BYTES)
                .map(|i| {
                    let x = (i as u64 + 113).wrapping_mul(0xd6e8feb86659fd93);
                    (x ^ (x >> 37)) as u8
                })
                .collect();
            let mut a = vec![MaybeUninit::new(F128::ZERO); rows / 2];
            let mut b = a.clone();
            let oracle = expected(&bytes, BYTES, &basis, constant);
            let mut timings = [Vec::new(), Vec::new(), Vec::new()];
            for sample in 0..7 {
                // Alternate order so one candidate does not always run first.
                for candidate in if sample % 2 == 0 {
                    [0, 1, 2]
                } else {
                    [2, 1, 0]
                } {
                    let start = Instant::now();
                    match candidate {
                        0 => project_portable::<BYTES>(
                            black_box(&bytes),
                            black_box(&basis),
                            constant,
                            &mut a,
                            &mut b,
                        ),
                        1 => {
                            let map = aarch64::Projection::<false>::new(black_box(&basis));
                            // SAFETY: this aarch64 test has NEON and complete even/odd buffers.
                            unsafe {
                                map.chunk::<false>(
                                    black_box(&bytes),
                                    BYTES,
                                    constant,
                                    &mut a,
                                    &mut b,
                                )
                            };
                        }
                        _ => {
                            let map = aarch64::Projection::<true>::new(black_box(&basis));
                            // SAFETY: same checked shape as the byte-table candidate.
                            unsafe {
                                map.chunk::<false>(
                                    black_box(&bytes),
                                    BYTES,
                                    constant,
                                    &mut a,
                                    &mut b,
                                )
                            };
                        }
                    }
                    black_box((&a, &b));
                    if sample >= 2 {
                        timings[candidate].push(start.elapsed().as_secs_f64() * 1000.0);
                    }
                    for (row, (&a, &b)) in a.iter().zip(&b).enumerate() {
                        // SAFETY: every candidate initializes both outputs in full.
                        assert_eq!(
                            unsafe { [a.assume_init(), b.assume_init()] },
                            [oracle[2 * row], oracle[2 * row + 1]]
                        );
                    }
                }
            }
            let medians = timings.map(|mut values| {
                values.sort_by(f64::total_cmp);
                values[values.len() / 2]
            });
            eprintln!(
                "projection bytes={BYTES} rows={rows} portable_ms={:.4} neon_byte_ms={:.4} neon_nibble_ms={:.4}",
                medians[0], medians[1], medians[2]
            );
        }
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                run::<16>();
                run::<32>();
                run::<64>();
                run::<128>();
                run::<256>();
                run::<512>();
                run::<1024>();
            });
    }
}
