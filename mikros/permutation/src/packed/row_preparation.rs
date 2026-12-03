//! Online preparation directly from physical source rows.
//!
//! This writes the existing little-endian coefficient layout without an
//! intermediate column-major PackedBits allocation or a subsequent SWAR decode.
//! The caller must charge the closure and all of this preparation online.

use rayon::prelude::*;

use super::{
    BoundedPrepared, CommittedStatement, Error, Polys, Prepared, PreparedTree,
    append_fused_parent_layers, domain, prepare_parent_layer, shape,
};

const CHUNK_BYTES: usize = 64 * 1024;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
mod bit_tags;

/// Prepare both source polynomials, evaluating each real row exactly once.
///
/// `row(i)` supplies the two unsigned logical-width values at position `i`.
/// It is not called for padding. Out-of-range values fail instead of silently
/// truncating into the enclosing power-of-two subfield.
pub fn prepare_bounded_from_fn<F>(
    statement: CommittedStatement,
    row: F,
) -> Result<BoundedPrepared, Error>
where
    F: Fn(usize) -> [u128; 2] + Sync + Send,
{
    let (kappa, _) = shape(&statement)?;
    let domain = domain(statement.width)?;
    let count = crate::padded_len(statement.rows)?;
    let bits = domain.base.base.bits;
    let byte_len = count.checked_mul(bits).ok_or(Error::Length)?.div_ceil(8);
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq"
    ))]
    if (bits, kappa) == (32, 4) {
        let trees = prepare_k32(statement, count, byte_len, domain.base, &row)?;
        return Ok(BoundedPrepared(Prepared {
            statement,
            kappa,
            domain,
            trees,
        }));
    }
    // Match Polys' zeroed allocation: on supporting allocators this can use
    // lazy zero pages. reserve + resize would serially touch the entire source
    // before the parallel row writer, including tens of GiB for K64.
    let mut left = vec![0u8; byte_len];
    let mut right = vec![0u8; byte_len];

    left.par_chunks_mut(CHUNK_BYTES)
        .zip(right.par_chunks_mut(CHUNK_BYTES))
        .enumerate()
        .try_for_each(|(block, (left, right))| {
            if bits < 8 {
                let per_byte = 8 / bits;
                let first = block * CHUNK_BYTES * per_byte;
                for (byte, (left, right)) in left.iter_mut().zip(right).enumerate() {
                    for lane in 0..per_byte {
                        let index = first + byte * per_byte + lane;
                        if index >= statement.rows {
                            break;
                        }
                        let values = row(index);
                        if values.iter().any(|&value| value >> statement.width != 0) {
                            return Err(Error::OutOfRange);
                        }
                        *left |= (values[0] as u8) << (lane * bits);
                        *right |= (values[1] as u8) << (lane * bits);
                    }
                }
            } else {
                let stride = bits / 8;
                let first = block * (CHUNK_BYTES / stride);
                for (within, (left, right)) in left
                    .chunks_exact_mut(stride)
                    .zip(right.chunks_exact_mut(stride))
                    .enumerate()
                {
                    let index = first + within;
                    if index >= statement.rows {
                        break;
                    }
                    let values = row(index);
                    // shape() restricts this protocol to fields at most K64,
                    // so the shift is always defined, including width zero.
                    if values.iter().any(|&value| value >> statement.width != 0) {
                        return Err(Error::OutOfRange);
                    }
                    left.copy_from_slice(&values[0].to_le_bytes()[..stride]);
                    right.copy_from_slice(&values[1].to_le_bytes()[..stride]);
                }
            }
            Ok(())
        })?;

    // The leaves have the same zero padding, degree, and physical layout as
    // Polys::leaves. Reuse the original parent construction without caching
    // off-domain samples, exactly as prepare_bounded does.
    let trees = [left, right].map(|bytes| {
        let mut layers = vec![Polys {
            count,
            degree: 1,
            bits,
            stride: bits.div_ceil(8),
            bytes,
        }];
        if !append_fused_parent_layers(&mut layers, &domain) {
            for _ in 0..kappa.ilog2() {
                let parent = prepare_parent_layer(layers.last().unwrap(), kappa, &domain);
                layers.push(parent);
            }
        }
        PreparedTree {
            layers,
            samples: Vec::new(),
        }
    });
    Ok(BoundedPrepared(Prepared {
        statement,
        kappa,
        domain,
        trees,
    }))
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
fn prepare_k32<F: Fn(usize) -> [u128; 2] + Sync>(
    statement: CommittedStatement,
    count: usize,
    byte_len: usize,
    field: &crate::field::FastField,
    row: &F,
) -> Result<[PreparedTree; 2], Error> {
    use super::small_samples::parents32::fill_layers;

    prepare_k32_tiles(
        count,
        byte_len,
        |start, [left, left_parent, left_grandparent], [right, right_parent, right_grandparent]| {
            let live = statement.rows.saturating_sub(start).min(left.len() / 4);
            for (index, (left, right)) in left
                .chunks_exact_mut(4)
                .zip(right.chunks_exact_mut(4))
                .take(live)
                .enumerate()
            {
                let [a, b] = row(start + index);
                if (a | b) >> statement.width != 0 {
                    return Err(Error::OutOfRange);
                }
                left.copy_from_slice(&(a as u32).to_le_bytes());
                right.copy_from_slice(&(b as u32).to_le_bytes());
            }

            // A 64-byte block has 16 leaves and ends on both layer boundaries.
            // Blocks wholly in the padding have zero coefficients at all layers.
            let bytes = (live * 4).next_multiple_of(64);
            fill_layers(
                &left[..bytes],
                &mut left_parent[..bytes],
                &mut left_grandparent[..bytes],
                field,
            );
            fill_layers(
                &right[..bytes],
                &mut right_parent[..bytes],
                &mut right_grandparent[..bytes],
                field,
            );
            Ok(())
        },
    )
}

/// Construct both trees from a block producer with sixteen K32 tags per side.
/// The producer is called at aligned row indices and need only define lanes
/// below `live_rows`. Padding is zero at each compact layer.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
pub fn prepare_bounded_k32_from_blocks(
    statement: CommittedStatement,
    live_rows: usize,
    block: impl Fn(usize) -> [std::arch::x86_64::__m512i; 2] + Sync,
) -> Option<Result<BoundedPrepared, Error>> {
    if statement.width != 32 {
        return None;
    }
    Some((|| {
        use super::small_samples::parents32::multiply_block;
        use std::arch::x86_64::{
            __m512i, _mm512_maskz_mov_epi32, _mm512_set1_epi64, _mm512_storeu_si512,
        };

        let (kappa, _) = shape(&statement)?;
        if live_rows > statement.rows {
            return Err(Error::Length);
        }
        let domain = domain(statement.width)?;
        let count = crate::padded_len(statement.rows)?;
        let byte_len = count.checked_mul(4).ok_or(Error::Length)?;
        let (modulus, reciprocal) = domain.base.reduction_constants32();
        let trees = prepare_k32_tiles(count, byte_len, |start, mut left, mut right| {
            let live = live_rows.saturating_sub(start).min(left[0].len() / 4);
            // The entire module path is gated by these x86 target features.
            let (modulus, reciprocal) = unsafe {
                (
                    _mm512_set1_epi64(i64::from(modulus)),
                    _mm512_set1_epi64(i64::from(reciprocal)),
                )
            };
            let write = |offset: usize, leaf: __m512i, layers: &mut [&mut [u8]; 3]| {
                let [leaves, parents, grandparents] = layers;
                // The tile contains all three complete 64-byte blocks.
                unsafe {
                    _mm512_storeu_si512(leaves.as_mut_ptr().add(offset).cast(), leaf);
                    let parent = multiply_block::<1>(leaf, modulus, reciprocal);
                    _mm512_storeu_si512(parents.as_mut_ptr().add(offset).cast(), parent);
                    let grandparent = multiply_block::<2>(parent, modulus, reciprocal);
                    _mm512_storeu_si512(grandparents.as_mut_ptr().add(offset).cast(), grandparent);
                }
            };
            for row in (0..live).step_by(16) {
                let [mut a, mut b] = block(start + row);
                let tail = live - row;
                if tail < 16 {
                    let mask = (1u16 << tail) - 1;
                    // AVX-512F is required by this module path.
                    unsafe {
                        a = _mm512_maskz_mov_epi32(mask, a);
                        b = _mm512_maskz_mov_epi32(mask, b);
                    }
                }
                write(4 * row, a, &mut left);
                write(4 * row, b, &mut right);
            }
            Ok(())
        })?;
        Ok(BoundedPrepared(Prepared {
            statement,
            kappa,
            domain,
            trees,
        }))
    })())
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
fn prepare_k32_tiles(
    count: usize,
    byte_len: usize,
    fill: impl Fn(usize, [&mut [u8]; 3], [&mut [u8]; 3]) -> Result<(), Error> + Sync,
) -> Result<[PreparedTree; 2], Error> {
    let mut sides: [[Vec<u8>; 3]; 2] =
        std::array::from_fn(|_| std::array::from_fn(|_| vec![0; byte_len]));
    fill_k32_tiles(&mut sides, fill)?;
    Ok(finish_k32_tiles(count, sides))
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
fn fill_k32_tiles<T: Send>(
    [left, right]: &mut [[Vec<T>; 3]; 2],
    fill: impl Fn(usize, [&mut [T]; 3], [&mut [T]; 3]) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    // Three layers of two 16 KiB source tiles fit together in the L2 cache.
    const TILE_BYTES: usize = 16 * 1024;
    fn tiles<T: Send>(
        [leaf, parent, grandparent]: &mut [Vec<T>; 3],
    ) -> impl IndexedParallelIterator<Item = [&mut [T]; 3]> {
        leaf.par_chunks_mut(TILE_BYTES)
            .zip(parent.par_chunks_mut(TILE_BYTES))
            .zip(grandparent.par_chunks_mut(TILE_BYTES))
            .map(|((leaf, parent), grandparent)| [leaf, parent, grandparent])
    }
    tiles(left)
        .zip(tiles(right))
        .enumerate()
        .try_for_each(|(tile, (left, right))| fill(tile * (TILE_BYTES / 4), left, right))
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
fn finish_k32_tiles(count: usize, sides: [[Vec<u8>; 3]; 2]) -> [PreparedTree; 2] {
    sides.map(|layers| PreparedTree {
        layers: layers
            .into_iter()
            .enumerate()
            .map(|(level, bytes)| Polys {
                count: count >> level,
                degree: 1 << level,
                bits: 32,
                stride: 4 << level,
                bytes,
            })
            .collect(),
        samples: Vec::new(),
    })
}

/// Fast path for validated bit-wiring inputs with an exact power-of-two domain.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
pub(crate) fn prepare_bit_tags_k32(
    statement: CommittedStatement,
    words: &[flock_field::F128],
    sigma: &[usize],
) -> Option<Result<BoundedPrepared, Error>> {
    if !(17..=32).contains(&statement.width) {
        return None;
    }
    Some((|| {
        assert!(statement.rows.is_power_of_two());
        assert_eq!(sigma.len(), statement.rows);
        assert_eq!(words.len(), statement.rows.div_ceil(128));
        let (kappa, _) = shape(&statement)?;
        let domain = domain(statement.width)?;
        let byte_len = statement.rows.checked_mul(4).ok_or(Error::Length)?;
        let field = domain.base;
        let allocate = || {
            let mut bytes = Vec::with_capacity(byte_len);
            bytes.resize_with(byte_len, std::mem::MaybeUninit::uninit);
            bytes
        };
        let mut sides = std::array::from_fn(|_| std::array::from_fn(|_| allocate()));
        fill_k32_tiles(&mut sides, |start, left, right| {
            // SAFETY: each exact-domain tile contains complete 16-row blocks.
            unsafe { fill_binary_layers(start, words, sigma, left, right, field) };
            Ok(())
        })?;
        let sides = sides.map(|layers| {
            layers.map(|bytes| {
                let (ptr, len, cap) = bytes.into_raw_parts();
                // SAFETY: the successful tile traversal initialized all bytes.
                unsafe { Vec::from_raw_parts(ptr.cast::<u8>(), len, cap) }
            })
        });
        let trees = finish_k32_tiles(statement.rows, sides);
        Ok(BoundedPrepared(Prepared {
            statement,
            kappa,
            domain,
            trees,
        }))
    })())
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
#[target_feature(enable = "avx512f,vpclmulqdq")]
unsafe fn fill_binary_layers(
    start: usize,
    words: &[flock_field::F128],
    sigma: &[usize],
    mut left: [&mut [std::mem::MaybeUninit<u8>]; 3],
    mut right: [&mut [std::mem::MaybeUninit<u8>]; 3],
    field: &crate::field::FastField,
) {
    use super::small_samples::parents32::multiply_block;
    use std::arch::x86_64::{__m512i, _mm512_set1_epi64, _mm512_storeu_si512};

    let bytes = left[0].len();
    debug_assert!(bytes.is_multiple_of(64));
    debug_assert!(left.iter().chain(&right).all(|layer| layer.len() == bytes));
    let (modulus, reciprocal) = field.reduction_constants32();
    let modulus = _mm512_set1_epi64(i64::from(modulus));
    let reciprocal = _mm512_set1_epi64(i64::from(reciprocal));
    let write =
        |offset: usize,
         leaf: __m512i,
         [leaves, first, second]: &mut [&mut [std::mem::MaybeUninit<u8>]; 3]| {
            // SAFETY: the iterator gives one 64-byte block per offset, and all
            // three output layers have the same length and exclusive slices.
            unsafe {
                _mm512_storeu_si512(leaves.as_mut_ptr().add(offset).cast(), leaf);
                let parent = multiply_block::<1>(leaf, modulus, reciprocal);
                _mm512_storeu_si512(first.as_mut_ptr().add(offset).cast(), parent);
                let grandparent = multiply_block::<2>(parent, modulus, reciprocal);
                _mm512_storeu_si512(second.as_mut_ptr().add(offset).cast(), grandparent);
            }
        };
    // SAFETY: packed words and sigma have been validated, and the iterator
    // visits exactly the tile's complete 16-position blocks.
    unsafe {
        bit_tags::for_each_block(start, words, sigma, bytes / 4, |offset, a, b| {
            write(offset, a, &mut left);
            write(offset, b, &mut right);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use flock_field::F128;
    use flock_transcript::challenger::{Challenger, FsChallenger};

    use super::*;
    use crate::{bits::PackedBits, claims::row_weight, field::SmallField, permutation};

    fn values(rows: usize, width: usize) -> Vec<u128> {
        let mask = (1u128 << width) - 1;
        (0..rows)
            .map(|index| {
                let x = (index as u64 + 17).wrapping_mul(0x9e3779b97f4a7c15);
                u128::from(x ^ x.rotate_left(29)) & mask
            })
            .collect()
    }

    fn legacy(left: &[u128], right: &[u128], width: usize) -> BoundedPrepared {
        let source = permutation::prepare(
            PackedBits::from_rows(left, width).unwrap(),
            PackedBits::from_rows(right, width).unwrap(),
        )
        .unwrap();
        super::super::prepare_bounded(&source).unwrap()
    }

    fn assert_identical(actual: &BoundedPrepared, expected: &BoundedPrepared) {
        assert_eq!(actual.statement(), expected.statement());
        assert_eq!(actual.0.kappa, expected.0.kappa);
        assert!(actual.resident_bytes() <= expected.resident_bytes());
        for (actual, expected) in actual.0.trees.iter().zip(&expected.0.trees) {
            assert!(actual.samples.is_empty());
            assert!(expected.samples.is_empty());
            assert_eq!(actual.layers.len(), expected.layers.len());
            for (actual, expected) in actual.layers.iter().zip(&expected.layers) {
                assert_eq!(
                    (actual.count, actual.degree, actual.bits, actual.stride),
                    (
                        expected.count,
                        expected.degree,
                        expected.bits,
                        expected.stride
                    )
                );
                assert_eq!(actual.bytes, expected.bytes);
            }
        }
    }

    #[test]
    fn direct_rows_match_all_prepared_coefficients_and_call_once() {
        for width in [0usize, 1, 2, 3, 4, 7, 8, 9, 16, 17, 32, 33, 64] {
            let bits = width.max(1).next_power_of_two();
            let kappa = 128 / bits;
            for rows in [kappa * kappa, kappa * kappa + 3] {
                let left = values(rows, width);
                let right: Vec<_> = left.iter().copied().rev().collect();
                let calls: Vec<_> = (0..rows).map(|_| AtomicUsize::new(0)).collect();
                let actual = prepare_bounded_from_fn(CommittedStatement { rows, width }, |index| {
                    assert!(index < rows, "closure must never see padded rows");
                    calls[index].fetch_add(1, Ordering::Relaxed);
                    [left[index], right[index]]
                })
                .unwrap();
                let expected = legacy(&left, &right, width);
                assert_identical(&actual, &expected);
                assert!(calls.iter().all(|count| count.load(Ordering::Relaxed) == 1));
                for tree in &actual.0.trees {
                    for index in rows..tree.layers[0].count {
                        assert_eq!(tree.layers[0].coefficient(index, 0), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn direct_rows_cross_chunks_preserve_proofs_terminals_and_transcript() {
        for threads in [1, 4] {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| {
                    // K64's 64 KiB task contains 8192 tags; the last case crosses
                    // that boundary and has a non-power-of-two source length.
                    for (rows, width) in [
                        (259, 8),
                        (67, 16),
                        (4101, 21),
                        (67, 33),
                        (64, 64),
                        (8195, 64),
                    ] {
                        let left = values(rows, width);
                        let right: Vec<_> = left.iter().copied().rev().collect();
                        let statement = CommittedStatement { rows, width };
                        let actual =
                            prepare_bounded_from_fn(statement, |i| [left[i], right[i]]).unwrap();
                        let expected = legacy(&left, &right, width);
                        assert_identical(&actual, &expected);
                        let mut actual_ch = FsChallenger::new(b"direct-row-preparation");
                        let mut expected_ch = FsChallenger::new(b"direct-row-preparation");
                        let (actual, claims, _) =
                            super::super::prove_bounded_compact(actual, &mut actual_ch).unwrap();
                        let (expected, expected_claims, _) =
                            super::super::prove_bounded_compact(expected, &mut expected_ch)
                                .unwrap();
                        assert_eq!(
                            bincode::serialize(&actual).unwrap(),
                            bincode::serialize(&expected).unwrap()
                        );
                        assert_eq!(claims, expected_claims);
                        let mut verifier = FsChallenger::new(b"direct-row-preparation");
                        assert_eq!(
                            super::super::verify(&statement, &actual, &mut verifier).unwrap(),
                            claims
                        );
                        let next = actual_ch.sample_f128();
                        assert_eq!(next, expected_ch.sample_f128());
                        assert_eq!(next, verifier.sample_f128());
                        let field = SmallField::for_width(width).unwrap();
                        let kappa = 128 / field.bits;
                        for (raw, claim) in [&left, &right].into_iter().zip(&claims) {
                            let direct = raw.iter().enumerate().fold(F128::ZERO, |sum, (i, &v)| {
                                sum + field.embed(v)
                                    * claim.column_weights[i % kappa]
                                    * row_weight(&claim.row_point, i / kappa)
                            });
                            assert_eq!(direct, claim.value);
                        }
                    }
                });
        }
    }

    #[test]
    fn direct_rows_reject_invalid_shapes_and_logical_width_overflow() {
        for statement in [
            CommittedStatement { rows: 0, width: 64 },
            CommittedStatement { rows: 1, width: 64 },
            CommittedStatement {
                rows: 64,
                width: 129,
            },
            CommittedStatement {
                rows: 64,
                width: 65,
            },
            CommittedStatement {
                rows: (1usize << crate::MAX_LOG_ROWS) + 1,
                width: 64,
            },
        ] {
            assert!(
                prepare_bounded_from_fn(statement, |_| panic!("invalid shape called source"))
                    .is_err()
            );
        }
        for width in [0usize, 1, 3, 7, 9, 17, 33, 64] {
            let kappa = 128 / width.max(1).next_power_of_two();
            let rows = (kappa * kappa).max(8195);
            for side in 0..2 {
                let result = prepare_bounded_from_fn(CommittedStatement { rows, width }, |index| {
                    let mut values = [0; 2];
                    if index == rows - 1 {
                        values[side] = 1u128 << width;
                    }
                    values
                });
                assert!(
                    matches!(result, Err(Error::OutOfRange)),
                    "width={width}, side={side}"
                );
            }
        }
    }
}
