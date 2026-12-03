//! Reproduce the single-thread bitwidth sweep for the three standalone PIOPs.

#[allow(dead_code)]
#[path = "support/paper_entry.rs"]
mod paper_entry;

fn main() {
    paper_entry::run_driver_only("pio_bitwidth_bench.py", "pio-bitwidth");
}
