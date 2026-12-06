use flock_field::F128;
use std::arch::x86_64::*;

type Products = [[u128; 2]; 5];

pub(super) fn block(
    leaves: &[u8],
    parents: Option<&[u8]>,
    weights: &[[u64; 2]],
) -> (Products, Products) {
    assert_eq!(weights.len() % 4, 0);
    assert_eq!(leaves.len(), 32 * weights.len());
    // SAFETY: the build enables the instructions, and each vector load reads
    // exactly half of a four-row tile, or its four low weights.
    unsafe {
        if let Some(parents) = parents {
            assert_eq!(parents.len(), leaves.len());
            aggregate::<true>(leaves, parents, weights)
        } else {
            aggregate::<false>(leaves, &[], weights)
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,vpclmulqdq")]
fn accumulate<const HIGH: bool>(sums: &mut [__m512i; 2], values: __m512i, weights: __m512i) {
    let [lo, hi] = if HIGH {
        [
            _mm512_clmulepi64_epi128::<0x01>(values, weights),
            _mm512_clmulepi64_epi128::<0x11>(values, weights),
        ]
    } else {
        [
            _mm512_clmulepi64_epi128::<0x00>(values, weights),
            _mm512_clmulepi64_epi128::<0x10>(values, weights),
        ]
    };
    sums[0] = _mm512_xor_si512(sums[0], lo);
    sums[1] = _mm512_xor_si512(sums[1], hi);
}

/// Accumulate the two products and the slope product in the K64 tower.
#[target_feature(enable = "avx512f,vpclmulqdq")]
pub(super) fn hadamard<const OUTPUT: bool>(
    a: &[F128],
    b: &[F128],
    c: &[F128],
    weights: &[[u64; 2]],
) -> ([[u128; 2]; 5], [[u128; 2]; 3]) {
    let zero = _mm512_setzero_si512();
    let mut low = [[zero; 2]; 5];
    let mut high = [[zero; 2]; 3];
    for (tile, ((a, b), weights)) in a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .zip(weights.as_chunks::<4>().0)
        .enumerate()
    {
        // SAFETY: Each array holds four complete 128-bit words. F128
        // stores its low and high u64 coordinates contiguously.
        let (a, b, weights) = unsafe {
            (
                _mm512_loadu_si512(a.as_ptr().cast()),
                _mm512_loadu_si512(b.as_ptr().cast()),
                _mm512_loadu_si512(weights.as_ptr().cast()),
            )
        };
        let slope_a = _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a));
        let slope_b = _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b));
        let products = [
            _mm512_clmulepi64_epi128::<0x00>(a, b),
            _mm512_clmulepi64_epi128::<0x11>(a, b),
            _mm512_clmulepi64_epi128::<0x00>(slope_a, slope_b),
        ];
        for ((low_sum, high_sum), product) in low.iter_mut().zip(&mut high).zip(products) {
            accumulate::<false>(low_sum, product, weights);
            accumulate::<true>(high_sum, product, weights);
        }
        if OUTPUT {
            let c = &c.as_chunks::<4>().0[tile];
            // SAFETY: Each complete C tile contains four initialized rows.
            let c = unsafe { _mm512_loadu_si512(c.as_ptr().cast()) };
            accumulate::<false>(&mut low[3], c, weights);
            accumulate::<true>(&mut low[4], c, weights);
        }
    }
    (
        low.map(|pair| pair.map(fold)),
        high.map(|pair| pair.map(fold)),
    )
}

#[target_feature(enable = "avx512f,vpclmulqdq")]
fn aggregate<const PREPARED: bool>(
    leaves: &[u8],
    parents: &[u8],
    weights: &[[u64; 2]],
) -> (Products, Products) {
    let zero = _mm512_setzero_si512();
    let mut sums = [[zero; 2]; 5];
    let mut high = [[zero; 2]; 5];
    let first = _mm512_setr_epi64(0, 1, 4, 5, 8, 9, 12, 13);
    let second = _mm512_setr_epi64(2, 3, 6, 7, 10, 11, 14, 15);
    for (tile, (leaves, weights)) in leaves
        .as_chunks::<128>()
        .0
        .iter()
        .zip(weights.as_chunks::<4>().0)
        .enumerate()
    {
        // SAFETY: the slices above contain four complete 32-byte leaf rows
        // and four complete pairs of K64 weight coordinates. When PREPARED,
        // the matching parent tile also has four complete rows.
        unsafe {
            let ab01 = _mm512_loadu_si512(leaves.as_ptr().cast());
            let ab23 = _mm512_loadu_si512(leaves.as_ptr().add(64).cast());
            let weight = _mm512_loadu_si512(weights.as_ptr().cast());
            let a = _mm512_permutex2var_epi64(ab01, first, ab23);
            let b = _mm512_permutex2var_epi64(ab01, second, ab23);
            if PREPARED {
                let ptr = parents.as_ptr().add(128 * tile);
                let p01 = _mm512_loadu_si512(ptr.cast());
                let p23 = _mm512_loadu_si512(ptr.add(64).cast());
                let left = _mm512_permutex2var_epi64(p01, first, p23);
                let right = _mm512_permutex2var_epi64(p01, second, p23);
                accumulate::<false>(&mut sums[0], left, weight);
                accumulate::<true>(&mut sums[1], left, weight);
                accumulate::<false>(&mut sums[2], right, weight);
                accumulate::<true>(&mut sums[3], right, weight);
            } else {
                let product0 = _mm512_clmulepi64_epi128::<0x00>(a, b);
                let product1 = _mm512_clmulepi64_epi128::<0x11>(a, b);
                let linear = _mm512_xor_si512(a, b);
                accumulate::<false>(&mut sums[0], product0, weight);
                accumulate::<true>(&mut high[0], product0, weight);
                accumulate::<false>(&mut sums[1], linear, weight);
                accumulate::<false>(&mut sums[2], product1, weight);
                accumulate::<true>(&mut high[2], product1, weight);
                accumulate::<true>(&mut sums[3], linear, weight);
            }
            let slope_a = _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a));
            let slope_b = _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b));
            let quotient = _mm512_clmulepi64_epi128::<0x00>(slope_a, slope_b);
            // The high half represents a polynomial shifted by X^64.
            // K64 reduction is linear, so apply the shift once per block.
            accumulate::<false>(&mut sums[4], quotient, weight);
            accumulate::<true>(&mut high[4], quotient, weight);
        }
    }
    (
        sums.map(|pair| pair.map(fold)),
        high.map(|pair| pair.map(fold)),
    )
}

fn fold(sum: __m512i) -> u128 {
    // SAFETY: __m512i and [u128; 4] have the same size. All bit patterns
    // produced by XOR and CLMUL are valid in the destination.
    let [a, b, c, d]: [u128; 4] = unsafe { std::mem::transmute(sum) };
    a ^ b ^ c ^ d
}
