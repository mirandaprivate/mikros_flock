# BinarySpartan comparison

This directory contains the Rust crates and test vectors needed to reproduce the
BinarySpartan Construction 1 path from [open-magnetar](https://github.com/Lulzx/open-magnetar/tree/febfc0e66f5809e034dd1afac78202bd4882de27).
The upstream MIT and Apache-2.0 license files are included. The benchmark adapter
is in [worker/src/main.rs](worker/src/main.rs).

From the Mikros repository root, on Linux:

```sh
cargo +nightly-2026-03-21 bench --locked -p mikros --bench binaryspartan -- \
  --log-n 16 --threads 1 --reps 3 --warmups 1
```

The benchmark runs the regular and optimized BinarySpartan builds on the same
public binary R1CS as Mikros. A column permutation adapts Mikros's witness layout
to BinarySpartan's public-input convention. Every proof is verified. The driver
checks byte equality between the two BinarySpartan builds and reports PIOP,
PCS commit and open, end-to-end time, proof size, and peak RAM.

The adapter streams the shared R1CS as sorted binary row and column pairs.
For a large single-instance comparison with the optimized prover, add
`--optimized-only` and use the same CPU, seed, and gate count as the
reference run.

The optimized build adds packed carry-less multiplication for dense sumcheck,
MLE folding, and additive NTT butterflies, plus indexing for long sparse rows. Supported
x86 kernels dispatch at runtime using the available instruction set. Both
systems build with `target-cpu=native` by default. The JSON report records each
worker's CPU features. PIOP grinding is disabled in this comparison.

For a single binary instance, the optimized outer sumcheck computes the three
packed matrix images once and folds their values. It forms the matrix MLE
projection after the row challenges are fixed. This path preserves the
generic prover's messages, transcript, and terminal claims.

For the 256-instance SHA-256 comparison:

```sh
cargo +nightly-2026-03-21 bench --profile release --locked -p mikros \
  --bench binaryspartan_sha256 -- --cpu 24 --reps 3 --warmups 1
```

Each prover and verifier uses one pinned worker. The same public R1CS and
public SHA-256 inputs and outputs are used for all three systems. The optimized
BinarySpartan scans the public matrices using bit slices across instances,
then uses the existing sumcheck transcript and BitPCS.

The end-to-end rows use their native Ligerito backends and parameters. Mikros
uses FLOCK Ligerito Fast, while BinarySpartan uses open-magnetar BitPCS with
its provable-120 profile and SHA-256. The PIOP columns exclude PCS.

```sh
cargo +nightly-2026-03-21 test --locked --manifest-path baseline/binaryspartan/Cargo.toml \
  --workspace --features binaryspartan-worker/simd
```
