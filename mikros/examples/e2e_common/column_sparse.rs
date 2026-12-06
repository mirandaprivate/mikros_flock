//! R1CS with packing across instances (Algorithm 6, `alg:multiple-instance-packing`),
//! with authenticated A/B matrix evaluations and C=I.
//!
//! The caller binds the statement and commitments before entering this
//! reduction. It then authenticates both matrix claims and every witness claim.

use crate::e2e_common::{
    TreeVerifier,
    batched_boolean::TransposedWitness,
    column_boolean::{bytes, deinterleave, identity_claim, witness_claim},
};
use flock_core::{challenger::Challenger, pcs::functional::TensorClaim, r1cs::SparseBinaryMatrix};
use mikros::{
    MatrixClaim, hadamard,
    circuit::multiple::matrix::{self as multiple_image, BatchClaims, BatchProof, MatrixEvaluation},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Proof {
    pub hadamards: Vec<hadamard::Proof>,
    pub images: [BatchProof; 2],
}

fn shape(view: &TreeVerifier<'_>) -> Result<usize, String> {
    let log_n = view.r1cs.k_log;
    if view.nu != 8 || view.live_rows != 256 || !(7..=24).contains(&log_n) {
        return Err("sparse column R1CS requires 256 live executions".into());
    }
    Ok(log_n)
}

fn bind<C: Challenger>(log_n: usize, ch: &mut C) {
    ch.observe_label(b"mikros-packed-r1cs-sparse-column-c-is-identity-v1");
    ch.observe_bytes(&(log_n as u64).to_le_bytes());
}

fn image_sources(sources: &[hadamard::Claims], side: usize) -> Vec<MatrixClaim> {
    sources
        .iter()
        .map(|claim| if side == 0 { &claim.a } else { &claim.b })
        .cloned()
        .collect()
}

fn outputs(
    image_claims: [BatchClaims; 2],
    sources: &[hadamard::Claims],
) -> Result<([MatrixEvaluation; 2], Vec<TensorClaim>), String> {
    let [left, right] = image_claims;
    let mut witnesses = Vec::with_capacity(4);
    witnesses.push(witness_claim(left.weights, left.witness)?);
    witnesses.push(witness_claim(right.weights, right.witness)?);
    witnesses.extend(
        sources
            .iter()
            .enumerate()
            .map(|(group, query)| identity_claim(group, &query.c)),
    );
    Ok(([left.matrix, right.matrix], witnesses))
}

pub fn prove<C: Challenger>(
    view: &TreeVerifier<'_>,
    matrices: [&SparseBinaryMatrix; 2],
    witness: &TransposedWitness,
    ch: &mut C,
) -> Result<(Proof, [MatrixEvaluation; 2], Vec<TensorClaim>), String> {
    let log_n = shape(view)?;
    let n = 1usize << log_n;
    if !view.r1cs.c0_is_identity()
        || [&witness.z, &witness.a, &witness.b]
            .iter()
            .any(|words| words.len() != 2 * n)
        || matrices
            .iter()
            .any(|matrix| matrix.num_rows != n || matrix.num_cols != n)
    {
        return Err("sparse column R1CS shape or witness length".into());
    }
    bind(log_n, ch);
    let serial = std::env::var_os("MIKROS_SERIAL_DEINTERLEAVE")
        .map_or(witness.z.len() <= 1 << 17, |value| value == "1");
    let groups = deinterleave(&witness.z, serial);
    let groups = groups.each_ref().map(Vec::as_slice);
    let a = [&witness.a[..n], &witness.a[n..]];
    let b = [&witness.b[..n], &witness.b[n..]];
    let (hadamards, sources) = hadamard::prove_batch_shared_rows(
        &a.map(bytes),
        &b.map(bytes),
        &groups.map(bytes),
        log_n + 7,
        mikros::Kernel::PairAggregate,
        ch,
    )
    .map_err(|e| format!("sparse column R1CS Hadamard: {e:?}"))?;
    let (left, left_claims) =
        multiple_image::prove_batch(matrices[0], &groups, &a, &image_sources(&sources, 0), ch)?;
    let (right, right_claims) =
        multiple_image::prove_batch(matrices[1], &groups, &b, &image_sources(&sources, 1), ch)?;
    let (matrices, witness_claims) = outputs([left_claims, right_claims], &sources)?;
    Ok((
        Proof {
            hadamards,
            images: [left, right],
        },
        matrices,
        witness_claims,
    ))
}

pub fn verify<C: Challenger>(
    view: &TreeVerifier<'_>,
    proof: &Proof,
    ch: &mut C,
) -> Result<([MatrixEvaluation; 2], Vec<TensorClaim>), String> {
    let log_n = shape(view)?;
    if proof.hadamards.len() != 2 {
        return Err("sparse column R1CS proof block count".into());
    }
    bind(log_n, ch);
    let sources = hadamard::verify_batch_shared_rows(&proof.hadamards, log_n + 7, ch)
        .map_err(|e| format!("sparse column R1CS Hadamard verify: {e:?}"))?;
    let left =
        multiple_image::verify_batch(log_n, &image_sources(&sources, 0), &proof.images[0], ch)?;
    let right =
        multiple_image::verify_batch(log_n, &image_sources(&sources, 1), &proof.images[1], ch)?;
    outputs([left, right], &sources)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_core::{
        challenger::FsChallenger,
        circuit::Circuit,
        r1cs::{BlockR1cs, WitnessLayout},
        schedule::{Registry, TableType},
    };
    use flock_field::F128;
    use std::sync::OnceLock;

    #[test]
    fn sparse_reduction_returns_both_matrix_and_all_witness_claims() {
        let identity = SparseBinaryMatrix::new(128, 128, (0..128).map(|i| vec![i]).collect());
        let broadcast = SparseBinaryMatrix::new(128, 128, vec![vec![0]; 128]);
        let r1cs = BlockR1cs {
            m: 15,
            k_log: 7,
            k_skip: 7,
            useful_bits: 128,
            a_0: identity.clone(),
            b_0: broadcast,
            c_0: identity,
            layout: WitnessLayout::BatchMajor,
            const_pin: Some(0),
            digest_cache: OnceLock::new(),
            csc_cache: OnceLock::new(),
        };
        let registry = Registry::new(vec![TableType::from_block_r1cs(&r1cs)], 8);
        let circuit = Circuit::new(&registry, vec![256], 0, Vec::new()).unwrap();
        let view = TreeVerifier {
            nu: 8,
            r1cs: &r1cs,
            registry: &registry,
            circuit: &circuit,
            public: &[],
            live_rows: 256,
        };
        let ones = F128::new(u64::MAX, u64::MAX);
        let mut a: Vec<_> = (0..256)
            .map(|i| F128::new(i * 613 + 29, i * 1709 + 61))
            .collect();
        a[0] = ones;
        a[128] = ones;
        // A is the identity and B selects the constant wire in each group.
        let z: Vec<_> = (0..128).flat_map(|i| [a[i], a[128 + i]]).collect();
        let witness = TransposedWitness {
            a,
            b: vec![ones; 256],
            z,
        };
        let matrices = [&r1cs.a_0, &r1cs.b_0];
        let mut prover = FsChallenger::new(b"sparse-column-test");
        let (proof, matrix_claims, witness_claims) =
            prove(&view, matrices, &witness, &mut prover).unwrap();
        let mut verifier = FsChallenger::new(b"sparse-column-test");
        assert_eq!(
            verify(&view, &proof, &mut verifier).unwrap(),
            (matrix_claims.clone(), witness_claims.clone())
        );
        assert_eq!(prover.sample_f128(), verifier.sample_f128());

        let eq_pair = |&point: &F128| [F128::ONE + point, point];
        let row_weight = |rows: &[[F128; 2]], index: usize| {
            rows.iter()
                .enumerate()
                .map(|(bit, factors)| factors[(index >> bit) & 1])
                .fold(F128::ONE, |a, b| a * b)
        };
        for (matrix, claim) in matrices.into_iter().zip(&matrix_claims) {
            let row: Vec<_> = claim.row_point.iter().map(eq_pair).collect();
            let column: Vec<_> = claim.column_point.iter().map(eq_pair).collect();
            let actual = matrix
                .rows
                .iter()
                .enumerate()
                .fold(F128::ZERO, |sum, (i, js)| {
                    js.iter().fold(sum, |sum, &j| {
                        sum + row_weight(&row, i) * row_weight(&column, j)
                    })
                });
            assert_eq!(actual, claim.value);
        }
        assert_eq!(witness_claims.len(), 4);
        for claim in witness_claims {
            let actual =
                witness
                    .z
                    .iter()
                    .enumerate()
                    .fold(F128::ZERO, |sum, (i, word)| {
                        let raw = u128::from(word.lo) | (u128::from(word.hi) << 64);
                        let columns = claim.columns.iter().enumerate().fold(
                            F128::ZERO,
                            |sum, (bit, weight)| {
                                if (raw >> bit) & 1 == 1 {
                                    sum + *weight
                                } else {
                                    sum
                                }
                            },
                        );
                        sum + row_weight(&claim.rows, i) * columns
                    });
            assert_eq!(actual, claim.value);
        }

        let mut bad = proof;
        bad.images[0].ip2.final_b += F128::ONE;
        assert!(verify(&view, &bad, &mut FsChallenger::new(b"sparse-column-test")).is_err());
    }
}
