//! Expand the binary copy witness directly into paired K32 leaf tags.

use flock_field::F128;
use std::arch::x86_64::{
    __m512i, _mm512_add_epi32, _mm512_loadu_si512, _mm512_mask_add_epi32,
    _mm512_permutex2var_epi32, _mm512_set1_epi32, _mm512_setr_epi32, _mm512_slli_epi32,
    _mm512_storeu_si512,
};

/// Emit the tags for each 16-row block. `start` is a row index into the full
/// input and the callback's offset is a byte index within the output tile.
/// The caller supplies a validated K32 bit-wiring permutation.
///
/// # Safety
/// The caller must enable AVX-512F.
#[inline]
#[target_feature(enable = "avx512f")]
pub(super) unsafe fn for_each_block(
    start: usize,
    words: &[F128],
    sigma: &[usize],
    rows: usize,
    mut write: impl FnMut(usize, __m512i, __m512i),
) {
    assert!(start.is_multiple_of(128) && rows.is_multiple_of(16));
    assert!(sigma.len() <= 1usize << 31 && words.len() == sigma.len().div_ceil(128));
    let positions = &sigma[start..][..rows];
    // SAFETY: F128 is two initialized u64s in lo/hi order at 16-byte
    // alignment. On little-endian x86_64 each consecutive u16 is the mask
    // of 16 witness bits. The source bounds above also bound this mask slice.
    let masks = unsafe {
        std::slice::from_raw_parts(words.as_ptr().cast::<u16>().add(start / 16), rows / 16)
    };
    let even = _mm512_setr_epi32(0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30);
    let one = _mm512_set1_epi32(1);
    let step = _mm512_set1_epi32(32);
    let mut left_ids = _mm512_add_epi32(_mm512_set1_epi32((2 * start) as i32), even);
    for (block, (positions, &mask)) in positions.as_chunks::<16>().0.iter().zip(masks).enumerate() {
        // SAFETY: each block contains sixteen usize positions, with eight
        // in each unaligned load. Packing selects their low 32-bit words.
        let right_ids = unsafe {
            let low = _mm512_loadu_si512(positions.as_ptr().cast());
            let high = _mm512_loadu_si512(positions.as_ptr().add(8).cast());
            _mm512_slli_epi32::<1>(_mm512_permutex2var_epi32(low, even, high))
        };
        let left = _mm512_mask_add_epi32(left_ids, mask, left_ids, one);
        let right = _mm512_mask_add_epi32(right_ids, mask, right_ids, one);
        write(64 * block, left, right);
        left_ids = _mm512_add_epi32(left_ids, step);
    }
}

/// Write one little-endian u32 tag per live row to each output tile.
#[cfg(test)]
pub(super) fn fill(
    start: usize,
    words: &[F128],
    sigma: &[usize],
    left: &mut [u8],
    right: &mut [u8],
) {
    assert_eq!(left.len(), right.len());
    assert!(left.len().is_multiple_of(4));
    let rows = left.len() / 4;
    let positions = &sigma[start..][..rows];
    let complete = rows / 16 * 16;
    // SAFETY: the caller's module is compiled with AVX-512F. Each callback
    // initializes the same complete 64-byte block in its two separate tiles.
    unsafe {
        for_each_block(start, words, sigma, complete, |offset, a, b| {
            _mm512_storeu_si512(left.as_mut_ptr().add(offset).cast(), a);
            _mm512_storeu_si512(right.as_mut_ptr().add(offset).cast(), b);
        });
    }
    for (tail, &image) in positions[complete..].iter().enumerate() {
        let row = complete + tail;
        let index = start + row;
        let word = words[index / 128];
        let half = if index & 64 == 0 { word.lo } else { word.hi };
        let bit = ((half >> (index & 63)) & 1) as u32;
        let offset = 4 * row;
        left[offset..offset + 4].copy_from_slice(&(((index as u32) << 1) | bit).to_le_bytes());
        right[offset..offset + 4].copy_from_slice(&(((image as u32) << 1) | bit).to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_tags_match_scalar_across_words_and_partial_blocks() {
        let words = [
            F128::new(0x1122_4411_2244_8811, 0xff88_01ee_8c02_32ee),
            F128::new(u64::MAX, 0),
            F128::new(1 << 63, 1),
            F128::new(0x1dfb_ec52_35af_3ca0, 0xad43_726c_6746_a385),
        ];
        let mut sigma: Vec<_> = (0..512).collect();
        for index in 0..sigma.len() {
            sigma.swap(index, (index * index + 37) % 512);
        }
        for start in [0, 128, 256] {
            for rows in [0, 1, 15, 16, 17, 63, 64, 65, 127, 128, 129, 255, 256] {
                let mut left = vec![0xff; 4 * rows + 2];
                let mut right = vec![0xff; 4 * rows + 2];
                fill(
                    start,
                    &words,
                    &sigma,
                    &mut left[1..4 * rows + 1],
                    &mut right[1..4 * rows + 1],
                );
                assert_eq!(
                    [left[0], right[0], left[4 * rows + 1], right[4 * rows + 1]],
                    [0xff; 4]
                );
                for offset in 0..rows {
                    let index = start + offset;
                    let word = words[index / 128];
                    let raw = word.lo as u128 | ((word.hi as u128) << 64);
                    let bit = ((raw >> (index % 128)) & 1) as u32;
                    let pos = 1 + 4 * offset;
                    assert_eq!(
                        left[pos..pos + 4],
                        (((index as u32) << 1) | bit).to_le_bytes()
                    );
                    assert_eq!(
                        right[pos..pos + 4],
                        (((sigma[index] as u32) << 1) | bit).to_le_bytes()
                    );
                }
            }
        }
    }
}
