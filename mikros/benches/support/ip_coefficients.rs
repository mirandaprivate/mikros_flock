//! Compute the packed Laurent correlation over an actual binary subfield.

use flock_field::{F128, F256Unreduced};
use mikros_permutation::field::{FastField, from_raw, raw};
use rayon::prelude::*;

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
#[path = "ip_coefficients/aarch64.rs"]
mod aarch64;

// Double each digit's stride so products of the original digits fit without
// overlap. The result always has room for 64 source bits plus their padding.
#[inline]
fn spread<const B: usize>(word: u64) -> F128 {
    let mut x = u128::from(word);
    if B <= 32 {
        x = (x | x << 32) & 0x0000_0000_ffff_ffff_0000_0000_ffff_ffff;
    }
    if B <= 16 {
        x = (x | x << 16) & 0x0000_ffff_0000_ffff_0000_ffff_0000_ffff;
    }
    if B <= 8 {
        x = (x | x << 8) & 0x00ff_00ff_00ff_00ff_00ff_00ff_00ff_00ff;
    }
    if B <= 4 {
        x = (x | x << 4) & 0x0f0f_0f0f_0f0f_0f0f_0f0f_0f0f_0f0f_0f0f;
    }
    if B <= 2 {
        x = (x | x << 2) & 0x3333_3333_3333_3333_3333_3333_3333_3333;
    }
    from_raw(x)
}

#[inline]
fn swap_groups(x: u128, mask: u128, shift: usize) -> u128 {
    ((x & mask) << shift) | ((x >> shift) & mask)
}

#[inline]
fn reverse_columns<const B: usize>(word: F128) -> F128 {
    let word = raw(word);
    let reversed = match B {
        2 => swap_groups(word.reverse_bits(), u128::MAX / 3, 1),
        4 => swap_groups(
            swap_groups(word.reverse_bits(), u128::MAX / 3, 1),
            u128::MAX / 5,
            2,
        ),
        8 => word.swap_bytes(),
        16 => swap_groups(word.swap_bytes(), u128::MAX / 257, 8),
        32 => swap_groups(
            swap_groups(word.swap_bytes(), u128::MAX / 257, 8),
            u128::MAX / 65537,
            16,
        ),
        64 => word.rotate_left(64),
        _ => unreachable!("supported packed widths"),
    };
    from_raw(reversed)
}

fn add(mut a: [F256Unreduced; 3], b: [F256Unreduced; 3]) -> [F256Unreduced; 3] {
    for (a, b) in a.iter_mut().zip(b) {
        *a ^= b;
    }
    a
}

fn accumulate_scalar<const B: usize>(a: &[F128], b: &[F128]) -> [F256Unreduced; 3] {
    let mut sum = [F256Unreduced::ZERO; 3];
    for (&a, &b) in a.iter().zip(b) {
        let b = reverse_columns::<B>(b);
        let (a0, a1) = (spread::<B>(a.lo), spread::<B>(a.hi));
        let (b0, b1) = (spread::<B>(b.lo), spread::<B>(b.hi));
        sum[0] ^= a0.mul_unreduced(b0);
        sum[1] ^= (a0 + a1).mul_unreduced(b0 + b1);
        sum[2] ^= a1.mul_unreduced(b1);
    }
    sum
}

fn accumulate<const B: usize>(a: &[F128], b: &[F128]) -> [F256Unreduced; 3] {
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    if B >= 32 {
        return aarch64::accumulate::<B>(a, b);
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "gfni",
        target_feature = "vpclmulqdq"
    ))]
    {
        let bulk = a.len() / 4 * 4;
        let (a, a_tail) = a.split_at(bulk);
        let (b, b_tail) = b.split_at(bulk);
        // SAFETY: This build enables the native features. Both inputs have
        // the same size and contain complete groups of four F128 words.
        let native = unsafe {
            if B == 64 {
                avx512::accumulate64(a, b)
            } else {
                avx512::accumulate::<B>(a, b)
            }
        };
        return add(native, accumulate_scalar::<B>(a_tail, b_tail));
    }
    #[cfg(not(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "gfni",
        target_feature = "vpclmulqdq"
    )))]
    accumulate_scalar::<B>(a, b)
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
mod avx512 {
    use super::{F128, F256Unreduced};
    use std::arch::x86_64::*;

    const fn reverse_bytes<const B: usize>() -> [u8; 64] {
        let mut table = [0; 64];
        let bytes = if B < 8 { 1 } else { B / 8 };
        let mut i = 0;
        while i < 64 {
            let j = i % 16;
            table[i] = (16 - bytes - j / bytes * bytes + j % bytes) as u8;
            i += 1;
        }
        table
    }

    const fn reverse_bits_matrix<const B: usize>() -> i64 {
        let mut matrix = 0;
        let mut i = 0;
        while i < 8 {
            // Preserve each digit's low bits while reversing digit order.
            matrix |= 1u64 << ((7 - i) * 8 + (i ^ (8 - B)));
            i += 1;
        }
        matrix as i64
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn spread<const B: usize, const SHUFFLE: i32>(word: __m512i) -> __m512i {
        let mut x = _mm512_and_si512(
            _mm512_shuffle_epi32::<SHUFFLE>(word),
            _mm512_set1_epi64(0xffff_ffff),
        );
        macro_rules! widen {
            ($width:literal, $mask:literal) => {
                if B <= $width {
                    x = _mm512_and_si512(
                        _mm512_or_si512(x, _mm512_slli_epi64::<$width>(x)),
                        _mm512_set1_epi64($mask),
                    );
                }
            };
        }
        widen!(16, 0x0000_ffff_0000_ffff);
        widen!(8, 0x00ff_00ff_00ff_00ff);
        widen!(4, 0x0f0f_0f0f_0f0f_0f0f);
        widen!(2, 0x3333_3333_3333_3333);
        x
    }

    // Keep the three schoolbook products unreduced across all rows. Recombine
    // their cross term and the 128-bit halves only once per chunk.
    #[inline]
    #[target_feature(enable = "avx512f,vpclmulqdq")]
    fn accumulate128(sums: &mut [__m512i; 3], a: __m512i, b: __m512i) {
        let products = [
            _mm512_clmulepi64_epi128::<0x00>(a, b),
            _mm512_clmulepi64_epi128::<0x11>(a, b),
            _mm512_clmulepi64_epi128::<0x00>(
                _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a)),
                _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b)),
            ),
        ];
        for (sum, product) in sums.iter_mut().zip(products) {
            *sum = _mm512_xor_si512(*sum, product);
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn fold(sum: __m512i) -> [u64; 2] {
        // SAFETY: The packed integer vector has four complete 128-bit lanes.
        let lanes: [[u64; 2]; 4] = unsafe { std::mem::transmute(sum) };
        lanes
            .into_iter()
            .fold([0; 2], |[x, y], [a, b]| [x ^ a, y ^ b])
    }

    #[target_feature(enable = "avx512f,avx512bw,gfni,vpclmulqdq")]
    pub(super) fn accumulate<const B: usize>(a: &[F128], b: &[F128]) -> [F256Unreduced; 3] {
        // SAFETY: The byte index table contains one complete vector.
        let indexes = unsafe { _mm512_loadu_si512(const { reverse_bytes::<B>() }.as_ptr().cast()) };
        let mut sums = [[_mm512_setzero_si512(); 3]; 3];
        for (a, b) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
            // SAFETY: Each chunk owns four initialized, contiguous F128s.
            let (a, b) = unsafe {
                (
                    _mm512_loadu_si512(a.as_ptr().cast()),
                    _mm512_loadu_si512(b.as_ptr().cast()),
                )
            };
            let mut b = _mm512_shuffle_epi8(b, indexes);
            if B < 8 {
                let matrix = _mm512_set1_epi64(const { reverse_bits_matrix::<B>() });
                b = _mm512_gf2p8affine_epi64_epi8::<0>(b, matrix);
            }
            let a0 = spread::<B, 0x50>(a);
            let a1 = spread::<B, 0xfa>(a);
            let b0 = spread::<B, 0x50>(b);
            let b1 = spread::<B, 0xfa>(b);
            accumulate128(&mut sums[0], a0, b0);
            accumulate128(
                &mut sums[1],
                _mm512_xor_si512(a0, a1),
                _mm512_xor_si512(b0, b1),
            );
            accumulate128(&mut sums[2], a1, b1);
        }
        sums.map(|[ll, hh, mixed]| {
            let [r0, lo] = fold(ll);
            let [hi, r3] = fold(hh);
            let [mixed_lo, mixed_hi] = fold(mixed);
            F256Unreduced {
                r0,
                r1: lo ^ mixed_lo ^ r0 ^ hi,
                r2: hi ^ mixed_hi ^ lo ^ r3,
                r3,
            }
        })
    }

    #[target_feature(enable = "avx512f,vpclmulqdq")]
    pub(super) fn accumulate64(a: &[F128], b: &[F128]) -> [F256Unreduced; 3] {
        let mut sums = [_mm512_setzero_si512(); 3];
        for (a, b) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
            // SAFETY: Each input chunk is exactly one vector.
            let (a, b) = unsafe {
                (
                    _mm512_loadu_si512(a.as_ptr().cast()),
                    _mm512_loadu_si512(b.as_ptr().cast()),
                )
            };
            let products = [
                _mm512_clmulepi64_epi128::<0x10>(a, b),
                _mm512_clmulepi64_epi128::<0x00>(
                    _mm512_xor_si512(a, _mm512_shuffle_epi32::<0x4e>(a)),
                    _mm512_xor_si512(b, _mm512_shuffle_epi32::<0x4e>(b)),
                ),
                _mm512_clmulepi64_epi128::<0x01>(a, b),
            ];
            for (sum, product) in sums.iter_mut().zip(products) {
                *sum = _mm512_xor_si512(*sum, product);
            }
        }
        sums.map(|sum| {
            let [r0, r1] = fold(sum);
            F256Unreduced {
                r0,
                r1,
                r2: 0,
                r3: 0,
            }
        })
    }
}

fn coefficients<const B: usize, const NATIVE: bool>(
    a: &[F128],
    b: &[F128],
    field: &FastField,
) -> Vec<u128> {
    let accumulate = |a: &[F128], b: &[F128]| {
        if NATIVE {
            accumulate::<B>(a, b)
        } else {
            accumulate_scalar::<B>(a, b)
        }
    };
    let [lo, mut cross, hi] = if rayon::current_num_threads() == 1 {
        accumulate(a, b)
    } else {
        a.par_chunks(4096)
            .zip(b.par_chunks(4096))
            .map(|(a, b)| accumulate(a, b))
            .reduce(|| [F256Unreduced::ZERO; 3], add)
    };
    // Karatsuba reconstructs an unreduced 512-bit product. All three
    // accumulations commute with extraction and base-field reduction.
    cross ^= lo;
    cross ^= hi;
    let limbs = [
        lo.r0,
        lo.r1,
        lo.r2 ^ cross.r0,
        lo.r3 ^ cross.r1,
        hi.r0 ^ cross.r2,
        hi.r1 ^ cross.r3,
        hi.r2,
        hi.r3,
    ];
    let mask = field.base.mask();
    let high_factor = field.multiply(1 << (B - 1), 2);
    (0..(256 / B - 1))
        .map(|degree| {
            let bit = degree * 2 * B;
            let coefficient = if B == 64 {
                u128::from(limbs[bit / 64]) | (u128::from(limbs[bit / 64 + 1]) << 64)
            } else {
                (u128::from(limbs[bit / 64]) >> (bit % 64)) & ((1u128 << (2 * B)) - 1)
            };
            (coefficient & mask) ^ field.multiply(coefficient >> B, high_factor)
        })
        .collect()
}

/// Laurent coefficients ordered from exponent -(κ-1) to κ-1.
pub fn correlate(a: &[F128], b: &[F128], field: &FastField) -> Vec<u128> {
    assert_eq!(a.len(), b.len());
    if std::env::var_os("MIKROS_IP_REFERENCE_COEFFICIENTS").is_some() {
        correlate_with::<false>(a, b, field)
    } else {
        correlate_with::<true>(a, b, field)
    }
}

fn correlate_with<const NATIVE: bool>(a: &[F128], b: &[F128], field: &FastField) -> Vec<u128> {
    match field.base.bits {
        2 => coefficients::<2, NATIVE>(a, b, field),
        4 => coefficients::<4, NATIVE>(a, b, field),
        8 => coefficients::<8, NATIVE>(a, b, field),
        16 => coefficients::<16, NATIVE>(a, b, field),
        32 => coefficients::<32, NATIVE>(a, b, field),
        64 => coefficients::<64, NATIVE>(a, b, field),
        _ => unreachable!("use the binary or the native F128 IP"),
    }
}
