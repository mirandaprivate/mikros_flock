//! Short monic products over the packed protocol's K8/K16 coefficient field.
use crate::field::FastField;

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
mod aarch64;

/// Multiply degree-`d` monic polynomials, storing the `2*d` nonmonic terms.
/// The field and raw coefficient byte order match the existing packed layers.
#[inline]
pub(super) fn convolve<const BYTES: usize>(
    a: &[u16],
    b: &[u16],
    out: &mut [u16],
    field: &FastField,
) {
    debug_assert!(matches!(BYTES, 1 | 2) && field.base.bits == 8 * BYTES);
    assert_eq!(a.len(), b.len());
    assert_eq!(out.len(), 2 * a.len());

    #[cfg(all(target_arch = "x86_64", target_feature = "pclmulqdq"))]
    match (BYTES, a.len()) {
        (_, 2) => return native::convolve::<BYTES, 2>(a, b, out, field),
        (_, 4) => return native::convolve::<BYTES, 4>(a, b, out, field),
        (1, 8) => return native::convolve::<BYTES, 8>(a, b, out, field),
        _ => {}
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    match (BYTES, a.len()) {
        (_, 2) => return native::convolve::<BYTES, 2>(a, b, out, field),
        (_, 4) => return native::convolve::<BYTES, 4>(a, b, out, field),
        (1, 8) => return native::convolve::<BYTES, 8>(a, b, out, field),
        _ => {}
    }
    scalar::<BYTES>(a, b, out, field);
}

/// The same monic product, directly from and into little-endian byte rows.
#[inline]
pub(super) fn convolve_bytes<const BYTES: usize>(
    a: &[u8],
    b: &[u8],
    out: &mut [u8],
    field: &FastField,
) {
    debug_assert!(matches!(BYTES, 1 | 2) && field.base.bits == 8 * BYTES);
    assert_eq!(a.len(), b.len());
    assert_eq!(out.len(), 2 * a.len());
    assert!(matches!((BYTES, a.len()), (1, 2 | 4 | 8) | (2, 4 | 8)));

    #[cfg(all(target_arch = "x86_64", target_feature = "pclmulqdq"))]
    match (BYTES, a.len()) {
        (1, 2) | (2, 4) => native::convolve_bytes::<BYTES, 2>(a, b, out, field),
        (1, 4) | (2, 8) => native::convolve_bytes::<BYTES, 4>(a, b, out, field),
        (1, 8) => native::convolve_bytes::<BYTES, 8>(a, b, out, field),
        _ => unreachable!(),
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    match (BYTES, a.len()) {
        (1, 2) | (2, 4) => native::convolve_bytes::<BYTES, 2>(a, b, out, field),
        (1, 4) | (2, 8) => native::convolve_bytes::<BYTES, 4>(a, b, out, field),
        (1, 8) => native::convolve_bytes::<BYTES, 8>(a, b, out, field),
        _ => unreachable!(),
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_feature = "pclmulqdq"),
        all(target_arch = "aarch64", target_feature = "aes")
    )))]
    {
        let degree = a.len() / BYTES;
        let decode = |source: &[u8]| -> [u16; 8] {
            let mut values = [0; 8];
            for (value, raw) in values.iter_mut().zip(source.chunks_exact(BYTES)) {
                *value = if BYTES == 1 {
                    u16::from(raw[0])
                } else {
                    u16::from_le_bytes([raw[0], raw[1]])
                };
            }
            values
        };
        let [a, b] = [a, b].map(decode);
        let mut coefficients = [0; 16];
        let coefficients = &mut coefficients[..2 * degree];
        scalar::<BYTES>(&a[..degree], &b[..degree], coefficients, field);
        for (raw, value) in out.chunks_exact_mut(BYTES).zip(coefficients) {
            raw.copy_from_slice(&value.to_le_bytes()[..BYTES]);
        }
    }
}

fn add_monic_terms(a: &[u16], b: &[u16], out: &mut [u16]) {
    for (coefficient, (&a, &b)) in out[a.len()..].iter_mut().zip(a.iter().zip(b)) {
        *coefficient ^= a ^ b;
    }
}

fn scalar<const BYTES: usize>(a: &[u16], b: &[u16], out: &mut [u16], field: &FastField) {
    out.fill(0);
    let byte_products = (BYTES == 1).then(|| super::small_samples::byte_products(field));
    for (i, &a) in a.iter().enumerate() {
        for (j, &b) in b.iter().enumerate() {
            let product = match byte_products {
                Some(table) => u16::from(table[a as usize][b as usize]),
                None => field.multiply(u128::from(a), u128::from(b)) as u16,
            };
            out[i + j] ^= product;
        }
    }
    add_monic_terms(a, b, out);
}

#[cfg(any(
    all(target_arch = "x86_64", target_feature = "pclmulqdq"),
    all(target_arch = "aarch64", target_feature = "aes")
))]
mod native {
    use super::{FastField, add_monic_terms};
    use flock_field::gf2_8::gf8_reduce;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    use std::sync::OnceLock;

    // The high two bytes of a product index 1 KiB of fixed K16 reduction
    // tables. Derive them from the existing SmallField polynomial.
    fn reduction16(field: &FastField) -> &'static [[u16; 256]; 2] {
        static TABLE: OnceLock<[[u16; 256]; 2]> = OnceLock::new();
        TABLE.get_or_init(|| {
            let mut power = field.multiply_by_x(1 << 15);
            std::array::from_fn(|_| {
                let images: [u16; 8] = std::array::from_fn(|_| {
                    let image = power as u16;
                    power = field.multiply_by_x(power);
                    image
                });
                let mut map = [0; 256];
                for value in 1usize..256 {
                    map[value] = map[value & (value - 1)] ^ images[value.trailing_zeros() as usize];
                }
                map
            })
        })
    }

    #[inline]
    fn reduce16(product: u32, map: &[[u16; 256]; 2]) -> u16 {
        product as u16 ^ map[0][((product >> 16) & 255) as usize] ^ map[1][(product >> 24) as usize]
    }

    #[cfg(target_feature = "avx2")]
    struct Reduction16Lanes {
        // Each lane of a shuffle table maps the same nibble to a different
        // output byte. All four nibble contributions are linear over F2.
        maps: [__m256i; 4],
    }

    #[cfg(target_feature = "avx2")]
    impl Reduction16Lanes {
        fn new(field: &FastField) -> Self {
            let reduction = reduction16(field);
            let maps = std::array::from_fn(|nibble| {
                let bytes: [u8; 32] = std::array::from_fn(|index| {
                    let contribution = reduction[nibble / 2][(index % 16) << (4 * (nibble % 2))];
                    (contribution >> (8 * (index / 16))) as u8
                });
                // SAFETY: the array supplies all 32 initialized vector bytes.
                unsafe { std::mem::transmute::<[u8; 32], __m256i>(bytes) }
            });
            Self { maps }
        }

        #[inline]
        fn reduce(&self, product: [u128; 2]) -> u128 {
            // SAFETY: all intrinsics used here are enabled at compile time and
            // operate on initialized registers of the same size.
            unsafe {
                let [low, high] = product.map(|word| std::mem::transmute::<u128, __m128i>(word));
                let payload = _mm_set1_epi32(0xffff);
                let low_words =
                    _mm_packus_epi32(_mm_and_si128(low, payload), _mm_and_si128(high, payload));
                let high_words =
                    _mm_packus_epi32(_mm_srli_epi32::<16>(low), _mm_srli_epi32::<16>(high));
                let high_words = _mm256_broadcastsi128_si256(high_words);
                let mask = _mm256_set1_epi16(15);
                // Each index is placed in the even byte of its coefficient
                // slot. The odd byte always selects the zero entry.
                let lookup =
                    |nibble, table| _mm256_shuffle_epi8(table, _mm256_and_si256(nibble, mask));
                let a = lookup(high_words, self.maps[0]);
                let b = lookup(_mm256_srli_epi16::<4>(high_words), self.maps[1]);
                let c = lookup(_mm256_srli_epi16::<8>(high_words), self.maps[2]);
                let d = lookup(_mm256_srli_epi16::<12>(high_words), self.maps[3]);
                let mapped = _mm256_xor_si256(_mm256_xor_si256(a, b), _mm256_xor_si256(c, d));
                let low_bytes = _mm256_castsi256_si128(mapped);
                let high_bytes = _mm256_extracti128_si256::<1>(mapped);
                let remainder = _mm_xor_si128(low_bytes, _mm_slli_epi16::<8>(high_bytes));
                std::mem::transmute::<__m128i, u128>(_mm_xor_si128(low_words, remainder))
            }
        }
    }

    #[cfg(target_feature = "avx2")]
    #[inline]
    fn reduce16_degree_four(product: [u128; 2], field: &FastField) -> Option<u128> {
        static MAPS: OnceLock<Reduction16Lanes> = OnceLock::new();
        Some(
            MAPS.get_or_init(|| Reduction16Lanes::new(field))
                .reduce(product),
        )
    }

    #[inline]
    fn carryless(a: u64, b: u64) -> u128 {
        // The shared primitive retains x86 PCLMULQDQ and selects ARM PMULL
        // only when aes is enabled. Both return the full polynomial product.
        crate::field::carryless(a, b)
    }

    /// Coefficients take up no more than half their lane: a carryless product
    /// therefore gives the nonoverlapping convolution terms.
    #[inline]
    fn packed_product(left: u128, right: u128, packed_bits: usize) -> [u128; 2] {
        let low = carryless(left as u64, right as u64);
        if packed_bits <= 64 {
            [low, 0]
        } else {
            let upper_a = (left >> 64) as u64;
            let upper_b = (right >> 64) as u64;
            let high = carryless(upper_a, upper_b);
            let middle = carryless(left as u64 ^ upper_a, right as u64 ^ upper_b) ^ low ^ high;
            [low ^ (middle << 64), high ^ (middle >> 64)]
        }
    }

    #[inline]
    pub(super) fn convolve<const BYTES: usize, const DEGREE: usize>(
        a: &[u16],
        b: &[u16],
        out: &mut [u16],
        field: &FastField,
    ) {
        let lane_bits = 16 * BYTES;
        let packed_bits = DEGREE * lane_bits;
        debug_assert!(packed_bits <= 128);
        let pack = |coefficients: &[u16]| {
            (0..DEGREE).fold(0u128, |packed, i| {
                packed | (u128::from(coefficients[i]) << (i * lane_bits))
            })
        };
        let product = packed_product(pack(a), pack(b), packed_bits);
        #[cfg(target_feature = "avx2")]
        if BYTES == 2 && DEGREE == 4 {
            if let Some(coefficients) = reduce16_degree_four(product, field) {
                for (out, coefficient) in out
                    .iter_mut()
                    .zip(coefficients.to_le_bytes().chunks_exact(2))
                {
                    *out = u16::from_le_bytes(coefficient.try_into().unwrap());
                }
                add_monic_terms(a, b, out);
                return;
            }
        }
        let reduction = (BYTES == 2).then(|| reduction16(field));
        let split = (128 / lane_bits).min(2 * DEGREE - 1);
        let (lo, hi) = out[..2 * DEGREE - 1].split_at_mut(split);
        for (mut limb, dest) in product.into_iter().zip([lo, hi]) {
            for coefficient in dest {
                *coefficient = match reduction {
                    Some(map) => reduce16(limb as u32, map),
                    None => u16::from(gf8_reduce(limb as u16)),
                };
                limb >>= lane_bits;
            }
        }
        out[2 * DEGREE - 1] = 0;
        add_monic_terms(a, b, out);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn reduce8_lanes(product: u128) -> __m128i {
        // SAFETY: SSE2 is part of the x86_64 baseline. The shifts operate
        // inside each of the eight polynomial coefficient lanes.
        unsafe {
            let fold = |x| {
                let high = _mm_srli_epi16::<8>(x);
                let low = _mm_and_si128(x, _mm_set1_epi16(0xff));
                let high_part = _mm_xor_si128(high, _mm_slli_epi16::<1>(high));
                let high_part = _mm_xor_si128(high_part, _mm_slli_epi16::<3>(high));
                let high_part = _mm_xor_si128(high_part, _mm_slli_epi16::<4>(high));
                _mm_xor_si128(low, high_part)
            };
            fold(fold(std::mem::transmute::<u128, __m128i>(product)))
        }
    }

    #[inline]
    pub(super) fn convolve_bytes<const BYTES: usize, const DEGREE: usize>(
        a: &[u8],
        b: &[u8],
        out: &mut [u8],
        field: &FastField,
    ) {
        let raw = |source: &[u8]| match BYTES * DEGREE {
            2 => u64::from(u16::from_le_bytes(source.try_into().unwrap())),
            4 => u64::from(u32::from_le_bytes(source.try_into().unwrap())),
            8 => u64::from_le_bytes(source.try_into().unwrap()),
            _ => unreachable!(),
        };
        let widen = |word: u64| -> u128 {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: SSE2 is part of the x86_64 baseline. Widen groups of
            // one or two bytes with zero padding; no pointer casts are used.
            unsafe {
                let word = _mm_cvtsi64_si128(word as i64);
                let zero = _mm_setzero_si128();
                let lanes = if BYTES == 1 {
                    _mm_unpacklo_epi8(word, zero)
                } else {
                    _mm_unpacklo_epi16(word, zero)
                };
                std::mem::transmute::<__m128i, u128>(lanes)
            }
            #[cfg(target_arch = "aarch64")]
            super::aarch64::widen::<BYTES>(word)
        };
        let a = raw(a);
        let b = raw(b);
        let packed_bits = 16 * BYTES * DEGREE;
        let product = packed_product(widen(a), widen(b), packed_bits);
        let mut monic = u128::from(a ^ b) << (8 * BYTES * DEGREE);
        if BYTES == 1 {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: the polynomial reduction leaves every 16-bit lane
            // in 0..=255, so unsigned saturation simply packs the low bytes.
            let coefficients = unsafe {
                std::mem::transmute::<__m128i, u128>(_mm_packus_epi16(
                    reduce8_lanes(product[0]),
                    reduce8_lanes(product[1]),
                ))
            };
            #[cfg(target_arch = "aarch64")]
            let coefficients = super::aarch64::reduce8_lanes(product);
            out.copy_from_slice(&(coefficients ^ monic).to_le_bytes()[..2 * DEGREE]);
        } else {
            #[cfg(target_feature = "avx2")]
            if DEGREE == 4 {
                if let Some(coefficients) = reduce16_degree_four(product, field) {
                    out.copy_from_slice(&(coefficients ^ monic).to_le_bytes());
                    return;
                }
            }
            let reduction = reduction16(field);
            for (mut limb, bytes) in product.into_iter().zip(out.chunks_mut(8)) {
                for raw in bytes.chunks_exact_mut(2) {
                    let coefficient = reduce16(limb as u32, reduction) ^ monic as u16;
                    raw.copy_from_slice(&coefficient.to_le_bytes());
                    limb >>= 32;
                    monic >>= 16;
                }
            }
        }
    }

    #[cfg(all(test, target_feature = "avx2"))]
    #[test]
    fn k16_lane_reduction_matches_the_scalar_map() {
        let field = FastField::for_width(16).unwrap();
        let scalar = reduction16(field);
        let lanes = Reduction16Lanes::new(field);
        for start in (0..=u32::from(u16::MAX)).step_by(8) {
            let input: [u32; 8] = std::array::from_fn(|i| {
                let high = start + i as u32;
                (high << 16) ^ (u32::from(u16::MAX) - high)
            });
            let words: [u128; 2] = std::array::from_fn(|half| {
                (0..4).fold(0, |word, i| {
                    word | (u128::from(input[4 * half + i]) << (32 * i))
                })
            });
            let actual = lanes.reduce(words);
            for (i, coefficient) in input.into_iter().enumerate() {
                let expected = reduce16(coefficient, scalar);
                assert_eq!((actual >> (16 * i)) as u16, expected);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_product<const BYTES: usize>(a: &[u16], b: &[u16], field: &FastField) {
        let degree = a.len();
        let mut expected = vec![0; 2 * degree + 1];
        // Include both implicit leading ones in an independent reference.
        for (i, a) in a.iter().copied().chain([1]).enumerate() {
            for (j, b) in b.iter().copied().chain([1]).enumerate() {
                expected[i + j] ^= field.base.multiply(u128::from(a), u128::from(b)) as u16;
            }
        }
        assert_eq!(expected.pop(), Some(1));
        let mut guarded = vec![u16::MAX; 2 * degree + 2];
        convolve::<BYTES>(a, b, &mut guarded[1..2 * degree + 1], field);
        assert_eq!(&guarded[1..2 * degree + 1], expected);
        assert_eq!([guarded[0], guarded[2 * degree + 1]], [u16::MAX; 2]);
        if degree >= 2 {
            let encode = |input: &[u16], padding: usize| {
                let mut bytes = vec![0xa5; padding];
                for &coefficient in input {
                    bytes.extend_from_slice(&coefficient.to_le_bytes()[..BYTES]);
                }
                bytes
            };
            let mut output = vec![0xa5; 2 * degree * BYTES + 2];
            let end = output.len() - 1;
            convolve_bytes::<BYTES>(
                &encode(a, 1)[1..],
                &encode(b, 3)[3..],
                &mut output[1..end],
                field,
            );
            assert_eq!(&output[1..end], encode(&expected, 0).as_slice());
            assert_eq!([output[0], output[end]], [0xa5; 2]);
        }
    }

    fn compare<const BYTES: usize>(degrees: &[usize]) {
        let field = FastField::for_width(8 * BYTES).unwrap();
        let mask = field.base.mask() as u16;
        let mut seed = 0x95c6_2df2_c4ef_b831u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u16 & mask
        };
        for &degree in degrees {
            assert_product::<BYTES>(&vec![0; degree], &vec![mask; degree], field);
            assert_product::<BYTES>(&vec![mask; degree], &vec![mask; degree], field);
            for i in 0..degree {
                for j in 0..degree {
                    let mut a = vec![0; degree];
                    let mut b = vec![0; degree];
                    a[i] = mask;
                    b[j] = mask;
                    assert_product::<BYTES>(&a, &b, field);
                }
            }
            for _ in 0..128 {
                let a: Vec<_> = (0..degree).map(|_| next()).collect();
                let b: Vec<_> = (0..degree).map(|_| next()).collect();
                assert_product::<BYTES>(&a, &b, field);
            }
        }
    }

    #[test]
    fn monic_products_match_independent_field_convolution() {
        compare::<1>(&[1, 2, 4, 8]);
        compare::<2>(&[1, 2, 4]);
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    #[test]
    fn arm_packed_products_cover_every_input_basis_pair_and_both_product_limbs() {
        fn basis_pairs<const BYTES: usize>(degree: usize) {
            let field = FastField::for_width(8 * BYTES).unwrap();
            let bits = degree * 8 * BYTES;
            for i in 0..bits {
                for j in 0..bits {
                    let mut a = vec![0; degree];
                    let mut b = vec![0; degree];
                    a[i / (8 * BYTES)] = 1 << (i % (8 * BYTES));
                    b[j / (8 * BYTES)] = 1 << (j % (8 * BYTES));
                    assert_product::<BYTES>(&a, &b, field);
                }
            }
        }
        basis_pairs::<1>(8);
        basis_pairs::<2>(4);
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    #[test]
    fn arm_widening_has_independent_zero_padded_coefficient_lanes() {
        for word in [0u64, 1, u64::MAX, 1 << 63, 0x1122_3344_5566_7788] {
            let expected8 = (0..8).fold(0u128, |wide, i| {
                wide | (u128::from((word >> (8 * i)) & 255) << (16 * i))
            });
            let expected16 = (0..4).fold(0u128, |wide, i| {
                wide | (u128::from((word >> (16 * i)) & 65535) << (32 * i))
            });
            assert_eq!(aarch64::widen::<1>(word), expected8);
            assert_eq!(aarch64::widen::<2>(word), expected16);
        }
    }

    #[test]
    fn invalid_byte_shapes_leave_output_guards_unchanged() {
        let field = FastField::for_width(8).unwrap();
        for (left, right, output) in [(2, 1, 4), (2, 2, 3), (0, 0, 0), (3, 3, 6)] {
            let a = vec![1; left];
            let b = vec![2; right];
            let mut out = vec![0xa5; output + 2];
            let status = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                convolve_bytes::<1>(&a, &b, &mut out[1..output + 1], field);
            }));
            assert!(status.is_err());
            assert_eq!(out, vec![0xa5; output + 2]);
        }
    }
}
