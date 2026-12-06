### Table 5. Single-instance arguments for a binary circuit with $N = 2^{25}$ AND/XOR gates

| Metric | Flock | Mikros | Mikros excl. perm. | Flock/Mikros excl. perm. |
|:---|---:|---:|---:|---:|
| Prover time (s) | 10.34 | 12.22 | 5.13 | 2.01× |
| Verifier time (ms) | 4512.92 | 24.77 | 22.08 | 204.37× |
| Proof size (KiB) | 426.49 | 1094.30 | 533.79 | 0.80× |
| Peak RSS (GiB) | 7.67 | 6.62 | — | — |

### Online permutation without PCS on the Table 5 circuit

| Metric | Optimized packed (κ=4) | Direct F128 (κ=1) | Speedup |
|:---|---:|---:|---:|
| Online copy preparation (s) | 1.016 | 2.974 | 2.93× |
| Permutation PIOP prover (s) | 5.468 | 9.532 | 1.74× |
| Total online permutation prover time without PCS (s) | 6.484 | 12.505 | 1.93× |

Both modes use the same public labels. Permutation grinding is disabled. Ratios use unrounded samples.
