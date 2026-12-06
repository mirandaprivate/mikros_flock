//! Accumulate two degree-45 K16 products in each PMULL result.

use super::{
    CosetPlan, Domain, F128, FastField, Polys, Reduction, SAMPLES, SplitEqGhash, coset_leaf_words,
    packed_leaf_products, product_lanes, reduction,
};
use crate::field::{evaluate_linear, from_raw, linear_tables, raw};
use crate::packed::aggregate_tower::invert_binary_basis;
use core::arch::aarch64::*;
use core::mem::transmute;
use rayon::prelude::*;
use std::sync::OnceLock;

mod four_way;

const SHIFT: usize = 48;

struct Tower {
    decode: Vec<[F128; 256]>,
    encode: [[F128; 256]; 16],
    x32: u16,
}

impl Tower {
    fn new(field: &FastField) -> Self {
        // The GHASH generator has absolute degree 128, hence degree 8 over K16.
        let mut alpha = F128::ONE;
        let powers: [F128; 8] = std::array::from_fn(|_| {
            let power = alpha;
            alpha *= F128::new(2, 0);
            power
        });
        let basis: [F128; 128] =
            std::array::from_fn(|i| field.base.basis()[i % 16] * powers[i / 16]);
        let inverse = invert_binary_basis(&basis.map(raw)).unwrap();
        let x16 = field.reduce_product16(1 << 16);
        Self {
            decode: linear_tables(&inverse.map(from_raw)),
            encode: linear_tables(&basis).try_into().unwrap(),
            x32: field.multiply16(x16, x16),
        }
    }

    fn weight(&self, weight: F128) -> [u64; 4] {
        let coords = raw(evaluate_linear(&self.decode, raw(weight)));
        std::array::from_fn(|i| {
            let pair = (coords >> (i * 32)) as u32;
            // Each product has degree at most 30 + 15. The two bands
            // occupy disjoint bits of the 128-bit accumulator.
            u64::from(pair as u16) | (u64::from(pair >> 16) << SHIFT)
        })
    }

    fn four_way_weight(&self, weight: F128) -> [u64; 2] {
        four_way::pack_weight(raw(evaluate_linear(&self.decode, raw(weight))))
    }

    fn compose_four_way(&self, field: &FastField, coordinates: [u32; 8]) -> F128 {
        let packed = coordinates
            .iter()
            .enumerate()
            .fold(0, |value, (i, &product)| {
                value | (u128::from(field.reduce_product16(product)) << (16 * i))
            });
        evaluate_linear(&self.encode, packed)
    }

    fn compose(&self, field: &FastField, packed: [u128; 4]) -> F128 {
        let reduce = |v: u64| {
            field.reduce_product16(v as u32) ^ field.multiply16((v >> 32) as u16, self.x32)
        };
        let value = packed.into_iter().enumerate().fold(0u128, |sum, (i, p)| {
            let lo = reduce((p & ((1 << SHIFT) - 1)) as u64);
            let hi = reduce((p >> SHIFT) as u64);
            sum | ((u128::from(lo) | (u128::from(hi) << 16)) << (32 * i))
        });
        evaluate_linear(&self.encode, value)
    }
}

#[inline(always)]
fn leaf_products(row: &[u8; 32], tables: &[[u128; 256]; 16]) -> [u32; 7] {
    let [a, b] = coset_leaf_words(row, tables);
    let [p0, p1, p2, p3] = packed_leaf_products(a, b);
    // SAFETY: each Q contains two initialized raw polynomial products.
    unsafe {
        [
            vgetq_lane_u64::<0>(p0) as u32,
            vgetq_lane_u64::<1>(p0) as u32,
            vgetq_lane_u64::<0>(p1) as u32,
            vgetq_lane_u64::<1>(p1) as u32,
            vgetq_lane_u64::<0>(p2) as u32,
            vgetq_lane_u64::<1>(p2) as u32,
            vgetq_lane_u64::<0>(p3) as u32,
        ]
    }
}

/// Two sweeps over a cache-sized tile let each sweep keep fourteen sums live.
fn tiled_dot(raw: &[[u32; 7]], weights: &[[u64; 4]]) -> [[u128; 4]; 7] {
    // SAFETY: the module requires PMULL, and the loads address weight pairs.
    unsafe {
        let half = |offset: usize| {
            let mut sums = [[vdupq_n_u64(0); 2]; 7];
            for (row, weights) in raw.iter().zip(weights) {
                let w = vld1q_u64(weights.as_ptr().add(offset));
                for ([a, b], &raw) in sums.iter_mut().zip(row) {
                    let x = u64::from(raw);
                    let x2 = vreinterpretq_p64_u64(vdupq_n_u64(x));
                    *a = veorq_u64(
                        *a,
                        transmute::<u128, uint64x2_t>(vmull_p64(x, vgetq_lane_u64::<0>(w))),
                    );
                    *b = veorq_u64(
                        *b,
                        transmute::<u128, uint64x2_t>(vmull_high_p64(x2, vreinterpretq_p64_u64(w))),
                    );
                }
            }
            sums.map(|pair| pair.map(|v| transmute::<uint64x2_t, u128>(v)))
        };
        let lo = half(0);
        let hi = half(2);
        std::array::from_fn(|i| [lo[i][0], lo[i][1], hi[i][0], hi[i][1]])
    }
}

fn tower(field: &FastField) -> &'static Tower {
    static TOWER: OnceLock<Tower> = OnceLock::new();
    TOWER.get_or_init(|| Tower::new(field))
}

pub(super) fn aggregate(
    prev: &Polys,
    domain: &Domain,
    eq: &SplitEqGhash,
    coset: &CosetPlan,
    monic: F128,
) -> Vec<F128> {
    let tower = tower(domain.field);
    let weights: Vec<_> = eq.lo.iter().map(|&w| tower.weight(w)).collect();
    let tables = coset.maps.as_ref().try_into().unwrap();
    let pairs = prev.bytes.as_chunks::<32>().0;
    debug_assert_eq!(pairs.len(), eq.lo.len() * eq.hi.len());
    let zero = || [F128::ZERO; SAMPLES];
    eq.hi
        .par_iter()
        .enumerate()
        .filter(|(_, high)| !high.is_zero())
        .map_init(
            || Vec::with_capacity(weights.len()),
            |raw, (block, &high)| {
                raw.clear();
                let start = block * weights.len();
                raw.extend(
                    pairs[start..start + weights.len()]
                        .iter()
                        .map(|row| leaf_products(row, tables)),
                );
                tiled_dot(raw, &weights).map(|product| tower.compose(domain.field, product) * high)
            },
        )
        .reduce(zero, |a, b| std::array::from_fn(|i| a[i] + b[i]))
        .into_iter()
        .map(|sum| sum + monic)
        .collect()
}

fn column_half<const COUNT: usize, const OFFSET: usize>(
    rows: &[[u8; 32]],
    weights: &[[u64; 2]],
) -> [[u32; 8]; COUNT] {
    let mut dots = four_way::Dots::<COUNT>::new();
    // SAFETY: a parent row contains two complete 16-byte coefficient groups.
    for (row, weight) in rows.iter().zip(weights) {
        let values = unsafe { vreinterpretq_u16_u8(vld1q_u8(row.as_ptr().add(OFFSET))) };
        dots.add(values, weight);
    }
    dots.finish()
}

fn sample_block(
    rows: &[[u8; 32]],
    weights: &[[u64; 2]],
    tables: &[[u128; 256]; 16],
    reducer: &Reduction,
    scratch: &mut Vec<uint16x8_t>,
) -> [[u32; 8]; SAMPLES] {
    scratch.clear();
    scratch.extend(rows.iter().map(|row| {
        let [a, b] = coset_leaf_words(row, tables);
        let [(lo, hi)] = product_lanes::<1, 1>([[a], [b]]);
        reducer.reduce(lo, hi)
    }));
    let mut dots = four_way::Dots::<SAMPLES>::new();
    for (&values, weight) in scratch.iter().zip(weights) {
        dots.add(values, weight);
    }
    dots.finish()
}

/// Share the equality weight conversion across the parent coefficient
/// and off-grid sample dots.
pub(in crate::packed) fn joint_leaf(
    prev: &Polys,
    parent: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, [F128; 8], Vec<F128>) {
    let field = domain.field;
    let tower = tower(field);
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    let weights: Vec<_> = eq.lo.iter().map(|&w| tower.four_way_weight(w)).collect();
    let len = weights.len();
    let parents = parent.bytes.as_chunks::<32>().0;
    let leaves = prev.bytes.as_chunks::<32>().0;
    assert_eq!(parents.len(), len * eq.hi.len());
    assert_eq!(leaves.len(), parents.len());
    let coset = super::coset_plan::<2>(domain);
    let tables = coset.maps.as_ref().try_into().unwrap();
    let reducer = reduction(field);
    let mut products = [F128::ZERO; 16];
    let mut samples = [powers[2]; SAMPLES];
    let mut scratch = Vec::with_capacity(len);
    for (block, &high) in eq.hi.iter().enumerate() {
        if high.is_zero() {
            continue;
        }
        let range = block * len..(block + 1) * len;
        let rows = &parents[range.clone()];
        let coeffs = column_half::<8, 0>(rows, &weights)
            .into_iter()
            .chain(column_half::<7, 16>(rows, &weights));
        for (out, coeff) in products.iter_mut().zip(coeffs) {
            *out += tower.compose_four_way(field, coeff) * high;
        }
        let block = sample_block(&leaves[range], &weights, tables, reducer, &mut scratch);
        for (out, coeff) in samples.iter_mut().zip(block) {
            *out += tower.compose_four_way(field, coeff) * high;
        }
    }
    let high = std::array::from_fn(|column| products[2 * column + 1]);
    let columns = std::array::from_fn::<_, 8, _>(|column| {
        powers[2] + products[2 * column] + powers[1] * high[column]
    })
    .to_vec();
    (columns, high, samples.to_vec())
}

#[cfg(test)]
#[test]
fn joint_leaf_matches_original_columns_and_coset() {
    let field = FastField::for_width(16).unwrap();
    let domain = Domain::new(field);
    let point: Vec<_> = (0u64..10)
        .map(|i| {
            if i == 9 {
                F128::ONE
            } else {
                F128::new((i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15), i + 471)
            }
        })
        .collect();
    let count = 2 * (1 << point.len()) * domain.kappa;
    let prev = Polys::generate(count, 1, 16, |i, values| {
        let x = (i as u64 + 1).wrapping_mul(0xa54f_59d6_4ace_9eaf);
        values[0] = u128::from((x ^ (x >> 23)) as u16);
    });
    let parent = super::prepare_leaves(&prev, field, count / 2);
    let r = F128::new(0x4f82, 0x1248);
    let powers = [F128::ONE, r, r.square()];
    let mut high = [flock_field::F256Unreduced::ZERO; 8];
    let original = crate::packed::aggregate_small::k16_leaf_columns_short(
        &parent, field, &point, &powers, &mut high,
    );
    let high = high.map(flock_field::F256Unreduced::reduce);
    let eq = SplitEqGhash::with_n_hi(&point, point.len().saturating_sub(9));
    let coset = super::coset_plan::<2>(&domain);
    let expected_samples = aggregate(&prev, &domain, &eq, coset, powers[2]);
    let (columns, top, samples) = joint_leaf(&prev, &parent, &domain, &point, &powers);
    assert_eq!(columns, original);
    assert_eq!(top, high);
    assert_eq!(samples, expected_samples);
}

#[cfg(test)]
#[test]
fn paired_bands_match_field_products() {
    let field = FastField::for_width(16).unwrap();
    let tower = Tower::new(field);
    let mut expected = F128::ZERO;
    let mut packed = [0; 4];
    for i in 0..64u64 {
        let raw = (i.wrapping_mul(0x9e3779b97f4a7c15) >> 33) as u32;
        let weight = F128::new(i.rotate_left(43), i.wrapping_mul(0x76ddef4c61bce8e9));
        expected += weight * field.embed(u128::from(field.reduce_product16(raw)));
        for (sum, coordinate_pair) in packed.iter_mut().zip(tower.weight(weight)) {
            *sum ^= crate::field::carryless(u64::from(raw), coordinate_pair);
        }
    }
    assert_eq!(tower.compose(field, packed), expected);
}
