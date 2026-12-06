//! Packed permutation proof (Algorithm 3, `alg:permutation` in the Mikros
//! IACR paper).
//!
//! The public index convention is A[row, column] = source[kappa * row + column].
//! A fixed reindexing places the upper and lower rows of Algorithm 3 next to
//! each other in memory.
//! Coefficient construction is challenge-independent, but depends on source
//! values and is charged online by copy-proof callers. CopyPreparationPlan
//! moves only fixed public label geometry and linear tables to setup. Every
//! challenge-dependent contraction, aggregation and proof message stays online.

use crate::{
    Error,
    bits::{PackedBits, decode_eight},
    field::{FastField, PolynomialEvaluation, SmallField, evaluate_linear, linear_tables},
    permutation::{CommittedStatement, PreparedPermutation},
    product_tree::Tree,
    profile::{Timings, elapsed},
    sumcheck::{LayerProof, TreeProof},
};
use flock_core::zerocheck::univariate_skip::{SplitEqGhash, build_eq};
use flock_field::{F128, F256Unreduced};
use flock_transcript::challenger::Challenger;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    sync::{Arc, OnceLock},
    time::Instant,
};

mod aggregate_gfni;
mod aggregate_kernel;
mod aggregate_samples;
mod aggregate_small;
mod aggregate_stream32;
mod aggregate_stream64;
mod aggregate_tower;
mod binary_fingerprint;
mod copy_preparation;
mod domain;
mod hadamard_aggregation;
mod projection_kernel;
mod row_preparation;
mod small_convolution;
mod small_samples;
mod subbyte_convolution;
mod subbyte_interpolation;
mod subbyte_parent;
mod subbyte_projection;
mod subbyte_samples;
mod subbyte_weight_tower;
mod subbyte_weights;
pub use copy_preparation::{CopyPreparationPlan, CopyPreparationTimings};
use domain::Domain;
pub use hadamard_aggregation::{
    hadamard_k64_certificate_with_output, hadamard_small_evaluations, hadamard_wide_certificate,
    warmup_hadamard_small, warmup_hadamard_wide,
};
pub use projection_kernel::{project_bit_linear_dense, project_bit_linear_pair};
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
pub(crate) use row_preparation::prepare_bit_tags_k32;
pub use row_preparation::prepare_bounded_from_fn;
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
pub use row_preparation::prepare_bounded_k32_from_blocks;

/// A deferred source query after removal of the public grand-product shift.
/// Rows use low-bit-first MLE coordinates; columns need not be an MLE tensor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub row_point: Vec<F128>,
    pub column_weights: Vec<F128>,
    pub value: F128,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackedLayerProof {
    pub columns: Vec<F128>,
    /// Coefficients in increasing monomial order, exactly kappa - 1 entries.
    pub quotient: Vec<F128>,
    pub sumcheck: LayerProof,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof {
    pub roots: [F128; 2],
    pub extension: [TreeProof; 2],
    /// Descending polynomial-tree levels, with both independently checked sides.
    pub packed_layers: Vec<[PackedLayerProof; 2]>,
}

impl Proof {
    pub fn field_elements(&self) -> usize {
        2 + self
            .extension
            .iter()
            .flat_map(|p| &p.layers)
            .map(|p| 3 * p.rounds.len() + 2)
            .sum::<usize>()
            + self
                .packed_layers
                .iter()
                .flatten()
                .map(|p| p.columns.len() + p.quotient.len() + 3 * p.sumcheck.rounds.len() + 2)
                .sum::<usize>()
    }
}

/// Owned, immutable, challenge-independent preparation for both input oracles.
pub struct Prepared {
    statement: CommittedStatement,
    kappa: usize,
    domain: Arc<Domain>,
    trees: [PreparedTree; 2],
}

/// Consumed by the bounded prover. Off-domain sample polynomials are produced
/// only when their messages are needed, and coefficient layers are released
/// after their last use. This changes storage lifetime, not proof messages.
pub struct BoundedPrepared(Prepared);

impl BoundedPrepared {
    pub fn statement(&self) -> &CommittedStatement {
        self.0.statement()
    }
    pub fn resident_bytes(&self) -> usize {
        self.0.resident_bytes()
    }
}

impl Prepared {
    pub fn statement(&self) -> &CommittedStatement {
        &self.statement
    }
    pub fn kappa(&self) -> usize {
        self.kappa
    }
    /// Owned coefficient capacities, including precomputed off-domain products.
    /// Shared public field/domain tables and original source storage are excluded.
    pub fn resident_bytes(&self) -> usize {
        self.trees
            .iter()
            .map(|t| {
                t.layers
                    .iter()
                    .chain(&t.samples)
                    .map(|p| p.bytes.capacity())
                    .sum::<usize>()
            })
            .sum()
    }
}

struct PreparedTree {
    layers: Vec<Polys>,
    samples: Vec<Polys>,
}

impl Drop for PreparedTree {
    fn drop(&mut self) {
        for layer in &mut self.layers {
            layer.release_coefficients();
        }
    }
}

/// Fixed-width, monic polynomials. The leading one is implicit; all other
/// coefficients use the actual field width, including packed single-bit fields.
#[derive(Clone)]
struct Polys {
    count: usize,
    degree: usize,
    bits: usize,
    stride: usize,
    bytes: Vec<u8>,
}

pub fn prepare(source: &PreparedPermutation) -> Result<Prepared, Error> {
    prepare_impl(source, false)
}

/// Witness-dependent preparation for a one-shot proof with bounded storage.
/// This and the deferred sample construction both belong in online time.
pub fn prepare_bounded(source: &PreparedPermutation) -> Result<BoundedPrepared, Error> {
    let (kappa, log_len) = shape(source.statement())?;
    let domain = domain(source.statement().width)?;
    let len = 1usize << log_len;
    let defer_k64 = kappa == 2
        && len >= 1 << 15
        && cfg!(all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ))
        && projection_kernel::available();
    let trees = [source.left(), source.right()].map(|bits| {
        if !defer_k64 {
            return prepare_tree_impl(bits, kappa, &domain, false, false);
        }
        // Keep the shape of the deferred level. Compact GKR generates its
        // coefficients inside the projection; ordinary GKR materializes them.
        PreparedTree {
            layers: vec![
                Polys::leaves(bits, len, 64, false),
                Polys {
                    count: len / 2,
                    degree: 2,
                    bits: 64,
                    stride: 16,
                    bytes: Vec::new(),
                },
            ],
            samples: Vec::new(),
        }
    });
    Ok(BoundedPrepared(Prepared {
        statement: *source.statement(),
        kappa,
        domain,
        trees,
    }))
}

/// Prepare a one-shot compact proof. For large ARM proofs, K64 and selected
/// single-worker fields omit the highest coefficient layer. Both bounded
/// provers evaluate those parents from the two children in each column.
pub fn prepare_bounded_for_compact(source: &PreparedPermutation) -> Result<BoundedPrepared, Error> {
    let (kappa, log_len) = shape(source.statement())?;
    let defer_top = rayon::current_num_threads() == 1
        && match kappa {
            4 | 8 => true,
            16 => log_len >= 17,
            32 => log_len >= 16,
            128 => log_len >= 18,
            _ => false,
        };
    if !cfg!(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    )) || (kappa != 2 && !defer_top)
        || log_len < 15
    {
        return prepare_bounded(source);
    }
    let domain = domain(source.statement().width)?;
    let count = 1 << log_len;
    // The evaluated K32 layer holds two F128 values per four original
    // rows and column. Cap its combined capacity at 16 MiB for both sides.
    let defer_k32_parents = kappa == 4 && (19..=20).contains(&log_len)
        && cfg!(target_feature = "sha3");
    let trees = [source.left(), source.right()].map(|source| {
        let bits = domain.base.base.bits;
        let depth = kappa.ilog2() as usize;
        let mut layers = Vec::with_capacity(depth + 1);
        layers.push(Polys::leaves(source, count, bits, false));
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        if bits == 16 && source.rows() == count {
            layers.extend(small_samples::k16_tower::prepare_two_levels(
                &layers[0],
                domain.base,
            ));
        }
        for _ in layers.len()..depth {
            if defer_k32_parents {
                layers.push(Polys {
                    count: count / 2,
                    degree: 2,
                    bits: 32,
                    stride: 8,
                    bytes: Vec::new(),
                });
            } else {
                layers.push(prepare_parent_layer(layers.last().unwrap(), kappa, &domain));
            }
        }
        layers.push(Polys {
            count: count / kappa,
            degree: kappa,
            bits,
            stride: 16,
            bytes: Vec::new(),
        });
        PreparedTree {
            layers,
            samples: Vec::new(),
        }
    });
    Ok(BoundedPrepared(Prepared {
        statement: *source.statement(),
        kappa,
        domain,
        trees,
    }))
}

/// Optional lower-memory preparation for one-shot ARM proofs over fields up to
/// eight bits. Keep the leaves, even coefficient layers, and the highest layer;
/// reconstruct each missing odd layer once when the bounded prover needs it.
/// Both preparation and reconstruction are online work. Reconstruction is
/// included in `Timings::packed_aggregate_ms`, and proof messages are unchanged.
/// Other architectures and larger fields retain `prepare_bounded`'s layout.
///
/// For padded length N, field width b, and s = log2(128 / b), each coefficient
/// layer occupies B = N*b/8 bytes. The two trees retain 2*(ceil(s/2)+1)*B bytes
/// instead of 2*(s+1)*B, excluding public tables and source oracles. This trades
/// extra parent construction for storage; it is not the default preparation.
pub fn prepare_bounded_with_checkpoints(
    source: &PreparedPermutation,
) -> Result<BoundedPrepared, Error> {
    let (kappa, _) = shape(source.statement())?;
    let domain = domain(source.statement().width)?;
    if !cfg!(target_arch = "aarch64") || !matches!(domain.base.base.bits, 1 | 2 | 4 | 8) {
        return prepare_bounded(source);
    }
    let trees = [
        prepare_checkpoint_tree(source.left(), kappa, &domain),
        prepare_checkpoint_tree(source.right(), kappa, &domain),
    ];
    Ok(BoundedPrepared(Prepared {
        statement: *source.statement(),
        kappa,
        domain,
        trees,
    }))
}

fn prepare_impl(source: &PreparedPermutation, reference: bool) -> Result<Prepared, Error> {
    let (kappa, _) = shape(source.statement())?;
    let domain = domain(source.statement().width)?;
    let trees = [
        prepare_tree(source.left(), kappa, &domain, reference),
        prepare_tree(source.right(), kappa, &domain, reference),
    ];
    Ok(Prepared {
        statement: *source.statement(),
        kappa,
        domain,
        trees,
    })
}

fn shape(statement: &CommittedStatement) -> Result<(usize, usize), Error> {
    let field = SmallField::for_width(statement.width)?;
    let kappa = 128 / field.bits;
    let len = crate::padded_len(statement.rows)?;
    if kappa < 2 || len < kappa * kappa {
        return Err(Error::Length);
    }
    Ok((kappa, len.ilog2() as usize))
}

fn domain(width: usize) -> Result<Arc<Domain>, Error> {
    static DOMAINS: [OnceLock<Arc<Domain>>; 7] = [const { OnceLock::new() }; 7];
    let base = FastField::for_width(width)?;
    if base.base.bits > 64 {
        return Err(Error::Width);
    }
    Ok(DOMAINS[base.base.bits.ilog2() as usize]
        .get_or_init(|| Arc::new(Domain::new(base)))
        .clone())
}

impl Polys {
    fn k64_buffer(len: usize) -> Vec<u8> {
        if reuse_k64_buffer(len) {
            crate::tree_pool::take_u8(POOL_SLOT, len)
        } else {
            vec![0; len]
        }
    }

    fn release_coefficients(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        if self.bits == 64 && reuse_k64_buffer(bytes.len()) {
            crate::tree_pool::give_u8(POOL_SLOT, bytes);
        }
    }

    /// Convert eight bit-sliced source rows together into the initial monic
    /// linear polynomials. The common SWAR transpose replaces a separate
    /// width-bit scan for every row; padded rows remain canonical zero.
    fn leaves(source: &PackedBits, count: usize, bits: usize, reference: bool) -> Self {
        if reference {
            return Self::generate(count, 1, bits, |i, out| {
                out[0] = if i < source.rows() { source.row(i) } else { 0 };
            });
        }
        let stride = bits.div_ceil(8);
        let len = (count * bits).div_ceil(8);
        let mut bytes = if bits == 64 {
            Self::k64_buffer(len)
        } else {
            vec![0; len]
        };
        let same_binary_layout = bits == 1 && source.width() <= 1;
        let aligned_subbyte = source.rows().is_multiple_of(8)
            && matches!((source.width(), bits), (2, 2) | (3 | 4, 4));
        if same_binary_layout || aligned_subbyte || matches!(bits, 8 | 16 | 32 | 64) {
            if same_binary_layout {
                // A one-column oracle already has the leaf coefficient layout.
                // Its last partial byte is canonical and the remaining bytes stay zero.
                bytes[..source.bytes().len()].copy_from_slice(source.bytes());
            } else if aligned_subbyte {
                crate::bits::decode_subbyte_aligned_into(
                    source,
                    &mut bytes[..source.rows() / 8 * bits],
                    bits,
                );
            } else {
                crate::bits::decode_rows_into(source, &mut bytes, bits);
            }
            return Self {
                count,
                degree: 1,
                bits,
                stride,
                bytes,
            };
        }
        // Eight field elements occupy exactly `bits` bytes, even for the
        // 1-, 2- and 4-bit subfields. Each worker owns disjoint output bytes.
        bytes
            .par_chunks_mut(bits)
            .enumerate()
            .with_min_len(256)
            .for_each(|(group, dst)| {
                if group * 8 >= source.rows() {
                    return;
                }
                let values = decode_eight(source, group);
                if bits < 8 {
                    for (row, &value) in values.iter().enumerate().take(dst.len() * 8 / bits) {
                        let offset = row * bits;
                        dst[offset / 8] |= (value as u8) << (offset % 8);
                    }
                } else {
                    for (out, value) in dst.chunks_mut(stride).zip(values) {
                        out.copy_from_slice(&value.to_le_bytes()[..stride]);
                    }
                }
            });
        Self {
            count,
            degree: 1,
            bits,
            stride,
            bytes,
        }
    }

    fn generate<F>(count: usize, degree: usize, bits: usize, f: F) -> Self
    where
        F: Fn(usize, &mut [u128]) + Sync + Send,
    {
        Self::generate_prefix(count, count, degree, bits, f)
    }

    /// Materialize an active prefix while preserving the full zero-padded
    /// polynomial layout. Public geometry, never witness values, chooses it.
    fn generate_prefix<F>(count: usize, active: usize, degree: usize, bits: usize, f: F) -> Self
    where
        F: Fn(usize, &mut [u128]) + Sync + Send,
    {
        assert!(active <= count);
        let width = degree * bits;
        let stride = width.div_ceil(8);
        let mut bytes = vec![0u8; (count * width).div_ceil(8)];
        if width < 8 {
            let per_byte = 8 / width;
            bytes[..(active * width).div_ceil(8)]
                .par_iter_mut()
                .enumerate()
                .for_each_init(
                    || vec![0; degree],
                    |coeff, (block, dst)| {
                        let mut word = 0u8;
                        for r in 0..per_byte.min(active - block * per_byte) {
                            f(block * per_byte + r, coeff);
                            let value = coeff
                                .iter()
                                .enumerate()
                                .fold(0u8, |v, (j, &a)| v | ((a as u8) << (j * bits)));
                            word |= value << (r * width);
                        }
                        *dst = word;
                    },
                );
        } else {
            bytes[..active * stride]
                .par_chunks_mut(stride)
                .enumerate()
                .with_min_len(256)
                .for_each_init(
                    || vec![0; degree],
                    |coeff, (i, dst)| {
                        f(i, coeff);
                        dst.fill(0);
                        for (j, &a) in coeff.iter().enumerate() {
                            if bits < 8 {
                                dst[j * bits / 8] |= (a as u8) << ((j * bits) % 8);
                            } else {
                                let n = bits / 8;
                                dst[j * n..(j + 1) * n].copy_from_slice(&a.to_le_bytes()[..n]);
                            }
                        }
                    },
                );
        }
        Self {
            count,
            degree,
            bits,
            stride,
            bytes,
        }
    }
    #[inline]
    fn coefficient(&self, node: usize, j: usize) -> u128 {
        debug_assert!(node < self.count && j < self.degree);
        let bit = (node * self.degree + j) * self.bits;
        if self.bits < 8 {
            return ((self.bytes[bit / 8] >> (bit % 8)) & ((1u8 << self.bits) - 1)) as u128;
        }
        let mut raw = [0; 16];
        let n = self.bits / 8;
        raw[..n].copy_from_slice(&self.bytes[bit / 8..bit / 8 + n]);
        u128::from_le_bytes(raw)
    }
    #[inline]
    fn word(&self, node: usize) -> u128 {
        let width = self.degree * self.bits;
        assert!(width <= 128);
        if width < 8 {
            let bit = node * width;
            return ((self.bytes[bit / 8] >> (bit % 8)) & ((1u8 << width) - 1)) as u128;
        }
        let mut out = [0; 16];
        out[..self.stride]
            .copy_from_slice(&self.bytes[node * self.stride..(node + 1) * self.stride]);
        u128::from_le_bytes(out)
    }
}

fn reuse_k64_buffer(len: usize) -> bool {
    // Large proof configurations can release their full-size layers
    // immediately. Reuse only the mid-sized allocation regime.
    (1024 * 1024..=64 * 1024 * 1024).contains(&len)
}

fn prepare_tree(bits: &PackedBits, kappa: usize, domain: &Domain, reference: bool) -> PreparedTree {
    prepare_tree_impl(bits, kappa, domain, reference, true)
}

fn prepare_tree_impl(
    bits: &PackedBits,
    kappa: usize,
    domain: &Domain,
    reference: bool,
    cache_samples: bool,
) -> PreparedTree {
    let len = crate::padded_len(bits.rows()).unwrap();
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi",
        target_feature = "gfni",
        target_feature = "vpclmulqdq"
    ))]
    if !reference
        && !cache_samples
        && domain.base.base.bits == 16
        && bits.rows() == len
        && len >= 1024
    {
        return PreparedTree {
            layers: Vec::from(small_samples::parents16::prepare_aligned(bits, domain.base)),
            samples: Vec::new(),
        };
    }
    let mut layers = vec![Polys::leaves(bits, len, domain.base.base.bits, reference)];
    let mut samples = Vec::with_capacity(kappa.ilog2() as usize);
    if !reference && !cache_samples && append_fused_parent_layers(&mut layers, domain) {
        return PreparedTree { layers, samples };
    }
    for _ in 0..kappa.ilog2() {
        let prev = layers.last().unwrap();
        let next = prepare_parent_layer(prev, kappa, domain);
        if cache_samples
            && !defer_small_samples(prev)
            && !small_samples::compact_samples_enabled(prev)
        {
            samples.push(prepare_parent_samples(prev, kappa, domain));
        }
        layers.push(next);
    }
    PreparedTree { layers, samples }
}

fn prepare_checkpoint_tree(bits: &PackedBits, kappa: usize, domain: &Domain) -> PreparedTree {
    debug_assert!(matches!(domain.base.base.bits, 1 | 2 | 4 | 8));
    let len = crate::padded_len(bits.rows()).unwrap();
    let mut layers = vec![Polys::leaves(bits, len, domain.base.base.bits, false)];
    for level in 1..=kappa.ilog2() as usize {
        let parent = prepare_parent_layer(layers.last().unwrap(), kappa, domain);
        layers.push(parent);
        // The just-consumed child is now reproducible from its even checkpoint.
        // Drop its allocation immediately, before constructing another layer or
        // the other tree. Leave the shape metadata intact for proof traversal.
        if level.is_multiple_of(2) {
            layers[level - 1].release_coefficients();
        }
    }
    PreparedTree {
        layers,
        samples: Vec::new(),
    }
}

fn append_fused_parent_layers(layers: &mut Vec<Polys>, domain: &Domain) -> bool {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if layers[0].bits == 32 && layers[0].count >= 16 {
        layers.extend(aggregate_stream32::aarch64::prepare_layers(
            &layers[0],
            domain.base,
        ));
        return true;
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi",
        target_feature = "gfni",
        target_feature = "vpclmulqdq"
    ))]
    {
        debug_assert_eq!(layers.len(), 1);
        let leaves = &layers[0];
        if let Some(parents) = subbyte_parent::prepare_k2_layers(leaves) {
            layers.extend(parents);
            return true;
        }
        if let Some(parents) = subbyte_parent::prepare_k4_layers(leaves) {
            layers.extend(parents);
            return true;
        }
        if leaves.bits == 16 && leaves.count >= 64 {
            layers.extend(small_samples::parents16::prepare_layers(
                leaves,
                domain.base,
            ));
            return true;
        }
        if leaves.bits == 8 && leaves.count >= 256 {
            layers.extend(small_samples::parents8::prepare_layers(leaves, domain.base));
            return true;
        }
    }
    let _ = (layers, domain);
    false
}

fn defer_small_samples(prev: &Polys) -> bool {
    // count * degree is invariant throughout the compact tree, so deferred
    // layers form a suffix of the cached sample vector.
    matches!(prev.bits, 8 | 16)
        && prev.degree >= (128 / prev.bits) / 4
        && prev.count * prev.degree >= 4096
}

fn prepare_parent_layer(prev: &Polys, kappa: usize, domain: &Domain) -> Polys {
    prepare_parent_layer_prefix(prev, kappa, domain, prev.count)
}

/// Children are adjacent kappa-column rows. A partial first child activates
/// its columns; any part of the second child still fits that same prefix.
fn active_parent_nodes(active: usize, kappa: usize) -> usize {
    active / (2 * kappa) * kappa + (active % (2 * kappa)).min(kappa)
}

fn prepare_parent_layer_prefix(
    prev: &Polys,
    kappa: usize,
    domain: &Domain,
    active: usize,
) -> Polys {
    let d = prev.degree;
    let rows = prev.count / kappa / 2;
    let active = active_parent_nodes(active, kappa);
    if matches!(prev.bits, 1 | 2 | 4) {
        return subbyte_parent::prepare(prev, kappa, active, domain.base);
    }
    let byte_parent = matches!(prev.bits, 8 | 16);
    let wide_parent = matches!((prev.bits, d), (32, 1 | 2) | (64, 1));
    if byte_parent || wide_parent {
        return small_samples::prepare_parents(prev, domain, active, true);
    }
    Polys::generate_prefix(rows * kappa, active, 2 * d, prev.bits, |node, out| {
        let row = node / kappa;
        let column = node % kappa;
        let a = 2 * row * kappa + column;
        let b = a + kappa;
        if prev.bits == 32 && d <= 2 {
            let a0 = prev.coefficient(a, 0);
            let b0 = prev.coefficient(b, 0);
            let p0 = domain.base.multiply(a0, b0);
            out[0] = p0;
            if d == 1 {
                out[1] = a0 ^ b0;
            } else {
                let a1 = prev.coefficient(a, 1);
                let b1 = prev.coefficient(b, 1);
                let p1 = domain.base.multiply(a1, b1);
                // Monic quadratics: three products replace four while
                // preserving every coefficient, including padded X^2.
                out[1] = domain.base.multiply(a0 ^ a1, b0 ^ b1) ^ p0 ^ p1;
                out[2] = p1 ^ a0 ^ b0;
                out[3] = a1 ^ b1;
            }
            return;
        }
        out.fill(0);
        for i in 0..d {
            let ai = prev.coefficient(a, i);
            out[i + d] ^= ai ^ prev.coefficient(b, i);
            for j in 0..d {
                out[i + j] ^= domain.base.multiply(ai, prev.coefficient(b, j));
            }
        }
    })
}

fn prepare_parent_samples(prev: &Polys, kappa: usize, domain: &Domain) -> Polys {
    prepare_parent_samples_prefix(prev, kappa, domain, prev.count)
}

fn prepare_parent_samples_prefix(
    prev: &Polys,
    kappa: usize,
    domain: &Domain,
    active: usize,
) -> Polys {
    if subbyte_samples::enabled(prev) {
        return subbyte_samples::prepare(prev, domain, active);
    }
    if matches!(prev.bits, 8 | 16) {
        return small_samples::prepare(prev, domain, active);
    }
    let d = prev.degree;
    let rows = prev.count / kappa / 2;
    Polys::generate_prefix(
        rows * (kappa - 1),
        active.div_ceil(2 * kappa) * (kappa - 1),
        2 * d,
        domain.field.base.bits,
        |node, out| {
            let row = node / (kappa - 1);
            let sample = node % (kappa - 1);
            supplementary_product(prev, domain, row, &domain.off_weights[sample], out);
        },
    )
}

/// Interpolate both monic children coefficientwise at a supplementary
/// point, then multiply over the interpolation field. Their leading
/// coefficients stay one because the interpolation weights sum to one.
fn supplementary_product(
    prev: &Polys,
    domain: &Domain,
    row: usize,
    weights: &[u128],
    out: &mut [u128],
) {
    #[cfg(target_arch = "aarch64")]
    if prev.bits == 8 {
        return supplementary_product8(prev, domain, row, weights, out);
    }
    let degree = prev.degree;
    let upper = 2 * row * domain.kappa;
    let lower = upper + domain.kappa;
    let mut a = [0u128; 64];
    let mut b = [0u128; 64];
    for (column, &weight) in weights.iter().enumerate() {
        for nu in 0..degree {
            a[nu] ^= domain
                .field
                .multiply(weight, domain.lift(prev.coefficient(upper + column, nu)));
            b[nu] ^= domain
                .field
                .multiply(weight, domain.lift(prev.coefficient(lower + column, nu)));
        }
    }
    out.fill(0);
    for i in 0..degree {
        out[i + degree] ^= a[i] ^ b[i];
        for j in 0..degree {
            out[i + j] ^= domain.field.multiply(a[i], b[j]);
        }
    }
}

/// The K8 path uses the same public GF256 product table as its parent
/// convolution. Keeping these byte coefficients typed avoids the generic
/// wide-field multiplication dispatch in each interpolation/convolution term.
#[cfg(target_arch = "aarch64")]
fn supplementary_product8(
    prev: &Polys,
    domain: &Domain,
    row: usize,
    weights: &[u128],
    out: &mut [u128],
) {
    debug_assert_eq!((prev.bits, domain.field.base.bits), (8, 8));
    debug_assert_eq!(prev.stride, prev.degree);
    let products = small_samples::byte_products(domain.field);
    let degree = prev.degree;
    let upper = 2 * row * domain.kappa * prev.stride;
    let lower = upper + domain.kappa * prev.stride;
    let left = &prev.bytes[upper..lower];
    let right = &prev.bytes[lower..lower + domain.kappa * prev.stride];
    let mut a = [0u8; 64];
    let mut b = [0u8; 64];
    for ((left, right), &weight) in left
        .chunks_exact(degree)
        .zip(right.chunks_exact(degree))
        .zip(weights)
    {
        let table = &products[weight as usize];
        for ((av, bv), (&left, &right)) in a[..degree]
            .iter_mut()
            .zip(&mut b[..degree])
            .zip(left.iter().zip(right))
        {
            *av ^= table[left as usize];
            *bv ^= table[right as usize];
        }
    }
    out.fill(0);
    for i in 0..degree {
        out[i + degree] ^= u128::from(a[i] ^ b[i]);
        let table = &products[a[i] as usize];
        for j in 0..degree {
            out[i + j] ^= u128::from(table[b[j] as usize]);
        }
    }
}

pub(crate) struct DenseTree {
    layers: Vec<Vec<F128>>,
    log_len: usize,
    recycle: bool,
    retain_leaves: bool,
}
const POOL_SLOT: usize = 2;

impl Drop for DenseTree {
    fn drop(&mut self) {
        for values in &mut self.layers {
            if self.recycle && !values.is_empty() {
                crate::tree_pool::give_f128(POOL_SLOT, std::mem::take(values));
            }
        }
    }
}
impl Tree for DenseTree {
    fn log_len(&self) -> usize {
        self.log_len
    }
    fn root(&self) -> F128 {
        self.layers.last().unwrap()[0]
    }
    fn layer(&self, level: usize) -> Cow<'_, [F128]> {
        Cow::Borrowed(&self.layers[level])
    }
    fn take_dense_layer(&mut self, level: usize) -> Option<Vec<F128>> {
        if self.recycle || (level == 0 && self.retain_leaves) {
            return None;
        }
        Some(std::mem::take(&mut self.layers[level]))
    }
    fn release_layer(&mut self, level: usize) {
        if level == 0 && self.retain_leaves {
            return;
        }
        let values = std::mem::take(&mut self.layers[level]);
        if self.recycle {
            crate::tree_pool::give_f128(POOL_SLOT, values);
        }
    }
}

fn extension_tree(
    prepared: &PreparedTree,
    base: &FastField,
    z: F128,
    p: &mut Timings,
    recycle: bool,
) -> DenseTree {
    let start = Instant::now();
    let highest = prepared.layers.last().unwrap();
    let mut first = crate::tree_pool::take_f128(POOL_SLOT, highest.count);
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if matches!(highest.bits, 1 | 4 | 8 | 16 | 32) && highest.bytes.is_empty() {
        let children = &prepared.layers[prepared.layers.len() - 2];
        debug_assert_eq!(
            (
                children.bits,
                children.degree * children.bits,
                children.stride
            ),
            (highest.bits, 64, 8)
        );
        let mut power = F128::ONE;
        let mut basis = Vec::with_capacity(64);
        for _ in 0..children.degree {
            basis.extend(base.base.basis().iter().map(|&b| b * power));
            power *= z;
        }
        let tables = linear_tables(&basis);
        if highest.bits == 32 && rayon::current_num_threads() == 1 {
            let mut next = crate::tree_pool::take_f128(POOL_SLOT, highest.count / 2);
            projection_kernel::project_k32_monic_with_next(
                &children.bytes,
                &tables,
                power,
                &mut first,
                &mut next,
            );
            // SAFETY: the checked projection initialized both layers.
            let first = unsafe { crate::kernels::initialized_f128(first) };
            let next = unsafe { crate::kernels::initialized_f128(next) };
            p.coefficient_eval_ms += elapsed(start);
            return build_extension_tree::<true>(first, Some(next), p, recycle);
        }
        match highest.bits {
            32 => projection_kernel::project_monic_parents::<4, 64>(
                &children.bytes,
                &tables,
                power,
                &mut first,
            ),
            16 => projection_kernel::project_monic_parents::<8, 128>(
                &children.bytes,
                &tables,
                power,
                &mut first,
            ),
            8 => projection_kernel::project_monic_parents::<16, 256>(
                &children.bytes,
                &tables,
                power,
                &mut first,
            ),
            4 => projection_kernel::project_monic_parents::<32, 512>(
                &children.bytes,
                &tables,
                power,
                &mut first,
            ),
            1 => projection_kernel::project_monic_parents::<128, 2048>(
                &children.bytes,
                &tables,
                power,
                &mut first,
            ),
            _ => unreachable!(),
        }
        // SAFETY: the checked projection wrote every output field.
        let first = unsafe { crate::kernels::initialized_f128(first) };
        p.coefficient_eval_ms += elapsed(start);
        return build_extension_tree::<false>(first, None, p, recycle);
    }
    let mut projected = false;
    let mut parents = None;
    // Each top polynomial fits in one 128-bit word. The byte-linear map
    // evaluates the packed coefficients directly in their existing order.
    let dense_small = (highest.bits == 16
        || (cfg!(target_arch = "aarch64") && matches!(highest.bits, 1 | 2 | 4 | 8)))
        && highest.count >= 2048
        && projection_kernel::available();
    if (dense_small || matches!(highest.bits, 32 | 64)) && highest.stride == 16 {
        let mut power = F128::ONE;
        let mut basis = Vec::with_capacity(128);
        for _ in 0..highest.degree {
            basis.extend(base.base.basis().iter().map(|&b| b * power));
            power *= z;
        }
        let mut parent_buffer = ((dense_small || highest.bits == 32)
            && highest.count >= 2048
            && cfg!(all(
                target_arch = "x86_64",
                target_feature = "avx512f",
                target_feature = "vpclmulqdq"
            ))
            && projection_kernel::available())
        .then(|| crate::tree_pool::take_f128(POOL_SLOT, highest.count / 2));
        projected = (dense_small || highest.bits == 32 || gfni_k64_projection(highest.bytes.len()))
            && projection_kernel::project_dense(
                &highest.bytes,
                highest.stride,
                &basis,
                power,
                &mut first,
                parent_buffer.as_deref_mut(),
            );
        if projected {
            // SAFETY: successful projection initialized every requested parent.
            parents =
                parent_buffer.map(|values| unsafe { crate::kernels::initialized_f128(values) });
        } else {
            projection_kernel::project_dense_portable(&highest.bytes, &basis, power, &mut first);
            projected = true;
        }
    }
    if !projected && use_direct_projection(base, highest.count, 32) {
        for (i, dst) in first.iter_mut().enumerate() {
            let value = (0..highest.degree).rev().fold(F128::ONE, |acc, degree| {
                acc * z + base.embed(highest.coefficient(i, degree))
            });
            dst.write(value);
        }
        projected = true;
    }
    if !projected {
        let evaluator = PolynomialEvaluation::new(base.base, highest.degree * highest.bits, z);
        first
            .par_iter_mut()
            .enumerate()
            .with_min_len(1024)
            .for_each(|(i, dst)| {
                dst.write(evaluator.evaluate(highest.word(i)));
            });
    }
    // SAFETY: the parallel traversal initialized each logical output slot.
    let first = unsafe { crate::kernels::initialized_f128(first) };
    // When projection built the first parents, their time is included here.
    p.coefficient_eval_ms += elapsed(start);
    build_extension_tree::<false>(first, parents, p, recycle)
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
fn extension_from_evaluated_k32(
    leaves: &Polys,
    base: &FastField,
    z: F128,
    timings: &mut Timings,
) -> (DenseTree, Vec<F128>) {
    let start = Instant::now();
    let mut quadratics = crate::tree_pool::take_f128(POOL_SLOT, leaves.count / 2);
    let mut first = crate::tree_pool::take_f128(POOL_SLOT, leaves.count / 4);
    let mut next = crate::tree_pool::take_f128(POOL_SLOT, leaves.count / 8);
    let basis = base.base.basis();
    let images: Vec<_> = basis.iter().copied().chain(basis.iter().map(|&x| x * z)).collect();
    let tables = linear_tables(&images);
    projection_kernel::project_k32_coefficients_with_next(
        &leaves.bytes, &tables, z.square(), base.reduction_constants32(),
        &mut quadratics, &mut first, &mut next,
    );
    // SAFETY: each input group initializes every requested output slot.
    let [quadratics, first, next] =
        unsafe { [quadratics, first, next].map(|v| crate::kernels::initialized_f128(v)) };
    timings.coefficient_eval_ms += elapsed(start);
    (build_extension_tree::<true>(first, Some(next), timings, false), quadratics)
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
fn contract_evaluated_k32_parents(quadratics: &[F128], rho: &[F128]) -> [Vec<F128>; 2] {
    let rows = quadratics.len() / 8;
    let mut even = crate::tree_pool::take_f128(POOL_SLOT, rows);
    let mut odd = crate::tree_pool::take_f128(POOL_SLOT, rows);
    projection_kernel::contract_evaluated_k32_children(quadratics, rho, &mut even, &mut odd);
    // SAFETY: the contraction initializes both complete parity slices.
    unsafe { [even, odd].map(|v| crate::kernels::initialized_f128(v)) }
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
fn extension_from_evaluated_k16(
    layer: &Polys,
    tables: &[[F128; 256]],
    monic: F128,
    timings: &mut Timings,
) -> (DenseTree, Vec<F128>) {
    let start = Instant::now();
    let mut quartics = crate::tree_pool::take_f128(POOL_SLOT, layer.count);
    let mut first = crate::tree_pool::take_f128(POOL_SLOT, layer.count / 2);
    let mut next = crate::tree_pool::take_f128(POOL_SLOT, layer.count / 4);
    projection_kernel::project_k16_quartics_with_parents(
        &layer.bytes,
        tables,
        monic,
        &mut quartics,
        &mut first,
        &mut next,
    );
    // SAFETY: each producer initializes all four-block outputs.
    let [quartics, first, next] =
        unsafe { [quartics, first, next].map(|v| crate::kernels::initialized_f128(v)) };
    timings.coefficient_eval_ms += elapsed(start);
    (
        build_extension_tree::<true>(first, Some(next), timings, false),
        quartics,
    )
}

fn build_extension_tree<const REGISTER_PAIRS: bool>(
    first: Vec<F128>,
    parents: Option<Vec<F128>>,
    p: &mut Timings,
    recycle: bool,
) -> DenseTree {
    let start = Instant::now();
    let log_len = first.len().ilog2() as usize;
    let mut layers = vec![first];
    layers.extend(parents);
    while layers.last().unwrap().len() > 1 {
        let prev = layers.last().unwrap();
        let mut next = crate::tree_pool::take_f128(POOL_SLOT, prev.len() / 2);
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        if REGISTER_PAIRS {
            projection_kernel::multiply_extension_pairs(prev, &mut next);
            // SAFETY: the register kernel initializes every destination.
            layers.push(unsafe { crate::kernels::initialized_f128(next) });
            continue;
        }
        next.par_chunks_mut(4096)
            .enumerate()
            .for_each(|(block, dst)| crate::kernels::multiply_pairs(prev, block * 4096, dst));
        // SAFETY: all disjoint output chunks were initialized by multiply_pairs.
        layers.push(unsafe { crate::kernels::initialized_f128(next) });
    }
    p.extension_build_ms += elapsed(start);
    DenseTree {
        layers,
        log_len,
        recycle,
        retain_leaves: false,
    }
}

/// Build the full-field tree directly from dense source elements. Padding is
/// the fingerprint shift applied to zero source entries.
pub(crate) fn dense_extension_tree(
    input: &[F128],
    padded: usize,
    z: F128,
    p: &mut Timings,
) -> DenseTree {
    let start = Instant::now();
    let mut leaves = crate::tree_pool::take_f128(POOL_SLOT, padded);
    let (live, padding) = leaves.split_at_mut(input.len());
    live.par_iter_mut()
        .zip(input)
        .with_min_len(2048)
        .for_each(|(leaf, &a)| {
            leaf.write(z + a);
        });
    padding.fill(std::mem::MaybeUninit::new(z));
    // SAFETY: the parallel traversal and the padding write cover all leaves.
    let leaves = unsafe { crate::kernels::initialized_f128(leaves) };
    p.coefficient_eval_ms += elapsed(start);
    build_extension_tree::<false>(leaves, None, p, true)
}

/// Aggregate base/intermediate-field coefficients before evaluating at z.
fn aggregate(
    polys: &Polys,
    columns: usize,
    field: &FastField,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    let rows = polys.count / columns;
    assert_eq!(rows, 1usize << point.len());
    let small = polys.bits == field.base.bits && matches!(polys.bits, 8 | 16);
    if small && rows <= 32 {
        return aggregate_small::direct(polys, columns, field, point, powers);
    }
    if small && rows >= 256 {
        return aggregate_small::bit_planes(polys, columns, field, point, powers);
    }
    aggregate_coefficients(polys, columns, field, point)
        .chunks_exact(polys.degree)
        .map(|coeff| evaluate_aggregated_coefficients(coeff.iter().copied(), powers))
        .collect()
}

fn aggregate_coefficients(
    polys: &Polys,
    columns: usize,
    field: &FastField,
    point: &[F128],
) -> Vec<F128> {
    if matches!(polys.bits, 1 | 2 | 4) && point.len() >= 4 {
        return aggregate_small::subbyte_coefficients(polys, columns, field, point);
    }
    let eq = SplitEqGhash::with_n_hi(point, point.len() / 2);
    assert_eq!(polys.count / columns, eq.hi.len() * eq.lo.len());
    let count = columns * polys.degree;
    let plan = aggregate_kernel::Plan::new(polys, columns, field, &eq.lo);
    (0..eq.hi.len())
        .into_par_iter()
        .map(|block| {
            plan.block(block * eq.lo.len())
                .into_iter()
                .map(|s| s * eq.hi[block])
                .collect::<Vec<_>>()
        })
        .reduce(
            || vec![F128::ZERO; count],
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(b) {
                    *x += y;
                }
                a
            },
        )
}

fn evaluate_aggregated_coefficients(
    coefficients: impl ExactSizeIterator<Item = F128>,
    powers: &[F128],
) -> F128 {
    // The row weights sum to one, so the aggregate is also monic.
    let leading = powers[coefficients.len()];
    coefficients
        .zip(powers)
        .fold(leading, |sum, (coefficient, &power)| {
            sum + coefficient * power
        })
}

fn use_direct_projection(field: &FastField, count: usize, limit: usize) -> bool {
    matches!(field.base.bits, 8 | 16) && count <= limit
}

// On tiny layers, a direct dot product costs less than building a complete
// challenge-dependent 256-entry table for every byte of both child matrices.
fn project_small_children(
    polys: &Polys,
    domain: &Domain,
    scales: &[F128],
    constant: F128,
) -> [Vec<F128>; 2] {
    let degree = polys.degree;
    let kappa = domain.kappa;
    [0, 1].map(|side| {
        let mut out = crate::tree_pool::take_f128(POOL_SLOT, polys.count / kappa / 2);
        for (row, dst) in out.iter_mut().enumerate() {
            let mut sum = F256Unreduced::ZERO;
            let first = (2 * row + side) * kappa;
            for (col, scales) in scales.chunks_exact(degree).enumerate() {
                for (i, &scale) in scales.iter().enumerate() {
                    let coeff = domain.base.embed(polys.coefficient(first + col, i));
                    sum ^= coeff.mul_unreduced(scale);
                }
            }
            // The column weights sum to one, so the leading term is implicit.
            dst.write(constant + sum.reduce());
        }
        // SAFETY: Every slot was written above.
        unsafe { crate::kernels::initialized_f128(out) }
    })
}

fn gfni_k64_projection(input_bytes: usize) -> bool {
    // Amortize challenge-dependent matrix setup on large K64 inputs. The
    // projection kernel checks GFNI/AVX-512 support and retains its fallback.
    input_bytes >= 64 * 1024
}

/// Fuse column contraction and polynomial evaluation into public byte-linear
/// tables. The online scan contains table lookups and XOR, with no per-node
/// extension multiplication. Each row's implicit leading coefficient is one.
fn packed_children(
    polys: &Polys,
    domain: &Domain,
    rho: &[F128],
    powers: &[F128],
) -> [Vec<F128>; 2] {
    let kappa = domain.kappa;
    let bases: Vec<Vec<F128>> = rho
        .iter()
        .map(|&weight| {
            let basis: Vec<_> = powers[..polys.degree]
                .iter()
                .flat_map(|&z| {
                    domain
                        .base
                        .base
                        .basis()
                        .iter()
                        .map(move |&b| b * z * weight)
                })
                .collect();
            basis
        })
        .collect();
    let rows = polys.count / kappa / 2;
    let mut a = crate::tree_pool::take_f128(POOL_SLOT, rows);
    let mut b = crate::tree_pool::take_f128(POOL_SLOT, rows);
    // K64/kappa=2 leaves have the same 16-byte physical row shape as
    // K32/kappa=4 leaves. The GFNI map depends on the supplied bit images,
    // not on the subfield used to represent those bits.
    let k32 = polys.bits == 32 && kappa == 4 && polys.degree <= 2;
    let k64 = polys.bits == 64 && kappa == 2 && polys.degree == 1;
    let projected = if k32 || k64 {
        let basis: Vec<F128> = bases.iter().flatten().copied().collect();
        let mut projected = (k32 || gfni_k64_projection(polys.bytes.len()))
            && projection_kernel::project(
                &polys.bytes,
                kappa * polys.stride,
                &basis,
                powers[polys.degree],
                &mut a,
                &mut b,
            );
        if !projected {
            if polys.degree == 1 {
                projection_kernel::project_portable::<16>(
                    &polys.bytes,
                    &basis,
                    powers[1],
                    &mut a,
                    &mut b,
                );
            } else {
                projection_kernel::project_portable::<32>(
                    &polys.bytes,
                    &basis,
                    powers[2],
                    &mut a,
                    &mut b,
                );
            }
            projected = true;
        }
        projected
    } else {
        false
    };
    if !projected {
        let tables: Vec<_> = bases.iter().map(|basis| linear_tables(basis)).collect();
        a.par_iter_mut()
            .zip(b.par_iter_mut())
            .enumerate()
            .with_min_len(1024)
            .for_each(|(row, (a, b))| {
                let mut av = powers[polys.degree];
                let mut bv = powers[polys.degree];
                for j in 0..kappa {
                    av += evaluate_linear(&tables[j], polys.word(2 * row * kappa + j));
                    bv += evaluate_linear(&tables[j], polys.word((2 * row + 1) * kappa + j));
                }
                a.write(av);
                b.write(bv);
            });
    }
    // SAFETY: the selected kernel initializes every a/b slot.
    unsafe {
        [
            crate::kernels::initialized_f128(a),
            crate::kernels::initialized_f128(b),
        ]
    }
}

/// The lockstep proof uses the same challenge and layout on both sides.
/// Byte-aligned K8/K16 layers share a dot product's scales at small sizes
/// and one affine lookup table per physical byte at larger sizes.
fn packed_children_batch<const N: usize>(
    polys: [&Polys; N],
    domain: &Domain,
    rho: &[F128],
    powers: &[F128],
) -> [[Vec<F128>; 2]; N] {
    let left = polys[0];
    if matches!(left.bits, 1 | 2 | 4) {
        return subbyte_projection::children(polys, domain, rho, powers);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if left.bits == 8
        && matches!(left.degree, 2 | 4 | 8)
        && left.count >= 4096
        && rayon::current_num_threads() == 1
    {
        return projection_kernel::k8::project(polys, domain, rho, powers);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if left.bits == 32
        && matches!(left.degree, 1 | 2)
        && domain.kappa == 4
        && left.count >= 4096
        && rayon::current_num_threads() == 1
    {
        return projection_kernel::packed_columns::project(polys, domain, rho, powers);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if left.bits == 16
        && matches!(left.degree, 1 | 2 | 4)
        && left.count >= 4096
        && rayon::current_num_threads() == 1
    {
        return projection_kernel::packed_columns::project_k16(polys, domain, rho, powers);
    }
    if !matches!(left.bits, 8 | 16) {
        return polys.map(|side| packed_children(side, domain, rho, powers));
    }
    debug_assert!(polys[1..].iter().all(|right| {
        (left.count, left.degree, left.bits, left.stride)
            == (right.count, right.degree, right.bits, right.stride)
    }));
    let constant = powers[left.degree];
    let scales = rho.iter().flat_map(|&column| {
        powers[..left.degree]
            .iter()
            .map(move |&power| column * power)
    });
    if left.count <= 256 {
        let scales: Vec<_> = scales.collect();
        return polys.map(|side| project_small_children(side, domain, &scales, constant));
    }
    let rows = left.count / domain.kappa / 2;
    let mut output: [[Vec<_>; 2]; N] = std::array::from_fn(|_| {
        std::array::from_fn(|_| crate::tree_pool::take_f128(POOL_SLOT, rows))
    });
    project_byte_children(
        polys,
        domain,
        scales,
        constant,
        output
            .each_mut()
            .map(|side| side.each_mut().map(Vec::as_mut_slice)),
    );
    // SAFETY: project_byte_children initialized every output slot.
    output.map(|side| side.map(|values| unsafe { crate::kernels::initialized_f128(values) }))
}

fn project_byte_children<const N: usize>(
    polys: [&Polys; N],
    domain: &Domain,
    scales: impl Iterator<Item = F128>,
    constant: F128,
    output: [[&mut [std::mem::MaybeUninit<F128>]; 2]; N],
) {
    let subfield_basis = domain.base.base.basis();
    let basis: Vec<_> = scales
        .flat_map(|scale| subfield_basis.iter().map(move |&bit| bit * scale))
        .collect();
    let row_bytes = domain.kappa * polys[0].stride;
    let tables = OnceLock::new();
    for (side, [a, b]) in polys.into_iter().zip(output) {
        let bytes = &side.bytes;
        if a.len() < 64 || !projection_kernel::project(bytes, row_bytes, &basis, constant, a, b) {
            let tables = tables.get_or_init(|| linear_tables(&basis));
            use projection_kernel::project_portable_with_tables as project;
            match row_bytes {
                16 => project::<16>(bytes, tables, constant, a, b),
                32 => project::<32>(bytes, tables, constant, a, b),
                64 => project::<64>(bytes, tables, constant, a, b),
                128 => project::<128>(bytes, tables, constant, a, b),
                _ => unreachable!("unexpected byte width for a K8 or K16 packed row"),
            }
        }
    }
}

fn child_output_slots(out: &mut [F128]) -> [&mut [std::mem::MaybeUninit<F128>]; 2] {
    let rows = out.len() / 2;
    // SAFETY: the types have identical layout. Projection only writes
    // initialized values, so the F128 buffer stays valid on unwind.
    let slots = unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast(), out.len()) };
    let (a, b) = slots.split_at_mut(rows);
    [a, b]
}

fn project_k16_children(
    polys: [&Polys; 2],
    domain: &Domain,
    rho: &[F128],
    powers: &[F128],
    output: [&mut [F128]; 2],
) {
    let degree = polys[0].degree;
    let scales = rho
        .iter()
        .flat_map(|&column| powers[..degree].iter().map(move |&power| column * power));
    project_byte_children(
        polys,
        domain,
        scales,
        powers[degree],
        output.map(child_output_slots),
    );
}

fn project_k64_children(
    polys: [&Polys; 2],
    domain: &Domain,
    rho: &[F128],
    z: F128,
    output: [&mut [F128]; 2],
) {
    let subfield_basis = domain.base.base.basis();
    let basis: [F128; 128] = std::array::from_fn(|i| subfield_basis[i % 64] * rho[i / 64]);
    for (polys, out) in polys.into_iter().zip(output) {
        debug_assert_eq!((polys.bits, polys.degree, polys.stride), (64, 1, 8));
        debug_assert_eq!(out.len() * 2, polys.count);
        let [a, b] = child_output_slots(out);
        if !gfni_k64_projection(polys.bytes.len())
            || !projection_kernel::project(&polys.bytes, 16, &basis, z, a, b)
        {
            projection_kernel::project_portable::<16>(&polys.bytes, &basis, z, a, b);
        }
    }
}

fn bind<C: Challenger>(statement: &CommittedStatement, c: &mut C) -> Result<(usize, usize), Error> {
    let dimensions = shape(statement)?;
    c.observe_label(b"mikros-packed-polynomial-permutation-lockstep-v1");
    c.observe_bytes(&(statement.rows as u64).to_le_bytes());
    c.observe_bytes(&(statement.width as u64).to_le_bytes());
    c.observe_bytes(&(dimensions.0 as u64).to_le_bytes());
    Ok(dimensions)
}
fn column_challenge<C: Challenger>(domain: &Domain, c: &mut C) -> F128 {
    loop {
        c.observe_label(b"mikros-packed-permutation-column-challenge-v1");
        let x = c.sample_f128();
        if !domain.is_node(x) {
            return x;
        }
    }
}
fn dot(a: &[F128], b: &[F128]) -> F128 {
    a.iter().zip(b).fold(F128::ZERO, |s, (&a, &b)| s + a * b)
}

pub fn prove<C: Challenger>(
    prepared: &Prepared,
    c: &mut C,
) -> Result<(Proof, [Claim; 2], Timings), Error> {
    prove_impl(PreparedStorage::Borrowed(prepared), c, false)
}

/// The same transcript as `prove`, consuming coefficient storage as soon as
/// it is no longer needed. Temporary trees and fold buffers bypass the pools.
pub fn prove_bounded<C: Challenger>(
    prepared: BoundedPrepared,
    c: &mut C,
) -> Result<(Proof, [Claim; 2], Timings), Error> {
    prove_impl(PreparedStorage::Owned(prepared.0), c, false)
}

/// Identical proof bytes and challenges, with compact storage and aggregation
/// for selected fields. K64 projects from deferred or materialized coefficients
/// and aggregates the packed round from leaf tiles. K32 uses tiled coefficient
/// and sample aggregation. Large ARM K16 proofs use the extension evaluations
/// for the top column messages. The arithmetic is included in `packed_aggregate_ms`.
pub fn prove_bounded_compact<C: Challenger>(
    prepared: BoundedPrepared,
    c: &mut C,
) -> Result<(Proof, [Claim; 2], Timings), Error> {
    prove_impl(PreparedStorage::Owned(prepared.0), c, true)
}

enum PreparedStorage<'a> {
    Borrowed(&'a Prepared),
    Owned(Prepared),
}
impl PreparedStorage<'_> {
    fn get(&self) -> &Prepared {
        match self {
            Self::Borrowed(p) => p,
            Self::Owned(p) => p,
        }
    }
    fn release_layer(&mut self, level: usize) {
        if let Self::Owned(p) = self {
            for tree in &mut p.trees {
                tree.layers[level].release_coefficients();
            }
        }
    }

    fn materialize_checkpoint_layer(&mut self, level: usize) {
        if let Self::Owned(p) = self {
            for tree in &mut p.trees {
                if tree.layers[level].bytes.is_empty() {
                    // Only odd intermediate layers can be absent at first use.
                    // Descending traversal has not consumed their even child
                    // checkpoints yet. Parent arithmetic and padded geometry
                    // are exactly the same as during ordinary preparation.
                    assert!(level % 2 == 1 && level + 1 < tree.layers.len());
                    assert!(!tree.layers[level - 1].bytes.is_empty());
                    tree.layers[level] =
                        prepare_parent_layer(&tree.layers[level - 1], p.kappa, &p.domain);
                }
            }
        }
    }

    fn release_side_layer(&mut self, side: usize, level: usize) {
        if let Self::Owned(p) = self {
            p.trees[side].layers[level].release_coefficients();
        }
    }
}

/// Construct the K64 extension tree, dropping any materialized coefficients
/// before building the remaining levels or the other tree.
fn extension_tree_compact(
    storage: &mut PreparedStorage<'_>,
    side: usize,
    z: F128,
    p: &mut Timings,
    cache: Option<&mut Option<[Vec<F128>; 2]>>,
) -> DenseTree {
    let start = Instant::now();
    let prepared = storage.get();
    debug_assert_eq!(prepared.kappa, 2);
    let [leaves, highest] = prepared.trees[side].layers.as_slice() else {
        unreachable!("K64 preparation always has two layers");
    };
    debug_assert_eq!((highest.bits, highest.degree, highest.stride), (64, 2, 16));
    let mut first = crate::tree_pool::take_f128(POOL_SLOT, highest.count);
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if highest.bytes.is_empty() {
        let bytes = &prepared.trees[side].layers[0].bytes;
        let tables = &prepared.domain.base.embedding;
        let mut leaves = cache.is_some().then(|| {
            std::array::from_fn(|_| crate::tree_pool::take_f128(POOL_SLOT, highest.count))
        });
        let mut parents = leaves
            .is_some()
            .then(|| crate::tree_pool::take_f128(POOL_SLOT, highest.count / 2));
        let cached = leaves
            .as_mut()
            .zip(parents.as_deref_mut())
            .map(|([a, b], next)| ([a.as_mut_slice(), b.as_mut_slice()], next));
        projection_kernel::project_shifted_k64_parents(bytes, tables, z, &mut first, cached);
        // SAFETY: every row of the output was initialized by the projection.
        let first = unsafe {
            if let Some(cache) = cache {
                *cache =
                    leaves.map(|leaves| leaves.map(|leaf| crate::kernels::initialized_f128(leaf)));
            }
            crate::kernels::initialized_f128(first)
        };
        // SAFETY: the fused projection fills every requested parent slot.
        let parents = parents.map(|values| unsafe { crate::kernels::initialized_f128(values) });
        p.coefficient_eval_ms += elapsed(start);
        if parents.is_some() {
            return build_extension_tree::<true>(first, parents, p, false);
        }
        return build_extension_tree::<false>(first, parents, p, false);
    }
    let _ = cache;
    let mut parents = None;
    let base = prepared.domain.base.base.basis();
    let basis: Vec<_> = base
        .iter()
        .copied()
        .chain(base.iter().map(|&b| b * z))
        .collect();
    let constant = z.square();
    let native = gfni_k64_projection(leaves.bytes.len()) && projection_kernel::available();
    // Fusing parents extends the lifetime of the coefficient buffer.
    // Limit this overlap to 4 MiB in the compact mode.
    let mut parent_buffer = (native
        && (2048..=1 << 19).contains(&highest.count)
        && cfg!(all(
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        )))
    .then(|| crate::tree_pool::take_f128(POOL_SLOT, highest.count / 2));
    let projected = if highest.bytes.is_empty() {
        #[cfg(all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ))]
        {
            let projected = projection_kernel::project_k64_parents(
                &leaves.bytes,
                &basis,
                constant,
                &mut first,
                parent_buffer.as_deref_mut(),
                prepared.domain.base.reduction_constants64(),
            );
            assert!(
                projected,
                "bounded K64 preparation selected native projection"
            );
            true
        }
        #[cfg(not(all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        )))]
        {
            unreachable!("K64 coefficient deferral requires the native projection kernel")
        }
    } else {
        native
            && projection_kernel::project_dense(
                &highest.bytes,
                16,
                &basis,
                constant,
                &mut first,
                parent_buffer.as_deref_mut(),
            )
    };
    if projected {
        // SAFETY: the successful projection initialized all fused parents.
        parents = parent_buffer.map(|values| unsafe { crate::kernels::initialized_f128(values) });
    } else {
        projection_kernel::project_dense_portable(&highest.bytes, &basis, constant, &mut first);
    }
    // SAFETY: the disjoint traversal wrote every logical output element.
    let first = unsafe { crate::kernels::initialized_f128(first) };
    p.coefficient_eval_ms += elapsed(start);
    let start = Instant::now();
    storage.release_side_layer(side, 1);
    p.layer_release_ms += elapsed(start);
    build_extension_tree::<false>(first, parents, p, false)
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
fn projected_subbyte_columns<const COLUMNS: usize>(side: &[F128], weights: &[F128]) -> Vec<F128> {
    // Keep a window of unreduced column products in NEON registers.
    (0..COLUMNS)
        .step_by(8)
        .flat_map(|start| {
            aggregate_kernel::projected_dot_window::<COLUMNS, 8>(side, weights, start)
        })
        .collect()
}

fn prove_impl<C: Challenger>(
    mut storage: PreparedStorage<'_>,
    c: &mut C,
    compact: bool,
) -> Result<(Proof, [Claim; 2], Timings), Error> {
    let bounded = matches!(&storage, PreparedStorage::Owned(_));
    let domain = Arc::clone(&storage.get().domain);
    let (kappa, log_len) = bind(&storage.get().statement, c)?;
    let omit_k32_coefficients = bounded && kappa == 4
        && cfg!(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))
        && storage.get().trees[0].layers[1].bytes.is_empty();
    let checkpoints = bounded && kappa > 2 && !omit_k32_coefficients
        && storage.get().trees[0].layers[1].bytes.is_empty();
    let s = kappa.ilog2() as usize;
    let z = c.sample_f128();
    let mut powers = Vec::with_capacity(kappa + 1);
    powers.push(F128::ONE);
    for i in 0..kappa {
        powers.push(powers[i] * z);
    }
    let fingerprint_tables = aggregate_samples::FingerprintTables::default();
    let mut timings = Timings::default();
    if !compact
        && kappa == 2
        && let PreparedStorage::Owned(prepared) = &mut storage
        && prepared.trees[0].layers[1].bytes.is_empty()
    {
        let start = Instant::now();
        for tree in &mut prepared.trees {
            if tree.layers[1].bytes.is_empty() {
                tree.layers[1] = prepare_parent_layer(&tree.layers[0], kappa, &domain);
            }
        }
        timings.layer_materialize_ms += elapsed(start);
    }
    let stream32 = bounded
        && kappa == 4
        && domain.base.base.bits == 32
        && (compact || storage.get().trees[0].layers[s].bytes.is_empty());
    let compact = compact && bounded && kappa == 2;
    // Two shifted F128 leaves per permutation index across the two sides
    // total 32 MiB at 2^20 indices. Keep the low-memory route above that cap.
    let cache_shifted_leaves = cfg!(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    )) && compact
        && rayon::current_num_threads() == 1
        && (17..=20).contains(&log_len);
    let mut cached = [None, None];
    #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
    let mut evaluated_k32_parents = None;
    #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
    let mut evaluated_k16_parents = None;
    let (mut a, mut b) = if compact {
        // Keep this sequential: release the left coefficient layer before
        // allocating the right evaluation and upper extension layers.
        let a = extension_tree_compact(
            &mut storage,
            0,
            z,
            &mut timings,
            cache_shifted_leaves.then_some(&mut cached[0]),
        );
        let b = extension_tree_compact(
            &mut storage,
            1,
            z,
            &mut timings,
            cache_shifted_leaves.then_some(&mut cached[1]),
        );
        (a, b)
    } else {
        let [left, right] = storage.get().trees.each_ref();
        let complete = |timings: &mut Timings| (
            extension_tree(left, domain.base, z, timings, !bounded),
            extension_tree(right, domain.base, z, timings, !bounded),
        );
        #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
        if omit_k32_coefficients {
            let (a, left) = extension_from_evaluated_k32(&left.layers[0], domain.base, z, &mut timings);
            let (b, right) = extension_from_evaluated_k32(&right.layers[0], domain.base, z, &mut timings);
            evaluated_k32_parents = Some([left, right]);
            (a, b)
        } else if bounded
            && kappa == 8
            && domain.base.base.bits == 16
            && !checkpoints
            && left.layers[s].bytes.is_empty()
            && (19..=20).contains(&log_len)
            && rayon::current_num_threads() == 1
        {
            // The evaluations serve the next two packed layers. The size
            // bound caps their combined capacity at 8 MiB across both trees.
            let start = Instant::now();
            // The extension projection and both quotient levels use these
            // same images of the K16 basis scaled by the fingerprint powers.
            let images: Vec<_> = powers[..4]
                .iter()
                .flat_map(|&power| domain.base.base.basis().iter().map(move |&x| power * x))
                .collect();
            let tables = linear_tables(&images);
            timings.coefficient_eval_ms += elapsed(start);
            let (a, left) =
                extension_from_evaluated_k16(&left.layers[2], &tables, powers[4], &mut timings);
            let (b, right) =
                extension_from_evaluated_k16(&right.layers[2], &tables, powers[4], &mut timings);
            evaluated_k16_parents = Some(([left, right], tables));
            (a, b)
        } else {
            complete(&mut timings)
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little")))]
        complete(&mut timings)
    };
    let reuse_evaluations = cfg!(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    )) && ((stream32 && log_len >= 10)
        || (bounded && matches!(kappa, 32 | 64 | 128) && log_len >= s + 11)
        || (bounded && domain.base.base.bits == 16 && kappa == 8 && log_len >= 15)
        || (bounded && kappa == 16 && log_len >= 17));
    if reuse_evaluations {
        // The evaluated vectors replace the packed coefficient parents.
        // They occupy the same number of bytes and satisfy the same dot.
        let start = Instant::now();
        storage.release_layer(s);
        timings.layer_release_ms += elapsed(start);
    }
    // Once GKR has consumed these leaves, each allocation can hold both
    // projected children of the largest packed layer.
    let arm_k16_projection = cfg!(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    )) && rayon::current_num_threads() == 1;
    let retain_for_projection = !reuse_evaluations
        && !cache_shifted_leaves
        && (compact || (bounded && kappa == 8 && log_len >= 12 && !arm_k16_projection));
    a.retain_leaves = reuse_evaluations || retain_for_projection;
    b.retain_leaves = a.retain_leaves;
    let roots = [a.root(), b.root()];
    if roots[0] != roots[1] {
        return Err(Error::ProductMismatch);
    }
    c.observe_f128_slice(&roots);
    c.observe_label(b"packed-permutation-extension-tree-v1");
    let extension_gkr_start = Instant::now();
    let share_scratch = kappa == 8 || compact
        || (kappa <= 4
            && cfg!(all(target_arch = "aarch64", target_feature = "aes"))
            && rayon::current_num_threads() == 1);
    let mut fold_scratch = (bounded && share_scratch).then(|| {
        let start = Instant::now();
        let reclaim_k16 = kappa == 8
            && domain.base.base.bits == 16
            && cfg!(all(target_arch = "aarch64", target_feature = "aes"))
            && rayon::current_num_threads() == 1;
        let scratch = if (stream32 || reclaim_k16 || cache_shifted_leaves) && log_len >= 19 {
            crate::fast_sumcheck::FoldScratch::for_reclaimed_tree()
        } else {
            crate::fast_sumcheck::FoldScratch::for_tree(log_len - s)
        };
        timings.scratch_setup_ms += elapsed(start);
        scratch
    });
    let (extension, endpoints) = if bounded {
        crate::fast_sumcheck::prove_pair_bounded(
            &mut a,
            &mut b,
            c,
            &mut timings,
            fold_scratch.as_mut(),
            cfg!(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            )) && (stream32 || cache_shifted_leaves || (kappa == 8 && domain.base.base.bits == 16))
                && rayon::current_num_threads() == 1,
        )
    } else {
        crate::fast_sumcheck::prove_pair(&mut a, &mut b, c, &mut timings, true, true)
    };
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    let mut evaluated = reuse_evaluations.then(|| {
        [
            std::mem::take(&mut a.layers[0]),
            std::mem::take(&mut b.layers[0]),
        ]
    });
    let mut recycled_leaves = retain_for_projection.then(|| {
        [
            std::mem::take(&mut a.layers[0]),
            std::mem::take(&mut b.layers[0]),
        ]
    });
    drop(a);
    drop(b);
    timings.packed_extension_gkr_ms += elapsed(extension_gkr_start);
    debug_assert_eq!(endpoints[0].point, endpoints[1].point);
    debug_assert_eq!(endpoints[0].point.len(), log_len - s);
    let mut rho = build_eq(&endpoints[0].point[..s]);
    let mut point = endpoints[0].point[s..].to_vec();
    let mut values = endpoints.each_ref().map(|q| q.value);
    let mut packed_layers: Vec<[PackedLayerProof; 2]> = Vec::with_capacity(s);
    for level in (0..s).rev() {
        c.observe_label(b"packed-permutation-polynomial-layer-v1");
        c.observe_bytes(&(level as u64).to_le_bytes());
        let start = Instant::now();
        if checkpoints {
            storage.materialize_checkpoint_layer(level);
        }
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        let k16_recovered = (bounded
            && kappa == 8
            && domain.base.base.bits == 16
            && level <= 1
            && log_len >= 19
            && rayon::current_num_threads() == 1
            && !rho[7].is_zero())
        .then(|| {
            let inverse = rho[7].inv();
            let [(ca, qa), (cb, qb)] = std::array::from_fn(|side| {
                let tree = &storage.get().trees[side];
                if level == 1 && let Some((evaluated, tables)) = &evaluated_k16_parents {
                    return small_samples::k16_evaluated_columns_and_quotient(
                        &tree.layers[level],
                        &evaluated[side],
                        &domain,
                        &point,
                        &powers,
                        &rho,
                        inverse,
                        values[side],
                        tables,
                    );
                }
                small_samples::k16_columns_and_quotient_with_claim(
                    &tree.layers[level],
                    &tree.layers[level + 1],
                    &domain,
                    &point,
                    &powers,
                    &rho,
                    inverse,
                    values[side],
                )
            });
            ([ca, cb], [qa, qb])
        });
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        )))]
        let k16_recovered = None;
        type ConditionalMessages = [[(Vec<F128>, Vec<F128>); 2]; 2];
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        let conditional: Option<ConditionalMessages> = (stream32
            && level == 0
            && (omit_k32_coefficients || (point.len() >= 16
                && rayon::current_num_threads() == 1 && !rho[3].is_zero())))
        .then(|| {
            let previous = packed_layers.last().unwrap();
            // The previous layer prepended its mixing challenge to the next
            // point. Its two boundaries fix that coordinate to zero and one.
            let known = previous
                .each_ref()
                .map(|proof| [proof.sumcheck.left, proof.sumcheck.right]);
            if let Some(parents) = &evaluated_k32_parents {
                return aggregate_stream32::leaf_messages_from_evaluated_parents(
                    storage.get().trees.each_ref().map(|tree| &tree.layers[0]),
                    parents.each_ref().map(Vec::as_slice),
                    &domain, &point[1..], &rho, known,
                );
            }
            aggregate_stream32::leaf_messages_by_parity(
                storage
                    .get()
                    .trees
                    .each_ref()
                    .map(|tree| (&tree.layers[0], &tree.layers[1])),
                &domain,
                &point[1..],
                &powers,
                &rho,
                known,
            )
        });
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        )))]
        let conditional: Option<ConditionalMessages> = None;
        let (columns, quotients) = if let Some(sides) = &conditional {
            let combine = |even: &[F128], odd: &[F128]| {
                even.iter()
                    .zip(odd)
                    .map(|(&l, &r)| l + point[0] * (l + r))
                    .collect()
            };
            let [(ca, qa), (cb, qb)] = sides.each_ref().map(|[(ce, qe), (co, qo)]| {
                (combine(ce, co), combine(qe, qo))
            });
            ([ca, cb], [qa, qb])
        } else if stream32 {
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            ))]
            let evaluated = evaluated.take().map(|evaluated| {
                let recovery =
                    aggregate_stream32::aarch64::ColumnRecovery::new(endpoints[0].point[1]);
                (evaluated, recovery)
            });
            let [(ca, qa), (cb, qb)] = std::array::from_fn(|side| {
                let tree = &storage.get().trees[side];
                let children = &tree.layers[level];
                #[cfg(all(
                    target_arch = "aarch64",
                    target_feature = "aes",
                    target_endian = "little"
                ))]
                if let Some((evaluated, recovery)) = &evaluated {
                    let bottom = extension[side].layers.last().unwrap();
                    if let Some(parents) = &evaluated_k32_parents {
                        return aggregate_stream32::aarch64::projected_columns_with_evaluated_quotient(
                            &parents[side], &evaluated[side], recovery,
                            [bottom.left, bottom.right], &domain, &point,
                        );
                    }
                    return aggregate_stream32::aarch64::projected_columns_and_quotient(
                        children,
                        &evaluated[side],
                        recovery,
                        [bottom.left, bottom.right],
                        &domain,
                        &point,
                        &powers,
                    );
                }
                let parent = Some(&tree.layers[level + 1]);
                aggregate_stream32::columns_and_quotient(children, parent, &domain, &point, &powers)
            });
            ([ca, cb], [qa, qb])
        } else if compact {
            let aggregate = || {
                // Recreate only a cache-sized coefficient tile and consume it
                // immediately. Both message components share the same leaf read.
                let sides = storage
                    .get()
                    .trees
                    .each_ref()
                    .map(|tree| (&tree.layers[level], None));
                let [(ca, qa), (cb, qb)] =
                    aggregate_stream64::columns_and_quotient_pair(sides, &domain, &point, &powers);
                ([ca, cb], [qa, qb])
            };
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            ))]
            let messages = if point.len() >= 10 {
                // The final extension layer's two boundaries are the
                // alternating bottom columns evaluated on the packed row point.
                let columns = extension.each_ref().map(|proof| {
                    let bottom = proof.layers.last().unwrap();
                    vec![bottom.left, bottom.right]
                });
                let leaves = storage
                    .get()
                    .trees
                    .each_ref()
                    .map(|tree| &tree.layers[level]);
                let quotients = aggregate_stream64::aarch64::quotient_pair(leaves, &point);
                (columns, quotients)
            } else {
                aggregate()
            };
            #[cfg(not(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            )))]
            let messages = aggregate();
            messages
        } else if let Some(recovered) = k16_recovered {
            recovered
        } else if small_samples::compact_samples_enabled(&storage.get().trees[0].layers[level]) {
            let trees = storage.get().trees.each_ref();
            let aggregate = || {
                trees.map(|tree| {
                    small_samples::columns_and_samples(
                        &tree.layers[level],
                        &tree.layers[level + 1],
                        &domain,
                        &point,
                        &powers,
                    )
                })
            };
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            ))]
            let [(ca, sa), (cb, sb)] = if let Some(evaluated) = evaluated.take() {
                let children = trees.map(|tree| &tree.layers[level]);
                if kappa == 16 {
                    let weights = build_eq(&point);
                    std::array::from_fn(|side| {
                        let columns = projected_subbyte_columns::<16>(&evaluated[side], &weights);
                        let samples =
                            small_samples::fingerprint_k8(children[side], &domain, &point, &powers);
                        (columns, samples)
                    })
                } else {
                    small_samples::projected_columns_and_samples(
                        children,
                        evaluated.each_ref().map(Vec::as_slice),
                        &domain,
                        &point,
                        &powers,
                        (
                            &endpoints[0].point[1..s],
                            extension.each_ref().map(|proof| {
                                let bottom = proof.layers.last().unwrap();
                                [bottom.left, bottom.right]
                            }),
                        ),
                        evaluated_k16_parents
                            .as_ref()
                            .map(|(_, tables)| tables.as_slice()),
                    )
                }
            } else {
                aggregate()
            };
            #[cfg(not(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            )))]
            let [(ca, sa), (cb, sb)] = aggregate();
            let quotients = [domain.quotient(&ca, &sa), domain.quotient(&cb, &sb)];
            ([ca, cb], quotients)
        } else if bounded
            && subbyte_samples::enabled(&storage.get().trees[0].layers[level])
            && aggregate_samples::reuse_highest_coefficient(&storage.get().trees[0].layers[level])
        {
            let [(ca, sa), (cb, sb)] = storage.get().trees.each_ref().map(|tree| {
                aggregate_samples::columns_and_samples(
                    &tree.layers[level],
                    &tree.layers[level + 1],
                    &domain,
                    &point,
                    &powers,
                )
            });
            let quotients = [domain.quotient(&ca, &sa), domain.quotient(&cb, &sb)];
            ([ca, cb], quotients)
        } else {
            let aggregate_columns = || {
                storage.get().trees.each_ref().map(|tree| {
                    if compact {
                        // Exactly the original coefficients, regenerated after both
                        // dense trees have been dropped. The map processes one side
                        // at a time, so these temporary parents never overlap.
                        debug_assert_eq!(level, 0);
                        debug_assert!(tree.layers[1].bytes.is_empty());
                        let parent = prepare_parent_layer(&tree.layers[0], kappa, &domain);
                        return aggregate(&parent, kappa, domain.base, &point, &powers);
                    }
                    aggregate(&tree.layers[level + 1], kappa, domain.base, &point, &powers)
                })
            };
            #[cfg(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            ))]
            let columns = if let Some(evaluated) = evaluated.take() {
                debug_assert_eq!(level + 1, s);
                let weights = build_eq(&point);
                match kappa {
                    32 => evaluated.map(|side| projected_subbyte_columns::<32>(&side, &weights)),
                    64 => evaluated.map(|side| projected_subbyte_columns::<64>(&side, &weights)),
                    128 => evaluated.map(|side| projected_subbyte_columns::<128>(&side, &weights)),
                    _ => unreachable!("unsupported projected column count"),
                }
            } else {
                aggregate_columns()
            };
            #[cfg(not(all(
                target_arch = "aarch64",
                target_feature = "aes",
                target_endian = "little"
            )))]
            let columns = aggregate_columns();
            let samples = storage.get().trees.each_ref().map(|tree| {
                if let Some(samples) = tree.samples.get(level) {
                    aggregate(samples, kappa - 1, domain.field, &point, &powers)
                } else if !bounded
                    || defer_small_samples(&tree.layers[level])
                    || small_samples::coefficient_first_enabled(&tree.layers[level])
                {
                    small_samples::aggregate_deferred(&tree.layers[level], &domain, &point, &powers)
                } else {
                    aggregate_samples::aggregate(
                        &tree.layers[level],
                        &domain,
                        &point,
                        &powers,
                        &fingerprint_tables,
                    )
                }
            });
            let quotients = std::array::from_fn(|j| domain.quotient(&columns[j], &samples[j]));
            (columns, quotients)
        };
        // Parent coefficients have now contributed their final message.
        storage.release_layer(level + 1);
        #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
        if level == 0 {
            evaluated_k32_parents = None;
        }
        let aggregate_ms = elapsed(start);
        timings.messages_ms += aggregate_ms;
        timings.packed_aggregate_ms += aggregate_ms;
        for j in 0..2 {
            debug_assert_eq!(dot(&columns[j], &rho), values[j]);
            c.observe_f128_slice(&columns[j]);
            c.observe_f128_slice(&quotients[j]);
        }
        let x = column_challenge(&domain, c);
        let psi;
        (rho, psi) = domain.packing_and_vanishing(x);
        values = std::array::from_fn(|j| {
            dot(&columns[j], &rho) + psi * domain::evaluate_extension(&quotients[j], x)
        });
        #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
        if level == 1 {
            evaluated_k16_parents = None;
        }
        let first_endpoints = conditional.as_ref().map(|sides| {
            sides.each_ref().map(|side| {
                side.each_ref()
                    .map(|(cols, q)| dot(cols, &rho) + psi * domain::evaluate_extension(q, x))
            })
        });
        let start = Instant::now();
        let child_layers = storage
            .get()
            .trees
            .each_ref()
            .map(|tree| &tree.layers[level]);
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_feature = "sha3",
            target_endian = "little",
        ))]
        let mut initial_messages = None;
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_feature = "sha3",
            target_endian = "little",
        )))]
        let initial_messages = None;
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        ))]
        let specialized_children = if let Some(parents) = &evaluated_k32_parents {
            Some(parents.each_ref().map(|p| contract_evaluated_k32_parents(p, &rho)))
        } else if level == 2 && let Some((parents, _)) = &evaluated_k16_parents {
            Some(parents.each_ref().map(|p| {
                let mut even = crate::tree_pool::take_f128(POOL_SLOT, p.len() / 16);
                let mut odd = crate::tree_pool::take_f128(POOL_SLOT, p.len() / 16);
                projection_kernel::contract_evaluated_k16_children(p, &rho, &mut even, &mut odd);
                // SAFETY: the contraction initializes both parity slices.
                unsafe { [even, odd].map(|v| crate::kernels::initialized_f128(v)) }
            }))
        } else if cached[0].is_some() {
            debug_assert_eq!(rho[0] + rho[1], F128::ONE);
            Some(cached.each_mut().map(|side| {
                projection_kernel::project_cached_k64_children(
                    side.take().expect("paired K64 caches"),
                    rho[1],
                )
            }))
        } else {
            #[cfg(target_feature = "sha3")]
            if bounded
                && kappa == 8
                && level == 0
                && point.len() >= 14
                && rayon::current_num_threads() == 1
            {
                let [(a, ma), (b, mb)] = projection_kernel::packed_columns::project_k16_leaf_online(
                    child_layers,
                    &domain,
                    &rho,
                    powers[1],
                    &point,
                );
                initial_messages = Some([ma, mb]);
                Some([a, b])
            } else {
                None
            }
            #[cfg(not(target_feature = "sha3"))]
            None
        };
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "aes",
            target_endian = "little"
        )))]
        let specialized_children = None;
        let rows = child_layers[0].count / kappa / 2;
        let children = specialized_children.or_else(|| {
            if let Some(leaves) = recycled_leaves.as_mut() {
                let output = leaves.each_mut().map(|out| &mut out[..2 * rows]);
                if compact {
                    project_k64_children(child_layers, &domain, &rho, powers[1], output);
                } else {
                    project_k16_children(child_layers, &domain, &rho, &powers, output);
                }
                None
            } else {
                Some(packed_children_batch(child_layers, &domain, &rho, &powers))
            }
        });
        if level == 0 {
            storage.release_layer(0);
        }
        let projection_ms = elapsed(start);
        timings.layer_materialize_ms += projection_ms;
        timings.packed_projection_ms += projection_ms;
        let [[a0, b0], [a1, b1]] = if let Some(children) = children.as_ref() {
            children.each_ref().map(|side| [side[0].as_slice(), side[1].as_slice()])
        } else {
            let children = recycled_leaves.as_ref().unwrap();
            children.each_ref().map(|out| {
                let (a, b) = out[..2 * rows].split_at(rows);
                [a, b]
            })
        };
        let (layers, next_point, next_values) = if bounded {
            crate::fast_sumcheck::prove_weighted_pair_bounded(
                [a0, a1],
                [b0, b1],
                &point,
                values,
                c,
                &mut timings,
                fold_scratch.as_mut(),
                first_endpoints,
                initial_messages,
            )
        } else {
            crate::fast_sumcheck::prove_weighted_pair(
                [a0, a1],
                [b0, b1],
                &point,
                values,
                c,
                &mut timings,
            )
        };
        let release_start = Instant::now();
        for values in children.into_iter().flatten().flatten() {
            if !bounded {
                crate::tree_pool::give_f128(POOL_SLOT, values);
            }
        }
        timings.layer_release_ms += elapsed(release_start);
        point = next_point;
        values = next_values;
        let [ca, cb] = columns;
        let [qa, qb] = quotients;
        let [sa, sb] = layers;
        packed_layers.push([
            PackedLayerProof {
                columns: ca,
                quotient: qa,
                sumcheck: sa,
            },
            PackedLayerProof {
                columns: cb,
                quotient: qb,
                sumcheck: sb,
            },
        ]);
    }
    let claims = values.map(|v| Claim {
        row_point: point.clone(),
        column_weights: rho.clone(),
        value: v + z,
    });
    Ok((
        Proof {
            roots,
            extension,
            packed_layers,
        },
        claims,
        timings,
    ))
}

fn verify_weighted_batch<C: Challenger, const N: usize>(
    layers: [&LayerProof; N],
    point: &[F128],
    mut values: [F128; N],
    c: &mut C,
) -> Result<(Vec<F128>, [F128; N]), Error> {
    if layers.iter().any(|p| p.rounds.len() != point.len()) {
        return Err(Error::ProofShape);
    }
    let mut q = Vec::with_capacity(point.len() + 1);
    for i in 0..point.len() {
        for layer in &layers {
            c.observe_f128_slice(&layer.rounds[i]);
        }
        let r = c.sample_f128();
        q.push(r);
        for j in 0..N {
            let [g0, g2, g3] = layers[j].rounds[i];
            values[j] = g0 + r * (values[j] + g2 + g3 + r * (g2 + r * g3));
        }
    }
    let equality = point
        .iter()
        .zip(&q)
        .fold(F128::ONE, |v, (&x, &y)| v * (F128::ONE + x + y));
    for j in 0..N {
        if values[j] != equality * layers[j].left * layers[j].right {
            return Err(Error::Sumcheck);
        }
    }
    for layer in &layers {
        c.observe_f128_slice(&[layer.left, layer.right]);
    }
    let mix = c.sample_f128();
    values = layers.map(|layer| layer.left + mix * (layer.left + layer.right));
    q.insert(0, mix);
    Ok((q, values))
}

/// Replay using public shape, proof and bound commitments only. Both returned
/// claims remain unauthenticated until the caller verifies their PCS openings.
pub fn verify<C: Challenger>(
    statement: &CommittedStatement,
    proof: &Proof,
    c: &mut C,
) -> Result<[Claim; 2], Error> {
    let (kappa, log_len) = bind(statement, c)?;
    let s = kappa.ilog2() as usize;
    let domain = domain(statement.width)?;
    if proof.packed_layers.len() != s
        || proof
            .packed_layers
            .iter()
            .flatten()
            .any(|p| p.columns.len() != kappa || p.quotient.len() != kappa - 1)
    {
        return Err(Error::ProofShape);
    }
    let z = c.sample_f128();
    if proof.roots[0] != proof.roots[1] {
        return Err(Error::ProductMismatch);
    }
    c.observe_f128_slice(&proof.roots);
    c.observe_label(b"packed-permutation-extension-tree-v1");
    let endpoints =
        crate::sumcheck::verify_pair(proof.extension.each_ref(), proof.roots, log_len - s, c)?;
    let mut rho = build_eq(&endpoints[0].point[..s]);
    let mut point = endpoints[0].point[s..].to_vec();
    let mut values = endpoints.map(|q| q.value);
    for (index, layers) in proof.packed_layers.iter().enumerate() {
        let level = s - 1 - index;
        c.observe_label(b"packed-permutation-polynomial-layer-v1");
        c.observe_bytes(&(level as u64).to_le_bytes());
        for j in 0..2 {
            if dot(&layers[j].columns, &rho) != values[j] {
                return Err(Error::Constraint);
            }
            c.observe_f128_slice(&layers[j].columns);
            c.observe_f128_slice(&layers[j].quotient);
        }
        let x = column_challenge(&domain, c);
        let psi;
        (rho, psi) = domain.packing_and_vanishing(x);
        values = std::array::from_fn(|j| {
            dot(&layers[j].columns, &rho) + psi * domain::evaluate_extension(&layers[j].quotient, x)
        });
        (point, values) = verify_weighted_batch(
            [&layers[0].sumcheck, &layers[1].sumcheck],
            &point,
            values,
            c,
        )?;
    }
    Ok(values.map(|v| Claim {
        row_point: point.clone(),
        column_weights: rho.clone(),
        value: v + z,
    }))
}

#[cfg(test)]
mod preparation_tests {
    use super::*;
    use crate::{claims::row_weight, permutation};
    use flock_field::test_rng::Rng;
    use flock_transcript::challenger::FsChallenger;

    fn values(rows: usize, width: usize, rng: &mut Rng) -> Vec<u128> {
        let mask = (1u128 << width) - 1;
        (0..rows).map(|_| (rng.next_u64() as u128) & mask).collect()
    }

    fn assert_polys_equal(a: &Polys, b: &Polys) {
        assert_eq!(
            (a.count, a.degree, a.bits, a.stride),
            (b.count, b.degree, b.bits, b.stride)
        );
        assert_eq!(a.bytes, b.bytes);
    }

    fn checkpoint_preparation(source: &PreparedPermutation) -> BoundedPrepared {
        // Exercise the storage algorithm on portable/x86 tests too; the public
        // opt-in API deliberately only selects it on ARM.
        let (kappa, _) = shape(source.statement()).unwrap();
        let domain = domain(source.statement().width).unwrap();
        let trees = [
            prepare_checkpoint_tree(source.left(), kappa, &domain),
            prepare_checkpoint_tree(source.right(), kappa, &domain),
        ];
        BoundedPrepared(Prepared {
            statement: *source.statement(),
            kappa,
            domain,
            trees,
        })
    }

    #[test]
    fn checkpoint_layers_release_allocations_and_reconstruct_padded_coefficients() {
        let mut rng = Rng::new(0xC4EC_9017);
        for width in [1usize, 2, 3, 4, 7, 8] {
            let bits = width.next_power_of_two();
            let kappa = 128 / bits;
            let rows = kappa * kappa + 3;
            let raw = values(rows, width, &mut rng);
            let source = permutation::prepare(
                PackedBits::from_rows(&raw, width).unwrap(),
                PackedBits::from_rows(&raw.iter().copied().rev().collect::<Vec<_>>(), width)
                    .unwrap(),
            )
            .unwrap();
            let full = prepare_bounded(&source).unwrap();
            let checkpointed = checkpoint_preparation(&source);
            let s = kappa.ilog2() as usize;
            let layer_bytes = rows.next_power_of_two() * bits / 8;
            let retained = s.div_ceil(2) + 1;
            assert_eq!(full.resident_bytes(), 2 * (s + 1) * layer_bytes);
            assert_eq!(checkpointed.resident_bytes(), 2 * retained * layer_bytes);
            for side in 0..2 {
                assert!(checkpointed.0.trees[side].samples.is_empty());
                for level in 0..=s {
                    let actual = &checkpointed.0.trees[side].layers[level];
                    let expected = &full.0.trees[side].layers[level];
                    assert_eq!(
                        (actual.count, actual.degree, actual.bits, actual.stride),
                        (
                            expected.count,
                            expected.degree,
                            expected.bits,
                            expected.stride
                        )
                    );
                    if level % 2 == 0 || level == s {
                        assert_polys_equal(actual, expected);
                    } else {
                        // A zero logical length alone would hide a live allocation.
                        assert_eq!((actual.bytes.len(), actual.bytes.capacity()), (0, 0));
                    }
                }
            }
            let selected = prepare_bounded_with_checkpoints(&source).unwrap();
            assert_eq!(
                selected.resident_bytes(),
                if cfg!(target_arch = "aarch64") {
                    checkpointed.resident_bytes()
                } else {
                    full.resident_bytes()
                }
            );
            let mut storage = PreparedStorage::Owned(checkpointed.0);
            for level in (0..s).rev() {
                storage.materialize_checkpoint_layer(level);
                for side in 0..2 {
                    for used in [level, level + 1] {
                        assert_polys_equal(
                            &storage.get().trees[side].layers[used],
                            &full.0.trees[side].layers[used],
                        );
                    }
                }
                storage.release_layer(level + 1);
                if level == 0 {
                    storage.release_layer(0);
                }
            }
            assert_eq!(storage.get().resident_bytes(), 0);
        }
        // The optional entry point must retain the existing wide-field layout.
        for width in [16usize, 31, 64] {
            let kappa = 128 / width.next_power_of_two();
            let raw = values(kappa * kappa + 3, width, &mut rng);
            let bits = PackedBits::from_rows(&raw, width).unwrap();
            let source = permutation::prepare(bits.clone(), bits).unwrap();
            let full = prepare_bounded(&source).unwrap();
            let optional = prepare_bounded_with_checkpoints(&source).unwrap();
            assert_eq!(optional.resident_bytes(), full.resident_bytes());
            for side in 0..2 {
                for (a, b) in optional.0.trees[side]
                    .layers
                    .iter()
                    .zip(&full.0.trees[side].layers)
                {
                    assert_polys_equal(a, b);
                }
            }
        }
    }

    #[test]
    fn checkpoint_proofs_preserve_bytes_claims_transcript_and_source_authentication() {
        let mut rng = Rng::new(0xC4EC_B017);
        for width in [1usize, 2, 3, 4, 7, 8] {
            let kappa = 128 / width.next_power_of_two();
            // The second shape also reaches the deferred/fingerprint paths;
            // neither shape is a power of two or byte-aligned at the input.
            for rows in [kappa * kappa + 3, (kappa * kappa).max(8192) + 5] {
                let raw = values(rows, width, &mut rng);
                let source = permutation::prepare(
                    PackedBits::from_rows(&raw, width).unwrap(),
                    PackedBits::from_rows(&raw.iter().copied().rev().collect::<Vec<_>>(), width)
                        .unwrap(),
                )
                .unwrap();
                let mut expected_ch = FsChallenger::new(b"packed-checkpoint-storage");
                let (expected, expected_claims, _) =
                    prove_bounded(prepare_bounded(&source).unwrap(), &mut expected_ch).unwrap();
                let expected_bytes = bincode::serialize(&expected).unwrap();
                let expected_next = expected_ch.sample_f128();
                for threads in [1, 4] {
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(threads)
                        .build()
                        .unwrap()
                        .install(|| {
                            let mut actual_ch = FsChallenger::new(b"packed-checkpoint-storage");
                            let (proof, claims, _) = prove_bounded_compact(
                                checkpoint_preparation(&source),
                                &mut actual_ch,
                            )
                            .unwrap();
                            assert_eq!(bincode::serialize(&proof).unwrap(), expected_bytes);
                            assert_eq!(claims, expected_claims);
                            assert_eq!(actual_ch.sample_f128(), expected_next);
                            let mut vc = FsChallenger::new(b"packed-checkpoint-storage");
                            assert_eq!(
                                verify(source.statement(), &proof, &mut vc).unwrap(),
                                claims
                            );
                            assert_eq!(vc.sample_f128(), expected_next);
                            for (oracle, claim) in
                                [source.left(), source.right()].into_iter().zip(&claims)
                            {
                                let field = SmallField::for_width(width).unwrap();
                                let actual = (0..rows).fold(F128::ZERO, |sum, row| {
                                    let value = (0..width).fold(F128::ZERO, |value, bit| {
                                        if oracle.bit(bit * rows + row) {
                                            value + field.basis()[bit]
                                        } else {
                                            value
                                        }
                                    });
                                    sum + value
                                        * claim.column_weights[row % kappa]
                                        * row_weight(&claim.row_point, row / kappa)
                                });
                                assert_eq!(actual, claim.value);
                            }
                        });
                }
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn k8_supplementary_byte_products_match_independent_field_interpolation() {
        let domain = Domain::new(FastField::for_width(8).unwrap());
        let mut rng = Rng::new(0x8A64_2026_1203);
        for degree in [1, 2, 4, 8] {
            let count = 8 * 2 * domain.kappa;
            let coefficients = values(count * degree, 8, &mut rng);
            let polys = Polys::generate(count, degree, 8, |row, out| {
                out.copy_from_slice(&coefficients[row * degree..(row + 1) * degree]);
            });
            for row in 0..8 {
                for weights in &domain.off_weights {
                    let interpolate = |side: usize| {
                        let mut result = vec![0u128; degree + 1];
                        for (column, &weight) in weights.iter().enumerate() {
                            let node = (2 * row + side) * domain.kappa + column;
                            for (j, value) in result[..degree].iter_mut().enumerate() {
                                *value ^= domain
                                    .field
                                    .base
                                    .multiply(weight, polys.coefficient(node, j));
                            }
                        }
                        result[degree] = 1;
                        result
                    };
                    let left = interpolate(0);
                    let right = interpolate(1);
                    let mut expected = vec![0; 2 * degree + 1];
                    for (i, &a) in left.iter().enumerate() {
                        for (j, &b) in right.iter().enumerate() {
                            expected[i + j] ^= domain.field.base.multiply(a, b);
                        }
                    }
                    assert_eq!(expected.pop(), Some(1));
                    let mut actual = vec![u128::MAX; 2 * degree];
                    supplementary_product8(&polys, &domain, row, weights, &mut actual);
                    assert_eq!(actual, expected, "degree {degree}, row {row}");
                    supplementary_product(&polys, &domain, row, weights, &mut actual);
                    assert_eq!(actual, expected, "dispatch degree {degree}, row {row}");
                }
            }
        }
    }

    #[test]
    fn k8_extension_projection_matches_horner_and_first_products() {
        let domain = Domain::new(FastField::for_width(16).unwrap());
        let mut rng = Rng::new(0x16_08_16);
        let coefficients = values(4096 * 8, 16, &mut rng);
        let top = Polys::generate(4096, 8, 16, |row, out| {
            out.copy_from_slice(&coefficients[row * 8..(row + 1) * 8]);
        });
        let z = rng.f128();
        let mut expected: Vec<_> = coefficients
            .chunks_exact(8)
            .map(|poly| {
                poly.iter().rev().fold(F128::ONE, |acc, &coefficient| {
                    acc * z + domain.base.embed(coefficient)
                })
            })
            .collect();
        let prepared = PreparedTree {
            layers: vec![top],
            samples: Vec::new(),
        };
        let tree = extension_tree(&prepared, domain.base, z, &mut Timings::default(), false);
        assert_eq!(tree.layers[0], expected);
        for actual in &tree.layers[1..] {
            expected = expected
                .chunks_exact(2)
                .map(|pair| pair[0] * pair[1])
                .collect();
            assert_eq!(*actual, expected);
        }
    }

    #[test]
    fn k32_monic_parent_products_match_independent_convolution() {
        let domain = Domain::new(FastField::for_width(32).unwrap());
        let mut rng = Rng::new(0x32_ca_7a);
        for degree in [1, 2] {
            for active in [0, 1, 7, 8, 17, 511, 512] {
                let coefficients: Vec<_> = (0..512 * degree)
                    .map(|i| {
                        if i / degree < active {
                            rng.next_u64() as u32 as u128
                        } else {
                            0
                        }
                    })
                    .collect();
                let children = Polys::generate(512, degree, 32, |i, out| {
                    out.copy_from_slice(&coefficients[i * degree..(i + 1) * degree]);
                });
                let actual = prepare_parent_layer_prefix(&children, 4, &domain, active);
                for node in 0..actual.count {
                    let a = 2 * (node / 4) * 4 + node % 4;
                    let b = a + 4;
                    let mut expected = vec![0u128; 2 * degree + 1];
                    for i in 0..=degree {
                        for j in 0..=degree {
                            let ai = if i == degree {
                                1
                            } else {
                                children.coefficient(a, i)
                            };
                            let bj = if j == degree {
                                1
                            } else {
                                children.coefficient(b, j)
                            };
                            expected[i + j] ^= domain.base.base.multiply(ai, bj);
                        }
                    }
                    assert_eq!(expected[2 * degree], 1);
                    for (i, &coefficient) in expected[..2 * degree].iter().enumerate() {
                        assert_eq!(
                            actual.coefficient(node, i),
                            coefficient,
                            "degree={degree}, active={active}, node={node}, i={i}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn bounded_preparation_preserves_proof_bytes_claims_and_transcript() {
        let mut rng = Rng::new(0xB0_0DED);
        for width in [8usize, 16, 32, 64] {
            let kappa = 128 / width;
            for rows in [kappa * kappa, kappa * kappa + 3, 1024] {
                let raw = values(rows, width, &mut rng);
                let mut permuted = raw.clone();
                permuted.reverse();
                let source = permutation::prepare(
                    PackedBits::from_rows(&raw, width).unwrap(),
                    PackedBits::from_rows(&permuted, width).unwrap(),
                )
                .unwrap();
                let cached = prepare(&source).unwrap();
                let bounded = prepare_bounded(&source).unwrap();
                let compact = prepare_bounded(&source).unwrap();
                assert_eq!(bounded.statement(), cached.statement());
                assert!(bounded.resident_bytes() < cached.resident_bytes());
                let mut cached_ch = FsChallenger::new(b"packed-bounded-lifetime");
                let mut bounded_ch = FsChallenger::new(b"packed-bounded-lifetime");
                let mut compact_ch = FsChallenger::new(b"packed-bounded-lifetime");
                let (expected, expected_claims, _) = prove(&cached, &mut cached_ch).unwrap();
                let (proof, claims, _) = prove_bounded(bounded, &mut bounded_ch).unwrap();
                let (compact_proof, compact_claims, _) =
                    prove_bounded_compact(compact, &mut compact_ch).unwrap();
                assert_eq!(
                    bincode::serialize(&proof).unwrap(),
                    bincode::serialize(&expected).unwrap()
                );
                assert_eq!(
                    bincode::serialize(&compact_proof).unwrap(),
                    bincode::serialize(&expected).unwrap()
                );
                assert_eq!(claims, expected_claims);
                assert_eq!(compact_claims, expected_claims);
                let mut verifier = FsChallenger::new(b"packed-bounded-lifetime");
                assert_eq!(
                    verify(source.statement(), &proof, &mut verifier).unwrap(),
                    claims
                );
                let next = bounded_ch.sample_f128();
                assert_eq!(next, cached_ch.sample_f128());
                assert_eq!(next, compact_ch.sample_f128());
                assert_eq!(next, verifier.sample_f128());
                for (bits, claim) in [source.left(), source.right()].into_iter().zip(&claims) {
                    let field = SmallField::for_width(width).unwrap();
                    let actual = (0..rows).fold(F128::ZERO, |sum, row| {
                        sum + field.embed(bits.row(row))
                            * claim.column_weights[row % kappa]
                            * row_weight(&claim.row_point, row / kappa)
                    });
                    assert_eq!(actual, claim.value);
                }
            }
        }
    }

    #[test]
    fn compact_k64_releases_each_parent_before_building_the_next_tree() {
        let mut rng = Rng::new(0xB0_64_0DED);
        // Width 33 exercises rounding into K64; 67 rows exercises zero padding.
        for (rows, width) in [(64, 64), (67, 33), (4096, 64)] {
            let raw = values(rows, width, &mut rng);
            let source = permutation::prepare(
                PackedBits::from_rows(&raw, width).unwrap(),
                PackedBits::from_rows(&raw.iter().copied().rev().collect::<Vec<_>>(), width)
                    .unwrap(),
            )
            .unwrap();
            let cached = prepare_bounded(&source).unwrap();
            let mut owned = PreparedStorage::Owned(prepare_bounded(&source).unwrap().0);
            let initial_bytes = owned.get().resident_bytes();
            let parent_bytes = owned.get().trees[0].layers[1].bytes.capacity();
            assert_eq!(initial_bytes, 4 * parent_bytes);
            let z = rng.f128();
            let mut timings = Timings::default();
            let a = extension_tree_compact(&mut owned, 0, z, &mut timings, None);
            assert!(owned.get().trees[0].layers[1].bytes.is_empty());
            assert_eq!(owned.get().resident_bytes(), initial_bytes - parent_bytes);
            assert!(!owned.get().trees[1].layers[1].bytes.is_empty());
            let b = extension_tree_compact(&mut owned, 1, z, &mut timings, None);
            assert_eq!(
                owned.get().resident_bytes(),
                initial_bytes - 2 * parent_bytes
            );
            let expected_a = extension_tree(
                &cached.0.trees[0],
                cached.0.domain.base,
                z,
                &mut timings,
                false,
            );
            let expected_b = extension_tree(
                &cached.0.trees[1],
                cached.0.domain.base,
                z,
                &mut timings,
                false,
            );
            assert_eq!(a.layers, expected_a.layers);
            assert_eq!(b.layers, expected_b.layers);
            drop((a, b, expected_a, expected_b));
            for side in 0..2 {
                let parent = prepare_parent_layer(
                    &owned.get().trees[side].layers[0],
                    2,
                    &owned.get().domain,
                );
                assert_polys_equal(&parent, &cached.0.trees[side].layers[1]);
            }
            let mut ordinary_ch = FsChallenger::new(b"packed-compact-k64-padding");
            let (ordinary, ordinary_claims, _) = prove_bounded(cached, &mut ordinary_ch).unwrap();
            let mut compact_ch = FsChallenger::new(b"packed-compact-k64-padding");
            let (compact, compact_claims, _) =
                prove_bounded_compact(prepare_bounded(&source).unwrap(), &mut compact_ch).unwrap();
            assert_eq!(
                bincode::serialize(&ordinary).unwrap(),
                bincode::serialize(&compact).unwrap()
            );
            assert_eq!(ordinary_claims, compact_claims);
            assert_eq!(ordinary_ch.sample_f128(), compact_ch.sample_f128());
            let mut verifier = FsChallenger::new(b"packed-compact-k64-padding");
            assert_eq!(
                verify(source.statement(), &compact, &mut verifier).unwrap(),
                compact_claims
            );
        }
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    #[test]
    fn compact_k64_leaf_only_preparation_matches_both_bounded_provers() {
        check_compact_without_top(53, 1, 15, 0x64BAC);
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    #[test]
    fn compact_k16_without_top_matches_both_bounded_provers() {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                check_compact_without_top(13, 3, 15, 0x16BAC);
                check_compact_without_top(13, 3, 19, 0x16BAD);
            });
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    #[test]
    fn compact_k32_without_top_matches_both_bounded_provers() {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| check_compact_without_top(29, 2, 15, 0x32BAC));
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
    #[test]
    fn k32_evaluated_parents_match_compact_coefficients_with_padding() {
        let rows = 1031;
        let width = 29;
        let raw = values(rows, width, &mut Rng::new(0x32_201));
        let permuted: Vec<_> = raw.iter().copied().rev().collect();
        let source = permutation::prepare(
            PackedBits::from_rows(&raw, width).unwrap(),
            PackedBits::from_rows(&permuted, width).unwrap(),
        ).unwrap();
        let challenger = FsChallenger::new(b"k32-evaluated-parents");
        let mut baseline = challenger.clone();
        let (expected, claims, _) = prove_bounded(prepare_bounded(&source).unwrap(), &mut baseline).unwrap();
        for prove in [prove_bounded, prove_bounded_compact] {
            let mut prepared = prepare_bounded(&source).unwrap();
            for tree in &mut prepared.0.trees {
                tree.layers[1].bytes = Vec::new();
                tree.layers[2].bytes = Vec::new();
            }
            let mut actual = challenger.clone();
            let (proof, result, _) = prove(prepared, &mut actual).unwrap();
            assert_eq!(bincode::serialize(&proof).unwrap(), bincode::serialize(&expected).unwrap());
            assert_eq!(result, claims);
            assert_eq!(actual.sample_f128(), baseline.clone().sample_f128());
            assert_eq!(verify(source.statement(), &proof, &mut challenger.clone()).unwrap(), claims);
        }
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    #[test]
    fn reclaimed_extension_layers_match_separate_fold_scratch() {
        use crate::fast_sumcheck::{FoldScratch, prove_pair_bounded, prove_weighted_pair_bounded};

        const LOG_LEN: usize = 9;
        let mut rng = Rng::new(0x6a26_b740);
        let mut sample = |count| {
            (0..count)
                .map(|_| F128::new(rng.next_u64(), rng.next_u64()))
                .collect::<Vec<_>>()
        };
        let leaves = sample(1 << LOG_LEN);
        let left = [sample(1 << (LOG_LEN - 1)), sample(1 << (LOG_LEN - 1))];
        let right = [sample(1 << (LOG_LEN - 1)), sample(1 << (LOG_LEN - 1))];
        let run = |mut scratch| {
            let mut timings = Timings::default();
            let mut a = build_extension_tree::<true>(leaves.clone(), None, &mut timings, false);
            let mut b = build_extension_tree::<true>(
                leaves.iter().copied().rev().collect(), None, &mut timings, false,
            );
            let mut challenger = FsChallenger::new(b"k32-reclaimed-fold-test");
            let extension = prove_pair_bounded(
                &mut a, &mut b, &mut challenger, &mut timings, Some(&mut scratch), true,
            );
            // The bottom extension layer's workspace remains live for the
            // weighted proof. Use the same dimension the packed prover uses.
            let point = &extension.1[0].point[1..];
            let values = std::array::from_fn(|side| {
                left[side].iter().zip(&right[side]).enumerate().fold(
                    F128::ZERO,
                    |sum, (i, (&a, &b))| sum + a * b * row_weight(point, i),
                )
            });
            let weighted = prove_weighted_pair_bounded(
                left.each_ref().map(Vec::as_slice), right.each_ref().map(Vec::as_slice),
                point, values, &mut challenger, &mut timings, Some(&mut scratch), None,
                None,
            );
            (extension, weighted, challenger.sample_f128())
        };
        assert_eq!(run(FoldScratch::for_tree(LOG_LEN)), run(FoldScratch::for_reclaimed_tree()));
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    #[test]
    fn compact_k8_without_top_matches_both_bounded_provers() {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| check_compact_without_top(7, 4, 17, 0x8BAC));
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    #[test]
    fn compact_subbyte_without_top_matches_both_bounded_provers() {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                check_compact_without_top(3, 5, 16, 0x4BAC);
                check_compact_without_top(1, 7, 18, 0x1BAC);
            });
    }

    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    fn check_compact_without_top(width: usize, depth: usize, log_len: usize, seed: u64) {
        let rows = (1 << (log_len - 1)) + 3;
        let raw = values(rows, width, &mut Rng::new(seed));
        let permuted: Vec<_> = raw.iter().copied().rev().collect();
        let source = permutation::prepare(
            PackedBits::from_rows(&raw, width).unwrap(),
            PackedBits::from_rows(&permuted, width).unwrap(),
        )
        .unwrap();
        let bound = prepare_bounded(&source).unwrap();
        let compact = prepare_bounded_for_compact(&source).unwrap();
        assert_eq!(
            compact.resident_bytes() * (depth + 1),
            bound.resident_bytes() * depth,
        );
        assert!(
            compact
                .0
                .trees
                .iter()
                .all(|tree| tree.layers[depth].bytes.capacity() == 0)
        );
        let mut ordinary_ch = FsChallenger::new(b"packed-test-compact-without-top");
        let mut compact_ch = ordinary_ch.clone();
        let mut fallback_ch = ordinary_ch.clone();
        let mut verifier = ordinary_ch.clone();
        let (ordinary, claims, _) = prove_bounded(bound, &mut ordinary_ch).unwrap();
        let (projected, projected_claims, _) =
            prove_bounded_compact(compact, &mut compact_ch).unwrap();
        let (fallback, fallback_claims, _) = prove_bounded(
            prepare_bounded_for_compact(&source).unwrap(),
            &mut fallback_ch,
        )
        .unwrap();
        let encoded = bincode::serialize(&ordinary).unwrap();
        assert_eq!(bincode::serialize(&projected).unwrap(), encoded);
        assert_eq!(bincode::serialize(&fallback).unwrap(), encoded);
        assert_eq!(projected_claims, claims);
        assert_eq!(fallback_claims, claims);
        assert_eq!(
            verify(source.statement(), &projected, &mut verifier).unwrap(),
            claims
        );
        let next = ordinary_ch.sample_f128();
        assert_eq!(compact_ch.sample_f128(), next);
        assert_eq!(fallback_ch.sample_f128(), next);
        assert_eq!(verifier.sample_f128(), next);
    }

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq"
    ))]
    #[test]
    fn streamed_k64_top_matches_materialization_with_padding() {
        if !projection_kernel::available() {
            return;
        }
        let mut rng = Rng::new(0xB0_64_71_1E);
        let raw = values((1 << 14) + 7, 64, &mut rng);
        let source = permutation::prepare(
            PackedBits::from_rows(&raw, 64).unwrap(),
            PackedBits::from_rows(&raw.iter().copied().rev().collect::<Vec<_>>(), 64).unwrap(),
        )
        .unwrap();
        let deferred = prepare_bounded(&source).unwrap();
        assert!(
            deferred
                .0
                .trees
                .iter()
                .all(|tree| tree.layers[1].bytes.is_empty())
        );
        let mut prove = FsChallenger::new(b"packed-k64-streamed-top");
        let mut ordinary = prove.clone();
        let mut verifier = prove.clone();
        let (proof, claims, _) = prove_bounded_compact(deferred, &mut prove).unwrap();
        let (expected, expected_claims, _) =
            prove_bounded(prepare_bounded(&source).unwrap(), &mut ordinary).unwrap();
        assert_eq!(
            bincode::serialize(&proof).unwrap(),
            bincode::serialize(&expected).unwrap()
        );
        assert_eq!(claims, expected_claims);
        assert_eq!(
            claims,
            verify(source.statement(), &proof, &mut verifier).unwrap()
        );
        let next = prove.sample_f128();
        assert_eq!(next, ordinary.sample_f128());
        assert_eq!(next, verifier.sample_f128());
    }

    #[test]
    fn active_prefix_subbyte_coefficients_match_bit_oracle() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for bits in [1usize, 2, 4] {
            // Covers degree*bits below eight, at eight, and above eight.
            for degree in [1usize, 2, 4, 8] {
                for count in [1usize, 3, 7, 8, 9, 17] {
                    for active in 0..=count {
                        let mask = (1u128 << bits) - 1;
                        let coefficient =
                            |row: usize, j: usize| ((row * 5 + j * 3 + row / 2 + 1) as u128) & mask;
                        let calls: Vec<_> = (0..count).map(|_| AtomicUsize::new(0)).collect();
                        let polys =
                            Polys::generate_prefix(count, active, degree, bits, |i, out| {
                                assert!(i < active);
                                calls[i].fetch_add(1, Ordering::Relaxed);
                                for (j, value) in out.iter_mut().enumerate() {
                                    *value = coefficient(i, j);
                                }
                            });
                        let mut expected = vec![0u8; (count * degree * bits).div_ceil(8)];
                        for row in 0..count {
                            assert_eq!(
                                calls[row].load(Ordering::Relaxed),
                                usize::from(row < active)
                            );
                            for j in 0..degree {
                                let value = if row < active { coefficient(row, j) } else { 0 };
                                assert_eq!(polys.coefficient(row, j), value);
                                for bit in 0..bits {
                                    let position = (row * degree + j) * bits + bit;
                                    expected[position / 8] |=
                                        (((value >> bit) & 1) as u8) << (position % 8);
                                }
                            }
                        }
                        assert_eq!(
                            polys.bytes, expected,
                            "bits={bits}, degree={degree}, count={count}, active={active}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn eight_row_leaf_decode_preserves_field_width_partial_groups_and_zero_padding() {
        let mut rng = Rng::new(0x83A7_1391);
        for width in [1usize, 2, 3, 4, 7, 8, 13, 16, 31, 32, 63, 64] {
            for rows in [1usize, 3, 8, 16, 19, 24, 129, 1 << 16] {
                let raw = values(rows, width, &mut rng);
                let source = PackedBits::from_rows(&raw, width).unwrap();
                let count = rows.next_power_of_two();
                let bits = width.next_power_of_two();
                let expected = Polys::leaves(&source, count, bits, true);
                let optimized = Polys::leaves(&source, count, bits, false);
                assert_polys_equal(&optimized, &expected);
                for row in 0..count {
                    assert_eq!(
                        optimized.coefficient(row, 0),
                        raw.get(row).copied().unwrap_or(0)
                    );
                }
            }
        }
    }

    #[test]
    fn decoded_preparation_preserves_all_coefficients_proof_bytes_and_source_claims() {
        let mut rng = Rng::new(0xCAB1_64A2);
        for width in [8usize, 16, 32, 64] {
            let kappa = 128 / width;
            let minimum = kappa * kappa;
            // Full input, byte-aligned input requiring power-of-two padding,
            // and an input whose column-major byte boundaries are unaligned.
            for rows in [minimum, minimum + 8, minimum + 3] {
                let raw = values(rows, width, &mut rng);
                let mut permuted = raw.clone();
                permuted.reverse();
                let source = permutation::prepare(
                    PackedBits::from_rows(&raw, width).unwrap(),
                    PackedBits::from_rows(&permuted, width).unwrap(),
                )
                .unwrap();
                let reference = prepare_impl(&source, true).unwrap();
                let optimized = prepare_impl(&source, false).unwrap();
                assert_eq!(reference.statement(), optimized.statement());
                assert_eq!(reference.kappa(), optimized.kappa());
                for (a, b) in reference.trees.iter().zip(&optimized.trees) {
                    assert_eq!(a.layers.len(), b.layers.len());
                    assert_eq!(a.samples.len(), b.samples.len());
                    for (a, b) in a
                        .layers
                        .iter()
                        .chain(&a.samples)
                        .zip(b.layers.iter().chain(&b.samples))
                    {
                        assert_polys_equal(a, b);
                    }
                }
                let mut rc = FsChallenger::new(b"packed-preparation-eight-rows");
                let mut pc = FsChallenger::new(b"packed-preparation-eight-rows");
                let (reference_proof, reference_claims, _) = prove(&reference, &mut rc).unwrap();
                let (proof, claims, _) = prove(&optimized, &mut pc).unwrap();
                assert_eq!(
                    bincode::serialize(&reference_proof).unwrap(),
                    bincode::serialize(&proof).unwrap()
                );
                assert_eq!(reference_claims, claims);
                let mut vc = FsChallenger::new(b"packed-preparation-eight-rows");
                assert_eq!(verify(source.statement(), &proof, &mut vc).unwrap(), claims);
                let next = pc.sample_f128();
                assert_eq!(next, rc.sample_f128());
                assert_eq!(next, vc.sample_f128());
                for (bits, claim) in [source.left(), source.right()].into_iter().zip(&claims) {
                    let field = SmallField::for_width(width).unwrap();
                    let actual = (0..rows).fold(F128::ZERO, |sum, row| {
                        // Original source bits and the fixed field embedding,
                        // independent of the optimized decoder and coefficients.
                        let value = (0..width).fold(F128::ZERO, |value, bit| {
                            if bits.bit(bit * rows + row) {
                                value + field.basis()[bit]
                            } else {
                                value
                            }
                        });
                        sum + value
                            * claim.column_weights[row % kappa]
                            * row_weight(&claim.row_point, row / kappa)
                    });
                    assert_eq!(actual, claim.value);
                }
            }
        }
    }
}
