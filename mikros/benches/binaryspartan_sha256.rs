#![recursion_limit = "256"]

#[path = "support/bench.rs"]
mod bench;
#[path = "support/binaryspartan.rs"]
mod binaryspartan;
#[path = "support/paper_entry.rs"]
mod paper_entry;
#[allow(unused_attributes, unused_imports)]
#[path = "../examples/e2e_hash_compare.rs"]
mod worker;
#[allow(unused_imports)]
pub(crate) use worker::{e2e_common, hash_fixture, hash_mikros, hash_single_plonk};

fn main() {
    paper_entry::run_native(binaryspartan::sha256, worker::run_binaryspartan_sha256);
}
