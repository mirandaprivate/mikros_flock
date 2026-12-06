//! Run the verified single-thread Grüen/Mikros comparison with reproducible inputs.

#[path = "support/baseline_results.rs"]
mod baseline_results;
#[path = "support/bench.rs"]
mod bench;
#[path = "support/paper_entry.rs"]
mod paper_entry;

use baseline_results::{capture, col, csv, float, read_json};
use bench::{Args, Result, Run, require};
use serde_json::json;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

const TOOLCHAIN: &str = "nightly-2026-03-21";

fn hash_sources(
    root: &Path,
    directory: &Path,
    hashes: &mut BTreeMap<PathBuf, String>,
) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            hash_sources(root, &path, hashes)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            hashes.insert(path.strip_prefix(root)?.into(), bench::sha256(&path)?);
        }
    }
    Ok(())
}

fn run(args: Vec<String>) -> Result<()> {
    let mut args = Args::new(args);
    if args.flag("--help") || args.flag("-h") {
        println!(
            "cargo bench -p mikros --bench gruen_mikros -- --out NEW_DIRECTORY [--n 12,16,20] [--reps 8] [--cpu 2] [--fields Goldilocks,KoalaBear]"
        );
        return Ok(());
    }
    let n = args.value("--n", String::from("12,16,20"))?;
    let reps = args.value("--reps", 8usize)?;
    let fields = args.value("--fields", String::from("Goldilocks,KoalaBear"))?;
    let cpu = bench::cpu(Some(args.value("--cpu", 2usize)?), 1)?.ok_or("missing CPU pin")?;
    let output = bench::output(
        &args
            .optional::<PathBuf>("--out")?
            .ok_or("--out is required")?,
    );
    require(reps > 0, "reps must be positive")?;
    args.finish()?;
    fs::create_dir_all(output.parent().ok_or("missing output parent")?)?;
    fs::create_dir(&output)?;
    let root = bench::root();
    let source = root.join("baseline/gruen");
    let target = root.join("target/gruen-mikros-worker");
    let mut source_hashes = BTreeMap::new();
    for name in ["src", "tests"] {
        hash_sources(&root, &source.join(name), &mut source_hashes)?;
    }
    for name in [
        "baseline/gruen/Cargo.toml",
        "baseline/gruen/Cargo.lock",
        "mikros/benches/gruen_mikros.rs",
    ] {
        source_hashes.insert(PathBuf::from(name), bench::sha256(&root.join(name))?);
    }
    let status = Command::new("rustup")
        .args([
            "run",
            TOOLCHAIN,
            "cargo",
            "build",
            "--locked",
            "--release",
            "--bin",
            "gruen-mikros-bench",
            "--manifest-path",
        ])
        .arg(source.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&source)
        .status()?;
    require(
        status.success(),
        format!("could not build Grüen worker ({status})"),
    )?;
    let binary = target
        .join("release")
        .join(format!("gruen-mikros-bench{}", env::consts::EXE_SUFFIX));
    let binary_sha = bench::sha256(&binary)?;
    let options = vec![
        "--n".into(),
        n.clone(),
        "--reps".into(),
        reps.to_string(),
        "--fields".into(),
        fields.clone(),
        "--out".into(),
        output.to_str().ok_or("non-UTF-8 output directory")?.into(),
    ];
    let runner = Run {
        directory: &output,
        label: "execution",
        cpu: Some(cpu),
        threads: 1,
        time_bin: Some(Path::new("/usr/bin/time")),
    };
    let mut command = runner.command(&binary, &options);
    command.current_dir(&source);
    let command_line = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|part| part.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let metadata = json!({
        "timestamp_utc": capture("date", &["-u", "+%FT%TZ"])?,
        "platform": capture("uname", &["-a"])?,
        "rustc": capture("rustup", &["run", TOOLCHAIN, "rustc", "--version", "--verbose"])?,
        "cpu": capture("lscpu", &[])?,
        "process_snapshot_before": capture("ps", &["-eo", "pid,comm,pcpu", "--sort=-pcpu"])?,
        "command": command_line, "binary_sha256": binary_sha, "source_sha256": source_hashes,
        "timing": "Single-thread prover includes setup and cleanup. Input generation, deterministic challenge tape and independent source checks are outside the prover timer.",
        "order": "One warmup per method, then cyclic rotation across four methods.",
        "backend": "Shared scalar Rust u128 modular arithmetic",
        "field_profiles": {
            "Goldilocks": {"p": "18446744069414584321", "degree": 2, "polynomial": "X^2-7", "basis": "1,X", "bytes": 16},
            "KoalaBear": {"p": "2130706433", "degree": 4, "polynomial": "X^4-3", "basis": "1,X^2,X,X^3", "bytes": 16},
        },
    });
    bench::write_json(&output.join("metadata.json"), &metadata)?;
    let started = Instant::now();
    let run = runner.run_raw(command)?;
    bench::write(&output.join("execution.log"), &run.stdout)?;
    let source_unchanged = source_hashes.iter().all(|(path, expected)| {
        bench::sha256(&root.join(path)).is_ok_and(|actual| actual == *expected)
    });
    let binary_unchanged = bench::sha256(&binary)? == binary_sha;
    let (_, raw) = csv(&output.join("raw.csv"))?;
    let (_, summary) = csv(&output.join("summary.csv"))?;
    let groups = fields
        .split(',')
        .count()
        .checked_mul(n.split(',').count())
        .and_then(|count| count.checked_mul(4))
        .ok_or("Grüen group count overflow")?;
    require(
        groups.checked_mul(reps) == Some(raw.len()) && summary.len() == groups,
        "incomplete Grüen sample inventory",
    )?;
    for row in &raw {
        require(
            col(row, "verified")? == "true" && col(row, "mikros_pair_equal")? == "true",
            "Grüen proof verification or paired Mikros messages differ",
        )?;
        float(row, "total_ms")?;
    }
    let validation = json!({
        "exit_code": run.status.code(), "wall_seconds": started.elapsed().as_secs_f64(),
        "whole_run_child_maxrss_kib": run.rss_kib,
        "rss_scope": "whole benchmark process, excluding compilation",
        "binary_unchanged": binary_unchanged, "source_unchanged": source_unchanged,
        "raw_rows": raw.len(), "summary_rows": summary.len(),
        "all_proofs_verified": true, "paired_mikros_messages_equal": true,
        "completion": read_json(&output.join("completion.json"))?,
        "passed": binary_unchanged && source_unchanged,
    });
    bench::write_json(&output.join("validation.json"), &validation)?;
    require(
        binary_unchanged && source_unchanged,
        "Grüen input sources or worker changed",
    )?;
    print!("{}", run.stdout);
    println!("{}", serde_json::to_string_pretty(&validation)?);
    Ok(())
}

fn main() {
    paper_entry::run_native_driver(run);
}
