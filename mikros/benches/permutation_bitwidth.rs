//! Untagged multiset equality over both full input oracles.
use flock_core::challenger::{Challenger, FsChallenger};
use flock_core::zerocheck::univariate_skip::build_eq;
use flock_field::{F128, test_rng::Rng};
use mikros_permutation::{
    bits::PackedBits,
    claims::{LinearQuery, Source},
    field::{SmallField, raw},
    packed,
    permutation::{self, CommittedStatement, PreparedPermutation},
};
use serde_json::json;
use std::{
    env,
    io::{self, Write},
    time::Instant,
};

const WIDTHS: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];

struct Options {
    logs: Vec<usize>,
    widths: Vec<usize>,
    threads: usize,
    reps: usize,
    warmups: usize,
    seed: u64,
}

fn number<T: std::str::FromStr>(flag: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid {flag}: {value}"))
}

fn options() -> Result<Option<Options>, String> {
    let mut options = Options {
        logs: vec![20],
        widths: WIDTHS.to_vec(),
        threads: 1,
        reps: 10,
        warmups: 2,
        seed: 97,
    };
    let mut args = env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--bench" => continue,
            "-h" | "--help" => {
                println!(
                    "permutation_bitwidth [--log-n 20] [--bits 1,2,4,8,16,32,64,128] \\
                         [--threads 1] [--reps 10] [--warmups 2] [--seed 97]"
                );
                return Ok(None);
            }
            _ => {}
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--log-n" | "--bits" => {
                let list = value
                    .split(',')
                    .map(|entry| number(&flag, entry))
                    .collect::<Result<_, _>>()?;
                if flag == "--log-n" {
                    options.logs = list;
                } else {
                    options.widths = list;
                }
            }
            "--threads" => options.threads = number(&flag, &value)?,
            "--reps" => options.reps = number(&flag, &value)?,
            "--warmups" => options.warmups = number(&flag, &value)?,
            "--seed" => options.seed = number(&flag, &value)?,
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if options.logs.iter().any(|log| !(14..=30).contains(log)) {
        return Err("log-n must be between 14 and 30".into());
    }
    if options.widths.iter().any(|bits| !WIDTHS.contains(bits)) {
        return Err("bits must be chosen from 1,2,4,8,16,32,64,128".into());
    }
    if options.threads == 0
        || options.reps == 0
        || options.warmups.checked_add(options.reps).is_none()
    {
        return Err("require positive reps and threads and a valid total sample count".into());
    }
    Ok(Some(options))
}

enum Inputs {
    Packed(PreparedPermutation),
    Full([Vec<F128>; 2]),
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1e3
}

fn authenticate(values: &[u128], field: &SmallField, row_point: &[F128], columns: &[F128]) -> F128 {
    let row_weights = build_eq(row_point);
    assert_eq!(row_weights.len() * columns.len(), values.len());
    values.chunks_exact(columns.len()).zip(row_weights).fold(
        F128::ZERO,
        |sum, (values, row_weight)| {
            let mut row = F128::ZERO;
            for (&value, &column) in values.iter().zip(columns) {
                row += field.embed(value) * column;
            }
            sum + row * row_weight
        },
    )
}

fn flags() -> Vec<&'static str> {
    [
        ("avx512f", cfg!(target_feature = "avx512f")),
        ("avx512bw", cfg!(target_feature = "avx512bw")),
        ("avx512vbmi", cfg!(target_feature = "avx512vbmi")),
        ("gfni", cfg!(target_feature = "gfni")),
        ("vpclmulqdq", cfg!(target_feature = "vpclmulqdq")),
    ]
    .into_iter()
    .filter_map(|(feature, enabled)| enabled.then_some(feature))
    .collect()
}

fn measure(
    bits: usize,
    n: usize,
    reps: usize,
    warmups: usize,
    seed: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let field = SmallField::for_width(bits)?;
    let shape = CommittedStatement::new(n, bits)?;
    let kappa = 128 / bits;
    let engine = if bits == 128 {
        "dense_f128"
    } else {
        "bounded_packed"
    };
    let mut order_rng = Rng::new(seed ^ 0xe871_9739_b055_8619);
    let mut order_digest = blake3::Hasher::new();
    let order = order_rng.permutation(n);
    for &value in &order {
        order_digest.update(&(value as u64).to_le_bytes());
    }
    println!(
        "{}",
        json!({
            "record":"metadata", "component":"permutation", "n":n, "value_bits":bits,
            "kappa":kappa, "engine":engine, "seed":seed, "reps":reps, "warmups":warmups,
            "threads":rayon::current_num_threads(), "target_features":flags(),
            "fixture":"untagged equal multisets with a fixed Fisher-Yates shuffle", "sides":2,
            "shuffle_blake3":order_digest.finalize().to_hex().as_str(),
            "scope":"PI-OP prover starts with materialized source oracles and builds both product trees; verifier measures replay only",
        })
    );
    for run in 0..warmups + reps {
        let warmup = run < warmups;
        let sample = if warmup { run } else { run - warmups };
        let mut rng = Rng::new(seed ^ (run as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let left: Vec<_> = (0..n).map(|_| raw(rng.f128()) & field.mask()).collect();
        let right: Vec<_> = order.iter().map(|&i| left[i]).collect();
        let originals = [left, right];
        assert_ne!(originals[0], originals[1]);
        let mut hash = blake3::Hasher::new();
        for source in &originals {
            for &value in source {
                hash.update(&value.to_le_bytes());
            }
        }
        let digest = hash.finalize();
        let input = if bits == 128 {
            Inputs::Full(
                originals
                    .each_ref()
                    .map(|side| side.iter().map(|&v| field.embed(v)).collect()),
            )
        } else {
            Inputs::Packed(permutation::prepare(
                PackedBits::from_fn_parallel(n, bits, |i| originals[0][i])?,
                PackedBits::from_fn_parallel(n, bits, |i| originals[1][i])?,
            )?)
        };
        mikros_permutation::tree_pool::clear_all();
        flock_core::scratch::clear();
        let mut prover = FsChallenger::new(b"mikros-untagged-permutation-n20-v1");
        prover.observe_bytes(digest.as_bytes());
        let mut verifier = prover.clone();
        let input_rss_kib = process_status_kib("VmRSS:");
        let (prover_ms, verifier_ms, proof, prover_peak_rss_kib) = match input {
            Inputs::Packed(source) => {
                assert_eq!(source.statement(), &shape);
                let start = Instant::now();
                let coefficients = packed::prepare_bounded(&source)?;
                let (proof, claims, _) = packed::prove_bounded_compact(coefficients, &mut prover)?;
                let prover_ms = elapsed_ms(start);
                let prover_peak_rss_kib = process_status_kib("VmHWM:");
                let start = Instant::now();
                let replay = packed::verify(&shape, &proof, &mut verifier)?;
                let verifier_ms = elapsed_ms(start);
                assert_eq!(claims, replay);
                assert_eq!(proof.roots[0], proof.roots[1]);
                for (claim, original) in replay.iter().zip(&originals) {
                    assert_eq!(claim.column_weights.len(), kappa);
                    assert_eq!(
                        claim.value,
                        authenticate(original, field, &claim.row_point, &claim.column_weights)
                    );
                }
                (
                    prover_ms,
                    verifier_ms,
                    bincode::serialize(&proof)?,
                    prover_peak_rss_kib,
                )
            }
            Inputs::Full([left, right]) => {
                let start = Instant::now();
                let (proof, claims, _, _) = permutation::prove_committed_dense_lockstep(
                    &shape,
                    [&left, &right],
                    &mut prover,
                )?;
                let prover_ms = elapsed_ms(start);
                let prover_peak_rss_kib = process_status_kib("VmHWM:");
                let start = Instant::now();
                let replay = permutation::verify_committed_lockstep(&shape, &proof, &mut verifier)?;
                let verifier_ms = elapsed_ms(start);
                assert_eq!(claims, replay);
                assert_eq!(proof.roots[0], proof.roots[1]);
                for ((claim, original), source) in replay
                    .evaluations
                    .iter()
                    .zip(&originals)
                    .zip([Source::Left, Source::Right])
                {
                    assert_eq!(claim.source, source);
                    let LinearQuery::Rows {
                        point,
                        basis,
                        row_offset,
                    } = &claim.query
                    else {
                        panic!("expected a row query");
                    };
                    assert_eq!(basis.as_slice(), field.basis());
                    assert_eq!(*row_offset, 0);
                    assert_eq!(
                        claim.value,
                        authenticate(original, field, point, &[F128::ONE])
                    );
                }
                (
                    prover_ms,
                    verifier_ms,
                    bincode::serialize(&proof)?,
                    prover_peak_rss_kib,
                )
            }
        };
        assert_eq!(prover.sample_f128(), verifier.sample_f128());
        println!(
            "{}",
            json!({
                "record":"sample", "component":"permutation", "n":n, "value_bits":bits, "kappa":kappa,
                "sample":sample, "warmup":warmup, "prover_ms":prover_ms, "verifier_ms":verifier_ms,
                "proof_bytes":proof.len(), "proof_blake3":blake3::hash(&proof).to_hex().as_str(),
                "inputs_blake3":digest.to_hex().as_str(), "verified":true, "transcript_match":true,
                "source_claims_checked":2, "input_rss_kib":input_rss_kib, "prover_peak_rss_kib":prover_peak_rss_kib, "process_peak_rss_kib":process_status_kib("VmHWM:"),
            })
        );
        io::stdout().flush()?;
        eprintln!(
            "permutation b={bits} sample {sample} warmup={warmup}: {prover_ms:.3} ms, verify {verifier_ms:.3} ms, {} B",
            proof.len()
        );
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(options) = options()? else {
        return Ok(());
    };
    rayon::ThreadPoolBuilder::new()
        .num_threads(options.threads)
        .stack_size(8 << 20)
        .build_global()?;
    assert!(flock_parallel::init_all_core_pool(options.threads));
    for log_n in options.logs {
        for &bits in &options.widths {
            measure(
                bits,
                1 << log_n,
                options.reps,
                options.warmups,
                options.seed,
            )?;
        }
    }
    Ok(())
}

fn process_status_kib(label: &str) -> Option<u64> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("MIKROS_COMPONENT_RSS").is_some()) {
        return None;
    }
    std::fs::read_to_string("/proc/self/status")
        .expect("read Linux process status")
        .lines()
        .find_map(|line| {
            line.strip_prefix(label)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}
