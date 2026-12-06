//! Packed proof building blocks and circuit reductions from Mikros.
//!
//! Bind each public statement and its commitments before running a reduction.
//! The verifier's terminal claims are authenticated by the caller using the
//! packed PCS or evaluated directly in reference tests.

pub mod circuit;
pub mod flock_baseline;
pub mod grand_product;
pub mod hadamard;
pub mod inner_product;
pub mod legacy;
pub mod lookup;
pub mod packing;
#[path = "../pcs/mod.rs"]
pub mod pcs;

pub use hadamard::univariate::Kernel;
pub use hadamard::{
    Claims, Error, MatrixClaim, Proof, ProverScratch, check_claims, prove, prove_with_scratch,
    verify,
};
pub use inner_product::InnerProductProof;

// Existing library paths remain available for callers.
#[doc(hidden)]
pub use circuit::{
    lincheck as e2e_lincheck,
    multiple::{
        field_matrix as multiple_field_image, gates as multiple_gate, matrix as multiple_image,
    },
};
#[doc(hidden)]
pub use grand_product as extension_product;
#[doc(hidden)]
pub use hadamard::{univariate, weighted as weighted_hadamard};
#[doc(hidden)]
pub use inner_product::packed as packed_ip;
#[doc(hidden)]
pub use legacy::{mixed_tensor, tensor};
#[doc(hidden)]
pub use lookup::sparse_matrix as sparse_lookup;
#[doc(hidden)]
pub use packing::layout;
#[doc(hidden)]
pub use pcs::pack::{packed_opening, packed_sources};
