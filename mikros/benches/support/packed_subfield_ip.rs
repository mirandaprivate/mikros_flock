//! The Laurent reduction for true binary subfields of F128.
//!
//! Input words store consecutive polynomial-basis coordinates of the subfield.
//! The caller binds the sources before calling either entry point and checks
//! the returned terminal functionals against the original packed words.
//!
//! Bench-only compatibility adapter: the frozen helper's optional single-word
//! GFNI API has been removed from the current library. Explicit `gfni` mode
//! uses the existing byte Lookup fallback; the default fused branch is unchanged.

use flock_field::{F128, F256Unreduced};
use flock_transcript::challenger::Challenger;
use mikros::{InnerProductProof, MatrixClaim, inner_product, packing::binary_tables as lookup};
use mikros_permutation::field::{FastField, raw};
use rayon::prelude::{IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator};
use serde::{Deserialize, Serialize};
use std::time::Instant;

use crate::ip_coefficients;

#[derive(Debug, Serialize, Deserialize)]
pub struct Proof {
    corrections: Vec<u8>,
    inner_product: InnerProductProof,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ProverStages {
    pub coefficients_ms: f64,
    pub projection_ms: f64,
    pub tail_ms: f64,
    pub projection_mode: &'static str,
}

fn ms(elapsed: std::time::Duration) -> f64 {
    elapsed.as_secs_f64() * 1000.0
}

fn correction_bytes(bits: usize) -> usize {
    (128 - bits).div_ceil(8)
}

fn bind(ch: &mut impl Challenger, bits: usize, log_n: usize, claim: F128, corrections: &[u8]) {
    ch.observe_label(b"mikros-subfield-packed-ip-laurent-v1");
    ch.observe_bytes(&(bits as u64).to_le_bytes());
    ch.observe_bytes(&(log_n as u64).to_le_bytes());
    ch.observe_f128(claim);
    ch.observe_bytes(corrections);
}

fn sample_nonzero(ch: &mut impl Challenger) -> F128 {
    loop {
        let x = ch.sample_f128();
        if !x.is_zero() {
            return x;
        }
    }
}

fn powers(x: F128, kappa: usize) -> Vec<F128> {
    let mut weights = vec![F128::ONE; kappa];
    for column in 1..kappa {
        weights[column] = weights[column - 1] * x;
    }
    weights
}

pub fn storage_bytes(words: &[F128]) -> &[u8] {
    assert!(cfg!(target_endian = "little"));
    // SAFETY: F128 is repr(C), has two initialized u64 words, and has no
    // padding. The immutable view borrows exactly the initialized slice.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), std::mem::size_of_val(words)) }
}

fn reference_pack(words: &[F128], basis_weights: &[F128], field: &FastField) -> Vec<F128> {
    let bits = field.base.bits;
    if bits <= 16 {
        let bit_weights: [F128; 128] =
            std::array::from_fn(|i| basis_weights[i / bits] * field.base.basis()[i % bits]);
        return lookup::pack_rows(
            storage_bytes(words),
            &bit_weights,
            mikros::tensor::Kernel::Lookup,
        );
    }
    let mask = field.base.mask();
    words
        .par_iter()
        .map(|&word| {
            let mut value = raw(word);
            let mut sum = F256Unreduced::ZERO;
            for &weight in basis_weights {
                sum ^= field.embed(value & mask).mul_unreduced(weight);
                value >>= bits;
            }
            sum.reduce()
        })
        .collect()
}

#[inline]
fn project_nibbles(word: F128, tables: &[[F128; 16]; 32]) -> F128 {
    let mut sums = [F128::ZERO; 4];
    for (part, table) in [
        word.lo as u32,
        (word.lo >> 32) as u32,
        word.hi as u32,
        (word.hi >> 32) as u32,
    ]
    .into_iter()
    .zip(tables.as_chunks::<8>().0)
    {
        for (j, sum) in sums.iter_mut().enumerate() {
            *sum += table[j][((part >> (4 * j)) & 15) as usize];
            *sum += table[j + 4][((part >> (16 + 4 * j)) & 15) as usize];
        }
    }
    (sums[0] + sums[1]) + (sums[2] + sums[3])
}

fn pack(words: &[F128], basis_weights: &[F128], field: &FastField, mode: &str) -> Vec<F128> {
    if mode == "reference" {
        return reference_pack(words, basis_weights, field);
    }
    let bit_weights = row_bit_weights(basis_weights, field);
    if mode == "bytes" || mode == "gfni" {
        return lookup::pack_rows(
            storage_bytes(words),
            &bit_weights,
            mikros::tensor::Kernel::Lookup,
        );
    }

    // A byte-linear map is the XOR of two nibble maps. These split tables
    // occupy 8 KiB and fit in L1 even when both source arrays are streaming.
    let mut tables = [[F128::ZERO; 16]; 32];
    for (nibble, table) in tables.iter_mut().enumerate() {
        for value in 1usize..16 {
            table[value] = table[value & (value - 1)]
                + bit_weights[nibble * 4 + value.trailing_zeros() as usize];
        }
    }
    if rayon::current_num_threads() == 1 {
        words
            .iter()
            .map(|&word| project_nibbles(word, &tables))
            .collect()
    } else {
        words
            .par_iter()
            .with_min_len(512)
            .map(|&word| project_nibbles(word, &tables))
            .collect()
    }
}

fn row_bit_weights(weights: &[F128], field: &FastField) -> [F128; 128] {
    let bits = field.base.bits;
    let basis = field.base.basis();
    std::array::from_fn(|i| weights[i / bits] * basis[i % bits])
}

pub fn terminals(
    proof: &InnerProductProof,
    row_point: &[F128],
    a_weights: Vec<F128>,
    b_weights: Vec<F128>,
) -> [MatrixClaim; 2] {
    let row_factors: Vec<_> = row_point.iter().map(|&y| [F128::ONE + y, y]).collect();
    [
        MatrixClaim {
            column_weights: a_weights,
            row_factors: row_factors.clone(),
            value: proof.final_a,
        },
        MatrixClaim {
            column_weights: b_weights,
            row_factors,
            value: proof.final_b,
        },
    ]
}

fn shape(log_n: usize, claim: u128, field: &FastField) -> Result<(usize, usize), String> {
    let bits = field.base.bits;
    if !matches!(bits, 2 | 4 | 8 | 16 | 32 | 64) || claim & !field.base.mask() != 0 {
        return Err("invalid subfield size or inner-product claim".into());
    }
    let kappa = 128 / bits;
    let row_log = log_n
        .checked_sub(kappa.ilog2() as usize)
        .ok_or("not enough values for a packed row")?;
    if log_n >= usize::BITS as usize {
        return Err("input length does not fit usize".into());
    }
    Ok((kappa, row_log))
}

pub fn prove_with_stages(
    a: &[F128],
    b: &[F128],
    log_n: usize,
    claim: u128,
    field: &FastField,
    ch: &mut impl Challenger,
) -> Result<(Proof, [MatrixClaim; 2], ProverStages), String> {
    let started = Instant::now();
    let (kappa, row_log) = shape(log_n, claim, field)?;
    if a.len() != 1 << row_log || b.len() != a.len() {
        return Err("incorrect packed source lengths".into());
    }
    let bits = field.base.bits;
    let coefficients = ip_coefficients::correlate(a, b, field);
    if coefficients[kappa - 1] != claim {
        return Err("constant Laurent coefficient disagrees with the source inner product".into());
    }
    let mut plus = 0u128;
    let mut minus = 0u128;
    for i in 0..kappa - 1 {
        plus |= coefficients[kappa + i] << (i * bits);
        minus |= coefficients[kappa - 2 - i] << (i * bits);
    }
    let bytes = correction_bytes(bits);
    let mut corrections = Vec::with_capacity(2 * bytes);
    corrections.extend_from_slice(&plus.to_le_bytes()[..bytes]);
    corrections.extend_from_slice(&minus.to_le_bytes()[..bytes]);
    let projection = Instant::now();
    bind(ch, bits, log_n, field.embed(claim), &corrections);
    let x = sample_nonzero(ch);
    let a_weights = powers(x, kappa);
    let b_weights = powers(x.inv(), kappa);
    let mode = match std::env::var("MIKROS_IP_PROJECTION").as_deref() {
        Ok("reference") => "reference",
        Ok("bytes") => "bytes",
        Ok("nibbles") => "nibbles",
        Ok("gfni") => "gfni",
        Ok("fused") | Err(std::env::VarError::NotPresent) => "fused",
        _ => {
            return Err(
                "MIKROS_IP_PROJECTION must be reference, bytes, nibbles, gfni, or fused".into(),
            );
        }
    };
    let (inner_product, point, tail) = if mode == "fused" {
        let (a, b) = (storage_bytes(a), storage_bytes(b));
        let (a_basis, b_basis) = (
            row_bit_weights(&a_weights, field),
            row_bit_weights(&b_weights, field),
        );
        let projected = inner_product::ProjectedInnerProduct::with_projector(|accumulate| {
            mikros_permutation::packed::project_bit_linear_pair(
                a, b, &a_basis, &b_basis, accumulate,
            )
        })
        .unwrap_or_else(|| inner_product::prepare_projected_rows(a, b, &a_basis, &b_basis));
        let tail = Instant::now();
        let (proof, point) = projected.prove(ch);
        (proof, point, tail)
    } else {
        let a = pack(a, &a_weights, field, mode);
        let b = pack(b, &b_weights, field, mode);
        let tail = Instant::now();
        let (proof, point) = inner_product::prove_native_owned(a, b, ch);
        (proof, point, tail)
    };
    let claims = terminals(&inner_product, &point, a_weights, b_weights);
    let stages = ProverStages {
        coefficients_ms: ms(projection.duration_since(started)),
        projection_ms: ms(tail.duration_since(projection)),
        tail_ms: ms(tail.elapsed()),
        projection_mode: mode,
    };
    Ok((
        Proof {
            corrections,
            inner_product,
        },
        claims,
        stages,
    ))
}

pub fn verify(
    proof: &Proof,
    log_n: usize,
    claim: u128,
    field: &FastField,
    ch: &mut impl Challenger,
) -> Result<[MatrixClaim; 2], String> {
    let (kappa, row_log) = shape(log_n, claim, field)?;
    let bits = field.base.bits;
    let bytes = correction_bytes(bits);
    if proof.corrections.len() != 2 * bytes || proof.inner_product.rounds.len() != row_log {
        return Err("incorrect Laurent proof length".into());
    }
    let mut coefficients = [0u128; 2];
    for (packed, coeff) in proof.corrections.chunks_exact(bytes).zip(&mut coefficients) {
        let mut padded = [0u8; 16];
        padded[..bytes].copy_from_slice(packed);
        *coeff = u128::from_le_bytes(padded);
        if *coeff >> (128 - bits) != 0 {
            return Err("nonzero padding in Laurent coefficients".into());
        }
    }
    let claim = field.embed(claim);
    bind(ch, bits, log_n, claim, &proof.corrections);
    let x = sample_nonzero(ch);
    let inverse = x.inv();
    let evaluate = |coefficients: u128, z: F128| {
        (0..kappa - 1).rev().fold(F128::ZERO, |sum, i| {
            sum * z + field.embed((coefficients >> (i * bits)) & field.base.mask())
        })
    };
    let packed_claim =
        claim + x * evaluate(coefficients[0], x) + inverse * evaluate(coefficients[1], inverse);
    let y = inner_product::verify(&proof.inner_product, packed_claim, ch)
        .map_err(|err| err.to_string())?;
    Ok(terminals(
        &proof.inner_product,
        &y,
        powers(x, kappa),
        powers(inverse, kappa),
    ))
}
