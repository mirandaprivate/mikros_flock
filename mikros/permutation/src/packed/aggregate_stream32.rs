//! K32/kappa=4 aggregation with bounded coefficient tiles.
//!
//! A tile reads each pair of four-column child rows once and aggregates the
//! high Lagrange product coefficients. The supplementary-point implementation
//! remains available for comparison. Both can reuse prepared parent columns.

use super::{Domain, Polys, aggregate_kernel, aggregate_tower};
use crate::field::{FastField, carryless};
use flock_core::zerocheck::univariate_skip::SplitEqGhash;
use flock_field::F128;
use rayon::prelude::*;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) mod aarch64;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
mod quotient_aarch64;

#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
mod evaluated_upper;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "vpclmulqdq"
))]
mod avx512;

type ByteTables<const SAMPLES: usize> = [[[u32; SAMPLES]; 256]; 4];

fn byte_tables<const SAMPLES: usize>(
    field: &FastField,
    mut images: [u128; SAMPLES],
) -> Box<ByteTables<SAMPLES>> {
    let mut tables = Box::new([[[0; SAMPLES]; 256]; 4]);
    for table in tables.iter_mut() {
        let basis: [[u32; SAMPLES]; 8] = std::array::from_fn(|_| {
            let image = images.map(|value| value as u32);
            images = images.map(|value| field.multiply_by_x(value));
            image
        });
        for value in 1usize..256 {
            let image = basis[value.trailing_zeros() as usize];
            let previous = table[value & (value - 1)];
            table[value] = std::array::from_fn(|sample| previous[sample] ^ image[sample]);
        }
    }
    tables
}

/// For a cubic P and translation delta, P(X+delta)+P(X) is a constant
/// plus a quadratic determined by P's leading coefficient. On the four-point
/// additive domain, that coefficient is proportional to the XOR of P's
/// values. Only this XOR needs a different multiplier at each shifted node.
pub(super) struct Interpolation {
    first_difference: Box<ByteTables<1>>,
    second_difference: Box<ByteTables<1>>,
    sum: Box<ByteTables<3>>,
}

impl Interpolation {
    pub(super) fn new(domain: &Domain) -> Self {
        debug_assert_eq!(domain.kappa, 4);
        let at_first = &domain.off_weights[0];
        let first = at_first[1] ^ at_first[3];
        let second = at_first[2] ^ at_first[3];
        // Sample j is the translate of node j. After adding P(j), the
        // coefficients on P(1)+P(0) and P(2)+P(0) are independent of j.
        let sum = std::array::from_fn(|sample| {
            let weights = &domain.off_weights[sample];
            debug_assert_eq!(first, weights[1] ^ weights[3] ^ u128::from(sample == 1));
            debug_assert_eq!(second, weights[2] ^ weights[3] ^ u128::from(sample == 2));
            weights[3]
        });
        Self {
            first_difference: byte_tables(domain.field, [first]),
            second_difference: byte_tables(domain.field, [second]),
            sum: byte_tables(domain.field, sum),
        }
    }

    #[inline]
    fn evaluate(&self, &[a, b, c, d]: &[u32; 4]) -> [u32; 3] {
        let first = (a ^ b).to_le_bytes();
        let second = (a ^ c).to_le_bytes();
        let sum = (a ^ b ^ c ^ d).to_le_bytes();
        let mut shared = 0;
        let mut values = [a, b, c];
        for byte in 0..4 {
            shared ^= self.first_difference[byte][first[byte] as usize][0];
            shared ^= self.second_difference[byte][second[byte] as usize][0];
            let translated = self.sum[byte][sum[byte] as usize];
            for (value, translation) in values.iter_mut().zip(translated) {
                *value ^= translation;
            }
        }
        values.map(|value| value ^ shared)
    }

    #[inline]
    pub(super) fn pair(&self, a: &[u32; 4], b: &[u32; 4]) -> ([u32; 3], [u32; 3]) {
        (self.evaluate(a), self.evaluate(b))
    }
}

/// Coefficients below the implicit leading one. Degree two uses three field
/// products via Karatsuba; additions and the fixed monic terms are XORs.
#[inline]
pub(super) fn monic_product(
    a: [u32; 2],
    b: [u32; 2],
    degree: usize,
    field: &FastField,
) -> [u32; 4] {
    let p0 = field.multiply(a[0] as u128, b[0] as u128) as u32;
    if degree == 1 {
        return [p0, a[0] ^ b[0], 0, 0];
    }
    let p11 = field.multiply(a[1] as u128, b[1] as u128) as u32;
    let cross = field.multiply((a[0] ^ a[1]) as u128, (b[0] ^ b[1]) as u128) as u32;
    [p0, cross ^ p0 ^ p11, p11 ^ a[0] ^ b[0], a[1] ^ b[1]]
}

#[inline]
fn lagrange_forms([a, b, c, d]: [u32; 4], modulus: u32) -> [u32; 5] {
    let times_x = |x: u32| (x << 1) ^ (modulus & 0u32.wrapping_sub(x >> 31));
    let difference = b ^ d;
    let shifted = times_x(c ^ d);
    let s = a ^ b ^ c ^ d;
    let t = difference ^ shifted;
    let u = difference ^ times_x(shifted);
    [s, t, u, s ^ t, s ^ u]
}

#[inline]
fn high_terms<const DEGREE: usize>(
    a: &[[u32; 2]; 4],
    b: &[[u32; 2]; 4],
    modulus: u32,
) -> [[u64; 3]; 3] {
    // With nodes 0, 1, t, 1+t, the unnormalized cubic, quadratic and
    // linear coefficients are S, T and U+7S respectively. The 7S cross
    // terms cancel in p4. Common monic fingerprint terms cancel in all
    // three forms. Five products recover p4, p5 and p6 by polarization.
    let forms = |row: &[[u32; 2]; 4], i| lagrange_forms(row.map(|entry| entry[i]), modulus);
    let multiply = |a: u32, b: u32| carryless(u64::from(a), u64::from(b)) as u64;
    let a0 = forms(a, 0);
    let b0 = forms(b, 0);
    let mut terms = [[0; 5]; 3];
    for i in 0..5 {
        terms[0][i] = multiply(a0[i], b0[i]);
    }
    if DEGREE == 2 {
        let a1 = forms(a, 1);
        let b1 = forms(b, 1);
        for i in 0..5 {
            terms[2][i] = multiply(a1[i], b1[i]);
            terms[1][i] = multiply(a0[i] ^ a1[i], b0[i] ^ b1[i]) ^ terms[0][i] ^ terms[2][i];
        }
    }
    terms.map(|[s, t, u, st, su]| [su ^ s ^ u ^ t, st ^ s ^ t, s])
}

struct Scratch {
    parents: Option<Polys>,
    // Three polynomials in the fingerprint variable. For supplementary
    // samples, higher terms are recovered from the parent columns.
    products: Polys,
}

impl Scratch {
    fn new(rows: usize, degree: usize, generate_parents: bool) -> Self {
        let polys = |columns: usize, degree: usize| Polys {
            count: rows * columns,
            degree,
            bits: 32,
            stride: degree * 4,
            bytes: vec![0; rows * columns * degree * 4],
        };
        Self {
            parents: generate_parents.then(|| polys(4, 2 * degree)),
            products: polys(3, 2 * degree - 1),
        }
    }

    fn fill<const DIRECT: bool, const DEGREE: usize>(
        &mut self,
        prev: &Polys,
        start: usize,
        interpolation: Option<&Interpolation>,
        field: &FastField,
        simd_quotient: bool,
    ) {
        let degree = DEGREE;
        debug_assert_eq!(prev.degree, degree);
        let modulus = field.multiply_by_x(1 << 31) as u32;
        let rows = self.products.count / 3;
        let row_bytes = 8 * prev.stride;
        let input = &prev.bytes[start * row_bytes..(start + rows) * row_bytes];
        let first = if DIRECT && simd_quotient && self.parents.is_none() {
            #[cfg(all(
                target_arch = "x86_64",
                target_feature = "avx512f",
                target_feature = "avx512bw",
                target_feature = "vpclmulqdq"
            ))]
            {
                avx512::fill_prefix::<DEGREE>(input, &mut self.products.bytes, field)
            }
            #[cfg(not(all(
                target_arch = "x86_64",
                target_feature = "avx512f",
                target_feature = "avx512bw",
                target_feature = "vpclmulqdq"
            )))]
            {
                0
            }
        } else {
            0
        };
        for (row, input) in input.chunks_exact(row_bytes).enumerate().skip(first) {
            let mut a = [[0u32; 2]; 4];
            let mut b = [[0u32; 2]; 4];
            for column in 0..4 {
                for nu in 0..degree {
                    let a_offset = (column * degree + nu) * 4;
                    let b_offset = ((4 + column) * degree + nu) * 4;
                    a[column][nu] =
                        u32::from_le_bytes(input[a_offset..a_offset + 4].try_into().unwrap());
                    b[column][nu] =
                        u32::from_le_bytes(input[b_offset..b_offset + 4].try_into().unwrap());
                }
            }
            if let Some(parents) = &mut self.parents {
                for column in 0..4 {
                    let product = monic_product(a[column], b[column], degree, field);
                    let begin = (row * 4 + column) * parents.stride;
                    for (out, coefficient) in parents.bytes[begin..begin + parents.stride]
                        .chunks_exact_mut(4)
                        .zip(product)
                    {
                        out.copy_from_slice(&coefficient.to_le_bytes());
                    }
                }
            }
            if DIRECT {
                let terms = high_terms::<DEGREE>(&a, &b, modulus);
                let coefficients = 2 * degree - 1;
                let start = row * 3 * coefficients * 4;
                let output = &mut self.products.bytes[start..start + 3 * coefficients * 4];
                for (channel, term) in output.chunks_exact_mut(coefficients * 4).enumerate() {
                    for (bytes, coefficients) in term.chunks_exact_mut(4).zip(terms) {
                        bytes.copy_from_slice(
                            &field.reduce_product32(coefficients[channel]).to_le_bytes(),
                        );
                    }
                }
                continue;
            }
            let mut mixed_a = [[0u32; 2]; 3];
            let mut mixed_b = [[0u32; 2]; 3];
            for nu in 0..degree {
                let (a, b) = interpolation
                    .unwrap()
                    .pair(&a.map(|x| x[nu]), &b.map(|x| x[nu]));
                for sample in 0..3 {
                    mixed_a[sample][nu] = a[sample];
                    mixed_b[sample][nu] = b[sample];
                }
            }
            for sample in 0..3 {
                let product = monic_product(mixed_a[sample], mixed_b[sample], degree, field);
                let begin = (row * 3 + sample) * self.products.stride;
                for (out, coefficient) in self.products.bytes[begin..begin + self.products.stride]
                    .chunks_exact_mut(4)
                    .zip(product)
                {
                    out.copy_from_slice(&coefficient.to_le_bytes());
                }
            }
        }
    }
}

/// Form and consume sample coefficients in one pass. Multiplying the raw
/// carryless sample product by a K32 weight coordinate and reducing the dot
/// at the end gives the same field result as reducing every sample first.
fn sample_dot<const DEGREE: usize, const CHANNELS: usize, const ROW_BYTES: usize>(
    bytes: &[u8],
    interpolation: &Interpolation,
    weights: &aggregate_tower::Weights,
) -> Vec<F128> {
    debug_assert_eq!(ROW_BYTES, 8 * DEGREE * 4);
    debug_assert_eq!(CHANNELS, 3 * (2 * DEGREE - 1));
    let mut dots = [[0u128; 4]; CHANNELS];
    for (row, input) in bytes.as_chunks::<ROW_BYTES>().0.iter().enumerate() {
        let (words, _) = input.as_chunks::<4>();
        let mut mixed_a = [[0u32; DEGREE]; 3];
        let mut mixed_b = [[0u32; DEGREE]; 3];
        for nu in 0..DEGREE {
            let a = std::array::from_fn(|c| u32::from_le_bytes(words[c * DEGREE + nu]));
            let b = std::array::from_fn(|c| u32::from_le_bytes(words[(4 + c) * DEGREE + nu]));
            let (a, b) = interpolation.pair(&a, &b);
            for sample in 0..3 {
                mixed_a[sample][nu] = a[sample];
                mixed_b[sample][nu] = b[sample];
            }
        }
        let weight = weights.coordinates(row).map(u64::from);
        let multiply = |a, b| carryless(u64::from(a), u64::from(b)) as u64;
        for sample in 0..3 {
            let a = mixed_a[sample];
            let b = mixed_b[sample];
            let p0 = multiply(a[0], b[0]);
            let offset = sample * (2 * DEGREE - 1);
            for (sum, &w) in dots[offset].iter_mut().zip(&weight) {
                *sum ^= carryless(p0, w);
            }
            if DEGREE == 2 {
                let p11 = multiply(a[1], b[1]);
                let cross = multiply(a[0] ^ a[1], b[0] ^ b[1]);
                let p1 = cross ^ p0 ^ p11;
                let p2 = p11 ^ u64::from(a[0] ^ b[0]);
                for (sum, &w) in dots[offset + 1].iter_mut().zip(&weight) {
                    *sum ^= carryless(p1, w);
                }
                for (sum, &w) in dots[offset + 2].iter_mut().zip(&weight) {
                    *sum ^= carryless(p2, w);
                }
            }
        }
    }
    dots.into_iter().map(|p| weights.compose_wide(p)).collect()
}

/// Accumulate the high Lagrange product coefficients directly in the weight
/// tower. Each raw degree-62 product occupies one machine word. By linearity
/// it need not be reduced or materialized before multiplying the low weights.
fn quotient_dot<const DEGREE: usize, const CHANNELS: usize, const ROW_BYTES: usize>(
    bytes: &[u8],
    weights: &aggregate_tower::Weights,
    modulus: u32,
) -> Vec<F128> {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if DEGREE == 1 && bytes.len() >= 32 * 64 {
        return quotient_aarch64::degree_one(bytes, weights, modulus);
    }
    debug_assert_eq!(ROW_BYTES, 8 * DEGREE * 4);
    debug_assert_eq!(CHANNELS, 3 * (2 * DEGREE - 1));
    let mut dots = [[0u128; 4]; CHANNELS];
    for (row, input) in bytes.as_chunks::<ROW_BYTES>().0.iter().enumerate() {
        let words = input.as_chunks::<4>().0;
        let read = |side: usize, column: usize| {
            let base = (4 * side + column) * DEGREE;
            let lo = u32::from_le_bytes(words[base]);
            let hi = if DEGREE == 2 {
                u32::from_le_bytes(words[base + 1])
            } else {
                0
            };
            [lo, hi]
        };
        let [a, b] = [0, 1].map(|side| std::array::from_fn(|col| read(side, col)));
        let products = high_terms::<DEGREE>(&a, &b, modulus);
        let weights = weights.coordinates(row).map(u64::from);
        for (channel, sums) in dots.chunks_exact_mut(2 * DEGREE - 1).enumerate() {
            for (sum, product) in sums.iter_mut().zip(products.map(|row| row[channel])) {
                for (sum, w) in sum.iter_mut().zip(weights) {
                    *sum ^= carryless(product, w);
                }
            }
        }
    }
    dots.into_iter().map(|p| weights.compose_wide(p)).collect()
}

/// Exactly the columns and samples obtained by materializing the next layer
/// and all off-domain products, then calling `aggregate` on each. `parent`
/// optionally reuses that already-prepared next layer, avoiding recomputation.
///
/// No transcript calls, challenge restrictions, or witness-dependent pruning
/// occur here. Boolean challenge coordinates and zero-padded sources retain
/// the same equality weights as the materialized path.
#[cfg(test)]
pub(super) fn columns_and_samples(
    prev: &Polys,
    parent: Option<&Polys>,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    columns_and_products::<false>(prev, parent, domain, point, powers)
}

/// Return the column claims and the monomial coefficients of the quotient.
pub(super) fn columns_and_quotient(
    prev: &Polys,
    parent: Option<&Polys>,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    columns_and_products::<true>(prev, parent, domain, point, powers)
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
#[inline(never)]
pub(super) fn leaf_messages_by_parity(
    sides: [(&Polys, &Polys); 2],
    domain: &Domain,
    remaining: &[F128],
    powers: &[F128],
    rho: &[F128],
    known: [[F128; 2]; 2],
) -> [[(Vec<F128>, Vec<F128>); 2]; 2] {
    // The two parities reuse one low equality table for both sides.
    let eq = SplitEqGhash::with_n_hi(remaining, remaining.len().saturating_sub(11));
    let weights = aggregate_tower::prepare_leaf_quotient(&eq.lo)
        .expect("the K32 tower has full rank");
    let column_weights = aggregate_tower::EvenOddWeights::new(
        weights.quotient_coordinates().expect("conditional leaf dots require compact weights"),
    );
    let modulus = domain.base.reduction_constants32().0;
    let inv = rho[3].inv();
    let bytes_per_block = 64 * eq.lo.len();
    std::array::from_fn(|side| {
        let (prev, parent) = sides[side];
        let known = known[side];
        assert_eq!(prev.bytes.len(), eq.hi.len() * bytes_per_block);
        assert_eq!(parent.bytes.len(), prev.bytes.len());
        let mut columns = [[F128::ZERO; 6]; 2];
        let mut quotients = [[F128::ZERO; 3]; 2];
        for (block, &high) in eq.hi.iter().enumerate() {
            if high.is_zero() {
                continue;
            }
            let range = block * bytes_per_block..(block + 1) * bytes_per_block;
            let c = aggregate_tower::block_first_three_columns_by_parity(
                &parent.bytes[range.clone()],
                &weights,
                &column_weights,
            );
            let q = quotient_aarch64::degree_one_by_parity(&prev.bytes[range], &weights, modulus);
            for parity in 0..2 {
                for (total, term) in columns[parity].iter_mut().zip(c[parity]) {
                    *total += term * high;
                }
                for (total, term) in quotients[parity].iter_mut().zip(q[parity]) {
                    *total += term * high;
                }
            }
        }
        std::array::from_fn(|parity| {
            let mut c = [F128::ZERO; 4];
            for (value, [constant, linear]) in c[..3]
                .iter_mut()
                .zip(columns[parity].as_chunks::<2>().0)
            {
                *value = powers[2] + *constant + powers[1] * *linear;
            }
            c[3] = c[..3].iter().zip(rho)
                .fold(known[parity], |sum, (&column, &weight)| sum + weight * column)
                * inv;
            (c.to_vec(), domain.quotient_from_high_terms(quotients[parity]))
        })
    })
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
#[inline(never)]
pub(super) fn leaf_messages_from_evaluated_parents(
    leaves: [&Polys; 2],
    parents: [&[F128]; 2],
    domain: &Domain,
    remaining: &[F128],
    rho: &[F128],
    known: [[F128; 2]; 2],
) -> [[(Vec<F128>, Vec<F128>); 2]; 2] {
    let eq = SplitEqGhash::with_n_hi(remaining, remaining.len().saturating_sub(11));
    let weights = aggregate_tower::prepare_leaf_quotient(&eq.lo)
        .expect("the K32 tower has full rank");
    let modulus = domain.base.reduction_constants32().0;
    let inverse = (!rho[3].is_zero()).then(|| rho[3].inv());
    let rows_per_block = eq.lo.len();
    let fields_per_block = 8 * rows_per_block;
    let bytes_per_block = 64 * rows_per_block;

    std::array::from_fn(|side| {
        assert_eq!(leaves[side].bytes.len(), eq.hi.len() * bytes_per_block);
        assert_eq!(parents[side].len(), eq.hi.len() * fields_per_block);
        let mut columns = [[F128::ZERO; 4]; 2];
        let mut quotients = [[F128::ZERO; 3]; 2];
        for (block, &high) in eq.hi.iter().enumerate() {
            if high.is_zero() {
                continue;
            }
            let child = &leaves[side].bytes[block * bytes_per_block..(block + 1) * bytes_per_block];
            let parent = &parents[side][block * fields_per_block..(block + 1) * fields_per_block];
            let q = quotient_aarch64::degree_one_by_parity(child, &weights, modulus);
            let paired = inverse.map(|_| evaluated_upper::projected_leaf_columns_by_parity(parent, &eq.lo));
            for parity in 0..2 {
                if let Some(paired) = paired {
                    for (total, term) in columns[parity].iter_mut().zip(paired[parity]) {
                        *total += high * term;
                    }
                } else {
                    let c = super::aggregate_kernel::projected_dot_window::<8, 4>(parent, &eq.lo, parity * 4);
                    for (total, term) in columns[parity].iter_mut().zip(c) {
                        *total += high * term;
                    }
                }
                for (total, term) in quotients[parity].iter_mut().zip(q[parity]) {
                    *total += high * term;
                }
            }
        }
        std::array::from_fn(|parity| {
            let mut c = columns[parity];
            if let Some(inverse) = inverse {
                c[3] = c[..3].iter().zip(rho)
                    .fold(known[side][parity], |sum, (&column, &weight)| sum + weight * column)
                    * inverse;
            }
            (c.to_vec(), domain.quotient_from_high_terms(quotients[parity]))
        })
    })
}

/// Initialize the public K32 tower before an online Hadamard proof.
pub(super) fn warmup_hadamard() {
    #[cfg(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    ))]
    let _ = aggregate_tower::prepare(&[]);
}

/// Produce the four ordinary columns and the three monomial quotient
/// coefficients, using the same K32 product forms as a grand-product leaf.
pub(super) fn hadamard(
    a: &[F128],
    b: &[F128],
    rows: &[[F128; 2]],
    domain: &Domain,
) -> Option<(Vec<F128>, Vec<F128>)> {
    #[cfg(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    ))]
    {
        if a.len() < 64
            || a.len() != b.len()
            || !a.len().is_power_of_two()
            || rows.len() != a.len().ilog2() as usize
            || domain.base.base.bits != 32
        {
            return None;
        }

        // The row tensor is low-bit-first. Preserve both coordinates even
        // when their sum is zero, and reuse the low table across high blocks.
        use flock_core::pcs::functional::row_weights;
        let jobs = rayon::current_num_threads().next_power_of_two();
        let low_bits = (rows.len().saturating_sub(jobs.ilog2() as usize)).clamp(2, 9);
        let (low, high) = rows.split_at(low_bits);
        let low = row_weights(low);
        let high = row_weights(high);
        let weights = aggregate_tower::prepare(&low)?;
        let blocks = high.len().div_ceil(jobs.saturating_mul(4));
        let zero = [F128::ZERO; 7];
        let sums = high
            .par_chunks(blocks)
            .enumerate()
            .map(|(chunk, high)| {
                let mut sums = zero;
                for (block, &scale) in high.iter().enumerate() {
                    if scale.is_zero() {
                        continue;
                    }
                    let start = (chunk * blocks + block) * low.len();
                    let end = start + low.len();
                    #[cfg(target_arch = "x86_64")]
                    let products = avx512::hadamard_block(
                        &a[start..end],
                        &b[start..end],
                        &weights,
                        domain.base,
                    );
                    #[cfg(target_arch = "aarch64")]
                    let products =
                        hadamard_block_pmull(&a[start..end], &b[start..end], &weights, domain.base);
                    for (sum, product) in sums.iter_mut().zip(products) {
                        *sum += product * scale;
                    }
                }
                sums
            })
            .reduce(
                || zero,
                |left, right| std::array::from_fn(|i| left[i] + right[i]),
            );
        let [a, b, c, d, p4, p5, p6] = sums;
        return Some((
            vec![a, b, c, d],
            domain.quotient_from_high_terms([p4, p5, p6]),
        ));
    }
    #[allow(unreachable_code)]
    {
        let _ = (a, b, rows, domain);
        None
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
fn hadamard_block_pmull(
    a: &[F128],
    b: &[F128],
    weights: &aggregate_tower::Weights,
    field: &FastField,
) -> [F128; 7] {
    let coordinates = |value: F128| {
        [
            value.lo as u32,
            (value.lo >> 32) as u32,
            value.hi as u32,
            (value.hi >> 32) as u32,
        ]
    };
    let modulus = field.multiply_by_x(1 << 31) as u32;
    let multiply = |a, b| carryless(u64::from(a), u64::from(b)) as u64;
    let mut sums = [[0; 4]; 7];
    for (row, (&a, &b)) in a.iter().zip(b).enumerate() {
        let a = coordinates(a);
        let b = coordinates(b);
        let [p0, p1, p2, p3] = std::array::from_fn(|i| multiply(a[i], b[i]));
        let [a, b] = [a, b].map(|row| lagrange_forms(row, modulus));
        let [s, t, u, st, su] = std::array::from_fn(|i| multiply(a[i], b[i]));
        let products = [p0, p1, p2, p3, su ^ s ^ u ^ t, st ^ s ^ t, s];
        let weight = weights.coordinates(row);
        for (sums, product) in sums.iter_mut().zip(products) {
            for (sum, coordinate) in sums.iter_mut().zip(weight) {
                *sum ^= carryless(product, u64::from(coordinate));
            }
        }
    }
    sums.map(|sum| weights.compose_wide(sum))
}

fn columns_and_products<const DIRECT: bool>(
    prev: &Polys,
    parent: Option<&Polys>,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    assert_eq!((prev.bits, domain.kappa), (32, 4));
    assert!(matches!(prev.degree, 1 | 2));
    assert_eq!((domain.base.base.bits, domain.field.base.bits), (32, 32));
    assert_eq!(prev.stride, prev.degree * 4);
    assert_eq!(prev.bytes.len(), prev.count * prev.stride);
    assert_eq!(prev.count % 8, 0);
    if !DIRECT {
        assert_eq!(domain.off_weights.len(), 3);
        for weights in &domain.off_weights {
            assert_eq!(weights.len(), 4);
            assert_eq!(weights.iter().fold(0, |sum, &value| sum ^ value), 1);
        }
    }
    let rows = prev.count / 8;
    assert!(rows.is_power_of_two());
    assert_eq!(point.len(), rows.ilog2() as usize);
    let degree = 2 * prev.degree;
    assert!(powers.len() > degree);
    if let Some(parent) = parent {
        assert_eq!(
            (parent.count, parent.degree, parent.bits),
            (rows * 4, degree, 32)
        );
        assert_eq!(parent.stride, degree * 4);
        assert_eq!(parent.bytes.len(), parent.count * parent.stride);
    }

    let high_bits = point.len() / 2;
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    let high_bits =
        if DIRECT && parent.is_some() && rows >= 1 << 16 && rayon::current_num_threads() == 1 {
            // Amortize the tower recomposition across larger low blocks.
            let low_bits = if prev.degree == 1 { 11 } else { 10 };
            high_bits.min(point.len().saturating_sub(low_bits))
        } else {
            high_bits
        };
    let eq = SplitEqGhash::with_n_hi(point, high_bits);
    assert_eq!(eq.lo.len() * eq.hi.len(), rows);
    let interpolation = (!DIRECT).then(|| Interpolation::new(domain));
    let simd_quotient = DIRECT
        && cfg!(all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "vpclmulqdq"
        ));
    let parent_count = 4 * degree;
    let sample_count = 3 * (degree - 1);
    // Both parent and sample dots use the same low tensor. A tower split
    // of that tensor is independent of the coefficient tiles and is shared
    // by every high block.
    let tower = (cfg!(any(
        all(
            target_arch = "x86_64",
            target_feature = "pclmulqdq",
            not(target_feature = "vpclmulqdq")
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    )) && eq.lo.len() >= 32)
        .then(|| {
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            ))]
            if DIRECT
                && prev.degree == 1
                && parent.is_some()
                && eq.lo.len() >= 64
                && rayon::current_num_threads() == 1
            {
                return aggregate_tower::prepare_leaf_quotient(&eq.lo);
            }
            aggregate_tower::prepare(&eq.lo)
        })
        .flatten();
    let parent_plan = parent
        .filter(|_| tower.is_none())
        .map(|p| aggregate_kernel::Plan::new(p, 4, domain.base, &eq.lo));
    let fused_samples = !DIRECT
        && parent.is_some()
        && tower.is_some()
        && cfg!(all(
            target_arch = "x86_64",
            target_feature = "pclmulqdq",
            not(target_feature = "vpclmulqdq")
        ));
    let fused_direct = DIRECT
        && parent.is_some()
        && tower.is_some()
        && cfg!(all(target_arch = "aarch64", target_feature = "aes"));
    // A quotient row covers eight source values. Use the fused kernel from
    // 2^22 source values, leaving smaller instances on the tiled path.
    let fused_quotient_weights = (simd_quotient
        && prev.degree == 1
        && parent_plan.is_some()
        && eq.lo.len() >= 4
        && rows >= 1 << 19)
        .then(|| aggregate_tower::prepare(&eq.lo))
        .flatten();
    let jobs = rayon::current_num_threads().max(1).saturating_mul(4);
    let chunk_len = eq.hi.len().div_ceil(jobs).max(1);
    let skip_zero = rows >= 1 << 16;
    let children_block_bytes = eq.lo.len() * 8 * prev.stride;
    let parent_block_bytes = eq.lo.len() * parent_count * 4;
    let coefficients = eq
        .hi
        .par_chunks(chunk_len)
        .enumerate()
        .map(|(chunk, hi_weights)| {
            let mut scratch = (!fused_samples && !fused_direct && fused_quotient_weights.is_none())
                .then(|| Scratch::new(eq.lo.len(), prev.degree, parent.is_none()));
            let mut sums = vec![F128::ZERO; parent_count + sample_count];
            for (offset, &hi) in hi_weights.iter().enumerate() {
                let block = chunk * chunk_len + offset;
                let start = block * eq.lo.len();
                // A zero coefficient tile contributes no non-leading product
                // coefficient. The shared monic terms are restored below.
                if skip_zero
                    && super::projection_kernel::zero_tile(
                        &prev.bytes[block * children_block_bytes..][..children_block_bytes],
                    )
                    && parent.is_none_or(|parent| {
                        super::projection_kernel::zero_tile(
                            &parent.bytes[block * parent_block_bytes..][..parent_block_bytes],
                        )
                    })
                {
                    continue;
                }
                if let Some(scratch) = &mut scratch {
                    match prev.degree {
                        1 => scratch.fill::<DIRECT, 1>(
                            prev,
                            start,
                            interpolation.as_ref(),
                            domain.base,
                            simd_quotient,
                        ),
                        2 => scratch.fill::<DIRECT, 2>(
                            prev,
                            start,
                            interpolation.as_ref(),
                            domain.base,
                            simd_quotient,
                        ),
                        _ => unreachable!("unsupported K32 child degree"),
                    }
                }
                let (columns, samples) = if let Some(weights) = &fused_quotient_weights {
                    #[cfg(all(
                        target_arch = "x86_64",
                        target_feature = "avx512f",
                        target_feature = "avx512bw",
                        target_feature = "vpclmulqdq"
                    ))]
                    {
                        let first = start * 32;
                        let input = &prev.bytes[first..first + eq.lo.len() * 32];
                        (
                            parent_plan.as_ref().unwrap().block(start),
                            avx512::degree_one_tower_dot(input, weights, domain.base).to_vec(),
                        )
                    }
                    #[cfg(not(all(
                        target_arch = "x86_64",
                        target_feature = "avx512f",
                        target_feature = "avx512bw",
                        target_feature = "vpclmulqdq"
                    )))]
                    {
                        let _ = weights;
                        unreachable!("fused quotient requires native K32 SIMD")
                    }
                } else if let Some(tower) = &tower {
                    let parent_bytes = match parent {
                        Some(parent) => {
                            let left = start * parent_count * 4;
                            &parent.bytes[left..left + eq.lo.len() * parent_count * 4]
                        }
                        None => &scratch.as_ref().unwrap().parents.as_ref().unwrap().bytes,
                    };
                    let samples = if let Some(scratch) = &scratch {
                        aggregate_tower::block(&scratch.products.bytes, sample_count, tower)
                    } else {
                        let stride = 8 * prev.stride;
                        let bytes = &prev.bytes[start * stride..(start + eq.lo.len()) * stride];
                        match (DIRECT, prev.degree) {
                            (true, 1) => quotient_dot::<1, 3, 32>(
                                bytes,
                                tower,
                                domain.base.multiply_by_x(1 << 31) as u32,
                            ),
                            (true, 2) => quotient_dot::<2, 9, 64>(
                                bytes,
                                tower,
                                domain.base.multiply_by_x(1 << 31) as u32,
                            ),
                            (false, 1) => sample_dot::<1, 3, 32>(
                                bytes,
                                interpolation.as_ref().unwrap(),
                                tower,
                            ),
                            (false, 2) => sample_dot::<2, 9, 64>(
                                bytes,
                                interpolation.as_ref().unwrap(),
                                tower,
                            ),
                            _ => unreachable!("unsupported K32 child degree"),
                        }
                    };
                    let columns = aggregate_tower::block(parent_bytes, parent_count, tower);
                    (columns, samples)
                } else {
                    let scratch = scratch.as_ref().unwrap();
                    let columns = match &parent_plan {
                        Some(plan) => plan.block(start),
                        None => aggregate_kernel::Plan::new(
                            scratch.parents.as_ref().unwrap(),
                            4,
                            domain.base,
                            &eq.lo,
                        )
                        .block(0),
                    };
                    let samples =
                        aggregate_kernel::Plan::new(&scratch.products, 3, domain.field, &eq.lo)
                            .block(0);
                    (columns, samples)
                };
                for (sum, value) in sums.iter_mut().zip(columns.into_iter().chain(samples)) {
                    *sum += value * hi;
                }
            }
            sums
        })
        .reduce(
            || vec![F128::ZERO; parent_count + sample_count],
            |mut a, b| {
                for (a, b) in a.iter_mut().zip(b) {
                    *a += b;
                }
                a
            },
        );
    let columns = coefficients[..parent_count]
        .chunks_exact(degree)
        .map(|coefficients| {
            coefficients
                .iter()
                .zip(powers)
                .fold(powers[degree], |sum, (&coefficient, &power)| {
                    sum + coefficient * power
                })
        })
        .collect();
    if DIRECT {
        let high_terms = std::array::from_fn(|channel| {
            let start = parent_count + channel * (degree - 1);
            coefficients[start..start + degree - 1]
                .iter()
                .zip(powers)
                .fold(F128::ZERO, |sum, (&coefficient, &power)| {
                    sum + coefficient * power
                })
        });
        return (columns, domain.quotient_from_high_terms(high_terms));
    }
    let samples = coefficients[parent_count..]
        .chunks_exact(degree - 1)
        .enumerate()
        .map(|(sample, coefficients_below_top)| {
            // For monic A,B of degree d, coeff_{2d-1}(AB)=A_{d-1}+B_{d-1}.
            // Interpolation and the row-weighted aggregate are linear, so the
            // same coefficient at an off-domain point is a linear combination
            // of the four aggregated parent coefficients.
            let top = (0..4).fold(F128::ZERO, |sum, column| {
                sum + coefficients[column * degree + degree - 1]
                    * domain.field.embed(domain.off_weights[sample][column])
            });
            coefficients_below_top.iter().zip(powers).fold(
                powers[degree] + top * powers[degree - 1],
                |sum, (&coefficient, &power)| sum + coefficient * power,
            )
        })
        .collect();
    (columns, samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        claims::row_weight,
        packed::{aggregate, prepare_parent_layer, prepare_parent_samples},
    };
    use flock_field::test_rng::Rng;

    #[test]
    fn factored_interpolation_matches_dense_on_all_input_basis_vectors() {
        let domain = Domain::new(FastField::for_width(32).unwrap());
        let interpolation = Interpolation::new(&domain);
        for bit in 0..128 {
            let mut row = [0; 4];
            row[bit / 32] = 1u32 << (bit % 32);
            let expected = std::array::from_fn(|sample| {
                domain.field.multiply(
                    domain.off_weights[sample][bit / 32],
                    u128::from(row[bit / 32]),
                ) as u32
            });
            assert_eq!(interpolation.evaluate(&row), expected);
        }
    }

    #[cfg(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    ))]
    #[test]
    fn hadamard_k32_matches_direct_scalar_interpolation() {
        let domain = crate::packed::domain(32).unwrap();
        let field = domain.base;
        let mut rng = Rng::new(0xbf96_34f8);
        let a = rng.f128_vec(256);
        let b = rng.f128_vec(256);
        let mut rows = [[F128::ZERO; 2]; 8];
        for pair in &mut rows {
            *pair = [rng.f128(), rng.f128()];
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for sparse in [false, true] {
            if sparse {
                rows[0][0] = F128::ZERO;
                rows[7][0] = rows[7][1];
            }
            let mut columns = [F128::ZERO; 4];
            let mut samples = [F128::ZERO; 3];
            for (i, (&a, &b)) in a.iter().zip(&b).enumerate() {
                use crate::field::raw;
                let digit = |word: F128, column| (raw(word) >> (32 * column)) & u32::MAX as u128;
                let weight = rows
                    .iter()
                    .enumerate()
                    .fold(F128::ONE, |weight, (bit, pair)| {
                        weight * pair[(i >> bit) & 1]
                    });
                for (column, sum) in columns.iter_mut().enumerate() {
                    *sum +=
                        field.embed(field.multiply(digit(a, column), digit(b, column))) * weight;
                }
                for (sum, scales) in samples.iter_mut().zip(&domain.off_weights) {
                    let interpolate = |word| {
                        scales
                            .iter()
                            .enumerate()
                            .fold(0, |value, (column, &scale)| {
                                value ^ field.multiply(digit(word, column), scale)
                            })
                    };
                    *sum += field.embed(field.multiply(interpolate(a), interpolate(b))) * weight;
                }
            }
            let result = pool.install(|| hadamard(&a, &b, &rows, &domain)).unwrap();
            assert_eq!(
                result,
                (columns.to_vec(), domain.quotient(&columns, &samples))
            );
        }
    }

    fn children(log_rows: usize, degree: usize, kind: usize) -> Polys {
        let count = (1usize << log_rows) * 8;
        let mut rng = Rng::new(0x3264_0189 ^ log_rows as u64 ^ degree as u64);
        let values: Vec<_> = (0..count)
            .map(|i| {
                std::array::from_fn::<_, 2, _>(|_| match kind {
                    1 => 0,
                    2 => u32::MAX as u128,
                    3 if i >= count.saturating_sub(5) => 0,
                    _ => rng.next_u64() as u32 as u128,
                })
            })
            .collect();
        Polys::generate(count, degree, 32, |i, out| {
            out.copy_from_slice(&values[i][..degree])
        })
    }

    fn powers(z: F128, degree: usize) -> Vec<F128> {
        let mut powers = vec![F128::ONE];
        for _ in 0..degree {
            powers.push(*powers.last().unwrap() * z);
        }
        powers
    }

    #[test]
    fn streamed_k32_matches_materialized_random_boolean_points_and_padding() {
        let domain = Domain::new(FastField::for_width(32).unwrap());
        let mut rng = Rng::new(0x3244_1197);
        for degree in [1, 2] {
            for log_rows in [0, 1, 6, 10] {
                for kind in 0..4 {
                    let prev = children(log_rows, degree, kind);
                    let parent = prepare_parent_layer(&prev, 4, &domain);
                    let samples = prepare_parent_samples(&prev, 4, &domain);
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
                        let powers = powers(z, 2 * degree);
                        let expected = (
                            aggregate(&parent, 4, domain.base, &point, &powers),
                            aggregate(&samples, 3, domain.field, &point, &powers),
                        );
                        let expected_quotient = (
                            expected.0.clone(),
                            domain.quotient(&expected.0, &expected.1),
                        );
                        #[cfg(all(
                            target_arch = "aarch64",
                            target_feature = "aes",
                            target_endian = "little"
                        ))]
                        if degree == 2 {
                            let evaluate = |node| {
                                (0..parent.degree).fold(powers[parent.degree], |sum, i| {
                                    sum + domain.base.base.embed(parent.coefficient(node, i))
                                        * powers[i]
                                })
                            };
                            let evaluated: Vec<_> = (0..parent.count).map(evaluate).collect();
                            let column_challenge = match point_kind {
                                1 => F128::ZERO,
                                2 => F128::ONE,
                                _ => rng.f128(),
                            };
                            let columns = &expected.0;
                            let boundaries = std::array::from_fn(|i| {
                                columns[i] + column_challenge * (columns[i] + columns[i + 2])
                            });
                            assert_eq!(
                                aarch64::projected_columns_and_quotient(
                                    &prev,
                                    &evaluated,
                                    &aarch64::ColumnRecovery::new(column_challenge),
                                    boundaries,
                                    &domain,
                                    &point,
                                    &powers,
                                ),
                                expected_quotient,
                                "projected top layer: log_rows={log_rows},kind={kind},point_kind={point_kind}",
                            );
                        }
                        for retained in [None, Some(&parent)] {
                            assert_eq!(
                                columns_and_samples(&prev, retained, &domain, &point, &powers),
                                expected,
                                "degree={degree},log_rows={log_rows},kind={kind},point_kind={point_kind},retained={}",
                                retained.is_some(),
                            );
                            assert_eq!(
                                columns_and_quotient(&prev, retained, &domain, &point, &powers),
                                expected_quotient,
                                "direct quotient: degree={degree},log_rows={log_rows},kind={kind},point_kind={point_kind},retained={}",
                                retained.is_some(),
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn streamed_k32_matches_independent_extension_field_products() {
        let domain = Domain::new(FastField::for_width(32).unwrap());
        let mut rng = Rng::new(0x3244_1297);
        for degree in [1, 2] {
            let prev = children(4, degree, 0);
            let point: Vec<_> = (0..4).map(|_| rng.f128()).collect();
            let z = rng.f128();
            let powers = powers(z, 2 * degree);
            let mut expected = [F128::ZERO; 7];
            for row in 0..prev.count / 8 {
                let weight = row_weight(&point, row);
                let input: [F128; 8] = std::array::from_fn(|column| {
                    (0..degree).fold(powers[degree], |value, nu| {
                        value
                            + domain.base.embed(prev.coefficient(row * 8 + column, nu)) * powers[nu]
                    })
                });
                for column in 0..4 {
                    expected[column] += weight * input[column] * input[4 + column];
                }
                for sample in 0..3 {
                    let a = (0..4).fold(F128::ZERO, |value, column| {
                        value
                            + input[column] * domain.field.embed(domain.off_weights[sample][column])
                    });
                    let b = (0..4).fold(F128::ZERO, |value, column| {
                        value
                            + input[4 + column]
                                * domain.field.embed(domain.off_weights[sample][column])
                    });
                    expected[4 + sample] += weight * a * b;
                }
            }
            assert_eq!(
                columns_and_samples(&prev, None, &domain, &point, &powers),
                (expected[..4].to_vec(), expected[4..].to_vec()),
            );
        }
    }

    #[test]
    fn streamed_k32_is_identical_across_worker_counts() {
        let domain = Domain::new(FastField::for_width(32).unwrap());
        let mut rng = Rng::new(0x3244_1397);
        for degree in [1, 2] {
            let prev = children(12, degree, 3);
            let parent = prepare_parent_layer(&prev, 4, &domain);
            let samples = prepare_parent_samples(&prev, 4, &domain);
            let point: Vec<_> = (0..12).map(|_| rng.f128()).collect();
            let powers = powers(rng.f128(), 2 * degree);
            let expected = (
                aggregate(&parent, 4, domain.base, &point, &powers),
                aggregate(&samples, 3, domain.field, &point, &powers),
            );
            let expected_quotient = (
                expected.0.clone(),
                domain.quotient(&expected.0, &expected.1),
            );
            for threads in [1, 4] {
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                for retained in [None, Some(&parent)] {
                    assert_eq!(
                        pool.install(|| columns_and_quotient(
                            &prev, retained, &domain, &point, &powers
                        )),
                        expected_quotient,
                    );
                    assert_eq!(
                        pool.install(|| columns_and_samples(
                            &prev, retained, &domain, &point, &powers
                        )),
                        expected,
                        "degree={degree},threads={threads},retained={}",
                        retained.is_some(),
                    );
                }
                #[cfg(all(
                    target_arch = "aarch64",
                    target_feature = "aes",
                    target_endian = "little"
                ))]
                if threads == 1 && degree == 1 {
                    let (rho, _) = domain.packing_and_vanishing(rng.f128());
                    let expected = [F128::ZERO, F128::ONE].map(|parity| {
                        let mut conditioned = point.clone();
                        conditioned[0] = parity;
                        let columns = aggregate(&parent, 4, domain.base, &conditioned, &powers);
                        let samples = aggregate(&samples, 3, domain.field, &conditioned, &powers);
                        let quotient = domain.quotient(&columns, &samples);
                        (columns, quotient)
                    });
                    let known = expected.each_ref().map(|(columns, _)| {
                        rho.iter().zip(columns).fold(F128::ZERO, |sum, (&weight, &column)| {
                            sum + weight * column
                        })
                    });
                    let actual = pool.install(|| leaf_messages_by_parity(
                        [(&prev, &parent); 2], &domain, &point[1..], &powers, &rho, [known; 2],
                    ));
                    assert_eq!(actual, [expected.clone(), expected]);
                }
            }
        }
    }
}
