//! Drivers for the three hash comparisons and the binary Hadamard experiment.
use crate::bench::{self, Args, Result, Run, require};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const HASHES: [&str; 3] = ["sha256", "keccak", "blake3"];
const PAPER_RESULTS: &str = "paper_results";
const SYSTEMS: [&str; 2] = ["mikros", "flock"];
const DIGESTS: [&str; 5] = [
    "circuit_digest_blake3",
    "fixture_digest_blake3",
    "r1cs_digest_blake3",
    "prepared_witness_blake3",
    "public_digest_blake3",
];
const FRI: &str = "Additive FRI F128 equality";
const LIGERITO: &str = "native Ligerito Fast";
const BINIUS_REV: &str = "47675e19c86c0fb676f75437073a77af8e337938";
const BINIUS_ARCHIVE: &str = "8bf9add0596fa5a85aa767d40e1a4904aa4c1de7ce93f8b93294fda5e13b427f";
const LOOKUP_PHASES: [(&str, &str); 6] = [
    (
        "matrix_read_commit_ms",
        "Online read preparation and commitment",
    ),
    ("matrix_lookup_ms", "Sparse matrix lookup PIOP"),
    ("matrix_pcs_open_ms", "Static and online read PCS openings"),
    ("packed_opening_ms", "Witness opening reduction"),
    ("witness_pcs_open_ms", "Witness FRI opening"),
    (
        "offline_static_cache_refresh_ms",
        "Static matrix cache refresh (excluded)",
    ),
];

struct Options {
    experiment: &'static str,
    instances: usize,
    threads: usize,
    cpu: Option<usize>,
    log_n: usize,
    reps: usize,
    warmups: usize,
    batches: usize,
    rss_runs: usize,
    wiring: String,
    pcs: String,
    matrix: String,
    validate: bool,
    output: PathBuf,
    hash_output_dir: Option<PathBuf>,
    time_bin: Option<PathBuf>,
    binius_bin: Option<PathBuf>,
    without_binius: bool,
}

impl Options {
    fn parse(experiment: &'static str, mut args: Args) -> Result<Self> {
        let threads = args.value("--threads", if experiment == "single" { 64 } else { 1 })?;
        let cpu = bench::cpu(args.optional("--cpu")?, threads)?;
        let instances = args.value("--instances", if experiment == "single" { 1 } else { 256 })?;
        let wiring = args.value("--wiring", "packed".to_string())?;
        let pcs = args.value(
            "--pcs",
            if matches!(experiment, "single" | "multiple") {
                "fri".to_string()
            } else {
                "native".to_string()
            },
        )?;
        let matrix = args.value("--matrix", "public".to_string())?;
        let log_n = args.value("--log-n", 30)?;
        let reps = args.value("--reps", 10)?;
        let warmups = args.value("--warmups", 1)?;
        let batches = args.value("--batches", 1)?;
        let rss_runs = args.value("--rss-runs", 3)?;
        let validate = args.flag("--validate");
        let without_binius = args.flag("--without-binius");
        let binius_bin = args
            .optional::<PathBuf>("--binius-bin")?
            .map(|p| bench::output(&p));
        let mut hash_output_dir = args.optional::<PathBuf>("--hash-output-dir")?;
        let time_bin = args.optional::<PathBuf>("--time-bin")?;
        let time_bin = if cfg!(target_os = "macos") {
            require(time_bin.is_none(), "--time-bin requires GNU time on Linux")?;
            None
        } else {
            Some(time_bin.unwrap_or_else(|| PathBuf::from("/usr/bin/time")))
        };
        let output = args.optional::<PathBuf>("--output")?;
        args.finish()?;
        let hadamard = experiment == "hadamard";
        require(
            [1, 256].contains(&instances),
            "--instances must be 1 or 256",
        )?;
        require(
            experiment != "single" || instances == 1,
            "single hash suite requires one instance",
        )?;
        require(
            experiment != "multiple" || instances == 256,
            "multiple hash suite requires 256 instances",
        )?;
        require(
            hash_output_dir.is_none() || experiment == "multiple",
            "--hash-output-dir requires the multiple hash suite",
        )?;
        require(
            reps > 0 && batches > 0 && rss_runs > 0 && (14..=30).contains(&log_n),
            "need positive repetitions, batches, RSS runs and log-n in 14..30",
        )?;
        require(
            !hadamard || (warmups == 1 && !validate),
            "Hadamard requires one warmup and has its own verification",
        )?;
        require(
            hadamard || (binius_bin.is_none() && !without_binius),
            "Binius options require binary_hadamard",
        )?;
        require(
            !(without_binius && binius_bin.is_some()),
            "choose --without-binius or --binius-bin",
        )?;
        require(
            wiring == "packed" || (wiring == "public" && !hadamard && instances == 1),
            "public wiring requires a single hash instance",
        )?;
        require(
            pcs == "native" || (pcs == "fri" && !hadamard && wiring == "packed"),
            "FRI requires a packed hash experiment",
        )?;
        require(
            matrix == "public"
                || (matrix == "lookup" && pcs == "fri" && instances == 256 && !hadamard),
            "matrix lookup requires a 256-instance FRI hash experiment",
        )?;
        require(
            !matches!(experiment, "single" | "multiple") || pcs == "fri",
            "hash suites require --pcs fri",
        )?;
        if experiment == "multiple" {
            let default = if matrix == "lookup" {
                "target/paper-results"
            } else {
                PAPER_RESULTS
            };
            hash_output_dir = Some(bench::output(
                &hash_output_dir.unwrap_or(PathBuf::from(default)),
            ));
        }
        if matrix == "lookup" {
            require(
                hash_output_dir
                    .as_ref()
                    .is_none_or(|dir| !is_published_dir(dir)),
                "lookup logs need a separate output directory",
            )?;
        }
        let default_output = match experiment {
            "hadamard" => format!("{PAPER_RESULTS}/compare_hadamard_2_{log_n}.log"),
            "multiple" if matrix == "lookup" => {
                "target/paper-results/multiple-hash-fri-lookup-vs-flock.log".into()
            }
            "multiple" => "target/paper-results/multiple-hash-fri-vs-flock.log".into(),
            "single" => "target/paper-results/single-hash-fri-vs-flock.log".into(),
            hash if matrix == "lookup" => {
                format!("target/paper-results/e2e_flock_{hash}_lookup.log")
            }
            hash if pcs == "fri" && instances == 1 => {
                format!("target/paper-results/single-{hash}-fri-vs-flock.log")
            }
            hash if instances == 256 => format!("{PAPER_RESULTS}/e2e_flock_{hash}.log"),
            hash if wiring == "public" => {
                format!("target/paper-results/single_hash_{hash}_public_wiring_compare.log")
            }
            hash => format!("target/paper-results/single_hash_{hash}_compare.log"),
        };
        let output = bench::output(&output.unwrap_or(PathBuf::from(default_output)));
        require(
            output.extension().is_some_and(|ext| ext == "log"),
            "--output must end in .log",
        )?;
        if output.parent().is_some_and(is_published_dir) && (pcs == "fri" || matrix == "lookup") {
            require(
                matrix == "public"
                    && instances == 256
                    && HASHES.contains(&experiment)
                    && output
                        .file_name()
                        .is_some_and(|name| name == format!("e2e_flock_{experiment}.log").as_str()),
                "only matching public-matrix hash results can use the published result directory",
            )?;
        }
        Ok(Self {
            experiment,
            instances,
            threads,
            cpu,
            log_n,
            reps,
            warmups,
            batches,
            rss_runs,
            wiring,
            pcs,
            matrix,
            validate,
            output,
            hash_output_dir,
            time_bin,
            binius_bin,
            without_binius,
        })
    }

    fn verify_threads(&self) -> usize {
        if self.instances == 1 || self.pcs == "fri" {
            1
        } else {
            self.threads
        }
    }
}

fn is_published_dir(path: &Path) -> bool {
    let root = bench::root();
    path == root.join(PAPER_RESULTS)
        || path.canonicalize().is_ok_and(|path| {
            root.canonicalize()
                .is_ok_and(|root| path == root || path == root.join(PAPER_RESULTS))
        })
}

fn field_eq(value: &Value, key: &str, expected: Value) -> Result<()> {
    require(
        value[key] == expected,
        format!(
            "worker {key} mismatch: expected {expected}, got {}",
            value[key]
        ),
    )
}

fn valid_digest(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        text.len() == 64
            && text
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

fn value_array(value: &Value, key: &str) -> Result<Vec<Value>> {
    value[key]
        .as_array()
        .cloned()
        .ok_or_else(|| format!("missing {key} records").into())
}

fn verify_fri_oracle(oracle: &Value, profile: &Value, expected: Option<u64>) -> Result<()> {
    let words = oracle["words"]
        .as_u64()
        .filter(|n| n.is_power_of_two())
        .ok_or("invalid FRI word count")?;
    require(
        expected.is_none_or(|n| n == words)
            && oracle["log_words"] == words.ilog2()
            && oracle["native_queries"] == profile["native_queries"]
            && oracle["log_inv_rate"] == profile["log_inv_rate"],
        "inconsistent FRI oracle parameters",
    )
}

fn verify_fri(meta: &Value, o: &Options, system: &str) -> Result<()> {
    if o.pcs != "fri" {
        return Ok(());
    }
    let single = o.instances == 1;
    field_eq(
        meta,
        "instance_mode",
        json!(if single { "single" } else { "multiple" }),
    )?;
    field_eq(meta, "verifier_threads", json!(1))?;
    field_eq(
        meta,
        "pcs_backend",
        json!(if system == "mikros" { FRI } else { LIGERITO }),
    )?;
    let lookup = o.matrix == "lookup";
    if system == "flock" {
        if lookup {
            require(
                matches!(
                    meta["matrix_representation"].as_str(),
                    Some("public_csc" | "native_compact_walker")
                ),
                "FLOCK requires public matrices",
            )?;
        }
        return Ok(());
    }
    let protocol = &meta[if single {
        "single_plonk"
    } else {
        "multiple_r1cs"
    }];
    field_eq(protocol, "pcs_backend", json!(FRI))?;
    field_eq(protocol, "pcs_complete", json!(true))?;
    field_eq(
        protocol,
        "pcs_claims",
        json!(if single {
            2
        } else if lookup {
            5
        } else {
            1
        }),
    )?;
    let words = protocol["witness_words"]
        .as_u64()
        .ok_or("missing FRI witness word count")?;
    if single {
        field_eq(meta, "arithmetization", json!("binary PLONK"))?;
        field_eq(meta, "mikros_wiring", json!("packed"))?;
    } else {
        field_eq(meta, "arithmetization", json!("binary packed R1CS"))?;
        field_eq(protocol, "instances", json!(256))?;
        field_eq(protocol, "packed_groups", json!(2))?;
        field_eq(protocol, "instance_packing_width", json!(128))?;
        field_eq(protocol, "gate_hadamard_invocations", json!(2))?;
        field_eq(protocol, "permutation_proof", json!(false))?;
        field_eq(meta, "r1cs_c_identity", json!(true))?;
        let log = meta["r1cs_k_log"]
            .as_u64()
            .filter(|log| (7..=24).contains(log))
            .ok_or("invalid R1CS capacity")?;
        require(words == 2 << log, "packed R1CS witness capacity mismatch")?;
    }
    let profile = &protocol["pcs_profile"];
    let log = profile["log_inv_rate"]
        .as_u64()
        .filter(|n| *n <= 30)
        .ok_or("invalid FRI rate")?;
    require(
        profile["field_bits"] == 128
            && profile["packed_word_bits"] == 128
            && profile["zero_knowledge"] == false
            && profile["protocol"] == "BaseFold MLE-check + additive FRI"
            && profile["rate"].as_f64() == Some(1.0 / (1u64 << log) as f64)
            && profile["native_queries"].as_u64().is_some_and(|n| n > 0)
            && profile["query_security_bits"]
                .as_u64()
                .is_some_and(|n| n > 0)
            && profile["query_security_scope"]
                == "FRI query phase only; excludes folding and other protocol errors",
        "invalid FRI protocol profile",
    )?;
    verify_fri_oracle(&protocol["witness_pcs_params"], profile, Some(words))?;
    if single {
        verify_fri_oracle(
            &protocol["public_pcs_params"],
            profile,
            Some(
                protocol["public_table_words"]
                    .as_u64()
                    .ok_or("missing FRI public table words")?,
            ),
        )?;
    }
    if lookup {
        field_eq(
            meta,
            "matrix_representation",
            json!("preprocessed_binary_coo"),
        )?;
        field_eq(
            protocol,
            "matrix_authentication",
            json!("committed Spartan-style sparse lookup for A/B; C=I"),
        )?;
        for carrier in ["matrix_static_pcs_params", "matrix_read_pcs_params"] {
            let params = value_array(protocol, carrier)?;
            require(params.len() == 2, "missing sparse matrix FRI oracles")?;
            for params in params {
                verify_fri_oracle(&params, profile, None)?;
            }
        }
    }
    Ok(())
}

struct Session<'a> {
    options: &'a Options,
    executable: &'a Path,
    directory: PathBuf,
    commands: Vec<Value>,
}

impl Session<'_> {
    fn run(
        &mut self,
        label: &str,
        executable: &Path,
        args: Vec<String>,
    ) -> Result<bench::RawMeasurement> {
        let o = self.options;
        let measure = Run {
            directory: &self.directory,
            label,
            cpu: o.cpu,
            threads: o.threads,
            time_bin: o.time_bin.as_deref(),
        };
        let mut command = measure.command(executable, &args);
        command.env("FLOCK_VERIFY_THREADS", o.verify_threads().to_string());
        let argv: Vec<_> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        self.commands.push(json!({"name": label, "command": argv}));
        bench::write_json(&measure.path("command.json"), &json!(argv))?;
        eprintln!("[{}] {label}", o.experiment);
        measure.run_raw_measured(command)
    }

    fn hash(&mut self, hash: &str, system: &str, batch: usize, validate: bool) -> Result<Value> {
        let o = self.options;
        let (reps, warmups) = if validate {
            (1, 0)
        } else {
            (o.reps, o.warmups)
        };
        let name = if validate {
            format!("{system}-validation")
        } else {
            format!("{system}-{batch}")
        };
        let mut args = vec!["--worker".into()];
        for (name, value) in [
            ("--hash", hash.into()),
            ("--system", system.into()),
            ("--instances", o.instances.to_string()),
            ("--skip", "7".into()),
            ("--threads", o.threads.to_string()),
            ("--reps", reps.to_string()),
            ("--warmups", warmups.to_string()),
        ] {
            args.extend([name.into(), value]);
        }
        if validate {
            args.push("--tamper".into());
        }
        if system == "mikros" {
            if o.instances == 1 {
                args.extend(["--wiring".into(), o.wiring.clone()]);
            }
            if o.pcs == "fri" {
                args.extend(["--pcs".into(), o.pcs.clone()]);
            }
            if o.matrix == "lookup" {
                args.extend(["--matrix".into(), o.matrix.clone()]);
            }
        }
        let measured = self.run(&name, self.executable, args)?;
        let records = bench::parse_jsonl(&measured.stdout)?;
        let (meta, rest) = records.split_first().ok_or("missing hash metadata")?;
        for (key, value) in [
            ("record", json!("metadata")),
            ("system", json!(system)),
            ("hash", json!(hash)),
            ("instances", json!(o.instances)),
            ("threads", json!(o.threads)),
            ("all_core_threads", json!(o.threads)),
            ("baseline_skip", json!(7)),
            ("univariate_skip", json!(7)),
        ] {
            field_eq(meta, key, value)?;
        }
        if system == "mikros" && o.instances == 1 {
            field_eq(meta, "mikros_wiring", json!(o.wiring))?;
        }
        require(
            DIGESTS.iter().all(|key| valid_digest(&meta[key])),
            "invalid fixture metadata",
        )?;
        verify_fri(meta, o, system)?;
        let (rows, negatives): (Vec<_>, Vec<_>) =
            rest.iter().partition(|row| row["record"] == "sample");
        require(
            rows.len() == reps + warmups && negatives.len() == usize::from(validate),
            "wrong hash record count",
        )?;
        for (iteration, row) in rows.iter().enumerate() {
            field_eq(row, "iteration", json!(iteration))?;
            field_eq(row, "warmup", json!(iteration < warmups))?;
            field_eq(row, "verified", json!(true))?;
            field_eq(row, "transcript_match", json!(true))?;
            field_eq(row, "system", json!(system))?;
            field_eq(row, "hash", json!(hash))?;
            bench::number(row, "prover_ms")?;
            bench::number(row, "verify_ms")?;
            if system == "mikros" && o.matrix == "lookup" {
                let times = &row["timings"];
                field_eq(times, "pcs_complete", json!(true))?;
                field_eq(times, "pcs_claims", json!(5))?;
                field_eq(times, "inner_openings", json!(5))?;
                for (key, _) in LOOKUP_PHASES {
                    bench::number(times, key)?;
                }
            }
        }
        for row in &negatives {
            let cases = value_array(row, "cases")?;
            require(
                row["record"] == "negative_tests"
                    && !cases.is_empty()
                    && row["rejected"] == cases.len(),
                "hash tamper validation did not complete",
            )?;
        }
        Ok(
            json!({"metadata": meta, "samples": rows, "peak_rss_kib": measured.rss_kib,
            "batch": batch, "negative_tests": negatives}),
        )
    }

    fn hadamard(
        &mut self,
        label: &str,
        systems: &[&str],
        external: Option<&Path>,
        rss: bool,
    ) -> Result<Value> {
        let o = self.options;
        let output = self.directory.join(format!("{label}.json"));
        let mut args: Vec<String> = if external.is_some() {
            [
                "--log-n",
                &o.log_n.to_string(),
                "--switchover",
                "6",
                "--order",
                "high",
                "--composition",
                "native",
                "--first-round-zero",
                "yes",
            ]
            .map(str::to_string)
            .into()
        } else {
            [
                "--worker",
                "--logs",
                &o.log_n.to_string(),
                "--systems",
                &systems.join(","),
            ]
            .map(str::to_string)
            .into()
        };
        let reps = if rss { 1 } else { o.reps };
        args.extend([
            "--threads".into(),
            o.threads.to_string(),
            "--runs".into(),
            reps.to_string(),
            "--output".into(),
            output.to_string_lossy().into_owned(),
        ]);
        if rss {
            args.push("--rss".into());
        }
        self.run(label, external.unwrap_or(self.executable), args)?;
        let report: Value = serde_json::from_slice(&fs::read(output)?)?;
        let meta = &report["metadata"];
        field_eq(meta, "threads", json!(o.threads))?;
        field_eq(meta, "rayon_actual_threads", json!(o.threads))?;
        let samples = value_array(&report, "samples")?;
        let warmups = value_array(&report, "warmups")?;
        require(
            samples.len() == systems.len() * reps
                && warmups.len() == if rss { 0 } else { systems.len() },
            "wrong Hadamard sample count",
        )?;
        for system in systems {
            let sample_ids = samples
                .iter()
                .filter(|row| row["system"] == *system)
                .map(|row| row["run"].as_u64().ok_or("missing run index"))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let expected: Vec<_> = if rss {
                vec![0]
            } else {
                (1..=reps as u64).collect()
            };
            let mut sorted = sample_ids;
            sorted.sort_unstable();
            require(sorted == expected, "Hadamard sample identities changed")?;
        }
        for row in samples.iter().chain(&warmups) {
            field_eq(row, "log_n", json!(o.log_n))?;
            for check in [
                "verifier_passed",
                "transcript_matched",
                "source_claims_verified",
            ] {
                field_eq(row, check, json!(true))?;
            }
        }
        if external.is_some() {
            for (key, value) in [
                ("switchover", json!(6)),
                ("skip_rounds", json!(0)),
                ("materialization_after_round", json!(7)),
                ("field_backend", json!("aes32")),
                ("evaluation_order", json!("HighToLow")),
                ("composition_backend", json!("native")),
                ("first_round_zero", json!(true)),
                ("upstream_revision", json!(BINIUS_REV)),
                ("upstream_modified", json!(false)),
            ] {
                field_eq(meta, key, value)?;
            }
        } else {
            field_eq(meta, "flock_skip_rounds", json!(7))?;
            field_eq(meta, "kappa", json!(128))?;
        }
        Ok(report)
    }
}

fn checked_command(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    require(status.success(), format!("{command:?} failed ({status})"))
}

fn source_inventory(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, String>,
) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            source_inventory(root, &path, files)?;
        } else {
            require(
                kind.is_file(),
                format!("unexpected upstream path {}", path.display()),
            )?;
            files.insert(
                path.strip_prefix(root)?.to_string_lossy().into_owned(),
                bench::sha256(&path)?,
            );
        }
    }
    Ok(())
}

fn binius_package() -> PathBuf {
    bench::root().join("baseline/binius/binius_switchover_hadamard")
}

fn setup_binius(archive: Option<&Path>) -> Result<()> {
    use sha2::{Digest, Sha256};
    let package = binius_package();
    let receipt: Value = serde_json::from_slice(&fs::read(package.join("upstream-source.json"))?)?;
    let expected_receipt = "3f2dff62658fecd2d4f4a6177e950a219915e8220986c3ac7017133a76eb30dc";
    require(
        format!("{:x}", Sha256::digest(serde_json::to_vec(&receipt)?)) == expected_receipt,
        "Binius upstream receipt differs from the pinned source",
    )?;
    let upstream = package.join("upstream");
    let staged = if !upstream.is_dir() {
        let scratch = bench::unique_dir(&package, "upstream-setup")?;
        let downloaded = scratch.join("upstream.tar.gz");
        if archive.is_none() {
            checked_command(
                Command::new("curl")
                    .args(["-fLsS"])
                    .arg(format!(
                        "https://codeload.github.com/IrreducibleOSS/binius/tar.gz/{BINIUS_REV}"
                    ))
                    .arg("-o")
                    .arg(&downloaded),
            )?;
        }
        let archive = archive.unwrap_or(&downloaded);
        require(
            bench::sha256(archive)? == BINIUS_ARCHIVE,
            "Binius archive checksum mismatch",
        )?;
        let source = scratch.join("source");
        fs::create_dir(&source)?;
        checked_command(
            Command::new("tar")
                .args(["-xzf"])
                .arg(archive)
                .arg("--strip-components=1")
                .arg("-C")
                .arg(&source),
        )?;
        Some(source)
    } else {
        None
    };
    let source = staged.as_deref().unwrap_or(&upstream);
    let mut inventory = BTreeMap::new();
    source_inventory(source, source, &mut inventory)?;
    require(
        json!(inventory) == receipt["files_sha256"],
        "Binius source inventory or checksum mismatch",
    )?;
    if let Some(source) = staged {
        fs::rename(source, upstream)?;
    }
    eprintln!(
        "Verified original Binius {BINIUS_REV} ({} files)",
        inventory.len()
    );
    Ok(())
}

fn binius_binary(o: &Options) -> Result<Option<PathBuf>> {
    if o.without_binius {
        return Ok(None);
    }
    if let Some(path) = &o.binius_bin {
        return Ok(Some(path.canonicalize()?));
    }
    setup_binius(None)?;
    let target = bench::root().join("target/paper-binius");
    checked_command(
        Command::new("cargo")
            .current_dir(bench::root())
            .args(["build", "--release", "--locked", "--manifest-path"])
            .arg(binius_package().join("Cargo.toml"))
            .args(["--features", "aes32", "--bin", "binius-switchover-hadamard"])
            .env("CARGO_TARGET_DIR", &target)
            .stdin(Stdio::null()),
    )?;
    Ok(Some(target.join("release/binius-switchover-hadamard")))
}

fn metrics(
    rows: &[Value],
    verifier: &str,
    proof: u64,
    warmups: usize,
    rss_kib: f64,
) -> Result<Value> {
    let numbers = |key| {
        rows.iter()
            .map(|r| bench::number(r, key))
            .collect::<Result<Vec<_>>>()
    };
    Ok(
        json!({"prover_ms": bench::stats(&numbers("prover_ms")?)?, "verify_ms": bench::stats(&numbers(verifier)?)?,
        "proof_bytes": proof, "ram_mib": rss_kib / 1024., "warmup_samples": warmups}),
    )
}

fn hash_metrics(reports: &[Value], system: &str, lookup: bool) -> Result<Value> {
    let selected: Vec<_> = reports
        .iter()
        .filter(|r| r["metadata"]["system"] == system)
        .collect();
    let all: Vec<_> = selected
        .iter()
        .map(|r| value_array(r, "samples"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let rows: Vec<_> = all
        .iter()
        .filter(|r| r["warmup"] == false)
        .cloned()
        .collect();
    let rss = selected
        .iter()
        .map(|row| bench::number(row, "peak_rss_kib"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .fold(0.0, f64::max);
    let mut summary = metrics(
        &rows,
        "verify_ms",
        bench::proof_bytes(&all)?,
        all.len() - rows.len(),
        rss,
    )?;
    if lookup && system == "mikros" {
        let mut phases = serde_json::Map::new();
        for (key, _) in LOOKUP_PHASES {
            let values = rows
                .iter()
                .map(|r| bench::number(&r["timings"], key))
                .collect::<Result<Vec<_>>>()?;
            phases.insert(key.into(), bench::stats(&values)?);
        }
        let inclusive = rows
            .iter()
            .map(|r| {
                Ok(bench::number(r, "prover_ms")?
                    + bench::number(&r["timings"], "offline_static_cache_refresh_ms")?)
            })
            .collect::<Result<Vec<_>>>()?;
        phases.insert(
            "prover_with_static_refresh_ms".into(),
            bench::stats(&inclusive)?,
        );
        summary["lookup_breakdown"] = Value::Object(phases);
    }
    if all
        .iter()
        .any(|r| r["timings"]["constraint_breakdown"].is_object())
    {
        let component = |phase: &str| -> Result<Value> {
            let all_parts: Vec<_> = all
                .iter()
                .map(|r| r["timings"]["constraint_breakdown"][phase].clone())
                .collect();
            let timed: Vec<_> = rows
                .iter()
                .map(|r| r["timings"]["constraint_breakdown"][phase].clone())
                .collect();
            let measure = |key| {
                timed
                    .iter()
                    .map(|r| bench::number(r, key))
                    .collect::<Result<Vec<_>>>()
            };
            Ok(json!({"prover_ms": bench::stats(&measure("prover_ms")?)?,
                "verify_ms": bench::stats(&measure("verifier_ms")?)?,
                "proof_bytes": bench::proof_bytes(&all_parts)?}))
        };
        for row in &all {
            let parts = &row["timings"]["constraint_breakdown"];
            for (key, whole) in [
                ("prover_ms", "prover_ms"),
                ("verifier_ms", "verify_ms"),
                ("proof_bytes", "proof_bytes"),
            ] {
                let total = bench::number(row, whole)?;
                let sum = bench::number(&parts["gate"], key)?
                    + bench::number(&parts["copy"], key)?
                    + bench::number(&parts["shared"], key)?;
                require(
                    (sum - total).abs() <= 1e-9 * total.max(1.),
                    "constraint components do not sum to total",
                )?;
            }
        }
        summary["constraint_breakdown"] = json!({"gate": component("gate")?, "copy": component("copy")?,
            "shared": component("shared")?});
    }
    Ok(summary)
}

fn hadamard_metrics(
    formal: &[Value],
    cold: &[Value],
    warmups: &[Value],
    native: &str,
) -> Result<Value> {
    let for_system = |rows: &[Value]| {
        rows.iter()
            .filter(|r| r["system"] == native)
            .cloned()
            .collect::<Vec<_>>()
    };
    let (timed, rss, excluded) = (for_system(formal), for_system(cold), for_system(warmups));
    let key = if native == "binius_switchover" {
        "proof_bytes"
    } else {
        "bincode_bytes"
    };
    let size = timed
        .first()
        .and_then(|r| r[key].as_u64())
        .filter(|n| *n > 0)
        .ok_or("missing Hadamard proof size")?;
    require(
        timed
            .iter()
            .chain(&rss)
            .chain(&excluded)
            .all(|r| r[key] == size),
        "Hadamard proof sizes differ",
    )?;
    let peaks = rss
        .iter()
        .map(|r| bench::number(r, "vm_hwm_after_prove_kib"))
        .collect::<Result<Vec<_>>>()?;
    metrics(
        &timed,
        "verifier_ms",
        size,
        excluded.len(),
        bench::median(&peaks)?,
    )
}

fn report_base(session: &Session, experiment: &str, output: &Path, binaries: Value) -> Value {
    let o = session.options;
    json!({"schema_version": 2, "experiment": experiment, "threads": o.threads, "instances": o.instances,
        "mikros_wiring": (o.instances == 1 && experiment != "hadamard").then_some(&o.wiring),
        "mikros_pcs": o.pcs, "mikros_matrix": o.matrix, "log_n": o.log_n, "flock_skip": 7, "mikros_kappa": 128,
        "reps": o.reps, "warmups": o.warmups, "batches": o.batches, "rss_runs": o.rss_runs, "cpu_affinity": o.cpu,
        "raw_data": output.with_extension("json"), "raw_directory": session.directory,
        "platform": std::env::consts::OS,
        "binary_sha256": binaries, "commands": session.commands,
        "environment": {"RAYON_NUM_THREADS": o.threads.to_string(), "FLOCK_VERIFY_THREADS": o.verify_threads().to_string(),
            "FLOCK_PCS_PACKED_DIRECT": "1", "FLOCK_WP_UNINIT": "1"}})
}

fn collect_hash(mut session: Session, hash: &str, output: &Path) -> Result<Value> {
    let o = session.options;
    let mut validations = Vec::new();
    let mut formal = Vec::new();
    if o.validate {
        for system in SYSTEMS {
            validations.push(session.hash(hash, system, 0, true)?);
        }
    }
    for batch in 0..o.batches {
        let order = if batch % 2 == 0 {
            SYSTEMS
        } else {
            ["flock", "mikros"]
        };
        for system in order {
            formal.push(session.hash(hash, system, batch, false)?);
        }
    }
    let first = &formal[0]["metadata"];
    require(
        formal
            .iter()
            .chain(&validations)
            .all(|r| DIGESTS.iter().all(|key| r["metadata"][key] == first[key])),
        "hash systems disagree on the public statement or witness",
    )?;
    let binaries =
        json!({session.executable.to_string_lossy().as_ref(): bench::sha256(session.executable)?});
    let mut doc = report_base(&session, hash, output, binaries);
    let lookup = o.matrix == "lookup";
    doc["systems"] = json!({"mikros": hash_metrics(&formal, "mikros", lookup)?,
        "flock": hash_metrics(&formal, "flock", false)?});
    doc["measurement_scope"] = json!({
        "prover": "Online conversion, commitment, reductions, grinding and PCS openings. Offline setup and prepared-input clone excluded.",
        "verifier": "Complete verification, including matrix, public I/O and PCS checks.",
        "ram": format!("Maximum whole-process peak RSS measured by {}, including setup through verification.",
            if cfg!(target_os = "macos") { "macOS wait4" } else { "GNU time" }),
        "sampling": format!("{} timed proofs after {} warmups in each of {} process(es) per system", o.reps, o.warmups, o.batches),
    });
    let per_system = json!({"measured_proofs": o.reps * o.batches, "excluded_warmups": o.warmups * o.batches,
        "fresh_ram_proofs": 0, "ram_reuses_measured_proof": true});
    doc["measurement_plan"] = json!({"mikros": per_system, "flock": per_system});
    let rejected = validations
        .iter()
        .map(|r| r["negative_tests"][0]["rejected"].as_u64().unwrap_or(0))
        .sum::<u64>();
    doc["validation"] = if o.validate {
        json!({"rejected_mutations": rejected})
    } else {
        Value::Null
    };
    doc["raw_reports"] = json!(formal);
    doc["cold_ram_reports"] = json!([]);
    doc["validation_reports"] = json!(validations);
    Ok(doc)
}

fn collect_hadamard(mut session: Session) -> Result<Value> {
    let o = session.options;
    let binius = binius_binary(o)?;
    let names = ["pairreuse", "flock128"];
    let mut formal = vec![session.hadamard("formal-mikros-flock", &names, None, false)?];
    let mut cold = Vec::new();
    let mut binaries = BTreeMap::from([(session.executable, bench::sha256(session.executable)?)]);
    if let Some(binius) = binius.as_deref() {
        let report =
            session.hadamard("formal-binius", &["binius_switchover"], Some(binius), true)?;
        formal.push(report.clone());
        cold.push(report);
        binaries.insert(binius, bench::sha256(binius)?);
    }
    for batch in 0..o.rss_runs {
        for system in names {
            cold.push(session.hadamard(&format!("rss-{system}-{batch}"), &[system], None, true)?);
        }
    }
    let flatten = |reports: &[Value], key| -> Result<Vec<Value>> {
        Ok(reports
            .iter()
            .map(|r| value_array(r, key))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect())
    };
    let (timing, rss, warmups) = (
        flatten(&formal, "samples")?,
        flatten(&cold, "samples")?,
        flatten(&formal, "warmups")?,
    );
    let mut identities = BTreeMap::new();
    for row in timing.iter().chain(&warmups).chain(&rss) {
        let run = row["run"].as_u64().ok_or("missing Hadamard run")?;
        let input = row["input_digest"]
            .as_str()
            .ok_or("missing Hadamard input digest")?;
        require(
            *identities.entry(run).or_insert(input) == input,
            "Hadamard inputs differ between systems",
        )?;
    }
    let mut doc = report_base(&session, "hadamard", &o.output, json!(binaries));
    doc["systems"] = json!({"mikros": hadamard_metrics(&timing, &rss, &warmups, "pairreuse")?,
        "flock": hadamard_metrics(&timing, &rss, &warmups, "flock128")?});
    let plan = json!({"measured_proofs": o.reps, "excluded_warmups": 1,
        "fresh_ram_proofs": o.rss_runs, "ram_reuses_measured_proof": false});
    doc["measurement_plan"] = json!({"mikros": plan, "flock": plan});
    if binius.is_some() {
        doc["systems"]["binius"] = hadamard_metrics(&timing, &rss, &warmups, "binius_switchover")?;
        doc["measurement_plan"]["binius"] = json!({"measured_proofs": 1, "excluded_warmups": 0,
            "fresh_ram_proofs": 0, "ram_reuses_measured_proof": true});
    }
    doc["measurement_scope"] = json!({
        "prover": "PIOP reduction only, excluding preparation, serialization, source checks and PCS.",
        "verifier": "Reduction replay only. Binius switchover 6 uses seven small-field folds and keeps every sumcheck round.",
        "ram": format!("Median of {} cold VmHWM readings immediately after proving for Mikros and FLOCK. Binius uses its single cold proof.", o.rss_runs),
        "sampling": format!("{} timed proofs after one warmup for Mikros and FLOCK. One cold proof for Binius.", o.reps),
    });
    doc["raw_reports"] = json!(formal);
    doc["cold_ram_reports"] = json!(cold);
    doc["validation_reports"] = json!([]);
    doc["validation"] = Value::Null;
    Ok(doc)
}

fn display_path(value: &Value) -> String {
    let path = Path::new(value.as_str().unwrap_or(""));
    path.strip_prefix(bench::root())
        .unwrap_or(path)
        .display()
        .to_string()
}

fn render(doc: &Value) -> Result<String> {
    let hadamard = doc["experiment"] == "hadamard";
    let mut text = if hadamard {
        format!(
            "Binary Hadamard | N = 2^{} | {} thread(s)\n",
            doc["log_n"], doc["threads"]
        )
    } else {
        format!(
            "{} end-to-end | {} instances | {} thread(s)\n",
            doc["experiment"].as_str().unwrap_or("").to_uppercase(),
            doc["instances"],
            doc["threads"]
        )
    };
    if doc["mikros_pcs"] == "fri" {
        text.push_str("Mikros additive FRI over F2^128 and FLOCK native Ligerito Fast.\n");
    }
    text.push_str("\nSystem                Prover (ms)   Verifier (ms)   Proof (KiB)     RAM (MiB)   Samples\n");
    text.push_str(
        "--------------------------------------------------------------------------------------\n",
    );
    for (system, name) in [
        ("mikros", "Mikros"),
        ("flock", "FLOCK skip-7"),
        ("binius", "Binius SFF"),
    ] {
        let row = &doc["systems"][system];
        if row.is_null() {
            continue;
        }
        let samples = row["prover_ms"]["count"]
            .as_u64()
            .ok_or("invalid prover sample count")?;
        writeln!(
            text,
            "{name:<21}{:>12.3}{:>16.3}{:>14.3}{:>14.2}{samples:>10}",
            bench::number(&row["prover_ms"], "median")?,
            bench::number(&row["verify_ms"], "median")?,
            bench::number(row, "proof_bytes")? / 1024.,
            bench::number(row, "ram_mib")?,
        )?;
    }
    let ratio = bench::number(&doc["systems"]["flock"]["prover_ms"], "median")?
        / bench::number(&doc["systems"]["mikros"]["prover_ms"], "median")?;
    writeln!(text, "\nFLOCK/Mikros prover time: {ratio:.3}x")?;
    if let Some(phases) = doc["systems"]["mikros"]["lookup_breakdown"].as_object() {
        text.push_str("\nMikros sparse matrix phases (ms)\n");
        for (key, label) in LOOKUP_PHASES {
            writeln!(
                text,
                "{label:<54} {:>10.3}",
                bench::number(&phases[key], "median")?
            )?;
        }
    }
    for (key, value) in doc["measurement_scope"]
        .as_object()
        .ok_or("missing measurement scope")?
    {
        writeln!(text, "{}. {}", key, value.as_str().ok_or("invalid scope")?)?;
    }
    if !doc["validation"].is_null() {
        writeln!(
            text,
            "Rejected mutations: {}",
            doc["validation"]["rejected_mutations"]
        )?;
    }
    writeln!(
        text,
        "Worker CPU affinity: {}\nRaw data: {}\n",
        doc["cpu_affinity"],
        display_path(&doc["raw_data"])
    )?;
    Ok(text)
}

fn publish(doc: &Value, path: &Path, folder: &Path, text: &str) -> Result<()> {
    for destination in [path.to_path_buf(), path.with_extension("json")] {
        if destination.is_file() {
            let suffix = destination.extension().ok_or("report has no extension")?;
            fs::copy(
                &destination,
                folder.join(Path::new("previous").with_extension(suffix)),
            )?;
        }
    }
    bench::write_json(&path.with_extension("json"), doc)?;
    bench::write(path, text)?;
    bench::write_json(
        &folder.join("status.json"),
        &json!({"state": "complete", "log": path, "raw_data": path.with_extension("json")}),
    )
}

pub fn run(experiment: &'static str, arguments: Vec<String>, worker: &Path) -> Result<()> {
    let mut args = Args::new(arguments);
    if args.flag("--help") {
        println!(
            "cargo bench -p mikros --bench <experiment> -- [--threads N] [--cpu ID] [--reps N] [--output PATH.log]"
        );
        if experiment == "hadamard" {
            println!(
                "  --log-n N --rss-runs N --without-binius --binius-bin PATH --setup-binius [--archive PATH]"
            );
        } else {
            println!(
                "  --pcs native|fri --matrix public|lookup --instances 1|256 --wiring packed|public --warmups N --batches N --validate --hash-output-dir DIR"
            );
        }
        return Ok(());
    }
    if experiment == "hadamard" && args.flag("--setup-binius") {
        let archive = args
            .optional::<PathBuf>("--archive")?
            .map(|p| bench::output(&p));
        args.finish()?;
        return setup_binius(archive.as_deref());
    }
    let options = Options::parse(experiment, args)?;
    if let Some(time_bin) = &options.time_bin {
        let version = Command::new(time_bin).arg("--version").output()?;
        require(
            version.status.success() && String::from_utf8_lossy(&version.stdout).contains("GNU"),
            "--time-bin must be GNU time",
        )?;
    }
    let folder = bench::unique_dir(&bench::root().join("target/paper-results"), experiment)?;
    let make_session = |directory| Session {
        options: &options,
        executable: worker,
        directory,
        commands: Vec::new(),
    };
    let result: Result<()> = (|| {
        if matches!(experiment, "single" | "multiple") {
            let mut hashes = serde_json::Map::new();
            let mut rendered = String::new();
            for hash in HASHES {
                let directory = folder.join(hash);
                fs::create_dir(&directory)?;
                let suffix = if options.matrix == "lookup" {
                    "_lookup"
                } else {
                    ""
                };
                let path = match &options.hash_output_dir {
                    Some(output) => output.join(format!("e2e_flock_{hash}{suffix}.log")),
                    None => directory.join(format!("{hash}.log")),
                };
                let doc = collect_hash(make_session(directory), hash, &path)?;
                hashes.insert(hash.into(), doc);
            }
            for hash in HASHES {
                let doc = &hashes[hash];
                let path =
                    PathBuf::from(doc["raw_data"].as_str().ok_or("missing hash output path")?)
                        .with_extension("log");
                let text = render(doc)?;
                publish(
                    doc,
                    &path,
                    Path::new(
                        doc["raw_directory"]
                            .as_str()
                            .ok_or("missing hash run directory")?,
                    ),
                    &text,
                )?;
                rendered.push_str(&text);
            }
            let session = make_session(folder.clone());
            let mut doc = report_base(&session, experiment, &options.output, json!({}));
            doc["hashes"] = Value::Object(hashes);
            publish(&doc, &options.output, &folder, &rendered)?;
            print!("{rendered}");
        } else {
            let session = make_session(folder.clone());
            let doc = if experiment == "hadamard" {
                collect_hadamard(session)?
            } else {
                collect_hash(session, experiment, &options.output)?
            };
            let text = render(&doc)?;
            publish(&doc, &options.output, &folder, &text)?;
            print!("{text}");
        }
        println!("Log: {}", options.output.display());
        Ok(())
    })();
    if let Err(error) = &result {
        bench::write_json(
            &folder.join("status.json"),
            &json!({"state":"failed", "error":error.to_string()}),
        )?;
    }
    result
}
