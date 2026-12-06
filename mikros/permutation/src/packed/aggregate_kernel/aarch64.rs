//! Unreduced GHASH inner products in NEON registers.

use core::arch::aarch64::{uint64x2_t, vdupq_n_u64, veorq_u64};
use flock_field::{F128, gf2_128::aarch64::WideNeon};

/// An XOR sum of unreduced Karatsuba products. Recombine the three
/// polynomial sums once per equality block.
#[derive(Clone, Copy)]
pub(in crate::packed) struct KaratsubaDot([uint64x2_t; 3]);

impl KaratsubaDot {
    #[inline(always)]
    pub(in crate::packed) fn zero() -> Self {
        // SAFETY: the module uses NEON throughout.
        Self([unsafe { vdupq_n_u64(0) }; 3])
    }

    #[inline(always)]
    pub(in crate::packed) unsafe fn add(
        &mut self,
        v: uint64x2_t,
        w: uint64x2_t,
        w_cross: uint64x2_t,
    ) {
        use core::arch::aarch64::{
            vextq_u64, vgetq_lane_u64, vmull_high_p64, vmull_p64, vreinterpretq_p64_u64,
        };
        use core::mem::transmute;

        // SAFETY: the module requires PMULL and every operand is a complete vector.
        unsafe {
            let v_cross = veorq_u64(v, vextq_u64::<1>(v, v));
            let low = vmull_p64(vgetq_lane_u64::<0>(v), vgetq_lane_u64::<0>(w));
            let middle = vmull_p64(vgetq_lane_u64::<0>(v_cross), vgetq_lane_u64::<0>(w_cross));
            let high = vmull_high_p64(vreinterpretq_p64_u64(v), vreinterpretq_p64_u64(w));
            for (sum, product) in self.0.iter_mut().zip([low, middle, high]) {
                *sum = veorq_u64(*sum, transmute::<u128, uint64x2_t>(product));
            }
        }
    }

    /// Reduce the dot without crossing into general registers before a
    /// following vector operation.
    #[inline(always)]
    pub(in crate::packed) fn reduce_lanes(self) -> uint64x2_t {
        use core::arch::aarch64::{vextq_u64, vmull_high_p64, vreinterpretq_p64_u64};
        // SAFETY: this module requires PMULL and each operand is initialized.
        unsafe {
            let [low, middle, high] = self.0;
            let zero = vdupq_n_u64(0);
            let modulus = vreinterpretq_p64_u64(vdupq_n_u64(0x87));
            let fold = |word| {
                let product = vmull_high_p64(vreinterpretq_p64_u64(word), modulus);
                veorq_u64(vextq_u64::<1>(zero, word), core::mem::transmute::<u128, uint64x2_t>(product))
            };
            let cross = veorq_u64(middle, veorq_u64(low, high));
            veorq_u64(low, fold(veorq_u64(cross, fold(high))))
        }
    }

    #[inline(always)]
    pub(in crate::packed) fn reduce(self) -> F128 {
        use core::arch::aarch64::vextq_u64;
        // SAFETY: each accumulator is an initialized NEON vector.
        unsafe {
            let [low, middle, high] = self.0;
            let zero = vdupq_n_u64(0);
            let cross = veorq_u64(middle, veorq_u64(low, high));
            WideNeon {
                lo: veorq_u64(low, vextq_u64::<1>(zero, cross)),
                hi: veorq_u64(high, vextq_u64::<1>(cross, zero)),
            }
            .reduce()
        }
    }
}
