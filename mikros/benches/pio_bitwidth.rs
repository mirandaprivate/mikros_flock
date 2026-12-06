//! Reproduce the single-thread bitwidth sweep for the three standalone PIOPs.

#[path = "support/bench.rs"]
mod bench;
#[path = "support/pio_bitwidth.rs"]
mod pio_bitwidth;

fn main() -> bench::Result<()> {
    pio_bitwidth::run(pio_bitwidth::Mode::Frozen)
}
