#![recursion_limit = "256"]

#[path = "support/bench.rs"]
mod bench;
#[path = "support/bitwidth_sweeps.rs"]
mod bitwidth_sweeps;
#[allow(dead_code)]
#[path = "support/circuit_driver.rs"]
mod circuit_driver;
#[allow(dead_code)]
#[path = "support/paper_entry.rs"]
mod paper_entry;
#[allow(dead_code, unused_imports, unused_attributes)]
#[path = "../examples/e2e_plonk_bitwidth.rs"]
mod worker;

fn main() {
    paper_entry::run_native(
        |args, executable| bitwidth_sweeps::run(bitwidth_sweeps::Sweep::Sizes, args, executable),
        worker::run_with_args,
    );
}
