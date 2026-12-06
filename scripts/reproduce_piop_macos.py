#!/usr/bin/env python3
"""Reproduce frozen-paper PIOPs on macOS with native RSS instrumentation."""

import argparse
from datetime import datetime, timezone
import difflib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "mikros" / "benches"))
import pio_bitwidth_bench as paper
from paper_bench import digest, environment, report_path, require, run_streamed, save

RSS_FILES = (
    "mikros/benches/inner_product_bitwidth.rs",
    "mikros/benches/hadamard_bitwidth.rs",
    "mikros/examples/permutation_component_n20.rs",
)
LINUX_BODY = '''    std::fs::read_to_string("/proc/self/status")
        .expect("read Linux process status")
        .lines()
        .find_map(|line| line.strip_prefix(label)?.split_whitespace().next()?.parse().ok())'''
MAC_BODY = '''    #[cfg(target_os = "macos")]
    {
        macos_process_status_kib(label)
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_to_string("/proc/self/status")
            .expect("read Linux process status")
            .lines()
            .find_map(|line| line.strip_prefix(label)?.split_whitespace().next()?.parse().ok())
    }'''
MAC_HELPER = '''
// Local reproduction adapter only: Darwin reports ru_maxrss in bytes.
// The prover timer and all proof/source checks are unchanged.
#[cfg(target_os = "macos")]
fn macos_process_status_kib(label: &str) -> Option<u64> {
    #[repr(C)]
    struct Rusage {
        user_time: [i64; 2],
        system_time: [i64; 2],
        max_rss: i64,
        counters: [i64; 13],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut core::ffi::c_void, size: i32) -> i32;
    }
    if label == "VmHWM:" {
        let mut usage = Rusage {
            user_time: [0; 2], system_time: [0; 2], max_rss: 0, counters: [0; 13],
        };
        // SAFETY: Rusage matches the 64-bit Darwin ABI and points to writable storage.
        assert_eq!(unsafe { getrusage(0, &mut usage) }, 0, "getrusage failed");
        Some((usage.max_rss as u64).div_ceil(1024))
    } else if label == "VmRSS:" {
        // PROC_PIDTASKINFO = 4; proc_taskinfo is 96 bytes, with resident bytes second.
        let mut task = [0u64; 12];
        // SAFETY: the buffer has the ABI size and the call concerns this process only.
        let read = unsafe {
            proc_pidinfo(std::process::id() as i32, 4, 0, task.as_mut_ptr().cast(), 96)
        };
        assert_eq!(read, 96, "proc_pidinfo(PROC_PIDTASKINFO) failed");
        Some(task[1].div_ceil(1024))
    } else {
        panic!("unsupported RSS label: {label}");
    }
}
'''


def probe(command):
    """Record diagnostic failures rather than silently dropping metadata."""
    result = {"command": command, "captured_utc": datetime.now(timezone.utc).isoformat()}
    try:
        process = subprocess.run(command, capture_output=True, text=True, timeout=15)
        result.update(returncode=process.returncode, stdout=process.stdout, stderr=process.stderr)
    except (OSError, subprocess.TimeoutExpired) as error:
        result.update(returncode=None, error=str(error))
    return result


def host_metadata():
    # Query named fields; full hardware inventories can disclose device identifiers.
    keys = ("machdep.cpu.brand_string", "hw.model", "hw.memsize", "hw.ncpu", "hw.physicalcpu",
            "hw.logicalcpu", "hw.perflevel0.physicalcpu", "hw.perflevel1.physicalcpu")
    return {
        "system": platform.system(), "release": platform.release(), "machine": platform.machine(),
        "os_version": probe(["/usr/bin/sw_vers"]),
        "cpu_memory": {key: probe(["/usr/sbin/sysctl", "-n", key]) for key in keys},
        "rustc_paper_toolchain": probe(["rustup", "run", paper.PAPER_TOOLCHAIN, "rustc", "--version", "--verbose"]),
    }


def memory_snapshot(path):
    save(path, {"vm_stat": probe(["/usr/bin/vm_stat"]),
                "swapusage": probe(["/usr/sbin/sysctl", "vm.swapusage"])})


def prepare_source(directory):
    cache = ROOT / "target" / "pio-bitwidth-paper" / paper.PAPER_SOURCE_SHA256[:16]
    cache.mkdir(parents=True, exist_ok=True)
    original, historical_manifest = paper.historical_source(cache)
    source = ROOT / "target" / "local-reproduction" / "pio-source"
    if not source.exists():
        shutil.copytree(original, source)
    original_files = {p.relative_to(original).as_posix(): p for p in original.rglob("*") if p.is_file()}
    actual_files = {p.relative_to(source).as_posix() for p in source.rglob("*") if p.is_file()}
    require(actual_files == original_files.keys(), "local source inventory differs from frozen archive")
    changes, patches = {}, []
    for name, frozen in original_files.items():
        target = source / name
        if name in RSS_FILES:
            before = frozen.read_text(encoding="utf-8")
            require(before.count(LINUX_BODY) == 1, f"unexpected RSS implementation in {name}")
            after = before.replace(LINUX_BODY, MAC_BODY) + MAC_HELPER
            require(target.read_text(encoding="utf-8") in (before, after),
                    f"unexpected existing local modification: {name}")
            target.write_text(after, encoding="utf-8")
            changes[name] = {"frozen_sha256": digest(frozen), "macos_sha256": digest(target)}
            patches.extend(difflib.unified_diff(before.splitlines(keepends=True), after.splitlines(keepends=True),
                                               fromfile="a/" + name, tofile="b/" + name))
        else:
            require(digest(target) == digest(frozen), f"non-RSS source modification: {name}")
    patch = directory / "macos-rss.patch"
    patch.write_text("".join(patches), encoding="utf-8")
    metadata = {
        "source_archive_sha256": paper.PAPER_SOURCE_SHA256,
        "historical_manifest_sha256": historical_manifest,
        "frozen_source": report_path(original), "source": report_path(source),
        "modified_files": changes, "patch_sha256": digest(patch),
        "modification_scope": "RSS readers only; protocol, timers, sources and checks unchanged",
    }
    save(directory / "source-adapter.json", metadata)
    return source, metadata


def discover_workers(options):
    manifest = options.output_dir / "workers.json"
    if manifest.exists():
        doc = json.loads(manifest.read_text(encoding="utf-8"))
        workers = {key: (ROOT / value).resolve() for key, value in doc["workers"].items()}
        require(all(digest(path) == doc["workers_sha256"][key] for key, path in workers.items()),
                "previously recorded worker binary changed")
        return workers
    target = options.source.parent / "cargo-target" / "release"
    workers = {}
    for name, component in paper.TARGETS.items():
        candidates = ([target / "examples" / name] if component == "permutation"
                      else list((target / "deps").glob(name + "-*")))
        candidates = [path for path in candidates if path.is_file() and os.access(path, os.X_OK)
                      and path.suffix != ".d"]
        require(len(candidates) == 1, f"expected one built {name} worker, found {candidates}")
        workers[component] = candidates[0]
    return workers


def measure(options, directory, component, bits, seed, phase):
    label = f"{component}-b{bits}-{phase}-s{seed}"
    raw = directory / (label + ".jsonl")
    reps, warmups = paper.sample_counts(phase)
    command = [str(options.workers[component])]
    if component == "permutation":
        command += [str(options.log_n), str(bits), "1", str(reps), str(warmups), str(seed)]
        if getattr(options, "compact_permutation_fixture", False):
            command.append("--compact-fixture")
        if getattr(options, "permutation_checkpoints", False):
            command.append("--checkpoints")
    else:
        command += ["--log-n", str(options.log_n), "--bits", str(bits), "--threads", "1",
                    "--reps", str(reps), "--warmups", str(warmups), "--seed", str(seed)]
    env = {key: value for key, value in environment(1).items()
           if not key.startswith(("MALLOC_", "FLOCK_", "RAYON_")) and key != "GLIBC_TUNABLES"}
    if phase == "rss":
        env["MIKROS_COMPONENT_RSS"] = "1"
    if phase == "rss" and options.memory_diagnostics:
        memory_snapshot(directory / (label + ".before.memory.json"))
    with raw.open("w", encoding="utf-8") as out, (directory / (label + ".stderr")).open("w", encoding="utf-8") as err:
        status = run_streamed(command, cwd=options.source, env=env, stdout=out, stderr=err, label=label)
    if phase == "rss" and options.memory_diagnostics:
        memory_snapshot(directory / (label + ".after.memory.json"))
    require(status == 0, f"{label}: worker failed ({status}); diagnostics: {report_path(directory)}")
    return paper.read_samples(raw, component, options.log_n, bits, seed, phase)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log-n", type=int, default=20)
    parser.add_argument("--output-dir", type=Path, default=ROOT / "target/local-reproduction/piop")
    parser.add_argument("--prepare-only", action="store_true", help="extract and patch RSS adapters; do not build or measure")
    parser.add_argument("--build-only", action="store_true", help="prepare and build; do not measure")
    parser.add_argument("--skip-build", action="store_true", help="reuse workers.json or binaries in local cargo-target")
    parser.add_argument("--memory-diagnostics", action="store_true", help="save vm_stat/swapusage before and after RSS-only workers")
    options = parser.parse_args()
    require(platform.system() == "Darwin", "this adapter is specifically for macOS")
    require(14 <= options.log_n <= 30, "log-n must be 14..30")
    options.output_dir = options.output_dir.resolve()
    options.output_dir.mkdir(parents=True, exist_ok=True)
    options.source, source_metadata = prepare_source(options.output_dir)
    print(f"Prepared source: {options.source}", flush=True)
    if options.prepare_only:
        return
    directory = options.output_dir / "runs" / str(time.time_ns())
    directory.mkdir(parents=True)
    options.workers = (discover_workers(options) if options.skip_build
                       else paper.build_workers(directory, options.source))
    host = host_metadata()
    save(directory / "host.json", host)
    worker_metadata = {
        **source_metadata, "toolchain": paper.PAPER_TOOLCHAIN, "profile": "bench",
        "rustflags": "-C target-cpu=native", "cpu_affinity": None,
        "platform": platform.platform(), "machine": platform.machine(),
        "workers": {key: report_path(path) for key, path in options.workers.items()},
        "workers_sha256": {key: digest(path) for key, path in options.workers.items()},
        "driver_sha256": digest(__file__),
        "host": host, "host_metadata_sha256": digest(directory / "host.json"),
        "rss_method": "Darwin getrusage(RUSAGE_SELF).ru_maxrss bytes / 1024, sampled immediately after proving",
        "memory_diagnostics": options.memory_diagnostics,
    }
    save(options.output_dir / "workers.json", worker_metadata)
    save(directory / "workers.json", worker_metadata)
    if options.build_only:
        return
    timings = {(c, bits): [] for c in paper.COMPONENTS for bits in paper.WIDTHS}
    cold = {key: [] for key in timings}
    for suite in (("permutation",), ("inner-product", "hadamard")):
        for i, seed in enumerate(paper.SEEDS[:2]):
            widths = paper.WIDTHS if i == 0 else paper.WIDTHS[::-1]
            components = suite if i == 0 else suite[::-1]
            for bits in widths:
                for component in components:
                    timings[component, bits] += measure(options, directory, component, bits, seed, "timing")
        for seed in paper.SEEDS:
            for bits in paper.WIDTHS:
                for component in suite:
                    cold[component, bits] += measure(options, directory, component, bits, seed, "rss")
    options.cpu = "unavailable on macOS"
    table = paper.render(options, directory, timings, cold).replace(
        f"All runs pin one worker to CPU {options.cpu}. Times are medians",
        "macOS schedules one worker without CPU pinning. Times are medians",
    ).replace("All three standalone workers are built from the frozen paper source.",
              "Workers use the frozen paper source with only Linux RSS readers adapted to macOS.\n"
              "Peak RSS uses Darwin getrusage, converted from bytes; allocator/OS overhead differs from Linux.")
    doc = {
        "metadata": worker_metadata, "log_n": options.log_n, "threads": 1,
        "sampling": {"timing_seeds": list(paper.SEEDS[:2]), "reps_per_seed": 5, "warmups_per_seed": 2,
                     "rss_seeds": list(paper.SEEDS), "rss_reps": 1, "rss_warmups": 0},
        "raw_directory": report_path(directory),
        "timing": [{"component": c, "bits": b, "samples": rows} for (c, b), rows in timings.items()],
        "rss": [{"component": c, "bits": b, "samples": rows} for (c, b), rows in cold.items()],
    }
    save(options.output_dir / "pio_bitwidth.json", doc)
    (options.output_dir / "pio_bitwidth.md").write_text(table, encoding="utf-8")
    print(table, end="")


if __name__ == "__main__":
    try:
        main()
    except (AttributeError, KeyError, OSError, ValueError) as error:
        print(f"macOS PIOP reproduction failed: {error}", file=sys.stderr)
        sys.exit(1)
