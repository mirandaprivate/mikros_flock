//! Circuit-satisfiability reductions composed from the packed building blocks.
//!
//! Lincheck reduces matrix-image claims to witness queries. The multiple-instance
//! reduction proves the gates and links the packed matrix images to the witness.

pub mod lincheck;
pub mod multiple;
