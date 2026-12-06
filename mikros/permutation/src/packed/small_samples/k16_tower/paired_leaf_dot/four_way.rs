//! Accumulate four degree-30 products in the four bit lanes of each PMULL.

use core::arch::aarch64::*;
use core::mem::transmute;

/// Spread the bits of a degree-15 polynomial into residue zero modulo four.
fn spread16(value: u16) -> u64 {
    let mut value = u64::from(value);
    value = (value | (value << 24)) & 0x0000_00ff_0000_00ff;
    value = (value | (value << 12)) & 0x000f_000f_000f_000f;
    value = (value | (value << 6)) & 0x0303_0303_0303_0303;
    (value | (value << 3)) & 0x1111_1111_1111_1111
}

/// Inverse of bit spreading on the degree-30 product in one residue class.
fn compact32(mut value: u128) -> u32 {
    value &= 0x1111_1111_1111_1111_1111_1111_1111_1111;
    value = (value | (value >> 3)) & 0x0303_0303_0303_0303_0303_0303_0303_0303;
    value = (value | (value >> 6)) & 0x000f_000f_000f_000f_000f_000f_000f_000f;
    value = (value | (value >> 12)) & 0x0000_00ff_0000_00ff_0000_00ff_0000_00ff;
    value = (value | (value >> 24)) & 0x0000_0000_0000_ffff_0000_0000_0000_ffff;
    (value | (value >> 48)) as u32
}

pub(super) fn pack_weight(coords: u128) -> [u64; 2] {
    std::array::from_fn(|part| {
        (0..4).fold(0, |packed, lane| {
            let word = (coords >> (16 * (4 * part + lane))) as u16;
            packed | (spread16(word) << lane)
        })
    })
}

#[inline(always)]
unsafe fn spread_samples(values: uint16x8_t) -> [uint64x2_t; 4] {
    // SAFETY: the inputs contain complete little-endian u16 lanes. Squaring
    // a polynomial in characteristic two can be done independently by byte.
    unsafe {
        let words = vreinterpretq_p8_u16(values);
        let low = vget_low_p8(words);
        let expand = |bytes| {
            let lower = vget_low_p8(bytes);
            [
                vreinterpretq_u64_p16(vmull_p8(lower, lower)),
                vreinterpretq_u64_p16(vmull_high_p8(bytes, bytes)),
            ]
        };
        let [a, b] = expand(vreinterpretq_p8_p16(vmull_p8(low, low)));
        let [c, d] = expand(vreinterpretq_p8_p16(vmull_high_p8(words, words)));
        [a, b, c, d]
    }
}

#[derive(Clone, Copy)]
struct Dot([uint64x2_t; 2]);

pub(super) struct Dots<const COUNT: usize>([Dot; 8]);

impl<const COUNT: usize> Dots<COUNT> {
    #[inline(always)]
    pub(super) fn new() -> Self {
        // SAFETY: AArch64 provides NEON.
        assert!(COUNT == 7 || COUNT == 8);
        Self([Dot([unsafe { vdupq_n_u64(0) }; 2]); 8])
    }

    #[inline(always)]
    pub(super) fn add(&mut self, samples: uint16x8_t, weight: &[u64; 2]) {
        // SAFETY: all inputs contain initialized lanes and the module is
        // compiled with PMULL. The last sample lane is only padding.
        unsafe {
            let w = vld1q_u64(weight.as_ptr());
            let wr = vextq_u64::<1>(w, w);
            let [a, b, c, d] = spread_samples(samples);
            let [s0, s1, s2, s3, s4, s5, s6, s7] = &mut self.0;
            let accumulate = |low: &mut Dot, high: &mut Dot, raw: uint64x2_t| {
                let [lo0, lo1] = &mut low.0;
                let [hi0, hi1] = &mut high.0;
                // SAFETY: PMULL uses the vector halves directly. Scratch
                // operands are early clobbers because raw and w are reused.
                core::arch::asm!(
                    "pmull {p0:v}.1q, {x:v}.1d, {w:v}.1d",
                    "pmull {p1:v}.1q, {x:v}.1d, {wr:v}.1d",
                    "pmull2 {p2:v}.1q, {x:v}.2d, {wr:v}.2d",
                    "pmull2 {p3:v}.1q, {x:v}.2d, {w:v}.2d",
                    "eor {a0:v}.16b, {a0:v}.16b, {p0:v}.16b",
                    "eor {a1:v}.16b, {a1:v}.16b, {p1:v}.16b",
                    "eor {b0:v}.16b, {b0:v}.16b, {p2:v}.16b",
                    "eor {b1:v}.16b, {b1:v}.16b, {p3:v}.16b",
                    x = in(vreg) raw, w = in(vreg) w, wr = in(vreg) wr,
                    a0 = inout(vreg) *lo0, a1 = inout(vreg) *lo1,
                    b0 = inout(vreg) *hi0, b1 = inout(vreg) *hi1,
                    p0 = out(vreg) _, p1 = out(vreg) _, p2 = out(vreg) _, p3 = out(vreg) _,
                    options(pure, nomem, nostack, preserves_flags),
                );
            };
            accumulate(s0, s1, a);
            accumulate(s2, s3, b);
            accumulate(s4, s5, c);
            if COUNT == 8 {
                accumulate(s6, s7, d);
            } else {
                let [lo0, lo1] = &mut s6.0;
                core::arch::asm!(
                    "pmull {p0:v}.1q, {x:v}.1d, {w:v}.1d",
                    "pmull {p1:v}.1q, {x:v}.1d, {wr:v}.1d",
                    "eor {a0:v}.16b, {a0:v}.16b, {p0:v}.16b",
                    "eor {a1:v}.16b, {a1:v}.16b, {p1:v}.16b",
                    x = in(vreg) d, w = in(vreg) w, wr = in(vreg) wr,
                    a0 = inout(vreg) *lo0, a1 = inout(vreg) *lo1,
                    p0 = out(vreg) _, p1 = out(vreg) _,
                    options(pure, nomem, nostack, preserves_flags),
                );
            }
        }
    }

    pub(super) fn finish(self) -> [[u32; 8]; COUNT] {
        std::array::from_fn(|sample| {
            let dot = self.0[sample];
            // SAFETY: each vector contains one full initialized polynomial.
            let words = dot.0.map(|v| unsafe { transmute::<uint64x2_t, u128>(v) });
            std::array::from_fn(|i| compact32(words[i / 4] >> (i % 4)))
        })
    }
}
