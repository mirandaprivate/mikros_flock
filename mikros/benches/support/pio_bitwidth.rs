//! Replay the paper PIOP fixtures from the frozen source and compare them with the current workers.

use crate::bench::{self, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Component as PathComponent, Path, PathBuf},
    process::{Command, Output, Stdio},
};

const WIDTHS: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];
const SEEDS: [u64; 3] = [97, 98, 99];
const TOOLCHAIN: &str = "nightly-2026-03-21";
const PAPER_SHA256: &str = "e626fbeb560e197e2ae1ff50676b64879403fc6282dd023c6aa7cb442069f4dc";
const TABLE_HEADER: &str = "| Bit width | Packing factor (κ) | Inner product | Hadamard product | Permutation |\n|---:|---:|---:|---:|---:|\n";

#[derive(Clone, Copy)]
#[allow(dead_code, reason = "each benchmark entry selects a mode")]
pub enum Mode {
    Frozen,
    Compare,
}

impl Mode {
    fn target(self) -> &'static str {
        match self {
            Self::Frozen => "pio_bitwidth",
            Self::Compare => "pio_bitwidth_compare",
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Component {
    InnerProduct,
    Hadamard,
    Permutation,
}

impl Component {
    const ALL: [Self; 3] = [Self::InnerProduct, Self::Hadamard, Self::Permutation];

    fn name(self) -> &'static str {
        match self {
            Self::InnerProduct => "inner-product",
            Self::Hadamard => "hadamard",
            Self::Permutation => "permutation",
        }
    }

    fn target(self, frozen: bool) -> &'static str {
        match self {
            Self::InnerProduct => "inner_product_bitwidth",
            Self::Hadamard => "hadamard_bitwidth",
            Self::Permutation if frozen => "permutation_component_n20",
            Self::Permutation => "permutation_bitwidth",
        }
    }
}

struct Options {
    log_n: u32,
    cpu: Option<usize>,
    output: PathBuf,
    current_only: bool,
}

fn options(mode: Mode) -> Result<Option<Options>> {
    let mut log_n = 20;
    let mut cpu = None;
    let mut output = None;
    let mut current_only = false;
    let mut args = env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--bench" => continue,
            "--current-only" if matches!(mode, Mode::Compare) => {
                current_only = true;
                continue;
            }
            "-h" | "--help" => {
                println!(
                    "cargo bench -p mikros --bench {} -- [--cpu CPU] [--log-n 20] [--output PATH]",
                    mode.target()
                );
                if matches!(mode, Mode::Compare) {
                    println!(
                        "  --current-only    Measure the current workers without building the frozen fixture"
                    );
                }
                return Ok(None);
            }
            _ => {}
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--log-n" => log_n = value.parse()?,
            "--cpu" => cpu = Some(value.parse()?),
            "--output" => output = Some(PathBuf::from(value)),
            _ => return Err(format!("unknown option {flag}").into()),
        }
    }
    bench::require(
        (14..=30).contains(&log_n),
        "log-n must be between 14 and 30",
    )?;
    bench::require(
        !cfg!(target_os = "macos") || current_only,
        "the frozen PIOP workers use Linux process metrics; pass --current-only on macOS",
    )?;
    let cpu = bench::cpu(cpu, 1)?;
    let path = output.unwrap_or_else(|| {
        PathBuf::from(match mode {
            Mode::Frozen => "target/paper-results/pio-bitwidth/pio_bitwidth.log",
            Mode::Compare => "target/paper-results/pio-bitwidth-compare/RESULTS.md",
        })
    });
    Ok(Some(Options {
        log_n,
        cpu,
        output: bench::output(&path),
        current_only,
    }))
}

fn inventory(path: &Path, root: &Path, files: &mut BTreeSet<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            inventory(&entry.path(), root, files)?;
        } else {
            bench::require(
                kind.is_file(),
                format!("invalid historical entry {}", entry.path().display()),
            )?;
            files.insert(entry.path().strip_prefix(root)?.to_path_buf());
        }
    }
    Ok(())
}

fn verified_tar(archive: &[u8], command: &mut Command) -> Result<Output> {
    let mut child = command
        .env_remove("TAR_OPTIONS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("tar stdin missing")?;
    // Read stdout while feeding the verified archive to avoid a full pipe.
    let (output, written) = std::thread::scope(|scope| {
        let write = scope.spawn(move || stdin.write_all(archive));
        (
            child.wait_with_output(),
            write.join().expect("tar input relay panicked"),
        )
    });
    let output = output?;
    bench::require(
        output.status.success(),
        format!(
            "could not read the verified historical archive: {}",
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    written?;
    Ok(output)
}

fn historical_source(root: &Path, cache: &Path) -> Result<(PathBuf, Value)> {
    let archive = fs::read(root.join("mikros/benches/fixtures/pio-bitwidth-paper.tar.gz"))?;
    bench::require(
        format!("{:x}", Sha256::digest(&archive)) == PAPER_SHA256,
        "historical source archive checksum differs",
    )?;
    let source = cache.join("source");
    if !source.is_dir() {
        let temporary = bench::unique_dir(cache, "extract")?;
        verified_tar(
            &archive,
            Command::new("tar")
                .args(["-xzf", "-", "-C"])
                .arg(&temporary),
        )?;
        if let Err(error) = fs::rename(&temporary, &source) {
            if !source.is_dir() {
                return Err(error.into());
            }
        }
    }
    let contents = verified_tar(
        &archive,
        Command::new("tar").args(["-xOzf", "-", "manifest.json"]),
    )?
    .stdout;
    let manifest: Value = serde_json::from_slice(&contents)?;
    let files = manifest["files"]
        .as_object()
        .ok_or("historical file manifest missing")?;
    let mut expected = BTreeSet::new();
    // Earlier benchmark drivers extracted only the files listed in the
    // manifest. Both cache layouts are checked against the verified archive.
    if source.join("manifest.json").try_exists()? {
        bench::require(
            fs::read(source.join("manifest.json"))? == contents,
            "cached historical manifest differs",
        )?;
        expected.insert(PathBuf::from("manifest.json"));
    }
    let canonical_source = source.canonicalize()?;
    for (file, hash) in files {
        let path = Path::new(file);
        bench::require(
            path.components()
                .all(|c| matches!(c, PathComponent::Normal(_))),
            format!("invalid archived source path {file}"),
        )?;
        expected.insert(path.into());
        let path = source.join(path);
        bench::require(
            path.canonicalize()?.starts_with(&canonical_source),
            format!("historical path escaped source directory: {file}"),
        )?;
        bench::require(
            hash.as_str() == Some(bench::sha256(&path)?.as_str()),
            format!("historical source differs: {file}"),
        )?;
    }
    let mut actual = BTreeSet::new();
    inventory(&source, &source, &mut actual)?;
    bench::require(actual == expected, "historical source inventory differs")?;
    let checksum = manifest["historical_manifest_sha256"].clone();
    bench::require(checksum.is_string(), "historical manifest checksum missing")?;
    Ok((source, checksum))
}

struct Workers {
    source: PathBuf,
    directory: PathBuf,
    binaries: BTreeMap<Component, PathBuf>,
    frozen: bool,
}

fn build_workers(
    source: PathBuf,
    target: &Path,
    directory: PathBuf,
    historical_manifest: Option<&Value>,
    options: &Options,
) -> Result<Workers> {
    fs::create_dir_all(&directory)?;
    let frozen = historical_manifest.is_some();
    let mut bench_command = vec![
        "bench",
        "--no-run",
        "--bench",
        Component::InnerProduct.target(frozen),
        "--bench",
        Component::Hadamard.target(frozen),
    ];
    if !frozen {
        bench_command.extend(["--bench", Component::Permutation.target(frozen)]);
    }
    let mut commands = vec![("arithmetic", bench_command)];
    if frozen {
        commands.push((
            "permutation",
            vec![
                "build",
                "--profile",
                "bench",
                "--example",
                Component::Permutation.target(frozen),
            ],
        ));
    }
    let mut binaries = BTreeMap::new();
    let selection = if frozen { "frozen" } else { "current" };
    for (label, args) in commands {
        eprintln!("Building {selection} {label} workers");
        let build = Command::new("rustup")
            .args(["run", TOOLCHAIN, "cargo"])
            .args(args)
            .args([
                "--locked",
                "-p",
                "mikros",
                "--message-format=json",
                "--target-dir",
            ])
            .arg(target)
            .current_dir(&source)
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env("RUSTFLAGS", "-C target-cpu=native")
            .output()?;
        fs::write(
            directory.join(format!("{label}-build.jsonl")),
            &build.stdout,
        )?;
        let diagnostics = directory.join(format!("{label}-build.stderr"));
        fs::write(&diagnostics, &build.stderr)?;
        bench::require(
            build.status.success(),
            format!(
                "could not build {selection} {label} workers; see {} and the associated JSONL",
                diagnostics.display()
            ),
        )?;
        for line in String::from_utf8(build.stdout)?.lines() {
            let artifact: Value = serde_json::from_str(line)?;
            if artifact["reason"] != "compiler-artifact" {
                continue;
            }
            if let Some(executable) = artifact["executable"].as_str() {
                for component in Component::ALL {
                    if artifact["target"]["name"] == component.target(frozen) {
                        binaries.insert(component, source.join(executable).canonicalize()?);
                    }
                }
            }
        }
    }
    bench::require(
        binaries.len() == Component::ALL.len(),
        "Cargo did not report all three PIOP workers",
    )?;
    let hashes = binaries
        .iter()
        .map(|(component, path)| Ok((component.name(), bench::sha256(path)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    bench::write_json(
        &directory.join("workers.json"),
        &json!({
            "configuration": selection,
            "historical_manifest_sha256": historical_manifest,
            "source_archive_sha256": frozen.then_some(PAPER_SHA256),
            "toolchain": TOOLCHAIN,
            "profile": "bench",
            "cpu": options.cpu,
            "log_n": options.log_n,
            "workers_sha256": hashes,
        }),
    )?;
    Ok(Workers {
        source,
        directory,
        binaries,
        frozen,
    })
}

#[derive(Clone, Copy)]
enum Phase {
    Timing,
    Rss,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Timing => "timing",
            Self::Rss => "rss",
        }
    }

    fn counts(self) -> (usize, usize) {
        match self {
            Self::Timing => (5, 2),
            Self::Rss => (1, 0),
        }
    }
}

#[derive(Clone, Copy)]
struct Trial {
    component: Component,
    bits: usize,
    phase: Phase,
    seed: u64,
}

fn schedule() -> Vec<Trial> {
    let mut trials = Vec::new();
    for suite in [
        &[Component::Permutation][..],
        &[Component::InnerProduct, Component::Hadamard][..],
    ] {
        let mut widths = WIDTHS;
        let mut components = suite.to_vec();
        for seed in &SEEDS[..2] {
            for bits in widths {
                for &component in &components {
                    trials.push(Trial {
                        component,
                        bits,
                        phase: Phase::Timing,
                        seed: *seed,
                    });
                }
            }
            widths.reverse();
            components.reverse();
        }
        for seed in SEEDS {
            for bits in WIDTHS {
                for &component in suite {
                    trials.push(Trial {
                        component,
                        bits,
                        phase: Phase::Rss,
                        seed,
                    });
                }
            }
        }
    }
    trials
}

fn worker_arguments(options: &Options, trial: Trial, frozen: bool) -> Vec<String> {
    let (reps, warmups) = trial.phase.counts();
    let values = [
        options.log_n.to_string(),
        trial.bits.to_string(),
        "1".into(),
        reps.to_string(),
        warmups.to_string(),
        trial.seed.to_string(),
    ];
    if trial.component == Component::Permutation && frozen {
        values.to_vec()
    } else {
        [
            "--log-n",
            "--bits",
            "--threads",
            "--reps",
            "--warmups",
            "--seed",
        ]
        .into_iter()
        .zip(values)
        .flat_map(|(flag, value)| [flag.into(), value])
        .collect()
    }
}

#[derive(Default)]
struct Samples {
    prover: Vec<f64>,
    verifier: Vec<f64>,
    rss: Vec<f64>,
    receipts: Vec<(String, String)>,
    proof_bytes: Option<u64>,
}

type Measurements = BTreeMap<(Component, usize), Samples>;

fn checked_number(row: &Value, key: &str) -> Result<f64> {
    let value = row[key].as_f64().ok_or_else(|| format!("invalid {key}"))?;
    bench::require(
        value.is_finite() && value > 0.0,
        format!("invalid {key}: {value}"),
    )?;
    Ok(value)
}

fn checked_digest(row: &Value, key: &str) -> Result<String> {
    let hash = row[key].as_str().ok_or_else(|| format!("missing {key}"))?;
    bench::require(
        hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
        format!("invalid {key}"),
    )?;
    Ok(hash.into())
}

fn add_records(
    records: &[Value],
    options: &Options,
    trial: Trial,
    samples: &mut Samples,
) -> Result<()> {
    let (reps, warmups) = trial.phase.counts();
    let kappa = 128 / trial.bits;
    let n = 1_u64 << options.log_n;
    let permutation = trial.component == Component::Permutation;
    let records = if permutation {
        let (header, rows) = records
            .split_first()
            .ok_or("missing permutation metadata")?;
        let engine = if trial.bits == 128 {
            "dense_f128"
        } else {
            "bounded_packed"
        };
        bench::require(
            header["record"] == "metadata"
                && header["component"] == "permutation"
                && header["n"] == n
                && header["value_bits"] == trial.bits
                && header["threads"] == 1
                && header["seed"] == trial.seed
                && header["reps"] == reps
                && header["warmups"] == warmups
                && header["kappa"] == kappa
                && header["engine"] == engine,
            "permutation metadata differs from its schedule",
        )?;
        rows
    } else {
        records
    };
    bench::require(
        records.len() == reps + warmups,
        "unexpected PIOP sample count",
    )?;
    for (index, row) in records.iter().enumerate() {
        let warmup = index < warmups;
        bench::require(
            row["record"] == "sample" && row["kappa"] == kappa && row["warmup"] == warmup,
            "PI-OP sample order or packing geometry differs",
        )?;
        let (source, proof) = if permutation {
            bench::require(
                row["n"] == n
                    && row["value_bits"] == trial.bits
                    && row["verified"] == true
                    && row["transcript_match"] == true
                    && row["source_claims_checked"] == 2,
                "permutation source or transcript checks failed",
            )?;
            ("inputs_blake3", "proof_blake3")
        } else {
            bench::require(
                row["log_n"] == options.log_n
                    && row["logical_values"] == n
                    && row["source_bits"] == trial.bits
                    && row["bits"] == trial.bits
                    && row["mode"] == "packed"
                    && row["seed"] == trial.seed
                    && row["threads"] == 1
                    && row["authenticated"] == true,
                "arithmetic source checks failed",
            )?;
            ("source_receipt", "receipt")
        };
        samples
            .receipts
            .push((checked_digest(row, source)?, checked_digest(row, proof)?));
        let prover = checked_number(row, "prover_ms")?;
        let verifier = checked_number(row, "verifier_ms")?;
        let bytes = row["proof_bytes"]
            .as_u64()
            .ok_or("invalid PIOP proof size")?;
        bench::require(
            bytes > 0 && *samples.proof_bytes.get_or_insert(bytes) == bytes,
            "proof byte counts differ within a PI-OP fixture",
        )?;
        match trial.phase {
            Phase::Rss => {
                let input = row["input_rss_kib"].as_u64().ok_or("missing input RSS")?;
                let peak = row["prover_peak_rss_kib"]
                    .as_u64()
                    .ok_or("missing peak RSS")?;
                bench::require(0 < input && input <= peak, "inconsistent RSS readings")?;
                samples.rss.push(peak as f64);
            }
            Phase::Timing => {
                bench::require(
                    row["input_rss_kib"].is_null() && row["prover_peak_rss_kib"].is_null(),
                    "RSS instrumentation enabled during timing",
                )?;
                if !warmup {
                    samples.prover.push(prover);
                    samples.verifier.push(verifier);
                }
            }
        }
    }
    Ok(())
}

fn measure(
    options: &Options,
    workers: &Workers,
    trial: Trial,
    samples: &mut Measurements,
) -> Result<()> {
    let label = format!(
        "{}-b{}-{}-s{}",
        trial.component.name(),
        trial.bits,
        trial.phase.name(),
        trial.seed
    );
    let run = bench::Run {
        directory: &workers.directory,
        label: &label,
        cpu: options.cpu,
        threads: 1,
        time_bin: None,
    };
    let arguments = worker_arguments(options, trial, workers.frozen);
    let mut command = run.command(&workers.binaries[&trial.component], &arguments);
    command.current_dir(&workers.source);
    command
        .env_remove("GLIBC_TUNABLES")
        .env_remove("LD_PRELOAD");
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(|name| {
            [
                "MALLOC_",
                "FLOCK_",
                "RAYON_",
                "MIKROS_",
                "LIG_",
                "E2E_",
                "ADDITIVE_FRI_",
            ]
            .iter()
            .any(|p| name.starts_with(p))
                || ["_TRACE", "_PCORES_ONLY", "_CENSUS"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        }) {
            command.env_remove(key);
        }
    }
    for key in [
        "RAYON_NUM_THREADS",
        "FLOCK_VERIFY_THREADS",
        "FLOCK_PCS_PACKED_DIRECT",
        "FLOCK_WP_UNINIT",
    ] {
        command.env_remove(key);
    }
    match trial.phase {
        Phase::Rss => command.env("MIKROS_COMPONENT_RSS", "1"),
        Phase::Timing => command.env_remove("MIKROS_COMPONENT_RSS"),
    };
    let output = run.run(command)?;
    bench::require(
        output.status.success(),
        format!("{label}: worker failed ({})", output.status),
    )?;
    add_records(
        &output.records,
        options,
        trial,
        samples.entry((trial.component, trial.bits)).or_default(),
    )
    .map_err(|error| format!("{label}: {error}").into())
}

fn cell(samples: &Samples) -> Result<String> {
    bench::require(
        samples.prover.len() == 10 && samples.verifier.len() == 10 && samples.rss.len() == 3,
        "incomplete PI-OP measurements",
    )?;
    let prover = bench::median(&samples.prover)?;
    let verifier = 1e3 * bench::median(&samples.verifier)?;
    let rss = bench::median(&samples.rss)? / 1024.0;
    let bytes = samples.proof_bytes.ok_or("proof byte count missing")?;
    let bytes = if bytes >= 1_000 {
        format!("{},{:03}", bytes / 1_000, bytes % 1_000)
    } else {
        bytes.to_string()
    };
    Ok(format!("{prover:.3}/{bytes}/{verifier:.2}/{rss:.2}"))
}

fn render(
    options: &Options,
    directory: &Path,
    samples: &Measurements,
    current: Option<&Measurements>,
) -> Result<String> {
    let mut report = format!(
        "# Single-thread PIOP performance at $N = 2^{{{}}}$\n\n",
        options.log_n
    );
    report.push_str(
        "Each cell reports prover time (ms)/proof size (B)/verifier time (μs)/peak RSS (MiB).\n",
    );
    if current.is_some() {
        report.push_str("Each cell compares the frozen paper source → current source.\n");
    }
    report.push('\n');
    report.push_str(TABLE_HEADER);
    for bits in WIDTHS {
        write!(report, "| {bits} | {} |", 128 / bits)?;
        for component in Component::ALL {
            let old = cell(&samples[&(component, bits)])?;
            if let Some(current) = current {
                write!(report, " {old} → {} |", cell(&current[&(component, bits)])?)?;
            } else {
                write!(report, " {old} |")?;
            }
        }
        report.push('\n');
    }
    if let Some(cpu) = options.cpu {
        write!(report, "\nAll runs use one worker pinned to CPU {cpu}.")?;
    } else {
        report.push_str("\nAll runs use one worker without CPU pinning.");
    }
    writeln!(
        report,
        concat!(
            " Times are medians of ten proofs, five per seed\n",
            "after two excluded warmups. Peak RSS is the median of three fresh-process readings\n",
            "taken immediately after proving. Inputs are ready before timing starts. Verification\n",
            "times cover transcript replay. Every proof passes independent source checks.\n",
            "The permutation proves equality of two untagged multisets.",
        )
    )?;
    if let Some(current) = current {
        report.push_str("\n### Receipt comparisons\n\n");
        report.push_str("The arithmetic proof receipts also bind the successor challenge. Hadamard receipts bind the terminal claims.\n\n");
        for component in Component::ALL {
            let mut count = 0;
            let mut sources = 0;
            let mut proofs = 0;
            for bits in WIDTHS {
                let before = &samples[&(component, bits)].receipts;
                let after = &current[&(component, bits)].receipts;
                bench::require(before.len() == after.len(), "sample schedules differ")?;
                for (before, after) in before.iter().zip(after) {
                    count += 1;
                    sources += usize::from(before.0 == after.0);
                    proofs += usize::from(before.1 == after.1);
                }
            }
            writeln!(
                report,
                "- {} matched {sources}/{count} input receipts and {proofs}/{count} proof receipts.",
                component.name()
            )?;
        }
    } else if options.current_only {
        report.push_str("All three standalone workers are built from the current workspace.\n");
    } else {
        report.push_str("All three standalone workers are built from the frozen paper source.\n");
    }
    writeln!(report, "\nRaw samples are in `{}`.", directory.display())?;
    Ok(report)
}

pub fn run(mode: Mode) -> Result<()> {
    let Some(options) = options(mode)? else {
        return Ok(());
    };
    let root = bench::root();
    let directory = bench::unique_dir(
        &options
            .output
            .parent()
            .ok_or("missing output parent")?
            .join("runs"),
        mode.target(),
    )?;
    let compare = matches!(mode, Mode::Compare) && !options.current_only;
    let frozen = if options.current_only {
        None
    } else {
        let cache = root
            .join("target/pio-bitwidth-paper")
            .join(&PAPER_SHA256[..16]);
        fs::create_dir_all(&cache)?;
        let (source, historical_manifest) = historical_source(&root, &cache)?;
        let frozen_dir = if compare {
            directory.join("frozen")
        } else {
            directory.clone()
        };
        Some(build_workers(
            source,
            &cache.join("cargo-target"),
            frozen_dir,
            Some(&historical_manifest),
            &options,
        )?)
    };
    let current = if compare || options.current_only {
        let target = root.join("target/pio-bitwidth-current/cargo-target");
        Some(build_workers(
            root,
            &target,
            directory.join("current"),
            None,
            &options,
        )?)
    } else {
        None
    };
    let mut old_samples = Measurements::new();
    let mut new_samples = Measurements::new();
    for (index, trial) in schedule().into_iter().enumerate() {
        if let Some(current) = current.as_ref().filter(|_| index % 2 == 1) {
            measure(&options, current, trial, &mut new_samples)?;
        }
        if let Some(frozen) = &frozen {
            measure(&options, frozen, trial, &mut old_samples)?;
        }
        if let Some(current) = current.as_ref().filter(|_| index % 2 == 0) {
            measure(&options, current, trial, &mut new_samples)?;
        }
    }
    let report = render(
        &options,
        &directory,
        if options.current_only {
            &new_samples
        } else {
            &old_samples
        },
        compare.then_some(&new_samples),
    )?;
    bench::write(&options.output, &report)?;
    bench::write_json(
        &directory.join("completion.json"),
        &json!({
            "status": "complete",
            "cpu": options.cpu,
            "log_n": options.log_n,
            "timed_proofs_per_version": 10 * Component::ALL.len() * WIDTHS.len(),
            "warmup_proofs_per_version": 4 * Component::ALL.len() * WIDTHS.len(),
            "rss_proofs_per_version": 3 * Component::ALL.len() * WIDTHS.len(),
            "all_workers_verified": true,
        }),
    )?;
    print!("{report}");
    Ok(())
}
