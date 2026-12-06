#![recursion_limit = "256"]

#[path = "support/bench.rs"]
mod bench;
#[path = "support/binaryspartan.rs"]
mod binaryspartan;
#[allow(dead_code)]
#[path = "support/paper_entry.rs"]
mod paper_entry;
#[allow(dead_code)]
#[path = "../examples/e2e_public_matrix_compare.rs"]
mod worker;

fn main() {
    paper_entry::run_native(binaryspartan::single, worker::run_binaryspartan_comparison);
}
