#!/usr/bin/env python3
"""Run Table 5's existing single_instance workers on macOS, without CPU pinning.

Build with the paper toolchain and release profile, then pass the executable:
  cargo +nightly-2026-03-21 bench --profile release --locked -p mikros \
      --bench single_instance --no-run
  python3 scripts/reproduce_single_macos.py --worker-bin target/release/deps/single_instance-...

No protocol implementation is changed. BSD time reports whole-process peak RSS
in bytes. The original workers' Linux-only /proc RSS placeholders remain in raw
stdout; a separately saved parser input substitutes the BSD measurement for 0.
"""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import platform
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "mikros" / "benches"))

import fri_flock_compare_bench as comparison
from paper_bench import digest, report_path, require, run_streamed, save


def parse_options(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--worker-bin", required=True, type=Path)
    parser.add_argument("--log-n", type=int, default=25)
    parser.add_argument("--reps", type=int, default=1)
    parser.add_argument("--warmups", type=int, default=0)
    parser.add_argument("--seed", type=int, default=97)
    parser.add_argument("--output-dir", type=Path, default=Path("target/local-reproduction/single-macos"))
    options = parser.parse_args(argv)
    if not 14 <= options.log_n <= 29:
        parser.error("--log-n must be between 14 and 29 for the paper copy-tag mode")
    if not 1 <= options.reps <= 100 or not 0 <= options.warmups <= 10:
        parser.error("require 1..100 repetitions and 0..10 warmups")
    if not 0 <= options.seed < 1 << 64:
        parser.error("--seed must fit an unsigned 64-bit integer")
    options.worker_bin = options.worker_bin.resolve()
    options.output_dir = options.output_dir.resolve()
    options.threads = 1
    options.circuit = "paired"
    options.mikros_protocol = "plonk"
    options.experiment = comparison.PAPER_EXPERIMENT
    options.system = "both"
    return options


def bsd_peak_rss_kib(text):
    matches = re.findall(r"^\s*(\d+)\s+maximum resident set size\s*$", text, re.M)
    require(len(matches) == 1 and int(matches[0]) > 0, "missing or duplicate BSD time maximum resident set size")
    return int(matches[0]) / 1024


def parser_input(text, rss_kib):
    records = [json.loads(line) for line in text.splitlines() if line.strip()]
    substitutions = 0
    for row in records:
        if row.get("type") == "sample" and row.get("peak_rss_kib") == 0:
            # /proc/self/status does not exist on macOS. This field is only
            # ancillary instrumentation; timings and proof checks are untouched.
            row["peak_rss_kib"] = rss_kib
            substitutions += 1
    return "".join(json.dumps(row) + "\n" for row in records), substitutions


def validate_paper_mode(report):
    require(report["metadata"].get("copy_grinding_enabled") is False,
            "single_instance paper mode must disable permutation grinding")
    for row in report["samples"]:
        require(row.get("copy_nonce_count") == 0 and row["piop_grinding_ms"]["copy_ms"] == 0,
                "unexpected permutation grinding")


def probe(command):
    """Keep unavailable macOS diagnostics visible without failing a benchmark."""
    result = {"command": command, "captured_utc": datetime.now(timezone.utc).isoformat()}
    try:
        process = subprocess.run(command, capture_output=True, text=True, timeout=15)
        result.update(returncode=process.returncode, stdout=process.stdout, stderr=process.stderr)
    except (OSError, subprocess.TimeoutExpired) as error:
        result.update(returncode=None, error=str(error))
    return result


def host_metadata():
    # Query named fields rather than system_profiler's full hardware inventory,
    # which contains serial numbers and device identifiers.
    keys = ("machdep.cpu.brand_string", "hw.model", "hw.memsize", "hw.ncpu", "hw.physicalcpu",
            "hw.logicalcpu", "hw.perflevel0.physicalcpu", "hw.perflevel1.physicalcpu")
    return {
        "system": platform.system(), "release": platform.release(), "machine": platform.machine(),
        "os_version": probe(["/usr/bin/sw_vers"]),
        "cpu_memory": {key: probe(["/usr/sbin/sysctl", "-n", key]) for key in keys},
        "rustc_paper_toolchain": probe(["rustup", "run", "nightly-2026-03-21", "rustc", "--version", "--verbose"]),
    }


def memory_snapshot(path):
    save(path, {"vm_stat": probe(["/usr/bin/vm_stat"]),
                "swapusage": probe(["/usr/sbin/sysctl", "vm.swapusage"])})


def run(options):
    require(platform.system() == "Darwin", "this runner requires macOS BSD time RSS units")
    require(options.worker_bin.is_file(), "compiled single_instance worker is missing")
    require(Path("/usr/bin/time").is_file(), "macOS /usr/bin/time is required")
    # Separate runs preserve previous measurements, including partially failed ones.
    folder = options.output_dir / "runs" / (datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{time.time_ns()}")
    folder.mkdir(parents=True)
    host = host_metadata()
    save(folder / "host.json", host)
    reports, commands, hashes, substitutions = [], {}, {}, {}
    direct_report = None
    for worker in (*comparison.SYSTEMS, comparison.DIRECT_WORKER):
        direct = worker == comparison.DIRECT_WORKER
        system = "mikros" if direct else worker
        args = ["--worker", "--system", worker, "--circuit", "paired", "--log-gates", str(options.log_n),
                "--threads", "1", "--repetitions", str(options.reps), "--warmups", str(options.warmups),
                "--seed", str(options.seed)]
        command = ["/usr/bin/time", "-l", str(options.worker_bin), *args]
        stdout_path = folder / f"{worker}.stdout.txt"
        stderr_path = folder / f"{worker}.stderr.txt"
        before_path = folder / f"{worker}.before.memory.json"
        after_path = folder / f"{worker}.after.memory.json"
        memory_snapshot(before_path)
        with stdout_path.open("w", encoding="utf-8") as stdout, stderr_path.open("w", encoding="utf-8") as stderr:
            result = run_streamed(command, cwd=ROOT, env=comparison.fri.worker_environment(1),
                                  stdout=stdout, stderr=stderr, cpu=None, label=f"macos-2-{options.log_n}:{worker}")
        memory_snapshot(after_path)
        require(result == 0, f"{worker} worker failed (exit {result}); diagnostics: {report_path(folder)}")
        rss = bsd_peak_rss_kib(stderr_path.read_text(encoding="utf-8"))
        normalized, count = parser_input(stdout_path.read_text(encoding="utf-8"), rss)
        normalized_path = folder / f"{worker}.parser-input.jsonl"
        normalized_path.write_text(normalized, encoding="utf-8")
        report = comparison.parse_worker(normalized, options, system, rss, direct_f128=direct)
        if system == "mikros":
            validate_paper_mode(report)
        if direct:
            packed = reports[0]
            require(report["comparison_statement"] == packed["comparison_statement"],
                    "direct F128 and packed workers must use the same circuit statement")
            for key in ("pcs_profile", "witness_pcs_parameters", "public_pcs_parameters"):
                require(report["metadata"][key] == packed["metadata"][key],
                        f"direct F128 and packed workers must match {key}")
            direct_report = report
        else:
            reports.append(report)
        commands[worker] = command
        hashes[worker] = {path.name: digest(path) for path in
                          (stdout_path, stderr_path, normalized_path, before_path, after_path)}
        substitutions[worker] = count
        for row in report["samples"]:
            print(f"[{worker}] {'warmup' if row['warmup'] else 'sample'} {row['repetition'] + 1}: "
                  f"prover={row['times']['prover_ms']:.3f} ms verifier={row['verify_ms']:.3f} ms "
                  f"proof={row['proof_bytes']} B peak RSS={rss / 1024:.2f} MiB", flush=True)
    output = folder / "single_instance"
    doc = {
        "schema_version": 1, "experiment": comparison.PAPER_EXPERIMENT,
        "comparison": "mikros-fri-vs-flock-native", "selected_system": "both", "circuit": "paired",
        "mikros_protocol": "plonk", "circuit_geometry": comparison.native.circuit_geometry(options.log_n),
        "log_n": options.log_n, "instances": 1, "threads": 1, "reps": options.reps, "warmups": options.warmups,
        "seed": options.seed, "cpu_affinity": None, "cpu_pinning": False,
        "host": host, "host_metadata_sha256": digest(folder / "host.json"),
        "build_profile_expected": "release", "build_rustflags_expected": "-C target-cpu=native",
        "systems": comparison.build_summary(reports), "reports": reports, "direct_f128": direct_report,
        "worker_sha256": digest(options.worker_bin), "driver_sha256": digest(__file__),
        "parser_sha256": {"comparison": digest(comparison.__file__), "fri": digest(comparison.fri.__file__),
                          "shared_fri": digest(comparison.fri.common.__file__), "flock": digest(comparison.native.__file__)},
        "worker_arguments": commands, "raw_directory": report_path(folder), "raw_sha256": hashes,
        "raw_data": report_path(output.with_suffix(".json")), "rss_instrumentation": {
            "method": "macOS BSD /usr/bin/time -l whole-process maximum resident set size",
            "native_unit": "bytes", "normalized_unit": "KiB", "proc_placeholder_substitutions": substitutions,
            "parser_input_adjustment": "Only sample peak_rss_kib=0 is replaced with BSD whole-process RSS. Original stdout retained.",
        },
        "memory_diagnostics": "Before/after each worker: vm_stat and sysctl vm.swapusage. Failed probes retain exit status or error and do not interrupt measurement.",
    }
    git = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True)
    if git.returncode == 0:
        doc["git_commit"] = git.stdout.strip()
    notes = ("macOS local reproduction; one worker thread, without CPU pinning.\n"
             "RSS uses macOS BSD time whole-process peak in bytes, converted to KiB.\n"
             "The worker's unavailable /proc RSS=0 is substituted only in separately saved parser input; raw stdout is retained.\n\n")
    log = comparison.render_report(doc).replace("GNU time maximum RSS", "macOS BSD time maximum RSS")
    log = log.replace("CPU affinity: None.", "CPU scheduling: macOS scheduler, without CPU pinning.")
    markdown = comparison.render_paper_tables(doc)
    save(output.with_suffix(".json"), doc)
    output.with_suffix(".log").write_text(notes + log, encoding="utf-8")
    output.with_suffix(".md").write_text(notes + markdown, encoding="utf-8")
    (options.output_dir / "latest.txt").write_text(str(output.with_suffix(".json")) + "\n", encoding="utf-8")
    print(notes + markdown, end="", flush=True)
    print(f"Results: {report_path(output.with_suffix('.json'))}", flush=True)
    return doc


if __name__ == "__main__":
    try:
        run(parse_options())
    except (ValueError, OSError, KeyError, TypeError) as error:
        print(f"macOS single-instance reproduction failed: {error}", file=sys.stderr)
        sys.exit(1)
