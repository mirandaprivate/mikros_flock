#[path = "support/bench.rs"]
mod bench;
#[path = "support/paper_driver.rs"]
mod paper_driver;
#[path = "support/paper_entry.rs"]
mod paper_entry;
#[allow(dead_code)]
#[path = "univariate_vs_flock.rs"]
mod worker;

fn main() {
    paper_entry::run_native(
        |args, worker| paper_driver::run("hadamard", args, worker),
        worker::run_with_args,
    );
}
