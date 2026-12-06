//! Factorized projection for byte-packed K8 coefficient rows.

use crate::packed::{Domain, F128, POOL_SLOT, Polys, linear_tables};
use core::arch::aarch64::{uint64x2_t, vdupq_n_u64, veorq_u64, vld1q_u64, vst1q_u64};
use flock_field::gf2_128::aarch64::mul_q;
use std::mem::MaybeUninit;

type Table = [F128; 256];
const COLUMNS: usize = 16;

pub(in crate::packed) fn project<const N: usize>(
    polys: [&Polys; N],
    domain: &Domain,
    rho: &[F128],
    powers: &[F128],
) -> [[Vec<F128>; 2]; N] {
    let degree = polys[0].degree;
    let basis: Vec<_> = rho
        .iter()
        .flat_map(|&scale| domain.base.base.basis().iter().map(move |&bit| bit * scale))
        .collect();
    // All powers of the fingerprint share the same column-contraction map.
    let tables = linear_tables(&basis);
    let tables: &[Table; COLUMNS] = tables.as_slice().try_into().unwrap();
    let rows = polys[0].count / (2 * COLUMNS);
    polys.map(|side| {
        let mut even = crate::tree_pool::take_f128(POOL_SLOT, rows);
        let mut odd = crate::tree_pool::take_f128(POOL_SLOT, rows);
        match degree {
            2 => project_pairs::<2, 64>(&side.bytes, tables, powers, &mut even, &mut odd),
            4 => project_pairs::<4, 128>(&side.bytes, tables, powers, &mut even, &mut odd),
            8 => project_pairs::<8, 256>(&side.bytes, tables, powers, &mut even, &mut odd),
            _ => unreachable!("K8 factorization requires a non-leaf packed layer"),
        }
        // SAFETY: project_pairs initialized both output slices completely.
        unsafe {
            [
                crate::kernels::initialized_f128(even),
                crate::kernels::initialized_f128(odd),
            ]
        }
    })
}

fn project_pairs<const DEGREE: usize, const ROW_BYTES: usize>(
    src: &[u8],
    tables: &[Table; COLUMNS],
    powers: &[F128],
    even: &mut [MaybeUninit<F128>],
    odd: &mut [MaybeUninit<F128>],
) {
    let (pairs, tail) = src.as_chunks::<ROW_BYTES>();
    assert_eq!(ROW_BYTES, 2 * COLUMNS * DEGREE);
    assert!(tail.is_empty());
    assert_eq!(pairs.len(), even.len());
    assert_eq!(pairs.len(), odd.len());
    // SAFETY: all table images and coefficients are initialized. Each row
    // pair writes both complete and disjoint destinations.
    unsafe {
        let scales: [uint64x2_t; DEGREE] =
            std::array::from_fn(|i| vld1q_u64((&powers[i] as *const F128).cast()));
        let constant = vld1q_u64((&powers[DEGREE] as *const F128).cast());
        let zero = vdupq_n_u64(0);
        for ((pair, even), odd) in pairs.iter().zip(even).zip(odd) {
            let (a, b) = pair.as_chunks::<DEGREE>().0.split_at(COLUMNS);
            let mut left = [zero; DEGREE];
            let mut right = [zero; DEGREE];
            for (table, (a, b)) in tables.iter().zip(a.iter().zip(b)) {
                for i in 0..DEGREE {
                    let x = vld1q_u64((&table[usize::from(a[i])] as *const F128).cast());
                    let y = vld1q_u64((&table[usize::from(b[i])] as *const F128).cast());
                    left[i] = veorq_u64(left[i], x);
                    right[i] = veorq_u64(right[i], y);
                }
            }
            let evaluate = |coefficients: [uint64x2_t; DEGREE]| {
                let mut value = veorq_u64(constant, coefficients[0]);
                for i in 1..DEGREE {
                    value = veorq_u64(value, mul_q(coefficients[i], scales[i]));
                }
                value
            };
            vst1q_u64(even.as_mut_ptr().cast(), evaluate(left));
            vst1q_u64(odd.as_mut_ptr().cast(), evaluate(right));
        }
    }
}
