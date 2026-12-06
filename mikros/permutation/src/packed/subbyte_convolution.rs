//! Supplementary products use the AES field even when the source is sub-byte.
//! Coefficient-major coset values expose independent samples to SIMD.

#[cfg(target_arch = "aarch64")]
mod aarch64;

// Complete recursion measurements at kappa 32/64/128 favor the 16-coefficient
// NEON base case; larger degrees use Karatsuba and non-vector-aligned cosets
// retain the scalar fallback.
#[cfg(target_arch = "aarch64")]
const ARM_CONVOLUTION_CUTOFF: Option<usize> = Some(16);

/// Multiply the two monic polynomials separately at each coset point.
/// The last point is omitted from the sample-major output. Scratch is
/// coefficient-major, excludes the monic correction and may start dirty.
pub(super) fn products(
    left: &[u8],
    right: &[u8],
    kappa: usize,
    degree: usize,
    table: &[[u8; 256]],
    output: &mut [u8],
    scratch: &mut [u8],
) {
    assert!(kappa >= 2 && degree > 0);
    assert_eq!(table.len(), 256);
    assert_eq!(left.len(), degree * kappa);
    assert_eq!(right.len(), left.len());
    assert_eq!(scratch.len(), 2 * left.len());
    assert_eq!(output.len(), 2 * degree * (kappa - 1));

    convolve(left, right, kappa, table, scratch);
    for (sample, out) in output.chunks_exact_mut(2 * degree).enumerate() {
        for i in 0..degree {
            let child = i * kappa + sample;
            let high = (degree + i) * kappa + sample;
            out[i] = scratch[child];
            out[degree + i] = scratch[high] ^ left[child] ^ right[child];
        }
    }
}

pub(super) fn convolve(
    left: &[u8],
    right: &[u8],
    kappa: usize,
    table: &[[u8; 256]],
    scratch: &mut [u8],
) {
    #[cfg(target_arch = "aarch64")]
    if let Some(cutoff) = ARM_CONVOLUTION_CUTOFF
        && kappa != 0
        && kappa.is_multiple_of(16)
    {
        return convolve_neon(left, right, kappa, scratch, cutoff);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if kappa.is_multiple_of(64)
            && std::is_x86_feature_detected!("gfni")
            && std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512bw")
        {
            // SAFETY: feature checks enable the GFNI ZMM implementation.
            // Recursion preserves exact coefficient strides and shapes.
            if left.len() > kappa && matches!(kappa, 64 | 128) {
                return run(left, right, kappa, scratch, 8, &|a, b, _, out| unsafe {
                    if kappa == 64 {
                        native::gfni_zmm_karatsuba::<64>(a, b, out);
                    } else {
                        native::gfni_zmm_karatsuba::<128>(a, b, out);
                    }
                });
            }
            return run(left, right, kappa, scratch, 8, &|a, b, kappa, out| unsafe {
                native::gfni_64(a, b, kappa, out)
            });
        }
        if kappa.is_multiple_of(32) && std::is_x86_feature_detected!("avx2") {
            if std::is_x86_feature_detected!("gfni") {
                if kappa == 32 && left.len() > kappa {
                    static REGISTER_CONVOLUTION: std::sync::OnceLock<bool> =
                        std::sync::OnceLock::new();
                    if *REGISTER_CONVOLUTION.get_or_init(|| {
                        std::is_x86_feature_detected!("avx512f")
                            && std::is_x86_feature_detected!("avx512vl")
                    }) {
                        // SAFETY: checked GFNI, AVX2, AVX-512F and AVX-512VL.
                        // Every coefficient contains one complete YMM vector.
                        return run(left, right, kappa, scratch, 8, &|a, b, _, out| unsafe {
                            native::gfni_32_karatsuba(a, b, out)
                        });
                    }
                }
                // SAFETY: the GFNI and AVX2 feature checks cover this path.
                return run(left, right, kappa, scratch, 8, &|a, b, kappa, out| unsafe {
                    native::gfni_32(a, b, kappa, out)
                });
            }
            // SAFETY: AVX2 is available and the stride is a multiple of 32.
            return run(left, right, kappa, scratch, 4, &|a, b, kappa, out| unsafe {
                native::avx2_32(a, b, kappa, out)
            });
        }
    }
    convolve_portable(left, right, kappa, table, scratch);
}

fn convolve_portable(
    left: &[u8],
    right: &[u8],
    kappa: usize,
    table: &[[u8; 256]],
    scratch: &mut [u8],
) {
    run(left, right, kappa, scratch, 4, &|a, b, kappa, out| {
        schoolbook(a, b, kappa, table, out);
    });
}

#[cfg(target_arch = "aarch64")]
fn convolve_neon(left: &[u8], right: &[u8], kappa: usize, scratch: &mut [u8], cutoff: usize) {
    assert!(kappa != 0 && kappa.is_multiple_of(16));
    assert_eq!(left.len(), right.len());
    assert!(left.len().is_multiple_of(kappa));
    assert_eq!(scratch.len(), 2 * left.len());
    run(left, right, kappa, scratch, cutoff, &|a, b, kappa, out| {
        // SAFETY: aarch64 guarantees NEON. The checks above and Karatsuba's
        // coefficient-aligned splits preserve complete 16-byte sample vectors.
        unsafe { aarch64::schoolbook(a, b, kappa, out) };
    });
}

pub(super) fn leaf_constants(left: &[u8], right: &[u8], table: &[[u8; 256]], scratch: &mut [u8]) {
    debug_assert_eq!(left.len(), right.len());
    debug_assert_eq!(scratch.len(), 2 * left.len());
    convolve(left, right, left.len(), table, scratch);
}

/// Monic products for the two short K4 layers. Keep the field products
/// unreduced across the Karatsuba recombination and apply the linear monic
/// corrections immediately before each store.
#[cfg(target_arch = "aarch64")]
pub(super) fn monic_k4_short(left: &[u8], right: &[u8], out: &mut [u8]) {
    assert_eq!(left.len(), right.len());
    assert_eq!(out.len(), 2 * left.len());
    // SAFETY: each input has exactly 32 bytes per coefficient and each
    // output writes twice that count. AArch64 includes PMULL8/NEON.
    unsafe {
        match left.len() {
            64 => aarch64::monic_short::<2, 32>(left, right, out),
            128 => aarch64::monic_short::<4, 32>(left, right, out),
            _ => unreachable!("unsupported short K4 degree"),
        }
    }
}

#[cfg(target_arch = "aarch64")]
pub(super) fn monic_k2_short(left: &[u8], right: &[u8], out: &mut [u8]) {
    assert_eq!(left.len(), right.len());
    assert_eq!(out.len(), 2 * left.len());
    // SAFETY: each input has exactly 64 bytes per coefficient and the
    // destination has twice the input length. AArch64 includes NEON.
    unsafe {
        match left.len() {
            128 => aarch64::monic_short::<2, 64>(left, right, out),
            256 => aarch64::monic_short::<4, 64>(left, right, out),
            _ => unreachable!("unsupported short K2 degree"),
        }
    }
}

fn schoolbook(left: &[u8], right: &[u8], kappa: usize, table: &[[u8; 256]], out: &mut [u8]) {
    out.fill(0);
    for (i, a) in left.chunks_exact(kappa).enumerate() {
        for (j, b) in right.chunks_exact(kappa).enumerate() {
            let sum = &mut out[(i + j) * kappa..][..kappa];
            for ((sum, &a), &b) in sum.iter_mut().zip(a).zip(b) {
                *sum ^= table[a as usize][b as usize];
            }
        }
    }
}

fn run(
    a: &[u8],
    b: &[u8],
    kappa: usize,
    out: &mut [u8],
    cutoff: usize,
    base: &impl Fn(&[u8], &[u8], usize, &mut [u8]),
) {
    fn buffered<const CAPACITY: usize>(
        a: &[u8],
        b: &[u8],
        kappa: usize,
        out: &mut [u8],
        cutoff: usize,
        base: &impl Fn(&[u8], &[u8], usize, &mut [u8]),
    ) {
        let mut temporary = [0; CAPACITY];
        karatsuba(a, b, kappa, out, &mut temporary, cutoff, base);
    }

    let degree = a.len() / kappa;
    if degree <= cutoff || !degree.is_power_of_two() {
        base(a, b, kappa, out);
    } else {
        // Geometrically decreasing recursion uses fewer than 4*a.len()
        // temporary bytes. Use fixed stack classes for the packed widths.
        match a.len() {
            0..=512 => buffered::<2048>(a, b, kappa, out, cutoff, base),
            513..=2048 => buffered::<8192>(a, b, kappa, out, cutoff, base),
            2049..=8192 => buffered::<32768>(a, b, kappa, out, cutoff, base),
            _ => base(a, b, kappa, out),
        }
    }
}

fn karatsuba(
    a: &[u8],
    b: &[u8],
    kappa: usize,
    out: &mut [u8],
    temporary: &mut [u8],
    cutoff: usize,
    base: &impl Fn(&[u8], &[u8], usize, &mut [u8]),
) {
    if a.len() / kappa <= cutoff {
        base(a, b, kappa, out);
        return;
    }
    let half = a.len() / 2;
    let (a0, a1) = a.split_at(half);
    let (b0, b1) = b.split_at(half);
    let (low, high) = out.split_at_mut(2 * half);
    karatsuba(a0, b0, kappa, low, temporary, cutoff, base);
    karatsuba(a1, b1, kappa, high, temporary, cutoff, base);
    let (mixed_inputs, temporary) = temporary.split_at_mut(2 * half);
    let (mix_a, mix_b) = mixed_inputs.split_at_mut(half);
    for (dst, (&lo, &hi)) in mix_a.iter_mut().zip(a0.iter().zip(a1)) {
        *dst = lo ^ hi;
    }
    for (dst, (&lo, &hi)) in mix_b.iter_mut().zip(b0.iter().zip(b1)) {
        *dst = lo ^ hi;
    }
    let (middle, temporary) = temporary.split_at_mut(2 * half);
    karatsuba(mix_a, mix_b, kappa, middle, temporary, cutoff, base);
    for (x, (&lo, &hi)) in middle.iter_mut().zip(low.iter().zip(high.iter())) {
        *x ^= lo ^ hi;
    }
    for (dst, &x) in out[half..].iter_mut().zip(middle.iter()) {
        *dst ^= x;
    }
}

#[cfg(target_arch = "x86_64")]
mod native {
    use std::arch::x86_64::*;

    macro_rules! register_products {
        ($register:ty, $features:literal, $mul:ident, $xor:ident, $xor3:ident, $zero:ident) => {
            #[inline]
            #[target_feature(enable = $features)]
            pub(super) fn product2(
                [a0, a1]: [$register; 2],
                [b0, b1]: [$register; 2],
            ) -> [$register; 4] {
                let low = $mul(a0, b0);
                let high = $mul(a1, b1);
                let mixed = $mul($xor(a0, a1), $xor(b0, b1));
                [low, $xor3::<0x96>(low, high, mixed), high, $zero()]
            }

            #[inline]
            #[target_feature(enable = $features)]
            fn merge_products<const DEGREE: usize, const OUTPUT: usize>(
                low: [$register; DEGREE],
                high: [$register; DEGREE],
                mixed: [$register; DEGREE],
            ) -> [$register; OUTPUT] {
                let half = DEGREE / 2;
                std::array::from_fn(|i| {
                    let coefficient = if i < DEGREE { low[i] } else { high[i - DEGREE] };
                    if (half..half + DEGREE - 1).contains(&i) {
                        let j = i - half;
                        $xor(coefficient, $xor3::<0x96>(low[j], high[j], mixed[j]))
                    } else {
                        coefficient
                    }
                })
            }

            #[inline]
            #[target_feature(enable = $features)]
            pub(super) fn product4(a: [$register; 4], b: [$register; 4]) -> [$register; 8] {
                let &[a0, a1] = a.as_chunks::<2>().0.try_into().unwrap();
                let &[b0, b1] = b.as_chunks::<2>().0.try_into().unwrap();
                let sum = |left: [$register; 2], right: [$register; 2]| {
                    std::array::from_fn(|i| $xor(left[i], right[i]))
                };
                merge_products(
                    product2(a0, b0),
                    product2(a1, b1),
                    product2(sum(a0, a1), sum(b0, b1)),
                )
            }

            #[inline]
            #[target_feature(enable = $features)]
            pub(super) fn product8(a: [$register; 8], b: [$register; 8]) -> [$register; 16] {
                let &[a0, a1] = a.as_chunks::<4>().0.try_into().unwrap();
                let &[b0, b1] = b.as_chunks::<4>().0.try_into().unwrap();
                let sum = |left: [$register; 4], right: [$register; 4]| {
                    std::array::from_fn(|i| $xor(left[i], right[i]))
                };
                merge_products(
                    product4(a0, b0),
                    product4(a1, b1),
                    product4(sum(a0, a1), sum(b0, b1)),
                )
            }
        };
    }

    mod zmm {
        use super::*;
        register_products!(
            __m512i,
            "gfni,avx512f,avx512bw",
            _mm512_gf2p8mul_epi8,
            _mm512_xor_si512,
            _mm512_ternarylogic_epi64,
            _mm512_setzero_si512
        );
    }

    mod ymm {
        use super::*;
        register_products!(
            __m256i,
            "gfni,avx2,avx512f,avx512vl",
            _mm256_gf2p8mul_epi8,
            _mm256_xor_si256,
            _mm256_ternarylogic_epi64,
            _mm256_setzero_si256
        );
    }

    /// Base products for 64- and 128-point cosets. Each bank owns 64 samples, and
    /// every output coefficient is written once after its products are summed.
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    pub(super) unsafe fn gfni_zmm_karatsuba<const KAPPA: usize>(
        a: &[u8],
        b: &[u8],
        out: &mut [u8],
    ) {
        use zmm::{product2, product4, product8};
        debug_assert_eq!(a.len(), b.len());
        debug_assert_eq!(out.len(), 2 * a.len());
        debug_assert!(a.len().is_multiple_of(KAPPA));
        macro_rules! apply {
            ($name:ident) => {{
                for lane in (0..KAPPA).step_by(64) {
                    // SAFETY: Each coefficient holds complete registers.
                    // The degree determines exact numbers of input and output coefficients.
                    unsafe {
                        let load = |values: &[u8], i| {
                            _mm512_loadu_si512(values.as_ptr().add(i * KAPPA + lane).cast())
                        };
                        let left = std::array::from_fn(|i| load(a, i));
                        let right = std::array::from_fn(|i| load(b, i));
                        for (i, value) in $name(left, right).into_iter().enumerate() {
                            _mm512_storeu_si512(
                                out.as_mut_ptr().add(i * KAPPA + lane).cast(),
                                value,
                            );
                        }
                    }
                }
            }};
        }
        match a.len() / KAPPA {
            2 => apply!(product2),
            4 => apply!(product4),
            8 => apply!(product8),
            // SAFETY: Other degrees retain the original checked base kernel.
            _ => unsafe { gfni_64(a, b, KAPPA, out) },
        }
    }

    /// Multiply every 32-point coefficient plane with one register per input.
    #[target_feature(enable = "gfni,avx2,avx512f,avx512vl")]
    pub(super) unsafe fn gfni_32_karatsuba(a: &[u8], b: &[u8], out: &mut [u8]) {
        use ymm::{product2, product4, product8};
        const KAPPA: usize = 32;
        debug_assert_eq!(a.len(), b.len());
        debug_assert_eq!(out.len(), 2 * a.len());
        debug_assert!(a.len().is_multiple_of(KAPPA));
        macro_rules! apply {
            ($multiply:ident) => {{
                // SAFETY: Every coefficient is a full register, and the
                // selected degree determines the exact read and write counts.
                unsafe {
                    let load = |values: &[u8], i| {
                        _mm256_loadu_si256(values.as_ptr().add(i * KAPPA).cast())
                    };
                    let left = std::array::from_fn(|i| load(a, i));
                    let right = std::array::from_fn(|i| load(b, i));
                    for (i, value) in $multiply(left, right).into_iter().enumerate() {
                        _mm256_storeu_si256(out.as_mut_ptr().add(i * KAPPA).cast(), value);
                    }
                }
            }};
        }
        match a.len() / KAPPA {
            2 => apply!(product2),
            4 => apply!(product4),
            8 => apply!(product8),
            // SAFETY: Other degrees retain the original checked base kernel.
            _ => unsafe { gfni_32(a, b, KAPPA, out) },
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn aes_powers(a: __m256i) -> [__m256i; 8] {
        let zero = _mm256_setzero_si256();
        let modulus = _mm256_set1_epi8(0x1b);
        let mut a = a;
        std::array::from_fn(|_| {
            let image = a;
            let carry = _mm256_cmpgt_epi8(zero, a);
            a = _mm256_xor_si256(_mm256_add_epi8(a, a), _mm256_and_si256(carry, modulus));
            image
        })
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn aes_mul(powers: &[__m256i; 8], b: __m256i) -> __m256i {
        let zero = _mm256_setzero_si256();
        let mut b = b;
        let mut product = zero;
        for &a in powers {
            // The low bit of each byte moves to that byte's sign bit.
            let selected = _mm256_cmpgt_epi8(zero, _mm256_slli_epi16::<7>(b));
            product = _mm256_xor_si256(product, _mm256_and_si256(selected, a));
            // Cross-byte bits cannot reach bit zero before the final step.
            b = _mm256_srli_epi16::<1>(b);
        }
        product
    }

    macro_rules! kernel {
        ($name:ident, $features:literal, $width:literal, $load:ident, $store:ident, $xor:ident, $mul:ident) => {
            #[target_feature(enable = $features)]
            pub(super) unsafe fn $name(a: &[u8], b: &[u8], kappa: usize, out: &mut [u8]) {
                out.fill(0);
                for (i, a) in a.chunks_exact(kappa).enumerate() {
                    for lane in (0..kappa).step_by($width) {
                        // SAFETY: kappa is a multiple of the vector width.
                        // Each destination is fully initialized and wholly
                        // within coefficient i+j's disjoint vector slice.
                        unsafe {
                            let a = $load(a.as_ptr().add(lane).cast());
                            for (j, b) in b.chunks_exact(kappa).enumerate() {
                                let b = $load(b.as_ptr().add(lane).cast());
                                let dst = out.as_mut_ptr().add((i + j) * kappa + lane).cast();
                                $store(dst, $xor($load(dst), $mul(a, b)));
                            }
                        }
                    }
                }
            }
        };
    }

    kernel!(
        gfni_64,
        "gfni,avx512f,avx512bw",
        64,
        _mm512_loadu_si512,
        _mm512_storeu_si512,
        _mm512_xor_si512,
        _mm512_gf2p8mul_epi8
    );
    kernel!(
        gfni_32,
        "gfni,avx2",
        32,
        _mm256_loadu_si256,
        _mm256_storeu_si256,
        _mm256_xor_si256,
        _mm256_gf2p8mul_epi8
    );
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn avx2_32(a: &[u8], b: &[u8], kappa: usize, out: &mut [u8]) {
        out.fill(0);
        for (i, a) in a.chunks_exact(kappa).enumerate() {
            for lane in (0..kappa).step_by(32) {
                // SAFETY: kappa is a multiple of 32. Each destination is
                // fully initialized and has a complete vector in this lane.
                unsafe {
                    let a = aes_powers(_mm256_loadu_si256(a.as_ptr().add(lane).cast()));
                    for (j, b) in b.chunks_exact(kappa).enumerate() {
                        let b = _mm256_loadu_si256(b.as_ptr().add(lane).cast());
                        let dst = out.as_mut_ptr().add((i + j) * kappa + lane).cast();
                        _mm256_storeu_si256(
                            dst,
                            _mm256_xor_si256(_mm256_loadu_si256(dst), aes_mul(&a, b)),
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_field::gf2_8::F8;

    #[test]
    fn supplementary_products_preserve_monic_terms_and_sample_layout() {
        let table: Vec<_> = (0..=255)
            .map(|a| std::array::from_fn(|b| (F8(a) * F8(b as u8)).0))
            .collect();
        let mut seed = 0x4421_12b8_7726_01c7u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for (kappa, degree) in [
            (7, 1),
            (7, 16),
            (32, 1),
            (32, 2),
            (32, 4),
            (32, 8),
            (32, 16),
            (64, 2),
            (64, 4),
            (64, 8),
            (64, 16),
            (64, 32),
            (128, 2),
            (128, 4),
            (128, 8),
            (128, 16),
            (128, 64),
        ] {
            let input_len = kappa * degree;
            let left: Vec<_> = (0..input_len).map(|_| next()).collect();
            let right: Vec<_> = (0..input_len).map(|_| next()).collect();
            let mut scratch = vec![0xa5; 2 * input_len];
            let mut out = vec![0xa5; 2 * degree * (kappa - 1) + 2];
            let end = out.len() - 1;
            products(
                &left,
                &right,
                kappa,
                degree,
                &table,
                &mut out[1..end],
                &mut scratch,
            );
            assert_eq!([out[0], out[end]], [0xa5; 2]);
            for (sample, actual) in out[1..end].chunks_exact(2 * degree).enumerate() {
                let mut reference = vec![0; 2 * degree + 1];
                let at = |input: &[u8], i: usize| {
                    if i == degree {
                        1
                    } else {
                        input[i * kappa + sample]
                    }
                };
                for i in 0..=degree {
                    for j in 0..=degree {
                        reference[i + j] ^= table[at(&left, i) as usize][at(&right, j) as usize];
                    }
                }
                assert_eq!(&reference[..2 * degree], actual);
                assert_eq!(reference[2 * degree], 1);
            }
        }
    }
}
