//! Cache-local preparation for the two K32 monic parent layers.

use super::{
    Domain, F128, FastField, Polys, SplitEqGhash, aggregate_tower, carryless, monic_product,
    quotient_aarch64, quotient_dot,
};
use crate::packed::aggregate_kernel::projected_dot_window;
use rayon::prelude::*;

const COLUMNS: usize = 4;
const TILE_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy)]
struct Reduction {
    modulus: u32,
    reciprocal: u32,
}

impl Reduction {
    fn new(field: &FastField) -> Self {
        let (modulus, reciprocal) = field.reduction_constants32();
        Self {
            modulus,
            reciprocal,
        }
    }

    #[inline(always)]
    fn multiply(self, a: u32, b: u32) -> u32 {
        let product = carryless(u64::from(a), u64::from(b)) as u64;
        let high = (product >> 32) as u32;
        let quotient = high ^ (carryless(u64::from(high), u64::from(self.reciprocal)) >> 32) as u32;
        product as u32 ^ carryless(u64::from(quotient), u64::from(self.modulus)) as u32
    }
}

#[inline(always)]
fn linear(a: [u32; COLUMNS], b: [u32; COLUMNS], red: Reduction) -> [[u32; 2]; COLUMNS] {
    std::array::from_fn(|i| [red.multiply(a[i], b[i]), a[i] ^ b[i]])
}

#[inline(always)]
fn quadratic(
    a: [[u32; 2]; COLUMNS],
    b: [[u32; 2]; COLUMNS],
    red: Reduction,
) -> [[u32; 4]; COLUMNS] {
    std::array::from_fn(|i| {
        let ([a0, a1], [b0, b1]) = (a[i], b[i]);
        let p0 = red.multiply(a0, b0);
        let p2 = red.multiply(a1, b1);
        let cross = red.multiply(a0 ^ a1, b0 ^ b1) ^ p0 ^ p2;
        [p0, cross, p2 ^ a0 ^ b0, a1 ^ b1]
    })
}

#[inline(always)]
fn read<const N: usize>(bytes: &[u8]) -> [u32; N] {
    let words = bytes.as_chunks::<4>().0;
    std::array::from_fn(|i| u32::from_le_bytes(words[i]))
}

#[inline(always)]
fn store(bytes: &mut [u8], words: &[u32]) {
    debug_assert_eq!(bytes.len(), words.len() * 4);
    for (dst, &word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *dst = word.to_le_bytes();
    }
}

fn layer(prev: &Polys, degree: usize) -> Polys {
    Polys {
        count: prev.count / degree,
        degree: prev.degree * degree,
        bits: 32,
        stride: prev.stride * degree,
        bytes: vec![0; prev.bytes.len()],
    }
}

fn fill_quadratic(input: &[u8], output: &mut [u8], red: Reduction) {
    let read_pairs = |bytes: &[u8]| {
        let [a, b, c, d, e, f, g, h] = read(bytes);
        [[a, b], [c, d], [e, f], [g, h]]
    };
    for (src, dst) in input
        .as_chunks::<64>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<64>().0)
    {
        let (a, b) = src.split_at(32);
        let result = quadratic(read_pairs(a), read_pairs(b), red);
        store(dst, result.as_flattened());
    }
}

fn fill_linear_vector(input: &[u8], output: &mut [u8], red: Reduction) {
    use core::arch::aarch64::*;
    use core::mem::transmute;

    // SAFETY: this module requires NEON and AES/PMULL. Each complete
    // input and output is a pair of contiguous 128-bit rows.
    unsafe {
        let reciprocal = vdupq_n_u64(u64::from(red.reciprocal));
        let modulus = vdupq_n_u64(u64::from(red.modulus));
        let multiply_pair = |a: uint64x2_t, b: uint64x2_t| {
            let low = vmull_p64(vgetq_lane_u64::<0>(a), vgetq_lane_u64::<0>(b));
            let high = vmull_high_p64(vreinterpretq_p64_u64(a), vreinterpretq_p64_u64(b));
            vzip1q_u64(
                transmute::<u128, uint64x2_t>(low),
                transmute::<u128, uint64x2_t>(high),
            )
        };
        let reduce = |product: uint64x2_t| {
            let high = vshrq_n_u64::<32>(product);
            let quotient = veorq_u64(high, vshrq_n_u64::<32>(multiply_pair(high, reciprocal)));
            veorq_u64(product, multiply_pair(quotient, modulus))
        };
        for (input, output) in input
            .as_chunks::<32>()
            .0
            .iter()
            .zip(output.as_chunks_mut::<32>().0)
        {
            let a = vreinterpretq_u32_u8(vld1q_u8(input.as_ptr()));
            let b = vreinterpretq_u32_u8(vld1q_u8(input.as_ptr().add(16)));
            let p0 = reduce(multiply_pair(
                vmovl_u32(vget_low_u32(a)),
                vmovl_u32(vget_low_u32(b)),
            ));
            let p1 = reduce(multiply_pair(vmovl_high_u32(a), vmovl_high_u32(b)));
            let product = vcombine_u32(vmovn_u64(p0), vmovn_u64(p1));
            let cross = veorq_u32(a, b);
            vst1q_u8(
                output.as_mut_ptr(),
                vreinterpretq_u8_u32(vzip1q_u32(product, cross)),
            );
            vst1q_u8(
                output.as_mut_ptr().add(16),
                vreinterpretq_u8_u32(vzip2q_u32(product, cross)),
            );
        }
    }
}

pub(in crate::packed) fn prepare_parents(prev: &Polys, field: &FastField, active: usize) -> Polys {
    let mut parents = layer(prev, 2);
    let complete = (active / COLUMNS) * COLUMNS;
    let stride = parents.stride;
    let full_bytes = complete * stride;
    let (full, tail) = parents.bytes[..active * stride].split_at_mut(full_bytes);
    let input = &prev.bytes[..full_bytes];
    let red = Reduction::new(field);
    let fill = |(input, output): (&[u8], &mut [u8])| {
        if prev.degree == 1 {
            fill_linear_vector(input, output, red);
        } else {
            fill_quadratic(input, output, red);
        }
    };
    if rayon::current_num_threads() == 1 || full_bytes <= TILE_BYTES {
        fill((input, full));
    } else {
        input
            .par_chunks(TILE_BYTES)
            .zip(full.par_chunks_mut(TILE_BYTES))
            .for_each(fill);
    }
    for (i, output) in tail.chunks_exact_mut(stride).enumerate() {
        let a = full_bytes + i * prev.stride;
        let b = a + COLUMNS * prev.stride;
        let read_node = |offset| {
            let c0 = u32::from_le_bytes(prev.bytes[offset..offset + 4].try_into().unwrap());
            let c1 = if prev.degree == 2 {
                u32::from_le_bytes(prev.bytes[offset + 4..offset + 8].try_into().unwrap())
            } else {
                0
            };
            [c0, c1]
        };
        let product = monic_product(read_node(a), read_node(b), prev.degree, field);
        store(output, &product[..2 * prev.degree]);
    }
    parents
}

pub(in crate::packed) fn prepare_layers(leaves: &Polys, field: &FastField) -> [Polys; 2] {
    let mut first = layer(leaves, 2);
    let mut second = layer(leaves, 4);
    let red = Reduction::new(field);
    let fill = |((input, first), second): ((&[u8], &mut [u8]), &mut [u8])| {
        for ((input, first), second) in input
            .as_chunks::<64>()
            .0
            .iter()
            .zip(first.as_chunks_mut::<64>().0)
            .zip(second.as_chunks_mut::<64>().0)
        {
            let [a, b, c, d] = input.as_chunks::<16>().0 else {
                unreachable!()
            };
            let p = linear(read(a), read(b), red);
            let q = linear(read(c), read(d), red);
            let (lo, hi) = first.split_at_mut(32);
            store(lo, p.as_flattened());
            store(hi, q.as_flattened());
            store(second, quadratic(p, q, red).as_flattened());
        }
    };
    if rayon::current_num_threads() == 1 || leaves.bytes.len() <= TILE_BYTES {
        fill(((&leaves.bytes, &mut first.bytes), &mut second.bytes));
    } else {
        leaves
            .bytes
            .par_chunks(TILE_BYTES)
            .zip(first.bytes.par_chunks_mut(TILE_BYTES))
            .zip(second.bytes.par_chunks_mut(TILE_BYTES))
            .for_each(fill);
    }
    [first, second]
}

/// The last extension layer's left and right evaluations interpolate the
/// two respective column pairs, [0, 2] and [1, 3]. Compute one member of
/// each pair explicitly and recover the other from that interpolation.
pub(in crate::packed) struct ColumnRecovery {
    first: usize,
    scale: F128,
    inverse: F128,
}

impl ColumnRecovery {
    pub(in crate::packed) fn new(challenge: F128) -> Self {
        if challenge.is_zero() {
            Self {
                first: 2,
                scale: F128::ZERO,
                inverse: F128::ONE,
            }
        } else {
            Self {
                first: 0,
                scale: F128::ONE + challenge,
                inverse: challenge.inv(),
            }
        }
    }

    fn recover(&self, computed: [F128; 2], boundaries: [F128; 2]) -> Vec<F128> {
        let missing: [F128; 2] =
            std::array::from_fn(|i| (boundaries[i] + self.scale * computed[i]) * self.inverse);
        let mut columns = vec![F128::ZERO; COLUMNS];
        columns[self.first..self.first + 2].copy_from_slice(&computed);
        columns[2 - self.first..4 - self.first].copy_from_slice(&missing);
        columns
    }
}

/// Reuse the extension tree's fingerprint evaluations for the two explicit
/// column dots. The quotient still reads K32 children.
#[inline(never)]
pub(in crate::packed) fn projected_columns_and_quotient(
    children: &Polys,
    evaluated: &[F128],
    recovery: &ColumnRecovery,
    boundaries: [F128; 2],
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    assert_eq!(children.degree, 2);
    assert_eq!(children.bits, 32);
    assert_eq!(evaluated.len(), children.count / 2);
    assert_eq!(evaluated.len() / COLUMNS, 1 << point.len());
    let eq = SplitEqGhash::with_n_hi(point, point.len() / 2);
    let weights = aggregate_tower::prepare(&eq.lo).expect("the K32 tower has full rank");
    let fingerprint = quotient_aarch64::FingerprintWeights::prepare(&eq.lo, powers);
    let modulus = domain.base.reduction_constants32().0;
    let compute = |(block, &high): (usize, &F128)| {
        let mut sums = [F128::ZERO; 5];
        if high.is_zero() {
            return sums;
        }
        let start = block * eq.lo.len();
        let end = start + eq.lo.len();
        let columns = projected_dot_window::<COLUMNS, 2>(
            &evaluated[start * COLUMNS..end * COLUMNS],
            &eq.lo,
            recovery.first,
        );
        let bytes = &children.bytes[start * 64..end * 64];
        let quotient: [F128; 3] = if let Some(fingerprint) = &fingerprint {
            quotient_aarch64::degree_two(bytes, &weights, fingerprint, modulus)
        } else {
            let coefficients = quotient_dot::<2, 9, 64>(bytes, &weights, modulus);
            std::array::from_fn(|i| {
                coefficients[3 * i..3 * (i + 1)]
                    .iter()
                    .zip(powers)
                    .fold(F128::ZERO, |sum, (&coef, &power)| sum + coef * power)
            })
        };
        for (sum, value) in sums[..2].iter_mut().zip(columns) {
            *sum = value * high;
        }
        for (sum, value) in sums[2..].iter_mut().zip(quotient) {
            *sum = high * value;
        }
        sums
    };
    let add = |a: [F128; 5], b: [F128; 5]| std::array::from_fn(|i| a[i] + b[i]);
    let [c0, c1, p4, p5, p6] = if rayon::current_num_threads() == 1 {
        eq.hi
            .iter()
            .enumerate()
            .map(compute)
            .fold([F128::ZERO; 5], add)
    } else {
        eq.hi
            .par_iter()
            .enumerate()
            .map(compute)
            .reduce(|| [F128::ZERO; 5], add)
    };
    (
        recovery.recover([c0, c1], boundaries),
        domain.quotient_from_high_terms([p4, p5, p6]),
    )
}

#[inline(never)]
pub(in crate::packed) fn projected_columns_with_evaluated_quotient(
    quadratics: &[F128],
    evaluated: &[F128],
    recovery: &ColumnRecovery,
    boundaries: [F128; 2],
    domain: &Domain,
    point: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    assert_eq!(evaluated.len(), 4 << point.len());
    assert_eq!(quadratics.len(), evaluated.len() * 2);
    let eq = SplitEqGhash::with_n_hi(point, point.len() / 2);
    let mut columns = [F128::ZERO; 2];
    for (block, &high) in eq.hi.iter().enumerate() {
        if high.is_zero() {
            continue;
        }
        let start = block * eq.lo.len() * COLUMNS;
        let end = start + eq.lo.len() * COLUMNS;
        let terms = projected_dot_window::<COLUMNS, 2>(&evaluated[start..end], &eq.lo, recovery.first);
        for (sum, term) in columns.iter_mut().zip(terms) {
            *sum += high * term;
        }
    }
    let high_terms = super::evaluated_upper::degree_two_evaluated_upper(
        quadratics, &eq, domain.base.embed(2),
    );
    (recovery.recover(columns, boundaries), domain.quotient_from_high_terms(high_terms))
}
