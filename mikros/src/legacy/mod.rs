//! Mixed-tensor Hadamard comparison with its own transcript and proof format.

pub mod mixed_tensor;
pub mod tensor;

pub use crate::flock_baseline;
pub use mixed_tensor as hadamard;
pub use mixed_tensor::*;
pub use tensor::Kernel;
