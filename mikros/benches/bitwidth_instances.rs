//! Field-width sweep: single PLONK and 256-instance packed R1CS, both with F128 FRI.
#![recursion_limit = "256"]

#[path = "support/bench.rs"]
mod bench;
#[path = "support/bitwidth_sweeps.rs"]
mod bitwidth_sweeps;
#[allow(dead_code)]
#[path = "support/circuit_driver.rs"]
mod circuit_driver;
#[allow(dead_code, unused_imports, unused_attributes)]
#[path = "../examples/e2e_r1cs_bitwidth_fri.rs"]
mod multiple_worker;
#[allow(dead_code)]
#[path = "support/paper_entry.rs"]
mod paper_entry;
#[allow(dead_code, unused_imports, unused_attributes)]
#[path = "../examples/e2e_plonk_fri.rs"]
mod single_worker;

fn worker(mut args: Vec<String>) -> Result<(), String> {
    if args.len() < 2 || args[0] != "--case" {
        return Err("worker requires --case single|multiple before other arguments".into());
    }
    let case = args.remove(1);
    args.remove(0);
    match case.as_str() {
        "single" => single_worker::run_with_args(args),
        "multiple" => multiple_worker::run_with_args(args),
        _ => Err(format!("unknown bitwidth experiment case {case}")),
    }
}

fn main() {
    paper_entry::run_native(
        |args, executable| {
            bitwidth_sweeps::run(bitwidth_sweeps::Sweep::Instances, args, executable)
        },
        worker,
    );
}
