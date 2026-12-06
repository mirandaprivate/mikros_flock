//! Regressions for the memory guard and resume receipts of the native sweeps.
#![cfg(target_os = "linux")]

#[path = "../benches/support/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "../benches/support/sweep_process.rs"]
mod sweep_process;

use std::{cell::Cell, fs, path::Path, time::Duration};

#[test]
fn live_rss_guard_stops_its_private_worker() -> bench::Result<()> {
    let directory = bench::unique_dir(
        &bench::root().join("target/paper-results/guard-tests"),
        "live-rss",
    )?;
    let pid = Cell::new(0);
    let outcome = sweep_process::CaseRun {
        directory: &directory,
        label: "live-rss-test",
        cpu: None,
        threads: 1,
        time_bin: Path::new("/usr/bin/time"),
        guard: sweep_process::Guard {
            reserve_gib: 0.0,
            limit_gib: Some(1.0 / (1u64 << 30) as f64),
            poll: Duration::from_millis(25),
        },
    }
    .run(Path::new("/usr/bin/sleep"), &["20".into()], |worker| {
        pid.set(worker);
        Ok(())
    })?;
    assert!(outcome.guarded);
    assert_eq!(outcome.guard_reason, Some("worker memory budget"));
    assert!(outcome.maximum_owned_rss_gib > 0.0);
    assert!(!sweep_process::process_alive(pid.get()));
    assert!(fs::metadata(directory.join("memory.jsonl"))?.len() > 0);
    Ok(())
}

#[test]
fn interrupted_or_failed_resource_receipt_cannot_resume_as_success() -> bench::Result<()> {
    let directory = bench::unique_dir(
        &bench::root().join("target/paper-results/guard-tests"),
        "resume",
    )?;
    bench::write(
        &directory.join("resource.txt"),
        "Maximum resident set size (kbytes): 1\nExit status: 1\n",
    )?;
    bench::write(&directory.join("stdout.txt"), "{\"verified\":true}\n")?;
    assert!(sweep_process::read_measurement(&directory).is_err());
    bench::write(
        &directory.join("resource.txt"),
        "Maximum resident set size (kbytes): 1\nExit status: 0\n",
    )?;
    assert_eq!(sweep_process::read_measurement(&directory)?.1, 1);
    Ok(())
}
