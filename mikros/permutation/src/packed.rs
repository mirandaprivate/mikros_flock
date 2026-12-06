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

fn append_fused_parent_layers(layers: &mut Vec<Polys>, domain: &Domain) -> bool {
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
    let mut projected = false;
    let mut parents = None;
    // Each top polynomial occupies 128 bits, including eight K16
    // coefficients. Evaluation at z is the same binary-linear projection
    // used for the wider coefficient fields.
    let dense_k8 = highest.bits == 16 && highest.count >= 2048 && projection_kernel::available();
    if (dense_k8 || matches!(highest.bits, 32 | 64)) && highest.stride == 16 {
        let mut power = F128::ONE;
        let mut basis = Vec::with_capacity(128);
        for _ in 0..highest.degree {
            basis.extend(base.base.basis().iter().map(|&b| b * power));
            power *= z;
        }
        let mut parent_buffer = ((dense_k8 || highest.bits == 32)
            && highest.count >= 2048
            && cfg!(all(
                target_arch = "x86_64",
                target_feature = "avx512f",
                target_feature = "vpclmulqdq"
            ))
            && projection_kernel::available())
        .then(|| crate::tree_pool::take_f128(POOL_SLOT, highest.count / 2));
        projected = (dense_k8 || highest.bits == 32 || gfni_k64_projection(highest.bytes.len()))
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
    build_extension_tree(first, parents, p, recycle)
}

fn build_extension_tree(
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
    build_extension_tree(leaves, None, p, true)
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

/// Identical proof bytes and challenges, with a smaller peak for the 64-bit
/// tag field (kappa=2). Native projection can generate the highest coefficients
/// as it consumes them. Otherwise each side releases the materialized layer
/// after its extension evaluations and any fused first parents are written.
/// After extension GKR, its columns are recomputed one tile at a time and
/// the constant quotient is aggregated directly from the leaf differences.
/// This extra arithmetic
/// is online and is included in packed_aggregate_ms. Other widths retain the
/// ordinary bounded storage. K32 uses tiled coefficient/sample aggregation
/// without changing its tree layout or transcript.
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
) -> DenseTree {
    let start = Instant::now();
    let prepared = storage.get();
    debug_assert_eq!(prepared.kappa, 2);
    let [leaves, highest] = prepared.trees[side].layers.as_slice() else {
        unreachable!("K64 preparation always has two layers");
    };
    debug_assert_eq!((highest.bits, highest.degree, highest.stride), (64, 2, 16));
    let mut first = crate::tree_pool::take_f128(POOL_SLOT, highest.count);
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
    build_extension_tree(first, parents, p, false)
}

fn prove_impl<C: Challenger>(
    mut storage: PreparedStorage<'_>,
    c: &mut C,
    compact: bool,
) -> Result<(Proof, [Claim; 2], Timings), Error> {
    let bounded = matches!(&storage, PreparedStorage::Owned(_));
    let domain = Arc::clone(&storage.get().domain);
    let (kappa, log_len) = bind(&storage.get().statement, c)?;
    let s = kappa.ilog2() as usize;
    let z = c.sample_f128();
    let mut powers = Vec::with_capacity(kappa + 1);
    powers.push(F128::ONE);
    for i in 0..kappa {
        powers.push(powers[i] * z);
    }
    let fingerprint_tables = aggregate_samples::FingerprintTables::default();
    let mut timings = Timings::default();
    let stream32 = compact && bounded && kappa == 4 && domain.base.base.bits == 32;
    let compact = compact && bounded && kappa == 2;
    if !compact
        && kappa == 2
        && let PreparedStorage::Owned(prepared) = &mut storage
    {
        let start = Instant::now();
        for tree in &mut prepared.trees {
            if tree.layers[1].bytes.is_empty() {
                tree.layers[1] = prepare_parent_layer(&tree.layers[0], kappa, &domain);
            }
        }
        timings.layer_materialize_ms += elapsed(start);
    }
    let (mut a, mut b) = if compact {
        // Keep this sequential: release the left coefficient layer before
        // allocating the right evaluation and upper extension layers.
        (
            extension_tree_compact(&mut storage, 0, z, &mut timings),
            extension_tree_compact(&mut storage, 1, z, &mut timings),
        )
    } else {
        let [left, right] = storage.get().trees.each_ref();
        (
            extension_tree(left, domain.base, z, &mut timings, !bounded),
            extension_tree(right, domain.base, z, &mut timings, !bounded),
        )
    };
    // Once GKR has consumed these leaves, each allocation can hold both
    // projected children of the largest packed layer.
    // The final K16 layer projects exactly as many scalars as the
    // extension-tree leaves. Earlier packed layers reuse smaller prefixes.
    let retain_leaves = compact || (bounded && kappa == 8 && log_len >= 12);
    a.retain_leaves = retain_leaves;
    b.retain_leaves = retain_leaves;
    let roots = [a.root(), b.root()];
    if roots[0] != roots[1] {
        return Err(Error::ProductMismatch);
    }
    c.observe_f128_slice(&roots);
    c.observe_label(b"packed-permutation-extension-tree-v1");
    let extension_gkr_start = Instant::now();
    let mut fold_scratch = (bounded && (kappa == 8 || compact)).then(|| {
        let start = Instant::now();
        let scratch = crate::fast_sumcheck::FoldScratch::for_tree(log_len - s);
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
        )
    } else {
        crate::fast_sumcheck::prove_pair(&mut a, &mut b, c, &mut timings, true, true)
    };
    let mut recycled_leaves = retain_leaves.then(|| {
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
    let mut values = endpoints.map(|q| q.value);
    let mut packed_layers = Vec::with_capacity(s);
    for level in (0..s).rev() {
        c.observe_label(b"packed-permutation-polynomial-layer-v1");
        c.observe_bytes(&(level as u64).to_le_bytes());
        let start = Instant::now();
        let (columns, quotients) = if stream32 {
            let [(ca, qa), (cb, qb)] = storage.get().trees.each_ref().map(|tree| {
                let children = &tree.layers[level];
                let parent = Some(&tree.layers[level + 1]);
                aggregate_stream32::columns_and_quotient(children, parent, &domain, &point, &powers)
            });
            ([ca, cb], [qa, qb])
        } else if compact {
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
        } else if small_samples::compact_samples_enabled(&storage.get().trees[0].layers[level]) {
            let [(ca, sa), (cb, sb)] = storage.get().trees.each_ref().map(|tree| {
                small_samples::columns_and_samples(
                    &tree.layers[level],
                    &tree.layers[level + 1],
                    &domain,
                    &point,
                    &powers,
                )
            });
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
            let columns = storage.get().trees.each_ref().map(|tree| {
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
            });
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
        let start = Instant::now();
        let child_layers = storage
            .get()
            .trees
            .each_ref()
            .map(|tree| &tree.layers[level]);
        let rows = child_layers[0].count / kappa / 2;
        let mut children = None;
        if let Some(leaves) = recycled_leaves.as_mut() {
            let output = leaves.each_mut().map(|out| &mut out[..2 * rows]);
            if compact {
                project_k64_children(child_layers, &domain, &rho, powers[1], output);
            } else {
                project_k16_children(child_layers, &domain, &rho, &powers, output);
            }
        } else {
            children = Some(packed_children_batch(child_layers, &domain, &rho, &powers));
        }
        if level == 0 {
            storage.release_layer(0);
        }
        let projection_ms = elapsed(start);
        timings.layer_materialize_ms += projection_ms;
        timings.packed_projection_ms += projection_ms;
        let [[a0, b0], [a1, b1]] = if let Some(children) = recycled_leaves.as_ref() {
            children.each_ref().map(|out| {
                let (a, b) = out[..2 * rows].split_at(rows);
                [a, b]
            })
        } else {
            children
                .as_ref()
                .unwrap()
                .each_ref()
                .map(|side| [side[0].as_slice(), side[1].as_slice()])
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
            let a = extension_tree_compact(&mut owned, 0, z, &mut timings);
            assert!(owned.get().trees[0].layers[1].bytes.is_empty());
            assert_eq!(owned.get().resident_bytes(), initial_bytes - parent_bytes);
            assert!(!owned.get().trees[1].layers[1].bytes.is_empty());
            let b = extension_tree_compact(&mut owned, 1, z, &mut timings);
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
