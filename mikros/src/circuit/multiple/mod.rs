//! Packed circuit satisfiability for multiple instances of the same circuit.
//!
//! The gate reduction checks the packed gate relation. The matrix reductions
//! link the wire claims to the packed witness for binary and wider inputs.

pub mod field_matrix;
pub mod gates;
pub mod matrix;
