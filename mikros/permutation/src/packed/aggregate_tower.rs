//! Mixed K32/E aggregation in actual K32 coordinates of each shared weight.
//!
//! The coefficient stream remains in its existing SmallField32 polynomial
//! basis. Only the challenge-dependent low equality weights are converted.
//! Four unreduced 32x32 products per row are accumulated independently, then
//! reduced and composed back into the unchanged GHASH field at block end.

use crate::field::{FastField, carryless, from_raw, raw};
use flock_field::F128;
use std::sync::OnceLock;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
mod aarch64;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) use aarch64::EvenOddWeights;

struct Tower {
    field: &'static FastField,
    #[cfg(any(
        test,
        not(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))
    ))]
    powers: [F128; 4],
    decode: Box<[[u128; 256]]>,
    x64: u32,
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    compose_maps: Vec<[F128; 256]>,
}

impl Tower {
    fn new() -> Option<Self> {
        let field = FastField::for_width(32).ok()?;
        // x has degree 128 in the GHASH representation, hence degree four
        // over K32. Check the full binary rank, with a bounded fallback search
        // so a representation change cannot silently produce wrong coordinates.
        for candidate in 2u128..258 {
            let alpha = from_raw(candidate);
            let powers = [F128::ONE, alpha, alpha.square(), alpha.square() * alpha];
            let columns = std::array::from_fn::<_, 128, _>(|bit| {
                raw(powers[bit / 32] * field.base.basis()[bit % 32])
            });
            if let Some(inverse) = invert_binary_basis(&columns) {
                let mut decode = vec![[0u128; 256]; 16].into_boxed_slice();
                for byte in 0..16 {
                    for value in 1usize..256 {
                        let bit = value.trailing_zeros() as usize;
                        decode[byte][value] =
                            decode[byte][value & (value - 1)] ^ inverse[8 * byte + bit];
                    }
                }
                let x32 = u128::from(field.reduce_product32(1u64 << 32));
                return Some(Self {
                    field,
                    #[cfg(any(
                        test,
                        not(all(
                            target_arch = "aarch64",
                            target_feature = "aes",
                            target_endian = "little"
                        ))
                    ))]
                    powers,
                    decode,
                    x64: field.multiply(x32, x32) as u32,
                    #[cfg(all(
                        target_arch = "aarch64",
                        target_feature = "aes",
                        target_endian = "little"
                    ))]
                    compose_maps: crate::field::linear_tables(&columns.map(from_raw)),
                });
            }
        }
        None
    }

    fn decompose(&self, weight: F128) -> [u32; 4] {
        let bytes = raw(weight).to_le_bytes();
        let mut coordinates = 0u128;
        for (byte, &value) in bytes.iter().enumerate() {
            coordinates ^= self.decode[byte][value as usize];
        }
        std::array::from_fn(|j| (coordinates >> (32 * j)) as u32)
    }

    fn compose(&self, coordinates: [u32; 4]) -> F128 {
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        {
            let word = coordinates
                .into_iter()
                .enumerate()
                .fold(0u128, |word, (i, value)| {
                    word | (u128::from(value) << (32 * i))
                });
            crate::field::evaluate_linear(&self.compose_maps, word)
        }
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        )))]
        coordinates
            .into_iter()
            .enumerate()
            .fold(F128::ZERO, |value, (j, coordinate)| {
                value + self.field.embed(coordinate as u128) * self.powers[j]
            })
    }

    fn reduce(&self, products: [u64; 4]) -> F128 {
        self.compose(products.map(|p| self.field.reduce_product32(p)))
    }
}

pub(super) fn invert_binary_basis(columns: &[u128; 128]) -> Option<[u128; 128]> {
    let mut rows = [0u128; 128];
    let mut inverse_rows = [0u128; 128];
    for row in 0..128 {
        inverse_rows[row] = 1u128 << row;
        for (column, &value) in columns.iter().enumerate() {
            rows[row] |= ((value >> row) & 1) << column;
        }
    }
    for column in 0..128 {
        let pivot = (column..128).find(|&row| rows[row] & (1u128 << column) != 0)?;
        rows.swap(column, pivot);
        inverse_rows.swap(column, pivot);
        let pivot_row = rows[column];
        let pivot_inverse = inverse_rows[column];
        for row in 0..128 {
            if row != column && rows[row] & (1u128 << column) != 0 {
                rows[row] ^= pivot_row;
                inverse_rows[row] ^= pivot_inverse;
            }
        }
    }
    Some(std::array::from_fn(|column| {
        inverse_rows
            .iter()
            .enumerate()
            .fold(0, |value, (row, &bits)| {
                value | (((bits >> column) & 1) << row)
            })
    }))
}

fn tower() -> Option<&'static Tower> {
    static TOWER: OnceLock<Option<Tower>> = OnceLock::new();
    TOWER.get_or_init(Tower::new).as_ref()
}

/// Each 128-bit lane contains one row's coordinate pair, zero-extended to
/// two qwords. Pair zero holds K-coordinates 0/1; pair one holds 2/3.
#[repr(C, align(64))]
struct FourWeights {
    pairs: [[u64; 8]; 2],
}

pub(super) struct Weights {
    tower: &'static Tower,
    full: Vec<FourWeights>,
    tail: Vec<[u32; 4]>,
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    compact_quotient: Option<Vec<[u32; 4]>>,
    len: usize,
}

impl Weights {
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq"
    ))]
    pub(super) fn four_row_pairs(&self) -> impl ExactSizeIterator<Item = &[[u64; 8]; 2]> {
        self.full.iter().map(|weights| &weights.pairs)
    }

    #[inline]
    pub(super) fn coordinates(&self, row: usize) -> [u32; 4] {
        let group = row / 4;
        if let Some(weights) = self.full.get(group) {
            let slot = 2 * (row % 4);
            [
                weights.pairs[0][slot] as u32,
                weights.pairs[0][slot + 1] as u32,
                weights.pairs[1][slot] as u32,
                weights.pairs[1][slot + 1] as u32,
            ]
        } else {
            self.tail[row - 4 * self.full.len()]
        }
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    pub(super) fn quotient_coordinates(&self) -> Option<&[[u32; 4]]> {
        self.compact_quotient.as_deref()
    }

    /// Reduce the unreduced coordinate products of a whole block, then
    /// recompose them in GHASH. For a product x of three 32-bit polynomials,
    /// its low and high words contribute x(lo) + X^64 * x(hi).
    pub(super) fn compose_wide(&self, products: [u128; 4]) -> F128 {
        let field = self.tower.field;
        self.tower.compose(products.map(|product| {
            let lo = field.reduce_product32(product as u64);
            let hi = field.reduce_product32((product >> 64) as u64);
            lo ^ field.multiply(u128::from(hi), u128::from(self.tower.x64)) as u32
        }))
    }
}

/// Online conversion. Call once per equality low table, then share immutably
/// across all high blocks using that table. No challenge-dependent global cache.
pub(super) fn prepare(weights: &[F128]) -> Option<Weights> {
    prepare_internal(weights, false)
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) fn prepare_leaf_quotient(weights: &[F128]) -> Option<Weights> {
    prepare_internal(weights, true)
}

fn prepare_internal(weights: &[F128], _compact_leaf: bool) -> Option<Weights> {
    let tower = tower()?;
    let mut full = Vec::with_capacity(weights.len() / 4);
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    let mut compact_quotient = _compact_leaf.then(|| Vec::with_capacity(weights.len()));
    let mut chunks = weights.chunks_exact(4);
    for chunk in &mut chunks {
        let coordinates: [[u32; 4]; 4] = std::array::from_fn(|row| tower.decompose(chunk[row]));
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        if let Some(compact) = &mut compact_quotient {
            compact.extend_from_slice(&coordinates);
        }
        full.push(FourWeights {
            pairs: std::array::from_fn(|pair| {
                std::array::from_fn(|slot| coordinates[slot / 2][2 * pair + slot % 2] as u64)
            }),
        });
    }
    let tail: Vec<_> = chunks
        .remainder()
        .iter()
        .map(|&w| tower.decompose(w))
        .collect();
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if let Some(compact) = &mut compact_quotient {
        compact.extend_from_slice(&tail);
    }
    Some(Weights {
        tower,
        full,
        tail,
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        compact_quotient,
        len: weights.len(),
    })
}

#[inline]
fn coefficient(bytes: &[u8], coefficients_per_row: usize, row: usize, column: usize) -> u32 {
    let offset = (row * coefficients_per_row + column) * 4;
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[inline]
fn polynomial_product(a: u32, b: u32) -> u64 {
    // The 32x32 unreduced result fits in one u64. Reuse the base-field
    // carryless operation, which also has a portable fallback.
    carryless(u64::from(a), u64::from(b)) as u64
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "pclmulqdq",
    not(all(
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq",
        target_feature = "sse4.1"
    ))
))]
mod pclmul {
    use super::FourWeights;
    use std::arch::x86_64::*;

    /// Scan one or two coefficient columns at a time. Each channel holds
    /// four running products in two registers until the end of the block.
    fn columns<const WIDTH: usize, const CHANNELS: usize>(
        rows: &[[[[u8; 4]; WIDTH]; 4]],
        first: usize,
        weights: &[FourWeights],
    ) -> [[u64; 4]; CHANNELS] {
        debug_assert!(first + CHANNELS <= WIDTH && rows.len() == weights.len());
        // SAFETY: The build enables PCLMULQDQ, and the two weight loads read
        // exactly two words from each of the four rows in a FourWeights.
        unsafe {
            let zero = _mm_setzero_si128();
            let mut sums = [[zero; 2]; CHANNELS];
            for (rows, weights) in rows.iter().zip(weights) {
                for (row, values) in rows.iter().enumerate() {
                    let weights01 = _mm_loadu_si128(weights.pairs[0].as_ptr().add(2 * row).cast());
                    let weights23 = _mm_loadu_si128(weights.pairs[1].as_ptr().add(2 * row).cast());
                    for (channel, [sum01, sum23]) in sums.iter_mut().enumerate() {
                        let a =
                            _mm_cvtsi64_si128(u32::from_le_bytes(values[first + channel]) as i64);
                        let products01 = _mm_unpacklo_epi64(
                            _mm_clmulepi64_si128::<0x00>(a, weights01),
                            _mm_clmulepi64_si128::<0x10>(a, weights01),
                        );
                        let products23 = _mm_unpacklo_epi64(
                            _mm_clmulepi64_si128::<0x00>(a, weights23),
                            _mm_clmulepi64_si128::<0x10>(a, weights23),
                        );
                        *sum01 = _mm_xor_si128(*sum01, products01);
                        *sum23 = _mm_xor_si128(*sum23, products23);
                    }
                }
            }
            // The two registers are adjacent pairs of unreduced u64s.
            sums.map(|sum| std::mem::transmute::<[__m128i; 2], [u64; 4]>(sum))
        }
    }

    pub(super) fn aggregate<const WIDTH: usize>(
        bytes: &[u8],
        weights: &[FourWeights],
        out: &mut [[u64; 4]],
    ) {
        let (values, _) = bytes.as_chunks::<4>();
        let (rows, _) = values.as_chunks::<WIDTH>();
        let (rows, _) = rows.as_chunks::<4>();
        for first in (0..WIDTH / 2 * 2).step_by(2) {
            out[first..first + 2].copy_from_slice(&columns::<WIDTH, 2>(rows, first, weights));
        }
        if WIDTH % 2 != 0 {
            out[WIDTH - 1] = columns::<WIDTH, 1>(rows, WIDTH - 1, weights)[0];
        }
    }
}

/// Aggregate one exact high block of row-major, little-endian K32 coefficients.
/// Returns GHASH values, matching the original embedding-and-multiply kernel.
pub(super) fn block(bytes: &[u8], coefficients_per_row: usize, weights: &Weights) -> Vec<F128> {
    assert_eq!(bytes.len(), weights.len * coefficients_per_row * 4);
    let mut products = vec![[0u64; 4]; coefficients_per_row];
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq",
        target_feature = "sse4.1"
    ))]
    {
        // SAFETY: native code is compile-time feature gated; exact byte length
        // was checked above, and only complete four-row groups enter the kernel.
        unsafe { native::aggregate(bytes, coefficients_per_row, &weights.full, &mut products) };
    }
    #[cfg(not(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq",
        target_feature = "sse4.1"
    )))]
    {
        #[cfg(all(target_arch = "x86_64", target_feature = "pclmulqdq"))]
        let specialized: Option<fn(&[u8], &[FourWeights], &mut [[u64; 4]])> =
            match coefficients_per_row {
                3 => Some(pclmul::aggregate::<3>),
                8 => Some(pclmul::aggregate::<8>),
                9 => Some(pclmul::aggregate::<9>),
                16 => Some(pclmul::aggregate::<16>),
                _ => None,
            };
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        let specialized: Option<fn(&[u8], &[FourWeights], &mut [[u64; 4]])> =
            match coefficients_per_row {
                8 => Some(aarch64::aggregate::<8>),
                16 => Some(aarch64::aggregate::<16>),
                _ => None,
            };
        #[cfg(not(any(
            all(target_arch = "x86_64", target_feature = "pclmulqdq"),
            all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            )
        )))]
        let specialized: Option<fn(&[u8], &[FourWeights], &mut [[u64; 4]])> = None;
        if let Some(aggregate) = specialized {
            aggregate(bytes, &weights.full, &mut products);
        } else {
            for (group, weight) in weights.full.iter().enumerate() {
                for row in 0..4 {
                    for (column, sum) in products.iter_mut().enumerate() {
                        let a = coefficient(bytes, coefficients_per_row, group * 4 + row, column);
                        for coordinate in 0..4 {
                            *sum.get_mut(coordinate).unwrap() ^= polynomial_product(
                                a,
                                weight.pairs[coordinate / 2][2 * row + coordinate % 2] as u32,
                            );
                        }
                    }
                }
            }
        }
    }
    for (row, coordinates) in weights.tail.iter().enumerate() {
        for (column, sum) in products.iter_mut().enumerate() {
            let a = coefficient(
                bytes,
                coefficients_per_row,
                weights.full.len() * 4 + row,
                column,
            );
            for j in 0..4 {
                sum[j] ^= polynomial_product(a, coordinates[j]);
            }
        }
    }
    products
        .into_iter()
        .map(|p| weights.tower.reduce(p))
        .collect()
}

/// First three degree-two parent columns, evaluated separately on the two
/// parities of the lowest row coordinate. Each output contains three
/// consecutive constant/linear coefficient pairs.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) fn block_first_three_columns_by_parity(
    bytes: &[u8],
    weights: &Weights,
    column_weights: &EvenOddWeights,
) -> [[F128; 6]; 2] {
    aarch64::first_six_by_parity(bytes, column_weights)
        .map(|sums| sums.map(|coordinates| weights.tower.reduce(coordinates)))
}


#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "vpclmulqdq",
    target_feature = "sse4.1"
))]
mod native {
    use super::{FourWeights, coefficient};
    use std::arch::x86_64::*;

    #[inline]
    #[target_feature(enable = "avx512f,sse4.1")]
    unsafe fn fold(v: __m512i) -> [u64; 2] {
        let a = _mm_xor_si128(
            _mm512_extracti32x4_epi32::<0>(v),
            _mm512_extracti32x4_epi32::<1>(v),
        );
        let b = _mm_xor_si128(
            _mm512_extracti32x4_epi32::<2>(v),
            _mm512_extracti32x4_epi32::<3>(v),
        );
        let sum = _mm_xor_si128(a, b);
        [
            _mm_extract_epi64::<0>(sum) as u64,
            _mm_extract_epi64::<1>(sum) as u64,
        ]
    }

    /// Four rows times four coordinates require sixteen 32x32 products:
    /// exactly four VPCLMUL instructions, not two. Two independent results in
    /// each lane occupy disjoint qwords only AFTER multiplying and shifting.
    #[target_feature(enable = "avx512f,avx512bw,vpclmulqdq,sse4.1")]
    unsafe fn tile<const C: usize>(
        bytes: &[u8],
        width: usize,
        first: usize,
        weights: &[FourWeights],
    ) -> [[u64; 4]; C] {
        let zero = _mm512_setzero_si512();
        let mut sums = [[zero; 2]; C];
        for (group, weight) in weights.iter().enumerate() {
            // SAFETY: each pair contains eight readable u64s; loadu makes no
            // stronger alignment assumption about the caller's allocation.
            let w01 = unsafe { _mm512_loadu_si512(weight.pairs[0].as_ptr().cast()) };
            let w23 = unsafe { _mm512_loadu_si512(weight.pairs[1].as_ptr().cast()) };
            for column in 0..C {
                let values: [u64; 4] = std::array::from_fn(|row| {
                    coefficient(bytes, width, group * 4 + row, first + column) as u64
                });
                let a = _mm512_set_epi64(
                    values[3] as i64,
                    values[3] as i64,
                    values[2] as i64,
                    values[2] as i64,
                    values[1] as i64,
                    values[1] as i64,
                    values[0] as i64,
                    values[0] as i64,
                );
                let lo01 = _mm512_clmulepi64_epi128::<0x00>(a, w01);
                let hi01 = _mm512_bslli_epi128::<8>(_mm512_clmulepi64_epi128::<0x11>(a, w01));
                let lo23 = _mm512_clmulepi64_epi128::<0x00>(a, w23);
                let hi23 = _mm512_bslli_epi128::<8>(_mm512_clmulepi64_epi128::<0x11>(a, w23));
                sums[column][0] = _mm512_xor_si512(sums[column][0], _mm512_xor_si512(lo01, hi01));
                sums[column][1] = _mm512_xor_si512(sums[column][1], _mm512_xor_si512(lo23, hi23));
            }
        }
        std::array::from_fn(|column| {
            // SAFETY: tile declares every feature required by fold.
            let lo = unsafe { fold(sums[column][0]) };
            let hi = unsafe { fold(sums[column][1]) };
            [lo[0], lo[1], hi[0], hi[1]]
        })
    }

    #[target_feature(enable = "avx512f,avx512bw,vpclmulqdq,sse4.1")]
    pub(super) unsafe fn aggregate(
        bytes: &[u8],
        width: usize,
        weights: &[FourWeights],
        out: &mut [[u64; 4]],
    ) {
        let mut first = 0;
        while first + 4 <= width {
            // SAFETY: exact whole-block dimensions were checked by block();
            // this tile accesses four in-range coefficient positions per row.
            out[first..first + 4]
                .copy_from_slice(&unsafe { tile::<4>(bytes, width, first, weights) });
            first += 4;
        }
        match width - first {
            0 => {}
            1 => out[first..].copy_from_slice(&unsafe { tile::<1>(bytes, width, first, weights) }),
            2 => out[first..].copy_from_slice(&unsafe { tile::<2>(bytes, width, first, weights) }),
            3 => out[first..].copy_from_slice(&unsafe { tile::<3>(bytes, width, first, weights) }),
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(state: &mut u128) -> u128 {
        *state ^= *state << 13;
        *state ^= *state >> 17;
        *state ^= *state << 43;
        *state
    }

    #[test]
    fn tower32_weight_decomposition_preserves_every_binary_and_tower_basis_bit() {
        let t = tower().expect("actual degree-four K32 tower");
        for bit in 0..128 {
            let value = from_raw(1u128 << bit);
            assert_eq!(t.compose(t.decompose(value)), value);
            let encoded = t.powers[bit / 32] * t.field.base.basis()[bit % 32];
            let mut expected = [0u32; 4];
            expected[bit / 32] = 1 << (bit % 32);
            assert_eq!(t.decompose(encoded), expected);
        }
        assert!(invert_binary_basis(&[0; 128]).is_none());
    }

    #[test]
    fn tower32_mixed_products_equal_the_original_ghash_field() {
        let t = tower().unwrap();
        let mut state = 0xaf31_5728_e802_aaa5_8721_c031_0762_8437u128;
        for i in 0..384 {
            let a = match i {
                0 => 0,
                1 => 1,
                2 => u32::MAX,
                _ => next(&mut state) as u32,
            };
            let weight = from_raw(next(&mut state));
            let actual = t.reduce(t.decompose(weight).map(|b| polynomial_product(a, b)));
            assert_eq!(actual, t.field.embed(a as u128) * weight);
        }
    }

    #[test]
    fn tower32_wide_products_reduce_after_a_complete_dot() {
        let field = FastField::for_width(32).unwrap();
        let mut state = 0x75a4_aed6_57d2_1b6c_0123_e4b9_c9fa_125du128;
        let original: Vec<_> = (0..19).map(|_| from_raw(next(&mut state))).collect();
        let weights = prepare(&original).unwrap();
        let mut products = [0u128; 4];
        let mut expected = F128::ZERO;
        for (row, &weight) in original.iter().enumerate() {
            let a = next(&mut state) as u32;
            let b = next(&mut state) as u32;
            let ab = polynomial_product(a, b);
            for (sum, coordinate) in products.iter_mut().zip(weights.coordinates(row)) {
                *sum ^= carryless(ab, u64::from(coordinate));
            }
            expected += field.embed(u128::from(a)) * field.embed(u128::from(b)) * weight;
        }
        assert!(products.iter().any(|p| p >> 64 != 0));
        assert_eq!(weights.compose_wide(products), expected);
    }

    #[test]
    fn tower32_blocks_preserve_distinct_rows_coefficients_and_all_tail_lengths() {
        let field = FastField::for_width(32).unwrap();
        let mut state = 0xaba7_cd33_281e_990c_1453_2945_000a_770du128;
        for rows in [0usize, 1, 2, 3, 4, 5, 7, 8, 17, 33] {
            let original: Vec<F128> = (0..rows)
                .map(|i| match i % 9 {
                    0 => F128::ZERO,
                    1 => F128::ONE,
                    _ => from_raw(next(&mut state)),
                })
                .collect();
            let weights = prepare(&original).unwrap();
            for width in [1usize, 3, 4, 6, 8, 9, 12, 16] {
                // Offset by one byte to exercise input reads without alignment.
                let mut bytes = vec![0xa5u8; 1 + rows * width * 4];
                for chunk in bytes[1..].chunks_mut(4) {
                    chunk.copy_from_slice(&(next(&mut state) as u32).to_le_bytes());
                }
                let input = &bytes[1..];
                let expected: Vec<F128> = (0..width)
                    .map(|column| {
                        original
                            .iter()
                            .enumerate()
                            .fold(F128::ZERO, |sum, (row, &weight)| {
                                sum + field.embed(coefficient(input, width, row, column) as u128)
                                    * weight
                            })
                    })
                    .collect();
                assert_eq!(
                    block(input, width, &weights),
                    expected,
                    "rows={rows},width={width}"
                );
                assert_eq!(bytes[0], 0xa5);
            }
        }
    }
}
