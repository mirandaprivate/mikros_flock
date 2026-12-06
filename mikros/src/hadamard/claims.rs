//! Matrix claims shared by the binary Hadamard reductions.

use std::{error, fmt};

use flock_field::F128;

use crate::packing::layout::{KAPPA, Shape};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidLogN(usize),
    InputLength {
        input: &'static str,
        expected: usize,
        got: usize,
    },
    ProofShape(&'static str),
    ColumnProjectionMismatch,
    InnerProductMismatch,
    SourceMismatch(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mikros verification error: {self:?}")
    }
}
impl error::Error for Error {}

/// `value = row_tensor^T * input_matrix * column_weights`.
/// Row factors are in HighToLow order and need not sum to one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatrixClaim {
    pub column_weights: Vec<F128>,
    pub row_factors: Vec<[F128; 2]>,
    pub value: F128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claims {
    pub a: MatrixClaim,
    pub b: MatrixClaim,
    pub c: MatrixClaim,
}

// This intentionally does not call the prover's equality tables or packing LUT.
fn source_value(input: &[u8], query: &MatrixClaim) -> F128 {
    let mut row_weights = vec![F128::ONE];
    for factor in &query.row_factors {
        let mut expanded = Vec::with_capacity(2 * row_weights.len());
        for &weight in &row_weights {
            expanded.push(weight * factor[0]);
            expanded.push(weight * factor[1]);
        }
        row_weights = expanded;
    }
    input
        .chunks_exact(16)
        .zip(row_weights)
        .fold(F128::ZERO, |sum, (row, weight)| {
            let mut packed = F128::ZERO;
            for column in 0..KAPPA {
                if (row[column / 8] >> (column % 8)) & 1 != 0 {
                    packed += query.column_weights[column];
                }
            }
            sum + packed * weight
        })
}

/// Linear-time independent original-input oracle. This authenticates deferred
/// claims only when the caller already has the original vectors. It is not PCS.
pub fn check_claims(
    a: &[u8],
    b: &[u8],
    c: &[u8],
    log_n: usize,
    claims: &Claims,
) -> Result<(), Error> {
    let shape = Shape::new(log_n)?;
    shape.check_inputs(a, b, c)?;
    for (name, input, query) in [
        ("a", a, &claims.a),
        ("b", b, &claims.b),
        ("c", c, &claims.c),
    ] {
        if query.column_weights.len() != KAPPA || query.row_factors.len() != shape.row_log {
            return Err(Error::ProofShape("source query"));
        }
        if source_value(input, query) != query.value {
            return Err(Error::SourceMismatch(name));
        }
    }
    Ok(())
}
