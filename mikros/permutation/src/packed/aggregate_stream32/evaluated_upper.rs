//! K32 upper quotient from already evaluated degree-two children.

use crate::packed::{aggregate_kernel::KaratsubaDot, projection_kernel::mul_projected};
use core::arch::aarch64::{uint64x2_t, veorq_u64, vextq_u64, vld1q_u64};
use flock_core::zerocheck::univariate_skip::SplitEqGhash;
use flock_field::F128;

/// Aggregate the three high coefficients of the product of two cubic
/// interpolants. Each row packs four evaluated children per factor, with
/// the left factor first. The common monic fingerprint term cancels.
pub(in crate::packed) fn degree_two_evaluated_upper(
    values: &[F128],
    eq: &SplitEqGhash,
    x: F128,
) -> [F128; 3] {
    let (rows, tail) = values.as_chunks::<8>();
    assert!(tail.is_empty());
    let chunk = eq.lo.len();
    assert_eq!(rows.len(), chunk * eq.hi.len());
    let mut totals = [F128::ZERO; 6];
    for (block, &high) in rows.chunks_exact(chunk).zip(&eq.hi) {
        if high.is_zero() {
            continue;
        }
        let dots = weighted_forms(block, &eq.lo);
        for (total, value) in totals.iter_mut().zip(dots) {
            *total += value * high;
        }
    }
    let [ss, dd, ee, sd, se, de] = totals;
    let cross_sd = sd + ss + dd;
    let cross_se = se + ss + ee;
    let cross_de = de + dd + ee;
    let p4 = cross_sd + dd + x * (cross_de + x * (cross_se + ee));
    let p5 = cross_sd + x * cross_se;
    [p4, p5, ss]
}

#[inline(always)]
unsafe fn forms(values: &[F128; 4]) -> [uint64x2_t; 3] {
    // SAFETY: each element contains two initialized limbs.
    unsafe {
        let [a, b, c, d] = values
            .each_ref()
            .map(|value| vld1q_u64((value as *const F128).cast()));
        let d_prime = veorq_u64(b, d);
        let e = veorq_u64(c, d);
        let s = veorq_u64(veorq_u64(a, c), d_prime);
        [s, d_prime, e]
    }
}

fn weighted_forms(rows: &[[F128; 8]], weights: &[F128]) -> [F128; 6] {
    let mut dots = [KaratsubaDot::zero(); 6];
    // SAFETY: the module requires PMULL. Every row consists of two full
    // sets of four factors and every weight has two initialized limbs.
    unsafe {
        for (row, weight) in rows.iter().zip(weights) {
            let [left, right] = row.as_chunks::<4>().0 else {
                unreachable!()
            };
            let w = vld1q_u64((weight as *const F128).cast());
            // Scale only the left forms by the common equality weight.
            // Their sums then give the weighted arguments of the six dots.
            let [sl, dl, el] = forms(left).map(|value| mul_projected(value, w));
            let [sr, dr, er] = forms(right);
            let rhs_cross = |v| veorq_u64(v, vextq_u64::<1>(v, v));
            let [sx, dx, ex] = [sr, dr, er].map(rhs_cross);
            dots[0].add(sl, sr, sx);
            dots[1].add(dl, dr, dx);
            dots[2].add(el, er, ex);
            dots[3].add(veorq_u64(sl, dl), veorq_u64(sr, dr), veorq_u64(sx, dx));
            dots[4].add(veorq_u64(sl, el), veorq_u64(sr, er), veorq_u64(sx, ex));
            dots[5].add(veorq_u64(dl, el), veorq_u64(dr, er), veorq_u64(dx, ex));
        }
    }
    dots.map(KaratsubaDot::reduce)
}

/// Dot the first three already evaluated parent columns for each row parity.
/// Each consecutive pair contains the four even and four odd values.
pub(in crate::packed) fn projected_leaf_columns_by_parity(
    evaluated: &[F128],
    weights: &[F128],
) -> [[F128; 3]; 2] {
    let (pairs, tail) = evaluated.as_chunks::<8>();
    assert!(tail.is_empty());
    assert_eq!(pairs.len(), weights.len());
    let mut dots = [[KaratsubaDot::zero(); 3]; 2];
    // SAFETY: each vector loads a full initialized F128 and the module is
    // used only with NEON and PMULL.
    unsafe {
        let load = |value: &F128| vld1q_u64((value as *const F128).cast());
        for (pair, weight) in pairs.iter().zip(weights) {
            let w = load(weight);
            let cross = veorq_u64(w, vextq_u64::<1>(w, w));
            for (values, parity) in pair.as_chunks::<4>().0.iter().zip(&mut dots) {
                for (value, dot) in values.iter().zip(parity) {
                    dot.add(load(value), w, cross);
                }
            }
        }
    }
    dots.map(|parity| parity.map(KaratsubaDot::reduce))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn direct(values: &[F128], eq: &SplitEqGhash, x: F128) -> [F128; 3] {
        let mut sums = [F128::ZERO; 3];
        for (row, values) in values.as_chunks::<8>().0.iter().enumerate() {
            let [a, b, c, d, e, f, g, h] = *values;
            let forms = |[a, b, c, d]: [F128; 4]| {
                let s = a + b + c + d;
                let t = b + d + x * (c + d);
                let u = b + d + x.square() * (c + d);
                [s, t, u]
            };
            let [sa, ta, ua] = forms([a, b, c, d]);
            let [sb, tb, ub] = forms([e, f, g, h]);
            let weight = eq.lo[row % eq.lo.len()] * eq.hi[row / eq.lo.len()];
            let terms = [sa * ub + ua * sb + ta * tb, sa * tb + ta * sb, sa * sb];
            for (sum, term) in sums.iter_mut().zip(terms) {
                *sum += term * weight;
            }
        }
        sums
    }

    #[test]
    fn evaluated_upper_matches_direct_high_terms() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut sample = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            F128::new(state, state.wrapping_mul(0xd6e8_feb8_6659_fd93))
        };
        for dimension in 0..10 {
            let mut point: Vec<_> = (0..dimension).map(|_| sample()).collect();
            if dimension >= 2 {
                point[0] = F128::ZERO;
                point[dimension - 1] = F128::ONE;
            }
            let rows: Vec<_> = (0..8 * (1 << dimension)).map(|_| sample()).collect();
            for hi_bits in [0, dimension / 2, dimension] {
                let eq = SplitEqGhash::with_n_hi(&point, hi_bits);
                for x in [F128::ZERO, F128::ONE, sample()] {
                    assert_eq!(
                        degree_two_evaluated_upper(&rows, &eq, x),
                        direct(&rows, &eq, x),
                    );
                }
            }
        }
    }

    #[test]
    fn projected_leaf_columns_match_independent_parity_dots() {
        for row_pairs in [0, 1, 9, 64, 129] {
            let evaluated: Vec<_> = (0..8 * row_pairs)
                .map(|i| {
                    let a = (i as u64).wrapping_mul(0xd6e8_feb8_6659_fd93);
                    F128::new(a, a.rotate_right(29))
                })
                .collect();
            let weights: Vec<_> = (0..row_pairs)
                .map(|i| {
                    let a = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    F128::new(a.rotate_left(18), a)
                })
                .collect();
            let reference = std::array::from_fn(|parity| {
                std::array::from_fn(|column| {
                    weights.iter().enumerate().fold(F128::ZERO, |sum, (j, w)| {
                        sum + *w * evaluated[8 * j + 4 * parity + column]
                    })
                })
            });
            assert_eq!(
                projected_leaf_columns_by_parity(&evaluated, &weights),
                reference
            );
        }
    }
}
