//! Multiply all supplementary nodes of one row in parallel without expanding
//! the coefficients to the challenge field.

use crate::field::{FastField, raw};
use flock_field::F128;
use std::{arch::x86_64::*, sync::OnceLock};

struct Tower16 {
    split: [[u64; 2]; 2],
    join: [[u64; 2]; 2],
    theta: F128,
    norm: u8,
}

impl Tower16 {
    fn new(field: &FastField) -> Self {
        let aes = FastField::for_width(8).unwrap().base.basis();
        let polynomial = field.base.basis();
        let beta = polynomial[1];
        let conjugate = (0..8).fold(beta, |value, _| value.square());
        // Normalize the generator so its minimal polynomial over AES is
        // X^2 + X + norm. This removes a scalar multiply from each product.
        let theta = beta * (beta + conjugate).inv();
        let tower: [F128; 16] = std::array::from_fn(|bit| {
            if bit < 8 {
                aes[bit]
            } else {
                aes[bit - 8] * theta
            }
        });
        let split = coordinates(&tower, polynomial);
        let join = coordinates(polynomial, &tower);
        let norm = coordinates(aes, &[theta * (F128::ONE + theta)])[0] as u8;
        Self {
            split: affine_matrices(split),
            join: affine_matrices(join),
            theta,
            norm,
        }
    }
}

fn tower16(field: &FastField) -> &'static Tower16 {
    static TOWER: OnceLock<Tower16> = OnceLock::new();
    TOWER.get_or_init(|| Tower16::new(field))
}

#[cfg(all(
    target_feature = "gfni",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi"
))]
#[target_feature(enable = "gfni,ssse3")]
pub(super) fn coset_constants(
    field: &FastField,
    twiddles: &[Vec<u128>],
) -> ([[u64; 2]; 2], Vec<Vec<u16>>) {
    let tower = tower16(field);
    let convert = |&value: &u128| {
        // Repeat the constant in all eight halfword lanes. The first byte of
        // each resulting qword is the corresponding tower coordinate.
        let split = split_word(_mm_set1_epi16(value as i16), tower);
        let lo = _mm_cvtsi128_si32(split) as u8;
        let hi = _mm_cvtsi128_si32(_mm_shuffle_epi32::<0x4e>(split)) as u8;
        u16::from_le_bytes([lo, hi])
    };
    (
        tower.split,
        twiddles
            .iter()
            .map(|level| level.iter().map(convert).collect())
            .collect(),
    )
}

#[inline]
#[target_feature(enable = "gfni,ssse3")]
fn apply_matrix(value: __m128i, maps: [[u64; 2]; 2]) -> __m128i {
    let [normal, cross] = maps.map(|[low, high]| _mm_set_epi64x(high as i64, low as i64));
    _mm_xor_si128(
        _mm_gf2p8affine_epi64_epi8::<0>(value, normal),
        _mm_gf2p8affine_epi64_epi8::<0>(_mm_shuffle_epi32::<0x4e>(value), cross),
    )
}

#[inline]
#[target_feature(enable = "gfni,ssse3")]
fn split_word(value: __m128i, tower: &Tower16) -> __m128i {
    let split = _mm_setr_epi8(0, 2, 4, 6, 8, 10, 12, 14, 1, 3, 5, 7, 9, 11, 13, 15);
    apply_matrix(_mm_shuffle_epi8(value, split), tower.split)
}

#[target_feature(enable = "gfni,ssse3")]
pub(super) fn convert_coset_to_tower(maps: &mut [[u128; 256]], field: &FastField) -> (F128, u8) {
    let tower = tower16(field);
    for word in maps.iter_mut().flatten() {
        let value = _mm_set_epi64x((*word >> 64) as i64, *word as i64);
        let split = split_word(value, tower);
        let mut bytes = [0u8; 16];
        // SAFETY: the unaligned store writes one full register to the array.
        unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), split) };
        *word = u128::from_le_bytes(bytes);
    }
    (tower.theta, tower.norm)
}

fn coordinates(basis: &[F128], images: &[F128]) -> [u16; 16] {
    let mut pivots = [(0u128, 0u16); 128];
    for (bit, &entry) in basis.iter().enumerate() {
        let mut value = raw(entry);
        let mut coordinate = 1u16 << bit;
        loop {
            assert_ne!(value, 0, "independent field basis");
            let pivot = &mut pivots[127 - value.leading_zeros() as usize];
            if pivot.0 == 0 {
                *pivot = (value, coordinate);
                break;
            }
            value ^= pivot.0;
            coordinate ^= pivot.1;
        }
    }
    let mut result = [0; 16];
    for (&image, coordinate) in images.iter().zip(&mut result) {
        let mut value = raw(image);
        while value != 0 {
            let (pivot, bits) = pivots[127 - value.leading_zeros() as usize];
            assert_ne!(pivot, 0, "basis spans all field coordinates");
            value ^= pivot;
            *coordinate ^= bits;
        }
    }
    result
}

fn affine_matrices(columns: [u16; 16]) -> [[u64; 2]; 2] {
    // The normal matrix transforms each of the eight input bytes in its own
    // half of the register. The cross matrix uses the opposite halves.
    let mut maps = [[0; 2]; 2];
    for (input, column) in columns.into_iter().enumerate() {
        for output in 0..16 {
            let change_half = input / 8 ^ output / 8;
            maps[change_half][output / 8] |=
                u64::from(column >> output & 1) << (8 * (7 - output % 8) + input % 8);
        }
    }
    maps
}

#[inline]
#[target_feature(enable = "gfni,ssse3")]
fn multiply16(a: __m128i, b: __m128i, norm: __m128i) -> __m128i {
    let diagonal = _mm_gf2p8mul_epi8(a, b);
    let swap = |value| _mm_shuffle_epi32::<0x4e>(value);
    let cross = _mm_gf2p8mul_epi8(_mm_xor_si128(a, swap(a)), _mm_xor_si128(b, swap(b)));
    let reduced = _mm_gf2p8mul_epi8(swap(diagonal), norm);
    _mm_xor_si128(
        _mm_unpacklo_epi64(diagonal, diagonal),
        _mm_unpacklo_epi64(reduced, cross),
    )
}

#[inline]
#[target_feature(enable = "gfni,ssse3")]
fn multiply_linear16(
    [a0, a1]: [__m128i; 2],
    [b0, b1]: [__m128i; 2],
    norm: __m128i,
) -> [__m128i; 3] {
    let low = multiply16(a0, b0, norm);
    let high = multiply16(a1, b1, norm);
    let mixed = multiply16(_mm_xor_si128(a0, a1), _mm_xor_si128(b0, b1), norm);
    [low, _mm_xor_si128(mixed, _mm_xor_si128(low, high)), high]
}

#[inline]
#[target_feature(enable = "gfni,ssse3")]
fn products<const BYTES: usize, const DEGREE: usize>(
    [a, b]: [[__m128i; DEGREE]; 2],
    norm: __m128i,
    retained: usize,
    karatsuba: bool,
) -> [__m128i; 16] {
    let mut product = [_mm_setzero_si128(); 16];
    if BYTES == 2 && DEGREE == 2 && karatsuba {
        product[..3].copy_from_slice(&multiply_linear16([a[0], a[1]], [b[0], b[1]], norm));
    } else if BYTES == 2 && DEGREE == 4 && karatsuba {
        // Split the Z-polynomials into two degree-one halves. The high half
        // contributes at Z^4 and the cross product contributes at Z^2.
        let low = multiply_linear16([a[0], a[1]], [b[0], b[1]], norm);
        let high = multiply_linear16([a[2], a[3]], [b[2], b[3]], norm);
        let mixed = multiply_linear16(
            [_mm_xor_si128(a[0], a[2]), _mm_xor_si128(a[1], a[3])],
            [_mm_xor_si128(b[0], b[2]), _mm_xor_si128(b[1], b[3])],
            norm,
        );
        product[..3].copy_from_slice(&low);
        product[4..7].copy_from_slice(&high);
        for i in 0..3 {
            let cross = _mm_xor_si128(mixed[i], _mm_xor_si128(low[i], high[i]));
            product[2 + i] = _mm_xor_si128(product[2 + i], cross);
        }
    } else {
        for (i, &left) in a.iter().enumerate() {
            for (j, &right) in b.iter().enumerate() {
                let term = if BYTES == 1 {
                    _mm_gf2p8mul_epi8(left, right)
                } else {
                    multiply16(left, right, norm)
                };
                product[i + j] = _mm_xor_si128(product[i + j], term);
            }
        }
    }
    for i in DEGREE..retained {
        product[i] = _mm_xor_si128(product[i], _mm_xor_si128(a[i - DEGREE], b[i - DEGREE]));
    }
    product
}

/// Keep coefficient vectors in the same layout as the interpolation tables.
/// Each sixteen-byte output vector can be consumed without transposing rows.
#[inline]
#[target_feature(enable = "gfni,ssse3")]
pub(super) fn write_tower<const BYTES: usize, const DEGREE: usize>(
    words: [[u128; DEGREE]; 2],
    norm: u8,
    out: &mut [u8],
    karatsuba: bool,
) {
    assert!(out.len().is_multiple_of(16));
    let retained = out.len() / 16;
    debug_assert!(matches!(BYTES, 1 | 2) && (1..=2 * DEGREE).contains(&retained));
    let values =
        words.map(|side| side.map(|word| _mm_set_epi64x((word >> 64) as i64, word as i64)));
    let product = products::<BYTES, DEGREE>(values, _mm_set1_epi8(norm as i8), retained, karatsuba);
    for (bytes, value) in out.chunks_exact_mut(16).zip(product) {
        // SAFETY: bytes contains one complete SIMD register.
        unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), value) };
    }
}

/// Input words are coefficient-major and output rows are sample-major. The
/// highest stored coefficient can be omitted when recovered from the parent.
#[target_feature(enable = "gfni,ssse3")]
pub(super) unsafe fn write<const BYTES: usize, const DEGREE: usize>(
    words: [[u128; DEGREE]; 2],
    field: &FastField,
    retained: usize,
    out: &mut [u8],
) {
    debug_assert!(matches!(BYTES, 1 | 2) && (1..=2 * DEGREE).contains(&retained));
    let tower = (BYTES == 2).then(|| tower16(field));
    let join = _mm_setr_epi8(0, 8, 1, 9, 2, 10, 3, 11, 4, 12, 5, 13, 6, 14, 7, 15);
    let values = words.map(|side| {
        side.map(|word| {
            let vector = _mm_set_epi64x((word >> 64) as i64, word as i64);
            if let Some(tower) = tower {
                split_word(vector, tower)
            } else {
                vector
            }
        })
    });
    let norm = _mm_set1_epi8(tower.map_or(0, |tower| tower.norm as i8));
    let product = products::<BYTES, DEGREE>(values, norm, retained, false);
    let mut coeffs = [[0u8; 16]; 16];
    for (bytes, &value) in coeffs.iter_mut().zip(&product[..retained]) {
        let value = if let Some(tower) = tower {
            _mm_shuffle_epi8(apply_matrix(value, tower.join), join)
        } else {
            value
        };
        // SAFETY: bytes has one complete SIMD register and unaligned stores are permitted.
        unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), value) };
    }
    for (sample, row) in out.chunks_exact_mut(retained * BYTES).enumerate() {
        for (dst, src) in row.chunks_exact_mut(BYTES).zip(&coeffs) {
            dst.copy_from_slice(&src[BYTES * sample..BYTES * (sample + 1)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_field::test_rng::Rng;

    #[test]
    fn k16_karatsuba_matches_schoolbook_in_tower_coordinates() {
        if !(std::is_x86_feature_detected!("gfni") && std::is_x86_feature_detected!("ssse3")) {
            return;
        }
        #[target_feature(enable = "gfni,ssse3")]
        fn check<const DEGREE: usize>(rng: &mut Rng, norm: u8) {
            for _ in 0..32 {
                let words = std::array::from_fn(|_| {
                    std::array::from_fn(|_| {
                        u128::from(rng.next_u64()) | (u128::from(rng.next_u64()) << 64)
                    })
                });
                for retained in [2 * DEGREE - 1, 2 * DEGREE] {
                    let expected = &mut [0; 128][..16 * retained];
                    let actual = &mut [0; 128][..16 * retained];
                    write_tower::<2, DEGREE>(words, norm, expected, false);
                    write_tower::<2, DEGREE>(words, norm, actual, true);
                    assert_eq!(actual, expected);
                }
            }
        }
        let mut rng = Rng::new(0xdbed_7f84_a619_4c73);
        let norm = tower16(FastField::for_width(16).unwrap()).norm;
        // SAFETY: both CPU features were checked above.
        unsafe {
            check::<2>(&mut rng, norm);
            check::<4>(&mut rng, norm);
        }
    }

    fn check_products<const BYTES: usize, const DEGREE: usize>() {
        let field = FastField::for_width(BYTES * 8).unwrap();
        let mut rng = Rng::new(0xa4be_3f40_107d_9219);
        let samples = 16 / BYTES - 1;
        for _ in 0..32 {
            let words = std::array::from_fn(|_| {
                std::array::from_fn(|_| {
                    u128::from(rng.next_u64()) | (u128::from(rng.next_u64()) << 64)
                })
            });
            for retained in [2 * DEGREE - 1, 2 * DEGREE] {
                let mut output = vec![0; samples * retained * BYTES];
                // SAFETY: the caller runs these comparisons only with GFNI and SSSE3.
                unsafe { write::<BYTES, DEGREE>(words, field, retained, &mut output) };
                for (sample, row) in output.chunks_exact(retained * BYTES).enumerate() {
                    let child = |side: usize, i| {
                        if i == DEGREE {
                            1
                        } else {
                            (words[side][i] >> (BYTES * 8 * sample)) & field.base.mask()
                        }
                    };
                    let mut expected = [0; 17];
                    for i in 0..=DEGREE {
                        for j in 0..=DEGREE {
                            expected[i + j] ^= field.base.multiply(child(0, i), child(1, j));
                        }
                    }
                    for (actual, expected) in row.chunks_exact(BYTES).zip(expected) {
                        assert_eq!(actual, &expected.to_le_bytes()[..BYTES]);
                    }
                }
            }
        }
    }

    #[test]
    fn gfni_products_match_small_field_multiplication() {
        if !(std::is_x86_feature_detected!("gfni") && std::is_x86_feature_detected!("ssse3")) {
            return;
        }
        check_products::<1, 1>();
        check_products::<1, 2>();
        check_products::<1, 4>();
        check_products::<1, 8>();
        check_products::<2, 1>();
        check_products::<2, 2>();
        check_products::<2, 4>();
    }
}
