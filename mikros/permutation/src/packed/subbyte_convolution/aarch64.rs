//! Sixteen independent AES-GF256 polynomial products in coefficient-major order.
//!
//! PMULL8 computes unreduced 16-bit products. Reduction is linear, so each
//! output coefficient XORs all contributing products before one AES reduction;
//! the implicit leading monic corrections remain the caller's responsibility.

#[cfg(target_endian = "little")]
use crate::packed::small_samples::k8_convolution::reduce_tbl as gf8_reduce_vec16;
#[cfg(not(target_endian = "little"))]
use flock_field::gf2_8::neon::gf8_reduce_vec16;
use std::arch::aarch64::{
    uint8x16_t, vdupq_n_u8, veorq_u8, vget_low_u8, vld1q_u8, vmull_high_p8, vmull_p8,
    vreinterpret_p8_u8, vreinterpretq_p8_u8, vreinterpretq_u8_p16, vst1q_u8,
};

#[inline]
unsafe fn product(a: uint8x16_t, b: uint8x16_t) -> [uint8x16_t; 2] {
    // SAFETY: PMULL8 is a baseline NEON instruction; each input has 16 bytes.
    unsafe {
        [
            vreinterpretq_u8_p16(vmull_p8(
                vreinterpret_p8_u8(vget_low_u8(a)),
                vreinterpret_p8_u8(vget_low_u8(b)),
            )),
            vreinterpretq_u8_p16(vmull_high_p8(
                vreinterpretq_p8_u8(a),
                vreinterpretq_p8_u8(b),
            )),
        ]
    }
}

#[inline(always)]
unsafe fn xor_pair(a: [uint8x16_t; 2], b: [uint8x16_t; 2]) -> [uint8x16_t; 2] {
    // SAFETY: NEON is part of the target baseline.
    unsafe { [veorq_u8(a[0], b[0]), veorq_u8(a[1], b[1])] }
}

#[inline(always)]
unsafe fn linear_product(a: [uint8x16_t; 2], b: [uint8x16_t; 2]) -> [[uint8x16_t; 2]; 3] {
    // SAFETY: NEON is part of the target baseline. XOR is equivalent to
    // addition and subtraction in the unreduced characteristic-two product.
    unsafe {
        let p = product(a[0], b[0]);
        let q = product(a[1], b[1]);
        let cross = product(veorq_u8(a[0], a[1]), veorq_u8(b[0], b[1]));
        [p, xor_pair(cross, xor_pair(p, q)), q]
    }
}

#[inline(always)]
unsafe fn unreduced<const D: usize>(
    a: [uint8x16_t; D],
    b: [uint8x16_t; D],
) -> [[uint8x16_t; 2]; 8] {
    // SAFETY: The caller selects degree two or four. All lanes share the
    // same Karatsuba geometry; the outputs are not reduced per product.
    unsafe {
        let p = linear_product([a[0], a[1]], [b[0], b[1]]);
        let zero = [vdupq_n_u8(0); 2];
        if D == 2 {
            return [p[0], p[1], p[2], zero, zero, zero, zero, zero];
        }
        let q = linear_product([a[2], a[3]], [b[2], b[3]]);
        let middle = linear_product(
            [veorq_u8(a[0], a[2]), veorq_u8(a[1], a[3])],
            [veorq_u8(b[0], b[2]), veorq_u8(b[1], b[3])],
        );
        let cross = std::array::from_fn::<_, 3, _>(|i| xor_pair(middle[i], xor_pair(p[i], q[i])));
        [
            p[0],
            p[1],
            xor_pair(p[2], cross[0]),
            cross[1],
            xor_pair(cross[2], q[0]),
            q[1],
            q[2],
            zero,
        ]
    }
}

pub(super) unsafe fn monic_short<const D: usize, const COLUMNS: usize>(
    a: &[u8],
    b: &[u8],
    out: &mut [u8],
) {
    // SAFETY: The caller verifies exact coefficient-aligned shapes. Each
    // lane reads and writes a disjoint 16-byte part of each coefficient.
    unsafe {
        for lane in (0..COLUMNS).step_by(16) {
            let av =
                std::array::from_fn::<_, D, _>(|j| vld1q_u8(a.as_ptr().add(j * COLUMNS + lane)));
            let bv =
                std::array::from_fn::<_, D, _>(|j| vld1q_u8(b.as_ptr().add(j * COLUMNS + lane)));
            let product = unreduced(av, bv);
            for (j, &[lo, hi]) in product[..2 * D].iter().enumerate() {
                let mut value = gf8_reduce_vec16(lo, hi);
                if j >= D {
                    value = veorq_u8(value, veorq_u8(av[j - D], bv[j - D]));
                }
                vst1q_u8(out.as_mut_ptr().add(j * COLUMNS + lane), value);
            }
        }
    }
}

/// # Safety
/// Requires NEON, positive kappa divisible by 16, equal coefficient-aligned
/// inputs and an output of twice the input length. All slices are disjoint.
/// Every output byte is written, including the final identically zero stripe.
pub(super) unsafe fn schoolbook(left: &[u8], right: &[u8], kappa: usize, output: &mut [u8]) {
    debug_assert!(kappa != 0 && kappa.is_multiple_of(16));
    debug_assert_eq!(left.len(), right.len());
    debug_assert!(left.len().is_multiple_of(kappa));
    debug_assert_eq!(output.len(), 2 * left.len());
    let degree = left.len() / kappa;
    if degree == 0 {
        return;
    }
    // SAFETY: each coefficient contains kappa/16 complete vectors; convolution
    // indices satisfy 0<=i,j<degree and 0<=i+j<2*degree-1. Unreduced XORs cannot
    // carry between lanes or increase their polynomial degree above 14.
    unsafe {
        for coefficient in 0..2 * degree - 1 {
            let first = (coefficient + 1).saturating_sub(degree);
            let last = coefficient.min(degree - 1);
            for lane in (0..kappa).step_by(16) {
                let mut sum = [vdupq_n_u8(0); 2];
                for i in first..=last {
                    let j = coefficient - i;
                    let a = vld1q_u8(left.as_ptr().add(i * kappa + lane));
                    let b = vld1q_u8(right.as_ptr().add(j * kappa + lane));
                    let [lo, hi] = product(a, b);
                    sum[0] = veorq_u8(sum[0], lo);
                    sum[1] = veorq_u8(sum[1], hi);
                }
                vst1q_u8(
                    output.as_mut_ptr().add(coefficient * kappa + lane),
                    gf8_reduce_vec16(sum[0], sum[1]),
                );
            }
        }
        // No stored product contributes to degree 2d-1, but Karatsuba expects
        // this entire coefficient stripe to be initialized even on dirty input.
        output[(2 * degree - 1) * kappa..].fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_field::test_rng::Rng;

    // Independent bit-by-bit AES polynomial arithmetic; no SIMD reduction or
    // lookup multiplication table is reused by the correctness oracle.
    fn multiply(mut a: u8, mut b: u8) -> u8 {
        let mut product = 0;
        for _ in 0..8 {
            if b & 1 != 0 {
                product ^= a;
            }
            let carry = a >> 7;
            a <<= 1;
            if carry != 0 {
                a ^= 0x1b;
            }
            b >>= 1;
        }
        product
    }

    fn table() -> Vec<[u8; 256]> {
        (0..256)
            .map(|a| std::array::from_fn(|b| multiply(a as u8, b as u8)))
            .collect()
    }

    fn oracle(a: &[u8], b: &[u8], kappa: usize) -> Vec<u8> {
        let mut output = vec![0; 2 * a.len()];
        for (i, a) in a.chunks_exact(kappa).enumerate() {
            for (j, b) in b.chunks_exact(kappa).enumerate() {
                for lane in 0..kappa {
                    output[(i + j) * kappa + lane] ^= multiply(a[lane], b[lane]);
                }
            }
        }
        output
    }

    #[test]
    fn neon_unreduced_convolution_matches_independent_schoolbook_and_dirty_guards() {
        let table = table();
        let mut rng = Rng::new(0xA641_C011);
        for kappa in [7, 15, 16, 31, 32, 33, 64, 128] {
            for degree in [0, 1, 2, 3, 4, 5, 8, 16, 32, 64] {
                let mut a = vec![0; kappa * degree];
                let mut b = a.clone();
                rng.fill_bytes(&mut a);
                rng.fill_bytes(&mut b);
                let expected = oracle(&a, &b, kappa);
                let output_len = expected.len();
                let mut guarded = vec![0xa5; output_len + 34];
                super::super::convolve_portable(
                    &a,
                    &b,
                    kappa,
                    &table,
                    &mut guarded[17..17 + output_len],
                );
                assert_eq!(
                    &guarded[17..17 + output_len],
                    expected,
                    "scalar kappa={kappa}, degree={degree}"
                );
                assert_eq!(&guarded[..17], &[0xa5; 17]);
                assert_eq!(&guarded[17 + output_len..], &[0xa5; 17]);
                if kappa % 16 == 0 {
                    for cutoff in [2, 4, 8, 16] {
                        guarded.fill(0xa5);
                        super::super::convolve_neon(
                            &a,
                            &b,
                            kappa,
                            &mut guarded[17..17 + output_len],
                            cutoff,
                        );
                        assert_eq!(
                            &guarded[17..17 + output_len],
                            expected,
                            "neon kappa={kappa}, degree={degree}, cutoff={cutoff}"
                        );
                        assert_eq!(&guarded[..17], &[0xa5; 17]);
                        assert_eq!(&guarded[17 + output_len..], &[0xa5; 17]);
                    }
                }
                // Exercise whichever measured production gate is selected;
                // non-vector-width cosets must retain the scalar fallback.
                guarded.fill(0xa5);
                super::super::convolve(&a, &b, kappa, &table, &mut guarded[17..17 + output_len]);
                assert_eq!(
                    &guarded[17..17 + output_len],
                    expected,
                    "dispatch kappa={kappa}, degree={degree}"
                );
                assert_eq!(&guarded[..17], &[0xa5; 17]);
                assert_eq!(&guarded[17 + output_len..], &[0xa5; 17]);
            }
        }
    }

    #[test]
    fn neon_convolution_zero_one_and_high_byte_lanes() {
        let mut rng = Rng::new(0xA641_C012);
        for degree in [1, 2, 4, 8, 16, 32, 64] {
            for pattern in [0, 1, 0x80, 0xff] {
                let a = vec![pattern; 32 * degree];
                let mut b = a.clone();
                rng.fill_bytes(&mut b);
                let mut output = vec![0xa5; 2 * a.len()];
                super::super::convolve_neon(&a, &b, 32, &mut output, 4);
                let mut expected = oracle(&a, &b, 32);
                assert_eq!(output, expected);
                if matches!(degree, 2 | 4) {
                    for ((coefficient, &left), &right) in
                        expected[a.len()..].iter_mut().zip(&a).zip(&b)
                    {
                        *coefficient ^= left ^ right;
                    }
                    output.fill(0xa5);
                    super::super::monic_k4_short(&a, &b, &mut output);
                    assert_eq!(output, expected);
                }
            }
        }
        for degree in [2, 4] {
            for pattern in [0, 1, 0x80, 0xff] {
                let a = vec![pattern; 64 * degree];
                let mut b = a.clone();
                rng.fill_bytes(&mut b);
                let mut expected = oracle(&a, &b, 64);
                for ((coefficient, &left), &right) in expected[a.len()..].iter_mut().zip(&a).zip(&b)
                {
                    *coefficient ^= left ^ right;
                }
                let mut output = vec![0xa5; expected.len()];
                super::super::monic_k2_short(&a, &b, &mut output);
                assert_eq!(output, expected);
            }
        }
    }

    #[test]
    #[ignore = "isolated ARM coefficient convolution microbenchmark; no global pool"]
    fn neon_subbyte_convolution_microbench() {
        use std::{hint::black_box, time::Instant};
        let table = table();
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap().install(|| {
            for kappa in [32, 64, 128] {
                for degree in [1, 2, 4, 8, 16, 32, 64] {
                    let mut rng = Rng::new(0xA641_C013 ^ (kappa * degree) as u64);
                    let mut a = vec![0; kappa * degree]; let mut b = a.clone();
                    rng.fill_bytes(&mut a); rng.fill_bytes(&mut b);
                    let expected = oracle(&a, &b, kappa);
                    let mut output = vec![0; expected.len()];
                    let repetitions = (262144 / (kappa * degree * degree)).clamp(1, 2048);
                    let mut samples: [Vec<f64>; 5] = std::array::from_fn(|_| Vec::new());
                    for round in 0..9 {
                        for method in if round % 2 == 0 { [0, 1, 2, 3, 4] } else { [4, 3, 2, 1, 0] } {
                            let start = Instant::now();
                            for _ in 0..repetitions {
                                if method == 0 {
                                    super::super::convolve_portable(black_box(&a), black_box(&b), kappa, &table, black_box(&mut output));
                                } else {
                                    super::super::convolve_neon(black_box(&a), black_box(&b), kappa, black_box(&mut output), [2, 4, 8, 16][method - 1]);
                                }
                                black_box(&output);
                            }
                            let ns = start.elapsed().as_secs_f64() * 1e9 / repetitions as f64;
                            assert_eq!(output, expected, "kappa={kappa}, degree={degree}, method={method}");
                            if round != 0 { samples[method].push(ns); }
                        }
                    }
                    let medians = samples.map(|mut values| {
                        values.sort_by(f64::total_cmp); (values[3] + values[4]) / 2.0
                    });
                    eprintln!("convolution kappa={kappa} degree={degree} scalar_ns={:.3} neon_cut2_ns={:.3} neon_cut4_ns={:.3} neon_cut8_ns={:.3} neon_cut16_ns={:.3}",
                              medians[0], medians[1], medians[2], medians[3], medians[4]);
                }
            }
        });
    }
}
