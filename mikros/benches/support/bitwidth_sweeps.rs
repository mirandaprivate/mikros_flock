//! Checkpointed sweeps for the native-PCS PLONK grid and FRI instance comparison.

#[path = "sweep_process.rs"]
mod process;

use crate::{
    bench::{self, Args, Result},
    circuit_driver::{self, SamplePlan, expected_pcs_params, packing_geometry},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const WIDTHS: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sweep {
    Sizes,
    Instances,
}

impl Sweep {
    fn name(self) -> &'static str {
        match self {
            Self::Sizes => "plonk-bitwidth-sweep",
            Self::Instances => "bitwidth-instances",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Branch {
    Single,
    Multiple,
}

impl Branch {
    fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Multiple => "multiple",
        }
    }

    fn instances(self) -> usize {
        match self {
            Self::Single => 1,
            Self::Multiple => 256,
        }
    }

    fn arithmetization(self) -> &'static str {
        match self {
            Self::Single => "PLONK",
            Self::Multiple => "Packed R1CS",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Running,
    Ok,
    MemorySkipped,
    PcsUnsupported,
    Guarded,
    Error,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::MemorySkipped => "memory_skipped",
            Self::PcsUnsupported => "pcs_unsupported",
            Self::Guarded => "guarded",
            Self::Error => "error",
        }
    }
}

#[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
struct Metrics {
    prover_ms: Option<f64>,
    verify_ms: Option<f64>,
    proof_bytes: Option<f64>,
    ram_mib: Option<f64>,
}

impl Metrics {
    fn from_summary(summary: &Value) -> Result<Self> {
        let proof = summary["proof_bytes"]
            .as_f64()
            .or_else(|| summary["proof_bytes"]["median"].as_f64())
            .ok_or("missing proof size")?;
        Ok(Self {
            prover_ms: Some(bench::number(&summary["prover_ms"], "median")?),
            verify_ms: Some(bench::number(&summary["verify_ms"], "median")?),
            proof_bytes: Some(proof),
            ram_mib: Some(bench::number(summary, "ram_mib")?),
        })
    }

    fn cells(&self) -> [String; 4] {
        [
            self.prover_ms
                .map_or_else(String::new, |v| format!("{v:.3}")),
            self.verify_ms
                .map_or_else(String::new, |v| format!("{v:.3}")),
            self.proof_bytes
                .map_or_else(String::new, |v| format!("{v:.0}")),
            self.ram_mib.map_or_else(String::new, |v| format!("{v:.2}")),
        ]
    }
}

#[derive(Serialize, Deserialize)]
struct Case {
    case_id: String,
    #[serde(rename = "case")]
    branch: Branch,
    instances: usize,
    arithmetization: String,
    log_n: usize,
    value_bits: usize,
    kappa: usize,
    gates_per_instance: usize,
    total_gates: usize,
    geometry: Value,
    memory_estimate: Value,
    status: Status,
    reason: Option<String>,
    available_gib: Option<f64>,
    metrics: Metrics,
    report: Option<Value>,
    summary: Option<Value>,
    raw_directory: Option<PathBuf>,
    raw_sha256: BTreeMap<String, String>,
    attempts: Vec<Value>,
    active_pid: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    schema_version: u32,
    experiment: String,
    config: Value,
    identity: Value,
    created_at: u64,
    updated_at: u64,
    revision: u64,
    completed: bool,
    cases: Vec<Case>,
}

struct Options {
    sweep: Sweep,
    log_ns: Vec<usize>,
    widths: Vec<usize>,
    threads: usize,
    reps: usize,
    warmups: usize,
    seed: u64,
    cpu: Option<usize>,
    time_bin: PathBuf,
    out: PathBuf,
    memory_budget_gib: Option<f64>,
    reserve_gib: f64,
    poll_seconds: f64,
    resume: bool,
}

fn integer_grid(text: &str, valid: impl Fn(usize) -> bool) -> Result<Vec<usize>> {
    let mut values = text
        .split(',')
        .map(str::parse::<usize>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    values.sort_unstable();
    bench::require(
        !values.is_empty()
            && values.iter().copied().all(valid)
            && values.windows(2).all(|pair| pair[0] != pair[1]),
        "grid must list distinct supported integers",
    )?;
    Ok(values)
}

impl Options {
    fn new(sweep: Sweep, args: Vec<String>) -> Result<Option<Self>> {
        let mut args = Args::new(args);
        if args.flag("--help") || args.flag("-h") {
            let sizes = if sweep == Sweep::Sizes {
                "--log-ns 20,22,24,26,28,30"
            } else {
                "--log-n 20"
            };
            println!(
                "cargo bench -p mikros --bench {} -- [{sizes}] [--bits 1,2,4,8,16,32,64,128]\n  --threads N --reps N --warmups N --seed N --cpu N\n  --memory-budget-gib N --reserve-gib N --poll-seconds N --time-bin PATH\n  --out DIRECTORY --resume",
                sweep.name().replace('-', "_")
            );
            return Ok(None);
        }
        let batch = sweep == Sweep::Instances;
        let log_ns = if batch {
            vec![args.value("--log-n", 20usize)?]
        } else {
            integer_grid(
                &args.value("--log-ns", "20,22,24,26,28,30".to_owned())?,
                |n| (14..=30).contains(&n),
            )?
        };
        let widths = integer_grid(
            &args.value("--bits", "1,2,4,8,16,32,64,128".to_owned())?,
            |b| WIDTHS.contains(&b),
        )?;
        let threads = args.value("--threads", if batch { 1 } else { 64 })?;
        let reps = args.value("--reps", 1)?;
        let warmups = args.value("--warmups", 0)?;
        let seed = args.value("--seed", 97)?;
        let requested_cpu = args.optional("--cpu")?;
        let time_bin = bench::output(&args.value("--time-bin", PathBuf::from("/usr/bin/time"))?);
        let default_directory = if batch {
            "bitwidth-instances-2-20"
        } else {
            "plonk-bitwidth-sweep"
        };
        let out = bench::output(&args.value(
            "--out",
            Path::new("target/paper-results").join(default_directory),
        )?);
        let memory_budget_gib = args
            .optional::<f64>("--memory-budget-gib")?
            .or(batch.then_some(300.0));
        let reserve_gib = args.value::<f64>("--reserve-gib", if batch { 32.0 } else { 16.0 })?;
        let poll_seconds = args.value::<f64>("--poll-seconds", 1.0)?;
        let resume = args.flag("--resume");
        args.flag("--no-plots");
        args.finish()?;
        bench::require(
            log_ns.iter().all(|n| (14..=30).contains(n))
                && (1..=256).contains(&threads)
                && (1..=100).contains(&reps)
                && warmups <= 10,
            "invalid circuit sizes or sampling options",
        )?;
        bench::require(
            reserve_gib.is_finite()
                && reserve_gib > 0.0
                && memory_budget_gib.is_none_or(|gib| gib.is_finite() && gib > 0.0)
                && (0.1..=15.0).contains(&poll_seconds),
            "invalid memory guard options",
        )?;
        let cpu = bench::cpu(requested_cpu, threads)?;
        Ok(Some(Self {
            sweep,
            log_ns,
            widths,
            threads,
            reps,
            warmups,
            seed,
            cpu,
            time_bin,
            out,
            memory_budget_gib,
            reserve_gib,
            poll_seconds,
            resume,
        }))
    }

    fn plan(&self, log_n: usize) -> SamplePlan {
        SamplePlan {
            log_n,
            threads: self.threads,
            reps: self.reps,
            warmups: self.warmups,
            seed: self.seed,
        }
    }

    fn config(&self) -> Value {
        let mut config = json!({"bits": self.widths, "threads": self.threads, "reps": self.reps,
                                "warmups": self.warmups, "seed": self.seed,
                                "memory_budget_gib": self.memory_budget_gib, "reserve_gib": self.reserve_gib,
                                "poll_seconds": self.poll_seconds});
        match self.sweep {
            Sweep::Sizes => config["log_ns"] = json!(self.log_ns),
            Sweep::Instances => config["log_n"] = json!(self.log_ns[0]),
        }
        config
    }
}

fn timestamp_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before Unix epoch")
        .as_secs()
}

fn toml_root() -> PathBuf {
    bench::root().join("flock/crates/flock-core/configs/ligerito")
}

fn as_usize(row: &Value, key: &str) -> Result<usize> {
    Ok(usize::try_from(
        row[key].as_u64().ok_or_else(|| format!("missing {key}"))?,
    )?)
}

fn identity(options: &Options, executable: &Path) -> Result<Value> {
    let status = fs::read_to_string("/proc/self/status")?;
    let allowed = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .ok_or("missing allowed CPU mask")?
        .trim();
    let mut cpus = 0;
    for range in allowed.split(',') {
        let (lo, hi) = range.split_once('-').unwrap_or((range, range));
        cpus += hi.parse::<usize>()? - lo.parse::<usize>()? + 1;
    }
    bench::require(
        options.threads <= cpus,
        "requested threads exceed allowed CPU affinity",
    )?;
    let mut identity = json!({
         "worker_sha256": bench::sha256(executable)?,
         "time_sha256": bench::sha256(&options.time_bin)?,
         "allowed_cpus": allowed, "cpu_affinity": options.cpu,
         "worker_environment": process::worker_environment(options.threads),
    });
    if options.sweep == Sweep::Sizes {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(toml_root())? {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("invalid PCS configuration name")?;
            if name.starts_with('m') && name.ends_with("_fast.toml") {
                files.insert(name.to_owned(), bench::sha256(&path)?);
            }
        }
        identity["pcs_configs_sha256"] = json!(files);
    }
    Ok(identity)
}

fn memory_estimate(
    sweep: Sweep,
    branch: Branch,
    n: usize,
    bits: usize,
    shape: &Value,
) -> Result<Value> {
    const GIB: f64 = (1u64 << 30) as f64;
    if branch == Branch::Multiple {
        let witness = 16 * 4 * n * (2 * bits);
        return Ok(json!({"model":"packed-r1cs-fri-v1",
                         "witness_bytes": witness, "estimated_gib": (witness * 12) as f64 / GIB + 8.0}));
    }
    let public_words = as_usize(shape, "public_words")?;
    let witness_words = as_usize(shape, "witness_words")?;
    let copy = n * match as_usize(shape, "tag_bits")? {
        32 => 160,
        64 => 192,
        128 => 384,
        256 => 512,
        _ => return Err("unsupported permutation tag width".into()),
    };
    let source = 16 * (public_words + witness_words);
    if sweep == Sweep::Instances {
        return Ok(
            json!({"model": "single-plonk-fri-conservative-v1", "source_bytes": source,
                         "estimated_gib": (source * 12 + copy) as f64 / GIB + 8.0}),
        );
    }
    let mut missing = Vec::new();
    let mut merkle = 0;
    for (group, words) in [("public", public_words), ("witness", witness_words)] {
        let name = format!("m{}_fast.toml", words.ilog2() + 7);
        if toml_root().join(&name).is_file() {
            let bits = as_usize(&expected_pcs_params(words)?, "log_batch_size")?;
            merkle += 8 * 16 * words / (1usize << bits);
        } else {
            missing.push(format!("{group}: {name}"));
        }
    }
    if !missing.is_empty() {
        return Ok(
            json!({"model":"plonk-live-storage-v2", "estimated_gib":null,
                        "physical_gib":null, "missing_pcs":missing}),
        );
    }
    let physical = (16 * (3 * public_words + 4 * witness_words) + merkle + copy) as f64 / GIB;
    Ok(
        json!({"model":"plonk-live-storage-v2", "physical_gib":physical, "estimated_gib":physical+1.0}),
    )
}

fn cases(options: &Options) -> Result<Vec<Case>> {
    let mut cases = Vec::new();
    for &log_n in &options.log_ns {
        let n = 1usize << log_n;
        for &bits in &options.widths {
            let branches: &[Branch] = match options.sweep {
                Sweep::Sizes => &[Branch::Single],
                Sweep::Instances => &[Branch::Single, Branch::Multiple],
            };
            for &branch in branches {
                let case_id = match options.sweep {
                    Sweep::Sizes => format!("n{log_n}-b{bits}"),
                    Sweep::Instances => format!("{}-b{bits}", branch.name()),
                };
                let shape = if branch == Branch::Single {
                    packing_geometry(log_n, bits)
                } else {
                    Value::Null
                };
                let estimate = memory_estimate(options.sweep, branch, n, bits, &shape)?;
                cases.push(Case {
                    case_id,
                    branch,
                    instances: branch.instances(),
                    arithmetization: branch.arithmetization().into(),
                    log_n,
                    value_bits: bits,
                    kappa: 128 / bits,
                    gates_per_instance: n,
                    total_gates: n * branch.instances(),
                    geometry: shape,
                    memory_estimate: estimate,
                    status: Status::Pending,
                    reason: None,
                    available_gib: None,
                    metrics: Metrics::default(),
                    report: None,
                    summary: None,
                    raw_directory: None,
                    raw_sha256: BTreeMap::new(),
                    attempts: Vec::new(),
                    active_pid: None,
                });
            }
        }
    }
    Ok(cases)
}

fn expect(row: &Value, key: &str, expected: Value) -> Result<()> {
    bench::require(
        row.get(key) == Some(&expected),
        format!("worker {key}: expected {expected}, got {}", row[key]),
    )
}

fn verify_fri_shape(meta: &Value, options: &Options, case: &Case) -> Result<()> {
    for (key, value) in [
        ("type", json!("metadata")),
        ("system", json!("mikros")),
        ("instances", json!(case.instances)),
        ("log_gates", json!(case.log_n)),
        ("gates_per_instance", json!(case.gates_per_instance)),
        ("total_gates", json!(case.total_gates)),
        ("kappa", json!(case.kappa)),
        ("value_bits", json!(case.value_bits)),
        ("threads", json!(options.threads)),
        ("seed", json!(options.seed)),
        ("repetitions", json!(options.reps)),
        ("warmups", json!(options.warmups)),
        ("pcs_backend", json!("Additive FRI F128 equality")),
    ] {
        expect(meta, key, value)?;
    }
    for (key, value) in [
        ("field_bits", json!(128)),
        ("packed_word_bits", json!(128)),
        ("rate", json!(0.5)),
        ("native_queries", json!(241)),
    ] {
        expect(&meta["pcs_profile"], key, value)?;
    }
    match case.branch {
        Branch::Single => {
            expect(meta, "arithmetization", json!("PLONK"))?;
            expect(meta, "permutation_proof", json!(true))?;
            for (key, val) in case.geometry.as_object().ok_or("missing PLONK geometry")? {
                expect(meta, key, val.clone())?;
            }
        }
        Branch::Multiple => {
            bench::require(
                matches!(
                    meta["arithmetization"].as_str(),
                    Some("Packed R1CS" | "R1CS")
                ),
                "expected Packed R1CS",
            )?;
            for (key, value) in [
                ("r1cs_rows", json!(4 * case.gates_per_instance)),
                ("instance_packing_width", json!(case.kappa)),
                ("packed_groups", json!(2 * case.value_bits)),
                (
                    "witness_words",
                    json!(4 * case.gates_per_instance * 2 * case.value_bits),
                ),
                ("public_words", json!(0)),
                ("permutation_proof", json!(false)),
            ] {
                expect(meta, key, value)?;
            }
            let matrix = meta["matrix_authentication"]
                .as_str()
                .ok_or("missing matrix authentication")?;
            bench::require(
                matrix.contains("public") && matrix.contains("C=I"),
                "batch must use public matrices with C=I",
            )?;
        }
    }
    Ok(())
}

fn parse_case(directory: &Path, options: &Options, case: &Case) -> Result<(Value, Value)> {
    let (records, rss) = process::read_measurement(directory)?;
    if options.sweep == Sweep::Sizes {
        let report = circuit_driver::parse_width_worker(
            records,
            &options.plan(case.log_n),
            case.value_bits,
            rss,
        )?;
        let summary = circuit_driver::width_summary(&report)?;
        return Ok((report, summary));
    }
    let (meta, rows) = records.split_first().ok_or("missing worker records")?;
    verify_fri_shape(meta, options, case)?;
    bench::require(
        rows.len() == options.reps + options.warmups,
        "worker sample count mismatch",
    )?;
    let mut prover = Vec::new();
    let mut verifier = Vec::new();
    let mut sizes = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let warmup = i < options.warmups;
        let repetition = if warmup { i } else { i - options.warmups };
        for (key, value) in [
            ("type", json!("sample")),
            ("value_bits", json!(case.value_bits)),
            ("warmup", json!(warmup)),
            ("repetition", json!(repetition)),
            ("verified", json!(true)),
            ("transcript_match", json!(true)),
            ("pcs_complete", json!(true)),
        ] {
            expect(row, key, value)?;
        }
        for key in [
            "instances",
            "log_gates",
            "gates_per_instance",
            "total_gates",
            "threads",
            "seed",
        ] {
            if row.get(key).is_some() {
                expect(row, key, meta[key].clone())?;
            }
        }
        let proof = row["proof_bytes"]
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or("missing positive proof bytes")?;
        let verify = bench::number(row, "verify_ms")?;
        let prove = bench::number(&row["times"], "prover_ms")?;
        bench::require(
            verify > 0.0 && prove > 0.0 && bench::number(row, "peak_rss_kib")? > 0.0,
            "missing measured time or RSS",
        )?;
        let times = row["times"].as_object().ok_or("missing prover times")?;
        for key in times.keys().filter(|name| name.ends_with("_ms")) {
            bench::number(&row["times"], key)?;
        }
        if row["times"].get("pcs_claims").is_some() {
            expect(
                &row["times"],
                "pcs_claims",
                json!(if case.branch == Branch::Single { 2 } else { 1 }),
            )?;
        }
        if case.branch == Branch::Single {
            expect(&row["times"], "witness_claims", json!(11))?;
            expect(
                &row["times"],
                "public_claims",
                json!(5 + 3 * (case.log_n + 2).div_ceil(case.value_bits)),
            )?;
        }
        let groups: &[&str] = if case.branch == Branch::Single {
            &["witness", "public"]
        } else {
            &["witness"]
        };
        for group in groups {
            let key = format!("{group}_pcs_proof_bytes");
            bench::require(
                row[&key].as_u64().is_some_and(|n| n > 0 && n < proof),
                format!("missing complete {group} PCS opening"),
            )?;
        }
        if !warmup {
            prover.push(prove);
            verifier.push(verify);
            sizes.push(proof as f64);
        }
    }
    Ok((
        json!({"metadata":meta, "samples":rows, "peak_rss_kib":rss}),
        json!({"prover_ms":bench::stats(&prover)?, "verify_ms":bench::stats(&verifier)?,
               "proof_bytes":bench::stats(&sizes)?, "ram_mib":rss as f64 / 1024.0}),
    ))
}

fn checkpoint(options: &Options, doc: &mut Checkpoint) -> Result<()> {
    doc.revision += 1;
    doc.updated_at = timestamp_seconds();
    bench::write_json(
        &options.out.join("checkpoint.json"),
        &serde_json::to_value(&*doc)?,
    )?;
    let mut csv = String::from(
        "case,instances,arithmetization,log_n,value_bits,kappa,gates_per_instance,total_gates,status,prover_ms,verify_ms,proof_bytes,ram_mib\n",
    );
    let mut text = format!(
        "{} | {} processor thread(s) | {} measured proofs and {} warmups per case\n",
        options.sweep.name(),
        options.threads,
        options.reps,
        options.warmups
    );
    text.push_str("Prover includes complete online proving and PCS openings. Peak RSS is GNU time process maximum.\nSkipped cases have blank metrics.\n\n");
    text.push_str("| Case | log2 N | Bitwidth | κ | Status | Prover (ms) | Verifier (ms) | Proof (B) | RSS (MiB) |\n");
    text.push_str("|---|---:|---:|---:|---|---:|---:|---:|---:|\n");
    for case in &doc.cases {
        let [prove, verify, proof, rss] = case.metrics.cells();
        writeln!(
            csv,
            "{},{},{},{},{},{},{},{},{},{},{},{},{}",
            case.branch.name(),
            case.instances,
            case.arithmetization,
            case.log_n,
            case.value_bits,
            case.kappa,
            case.gates_per_instance,
            case.total_gates,
            case.status.label(),
            case.metrics
                .prover_ms
                .map_or_else(String::new, |x| x.to_string()),
            case.metrics
                .verify_ms
                .map_or_else(String::new, |x| x.to_string()),
            case.metrics
                .proof_bytes
                .map_or_else(String::new, |x| x.to_string()),
            case.metrics
                .ram_mib
                .map_or_else(String::new, |x| x.to_string())
        )?;
        writeln!(
            text,
            "| {} | {} | {} | {} | {} | {prove} | {verify} | {proof} | {rss} |",
            case.case_id,
            case.log_n,
            case.value_bits,
            case.kappa,
            case.status.label()
        )?;
    }
    for case in &doc.cases {
        if let Some(reason) = &case.reason {
            writeln!(text, "\n{} — {reason}", case.case_id)?;
        }
    }
    bench::write(&options.out.join("results.csv"), &csv)?;
    bench::write(&options.out.join("summary.log"), &text)?;
    Ok(())
}

fn open_checkpoint(options: &Options, desired: Vec<Case>, identity: Value) -> Result<Checkpoint> {
    let path = options.out.join("checkpoint.json");
    let config = options.config();
    if !options.resume {
        bench::require(
            ["checkpoint.json", "results.csv", "summary.log", "raw"]
                .iter()
                .all(|name| !options.out.join(name).exists()),
            "results exist: use --resume or a new output directory",
        )?;
        return Ok(Checkpoint {
            schema_version: 1,
            experiment: options.sweep.name().into(),
            config,
            identity,
            created_at: timestamp_seconds(),
            updated_at: 0,
            revision: 0,
            completed: false,
            cases: desired,
        });
    }
    let doc: Checkpoint = serde_json::from_slice(&fs::read(path)?)?;
    bench::require(
        doc.schema_version == 1
            && doc.experiment == options.sweep.name()
            && doc.config == config
            && doc.identity == identity
            && desired.len() == doc.cases.len(),
        "resume executable, environment, configuration or case grid differs",
    )?;
    for (case, expected) in doc.cases.iter().zip(&desired) {
        bench::require(
            case.case_id == expected.case_id
                && case.branch == expected.branch
                && case.value_bits == expected.value_bits
                && case.log_n == expected.log_n
                && case.instances == expected.instances
                && case.kappa == expected.kappa
                && case.arithmetization == expected.arithmetization
                && case.gates_per_instance == expected.gates_per_instance
                && case.total_gates == expected.total_gates
                && case.geometry == expected.geometry
                && case.memory_estimate == expected.memory_estimate,
            "resume case differs",
        )?;
        bench::require(
            case.active_pid
                .is_none_or(|pid| !process::process_alive(pid)),
            "resume would overlap a live worker",
        )?;
        if case.status == Status::Ok || case.status == Status::Guarded {
            let relative = case
                .raw_directory
                .as_ref()
                .ok_or("missing raw attempt directory")?;
            let full = options.out.join(relative).canonicalize()?;
            bench::require(
                full.starts_with(options.out.join("raw"))
                    && process::raw_hashes(&full)? == case.raw_sha256,
                format!("raw hashes differ for {}", case.case_id),
            )?;
            if case.status == Status::Ok {
                let (report, summary) = parse_case(&full, options, case)?;
                bench::require(
                    case.report.as_ref() == Some(&report)
                        && case.summary.as_ref() == Some(&summary)
                        && Metrics::from_summary(&summary)? == case.metrics,
                    "resumed measurements differ from raw data",
                )?;
            } else {
                let attempt = case.attempts.last().ok_or("missing guard attempt")?;
                expect(attempt, "guarded", json!(true))?;
                bench::require(
                    case.metrics == Metrics::default()
                        && case.summary.is_none()
                        && case.report.is_none(),
                    "guarded case contains measurements",
                )?;
                if options.sweep == Sweep::Sizes {
                    bench::require(
                        bench::number(attempt, "minimum_available_gib")? < options.reserve_gib,
                        "guarded case lacks host reserve evidence",
                    )?;
                }
            }
        } else {
            bench::require(
                case.metrics == Metrics::default(),
                "failed or pending case contains measurements",
            )?;
        }
    }
    Ok(doc)
}

fn worker_args(options: &Options, case: &Case) -> Vec<String> {
    let mut args = vec!["--worker".into()];
    if options.sweep == Sweep::Instances {
        args.extend(["--case".into(), case.branch.name().into()]);
    }
    for (name, value) in [
        ("--log-gates", case.log_n.to_string()),
        ("--bits", case.value_bits.to_string()),
        ("--threads", options.threads.to_string()),
        ("--repetitions", options.reps.to_string()),
        ("--warmups", options.warmups.to_string()),
        ("--seed", options.seed.to_string()),
    ] {
        args.extend([name.into(), value]);
    }
    args
}

fn run_case(
    options: &Options,
    doc: &mut Checkpoint,
    index: usize,
    executable: &Path,
) -> Result<()> {
    let case = &mut doc.cases[index];
    case.status = Status::Pending;
    case.reason = None;
    case.metrics = Metrics::default();
    case.report = None;
    case.summary = None;
    case.raw_directory = None;
    case.raw_sha256.clear();
    case.active_pid = None;
    if let Some(missing) = case.memory_estimate["missing_pcs"].as_array() {
        case.status = Status::PcsUnsupported;
        case.reason = Some(format!(
            "Missing native Fast PCS configurations {}",
            json!(missing)
        ));
        return checkpoint(options, doc);
    }
    let available = process::available_gib()?;
    let budget = options
        .memory_budget_gib
        .unwrap_or(f64::INFINITY)
        .min((available - options.reserve_gib).max(0.0));
    let estimate = bench::number(&case.memory_estimate, "estimated_gib")?;
    case.available_gib = Some(available);
    if estimate > budget {
        case.status = Status::MemorySkipped;
        case.reason = Some(format!(
            "Estimated {estimate:.2} GiB exceeds the admissible {budget:.2} GiB"
        ));
        eprintln!(
            "[{}] {}",
            case.case_id,
            case.reason.as_deref().unwrap_or_default()
        );
        return checkpoint(options, doc);
    }
    let folder = bench::unique_dir(&options.out.join("raw").join(&case.case_id), "attempt")?;
    let relative = folder.strip_prefix(&options.out)?.to_path_buf();
    let args = worker_args(options, case);
    let label = case.case_id.clone();
    case.status = Status::Running;
    case.raw_directory = Some(relative.clone());
    checkpoint(options, doc)?;
    let launcher = process::CaseRun {
        directory: &folder,
        label: &label,
        cpu: options.cpu,
        threads: options.threads,
        time_bin: &options.time_bin,
        guard: process::Guard {
            reserve_gib: options.reserve_gib,
            limit_gib: if options.sweep == Sweep::Instances {
                options.memory_budget_gib
            } else {
                None
            },
            poll: Duration::from_secs_f64(options.poll_seconds),
        },
    };
    let result = launcher.run(executable, &args, |pid| {
        doc.cases[index].active_pid = Some(pid);
        checkpoint(options, doc)
    });
    let case = &mut doc.cases[index];
    case.active_pid = None;
    case.raw_sha256 = process::raw_hashes(&folder)?;
    let mut attempt = json!({"raw_directory": relative, "raw_sha256": case.raw_sha256});
    let status = match result {
        Ok(outcome) => {
            attempt = serde_json::to_value(&outcome)?;
            attempt["raw_directory"] = json!(relative);
            attempt["raw_sha256"] = json!(case.raw_sha256);
            if outcome.interrupted {
                Err("interrupted by user".into())
            } else if outcome.guarded {
                case.reason = outcome.guard_reason.map(str::to_owned);
                Ok(Status::Guarded)
            } else if outcome.exit_code != Some(0) {
                Err(format!("worker exit {:?}", outcome.exit_code).into())
            } else {
                parse_case(&folder, options, case).and_then(|(report, summary)| {
                    case.metrics = Metrics::from_summary(&summary)?;
                    case.report = Some(report);
                    case.summary = Some(summary);
                    Ok(Status::Ok)
                })
            }
        }
        Err(error) => Err(error),
    };
    match status {
        Ok(status) => case.status = status,
        Err(error) => {
            case.status = Status::Error;
            case.reason = Some(error.to_string());
        }
    }
    attempt["status"] = json!(case.status);
    case.attempts.push(attempt);
    checkpoint(options, doc)
}

pub fn run(sweep: Sweep, args: Vec<String>, executable: &Path) -> Result<()> {
    let Some(mut options) = Options::new(sweep, args)? else {
        return Ok(());
    };
    let _interrupts = process::Interrupts::new()?;
    fs::create_dir_all(&options.out)?;
    options.out = options.out.canonicalize()?;
    bench::require(
        !bench::root().canonicalize()?.starts_with(&options.out),
        "choose a separate results directory",
    )?;
    let _lock = process::lock_output(&options.out)?;
    let mut doc = open_checkpoint(&options, cases(&options)?, identity(&options, executable)?)?;
    doc.completed = false;
    checkpoint(&options, &mut doc)?;
    for index in 0..doc.cases.len() {
        if process::interrupted() {
            return Err("sweep interrupted".into());
        }
        let case = &doc.cases[index];
        if case.status == Status::Ok || (sweep == Sweep::Sizes && case.status == Status::Guarded) {
            eprintln!(
                "[{}] reused validated {}",
                case.case_id,
                case.status.label()
            );
            continue;
        }
        run_case(&options, &mut doc, index, executable)?;
        if process::interrupted() {
            return Err("sweep interrupted".into());
        }
        if sweep == Sweep::Sizes && doc.cases[index].status == Status::Error {
            break;
        }
    }
    doc.completed = doc
        .cases
        .iter()
        .all(|c| !matches!(c.status, Status::Pending | Status::Running));
    checkpoint(&options, &mut doc)?;
    print!("{}", fs::read_to_string(options.out.join("summary.log"))?);
    bench::require(
        doc.cases.iter().all(|c| c.status != Status::Error),
        "one or more proof workers failed",
    )
}
