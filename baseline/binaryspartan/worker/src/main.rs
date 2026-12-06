//! Standalone Construction 1 with Open Magnetar's native ring-switching PCS.

use om_field::K;
use om_pcs::{
    ligerito::{LigeritoParams, make_params},
    pcs::{BitPCS, BitProof, Commitment},
};
use om_spartan::{BitRow, R1CS, RelationField, SparseMatrix, SpartanProof};
use om_sumcheck::PackedBits;
use om_transcript::{Hasher, Transcript};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::Path,
    time::Instant,
};

const HASH: Hasher = Hasher::Sha256;
const PROFILE: &str = "provable-120";
const LOG_INVERSE_RATE: usize = 2;
const UPSTREAM_REV: &str = "febfc0e66f5809e034dd1afac78202bd4882de27";
const TRANSCRIPT_DOMAIN: &[u8] = b"binaryspartan-common-r1cs-v1";
const SPARTAN_LABEL: &[u8] = b"spartan";

#[derive(Deserialize)]
struct Fixture {
    log_gates: usize,
    rho: usize,
    nu: usize,
    instances: Option<usize>,
    public_output: Option<bool>,
    public_hex: Option<Vec<String>>,
    public_bits: Option<usize>,
    workload: Option<String>,
    source_constraints: Option<usize>,
    witness_hex: String,
    matrices: Option<[Vec<[usize; 2]>; 3]>,
    matrix_entries: Option<[usize; 3]>,
    fixture_digest: String,
    matrix_digest: String,
    witness_digest: String,
}

struct Statement {
    relation: R1CS,
    input: Vec<Vec<K>>,
    relation_digest: Vec<u8>,
}

struct WitnessRow<'a>(&'a [u64]);

impl BitRow for WitnessRow<'_> {
    fn bit_len(&self) -> usize {
        self.0.len() * 64
    }

    fn bit(&self, index: usize) -> bool {
        (self.0[index / 64] >> (index % 64)) & 1 != 0
    }

    fn for_each_one<F: FnMut(usize)>(&self, mut f: F) {
        for (index, &word) in self.0.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                f(index * 64 + bits.trailing_zeros() as usize);
                bits &= bits - 1;
            }
        }
    }

    fn packed_words(&self) -> Option<&[u64]> {
        Some(self.0)
    }
}

struct RunProof {
    commitment: Commitment,
    spartan: SpartanProof,
    opening: BitProof,
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000.0
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut encoded = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        write!(encoded, "{byte:02x}").expect("writing to a string cannot fail");
    }
    encoded
}

fn decode_byte(pair: &[u8]) -> Result<u8, String> {
    fn nibble(byte: u8) -> Result<u8, String> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => Err("fixture bit vector is not hexadecimal".into()),
        }
    }
    Ok((nibble(pair[0])? << 4) | nibble(pair[1])?)
}

fn decode_bits(encoded: &str, log_bits: usize) -> Result<PackedBits, String> {
    let num_bits = 1usize << log_bits;
    if encoded.len() != num_bits / 4 {
        return Err("packed witness size does not match nu".into());
    }
    let mut words = Vec::with_capacity(num_bits / 64);
    for word in encoded.as_bytes().chunks_exact(16) {
        let mut le = [0u8; 8];
        for (out, pair) in le.iter_mut().zip(word.chunks_exact(2)) {
            *out = decode_byte(pair)?;
        }
        words.push(u64::from_le_bytes(le));
    }
    Ok(PackedBits::from_words(words, num_bits))
}

fn decode_public_bits(encoded: &str, num_bits: usize) -> Result<Vec<K>, String> {
    if encoded.len() != 2 * num_bits.div_ceil(8) {
        return Err("public bit vector has the wrong length".into());
    }
    let mut out = Vec::with_capacity(num_bits);
    for pair in encoded.as_bytes().chunks_exact(2) {
        let byte = decode_byte(pair)?;
        let used = (num_bits - out.len()).min(8);
        if used < 8 && byte >> used != 0 {
            return Err("public bit vector padding must be zero".into());
        }
        out.extend((0..used).map(|bit| K::from_bit((byte >> bit) & 1 != 0)));
    }
    Ok(out)
}

fn sparse_matrix(rho: usize, nu: usize, entries: Vec<[usize; 2]>) -> Result<SparseMatrix, String> {
    let num_entries = entries.len();
    let num_rows = 1usize << rho;
    let num_cols = 1usize << nu;
    if entries
        .iter()
        .any(|&[row, col]| row >= num_rows || col >= num_cols)
    {
        return Err("public matrix entry out of bounds".into());
    }
    let matrix = SparseMatrix::new(
        rho,
        nu,
        entries.into_iter().map(|[row, col]| ((row, col), K::ONE)),
    );
    if matrix.entries().len() != num_entries {
        return Err("public matrix contains duplicate entries".into());
    }
    Ok(matrix)
}

fn read_binary_matrices(
    path: &Path,
    rho: usize,
    nu: usize,
    counts: [usize; 3],
) -> Result<[SparseMatrix; 3], String> {
    let file = File::open(path).map_err(|e| format!("open matrix stream: {e}"))?;
    let expected_len = counts
        .into_iter()
        .try_fold(0u64, |sum, count| sum.checked_add(count as u64))
        .and_then(|count| count.checked_mul(8))
        .ok_or("matrix stream dimensions overflow")?;
    if file.metadata().map_err(|e| e.to_string())?.len() != expected_len {
        return Err("matrix stream length mismatch".into());
    }
    let mut input = BufReader::with_capacity(1 << 20, file);
    let mut read_matrix = |count| {
        let mut entries = Vec::with_capacity(count);
        let mut pair = [0; 8];
        for _ in 0..count {
            input.read_exact(&mut pair).map_err(|e| e.to_string())?;
            let row = u32::from_le_bytes(pair[..4].try_into().unwrap()) as usize;
            let col = u32::from_le_bytes(pair[4..].try_into().unwrap()) as usize;
            entries.push((row, col, K::ONE));
        }
        SparseMatrix::from_sorted_binary_entries(rho, nu, entries).map_err(str::to_owned)
    };
    Ok([
        read_matrix(counts[0])?,
        read_matrix(counts[1])?,
        read_matrix(counts[2])?,
    ])
}

fn relation_digest(relation: &R1CS) -> Vec<u8> {
    // The pinned API does not expose a streaming SHA-256 state. Hash fixed
    // chunks of canonical public unit entries to keep setup memory bounded.
    const CHUNK_BYTES: usize = 64 * 1024;
    let rho = (relation.rho as u64).to_le_bytes();
    let nu = (relation.nu as u64).to_le_bytes();
    let mut digest = HASH.digest_slices(&[b"binaryspartan-binary-matrices-v1", &rho, &nu]);
    let mut chunk = Vec::with_capacity(CHUNK_BYTES);
    for matrix in relation.mats() {
        let entries = matrix.entries();
        digest = HASH.digest_slices(&[&digest, &(entries.len() as u64).to_le_bytes()]);
        for &(row, col, _) in entries {
            chunk.extend_from_slice(&(row as u64).to_le_bytes());
            chunk.extend_from_slice(&(col as u64).to_le_bytes());
            if chunk.len() == CHUNK_BYTES {
                digest = HASH.digest_slices(&[&digest, &chunk]);
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            digest = HASH.digest_slices(&[&digest, &chunk]);
            chunk.clear();
        }
    }
    digest
}

fn transcript(statement: &Statement) -> Transcript {
    let mut transcript = Transcript::new(TRANSCRIPT_DOMAIN, HASH);
    transcript.absorb_bytes(b"relation", &statement.relation_digest);
    if statement.input.len() == 1 {
        transcript.absorb_ks(b"public-output", &statement.input[0]);
    } else {
        transcript.absorb_bytes(b"instances", &(statement.input.len() as u64).to_le_bytes());
        for row in &statement.input {
            transcript.absorb_ks(b"public-input", row);
        }
    }
    transcript
}

fn one_claim(claims: Vec<om_spartan::Claim>) -> Result<om_spartan::Claim, String> {
    let [claim]: [om_spartan::Claim; 1] = claims
        .try_into()
        .map_err(|_| "Construction 1 should make exactly one PCS claim")?;
    if claim.comp_id != -1 {
        return Err("Construction 1 should open the entire witness".into());
    }
    Ok(claim)
}

fn prove(
    statement: &Statement,
    witness: &PackedBits,
    pcs: &BitPCS,
) -> Result<(RunProof, Value), String> {
    let words_per_row = (1usize << (statement.relation.nu - 1)) / 64;
    let rows: Vec<_> = witness
        .words()
        .chunks_exact(words_per_row)
        .map(WitnessRow)
        .collect();
    if rows.len() != statement.input.len() || rows.len() * words_per_row != witness.words().len() {
        return Err("packed witness and public input row counts disagree".into());
    }
    let begin = Instant::now();
    let mut transcript = transcript(statement);
    let start = Instant::now();
    let (commitment, state) = pcs.commit_packed(witness, &mut transcript);
    let commit_ms = elapsed_ms(start);

    let start = Instant::now();
    let (spartan, claims) = om_spartan::prove(
        std::slice::from_ref(&statement.relation),
        &rows,
        &statement.input,
        &mut transcript,
        SPARTAN_LABEL,
        None,
        None,
        None,
        false,
    );
    let claim = one_claim(claims)?;
    let piop_ms = elapsed_ms(start);

    let start = Instant::now();
    let (value, opening) = pcs.open_packed(state, witness, &claim.point, &mut transcript);
    if value != claim.value {
        return Err("Construction 1 and PCS opening values disagree".into());
    }
    let open_ms = elapsed_ms(start);
    let prover_ms = elapsed_ms(begin);
    Ok((
        RunProof {
            commitment,
            spartan,
            opening,
        },
        json!({ "prover_ms": prover_ms, "commit_ms": commit_ms, "piop_ms": piop_ms, "open_ms": open_ms }),
    ))
}

fn verify(statement: &Statement, pcs: &BitPCS, proof: &RunProof) -> Result<Value, String> {
    let begin = Instant::now();
    let mut transcript = transcript(statement);
    pcs.absorb_commitment(&proof.commitment, &mut transcript);

    let start = Instant::now();
    let claims = om_spartan::verify(
        std::slice::from_ref(&statement.relation),
        statement.input.len().ilog2() as usize,
        &statement.input,
        &proof.spartan,
        &mut transcript,
        SPARTAN_LABEL,
        None,
        None,
        None,
    )
    .map_err(|err| format!("Construction 1 verification: {err}"))?;
    let claim = one_claim(claims)?;
    let piop_ms = elapsed_ms(start);

    let start = Instant::now();
    pcs.verify(
        &proof.commitment,
        &claim.point,
        claim.value,
        &proof.opening,
        &mut transcript,
    )
    .map_err(|err| format!("BitPCS verification: {err}"))?;
    Ok(json!({"piop_ms": piop_ms, "pcs_ms": elapsed_ms(start), "verify_ms": elapsed_ms(begin)}))
}

fn encode(proof: &RunProof) -> Vec<u8> {
    fn fields(output: &mut Vec<u8>, values: &[K]) {
        for value in values {
            output.extend_from_slice(&value.to_bytes());
        }
    }
    fn length(output: &mut Vec<u8>, size: usize) {
        output.extend_from_slice(
            &u32::try_from(size)
                .expect("opening length fits u32")
                .to_le_bytes(),
        );
    }

    // Construction 1 only. The statement and PCS parameters already fix the
    // message shapes. Component fields use the upstream wire layout, including
    // om-format's u32 lengths for Ligerito columns and authentication paths.
    let mut output = proof.commitment.root.clone();
    for relation in &proof.spartan.outer_msgs {
        for round in relation {
            fields(&mut output, round);
        }
    }
    for terminal in &proof.spartan.outer_finals {
        fields(&mut output, terminal);
    }
    for round in &proof.spartan.inner.round_msgs {
        fields(&mut output, round);
    }
    fields(&mut output, &[proof.spartan.v_w]);

    let (ring_switch, ligerito) = &proof.opening;
    fields(&mut output, &ring_switch.s);
    for round in &ring_switch.sumcheck.round_msgs {
        fields(&mut output, round);
    }
    for root in &ligerito.roots {
        output.extend_from_slice(root);
    }
    for sumcheck in &ligerito.sumchecks {
        for round in &sumcheck.round_msgs {
            fields(&mut output, round);
        }
    }
    for opening in &ligerito.openings {
        length(&mut output, opening.columns.len());
        for column in &opening.columns {
            fields(&mut output, column);
        }
        length(&mut output, opening.auth.len());
        for digest in &opening.auth {
            output.extend_from_slice(digest);
        }
    }
    fields(&mut output, &ligerito.final_poly);
    output
}

fn peak_rss_kib() -> Option<u64> {
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| {
            line.strip_prefix("VmHWM:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

fn emit(output: &mut impl Write, record: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *output, record).map_err(|err| err.to_string())?;
    output
        .write_all(b"\n")
        .and_then(|()| output.flush())
        .map_err(|err| err.to_string())
}

fn params(log_witness_bits: usize) -> LigeritoParams {
    make_params(log_witness_bits - 7, PROFILE, LOG_INVERSE_RATE)
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [path, threads, repetitions, warmups] = args.as_slice() else {
        return Err("usage: binaryspartan-worker FIXTURE THREADS REPETITIONS WARMUPS".into());
    };
    let parse = |name: &str, value: &str| {
        value
            .parse::<usize>()
            .map_err(|_| format!("invalid {name}: {value}"))
    };
    let threads = parse("threads", threads)?;
    let repetitions = parse("repetitions", repetitions)?;
    let warmups = parse("warmups", warmups)?;
    if threads == 0 || repetitions == 0 {
        return Err("threads and repetitions must be positive".into());
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(8 << 20)
        .build_global()
        .map_err(|err| err.to_string())?;

    eprintln!("[BinarySpartan] loading common circuit and packed witness");
    let start = Instant::now();
    let Fixture {
        log_gates,
        rho,
        nu,
        instances,
        public_output,
        public_hex,
        public_bits,
        workload,
        source_constraints,
        witness_hex,
        matrices,
        matrix_entries,
        fixture_digest,
        matrix_digest,
        witness_digest,
    } = serde_json::from_reader(BufReader::new(
        File::open(path).map_err(|err| format!("open fixture: {err}"))?,
    ))
    .map_err(|err| format!("decode fixture: {err}"))?;
    let instances = instances.unwrap_or(1);
    if !(7..usize::BITS as usize).contains(&nu)
        || rho >= usize::BITS as usize
        || log_gates > rho
        || !instances.is_power_of_two()
    {
        return Err("invalid fixture dimensions or instance count".into());
    }
    let log_witness_bits = nu - 1 + instances.ilog2() as usize;
    if !(14..usize::BITS as usize).contains(&log_witness_bits) {
        return Err("invalid packed witness size for native BitPCS".into());
    }
    let rows = 1usize << rho;
    let gates_per_instance = source_constraints.unwrap_or(1usize << log_gates);
    if gates_per_instance == 0 || gates_per_instance > rows {
        return Err("invalid number of source constraints per instance".into());
    }
    let total_gates = gates_per_instance
        .checked_mul(instances)
        .ok_or("total circuit size overflows usize")?;
    let input = match (public_output, public_hex, public_bits) {
        (Some(output), None, None) if instances == 1 => vec![vec![K::from_bit(output)]],
        (None, Some(rows), Some(bits)) if rows.len() == instances && bits < 1usize << (nu - 1) => {
            rows.iter()
                .map(|row| decode_public_bits(row, bits))
                .collect::<Result<_, _>>()?
        }
        _ => return Err("expected one public bit or one packed public row per instance".into()),
    };
    let public_bits_per_instance = input[0].len();
    let witness = decode_bits(&witness_hex, log_witness_bits)?;
    drop(witness_hex);
    let [a, b, c] = match (matrices, matrix_entries) {
        (Some([a, b, c]), None) => [
            sparse_matrix(rho, nu, a)?,
            sparse_matrix(rho, nu, b)?,
            sparse_matrix(rho, nu, c)?,
        ],
        (None, Some(counts)) => {
            read_binary_matrices(&Path::new(path).with_extension("r1cs"), rho, nu, counts)?
        }
        _ => return Err("expected either inline matrices or a matrix stream".into()),
    };
    let relation = R1CS::new(RelationField::B, rho, nu, a, b, c);
    let statement = Statement {
        relation_digest: relation_digest(&relation),
        input,
        relation,
    };
    let pcs = BitPCS::with_hasher(params(log_witness_bits), HASH);
    let offline_ms = elapsed_ms(start);
    let mut output = io::stdout().lock();
    emit(
        &mut output,
        &json!({
            "record": "config", "type": "config", "system": "binaryspartan", "upstream_revision": UPSTREAM_REV,
            "protocol": "open-magnetar Construction 1 with native ring switching and Ligerito",
            "proof_encoding": "standalone Construction 1 fields in upstream encoding",
            "pcs_profile": PROFILE, "hash": HASH.profile(), "code_rate": "1/4",
            "pcs_variables": pcs.pcs.p.n, "pcs_folds": pcs.pcs.p.ks, "pcs_queries": pcs.pcs.p.ts,
            "pcs_gap_repetitions": pcs.pcs.p.gs, "grinding": false,
            "log_gates": log_gates, "gates_per_instance": gates_per_instance,
            "witness_bits": witness.len(), "r1cs_rows": rows, "r1cs_columns": 1usize << nu,
            "public_bits_per_instance": public_bits_per_instance, "workload": workload,
            "matrix_nonzeros": statement.relation.mats().map(|m| m.entries().len()),
            "bulk_backend": om_field::bulk::backend(), "optimized_build": cfg!(feature = "simd"),
            "threads": rayon::current_num_threads(), "repetitions": repetitions, "warmups": warmups,
            "instances": instances, "total_gates": total_gates,
            "target_features": {
                "pclmulqdq": cfg!(target_feature = "pclmulqdq"), "avx2": cfg!(target_feature = "avx2"),
                "gfni": cfg!(target_feature = "gfni"), "avx512f": cfg!(target_feature = "avx512f"),
                "avx512bw": cfg!(target_feature = "avx512bw"), "vpclmulqdq": cfg!(target_feature = "vpclmulqdq"),
            },
            "fixture_digest": fixture_digest, "matrix_digest": matrix_digest,
            "witness_digest": witness_digest, "public_output": public_output, "offline_ms": offline_ms,
            "public_relation_sha256": hex(&statement.relation_digest),
        }),
    )?;

    for (kind, count) in [("warmup", warmups), ("sample", repetitions)] {
        for index in 1..=count {
            eprintln!(
                "[BinarySpartan] {kind} {index}/{count} start ({instances} instance(s) × {gates_per_instance} gates)"
            );
            let (proof, mut times) = prove(&statement, &witness, &pcs)?;
            let peak = peak_rss_kib();
            let verifier_times = verify(&statement, &pcs, &proof)?;
            let start = Instant::now();
            let encoded = encode(&proof);
            times["serialization_ms"] = json!(elapsed_ms(start));
            let proof_sha256 = hex(&HASH.digest(&encoded));
            eprintln!(
                "[BinarySpartan] {kind} {index}/{count} finished: prover={} ms verifier={} ms proof={} bytes",
                times["prover_ms"],
                verifier_times["verify_ms"],
                encoded.len(),
            );
            emit(
                &mut output,
                &json!({
                    "record": kind, "type": "sample", "system": "binaryspartan", "run": index,
                    "repetition": index - 1, "warmup": kind == "warmup",
                    "log_gates": log_gates, "gates_per_instance": gates_per_instance,
                    "instances": instances, "total_gates": total_gates, "workload": workload,
                    "threads": rayon::current_num_threads(), "verified": true,
                    "times": times, "verifier_times": verifier_times, "verify_ms": verifier_times["verify_ms"],
                    "proof_bytes": encoded.len(),
                    "proof_sha256": proof_sha256, "witness_commitment_hex": hex(&proof.commitment.root),
                    "peak_rss_kib": peak, "fixture_digest": fixture_digest,
                    "matrix_digest": matrix_digest, "witness_digest": witness_digest,
                }),
            )?;
        }
    }
    Ok(())
}

fn main() -> Result<(), String> {
    run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_byte_order_is_lsb_first() {
        let mut bits = "0102000000000080".to_string();
        bits.push_str(&"00".repeat((1 << 11) - 8));
        let bits = decode_bits(&bits, 14).unwrap();
        assert_eq!(bits.iter_ones().collect::<Vec<_>>(), vec![0, 9, 63]);
        let public = decode_public_bits("0102", 10).unwrap();
        assert!(public[0].is_one() && public[9].is_one());
        assert!(public[1..9].iter().all(|value| value.is_zero()));
        assert!(decode_public_bits("0180", 10).is_err());
    }

    #[test]
    fn construction_one_proves_and_rejects_tampering() {
        let nu = 15;
        let rho = 1;
        let constant = 1 << (nu - 1);
        let a = sparse_matrix(rho, nu, vec![[0, 0], [0, 1]]).unwrap();
        let b = sparse_matrix(rho, nu, vec![[0, constant]]).unwrap();
        let c = sparse_matrix(rho, nu, vec![[0, constant + 1]]).unwrap();
        let relation = R1CS::new(RelationField::B, rho, nu, a, b, c);
        let mut statement = Statement {
            relation_digest: relation_digest(&relation),
            input: vec![vec![K::ONE]],
            relation,
        };
        let mut words = vec![0; (1 << (nu - 1)) / 64];
        words[0] = 1;
        let witness = PackedBits::from_words(words, 1 << (nu - 1));
        let pcs = BitPCS::with_hasher(params(nu - 1), HASH);
        let (mut proof, _) = prove(&statement, &witness, &pcs).unwrap();
        verify(&statement, &pcs, &proof).unwrap();
        assert!(!encode(&proof).is_empty());

        statement.input[0][0] = K::ZERO;
        assert!(verify(&statement, &pcs, &proof).is_err());
        statement.input[0][0] = K::ONE;
        proof.opening.0.s[0] += K::ONE;
        assert!(verify(&statement, &pcs, &proof).is_err());
    }

    #[test]
    fn construction_one_proves_256_instances_in_witness_row_order() {
        let nu = 7;
        let rho = 1;
        let constant = 1 << (nu - 1);
        let a = sparse_matrix(rho, nu, vec![[0, 5], [0, 63]]).unwrap();
        let b = sparse_matrix(rho, nu, vec![[0, constant]]).unwrap();
        let c = sparse_matrix(rho, nu, vec![[0, constant + 1]]).unwrap();
        let relation = R1CS::new(RelationField::B, rho, nu, a, b, c);
        let mut words = Vec::new();
        let mut input = Vec::new();
        for i in 0..256_u64 {
            let left = i % 3 == 0;
            let right = i % 5 == 0;
            words.push((u64::from(left) << 5) | (u64::from(right) << 63));
            input.push(vec![K::from_bit(left ^ right)]);
        }
        let mut statement = Statement {
            relation_digest: relation_digest(&relation),
            input,
            relation,
        };
        let witness = PackedBits::from_words(words, 256 * 64);
        let pcs = BitPCS::with_hasher(params(14), HASH);
        let (proof, _) = prove(&statement, &witness, &pcs).unwrap();
        verify(&statement, &pcs, &proof).unwrap();

        statement.input[173][0] += K::ONE;
        assert!(verify(&statement, &pcs, &proof).is_err());
    }
}
