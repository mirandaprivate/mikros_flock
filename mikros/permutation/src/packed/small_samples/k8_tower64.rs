//! Fold supplementary K8 coefficients in the embedded K64 tower.
//!
//! The byte map is public, and each low equality weight is converted once.
//! Only two unreduced PMULL accumulators per coefficient are needed in a
//! block; conversion to the challenge field happens after its row loop.

use core::arch::aarch64::*;
use rayon::prelude::*;
use std::sync::OnceLock;

use super::{CosetPlan, Domain, F128, F256Unreduced, Polys, SplitEqGhash, k8_convolution};
use crate::packed::aggregate_stream64::Coordinates;
use flock_field::gf2_128::aarch64::{WideNeon, mul_q, wide_mul_unreduced_q};

const LANES: usize = 16;
const SAMPLES: usize = LANES - 1;

pub(super) fn fingerprint(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    match prev.degree {
        4 => fingerprint_degree::<4>(prev, domain, point, powers),
        8 => fingerprint_degree::<8>(prev, domain, point, powers),
        _ => unreachable!("K8 upper children have degree four or eight"),
    }
}

/// Evaluate each coset child in F128 first, capping the number of weighted
/// products per row independently of the degree in the fingerprint.
fn fingerprint_degree<const DEGREE: usize>(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    let maps: Box<[[F128; 256]; DEGREE]> = powers[..DEGREE]
        .iter()
        .map(|&power| {
            let images: [F128; 8] =
                std::array::from_fn(|bit| domain.field.base.basis()[bit] * power);
            let mut table = [F128::ZERO; 256];
            for i in 1usize..256 {
                table[i] = table[i & (i - 1)] + images[i.trailing_zeros() as usize];
            }
            table
        })
        .collect::<Vec<_>>()
        .into_boxed_slice()
        .try_into()
        .unwrap();
    let coset = super::coset_plan::<1>(domain);
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    #[cfg(target_endian = "little")]
    if rayon::current_num_threads() == 1 && point.len() >= 10 {
        return match DEGREE {
            4 => tiled_fingerprint::<4, 128>(prev, &eq, powers[DEGREE], coset, maps.as_slice()),
            8 => tiled_fingerprint::<8, 256>(prev, &eq, powers[DEGREE], coset, maps.as_slice()),
            _ => unreachable!(),
        };
    }

    let zeros = || [F128::ZERO; SAMPLES];
    let sums = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|(_, high)| !high.is_zero())
        .fold(zeros, |mut sums, (block, &high)| {
            let start = block * eq.lo.len();
            // SAFETY: every vector load reads one initialized map entry or
            // one complete field element. Lane packs have sixteen K8 entries.
            unsafe {
                let mut contributions = [WideNeon::zero(); SAMPLES];
                let monic = vld1q_u64((&powers[DEGREE] as *const F128).cast());
                for (i, weight) in eq.lo.iter().enumerate() {
                    let row = start + i;
                    let offset = 2 * row * LANES * DEGREE;
                    let bytes = &prev.bytes[offset..offset + 2 * LANES * DEGREE];
                    let (a, b) = bytes.split_at(LANES * DEGREE);
                    let mut left = [vdupq_n_u64(0); DEGREE];
                    let mut right = left;
                    for (column, (a, b)) in a
                        .as_chunks::<DEGREE>()
                        .0
                        .iter()
                        .zip(b.as_chunks::<DEGREE>().0)
                        .enumerate()
                    {
                        let table = coset.maps[column].as_ptr();
                        for coefficient in 0..DEGREE {
                            let gather = |value: u8| vld1q_u64(table.add(value as usize).cast());
                            left[coefficient] =
                                veorq_u64(left[coefficient], gather(a[coefficient]));
                            right[coefficient] =
                                veorq_u64(right[coefficient], gather(b[coefficient]));
                        }
                    }
                    let [left, right] = [left, right].map(|v| {
                        v.map(|pack| core::mem::transmute::<uint64x2_t, [u8; LANES]>(pack))
                    });
                    let w = vld1q_u64((weight as *const F128).cast());
                    let evaluate = |pack: &[[u8; LANES]; DEGREE], lane| {
                        let mut value = monic;
                        for (coefficients, table) in pack.iter().zip(maps.iter()) {
                            let selected: u8 = coefficients[lane];
                            let term = vld1q_u64((&table[selected as usize] as *const F128).cast());
                            value = veorq_u64(value, term);
                        }
                        value
                    };
                    for (lane, dst) in contributions.iter_mut().enumerate() {
                        let a = evaluate(&left, lane);
                        let b = evaluate(&right, lane);
                        dst.xor_assign(wide_mul_unreduced_q(mul_q(a, b), w));
                    }
                }
                for (sum, contribution) in sums.iter_mut().zip(contributions) {
                    *sum += contribution.reduce() * high;
                }
            };
            sums
        })
        .reduce(zeros, |a, b| std::array::from_fn(|i| a[i] + b[i]));
    sums.to_vec()
}

/// Keep the F128 products separate from their equality dots. Processing
/// five samples per pass keeps all three Karatsuba terms in registers.
#[cfg(target_endian = "little")]
fn tiled_fingerprint<const DEGREE: usize, const ROW_BYTES: usize>(
    prev: &Polys,
    eq: &SplitEqGhash,
    monic: F128,
    coset: &CosetPlan,
    maps: &[[F128; 256]],
) -> Vec<F128> {
    const TILE_ROWS: usize = 32;
    let maps: &[[F128; 256]; DEGREE] = maps.try_into().unwrap();
    let tables: &[[u128; 256]; LANES] = coset.maps.as_ref().try_into().unwrap();
    let (rows, tail) = prev.bytes.as_chunks::<ROW_BYTES>();
    assert!(tail.is_empty());
    assert_eq!(rows.len(), eq.lo.len() * eq.hi.len());
    assert_eq!(ROW_BYTES, 2 * LANES * DEGREE);
    let mut totals = [F128::ZERO; SAMPLES];
    let mut products = [std::mem::MaybeUninit::uninit(); TILE_ROWS];
    for (block, &high) in rows.chunks_exact(eq.lo.len()).zip(&eq.hi) {
        if high.is_zero() {
            continue;
        }
        for (rows, weights) in block.chunks(TILE_ROWS).zip(eq.lo.chunks(TILE_ROWS)) {
            let products = fingerprint_tile(rows, monic, maps, tables, &mut products);
            let a = tile_dot::<0>(products, weights);
            let b = tile_dot::<5>(products, weights);
            let c = tile_dot::<10>(products, weights);
            for (sum, dot) in totals.iter_mut().zip([a, b, c].into_iter().flatten()) {
                *sum += dot * high;
            }
        }
    }
    totals.to_vec()
}

#[cfg(target_endian = "little")]
#[inline(always)]
unsafe fn xor_three(a: uint8x16_t, b: uint8x16_t, c: uint8x16_t) -> uint8x16_t {
    // SAFETY: SHA3 selects EOR3, and the other target uses baseline NEON.
    unsafe {
        #[cfg(target_feature = "sha3")]
        {
            veor3q_u8(a, b, c)
        }
        #[cfg(not(target_feature = "sha3"))]
        {
            veorq_u8(a, veorq_u8(b, c))
        }
    }
}

#[cfg(target_endian = "little")]
#[inline(always)]
unsafe fn word<const DEGREE: usize>(bytes: *const u8) -> u64 {
    // SAFETY: DEGREE is four or eight, and the caller provides one whole tuple.
    unsafe {
        if DEGREE == 4 {
            u64::from(u32::from_le(bytes.cast::<u32>().read_unaligned()))
        } else {
            u64::from_le(bytes.cast::<u64>().read_unaligned())
        }
    }
}

#[cfg(target_endian = "little")]
#[inline(always)]
unsafe fn row_coset<const DEGREE: usize, const ROW_BYTES: usize>(
    row: &[u8; ROW_BYTES],
    tables: &[[u128; 256]; LANES],
    side: usize,
) -> [uint8x16_t; DEGREE] {
    // SAFETY: the row has 16 complete coefficient tuples at either side;
    // every gather index is a byte and loads one initialized vector.
    unsafe {
        let mut totals = [vdupq_n_u8(0); DEGREE];
        for column in 0..LANES / 2 {
            let col0 = 2 * column;
            let col1 = col0 + 1;
            let a = word::<DEGREE>(row.as_ptr().add((side * LANES + col0) * DEGREE));
            let b = word::<DEGREE>(row.as_ptr().add((side * LANES + col1) * DEGREE));
            let ta = tables.get_unchecked(col0).as_ptr();
            let tb = tables.get_unchecked(col1).as_ptr();
            for (degree, out) in totals.iter_mut().enumerate() {
                let lhs = (a >> (8 * degree)) as u8;
                let rhs = (b >> (8 * degree)) as u8;
                *out = xor_three(
                    *out,
                    vld1q_u8(ta.add(lhs as usize).cast()),
                    vld1q_u8(tb.add(rhs as usize).cast()),
                );
            }
        }
        totals
    }
}

#[cfg(target_endian = "little")]
#[inline(always)]
unsafe fn sample_eval<const DEGREE: usize, const LANE: i32>(
    v: &[uint8x16_t; DEGREE],
    maps: &[[F128; 256]; DEGREE],
    monic: uint8x16_t,
) -> uint64x2_t {
    // SAFETY: LANE names a statically checked byte lane. The table contains
    // a valid field image for all values of that byte.
    unsafe {
        let term = |i: usize| {
            let byte = vgetq_lane_u8::<LANE>(*v.get_unchecked(i));
            vld1q_u8(maps.get_unchecked(i).as_ptr().add(byte as usize).cast())
        };
        let a = xor_three(xor_three(monic, term(0), term(1)), term(2), term(3));
        let total = if DEGREE == 8 {
            xor_three(a, xor_three(term(4), term(5), term(6)), term(7))
        } else {
            a
        };
        vreinterpretq_u64_u8(total)
    }
}

#[cfg(target_endian = "little")]
#[inline(never)]
fn fingerprint_tile<'a, const DEGREE: usize, const ROW_BYTES: usize>(
    rows: &[[u8; ROW_BYTES]],
    monic: F128,
    maps: &[[F128; 256]; DEGREE],
    tables: &[[u128; 256]; LANES],
    products: &'a mut [std::mem::MaybeUninit<[uint64x2_t; SAMPLES]>],
) -> &'a [[uint64x2_t; SAMPLES]] {
    assert!(rows.len() <= products.len());
    // SAFETY: the input geometry matches row_coset's two complete rows.
    // Every returned product is initialized by the loop.
    unsafe {
        let monic = vld1q_u8((&monic as *const F128).cast());
        for (row, out) in rows.iter().zip(products.iter_mut()) {
            let a = row_coset::<DEGREE, ROW_BYTES>(row, tables, 0);
            let b = row_coset::<DEGREE, ROW_BYTES>(row, tables, 1);
            macro_rules! samples {
                ($($lane:literal),+) => {[
                    $(crate::packed::projection_kernel::mul_projected(
                        sample_eval::<DEGREE, $lane>(&a, maps, monic),
                        sample_eval::<DEGREE, $lane>(&b, maps, monic),
                    )),+
                ]};
            }
            out.write(samples!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14));
        }
        std::slice::from_raw_parts(products.as_ptr().cast(), rows.len())
    }
}

#[cfg(target_endian = "little")]
#[inline(never)]
fn tile_dot<const START: usize>(products: &[[uint64x2_t; SAMPLES]], weights: &[F128]) -> [F128; 5] {
    use crate::packed::aggregate_kernel::KaratsubaDot;
    let mut dots = [KaratsubaDot::zero(); 5];
    // SAFETY: each row has 15 initialized products and each weight is one
    // whole F128. START names one of the three five-sample groups.
    unsafe {
        for (product, weight) in products.iter().zip(weights) {
            let w = vld1q_u64((weight as *const F128).cast());
            let cross = veorq_u64(w, vextq_u64::<1>(w, w));
            for (dot, &value) in dots.iter_mut().zip(&product[START..][..5]) {
                dot.add(value, w, cross);
            }
        }
    }
    dots.map(KaratsubaDot::reduce)
}

#[inline(always)]
fn add_pair(
    sums: &mut [[uint64x2_t; 2]],
    a: &[u8],
    b: &[u8],
    [a0, a1]: [u64; 2],
    [b0, b1]: [u64; 2],
    lifts: &[u64; 256],
) {
    // SAFETY: AES is enabled for this module and all inputs and accumulators
    // are initialized. A PMULL and a NEON vector hold the same 128 bits.
    unsafe {
        let product =
            |left, right| core::mem::transmute::<u128, uint64x2_t>(vmull_p64(left, right));
        for (sum, (&a, &b)) in sums.iter_mut().zip(a.iter().zip(b)) {
            let a = lifts[usize::from(a)];
            let b = lifts[usize::from(b)];
            sum[0] = veorq_u64(sum[0], veorq_u64(product(a, a0), product(b, b0)));
            sum[1] = veorq_u64(sum[1], veorq_u64(product(a, a1), product(b, b1)));
        }
    }
}

pub(super) fn samples(
    prev: &Polys,
    domain: &Domain,
    eq: &SplitEqGhash,
    powers: &[F128],
    retained: usize,
    plan: &CosetPlan,
) -> Vec<F128> {
    static LIFTS: OnceLock<[u64; 256]> = OnceLock::new();
    debug_assert_eq!(domain.field.base.bits, 8);
    let tower = Coordinates::shared();
    let lifts = LIFTS.get_or_init(|| {
        std::array::from_fn(|i| {
            let [lo, hi] = tower.coordinates(domain.field.embedding[0][i]);
            assert_eq!(hi, 0, "the genuine GF256 embedding is a subfield of K64");
            lo
        })
    });
    let low: Vec<_> = eq
        .lo
        .iter()
        .map(|&weight| tower.coordinates(weight))
        .collect();
    if cfg!(target_endian = "little") {
        match prev.degree {
            1 => return short_samples::<1, 1>(prev, eq, powers, plan, tower, lifts, &low),
            2 => return short_samples::<2, 3>(prev, eq, powers, plan, tower, lifts, &low),
            _ => {}
        }
    }
    let zero = || vec![F256Unreduced::ZERO; retained * LANES];
    let sums = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|(_, high)| !high.is_zero())
        .fold(
            || {
                // SAFETY: the zero vector fills both full accumulator lanes.
                let empty = [unsafe { vdupq_n_u64(0) }; 2];
                (
                    vec![empty; retained * LANES],
                    zero(),
                    [vec![0; retained * LANES], vec![0; retained * LANES]],
                )
            },
            |(mut inner, mut sums, mut rows), (block, &high)| {
                // SAFETY: reset all 128 bits in both PMULL limbs.
                inner.fill([unsafe { vdupq_n_u64(0) }; 2]);
                let first = block * low.len();
                for (i, &[a, b]) in low.as_chunks::<2>().0.iter().enumerate() {
                    k8_convolution::products(prev, first + 2 * i, plan, &mut rows[0]);
                    k8_convolution::products(prev, first + 2 * i + 1, plan, &mut rows[1]);
                    add_pair(&mut inner, &rows[0], &rows[1], a, b, lifts);
                }
                for (sum, coeff) in sums.iter_mut().zip(&inner) {
                    // SAFETY: each unsigned SIMD vector is exactly one u128.
                    let coeff =
                        coeff.map(|lane| unsafe { core::mem::transmute::<uint64x2_t, u128>(lane) });
                    *sum ^= tower.compose(coeff).mul_unreduced(high);
                }
                (inner, sums, rows)
            },
        )
        .map(|(_, sums, _)| sums)
        .reduce(zero, |mut left, right| {
            for (sum, value) in left.iter_mut().zip(right) {
                *sum ^= value;
            }
            left
        });
    let mut samples = vec![powers[2 * prev.degree]; SAMPLES];
    for (stripe, &power) in sums.chunks_exact(LANES).zip(powers) {
        for (sample, &coefficient) in samples.iter_mut().zip(stripe) {
            *sample += coefficient.reduce() * power;
        }
    }
    samples
}

fn short_samples<const DEGREE: usize, const RETAINED: usize>(
    prev: &Polys,
    eq: &SplitEqGhash,
    powers: &[F128],
    plan: &CosetPlan,
    tower: &Coordinates,
    lifts: &[u64; 256],
    low: &[[u64; 2]],
) -> Vec<F128> {
    debug_assert!(low.len().is_multiple_of(2));
    let zero = || [[F256Unreduced::ZERO; SAMPLES]; RETAINED];
    let sums = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|(_, high)| !high.is_zero())
        .fold(zero, |mut sums, (block, &high)| {
            // SAFETY: all coefficient vectors and weight pairs are initialized.
            // Only the fifteen transmitted coset samples enter the sums.
            unsafe {
                let mut inner = [[[vdupq_n_u64(0); 2]; SAMPLES]; RETAINED];
                let first = block * low.len();
                for (i, &[wa, wb]) in low.as_chunks::<2>().0.iter().enumerate() {
                    let a = k8_convolution::short_products::<DEGREE, RETAINED>(
                        prev,
                        first + 2 * i,
                        plan,
                    );
                    let b = k8_convolution::short_products::<DEGREE, RETAINED>(
                        prev,
                        first + 2 * i + 1,
                        plan,
                    );
                    let [high_a, high_b] =
                        [wa, wb].map(|w| core::mem::transmute::<[u64; 2], poly64x2_t>(w));
                    for (stripe, (a, b)) in inner.iter_mut().zip(a.into_iter().zip(b)) {
                        let [a, b] =
                            [a, b].map(|v| core::mem::transmute::<uint8x16_t, [u8; LANES]>(v));
                        for (sum, (&a, &b)) in stripe.iter_mut().zip(a.iter().zip(&b)) {
                            let x = lifts[usize::from(a)];
                            let y = lifts[usize::from(b)];
                            let p0 = vmull_p64(x, wa[0]) ^ vmull_p64(y, wb[0]);
                            let x = vreinterpretq_p64_u64(vdupq_n_u64(x));
                            let y = vreinterpretq_p64_u64(vdupq_n_u64(y));
                            let p1 = vmull_high_p64(x, high_a) ^ vmull_high_p64(y, high_b);
                            sum[0] =
                                veorq_u64(sum[0], core::mem::transmute::<u128, uint64x2_t>(p0));
                            sum[1] =
                                veorq_u64(sum[1], core::mem::transmute::<u128, uint64x2_t>(p1));
                        }
                    }
                }
                for (sum, coefficient) in sums.iter_mut().flatten().zip(inner.into_iter().flatten())
                {
                    let coefficient =
                        coefficient.map(|v| core::mem::transmute::<uint64x2_t, u128>(v));
                    *sum ^= tower.compose(coefficient).mul_unreduced(high);
                }
            }
            sums
        })
        .reduce(zero, |mut a, b| {
            for (sum, value) in a.iter_mut().flatten().zip(b.into_iter().flatten()) {
                *sum ^= value;
            }
            a
        });
    let mut samples = vec![powers[2 * DEGREE]; SAMPLES];
    for (stripe, &power) in sums.iter().zip(powers) {
        for (sample, &coefficient) in samples.iter_mut().zip(stripe) {
            *sample += coefficient.reduce() * power;
        }
    }
    samples
}

/// At 64 low equality weights, the nibble maps fit in 32 KiB and can
/// be reused for each block of the high equality index.
#[cfg(target_endian = "little")]
pub(super) fn mapped_samples(
    prev: &Polys,
    domain: &Domain,
    eq: &SplitEqGhash,
    powers: &[F128],
    plan: &CosetPlan,
) -> Vec<F128> {
    let basis = domain.field.base.basis();
    let weights: Vec<_> = eq
        .lo
        .iter()
        .map(|&w| {
            let images: [F128; 8] = std::array::from_fn(|i| w * basis[i]);
            std::array::from_fn(|part| {
                let mut values = [F128::ZERO; 16];
                for i in 1..16usize {
                    values[i] =
                        values[i & (i - 1)] + images[part * 4 + i.trailing_zeros() as usize];
                }
                values
            })
        })
        .collect();
    match prev.degree {
        1 => mapped_samples_impl::<1, 1>(prev, eq, powers, plan, &weights),
        2 => mapped_samples_impl::<2, 3>(prev, eq, powers, plan, &weights),
        _ => unreachable!(),
    }
}

#[cfg(target_endian = "little")]
fn mapped_samples_impl<const DEGREE: usize, const RETAINED: usize>(
    prev: &Polys,
    eq: &SplitEqGhash,
    powers: &[F128],
    plan: &CosetPlan,
    weights: &[[[F128; 16]; 2]],
) -> Vec<F128> {
    let mut samples = [powers[2 * DEGREE]; SAMPLES];
    let mut products = Vec::with_capacity(weights.len());
    for (block, &high) in eq.hi.iter().enumerate() {
        if high.is_zero() {
            continue;
        }
        let start = block * weights.len();
        products.clear();
        products.extend(
            (start..start + weights.len())
                .map(|i| k8_convolution::short_products::<DEGREE, RETAINED>(prev, i, plan)),
        );
        for (j, &power) in powers[..RETAINED].iter().enumerate() {
            let dot = mapped_dot(&products, weights, j);
            let scale = high * power;
            for (dst, src) in samples.iter_mut().zip(dot) {
                *dst += src * scale;
            }
        }
    }
    samples.to_vec()
}

#[cfg(target_endian = "little")]
#[inline(never)]
fn mapped_dot<const RETAINED: usize>(
    products: &[[uint8x16_t; RETAINED]],
    weights: &[[[F128; 16]; 2]],
    stripe: usize,
) -> [F128; SAMPLES] {
    // SAFETY: both tables contain each 4-bit index. The product vectors
    // hold all 16 lanes, with the last deliberately discarded.
    unsafe {
        let mut totals = [vdupq_n_u8(0); SAMPLES];
        for (row, [lo, hi]) in products.iter().zip(weights) {
            let values = row[stripe];
            let lo = lo.as_ptr();
            let hi = hi.as_ptr();
            macro_rules! accumulate {
                ($($lane:literal),+) => {
                    $(
                        let value = vgetq_lane_u8::<$lane>(values);
                        let a = vld1q_u8(lo.add((value & 15) as usize).cast());
                        let b = vld1q_u8(hi.add((value >> 4) as usize).cast());
                        #[cfg(target_feature = "sha3")]
                        { totals[$lane] = veor3q_u8(totals[$lane], a, b); }
                        #[cfg(not(target_feature = "sha3"))]
                        { totals[$lane] = veorq_u8(totals[$lane], veorq_u8(a, b)); }
                    )+
                };
            }
            accumulate!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14);
        }
        totals.map(|x| core::mem::transmute::<uint8x16_t, F128>(x))
    }
}
