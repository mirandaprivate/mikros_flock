//! K16 quotient folding with packed base-field or fingerprint accumulators.

use super::{CosetPlan, Domain, F128, FastField, Polys, SplitEqGhash, coset_plan};
use crate::field::carryless;
use crate::packed::aggregate_kernel::KaratsubaDot;
use crate::packed::aggregate_stream64::Coordinates;
use core::arch::aarch64::{
    uint8x16x2_t, uint16x8_t, uint64x2_t, vandq_u8, vdupq_n_u8, vdupq_n_u16, vdupq_n_u64,
    veor_u8, veorq_u16, veorq_u64, vld1q_u64, vmovn_u16, vmull_p8, vorrq_u8, vqtbl2q_u8,
    vreinterpret_p8_u8, vreinterpretq_u8_u16, vreinterpretq_u16_p16, vreinterpretq_u16_u8,
    vrev16q_u8, vshlq_n_u16, vshrn_n_u16, vshrq_n_u16, vzip1q_u16, vzip2q_u16,
};
#[cfg(not(target_feature = "sha3"))]
use core::arch::aarch64::veorq_u8;
use rayon::prelude::*;
use std::sync::OnceLock;

mod paired_leaf_dot;
pub(super) use paired_leaf_dot::joint_leaf;

const SAMPLES: usize = 7;

#[inline]
fn coset_neon<const DEGREE: usize, const STRIDE: usize>(
    prev: &Polys,
    row: usize,
    plan: &CosetPlan,
) -> [[u128; DEGREE]; 2] {
    const COLUMNS: usize = 8;
    let bytes = COLUMNS * STRIDE;
    let (a, b) = prev.bytes[2 * row * bytes..2 * (row + 1) * bytes].split_at(bytes);
    // SAFETY: every map entry is a complete u128. NEON loads read the
    // corresponding initialized field lanes without changing their bits.
    unsafe {
        let mut left = [vdupq_n_u64(0); DEGREE];
        let mut right = left;
        for (column, (a, b)) in a
            .as_chunks::<STRIDE>()
            .0
            .iter()
            .zip(b.as_chunks::<STRIDE>().0)
            .enumerate()
        {
            let lo = plan.maps[2 * column].as_ptr();
            let hi = plan.maps[2 * column + 1].as_ptr();
            for i in 0..DEGREE {
                let get = |values: &[u8; STRIDE]| {
                    veorq_u64(
                        vld1q_u64(lo.add(values[2 * i] as usize).cast()),
                        vld1q_u64(hi.add(values[2 * i + 1] as usize).cast()),
                    )
                };
                left[i] = veorq_u64(left[i], get(a));
                right[i] = veorq_u64(right[i], get(b));
            }
        }
        [left, right].map(|row| row.map(|value| core::mem::transmute::<uint64x2_t, u128>(value)))
    }
}

pub(super) fn fingerprint(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    fingerprint_with_eq(prev, domain, &eq, powers, None)
}

pub(super) fn fingerprint_with_eq(
    prev: &Polys,
    domain: &Domain,
    eq: &SplitEqGhash,
    powers: &[F128],
    tables: Option<&[[F128; 256]]>,
) -> Vec<F128> {
    let rebuilt;
    let tables = if let Some(tables) = tables {
        tables
    } else {
        let images: Vec<_> = powers[..prev.degree]
            .iter()
            .flat_map(|&power| domain.field.base.basis().iter().map(move |&x| power * x))
            .collect();
        rebuilt = crate::field::linear_tables(&images);
        &rebuilt
    };
    match prev.degree {
        2 => fingerprint_degree::<2, 4, 64>(prev, domain, eq, powers[2], tables),
        4 => fingerprint_degree::<4, 8, 128>(prev, domain, eq, powers[4], tables),
        _ => unreachable!("K16 fingerprint children have degree 2 or 4"),
    }
}

/// Evaluate the interpolated polynomials before multiplying. Upper levels
/// then need one weighted field product per sample, independent of degree.
fn fingerprint_degree<const DEGREE: usize, const STRIDE: usize, const ROW_BYTES: usize>(
    prev: &Polys,
    domain: &Domain,
    eq: &SplitEqGhash,
    monic: F128,
    images: &[[F128; 256]],
) -> Vec<F128> {
    let maps: &[[[F128; 256]; 2]; DEGREE] =
        images[..2 * DEGREE].as_chunks::<2>().0.try_into().unwrap();
    let coset = coset_plan::<2>(domain);
    let tables: &[[u128; 256]; 16] = coset.maps.as_ref().try_into().unwrap();
    let (rows, tail) = prev.bytes.as_chunks::<ROW_BYTES>();
    let low_len = eq.lo.len();
    assert!(tail.is_empty());
    assert_eq!(rows.len(), low_len * eq.hi.len());
    let compute = |(block, &high): (&[[u8; ROW_BYTES]], &F128)| {
        direct_fingerprint::<DEGREE, STRIDE, ROW_BYTES>(block, &eq.lo, monic, maps, tables)
            .map(|value| value * high)
    };
    let zero = || [F128::ZERO; SAMPLES];
    let add = |a: [F128; SAMPLES], b: [F128; SAMPLES]| std::array::from_fn(|i| a[i] + b[i]);
    let totals = if rayon::current_num_threads() == 1 {
        rows.chunks_exact(low_len)
            .zip(&eq.hi)
            .filter(|(_, high)| !high.is_zero())
            .map(compute)
            .fold(zero(), add)
    } else {
        rows.par_chunks_exact(low_len)
            .zip_eq(&eq.hi)
            .filter(|(_, high)| !high.is_zero())
            .map(compute)
            .reduce(zero, add)
    };
    totals.to_vec()
}

#[inline(always)]
unsafe fn xor3(lhs: uint64x2_t, a: uint64x2_t, b: uint64x2_t) -> uint64x2_t {
    // SAFETY: the target either enables SHA3 or uses baseline NEON.
    unsafe {
        #[cfg(target_feature = "sha3")]
        {
            use core::arch::aarch64::{veor3q_u8, vreinterpretq_u8_u64, vreinterpretq_u64_u8};
            vreinterpretq_u64_u8(veor3q_u8(
                vreinterpretq_u8_u64(lhs),
                vreinterpretq_u8_u64(a),
                vreinterpretq_u8_u64(b),
            ))
        }
        #[cfg(not(target_feature = "sha3"))]
        {
            veorq_u64(lhs, veorq_u64(a, b))
        }
    }
}

#[inline(always)]
fn coset_fixed_words<const DEGREE: usize, const STRIDE: usize, const ROW_BYTES: usize>(
    row: &[u8; ROW_BYTES],
    tables: &[[u128; 256]; 16],
) -> [[uint16x8_t; DEGREE]; 2] {
    use core::arch::aarch64::vreinterpretq_u16_u64;
    if DEGREE == 2 {
        return coset_quadratic_words::<DEGREE, ROW_BYTES>(row, tables);
    }
    debug_assert_eq!((DEGREE, STRIDE, ROW_BYTES), (4, 8, 128));
    // SAFETY: the row contains eight initialized 8-byte tuples per side.
    // Each byte index selects one full initialized table vector.
    unsafe {
        let mut left = [vdupq_n_u64(0); DEGREE];
        let mut right = [vdupq_n_u64(0); DEGREE];
        for column in 0..8 {
            let lo = tables.get_unchecked(2 * column).as_ptr();
            let hi = tables.get_unchecked(2 * column + 1).as_ptr();
            let ptr = row.as_ptr().add(column * STRIDE);
            let a = u64::from_le(ptr.cast::<u64>().read_unaligned());
            let b = u64::from_le(ptr.add(8 * STRIDE).cast::<u64>().read_unaligned());
            let load = |sum, word: u64, i| {
                let l = ((word >> (16 * i)) as u8) as usize;
                let h = ((word >> (16 * i + 8)) as u8) as usize;
                xor3(
                    sum,
                    vld1q_u64(lo.add(l).cast()),
                    vld1q_u64(hi.add(h).cast()),
                )
            };
            for i in 0..DEGREE {
                left[i] = load(left[i], a, i);
                right[i] = load(right[i], b, i);
            }
        }
        [left, right].map(|side| side.map(|x| vreinterpretq_u16_u64(x)))
    }
}

#[inline(always)]
unsafe fn fingerprint_product<const DEGREE: usize, const LANE: i32>(
    a: &[uint16x8_t; DEGREE],
    b: &[uint16x8_t; DEGREE],
    maps: &[[[F128; 256]; 2]; DEGREE],
    monic: uint64x2_t,
) -> uint64x2_t {
    use crate::packed::projection_kernel::mul_projected;
    // SAFETY: both lane evaluations read initialized maps and use enabled PMULL.
    unsafe {
        mul_projected(
            evaluate_lane::<DEGREE, LANE>(a, maps, monic),
            evaluate_lane::<DEGREE, LANE>(b, maps, monic),
        )
    }
}

/// Pack each quartic coset sample into one 64-bit lane. A single lane
/// extract then supplies all eight byte indices for the fingerprint maps.
#[inline(always)]
unsafe fn pack_quartic_samples(coefficients: &[uint16x8_t; 4]) -> [uint64x2_t; 4] {
    use core::arch::aarch64::{
        vreinterpretq_u32_u16, vreinterpretq_u64_u32, vzip1q_u16, vzip1q_u32, vzip2q_u16, vzip2q_u32,
    };
    // SAFETY: the four vectors hold eight fully initialized coefficient lanes.
    unsafe {
        let [a, b, c, d] = *coefficients;
        let join = |ab, cd| {
            let ab = vreinterpretq_u32_u16(ab);
            let cd = vreinterpretq_u32_u16(cd);
            [
                vreinterpretq_u64_u32(vzip1q_u32(ab, cd)),
                vreinterpretq_u64_u32(vzip2q_u32(ab, cd)),
            ]
        };
        let [w0, w1] = join(vzip1q_u16(a, b), vzip1q_u16(c, d));
        let [w2, w3] = join(vzip2q_u16(a, b), vzip2q_u16(c, d));
        [w0, w1, w2, w3]
    }
}

#[inline(always)]
unsafe fn evaluate_quartic_sample<const LANE: usize>(
    packed: &[uint64x2_t; 4],
    maps: &[[[F128; 256]; 2]; 4],
    monic: uint64x2_t,
) -> uint64x2_t {
    use core::arch::aarch64::vgetq_lane_u64;
    // SAFETY: each map lookup uses one byte from a complete quartic sample.
    unsafe {
        let sample = packed[LANE / 2];
        let word = if LANE % 2 == 0 {
            vgetq_lane_u64::<0>(sample)
        } else {
            vgetq_lane_u64::<1>(sample)
        };
        let mut sum = monic;
        for (i, [lo, hi]) in maps.iter().enumerate() {
            let value = (word >> (16 * i)) as u16;
            let l = vld1q_u64(lo.as_ptr().add(usize::from(value as u8)).cast());
            let h = vld1q_u64(hi.as_ptr().add(usize::from(value >> 8)).cast());
            sum = xor3(sum, l, h);
        }
        sum
    }
}

fn direct_fingerprint<const DEGREE: usize, const STRIDE: usize, const ROW_BYTES: usize>(
    rows: &[[u8; ROW_BYTES]],
    weights: &[F128],
    monic: F128,
    maps: &[[[F128; 256]; 2]; DEGREE],
    tables: &[[u128; 256]; 16],
) -> [F128; SAMPLES] {
    use core::arch::aarch64::vextq_u64;
    let mut totals = [KaratsubaDot::zero(); SAMPLES];
    // SAFETY: map entries and weights are complete field elements. This path
    // is compiled only for targets with PMULL and little-endian lane order.
    unsafe {
        let monic = vld1q_u64((&monic as *const F128).cast());
        for (row, weight) in rows.iter().zip(weights) {
            let [a, b] = coset_fixed_words::<DEGREE, STRIDE, ROW_BYTES>(row, tables);
            let w = vld1q_u64((weight as *const F128).cast());
            let cross = veorq_u64(w, vextq_u64::<1>(w, w));
            if DEGREE == 4 {
                use crate::packed::projection_kernel::mul_projected;
                let a = pack_quartic_samples(a.as_slice().try_into().unwrap());
                let b = pack_quartic_samples(b.as_slice().try_into().unwrap());
                let maps: &[[[F128; 256]; 2]; 4] = maps.as_slice().try_into().unwrap();
                macro_rules! accumulate {
                    ($($lane:literal),+) => {
                        $(
                            let x = evaluate_quartic_sample::<$lane>(&a, maps, monic);
                            let y = evaluate_quartic_sample::<$lane>(&b, maps, monic);
                            totals[$lane].add(mul_projected(x, y), w, cross);
                        )+
                    };
                }
                accumulate!(0, 1, 2, 3, 4, 5, 6);
            } else {
                macro_rules! accumulate {
                    ($($lane:literal),+) => {
                        $(totals[$lane].add(fingerprint_product::<DEGREE, $lane>(&a, &b, maps, monic),
                            w, cross);)+
                    };
                }
                accumulate!(0, 1, 2, 3, 4, 5, 6);
            }
        }
    }
    totals.map(KaratsubaDot::reduce)
}

/// Load each quadratic coefficient tuple as one word and evaluate the two
/// halves independently before joining their coset contributions.
#[inline(always)]
fn coset_quadratic_words<const DEGREE: usize, const ROW_BYTES: usize>(
    row: &[u8; ROW_BYTES],
    tables: &[[u128; 256]; 16],
) -> [[uint16x8_t; DEGREE]; 2] {
    use core::arch::aarch64::vreinterpretq_u16_u64;
    debug_assert_eq!((DEGREE, ROW_BYTES), (2, 64));
    // SAFETY: each child contains eight 4-byte tuples. There are two maps
    // for each tuple. Each table lookup reads a full initialized vector.
    unsafe {
        let halves = |first: usize| {
            let mut a = [vdupq_n_u64(0); DEGREE];
            let mut b = a;
            for col in first..first + 4 {
                let lo = tables.get_unchecked(2 * col).as_ptr();
                let hi = tables.get_unchecked(2 * col + 1).as_ptr();
                let offset = 4 * col;
                let load = |start| u32::from_le_bytes(row[start..start + 4].try_into().unwrap());
                let left = load(offset);
                let right = load(offset + 32);
                for i in 0..DEGREE {
                    let lookup = |sum, word: u32| {
                        let l = ((word >> (16 * i)) as u8) as usize;
                        let h = ((word >> (16 * i + 8)) as u8) as usize;
                        xor3(
                            sum,
                            vld1q_u64(lo.add(l).cast()),
                            vld1q_u64(hi.add(h).cast()),
                        )
                    };
                    a[i] = lookup(a[i], left);
                    b[i] = lookup(b[i], right);
                }
            }
            [a, b]
        };
        let lower = halves(0);
        let upper = halves(4);
        std::array::from_fn(|side| {
            std::array::from_fn(|i| {
                vreinterpretq_u16_u64(veorq_u64(lower[side][i], upper[side][i]))
            })
        })
    }
}

#[inline(always)]
unsafe fn evaluate_lane<const DEGREE: usize, const LANE: i32>(
    input: &[uint16x8_t; DEGREE],
    maps: &[[[F128; 256]; 2]; DEGREE],
    monic: uint64x2_t,
) -> uint64x2_t {
    use core::arch::aarch64::vgetq_lane_u16;
    // SAFETY: each byte indexes a full table of F128 images, and the chosen
    // sample has a full u16 lane in every stored coefficient.
    unsafe {
        let mut sum = monic;
        for (&word, map) in input.iter().zip(maps) {
            let [lo, hi] = vgetq_lane_u16::<LANE>(word).to_le_bytes().map(usize::from);
            let lo = vld1q_u64((&map[0][lo] as *const F128).cast());
            let hi = vld1q_u64((&map[1][hi] as *const F128).cast());
            sum = xor3(sum, lo, hi);
        }
        sum
    }
}

// Each table folds reduction in K16 and embedding into K64 into a single
// linear map. Two carryless products suffice for every K16 coefficient,
// one for each K64 coordinate of its extension-field row weight.
struct WideTower {
    embed: [[u64; 256]; 4],
}

type LeafMaps = [Box<[u64]>; 3];

impl WideTower {
    fn new(field: &FastField) -> Self {
        let coordinates = Coordinates::shared();
        let basis = std::array::from_fn::<_, 32, _>(|bit| {
            let reduced = field.reduce_product16(1 << bit);
            let [lo, hi] = coordinates.coordinates(field.embed(u128::from(reduced)));
            debug_assert_eq!(hi, 0);
            lo
        });
        let embed = std::array::from_fn(|i| {
            let mut table = [0; 256];
            for value in 1usize..256 {
                table[value] =
                    table[value & (value - 1)] ^ basis[8 * i + value.trailing_zeros() as usize];
            }
            table
        });
        Self { embed }
    }

    #[inline]
    fn embed(&self, lo: u16, hi: u16) -> u64 {
        let [a, b] = lo.to_le_bytes().map(usize::from);
        let [c, d] = hi.to_le_bytes().map(usize::from);
        self.embed[0][a] ^ self.embed[1][b] ^ self.embed[2][c] ^ self.embed[3][d]
    }

    fn leaf_maps(&self) -> &'static LeafMaps {
        static MAPS: OnceLock<LeafMaps> = OnceLock::new();
        MAPS.get_or_init(|| {
            // Two 10-bit maps and one 11-bit map cover the 31 possible
            // product bits and occupy 32 KiB together.
            std::array::from_fn(|part| {
                let len = 1 << if part == 2 { 11 } else { 10 };
                let mut map = vec![0; len];
                for index in 1usize..map.len() {
                    let bit = part * 10 + index.trailing_zeros() as usize;
                    map[index] = map[index & (index - 1)] ^ self.embed[bit / 8][1 << (bit % 8)];
                }
                map.into_boxed_slice()
            })
        })
    }
}

pub(super) fn aggregate(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> Option<Vec<F128>> {
    if cfg!(target_endian = "big") {
        return None;
    }
    static WIDE: OnceLock<WideTower> = OnceLock::new();
    let plan = WIDE.get_or_init(|| WideTower::new(domain.field));
    Some(match prev.degree {
        1 => aggregate_leaves(prev, domain, point, powers, plan),
        2 => aggregate_degree::<2, 4, 3>(prev, domain, point, powers, plan),
        4 => aggregate_degree::<4, 8, 7>(prev, domain, point, powers, plan),
        _ => unreachable!("K16 quotient children have degree 1, 2 or 4"),
    })
}

/// Keep both K64 coordinates in vector registers across the complete low
/// block. PMULL2 uses the high coordinate directly from the weight vector.
fn aggregate_leaves(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    plan: &WideTower,
) -> Vec<F128> {
    use core::arch::aarch64::{
        poly64x2_t, vgetq_lane_u64, vmull_high_p64, vmull_p64, vreinterpretq_p64_u64,
    };
    // 512 rows keep the streamed 32-byte input pairs and their two K64
    // weight coordinates in a 24 KiB window alongside the lookup tables.
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(9));
    debug_assert_eq!(prev.count, 2 * domain.kappa * eq.lo.len() * eq.hi.len());
    let coset = coset_plan::<2>(domain);
    // Large single-worker proofs amortize the wider weight conversion over
    // many blocks. A raw-product tile is only fourteen KiB at 512 rows.
    if point.len() >= 14 && rayon::current_num_threads() == 1 {
        return paired_leaf_dot::aggregate(prev, domain, &eq, coset, powers[2]);
    }
    let tower = Coordinates::shared();
    let weights: Vec<_> = eq.lo.iter().map(|&w| tower.coordinates(w)).collect();
    let maps = (weights.len() >= 256).then(|| plan.leaf_maps());
    let zeros = || [F128::ZERO; SAMPLES];
    let sums = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|(_, high)| !high.is_zero())
        .fold(zeros, |mut sums, (block, &high)| {
            // SAFETY: this module requires PMULL, and all transmutations preserve lane bits.
            unsafe {
                let mut products = [[vdupq_n_u64(0); 2]; SAMPLES];
                let start = block * weights.len();
                if let Some(maps) = maps {
                    products = fold_packed_leaves(prev, start, &weights, coset, maps);
                } else {
                    for (i, weight) in weights.iter().enumerate() {
                        let w = core::mem::transmute::<[u64; 2], poly64x2_t>(*weight);
                        let w0 = weight[0];
                        let [(lo, hi)] =
                            product_lanes::<1, 1>(coset_neon::<1, 2>(prev, start + i, coset));
                        let lo = core::mem::transmute::<uint16x8_t, [u16; 8]>(lo);
                        let hi = core::mem::transmute::<uint16x8_t, [u16; 8]>(hi);
                        for (([low, high], a), b) in products.iter_mut().zip(lo).zip(hi) {
                            let value = plan.embed(a, b);
                            let x = vreinterpretq_p64_u64(vdupq_n_u64(value));
                            let p0 = vmull_p64(value, w0);
                            let p1 = vmull_high_p64(x, w);
                            *low = veorq_u64(*low, core::mem::transmute::<u128, uint64x2_t>(p0));
                            *high = veorq_u64(*high, core::mem::transmute::<u128, uint64x2_t>(p1));
                        }
                    }
                }
                for (dst, products) in sums.iter_mut().zip(products) {
                    let products = products.map(|v| {
                        u128::from(vgetq_lane_u64::<0>(v))
                            | (u128::from(vgetq_lane_u64::<1>(v)) << 64)
                    });
                    *dst += tower.compose(products) * high;
                }
            }
            sums
        })
        .reduce(zeros, |mut left, right| {
            for (dst, value) in left.iter_mut().zip(right) {
                *dst += value;
            }
            left
        });
    sums.into_iter().map(|sum| sum + powers[2]).collect()
}

fn fold_packed_leaves(
    prev: &Polys,
    start: usize,
    weights: &[[u64; 2]],
    coset: &CosetPlan,
    maps: &LeafMaps,
) -> [[uint64x2_t; 2]; SAMPLES] {
    use core::arch::aarch64::{
        poly64x2_t, vgetq_lane_u64, vmull_high_p64, vmull_p64, vreinterpretq_p64_u64,
    };
    use std::mem::transmute;

    let rows = &prev.bytes.as_chunks::<32>().0[start..start + weights.len()];
    let tables = coset.maps.as_ref().try_into().unwrap();

    // SAFETY: the module enables PMULL. Each raw product is at most 31
    // bits, so each product segment indexes a complete map.
    unsafe {
        let mut sums = [[vdupq_n_u64(0); 2]; SAMPLES];
        for (row, weight) in rows.iter().zip(weights) {
            let w = transmute::<[u64; 2], poly64x2_t>(*weight);
            let w0 = weight[0];
            let [a, b] = coset_leaf_words(row, tables);
            let [p0, p1, p2, p3] = packed_leaf_products(a, b);
            let mut accumulate = |slot: usize, raw: u32| {
                let [a, b, c] = [raw & 1023, (raw >> 10) & 1023, raw >> 20];
                let value = *maps[0].get_unchecked(a as usize)
                    ^ *maps[1].get_unchecked(b as usize)
                    ^ *maps[2].get_unchecked(c as usize);
                let x = vreinterpretq_p64_u64(vdupq_n_u64(value));
                let prod0 = transmute::<u128, uint64x2_t>(vmull_p64(value, w0));
                let prod1 = transmute::<u128, uint64x2_t>(vmull_high_p64(x, w));
                let [lo, hi] = &mut sums[slot];
                *lo = veorq_u64(*lo, prod0);
                *hi = veorq_u64(*hi, prod1);
            };
            accumulate(0, vgetq_lane_u64::<0>(p0) as u32);
            accumulate(1, vgetq_lane_u64::<1>(p0) as u32);
            accumulate(2, vgetq_lane_u64::<0>(p1) as u32);
            accumulate(3, vgetq_lane_u64::<1>(p1) as u32);
            accumulate(4, vgetq_lane_u64::<0>(p2) as u32);
            accumulate(5, vgetq_lane_u64::<1>(p2) as u32);
            accumulate(6, vgetq_lane_u64::<0>(p3) as u32);
        }
        sums
    }
}

/// Read the payload as two words per child. XOR the two independent halves
/// after the lookups to keep their accumulation chains separate.
#[inline(always)]
fn coset_leaf_words(row: &[u8; 32], maps: &[[u128; 256]; 16]) -> [u128; 2] {
    let [lo_a, hi_a, lo_b, hi_b]: [u64; 4] =
        std::array::from_fn(|i| u64::from_le_bytes(row.as_chunks::<8>().0[i]));
    // SAFETY: the indices are one byte, and each entry holds one initialized Q.
    unsafe {
        let image = |first: usize, a: u64, b: u64| {
            let mut a_sum = vdupq_n_u64(0);
            let mut b_sum = vdupq_n_u64(0);
            macro_rules! add_byte {
                ($i:literal) => {{
                    let table = maps.get_unchecked(first + $i).as_ptr();
                    let x = ((a >> (8 * $i)) as u8) as usize;
                    let y = ((b >> (8 * $i)) as u8) as usize;
                    a_sum = veorq_u64(a_sum, vld1q_u64(table.add(x).cast()));
                    b_sum = veorq_u64(b_sum, vld1q_u64(table.add(y).cast()));
                }};
            }
            add_byte!(0);
            add_byte!(1);
            add_byte!(2);
            add_byte!(3);
            add_byte!(4);
            add_byte!(5);
            add_byte!(6);
            add_byte!(7);
            [a_sum, b_sum]
        };
        let [a, b] = image(0, lo_a, lo_b);
        let [c, d] = image(8, hi_a, hi_b);
        [veorq_u64(a, c), veorq_u64(b, d)]
            .map(|value| std::mem::transmute::<uint64x2_t, u128>(value))
    }
}

/// Widening leaves 32 bits between source coefficients. After PMULL, the
/// low 32 bits of each result word hold its own lane's product. The cross
/// term only occupies the upper bits of the first word.
#[inline(always)]
fn packed_leaf_products(a: u128, b: u128) -> [uint64x2_t; 4] {
    use core::arch::aarch64::{
        vget_high_u16, vget_low_u16, vgetq_lane_u64, vmovl_u16, vmull_high_p64, vmull_p64,
        vreinterpretq_p64_u32, vreinterpretq_u64_p64,
    };
    use std::mem::transmute;

    // SAFETY: PMULL is available and both words contain eight complete lanes.
    unsafe {
        let [a, b] = [a, b].map(|word| transmute::<u128, uint16x8_t>(word));
        let lower = |v| vreinterpretq_p64_u32(vmovl_u16(vget_low_u16(v)));
        let upper = |v| vreinterpretq_p64_u32(vmovl_u16(vget_high_u16(v)));
        let multiply = |a, b| {
            let lo = |v| vgetq_lane_u64::<0>(vreinterpretq_u64_p64(v));
            [
                transmute::<u128, uint64x2_t>(vmull_p64(lo(a), lo(b))),
                transmute::<u128, uint64x2_t>(vmull_high_p64(a, b)),
            ]
        };
        let [p0, p1] = multiply(lower(a), lower(b));
        let [p2, p3] = multiply(upper(a), upper(b));
        [p0, p1, p2, p3]
    }
}

#[cfg(all(test, target_endian = "little"))]
#[test]
fn packed_leaf_products_preserve_diagonal_and_padding() {
    use std::mem::transmute;

    let cases = [
        (
            [u16::MAX, 0, 1, 0x8000, 0xaaaa, 0x1234, 0xf123, 0],
            [0x8000, u16::MAX, 1, 0x8000, 0x5555, 0xabcd, 0x8e77, 0],
        ),
        (
            [0xf001, 1, 0x8001, 3, 0x5678, 0x7777, 1, u16::MAX],
            [0x4444, u16::MAX, 0x8001, 4, 0x5500, 0x9999, 0xffff, 0xffff],
        ),
    ];
    for (a, b) in cases {
        let pack = |row: [u16; 8]| {
            row.into_iter()
                .enumerate()
                .fold(0, |word, (i, value)| word | (u128::from(value) << (16 * i)))
        };
        let products = packed_leaf_products(pack(a), pack(b));
        // SAFETY: each vector holds two complete u64 lanes.
        let products =
            products.map(|product| unsafe { transmute::<uint64x2_t, [u64; 2]>(product) });
        let actual: [u32; 8] = std::array::from_fn(|i| products[i / 2][i % 2] as u32);
        let expected = std::array::from_fn(|i| carryless(u64::from(a[i]), u64::from(b[i])) as u32);
        assert_eq!(actual, expected);
    }
}

fn aggregate_degree<const DEGREE: usize, const STRIDE: usize, const RETAINED: usize>(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    plan: &WideTower,
) -> Vec<F128> {
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    debug_assert_eq!(prev.count, 2 * domain.kappa * eq.lo.len() * eq.hi.len());
    let tower = Coordinates::shared();
    let weights: Vec<_> = eq.lo.iter().map(|&w| tower.coordinates(w)).collect();
    let coset = coset_plan::<2>(domain);
    let zeros = || [[F128::ZERO; SAMPLES]; RETAINED];
    let sums = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|(_, high)| !high.is_zero())
        .fold(zeros, |mut sums, (block, &high)| {
            let mut products = [[[0; 2]; SAMPLES]; RETAINED];
            for (i, &[lo_weight, hi_weight]) in weights.iter().enumerate() {
                let row = block * weights.len() + i;
                let words = coset_neon::<DEGREE, STRIDE>(prev, row, coset);
                for (products, (lo, hi)) in products
                    .iter_mut()
                    .zip(product_lanes::<DEGREE, RETAINED>(words))
                {
                    let [lo, hi] = [lo, hi].map(|value| {
                        // SAFETY: NEON and the array hold the same eight u16 lanes.
                        unsafe { core::mem::transmute::<uint16x8_t, [u16; 8]>(value) }
                    });
                    for ([low, high], (&lo, &hi)) in products.iter_mut().zip(lo.iter().zip(&hi)) {
                        let value = plan.embed(lo, hi);
                        *low ^= carryless(value, lo_weight);
                        *high ^= carryless(value, hi_weight);
                    }
                }
            }
            for (dst, products) in sums
                .iter_mut()
                .flatten()
                .zip(products.into_iter().flatten())
            {
                *dst += tower.compose(products) * high;
            }
            sums
        })
        .reduce(zeros, |mut left, right| {
            for (dst, value) in left.iter_mut().flatten().zip(right.into_iter().flatten()) {
                *dst += value;
            }
            left
        });
    (0..SAMPLES)
        .map(|sample| {
            sums.iter()
                .zip(powers)
                .fold(powers[2 * DEGREE], |sum, (c, &z)| sum + c[sample] * z)
        })
        .collect()
}

/// Return the raw 32-bit carryless convolution for eight interpolation
/// nodes in parallel. The last lane is padding and is never accumulated.
#[inline]
fn product_lanes<const DEGREE: usize, const RETAINED: usize>(
    words: [[u128; DEGREE]; 2],
) -> [(uint16x8_t, uint16x8_t); RETAINED] {
    // SAFETY: these operations require baseline NEON. Each column is an
    // initialized u128 containing eight little-endian 16-bit lanes.
    unsafe {
        let [a, b] =
            words.map(|row| row.map(|word| core::mem::transmute::<u128, uint16x8_t>(word)));
        let limbs = |v: uint16x8_t| {
            let low = vmovn_u16(v);
            let high = vshrn_n_u16::<8>(v);
            [low, high, veor_u8(low, high)].map(|lane| vreinterpret_p8_u8(lane))
        };
        let xor =
            |a: [uint16x8_t; 3], b: [uint16x8_t; 3]| std::array::from_fn(|i| veorq_u16(a[i], b[i]));
        let multiply = |a, b| {
            let a = limbs(a);
            let b = limbs(b);
            std::array::from_fn(|i| vreinterpretq_u16_p16(vmull_p8(a[i], b[i])))
        };
        let linear = |[a0, a1]: [uint16x8_t; 2], [b0, b1]: [uint16x8_t; 2]| {
            let low = multiply(a0, b0);
            let high = multiply(a1, b1);
            let cross = multiply(veorq_u16(a0, a1), veorq_u16(b0, b1));
            [low, xor(xor(cross, low), high), high]
        };
        // Karatsuba across polynomial coefficients, then across the two
        // bytes of each field element. Both steps commute with reduction.
        let mut out = [[vdupq_n_u16(0); 3]; RETAINED];
        match DEGREE {
            1 => out[0] = multiply(a[0], b[0]),
            2 => out.copy_from_slice(&linear([a[0], a[1]], [b[0], b[1]])),
            4 => {
                let low = linear([a[0], a[1]], [b[0], b[1]]);
                let high = linear([a[2], a[3]], [b[2], b[3]]);
                let mixed = linear(
                    [veorq_u16(a[0], a[2]), veorq_u16(a[1], a[3])],
                    [veorq_u16(b[0], b[2]), veorq_u16(b[1], b[3])],
                );
                let [c0, c1, c2] = std::array::from_fn(|i| xor(xor(mixed[i], low[i]), high[i]));
                out.copy_from_slice(&[
                    low[0],
                    low[1],
                    xor(low[2], c0),
                    c1,
                    xor(high[0], c2),
                    high[1],
                    high[2],
                ]);
            }
            _ => unreachable!("K16 products have degree 1, 2 or 4"),
        }
        std::array::from_fn(|i| {
            let [lo, hi, mixed] = out[i];
            let cross = veorq_u16(veorq_u16(lo, hi), mixed);
            let mut lo = veorq_u16(lo, vshlq_n_u16::<8>(cross));
            let hi = veorq_u16(hi, vshrq_n_u16::<8>(cross));
            if i >= DEGREE {
                lo = veorq_u16(lo, veorq_u16(a[i - DEGREE], b[i - DEGREE]));
            }
            (lo, hi)
        })
    }
}

/// Reduce eight carryless products in parallel using the fixed K16 modulus.
/// Each nibble table has a half for each input byte and lookup yields one
/// output byte. Pairwise XOR combines the two input byte contributions.
struct Reduction([uint8x16x2_t; 4]);

impl Reduction {
    fn new(field: &FastField) -> Self {
        Self(std::array::from_fn(|map| {
            let table = |input_byte| {
                std::array::from_fn::<_, 16, _>(|nibble| {
                    let output_byte = if cfg!(target_feature = "sha3") {
                        input_byte ^ (map / 2)
                    } else {
                        map / 2
                    };
                    let shift = 16 + 8 * input_byte + 4 * (map % 2);
                    field
                        .reduce_product16((nibble as u32) << shift)
                        .to_le_bytes()[output_byte]
                })
            };
            // SAFETY: each table is a complete initialized NEON vector.
            unsafe {
                uint8x16x2_t(
                    core::mem::transmute(table(0)),
                    core::mem::transmute(table(1)),
                )
            }
        }))
    }

    fn reduce(&self, lo: uint16x8_t, hi: uint16x8_t) -> uint16x8_t {
        // SAFETY: all operations use initialized NEON lanes. The two
        // indices always fall inside their corresponding table halves.
        unsafe {
            let mask = vdupq_n_u8(15);
            let offset = vreinterpretq_u8_u16(vdupq_n_u16(0x1000));
            let index = |v| vorrq_u8(vandq_u8(vreinterpretq_u8_u16(v), mask), offset);
            let [a, b] = [index(hi), index(vshrq_n_u16::<4>(hi))];
            #[cfg(target_feature = "sha3")]
            {
                // Each table lane contributes directly to the matching
                // output byte. Reverse the index bytes to recover the
                // cross-byte contribution with the same four lookups.
                use core::arch::aarch64::veor3q_u8;
                let direct_low = vqtbl2q_u8(self.0[0], a);
                let direct_high = vqtbl2q_u8(self.0[1], b);
                let cross_low = vqtbl2q_u8(self.0[2], vrev16q_u8(a));
                let cross_high = vqtbl2q_u8(self.0[3], vrev16q_u8(b));
                let value = veor3q_u8(
                    veor3q_u8(vreinterpretq_u8_u16(lo), direct_low, direct_high),
                    cross_low,
                    cross_high,
                );
                vreinterpretq_u16_u8(value)
            }
            #[cfg(not(target_feature = "sha3"))]
            {
                let lookup = |first, second| {
                    let bytes = veorq_u8(vqtbl2q_u8(first, a), vqtbl2q_u8(second, b));
                    veorq_u8(bytes, vrev16q_u8(bytes))
                };
                let low = lookup(self.0[0], self.0[1]);
                let high = lookup(self.0[2], self.0[3]);
                let even_bytes = vreinterpretq_u8_u16(vdupq_n_u16(0x00ff));
                veorq_u16(
                    lo,
                    vreinterpretq_u16_u8(core::arch::aarch64::vbslq_u8(even_bytes, low, high)),
                )
            }
        }
    }
}

#[cfg(test)]
#[test]
fn vector_reduction_matches_scalar_for_all_high_words() {
    let field = FastField::for_width(16).unwrap();
    let reducer = Reduction::new(field);
    for base in (0..=u16::MAX).step_by(8) {
        let high: [u16; 8] = std::array::from_fn(|i| base + i as u16);
        let low = high.map(|x| x.rotate_left(7));
        // SAFETY: both arrays contain a complete initialized NEON vector.
        let actual = unsafe {
            core::mem::transmute::<uint16x8_t, [u16; 8]>(reducer.reduce(
                core::mem::transmute::<[u16; 8], uint16x8_t>(low),
                core::mem::transmute::<[u16; 8], uint16x8_t>(high),
            ))
        };
        let expected = std::array::from_fn(|i| {
            field.reduce_product16((u32::from(high[i]) << 16) | u32::from(low[i]))
        });
        assert_eq!(actual, expected);
    }
}

pub(super) fn prepare_leaves(prev: &Polys, field: &FastField, active: usize) -> Polys {
    let reduction = reduction(field);
    let count = prev.count / 2;
    let stride = 4;
    let mut bytes = vec![0; count * stride];
    bytes[..active * stride]
        .par_chunks_mut(32)
        .with_min_len(32)
        .zip(prev.bytes.par_chunks_exact(32).with_min_len(32))
        .for_each(|(out, source)| {
            let [a, b] = source.as_chunks::<16>().0 else {
                unreachable!()
            };
            let [[a], [b]] = [[u128::from_le_bytes(*a)], [u128::from_le_bytes(*b)]];
            let [(lo, hi)] = product_lanes::<1, 1>([[a], [b]]);
            let product = reduction.reduce(lo, hi);
            // SAFETY: zip interleaves the eight products and monic cross
            // terms into complete coefficient rows, including a partial tail.
            let packed = unsafe {
                let linear = core::mem::transmute::<u128, uint16x8_t>(a ^ b);
                core::mem::transmute::<[uint16x8_t; 2], [u8; 32]>([
                    vzip1q_u16(product, linear),
                    vzip2q_u16(product, linear),
                ])
            };
            out.copy_from_slice(&packed[..out.len()]);
        });
    Polys {
        count,
        degree: 2,
        bits: 16,
        stride,
        bytes,
    }
}

fn reduction(field: &FastField) -> &'static Reduction {
    static REDUCTION: OnceLock<Reduction> = OnceLock::new();
    REDUCTION.get_or_init(|| Reduction::new(field))
}

#[cfg(target_endian = "little")]
#[inline(never)]
pub(in crate::packed) fn prepare_two_levels(leaves: &Polys, field: &FastField) -> [Polys; 2] {
    use core::arch::aarch64::{
        uint8x16x2_t, uint8x16x4_t, vld1q_u16, vreinterpretq_u8_u16, vreinterpretq_u8_u32,
        vreinterpretq_u32_u16, vst1q_u8_x2, vst1q_u8_x4, vzip1q_u32, vzip2q_u32,
    };

    let red = reduction(field);
    let (source, tail) = leaves.bytes.as_chunks::<64>();
    assert!(tail.is_empty());
    let rows = source.len();
    let mut first = Vec::<[u8; 64]>::with_capacity(rows);
    let mut second = Vec::<[u8; 64]>::with_capacity(rows);
    first.resize(rows, [0; 64]);
    second.resize(rows, [0; 64]);
    // SAFETY: every source row contains four 16-byte leaf rows. The
    // destination vectors contain exactly one 64-byte row per source row.
    unsafe {
        let eval = |a: uint16x8_t, b: uint16x8_t| {
            let word = |v| core::mem::transmute::<uint16x8_t, u128>(v);
            let [(lo, hi)] = product_lanes::<1, 1>([[word(a)], [word(b)]]);
            [red.reduce(lo, hi), veorq_u16(a, b)]
        };
        let vec = |v| vreinterpretq_u8_u16(v);
        let first_dst = first.as_mut_ptr().cast::<u8>();
        let second_dst = second.as_mut_ptr().cast::<u8>();
        for (i, row) in source.iter().enumerate() {
            let row = row.as_ptr();
            let load = |offset| vld1q_u16(row.add(offset).cast());
            let [p0, p1] = eval(load(0), load(16));
            let [q0, q1] = eval(load(32), load(48));
            let out1 = first_dst.add(64 * i);
            let out2 = second_dst.add(64 * i);
            let zip = |a, b| uint8x16x2_t(vec(vzip1q_u16(a, b)), vec(vzip2q_u16(a, b)));
            vst1q_u8_x2(out1, zip(p0, p1));
            vst1q_u8_x2(out1.add(32), zip(q0, q1));
            let word = |v| core::mem::transmute::<uint16x8_t, u128>(v);
            let [c0, c1, c2] = product_lanes::<2, 3>([[word(p0), word(p1)], [word(q0), word(q1)]])
                .map(|(lo, hi)| red.reduce(lo, hi));
            let c3 = veorq_u16(p1, q1);
            // Group four 16-bit coefficient columns into the canonical
            // quartic record without staging an intermediate stack row.
            let a = vzip1q_u16(c0, c1);
            let b = vzip1q_u16(c2, c3);
            let c = vzip2q_u16(c0, c1);
            let d = vzip2q_u16(c2, c3);
            let lo = |v| vreinterpretq_u32_u16(v);
            let bytes = |v| vreinterpretq_u8_u32(v);
            vst1q_u8_x4(
                out2,
                uint8x16x4_t(
                    bytes(vzip1q_u32(lo(a), lo(b))),
                    bytes(vzip2q_u32(lo(a), lo(b))),
                    bytes(vzip1q_u32(lo(c), lo(d))),
                    bytes(vzip2q_u32(lo(c), lo(d))),
                ),
            );
        }
    }
    [(2, first), (4, second)].map(|(degree, rows)| Polys {
        count: leaves.count / degree,
        degree,
        bits: 16,
        stride: 2 * degree,
        bytes: rows.into_flattened(),
    })
}

#[cfg(target_endian = "little")]
pub(super) fn prepare_parents(prev: &Polys, field: &FastField, active: usize) -> Polys {
    use core::arch::aarch64::{
        uint16x8x4_t, uint32x4x4_t, vld2q_u16, vld4q_u16, vreinterpretq_u32_u16, vst4q_u16,
        vst4q_u32,
    };
    let degree = prev.degree;
    let count = prev.count / 2;
    let stride = 4 * degree;
    let row_bytes = 8 * stride;
    let reduction = reduction(field);
    let mut bytes = vec![0; count * stride];
    let populate = |(out, source): (&mut [u8], &[u8])| {
        let (a, b) = source.split_at(row_bytes / 2);
        // SAFETY: each child row contains eight complete, aligned K16
        // polynomials. Stores cover exactly a local full parent row; only
        // active bytes are copied to the output when the last row is partial.
        unsafe {
            let a = a.as_ptr().cast::<u16>();
            let b = b.as_ptr().cast::<u16>();
            let word = |v| core::mem::transmute::<uint16x8_t, u128>(v);
            let reduce = |(lo, hi)| reduction.reduce(lo, hi);
            if degree == 2 {
                let a = vld2q_u16(a);
                let b = vld2q_u16(b);
                let [c0, c1, c2] =
                    product_lanes::<2, 3>([[word(a.0), word(a.1)], [word(b.0), word(b.1)]])
                        .map(reduce);
                let mut row = [0u16; 32];
                vst4q_u16(
                    row.as_mut_ptr(),
                    uint16x8x4_t(c0, c1, c2, veorq_u16(a.1, b.1)),
                );
                let row = core::mem::transmute::<[u16; 32], [u8; 64]>(row);
                out.copy_from_slice(&row[..out.len()]);
            } else {
                let a = vld4q_u16(a);
                let b = vld4q_u16(b);
                let [c0, c1, c2, c3, c4, c5, c6] = product_lanes::<4, 7>([
                    [word(a.0), word(a.1), word(a.2), word(a.3)],
                    [word(b.0), word(b.1), word(b.2), word(b.3)],
                ])
                .map(reduce);
                let c7 = veorq_u16(a.3, b.3);
                let low = |a, b| vreinterpretq_u32_u16(vzip1q_u16(a, b));
                let high = |a, b| vreinterpretq_u32_u16(vzip2q_u16(a, b));
                let mut row = [0u32; 32];
                vst4q_u32(
                    row.as_mut_ptr(),
                    uint32x4x4_t(low(c0, c1), low(c2, c3), low(c4, c5), low(c6, c7)),
                );
                vst4q_u32(
                    row.as_mut_ptr().add(16),
                    uint32x4x4_t(high(c0, c1), high(c2, c3), high(c4, c5), high(c6, c7)),
                );
                let row = core::mem::transmute::<[u32; 32], [u8; 128]>(row);
                out.copy_from_slice(&row[..out.len()]);
            }
        }
    };
    let output = &mut bytes[..active * stride];
    if rayon::current_num_threads() == 1 {
        output
            .chunks_mut(row_bytes)
            .zip(prev.bytes.chunks_exact(row_bytes))
            .for_each(populate);
    } else {
        output
            .par_chunks_mut(row_bytes)
            .with_min_len(32)
            .zip(prev.bytes.par_chunks_exact(row_bytes).with_min_len(32))
            .for_each(populate);
    }
    Polys {
        count,
        degree: 2 * degree,
        bits: 16,
        stride,
        bytes,
    }
}
