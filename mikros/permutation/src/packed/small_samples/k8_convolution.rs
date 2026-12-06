//! Fixed-size unreduced Karatsuba for K8 supplementary cosets.

use core::arch::aarch64::*;
use flock_field::gf2_8::neon::gf8_reduce_vec16;

use super::{CosetPlan, Polys};
#[cfg(target_endian = "little")]
use super::{FastField, convolve_bytes};
#[cfg(target_endian = "little")]
use rayon::prelude::*;

type RawProduct = [uint8x16_t; 2];
const LANES: usize = 16;

/// The carry correction is a binary-linear map from one byte to one byte.
/// Two NEON nibble lookups implement the map for every product lane.
#[cfg(target_endian = "little")]
#[inline(always)]
pub(in crate::packed) unsafe fn reduce_tbl(low: uint8x16_t, high: uint8x16_t) -> uint8x16_t {
    const fn correction_table(offset: u32) -> [u8; 16] {
        let mut table = [0; 16];
        let mut i = 0;
        while i < table.len() {
            let mut value = (i as u16) << (8 + offset);
            let mut bit = 8 + offset + 3;
            loop {
                if value & (1 << bit) != 0 {
                    value ^= 0x11b << (bit - 8);
                }
                if bit == 8 {
                    break;
                }
                bit -= 1;
            }
            table[i] = value as u8;
            i += 1;
        }
        table
    }
    static LO: [u8; 16] = correction_table(0);
    static HI: [u8; 16] = correction_table(4);
    // SAFETY: the lookup indices range from 0 to 15 and both tables have
    // exactly sixteen entries. The source vectors contain whole products.
    unsafe {
        let ls = vuzp1q_u8(low, high);
        let ms = vuzp2q_u8(low, high);
        let lo = vqtbl1q_u8(vld1q_u8(LO.as_ptr()), vandq_u8(ms, vdupq_n_u8(15)));
        let hi = vqtbl1q_u8(vld1q_u8(HI.as_ptr()), vshrq_n_u8::<4>(ms));
        #[cfg(target_feature = "sha3")]
        {
            veor3q_u8(ls, lo, hi)
        }
        #[cfg(not(target_feature = "sha3"))]
        {
            veorq_u8(ls, veorq_u8(lo, hi))
        }
    }
}

#[cfg(all(test, target_endian = "little"))]
#[test]
fn k8_tbl_reduces_all_polynomials() {
    // Check every 16-bit polynomial, including degrees beyond products.
    unsafe {
        for i in (0..=u16::MAX).step_by(LANES) {
            let input: [u16; LANES] = std::array::from_fn(|j| i + j as u16);
            let a = vld1q_u8(input.as_ptr().cast());
            let b = vld1q_u8(input.as_ptr().add(8).cast());
            let result = reduce_tbl(a, b);
            let got = core::mem::transmute::<uint8x16_t, [u8; LANES]>(result);
            let expected = input.map(|mut v| {
                for bit in (8..16).rev() {
                    if v & (1 << bit) != 0 {
                        v ^= 0x11b << (bit - 8);
                    }
                }
                v as u8
            });
            assert_eq!(got, expected);
        }
    }
}

#[inline(always)]
fn mul(a: uint8x16_t, b: uint8x16_t) -> RawProduct {
    // SAFETY: these operations require baseline NEON. The product preserves
    // all sixteen unreduced GF256 lanes.
    unsafe {
        [
            vreinterpretq_u8_p16(vmull_p8(
                vreinterpret_p8_u8(vget_low_u8(a)),
                vreinterpret_p8_u8(vget_low_u8(b)),
            )),
            vreinterpretq_u8_p16(vmull_p8(
                vreinterpret_p8_u8(vget_high_u8(a)),
                vreinterpret_p8_u8(vget_high_u8(b)),
            )),
        ]
    }
}

#[inline(always)]
fn xor(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
    // SAFETY: XOR only operates on initialized NEON values.
    unsafe { veorq_u8(a, b) }
}

#[inline(always)]
fn add(a: RawProduct, b: RawProduct) -> RawProduct {
    [xor(a[0], b[0]), xor(a[1], b[1])]
}

#[inline(always)]
fn zero() -> RawProduct {
    // SAFETY: baseline NEON initializes all byte lanes.
    [unsafe { vdupq_n_u8(0) }; 2]
}

#[inline(always)]
fn merge<const HALF: usize, const COUNT: usize>(
    low: [RawProduct; HALF],
    high: [RawProduct; HALF],
    cross: [RawProduct; HALF],
) -> [RawProduct; COUNT] {
    debug_assert_eq!(COUNT, 2 * HALF);
    let mut out = [zero(); COUNT];
    out[..HALF].copy_from_slice(&low);
    out[HALF..].copy_from_slice(&high);
    for i in 0..HALF {
        out[i + HALF / 2] = add(out[i + HALF / 2], add(cross[i], add(low[i], high[i])));
    }
    out
}

#[inline(always)]
fn product1([a]: [uint8x16_t; 1], [b]: [uint8x16_t; 1]) -> [RawProduct; 2] {
    [mul(a, b), zero()]
}

macro_rules! larger_product {
    ($name:ident, $smaller:ident, $degree:literal, $half:literal, $count:literal) => {
        #[inline(always)]
        fn $name(a: [uint8x16_t; $degree], b: [uint8x16_t; $degree]) -> [RawProduct; $count] {
            let (a0, a1) = a.split_at($half);
            let (b0, b1) = b.split_at($half);
            let cross_a = std::array::from_fn(|i| xor(a0[i], a1[i]));
            let cross_b = std::array::from_fn(|i| xor(b0[i], b1[i]));
            merge(
                $smaller(a0.try_into().unwrap(), b0.try_into().unwrap()),
                $smaller(a1.try_into().unwrap(), b1.try_into().unwrap()),
                $smaller(cross_a, cross_b),
            )
        }
    };
}
larger_product!(product2, product1, 2, 1, 4);
larger_product!(product4, product2, 4, 2, 8);
larger_product!(product8, product4, 8, 4, 16);

#[inline]
fn interpolate<const DEGREE: usize>(
    prev: &Polys,
    row: usize,
    plan: &CosetPlan,
) -> [[uint8x16_t; DEGREE]; 2] {
    let stride = LANES * DEGREE;
    let start = 2 * row * stride;
    let (a, b) = prev.bytes[start..start + 2 * stride].split_at(stride);
    // SAFETY: every lookup reads one complete public interpolation map
    // entry. All source indices fit their exact coefficient windows.
    unsafe {
        let mut left = [vdupq_n_u8(0); DEGREE];
        let mut right = left;
        for (column, table) in plan.maps.iter().enumerate() {
            let table = table.as_ptr();
            for i in 0..DEGREE {
                let offset = column * DEGREE + i;
                left[i] = veorq_u8(left[i], vld1q_u8(table.add(a[offset] as usize).cast()));
                right[i] = veorq_u8(right[i], vld1q_u8(table.add(b[offset] as usize).cast()));
            }
        }
        [left, right]
    }
}

#[inline(always)]
pub(super) fn short_products<const DEGREE: usize, const RETAINED: usize>(
    prev: &Polys,
    row: usize,
    plan: &CosetPlan,
) -> [uint8x16_t; RETAINED] {
    debug_assert_eq!(RETAINED, 2 * DEGREE - 1);
    let [a, b] = interpolate::<DEGREE>(prev, row, plan);
    let raw: [RawProduct; RETAINED] = match DEGREE {
        1 => {
            let raw = product1([a[0]], [b[0]]);
            std::array::from_fn(|i| raw[i])
        }
        2 => {
            let raw = product2([a[0], a[1]], [b[0], b[1]]);
            std::array::from_fn(|i| raw[i])
        }
        _ => unreachable!("K8 short products have degree one or two"),
    };
    std::array::from_fn(|i| {
        let [lo, hi] = raw[i];
        // SAFETY: every unreduced lane comes from complete byte coefficients.
        let coefficient = unsafe {
            #[cfg(target_endian = "little")]
            {
                reduce_tbl(lo, hi)
            }
            #[cfg(not(target_endian = "little"))]
            {
                gf8_reduce_vec16(lo, hi)
            }
        };
        if i >= DEGREE {
            xor(coefficient, xor(a[i - DEGREE], b[i - DEGREE]))
        } else {
            coefficient
        }
    })
}

pub(super) fn products(prev: &Polys, row: usize, plan: &CosetPlan, out: &mut [u8]) {
    macro_rules! dispatch {
        ($degree:literal, $multiply:ident) => {{
            debug_assert_eq!(out.len(), (2 * $degree - 1) * LANES);
            let [a, b] = interpolate::<$degree>(prev, row, plan);
            for (i, (dst, [lo, hi])) in out.chunks_exact_mut(LANES).zip($multiply(a, b)).enumerate()
            {
                // SAFETY: the output is one complete vector and the carryless
                // lanes contain unreduced products of actual byte coefficients.
                unsafe {
                    let mut coeff = gf8_reduce_vec16(lo, hi);
                    if i >= $degree {
                        coeff = xor(coeff, xor(a[i - $degree], b[i - $degree]));
                    }
                    vst1q_u8(dst.as_mut_ptr(), coeff);
                }
            }
        }};
    }
    match prev.degree {
        1 => dispatch!(1, product1),
        2 => dispatch!(2, product2),
        4 => dispatch!(4, product4),
        8 => dispatch!(8, product8),
        _ => unreachable!("K8 product tree degree"),
    }
}

/// Apply short monic products directly to 16 packed K8 columns.
/// The deinterleaving load and interleaving store retain the original layout.
#[cfg(target_endian = "little")]
pub(super) fn prepare_parents(prev: &Polys, field: &FastField, active: usize) -> Polys {
    let (degree, count, stride) = (prev.degree, prev.count / 2, 2 * prev.stride);
    let complete = active / LANES;
    let row_bytes = LANES * stride;
    let mut bytes = vec![0u8; count * stride];
    let combine = |(src, dst): (&[u8], &mut [u8])| {
        let (a, b) = src.split_at(row_bytes / 2);
        // SAFETY: a complete source row has 16 elements of degree 1, 2 or 4 on
        // each side. The destination is an exclusive complete parent row.
        unsafe {
            let reduce = |[lo, hi]: RawProduct| reduce_tbl(lo, hi);
            if degree == 1 {
                let a = vld1q_u8(a.as_ptr());
                let b = vld1q_u8(b.as_ptr());
                vst2q_u8(dst.as_mut_ptr(), uint8x16x2_t(reduce(mul(a, b)), xor(a, b)));
            } else if degree == 2 {
                let a = vld2q_u8(a.as_ptr());
                let b = vld2q_u8(b.as_ptr());
                let [ab0, ab1, ab2, _] = product2([a.0, a.1], [b.0, b.1]);
                vst4q_u8(
                    dst.as_mut_ptr(),
                    uint8x16x4_t(
                        reduce(ab0),
                        reduce(ab1),
                        xor(reduce(ab2), xor(a.0, b.0)),
                        xor(a.1, b.1),
                    ),
                );
            } else {
                let a = vld4q_u8(a.as_ptr());
                let b = vld4q_u8(b.as_ptr());
                let a = [a.0, a.1, a.2, a.3];
                let b = [b.0, b.1, b.2, b.3];
                let [c0, c1, c2, c3, c4, c5, c6, c7] = product4(a, b).map(reduce);
                let (c4, c5) = (xor(c4, xor(a[0], b[0])), xor(c5, xor(a[1], b[1])));
                let (c6, c7) = (xor(c6, xor(a[2], b[2])), xor(c7, xor(a[3], b[3])));
                let lo = |x, y| vreinterpretq_u16_u8(vzip1q_u8(x, y));
                let hi = |x, y| vreinterpretq_u16_u8(vzip2q_u8(x, y));
                let dst = dst.as_mut_ptr().cast::<u16>();
                vst4q_u16(
                    dst,
                    uint16x8x4_t(lo(c0, c1), lo(c2, c3), lo(c4, c5), lo(c6, c7)),
                );
                vst4q_u16(
                    dst.add(32),
                    uint16x8x4_t(hi(c0, c1), hi(c2, c3), hi(c4, c5), hi(c6, c7)),
                );
            }
        }
    };
    let src = &prev.bytes[..complete * row_bytes];
    let out = &mut bytes[..complete * row_bytes];
    if rayon::current_num_threads() == 1 {
        src.chunks_exact(row_bytes)
            .zip(out.chunks_exact_mut(row_bytes))
            .for_each(combine);
    } else {
        src.par_chunks_exact(row_bytes)
            .zip(out.par_chunks_exact_mut(row_bytes))
            .with_min_len(64)
            .for_each(combine);
    }
    if !active.is_multiple_of(LANES) {
        let first = complete * row_bytes;
        for column in 0..active % LANES {
            let i = first + column * degree;
            let j = i + row_bytes / 2;
            let out = first + column * stride;
            if degree == 1 {
                let (a, b) = (prev.bytes[i], prev.bytes[j]);
                bytes[out] = super::byte_products(field)[a as usize][b as usize];
                bytes[out + 1] = a ^ b;
            } else {
                convolve_bytes::<1>(
                    &prev.bytes[i..i + degree],
                    &prev.bytes[j..j + degree],
                    &mut bytes[out..out + stride],
                    field,
                );
            }
        }
    }
    Polys {
        count,
        degree: 2 * degree,
        bits: 8,
        stride,
        bytes,
    }
}
