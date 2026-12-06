//! Run and validate the standalone FLINT arithmetic benchmark or pool completed runs.

#[path = "support/baseline_results.rs"]
mod baseline_results;
#[path = "support/bench.rs"]
mod bench;
#[path = "support/flint_fields.rs"]
mod flint_fields;
#[path = "support/paper_entry.rs"]
mod paper_entry;

use baseline_results::{CsvRow, capture, col, csv, float, integer, read_json, unsigned};
use bench::{Args, Result, Run, median, require};
use flint_fields::PROFILES;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

const OPS: [&str; 7] = ["add", "sub", "mul", "square", "scale", "inverse", "fold"];

struct Statistics {
    wall: f64,
    cpu: f64,
    min: f64,
    max: f64,
    mad: f64,
    count: usize,
}

fn statistics(rows: &[&CsvRow]) -> Result<Statistics> {
    let times = rows
        .iter()
        .map(|row| float(row, "ns_per_op"))
        .collect::<Result<Vec<_>>>()?;
    let wall = median(&times)?;
    let cpu = median(
        &rows
            .iter()
            .map(|row| float(row, "cpu_ns_per_op"))
            .collect::<Result<Vec<_>>>()?,
    )?;
    let (min, max) = times
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), &n| {
            (min.min(n), max.max(n))
        });
    let mad = median(&times.iter().map(|n| (n - wall).abs()).collect::<Vec<_>>())?;
    Ok(Statistics {
        wall,
        cpu,
        min,
        max,
        mad,
        count: times.len(),
    })
}

fn create_output(path: Option<PathBuf>, label: &str) -> Result<PathBuf> {
    if let Some(path) = path {
        let path = bench::output(&path);
        fs::create_dir_all(path.parent().ok_or("missing output parent")?)?;
        fs::create_dir(&path)?;
        Ok(path)
    } else {
        bench::unique_dir(
            &bench::output(Path::new("target/paper-results/flint")),
            label,
        )
    }
}

fn validate_fields(metadata: &Value) -> Result<()> {
    require(
        metadata["threads"] == 1 && metadata["flint_bits"] == 64,
        "FLINT harness must use one thread and 64-bit coefficients",
    )?;
    let fields = metadata["fields"]
        .as_array()
        .ok_or("missing FLINT field metadata")?;
    require(fields.len() == PROFILES.len(), "FLINT field count differs")?;
    for ((name, p, degree, extra), field) in PROFILES.into_iter().zip(fields) {
        require(
            field["name"] == name
                && field["p"] == p.to_string()
                && field["degree"] == degree
                && field["polynomial"] == format!("X^{degree}-{extra}"),
            format!("unexpected FLINT field profile {name}"),
        )?;
    }
    Ok(())
}

fn grouped<'a>(rows: &'a [CsvRow], name: &str, operation: &str) -> Vec<&'a CsvRow> {
    rows.iter()
        .filter(|row| {
            col(row, "field").is_ok_and(|value| value == name)
                && col(row, "operation").is_ok_and(|value| value == operation)
        })
        .collect()
}

fn validate_raw(rows: &[CsvRow], reps: usize) -> Result<()> {
    require(
        (PROFILES.len() * OPS.len()).checked_mul(reps) == Some(rows.len()),
        "unexpected FLINT sample count",
    )?;
    for (name, p, degree, _) in PROFILES {
        for operation in OPS {
            let rows = grouped(rows, name, operation);
            let samples = rows
                .iter()
                .map(|row| unsigned(row, "rep"))
                .collect::<Result<BTreeSet<_>>>()?;
            require(
                rows.len() == reps && samples.iter().copied().eq(1..=reps),
                format!("{name}/{operation} repetition inventory differs"),
            )?;
            let operations = rows
                .iter()
                .map(|row| unsigned(row, "operations"))
                .collect::<Result<BTreeSet<_>>>()?;
            require(
                operations.len() == 1 && operations.first().is_some_and(|&n| n > 0),
                format!("{name}/{operation} calibration changed during repetitions"),
            )?;
            for row in rows {
                require(
                    col(row, "p")?.parse::<u64>()? == p && unsigned(row, "degree")? == degree,
                    format!("{name}/{operation} raw field parameters differ"),
                )?;
                float(row, "ns_per_op")?;
                float(row, "cpu_ns_per_op")?;
            }
        }
    }
    Ok(())
}

fn summarize(out: &Path, rows: &[CsvRow], pooled: bool) -> Result<String> {
    let mut csv = if pooled {
        String::from(
            "field,degree,operation,samples,median_ns_per_op,min_ns_per_op,max_ns_per_op,mad_ns,mops\n",
        )
    } else {
        String::from(
            "field,p,degree,operation,reps,median_ns_per_op,min_ns_per_op,max_ns_per_op,median_mops,median_cpu_ns_per_op,median_abs_deviation_ns\n",
        )
    };
    let mut text = String::from(concat!(
        "| Field | Degree | Add (ns) | Sub (ns) | Multiply (ns) | Square (ns) | Scale (ns) | Inverse (ns) | Fold (ns) |\n",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    ));
    for (name, p, degree, _) in PROFILES {
        write!(text, "| {name} | {degree} |")?;
        for operation in OPS {
            let stat = statistics(&grouped(rows, name, operation))?;
            let mops = 1000. / stat.wall;
            if pooled {
                writeln!(
                    csv,
                    "{name},{degree},{operation},{},{},{},{},{},{mops}",
                    stat.count, stat.wall, stat.min, stat.max, stat.mad
                )?;
            } else {
                writeln!(
                    csv,
                    "{name},{p},{degree},{operation},{},{},{},{},{mops},{},{}",
                    stat.count, stat.wall, stat.min, stat.max, stat.cpu, stat.mad
                )?;
            }
            write!(text, " {:.2} |", stat.wall)?;
        }
        text.push('\n');
    }
    bench::write(&out.join("summary.csv"), &csv)?;
    Ok(text)
}

fn pool(out: &Path, runs: &str) -> Result<()> {
    let runs = runs
        .split(',')
        .map(|path| bench::output(Path::new(path)))
        .collect::<Vec<_>>();
    require(runs.len() >= 2, "pool at least two completed FLINT runs")?;
    let mut all_rows = Vec::new();
    let mut raw_csv = String::new();
    let mut headers = Vec::new();
    let mut checks = 0;
    for source in &runs {
        let completion = read_json(&source.join("completion.json"))?;
        let environment = read_json(&source.join("environment.json"))?;
        require(
            completion["passed"] == true && environment["sanitized_harness"] == false,
            format!("{} is incomplete or sanitized", source.display()),
        )?;
        checks += integer(&completion, "independent_oracle_checks")?;
        let fields = read_json(&source.join("field_metadata.json"))?;
        validate_fields(&fields)?;
        let (columns, rows) = csv(&source.join("raw.csv"))?;
        validate_raw(&rows, integer(&fields, "reps")?.try_into()?)?;
        if headers.is_empty() {
            headers = columns.clone();
            writeln!(raw_csv, "{},run", columns.join(","))?;
        }
        require(columns == headers, "pooled FLINT CSV schemas differ")?;
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid run name")?
            .replace('"', "\"\"");
        for row in &rows {
            let values = headers
                .iter()
                .map(|key| col(row, key))
                .collect::<Result<Vec<_>>>()?;
            writeln!(raw_csv, "{},\"{name}\"", values.join(","))?;
        }
        all_rows.extend(rows);
    }
    bench::write(&out.join("raw_combined.csv"), &raw_csv)?;
    let table = summarize(out, &all_rows, true)?;
    bench::write_json(
        &out.join("provenance.json"),
        &json!({
            "runs": runs, "raw_samples": all_rows.len(), "oracle_checks": checks,
            "aggregation": "Median over all ns/op samples, with equal weight per sample.",
        }),
    )?;
    baseline_results::table(out, "table.md", &table)
}

fn experiment(out: &Path, reps: usize, ms: f64, cpu: usize, sanitize: bool) -> Result<()> {
    let source = bench::root().join("baseline/gruen/flint_bench");
    let prefix = source.join("deps/prefix");
    require(
        prefix.join("include/flint/flint.h").is_file(),
        "Run bash baseline/gruen/flint_bench/setup.sh to build FLINT locally first",
    )?;
    let binary = out.join(if sanitize {
        "flint-bench-sanitize"
    } else {
        "flint-bench"
    });
    let mut compile = Command::new("gcc");
    compile.args([
        "-std=c11",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-O3",
        "-march=native",
    ]);
    if sanitize {
        compile.args([
            "-O1",
            "-g",
            "-fsanitize=address,undefined",
            "-fno-omit-frame-pointer",
        ]);
    }
    compile
        .arg(source.join("bench.c"))
        .arg(format!("-I{}", prefix.join("include").display()))
        .arg(format!("-L{}", prefix.join("lib").display()))
        .arg(format!("-Wl,-rpath,{}", prefix.join("lib").display()))
        .args(["-lflint", "-lmpfr", "-lgmp", "-lm", "-o"])
        .arg(&binary);
    let compile_command = std::iter::once(compile.get_program())
        .chain(compile.get_args())
        .map(|part| part.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let status = compile.status()?;
    require(
        status.success(),
        format!("could not build FLINT C harness ({status})"),
    )?;
    let independent = flint_fields::verify()?;
    bench::write_json(&out.join("rust_validation.json"), &independent)?;
    let args = vec![
        out.to_str().ok_or("non-UTF-8 output directory")?.into(),
        reps.to_string(),
        ms.to_string(),
    ];
    let runner = Run {
        directory: out,
        label: "execution",
        cpu: Some(cpu),
        threads: 1,
        time_bin: None,
    };
    let command = runner.command(&binary, &args);
    let command_line = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|part| part.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let links = capture("ldd", &[binary.to_str().ok_or("non-UTF-8 binary path")?])?;
    let metadata = json!({
        "timestamp_utc": capture("date", &["-u", "+%FT%TZ"])?,
        "platform": capture("uname", &["-a"])?,
        "cpu_info": capture("lscpu", &[])?,
        "compiler": capture("gcc", &["--version"])?,
        "compile_command": compile_command, "command": command_line,
        "sanitized_harness": sanitize, "library_sanitized": false, "pinned_logical_cpu": cpu,
        "linked_libraries": links,
        "process_snapshot_before": capture("ps", &["-eo", "pid,comm,pcpu", "--sort=-pcpu"])?,
        "seed": "SplitMix64 with 0x464c494e5442454e XOR the base modulus, using rejection sampling",
        "measurement": "CLOCK_MONOTONIC wall time plus CLOCK_THREAD_CPUTIME_ID, with no overhead subtraction",
        "workload": "256 independent random input pairs processed repeatedly in fixed non-aliasing buffers",
        "scope": "Public fq_nmod API throughput including library-internal work and allocations; setup, input generation, oracle verification and harness allocation excluded",
    });
    let mut inputs = vec![
        source.join("bench.c"),
        source.join("setup.sh"),
        bench::root().join("mikros/benches/flint_arithmetic.rs"),
        bench::root().join("mikros/benches/support/flint_fields.rs"),
        prefix.join("lib/libflint.so"),
        binary.clone(),
    ];
    // Hash the actual dynamic runtimes resolved by the local loader.
    for line in links.lines() {
        if let Some((name, path)) = line.split_once("=>") {
            if name.trim().starts_with("libgmp.so") || name.trim().starts_with("libmpfr.so") {
                inputs.push(PathBuf::from(
                    path.split_whitespace()
                        .next()
                        .ok_or("missing FLINT runtime")?,
                ));
            }
        }
    }
    let hashes = inputs
        .iter()
        .map(|path| Ok((path, bench::sha256(path)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    bench::write_json(&out.join("sha256.json"), &json!(hashes))?;
    for log in ["configure.log", "download-sha256.txt"] {
        let path = source.join("build").join(log);
        if path.is_file() {
            fs::copy(path, out.join(log))?;
        }
    }
    bench::write_json(&out.join("environment.json"), &metadata)?;
    let started = Instant::now();
    let execution = runner.run_raw(command)?;
    let mut log = execution.stdout;
    log.push_str(&fs::read_to_string(runner.path("stderr"))?);
    bench::write(&out.join("execution.log"), &log)?;
    let fields = read_json(&out.join("field_metadata.json"))?;
    validate_fields(&fields)?;
    let c_validation = read_json(&out.join("c_validation.json"))?;
    require(
        c_validation["passed"] == true,
        "FLINT independent C arithmetic validation failed",
    )?;
    let (_, rows) = csv(&out.join("raw.csv"))?;
    validate_raw(&rows, reps)?;
    let table = summarize(out, &rows, false)?;
    bench::write_json(
        &out.join("completion.json"),
        &json!({
            "passed": true, "elapsed_seconds": started.elapsed().as_secs_f64(),
            "samples": rows.len(), "independent_oracle_checks": integer(&c_validation, "independent_oracle_checks")?,
            "rust_irreducibility_passed": true,
            "process_snapshot_after": capture("ps", &["-eo", "pid,comm,pcpu", "--sort=-pcpu"])?,
        }),
    )?;
    baseline_results::table(out, "table.md", &table)
}

fn run(args: Vec<String>) -> Result<()> {
    let mut args = Args::new(args);
    if args.flag("--help") || args.flag("-h") {
        println!(
            "{}",
            concat!(
                "cargo bench -p mikros --bench flint_arithmetic -- [--reps 9] [--ms 150] [--cpu 2] [--sanitize] [--out NEW_DIRECTORY]\n",
                "cargo bench -p mikros --bench flint_arithmetic -- --merge RUN1,RUN2 --out NEW_DIRECTORY\n",
                "cargo bench -p mikros --bench flint_arithmetic -- --verify-fields",
            )
        );
        return Ok(());
    }
    if args.flag("--verify-fields") {
        args.finish()?;
        println!(
            "{}",
            serde_json::to_string_pretty(&flint_fields::verify()?)?
        );
        return Ok(());
    }
    let output = args.optional::<PathBuf>("--out")?;
    if let Some(runs) = args.optional::<String>("--merge")? {
        args.finish()?;
        return pool(&create_output(output, "pooled")?, &runs);
    }
    let reps = args.value("--reps", 9usize)?;
    let ms = args.value("--ms", 150.)?;
    let cpu = bench::cpu(Some(args.value("--cpu", 2usize)?), 1)?.ok_or("missing CPU pin")?;
    let sanitize = args.flag("--sanitize");
    args.finish()?;
    require(
        (1..=50).contains(&reps) && (10.0..=2000.0).contains(&ms),
        "reps must be 1..50 and ms must be 10..2000",
    )?;
    experiment(
        &create_output(output, "arithmetic")?,
        reps,
        ms,
        cpu,
        sanitize,
    )
}

fn main() {
    paper_entry::run_native_driver(run);
}
