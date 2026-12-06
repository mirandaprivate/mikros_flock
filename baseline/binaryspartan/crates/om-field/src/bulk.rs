//! Slice kernels for consecutive polynomial-basis field elements.

use crate::{K, U256};

#[cfg(all(feature = "simd", target_arch = "x86_64"))]
mod x86_64;

/// Whether this build includes the optional x86 bulk kernels.
pub const SIMD_ENABLED: bool = cfg!(all(feature = "simd", target_arch = "x86_64"));

/// Widest enabled carry-less path for bulk inputs.
pub fn backend() -> &'static str {
    #[cfg(all(feature = "simd", target_arch = "x86_64"))]
    {
        return x86_64::backend();
    }
    #[cfg(not(all(feature = "simd", target_arch = "x86_64")))]
    "scalar"
}

/// Bind the low bit of the index, writing the resulting values to the first
/// half of `table`. The caller can truncate or compact the original buffer.
pub fn bind_low_in_place(table: &mut [K], r: K) {
    assert!(table.len().is_multiple_of(2));
    #[cfg(all(feature = "simd", target_arch = "x86_64"))]
    if table.len() >= 8 && x86_64::bind_low_in_place(table, r) {
        return;
    }
    bind_low_scalar(table, r);
}

fn bind_low_scalar(table: &mut [K], r: K) {
    for i in 0..table.len() / 2 {
        let (lo, hi) = (table[2 * i], table[2 * i + 1]);
        table[i] = lo + r * (lo + hi);
    }
}

/// Compute the unreduced sums of the even, odd, and pair-difference products.
/// Each slice is in low-bit-first order, as in the degree-two sum-check.
pub fn paired_dot_sums(a: &[K], b: &[K]) -> [U256; 3] {
    assert_eq!(a.len(), b.len());
    assert!(a.len().is_multiple_of(2));
    #[cfg(all(feature = "simd", target_arch = "x86_64"))]
    if a.len() >= 8
        && let Some(products) = x86_64::paired_dot_sums(a, b)
    {
        return products;
    }
    paired_dot_sums_scalar(a, b)
}

fn paired_dot_sums_scalar(a: &[K], b: &[K]) -> [U256; 3] {
    let mut result = [U256::ZERO; 3];
    for (a, b) in a.chunks_exact(2).zip(b.chunks_exact(2)) {
        result[0] += a[0].clmul(b[0]);
        result[1] += a[1].clmul(b[1]);
        result[2] += (a[0] + a[1]).clmul(b[0] + b[1]);
    }
    result
}

/// Apply a layer of additive NTT butterflies to corresponding values.
/// For each pair, first add the scaled high value to the low value, then
/// add the updated low value to the high value.
pub fn additive_butterfly(low: &mut [K], high: &mut [K], twiddle: K) {
    assert_eq!(low.len(), high.len());
    if twiddle.is_zero() {
        for (&l, h) in low.iter().zip(high) {
            *h += l;
        }
        return;
    }
    #[cfg(all(feature = "simd", target_arch = "x86_64"))]
    if low.len() >= 8 && x86_64::additive_butterfly(low, high, twiddle) {
        return;
    }
    additive_butterfly_scalar(low, high, twiddle);
}

fn additive_butterfly_scalar(low: &mut [K], high: &mut [K], twiddle: K) {
    for (l, h) in low.iter_mut().zip(high) {
        *l += twiddle * *h;
        *h += *l;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_matches_scalar_with_offset_and_tails() {
        let values = |mut s: u128| -> Vec<K> {
            (0..85)
                .map(|_| {
                    s ^= s << 23;
                    s ^= s >> 17;
                    s ^= s << 26;
                    K::from_u128(s)
                })
                .collect()
        };
        let a = values(0x0d80_34ab_2bd0_818c_ae2d_d335_8050_2021);
        let b = values(0x9348_67ab_2110_481c_9512_69b8_4051_fe21);
        for len in (0..=80).step_by(2) {
            let a = &a[1..1 + len];
            let b = &b[1..1 + len];
            assert_eq!(paired_dot_sums(a, b), paired_dot_sums_scalar(a, b));
            for r in [
                K::ZERO,
                K::ONE,
                K::X,
                K::from_u128(u128::MAX),
                K::from_u128(0xa15ef),
            ] {
                let (mut actual, mut expected) = (a.to_vec(), a.to_vec());
                bind_low_in_place(&mut actual, r);
                bind_low_scalar(&mut expected, r);
                assert_eq!(&actual[..len / 2], &expected[..len / 2]);
                let (mut low, mut high) = (a.to_vec(), b.to_vec());
                let (mut ref_lo, mut ref_hi) = (a.to_vec(), b.to_vec());
                additive_butterfly(&mut low, &mut high, r);
                additive_butterfly_scalar(&mut ref_lo, &mut ref_hi, r);
                assert_eq!((low, high), (ref_lo, ref_hi));
            }
        }
    }
}
