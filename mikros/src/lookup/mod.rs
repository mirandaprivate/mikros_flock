//! Lookup reductions and sparse-matrix authentication.
//!
//! [`indexed`] checks public-address reads with multiplicative counters and the
//! packed permutation proof. [`sparse_matrix`] authenticates sparse-matrix MLEs
//! using committed integer timestamps and gathered equality weights.

pub use mikros_permutation::indexed_lookup as indexed;

pub mod sparse_matrix;

#[doc(hidden)]
pub use crate::packing::binary_tables::pack_rows;
