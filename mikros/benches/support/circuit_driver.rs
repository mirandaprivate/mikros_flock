//! Native drivers for single-instance circuit and PLONK experiments.
#![allow(dead_code)]

use crate::bench::{self, Result, require};
use flock_core::pcs::ligerito::{LigeritoProfile, embedded_initial_k};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

const NATIVE_PCS: &str = "FLOCK native Ligerito Fast";
const FRI_PCS: &str = "Additive FRI F128 equality";
const WIDTHS: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];
const PLONK_PROVER: &[&str] = &[
    "commit_ms",
    "gates_ms",
    "copy_prepare_ms",
    "copy_ms",
    "packed_opening_ms",
    "witness_pcs_open_ms",
    "public_pcs_open_ms",
    "serialization_ms",
    "release_ms",
];
const PLONK_VERIFIER: &[&str] = &[
    "gate_ms",
    "copy_ms",
    "opening_ms",
    "witness_pcs_ms",
    "public_pcs_ms",
];
const R1CS_PROVER: &[&str] = &[
    "commit_ms",
    "matrix_apply_ms",
    "gates_ms",
    "lincheck_input_ms",
    "lincheck_ms",
    "witness_pcs_open_ms",
    "serialization_ms",
];
const R1CS_VERIFIER: &[&str] = &["gates_ms", "lincheck_ms", "witness_pcs_ms"];
const GRINDING: &[&str] = &[
    "gate_ms",
    "copy_ms",
    "copy_initial_ms",
    "opening_ms",
    "total_ms",
];
const FEATURES: &[&str] = &["gfni", "avx512f", "avx512bw", "vpclmulqdq"];
const MATCHED_STATEMENT: &[&str] = &[
    "public_io",
    "log_gates",
    "seed",
    "threads",
    "instances",
    "circuit_layout",
    "genuine_gate_count",
    "private_input_bits",
    "plonk_domain_size",
    "copy_domain_size",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Experiment {
    Paper,
    Single,
    CircuitSat,
    PublicMatrix,
    Fri,
    Bitwidth,
}

impl Experiment {
    fn name(self) -> &'static str {
        match self {
            Self::Paper => "paper-single-instance",
            Self::Single => "single-constraints",
            Self::CircuitSat => "circuit-sat",
            Self::PublicMatrix => "circuit-sat-public-matrix",
            Self::Fri => "plonk-fri",
            Self::Bitwidth => "plonk-bitwidth",
        }
    }

    fn compare(self) -> bool {
        matches!(self, Self::Paper | Self::Single | Self::CircuitSat)
    }

    fn directory(self) -> bool {
        matches!(self, Self::Fri | Self::Bitwidth)
    }
}

pub struct SamplePlan {
    pub log_n: usize,
    pub threads: usize,
    pub reps: usize,
    pub warmups: usize,
    pub seed: u64,
}

struct Options {
    experiment: Experiment,
    plan: SamplePlan,
    cpu: Option<usize>,
    affinity: Vec<usize>,
    time_bin: Option<PathBuf>,
    output: PathBuf,
    system: String,
    circuit: String,
    protocol: String,
    widths: Vec<usize>,
}

fn parse(args: Vec<String>, experiment: Experiment) -> Result<Option<Options>> {
    let args = args
        .into_iter()
        .flat_map(|arg| {
            if arg.starts_with("--")
                && let Some((key, value)) = arg.split_once('=')
            {
                vec![key.to_owned(), value.to_owned()]
            } else {
                vec![arg]
            }
        })
        .collect();
    let mut args = bench::Args::new(args);
    if args.flag("-h") || args.flag("--help") {
        println!(
            "{} [--log-n N] [--threads N] [--reps N] [--warmups N] [--seed N]",
            experiment.name()
        );
        println!("  --time-bin PATH    GNU time executable on Linux");
        if experiment != Experiment::Fri {
            println!("  --cpu N            Pin a single worker to an allowed Linux CPU");
        }
        if experiment.compare() {
            println!("  --system both|mikros|flock   --circuit paired|near-full");
            println!("  --mikros-protocol plonk|normalized-r1cs");
        }
        if experiment == Experiment::Bitwidth {
            println!("  --bits 1,2,4,8,16,32,64,128");
        }
        println!(
            "  {} PATH",
            if experiment.directory() {
                "--out"
            } else {
                "--output"
            }
        );
        return Ok(None);
    }
    let plan = SamplePlan {
        log_n: args.value(
            "--log-n",
            match experiment {
                Experiment::Paper | Experiment::Single => 25,
                Experiment::CircuitSat | Experiment::PublicMatrix => 30,
                Experiment::Fri | Experiment::Bitwidth => 26,
            },
        )?,
        threads: args.value(
            "--threads",
            if matches!(experiment, Experiment::Paper | Experiment::Single) {
                1
            } else {
                64
            },
        )?,
        reps: args.value("--reps", 1)?,
        warmups: args.value("--warmups", 0)?,
        seed: args.value("--seed", 97)?,
    };
    let cpu = if experiment == Experiment::Fri {
        None
    } else {
        args.optional("--cpu")?
    };
    let requested_time_bin = args.optional::<PathBuf>("--time-bin")?;
    let time_bin = if cfg!(target_os = "macos") {
        require(
            requested_time_bin.is_none(),
            "--time-bin requires Linux; macOS measures peak RSS with wait4",
        )?;
        None
    } else {
        Some(requested_time_bin.unwrap_or_else(|| PathBuf::from("/usr/bin/time")))
    };
    let requested_output = args.optional::<PathBuf>(if experiment.directory() {
        "--out"
    } else {
        "--output"
    })?;
    let (system, circuit, protocol) = if experiment.compare() {
        (
            args.value("--system", "both".into())?,
            args.value("--circuit", "paired".into())?,
            args.value("--mikros-protocol", "plonk".into())?,
        )
    } else {
        ("both".to_owned(), "paired".to_owned(), "plonk".to_owned())
    };
    let widths = if experiment == Experiment::Bitwidth {
        match args.optional::<String>("--bits")? {
            Some(bits) => bits
                .split(',')
                .map(str::parse)
                .collect::<std::result::Result<_, _>>()?,
            None => WIDTHS.to_vec(),
        }
    } else {
        WIDTHS.to_vec()
    };
    args.finish()?;
    require(
        (14..=30).contains(&plan.log_n),
        "--log-n must be between 14 and 30",
    )?;
    require(
        plan.threads > 0 && plan.reps > 0 && plan.reps.checked_add(plan.warmups).is_some(),
        "threads and repetitions must be positive and sample count must fit usize",
    )?;
    if experiment != Experiment::PublicMatrix {
        require(
            plan.threads <= 256 && plan.reps <= 100 && plan.warmups <= 10,
            "require 1..256 threads, 1..100 repetitions and 0..10 warmups",
        )?;
    }
    require(
        matches!(system.as_str(), "both" | "mikros" | "flock"),
        "invalid --system",
    )?;
    require(
        matches!(circuit.as_str(), "paired" | "near-full"),
        "invalid --circuit",
    )?;
    require(
        protocol == "plonk" || (protocol == "normalized-r1cs" && circuit == "near-full"),
        "--mikros-protocol normalized-r1cs requires --circuit near-full",
    )?;
    if experiment == Experiment::Paper {
        require(
            circuit == "paired" && protocol == "plonk" && system == "both" && plan.log_n != 30,
            "single_instance requires paired PLONK, 32-bit tags and all three workers",
        )?;
    }
    require(
        widths.iter().copied().collect::<BTreeSet<_>>().len() == widths.len()
            && widths.iter().all(|width| WIDTHS.contains(width)),
        "--bits must contain distinct widths from 1,2,4,8,16,32,64,128",
    )?;
    let log_n = plan.log_n;
    let stem = match experiment {
        Experiment::Fri => format!("plonk-fri-2-{log_n}"),
        Experiment::Bitwidth => format!("plonk-bitwidth-wide-2-{log_n}"),
        Experiment::PublicMatrix => format!("circuit-sat-public-matrix-2-{log_n}.log"),
        _ => {
            let prefix = if experiment == Experiment::CircuitSat {
                "circuit-sat"
            } else {
                "single"
            };
            let layout = if circuit == "paired" {
                ""
            } else {
                "-near-full"
            };
            let protocol_name = if protocol == "plonk" {
                ""
            } else {
                "-normalized-r1cs"
            };
            let selected = if system == "both" {
                String::new()
            } else {
                format!("-{system}")
            };
            format!("{prefix}{layout}{protocol_name}-fri-vs-flock-2-{log_n}{selected}.log")
        }
    };
    let default = Path::new("target/paper-results").join(stem);
    let mut output = resolved_output(requested_output.as_deref().unwrap_or(&default))?;
    let root = bench::root().canonicalize()?;
    if experiment.directory() {
        require(
            !root.starts_with(&output),
            "use a result directory separate from the repository root",
        )?;
        output.push(if experiment == Experiment::Fri {
            "plonk_fri.log"
        } else {
            "plonk_bitwidth.log"
        });
    } else {
        require(
            output
                .extension()
                .is_some_and(|extension| extension == "log"),
            "--output must end in .log",
        )?;
        require(
            output.parent() != Some(root.as_path()),
            "root paper logs are protected; use a destination under target/paper-results",
        )?;
    }
    let cpu = bench::cpu(cpu, plan.threads)?;
    let affinity = match cpu {
        Some(cpu) => vec![cpu],
        None => bench::allowed_cpus()?,
    };
    Ok(Some(Options {
        experiment,
        plan,
        cpu,
        affinity,
        time_bin,
        output,
        system,
        circuit,
        protocol,
        widths,
    }))
}

fn resolved_output(path: &Path) -> Result<PathBuf> {
    let absolute = bench::output(path);
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => {
                resolved.pop();
            }
            _ => {
                resolved.push(component.as_os_str());
                if std::fs::symlink_metadata(&resolved).is_ok_and(|metadata| metadata.is_symlink())
                {
                    resolved = resolved.canonicalize()?;
                }
            }
        }
    }
    Ok(resolved)
}

pub fn packing_geometry(log_n: usize, bits: usize) -> Value {
    let n = 1usize << log_n;
    let kappa = 128 / bits;
    let tag_bits = (log_n + 2 + bits).next_power_of_two();
    let digits = (log_n + 2).div_ceil(bits);
    json!({
        "value_bits":bits, "base_field_bits":bits, "kappa":kappa, "tag_bits":tag_bits,
        "copy_kappa":(128 / tag_bits).max(1), "copy_field_bits":128,
        "copy_mode":match tag_bits { 128 => "unpacked_f128", 256 => "randomized_f128", _ => "packed" },
        "witness_words":(4 * (n / kappa)).max(1 << 15),
        "public_words":((5 + 3 * digits).next_power_of_two() * (n / kappa)).max(1 << 15),
    })
}

pub fn expected_pcs_params(words: usize) -> Result<Value> {
    require(
        words.is_power_of_two(),
        "PCS word count must be a power of two",
    )?;
    let m = words.ilog2() as usize + 7;
    let initial = embedded_initial_k(m, LigeritoProfile::Fast).ok_or_else(|| {
        format!("missing native Fast PCS configuration m{m} for {words} packed words")
    })?;
    Ok(
        json!({"m":m, "profile":"fast", "log_inv_rate":1, "log_batch_size":initial,
              "num_lanes":null, "merkle_hash":"blake3"}),
    )
}

fn circuit_geometry(log_n: usize, circuit: &str) -> Value {
    let domain = 1usize << log_n;
    let near_full = circuit == "near-full";
    json!({"circuit_layout":circuit, "genuine_gate_count":if near_full { domain - 257 } else { domain },
           "private_input_bits":if near_full { 256 } else { domain }, "plonk_domain_size":domain,
           "copy_domain_size":4 * domain, "r1cs_rows":if near_full { domain } else { 4 * domain }})
}

fn expect(row: &Value, key: &str, expected: &Value) -> Result<()> {
    require(
        row.get(key) == Some(expected),
        format!(
            "worker configuration mismatch for {key}: expected {expected}, got {}",
            row[key]
        ),
    )
}

fn expected_fields(row: &Value, expected: Value) -> Result<()> {
    for (field, value) in expected.as_object().expect("fixed worker schema") {
        expect(row, field, value)?;
    }
    Ok(())
}

fn matching_fields(row: &Value, reference: &Value, keys: &[&str]) -> Result<()> {
    for key in keys {
        require(
            reference.get(key).is_some() && row.get(key) == reference.get(key),
            format!("unmatched worker configuration field {key}"),
        )?;
    }
    Ok(())
}

fn metric(value: &Value) -> Result<f64> {
    value
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| format!("invalid nonnegative measurement {value}").into())
}

fn count(value: &Value) -> Result<usize> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("invalid positive count {value}").into())
}

fn digest_field(row: &Value, key: &str) -> Result<()> {
    require(
        row[key].as_str().is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        }),
        format!("missing or invalid {key}"),
    )
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= (1e-6f64).max(1e-9 * a.abs().max(b.abs()))
}

fn check_phases(row: &Value, section: &str, names: &[&str], total: f64) -> Result<()> {
    let phases = row[section]
        .as_object()
        .ok_or_else(|| format!("missing {section} phase timings"))?;
    require(
        names.iter().all(|key| phases.contains_key(*key)),
        format!("missing {section} phase"),
    )?;
    let values = phases
        .iter()
        .filter(|(key, _)| key.ends_with("_ms") && *key != "prover_ms")
        .map(|(_, value)| metric(value))
        .collect::<Result<Vec<_>>>()?;
    require(
        values.iter().sum::<f64>() <= total + 1e-6,
        format!("{section} phases exceed total"),
    )
}

fn check_grinding(row: &Value) -> Result<()> {
    let times = &row["times"];
    let grinding = &row["piop_grinding_ms"];
    for phase in GRINDING {
        metric(&grinding[phase])?;
    }
    let total = metric(&grinding["total_ms"])?;
    let sub = metric(&grinding["gate_ms"])?
        + metric(&grinding["copy_ms"])?
        + metric(&grinding["opening_ms"])?;
    require(
        close(total, sub)
            && total < metric(&times["prover_ms"])?
            && metric(&grinding["copy_initial_ms"])? <= metric(&grinding["copy_ms"])? + 1e-6,
        "inconsistent grinding accounting",
    )?;
    for (key, phase) in [
        ("gate_ms", "gates_ms"),
        ("copy_ms", "copy_ms"),
        ("opening_ms", "packed_opening_ms"),
    ] {
        require(
            metric(&grinding[key])? <= metric(&times[phase])? + 1e-6,
            "grinding exceeds containing phase",
        )?;
    }
    Ok(())
}

fn metadata(records: &[Value], plan: &SamplePlan, system: &str, backend: &str) -> Result<()> {
    let expected = plan
        .reps
        .checked_add(plan.warmups)
        .and_then(|n| n.checked_add(1));
    require(
        expected == Some(records.len()),
        "worker sample count mismatch",
    )?;
    expected_fields(
        &records[0],
        json!({
            "type":"metadata", "system":system, "mode":"single", "pcs_backend":backend,
            "log_gates":plan.log_n, "instances":1, "threads":plan.threads, "all_core_threads":plan.threads,
            "seed":plan.seed, "repetitions":plan.reps, "warmups":plan.warmups,
        }),
    )
}

fn sample(row: &Value, plan: &SamplePlan, index: usize, meta: &Value, r1cs: bool) -> Result<()> {
    let warmup = index < plan.warmups;
    expected_fields(
        row,
        json!({"type":"sample", "warmup":warmup,
        "repetition":if warmup { index } else { index - plan.warmups },
        "verified":true, "transcript_match":true}),
    )?;
    for key in [
        "system",
        "mode",
        "log_gates",
        "instances",
        "threads",
        "seed",
        "value_bits",
        "gates_per_instance",
        "total_gates",
        "genuine_gate_count",
    ] {
        if row.get(key).is_some() && meta.get(key).is_some() {
            expect(row, key, &meta[key])?;
        }
    }
    if r1cs || row.get("pcs_config_match").is_some() {
        expect(row, "pcs_config_match", &json!(true))?;
    }
    let prover = metric(&row["times"]["prover_ms"])?;
    let verifier = metric(&row["verify_ms"])?;
    require(
        prover > 0.0 && verifier > 0.0,
        "missing nonzero proof timings",
    )?;
    count(&row["proof_bytes"])?;
    if !r1cs {
        // The worker reads /proc on Linux. On macOS the driver records
        // process RSS separately and the worker's field is zero.
        require(
            row["peak_rss_kib"]
                .as_u64()
                .is_some_and(|rss| rss > 0 || cfg!(target_os = "macos")),
            "missing or invalid worker peak RSS",
        )?;
        metric(&row["offline_ms"])?;
    }
    check_phases(
        row,
        "times",
        if r1cs { R1CS_PROVER } else { PLONK_PROVER },
        prover,
    )?;
    check_phases(
        row,
        "verifier_times",
        if r1cs { R1CS_VERIFIER } else { PLONK_VERIFIER },
        verifier,
    )?;
    if row.get("piop_grinding_ms").is_some() {
        check_grinding(row)?;
    }
    if row.get("proof_blake3").is_some() {
        digest_field(row, "proof_blake3")?;
    }
    Ok(())
}

fn report(records: Vec<Value>, peak_rss_kib: u64) -> Result<Value> {
    require(peak_rss_kib > 0, "missing positive worker peak RSS")?;
    let mut records = records.into_iter();
    let metadata = records.next().ok_or("missing worker metadata")?;
    Ok(
        json!({"metadata":metadata, "samples":records.collect::<Vec<_>>(), "peak_rss_kib":peak_rss_kib}),
    )
}

fn check_features(meta: &Value) -> Result<()> {
    require(
        FEATURES
            .iter()
            .all(|feature| meta["target_features"][feature].is_boolean()),
        "missing CPU feature metadata",
    )
}

fn proof_size(samples: &[Value]) -> Result<usize> {
    Ok(usize::try_from(bench::proof_bytes(samples)?)?)
}

pub fn parse_width_worker(
    records: Vec<Value>,
    plan: &SamplePlan,
    bits: usize,
    peak_rss_kib: u64,
) -> Result<Value> {
    require(WIDTHS.contains(&bits), "unsupported base field")?;
    metadata(&records, plan, "mikros", NATIVE_PCS)?;
    let meta = &records[0];
    expected_fields(
        meta,
        json!({"arithmetization":"PLONK", "gates_per_instance":1usize << plan.log_n,
        "total_gates":1usize << plan.log_n,
        "field_semantics":"GF(2^b); ADD is field addition, MUL is field multiplication"}),
    )?;
    expected_fields(meta, packing_geometry(plan.log_n, bits))?;
    check_features(meta)?;
    for (words, params) in [
        ("witness_words", "witness_pcs_params"),
        ("public_words", "public_pcs_params"),
    ] {
        expect(meta, params, &expected_pcs_params(count(&meta[words])?)?)?;
    }
    for (i, row) in records[1..].iter().enumerate() {
        sample(row, plan, i, meta, false)?;
        expect(row, "value_bits", &json!(bits))?;
        matching_fields(row, meta, &["witness_pcs_params", "public_pcs_params"])?;
        check_grinding(row)?;
        let times = &row["times"];
        count(&times["witness_claims"])?;
        count(&times["public_claims"])?;
        expect(times, "native_pcs_claims", &json!(2))?;
    }
    proof_size(&records[1..])?;
    report(records, peak_rss_kib)
}

fn validate_fri(meta: &Value) -> Result<()> {
    expected_fields(
        &meta["pcs_profile"],
        json!({
            "rate":0.5, "log_inv_rate":1, "query_security_bits":100, "native_queries":241,
            "field_bits":128, "packed_word_bits":128, "zero_knowledge":false,
            "protocol":"BaseFold MLE-check + additive FRI", "point_order":"low-to-high Boolean MLE",
            "binius64_revision":"a41ff589ad23ed6e158e997c0ba85ede777fdce8",
            "query_security_scope":"FRI query phase only; excludes folding and other protocol errors",
        }),
    )?;
    for key in ["witness_pcs_parameters", "public_pcs_parameters"] {
        require(
            meta[key].as_object().is_some_and(|value| !value.is_empty()),
            format!("missing {key}"),
        )?;
    }
    Ok(())
}

fn check_breakdown(row: &Value) -> Result<()> {
    let parts = &row["constraint_breakdown"];
    require(
        parts.as_object().is_some_and(|parts| parts.len() == 3),
        "missing constraint breakdown",
    )?;
    let mut total_bytes = 0usize;
    for part in ["gate", "copy", "shared"] {
        total_bytes += count(&parts[part]["proof_bytes"])?;
    }
    require(
        total_bytes == count(&row["proof_bytes"])?,
        "component proof sizes do not sum to E2E",
    )?;
    for (field, total) in [
        ("prover_ms", &row["times"]["prover_ms"]),
        ("verifier_ms", &row["verify_ms"]),
    ] {
        let sum = metric(&parts["gate"][field])?
            + metric(&parts["copy"][field])?
            + metric(&parts["shared"][field])?;
        require(
            close(sum, metric(total)?),
            "component times do not sum to E2E",
        )?;
    }
    let times = &row["times"];
    let verifier = &row["verifier_times"];
    let copy_prover = metric(&times["copy_prepare_ms"])?
        + metric(&times["copy_ms"])?
        + metric(&times["public_pcs_open_ms"])?;
    let copy_verifier = metric(&verifier["copy_ms"])? + metric(&verifier["public_pcs_ms"])?;
    require(
        close(
            metric(&parts["gate"]["prover_ms"])?,
            metric(&times["gates_ms"])?,
        ) && close(
            metric(&parts["gate"]["verifier_ms"])?,
            metric(&verifier["gate_ms"])?,
        ) && close(metric(&parts["copy"]["prover_ms"])?, copy_prover)
            && close(metric(&parts["copy"]["verifier_ms"])?, copy_verifier),
        "incorrect gate or permutation argument accounting",
    )
}

fn public_io(meta: &Value) -> Result<()> {
    require(
        meta["public_io"].as_array().is_some_and(|io| {
            io.len() == 2 && matches!(io[0].as_u64(), Some(0 | 1)) && io[1] == json!(0)
        }),
        "invalid binary public output",
    )
}

fn comparison_statement(report: &mut Value, key: &str) -> Result<()> {
    let meta = &report["metadata"];
    public_io(meta)?;
    digest_field(meta, key)?;
    let mut statement = serde_json::Map::new();
    statement.insert("fixture_digest".into(), meta[key].clone());
    for field in MATCHED_STATEMENT {
        let value = meta
            .get(field)
            .ok_or_else(|| format!("missing statement field {field}"))?;
        statement.insert((*field).into(), value.clone());
    }
    report["comparison_statement"] = Value::Object(statement);
    Ok(())
}

fn parse_fri_worker(
    records: Vec<Value>,
    options: &Options,
    rss: u64,
    direct: bool,
) -> Result<Value> {
    let plan = &options.plan;
    metadata(&records, plan, "mikros", FRI_PCS)?;
    let meta = &records[0];
    let shape = circuit_geometry(plan.log_n, &options.circuit);
    let normalized = options.protocol == "normalized-r1cs";
    expected_fields(
        meta,
        json!({"arithmetization":if normalized {"normalized R1CS"} else {"PLONK"},
        "value_bits":1, "gates_per_instance":shape["genuine_gate_count"],
        "total_gates":shape["genuine_gate_count"]}),
    )?;
    for key in [
        "circuit_layout",
        "genuine_gate_count",
        "private_input_bits",
        "plonk_domain_size",
        "copy_domain_size",
    ] {
        if options.experiment.compare() || meta.get(key).is_some() {
            expect(meta, key, &shape[key])?;
        }
    }
    let mut geometry = packing_geometry(plan.log_n, 1);
    let public_blocks = 3 * (plan.log_n + 2);
    if direct {
        geometry["copy_kappa"] = json!(1);
        geometry["copy_mode"] = json!("dense_f128_same_tags");
    }
    if normalized {
        expect(meta, "mikros_protocol", &json!("normalized-r1cs"))?;
        expect(meta, "r1cs_rows", &shape["r1cs_rows"])?;
        geometry["public_words"] =
            json!(((1usize << (plan.log_n - 7)) * public_blocks.next_power_of_two()).max(1 << 15));
    }
    for (key, value) in geometry.as_object().expect("packing geometry is an object") {
        if matches!(key.as_str(), "witness_words" | "public_words") || meta.get(key).is_some() {
            expect(meta, key, value)?;
        }
    }
    validate_fri(meta)?;
    if meta.get("target_features").is_some() {
        check_features(meta)?;
    }
    if options.experiment.compare() {
        expected_fields(
            meta,
            json!({"matrix_authentication":"preprocessed public PCS", "permutation_proof":true}),
        )?;
    }
    if options.experiment == Experiment::Paper {
        expect(meta, "copy_grinding_enabled", &json!(false))?;
    }
    for (i, row) in records[1..].iter().enumerate() {
        sample(row, plan, i, meta, false)?;
        expect(row, "pcs_complete", &json!(true))?;
        require(
            count(&row["witness_pcs_proof_bytes"])? + count(&row["public_pcs_proof_bytes"])?
                < count(&row["proof_bytes"])?,
            "PCS proof sizes exceed complete proof size",
        )?;
        for key in ["witness_pcs_params", "public_pcs_params"] {
            if row.get(key).is_some() {
                matching_fields(row, meta, &[key])?;
            }
        }
        let times = &row["times"];
        expect(times, "pcs_claims", &json!(2))?;
        if normalized {
            require(
                count(&times["witness_claims"])? >= 8,
                "incomplete normalized witness openings",
            )?;
            expect(times, "public_claims", &json!(public_blocks))?;
        } else {
            expected_fields(
                times,
                json!({"witness_claims":11, "public_claims":5 + public_blocks}),
            )?;
        }
        if options.experiment.compare() {
            check_breakdown(row)?;
        }
        if options.experiment == Experiment::Paper {
            expect(row, "copy_nonce_count", &json!(0))?;
            require(
                metric(&row["piop_grinding_ms"]["copy_ms"])? == 0.0,
                "unexpected copy grinding",
            )?;
        }
    }
    let mut result = report(records, rss)?;
    if options.experiment.compare() {
        comparison_statement(&mut result, "comparison_fixture_digest")?;
    }
    Ok(result)
}

fn parse_native_worker(
    records: Vec<Value>,
    options: &Options,
    system: &str,
    rss: u64,
) -> Result<Value> {
    let plan = &options.plan;
    metadata(&records, plan, system, NATIVE_PCS)?;
    let meta = &records[0];
    let shape = circuit_geometry(plan.log_n, &options.circuit);
    let words = (count(&shape["r1cs_rows"])? / 128).max(1 << 15);
    expected_fields(
        meta,
        json!({"arithmetization":"native R1CS", "matrix_authentication":"public CSC",
        "permutation_proof":false, "C":"identity", "r1cs_outer_blocks":1,
        "baseline_skip":7, "pcs_packed_direct":true, "genuine_gate_count":shape["genuine_gate_count"],
        "r1cs_rows":shape["r1cs_rows"], "witness_words":words}),
    )?;
    public_io(meta)?;
    digest_field(meta, "fixture_digest")?;
    let public_matrix = options.experiment == Experiment::PublicMatrix;
    if public_matrix {
        expected_fields(
            meta,
            json!({"compression_kappa":128, "witness_claims":3, "public_claims":0,
            "witness_commitments":1, "public_commitments":0}),
        )?;
        for key in ["matrix_digest", "witness_digest"] {
            digest_field(meta, key)?;
        }
        require(
            meta["matrix_digest_scope"]
                .as_str()
                .is_some_and(|scope| !scope.is_empty()),
            "missing matrix digest scope",
        )?;
    } else {
        expected_fields(meta, shape.clone())?;
    }
    let params = expected_pcs_params(words)?;
    for (i, row) in records[1..].iter().enumerate() {
        sample(row, plan, i, meta, true)?;
        expected_fields(
            row,
            json!({"system":system, "mode":"single", "instances":1,
            "log_gates":plan.log_n, "threads":plan.threads, "seed":plan.seed}),
        )?;
        for key in ["gates_per_instance", "total_gates", "genuine_gate_count"] {
            if row.get(key).is_some() || (public_matrix && key != "genuine_gate_count") {
                expect(row, key, &shape["genuine_gate_count"])?;
            }
        }
        if public_matrix {
            expect(row, "witness_pcs_params", &params)?;
            require(
                row.get("public_pcs_params").is_none()
                    && row.get("public_commitment_blake3").is_none(),
                "public matrices must not add PCS commitments",
            )?;
            expected_fields(
                &row["times"],
                json!({"witness_claims":3, "native_pcs_claims":3,
                "public_claims":0, "witness_commitments":1, "public_commitments":0}),
            )?;
            for key in [
                "proof_blake3",
                "piop_blake3",
                "terminal_claims_blake3",
                "witness_commitment_blake3",
            ] {
                digest_field(row, key)?;
            }
        }
    }
    proof_size(&records[1..])?;
    let mut result = report(records, rss)?;
    if !public_matrix {
        comparison_statement(&mut result, "fixture_digest")?;
    }
    Ok(result)
}

fn measured(report: &Value) -> impl Iterator<Item = &Value> + Clone {
    report["samples"]
        .as_array()
        .expect("validated samples")
        .iter()
        .filter(|row| row["warmup"] == json!(false))
}

fn series(report: &Value, f: impl Fn(&Value) -> Result<f64>) -> Result<Value> {
    bench::stats(&measured(report).map(f).collect::<Result<Vec<_>>>()?)
}

fn phase_summary(report: &Value, section: &str) -> Result<Value> {
    let first = measured(report).next().ok_or("no measured proof")?;
    let names = first[section]
        .as_object()
        .ok_or("missing measured phase timings")?
        .keys()
        .filter(|name| name.ends_with("_ms") && *name != "prover_ms");
    let mut summaries = serde_json::Map::new();
    for name in names {
        summaries.insert(
            name.clone(),
            series(report, |row| metric(&row[section][name]))?,
        );
    }
    Ok(Value::Object(summaries))
}

fn summarize(report: &Value, variable_size: bool) -> Result<Value> {
    let size = if variable_size {
        series(report, |row| metric(&row["proof_bytes"]))?
    } else {
        json!(proof_size(
            report["samples"].as_array().expect("validated samples")
        )?)
    };
    Ok(json!({
        "pcs_backend":report["metadata"]["pcs_backend"],
        "prover_ms":series(report, |row| metric(&row["times"]["prover_ms"]))?,
        "verify_ms":series(report, |row| metric(&row["verify_ms"]))?,
        "proof_bytes":size,
        "ram_mib":metric(&report["peak_rss_kib"])? / 1024.0,
        "warmup_samples":report["metadata"]["warmups"],
        "prover_phases_ms":phase_summary(report, "times")?,
        "verifier_phases_ms":phase_summary(report, "verifier_times")?,
    }))
}

pub fn width_summary(report: &Value) -> Result<Value> {
    let mut row = summarize(report, false)?;
    row.as_object_mut().expect("summary is an object").extend(
        packing_geometry(
            count(&report["metadata"]["log_gates"])?,
            count(&report["metadata"]["value_bits"])?,
        )
        .as_object()
        .expect("packing geometry is an object")
        .clone(),
    );
    row["online_minus_piop_grinding_ms"] = series(report, |sample| {
        Ok(metric(&sample["times"]["prover_ms"])?
            - metric(&sample["piop_grinding_ms"]["total_ms"])?)
    })?;
    row["piop_grinding_ms"] = phase_summary(report, "piop_grinding_ms")?;
    Ok(row)
}

fn comparison_summary(report: &Value, mikros: bool, public_matrix: bool) -> Result<Value> {
    let mut row = summarize(report, !public_matrix)?;
    if public_matrix {
        row["linear_reduction_ms"] = series(report, |sample| {
            let times = &sample["times"];
            Ok(times["linear_prepare_ms"].as_f64().unwrap_or(0.0)
                + metric(&times["lincheck_input_ms"])?
                + metric(&times["lincheck_ms"])?)
        })?;
        for source in ["prover", "verifier"] {
            let phases = row[format!("{source}_phases_ms")]
                .as_object()
                .expect("phase summaries are an object");
            row[format!("{source}_phase_medians_ms")] = Value::Object(
                phases
                    .iter()
                    .map(|(key, value)| (key.clone(), value["median"].clone()))
                    .collect(),
            );
        }
    }
    if mikros && !public_matrix {
        for part in ["gate", "copy", "shared"] {
            for (key, raw) in [
                ("prover_ms", "prover_ms"),
                ("verifier_ms", "verifier_ms"),
                ("proof_bytes", "proof_bytes"),
            ] {
                row["constraint_breakdown"][part][key] = series(report, |sample| {
                    metric(&sample["constraint_breakdown"][part][raw])
                })?;
            }
        }
    }
    Ok(row)
}

fn worker_args(plan: &SamplePlan) -> Vec<String> {
    vec![
        "--worker".into(),
        "--log-gates".into(),
        plan.log_n.to_string(),
        "--threads".into(),
        plan.threads.to_string(),
        "--repetitions".into(),
        plan.reps.to_string(),
        "--warmups".into(),
        plan.warmups.to_string(),
        "--seed".into(),
        plan.seed.to_string(),
    ]
}

fn report_path(path: &Path) -> String {
    path.strip_prefix(bench::root())
        .unwrap_or(path)
        .display()
        .to_string()
}

fn label(system: &str, experiment: Experiment) -> &'static str {
    match (system, experiment) {
        ("flock", _) => "FLOCK skip-7",
        ("mikros-direct-f128", _) => "Mikros direct F128",
        ("mikros", Experiment::PublicMatrix) => "Mikros kappa-128",
        ("mikros", Experiment::Bitwidth) => "Mikros PLONK",
        _ => "Mikros + FRI",
    }
}

fn raw_hashes(run: &bench::Run<'_>) -> Result<Value> {
    let mut hashes = serde_json::Map::new();
    for suffix in ["jsonl", "stderr", "resource.txt"] {
        hashes.insert(suffix.into(), json!(bench::sha256(&run.path(suffix))?));
    }
    Ok(Value::Object(hashes))
}

fn log_samples(report: &Value, title: &str, plan: &SamplePlan) -> Result<()> {
    for row in report["samples"].as_array().expect("validated samples") {
        let (kind, total) = if row["warmup"] == json!(true) {
            ("warmup", plan.warmups)
        } else {
            ("sample", plan.reps)
        };
        println!(
            "[{title}] {kind} {}/{}: prover={:.3} ms verifier={:.3} ms proof={} bytes",
            row["repetition"].as_u64().expect("validated repetition") + 1,
            total,
            metric(&row["times"]["prover_ms"])?,
            metric(&row["verify_ms"])?,
            count(&row["proof_bytes"])?
        );
    }
    Ok(())
}

fn same_statement(first: &Value, other: &Value, public_matrix: bool) -> Result<()> {
    if public_matrix {
        matching_fields(
            &other["metadata"],
            &first["metadata"],
            &[
                "fixture_digest",
                "witness_digest",
                "matrix_digest",
                "public_io",
                "matrix_digest_scope",
                "log_gates",
                "seed",
                "pcs_backend",
                "r1cs_rows",
                "witness_words",
            ],
        )?;
        for report in [first, other] {
            for row in report["samples"].as_array().expect("validated samples") {
                matching_fields(
                    row,
                    &first["samples"][0],
                    &["witness_pcs_params", "witness_commitment_blake3"],
                )?;
            }
        }
    } else {
        matching_fields(other, first, &["comparison_statement"])?;
    }
    Ok(())
}

fn median(row: &Value, key: &str) -> Result<f64> {
    metric(&row[key]["median"])
}

fn size(row: &Value) -> Result<f64> {
    if row["proof_bytes"].is_number() {
        metric(&row["proof_bytes"])
    } else {
        median(row, "proof_bytes")
    }
}

fn push_comparison_table(text: &mut String, doc: &Value, options: &Options) -> Result<()> {
    writeln!(
        text,
        "{:<23} {:>13} {:>15} {:>13} {:>13} {:>8}",
        "System", "Prover (ms)", "Verifier (ms)", "Proof (KiB)", "RAM (MiB)", "Samples"
    )?;
    let systems = &doc["systems"];
    let mut rows = Vec::new();
    for system in ["mikros", "flock"] {
        if let Some(row) = systems.get(system) {
            let title = label(system, options.experiment);
            writeln!(
                text,
                "{title:<23} {:>13.3} {:>15.3} {:>13.3} {:>13.2} {:>8}",
                median(row, "prover_ms")?,
                median(row, "verify_ms")?,
                size(row)? / 1024.0,
                metric(&row["ram_mib"])?,
                row["prover_ms"]["count"]
            )?;
            rows.push((title, row));
        }
    }
    if rows.len() == 2 {
        writeln!(
            text,
            "\nFLOCK/Mikros prover time  {:.3}x",
            median(&systems["flock"], "prover_ms")? / median(&systems["mikros"], "prover_ms")?
        )?;
    }
    let mikros = &systems["mikros"];
    if let Some(parts) = mikros.get("constraint_breakdown") {
        writeln!(text, "\nMikros constraint components")?;
        writeln!(
            text,
            "{:<25} {:>13} {:>15} {:>13}",
            "Component", "Prover (ms)", "Verifier (ms)", "Proof (KiB)"
        )?;
        for (key, title) in [
            ("gate", "Gate constraint"),
            ("copy", "Permutation argument"),
            ("shared", "Shared PCS / other"),
        ] {
            let row = &parts[key];
            writeln!(
                text,
                "{title:<25} {:>13.3} {:>15.3} {:>13.3}",
                median(row, "prover_ms")?,
                median(row, "verifier_ms")?,
                size(row)? / 1024.0
            )?;
        }
        writeln!(
            text,
            "Permutation includes online copy preparation, the PIOP and public PCS opening."
        )?;
    }
    if options.experiment == Experiment::PublicMatrix {
        writeln!(text, "\nLinear reduction including preparation, median ms")?;
        for (title, row) in &rows {
            writeln!(
                text,
                "{title:<23} {:>13.3}",
                median(row, "linear_reduction_ms")?
            )?;
        }
    }
    push_phases(text, &rows)
}

fn push_phases(text: &mut String, rows: &[(&str, &Value)]) -> Result<()> {
    for (title, field) in [
        ("Prover", "prover_phases_ms"),
        ("Verifier", "verifier_phases_ms"),
    ] {
        writeln!(text, "\n{title} phases, median ms")?;
        write!(text, "{:<28}", "Phase")?;
        for (name, _) in rows {
            write!(text, " {name:>16}")?;
        }
        writeln!(text)?;
        let keys = rows
            .iter()
            .filter_map(|(_, row)| row[field].as_object())
            .flat_map(|values| values.keys())
            .collect::<BTreeSet<_>>();
        for key in keys {
            write!(text, "{key:<28}")?;
            for (_, row) in rows {
                if row[field].get(key).is_some() {
                    write!(text, " {:>16.3}", median(&row[field], key)?)?;
                } else {
                    write!(text, " {:>16}", "-")?;
                }
            }
            writeln!(text)?;
        }
    }
    Ok(())
}

fn render(doc: &Value, options: &Options) -> Result<String> {
    let n = options.plan.log_n;
    let threads = options.plan.threads;
    let mut text = String::new();
    match options.experiment {
        Experiment::Fri => {
            writeln!(
                text,
                "Mikros binary PLONK | N = 2^{n} | {threads} thread(s)"
            )?;
            writeln!(
                text,
                "Complete packed-MLE opening with additive FRI over F128."
            )?;
            let row = &doc["summary"];
            writeln!(
                text,
                "\nProver (ms)   Verifier (ms)   Proof (KiB)   RAM (MiB)   Samples"
            )?;
            writeln!(
                text,
                "{:>11.3}   {:>13.3}   {:>11.3}   {:>9.2}   {:>7}",
                median(row, "prover_ms")?,
                median(row, "verify_ms")?,
                size(row)? / 1024.0,
                metric(&row["ram_mib"])?,
                row["prover_ms"]["count"]
            )?;
            push_phases(&mut text, &[("Mikros + FRI", row)])?;
        }
        Experiment::Bitwidth => {
            writeln!(
                text,
                "Mikros PLONK witness-field bitwidth | N = 2^{n} | {threads} thread(s)"
            )?;
            writeln!(
                text,
                "Single-instance PLONK over GF(2^b) with complete native Ligerito Fast PCS."
            )?;
            writeln!(
                text,
                "\n{:>4} {:>7} {:>9} {:>9} {:>11} {:>16} {:>15} {:>14}",
                "b",
                "Kappa",
                "Tag bits",
                "Copy kappa",
                "Copy F bits",
                "Copy mode",
                "Witness words",
                "Public words"
            )?;
            let widths = doc["widths"].as_array().expect("validated width summaries");
            for row in widths {
                writeln!(
                    text,
                    "{:>4} {:>7} {:>9} {:>10} {:>11} {:>16} {:>15} {:>14}",
                    row["value_bits"],
                    row["kappa"],
                    row["tag_bits"],
                    row["copy_kappa"],
                    row["copy_field_bits"],
                    row["copy_mode"].as_str().unwrap(),
                    row["witness_words"],
                    row["public_words"]
                )?;
            }
            writeln!(
                text,
                "\n{:>4} {:>14} {:>15} {:>13} {:>13} {:>14} {:>16} {:>25}",
                "b",
                "Prover (ms)",
                "Verifier (ms)",
                "Proof (KiB)",
                "RAM (MiB)",
                "Grind (ms)",
                "Copy grind (ms)",
                "Online minus grind (ms)"
            )?;
            for row in widths {
                writeln!(
                    text,
                    "{:>4} {:>14.3} {:>15.3} {:>13.3} {:>13.2} {:>14.3} {:>16.3} {:>25.3}",
                    row["value_bits"],
                    median(row, "prover_ms")?,
                    median(row, "verify_ms")?,
                    size(row)? / 1024.0,
                    metric(&row["ram_mib"])?,
                    median(&row["piop_grinding_ms"], "total_ms")?,
                    median(&row["piop_grinding_ms"], "copy_initial_ms")?,
                    median(row, "online_minus_piop_grinding_ms")?
                )?;
            }
            let names = widths
                .iter()
                .map(|row| format!("b={}", row["value_bits"]))
                .collect::<Vec<_>>();
            let rows = names
                .iter()
                .zip(widths)
                .map(|(name, row)| (name.as_str(), row))
                .collect::<Vec<_>>();
            push_phases(&mut text, &rows)?;
            writeln!(
                text,
                "Online minus grind removes the PIOP grinding measured within each sample."
            )?;
        }
        _ => {
            writeln!(
                text,
                "{} | N = 2^{n} | {threads} thread(s)",
                options.experiment.name()
            )?;
            let geometry = circuit_geometry(n, &options.circuit);
            writeln!(
                text,
                "{} genuine gates, {} native R1CS rows.",
                geometry["genuine_gate_count"], geometry["r1cs_rows"]
            )?;
            if options.experiment == Experiment::PublicMatrix {
                writeln!(
                    text,
                    "Matched public CSC matrices and a shared native Ligerito Fast witness PCS."
                )?;
            } else {
                writeln!(
                    text,
                    "Mikros {} with additive FRI against public-CSC FLOCK R1CS with native Ligerito Fast.",
                    options.protocol
                )?;
            }
            push_comparison_table(&mut text, doc, options)?;
        }
    }
    writeln!(
        text,
        "\nTimes are medians and exclude warmups. RAM is whole-process maximum RSS measured by {}.",
        rss_method()
    )?;
    writeln!(
        text,
        "Warmups {} | measured proofs per worker {} | CPU affinity {}",
        options.plan.warmups, options.plan.reps, doc["cpu_affinity"]
    )?;
    writeln!(
        text,
        "All proofs passed full verification and transcript agreement."
    )?;
    writeln!(
        text,
        "Raw data  {}",
        doc["raw_data"].as_str().expect("raw data path")
    )?;
    Ok(text)
}

fn render_paper(doc: &Value, plan: &SamplePlan) -> Result<String> {
    let n = plan.log_n;
    let mut text = format!(
        "### Table 5. Single-instance arguments for a binary circuit with $N = 2^{{{n}}}$ AND/XOR gates\n\n"
    );
    writeln!(
        text,
        "| Metric | Flock | Mikros | Mikros excl. perm. | Flock/Mikros excl. perm. |"
    )?;
    writeln!(text, "|:---|---:|---:|---:|---:|")?;
    let systems = &doc["systems"];
    let packed = &doc["reports"][0];
    for (title, field, component, scale) in [
        ("Prover time (s)", "prover_ms", "prover_ms", 1000.0),
        ("Verifier time (ms)", "verify_ms", "verifier_ms", 1.0),
        ("Proof size (KiB)", "proof_bytes", "proof_bytes", 1024.0),
    ] {
        let flock = median(&systems["flock"], field)?;
        let mikros = median(&systems["mikros"], field)?;
        let exclusive = metric(
            &series(packed, |row| {
                let parts = &row["constraint_breakdown"];
                Ok(metric(&parts["gate"][component])? + metric(&parts["shared"][component])?)
            })?["median"],
        )?;
        writeln!(
            text,
            "| {title} | {:.2} | {:.2} | {:.2} | {:.2}× |",
            flock / scale,
            mikros / scale,
            exclusive / scale,
            flock / exclusive
        )?;
    }
    writeln!(
        text,
        "| Peak RSS (GiB) | {:.2} | {:.2} | — | — |",
        metric(&systems["flock"]["ram_mib"])? / 1024.0,
        metric(&systems["mikros"]["ram_mib"])? / 1024.0
    )?;
    writeln!(
        text,
        "\n### Online permutation without PCS on the Table 5 circuit\n"
    )?;
    writeln!(
        text,
        "| Metric | Optimized packed (κ=4) | Direct F128 (κ=1) | Speedup |"
    )?;
    writeln!(text, "|:---|---:|---:|---:|")?;
    for (title, fields) in [
        ("Online copy preparation (s)", &["copy_prepare_ms"][..]),
        ("Permutation PIOP prover (s)", &["copy_ms"][..]),
        (
            "Total online permutation prover time without PCS (s)",
            &["copy_prepare_ms", "copy_ms"][..],
        ),
    ] {
        let measure = |report: &Value| -> Result<f64> {
            metric(
                &series(report, |row| {
                    fields
                        .iter()
                        .map(|key| metric(&row["times"][key]))
                        .sum::<Result<f64>>()
                })?["median"],
            )
        };
        let p = measure(packed)?;
        let d = measure(&doc["direct_f128"])?;
        writeln!(
            text,
            "| {title} | {:.3} | {:.3} | {:.2}× |",
            p / 1000.0,
            d / 1000.0,
            d / p
        )?;
    }
    writeln!(
        text,
        "\nBoth modes use the same public labels. Permutation grinding is disabled. Ratios use unrounded samples."
    )?;
    Ok(text)
}

fn rss_method() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS wait4"
    } else {
        "GNU time"
    }
}

pub fn run(args: Vec<String>, worker: &Path, experiment: Experiment) -> Result<()> {
    let Some(options) = parse(args, experiment)? else {
        return Ok(());
    };
    let plan = &options.plan;
    let time_bin = options
        .time_bin
        .as_ref()
        .map(std::fs::canonicalize)
        .transpose()?;
    if let Some(time_bin) = &time_bin {
        let version = std::process::Command::new(time_bin)
            .arg("--version")
            .output()?;
        require(
            version.status.success() && String::from_utf8_lossy(&version.stdout).contains("GNU"),
            "--time-bin must be GNU time",
        )?;
    }
    if experiment == Experiment::Bitwidth {
        for bits in &options.widths {
            let geometry = packing_geometry(plan.log_n, *bits);
            expected_pcs_params(count(&geometry["witness_words"])?)?;
            expected_pcs_params(count(&geometry["public_words"])?)?;
        }
    }
    let output_dir = if experiment.directory() {
        options
            .output
            .parent()
            .ok_or("missing output directory")?
            .to_path_buf()
    } else {
        options.output.with_extension("")
    };
    let folder = bench::unique_dir(&output_dir.join("runs"), experiment.name())?;
    let workers: Vec<String> = match experiment {
        Experiment::Paper => ["mikros", "flock", "mikros-direct-f128"]
            .map(String::from)
            .to_vec(),
        Experiment::Single | Experiment::CircuitSat if options.system != "both" => {
            vec![options.system.clone()]
        }
        Experiment::Bitwidth => options
            .widths
            .iter()
            .map(|bits| format!("b{bits}"))
            .collect(),
        Experiment::Fri => vec!["mikros".into()],
        _ => ["mikros", "flock"].map(String::from).to_vec(),
    };
    let mut reports: Vec<Value> = Vec::new();
    let mut direct_report = None;
    let mut commands = serde_json::Map::new();
    let mut hashes = serde_json::Map::new();
    for name in workers {
        let direct = name == "mikros-direct-f128";
        let bits = name.strip_prefix('b').map(str::parse).transpose()?;
        let mut arguments = worker_args(plan);
        if !experiment.directory() {
            arguments.extend(["--system".into(), name.clone()]);
        }
        if experiment.compare() {
            arguments.extend(["--circuit".into(), options.circuit.clone()]);
            if name != "flock" && options.protocol != "plonk" {
                arguments.extend(["--mikros-protocol".into(), options.protocol.clone()]);
            }
        }
        if let Some(bits) = bits {
            arguments.extend(["--bits".into(), format!("{bits}")]);
        }
        let run = bench::Run {
            directory: &folder,
            label: &name,
            cpu: options.cpu,
            threads: plan.threads,
            time_bin: time_bin.as_deref(),
        };
        let mut command = run.command(worker, &arguments);
        if experiment != Experiment::Bitwidth && experiment != Experiment::PublicMatrix {
            command.env_remove("ADDITIVE_FRI_PROFILE_STAGES");
        }
        let measured = run.run_measured(command)?;
        let rss = measured.rss_kib.ok_or("missing worker peak RSS")?;
        let result = if let Some(bits) = bits {
            parse_width_worker(measured.records, plan, bits, rss)?
        } else if name == "flock" || experiment == Experiment::PublicMatrix {
            parse_native_worker(measured.records, &options, &name, rss)?
        } else {
            parse_fri_worker(measured.records, &options, rss, direct)?
        };
        log_samples(
            &result,
            if bits.is_some() {
                &name
            } else {
                label(&name, experiment)
            },
            plan,
        )?;
        commands.insert(name.clone(), json!(arguments));
        hashes.insert(name.clone(), raw_hashes(&run)?);
        if let Some(previous) = reports.first() {
            if experiment == Experiment::Bitwidth {
                matching_fields(
                    &result["metadata"],
                    &previous["metadata"],
                    &[
                        "log_gates",
                        "instances",
                        "threads",
                        "all_core_threads",
                        "seed",
                        "repetitions",
                        "warmups",
                        "pcs_backend",
                        "target_features",
                    ],
                )?;
            } else {
                same_statement(previous, &result, experiment == Experiment::PublicMatrix)?;
            }
            if direct {
                matching_fields(
                    &result["metadata"],
                    &previous["metadata"],
                    &[
                        "pcs_profile",
                        "witness_pcs_parameters",
                        "public_pcs_parameters",
                    ],
                )?;
            }
        }
        if direct {
            direct_report = Some(result);
        } else {
            reports.push(result);
        }
    }

    let raw_data = options.output.with_extension("json");
    let mut doc = json!({"schema_version":1, "experiment":experiment.name(), "log_n":plan.log_n,
        "instances":1, "threads":plan.threads, "seed":plan.seed, "reps":plan.reps, "warmups":plan.warmups,
        "cpu_affinity":options.affinity, "worker_sha256":bench::sha256(worker)?,
        "rss_instrumentation":{"method":rss_method(), "scope":"whole worker process", "unit":"KiB"},
        "driver_sha256":format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(include_bytes!("circuit_driver.rs"))),
        "worker_arguments":commands, "raw_sha256":hashes, "raw_directory":report_path(&folder),
        "raw_data":report_path(&raw_data),
    });
    match experiment {
        Experiment::Fri => {
            doc["summary"] = summarize(&reports[0], true)?;
            doc["report"] = reports.remove(0);
            doc["worker_arguments"] = doc["worker_arguments"]["mikros"].clone();
            doc["raw_sha256"] = doc["raw_sha256"]["mikros"].clone();
            doc["shared_driver_sha256"] = doc["driver_sha256"].clone();
        }
        Experiment::Bitwidth => {
            doc["bits"] = json!(options.widths);
            doc["widths"] = json!(
                reports
                    .iter()
                    .map(width_summary)
                    .collect::<Result<Vec<_>>>()?
            );
            doc["reports"] = json!(reports);
        }
        _ => {
            let public_matrix = experiment == Experiment::PublicMatrix;
            let mut rows = serde_json::Map::new();
            for report in &reports {
                let system = report["metadata"]["system"]
                    .as_str()
                    .expect("validated system");
                rows.insert(
                    system.into(),
                    comparison_summary(report, system == "mikros", public_matrix)?,
                );
            }
            if experiment.compare() {
                doc["comparison"] = json!("mikros-fri-vs-flock-native");
                doc["selected_system"] = json!(options.system);
                doc["circuit"] = json!(options.circuit);
                doc["mikros_protocol"] = json!(options.protocol);
                doc["circuit_geometry"] = circuit_geometry(plan.log_n, &options.circuit);
            }
            doc["systems"] = Value::Object(rows);
            doc["reports"] = json!(reports);
            if let Some(report) = direct_report {
                doc["direct_f128"] = report;
            }
        }
    }
    let text = render(&doc, &options)?;
    let markdown = (experiment == Experiment::Paper)
        .then(|| render_paper(&doc, plan))
        .transpose()?;
    let paper_path = options.output.with_extension("md");
    for destination in [&options.output, &raw_data]
        .into_iter()
        .chain(markdown.as_ref().map(|_| &paper_path))
    {
        if destination.is_file() {
            let name = destination
                .file_name()
                .expect("report output has a filename");
            std::fs::copy(
                destination,
                folder.join(format!("previous-{}", name.to_string_lossy())),
            )?;
        }
    }
    bench::write_json(&raw_data, &doc)?;
    if let Some(markdown) = markdown {
        bench::write(&paper_path, &markdown)?;
        print!("{markdown}");
    }
    bench::print_log(&options.output, &text)
}
