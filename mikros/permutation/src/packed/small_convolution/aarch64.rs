//! ARM glue for the shared packed polynomial convolution.
//!
//! Widening leaves zero space between coefficients, so the shared PMULL
//! product contains independent unreduced coefficient lanes. Reduction uses
//! the same AES-GF256 map as the scalar and x86 implementations.

use core::arch::aarch64::{
    uint8x16_t, vcreate_u8, vmovl_u8, vmovl_u16, vreinterpret_u16_u8, vreinterpretq_u8_u16,
    vreinterpretq_u8_u32,
};
use flock_field::gf2_8::neon::gf8_reduce_vec16;

#[inline]
pub(super) fn widen<const BYTES: usize>(word: u64) -> u128 {
    debug_assert!(matches!(BYTES, 1 | 2));
    // SAFETY: baseline AArch64 includes NEON. vcreate initializes all eight
    // source bytes and vmovl zero-extends them into nonoverlapping lanes.
    unsafe {
        let input = vcreate_u8(word);
        let lanes = if BYTES == 1 {
            vreinterpretq_u8_u16(vmovl_u8(input))
        } else {
            vreinterpretq_u8_u32(vmovl_u16(vreinterpret_u16_u8(input)))
        };
        core::mem::transmute::<uint8x16_t, u128>(lanes)
    }
}

#[inline]
pub(super) fn reduce8_lanes(product: [u128; 2]) -> u128 {
    // SAFETY: both source vectors are initialized bit patterns. The shared
    // reducer emits sixteen complete byte coefficients in their original
    // order, ready for the unchanged leading-term XOR and serialization.
    unsafe {
        let [low, high] = product.map(|word| core::mem::transmute::<u128, uint8x16_t>(word));
        core::mem::transmute::<uint8x16_t, u128>(gf8_reduce_vec16(low, high))
    }
}
