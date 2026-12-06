//! One complete native Fast-Ligerito PCS proof for a born-packed binary table.
//!
//! `FLOCK_PCS_M=37 RAYON_NUM_THREADS=64 cargo bench -p flock-prover --bench pcs_full`
//! commits 2^37 bits as 2^30 F128 words. Input generation is outside timing;
//! query-dependent claim preparation is included in the complete Open time.

use std::{
    env,
    io::{self, Write},
    time::Instant,
};

use flock_core::{
    all_core_pool,
    challenger::{Challenger, FsChallenger},
    field::F128,
    merkle::HashKind,
    pcs::{
        BatchOpeningProofLigerito, Commitment, LOG_PACKING, PcsParams, commit,
        ligerito::{LigeritoProfile, embedded_initial_k, embedded_security_config},
        open_batch_mixed_ligerito_with_precomputed_s_hat_v_and_grinding,
        ring_switch::{
            build_claim_weights_from_skip, build_eq_split, claim_check, fold_1b_rows_split,
            split_n_lo,
        },
        verify_opening_batch_ligerito_mixed_with_grinding,
    },
    test_rng::Rng,
    zerocheck::{PaddingSpec, univariate_skip::build_eq},
};
use serde_json::json;

fn progress(message: &str) {
    println!("[FLOCK PCS] {message}");
    io::stdout().flush().expect("flush progress");
}

fn start(commitment: &Commitment) -> (FsChallenger, Vec<F128>) {
    let mut ch = FsChallenger::new(b"flock-pcs-full-bench-v1");
    ch.observe_bytes(&bincode::serialize(commitment).expect("serialize commitment"));
    let point = ch.sample_f128_vec(commitment.params.m);
    (ch, point)
}

/// Independent small-case oracle: expand bits and bind one coordinate at a time.
fn naive_bit_mle(words: &[F128], point: &[F128]) -> F128 {
    let mut values: Vec<_> = (0..1usize << point.len())
        .map(|i| {
            let word = words[i / 128];
            let bit = i % 128;
            let set = if bit < 64 {
                (word.lo >> bit) & 1
            } else {
                (word.hi >> (bit - 64)) & 1
            };
            if set == 0 { F128::ZERO } else { F128::ONE }
        })
        .collect();
    let mut len = values.len();
    for &r in point {
        for j in 0..len / 2 {
            let a = values[2 * j];
            let b = values[2 * j + 1];
            values[j] = a + r * (a + b);
        }
        len /= 2;
    }
    assert_eq!(len, 1);
    values[0]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let m: usize = env::var("FLOCK_PCS_M")
        .unwrap_or_else(|_| "30".into())
        .parse()?;
    if !(22..=39).contains(&m) {
        return Err("FLOCK_PCS_M must be in 22..=39 (embedded Fast configurations)".into());
    }
    let threads: usize = env::var("RAYON_NUM_THREADS")
        .map(|s| s.parse())
        .unwrap_or_else(|_| {
            Ok(std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1))
        })?;
    if threads == 0 {
        return Err("RAYON_NUM_THREADS must be positive".into());
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(8 << 20)
        .build_global()?;
    assert_eq!(all_core_pool().current_num_threads(), threads);

    let profile = LigeritoProfile::Fast;
    let initial_k = embedded_initial_k(m, profile).ok_or("missing Fast configuration")?;
    let params = PcsParams {
        m,
        log_inv_rate: profile.log_inv_rate(),
        log_batch_size: initial_k,
        profile,
        num_lanes: None,
        merkle_hash: HashKind::Blake3,
    };
    let config_text = embedded_security_config(m, profile).ok_or("missing embedded parameters")?;
    let prover_config = params.ligerito_prover_config()?;
    let verifier_config = params.ligerito_verifier_config()?;
    let grinding = params.opening_grinding();
    let n_bits = 1usize << m;
    let n_words = 1usize << (m - LOG_PACKING);
    let padding = PaddingSpec::dense(m);

    println!(
        "FLOCK_PCS_METADATA_JSON,{}",
        json!({
            "schema": 1, "profile": "fast", "merkle_hash": "blake3",
            "log_bits": m, "binary_bits": n_bits, "packed_f128_words": n_words,
            "packed_input_bytes": n_words * 16,
            "codeword_f128_words": params.codeword_len_f128(),
            "codeword_bytes": params.codeword_len_f128() * 16,
            "initial_k": initial_k, "threads": threads,
            "all_core_threads": all_core_pool().current_num_threads(),
            "thread_count_scope": "Rayon workers per pool; native commit also uses hash helper threads",
            "native_hash_helpers": if threads > 1 && flock_core::pcs::commit_leaf_pipeline_shape(&params) { 2 } else { 0 },
            "security_config_toml": config_text,
            "strict_fast_query_work_target_bits": 128,
            "profile_legacy_target_field": profile.security_bits(),
            "opening_ring_switch_grinding_bits": grinding.ring_switch_bits,
            "opening_claim_batch_grinding_bits": 0,
            "prover_samples": 1, "warmups": 0,
            "input": "deterministic SplitMix64 nonzero F128 words, interpreted as 128 binary coefficients per word",
            "opening_statement": "one random multilinear evaluation of the binary table; native ring switch and complete recursive Ligerito",
            "timing": "commit is native commit; open includes query sampling, claim preparation and native opening with reused s_hat; input generation, independent oracle, serialization, parsing and verification excluded",
        })
    );

    progress(&format!(
        "input generation start: 2^{m} bits, {n_words} F128 words"
    ));
    let input_start = Instant::now();
    let mut rng = Rng::new(0xF10C_0000_2026_1120 ^ m as u64);
    let packed: Vec<_> = (0..n_words).map(|_| rng.nonzero()).collect();
    let input_s = input_start.elapsed().as_secs_f64();
    progress(&format!(
        "input generation finished: {input_s:.6} s (outside prover)"
    ));

    progress("Commit sample 1/1 start");
    let commit_start = Instant::now();
    let (commitment, prover_data) = commit(&packed, &params);
    let commit_s = commit_start.elapsed().as_secs_f64();
    progress(&format!("Commit sample 1/1 finished: {commit_s:.6} s"));

    progress("Open sample 1/1: query and claim preparation start");
    let claim_start = Instant::now();
    let (mut prover, point) = start(&commitment);
    let skip_weights = build_eq(&point[..6]);
    let x_outer = &point[6..];
    let columns = build_claim_weights_from_skip(&skip_weights, x_outer[0]);
    let suffix = &x_outer[1..];
    let (eq_lo, eq_hi) = build_eq_split(suffix, split_n_lo(suffix.len()));
    let s_hat = fold_1b_rows_split(&packed, &eq_lo, &eq_hi, &padding);
    let claim = claim_check(&columns, &s_hat);
    drop(eq_lo);
    drop(eq_hi);
    prover.observe_f128(claim);
    let claim_prepare_s = claim_start.elapsed().as_secs_f64();
    progress(&format!(
        "claim preparation finished: {claim_prepare_s:.6} s (included in Open)"
    ));

    // The formal large run never expands the Boolean witness.
    let oracle_start = Instant::now();
    let naive_oracle_checked = m == 22;
    if naive_oracle_checked {
        assert_eq!(
            naive_bit_mle(&packed, &point),
            claim,
            "independent bit-MLE oracle"
        );
        progress("small-case independent bit-MLE oracle passed");
    }
    let oracle_s = oracle_start.elapsed().as_secs_f64();

    progress("Open sample 1/1: native ring switch + Ligerito start");
    let open_start = Instant::now();
    let proof = open_batch_mixed_ligerito_with_precomputed_s_hat_v_and_grinding(
        packed,
        &prover_data,
        &commitment,
        &[x_outer],
        &[Some(&s_hat)],
        &[],
        &padding,
        &prover_config,
        grinding,
        &mut prover,
    );
    let open_core_s = open_start.elapsed().as_secs_f64();
    let open_s = claim_prepare_s + open_core_s;
    let prover_s = commit_s + open_s;
    let prover_after = prover.sample_f128();
    progress(&format!(
        "Open sample 1/1 finished: {open_s:.6} s (native core {open_core_s:.6} s)"
    ));

    let serialize_start = Instant::now();
    let encoded = bincode::serialize(&proof)?;
    let serialize_s = serialize_start.elapsed().as_secs_f64();
    let proof_bytes = encoded.len();
    let proof_hash = blake3::hash(&encoded).to_hex().to_string();
    drop(proof);
    let parse_start = Instant::now();
    let proof: BatchOpeningProofLigerito = bincode::deserialize(&encoded)?;
    let parse_s = parse_start.elapsed().as_secs_f64();
    progress("complete serialized proof verification start");
    let verify_start = Instant::now();
    let (mut verifier, verifier_point) = start(&commitment);
    assert_eq!(point, verifier_point);
    verifier.observe_f128(claim);
    verify_opening_batch_ligerito_mixed_with_grinding(
        &commitment,
        &[claim],
        &[&skip_weights],
        &[x_outer],
        &[],
        &proof,
        &verifier_config,
        grinding,
        &mut verifier,
    )
    .map_err(|e| format!("complete PCS verification failed: {e:?}"))?;
    let verify_s = verify_start.elapsed().as_secs_f64();
    assert_eq!(
        prover_after,
        verifier.sample_f128(),
        "Fiat-Shamir transcript mismatch"
    );

    let wrong_claim = claim + F128::ONE;
    let (mut wrong_verifier, wrong_point) = start(&commitment);
    assert_eq!(point, wrong_point);
    wrong_verifier.observe_f128(wrong_claim);
    let wrong_claim_rejected = verify_opening_batch_ligerito_mixed_with_grinding(
        &commitment,
        &[wrong_claim],
        &[&skip_weights],
        &[x_outer],
        &[],
        &proof,
        &verifier_config,
        grinding,
        &mut wrong_verifier,
    )
    .is_err();
    assert!(
        wrong_claim_rejected,
        "PCS accepted a changed evaluation claim"
    );
    progress(&format!(
        "verified: prover={prover_s:.6} s verifier={:.6} ms proof={proof_bytes} bytes",
        verify_s * 1000.0
    ));

    println!(
        "FLOCK_PCS_METRICS_JSON,{}",
        json!({
            "schema": 1, "profile": "fast", "merkle_hash": "blake3",
            "log_bits": m, "binary_bits": n_bits, "packed_f128_words": n_words,
            "threads": threads, "initial_k": initial_k, "prover_samples": 1,
            "input_generation_s": input_s, "commit_s": commit_s,
            "claim_prepare_s": claim_prepare_s, "open_core_s": open_core_s,
            "open_s": open_s, "prover_s": prover_s, "verifier_s": verify_s,
            "proof_bytes": proof_bytes, "proof_blake3": proof_hash,
            "commitment_bytes": bincode::serialized_size(&commitment)?,
            "serialize_s": serialize_s, "parse_s": parse_s,
            "independent_bit_mle_oracle_checked": naive_oracle_checked,
            "independent_oracle_s": oracle_s,
            "accepted": true, "transcript_match": true,
            "wrong_claim_rejected": wrong_claim_rejected,
            "proof_deserialized_before_verify": true,
            "precomputed_s_hat_reused": true, "claim_prepare_included_in_open": true,
        })
    );
    Ok(())
}
