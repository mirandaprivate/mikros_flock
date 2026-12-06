//! Interleave two K32 coordinate products in the even and odd bits of PMULL.

use core::arch::aarch64::*;
use core::mem::transmute;

pub(in crate::packed) struct EvenOddWeights(Vec<[u64; 2]>);

impl EvenOddWeights {
    pub(in crate::packed) fn new(weights: &[[u32; 4]]) -> Self {
        // SAFETY: this module requires NEON, little-endian lanes, and PMULL.
        // Each weight load reads a full four-coordinate row.
        unsafe {
            Self(
                weights
                    .iter()
                    .map(|weight| {
                        let bytes = vreinterpretq_p8_u8(vld1q_u8(weight.as_ptr().cast()));
                        let low = vget_low_p8(bytes);
                        let a = vreinterpretq_u64_p16(vmull_p8(low, low));
                        let b = vreinterpretq_u64_p16(vmull_high_p8(bytes, bytes));
                        let even = vzip1q_u64(a, b);
                        let odd = vzip2q_u64(a, b);
                        transmute::<uint64x2_t, [u64; 2]>(veorq_u64(even, vshlq_n_u64::<1>(odd)))
                    })
                    .collect(),
            )
        }
    }
}

// For a coefficient a and a pair of weights w0 and w1, multiply
// a(X)^2 by w0(X)^2 + X*w1(X)^2. The even and odd output bits contain
// the complete unreduced products a*w0 and a*w1, respectively.
type ColumnDot = [uint64x2_t; 2];

#[inline(always)]
unsafe fn add_columns(
    [a, b]: &mut [ColumnDot; 2],
    squares: uint64x2_t,
    weights: uint64x2_t,
    swapped: uint64x2_t,
) {
    // SAFETY: all lanes are initialized and the enclosing module requires PMULL.
    unsafe {
        let low = vgetq_lane_u64::<0>(squares);
        let both = vreinterpretq_p64_u64(squares);
        let p00 = vmull_p64(low, vgetq_lane_u64::<0>(weights));
        let p01 = vmull_p64(low, vgetq_lane_u64::<0>(swapped));
        let p10 = vmull_high_p64(both, vreinterpretq_p64_u64(swapped));
        let p11 = vmull_high_p64(both, vreinterpretq_p64_u64(weights));
        a[0] = veorq_u64(a[0], transmute::<u128, uint64x2_t>(p00));
        a[1] = veorq_u64(a[1], transmute::<u128, uint64x2_t>(p01));
        b[0] = veorq_u64(b[0], transmute::<u128, uint64x2_t>(p10));
        b[1] = veorq_u64(b[1], transmute::<u128, uint64x2_t>(p11));
    }
}

/// Compact the even bits of a 128-bit polynomial back into a u64.
fn compact_even(mut value: u128) -> u64 {
    value &= 0x5555_5555_5555_5555_5555_5555_5555_5555;
    value = (value | (value >> 1)) & 0x3333_3333_3333_3333_3333_3333_3333_3333;
    value = (value | (value >> 2)) & 0x0f0f_0f0f_0f0f_0f0f_0f0f_0f0f_0f0f_0f0f;
    value = (value | (value >> 4)) & 0x00ff_00ff_00ff_00ff_00ff_00ff_00ff_00ff;
    value = (value | (value >> 8)) & 0x0000_ffff_0000_ffff_0000_ffff_0000_ffff;
    value = (value | (value >> 16)) & 0x0000_0000_ffff_ffff_0000_0000_ffff_ffff;
    (value | (value >> 32)) as u64
}

fn recover([lo, hi]: ColumnDot) -> [u64; 4] {
    // SAFETY: every vector contains one initialized little-endian polynomial.
    let (lo, hi) = unsafe {
        (
            transmute::<uint64x2_t, u128>(lo),
            transmute::<uint64x2_t, u128>(hi),
        )
    };
    [
        compact_even(lo),
        compact_even(lo >> 1),
        compact_even(hi),
        compact_even(hi >> 1),
    ]
}

fn accumulate<const PAIRS: usize, const START: usize>(
    rows: &[[u8; 64]],
    weights: &EvenOddWeights,
) -> [[[[u64; 4]; 2]; PAIRS]; 2] {
    assert!(PAIRS == 1 || PAIRS == 2);
    assert!(START + 8 * PAIRS <= 32);
    // SAFETY: each row pair contains two complete 32-byte parity rows, and
    // each 8-byte group contains two u32 columns to square in one PMULL8.
    unsafe {
        let mut sums = [[[[vdupq_n_u64(0); 2]; 2]; PAIRS]; 2];
        for (rows, w) in rows.iter().zip(&weights.0) {
            let w = vld1q_u64(w.as_ptr());
            let swapped = vextq_u64::<1>(w, w);
            for (row, cols) in rows.as_chunks::<32>().0.iter().zip(&mut sums) {
                let ptr = row.as_ptr().add(START);
                if PAIRS == 2 {
                    let words = vreinterpretq_p8_u8(vld1q_u8(ptr));
                    let low = vget_low_p8(words);
                    let a = vreinterpretq_u64_p16(vmull_p8(low, low));
                    let b = vreinterpretq_u64_p16(vmull_high_p8(words, words));
                    add_columns(&mut cols[0], a, w, swapped);
                    add_columns(&mut cols[1], b, w, swapped);
                } else {
                    let words = vreinterpret_p8_u8(vld1_u8(ptr));
                    let a = vreinterpretq_u64_p16(vmull_p8(words, words));
                    add_columns(&mut cols[0], a, w, swapped);
                }
            }
        }
        sums.map(|parity| parity.map(|pair| pair.map(recover)))
    }
}

pub(in crate::packed) fn first_six_by_parity(
    bytes: &[u8],
    weights: &EvenOddWeights,
) -> [[[u64; 4]; 6]; 2] {
    let (rows, tail) = bytes.as_chunks::<64>();
    assert!(tail.is_empty() && rows.len() == weights.0.len());
    let head = accumulate::<2, 0>(rows, weights);
    let tail = accumulate::<1, 16>(rows, weights);
    std::array::from_fn(|parity| {
        let [[a, b], [c, d]] = head[parity];
        let [[e, f]] = tail[parity];
        [a, b, c, d, e, f]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn product(a: u32, mut b: u32) -> u64 {
        let mut out = 0;
        while b != 0 {
            out ^= u64::from(a) << b.trailing_zeros();
            b &= b - 1;
        }
        out
    }

    #[test]
    fn even_odd_columns_match_scalar_coordinate_dots() {
        let mut seed = 0x740b_7e58_5a37_b297u64;
        let mut random_word = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u32
        };
        for count in [0, 1, 7, 64, 129] {
            let weights: Vec<[u32; 4]> = (0..count)
                .map(|i| {
                    std::array::from_fn(|j| {
                        if i == 0 {
                            [u32::MAX, 0, 1, 1 << 31][j]
                        } else {
                            random_word()
                        }
                    })
                })
                .collect();
            let values: Vec<[u32; 16]> = (0..count)
                .map(|_| std::array::from_fn(|_| random_word()))
                .collect();
            let mut bytes = vec![0xff];
            bytes.extend(values.iter().flatten().flat_map(|word| word.to_le_bytes()));
            let mut expected = [[[0; 4]; 6]; 2];
            for (rows, weight) in values.iter().zip(&weights) {
                for (parity, out) in expected.iter_mut().enumerate() {
                    for (column, sums) in out.iter_mut().enumerate() {
                        for (sum, &w) in sums.iter_mut().zip(weight) {
                            *sum ^= product(rows[8 * parity + column], w);
                        }
                    }
                }
            }
            assert_eq!(
                first_six_by_parity(&bytes[1..], &EvenOddWeights::new(&weights)),
                expected
            );
        }
    }
}
