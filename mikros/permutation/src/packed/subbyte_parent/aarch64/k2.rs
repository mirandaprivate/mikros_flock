//! Packed monic products over K2 in the existing two-bit coefficient basis.

use std::arch::aarch64::*;

pub(in crate::packed::subbyte_parent) fn packed_k2_parent_row<const W: usize>(
    left: &[u8],
    right: &[u8],
    out: &mut [u8],
) {
    debug_assert_eq!(left.len(), 8 * W);
    debug_assert_eq!(right.len(), left.len());
    debug_assert_eq!(out.len(), 2 * left.len());
    if matches!(W, 8 | 16) {
        // SAFETY: each SIMD load reads a complete 16-byte group and stores
        // the matching 32-byte group of parent polynomials.
        unsafe {
            // Split two K2 coefficients into binary planes in the low and
            // high nibbles. The inverse table expands one plane to even bits.
            let split =
                vld1q_u8([0, 1, 16, 17, 2, 3, 18, 19, 32, 33, 48, 49, 34, 35, 50, 51].as_ptr());
            let spread =
                vld1q_u8([0, 1, 4, 5, 16, 17, 20, 21, 64, 65, 68, 69, 80, 81, 84, 85].as_ptr());
            let mask = vdupq_n_u8(15);
            let split_planes = |x| {
                let lo = vqtbl1q_u8(split, vandq_u8(x, mask));
                let hi = vqtbl1q_u8(split, vshrq_n_u8::<4>(x));
                let pairs = vorrq_u8(lo, vshlq_n_u8::<2>(hi));
                [vandq_u8(pairs, mask), vshrq_n_u8::<4>(pairs)]
            };
            let pack = |[a, b]: [uint8x16_t; 2]| {
                let interleave = |a, b| {
                    vorrq_u8(
                        vqtbl1q_u8(spread, a),
                        vshlq_n_u8::<1>(vqtbl1q_u8(spread, b)),
                    )
                };
                [
                    interleave(vandq_u8(a, mask), vandq_u8(b, mask)),
                    interleave(vshrq_n_u8::<4>(a), vshrq_n_u8::<4>(b)),
                ]
            };
            for ((a, b), dst) in left
                .as_chunks::<16>()
                .0
                .iter()
                .zip(right.as_chunks::<16>().0)
                .zip(out.as_chunks_mut::<32>().0)
            {
                let [a, b] = [vld1q_u8(a.as_ptr()), vld1q_u8(b.as_ptr())];
                let cross = veorq_u8(a, b);
                let [a, b] = [split_planes(a), split_planes(b)];
                let [lo, hi] = if W == 8 {
                    // Four input coefficients per node occupy one byte.
                    // Each raw binary product fits in the low product byte.
                    let first = product(a.map(|v| vget_low_u8(v)), b.map(|v| vget_low_u8(v)));
                    let last = product(a.map(|v| vget_high_u8(v)), b.map(|v| vget_high_u8(v)));
                    let [lo, hi] = pack(std::array::from_fn(|i| vuzp1q_u8(first[i], last[i])));
                    [
                        vzip1q_u8(lo, veorq_u8(hi, cross)),
                        vzip2q_u8(lo, veorq_u8(hi, cross)),
                    ]
                } else {
                    // Eight input coefficients per node occupy two bytes.
                    // Join neighboring nibbles before PMULL8.
                    let join = |plane| {
                        let words = vreinterpretq_u16_u8(plane);
                        vorr_u8(vmovn_u16(words), vshrn_n_u16::<4>(words))
                    };
                    let [lo, hi] = pack(product(a.map(join), b.map(join)));
                    let cross = vreinterpretq_u16_u8(cross);
                    let finish = |part, cross| {
                        vreinterpretq_u8_u16(veorq_u16(vreinterpretq_u16_u8(part), cross))
                    };
                    [
                        finish(vzip1q_u8(lo, hi), vzip1q_u16(vdupq_n_u16(0), cross)),
                        finish(vzip2q_u8(lo, hi), vzip2q_u16(vdupq_n_u16(0), cross)),
                    ]
                };
                vst1q_u8(dst.as_mut_ptr(), lo);
                vst1q_u8(dst.as_mut_ptr().add(16), hi);
            }
        }
    } else {
        wide_row::<W>(left, right, out);
    }
}

/// Multiply binary coordinate polynomials, then reduce using X² = X + 1.
#[inline]
unsafe fn product([a0, a1]: [uint8x8_t; 2], [b0, b1]: [uint8x8_t; 2]) -> [uint8x16_t; 2] {
    // SAFETY: all eight polynomial lanes are initialized and NEON is enabled.
    unsafe {
        let mul =
            |a, b| vreinterpretq_u8_p16(vmull_p8(vreinterpret_p8_u8(a), vreinterpret_p8_u8(b)));
        let lo = mul(a0, b0);
        let hi = mul(a1, b1);
        let mixed = mul(veor_u8(a0, a1), veor_u8(b0, b1));
        [veorq_u8(lo, hi), veorq_u8(lo, mixed)]
    }
}

fn wide_row<const W: usize>(left: &[u8], right: &[u8], out: &mut [u8]) {
    use crate::packed::subbyte_parent::spread;

    debug_assert!(matches!(W, 32 | 64));
    // SAFETY: the build enables NEON and PMULL. The input is partitioned into
    // complete nodes and each output accepts exactly its packed coefficient word.
    unsafe {
        let reduce = |p: u128| {
            // Reduce each expanded nibble, then pack four coefficients per byte.
            let p = std::mem::transmute::<u128, uint8x16_t>(p);
            let high = vandq_u8(vshrq_n_u8::<2>(p), vdupq_n_u8(0x11));
            let p = veorq_u8(p, veorq_u8(high, vshlq_n_u8::<1>(high)));
            let lo = vandq_u8(p, vdupq_n_u8(0x03));
            let hi = vandq_u8(vshrq_n_u8::<2>(p), vdupq_n_u8(0x0c));
            let words = vreinterpretq_u16_u8(vorrq_u8(lo, hi));
            let packed = vorr_u8(vmovn_u16(words), vshrn_n_u16::<4>(words));
            vget_lane_u64::<0>(vreinterpret_u64_u8(packed))
        };
        let read = |bytes: &[u8]| {
            let mut word = [0; 8];
            word[..W / 8].copy_from_slice(bytes);
            u64::from_le_bytes(word)
        };
        for ((a, b), dst) in left
            .chunks_exact(W / 8)
            .zip(right.chunks_exact(W / 8))
            .zip(out.chunks_exact_mut(W / 4))
        {
            let (a, b) = (read(a), read(b));
            let (al, bl) = (spread::<2>(a as u32), spread::<2>(b as u32));
            let low = vmull_p64(al, bl);
            let p = if W == 64 {
                let (ah, bh) = (spread::<2>((a >> 32) as u32), spread::<2>((b >> 32) as u32));
                let high = vmull_p64(ah, bh);
                let middle = low ^ high ^ vmull_p64(al ^ ah, bl ^ bh);
                u128::from(reduce(low ^ (middle << 64)))
                    | (u128::from(reduce(high ^ (middle >> 64))) << 64)
            } else {
                u128::from(reduce(low))
            };
            let parent = p ^ (u128::from(a ^ b) << W);
            dst.copy_from_slice(&parent.to_le_bytes()[..W / 4]);
        }
    }
}
