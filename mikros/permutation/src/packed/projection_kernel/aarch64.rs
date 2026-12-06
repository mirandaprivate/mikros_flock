//! NEON table projection with four independent rows in flight.
//!
//! Each table entry is one complete F128 image. Unlike a byte-plane TBL
//! transform, this keeps the source layout and needs no input/output transpose.

use super::{F128, MaybeUninit};
use core::arch::aarch64::{uint8x16_t, veorq_u8, vld1q_u8, vst1q_u8};

#[cfg(all(target_feature = "aes", target_endian = "little"))]
#[inline(always)]
unsafe fn project_monic_word(
    word: &[u8; 8],
    tables: &[[F128; 256]; 8],
    monic: uint8x16_t,
) -> core::arch::aarch64::uint64x2_t {
    use core::arch::aarch64::vreinterpretq_u64_u8;

    // SAFETY: each table entry is one complete initialized F128.
    unsafe {
        let entry = |i: usize| {
            let value = &tables[i][word[i] as usize];
            vld1q_u8((value as *const F128).cast())
        };
        let lo = veorq_u8(veorq_u8(entry(0), entry(1)), veorq_u8(entry(2), entry(3)));
        let hi = veorq_u8(veorq_u8(entry(4), entry(5)), veorq_u8(entry(6), entry(7)));
        vreinterpretq_u64_u8(veorq_u8(monic, veorq_u8(lo, hi)))
    }
}

/// Evaluate a monic parent by multiplying its two eight-byte children in
/// the corresponding column of adjacent rows.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn project_monic_parents<const COLUMNS: usize, const ROW_BYTES: usize>(
    bytes: &[u8],
    tables: &[[F128; 256]],
    monic: F128,
    out: &mut [MaybeUninit<F128>],
) {
    use core::arch::aarch64::vreinterpretq_u8_u64;
    use flock_field::gf2_128::aarch64::mul_q;
    use rayon::prelude::*;

    let tables: &[[F128; 256]; 8] = tables.try_into().unwrap();
    assert_eq!(ROW_BYTES, 16 * COLUMNS);
    let (rows, bytes_tail) = bytes.as_chunks::<ROW_BYTES>();
    let (out, out_tail) = out.as_chunks_mut::<COLUMNS>();
    assert!(bytes_tail.is_empty() && out_tail.is_empty());
    assert_eq!(rows.len(), out.len());
    let project = |rows: &[[u8; ROW_BYTES]], out: &mut [[MaybeUninit<F128>; COLUMNS]]| {
        // SAFETY: NEON/AES are available, and each pair of child rows has
        // exactly COLUMNS corresponding output slots.
        unsafe {
            let monic = vld1q_u8((&monic as *const F128).cast());
            for (row, out) in rows.iter().zip(out) {
                let (a, b) = row.as_chunks::<8>().0.split_at(COLUMNS);
                for (out, (a, b)) in out.iter_mut().zip(a.iter().zip(b)) {
                    let a = project_monic_word(a, tables, monic);
                    let b = project_monic_word(b, tables, monic);
                    vst1q_u8(out.as_mut_ptr().cast(), vreinterpretq_u8_u64(mul_q(a, b)));
                }
            }
        }
    };
    if rayon::current_num_threads() == 1 {
        project(rows, out);
    } else {
        rows.par_chunks(256)
            .zip(out.par_chunks_mut(256))
            .for_each(|(rows, out)| project(rows, out));
    }
}

/// Keep the three-input XORs in the recursive GHASH reduction as single
/// instructions on Apple Silicon with SHA3.
#[cfg(all(
    target_feature = "aes",
    target_feature = "sha3",
    target_endian = "little"
))]
#[inline(always)]
pub(in crate::packed) unsafe fn mul_projected(
    a: core::arch::aarch64::uint64x2_t,
    b: core::arch::aarch64::uint64x2_t,
) -> core::arch::aarch64::uint64x2_t {
    use core::arch::aarch64::*;
    // SAFETY: this module requires PMULL and this helper requires SHA3.
    unsafe {
        let xor3 = |a, b, c| {
            vreinterpretq_u64_u8(veor3q_u8(
                vreinterpretq_u8_u64(a),
                vreinterpretq_u8_u64(b),
                vreinterpretq_u8_u64(c),
            ))
        };
        let low_product = |a, b| {
            core::mem::transmute::<u128, uint64x2_t>(vmull_p64(
                vgetq_lane_u64::<0>(a),
                vgetq_lane_u64::<0>(b),
            ))
        };
        let high_product = |a, b| {
            core::mem::transmute::<u128, uint64x2_t>(vmull_high_p64(
                vreinterpretq_p64_u64(a),
                vreinterpretq_p64_u64(b),
            ))
        };
        let low = low_product(a, b);
        let high = high_product(a, b);
        let middle = low_product(
            veorq_u64(a, vextq_u64::<1>(a, a)),
            veorq_u64(b, vextq_u64::<1>(b, b)),
        );
        let cross = xor3(middle, low, high);

        let modulus = vdupq_n_u64(0x87);
        let zero = vdupq_n_u64(0);
        let cross = xor3(
            cross,
            vextq_u64::<1>(zero, high),
            high_product(high, modulus),
        );
        xor3(
            low,
            vextq_u64::<1>(zero, cross),
            high_product(cross, modulus),
        )
    }
}

#[cfg(all(
    target_feature = "aes",
    not(target_feature = "sha3"),
    target_endian = "little"
))]
pub(in crate::packed) use flock_field::gf2_128::aarch64::mul_q as mul_projected;

/// Evaluate K32 monic parents and form the first dense extension layer from
/// the same registers. The output products retain the exact pair ordering.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn project_k32_monic_with_next(
    bytes: &[u8],
    tables: &[[F128; 256]],
    monic: F128,
    out: &mut [MaybeUninit<F128>],
    next: &mut [MaybeUninit<F128>],
) {
    use core::arch::aarch64::{
        uint8x16x2_t, uint64x2_t, vreinterpretq_u8_u64, vreinterpretq_u64_u8, vst1q_u8_x2,
    };

    let tables: &[[F128; 256]; 8] = tables.try_into().unwrap();
    let (rows, bytes_tail) = bytes.as_chunks::<64>();
    let (out, out_tail) = out.as_chunks_mut::<4>();
    let (next, next_tail) = next.as_chunks_mut::<2>();
    assert!(bytes_tail.is_empty() && out_tail.is_empty() && next_tail.is_empty());
    assert_eq!((rows.len(), out.len()), (next.len(), next.len()));
    // SAFETY: the kernel requires PMULL and NEON. Each row contains two
    // sets of four complete child words, with disjoint output pairs.
    unsafe {
        let monic = vld1q_u8((&monic as *const F128).cast());
        let evaluate = |word: &[u8; 8]| -> uint64x2_t {
            let packed = u64::from_le_bytes(*word);
            let entry = |i: usize| {
                let byte = ((packed >> (8 * i)) as u8) as usize;
                let value = &tables[i][byte];
                vld1q_u8((value as *const F128).cast())
            };
            let lo = veorq_u8(veorq_u8(entry(0), entry(1)), veorq_u8(entry(2), entry(3)));
            let hi = veorq_u8(veorq_u8(entry(4), entry(5)), veorq_u8(entry(6), entry(7)));
            vreinterpretq_u64_u8(veorq_u8(monic, veorq_u8(lo, hi)))
        };
        for ((row, out), next) in rows.iter().zip(out).zip(next) {
            let (left, right) = row.as_chunks::<8>().0.split_at(4);
            let project = |column| mul_projected(evaluate(&left[column]), evaluate(&right[column]));
            let a = project(0);
            let b = project(1);
            let c = project(2);
            let d = project(3);
            let vec = vreinterpretq_u8_u64;
            let dst = out.as_mut_ptr().cast::<u8>();
            vst1q_u8_x2(dst, uint8x16x2_t(vec(a), vec(b)));
            vst1q_u8_x2(dst.add(32), uint8x16x2_t(vec(c), vec(d)));
            vst1q_u8_x2(
                next.as_mut_ptr().cast(),
                uint8x16x2_t(vec(mul_projected(a, b)), vec(mul_projected(c, d))),
            );
        }
    }
}

/// Use the two K32 coefficient maps of each monic quadratic while it is
/// still in registers. The first four tables embed the product coefficients,
/// and the last four embed the linear coefficients multiplied by z.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn project_k32_coefficients_with_next(
    bytes: &[u8],
    tables: &[[F128; 256]],
    monic: F128,
    (modulus, reciprocal): (u32, u32),
    quadratics: &mut [MaybeUninit<F128>],
    out: &mut [MaybeUninit<F128>],
    next: &mut [MaybeUninit<F128>],
) {
    use core::arch::aarch64::{
        uint64x2_t, vdupq_n_u64, veorq_u64, vgetq_lane_u64, vmull_high_p64, vmull_p64,
        vreinterpretq_p64_u64, vreinterpretq_u64_u8, vshrq_n_u64, vzip1q_u64,
    };
    use core::mem::transmute;

    let tables: &[[F128; 256]; 8] = tables.try_into().unwrap();
    // SAFETY: PMULL and NEON are enabled. Table indices are extracted from
    // complete bytes. Both products fit in the low 64-bit lanes.
    unsafe {
        let monic = vld1q_u8((&monic as *const F128).cast());
        let modulus = vdupq_n_u64(u64::from(modulus));
        let reciprocal = vdupq_n_u64(u64::from(reciprocal));
        let multiply_pair = |a: uint64x2_t, b: uint64x2_t| {
            let lo = vmull_p64(vgetq_lane_u64::<0>(a), vgetq_lane_u64::<0>(b));
            let hi = vmull_high_p64(vreinterpretq_p64_u64(a), vreinterpretq_p64_u64(b));
            vzip1q_u64(
                transmute::<u128, uint64x2_t>(lo),
                transmute::<u128, uint64x2_t>(hi),
            )
        };
        let evaluate = |constant: u32, linear: u32| {
            let word = u64::from(constant) | (u64::from(linear) << 32);
            let entry = |i: usize| {
                let key = ((word >> (8 * i)) as u8) as usize;
                vld1q_u8(tables[i].as_ptr().add(key).cast())
            };
            let a = veorq_u8(veorq_u8(entry(0), entry(1)), veorq_u8(entry(2), entry(3)));
            let b = veorq_u8(veorq_u8(entry(4), entry(5)), veorq_u8(entry(6), entry(7)));
            vreinterpretq_u64_u8(veorq_u8(monic, veorq_u8(a, b)))
        };
        project_k32_leaf_groups(bytes, quadratics, out, next, |[a0, a1, b0, b1]| {
            let a = transmute::<[u64; 2], uint64x2_t>([u64::from(a0), u64::from(b0)]);
            let b = transmute::<[u64; 2], uint64x2_t>([u64::from(a1), u64::from(b1)]);
            let product = multiply_pair(a, b);
            let high = vshrq_n_u64::<32>(product);
            let quotient = veorq_u64(high, vshrq_n_u64::<32>(multiply_pair(high, reciprocal)));
            let reduced = veorq_u64(product, multiply_pair(quotient, modulus));
            [
                evaluate(vgetq_lane_u64::<0>(reduced) as u32, a0 ^ a1),
                evaluate(vgetq_lane_u64::<1>(reduced) as u32, b0 ^ b1),
            ]
        });
    }
}

#[cfg(all(target_feature = "aes", target_endian = "little"))]
fn project_k32_leaf_groups(
    bytes: &[u8],
    quadratics: &mut [MaybeUninit<F128>],
    out: &mut [MaybeUninit<F128>],
    next: &mut [MaybeUninit<F128>],
    project_column: impl Fn([u32; 4]) -> [core::arch::aarch64::uint64x2_t; 2],
) {
    use core::arch::aarch64::{
        uint8x16x2_t, uint8x16x4_t, vreinterpretq_u8_u64, vst1q_u8_x2, vst1q_u8_x4,
    };

    let (groups, tail) = bytes.as_chunks::<64>();
    assert!(tail.is_empty());
    assert_eq!(quadratics.len(), groups.len() * 8);
    assert_eq!(out.len(), groups.len() * 4);
    assert_eq!(next.len(), groups.len() * 2);
    let quadratics = quadratics.as_chunks_mut::<8>().0;
    let out = out.as_chunks_mut::<4>().0;
    let next = next.as_chunks_mut::<2>().0;
    // SAFETY: the checked slices guarantee complete source groups and
    // disjoint output slots for each of the three dense layers.
    unsafe {
        let vec = |value| vreinterpretq_u8_u64(value);
        for (((group, quadratics), out), next) in groups.iter().zip(quadratics).zip(out).zip(next) {
            let words: &[[u8; 4]; 16] = group.as_chunks::<4>().0.try_into().unwrap();
            let column = |j| {
                let [a, b] =
                    project_column([j, 4 + j, 8 + j, 12 + j].map(|i| u32::from_le_bytes(words[i])));
                (vec(a), vec(b), mul_projected(a, b))
            };
            let (a0, b0, p0) = column(0);
            let (a1, b1, p1) = column(1);
            let (a2, b2, p2) = column(2);
            let (a3, b3, p3) = column(3);
            let quadratic = quadratics.as_mut_ptr().cast::<u8>();
            vst1q_u8_x4(quadratic, uint8x16x4_t(a0, a1, a2, a3));
            vst1q_u8_x4(quadratic.add(64), uint8x16x4_t(b0, b1, b2, b3));
            vst1q_u8_x4(
                out.as_mut_ptr().cast(),
                uint8x16x4_t(vec(p0), vec(p1), vec(p2), vec(p3)),
            );
            vst1q_u8_x2(
                next.as_mut_ptr().cast(),
                uint8x16x2_t(vec(mul_projected(p0, p1)), vec(mul_projected(p2, p3))),
            );
        }
    }
}

/// Mix the four columns of each already evaluated K32 child row. The packing
/// weights sum to one, so the first column acts as the affine base.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn contract_evaluated_k32_children(
    quadratics: &[F128],
    rho: &[F128],
    even: &mut [MaybeUninit<F128>],
    odd: &mut [MaybeUninit<F128>],
) {
    use crate::packed::aggregate_kernel::KaratsubaDot;
    use core::arch::aarch64::{veorq_u64, vextq_u64, vld1q_u64, vst1q_u64};

    let [r0, r1, r2, r3]: &[F128; 4] = rho.try_into().unwrap();
    debug_assert_eq!(*r0 + *r1 + *r2 + *r3, F128::ONE);
    let (pairs, tail) = quadratics.as_chunks::<8>();
    assert!(tail.is_empty());
    assert_eq!(pairs.len(), even.len());
    assert_eq!(pairs.len(), odd.len());
    // SAFETY: each row is complete and each store initializes one output slot.
    unsafe {
        let load = |value: &F128| vld1q_u64((value as *const F128).cast());
        let weights = [r1, r2, r3].map(|r| {
            let w = load(r);
            (w, veorq_u64(w, vextq_u64::<1>(w, w)))
        });
        let mix = |row: &[F128; 4]| {
            let [a, b, c, d] = row.each_ref().map(load);
            let mut dot = KaratsubaDot::zero();
            for (column, (w, cross)) in [b, c, d].into_iter().zip(weights) {
                dot.add(veorq_u64(a, column), w, cross);
            }
            veorq_u64(a, load(&dot.reduce()))
        };
        for ((pair, even), odd) in pairs.iter().zip(even).zip(odd) {
            let [a, b] = pair.as_chunks::<4>().0 else {
                unreachable!();
            };
            vst1q_u64(even.as_mut_ptr().cast(), mix(a));
            vst1q_u64(odd.as_mut_ptr().cast(), mix(b));
        }
    }
}

#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn contract_evaluated_k16_children(
    quartics: &[F128],
    rho: &[F128],
    even: &mut [MaybeUninit<F128>],
    odd: &mut [MaybeUninit<F128>],
) {
    use crate::packed::aggregate_kernel::KaratsubaDot;
    use core::arch::aarch64::{uint64x2_t, veorq_u64, vextq_u64, vld1q_u64, vst1q_u64};

    let rho: &[F128; 8] = rho.try_into().unwrap();
    debug_assert_eq!(rho.iter().copied().fold(F128::ZERO, |a, b| a + b), F128::ONE);
    let (pairs, tail) = quartics.as_chunks::<16>();
    assert!(tail.is_empty());
    assert_eq!((even.len(), odd.len()), (pairs.len(), pairs.len()));
    // SAFETY: each field value and weight is fully initialized, and every
    // store writes one disjoint output element.
    unsafe {
        let load = |value: &F128| vld1q_u64((value as *const F128).cast());
        let weights: [(uint64x2_t, uint64x2_t); 7] = std::array::from_fn(|i| {
            let r = &rho[i + 1];
            let w = load(r);
            (w, veorq_u64(w, vextq_u64::<1>(w, w)))
        });
        let mix = |row: &[F128; 8]| {
            let base = load(&row[0]);
            let mut dot = KaratsubaDot::zero();
            for (column, (w, cross)) in row[1..].iter().zip(weights) {
                dot.add(veorq_u64(base, load(column)), w, cross);
            }
            veorq_u64(base, dot.reduce_lanes())
        };
        for ((pair, even), odd) in pairs.iter().zip(even).zip(odd) {
            let [a, b] = pair.as_chunks::<8>().0 else {
                unreachable!();
            };
            vst1q_u64(even.as_mut_ptr().cast(), mix(a));
            vst1q_u64(odd.as_mut_ptr().cast(), mix(b));
        }
    }
}

#[cfg(all(test, target_feature = "aes", target_endian = "little"))]
mod k32_leaf_projection_tests {
    use super::*;

    #[test]
    fn projected_leaf_tree_and_contraction_match_scalar() {
        let degree = 32;
        let field = crate::field::FastField::for_width(degree).unwrap();
        let tables = crate::field::linear_tables(field.base.basis());
        let bytes: Vec<_> = (0..64 * 32u64)
            .map(|i| {
                let v = i.wrapping_mul(0xd6e8_feb8_6659_fd93);
                (v ^ (v >> 33)) as u8
            })
            .collect();
        let embed = |value: &[u8; 4]| field.embed(u32::from_le_bytes(*value).into());
        let groups = bytes.as_chunks::<64>().0;
        for z in [F128::ZERO, F128::ONE, F128::new(0x1dab_c644, 0x207e_eb45)] {
            let [r1, r2, r3] = [F128::new(8, 11), F128::new(19, 23), F128::new(41, 71)];
            let rho = [F128::ONE + r1 + r2 + r3, r1, r2, r3];
            let basis = field.base.basis();
            let maps: Vec<_> = basis
                .iter()
                .copied()
                .chain(basis.iter().map(|&x| z * x))
                .collect();
            let maps = crate::field::linear_tables(&maps);
            let [mut quadratics, mut out, mut next] =
                [8, 4, 2].map(|width| vec![MaybeUninit::uninit(); width * groups.len()]);
            project_k32_coefficients_with_next(
                &bytes,
                &maps,
                z.square(),
                field.reduction_constants32(),
                &mut quadratics,
                &mut out,
                &mut next,
            );
            // SAFETY: the tree kernel initializes every element of all three vectors.
            let [quadratics, out, next] =
                unsafe { [quadratics, out, next].map(|v| crate::kernels::initialized_f128(v)) };
            let mut even = vec![MaybeUninit::uninit(); groups.len()];
            let mut odd = vec![MaybeUninit::uninit(); groups.len()];
            contract_evaluated_k32_children(&quadratics, &rho, &mut even, &mut odd);
            // SAFETY: the contraction initializes both complete output vectors.
            let [even, odd] = unsafe { [even, odd].map(|v| crate::kernels::initialized_f128(v)) };
            for (i, group) in groups.iter().enumerate() {
                let words = group.as_chunks::<4>().0;
                let polynomial = |row: usize, col: usize| embed(&words[4 * row + col]) + z;
                let a: [F128; 4] =
                    std::array::from_fn(|col| polynomial(0, col) * polynomial(1, col));
                let b: [F128; 4] =
                    std::array::from_fn(|col| polynomial(2, col) * polynomial(3, col));
                let p: [F128; 4] = std::array::from_fn(|col| a[col] * b[col]);
                assert_eq!(&quadratics[8 * i..8 * i + 4], &a);
                assert_eq!(&quadratics[8 * i + 4..8 * i + 8], &b);
                assert_eq!(&out[4 * i..4 * i + 4], &p);
                assert_eq!(&next[2 * i..2 * i + 2], &[p[0] * p[1], p[2] * p[3]]);
                let mix = |row: [F128; 4]| {
                    row.into_iter()
                        .zip(rho)
                        .fold(F128::ZERO, |sum, (x, w)| sum + x * w)
                };
                assert_eq!(even[i], mix(a));
                assert_eq!(odd[i], mix(b));
            }
        }
    }
}

/// Retain the quartic evaluations and build the two lowest extension
/// layers while the inputs are still in registers.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn project_k16_quartics_with_parents(
    bytes: &[u8],
    tables: &[[F128; 256]],
    monic: F128,
    quartics: &mut [MaybeUninit<F128>],
    octics: &mut [MaybeUninit<F128>],
    next: &mut [MaybeUninit<F128>],
) {
    use core::arch::aarch64::{
        uint8x16x2_t, uint8x16x4_t, vreinterpretq_u8_u64, vreinterpretq_u64_u8, vst1q_u8_x2,
        vst1q_u8_x4,
    };

    let tables: &[[F128; 256]; 8] = tables.try_into().unwrap();
    let (rows, tail) = bytes.as_chunks::<128>();
    assert!(tail.is_empty());
    assert_eq!(quartics.len(), rows.len() * 16);
    assert_eq!(octics.len(), rows.len() * 8);
    assert_eq!(next.len(), rows.len() * 4);

    // SAFETY: the size checks guarantee complete input rows, valid table
    // indices, and disjoint output slots.
    unsafe {
        let monic = vld1q_u8((&monic as *const F128).cast());
        let xor3 = |a, b, c| {
            #[cfg(target_feature = "sha3")]
            {
                core::arch::aarch64::veor3q_u8(a, b, c)
            }
            #[cfg(not(target_feature = "sha3"))]
            {
                veorq_u8(veorq_u8(a, b), c)
            }
        };
        let evaluate = |word: &[u8; 8]| {
            let word = u64::from_le_bytes(*word);
            let entry = |i| {
                let index = ((word >> (8 * i)) as u8) as usize;
                let table: &[F128; 256] = &tables[i];
                vld1q_u8(table.as_ptr().add(index).cast())
            };
            let a = xor3(monic, entry(0), entry(1));
            let b = xor3(entry(2), entry(3), entry(4));
            let c = xor3(entry(5), entry(6), entry(7));
            vreinterpretq_u64_u8(xor3(a, b, c))
        };
        let vec = |x| vreinterpretq_u8_u64(x);
        for (((row, quartics), octics), next) in rows
            .iter()
            .zip(quartics.as_chunks_mut::<16>().0)
            .zip(octics.as_chunks_mut::<8>().0)
            .zip(next.as_chunks_mut::<4>().0)
        {
            let words = row.as_chunks::<8>().0;
            let quartics = quartics.as_mut_ptr().cast::<u8>();
            let octics = octics.as_mut_ptr().cast::<u8>();
            let next = next.as_mut_ptr().cast::<u8>();
            for first in [0, 4] {
                let eval = |start: usize| {
                    let a = evaluate(&words[start]);
                    let b = evaluate(&words[start + 1]);
                    let c = evaluate(&words[start + 2]);
                    let d = evaluate(&words[start + 3]);
                    vst1q_u8_x4(
                        quartics.add(start * 16),
                        uint8x16x4_t(vec(a), vec(b), vec(c), vec(d)),
                    );
                    [a, b, c, d]
                };
                let [a0, a1, a2, a3] = eval(first);
                let [b0, b1, b2, b3] = eval(first + 8);
                let [a, b, c, d] = [
                    mul_projected(a0, b0),
                    mul_projected(a1, b1),
                    mul_projected(a2, b2),
                    mul_projected(a3, b3),
                ];
                vst1q_u8_x4(
                    octics.add(first * 16),
                    uint8x16x4_t(vec(a), vec(b), vec(c), vec(d)),
                );
                vst1q_u8_x2(
                    next.add(first * 8),
                    uint8x16x2_t(vec(mul_projected(a, b)), vec(mul_projected(c, d))),
                );
            }
        }
    }
}

#[cfg(all(test, target_feature = "aes", target_endian = "little"))]
#[test]
fn k16_cached_extension_and_projection_match_scalar() {
    let basis: Vec<_> = (1..=64u64)
        .map(|i| F128::new(i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i.rotate_left(46)))
        .collect();
    let tables = crate::field::linear_tables(&basis);
    let bytes: Vec<_> = (0..128 * 17u64)
        .map(|i| {
            let x = i.wrapping_mul(0xe913_fded_10ad_80e5);
            (x ^ (x >> 57)) as u8
        })
        .collect();
    let monic = F128::new(0x814a_5b23, 0x749d_ec01);
    let expected: Vec<_> = bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|word| {
            word.iter()
                .enumerate()
                .fold(monic, |y, (i, &b)| y + tables[i][usize::from(b)])
        })
        .collect();
    let mut quartics = vec![MaybeUninit::uninit(); expected.len()];
    let mut octics = vec![MaybeUninit::uninit(); expected.len() / 2];
    let mut next = vec![MaybeUninit::uninit(); expected.len() / 4];
    project_k16_quartics_with_parents(
        &bytes,
        &tables,
        monic,
        &mut quartics,
        &mut octics,
        &mut next,
    );
    // SAFETY: the native kernel writes every output slot.
    let [quartics, octics, next] =
        unsafe { [quartics, octics, next].map(|x| crate::kernels::initialized_f128(x)) };
    assert_eq!(quartics, expected);
    for (row, values) in quartics
        .as_chunks::<16>()
        .0
        .iter()
        .zip(octics.as_chunks::<8>().0)
    {
        assert_eq!(*values, std::array::from_fn(|j| row[j] * row[j + 8]));
    }
    assert!(
        next.iter()
            .zip(octics.as_chunks::<2>().0)
            .all(|(&v, &[a, b])| v == a * b)
    );

    let mut rho: [F128; 8] = std::array::from_fn(|i| basis[i + 21]);
    rho[0] = rho[1..].iter().copied().fold(F128::ONE, |s, t| s + t);
    let mut even = vec![MaybeUninit::uninit(); expected.len() / 16];
    let mut odd = vec![MaybeUninit::uninit(); expected.len() / 16];
    contract_evaluated_k16_children(&quartics, &rho, &mut even, &mut odd);
    // SAFETY: the contraction writes both complete parity slices.
    let [even, odd] = unsafe { [even, odd].map(|x| crate::kernels::initialized_f128(x)) };
    for (row, (even, odd)) in quartics
        .as_chunks::<16>()
        .0
        .iter()
        .zip(even.into_iter().zip(odd))
    {
        let [a, b] = row.as_chunks::<8>().0 else {
            unreachable!()
        };
        let dot = |row: &[F128; 8]| {
            row.iter()
                .zip(rho)
                .fold(F128::ZERO, |sum, (value, weight)| sum + *value * weight)
        };
        assert_eq!([even, odd], [dot(a), dot(b)]);
    }
}

/// Continue the single-worker packed tree with register-resident GHASH.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn multiply_extension_pairs(
    previous: &[F128],
    output: &mut [MaybeUninit<F128>],
) {
    use core::arch::aarch64::{vld1q_u64, vst1q_u64};

    assert_eq!(previous.len(), 2 * output.len());
    // SAFETY: each load reads two initialized limbs. Every output represents
    // exactly one consecutive pair from the previous layer.
    unsafe {
        let load = |x: &F128| vld1q_u64((x as *const F128).cast());
        for ([a, b], dst) in previous.as_chunks::<2>().0.iter().zip(output) {
            vst1q_u64(dst.as_mut_ptr().cast(), mul_projected(load(a), load(b)));
        }
    }
}

/// Evaluate degree-two monic parents as (z + a)(z + b). When requested,
/// retain the shifted embeddings for packed column projection and emit the
/// next extension-tree layer while these first products are in registers.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn project_shifted_k64_parents(
    bytes: &[u8],
    tables: &[[F128; 256]],
    z: F128,
    out: &mut [MaybeUninit<F128>],
    cached: Option<([&mut [MaybeUninit<F128>]; 2], &mut [MaybeUninit<F128>])>,
) {
    use rayon::prelude::*;

    let tables: &[[F128; 256]; 8] = tables.try_into().unwrap();
    assert_eq!(bytes.len(), 16 * out.len());
    assert!(out.len().is_multiple_of(2));
    let rows = bytes.as_chunks::<32>().0;
    if let Some(([a, b], next)) = cached {
        assert_eq!(a.len(), out.len());
        assert_eq!(b.len(), out.len());
        assert_eq!(next.len(), rows.len());
        project_cached_k64_parents(rows, tables, z, out.as_chunks_mut::<2>().0, a, b, next);
    } else {
        let out = out.as_chunks_mut::<2>().0;
        let project = |rows: &[[u8; 32]], out: &mut [[MaybeUninit<F128>; 2]]| {
            project_k64_tree_loop(rows, tables, z, out);
        };
        if rayon::current_num_threads() == 1 {
            project(rows, out);
        } else {
            rows.par_chunks(1024)
                .zip(out.par_chunks_mut(1024))
                .for_each(|(rows, out)| project(rows, out));
        }
    }
}

#[cfg(all(target_feature = "aes", target_endian = "little"))]
fn project_cached_k64_parents(
    rows: &[[u8; 32]],
    tables: &[[F128; 256]; 8],
    z: F128,
    out: &mut [[MaybeUninit<F128>; 2]],
    a: &mut [MaybeUninit<F128>],
    b: &mut [MaybeUninit<F128>],
    next: &mut [MaybeUninit<F128>],
) {
    use core::arch::aarch64::{uint64x2_t, veorq_u64, vld1q_u64, vst1q_u64};
    use std::sync::OnceLock;

    // Six 9-bit groups and one 10-bit group fit in 64 KiB and need
    // seven vector reads per embedding. The shifts are fixed at compile time.
    const PARTS: usize = 7;
    static BANKS: OnceLock<[Box<[F128]>; PARTS]> = OnceLock::new();
    let begin = |i: usize| i * 9;
    let len = |i: usize| 1usize << if i == PARTS - 1 { 10 } else { 9 };
    let maps = BANKS.get_or_init(|| {
        std::array::from_fn(|i| {
            let mut map = vec![F128::ZERO; len(i)];
            for j in 1..map.len() {
                let bit = j.trailing_zeros() as usize + begin(i);
                map[j] = map[j & (j - 1)] + tables[bit / 8][1 << (bit % 8)];
            }
            map.into_boxed_slice()
        })
    });
    // SAFETY: parts partition one complete input word, and each masked
    // index fits its lane-specific table. Every output slot is disjoint.
    unsafe {
        let shift = vld1q_u64((&z as *const F128).cast());
        let embed = |word: &[u8; 8]| {
            let word = u64::from_le_bytes(*word);
            let groups: [uint64x2_t; PARTS] = std::array::from_fn(|i| {
                let index = (word >> begin(i)) as usize & (len(i) - 1);
                vld1q_u64(maps.get_unchecked(i).as_ptr().add(index).cast())
            });
            groups.into_iter().fold(shift, |a, b| veorq_u64(a, b))
        };
        for (i, (row, out)) in rows.iter().zip(out).enumerate() {
            let chunks = row.as_chunks::<8>().0;
            let av0 = embed(&chunks[0]);
            let av1 = embed(&chunks[1]);
            let bv0 = embed(&chunks[2]);
            let bv1 = embed(&chunks[3]);
            let p0 = mul_projected(av0, bv0);
            let p1 = mul_projected(av1, bv1);
            vst1q_u64(out[0].as_mut_ptr().cast(), p0);
            vst1q_u64(out[1].as_mut_ptr().cast(), p1);
            vst1q_u64(next.as_mut_ptr().add(i).cast(), mul_projected(p0, p1));
            vst1q_u64(a.as_mut_ptr().add(2 * i).cast(), av0);
            vst1q_u64(a.as_mut_ptr().add(2 * i + 1).cast(), av1);
            vst1q_u64(b.as_mut_ptr().add(2 * i).cast(), bv0);
            vst1q_u64(b.as_mut_ptr().add(2 * i + 1).cast(), bv1);
        }
    }
}

#[cfg(all(target_feature = "aes", target_endian = "little"))]
fn project_k64_tree_loop(
    bytes: &[[u8; 32]],
    tables: &[[F128; 256]; 8],
    z: F128,
    out: &mut [[MaybeUninit<F128>; 2]],
) {
    use core::arch::aarch64::vreinterpretq_u8_u64;
    use flock_field::gf2_128::aarch64::mul_q;

    // SAFETY: the checked row geometry reserves two output slots for every input row.
    unsafe {
        let shift = vld1q_u8((&z as *const F128).cast());
        let embed = |word: &[u8; 8]| project_monic_word(word, tables, shift);
        for (row, out) in bytes.iter().zip(out) {
            let chunks = row.as_chunks::<8>().0;
            let av0 = embed(&chunks[0]);
            let av1 = embed(&chunks[1]);
            let bv0 = embed(&chunks[2]);
            let bv1 = embed(&chunks[3]);
            let p0 = mul_q(av0, bv0);
            let p1 = mul_q(av1, bv1);
            vst1q_u8(out[0].as_mut_ptr().cast(), vreinterpretq_u8_u64(p0));
            vst1q_u8(out[1].as_mut_ptr().cast(), vreinterpretq_u8_u64(p1));
        }
    }
}

/// Compress each alternating row in its own buffer. Since the affine weights
/// sum to one, the fingerprint shift remains part of the result.
#[cfg(all(target_feature = "aes", target_endian = "little"))]
pub(in crate::packed) fn project_cached_k64_children(
    leaves: [Vec<F128>; 2],
    weight: F128,
) -> [Vec<F128>; 2] {
    use core::arch::aarch64::{veorq_u64, vld1q_u64, vst1q_u64};
    use flock_field::gf2_128::aarch64::mul_q;

    leaves.map(|mut leaves| {
        assert!(leaves.len().is_multiple_of(2));
        let rows = leaves.len() / 2;
        // SAFETY: both input indices fit the same allocation. Both fields
        // are read before writing the output, strictly behind later inputs.
        unsafe {
            let weight = vld1q_u64((&weight as *const F128).cast());
            let p = leaves.as_mut_ptr();
            for i in 0..rows {
                let a = vld1q_u64(p.add(i * 2).cast());
                let b = vld1q_u64(p.add(i * 2 + 1).cast());
                vst1q_u64(
                    p.add(i).cast(),
                    veorq_u64(a, mul_q(weight, veorq_u64(a, b))),
                );
            }
        }
        leaves.truncate(rows);
        leaves
    })
}

pub(super) enum Map {
    Bytes(Projection<false>),
    Nibbles(Projection<true>),
}

impl Map {
    pub(super) fn new(basis: &[F128]) -> Self {
        // M3 microbenchmarks favor one full-F128 gather per input byte for
        // 16/32-byte rows. Wider maps benefit from an eightfold smaller table.
        if basis.len() <= 32 * 8 {
            Self::Bytes(Projection::new(basis))
        } else {
            Self::Nibbles(Projection::new(basis))
        }
    }

    /// # Safety
    /// Same NEON, shape, initialization and aliasing requirements as Projection::chunk.
    pub(super) unsafe fn chunk<const DENSE: bool>(
        &self,
        bytes: &[u8],
        input_bytes: usize,
        constant: F128,
        a: &mut [MaybeUninit<F128>],
        b: &mut [MaybeUninit<F128>],
    ) {
        // SAFETY: both variants receive the caller's identical checked shape.
        unsafe {
            match self {
                Self::Bytes(map) => map.chunk::<DENSE>(bytes, input_bytes, constant, a, b),
                Self::Nibbles(map) => map.chunk::<DENSE>(bytes, input_bytes, constant, a, b),
            }
        }
    }
}

pub(super) struct Projection<const NIBBLES: bool> {
    values: Vec<F128>,
}

impl<const NIBBLES: bool> Projection<NIBBLES> {
    pub(super) fn new(basis: &[F128]) -> Self {
        assert!(basis.len().is_multiple_of(8));
        let width = if NIBBLES { 32 } else { 256 };
        let mut values = vec![F128::ZERO; basis.len() / 8 * width];
        for (images, table) in basis.chunks_exact(8).zip(values.chunks_exact_mut(width)) {
            if NIBBLES {
                for half in 0..2 {
                    for index in 1usize..16 {
                        table[half * 16 + index] = table[half * 16 + (index & (index - 1))]
                            + images[half * 4 + index.trailing_zeros() as usize];
                    }
                }
            } else {
                for index in 1usize..256 {
                    table[index] =
                        table[index & (index - 1)] + images[index.trailing_zeros() as usize];
                }
            }
        }
        Self { values }
    }

    /// Initialize all physical rows, either densely or split into even/odd rows.
    ///
    /// # Safety
    /// NEON is required. The input contains exactly `rows * input_bytes` bytes;
    /// the map contains `input_bytes` byte maps. DENSE requires `rows` writable
    /// destinations in a, and never uses b. Otherwise rows is even and both
    /// destinations have rows/2 writable elements. Inputs and outputs do not alias.
    #[inline]
    pub(super) unsafe fn chunk<const DENSE: bool>(
        &self,
        bytes: &[u8],
        input_bytes: usize,
        constant: F128,
        a: &mut [MaybeUninit<F128>],
        b: &mut [MaybeUninit<F128>],
    ) {
        let rows = if DENSE { a.len() } else { a.len() * 2 };
        debug_assert_eq!(bytes.len(), rows * input_bytes);
        debug_assert_eq!(
            self.values.len(),
            input_bytes * if NIBBLES { 32 } else { 256 }
        );
        debug_assert!(DENSE || a.len() == b.len());
        // SAFETY: caller supplies full disjoint input/output slices and NEON.
        unsafe {
            let constant = vld1q_u8((&constant as *const F128).cast());
            let table = self.values.as_ptr();
            // Keep wide nibble maps within the data cache. Subsequent column
            // blocks read only outputs initialized by the first block.
            let block_bytes = if NIBBLES && input_bytes > 256 {
                128
            } else {
                input_bytes
            };
            for first in (0..input_bytes).step_by(block_bytes) {
                let end = (first + block_bytes).min(input_bytes);
                let mut row = 0;
                while row + 4 <= rows {
                    let mut sums = if first == 0 {
                        [constant; 4]
                    } else {
                        std::array::from_fn(|lane| load::<DENSE>(row + lane, a, b))
                    };
                    for byte in first..end {
                        let base = table.add(byte * if NIBBLES { 32 } else { 256 });
                        for lane in 0..4 {
                            let value =
                                *bytes.get_unchecked((row + lane) * input_bytes + byte) as usize;
                            if NIBBLES {
                                sums[lane] =
                                    veorq_u8(sums[lane], vld1q_u8(base.add(value & 15).cast()));
                                sums[lane] = veorq_u8(
                                    sums[lane],
                                    vld1q_u8(base.add(16 + (value >> 4)).cast()),
                                );
                            } else {
                                sums[lane] = veorq_u8(sums[lane], vld1q_u8(base.add(value).cast()));
                            }
                        }
                    }
                    for (lane, value) in sums.into_iter().enumerate() {
                        store::<DENSE>(row + lane, value, a, b);
                    }
                    row += 4;
                }
                // No padding or overread: dense callers may supply any row count.
                while row < rows {
                    let mut sum = if first == 0 {
                        constant
                    } else {
                        load::<DENSE>(row, a, b)
                    };
                    for byte in first..end {
                        let base = table.add(byte * if NIBBLES { 32 } else { 256 });
                        let value = *bytes.get_unchecked(row * input_bytes + byte) as usize;
                        if NIBBLES {
                            sum = veorq_u8(sum, vld1q_u8(base.add(value & 15).cast()));
                            sum = veorq_u8(sum, vld1q_u8(base.add(16 + (value >> 4)).cast()));
                        } else {
                            sum = veorq_u8(sum, vld1q_u8(base.add(value).cast()));
                        }
                    }
                    store::<DENSE>(row, sum, a, b);
                    row += 1;
                }
            }
        }
    }
}

#[inline(always)]
unsafe fn store<const DENSE: bool>(
    row: usize,
    value: uint8x16_t,
    a: &mut [MaybeUninit<F128>],
    b: &mut [MaybeUninit<F128>],
) {
    // SAFETY: chunk's contract gives one writable destination for each row.
    // vst1 initializes all 16 bytes of the F128 without reading its old value.
    unsafe {
        let destination = if DENSE {
            a.as_mut_ptr().add(row)
        } else if row & 1 == 0 {
            a.as_mut_ptr().add(row / 2)
        } else {
            b.as_mut_ptr().add(row / 2)
        };
        vst1q_u8(destination.cast(), value);
    }
}

#[inline(always)]
unsafe fn load<const DENSE: bool>(
    row: usize,
    a: &[MaybeUninit<F128>],
    b: &[MaybeUninit<F128>],
) -> uint8x16_t {
    // SAFETY: called only after the first column block initialized every row.
    unsafe {
        let source = if DENSE {
            a.as_ptr().add(row)
        } else if row & 1 == 0 {
            a.as_ptr().add(row / 2)
        } else {
            b.as_ptr().add(row / 2)
        };
        vld1q_u8(source.cast())
    }
}
