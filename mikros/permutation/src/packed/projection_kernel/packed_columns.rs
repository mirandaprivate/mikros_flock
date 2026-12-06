//! Factorized projection for packed K16 and K32 coefficients.

use crate::packed::{Domain, F128, POOL_SLOT, Polys, linear_tables};
use core::arch::{
    aarch64::{uint64x2_t, vdupq_n_u64, veorq_u64, vld1q_u64, vst1q_u64},
    asm,
};
use flock_field::gf2_128::aarch64::mul_q;
use std::mem::MaybeUninit;

type Table = [F128; 256];

pub(in crate::packed) fn project<const N: usize>(
    polys: [&Polys; N],
    domain: &Domain,
    rho: &[F128],
    powers: &[F128],
) -> [[Vec<F128>; 2]; N] {
    // Reuse the same 64 KiB map on both proof sides. For quadratic rows,
    // applying Z after contraction lets both coefficients use that map.
    let degree = polys[0].degree;
    let basis: Vec<_> = rho
        .iter()
        .flat_map(|&scale| domain.base.base.basis().iter().map(move |&bit| bit * scale))
        .collect();
    let tables = linear_tables(&basis);
    let rows = polys[0].count / 8;
    polys.map(|side| {
        let mut even = crate::tree_pool::take_f128(POOL_SLOT, rows);
        let mut odd = crate::tree_pool::take_f128(POOL_SLOT, rows);
        match degree {
            1 => project_leaf_rows(&side.bytes, &tables, powers[1], &mut even, &mut odd),
            2 => project_rows(
                &side.bytes,
                &tables,
                powers[2],
                powers[1],
                &mut even,
                &mut odd,
            ),
            _ => unreachable!("unsupported K32 projection degree"),
        }
        // SAFETY: both kernels initialize all even and odd rows.
        unsafe {
            [
                crate::kernels::initialized_f128(even),
                crate::kernels::initialized_f128(odd),
            ]
        }
    })
}

/// Read each leaf coefficient as one word and accumulate the two row halves
/// independently before writing the projected F128.
fn project_leaf_rows(
    src: &[u8],
    tables: &[Table],
    constant: F128,
    even: &mut [MaybeUninit<F128>],
    odd: &mut [MaybeUninit<F128>],
) {
    let (pairs, tail) = src.as_chunks::<32>();
    assert!(tail.is_empty());
    assert_eq!(pairs.len(), even.len());
    assert_eq!(even.len(), odd.len());
    let tables: &[[Table; 4]; 4] = tables.as_chunks::<4>().0.try_into().unwrap();
    // SAFETY: each pair supplies four complete words per row and has
    // disjoint even and odd output slots.
    unsafe {
        let constant = vld1q_u64((&constant as *const F128).cast());
        for ((pair, even), odd) in pairs.iter().zip(even).zip(odd) {
            let words = pair.as_chunks::<4>().0;
            let evaluate = |index: usize| {
                let load = |column: usize| {
                    let word = u32::from_le_bytes(words[index + column]);
                    project_word(word, &tables[column])
                };
                let first = veorq_u64(load(0), load(1));
                let second = veorq_u64(load(2), load(3));
                veorq_u64(constant, veorq_u64(first, second))
            };
            vst1q_u64(even.as_mut_ptr().cast(), evaluate(0));
            vst1q_u64(odd.as_mut_ptr().cast(), evaluate(4));
        }
    }
}

/// Apply four 8-bit linear tables to one complete source word.
#[inline(always)]
unsafe fn project_word(word: u32, maps: &[Table; 4]) -> uint64x2_t {
    // SAFETY: Each input subset is one byte and each table has 256 initialized
    // values of two u64 lanes.
    unsafe {
        let a = vld1q_u64(maps[0].as_ptr().add((word as u8) as usize).cast());
        let b = vld1q_u64(maps[1].as_ptr().add(((word >> 8) as u8) as usize).cast());
        let c = vld1q_u64(maps[2].as_ptr().add(((word >> 16) as u8) as usize).cast());
        let d = vld1q_u64(maps[3].as_ptr().add((word >> 24) as usize).cast());
        veorq_u64(veorq_u64(a, b), veorq_u64(c, d))
    }
}

pub(in crate::packed) fn project_k16<const N: usize>(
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
    let tables = linear_tables(&basis);
    let rows = polys[0].count / 16;
    polys.map(|side| {
        let mut even = crate::tree_pool::take_f128(POOL_SLOT, rows);
        let mut odd = crate::tree_pool::take_f128(POOL_SLOT, rows);
        match degree {
            #[cfg(target_feature = "sha3")]
            1 => project_byte_rows_16(&side.bytes, &tables, powers[1], &mut even, &mut odd),
            #[cfg(not(target_feature = "sha3"))]
            1 => project_halfwords::<1, 2, 32>(&side.bytes, &tables, powers, &mut even, &mut odd),
            2 => project_halfwords::<2, 4, 64>(&side.bytes, &tables, powers, &mut even, &mut odd),
            4 => project_halfwords::<4, 8, 128>(&side.bytes, &tables, powers, &mut even, &mut odd),
            _ => unreachable!("unsupported K16 projection degree"),
        }
        // SAFETY: project_halfwords initializes all even and odd rows.
        unsafe {
            [
                crate::kernels::initialized_f128(even),
                crate::kernels::initialized_f128(odd),
            ]
        }
    })
}

/// Accumulate the first weighted message while each projected block is
/// still cache-resident. The caller uses the returned core before its first
/// row challenge and retains both child vectors for later folds.
#[cfg(target_feature = "sha3")]
pub(in crate::packed) fn project_k16_leaf_online(
    polys: [&Polys; 2],
    domain: &Domain,
    rho: &[F128],
    constant: F128,
    point: &[F128],
) -> [([Vec<F128>; 2], [F128; 3]); 2] {
    let basis: Vec<_> = rho
        .iter()
        .flat_map(|&scale| domain.base.base.basis().iter().map(move |&bit| bit * scale))
        .collect();
    let tables = linear_tables(&basis);
    let (weights, recover) = crate::fast_sumcheck::first_weighted_eq(point);
    let block_rows = 2 * weights.lo.len();
    polys.map(|side| {
        let rows = side.count / 16;
        assert_eq!(rows, block_rows * weights.hi.len());
        assert_eq!(side.bytes.len(), 32 * rows);
        let mut even = crate::tree_pool::take_f128(POOL_SLOT, rows);
        let mut odd = crate::tree_pool::take_f128(POOL_SLOT, rows);
        let mut core = [F128::ZERO; 3];
        for ((source, (even, odd)), &high) in side
            .bytes
            .chunks_exact(32 * block_rows)
            .zip(
                even.chunks_exact_mut(block_rows)
                    .zip(odd.chunks_exact_mut(block_rows)),
            )
            .zip(&weights.hi)
        {
            project_byte_rows_16(source, &tables, constant, even, odd);
            // SAFETY: the projection initialized each element of both slices.
            let even = unsafe { std::slice::from_raw_parts(even.as_ptr().cast(), even.len()) };
            let odd = unsafe { std::slice::from_raw_parts(odd.as_ptr().cast(), odd.len()) };
            let message =
                crate::fast_sumcheck::dense_weighted_core(even, odd, &weights.lo, recover);
            for (dst, src) in core.iter_mut().zip(message) {
                *dst += src * high;
            }
        }
        // SAFETY: the projection initialized all blocks of each parity vector.
        let values = unsafe { [even, odd].map(|v| crate::kernels::initialized_f128(v)) };
        (values, core)
    })
}

/// Apply eight byte maps to one complete word, keeping four independent
/// partial sums so the two halves can be reduced with a balanced XOR tree.
#[cfg(target_feature = "sha3")]
#[inline(always)]
unsafe fn leaf_word_chunks(word: u64, tables: &[*const F128; 8]) -> [uint64x2_t; 4] {
    // SAFETY: each index is a byte and every table has 256 initialized entries.
    unsafe {
        let load = |i: usize| {
            let index = ((word >> (8 * i)) as u8) as usize;
            vld1q_u64(tables[i].add(index).cast())
        };
        [
            leaf_xor3(load(0), load(1), load(2)),
            leaf_xor3(load(3), load(4), load(5)),
            load(6),
            load(7),
        ]
    }
}

#[cfg(target_feature = "sha3")]
#[inline(always)]
unsafe fn leaf_xor3(a: uint64x2_t, b: uint64x2_t, c: uint64x2_t) -> uint64x2_t {
    use core::arch::aarch64::{veor3q_u8, vreinterpretq_u8_u64, vreinterpretq_u64_u8};
    // SAFETY: this variant is built only when SHA3 is enabled.
    unsafe {
        vreinterpretq_u64_u8(veor3q_u8(
            vreinterpretq_u8_u64(a),
            vreinterpretq_u8_u64(b),
            vreinterpretq_u8_u64(c),
        ))
    }
}

#[cfg(target_feature = "sha3")]
#[inline(never)]
pub(in crate::packed) fn project_byte_rows_16(
    bytes: &[u8],
    tables: &[Table],
    constant: F128,
    even: &mut [MaybeUninit<F128>],
    odd: &mut [MaybeUninit<F128>],
) {
    let (pairs, tail) = bytes.as_chunks::<32>();
    assert!(tail.is_empty());
    assert_eq!((pairs.len(), pairs.len()), (even.len(), odd.len()));
    let [lo, hi]: &[[Table; 8]; 2] = tables.as_chunks::<8>().0.try_into().unwrap();
    let lo = lo.each_ref().map(|map| map.as_ptr());
    let hi = hi.each_ref().map(|map| map.as_ptr());
    // SAFETY: each pair contains complete rows and each store initializes
    // one separate output in the checked slices.
    unsafe {
        let constant = vld1q_u64((&constant as *const F128).cast());
        let project = |lo_word, hi_word| {
            let [l0, l1, l2, l3] = leaf_word_chunks(u64::from_le_bytes(lo_word), &lo);
            let [h0, h1, h2, h3] = leaf_word_chunks(u64::from_le_bytes(hi_word), &hi);
            leaf_xor3(
                leaf_xor3(l0, l1, l2),
                leaf_xor3(l3, h0, h1),
                leaf_xor3(h2, h3, constant),
            )
        };
        for ((pair, even), odd) in pairs.iter().zip(even).zip(odd) {
            let [a, b, c, d] = pair.as_chunks::<8>().0 else {
                unreachable!();
            };
            vst1q_u64(even.as_mut_ptr().cast(), project(*a, *b));
            vst1q_u64(odd.as_mut_ptr().cast(), project(*c, *d));
        }
    }
}

#[inline(always)]
fn packed_word<const BYTES: usize>(input: &[u8; BYTES]) -> u64 {
    let mut bytes = [0; 8];
    bytes[..BYTES].copy_from_slice(input);
    u64::from_le_bytes(bytes)
}

fn project_halfwords<const DEGREE: usize, const WORD_BYTES: usize, const PAIR_BYTES: usize>(
    src: &[u8],
    tables: &[Table],
    powers: &[F128],
    even: &mut [MaybeUninit<F128>],
    odd: &mut [MaybeUninit<F128>],
) {
    const COLUMNS: usize = 8;
    let (pairs, tail) = src.as_chunks::<PAIR_BYTES>();
    assert!(tail.is_empty());
    assert_eq!(pairs.len(), even.len());
    assert_eq!(even.len(), odd.len());
    let tables: &[[Table; 2]; COLUMNS] = tables.as_chunks::<2>().0.try_into().unwrap();

    // SAFETY: each input pair supplies eight complete words per row and table
    // indices are bytes. Every even and odd output slot is written exactly once.
    unsafe {
        let scales: [uint64x2_t; DEGREE] =
            std::array::from_fn(|i| vld1q_u64((&powers[i] as *const F128).cast()));
        let constant = vld1q_u64((&powers[DEGREE] as *const F128).cast());
        let zero = vdupq_n_u64(0);
        for ((pair, even), odd) in pairs.iter().zip(even).zip(odd) {
            let words: &[[u8; WORD_BYTES]; 2 * COLUMNS] =
                pair.as_chunks::<WORD_BYTES>().0.try_into().unwrap();
            let eval = |row: usize| {
                let mut sums = [[zero; DEGREE]; 2];
                for (j, maps) in tables.iter().enumerate() {
                    let word = packed_word(&words[row + j]);
                    let acc = &mut sums[j / (COLUMNS / 2)];
                    for (i, sum) in acc.iter_mut().enumerate() {
                        let half = (word >> (16 * i)) as u16;
                        let lo = vld1q_u64(maps[0].as_ptr().add((half as u8) as usize).cast());
                        let hi = vld1q_u64(maps[1].as_ptr().add((half >> 8) as usize).cast());
                        *sum = veorq_u64(*sum, veorq_u64(lo, hi));
                    }
                }
                let mut value = veorq_u64(constant, veorq_u64(sums[0][0], sums[1][0]));
                for (i, &scale) in scales.iter().enumerate().skip(1) {
                    let term = veorq_u64(sums[0][i], sums[1][i]);
                    value = veorq_u64(value, mul_q(term, scale));
                }
                value
            };
            vst1q_u64(even.as_mut_ptr().cast(), eval(0));
            vst1q_u64(odd.as_mut_ptr().cast(), eval(COLUMNS));
        }
    }
}

macro_rules! quadratic_tap {
    ($table:literal, $lo:literal, $hi:literal) => {
        concat!(
            "ubfx {i0}, {left}, #",
            $lo,
            ", #8\n",
            "ubfx {i1}, {left}, #",
            $hi,
            ", #8\n",
            "ubfx {i2}, {right}, #",
            $lo,
            ", #8\n",
            "ubfx {i3}, {right}, #",
            $hi,
            ", #8\n",
            "ldr {p0:q}, [{",
            $table,
            "}, {i0}, lsl #4]\n",
            "ldr {p1:q}, [{",
            $table,
            "}, {i1}, lsl #4]\n",
            "ldr {p2:q}, [{",
            $table,
            "}, {i2}, lsl #4]\n",
            "ldr {p3:q}, [{",
            $table,
            "}, {i3}, lsl #4]\n",
            "eor {a0:v}.16b, {a0:v}.16b, {p0:v}.16b\n",
            "eor {a1:v}.16b, {a1:v}.16b, {p1:v}.16b\n",
            "eor {b0:v}.16b, {b0:v}.16b, {p2:v}.16b\n",
            "eor {b1:v}.16b, {b1:v}.16b, {p3:v}.16b\n",
        )
    };
}

/// Use the same table base for both parities and both coefficients before
/// advancing to the next byte. Each source word stays in a register.
#[inline(always)]
unsafe fn quadratic_column(
    left: u64,
    right: u64,
    tables: &[Table; 4],
    [mut a0, mut a1, mut b0, mut b1]: [uint64x2_t; 4],
) -> [uint64x2_t; 4] {
    // SAFETY: the four table addresses designate 256 initialized
    // elements each, and UBFX restricts every gather index to one byte.
    unsafe {
        asm!(
            quadratic_tap!("t0", "0", "32"),
            quadratic_tap!("t1", "8", "40"),
            quadratic_tap!("t2", "16", "48"),
            quadratic_tap!("t3", "24", "56"),
            left = in(reg) left, right = in(reg) right,
            t0 = in(reg) tables[0].as_ptr(), t1 = in(reg) tables[1].as_ptr(),
            t2 = in(reg) tables[2].as_ptr(), t3 = in(reg) tables[3].as_ptr(),
            a0 = inout(vreg) a0, a1 = inout(vreg) a1,
            b0 = inout(vreg) b0, b1 = inout(vreg) b1,
            i0 = out(reg) _, i1 = out(reg) _, i2 = out(reg) _, i3 = out(reg) _,
            p0 = out(vreg) _, p1 = out(vreg) _, p2 = out(vreg) _, p3 = out(vreg) _,
            options(readonly, nostack, preserves_flags),
        );
    }
    [a0, a1, b0, b1]
}

fn project_rows(
    bytes: &[u8],
    tables: &[Table],
    constant: F128,
    z: F128,
    even: &mut [MaybeUninit<F128>],
    odd: &mut [MaybeUninit<F128>],
) {
    let (pairs, tail) = bytes.as_chunks::<64>();
    assert!(tail.is_empty());
    assert_eq!(pairs.len(), even.len());
    assert_eq!(pairs.len(), odd.len());
    let [t0, t1, t2, t3]: &[[Table; 4]; 4] = tables.as_chunks::<4>().0.try_into().unwrap();
    // SAFETY: all row and output slices were checked, and each u64
    // supplies two complete degree-two coefficients in the same column.
    unsafe {
        let constant = vld1q_u64((&constant as *const F128).cast());
        let z = vld1q_u64((&z as *const F128).cast());
        let zero = vdupq_n_u64(0);
        for ((pair, even), odd) in pairs.iter().zip(even).zip(odd) {
            let [a0, a1, a2, a3, b0, b1, b2, b3] = pair.as_chunks::<8>().0 else {
                unreachable!();
            };
            let [a0, a1, a2, a3, b0, b1, b2, b3] =
                [a0, a1, a2, a3, b0, b1, b2, b3].map(|word| u64::from_le_bytes(*word));
            let x = quadratic_column(a0, b0, t0, [constant, zero, constant, zero]);
            let y = quadratic_column(a1, b1, t1, [zero; 4]);
            let x = quadratic_column(a2, b2, t2, x);
            let y = quadratic_column(a3, b3, t3, y);
            let [a0, a1, b0, b1] = std::array::from_fn(|i| veorq_u64(x[i], y[i]));
            vst1q_u64(even.as_mut_ptr().cast(), veorq_u64(a0, mul_q(a1, z)));
            vst1q_u64(odd.as_mut_ptr().cast(), veorq_u64(b0, mul_q(b1, z)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{F128, MaybeUninit, linear_tables, project_rows};

    #[test]
    fn quadratic_projection_matches_scalar_byte_maps() {
        let basis: Vec<_> = (1..=128u64)
            .map(|i| F128::new(i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i.rotate_left(46)))
            .collect();
        let tables = linear_tables(&basis);
        let bytes: Vec<_> = (0..64 * 32u64)
            .map(|i| {
                let raw = i.wrapping_mul(0xd6e8_feb8_6659_fd93);
                (raw ^ (raw >> 33)) as u8
            })
            .collect();
        for z in [
            F128::ZERO,
            F128::ONE,
            F128::new(0xbef8_9c6e_94cb_719d, 0x568c_51e7_7545_f272),
        ] {
            let monic = z.square();
            let [mut even, mut odd] = std::array::from_fn(|_| vec![MaybeUninit::uninit(); 32]);
            project_rows(&bytes, &tables, monic, z, &mut even, &mut odd);
            // SAFETY: project_rows fills every even and odd output.
            let [even, odd] = unsafe { [even, odd].map(|v| crate::kernels::initialized_f128(v)) };
            let expected = |row: &[u8; 32]| {
                let mut coefficients = [F128::ZERO; 2];
                for (column, packed) in row.as_chunks::<8>().0.iter().enumerate() {
                    for (byte, &value) in packed.iter().enumerate() {
                        coefficients[byte / 4] += tables[4 * column + byte % 4][usize::from(value)];
                    }
                }
                monic + coefficients[0] + z * coefficients[1]
            };
            for (i, rows) in bytes.as_chunks::<64>().0.iter().enumerate() {
                let [left, right] = rows.as_chunks::<32>().0 else {
                    unreachable!()
                };
                assert_eq!([even[i], odd[i]], [expected(left), expected(right)]);
            }
        }
    }
}

#[cfg(all(test, target_feature = "sha3"))]
#[test]
fn k16_leaf_word_projection_matches_original() {
    let basis: Vec<_> = (1..=128u64)
        .map(|i| F128::new(i.wrapping_mul(0x9e37_79b9_7f4a_7c15), i.rotate_left(46)))
        .collect();
    let tables = linear_tables(&basis);
    let bytes: Vec<_> = (0..32 * 65u64)
        .map(|i| {
            let x = i.wrapping_mul(0xd6e8_feb8_6659_fd93);
            (x ^ (x >> 33)) as u8
        })
        .collect();
    let z = F128::new(0x91f1_eb80_0b65c, 0xc46c_4d21);
    let [mut a, mut b, mut c, mut d] =
        std::array::from_fn(|_| vec![MaybeUninit::uninit(); bytes.len() / 32]);
    project_halfwords::<1, 2, 32>(&bytes, &tables, &[F128::ONE, z], &mut a, &mut b);
    project_byte_rows_16(&bytes, &tables, z, &mut c, &mut d);
    // SAFETY: each kernel initializes both of its complete output slices.
    let [a, b, c, d] =
        unsafe { [a, b, c, d].map(|values| crate::kernels::initialized_f128(values)) };
    assert_eq!(a, c);
    assert_eq!(b, d);
}
