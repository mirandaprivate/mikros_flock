# Revised packed permutation

The `packed` module implements the polynomial-tree and packed-Hadamard
permutation reduction. The `permutation` module provides the legacy protocol,
which has a separate proof format and transcript domain.

## Layout and protocol

Let `b` be the actual subfield width selected by `SmallField::for_width`, and
`kappa = 128 / b`. The supported packed shape has `kappa >= 2` and a padded input
length at least `kappa^2`.

Storage uses `A[row, column] = input[kappa * row + column]`. Within each column,
adjacent rows are multiplied at each compact level. This is a fixed public index
permutation of the manuscript's column-major matrix and upper/lower row pairing;
the final source query is mapped back to the original input addresses.

There are `log2(kappa)` compact polynomial levels. Their highest level has
`N / kappa` entries, which are evaluated at the fingerprint challenge and become
the leaves of the ordinary extension-field product tree. The reverse proof then
uses one packed column reduction per compact level:

1. Aggregate the compact coefficients against the current row tensor and then
   evaluate the resulting scalar polynomials at the fingerprint challenge.
2. Fix the column claims and the degree-`kappa-2` quotient before sampling the
   column challenge outside the interpolation domain.
3. Contract the child columns, evaluate their polynomials, and prove the
   resulting weighted Hadamard claim by cubic sumcheck.
4. Bind both child values before the fresh row-mixing challenge.

At child degree `d`, the paired rows number `N / (2 * kappa * d)`. Each
parent row has `2 * d * kappa` nonmonic coefficients, so ordinary column
aggregation has `N` coefficient slots per layer. Supplementary points have
the same order of work. The lower weighted sumcheck lengths sum to
`(N / kappa) * (1 - 1 / kappa)`. This is the fixed-column recursion and its
cost accounting uses those lengths.

For a one-shot proof, the bounded prover forms the supplementary-point
products from the low-width child coefficients as each packed layer is
proved. It accumulates the coefficients across rows before evaluating
the scalar polynomials at the fingerprint challenge, without allocating
a complete supplementary coefficient layer. The reusable preparation
still supports cached coefficients when proving repeatedly from the same
inputs.

For 1-, 2-, and 4-bit sources, the prover lifts packed coefficients one byte
at a time and uses an additive FFT with fixed GF(256) multiplication tables
to form the supplementary evaluations. It convolves the resulting small-field
coefficients in parallel across the supplementary points.

Ordinary subbyte columns fold the packed bit planes before field embedding.
The bounded prover reuses the ordinary columns' linear coefficients in the
leaf round and accumulates the supplementary constants as they are formed.
The higher-degree path on AVX2 without GFNI can evaluate the interpolated
children at the fingerprint before multiplication. All paths use the same
small-field interpolation domain and monomial quotient messages.
K1 keeps the source bytes in their packed layout and builds the first two
parent levels with word-wide bit operations. For high-degree binary nodes,
fingerprint evaluation groups columns by the number of one bits in each
subtree, sharing one evaluation across columns with the same count.
K2 and K4 interleave packed bit planes directly into leaf coefficients,
and multiply several first-level nodes in each machine word. On AVX2 or
GFNI, supplementary byte sums accumulate in GF(256) coordinates and
convert back to F128 at the end of the block. For an ablation, set


Both grand-product trees advance in lockstep. Both sides' messages are bound
before every shared challenge. The terminal functional has a row MLE point and
`kappa` arbitrary column weights; it is not generally an ordinary MLE query.

For small base fields, interpolation uses a true embedded GF(256) intermediate
field. Coordinate conversion is checked through the existing extension-field
embedding; unrelated subfield coordinate systems are not cast to each other.

## Bit wiring and the PCS

Bit wiring encodes `(witness_bit, address)` as `witness_bit + 2 * address` in the
tuple field. At `N = 2^30` its width is 31 bits, so the actual field is GF(2^32)
and `kappa = 4`. This differs from a permutation of untagged binary entries,
whose base field is GF(2) and whose packing factor is 128.

`wiring::prepare_bits_packed` performs challenge-independent preparation.
`prove_bits_prepared_packed` and `verify_bits_packed` return a `BitTensorClaim`:
128 column weights, low-bit-first row factors, and an evaluation on the original
packed witness. The public id and sigma tags are removed online. The two encoded
source values are checked separately; their original-bit functionals must agree
before they become one claim.

The single-instance end-to-end benchmark and its permutation PIOP comparison
use the same public circuit and packed witness. The PIOP comparison measures
online preparation and proof generation. The end-to-end benchmark includes
witness commitment, prover reductions, and PCS openings. See the repository
README for the benchmark commands.

The hardware implementation uses four-row VPCLMUL accumulators for coefficient
aggregation. For the GF(2^32), kappa-four compact layers, a GFNI affine transform
projects 64 input rows at once; its challenge-dependent matrices are built
online. Other shapes retain the scalar lookup implementation. Extension layers
and projected children reuse a separate bounded tree pool (slot 2), with the
same 32-GiB limit as the legacy Combined pool (slot 1). Reused storage is fully
overwritten; proof bytes and challenges are unchanged by either optimization.
The native K32 binary-witness adapter initializes both sides' leaf and parent
coefficient buffers directly with SIMD stores.

On GFNI and VPCLMUL targets, the GF(2^32) coefficient aggregator embeds contiguous coefficients
with GFNI into a bounded 16-KiB tile and immediately consumes that tile with
four-row VPCLMUL accumulators. It handles 3, 6, 8, 9, 12 and 16 coefficients per row.
Blocks below 64 rows and unsupported shapes or CPUs retain the original kernel.
On the VBMI path, the accumulator uses three carry-less products per four
rows and coefficient. It shares the precomputed XOR of the two weight limbs
across coefficients and reconstructs the cross term after accumulating a block.
 The K32 VPCLMUL path builds the first
extension-tree parents while each chunk of projected values is hot in cache.

Challenge-dependent evaluation matrices are built online. The fixed public
subfield embedding matrix is cached.

The tower path converts the shared low equality weights online to four
coordinates over GF(2^32), then
accumulates raw 32-bit polynomial products before reducing and recomposing them.
It retains the same GHASH field and source coefficient basis. The compact K32
path reuses the low-weight coordinates for both ordinary columns and supplementary
points. PCLMUL targets without VPCLMUL select it for sufficiently large blocks.
The native direct-quotient path can also use tower coordinates just for the
first quotient layer. It multiplies the unreduced K32 products
by each weight coordinate in registers, then reduces and recomposes the block
sums. This skips the intermediate quotient tile and its per-entry reductions.
The native path uses the fusion from 2^19 first-layer quotient rows (2^22
source values) and uses quotient tiles for smaller inputs.
Both tower paths include weight conversion in proving time.

On AVX2 targets the deferred K8 path accumulates each compact tile in GF(256)
tower coordinates. It decomposes the shared low equality weights once and
applies each high factor after completing the tile's sums. The K16 path folds
eight-row coefficient stripes with shared subset tables before applying the
outer weights and evaluating at the fingerprint.


The AVX2 column fold consumes compact row-major coefficients directly and
shares the low-weight subset tables across all stripes. On targets with the
full GFNI bit-bank instruction set, it uses the GFNI fold.

The packed weighted sumcheck derives the missing endpoint contribution from
the running weighted claim. It batch-inverts the eligible nonzero coordinates
once per layer and computes both endpoints for small rounds or zero coordinates
and prefixes. The same recovery applies to the bounded native extension-tree
kernel. Proof messages and challenges are identical for valid inputs.

## Indexed lookup with public addresses

The indexed lookup uses the packed permutation on value–address–counter
tuples. The input value width and tuple field width are separate. Use
`PublicSchedule::new_per_address` to size the counter field from the maximum
access count to any one address. The generator order must exceed this count.
Distinct address labels separate the counter cycles. `PublicSchedule::new`
retains the total-query bound for existing schedules.

`PublicSchedule::new_exact_counters` assigns a disjoint cycle of ranks to
each accessed address. For the `c` accesses to one address, let
`r_0, ..., r_(c-1)` be their consecutive ranks in access order. The left
tuple for access `j` contains rank `r_j` and the queried value. Its right
tuple contains rank `r_(j+1)` and the same queried value if `j + 1 < c`.
At the last access, the right tuple contains rank `r_0` and the original
table value. Each rank appears once on each side, so equality first binds
the queried value at `r_0` to the table value and then binds every other
query in the cycle to its predecessor. Unread table entries have no cycle.

For `N` queries, this needs `N` tuples per side before padding to the
packed-permutation shape. The ranks occupy `ceil(log2(max(N, 1)))` bits,
independent of table size and the most frequent address. Each tuple uses
the smallest supported subfield fitting both the rank and its `b` value
bits. Exact mode supports logical widths from 1 to 32 bits, subject to the
tuple field limit. At `N = 2^20`, twelve-bit values fit in GF(2^32) with
packing width four, while thirteen-bit values use GF(2^64) with packing
width two.

The packed prover forms tuple coefficients directly and consumes the bounded
preparation. Both returned equations refer to the original query and table
values. A caller using commitments authenticates these equations against the
original openings. The benchmark checks both equations directly on the sources
and compares with the same tuples materialized as dense F128 elements.

```sh
RUSTFLAGS="-C target-cpu=native" cargo bench -p mikros --bench lookup_bitwidth -- \
  --log-n 20 --bits 1,8,11,12,13,16,32 --table-log 8 --threads 1 \
  --counter-order exact --address-pattern hotspot \
  --reps 6 --warmups 1 --out target/paper-results/lookup-bitwidth
```

## Binary PLONK copy path

The single-instance binary PLONK circuit uses three wire columns and an IO
slot, padded to `4N` copy cells. At `N = 2^30`, a tagged cell needs 33 bits;
this path uses GF(2^64) coefficients and `kappa = 2`.

`prepare_bounded_from_fn` writes tagged rows directly into coefficient storage,
without first constructing and decoding bit-plane vectors. The compact K64
leaf aggregator generates parent columns and the constant quotient inside
bounded worker tiles, then immediately accumulates them. Terminal source
queries share row weights; the two witness queries use a joint packed scan.
Witness-dependent preparation, challenge-dependent tables and source query
evaluation all remain online. These changes preserve proof bytes and transcript
order.

With PCLMUL enabled at compile time, K64 multiplication uses reciprocal
polynomial reduction in the same field, replacing eight reduction-table reads
with two additional carryless products. The K64 leaf aggregator uses the product
of the child-column differences for the constant quotient. On PCLMUL targets
without the native vector path, it decomposes each low equality weight into two
GF(2^64) coordinates and accumulates the two parent columns and quotient in
one scan.

Run the full PLONK proof, including its configured PCS, with:

```sh
RUSTFLAGS="-C target-cpu=native" cargo bench -p mikros --bench circuit_sat -- \
  --log-n 30 --threads 64 --system mikros --reps 1 --warmups 0
```

K64 projection selects GFNI automatically for inputs of at least 64 KiB on
supported CPUs.  Native GFNI/AVX-512/VPCLMUL kernels require matching CPU
features and a native build; other CPUs retain the existing fallback paths.

For K32 tags (`kappa = 4`), the compact prover expands the highest Lagrange
coefficients with XORs and shifts. It aggregates the three highest product
terms in bounded tiles and derives the quadratic quotient by monic division
after aggregation. The column claims reuse the existing parent layer.
On native AVX-512 builds, VPCLMULQDQ multiplies and reduces four K32
polynomials at a time in the Lagrange kernel and in parent preparation.
The matching scalar quotient kernel covers builds without these instructions.
Online K32 row preparation writes each witness tile and builds its first two
parent layers together. The first parent coefficients feed the second layer
directly from registers. The packed bit-wiring adapter also evaluates the public
permutation tags with a four-lane F128 dot product on the same native targets.
 The tag registers feed
both parent layers directly.
On AVX-512VBMI CPUs, K32 GFNI embedding uses fixed byte-index tables to
write adjacent field values. For 16-column tiles the embedded vectors go
directly to the dot product.
The AVX-512 weighted sumcheck and consuming extension GKR recover the
endpoint at one from the current claim in eligible rounds. The full endpoint
calculation handles zero weights and zero equality prefixes.
The supplementary-point reference kernel uses shared byte tables and recovers the highest
non-leading sample coefficient from the weighted parent coefficients.
On PCLMUL builds without VPCLMUL, it can accumulate supplementary products in
unreduced form and reduce the four tower coordinates once per equality block.
Native K32 multiplication and delayed product reduction use the reciprocal of
the existing modulus, with the original table reduction retained for portable
builds. These changes preserve the field representation, proof messages and
challenge order.

K8 and K16 supplementary interpolation uses a public byte table whose entries
contain all off-domain evaluations in one packed word. For sufficiently large
AVX2 inputs, the prover streams the resulting products through bounded tiles.
It recovers the highest nonleading coefficient from the parent columns, so
the first layer accumulates only one coefficient per supplementary point.
K16 also uses AVX2 byte shuffles to reduce the products of degree-four children.
These kernels produce the same quotient and terminal claims.

For the complete single-instance PLONK proof at `2^20` gates, including FRI:

```sh
RUSTFLAGS="-C target-cpu=native" cargo bench -p mikros --bench bitwidth_instances -- \
  --worker --case single --bits 8 --log-gates 20 --threads 1 \
  --repetitions 3 --warmups 1 --seed 97
```
