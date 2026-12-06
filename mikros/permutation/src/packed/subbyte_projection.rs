//! Project compact K1/K2/K4 polynomial rows without expanding the source.
use super::{Domain, POOL_SLOT, Polys, projection_kernel};
use crate::field::linear_tables;
use flock_field::F128;
use rayon::prelude::*;
use std::sync::OnceLock;

pub(super) fn children<const N: usize>(
    polys: [&Polys; N],
    domain: &Domain,
    rho: &[F128],
    powers: &[F128],
) -> [[Vec<F128>; 2]; N] {
    let first = polys[0];
    let bits = first.bits;
    let degree = first.degree;
    let kappa = domain.kappa;
    let rows = first.count / (2 * kappa);
    // Several polynomials can share a physical byte. Their coefficients are
    // contiguous in column, degree, bit order even when Polys::stride rounds up.
    let row_bytes = kappa * degree * bits / 8;
    debug_assert!(matches!(bits, 1 | 2 | 4));
    debug_assert_eq!(rho.len(), kappa);
    debug_assert_eq!(powers[0], F128::ONE);
    debug_assert!(polys.iter().all(|p| {
        (p.count, p.degree, p.bits, p.bytes.len())
            == (first.count, degree, bits, 2 * rows * row_bytes)
    }));
    let base = domain.base.base.basis();
    let column_images: Vec<_> = rho
        .iter()
        .map(|&weight| {
            std::array::from_fn::<_, 4, _>(|bit| {
                if bit == 0 {
                    weight
                } else if bit < bits {
                    base[bit] * weight
                } else {
                    F128::ZERO
                }
            })
        })
        .collect();
    let constant = powers[degree];

    if rows <= 16 && degree >= 4 {
        // For a short layer, contract the column coefficients before evaluating
        // at z. This avoids a distinct map for every power of z in each column.
        let tables: Vec<_> = column_images
            .iter()
            .map(|image| nibble_table(image))
            .collect();
        let mask = (1u128 << bits) - 1;
        return polys.map(|side| {
            project_rows(rows, row_bytes, |row| {
                let mut coefficients = [F128::ZERO; 64];
                let coefficients = &mut coefficients[..degree];
                for (column, table) in tables.iter().enumerate() {
                    let mut word = side.word(row * kappa + column);
                    for value in coefficients.iter_mut() {
                        *value += table[(word & mask) as usize];
                        word >>= bits;
                    }
                }
                coefficients[1..]
                    .iter()
                    .zip(&powers[1..])
                    .fold(constant + coefficients[0], |sum, (&value, &power)| {
                        sum + value * power
                    })
            })
        });
    }

    let mut basis = Vec::with_capacity(8 * row_bytes);
    for column in column_images {
        basis.extend_from_slice(&column[..bits]);
        for &power in &powers[1..degree] {
            basis.extend(column[..bits].iter().map(|&image| image * power));
        }
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_feature = "sha3",
        target_endian = "little",
    ))]
    if degree == 1
        && row_bytes == 16
        && (1024..1 << 15).contains(&rows)
        && rayon::current_num_threads() == 1
    {
        let tables = linear_tables(&basis);
        return polys.map(|side| {
            let mut a = crate::tree_pool::take_f128(POOL_SLOT, rows);
            let mut b = crate::tree_pool::take_f128(POOL_SLOT, rows);
            projection_kernel::packed_columns::project_byte_rows_16(
                &side.bytes,
                &tables,
                constant,
                &mut a,
                &mut b,
            );
            // SAFETY: the projector writes both complete parity slices.
            unsafe {
                [
                    crate::kernels::initialized_f128(a),
                    crate::kernels::initialized_f128(b),
                ]
            }
        });
    }
    let use_native = rows >= 64 && first.bytes.len() >= 64 * 1024 && projection_kernel::available();
    if use_native || (rows >= 256 && matches!(row_bytes, 16 | 32)) {
        // Retain the existing native probe for the affine map. Only build the
        // portable table on a CPU without the required instruction set.
        let tables = OnceLock::new();
        return polys.map(|side| {
            let mut a = crate::tree_pool::take_f128(POOL_SLOT, rows);
            let mut b = crate::tree_pool::take_f128(POOL_SLOT, rows);
            if !projection_kernel::project(&side.bytes, row_bytes, &basis, constant, &mut a, &mut b)
            {
                let tables = tables.get_or_init(|| linear_tables(&basis));
                use projection_kernel::project_portable_with_tables as project;
                match row_bytes {
                    16 => project::<16>(&side.bytes, tables, constant, &mut a, &mut b),
                    32 => project::<32>(&side.bytes, tables, constant, &mut a, &mut b),
                    _ => unreachable!("valid wide packed rows use the native projection"),
                }
            }
            // SAFETY: Both kernels initialize every output slot in pair order.
            unsafe {
                [
                    crate::kernels::initialized_f128(a),
                    crate::kernels::initialized_f128(b),
                ]
            }
        });
    }

    // Two 16-entry nibble maps take one eighth of the space of a byte map.
    let tables: Vec<_> = basis
        .chunks_exact(8)
        .map(|images| [nibble_table(&images[..4]), nibble_table(&images[4..])])
        .collect();
    polys.map(|side| {
        project_rows(rows, row_bytes, |row| {
            let bytes = &side.bytes[row * row_bytes..(row + 1) * row_bytes];
            let mut low = constant;
            let mut high = F128::ZERO;
            for (&value, [lo, hi]) in bytes.iter().zip(&tables) {
                low += lo[(value & 15) as usize];
                high += hi[(value >> 4) as usize];
            }
            low + high
        })
    })
}

fn nibble_table(images: &[F128]) -> [F128; 16] {
    let mut table = [F128::ZERO; 16];
    for mask in 1usize..16 {
        table[mask] = table[mask & (mask - 1)] + images[mask.trailing_zeros() as usize];
    }
    table
}

fn project_rows(
    rows: usize,
    row_bytes: usize,
    project: impl Fn(usize) -> F128 + Sync,
) -> [Vec<F128>; 2] {
    let mut a = crate::tree_pool::take_f128(POOL_SLOT, rows);
    let mut b = crate::tree_pool::take_f128(POOL_SLOT, rows);
    let grain = (16 * 1024 / row_bytes).max(1);
    if rows <= grain {
        for (row, (a, b)) in a.iter_mut().zip(&mut b).enumerate() {
            a.write(project(2 * row));
            b.write(project(2 * row + 1));
        }
    } else {
        a.par_iter_mut()
            .zip(b.par_iter_mut())
            .enumerate()
            .with_min_len(grain)
            .for_each(|(row, (a, b))| {
                a.write(project(2 * row));
                b.write(project(2 * row + 1));
            });
    }
    // SAFETY: Both loops write all slots of both disjoint output buffers.
    unsafe {
        [
            crate::kernels::initialized_f128(a),
            crate::kernels::initialized_f128(b),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::FastField;

    #[test]
    fn subbyte_projection_matches_direct_coefficients_and_row_order() {
        for bits in [1, 2, 4] {
            let domain = Domain::new(FastField::for_width(bits).unwrap());
            let kappa = domain.kappa;
            let rho: Vec<_> = (0..kappa)
                .map(|i| F128::new((i as u64 + 1) * 0x717, (i as u64 + 1) * 0x371))
                .collect();
            for (degree, rows) in [
                (1, 256),
                (2, 256),
                (2, 24),
                (4, 256),
                (kappa / 2, 2),
                (kappa / 2, 64),
            ] {
                let z = F128::new(0x5637, 0x8921);
                let mut powers = vec![F128::ONE];
                for i in 0..degree {
                    powers.push(powers[i] * z);
                }
                let polys = [17u64, 59].map(|seed| {
                    Polys::generate(2 * rows * kappa, degree, bits, |node, out| {
                        for (i, val) in out.iter_mut().enumerate() {
                            let x = (seed + (node * degree + i) as u64)
                                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
                            *val = u128::from(x ^ (x >> 27)) & domain.base.base.mask();
                        }
                    })
                });
                let actual = children(polys.each_ref(), &domain, &rho, &powers);
                for (source, projected) in polys.iter().zip(actual) {
                    for (child, values) in projected.into_iter().enumerate() {
                        for (row, value) in values.into_iter().enumerate() {
                            let mut expected = powers[degree];
                            for (column, &weight) in rho.iter().enumerate() {
                                let node = (2 * row + child) * kappa + column;
                                for (i, &power) in powers[..degree].iter().enumerate() {
                                    expected += domain.base.embed(source.coefficient(node, i))
                                        * weight
                                        * power;
                                }
                            }
                            assert_eq!(value, expected, "bits={bits}, degree={degree}, row={row}");
                        }
                    }
                }
            }
        }
    }
}
