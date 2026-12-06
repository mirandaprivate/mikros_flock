//! Build the vendored BinarySpartan workers and compare verified public-R1CS proofs.
#![allow(dead_code)]

use crate::bench::{self, Args, Result, Run, median, number, require};
use serde_json::{Map, Value, json};
use std::{
    env,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const UPSTREAM: &str = "https://github.com/Lulzx/open-magnetar.git";
const REVISION: &str = "febfc0e66f5809e034dd1afac78202bd4882de27";
const INSTANCES: usize = 256;
const PUBLIC_BITS: usize = 1024;

#[derive(Clone, Copy)]
enum Variant {
    Stock,
    Simd,
}

impl Variant {
    fn name(self) -> &'static str {
        match self {
            Self::Stock => "stock",
            Self::Simd => "simd",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Stock => "BinarySpartan (open-magnetar)",
            Self::Simd => "BinarySpartan (+SIMD +sparse indexing)",
        }
    }
}

struct Options {
    reps: usize,
    warmups: usize,
    threads: usize,
    cpu: Option<usize>,
    output: PathBuf,
}

fn common_options(args: &mut Args, threads: usize, default_output: PathBuf) -> Result<Options> {
    let reps: usize = args.value("--reps", 3)?;
    let warmups: usize = args.value("--warmups", 1)?;
    require(
        reps > 0 && reps.checked_add(warmups).is_some(),
        "invalid sample count",
    )?;
    let cpu = bench::cpu(args.optional("--cpu")?, threads)?;
    let output = bench::output(&args.value("--output", default_output)?);
    require(
        output.extension().is_some_and(|ext| ext == "log"),
        "--output must end in .log",
    )?;
    Ok(Options {
        reps,
        warmups,
        threads,
        cpu,
        output,
    })
}

fn path_arg(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("non-UTF-8 benchmark path {}", path.display()).into())
}

fn clear_overrides(command: &mut Command) {
    for (name, _) in env::vars_os() {
        if name.to_str().is_some_and(|name| {
            [
                "FLOCK_",
                "MIKROS_",
                "RAYON_",
                "LIG_",
                "E2E_",
                "ADDITIVE_FRI_",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
                || ["_TRACE", "_PCORES_ONLY", "_CENSUS"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
                || name == "LD_PRELOAD"
        }) {
            command.env_remove(name);
        }
    }
}

fn run_worker(
    directory: &Path,
    options: &Options,
    label: &str,
    program: &Path,
    args: &[String],
    time_bin: Option<&Path>,
) -> Result<bench::Measurement> {
    let runner = Run {
        directory,
        label,
        cpu: options.cpu,
        threads: options.threads,
        time_bin,
    };
    let mut command = runner.command(program, args);
    clear_overrides(&mut command);
    command
        .env("LC_ALL", "C")
        .env("RAYON_NUM_THREADS", options.threads.to_string())
        .env("FLOCK_VERIFY_THREADS", options.threads.to_string())
        .env("FLOCK_PCS_PACKED_DIRECT", "1")
        .env("FLOCK_WP_UNINIT", "1");
    runner.run(command)
}

struct Build {
    path: PathBuf,
    flags: String,
    sha256: String,
}

fn build_worker(directory: &Path, variant: Variant) -> Result<Build> {
    let root = bench::root();
    let manifest = root.join("baseline/binaryspartan/Cargo.toml");
    // Each feature set has its own target directory. Use immutable per-run
    // binary copies so rebuilding the other variant cannot change a worker.
    let target = root
        .join("target/binaryspartan-workers")
        .join(variant.name());
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let flags = env::var_os("RUSTFLAGS").unwrap_or_else(|| "-C target-cpu=native".into());
    let mut command = Command::new(cargo);
    clear_overrides(&mut command);
    command
        .args(["build", "--locked", "--release", "--manifest-path"])
        .arg(manifest)
        .args(["-p", "binaryspartan-worker", "--target-dir"])
        .arg(&target)
        .env("RUSTFLAGS", &flags)
        .current_dir(&root);
    if matches!(variant, Variant::Simd) {
        command.args(["--features", "simd"]);
    }
    eprintln!("Building {}", variant.label());
    let status = command.status()?;
    require(
        status.success(),
        format!("{} worker build failed ({status})", variant.name()),
    )?;
    let executable = format!("binaryspartan-worker{}", env::consts::EXE_SUFFIX);
    let path = directory.join(format!(
        "binaryspartan-{}{}",
        variant.name(),
        env::consts::EXE_SUFFIX
    ));
    fs::copy(target.join("release").join(executable), &path)?;
    let flags = env::var_os("CARGO_ENCODED_RUSTFLAGS")
        .unwrap_or(flags)
        .to_string_lossy()
        .into_owned();
    let sha256 = bench::sha256(&path)?;
    Ok(Build {
        path,
        flags,
        sha256,
    })
}

struct Samples {
    metadata: Value,
    rows: Vec<Value>,
}

impl Samples {
    fn measured(&self, warmups: usize, metric: impl Fn(&Value) -> Result<f64>) -> Result<f64> {
        median(
            &self.rows[warmups..]
                .iter()
                .map(metric)
                .collect::<Result<Vec<_>>>()?,
        )
    }
}

fn checked_samples(records: Vec<Value>, reps: usize, warmups: usize) -> Result<Samples> {
    let mut records = records.into_iter();
    let metadata = records.next().ok_or("worker metadata missing")?;
    let rows: Vec<_> = records.collect();
    require(rows.len() == reps + warmups, "unexpected sample count")?;
    for (index, row) in rows.iter().enumerate() {
        require(
            row["warmup"] == (index < warmups) && row["verified"] == true,
            "worker failed proof verification or sampling order",
        )?;
        number(row, "verify_ms")?;
        require(
            row["proof_bytes"].as_u64().is_some_and(|size| size > 0),
            "invalid proof size",
        )?;
    }
    Ok(Samples { metadata, rows })
}

fn digest_eq(
    left: &Value,
    left_key: &str,
    right: &Value,
    right_key: &str,
    scope: &str,
) -> Result<()> {
    let hash = left[left_key].as_str();
    require(
        hash.is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            && hash == right[right_key].as_str(),
        format!("{scope} digest mismatch: {left_key}"),
    )
}

fn single_samples(
    records: Vec<Value>,
    reps: usize,
    warmups: usize,
    threads: usize,
    log_n: usize,
    mikros: bool,
) -> Result<Samples> {
    let samples = checked_samples(records, reps, warmups)?;
    let metadata_type = if mikros { "metadata" } else { "config" };
    require(
        samples.metadata["type"] == metadata_type
            && samples.metadata["log_gates"] == log_n
            && samples.metadata["threads"] == threads,
        "worker metadata mismatch",
    )?;
    require(
        samples.rows.iter().all(|row| row["type"] == "sample"),
        "unexpected worker record type",
    )?;
    Ok(samples)
}

fn single_summary(samples: &Samples, warmups: usize, mikros: bool, rss_mib: f64) -> Result<Value> {
    let m = |metric: fn(&Value) -> Result<f64>| samples.measured(warmups, metric);
    let (piop, verify, open, prover, verifier) = if mikros {
        (
            samples.measured(warmups, |r| {
                [
                    "matrix_apply_ms",
                    "gates_ms",
                    "linear_prepare_ms",
                    "lincheck_input_ms",
                    "lincheck_ms",
                ]
                .iter()
                .map(|key| number(&r["times"], key))
                .sum()
            })?,
            m(|r| {
                Ok(number(&r["verifier_times"], "gates_ms")?
                    + number(&r["verifier_times"], "lincheck_ms")?)
            })?,
            m(|r| number(&r["times"], "witness_pcs_open_ms"))?,
            m(
                |r| Ok(number(&r["times"], "prover_ms")? - number(&r["times"], "serialization_ms")?),
            )?,
            m(|r| Ok(number(r, "verify_ms")? - number(r, "deserialization_ms")?))?,
        )
    } else {
        (
            m(|r| number(&r["times"], "piop_ms"))?,
            m(|r| number(&r["verifier_times"], "piop_ms"))?,
            m(|r| number(&r["times"], "open_ms"))?,
            m(|r| number(&r["times"], "prover_ms"))?,
            m(|r| number(r, "verify_ms"))?,
        )
    };
    Ok(json!({
        "piop_ms": piop,
        "piop_verify_ms": verify,
        "commit_ms": m(|r| number(&r["times"], "commit_ms"))?,
        "open_ms": open,
        "prover_ms": prover,
        "verifier_ms": verifier,
        "proof_bytes": m(|r| number(r, "proof_bytes"))?,
        "ram_mib": rss_mib,
    }))
}

fn with_sampling(common: &[String], reps: usize, warmups: usize) -> Vec<String> {
    let mut args = common.to_vec();
    args.extend([
        "--repetitions".into(),
        reps.to_string(),
        "--warmups".into(),
        warmups.to_string(),
    ]);
    args
}

fn spartan_args(fixture: &str, threads: usize, reps: usize, warmups: usize) -> Vec<String> {
    vec![
        fixture.into(),
        threads.to_string(),
        reps.to_string(),
        warmups.to_string(),
    ]
}

pub fn single(args: Vec<String>, worker: &Path) -> Result<()> {
    let mut args = Args::new(args);
    if args.flag("--help") || args.flag("-h") {
        println!(
            "cargo bench -p mikros --bench binaryspartan -- [--log-n 16] [--threads 1] \
                  [--cpu CPU] [--reps 3] [--warmups 1] [--seed 97] [--stock-only | --optimized-only] [--output PATH.log]"
        );
        return Ok(());
    }
    let log_n: usize = args.value("--log-n", 16)?;
    require(
        (14..=30).contains(&log_n),
        "log-n must be between 14 and 30",
    )?;
    let threads: usize = args.value("--threads", 1)?;
    let seed: u64 = args.value("--seed", 97)?;
    let stock_only = args.flag("--stock-only");
    let optimized_only = args.flag("--optimized-only");
    require(
        !(stock_only && optimized_only),
        "--stock-only and --optimized-only are mutually exclusive",
    )?;
    let options = common_options(
        &mut args,
        threads,
        PathBuf::from(format!("target/paper-results/binaryspartan-2-{log_n}.log")),
    )?;
    args.finish()?;
    let records = bench::unique_dir(
        options.output.parent().ok_or("missing output parent")?,
        &format!("binaryspartan-2-{log_n}"),
    )?;
    let fixture = path_arg(&records.join("fixture.json"))?;
    let common = vec![
        "--worker".into(),
        "--log-gates".into(),
        log_n.to_string(),
        "--threads".into(),
        threads.to_string(),
        "--seed".into(),
        seed.to_string(),
    ];
    let mut export = with_sampling(&common, 1, 0);
    export.extend(["--export-fixture".into(), fixture.clone()]);
    run_worker(&records, &options, "fixture", worker, &export, None)?;
    let variants: &[Variant] = if stock_only {
        &[Variant::Stock]
    } else if optimized_only {
        &[Variant::Simd]
    } else {
        &[Variant::Stock, Variant::Simd]
    };
    let builds = variants
        .iter()
        .map(|&mode| Ok((mode, build_worker(&records, mode)?)))
        .collect::<Result<Vec<_>>>()?;
    let systems = std::iter::once(("mikros", "Mikros", worker)).chain(
        builds
            .iter()
            .map(|(mode, build)| (mode.name(), mode.label(), build.path.as_path())),
    );
    let mut report = format!(
        "Binary circuit SAT | 2^{log_n} AND/XOR gates | {threads} thread(s)\n\
         open-magnetar {REVISION} | same public R1CS up to column permutation\n\
         PIOP includes online matrix work and public matrix checks. PIOP grinding is disabled.\n\
         Full proofs use native PCS profiles. Mikros uses FLOCK Ligerito Fast and open-magnetar uses BitPCS.\n\
         PCS parameters, hashes, witness layout, and number of openings differ.\n\
         Proof size uses Mikros bincode and the standalone Construction 1 encoding.\n\
         Prover and verifier totals exclude proof serialization and deserialization.\n\
         RAM is fresh-process VmHWM sampled after proving, before verification, including setup.\n\
         {} measured proof(s) after {} warmup(s). Pinned CPU {}.\n\n",
        options.reps,
        options.warmups,
        options
            .cpu
            .map_or_else(|| "none".into(), |cpu| cpu.to_string())
    );
    report.push_str(concat!(
        "| System | PIOP P/V (ms) | Commit/Open (ms) | E2E P/V (ms) | Proof (KiB) | RAM (MiB) |\n",
        "|---|---:|---:|---:|---:|---:|\n",
    ));
    let mut results = Map::new();
    for (mode, label, program) in systems {
        let mikros = mode == "mikros";
        let command = |reps, warmups| {
            if mikros {
                with_sampling(&common, reps, warmups)
            } else {
                spartan_args(&fixture, options.threads, reps, warmups)
            }
        };
        let measurement = run_worker(
            &records,
            &options,
            mode,
            program,
            &command(options.reps, options.warmups),
            None,
        )?;
        let samples = single_samples(
            measurement.records,
            options.reps,
            options.warmups,
            options.threads,
            log_n,
            mikros,
        )?;
        let rss = if (options.reps, options.warmups) == (1, 0) {
            number(&samples.rows[0], "peak_rss_kib")?
        } else {
            let memory = run_worker(
                &records,
                &options,
                &format!("{mode}-rss"),
                program,
                &command(1, 0),
                None,
            )?;
            let memory = single_samples(memory.records, 1, 0, options.threads, log_n, mikros)?;
            for key in ["fixture_digest", "matrix_digest", "witness_digest"] {
                digest_eq(&samples.metadata, key, &memory.metadata, key, mode)?;
            }
            number(&memory.rows[0], "peak_rss_kib")?
        };
        let summary = single_summary(&samples, options.warmups, mikros, rss / 1024.0)?;
        writeln!(
            report,
            "| {label} | {:.3}/{:.3} | {:.3}/{:.3} | {:.3}/{:.3} | {:.2} | {:.2} |",
            number(&summary, "piop_ms")?,
            number(&summary, "piop_verify_ms")?,
            number(&summary, "commit_ms")?,
            number(&summary, "open_ms")?,
            number(&summary, "prover_ms")?,
            number(&summary, "verifier_ms")?,
            number(&summary, "proof_bytes")? / 1024.0,
            number(&summary, "ram_mib")?
        )?;
        results.insert(
            mode.into(),
            json!({
                "metadata": samples.metadata, "summary": summary, "samples": samples.rows,
            }),
        );
    }
    for variant in variants {
        let native = &results["mikros"]["metadata"];
        let spartan = &results[variant.name()]["metadata"];
        for key in ["fixture_digest", "matrix_digest", "witness_digest"] {
            digest_eq(native, key, spartan, key, variant.name())?;
        }
    }
    if let (Some(stock), Some(simd)) = (results.get("stock"), results.get("simd")) {
        let stock = stock["samples"].as_array().ok_or("stock samples missing")?;
        let simd = simd["samples"].as_array().ok_or("SIMD samples missing")?;
        for (stock, simd) in stock.iter().zip(simd) {
            digest_eq(
                stock,
                "proof_sha256",
                simd,
                "proof_sha256",
                "stock/SIMD proof",
            )?;
        }
    }
    let flags = builds
        .first()
        .ok_or("missing BinarySpartan worker")?
        .1
        .flags
        .as_str();
    let hashes = builds
        .iter()
        .map(|(mode, build)| (mode.name(), &build.sha256))
        .collect::<std::collections::BTreeMap<_, _>>();
    let json_path = options.output.with_extension("json");
    bench::write_json(
        &json_path,
        &json!({
            "upstream": UPSTREAM, "upstream_revision": REVISION, "log_gates": log_n,
            "threads": threads, "cpu": options.cpu, "rustflags": flags, "systems": results,
            "worker_sha256": hashes,
        }),
    )?;
    writeln!(
        report,
        "\nNative feature metadata and raw samples in `{}`.\nWorker output in `{}`.",
        json_path.display(),
        records.display()
    )?;
    bench::print_log(&options.output, &report)
}

fn sha_measure(
    records: &Path,
    options: &Options,
    program: &Path,
    args: &[String],
    system: &str,
) -> Result<Value> {
    let measurement = run_worker(
        records,
        options,
        system,
        program,
        args,
        Some(Path::new("/usr/bin/time")),
    )?;
    let samples = checked_samples(measurement.records, options.reps, options.warmups)?;
    require(
        samples.metadata["threads"] == 1 && samples.metadata["instances"] == INSTANCES,
        format!("{system} configuration mismatch"),
    )?;
    let spartan = system == "binaryspartan";
    if !spartan {
        require(
            samples
                .rows
                .iter()
                .all(|row| row["transcript_match"] == true),
            format!("{system} transcript mismatch"),
        )?;
    }
    let prover = samples.measured(options.warmups, |row| {
        number(if spartan { &row["times"] } else { row }, "prover_ms")
    })?;
    let summary = json!({
        "prover_ms": prover,
        "verifier_ms": samples.measured(options.warmups, |row| number(row, "verify_ms"))?,
        "proof_bytes": samples.measured(options.warmups, |row| number(row, "proof_bytes"))?,
        "peak_rss_mib": measurement.rss_kib.ok_or("missing GNU time RSS")? as f64 / 1024.0,
    });
    Ok(json!({"metadata": samples.metadata, "samples": samples.rows, "summary": summary}))
}

pub fn sha256(args: Vec<String>, worker: &Path) -> Result<()> {
    let mut args = Args::new(args);
    if args.flag("--help") || args.flag("-h") {
        println!(
            "cargo bench -p mikros --bench binaryspartan_sha256 -- [--cpu CPU] [--reps 3] \
                  [--warmups 1] [--output PATH.log]"
        );
        return Ok(());
    }
    let options = common_options(
        &mut args,
        1,
        PathBuf::from("target/paper-results/binaryspartan-sha256-256-1t.log"),
    )?;
    args.finish()?;
    let records = bench::unique_dir(
        options.output.parent().ok_or("missing output parent")?,
        "binaryspartan-sha256-256",
    )?;
    let fixture = path_arg(&records.join("fixture.json"))?;
    run_worker(
        &records,
        &options,
        "fixture",
        worker,
        &[
            "--worker".into(),
            "--export-fixture".into(),
            fixture.clone(),
        ],
        None,
    )?;
    let mut results = Map::new();
    for system in ["flock", "mikros"] {
        let command = vec![
            "--worker".into(),
            "--hash".into(),
            "sha256".into(),
            "--system".into(),
            system.into(),
            "--pcs".into(),
            "native".into(),
            "--matrix".into(),
            "public".into(),
            "--instances".into(),
            INSTANCES.to_string(),
            "--skip".into(),
            "7".into(),
            "--threads".into(),
            "1".into(),
            "--reps".into(),
            options.reps.to_string(),
            "--warmups".into(),
            options.warmups.to_string(),
        ];
        results.insert(
            system.into(),
            sha_measure(&records, &options, worker, &command, system)?,
        );
    }
    let build = build_worker(&records, Variant::Simd)?;
    results.insert(
        "binaryspartan".into(),
        sha_measure(
            &records,
            &options,
            &build.path,
            &spartan_args(&fixture, 1, options.reps, options.warmups),
            "binaryspartan",
        )?,
    );
    let flock = &results["flock"]["metadata"];
    let mikros = &results["mikros"]["metadata"];
    let spartan = &results["binaryspartan"]["metadata"];
    for (native_key, spartan_key) in [
        ("fixture_digest_blake3", "fixture_digest"),
        ("r1cs_digest_blake3", "matrix_digest"),
        ("prepared_witness_blake3", "witness_digest"),
    ] {
        digest_eq(flock, native_key, mikros, native_key, "FLOCK/Mikros")?;
        digest_eq(
            flock,
            native_key,
            spartan,
            spartan_key,
            "FLOCK/BinarySpartan",
        )?;
    }
    require(
        [flock, mikros]
            .into_iter()
            .all(|m| m["matrix_representation"] == "public_csc" && m["baseline_skip"] == 7),
        "unexpected native protocol settings",
    )?;
    require(
        spartan["public_bits_per_instance"] == PUBLIC_BITS,
        "SHA-256 public I/O shape mismatch",
    )?;
    let rows = flock["live_constraint_bits"]
        .as_u64()
        .ok_or("missing useful SHA-256 rows")?
        / INSTANCES as u64;
    let padded_log = flock["r1cs_k_log"]
        .as_u64()
        .ok_or("missing SHA-256 padded row count")?;
    let padded = 1u64
        .checked_shl(padded_log.try_into()?)
        .ok_or("invalid SHA-256 padded row count")?;
    let profile = spartan["pcs_profile"]
        .as_str()
        .ok_or("missing BinarySpartan PCS profile")?;
    let cpu = options.cpu.ok_or("missing single-worker CPU affinity")?;
    let mut report = format!(
        "256 independent SHA-256 compressions | shared public R1CS | 1 thread\n\
         CPU {cpu}, {} measured proof(s) after {} warmup(s).\n\
         {rows} useful and {padded} padded rows per compression.\n\
         Public data per call includes the 256-bit IV, 512-bit block, and 256-bit output.\n\
         Mikros and FLOCK use native Ligerito Fast. BinarySpartan uses native BitPCS ({profile}).\n\
         Proof size uses the native bincode and standalone Construction 1 encodings.\n\
         RAM is the whole-process peak RSS from GNU time.\n\n\
         | System | Prover (ms) | Verifier (ms) | Proof (KiB) | Peak RSS (MiB) |\n\
         |---|---:|---:|---:|---:|\n",
        options.reps, options.warmups
    );
    for (system, label) in [
        ("flock", "FLOCK skip-7"),
        ("mikros", "Mikros kappa-128"),
        ("binaryspartan", "BinarySpartan (open-magnetar, optimized)"),
    ] {
        let summary = &results[system]["summary"];
        writeln!(
            report,
            "| {label} | {:.3} | {:.3} | {:.2} | {:.2} |",
            number(summary, "prover_ms")?,
            number(summary, "verifier_ms")?,
            number(summary, "proof_bytes")? / 1024.0,
            number(summary, "peak_rss_mib")?
        )?;
    }
    bench::write_json(
        &options.output.with_extension("json"),
        &json!({
            "revision": REVISION, "threads": 1, "cpu": cpu, "rustflags": build.flags,
            "systems": results, "worker_sha256": build.sha256,
        }),
    )?;
    bench::print_log(&options.output, &report)
}
