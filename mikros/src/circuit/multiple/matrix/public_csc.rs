//! Public binary matrix folds using a shared table of four-row subsets.

use flock_core::{lincheck::LincheckCircuit, r1cs::SparseBinaryMatrix};
use flock_field::F128;
use rayon::prelude::*;

const GROUP: usize = 4;
const SUBSETS: usize = 1 << GROUP;
const TABLE_BANK_ELEMS: usize = u16::MAX as usize + 1;
const ROWS_PER_BANK: usize = TABLE_BANK_ELEMS / SUBSETS * GROUP;

struct SubsetBank {
    starts: Vec<usize>,
    indices: Vec<u16>,
}

impl SubsetBank {
    fn new(n_cols: usize, rows: &[Vec<usize>]) -> Self {
        let mut starts = vec![0; n_cols + 1];
        let mut last = vec![usize::MAX; n_cols];
        for (row, columns) in rows.iter().enumerate() {
            let group = row / GROUP;
            for &col in columns {
                if last[col] != group {
                    starts[col + 1] += 1;
                    last[col] = group;
                }
            }
        }
        for col in 0..n_cols {
            starts[col + 1] += starts[col];
        }

        let mut indices = vec![0; starts[n_cols]];
        let mut next = starts[..n_cols].to_vec();
        last.fill(usize::MAX);
        for (row, columns) in rows.iter().enumerate() {
            let group = row / GROUP;
            let group_base = (group * SUBSETS) as u16;
            let bit = 1 << (row % GROUP);
            for &col in columns {
                if last[col] != group {
                    indices[next[col]] = group_base;
                    next[col] += 1;
                    last[col] = group;
                }
                // Repeated entries cancel in characteristic two.
                indices[next[col] - 1] ^= bit;
            }
        }
        Self { starts, indices }
    }

    fn fold_column(&self, column: usize, table: &[F128]) -> F128 {
        let mut indices =
            self.indices[self.starts[column]..self.starts[column + 1]].chunks_exact(4);
        let (mut a, mut b, mut c, mut d) = (F128::ZERO, F128::ZERO, F128::ZERO, F128::ZERO);
        for chunk in &mut indices {
            a += table[chunk[0] as usize];
            b += table[chunk[1] as usize];
            c += table[chunk[2] as usize];
            d += table[chunk[3] as usize];
        }
        indices
            .remainder()
            .iter()
            .fold(a + b + c + d, |sum, &index| sum + table[index as usize])
    }
}

struct ColumnSubsets {
    n_cols: usize,
    banks: Vec<SubsetBank>,
}

impl ColumnSubsets {
    fn new(matrix: &SparseBinaryMatrix) -> Self {
        let banks = matrix
            .rows
            .chunks(ROWS_PER_BANK)
            .map(|rows| SubsetBank::new(matrix.num_cols, rows))
            .collect();
        Self {
            n_cols: matrix.num_cols,
            banks,
        }
    }

    fn fold(&self, table: &[F128]) -> Vec<F128> {
        let banks: Vec<_> = self
            .banks
            .iter()
            .zip(table.chunks(TABLE_BANK_ELEMS))
            .collect();
        (0..self.n_cols)
            .into_par_iter()
            .with_min_len(128)
            .map(|column| {
                banks.iter().fold(F128::ZERO, |sum, (bank, table)| {
                    sum + bank.fold_column(column, table)
                })
            })
            .collect()
    }

    fn subset_terms(&self) -> usize {
        self.banks.iter().map(|bank| bank.indices.len()).sum()
    }
}

fn subset_table(weights: &[F128]) -> Vec<F128> {
    let mut table = Vec::with_capacity(weights.len().div_ceil(GROUP) * SUBSETS);
    for group in weights.chunks(GROUP) {
        let mut subsets = [F128::ZERO; SUBSETS];
        for (bit, &weight) in group.iter().enumerate() {
            let half = 1 << bit;
            let (low, high) = subsets[..2 * half].split_at_mut(half);
            for (out, &value) in high.iter_mut().zip(low.iter()) {
                *out = value + weight;
            }
        }
        table.extend(subsets);
    }
    table
}

/// Immutable public preprocessing for the packed R1CS image argument.
/// Each column stores one 16-bit table index per nonempty group of four rows.
/// Larger matrices split the rows into separate table banks.
pub struct PackedPublicCsc {
    dimension: usize,
    const_pin: Option<usize>,
    a: ColumnSubsets,
    b: ColumnSubsets,
}

impl PackedPublicCsc {
    pub fn new(a: &SparseBinaryMatrix, b: &SparseBinaryMatrix, const_pin: Option<usize>) -> Self {
        let dimension = a.num_cols;
        assert_eq!(a.num_rows, dimension);
        assert_eq!(b.num_rows, dimension);
        assert_eq!(b.num_cols, dimension);
        Self {
            dimension,
            const_pin,
            a: ColumnSubsets::new(a),
            b: ColumnSubsets::new(b),
        }
    }

    /// Number of encoded subset terms in the two column lists.
    pub fn subset_terms(&self) -> [usize; 2] {
        [self.a.subset_terms(), self.b.subset_terms()]
    }

    fn table(&self, eq_inner: &[F128]) -> Vec<F128> {
        assert_eq!(eq_inner.len(), self.dimension);
        subset_table(eq_inner)
    }
}

impl LincheckCircuit for PackedPublicCsc {
    fn n_cols(&self) -> usize {
        self.dimension
    }

    fn const_pin_col(&self) -> Option<usize> {
        self.const_pin
    }

    fn fold_side(&self, eq_inner: &[F128], left: bool) -> Vec<F128> {
        let matrix = if left { &self.a } else { &self.b };
        matrix.fold(&self.table(eq_inner))
    }

    fn fold_split(&self, eq_inner: &[F128]) -> (Vec<F128>, Vec<F128>) {
        let table = self.table(eq_inner);
        (self.a.fold(&table), self.b.fold(&table))
    }

    fn fold_alpha_batched(&self, alpha: F128, eq_inner: &[F128]) -> Vec<F128> {
        let (mut a, b) = self.fold_split(eq_inner);
        for (a, b) in a.iter_mut().zip(b) {
            *a = alpha * *a + b;
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_core::{lincheck::CscCircuit, test_rng::Rng};

    #[test]
    fn subset_folds_match_csc_with_duplicates_and_partial_groups() {
        let mut rng = Rng::new(0x827a_4028);
        for n in [1, 4, 5, 129] {
            let mut random_matrix = || {
                let rows = (0..n)
                    .map(|_| {
                        (0..n)
                            .filter_map(|_| {
                                let value = rng.next_u32() as usize % (2 * n);
                                (value < n).then_some(value)
                            })
                            .collect()
                    })
                    .collect();
                SparseBinaryMatrix::new(n, n, rows)
            };
            let a = random_matrix();
            let b = random_matrix();
            let reference = CscCircuit::from_matrices(&a, &b);
            let packed = PackedPublicCsc::new(&a, &b, Some(0));
            let weights = rng.f128_vec(n);
            assert_eq!(packed.const_pin_col(), Some(0));
            assert_eq!(packed.fold_split(&weights), reference.fold_split(&weights));
            for left in [true, false] {
                assert_eq!(
                    packed.fold_side(&weights, left),
                    reference.fold_side(&weights, left)
                );
            }
            let alpha = rng.f128();
            assert_eq!(
                packed.fold_alpha_batched(alpha, &weights),
                reference.fold_alpha_batched(alpha, &weights)
            );
        }
    }

    #[test]
    fn subset_banks_use_disjoint_row_weights() {
        let n = ROWS_PER_BANK + 3;
        let mut rows = vec![Vec::new(); n];
        for row in [0, 1, ROWS_PER_BANK, n - 1] {
            rows[row].push(0);
        }
        for row in &mut rows[ROWS_PER_BANK - GROUP..ROWS_PER_BANK] {
            row.push(n - 1);
        }
        let matrix = SparseBinaryMatrix::new(n, n, rows);
        let weights = Rng::new(0x6258_06db).f128_vec(n);
        let plain = CscCircuit::from_matrices(&matrix, &matrix);
        let packed = PackedPublicCsc::new(&matrix, &matrix, None);
        assert_eq!(packed.subset_terms(), [3; 2]);
        assert_eq!(
            packed.fold_side(&weights, true),
            plain.fold_side(&weights, true)
        );
    }
}
