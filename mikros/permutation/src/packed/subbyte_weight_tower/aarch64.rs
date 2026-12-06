//! GF256-weighted coefficient sums using two 16-entry NEON TBL maps.
//!
//! Input rows remain coefficient-major bytes. Weight-dependent table selection
//! and all data consumption stay online; only the 8 KiB multiplication maps are
//! public. Partial vectors are zero-padded so dirty accumulator padding survives.

use super::{COORDINATES, LANES, NibbleTables, Tile};
use std::arch::aarch64::{
    uint8x16_t, vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
};
#[cfg(target_feature = "sha3")]
use std::arch::aarch64::{
    uint8x16x4_t, veor3q_u8, vextq_u8, vld1q_u8_x2, vld1q_u8_x4, vst1q_u8_x4,
};

const VECTOR: usize = 16;

#[inline]
unsafe fn load(values: &[u8]) -> uint8x16_t {
    debug_assert!(!values.is_empty() && values.len() <= VECTOR);
    // SAFETY: the complete case reads exactly 16 source bytes. A partial
    // source is copied into an initialized local vector without overreading.
    unsafe {
        if values.len() == VECTOR {
            vld1q_u8(values.as_ptr())
        } else {
            let mut tail = [0u8; VECTOR];
            tail[..values.len()].copy_from_slice(values);
            vld1q_u8(tail.as_ptr())
        }
    }
}

#[inline]
unsafe fn indices(values: &[u8]) -> [uint8x16_t; 2] {
    // SAFETY: load accepts one complete or partial input vector.
    unsafe {
        let value = load(values);
        [vandq_u8(value, vdupq_n_u8(15)), vshrq_n_u8::<4>(value)]
    }
}

#[inline]
unsafe fn product(indices: [uint8x16_t; 2], maps: [uint8x16_t; 2]) -> uint8x16_t {
    // SAFETY: each index is in 0..16, and both maps contain 16 live entries.
    unsafe {
        veorq_u8(
            vqtbl1q_u8(maps[0], indices[0]),
            vqtbl1q_u8(maps[1], indices[1]),
        )
    }
}

#[inline]
unsafe fn maps(scalar: u8, tables: &NibbleTables) -> [uint8x16_t; 2] {
    // SAFETY: every public multiplication map contains two complete vectors.
    unsafe {
        tables[scalar as usize]
            .each_ref()
            .map(|table| vld1q_u8(table.as_ptr()))
    }
}

/// # Safety
/// NEON is required. Tiles cover `values.len()` initialized coefficient lanes;
/// all source and destination slices are disjoint.
pub(super) unsafe fn add(
    tiles: &mut [Tile],
    values: &[u8],
    weights: [u8; COORDINATES],
    tables: &NibbleTables,
) {
    debug_assert_eq!(tiles.len(), values.len().div_ceil(LANES));
    // SAFETY: source vectors are padded by indices, and each accumulator plane
    // has 64 initialized, exclusively borrowed bytes covering four vectors.
    unsafe {
        for (tile, values) in tiles.iter_mut().zip(values.chunks(LANES)) {
            let mut input = [[vdupq_n_u8(0); 2]; 4];
            for (dst, values) in input.iter_mut().zip(values.chunks(VECTOR)) {
                *dst = indices(values);
            }
            let vectors = values.len().div_ceil(VECTOR);
            for (plane, &scalar) in tile.0.iter_mut().zip(&weights) {
                if scalar == 0 {
                    continue;
                }
                let maps = maps(scalar, tables);
                for (vector, &input) in input[..vectors].iter().enumerate() {
                    let destination = plane.as_mut_ptr().add(vector * VECTOR);
                    let sum = veorq_u8(vld1q_u8(destination), product(input, maps));
                    vst1q_u8(destination, sum);
                }
            }
        }
    }
}

/// Add two independently weighted rows with one accumulator load/store.
///
/// # Safety
/// Same contract as add; both input rows contain the same number of live lanes.
pub(super) unsafe fn add_pair(
    tiles: &mut [Tile],
    left: &[u8],
    left_weights: [u8; COORDINATES],
    right: &[u8],
    right_weights: [u8; COORDINATES],
    tables: &NibbleTables,
) {
    debug_assert_eq!(left.len(), right.len());
    debug_assert_eq!(tiles.len(), left.len().div_ceil(LANES));
    #[cfg(target_feature = "sha3")]
    if left.len() == LANES - 1 || left.len().is_multiple_of(LANES) {
        // SAFETY: all rows have complete 64-byte tiles or one 63-byte tail.
        return unsafe {
            add_pair_full_tiles(tiles, left, left_weights, right, right_weights, tables)
        };
    }
    #[cfg(target_feature = "sha3")]
    if left.len() % LANES == 32 {
        let offset = left.len() - 32;
        let (full, tail) = tiles.split_at_mut(offset / LANES);
        // SAFETY: the full rows use only complete tiles; the tail holds a
        // single tile with 32 live lanes.
        unsafe {
            add_pair_full_tiles(
                full,
                &left[..offset],
                left_weights,
                &right[..offset],
                right_weights,
                tables,
            );
            add_pair_half_tile(
                &mut tail[0],
                left[offset..].try_into().unwrap(),
                left_weights,
                right[offset..].try_into().unwrap(),
                right_weights,
                tables,
            );
        }
        return;
    }
    // SAFETY: both indices calls pad their final vector with zero. GF256
    // multiplication maps send zero to zero, preserving every padding byte.
    unsafe {
        for (tile, (left, right)) in tiles
            .iter_mut()
            .zip(left.chunks(LANES).zip(right.chunks(LANES)))
        {
            let mut a = [[vdupq_n_u8(0); 2]; 4];
            let mut b = a;
            for (dst, values) in a.iter_mut().zip(left.chunks(VECTOR)) {
                *dst = indices(values);
            }
            for (dst, values) in b.iter_mut().zip(right.chunks(VECTOR)) {
                *dst = indices(values);
            }
            let vectors = left.len().div_ceil(VECTOR);
            for (plane, (&left, &right)) in tile
                .0
                .iter_mut()
                .zip(left_weights.iter().zip(&right_weights))
            {
                if left == 0 && right == 0 {
                    continue;
                }
                let left_maps = maps(left, tables);
                let right_maps = maps(right, tables);
                for vector in 0..vectors {
                    let destination = plane.as_mut_ptr().add(vector * VECTOR);
                    let sum = veorq_u8(
                        vld1q_u8(destination),
                        veorq_u8(
                            product(a[vector], left_maps),
                            product(b[vector], right_maps),
                        ),
                    );
                    vst1q_u8(destination, sum);
                }
            }
        }
    }
}

#[cfg(target_feature = "sha3")]
#[inline]
unsafe fn add_pair_half_tile(
    tile: &mut Tile,
    left: &[u8; 32],
    left_weights: [u8; COORDINATES],
    right: &[u8; 32],
    right_weights: [u8; COORDINATES],
    tables: &NibbleTables,
) {
    use std::arch::aarch64::{uint8x16x2_t, vst1q_u8_x2};

    // SAFETY: each input and the active portion of each accumulator plane
    // have exactly two complete vectors. The remainder is left untouched.
    unsafe {
        let load = |row: &[u8; 32]| {
            let values = vld1q_u8_x2(row.as_ptr());
            [values.0, values.1].map(|v| [vandq_u8(v, vdupq_n_u8(15)), vshrq_n_u8::<4>(v)])
        };
        let left = load(left);
        let right = load(right);
        for (plane, (&a, &b)) in tile
            .0
            .iter_mut()
            .zip(left_weights.iter().zip(&right_weights))
        {
            if a == 0 && b == 0 {
                continue;
            }
            let a = vld1q_u8_x2(tables[usize::from(a)].as_ptr().cast());
            let b = vld1q_u8_x2(tables[usize::from(b)].as_ptr().cast());
            let dest = vld1q_u8_x2(plane.as_ptr());
            let update = |value, i: usize| {
                let [lo, hi] = left[i];
                let acc = veor3q_u8(value, vqtbl1q_u8(a.0, lo), vqtbl1q_u8(a.1, hi));
                let [lo, hi] = right[i];
                veor3q_u8(acc, vqtbl1q_u8(b.0, lo), vqtbl1q_u8(b.1, hi))
            };
            vst1q_u8_x2(
                plane.as_mut_ptr(),
                uint8x16x2_t(update(dest.0, 0), update(dest.1, 1)),
            );
        }
    }
}

#[cfg(target_feature = "sha3")]
#[inline]
unsafe fn load_pair_indices(values: &[u8]) -> [[uint8x16_t; 2]; 4] {
    debug_assert!(matches!(values.len(), 63 | 64));
    let ptr = values.as_ptr();
    // SAFETY: the complete tile has 64 live bytes. The short tile loads three
    // complete vectors and the final sixteen live bytes at positions 47..63.
    // Shifting the overlap out gives a zero in inactive lane 63.
    unsafe {
        let raw = if values.len() == LANES {
            let v = vld1q_u8_x4(ptr);
            [v.0, v.1, v.2, v.3]
        } else {
            let last = vextq_u8::<1>(vld1q_u8(ptr.add(47)), vdupq_n_u8(0));
            [
                vld1q_u8(ptr),
                vld1q_u8(ptr.add(16)),
                vld1q_u8(ptr.add(32)),
                last,
            ]
        };
        let mask = vdupq_n_u8(15);
        raw.map(|value| [vandq_u8(value, mask), vshrq_n_u8::<4>(value)])
    }
}

#[cfg(target_feature = "sha3")]
#[inline]
unsafe fn add_pair_full_tiles(
    tiles: &mut [Tile],
    left: &[u8],
    left_weights: [u8; COORDINATES],
    right: &[u8],
    right_weights: [u8; COORDINATES],
    tables: &NibbleTables,
) {
    // SAFETY: each row chunk has 64 live values, or 63 for a single tail.
    // Each plane has 64 initialized bytes, and each nibble map has 32.
    unsafe {
        for (tile, (left, right)) in tiles
            .iter_mut()
            .zip(left.chunks(LANES).zip(right.chunks(LANES)))
        {
            let left = load_pair_indices(left);
            let right = load_pair_indices(right);
            for (plane, (&a, &b)) in tile
                .0
                .iter_mut()
                .zip(left_weights.iter().zip(&right_weights))
            {
                if a == 0 && b == 0 {
                    continue;
                }
                let a = vld1q_u8_x2(tables[usize::from(a)].as_ptr().cast::<u8>());
                let b = vld1q_u8_x2(tables[usize::from(b)].as_ptr().cast::<u8>());
                let sum = vld1q_u8_x4(plane.as_ptr());
                let update = |value, i: usize| {
                    let [lo, hi] = left[i];
                    let value = veor3q_u8(value, vqtbl1q_u8(a.0, lo), vqtbl1q_u8(a.1, hi));
                    let [lo, hi] = right[i];
                    veor3q_u8(value, vqtbl1q_u8(b.0, lo), vqtbl1q_u8(b.1, hi))
                };
                vst1q_u8_x4(
                    plane.as_mut_ptr(),
                    uint8x16x4_t(
                        update(sum.0, 0),
                        update(sum.1, 1),
                        update(sum.2, 2),
                        update(sum.3, 3),
                    ),
                );
            }
        }
    }
}

/// Fold four complete 32-byte leaf rows, keeping both output vectors live.
///
/// # Safety
/// NEON is required. The accumulator tile and four rows do not alias.
pub(super) unsafe fn add_quad_leaf(
    tile: &mut Tile,
    rows: [&[u8; 32]; 4],
    weights: [[u8; COORDINATES]; 4],
    tables: &NibbleTables,
) {
    // SAFETY: the two complete vectors in each row and accumulator fit all
    // loads and stores. Nibbles index complete, initialized tables.
    unsafe {
        let [a, b, c, d] = rows.map(|row| [indices(&row[..16]), indices(&row[16..])]);
        for (coordinate, plane) in tile.0.iter_mut().enumerate() {
            let update = |[x, y]: [uint8x16_t; 2], data: [[uint8x16_t; 2]; 2], weight| {
                let map = maps(weight, tables);
                [
                    veorq_u8(x, product(data[0], map)),
                    veorq_u8(y, product(data[1], map)),
                ]
            };
            let ptr = plane.as_mut_ptr();
            let current = [vld1q_u8(ptr), vld1q_u8(ptr.add(16))];
            let current = update(current, a, weights[0][coordinate]);
            let current = update(current, b, weights[1][coordinate]);
            let current = update(current, c, weights[2][coordinate]);
            let [lo, hi] = update(current, d, weights[3][coordinate]);
            vst1q_u8(ptr, lo);
            vst1q_u8(ptr.add(16), hi);
        }
    }
}
