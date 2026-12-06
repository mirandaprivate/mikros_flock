//! Transpose 128 rows at a time from the column-major bit oracle.

use core::arch::aarch64::*;
use rayon::prelude::*;

use super::PackedBits;

pub(super) const ROWS: usize = 128;

#[inline(always)]
unsafe fn swap<const SHIFT: i32>(planes: &mut [uint8x16_t; 8], lo: usize, hi: usize, mask: u8) {
    // SAFETY: NEON is part of aarch64. Both indices select distinct vectors.
    unsafe {
        let changed = vandq_u8(
            veorq_u8(vshrq_n_u8::<SHIFT>(planes[lo]), planes[hi]),
            vdupq_n_u8(mask),
        );
        planes[lo] = veorq_u8(planes[lo], vshlq_n_u8::<SHIFT>(changed));
        planes[hi] = veorq_u8(planes[hi], changed);
    }
}

#[inline]
fn transpose_bits(vectors: &mut [uint8x16_t; 8]) {
    // SAFETY: each stage exchanges disjoint subsets between eight vectors.
    unsafe {
        for i in [0, 2, 4, 6] {
            swap::<1>(vectors, i, i + 1, 0x55);
        }
        for i in [0, 1, 4, 5] {
            swap::<2>(vectors, i, i + 2, 0x33);
        }
        for i in [0, 1, 2, 3] {
            swap::<4>(vectors, i, i + 4, 0x0f);
        }
    }
}

/// Transpose the same bit subsets using direct select and insert operations.
#[inline]
fn transpose_bits_select(vectors: &mut [uint8x16_t; 8]) {
    #[inline(always)]
    unsafe fn pair<const SHIFT: i32>(
        a: uint8x16_t,
        b: uint8x16_t,
        low_mask: u8,
    ) -> [uint8x16_t; 2] {
        // SAFETY: all vector operations require baseline NEON.
        unsafe {
            [
                vbslq_u8(vdupq_n_u8(low_mask << SHIFT), vshlq_n_u8::<SHIFT>(b), a),
                vbslq_u8(vdupq_n_u8(low_mask), vshrq_n_u8::<SHIFT>(a), b),
            ]
        }
    }

    // SAFETY: the three stages exchange disjoint pairs. Shifts preserve the
    // unaffected bits via the destination's select mask or insert operation.
    unsafe {
        for i in [0, 2, 4, 6] {
            [vectors[i], vectors[i + 1]] = pair::<1>(vectors[i], vectors[i + 1], 0x55);
        }
        for i in [0, 1, 4, 5] {
            [vectors[i], vectors[i + 2]] = pair::<2>(vectors[i], vectors[i + 2], 0x33);
        }
        for i in [0, 1, 2, 3] {
            let (lo, hi) = (vectors[i], vectors[i + 4]);
            vectors[i] = vsliq_n_u8::<4>(lo, hi);
            vectors[i + 4] = vsriq_n_u8::<4>(hi, lo);
        }
    }
}

/// Interleave 8 groups of 16 bytes so each vector contains 2 complete groups.
#[inline]
fn interleave(v: [uint8x16_t; 8]) -> [uint8x16_t; 8] {
    // SAFETY: only baseline NEON zip and reinterpret instructions are used.
    unsafe {
        let pair = |i, high| {
            vreinterpretq_u16_u8(if high {
                vzip2q_u8(v[i], v[i + 1])
            } else {
                vzip1q_u8(v[i], v[i + 1])
            })
        };
        let half = |high| {
            let (a, b, c, d) = (pair(0, high), pair(2, high), pair(4, high), pair(6, high));
            let (p, q) = (vzip1q_u16(a, b), vzip1q_u16(c, d));
            let (r, s) = (vzip2q_u16(a, b), vzip2q_u16(c, d));
            let zip = |p, q| {
                let (p, q) = (vreinterpretq_u32_u16(p), vreinterpretq_u32_u16(q));
                [
                    vreinterpretq_u8_u32(vzip1q_u32(p, q)),
                    vreinterpretq_u8_u32(vzip2q_u32(p, q)),
                ]
            };
            let [a, b] = zip(p, q);
            let [c, d] = zip(r, s);
            [a, b, c, d]
        };
        let [a, b, c, d] = half(false);
        let [e, f, g, h] = half(true);
        [a, b, c, d, e, f, g, h]
    }
}

#[inline]
fn block<const STRIDE: usize, const SELECT: bool>(
    bits: &PackedBits,
    start: usize,
    dest: &mut [u8],
) {
    let plane_len = bits.rows / 8;
    // SAFETY: start covers precisely 128 active rows. Every input load
    // belongs to one plane of the bit oracle.
    unsafe {
        block_from_planes::<STRIDE, SELECT>(dest, |col| {
            if col < bits.width {
                vld1q_u8(bits.data.as_ptr().add(col * plane_len + start / 8))
            } else {
                vdupq_n_u8(0)
            }
        });
    }
}

#[inline(always)]
fn block_from_planes<const STRIDE: usize, const SELECT: bool>(
    dest: &mut [u8],
    plane: impl Fn(usize) -> uint8x16_t,
) {
    debug_assert_eq!(dest.len(), ROWS * STRIDE);
    // SAFETY: the destination covers 128 rows. Each interleaving store
    // writes one disjoint 16-row group.
    unsafe {
        let columns: [[uint8x16_t; 8]; STRIDE] = std::array::from_fn(|byte| {
            let mut planes = std::array::from_fn(|bit| plane(byte * 8 + bit));
            if SELECT {
                transpose_bits_select(&mut planes);
            } else {
                transpose_bits(&mut planes);
            }
            interleave(planes)
        });
        for i in 0..8 {
            let out = dest.as_mut_ptr().add(i * 16 * STRIDE);
            match STRIDE {
                1 => vst1q_u8(out, columns[0][i]),
                2 => vst2q_u8(out, uint8x16x2_t(columns[0][i], columns[1][i])),
                4 => vst4q_u8(
                    out,
                    uint8x16x4_t(columns[0][i], columns[1][i], columns[2][i], columns[3][i]),
                ),
                8 => {
                    let rows = interleave(std::array::from_fn(|col| columns[col][i]));
                    for (j, v) in rows.into_iter().enumerate() {
                        vst1q_u8(out.add(j * 16), v);
                    }
                }
                _ => unreachable!("unsupported decoded width"),
            }
        }
    }
}

pub(super) fn decode<const STRIDE: usize>(bits: &PackedBits, dest: &mut [u8]) {
    const TILE_ROWS: usize = 4096;
    debug_assert!(bits.rows.is_multiple_of(ROWS));
    debug_assert_eq!(bits.rows * STRIDE, dest.len());
    // At large power-of-two strides, consume each plane's contiguous span
    // before moving to the next plane instead of cycling at 16-byte steps.
    if STRIDE == 4
        && bits.rows >= 1 << 19
        && bits.rows.is_power_of_two()
        && rayon::current_num_threads() == 1
    {
        return decode_staged::<4, 32>(bits, dest);
    }
    if STRIDE == 8
        && bits.rows >= 1 << 19
        && bits.rows.is_power_of_two()
        && rayon::current_num_threads() == 1
    {
        return decode_staged::<8, 64>(bits, dest);
    }
    if STRIDE == 2 && rayon::current_num_threads() == 1 {
        for (i, rows) in dest.chunks_exact_mut(ROWS * STRIDE).enumerate() {
            block::<STRIDE, true>(bits, i * ROWS, rows);
        }
        return;
    }
    let tile = |(i, dest): (usize, &mut [u8])| {
        for (j, rows) in dest.chunks_exact_mut(ROWS * STRIDE).enumerate() {
            block::<STRIDE, false>(bits, i * TILE_ROWS + j * ROWS, rows);
        }
    };
    if rayon::current_num_threads() == 1 || bits.rows <= TILE_ROWS {
        dest.chunks_mut(TILE_ROWS * STRIDE)
            .enumerate()
            .for_each(tile);
    } else {
        dest.par_chunks_mut(TILE_ROWS * STRIDE)
            .enumerate()
            .for_each(tile);
    }
}

/// Copy a contiguous 128-byte span from each equally strided source plane
/// before making the existing 128-row NEON transposes from the packed tile.
fn decode_staged<const STRIDE: usize, const PLANES: usize>(bits: &PackedBits, dest: &mut [u8]) {
    const CACHE_LINE_BYTES: usize = 128;
    let tile_bytes = 8 * CACHE_LINE_BYTES * STRIDE;
    let plane_len = bits.rows / 8;
    let mut scratch = [[0u8; CACHE_LINE_BYTES]; PLANES];
    for (tile, dest) in dest.chunks_mut(tile_bytes).enumerate() {
        let first = tile * CACHE_LINE_BYTES;
        let src_bytes = dest.len() / (8 * STRIDE);
        for (col, plane) in scratch.iter_mut().take(bits.width).enumerate() {
            let offset = col * plane_len + first;
            plane[..src_bytes].copy_from_slice(&bits.data[offset..offset + src_bytes]);
        }
        for (stripe, dest) in dest.chunks_exact_mut(ROWS * STRIDE).enumerate() {
            // SAFETY: this stripe indexes 16 initialized bytes in every
            // plane. Planes past the witness width remain zero.
            unsafe {
                block_from_planes::<STRIDE, true>(dest, |col| {
                    vld1q_u8(scratch[col].as_ptr().add(stripe * 16))
                });
            }
        }
    }
}

/// Pack 128 K2 or K4 rows after transposing their consecutive bit planes.
pub(super) fn decode_subbyte<const WIDTH: usize>(bits: &PackedBits, dest: &mut [u8]) {
    const TILE_ROWS: usize = 4096;
    let plane_len = bits.rows / 8;
    debug_assert!(bits.rows.is_multiple_of(ROWS));
    let block = |(i, out): (usize, &mut [u8])| {
        let group = i * ROWS / 8;
        // SAFETY: each present plane contains 16 initialized bytes per block.
        // Store interleaving writes exactly the destination bytes for 128 rows.
        unsafe {
            let mut planes = std::array::from_fn(|col| {
                if col < bits.width {
                    vld1q_u8(bits.data.as_ptr().add(col * plane_len + group))
                } else {
                    vdupq_n_u8(0)
                }
            });
            transpose_bits(&mut planes);
            if WIDTH == 4 {
                let pack = |j: usize| vorrq_u8(planes[j], vshlq_n_u8::<4>(planes[j + 1]));
                vst4q_u8(
                    out.as_mut_ptr(),
                    uint8x16x4_t(pack(0), pack(2), pack(4), pack(6)),
                );
            } else {
                let pack = |j: usize| {
                    vorrq_u8(
                        vorrq_u8(planes[j], vshlq_n_u8::<2>(planes[j + 1])),
                        vorrq_u8(
                            vshlq_n_u8::<4>(planes[j + 2]),
                            vshlq_n_u8::<6>(planes[j + 3]),
                        ),
                    )
                };
                vst2q_u8(out.as_mut_ptr(), uint8x16x2_t(pack(0), pack(4)));
            }
        }
    };
    const GROUPS: usize = TILE_ROWS / ROWS;
    let bytes = ROWS * WIDTH / 8;
    if rayon::current_num_threads() == 1 || bits.rows <= TILE_ROWS {
        dest.chunks_exact_mut(bytes).enumerate().for_each(block);
    } else {
        dest.par_chunks_exact_mut(bytes)
            .enumerate()
            .with_min_len(GROUPS)
            .for_each(block);
    }
}
