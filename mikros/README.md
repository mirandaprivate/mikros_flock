# Mikros implementation

The implementation follows the paper's building blocks and circuit reductions.
Build instructions and experiment entry points are in the [repository README](../README.md).

## Structure

| Path | Contents |
|---|---|
| [`src/inner_product/`](src/inner_product/) | Packed inner-product proof and its extension-field sumcheck tail. |
| [`src/hadamard/`](src/hadamard/) | Binary, weighted, and general bitwidth Hadamard proofs, including interpolation and aggregation kernels. |
| [`permutation/`](permutation/) | Packed permutation and bit-wiring reductions. |
| `pcs/pack/` | Packed commitment layouts and opening reduction to ordinary F128 MLE claims. |
| `pcs/fri/` | BaseFold MLE-check and additive FRI for packed F128 words. |
| [`src/circuit/`](src/circuit/) | Lincheck and the packed multiple-instance gate and matrix reductions. |
| [`src/lookup/`](src/lookup/) | Indexed lookup via packed permutation and sparse-matrix MLE authentication. |
| `src/packing/`, `src/grand_product.rs` | Shared packing and equality-weight kernels, and the extension-field grand-product reduction. |
| `src/legacy/` | Mixed-tensor Hadamard comparison. |
| `examples/e2e_*/` | Circuit setup and composition, including single-instance PLONK and multiple-instance R1CS. |
| `benches/` | Cargo benchmark entry points and experiment drivers. |

Use `mikros::lookup::indexed` for the appendix protocol with public addresses
and multiplicative counters. Use `mikros::lookup::sparse_matrix` for sparse
matrix MLE authentication with committed timestamps. The arithmetic tables in
`src/packing/binary_tables.rs` implement binary row projection and binding.
The earlier WHIR experiment is archived in the [standalone lookup workspace](../baseline/lookup-whir/README.md).

## Hadamard API

Inputs use consecutive groups of 128 bits as matrix rows. Interpolation takes
place over GF(256), with challenges in GF(2^128). `Kernel::PairAggregate` selects
the optimized aggregation path; hardware dispatch uses GFNI and AVX-512 when
available and falls back to lookup tables otherwise.

| API | Result |
|---|---|
| `prove` | Proof and three terminal matrix claims. |
| `prove_with_scratch` | The same reduction with reusable scratch capacity. |
| `verify` | Transcript verification and terminal claims for PCS authentication. |
| `check_claims` | Linear-time evaluation of the claims on the source inputs. |

Bind the public statement and input commitments to the challenger before the
reduction, then authenticate all terminal claims with the PCS. The end-to-end
binary PLONK and FRI hash comparisons compose these steps with packed F128
additive FRI. The FLOCK baseline and Mikros's native-PCS hash modes use
Ligerito Fast from the shared FLOCK crates. See [the FRI backend](pcs/fri/README.md)
for the opening interface.

## Tests

```bash
cargo +nightly-2026-03-21 test --release --locked -p mikros -p mikros-permutation
```

The tests cover reference and optimized kernels, transcript replay, source
evaluations, and rejection of altered proofs.
