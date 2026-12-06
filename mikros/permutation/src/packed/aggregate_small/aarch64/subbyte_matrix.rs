//! Fold packed bit planes with NEON nibble tables.

use super::{F128, SplitEqGhash};
use core::arch::aarch64::*;

const FIELD_BYTES: usize = 16;
const ROWS_PER_MASK: usize = 8;
const STRIPE_BYTES: usize = 8;
const STRIPE_BITS: usize = STRIPE_BYTES * 8;
// One 16-entry map per input nibble and output byte. A group of eight
// weights occupies 512 bytes, including both nibbles of every byte plane.
type ByteTables = [[[u8; 16]; 2]; FIELD_BYTES];

fn prepare(weights: &[F128]) -> ByteTables {
    let mut maps = [[[0; 16]; 2]; FIELD_BYTES];
    for (half, weights) in weights.chunks_exact(4).enumerate() {
        let mut subsets = [F128::ZERO; 16];
        for index in 1usize..16 {
            let sum = subsets[index & (index - 1)] + weights[index.trailing_zeros() as usize];
            subsets[index] = sum;
            for (plane, byte) in maps
                .iter_mut()
                .zip(sum.lo.to_le_bytes().into_iter().chain(sum.hi.to_le_bytes()))
            {
                plane[half][index] = byte;
            }
        }
    }
    maps
}

/// Transpose 16 byte planes, so each result vector is one complete F128.
#[inline(always)]
fn transpose(planes: [uint8x16_t; FIELD_BYTES]) -> [uint8x16_t; FIELD_BYTES] {
    // SAFETY: all operations shuffle complete NEON register values.
    unsafe {
        let mut pairs = planes;
        for i in (0..FIELD_BYTES).step_by(2) {
            pairs[i] = vzip1q_u8(planes[i], planes[i + 1]);
            pairs[i + 1] = vzip2q_u8(planes[i], planes[i + 1]);
        }
        let mut quads = pairs;
        for i in (0..FIELD_BYTES).step_by(4) {
            for j in 0..2 {
                let a = vreinterpretq_u16_u8(pairs[i + j]);
                let b = vreinterpretq_u16_u8(pairs[i + 2 + j]);
                quads[i + 2 * j] = vreinterpretq_u8_u16(vzip1q_u16(a, b));
                quads[i + 2 * j + 1] = vreinterpretq_u8_u16(vzip2q_u16(a, b));
            }
        }
        let mut octets = quads;
        for i in (0..FIELD_BYTES).step_by(8) {
            for j in 0..4 {
                let a = vreinterpretq_u32_u8(quads[i + j]);
                let b = vreinterpretq_u32_u8(quads[i + 4 + j]);
                octets[i + 2 * j] = vreinterpretq_u8_u32(vzip1q_u32(a, b));
                octets[i + 2 * j + 1] = vreinterpretq_u8_u32(vzip2q_u32(a, b));
            }
        }
        let mut words = octets;
        for j in 0..8 {
            let a = vreinterpretq_u64_u8(octets[j]);
            let b = vreinterpretq_u64_u8(octets[8 + j]);
            words[2 * j] = vreinterpretq_u8_u64(vzip1q_u64(a, b));
            words[2 * j + 1] = vreinterpretq_u8_u64(vzip2q_u64(a, b));
        }
        words
    }
}

/// Each vector holds 16 successive columns for one byte of the field.
fn contract(masks: &[[u8; STRIPE_BITS]], maps: &[ByteTables], sums: &mut [F128], high: F128) {
    debug_assert_eq!(masks.len(), maps.len());
    debug_assert_eq!(sums.len(), STRIPE_BITS);
    // SAFETY: every mask chunk, table row, and field element occupies one
    // complete initialized vector. The nibble indices are in 0..16.
    unsafe {
        let nibble = vdupq_n_u8(15);
        for (stripe, sums) in sums.as_chunks_mut::<FIELD_BYTES>().0.iter_mut().enumerate() {
            let mut planes = [vdupq_n_u8(0); FIELD_BYTES];
            for (group, map) in masks.iter().zip(maps) {
                let input = vld1q_u8(group.as_ptr().add(stripe * FIELD_BYTES));
                let low = vandq_u8(input, nibble);
                let high = vshrq_n_u8::<4>(input);
                // Use fixed indices to keep all sixteen accumulators live.
                macro_rules! update {
                    ($($i:literal),+ $(,)?) => {$({
                        let table = vld1q_u8_x2(map[$i].as_ptr().cast());
                        let a = vqtbl1q_u8(table.0, low);
                        let b = vqtbl1q_u8(table.1, high);
                        #[cfg(target_feature = "sha3")]
                        { planes[$i] = veor3q_u8(planes[$i], a, b); }
                        #[cfg(not(target_feature = "sha3"))]
                        { planes[$i] = veorq_u8(planes[$i], veorq_u8(a, b)); }
                    })+};
                }
                update!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
            }
            for (sum, value) in sums.iter_mut().zip(transpose(planes)) {
                let value = vreinterpretq_u64_u8(value);
                let value = F128::new(vgetq_lane_u64::<0>(value), vgetq_lane_u64::<1>(value));
                *sum += high * value;
            }
        }
    }
}

pub(super) fn fold(bytes: &[u8], row_bytes: usize, eq: &SplitEqGhash) -> Vec<F128> {
    debug_assert!(row_bytes.is_multiple_of(STRIPE_BYTES));
    debug_assert!(eq.lo.len().is_multiple_of(ROWS_PER_MASK));
    let block_bytes = row_bytes * eq.lo.len();
    let group_bytes = row_bytes * ROWS_PER_MASK;
    debug_assert_eq!(bytes.len(), block_bytes * eq.hi.len());
    let maps: Vec<_> = eq.lo.chunks_exact(ROWS_PER_MASK).map(prepare).collect();
    let mut masks = vec![[0; STRIPE_BITS]; maps.len()];
    let mut sums = vec![F128::ZERO; row_bytes * 8];
    for (block, &high) in bytes.chunks_exact(block_bytes).zip(&eq.hi) {
        if high.is_zero() {
            continue;
        }
        for (stripe, sums) in sums.chunks_exact_mut(STRIPE_BITS).enumerate() {
            let start = STRIPE_BYTES * stripe;
            for (group, out) in block.chunks_exact(group_bytes).zip(&mut masks) {
                let words = std::array::from_fn(|row| {
                    let offset = row * row_bytes + start;
                    u64::from_le_bytes(group[offset..offset + STRIPE_BYTES].try_into().unwrap())
                });
                *out = super::super::transpose_sample_stripe(&words);
            }
            contract(&masks, &maps, sums, high);
        }
    }
    sums
}
