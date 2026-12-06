//! Single-thread untagged multiset PIOP benchmark against the current workspace.
//!
//! This engineering diagnostic reuses the frozen paper permutation fixture,
//! input generation, prover/verifier timers, serialization and independent
//! source checks. It links the complete current `mikros-permutation` crate;
//! it is not the frozen-source or partial-overlay measurement worker.
//!
//! Build: `cargo +nightly-2026-03-21 build --profile bench --locked -p mikros --example permutation_bitwidth`
//! Run: `target/release/examples/permutation_bitwidth 20 8 1 5 2 97`
//! Positional arguments: LOG_N BITS THREADS REPS WARMUPS SEED.
//! Optional `--compact-fixture` regenerates fixtures for source checks and
//! drops the shuffle before proving, keeping the same inputs and timers.
//! `--checkpoints` measures the opt-in ARM coefficient checkpoint prover.
//! `--embed-f128` proves the same logical inputs with one F128 word per value.
//! RSS is opt-in with MIKROS_COMPONENT_RSS; leave it unset during timing.
//! The macOS RSS adapter retains the original sampling positions and is idle
//! whenever RSS is disabled. All proofs are verified and their original
//! source claims authenticated outside the timers.
//!
//! Fixture provenance: pio-bitwidth-paper.tar.gz, SHA-256
//! e626fbeb560e197e2ae1ff50676b64879403fc6282dd023c6aa7cb442069f4dc.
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
    let args: Vec<_> = env::args().skip(1).collect();
    let [log_n, bits, threads, reps, warmups, seed, options @ ..] = args.as_slice() else {
        return Err(
            "usage: permutation_bitwidth LOG_N BITS THREADS REPS WARMUPS SEED [--compact-fixture] [--checkpoints] [--embed-f128]"
                .into(),
        );
    };
    let mut settings = MeasurementOptions {
        compact_fixture: false,
        checkpoints: false,
        embed_f128: false,
    };
    for option in options {
        match option.as_str() {
            "--compact-fixture" => settings.compact_fixture = true,
            "--checkpoints" => settings.checkpoints = true,
            "--embed-f128" => settings.embed_f128 = true,
            other => return Err(format!("unknown option: {other}").into()),
        }
    }
    let (log_n, bits, threads, reps, warmups) = (
        log_n.parse::<usize>()?,
        bits.parse::<usize>()?,
        threads.parse::<usize>()?,
        reps.parse::<usize>()?,
        warmups.parse::<usize>()?,
    );
    assert!((14..=30).contains(&log_n) && matches!(bits, 1 | 2 | 4 | 8 | 16 | 32 | 64 | 128));
    assert!(threads > 0 && reps > 0);
    if settings.checkpoints
        && (settings.embed_f128 || !cfg!(target_arch = "aarch64") || !matches!(bits, 1 | 2 | 4 | 8))
    {
        return Err("coefficient checkpoints require ARM and 1, 2, 4 or 8 bits".into());
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(8 << 20)
        .build_global()?;
    assert!(flock_parallel::init_all_core_pool(threads));
    measure(
        bits,
        1 << log_n,
        reps,
        warmups,
        seed.parse::<u64>()?,
        settings,
    )
}

fn process_status_kib(label: &str) -> Option<u64> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("MIKROS_COMPONENT_RSS").is_some()) {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        macos_process_status_kib(label)
    }
    #[cfg(not(target_os = "macos"))]
    {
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
}

// Local reproduction adapter only: Darwin reports ru_maxrss in bytes.
// The prover timer and all proof/source checks are unchanged.
#[cfg(target_os = "macos")]
fn macos_process_status_kib(label: &str) -> Option<u64> {
    #[repr(C)]
    struct Rusage {
        user_time: [i64; 2],
        system_time: [i64; 2],
        max_rss: i64,
        counters: [i64; 13],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut core::ffi::c_void,
            size: i32,
        ) -> i32;
    }
    if label == "VmHWM:" {
        let mut usage = Rusage {
            user_time: [0; 2],
            system_time: [0; 2],
            max_rss: 0,
            counters: [0; 13],
        };
        // SAFETY: Rusage matches the 64-bit Darwin ABI and points to writable storage.
        assert_eq!(unsafe { getrusage(0, &mut usage) }, 0, "getrusage failed");
        Some((usage.max_rss as u64).div_ceil(1024))
    } else if label == "VmRSS:" {
        // PROC_PIDTASKINFO = 4; proc_taskinfo is 96 bytes, with resident bytes second.
        let mut task = [0u64; 12];
        // SAFETY: the buffer has the ABI size and the call concerns this process only.
        let read = unsafe {
            proc_pidinfo(
                std::process::id() as i32,
                4,
                0,
                task.as_mut_ptr().cast(),
                96,
            )
        };
        assert_eq!(read, 96, "proc_pidinfo(PROC_PIDTASKINFO) failed");
        Some(task[1].div_ceil(1024))
    } else {
        panic!("unsupported RSS label: {label}");
    }
}
