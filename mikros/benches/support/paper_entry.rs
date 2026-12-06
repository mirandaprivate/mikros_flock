//! Shared Cargo entry point. Measurements run in fresh worker processes.

#![allow(dead_code)]

use std::{env, fmt::Display, path::Path};

pub fn run_native<D: Display, W: Display>(
    driver: impl FnOnce(Vec<String>, &Path) -> Result<(), D>,
    worker: impl FnOnce(Vec<String>) -> Result<(), W>,
) {
    let mut args = cargo_args();
    if args.first().is_some_and(|arg| arg == "--worker") {
        args.remove(0);
        exit_on_error(worker(args));
    } else {
        match env::current_exe() {
            Ok(executable) => exit_on_error(driver(args, &executable)),
            Err(error) => exit_on_error(Err(error)),
        }
    }
}

pub fn run_native_driver<E: Display>(driver: impl FnOnce(Vec<String>) -> Result<(), E>) {
    exit_on_error(driver(cargo_args()));
}

fn exit_on_error<E: Display>(result: Result<(), E>) {
    if let Err(error) = result {
        eprintln!("benchmark failed: {error}");
        std::process::exit(1);
    }
}

fn cargo_args() -> Vec<String> {
    // Cargo passes this flag even for a custom benchmark harness.
    env::args().skip(1).filter(|arg| arg != "--bench").collect()
}
