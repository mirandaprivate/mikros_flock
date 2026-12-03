//! Shared Cargo entry point. Measurements run in fresh worker processes.

use std::{env, ffi::OsString, fmt::Display, path::PathBuf, process::Command};

pub fn run<E: Display>(experiment: &str, worker: impl FnOnce(Vec<String>) -> Result<(), E>) {
    run_driver("paper_bench.py", experiment, worker);
}

pub fn run_driver<E: Display>(
    script: &str,
    experiment: &str,
    worker: impl FnOnce(Vec<String>) -> Result<(), E>,
) {
    let mut args = cargo_args();
    if args.first().is_some_and(|arg| arg == "--worker") {
        args.remove(0);
        if let Err(error) = worker(args) {
            eprintln!("benchmark worker failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    launch_driver(script, experiment, args, true);
}

/// Launch a driver that builds or locates its own standalone workers.
#[allow(dead_code)]
pub fn run_driver_only(script: &str, experiment: &str) {
    launch_driver(script, experiment, cargo_args(), false);
}

fn cargo_args() -> Vec<String> {
    // Cargo passes this flag even for a custom benchmark harness.
    env::args().skip(1).filter(|arg| arg != "--bench").collect()
}

fn launch_driver(script: &str, experiment: &str, args: Vec<String>, use_current_worker: bool) {
    let result = (|| {
        let python = env::var_os("MIKROS_BENCH_PYTHON")
            .unwrap_or_else(|| OsString::from(if cfg!(windows) { "python" } else { "python3" }));
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("benches")
            .join(script);
        let mut command = Command::new(python);
        command.arg(script).arg("--experiment").arg(experiment);
        if use_current_worker {
            command.arg("--worker-bin").arg(env::current_exe()?);
        }
        command.args(args).status()
    })();
    match result {
        Ok(status) if status.success() => (),
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!("could not run benchmark driver: {error}");
            std::process::exit(1);
        }
    }
}
