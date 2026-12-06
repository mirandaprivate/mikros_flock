//! R1CS with packing across instances and committed sparse matrix evaluation
//! (Algorithm 6, `alg:multiple-instance-packing`). This variant uses additive FRI.

#[path = "column_sparse.rs"]
mod column_sparse;
#[path = "grinding.rs"]
mod grinding;
#[path = "../e2e_plonk_fri/pcs.rs"]
mod pcs;
#[path = "sparse_fri_sources.rs"]
mod sparse_fri_sources;

use super::{
    e2e_common::{TreeVerifier, batched_boolean::TransposedWitness},
    hash_fixture::HashKind,
    hash_mikros::{PublicIo, public_claims},
};
use flock_core::{
    challenger::{Challenger, FsChallenger},
    pcs::{OpeningGrinding, paired},
    r1cs::SparseBinaryMatrix,
};
use flock_field::F128;
use grinding::GrindingChallenger;
use mikros::{
    circuit::multiple::matrix::MatrixEvaluation, lookup::sparse_matrix as sparse,
    pcs::pack::packed_sources as packed,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sparse_fri_sources as transport;
use std::time::Instant;

struct MatrixKey {
    statement: sparse::Statement,
    static_root: transport::Commitment,
    static_key: transport::VerifierKey,
    read_key: transport::VerifierKey,
}

pub struct VerificationKey {
    witness: pcs::VerifierKey,
    matrices: [MatrixKey; 2],
    circuit_digest: [u8; 32],
    r1cs_digest: [u8; 32],
}

struct MatrixData {
    prepared: sparse::Prepared,
    static_source: transport::Source,
    static_words: Vec<F128>,
    static_cache: Option<transport::Cache>,
    read_source: transport::Source,
    read_words: usize,
}

pub struct Setup {
    pub vk: VerificationKey,
    witness: pcs::Source,
    matrices: [MatrixData; 2],
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn encoded<T: Serialize>(v: &T) -> Vec<u8> {
    bincode::serialize(v).expect("serialize sparse FRI transcript element")
}

fn matrix_setup(matrix: &SparseBinaryMatrix) -> Result<(MatrixData, MatrixKey), String> {
    let prepared = sparse::Prepared::new_balanced_padding(matrix).map_err(|e| e.to_string())?;
    let cols: Vec<_> = sparse::OracleId::STATIC
        .iter()
        .map(|&id| prepared.static_column(id).expect("static oracle"))
        .collect();
    let specs: Vec<_> = cols
        .iter()
        .map(|col| {
            let bits = (u64::BITS - col.iter().copied().max().unwrap_or(0).leading_zeros()).max(1);
            (col.len(), (bits as usize).next_power_of_two())
        })
        .collect();
    let static_layout = packed::Layout::new(&specs)?;
    let static_words = static_layout.pack_u64(&cols)?;
    let static_source = transport::Source::new(static_layout, 0)?;
    let (static_root, static_cache) = static_source.commit(&static_words)?;
    let statement = prepared.statement(*blake3::hash(&encoded(&static_root)).as_bytes());
    let reads = 1usize << statement.entry_log;
    let read_layout = packed::Layout::new(&[(reads, 128), (reads, 128)])?;
    let read_words = read_layout.word_len();
    let read_source = transport::Source::new(read_layout, 0)?;
    let key = MatrixKey {
        statement,
        static_root,
        static_key: static_source.verifier_key().clone(),
        read_key: read_source.verifier_key().clone(),
    };
    Ok((
        MatrixData {
            prepared,
            static_source,
            static_words,
            static_cache: Some(static_cache),
            read_source,
            read_words,
        },
        key,
    ))
}

impl Setup {
    pub fn new(view: &TreeVerifier<'_>, [a, b]: [&SparseBinaryMatrix; 2]) -> Result<Self, String> {
        if view.nu != 8 || view.live_rows != 256 || !(7..=24).contains(&view.r1cs.k_log) {
            return Err("sparse FRI requires 256 independent executions".into());
        }
        let words = 2usize << view.r1cs.k_log;
        let witness = pcs::Source::new(words, 0)?;
        let (a, ak) = matrix_setup(a)?;
        let (b, bk) = matrix_setup(b)?;
        Ok(Self {
            vk: VerificationKey {
                witness: witness.verifier_key().clone(),
                matrices: [ak, bk],
                circuit_digest: view.circuit.digest(),
                r1cs_digest: view.r1cs.statement_digest(),
            },
            witness,
            matrices: [a, b],
        })
    }

    /// Opening consumes the current FRI codeword cache. Rebuild it deterministically
    /// between proofs, and account for that work in the benchmark.
    pub fn refresh_static_caches(&mut self) -> Result<(), String> {
        for (matrix, key) in self.matrices.iter_mut().zip(&self.vk.matrices) {
            if matrix.static_cache.is_none() {
                let (root, cache) = matrix.static_source.commit(&matrix.static_words)?;
                if root != key.static_root {
                    return Err("sparse FRI static commitment changed".into());
                }
                matrix.static_cache = Some(cache);
            }
        }
        Ok(())
    }

    pub fn metadata(&self) -> Value {
        json!({
            "arithmetization":"binary packed R1CS", "pcs_backend":pcs::BACKEND_NAME,
            "pcs_profile":pcs::profile(), "instances":256, "packed_groups":2, "instance_packing_width":128,
            "matrix_authentication":"committed Spartan-style sparse lookup for A/B; C=I",
            "matrix_nonzeros":self.vk.matrices.each_ref().map(|m| m.statement.nonzeros),
            "matrix_entry_logs":self.vk.matrices.each_ref().map(|m| m.statement.entry_log),
            "matrix_static_pcs_params":self.vk.matrices.each_ref().map(|m| m.static_key.parameter_profile()),
            "matrix_read_pcs_params":self.vk.matrices.each_ref().map(|m| m.read_key.parameter_profile()),
            "witness_words":self.vk.witness.words(),
            "witness_pcs_params":self.vk.witness.parameter_profile(),
            "witness_parameter_digest":blake3::Hash::from(self.vk.witness.parameter_digest()).to_hex().to_string(),
            "pcs_claims":5, "pcs_complete":true, "zero_knowledge_claim":false,
            "gate_hadamard_invocations":2, "permutation_proof":false,
            "pcs_data_policy":"one witness FRI opening and one static plus one online read opening per A/B matrix; static cache refresh reported separately"
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct MatrixProof {
    read_root: transport::Commitment,
    lookup: sparse::Proof,
    statics: transport::Proof,
    reads: transport::Proof,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Proof {
    pub commitment: pcs::Commitment,
    image: column_sparse::Proof,
    matrices: [MatrixProof; 2],
    nonces: Vec<u64>,
    pairing_nonce: u64,
    opening: mikros::pcs::pack::packed_opening::Proof,
    opening_nonces: Vec<u64>,
    witness_pcs: Vec<u8>,
}

fn bind(
    kind: HashKind,
    view: &TreeVerifier<'_>,
    vk: &VerificationKey,
    witness: &pcs::Commitment,
) -> Result<FsChallenger, String> {
    if view.circuit.digest() != vk.circuit_digest {
        return Err("sparse FRI verification key belongs to another circuit".into());
    }
    let mut ch = FsChallenger::new(b"mikros-hash-packed-r1cs-sparse-lookup-fri-v1");
    ch.observe_label(kind.as_str().as_bytes());
    ch.observe_bytes(&vk.circuit_digest);
    ch.observe_bytes(&vk.r1cs_digest);
    ch.observe_f128_slice(view.public);
    ch.observe_bytes(&vk.witness.parameter_digest());
    ch.observe_bytes(&encoded(witness));
    for key in &vk.matrices {
        ch.observe_bytes(&encoded(&key.statement));
        key.static_key.bind_commitment(&key.static_root, &mut ch)?;
    }
    Ok(ch)
}

fn distribute(evaluations: Vec<sparse::Evaluation>) -> (Vec<packed::Claim>, Vec<packed::Claim>) {
    let (mut statics, mut reads) = (Vec::new(), Vec::new());
    for e in evaluations {
        let (target, column) = match e.source {
            sparse::OracleId::ReadRow => (&mut reads, 0),
            sparse::OracleId::ReadCol => (&mut reads, 1),
            id => (
                &mut statics,
                sparse::OracleId::STATIC
                    .iter()
                    .position(|&s| s == id)
                    .expect("static oracle"),
            ),
        };
        target.push(packed::Claim {
            column,
            point: e.point,
            value: e.value,
        });
    }
    (statics, reads)
}

fn bind_reads<C: Challenger>(
    ch: &mut C,
    key: &MatrixKey,
    read_root: &transport::Commitment,
) -> Result<(), String> {
    ch.observe_label(b"mikros-fri-sparse-lookup-read-root-v1");
    key.read_key.bind_commitment(read_root, ch)
}

fn prove_matrix<C: Challenger>(
    matrix: &mut MatrixData,
    key: &MatrixKey,
    query: &MatrixEvaluation,
    ch: &mut C,
) -> Result<(MatrixProof, [f64; 3]), String> {
    let t = Instant::now();
    let reads = matrix
        .prepared
        .gather(&query.row_point, &query.column_point)
        .map_err(|e| e.to_string())?;
    let mut read_words = Vec::with_capacity(matrix.read_words);
    read_words.extend_from_slice(&reads.read_row);
    read_words.extend_from_slice(&reads.read_col);
    read_words.resize(matrix.read_words, F128::ZERO);
    let (read_root, read_cache) = matrix.read_source.commit(&read_words)?;
    let read_commit_ms = ms(t);
    bind_reads(ch, key, &read_root)?;
    let t = Instant::now();
    let (lookup, evals) = sparse::prove(
        &matrix.prepared,
        &key.statement,
        &query.row_point,
        &query.column_point,
        query.value,
        &reads,
        ch,
    )
    .map_err(|e| e.to_string())?;
    let lookup_ms = ms(t);
    drop(reads);
    let (static_claims, read_claims) = distribute(evals);
    let t = Instant::now();
    let statics = matrix.static_source.prove(
        &matrix.static_words,
        &key.static_root,
        matrix
            .static_cache
            .take()
            .ok_or("missing sparse FRI static cache")?,
        &static_claims,
        ch,
    )?;
    let reads = matrix
        .read_source
        .prove(&read_words, &read_root, read_cache, &read_claims, ch)?;
    Ok((
        MatrixProof {
            read_root,
            lookup,
            statics,
            reads,
        },
        [read_commit_ms, lookup_ms, ms(t)],
    ))
}

fn verify_matrix<C: Challenger>(
    key: &MatrixKey,
    query: &MatrixEvaluation,
    proof: &MatrixProof,
    ch: &mut C,
) -> Result<(), String> {
    bind_reads(ch, key, &proof.read_root)?;
    let evals = sparse::verify(
        &key.statement,
        &query.row_point,
        &query.column_point,
        query.value,
        &proof.lookup,
        ch,
    )
    .map_err(|e| e.to_string())?;
    let (statics, reads) = distribute(evals);
    key.static_key
        .verify(&key.static_root, &statics, &proof.statics, ch)?;
    key.read_key
        .verify(&proof.read_root, &reads, &proof.reads, ch)
}

pub fn prove(
    kind: HashKind,
    view: &TreeVerifier<'_>,
    matrices: [&SparseBinaryMatrix; 2],
    witness: &TransposedWitness,
    io: &PublicIo,
    setup: &mut Setup,
) -> Result<(Proof, Value, FsChallenger), String> {
    let begin = Instant::now();
    eprintln!("stage=online_sparse_fri_witness_commit");
    let (commitment, cache) = setup.witness.commit(&witness.z)?;
    let commit_ms = ms(begin);
    let mut ch = GrindingChallenger::prover(bind(kind, view, &setup.vk, &commitment)?);
    let t = Instant::now();
    let (image, matrix_claims, mut claims) =
        column_sparse::prove(view, matrices, witness, &mut ch)?;
    let reduction_ms = ms(t);
    let mut proofs = Vec::with_capacity(2);
    let mut lookup_times = [0.0; 3];
    for ((matrix, key), claim) in setup
        .matrices
        .iter_mut()
        .zip(&setup.vk.matrices)
        .zip(&matrix_claims)
    {
        eprintln!("stage=online_sparse_matrix_lookup_{}", proofs.len());
        let (proof, times) = prove_matrix(matrix, key, claim, &mut ch)?;
        proofs.push(proof);
        for (sum, elapsed) in lookup_times.iter_mut().zip(times) {
            *sum += elapsed;
        }
    }
    let public = public_claims(view, io, &mut ch);
    let (mut ch, nonces) = ch.finish()?;
    let (pairing_nonce, mut queries) =
        paired::reduce_prover(&public, OpeningGrinding::per_challenge_128(), &mut ch)
            .map_err(|e| format!("sparse FRI public I/O: {e:?}"))?;
    queries.append(&mut claims);
    let t = Instant::now();
    let mut och = GrindingChallenger::prover(ch);
    let (opening, terminal) =
        mikros::pcs::pack::packed_opening::prove_with_direct(&[(&witness.z, &queries)], &mut och)?;
    let (mut ch, opening_nonces) = och.finish()?;
    let opening_ms = ms(t);
    let [terminal] = terminal.as_slice() else {
        return Err("sparse FRI witness terminal count".into());
    };
    let t = Instant::now();
    let witness_pcs = setup.witness.open(&commitment, terminal, cache)?;
    ch.observe_label(pcs::WITNESS_PROOF_LABEL);
    ch.observe_bytes(&witness_pcs);
    let aux_open = lookup_times[2];
    let witness_open = ms(t);
    let stats = json!({
        "commit_ms":commit_ms, "reduction_f128_ms":reduction_ms,
        "matrix_read_commit_ms":lookup_times[0], "matrix_lookup_ms":lookup_times[1],
        "matrix_pcs_open_ms":aux_open, "witness_pcs_open_ms":witness_open,
        "packed_opening_ms":opening_ms,"pcs_open_ms":opening_ms+witness_open+aux_open,
        "source_claims":queries.len(),"witness_claims":queries.len(),"pcs_claims":5,
        "inner_openings":5,"pcs_complete":true,"prover_ms":ms(begin)
    });
    Ok((
        Proof {
            commitment,
            image,
            matrices: proofs
                .try_into()
                .map_err(|_| "expected two matrix proofs")?,
            nonces,
            pairing_nonce,
            opening,
            opening_nonces,
            witness_pcs,
        },
        stats,
        ch,
    ))
}

pub fn verify(
    kind: HashKind,
    view: &TreeVerifier<'_>,
    io: &PublicIo,
    vk: &VerificationKey,
    proof: &Proof,
) -> Result<FsChallenger, String> {
    let mut ch =
        GrindingChallenger::verifier(bind(kind, view, vk, &proof.commitment)?, &proof.nonces);
    let (matrix_claims, mut claims) = column_sparse::verify(view, &proof.image, &mut ch)?;
    for ((key, q), p) in vk.matrices.iter().zip(&matrix_claims).zip(&proof.matrices) {
        verify_matrix(key, q, p, &mut ch)?;
    }
    let public = public_claims(view, io, &mut ch);
    let (mut ch, _) = ch.finish()?;
    let mut queries = paired::reduce_verify(
        &public,
        proof.pairing_nonce,
        OpeningGrinding::per_challenge_128(),
        &mut ch,
    )
    .map_err(|e| format!("sparse FRI public I/O: {e:?}"))?;
    queries.append(&mut claims);
    let mut och = GrindingChallenger::verifier(ch, &proof.opening_nonces);
    let terminal = mikros::pcs::pack::packed_opening::verify(
        &[vk.witness.words().ilog2() as usize],
        &[queries.as_slice()],
        &proof.opening,
        &mut och,
    )?;
    let (mut ch, _) = och.finish()?;
    let [terminal] = terminal.as_slice() else {
        return Err("sparse FRI witness terminal count".into());
    };
    pcs::verify(&vk.witness, &proof.commitment, terminal, &proof.witness_pcs)?;
    ch.observe_label(pcs::WITNESS_PROOF_LABEL);
    ch.observe_bytes(&proof.witness_pcs);
    Ok(ch)
}

pub fn tamper(
    kind: HashKind,
    view: &TreeVerifier<'_>,
    io: &PublicIo,
    vk: &VerificationKey,
    proof: &Proof,
) -> Result<Vec<String>, String> {
    let mut cases = Vec::new();
    let mut reject = |name: String, changed: Proof| {
        if verify(kind, view, io, vk, &changed).is_ok() {
            return Err(format!("accepted tampered sparse FRI proof: {name}"));
        }
        cases.push(name);
        Ok(())
    };
    for (i, matrix) in ["a", "b"].into_iter().enumerate() {
        let mut changed = proof.clone();
        changed.matrices[i].lookup.matrix.terminal[0] += F128::ONE;
        reject(format!("{matrix}_matrix_terminal"), changed)?;
        let mut changed = proof.clone();
        changed.matrices[i].lookup.row.evaluations[0] += F128::ONE;
        reject(format!("{matrix}_row_memory"), changed)?;
        let mut changed = proof.clone();
        changed.matrices[i].lookup.col.evaluations[0] += F128::ONE;
        reject(format!("{matrix}_column_memory"), changed)?;
        let mut changed = proof.clone();
        changed.matrices[i].read_root = proof.commitment.clone();
        reject(format!("{matrix}_read_commitment"), changed)?;
        let mut changed = proof.clone();
        changed.matrices[i].statics.fri.pop();
        reject(format!("{matrix}_static_opening"), changed)?;
        let mut changed = proof.clone();
        changed.matrices[i].reads.fri.pop();
        reject(format!("{matrix}_read_opening"), changed)?;
    }
    let mut changed = proof.clone();
    changed.witness_pcs.pop();
    reject("witness_opening".into(), changed)?;
    Ok(cases)
}
