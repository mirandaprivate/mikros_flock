#![recursion_limit = "256"]

#[path = "support/bench.rs"]
mod bench;
#[path = "support/circuit_driver.rs"]
mod circuit_driver;
#[allow(dead_code)]
#[path = "support/paper_entry.rs"]
mod paper_entry;
#[allow(dead_code)]
#[path = "../examples/e2e_plonk_fri_compare.rs"]
mod worker;

fn main() {
    paper_entry::run_native(
        |args, worker| circuit_driver::run(args, worker, circuit_driver::Experiment::Paper),
        worker::run_paper_with_args,
    );
}
