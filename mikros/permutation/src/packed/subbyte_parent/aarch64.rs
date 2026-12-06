//! Short monic products in the existing K4 polynomial basis.

use std::{arch::aarch64::*, sync::OnceLock};

#[cfg(all(target_feature = "aes", target_endian = "little"))]
mod k2;
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(super) use k2::packed_k2_parent_row;

fn reduction_table(images: &[u64; 3]) -> &[u8; 16] {
    static TABLE: OnceLock<[u8; 16]> = OnceLock::new();
    // A product of two four-bit values has no bit above degree six.
    // The fourth high-nibble bit is therefore zero for every input.
    TABLE.get_or_init(|| {
        std::array::from_fn(|mask| {
            images.iter().enumerate().fold(0, |remainder, (i, &value)| {
                remainder ^ ((mask >> i) as u8 & 1) * value as u8
            })
        })
    })
}

#[inline]
unsafe fn product(a: uint8x16_t, b: uint8x16_t, reduction: uint8x16_t) -> uint8x16_t {
    // SAFETY: PMULL8 is part of NEON. Complete vectors of nibbles have
    // seven-bit products; retain their low bytes and reduce all lanes.
    unsafe {
        let lo = vmull_p8(
            vreinterpret_p8_u8(vget_low_u8(a)),
            vreinterpret_p8_u8(vget_low_u8(b)),
        );
        let hi = vmull_high_p8(vreinterpretq_p8_u8(a), vreinterpretq_p8_u8(b));
        let raw = vuzp1q_u8(vreinterpretq_u8_p16(lo), vreinterpretq_u8_p16(hi));
        veorq_u8(
            vandq_u8(raw, vdupq_n_u8(15)),
            vqtbl1q_u8(reduction, vshrq_n_u8::<4>(raw)),
        )
    }
}

pub(super) fn packed_k4_parent_row<const W: usize>(
    left: &[u8],
    right: &[u8],
    out: &mut [u8],
    images: &[u64; 3],
) {
    assert!(matches!(W, 4 | 8));
    debug_assert_eq!(left.len(), 4 * W);
    debug_assert_eq!(right.len(), left.len());
    debug_assert_eq!(out.len(), 2 * left.len());
    // SAFETY: complete 16-byte chunks are paired with complete 32-byte
    // outputs. Unaligned loads and stores impose no allocator requirement.
    unsafe {
        let reduction = vld1q_u8(reduction_table(images).as_ptr());
        for ((a, b), dst) in left
            .as_chunks::<16>()
            .0
            .iter()
            .zip(right.as_chunks::<16>().0)
            .zip(out.as_chunks_mut::<32>().0)
        {
            let [a, b] = [vld1q_u8(a.as_ptr()), vld1q_u8(b.as_ptr())];
            let mask = vdupq_n_u8(15);
            let [a0, b0] = [vandq_u8(a, mask), vandq_u8(b, mask)];
            let [a1, b1] = [vshrq_n_u8::<4>(a), vshrq_n_u8::<4>(b)];
            let p0 = product(a0, b0, reduction);
            let p1 = product(a1, b1, reduction);
            let s0 = veorq_u8(a0, b0);
            let s1 = veorq_u8(a1, b1);
            let [first, second] = if W == 4 {
                [
                    vorrq_u8(p0, vshlq_n_u8::<4>(s0)),
                    vorrq_u8(p1, vshlq_n_u8::<4>(s1)),
                ]
            } else {
                let cross = product(veorq_u8(a0, a1), veorq_u8(b0, b1), reduction);
                let c1 = veorq_u8(cross, veorq_u8(p0, p1));
                [
                    vorrq_u8(p0, vshlq_n_u8::<4>(c1)),
                    vorrq_u8(veorq_u8(p1, s0), vshlq_n_u8::<4>(s1)),
                ]
            };
            vst1q_u8(dst.as_mut_ptr(), vzip1q_u8(first, second));
            vst1q_u8(dst.as_mut_ptr().add(16), vzip2q_u8(first, second));
        }
    }
}

#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(super) fn packed_k4_long_parent_row<const W: usize>(
    left: &[u8],
    right: &[u8],
    output: &mut [u8],
    images: &[u64; 3],
) {
    use super::spread;

    debug_assert!(matches!(W, 16 | 32 | 64));
    debug_assert_eq!(left.len(), 4 * W);
    debug_assert_eq!(right.len(), left.len());
    debug_assert_eq!(output.len(), 2 * left.len());

    #[inline]
    unsafe fn reduce_and_pack(raw: u128, reduction: uint8x16_t) -> u64 {
        // SAFETY: caller enables NEON. Each byte contains one unreduced K4
        // coefficient; its high nibble indexes the public reduction map.
        unsafe {
            let raw = std::mem::transmute::<u128, uint8x16_t>(raw);
            let reduced = veorq_u8(
                vandq_u8(raw, vdupq_n_u8(15)),
                vqtbl1q_u8(reduction, vshrq_n_u8::<4>(raw)),
            );
            let pairs = vreinterpretq_u16_u8(reduced);
            let packed = vorr_u8(vmovn_u16(pairs), vshrn_n_u16::<4>(pairs));
            vget_lane_u64::<0>(vreinterpret_u64_u8(packed))
        }
    }

    let read = |bytes: &[u8]| {
        let mut word = [0; 8];
        word[..W / 8].copy_from_slice(bytes);
        u64::from_le_bytes(word)
    };
    // SAFETY: this build enables NEON and PMULL. Loads use the valid
    // reduction map, and each row is partitioned into disjoint full nodes.
    unsafe {
        let reduction = vld1q_u8(reduction_table(images).as_ptr());
        for ((a, b), out) in left
            .chunks_exact(W / 8)
            .zip(right.chunks_exact(W / 8))
            .zip(output.chunks_exact_mut(W / 4))
        {
            let a = read(a);
            let b = read(b);
            let al = spread::<4>(a as u32);
            let bl = spread::<4>(b as u32);
            let low = vmull_p64(al, bl);
            let product = if W == 64 {
                let ah = spread::<4>((a >> 32) as u32);
                let bh = spread::<4>((b >> 32) as u32);
                let high = vmull_p64(ah, bh);
                let cross = low ^ high ^ vmull_p64(al ^ ah, bl ^ bh);
                u128::from(reduce_and_pack(low ^ (cross << 64), reduction))
                    | (u128::from(reduce_and_pack(high ^ (cross >> 64), reduction)) << 64)
            } else {
                u128::from(reduce_and_pack(low, reduction))
            };
            let parent = product ^ (u128::from(a ^ b) << W);
            out.copy_from_slice(&parent.to_le_bytes()[..W / 4]);
        }
    }
}
