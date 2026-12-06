//! Untagged multiset equality over both full input oracles.
#[path = "support/process_memory.rs"]
mod process_memory;
use process_memory::process_status_kib;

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
    measurement: MeasurementOptions,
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
        measurement: MeasurementOptions::default(),
    };
    let mut args = env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--bench" => continue,
            "--compact-fixture" => {
                options.measurement.compact_fixture = true;
                continue;
            }
            "--checkpoints" => {
                options.measurement.checkpoints = true;
                continue;
            }
            "--embed-f128" => {
                options.measurement.embed_f128 = true;
                continue;
            }
            "-h" | "--help" => {
                println!(
                    "permutation_bitwidth [--log-n 20] [--bits 1,2,4,8,16,32,64,128] \\
                         [--threads 1] [--reps 10] [--warmups 2] [--seed 97] \
                         [--compact-fixture] [--checkpoints] [--embed-f128]"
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
    if options.measurement.checkpoints
        && (options.measurement.embed_f128
            || !cfg!(target_arch = "aarch64")
            || options
                .widths
                .iter()
                .any(|bits| !matches!(bits, 1 | 2 | 4 | 8)))
    {
        return Err("coefficient checkpoints require ARM and widths from 1, 2, 4, or 8".into());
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

fn authenticate(
    n: usize,
    value: impl Fn(usize) -> u128,
    field: &SmallField,
    row_point: &[F128],
    columns: &[F128],
) -> F128 {
    let row_weights = build_eq(row_point);
    assert_eq!(row_weights.len() * columns.len(), n);
    row_weights
        .into_iter()
        .enumerate()
        .fold(F128::ZERO, |sum, (index, row_weight)| {
            let mut row = F128::ZERO;
            for (offset, &column) in columns.iter().enumerate() {
                row += field.embed(value(index * columns.len() + offset)) * column;
            }
            sum + row * row_weight
        })
}

// The frozen SplitMix64 fixture consumes two fixed-size steps per F128.
// Jump to the same state as the sequential generator at logical index i.
fn fixture_value(seed: u64, index: usize, mask: u128) -> u128 {
    const TWO_STEPS: u64 = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(2);
    let mut rng = Rng::new(seed.wrapping_add((index as u64).wrapping_mul(TWO_STEPS)));
    raw(rng.f128()) & mask
}

fn compact_order(n: usize, seed: u64) -> Vec<u32> {
    let mut rng = Rng::new(seed);
    let mut order: Vec<_> = (0..u32::try_from(n).expect("fixture indices fit u32")).collect();
    for i in (1..n).rev() {
        order.swap(i, rng.below(i + 1));
    }
    order
}

enum Fixture {
    Legacy(Vec<usize>),
    Compact(Vec<u32>),
}

impl Fixture {
    fn original_index(&self, index: usize) -> usize {
        match self {
            Self::Legacy(order) => order[index],
            Self::Compact(order) => order[index] as usize,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Legacy(order) => order.len(),
            Self::Compact(order) => order.len(),
        }
    }
}

struct SourceCheck {
    originals: Option<[Vec<u128>; 2]>,
    size: usize,
    run_seed: u64,
    order_seed: u64,
}

impl SourceCheck {
    fn authenticate(
        &self,
        side: usize,
        field: &SmallField,
        row_point: &[F128],
        columns: &[F128],
    ) -> F128 {
        if let Some(originals) = &self.originals {
            return authenticate(self.size, |i| originals[side][i], field, row_point, columns);
        }
        // Recreate the original logical sources after the verifier timer.
        // This check uses the fixture RNG, independent of the packed oracle.
        let order = (side == 1).then(|| compact_order(self.size, self.order_seed));
        let mask = field.mask();
        authenticate(
            self.size,
            |i| {
                fixture_value(
                    self.run_seed,
                    order.as_ref().map_or(i, |order| order[i] as usize),
                    mask,
                )
            },
            field,
            row_point,
            columns,
        )
    }
}

fn prepare_fixture(
    fixture: &Fixture,
    field: &SmallField,
    run_seed: u64,
    order_seed: u64,
    proof_bits: usize,
) -> Result<(Inputs, SourceCheck, blake3::Hash), Box<dyn std::error::Error>> {
    let n = fixture.len();
    let bits = field.bits;
    let mask = field.mask();
    let mut hash = blake3::Hasher::new();
    let originals = if let Fixture::Legacy(order) = fixture {
        let mut rng = Rng::new(run_seed);
        let left: Vec<_> = (0..n).map(|_| raw(rng.f128()) & mask).collect();
        let right: Vec<_> = order.iter().map(|&i| left[i]).collect();
        assert_ne!(left, right);
        for source in [&left, &right] {
            for &value in source {
                hash.update(&value.to_le_bytes());
            }
        }
        Some([left, right])
    } else {
        let mut differs = false;
        for i in 0..n {
            hash.update(&fixture_value(run_seed, i, mask).to_le_bytes());
        }
        for i in 0..n {
            let value = fixture_value(run_seed, fixture.original_index(i), mask);
            hash.update(&value.to_le_bytes());
            differs = differs || fixture_value(run_seed, i, mask) != value;
        }
        assert!(differs);
        None
    };
    let value = |side: usize, index: usize| {
        if let Some(originals) = &originals {
            originals[side][index]
        } else {
            let index = if side == 0 {
                index
            } else {
                fixture.original_index(index)
            };
            fixture_value(run_seed, index, mask)
        }
    };
    let input = if proof_bits == 128 {
        Inputs::Full([0, 1].map(|side| (0..n).map(|i| field.embed(value(side, i))).collect()))
    } else {
        Inputs::Packed(permutation::prepare(
            PackedBits::from_fn_parallel(n, bits, |i| value(0, i))?,
            PackedBits::from_fn_parallel(n, bits, |i| value(1, i))?,
        )?)
    };
    Ok((
        input,
        SourceCheck {
            originals,
            size: n,
            run_seed,
            order_seed,
        },
        hash.finalize(),
    ))
}

fn flags() -> Vec<&'static str> {
    [
        ("avx512f", cfg!(target_feature = "avx512f")),
        ("avx512bw", cfg!(target_feature = "avx512bw")),
        ("avx512vbmi", cfg!(target_feature = "avx512vbmi")),
        ("gfni", cfg!(target_feature = "gfni")),
        ("vpclmulqdq", cfg!(target_feature = "vpclmulqdq")),
        ("pclmulqdq", cfg!(target_feature = "pclmulqdq")),
        ("neon", cfg!(target_feature = "neon")),
        ("aes", cfg!(target_feature = "aes")),
    ]
    .into_iter()
    .filter_map(|(feature, enabled)| enabled.then_some(feature))
    .collect()
}

#[derive(Clone, Copy, Default)]
struct MeasurementOptions {
    compact_fixture: bool,
    checkpoints: bool,
    embed_f128: bool,
}

fn measure(
    bits: usize,
    n: usize,
    reps: usize,
    warmups: usize,
    seed: u64,
    options: MeasurementOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let field = SmallField::for_width(bits)?;
    let proof_bits = if options.embed_f128 { 128 } else { bits };
    let proof_field = SmallField::for_width(proof_bits)?;
    let shape = CommittedStatement::new(n, proof_bits)?;
    let kappa = 128 / proof_bits;
    let engine = if proof_bits == 128 {
        "dense_f128"
    } else {
        "bounded_packed"
    };
    let order_seed = seed ^ 0xe871_9739_b055_8619;
    let mut order_digest = blake3::Hasher::new();
    let mut fixture = if options.compact_fixture {
        Some(Fixture::Compact(compact_order(n, order_seed)))
    } else {
        Some(Fixture::Legacy(Rng::new(order_seed).permutation(n)))
    };
    for i in 0..n {
        order_digest.update(&(fixture.as_ref().unwrap().original_index(i) as u64).to_le_bytes());
    }
    println!(
        "{}",
        json!({
            "record":"metadata", "component":"permutation", "n":n, "value_bits":bits, "proof_bits":proof_bits,
            "implementation_source":"complete linked workspace; revision recorded by benchmark driver",
            "fixture_source":"frozen paper permutation_component_n20 with unchanged fixture and timers",
            "architecture":std::env::consts::ARCH,
            "kappa":kappa, "engine":engine, "seed":seed, "reps":reps, "warmups":warmups,
            "threads":rayon::current_num_threads(), "target_features":flags(),
            "fixture":"untagged equal multisets with a fixed Fisher-Yates shuffle", "sides":2,
            "fixture_storage":if options.compact_fixture { "regenerated" } else { "materialized" },
            "coefficient_storage":if options.checkpoints { "checkpoints" }
                else if cfg!(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))
                    && n >= 1 << 15 {
                    match kappa {
                        2 => "leaf-only",
                        4 | 8 if rayon::current_num_threads() == 1 => "without-top",
                        16 if n >= 1 << 17 && rayon::current_num_threads() == 1 => "without-top",
                        32 if n >= 1 << 16 && rayon::current_num_threads() == 1 => "without-top",
                        128 if n >= 1 << 18 && rayon::current_num_threads() == 1 => "without-top",
                        _ => "complete",
                    }
                }
                else { "complete" },
            "shuffle_blake3":order_digest.finalize().to_hex().as_str(),
            "scope":"PI-OP prover starts with materialized source oracles and builds both product trees; verifier measures replay only",
        })
    );
    for run in 0..warmups + reps {
        let warmup = run < warmups;
        let sample = if warmup { run } else { run - warmups };
        let run_seed = seed ^ (run as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let (input, source_check, digest) = prepare_fixture(
            fixture.get_or_insert_with(|| Fixture::Compact(compact_order(n, order_seed))),
            field,
            run_seed,
            order_seed,
            proof_bits,
        )?;
        if options.compact_fixture {
            // Release the fixture shuffle before sampling input RSS or starting
            // the prover. Process peak RSS still includes fixture setup.
            fixture = None;
        }
        mikros_permutation::tree_pool::clear_all();
        flock_core::scratch::clear();
        let mut prover = FsChallenger::new(b"mikros-untagged-permutation-n20-v1");
        prover.observe_bytes(digest.as_bytes());
        let mut verifier = prover.clone();
        let input_rss_kib = process_status_kib("VmRSS:");
        let (prover_ms, verifier_ms, proof, prover_peak_rss_kib, stages, coefficient_bytes) =
            match input {
                Inputs::Packed(source) => {
                    assert_eq!(source.statement(), &shape);
                    let start = Instant::now();
                    let coefficients = if options.checkpoints {
                        packed::prepare_bounded_with_checkpoints(&source)?
                    } else {
                        packed::prepare_bounded_for_compact(&source)?
                    };
                    let prepare_bounded_ms = elapsed_ms(start);
                    let coefficient_bytes = input_rss_kib.map(|_| coefficients.resident_bytes());
                    let (proof, claims, stages) =
                        packed::prove_bounded_compact(coefficients, &mut prover)?;
                    let prover_ms = elapsed_ms(start);
                    let prover_peak_rss_kib = process_status_kib("VmHWM:");
                    let start = Instant::now();
                    let replay = packed::verify(&shape, &proof, &mut verifier)?;
                    let verifier_ms = elapsed_ms(start);
                    assert_eq!(claims, replay);
                    assert_eq!(proof.roots[0], proof.roots[1]);
                    for (side, claim) in replay.iter().enumerate() {
                        assert_eq!(claim.column_weights.len(), kappa);
                        assert_eq!(
                            claim.value,
                            source_check.authenticate(
                                side,
                                field,
                                &claim.row_point,
                                &claim.column_weights
                            )
                        );
                    }
                    (
                        prover_ms,
                        verifier_ms,
                        bincode::serialize(&proof)?,
                        prover_peak_rss_kib,
                        json!({"prepare_bounded_ms":prepare_bounded_ms,"prove":stages}),
                        coefficient_bytes,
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
                    let replay =
                        permutation::verify_committed_lockstep(&shape, &proof, &mut verifier)?;
                    let verifier_ms = elapsed_ms(start);
                    assert_eq!(claims, replay);
                    assert_eq!(proof.roots[0], proof.roots[1]);
                    for (side, (claim, source)) in replay
                        .evaluations
                        .iter()
                        .zip([Source::Left, Source::Right])
                        .enumerate()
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
                        assert_eq!(basis.as_slice(), proof_field.basis());
                        assert_eq!(*row_offset, 0);
                        assert_eq!(
                            claim.value,
                            source_check.authenticate(side, field, point, &[F128::ONE])
                        );
                    }
                    (
                        prover_ms,
                        verifier_ms,
                        bincode::serialize(&proof)?,
                        prover_peak_rss_kib,
                        serde_json::Value::Null,
                        None,
                    )
                }
            };
        assert_eq!(prover.sample_f128(), verifier.sample_f128());
        println!(
            "{}",
            json!({
                "record":"sample", "component":"permutation", "n":n, "value_bits":bits, "proof_bits":proof_bits, "kappa":kappa,
                "sample":sample, "warmup":warmup, "prover_ms":prover_ms, "verifier_ms":verifier_ms,
                "proof_bytes":proof.len(), "proof_blake3":blake3::hash(&proof).to_hex().as_str(),
                "inputs_blake3":digest.to_hex().as_str(), "verified":true, "transcript_match":true,
                "source_claims_checked":2, "input_rss_kib":input_rss_kib, "prover_peak_rss_kib":prover_peak_rss_kib, "process_peak_rss_kib":process_status_kib("VmHWM:"),
                "logical_source_payload_bytes":2 * (n * bits / 8), "prepared_coefficient_capacity_bytes":coefficient_bytes,
                "stages":stages,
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
                options.measurement,
            )?;
        }
    }
    Ok(())
}
