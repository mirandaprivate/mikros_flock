//! Bounded K64/kappa=2 column and constant-quotient aggregation.
//!
//! The column interpolants at nodes 0 and 1 have slopes a0+a1 and b0+b1.
//! Their product minus its interpolant is (X^2+X) times the product of the
//! slopes. The common shift z cancels in both slopes, so the quotient can
//! be accumulated in GF(2^64) coefficients without evaluating a sample.

use super::{Domain, Polys, aggregate_kernel, aggregate_tower::invert_binary_basis};
use crate::field::{FastField, carryless, evaluate_linear, from_raw, linear_tables, raw};
use flock_core::zerocheck::univariate_skip::SplitEqGhash;
use flock_field::F128;
use rayon::prelude::*;
use std::sync::OnceLock;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) mod aarch64;
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
mod avx512;

struct Scratch {
    parents: Option<Polys>,
    quotient: Polys,
}

impl Scratch {
    fn new(rows: usize, generate_parents: bool) -> Self {
        let polys = |columns: usize, degree: usize| Polys {
            count: rows * columns,
            degree,
            bits: 64,
            stride: degree * 8,
            bytes: vec![0; rows * columns * degree * 8],
        };
        Self {
            parents: generate_parents.then(|| polys(2, 2)),
            quotient: polys(1, 1),
        }
    }

    fn fill(&mut self, leaves: &Polys, start: usize, domain: &Domain) {
        let rows = self.quotient.count;
        let source = &leaves.bytes[start * 32..(start + rows) * 32];
        let mut parents = self.parents.as_mut().map(|p| p.bytes.chunks_exact_mut(32));
        for (input, quotient) in source
            .chunks_exact(32)
            .zip(self.quotient.bytes.chunks_exact_mut(8))
        {
            let word = |i: usize| {
                u64::from_le_bytes(input[i * 8..(i + 1) * 8].try_into().unwrap()) as u128
            };
            let [a0, a1, b0, b1] = [word(0), word(1), word(2), word(3)];
            if let Some(rows) = &mut parents {
                let coefficients = [
                    domain.base.multiply(a0, b0),
                    a0 ^ b0,
                    domain.base.multiply(a1, b1),
                    a1 ^ b1,
                ];
                for (out, coefficient) in rows.next().unwrap().chunks_exact_mut(8).zip(coefficients)
                {
                    out.copy_from_slice(&(coefficient as u64).to_le_bytes());
                }
            }
            let product = domain.base.multiply(a0 ^ a1, b0 ^ b1) as u64;
            quotient.copy_from_slice(&product.to_le_bytes());
        }
    }
}

/// Decompose shared equality weights into `K64 + alpha * K64`. Convert
/// each weight once; the row loop only accumulates unreduced K64 products.
pub(super) struct Coordinates {
    alpha: F128,
    decode: Vec<[F128; 256]>,
    embed_product: Vec<[F128; 256]>,
    #[cfg(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ),
        all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        )
    ))]
    x64: F128,
}

impl Coordinates {
    pub(super) fn shared() -> &'static Self {
        static COORDINATES: OnceLock<Coordinates> = OnceLock::new();
        COORDINATES.get_or_init(|| {
            let field = FastField::for_width(64).unwrap();
            // The GHASH generator has degree 128 over GF(2), hence degree
            // two over the actual embedded K64. Check the binary basis.
            let alpha = from_raw(2);
            let basis = std::array::from_fn(|i| {
                let power = field.base.basis()[i % 64];
                raw(if i < 64 { power } else { alpha * power })
            });
            let inverse = invert_binary_basis(&basis).expect("K64 tower basis has full rank");
            let beta = field.base.basis()[1];
            let beta64 = (0..6).fold(beta, |power, _| power.square());
            let powers: [F128; 128] = std::array::from_fn(|i| {
                let power = field.base.basis()[i % 64];
                if i < 64 { power } else { beta64 * power }
            });
            Self {
                alpha,
                decode: linear_tables(&inverse.map(from_raw)),
                embed_product: linear_tables(&powers),
                #[cfg(any(
                    all(
                        target_arch = "x86_64",
                        target_feature = "avx512f",
                        target_feature = "vpclmulqdq"
                    ),
                    all(
                        target_arch = "aarch64",
                        target_feature = "aes",
                        target_endian = "little"
                    )
                ))]
                x64: beta64,
            }
        })
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    pub(super) fn coordinates(&self, value: F128) -> [u64; 2] {
        let word = raw(evaluate_linear(&self.decode, raw(value)));
        [word as u64, (word >> 64) as u64]
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    pub(super) fn compose(&self, [lo, hi]: [u128; 2]) -> F128 {
        evaluate_linear(&self.embed_product, lo)
            + self.alpha * evaluate_linear(&self.embed_product, hi)
    }

    fn block(
        &self,
        leaves: &Polys,
        parent: Option<&Polys>,
        start: usize,
        weights: &[[u64; 2]],
        field: &FastField,
    ) -> [F128; 5] {
        let range = start * 32..(start + weights.len()) * 32;
        let parents = parent.map(|p| &p.bytes[range.clone()]);
        let leaves = &leaves.bytes[range];
        #[cfg(any(
            all(
                target_arch = "x86_64",
                target_feature = "avx512f",
                target_feature = "vpclmulqdq"
            ),
            all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            )
        ))]
        if weights.len() % 4 == 0 {
            #[cfg(target_arch = "aarch64")]
            use aarch64 as native;
            #[cfg(target_arch = "x86_64")]
            use avx512 as native;
            let (products, high_products) = native::block(leaves, parents, weights);
            let has_high = [parent.is_none(), false, parent.is_none(), false, true];
            return std::array::from_fn(|i| {
                let evaluate = |j| {
                    let value = evaluate_linear(&self.embed_product, products[i][j]);
                    if has_high[i] {
                        value + self.x64 * evaluate_linear(&self.embed_product, high_products[i][j])
                    } else {
                        value
                    }
                };
                evaluate(0) + self.alpha * evaluate(1)
            });
        }
        let parents = parents.map(|bytes| bytes.as_chunks::<32>().0);
        let mut products = [[0; 2]; 5];
        let decode_row = |row: &[u8; 32]| {
            let (words, _) = row.as_chunks::<8>();
            std::array::from_fn(|i| u64::from_le_bytes(words[i]))
        };
        let multiply = |a, b| field.multiply(u128::from(a), u128::from(b)) as u64;
        for (i, (row, &[lo, hi])) in leaves.as_chunks::<32>().0.iter().zip(weights).enumerate() {
            let [a0, a1, b0, b1] = decode_row(row);
            let [p0, s0, p1, s1] = match parents {
                Some(rows) => decode_row(&rows[i]),
                None => [multiply(a0, b0), a0 ^ b0, multiply(a1, b1), a1 ^ b1],
            };
            let quotient = multiply(a0 ^ a1, b0 ^ b1);
            for ([acc_lo, acc_hi], coefficient) in
                products.iter_mut().zip([p0, s0, p1, s1, quotient])
            {
                *acc_lo ^= carryless(coefficient, lo);
                *acc_hi ^= carryless(coefficient, hi);
            }
        }
        // Evaluating the unreduced polynomial at beta is equivalent to
        // reducing in K64 and embedding. It is linear and outside the row loop.
        products.map(|[lo, hi]| {
            evaluate_linear(&self.embed_product, lo)
                + self.alpha * evaluate_linear(&self.embed_product, hi)
        })
    }
}

fn use_coordinates(rows: usize) -> bool {
    rows >= 32
        && cfg!(any(
            all(target_arch = "x86_64", target_feature = "pclmulqdq"),
            all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            )
        ))
}

pub(super) fn warmup_hadamard() {
    #[cfg(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    ))]
    Coordinates::shared();
}

/// Weighted products at nodes 0 and 1 and their constant quotient. When
/// OUTPUT is enabled, the last two entries are the weighted C columns.
pub(super) fn hadamard<const OUTPUT: bool>(
    a: &[F128],
    b: &[F128],
    c: &[F128],
    rows: &[[F128; 2]],
) -> Option<[F128; 5]> {
    #[cfg(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    ))]
    if a.len() == b.len()
        && (!OUTPUT || a.len() == c.len())
        && a.len().is_power_of_two()
        && a.len().ilog2() as usize == rows.len()
        && use_coordinates(a.len())
    {
        use flock_core::pcs::functional::row_weights;
        let tower = Coordinates::shared();
        #[cfg(target_arch = "aarch64")]
        let field = FastField::for_width(64).ok()?;
        let n_lo = (rows.len() / 2).clamp(5, 11);
        let (lo, hi) = rows.split_at(n_lo);
        let weights = row_weights(lo)
            .into_iter()
            .map(|weight| {
                let w = evaluate_linear(&tower.decode, raw(weight));
                [w.lo, w.hi]
            })
            .collect::<Vec<_>>();
        let sums = row_weights(hi)
            .par_iter()
            .enumerate()
            .filter(|&(_, weight)| !weight.is_zero())
            .map(|(tile, &weight)| {
                let start = tile * weights.len();
                let end = start + weights.len();
                #[cfg(target_arch = "aarch64")]
                {
                    let mut products = [[0; 2]; 5];
                    for (row, ((a, b), &[lo, hi])) in a[start..end]
                        .iter()
                        .zip(&b[start..end])
                        .zip(&weights)
                        .enumerate()
                    {
                        let multiply = |a, b| field.multiply(u128::from(a), u128::from(b)) as u64;
                        let values = [
                            multiply(a.lo, b.lo),
                            multiply(a.hi, b.hi),
                            multiply(a.lo ^ a.hi, b.lo ^ b.hi),
                        ];
                        for ([acc_lo, acc_hi], value) in products[..3].iter_mut().zip(values) {
                            *acc_lo ^= carryless(value, lo);
                            *acc_hi ^= carryless(value, hi);
                        }
                        if OUTPUT {
                            let word = c[start + row];
                            for ([acc_lo, acc_hi], value) in
                                products[3..].iter_mut().zip([word.lo, word.hi])
                            {
                                *acc_lo ^= carryless(value, lo);
                                *acc_hi ^= carryless(value, hi);
                            }
                        }
                    }
                    // Applying the two relative coordinates to beta evaluates
                    // the unreduced K64 products in the extension, once per
                    // tile. The weighted sum can then absorb the high factor.
                    products.map(|[lo, hi]| {
                        weight
                            * (evaluate_linear(&tower.embed_product, lo)
                                + tower.alpha * evaluate_linear(&tower.embed_product, hi))
                    })
                }
                #[cfg(target_arch = "x86_64")]
                {
                    // SAFETY: The build enables the instructions, and the three
                    // equally sized slices contain complete groups of four words.
                    let c = if OUTPUT { &c[start..end] } else { &[] };
                    let (low, high) = unsafe {
                        avx512::hadamard::<OUTPUT>(&a[start..end], &b[start..end], c, &weights)
                    };
                    std::array::from_fn(|i| {
                        if !OUTPUT && i >= 3 {
                            return F128::ZERO;
                        }
                        let evaluate = |j| {
                            let value = evaluate_linear(&tower.embed_product, low[i][j]);
                            if i < 3 {
                                value + tower.x64 * evaluate_linear(&tower.embed_product, high[i][j])
                            } else {
                                value
                            }
                        };
                        weight * (evaluate(0) + tower.alpha * evaluate(1))
                    })
                }
            })
            .reduce(
                || [F128::ZERO; 5],
                |left, right| std::array::from_fn(|i| left[i] + right[i]),
            );
        return Some(sums);
    }
    let _ = (a, b, c, rows);
    None
}

/// Return the two column claims and the constant coefficient of the quotient.
/// Reuse the prepared parents when available, or regenerate one tile at a time.
#[cfg(test)]
pub(super) fn columns_and_quotient(
    leaves: &Polys,
    parent: Option<&Polys>,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    let [result] = columns_and_quotient_batch([(leaves, parent)], domain, point, powers);
    result
}

/// The two lockstep trees use the same equality point and powers of z. Decode
/// the low equality weights into the K64 tower once and keep that tile hot
/// while consuming the corresponding rows from both sources.
pub(super) fn columns_and_quotient_pair(
    sides: [(&Polys, Option<&Polys>); 2],
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> [(Vec<F128>, Vec<F128>); 2] {
    columns_and_quotient_batch(sides, domain, point, powers)
}

fn columns_and_quotient_batch<const SIDES: usize>(
    sides: [(&Polys, Option<&Polys>); SIDES],
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> [(Vec<F128>, Vec<F128>); SIDES] {
    assert_eq!(domain.kappa, 2);
    assert_eq!((domain.base.base.bits, domain.field.base.bits), (64, 64));
    assert!(powers.len() >= 3);
    debug_assert_eq!(powers[0], F128::ONE);
    let rows = sides[0].0.count / 4;
    assert!(rows.is_power_of_two());
    assert_eq!(point.len(), rows.ilog2() as usize);
    for (leaves, parent) in sides {
        assert_eq!((leaves.bits, leaves.degree, leaves.stride), (64, 1, 8));
        assert_eq!(leaves.count, rows * 4);
        assert_eq!(leaves.bytes.len(), rows * 32);
        if let Some(parent) = parent {
            assert_eq!(
                (parent.count, parent.degree, parent.bits),
                (rows * 2, 2, 64)
            );
            assert_eq!(parent.stride, 16);
            assert_eq!(parent.bytes.len(), rows * 32);
        }
    }

    let log_low = point.len().div_ceil(2);
    let eq = SplitEqGhash::with_n_hi(point, point.len() - log_low);
    assert_eq!(eq.lo.len() * eq.hi.len(), rows);
    let coordinates = use_coordinates(eq.lo.len()).then(|| {
        let tower = Coordinates::shared();
        let weights = eq
            .lo
            .iter()
            .map(|&weight| {
                let w = evaluate_linear(&tower.decode, raw(weight));
                [w.lo, w.hi]
            })
            .collect::<Vec<_>>();
        (tower, weights)
    });
    // A bounded number of jobs amortizes allocations over several high blocks.
    // At N=2^30, each scratch is 40*2^15 bytes (1.25 MiB), with one live scratch
    // per active worker. No scratch size grows linearly with the full source.
    let jobs = rayon::current_num_threads().max(1).saturating_mul(4);
    let chunk_len = eq.hi.len().div_ceil(jobs).max(1);
    let accumulate = |(chunk, hi_weights): (usize, &[F128])| {
        let mut scratch = coordinates.is_none().then(|| {
            Scratch::new(
                eq.lo.len(),
                sides.iter().any(|(_, parent)| parent.is_none()),
            )
        });
        let mut sums = [[F128::ZERO; 5]; SIDES];
        for (offset, &hi) in hi_weights.iter().enumerate() {
            let start = (chunk * chunk_len + offset) * eq.lo.len();
            for (sums, (leaves, parent)) in sums.iter_mut().zip(sides) {
                let weighted = if let Some((tower, weights)) = &coordinates {
                    tower.block(leaves, parent, start, weights, domain.base)
                } else {
                    let scratch = scratch.as_mut().unwrap();
                    scratch.fill(leaves, start, domain);
                    let (columns, column_start) = match parent {
                        Some(parent) => (parent, start),
                        None => (scratch.parents.as_ref().unwrap(), 0),
                    };
                    let columns =
                        aggregate_kernel::block(columns, 2, domain.base, column_start, &eq.lo);
                    let quotient =
                        aggregate_kernel::block(&scratch.quotient, 1, domain.base, 0, &eq.lo);
                    [columns[0], columns[1], columns[2], columns[3], quotient[0]]
                };
                for (sum, value) in sums.iter_mut().zip(weighted) {
                    *sum += value * hi;
                }
            }
        }
        sums
    };
    let zero = || [[F128::ZERO; 5]; SIDES];
    let add = |mut a: [[F128; 5]; SIDES], b: [[F128; 5]; SIDES]| {
        for (a, b) in a.iter_mut().zip(b) {
            for (a, b) in a.iter_mut().zip(b) {
                *a += b;
            }
        }
        a
    };
    let coefficients = if rayon::current_num_threads() == 1 {
        accumulate((0, &eq.hi))
    } else {
        eq.hi
            .par_chunks(chunk_len)
            .enumerate()
            .map(accumulate)
            .reduce(zero, add)
    };
    coefficients.map(|coefficients| {
        let evaluate = |i: usize| powers[2] + coefficients[i] + coefficients[i + 1] * powers[1];
        (vec![evaluate(0), evaluate(2)], vec![coefficients[4]])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bits::PackedBits,
        claims::row_weight,
        field::FastField,
        packed::{aggregate, prepare_parent_layer, prepare_parent_samples},
        permutation,
    };
    use flock_field::test_rng::Rng;
    use flock_transcript::challenger::{Challenger, FsChallenger};

    fn leaves(log_rows: usize, kind: usize) -> Polys {
        let count = 1usize << (log_rows + 2);
        let mut rng = Rng::new(0x6432_7189 ^ log_rows as u64);
        let values: Vec<u128> = (0..count)
            .map(|i| match kind {
                0 => rng.next_u64() as u128,
                1 => 0,
                2 => u64::MAX as u128,
                // Binary copy tags near the top of a 2^32-cell copy domain.
                4 => {
                    ((1u128 << 32) - count as u128 + i as u128)
                        | ((rng.next_u64() as u128 & 1) << 63)
                }
                // Exercise partial live groups and the zero-padded suffix.
                _ if i < count.saturating_sub(3) => rng.next_u64() as u128,
                _ => 0,
            })
            .collect();
        Polys::generate(count, 1, 64, |i, out| out[0] = values[i])
    }

    fn materialized(
        leaves: &Polys,
        parents: &Polys,
        domain: &Domain,
        point: &[F128],
        powers: &[F128],
    ) -> (Vec<F128>, Vec<F128>) {
        let samples = prepare_parent_samples(leaves, 2, domain);
        let columns = aggregate(parents, 2, domain.base, point, powers);
        let samples = aggregate(&samples, 1, domain.field, point, powers);
        let quotient = domain.quotient(&columns, &samples);
        (columns, quotient)
    }

    #[test]
    fn streamed_k64_matches_materialized_random_boolean_points_and_padding() {
        let domain = Domain::new(FastField::for_width(64).unwrap());
        let mut rng = Rng::new(0x6432_8197);
        for log_rows in [0, 1, 2, 3, 6, 10, 14] {
            for kind in 0..5 {
                let leaves = leaves(log_rows, kind);
                let parents = prepare_parent_layer(&leaves, 2, &domain);
                for point_kind in 0..4 {
                    let point: Vec<_> = (0..log_rows)
                        .map(|i| match point_kind {
                            0 => rng.f128(),
                            1 => F128::ZERO,
                            2 => F128::ONE,
                            _ if i % 2 == 0 => F128::ZERO,
                            _ => F128::ONE,
                        })
                        .collect();
                    let z = match point_kind {
                        1 => F128::ZERO,
                        2 => F128::ONE,
                        _ => rng.f128(),
                    };
                    let powers = [F128::ONE, z, z.square()];
                    let expected = materialized(&leaves, &parents, &domain, &point, &powers);
                    for parent in [None, Some(&parents)] {
                        assert_eq!(
                            columns_and_quotient(&leaves, parent, &domain, &point, &powers),
                            expected,
                            "log_rows={log_rows}, kind={kind}, point_kind={point_kind}, reuse={}",
                            parent.is_some()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn streamed_k64_matches_independent_extension_field_products() {
        let domain = Domain::new(FastField::for_width(64).unwrap());
        let leaves = leaves(5, 0);
        let mut rng = Rng::new(0x6432_9197);
        let point: Vec<_> = (0..5).map(|_| rng.f128()).collect();
        let z = rng.f128();
        let mut expected = [F128::ZERO; 3];
        for row in 0..leaves.count / 4 {
            let weight = row_weight(&point, row);
            let input: [F128; 4] =
                std::array::from_fn(|j| domain.base.base.embed(leaves.coefficient(4 * row + j, 0)));
            expected[0] += weight * (input[0] + z) * (input[2] + z);
            expected[1] += weight * (input[1] + z) * (input[3] + z);
            expected[2] += weight * (input[0] + input[1]) * (input[2] + input[3]);
        }
        assert_eq!(
            columns_and_quotient(&leaves, None, &domain, &point, &[F128::ONE, z, z.square()]),
            (expected[..2].to_vec(), expected[2..].to_vec())
        );
    }

    #[test]
    fn paired_k64_matches_both_independent_aggregates() {
        let domain = Domain::new(FastField::for_width(64).unwrap());
        let mut rng = Rng::new(0x6432_af11);
        let z = rng.f128();
        let powers = [F128::ONE, z, z.square()];
        for log_rows in [3, 10] {
            let left = leaves(log_rows, 0);
            let right = leaves(log_rows, 3);
            let left_parents = prepare_parent_layer(&left, 2, &domain);
            let right_parents = prepare_parent_layer(&right, 2, &domain);
            let point: Vec<_> = (0..log_rows).map(|_| rng.f128()).collect();
            let expected = [
                materialized(&left, &left_parents, &domain, &point, &powers),
                materialized(&right, &right_parents, &domain, &point, &powers),
            ];
            for threads in [1, 3] {
                let workers = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                workers.install(|| {
                    for left_parent in [None, Some(&left_parents)] {
                        for right_parent in [None, Some(&right_parents)] {
                            let actual = columns_and_quotient_pair(
                                [(&left, left_parent), (&right, right_parent)],
                                &domain,
                                &point,
                                &powers,
                            );
                            assert_eq!(actual, expected);
                        }
                    }
                });
            }
        }
    }

    #[cfg(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    ))]
    #[test]
    fn k64_hadamard_matches_independent_extension_field_products() {
        let field = FastField::for_width(64).unwrap();
        let mut rng = Rng::new(0x6432_f197);
        for log_rows in [5, 8, 14] {
            let a: Vec<_> = (0..1 << log_rows).map(|_| rng.f128()).collect();
            let b: Vec<_> = (0..1 << log_rows).map(|_| rng.f128()).collect();
            let c: Vec<_> = (0..1 << log_rows).map(|_| rng.f128()).collect();
            let mut rows: Vec<_> = (0..log_rows).map(|_| [rng.f128(), rng.f128()]).collect();
            rows[3][0] = rows[3][1];
            rows[4][1] = F128::ZERO;
            let expected =
                a.iter()
                    .zip(&b)
                    .enumerate()
                    .fold([F128::ZERO; 5], |mut sums, (row, (&a, &b))| {
                        let weight = rows
                            .iter()
                            .enumerate()
                            .fold(F128::ONE, |w, (i, pair)| w * pair[(row >> i) & 1]);
                        let [a0, a1, b0, b1] =
                            [a.lo, a.hi, b.lo, b.hi].map(|x| field.embed(x.into()));
                        sums[0] += weight * a0 * b0;
                        sums[1] += weight * a1 * b1;
                        sums[2] += weight * (a0 + a1) * (b0 + b1);
                        sums[3] += weight * field.embed(c[row].lo.into());
                        sums[4] += weight * field.embed(c[row].hi.into());
                        sums
                    });
            let unweighted_output = [
                expected[0],
                expected[1],
                expected[2],
                F128::ZERO,
                F128::ZERO,
            ];
            for threads in [1, 4] {
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                pool.install(|| {
                    assert_eq!(
                        hadamard::<true>(&a, &b, &c, &rows),
                        use_coordinates(a.len()).then_some(expected)
                    );
                    assert_eq!(
                        hadamard::<false>(&a, &b, &[], &rows),
                        use_coordinates(a.len()).then_some(unweighted_output)
                    );
                });
            }
        }
    }

    #[test]
    fn streamed_k64_is_identical_across_worker_counts() {
        let domain = Domain::new(FastField::for_width(64).unwrap());
        let leaves = leaves(12, 3);
        let mut rng = Rng::new(0x6432_a197);
        let point: Vec<_> = (0..12).map(|_| rng.f128()).collect();
        let z = rng.f128();
        let powers = [F128::ONE, z, z.square()];
        let parents = prepare_parent_layer(&leaves, 2, &domain);
        let expected = materialized(&leaves, &parents, &domain, &point, &powers);
        for threads in [1, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            assert_eq!(
                pool.install(|| columns_and_quotient(&leaves, None, &domain, &point, &powers)),
                expected,
                "threads={threads}"
            );
        }
    }

    #[test]
    fn five_coefficient_stream_preserves_full_proof_bytes_claims_and_transcript() {
        use crate::packed::{prepare_bounded, prove_bounded, prove_bounded_compact, verify};

        let mut rng = Rng::new(0x6432_b197);
        for (rows, width, sparse) in [(4096, 64, false), (259, 64, true), (259, 33, true)] {
            let values: Vec<_> = (0..rows)
                .map(|i| {
                    if !sparse {
                        rng.next_u64() as u128
                    } else {
                        // Sparse binary-plus-position tags, including the high
                        // label bit used by the 2^32-cell copy argument.
                        let label = (1u128 << 32) - rows as u128 + i as u128;
                        let bit = rng.next_u64() as u128 & 1;
                        if width == 64 {
                            label | (bit << 63)
                        } else {
                            (label << 1) | bit
                        }
                    }
                })
                .collect();
            let reversed: Vec<_> = values.iter().copied().rev().collect();
            let source = permutation::prepare(
                PackedBits::from_rows(&values, width).unwrap(),
                PackedBits::from_rows(&reversed, width).unwrap(),
            )
            .unwrap();
            // The ordinary bounded path retains the original materialized
            // six-coefficient aggregate as an independent protocol reference.
            let mut reference_ch = FsChallenger::new(b"k64-five-coefficient-stream");
            let (reference, reference_claims, _) =
                prove_bounded(prepare_bounded(&source).unwrap(), &mut reference_ch).unwrap();
            let mut streamed_ch = FsChallenger::new(b"k64-five-coefficient-stream");
            let (streamed, streamed_claims, _) =
                prove_bounded_compact(prepare_bounded(&source).unwrap(), &mut streamed_ch).unwrap();
            assert_eq!(
                bincode::serialize(&streamed).unwrap(),
                bincode::serialize(&reference).unwrap(),
                "rows={rows}, width={width}"
            );
            assert_eq!(streamed_claims, reference_claims);
            let mut verifier_ch = FsChallenger::new(b"k64-five-coefficient-stream");
            assert_eq!(
                verify(source.statement(), &streamed, &mut verifier_ch).unwrap(),
                streamed_claims
            );
            let next = reference_ch.sample_f128();
            assert_eq!(streamed_ch.sample_f128(), next);
            assert_eq!(verifier_ch.sample_f128(), next);
        }
    }
}
