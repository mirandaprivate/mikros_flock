//! Check the native Plonky3 baseline receipts and aggregate complete samples.

#[path = "support/baseline_results.rs"]
mod baseline_results;
#[path = "support/bench.rs"]
mod bench;
#[path = "support/paper_entry.rs"]
mod paper_entry;

use baseline_results::{integer, read_json};
use bench::{Args, Result, median, number, require};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::PathBuf,
};

type Digests = BTreeMap<(u64, u64, String), (Value, String)>;

fn system(row: &Value) -> Result<&str> {
    row["system"]
        .as_str()
        .ok_or_else(|| "missing baseline system".into())
}

fn canonical(name: &str) -> &str {
    match name {
        "dao_thaler_generic" => "dao_thaler",
        "small_field_first_full_extension" => "small_field_first",
        "ghash_full_extension" => "ghash_small_field_first",
        _ => name,
    }
}

fn bytes(n: u64, name: &str) -> Result<u64> {
    let (rounds, per_round, fixed) = match name {
        "flock" => (
            n.checked_sub(6).ok_or("invalid FLOCK log_n")?,
            32,
            16 * 131 + 32,
        ),
        "small_field_first" | "small_field_first_full_extension" => (n, 56, 64),
        _ => (n, 48, 16 * 3 + 8),
    };
    rounds
        .checked_mul(per_round)
        .and_then(|bytes| bytes.checked_add(fixed))
        .ok_or_else(|| "baseline proof length overflow".into())
}

fn validate_batch(
    batch: &[&Value],
    systems: &BTreeSet<&str>,
    n: u64,
    run: u64,
    identities: &mut Digests,
) -> Result<Vec<String>> {
    let names = batch
        .iter()
        .map(|row| system(row))
        .collect::<Result<BTreeSet<_>>>()?;
    require(
        &names == systems && batch.len() == systems.len(),
        "baseline batch system inventory differs",
    )?;
    let mut order = vec![String::new(); batch.len()];
    let common_input = &batch[0]["input_digest"];
    require(
        common_input.as_array().is_some_and(|hash| {
            hash.len() == 32 && hash.iter().all(|b| b.as_u64().is_some_and(|b| b < 256))
        }),
        "invalid input digest",
    )?;
    for row in batch {
        let name = system(row)?;
        let pos: usize = integer(row, "order")?.try_into()?;
        require(
            pos < order.len() && order[pos].is_empty() && integer(row, "run")? == run,
            "baseline trial ordering differs",
        )?;
        order[pos] = name.into();
        require(
            &row["input_digest"] == common_input,
            "baseline methods use different inputs",
        )?;
        require(
            integer(row, "bincode_bytes")? == bytes(n, name)?,
            "baseline proof byte count differs",
        )?;
        let proof = row["proof_digest"]
            .as_str()
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("invalid proof digest")?;
        let identity = (common_input.clone(), proof.to_string());
        let key = (n, run, canonical(name).into());
        require(
            identities.entry(key).or_insert_with(|| identity.clone()) == &identity,
            format!("inconsistent input or proof digest for {name}, 2^{n}, run {run}"),
        )?;
    }
    Ok(order)
}

struct Summary {
    file: String,
    n: u64,
    threads: u64,
    runs: usize,
    system: String,
    prover: f64,
    min: f64,
    max: f64,
    verifier: f64,
    bytes: u64,
}

fn check_stats(summary: &Value, rows: &[&Value], metric: &str) -> Result<()> {
    let values = rows
        .iter()
        .map(|row| number(row, metric))
        .collect::<Result<Vec<_>>>()?;
    let (min, max) = values
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), &x| {
            (min.min(x), max.max(x))
        });
    for (key, expected) in [("median", median(&values)?), ("min", min), ("max", max)] {
        let actual = number(&summary[metric], key)?;
        require(
            (actual - expected).abs() <= 1e-12 * actual.abs().max(expected.abs()),
            format!("baseline {metric} {key} differs from raw samples"),
        )?;
    }
    Ok(())
}

fn collect(
    report: &Value,
    file: &str,
    identities: &mut Digests,
    output: &mut Vec<Summary>,
) -> Result<usize> {
    require(
        report["schema_version"] == 2,
        "historical GHASH data is not native Plonky3",
    )?;
    let metadata = &report["metadata"];
    let n = integer(metadata, "log_n")?;
    let runs = usize::try_from(integer(metadata, "runs")?)?;
    let threads = integer(metadata, "threads")?;
    require(
        threads > 0 && metadata["threads"] == metadata["actual_threads"],
        "baseline thread count mismatch",
    )?;
    let systems = metadata["systems"]
        .as_array()
        .ok_or("missing baseline systems")?;
    let names = systems
        .iter()
        .map(|name| name.as_str().ok_or("invalid baseline system"))
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    require(
        !names.is_empty() && names.len() == systems.len() && runs > 0,
        "invalid baseline experiment shape",
    )?;
    let warmups = report["warmups"]
        .as_array()
        .ok_or("missing baseline warmups")?;
    let samples = report["samples"]
        .as_array()
        .ok_or("missing baseline samples")?;
    require(
        runs.checked_mul(names.len()) == Some(samples.len()) && warmups.len() == names.len(),
        "baseline sample count mismatch",
    )?;
    validate_batch(
        &warmups.iter().collect::<Vec<_>>(),
        &names,
        n,
        0,
        identities,
    )?;
    let mut orders = BTreeSet::new();
    for run in 1..=runs as u64 {
        let batch = samples
            .iter()
            .filter(|row| row["run"] == run)
            .collect::<Vec<_>>();
        orders.insert(validate_batch(&batch, &names, n, run, identities)?);
    }
    if runs == 6 && names.len() == 3 {
        require(
            orders.len() == 6,
            "three-system order does not cover all six permutations",
        )?;
    }
    let summaries = report["summaries"]
        .as_array()
        .ok_or("missing baseline summary")?;
    let summary_names = summaries
        .iter()
        .map(system)
        .collect::<Result<BTreeSet<_>>>()?;
    require(
        summary_names == names && summaries.len() == names.len(),
        "baseline summary inventory differs",
    )?;
    for summary in summaries {
        let name = system(summary)?;
        let rows = samples
            .iter()
            .filter(|row| row["system"] == name)
            .collect::<Vec<_>>();
        for metric in ["prover_ms", "verifier_ms", "input_claim_check_ms"] {
            check_stats(summary, &rows, metric)?;
        }
        let reported_bytes = integer(summary, "bincode_bytes")?;
        require(
            reported_bytes == bytes(n, name)?,
            "baseline summary proof byte count differs",
        )?;
        output.push(Summary {
            file: file.into(),
            n,
            threads,
            runs,
            system: name.into(),
            prover: number(&summary["prover_ms"], "median")?,
            min: number(&summary["prover_ms"], "min")?,
            max: number(&summary["prover_ms"], "max")?,
            verifier: number(&summary["verifier_ms"], "median")?,
            bytes: reported_bytes,
        });
    }
    Ok(samples.len() + warmups.len())
}

fn csv_field(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn run(args: Vec<String>) -> Result<()> {
    let mut args = Args::new(args);
    if args.flag("--help") || args.flag("-h") {
        println!(
            "cargo bench -p mikros --bench plonky3_hadamard_summary -- [--input baseline/results/plonky3] [--output baseline/PLONKY3_BENCHMARKS.md]"
        );
        return Ok(());
    }
    let input = bench::output(&args.value("--input", PathBuf::from("baseline/results/plonky3"))?);
    let output =
        bench::output(&args.value("--output", PathBuf::from("baseline/PLONKY3_BENCHMARKS.md"))?);
    args.finish()?;
    let mut paths = fs::read_dir(&input)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
    paths.sort();
    require(
        !paths.is_empty(),
        "no Plonky3 baseline reports found; run the baseline Hadamard benchmark first",
    )?;
    let mut summaries = Vec::new();
    let mut identities = Digests::new();
    let mut proof_count = 0;
    let mut first = Value::Null;
    for path in &paths {
        let report = read_json(path)?;
        let metadata = &report["metadata"];
        if first.is_null() {
            first = metadata.clone();
        }
        require(
            metadata["sources_blake3"].is_string()
                && metadata["sources_blake3"] == first["sources_blake3"],
            "mixed source builds",
        )?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid baseline filename")?;
        proof_count += collect(&report, name, &mut identities, &mut summaries)
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    let mut markdown = format!(
        "# 直接调用本地 Plonky3 的 Hadamard 比较\n\n\
         CPU {}。Rust `{}`。源码摘要 `{}`。\n\n\
         输入是相同的 packed F2 数据，关系为 AB−C。FLOCK 采用 skip 6。表中仅计 PIOP，排除 PCS、grinding 和源输入检查。\n\n\
         Small-field-first 使用原生 Plonky3 BinaryField8/BinaryField128，\
         packed bits 转换和 C 的求值计入证明时间。Dao–Thaler 和 FLOCK 使用 GHASH F128。\n\n\
         原生 BinaryField8 packing width 为 {}。编译 flags 为 `{}`。\n\n\
         | N | 线程 | 系统 | 样本数 | Prover 中位数 (ms) | Min–max (ms) | Verifier (ms) | Proof (B) |\n\
         |---:|---:|---|---:|---:|---:|---:|---:|\n",
        first["cpu"].as_str().unwrap_or("unknown"),
        first["rustc"].as_str().unwrap_or("unknown"),
        first["sources_blake3"].as_str().unwrap_or("unknown"),
        first["native_base_packing_width"],
        first["rustflags"].as_str().unwrap_or("unknown"),
    );
    let mut csv =
        "file,log_n,threads,runs,system,prover_ms,min_ms,max_ms,verifier_ms,bincode_bytes\n"
            .to_owned();
    summaries.sort_by(|a, b| (a.n, a.threads, &a.system).cmp(&(b.n, b.threads, &b.system)));
    for row in summaries {
        writeln!(
            markdown,
            "| 2^{} | {} | {} | {} | {:.3} | {:.3}–{:.3} | {:.4} | {} |",
            row.n,
            row.threads,
            row.system,
            row.runs,
            row.prover,
            row.min,
            row.max,
            row.verifier,
            row.bytes
        )?;
        writeln!(
            csv,
            "{},{},{},{},{},{},{},{},{},{}",
            csv_field(&row.file),
            row.n,
            row.threads,
            row.runs,
            csv_field(&row.system),
            row.prover,
            row.min,
            row.max,
            row.verifier,
            row.bytes
        )?;
    }
    writeln!(
        markdown,
        "\n原始实验对 {proof_count} 份证明（含预热）执行了验证、transcript 一致性与源输入检查。汇总核对了输入标识、证明摘要、消息大小与统计量。"
    )?;
    bench::write(&input.join("summary.csv"), &csv)?;
    bench::print_log(&output, &markdown)
}

fn main() {
    paper_entry::run_native_driver(run);
}
