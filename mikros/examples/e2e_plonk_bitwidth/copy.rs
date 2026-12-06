//! Copy constraints via the packed permutation proof (Algorithm 3,
//! `alg:permutation`) with b-bit values and public position digits.
//! All returned claims address the original raw packed PCS inputs. The verifier
//! needs only the circuit, commitments' dimensions and proof messages.

use super::{
    fixture::{Circuit, Claims, CopyMode, from_raw},
    queries::{evaluate, evaluate_ordinary, lift, pairs, tensor},
};
use flock_core::{
    challenger::Challenger,
    pcs::{
        functional::{TensorClaim, row_weights},
        ring_switch::{
            claim_check, fold_1b_rows_naive, fold_1b_rows_split, fold_1b_rows_split_2way,
        },
    },
    zerocheck::PaddingSpec,
};
use flock_field::F128;
use mikros_permutation::{
    bits::PackedBits,
    field::SmallField,
    packed::{self, BoundedPrepared},
    permutation::{self, CommittedStatement},
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// The wrapper adds a bincode discriminant; the packed variant retains its
/// original protocol messages and Fiat--Shamir challenges byte-for-byte.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Proof {
    Packed(PackedProof),
    Native128(NativeProof),
    Randomized128(NativeProof),
}

pub enum Prepared {
    Packed(BoundedPrepared),
    Native128(permutation::PreparedPermutation),
    DenseF128([Vec<F128>; 2]),
    Randomized128 {
        position_mix: F128,
        sources: [Vec<F128>; 2],
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NativeProof {
    pub permutation: permutation::Proof,
    pub wire_values: [[F128; 3]; 2],
    pub label_values: Vec<F128>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackedProof {
    pub permutation: packed::Proof,
    /// Already embedded in the high b coordinates of the tag field.
    /// Side zero is sigma; side one is the identity labelling.
    pub wire_values: [[F128; 3]; 2],
    /// Wire-major, then low-to-high b-bit label digit; already tag-embedded.
    pub label_values: Vec<F128>,
}

fn shape(c: &Circuit) -> Result<CommittedStatement, String> {
    c.validate()?;
    CommittedStatement::new(c.copy_len(), c.tag_bits()).map_err(|e| e.to_string())
}

fn check_layout(c: &Circuit, log_z: usize, log_public: usize) -> Result<(), String> {
    c.validate()?;
    if log_z != c.witness_words().ilog2() as usize
        || log_public != c.public_words().ilog2() as usize
    {
        return Err("bitwidth copy commitment dimensions".into());
    }
    Ok(())
}

/// Warm public field/domain tables using a tiny, fixed all-zero source only.
/// No actual witness values or witness-dependent coefficient buffers survive.
pub fn warmup(c: &Circuit) -> Result<(), String> {
    c.validate()?;
    if c.copy_mode == CopyMode::PaperDirectF128 {
        SmallField::for_width(c.tag_bits()).map_err(|e| e.to_string())?;
        return Ok(());
    }
    if c.tag_bits() > 64 {
        SmallField::for_width(128).map_err(|e| e.to_string())?;
        return Ok(());
    }
    shape(c)?;
    let kappa = 128 / c.tag_bits();
    let rows = (kappa * kappa).max(16);
    let source =
        PackedBits::from_fn_parallel(rows, c.tag_bits(), |_| 0).map_err(|e| e.to_string())?;
    let source = permutation::prepare(source.clone(), source).map_err(|e| e.to_string())?;
    drop(packed::prepare_bounded(&source).map_err(|e| e.to_string())?);
    Ok(())
}

/// Draw on the commitment-bound copy fork, before wrapping it for the
/// independently sampled grand-product shift.
pub fn mixing_challenge<C: Challenger>(c: &Circuit, ch: &mut C) -> Option<F128> {
    (c.tag_bits() > 128).then(|| {
        ch.observe_label(b"mikros-plonk-copy-randomized-f128-v1");
        ch.sample_f128()
    })
}

/// Online preparation: both source tags and every coefficient depend on z.
pub fn prepare(c: &Circuit, z: &[F128], position_mix: Option<F128>) -> Result<Prepared, String> {
    if c.copy_mode == CopyMode::PaperDirectF128 {
        return prepare_dense(c, z, position_mix);
    }
    if c.tag_bits() > 128 {
        c.validate()?;
        let position_mix = position_mix.ok_or("missing copy position challenge")?;
        if z.len() != c.witness_words() {
            return Err("randomized copy witness dimensions".into());
        }
        let (image, identity) = (0..c.copy_len())
            .into_par_iter()
            .with_min_len(2048)
            .map(|index| {
                if index >= c.live_len() {
                    return (F128::ZERO, F128::ZERO);
                }
                let value = from_raw(source_value(c, z, index));
                (
                    value + position_mix * from_raw(c.sigma(index) as u128),
                    value + position_mix * from_raw(index as u128),
                )
            })
            .unzip();
        return Ok(Prepared::Randomized128 {
            position_mix,
            sources: [image, identity],
        });
    }
    if position_mix.is_some() {
        return Err("unexpected copy position challenge".into());
    }
    prepare_with_source(c, z, false)
}

fn source_value(c: &Circuit, z: &[F128], index: usize) -> u128 {
    if index < 3 * c.n() {
        c.packed_value(z, index)
    } else if c.normalized {
        // The fourth block is a public zero vector. No committed witness
        // coordinates are used for these fixed points of the permutation.
        0
    } else {
        debug_assert_eq!(index, 3 * c.n());
        c.io
    }
}

fn prepare_dense(c: &Circuit, z: &[F128], position_mix: Option<F128>) -> Result<Prepared, String> {
    c.validate()?;
    if position_mix.is_some() || z.len() != c.witness_words() {
        return Err("dense copy source dimensions".into());
    }
    let field = SmallField::for_width(c.tag_bits()).map_err(|e| e.to_string())?;
    let tables: [[F128; 256]; 4] = std::array::from_fn(|byte| {
        std::array::from_fn(|value| field.embed((value as u128) << (8 * byte)))
    });
    let embed = |tag: u32| {
        let [a, b, c, d] = tag.to_le_bytes().map(usize::from);
        tables[0][a] + tables[1][b] + tables[2][c] + tables[3][d]
    };
    let value_shift = c.tag_bits() - c.value_bits;
    let (left, right) = (0..c.copy_len())
        .into_par_iter()
        .with_min_len(4096)
        .map(|index| {
            if index >= c.live_len() {
                return (F128::ZERO, F128::ZERO);
            }
            let value = (source_value(c, z, index) as u32) << value_shift;
            (
                embed(c.sigma(index) as u32 | value),
                embed(index as u32 | value),
            )
        })
        .unzip();
    Ok(Prepared::DenseF128([left, right]))
}

fn prepare_with_source(c: &Circuit, z: &[F128], reference: bool) -> Result<Prepared, String> {
    let statement = shape(c)?;
    if z.len() != c.witness_words() {
        return Err("bitwidth copy witness dimensions".into());
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq"
    ))]
    if !reference
        && c.copy_mode == CopyMode::PaperPacked
        && let Some(result) =
            packed::prepare_bounded_k32_from_blocks(statement, c.live_len(), |row| {
                // The comparison fixes the paired binary circuit with 32-bit tags
                // and this path is compiled only with AVX-512F and VPCLMULQDQ.
                unsafe { paired_k32_tags(c.log_gates, z, c.io as u32, row) }
            })
    {
        return result
            .map(Prepared::Packed)
            .map_err(|e| format!("bitwidth K32 block preparation: {e}"));
    }
    if c.tag_bits() <= 64 && !reference {
        let live_len = c.live_len();
        let value_shift = c.tag_bits() - c.value_bits;
        return packed::prepare_bounded_from_fn(statement, |index| {
            if index >= live_len {
                return [0, 0];
            }
            // Both sides contain the same value; only the public label differs.
            let value = source_value(c, z, index) << value_shift;
            [c.sigma(index) as u128 | value, index as u128 | value]
        })
        .map(Prepared::Packed)
        .map_err(|e| format!("bitwidth direct copy preparation: {e}"));
    }

    let source = |side| {
        PackedBits::from_fn_parallel(c.copy_len(), c.tag_bits(), |index| {
            if index >= c.live_len() {
                return 0;
            }
            let label = if side == 0 { c.sigma(index) } else { index };
            let value = source_value(c, z, index);
            label as u128 | (value << (c.tag_bits() - c.value_bits))
        })
        .map_err(|e| format!("bitwidth copy source: {e}"))
    };
    let source = permutation::prepare(source(0)?, source(1)?)
        .map_err(|e| format!("bitwidth copy sources: {e}"))?;
    if c.tag_bits() == 128 {
        Ok(Prepared::Native128(source))
    } else {
        packed::prepare_bounded(&source)
            .map(Prepared::Packed)
            .map_err(|e| format!("bitwidth copy preparation: {e}"))
    }
}

/// Materialize exactly the paired-layout column encoding in sixteen lanes.
/// Rows past the last live position are masked by the caller.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
#[inline]
#[target_feature(enable = "avx512f")]
unsafe fn paired_k32_tags(
    log_gates: usize,
    z: &[F128],
    public_output: u32,
    row: usize,
) -> [std::arch::x86_64::__m512i; 2] {
    use std::arch::x86_64::*;

    let n = 1usize << log_gates;
    let wire = row >> log_gates;
    debug_assert_eq!(row & 15, 0);
    if wire == 3 {
        debug_assert_eq!(row, 3 * n);
        let value = public_output << 31;
        return [
            _mm512_set1_epi32((((3 * n - 1) as u32) | value) as i32),
            _mm512_set1_epi32((((3 * n) as u32) | value) as i32),
        ];
    }

    let lanes = _mm512_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    let gate = _mm512_add_epi32(_mm512_set1_epi32((row & (n - 1)) as i32), lanes);
    let id = _mm512_add_epi32(_mm512_set1_epi32(row as i32), lanes);
    let n_vec = _mm512_set1_epi32(n as i32);
    let last_gate = _mm512_set1_epi32((n - 1) as i32);
    let one = _mm512_set1_epi32(1);
    let next = _mm512_add_epi32(gate, one);
    let mut image = match wire {
        0 => {
            let prev = _mm512_and_si512(_mm512_sub_epi32(gate, one), last_gate);
            let first_wire = _mm512_add_epi32(prev, n_vec);
            _mm512_mask_add_epi32(first_wire, 0xaaaa, first_wire, n_vec)
        }
        1 => _mm512_mask_mov_epi32(id, 0xaaaa, _mm512_and_si512(next, last_gate)),
        2 => _mm512_mask_mov_epi32(next, 0xaaaa, id),
        _ => unreachable!("copy label block outside paired layout"),
    };
    if row + 16 == 3 * n {
        image = _mm512_mask_mov_epi32(image, 0x8000, _mm512_set1_epi32((3 * n) as i32));
    }

    let word = z[row >> 7];
    let limb = if row & 64 == 0 { word.lo } else { word.hi };
    let mask = (limb >> (row & 63)) as u16;
    let high_bit = _mm512_set1_epi32(i32::MIN);
    [
        _mm512_mask_add_epi32(image, mask, image, high_bit),
        _mm512_mask_add_epi32(id, mask, id, high_bit),
    ]
}

/// One scalar coefficient per value slot, plus packed-word row coordinates.
struct Weights {
    columns: Vec<F128>,
    rows: Vec<[F128; 2]>,
}

fn terminal_weights(c: &Circuit, claim: &packed::Claim) -> Result<Weights, String> {
    let copy_kappa = c.copy_kappa();
    let copy_log = copy_kappa.ilog2() as usize;
    let word_log = c.kappa().ilog2() as usize;
    if claim.column_weights.len() != copy_kappa || claim.row_point.len() != c.h() - copy_log {
        return Err("bitwidth copy terminal dimensions".into());
    }
    let fold = word_log - copy_log;
    let low = tensor(&claim.row_point[..fold]);
    Ok(Weights {
        columns: (0..c.kappa())
            .map(|j| claim.column_weights[j & (copy_kappa - 1)] * low[j >> copy_log])
            .collect(),
        rows: pairs(&claim.row_point[fold..]),
    })
}

impl Weights {
    fn at(&self, index: usize) -> F128 {
        let log = self.columns.len().ilog2() as usize;
        self.rows.iter().enumerate().fold(
            self.columns[index & (self.columns.len() - 1)],
            |value, (j, row)| value * row[(index >> (log + j)) & 1],
        )
    }

    fn wire_scale(&self, wire: usize) -> F128 {
        let n = self.rows.len();
        self.rows[n - 2][wire & 1] * self.rows[n - 1][wire >> 1]
    }

    /// Restrict to a complete N-value wire; preserve zero/nonzero block scales
    /// in column weights rather than normalizing or dividing by them.
    fn wire_query(&self, c: &Circuit, wire: usize, coefficients: &[F128]) -> TensorClaim {
        assert_eq!(coefficients.len(), c.value_bits);
        let prefix = self.wire_scale(wire);
        TensorClaim {
            columns: self
                .columns
                .iter()
                .flat_map(|&column| coefficients.iter().map(move |&bit| prefix * column * bit))
                .collect(),
            rows: self.rows[..self.rows.len() - 2].to_vec(),
            value: F128::ZERO,
        }
    }
}

/// Public identity labels on a range of complete blocks. Ordinary MLE row
/// pairs sum to one; arbitrary column weights and zero block scales are kept.
fn identity_label_blocks(
    c: &Circuit,
    weights: &Weights,
    basis: &[F128],
    blocks: std::ops::Range<usize>,
) -> F128 {
    let low_bits = c.kappa().ilog2() as usize;
    let mass = weights
        .columns
        .iter()
        .copied()
        .fold(F128::ZERO, |a, b| a + b);
    let low = weights
        .columns
        .iter()
        .enumerate()
        .fold(F128::ZERO, |sum, (j, &weight)| {
            let label = (0..low_bits).fold(F128::ZERO, |value, bit| {
                if j >> bit & 1 == 1 {
                    value + basis[bit]
                } else {
                    value
                }
            });
            sum + weight * label
        });
    let middle = (low_bits..c.log_gates).fold(F128::ZERO, |sum, bit| {
        sum + basis[bit] * weights.rows[bit - low_bits][1]
    });
    blocks.fold(F128::ZERO, |sum, block| {
        let prefix = weights.rows[c.log_gates - low_bits][block & 1]
            * weights.rows[c.log_gates - low_bits + 1][block >> 1];
        let high = (0..2).fold(F128::ZERO, |value, bit| {
            if block >> bit & 1 == 1 {
                value + basis[c.log_gates + bit]
            } else {
                value
            }
        });
        sum + prefix * (low + mass * (middle + high))
    })
}

fn identity_labels(c: &Circuit, weights: &Weights, basis: &[F128]) -> F128 {
    identity_label_blocks(c, weights, basis, 0..3)
}

fn expand(
    c: &Circuit,
    log_z: usize,
    log_public: usize,
    wire_values: &[[F128; 3]; 2],
    label_values: &[F128],
    terminals: &[packed::Claim; 2],
    position_mix: F128,
) -> Result<Claims, String> {
    if label_values.len() != 3 * c.label_digits() {
        return Err("bitwidth copy label message dimensions".into());
    }
    let field = SmallField::for_width(c.tag_bits().min(128)).map_err(|e| e.to_string())?;
    let basis = field.basis();
    let value_offset = basis.len() - c.value_bits;
    let value_basis = &basis[value_offset..];
    let mut claims = Claims::default();
    for side in 0..2 {
        let weights = terminal_weights(c, &terminals[side])?;
        let labels = if side == 0 {
            label_values.iter().copied().fold(F128::ZERO, |a, b| a + b)
        } else {
            identity_labels(c, &weights, basis)
        };
        let wires = wire_values[side]
            .iter()
            .copied()
            .fold(F128::ZERO, |a, b| a + b);
        let boundary = if c.normalized {
            // Public identity and sigma agree on every fixed point in the
            // fourth block. This accounts for its labels without PCS claims.
            position_mix * identity_label_blocks(c, &weights, basis, 3..4)
        } else {
            let io_index = 3 * c.n();
            let io_label = if side == 0 {
                c.sigma(io_index)
            } else {
                io_index
            };
            let label = position_mix * field.embed(io_label as u128);
            weights.at(io_index) * (label + field.embed(c.io << value_offset))
        };
        if wires + position_mix * labels + boundary != terminals[side].value {
            return Err(format!("bitwidth copy side {side} recombination"));
        }
        for wire in 0..3 {
            let mut q = weights.wire_query(c, wire, value_basis);
            q.value = wire_values[side][wire];
            claims.witness.push(lift(q, wire, log_z));
        }
        if side == 0 {
            for wire in 0..3 {
                for digit in 0..c.label_digits() {
                    let start = digit * c.value_bits;
                    let mut q = weights.wire_query(c, wire, &basis[start..start + c.value_bits]);
                    q.value = label_values[wire * c.label_digits() + digit];
                    claims
                        .public
                        .push(lift(q, c.label_block(wire, digit), log_public));
                }
            }
        }
    }
    Ok(claims)
}

fn observe_values<C: Challenger>(wire_values: &[[F128; 3]; 2], label_values: &[F128], ch: &mut C) {
    for values in wire_values {
        ch.observe_f128_slice(values);
    }
    ch.observe_f128_slice(label_values);
}

struct TerminalValues {
    wires: [[F128; 3]; 2],
    labels: Vec<F128>,
}

/// Query-dependent row tensors are identical for every wire and label digit
/// on one side. Keep these small factors online and reuse the native fold.
struct TerminalRowWeights {
    lo: Vec<F128>,
    hi: Vec<F128>,
    log_rows: usize,
}

impl TerminalRowWeights {
    fn new(rows: &[[F128; 2]]) -> Self {
        let split = if rows.len() < 4 {
            rows.len()
        } else {
            rows.len().div_ceil(2).max(4)
        };
        Self {
            lo: row_weights(&rows[..split]),
            hi: row_weights(&rows[split..]),
            log_rows: rows.len(),
        }
    }

    fn fold(&self, words: &[F128]) -> Vec<F128> {
        assert_eq!(words.len(), 1usize << self.log_rows);
        if self.log_rows < 4 {
            fold_1b_rows_naive(words, &self.lo)
        } else {
            fold_1b_rows_split(
                words,
                &self.lo,
                &self.hi,
                &PaddingSpec::dense(self.log_rows + 7),
            )
        }
    }

    fn fold_pair(&self, other: &Self, words: &[F128]) -> (Vec<F128>, Vec<F128>) {
        assert_eq!(self.log_rows, other.log_rows);
        if self.log_rows < 4 {
            (self.fold(words), other.fold(words))
        } else {
            fold_1b_rows_split_2way(
                words,
                &self.lo,
                &self.hi,
                &other.lo,
                &other.hi,
                &PaddingSpec::dense(self.log_rows + 7),
            )
        }
    }
}

/// Original evaluation order retained for exact same-binary ablations.
fn terminal_values_reference(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    terminals: &[packed::Claim; 2],
    basis: &[F128],
) -> Result<TerminalValues, String> {
    let mut values = TerminalValues {
        wires: [[F128::ZERO; 3]; 2],
        labels: vec![],
    };
    let m = c.wire_words();
    for side in 0..2 {
        let weights = terminal_weights(c, &terminals[side])?;
        for wire in 0..3 {
            let q = weights.wire_query(c, wire, &basis[c.tag_bits() - c.value_bits..]);
            values.wires[side][wire] = evaluate(&z[wire * m..(wire + 1) * m], &q);
        }
        if side == 0 {
            for wire in 0..3 {
                for digit in 0..c.label_digits() {
                    let bit = digit * c.value_bits;
                    let q = weights.wire_query(c, wire, &basis[bit..bit + c.value_bits]);
                    let block = c.label_block(wire, digit);
                    values
                        .labels
                        .push(evaluate(&public[block * m..(block + 1) * m], &q));
                }
            }
        }
    }
    Ok(values)
}

/// Weighted sum of the indicator `gate & mask == pattern` on one wire.
/// Keep arbitrary packed column weights and factor only the ordinary row MLE.
fn gate_mask_mass(weights: &Weights, mask: usize, pattern: usize) -> F128 {
    let low_mask = mask & (weights.columns.len() - 1);
    let low_pattern = pattern & low_mask;
    let low_bits = weights.columns.len().ilog2() as usize;
    let mass = weights
        .columns
        .iter()
        .enumerate()
        .filter(|(gate, _)| gate & low_mask == low_pattern)
        .fold(F128::ZERO, |acc, (_, weight)| acc + *weight);
    weights.rows[..weights.rows.len() - 2]
        .iter()
        .enumerate()
        .fold(mass, |acc, (bit, row)| {
            let bit = bit + low_bits;
            acc * if mask >> bit & 1 == 0 {
                row[0] + row[1]
            } else {
                row[pattern >> bit & 1]
            }
        })
}

/// Evaluate every digit of the canonical paired sigma by its carry/borrow
/// events. These are the same source-table claims as in `fold_label_tables`.
fn paired_label_values(c: &Circuit, weights: &Weights, basis: &[F128]) -> Vec<F128> {
    let m = c.log_gates;
    let digits = c.label_digits();
    debug_assert!(!c.near_full && !c.normalized && c.value_bits == 1 && digits == m + 2);
    let mut out = vec![F128::ZERO; 3 * digits];
    let mass = |mask, pattern| gate_mask_mass(weights, mask, pattern);
    let even = mass(1, 0);
    let odd = mass(1, 1);
    let last = mass(c.n() - 1, c.n() - 1);
    for bit in 0..m {
        let mask = 1usize << bit;
        let identity = mass(mask, mask);
        let lower = mask - 1;
        // Wire zero decrements the gate label modulo N. Borrow reaches this
        // digit exactly when every lower bit is zero.
        out[bit] = identity + mass(lower, 0);
        // Wire one increments on odd gates. For nonzero digits the ordinary
        // carry already requires an odd gate, so both cases share the formula.
        out[digits + bit] = if bit == 0 {
            F128::ZERO
        } else {
            identity + mass(lower, lower)
        };
        // Wire two sets the low bit and keeps higher bits, except that its
        // final label is 3N instead of 3N-1.
        out[2 * digits + bit] = (if bit == 0 { even + odd } else { identity }) + last;
    }
    out[m] = even;
    out[m + 1] = odd;
    out[digits + m] = even;
    out[2 * digits + m] = last;
    out[2 * digits + m + 1] = odd;
    for (wire, labels) in out.chunks_exact_mut(digits).enumerate() {
        let wire_scale = weights.wire_scale(wire);
        for (label, factor) in labels.iter_mut().zip(basis) {
            *label *= wire_scale * *factor;
        }
    }
    out
}

fn fold_label_tables(
    c: &Circuit,
    public: &[F128],
    weights: &Weights,
    rows: &TerminalRowWeights,
    basis: &[F128],
) -> Vec<F128> {
    // Keep at most four independent source-table folds in flight.
    let m = c.wire_words();
    let count = 3 * c.label_digits();
    let mut labels = Vec::with_capacity(count);
    for begin in (0..count).step_by(4) {
        let batch: Vec<F128> = (begin..(begin + 4).min(count))
            .into_par_iter()
            .map(|index| {
                let (wire, digit) = (index / c.label_digits(), index % c.label_digits());
                let bit = digit * c.value_bits;
                let q = weights.wire_query(c, wire, &basis[bit..bit + c.value_bits]);
                let block = c.label_block(wire, digit);
                claim_check(&q.columns, &rows.fold(&public[block * m..(block + 1) * m]))
            })
            .collect();
        labels.extend(batch);
    }
    labels
}

fn terminal_values_shared(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    terminals: &[packed::Claim; 2],
    basis: &[F128],
) -> Result<TerminalValues, String> {
    let weights = [
        terminal_weights(c, &terminals[0])?,
        terminal_weights(c, &terminals[1])?,
    ];
    let rows = weights
        .each_ref()
        .map(|w| TerminalRowWeights::new(&w.rows[..w.rows.len() - 2]));
    let mut values = TerminalValues {
        wires: [[F128::ZERO; 3]; 2],
        labels: Vec::with_capacity(3 * c.label_digits()),
    };
    let m = c.wire_words();
    // Both sides read the same witness words. Equal terminal queries therefore
    // need one reduction, irrespective of their separate public label claims.
    let shared_witness_query = terminals[0].row_point == terminals[1].row_point
        && terminals[0].column_weights == terminals[1].column_weights;
    for wire in 0..3 {
        let words = &z[wire * m..(wire + 1) * m];
        if shared_witness_query {
            let q = weights[0].wire_query(c, wire, &basis[c.tag_bits() - c.value_bits..]);
            let value = claim_check(&q.columns, &rows[0].fold(words));
            values.wires[0][wire] = value;
            values.wires[1][wire] = value;
            continue;
        }
        let (left, right) = rows[0].fold_pair(&rows[1], words);
        for (side, folded) in [left, right].iter().enumerate() {
            let q = weights[side].wire_query(c, wire, &basis[c.tag_bits() - c.value_bits..]);
            values.wires[side][wire] = claim_check(&q.columns, folded);
        }
    }
    values.labels = if c.copy_mode.is_paper() {
        paired_label_values(c, &weights[0], basis)
    } else {
        fold_label_tables(c, public, &weights[0], &rows[0], basis)
    };
    Ok(values)
}

fn prove_packed<C: Challenger>(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    prepared: BoundedPrepared,
    ch: &mut C,
) -> Result<(PackedProof, Claims), String> {
    prove_packed_with_terminals(c, z, public, prepared, ch, false)
}

fn prove_packed_with_terminals<C: Challenger>(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    prepared: BoundedPrepared,
    ch: &mut C,
    reference: bool,
) -> Result<(PackedProof, Claims), String> {
    let statement = shape(c)?;
    if z.len() != c.witness_words()
        || public.len() != c.public_words()
        || prepared.statement() != &statement
    {
        return Err("bitwidth copy source or prepared dimensions".into());
    }
    ch.observe_label(b"mikros-plonk-subfield-copy-v1");
    ch.observe_bytes(&(c.value_bits as u64).to_le_bytes());
    let (permutation, terminals, _) = packed::prove_bounded_compact(
        prepared,
        &mut NonzeroFirst {
            inner: ch,
            first: true,
        },
    )
    .map_err(|e| format!("bitwidth packed copy: {e}"))?;
    let field = SmallField::for_width(c.tag_bits()).map_err(|e| e.to_string())?;
    let basis = field.basis();
    let values = if reference {
        terminal_values_reference(c, z, public, &terminals, basis)?
    } else {
        terminal_values_shared(c, z, public, &terminals, basis)?
    };
    let proof = PackedProof {
        permutation,
        wire_values: values.wires,
        label_values: values.labels,
    };
    observe_values(&proof.wire_values, &proof.label_values, ch);
    let claims = expand(
        c,
        z.len().ilog2() as usize,
        public.len().ilog2() as usize,
        &proof.wire_values,
        &proof.label_values,
        &terminals,
        F128::ONE,
    )?;
    Ok((proof, claims))
}

fn verify_packed<C: Challenger>(
    c: &Circuit,
    log_z: usize,
    log_public: usize,
    proof: &PackedProof,
    ch: &mut C,
) -> Result<Claims, String> {
    let statement = shape(c)?;
    check_layout(c, log_z, log_public)?;
    if proof.label_values.len() != 3 * c.label_digits() {
        return Err("bitwidth copy label message dimensions".into());
    }
    ch.observe_label(b"mikros-plonk-subfield-copy-v1");
    ch.observe_bytes(&(c.value_bits as u64).to_le_bytes());
    let terminals = packed::verify(
        &statement,
        &proof.permutation,
        &mut NonzeroFirst {
            inner: ch,
            first: true,
        },
    )
    .map_err(|e| format!("bitwidth packed replay: {e}"))?;
    observe_values(&proof.wire_values, &proof.label_values, ch);
    expand(
        c,
        log_z,
        log_public,
        &proof.wire_values,
        &proof.label_values,
        &terminals,
        F128::ONE,
    )
}

fn native_terminals(
    c: &Circuit,
    claims: permutation::CommittedClaims,
) -> Result<[packed::Claim; 2], String> {
    let width = if c.copy_mode == CopyMode::PaperDirectF128 {
        c.tag_bits()
    } else {
        128
    };
    let basis = SmallField::for_width(width).map_err(|e| e.to_string())?;
    let copy_log = c.copy_kappa().ilog2() as usize;
    use mikros_permutation::claims::{LinearQuery, Source};
    let mut out = Vec::with_capacity(2);
    for (side, q) in claims.evaluations.into_iter().enumerate() {
        let LinearQuery::Rows {
            point,
            basis: coefficients,
            row_offset: 0,
        } = q.query
        else {
            return Err("native copy terminal form".into());
        };
        if point.len() != c.h()
            || coefficients != basis.basis()
            || q.source != [Source::Left, Source::Right][side]
        {
            return Err("native copy terminal dimensions".into());
        }
        out.push(packed::Claim {
            row_point: point[copy_log..].to_vec(),
            column_weights: tensor(&point[..copy_log]),
            value: q.value,
        });
    }
    Ok(out.try_into().unwrap())
}

const DENSE_COPY_DOMAIN: &[u8] = b"mikros-plonk-benchmark-copy-dense-f128-v1";

fn prove_dense<C: Challenger>(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    sources: [Vec<F128>; 2],
    ch: &mut C,
) -> Result<(NativeProof, Claims), String> {
    if z.len() != c.witness_words() || public.len() != c.public_words() {
        return Err("dense copy proof dimensions".into());
    }
    ch.observe_label(DENSE_COPY_DOMAIN);
    let statement = shape(c)?;
    let (permutation, source_claims, _, _) = permutation::prove_committed_dense_lockstep(
        &statement,
        [&sources[0], &sources[1]],
        &mut NonzeroFirst {
            inner: ch,
            first: true,
        },
    )
    .map_err(|e| format!("dense copy proof: {e}"))?;
    drop(sources);
    finish_native_proof(c, z, public, permutation, source_claims, F128::ONE, ch)
}

fn prove_native<C: Challenger>(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    prepared: permutation::PreparedPermutation,
    ch: &mut C,
) -> Result<(NativeProof, Claims), String> {
    let statement = shape(c)?;
    if c.tag_bits() != 128
        || z.len() != c.witness_words()
        || public.len() != c.public_words()
        || prepared.statement() != &statement
    {
        return Err("native copy source dimensions".into());
    }
    ch.observe_label(b"mikros-plonk-subfield-copy-native128-v1");
    ch.observe_bytes(&(c.value_bits as u64).to_le_bytes());
    let (permutation, source_claims, _, _) = permutation::prove_committed_lockstep(
        &prepared,
        permutation::Options::default(),
        mikros_permutation::profile::Engine::Registers,
        &mut NonzeroFirst {
            inner: ch,
            first: true,
        },
    )
    .map_err(|e| format!("native copy proof: {e}"))?;
    drop(prepared);
    finish_native_proof(c, z, public, permutation, source_claims, F128::ONE, ch)
}

fn prove_randomized<C: Challenger>(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    sources: [Vec<F128>; 2],
    position_mix: F128,
    ch: &mut C,
) -> Result<(NativeProof, Claims), String> {
    if z.len() != c.witness_words() || public.len() != c.public_words() {
        return Err("randomized copy source dimensions".into());
    }
    let statement = CommittedStatement::new(c.copy_len(), 128).map_err(|e| e.to_string())?;
    let (permutation, source_claims, _, _) = permutation::prove_committed_dense_lockstep(
        &statement,
        [&sources[0], &sources[1]],
        &mut NonzeroFirst {
            inner: ch,
            first: true,
        },
    )
    .map_err(|e| format!("randomized copy proof: {e}"))?;
    drop(sources);
    finish_native_proof(c, z, public, permutation, source_claims, position_mix, ch)
}

fn finish_native_proof<C: Challenger>(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    permutation: permutation::Proof,
    source_claims: permutation::CommittedClaims,
    position_mix: F128,
    ch: &mut C,
) -> Result<(NativeProof, Claims), String> {
    let terminals = native_terminals(c, source_claims)?;
    let (wire_values, label_values) = if c.copy_mode == CopyMode::PaperDirectF128 {
        let field = SmallField::for_width(c.tag_bits()).map_err(|e| e.to_string())?;
        let values = terminal_values_shared(c, z, public, &terminals, field.basis())?;
        (values.wires, values.labels)
    } else if c.tag_bits() > 128 {
        // At b=128 each witness and public label digit is a full field word.
        // Both lockstep trees have the same terminal point and witness vector.
        let weights = terminal_weights(c, &terminals[0])?;
        let point = &terminals[0].row_point[..c.log_gates];
        let m = c.wire_words();
        let wires = std::array::from_fn(|wire| {
            evaluate_ordinary(
                &z[wire * m..(wire + 1) * m],
                point,
                weights.wire_scale(wire),
                false,
            )
        });
        let labels = (0..3)
            .map(|wire| {
                let block = c.label_block(wire, 0);
                evaluate_ordinary(
                    &public[block * m..(block + 1) * m],
                    point,
                    weights.wire_scale(wire),
                    false,
                )
            })
            .collect();
        ([wires; 2], labels)
    } else {
        let field = SmallField::for_width(128).map_err(|e| e.to_string())?;
        let values = terminal_values_reference(c, z, public, &terminals, field.basis())?;
        (values.wires, values.labels)
    };
    let proof = NativeProof {
        permutation,
        wire_values,
        label_values,
    };
    observe_values(&proof.wire_values, &proof.label_values, ch);
    let claims = expand(
        c,
        z.len().ilog2() as usize,
        public.len().ilog2() as usize,
        &proof.wire_values,
        &proof.label_values,
        &terminals,
        position_mix,
    )?;
    Ok((proof, claims))
}

fn verify_native<C: Challenger>(
    c: &Circuit,
    log_z: usize,
    log_public: usize,
    proof: &NativeProof,
    position_mix: Option<F128>,
    ch: &mut C,
) -> Result<Claims, String> {
    check_layout(c, log_z, log_public)?;
    if proof.label_values.len() != 3 * c.label_digits() {
        return Err("native copy proof dimensions".into());
    }
    let statement = if c.copy_mode == CopyMode::PaperDirectF128 {
        ch.observe_label(DENSE_COPY_DOMAIN);
        shape(c)?
    } else {
        CommittedStatement::new(c.copy_len(), 128).map_err(|e| e.to_string())?
    };
    if position_mix.is_none() && c.copy_mode != CopyMode::PaperDirectF128 {
        ch.observe_label(b"mikros-plonk-subfield-copy-native128-v1");
        ch.observe_bytes(&(c.value_bits as u64).to_le_bytes());
    }
    let terminals = native_terminals(
        c,
        permutation::verify_committed_lockstep(
            &statement,
            &proof.permutation,
            &mut NonzeroFirst {
                inner: ch,
                first: true,
            },
        )
        .map_err(|e| format!("native copy replay: {e}"))?,
    )?;
    observe_values(&proof.wire_values, &proof.label_values, ch);
    expand(
        c,
        log_z,
        log_public,
        &proof.wire_values,
        &proof.label_values,
        &terminals,
        position_mix.unwrap_or(F128::ONE),
    )
}

pub fn prove<C: Challenger>(
    c: &Circuit,
    z: &[F128],
    public: &[F128],
    prepared: Prepared,
    ch: &mut C,
) -> Result<(Proof, Claims), String> {
    c.validate()?;
    match prepared {
        Prepared::DenseF128(sources) if c.copy_mode == CopyMode::PaperDirectF128 => {
            prove_dense(c, z, public, sources, ch).map(|(p, q)| (Proof::Native128(p), q))
        }
        Prepared::Packed(p) if c.tag_bits() <= 64 && c.copy_mode != CopyMode::PaperDirectF128 => {
            prove_packed(c, z, public, p, ch).map(|(p, q)| (Proof::Packed(p), q))
        }
        Prepared::Native128(p) if c.tag_bits() == 128 => {
            prove_native(c, z, public, p, ch).map(|(p, q)| (Proof::Native128(p), q))
        }
        Prepared::Randomized128 {
            sources,
            position_mix,
        } if c.tag_bits() > 128 => prove_randomized(c, z, public, sources, position_mix, ch)
            .map(|(p, q)| (Proof::Randomized128(p), q)),
        _ => Err("copy prepared field mismatch".into()),
    }
}

pub fn verify<C: Challenger>(
    c: &Circuit,
    log_z: usize,
    log_public: usize,
    proof: &Proof,
    position_mix: Option<F128>,
    ch: &mut C,
) -> Result<Claims, String> {
    c.validate()?;
    match (proof, position_mix) {
        (Proof::Packed(p), None)
            if c.tag_bits() <= 64 && c.copy_mode != CopyMode::PaperDirectF128 =>
        {
            verify_packed(c, log_z, log_public, p, ch)
        }
        (Proof::Native128(p), None)
            if c.tag_bits() == 128 || c.copy_mode == CopyMode::PaperDirectF128 =>
        {
            verify_native(c, log_z, log_public, p, None, ch)
        }
        (Proof::Randomized128(p), Some(mix)) if c.tag_bits() > 128 => {
            verify_native(c, log_z, log_public, p, Some(mix), ch)
        }
        _ => Err("copy proof field mismatch".into()),
    }
}

/// Preserve the native packed transcript, rejecting only an actual first zero.
struct NonzeroFirst<'a, C> {
    inner: &'a mut C,
    first: bool,
}
impl<C: Challenger> Challenger for NonzeroFirst<'_, C> {
    fn observe_label(&mut self, label: &[u8]) {
        self.inner.observe_label(label);
    }
    fn observe_bytes(&mut self, bytes: &[u8]) {
        self.inner.observe_bytes(bytes);
    }
    fn observe_f128(&mut self, value: F128) {
        self.inner.observe_f128(value);
    }
    fn observe_f128_slice(&mut self, values: &[F128]) {
        self.inner.observe_f128_slice(values);
    }
    fn sample_f128(&mut self) -> F128 {
        if !self.first {
            return self.inner.sample_f128();
        }
        self.first = false;
        loop {
            let value = self.inner.sample_f128();
            if !value.is_zero() {
                return value;
            }
        }
    }
    fn sample_f128_vec(&mut self, n: usize) -> Vec<F128> {
        if !self.first {
            return self.inner.sample_f128_vec(n);
        }
        (0..n).map(|_| self.sample_f128()).collect()
    }
    fn hash_kind(&self) -> flock_hash::HashKind {
        self.inner.hash_kind()
    }
    fn fork_from_seed(&self, _: [F128; 2], _: &'static [u8]) -> Self {
        panic!("copy rejection wrapper cannot fork")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_core::challenger::FsChallenger;
    use flock_field::test_rng::Rng;

    fn challenger(c: &Circuit) -> FsChallenger {
        let mut ch = FsChallenger::new(b"plonk-subfield-copy-tests-v1");
        ch.observe_bytes(&c.digest());
        ch
    }

    fn authenticate(claims: &Claims, z: &[F128], public: &[F128]) -> bool {
        claims.witness.iter().all(|q| evaluate(z, q) == q.value)
            && claims.public.iter().all(|q| evaluate(public, q) == q.value)
    }

    #[test]
    fn normalized_copy_cycles_bind_both_routed_reads_to_the_assignment() {
        let c = Circuit::new_near_full_normalized(14, 1, 97).unwrap();
        let z = c.witness();
        let public = c.public();
        let layout = c.normalized_layout();
        // Independently reconstruct image labels, including across SIMD byte
        // and word boundaries and the transitions between source roles.
        for wire in 0..3 {
            for row in [0, 7, 8, 63, 64, 127, 128, layout.constant_row(), c.n() - 1] {
                let label = (0..c.label_digits()).fold(0, |label, digit| {
                    label
                        | ((c.packed_value(&public, c.label_block(wire, digit) * c.n() + row)
                            as usize)
                            << digit)
                });
                assert_eq!(label, layout.sigma(wire * c.n() + row));
            }
        }
        let prove_copy = |z: &[F128], reference| {
            let prepared = prepare_with_source(&c, z, reference)?;
            let mut ch = challenger(&c);
            let (proof, claims) = prove(&c, z, &public, prepared, &mut ch)?;
            Ok::<_, String>((proof, claims, ch.sample_f128()))
        };
        let (proof, claims, next) = prove_copy(&z, false).unwrap();
        let (reference, reference_claims, reference_next) = prove_copy(&z, true).unwrap();
        assert_eq!(
            bincode::serialize(&proof).unwrap(),
            bincode::serialize(&reference).unwrap()
        );
        assert_eq!(next, reference_next);
        assert_eq!(claims.witness, reference_claims.witness);
        assert_eq!(claims.public, reference_claims.public);
        assert_eq!(claims.witness.len(), 6);
        assert_eq!(claims.public.len(), c.public_blocks());
        let mut ch = challenger(&c);
        let replay = verify(
            &c,
            z.len().ilog2() as usize,
            public.len().ilog2() as usize,
            &proof,
            None,
            &mut ch,
        )
        .unwrap();
        assert_eq!(next, ch.sample_f128());
        assert_eq!(claims.witness, replay.witness);
        assert_eq!(claims.public, replay.public);
        assert!(authenticate(&replay, &z, &public));
        for wire in [1, 2] {
            let mut bad = z.clone();
            bad[wire * c.wire_words()].lo ^= 1;
            assert!(prove_copy(&bad, false).is_err());
            assert!(!authenticate(&replay, &bad, &public));
        }
    }

    #[test]
    fn shared_terminal_folds_match_reference_at_boolean_and_random_points() {
        let mut rng = Rng::new(0xC0F1_128);
        for bits in [1, 2, 4, 8, 16, 32, 64] {
            let c = (0..64)
                .find_map(|seed| {
                    let c = Circuit::new(14, bits, seed).unwrap();
                    (c.io != 0).then_some(c)
                })
                .expect("test fixture with nonzero public output");
            // Dense arbitrary packed inputs exercise every source bit, not
            // only the structured label patterns of the circuit fixture.
            let z = rng.f128_vec(c.witness_words());
            let public = rng.f128_vec(c.public_words());
            let field = SmallField::for_width(c.tag_bits()).unwrap();
            for case in 0..4 {
                let terminals = std::array::from_fn(|side| {
                    let len = c.h() - c.copy_kappa().ilog2() as usize;
                    let point = match case {
                        0 => vec![F128::ZERO; len],
                        1 => vec![F128::ONE; len],
                        2 => vec![[F128::ZERO, F128::ONE][side]; len],
                        _ => {
                            let mut point = rng.f128_vec(len);
                            // Exercise zero block-prefix scales on different
                            // sides without ever normalizing or dividing.
                            point[len - 1] = [F128::ZERO, F128::ONE][side];
                            point
                        }
                    };
                    packed::Claim {
                        row_point: point,
                        column_weights: rng.f128_vec(c.copy_kappa()),
                        value: F128::ZERO,
                    }
                });
                let expected =
                    terminal_values_reference(&c, &z, &public, &terminals, field.basis()).unwrap();
                let actual =
                    terminal_values_shared(&c, &z, &public, &terminals, field.basis()).unwrap();
                assert_eq!(actual.wires, expected.wires, "b={bits}, case={case}");
                assert_eq!(actual.labels, expected.labels, "b={bits}, case={case}");
                assert_eq!(actual.labels.len(), 3 * c.label_digits());
            }
        }
    }

    #[test]
    fn packed_reference_and_shared_terminals_preserve_proof_claims_and_transcript() {
        for bits in [1, 8, 32] {
            let c = (0..64)
                .find_map(|seed| {
                    let c = Circuit::new(14, bits, seed).unwrap();
                    (c.io != 0).then_some(c)
                })
                .expect("test fixture with nonzero public output");
            let z = c.witness();
            let public = c.public();
            let mut outputs = Vec::new();
            for reference in [true, false] {
                let Prepared::Packed(prepared) = prepare(&c, &z, None).unwrap() else {
                    panic!("expected packed copy");
                };
                let mut ch = challenger(&c);
                let (proof, claims) =
                    prove_packed_with_terminals(&c, &z, &public, prepared, &mut ch, reference)
                        .unwrap();
                assert!(authenticate(&claims, &z, &public));
                outputs.push((
                    bincode::serialize(&proof).unwrap(),
                    claims,
                    ch.sample_f128(),
                ));
            }
            assert_eq!(
                outputs[0].0, outputs[1].0,
                "serialized packed proof b={bits}"
            );
            assert_eq!(
                outputs[0].1.witness, outputs[1].1.witness,
                "witness claims b={bits}"
            );
            assert_eq!(
                outputs[0].1.public, outputs[1].1.public,
                "public claims b={bits}"
            );
            assert_eq!(
                outputs[0].2, outputs[1].2,
                "next transcript challenge b={bits}"
            );
        }
    }

    #[test]
    fn direct_and_bitplane_preparation_preserve_complete_packed_proof() {
        for bits in [1, 2, 8, 16, 32] {
            let c = (0..64)
                .find_map(|seed| {
                    let c = Circuit::new(14, bits, seed).unwrap();
                    (c.io != 0).then_some(c)
                })
                .expect("test fixture with nonzero public output");
            let c = if bits == 1 {
                c.with_copy_mode(CopyMode::PaperPacked).unwrap()
            } else {
                c
            };
            let z = c.witness();
            let public = c.public();
            let mut outputs = Vec::new();
            for reference in [true, false] {
                let Prepared::Packed(prepared) = prepare_with_source(&c, &z, reference).unwrap()
                else {
                    panic!("expected packed copy");
                };
                let mut ch = challenger(&c);
                let (proof, claims) =
                    prove_packed_with_terminals(&c, &z, &public, prepared, &mut ch, false).unwrap();
                let mut verifier = challenger(&c);
                let verified = verify_packed(
                    &c,
                    z.len().ilog2() as usize,
                    public.len().ilog2() as usize,
                    &proof,
                    &mut verifier,
                )
                .unwrap();
                assert_eq!(verified.witness, claims.witness);
                assert_eq!(verified.public, claims.public);
                assert!(authenticate(&claims, &z, &public));
                let next = ch.sample_f128();
                assert_eq!(next, verifier.sample_f128());
                outputs.push((
                    bincode::serialize(&Proof::Packed(proof)).unwrap(),
                    claims,
                    next,
                ));
            }
            assert_eq!(outputs[0].0, outputs[1].0, "serialized proof b={bits}");
            assert_eq!(
                outputs[0].1.witness, outputs[1].1.witness,
                "witness claims b={bits}"
            );
            assert_eq!(
                outputs[0].1.public, outputs[1].1.public,
                "public claims b={bits}"
            );
            assert_eq!(
                outputs[0].2, outputs[1].2,
                "next transcript challenge b={bits}"
            );
        }
    }

    #[test]
    fn full_terminals_all_widths_and_tampering() {
        let modes = [1, 2, 4, 8, 16, 32, 64, 128]
            .into_iter()
            .map(|bits| (bits, CopyMode::Default))
            .chain([(1, CopyMode::PaperDirectF128)]);
        for (bits, mode) in modes {
            let c = Circuit::new(14, bits, 97)
                .unwrap()
                .with_copy_mode(mode)
                .unwrap();
            let z = c.witness();
            let public = c.public();
            warmup(&c).unwrap();
            let mut pc = challenger(&c);
            let mix = mixing_challenge(&c, &mut pc);
            let prepared = prepare(&c, &z, mix).unwrap();
            let (proof, claims) = prove(&c, &z, &public, prepared, &mut pc).unwrap();
            assert!(
                authenticate(&claims, &z, &public),
                "prover sources b={bits}"
            );
            assert_eq!(claims.witness.len(), 6);
            assert_eq!(claims.public.len(), 3 * c.label_digits());
            let proof: Proof = bincode::deserialize(&bincode::serialize(&proof).unwrap()).unwrap();
            let mut vc = challenger(&c);
            let verifier_mix = mixing_challenge(&c, &mut vc);
            assert_eq!(mix, verifier_mix);
            let got = verify(
                &c,
                z.len().ilog2() as usize,
                public.len().ilog2() as usize,
                &proof,
                verifier_mix,
                &mut vc,
            )
            .unwrap();
            assert!(authenticate(&got, &z, &public), "verifier sources b={bits}");
            assert_eq!(pc.sample_f128(), vc.sample_f128());
            for mutate in 0..4 {
                let mut bad = proof.clone();
                match &mut bad {
                    Proof::Packed(bad) => match mutate {
                        0 => bad.wire_values[0][0] += F128::ONE,
                        1 => bad.label_values[0] += F128::ONE,
                        2 => {
                            bad.label_values.pop();
                        }
                        _ => bad.permutation.roots[0] += F128::ONE,
                    },
                    Proof::Native128(bad) | Proof::Randomized128(bad) => match mutate {
                        0 => bad.wire_values[0][0] += F128::ONE,
                        1 => bad.label_values[0] += F128::ONE,
                        2 => {
                            bad.label_values.pop();
                        }
                        _ => bad.permutation.roots[0] += F128::ONE,
                    },
                }
                let mut ch = challenger(&c);
                let mix = mixing_challenge(&c, &mut ch);
                assert!(
                    verify(
                        &c,
                        z.len().ilog2() as usize,
                        public.len().ilog2() as usize,
                        &bad,
                        mix,
                        &mut ch,
                    )
                    .is_err(),
                    "proof mutation {mutate}, b={bits}"
                );
            }
            if let Proof::Randomized128(randomized) = &proof {
                let mut ch = challenger(&c);
                let beta = mixing_challenge(&c, &mut ch).unwrap();
                let mut bad = randomized.clone();
                // The mixed terminal stays the same, but the separate source
                // claims still have to authenticate against their own oracles.
                bad.wire_values[0][0] += beta;
                bad.label_values[0] += F128::ONE;
                let claims = verify(
                    &c,
                    z.len().ilog2() as usize,
                    public.len().ilog2() as usize,
                    &Proof::Randomized128(bad),
                    Some(beta),
                    &mut ch,
                )
                .expect("the two changes cancel only at the mixed terminal");
                assert!(!authenticate(&claims, &z, &public));
            }
            let mut bad_z = z.clone();
            if bits <= 64 {
                bad_z[0].lo ^= 1u64 << (bits - 1);
            } else {
                bad_z[0].hi ^= 1u64 << (bits - 65);
            }
            assert!(
                !authenticate(&got, &bad_z, &public),
                "highest witness bit b={bits}"
            );
            let mut bad_public = public.clone();
            bad_public[5 * c.wire_words()].lo ^= 1;
            assert!(!authenticate(&got, &z, &bad_public), "label bit b={bits}");
            let mut bad_c = c.clone();
            bad_c.io ^= 1;
            let mut ch = challenger(&c);
            let mix = mixing_challenge(&c, &mut ch);
            assert!(
                verify(
                    &bad_c,
                    z.len().ilog2() as usize,
                    public.len().ilog2() as usize,
                    &proof,
                    mix,
                    &mut ch,
                )
                .is_err(),
                "changed public output b={bits}"
            );
        }
    }

    #[test]
    fn identity_and_bit_linear_queries_match_independent_tag_oracle() {
        for bits in [1, 2, 4, 8, 16, 32, 64] {
            let c = Circuit::new(14, bits, 31).unwrap();
            let z = c.witness();
            let field = SmallField::for_width(c.tag_bits()).unwrap();
            let copy_kappa = 128 / c.tag_bits();
            for zero_prefix in [false, true] {
                let mut point: Vec<_> = (0..c.h() - copy_kappa.ilog2() as usize)
                    .map(|j| F128::new(23 + 17 * j as u64, j as u64))
                    .collect();
                if zero_prefix {
                    *point.last_mut().unwrap() = F128::ZERO;
                }
                let terminal = packed::Claim {
                    row_point: point.clone(),
                    column_weights: (0..copy_kappa)
                        .map(|j| F128::new(71 + j as u64, 1))
                        .collect(),
                    value: F128::ZERO,
                };
                let weights = terminal_weights(&c, &terminal).unwrap();
                let direct_weight = |index: usize| {
                    point.iter().enumerate().fold(
                        terminal.column_weights[index & (copy_kappa - 1)],
                        |acc, (j, &r)| {
                            acc * if index >> (copy_kappa.ilog2() as usize + j) & 1 == 0 {
                                F128::ONE + r
                            } else {
                                r
                            }
                        },
                    )
                };
                let expected = (0..3 * c.n()).fold(F128::ZERO, |sum, index| {
                    assert_eq!(weights.at(index), direct_weight(index));
                    sum + direct_weight(index) * field.embed(index as u128)
                });
                assert_eq!(identity_labels(&c, &weights, field.basis()), expected);
                for wire in 0..3 {
                    let q = weights.wire_query(&c, wire, &field.basis()[c.tag_bits() - bits..]);
                    let expected = (0..c.n()).fold(F128::ZERO, |sum, gate| {
                        let index = wire * c.n() + gate;
                        sum + direct_weight(index)
                            * field.embed(c.packed_value(&z, index) << (c.tag_bits() - bits))
                    });
                    assert_eq!(
                        evaluate(&z[wire * c.wire_words()..(wire + 1) * c.wire_words()], &q),
                        expected,
                        "raw source mapping b={bits}, wire={wire}"
                    );
                }
            }
        }
    }
}
