#!/usr/bin/env python3
"""Compare verified Mikros and open-magnetar BinarySpartan public R1CS proofs."""

import argparse
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile

from paper_bench import ROOT, environment, number, require, run_streamed, save


UPSTREAM = "https://github.com/Lulzx/open-magnetar.git"
REV = "febfc0e66f5809e034dd1afac78202bd4882de27"
SOURCE = ROOT / "BinarySpartan"
LABELS = {
    "mikros": "Mikros",
    "stock": "BinarySpartan (open-magnetar)",
    "simd": "BinarySpartan (+SIMD +sparse indexing)",
}


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--experiment", choices=["binaryspartan"], help=argparse.SUPPRESS)
    parser.add_argument("--worker-bin", type=Path, required=True, help=argparse.SUPPRESS)
    parser.add_argument("--log-n", type=int, default=16, help="log2 of genuine AND/XOR gates")
    parser.add_argument("--threads", type=int, default=1)
    parser.add_argument("--cpu", type=int, help="pin both workers to this CPU in a one-thread run")
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--seed", type=int, default=97)
    variant = parser.add_mutually_exclusive_group()
    variant.add_argument("--stock-only", action="store_true", help="omit the extra SIMD build")
    variant.add_argument("--optimized-only", action="store_true", help="omit the upstream scalar build")
    parser.add_argument("--output", type=Path, help="text report path, ending in .log")
    opts = parser.parse_args()
    if not 14 <= opts.log_n <= 30 or min(opts.threads, opts.reps) < 1 or opts.warmups < 0:
        parser.error("require log-n in 14..30, positive threads/reps, and nonnegative warmups")
    if opts.cpu is not None and (opts.cpu < 0 or opts.threads != 1):
        parser.error("--cpu requires a nonnegative CPU and --threads 1")
    if not 0 <= opts.seed < 1 << 64:
        parser.error("--seed must fit an unsigned 64-bit integer")
    opts.output = (ROOT / (opts.output or f"target/paper-results/binaryspartan-2-{opts.log_n}.log")).resolve()
    if opts.output.suffix != ".log":
        parser.error("--output must end in .log")
    return opts


def build_open_magnetar(opts, folder, env):
    """Build the vendored implementation with and without the bulk SIMD feature."""
    build_env = dict(env)
    build_env.setdefault("RUSTFLAGS", "-C target-cpu=native")
    target = folder / "cargo"
    cargo = os.environ.get("CARGO", "cargo")
    build = [cargo, "build", "--locked", "--release", "--manifest-path", str(SOURCE / "Cargo.toml"),
             "-p", "binaryspartan-worker", "--target-dir", str(target)]
    modes = ["stock"] if opts.stock_only else ["simd"] if opts.optimized_only else ["stock", "simd"]
    result = {}
    suffix = ".exe" if os.name == "nt" else ""
    for mode in modes:
        cmd = build + (["--features", "simd"] if mode == "simd" else [])
        subprocess.run(cmd, cwd=ROOT, env=build_env, check=True)
        result[mode] = folder / f"binaryspartan-{mode}{suffix}"
        shutil.copy2(target / "release" / ("binaryspartan-worker" + suffix), result[mode])
    return result, build_env.get("CARGO_ENCODED_RUSTFLAGS", build_env["RUSTFLAGS"])


def monitor(command, env, cpu, records, name):
    with (records / f"{name}.stdout").open("w", encoding="utf-8") as out, \
            (records / f"{name}.stderr").open("w", encoding="utf-8") as err:
        code = run_streamed(list(map(str, command)), cwd=ROOT, env=env, stdout=out, stderr=err,
                            cpu=cpu, label=f"binaryspartan:{name}")
    require(code == 0, f"{name} failed (exit {code}); diagnostics: {records}")
    with (records / f"{name}.stdout").open(encoding="utf-8") as out:
        return [json.loads(line) for line in out if line.strip()]


def values(mode, records, reps, warmups, opts):
    meta, *rows = records
    require(meta["type"] == ("metadata" if mode == "mikros" else "config") and meta["log_gates"] == opts.log_n
            and meta["threads"] == opts.threads, "worker metadata mismatch")
    require(len(rows) == reps + warmups, "unexpected sample count")
    for i, row in enumerate(rows):
        require(row["type"] == "sample" and row["warmup"] is (i < warmups)
                and row["verified"] is True, "sample failed full proof verification")
        number(row["verify_ms"])
        number(row["proof_bytes"])
    samples = []
    for row in rows[warmups:]:
        times = row["times"]
        verify = row["verifier_times"]
        if mode == "mikros":
            proof_piop = sum(times[key] for key in
                             ("matrix_apply_ms", "gates_ms", "linear_prepare_ms", "lincheck_input_ms", "lincheck_ms"))
            verify_piop = verify["gates_ms"] + verify["lincheck_ms"]
            opening = times["witness_pcs_open_ms"]
            prover_ms = times["prover_ms"] - times["serialization_ms"]
            verifier_ms = row["verify_ms"] - row["deserialization_ms"]
        else:
            proof_piop, verify_piop, opening = times["piop_ms"], verify["piop_ms"], times["open_ms"]
            prover_ms, verifier_ms = times["prover_ms"], row["verify_ms"]
        samples.append({
            "piop_ms": proof_piop, "piop_verify_ms": verify_piop, "commit_ms": times["commit_ms"],
            "open_ms": opening, "prover_ms": prover_ms,
            "verifier_ms": verifier_ms, "proof_bytes": row["proof_bytes"],
        })
    return meta, {key: statistics.median(row[key] for row in samples) for key in samples[0]}, rows


def main():
    opts = parse_args()
    opts.output.parent.mkdir(parents=True, exist_ok=True)
    records = Path(tempfile.mkdtemp(prefix=f"binaryspartan-2-{opts.log_n}-", dir=opts.output.parent))
    env = environment(opts.threads)
    cpu = opts.cpu
    if hasattr(os, "sched_getaffinity"):
        available = os.sched_getaffinity(0)
        if cpu is None and opts.threads == 1:
            cpu = min(available)
        require(cpu is None or cpu in available, "requested CPU is outside the allowed affinity")
    else:
        require(cpu is None, "CPU affinity requires Linux")
    mikros = [opts.worker_bin, "--worker", "--log-gates", opts.log_n,
              "--threads", opts.threads, "--seed", opts.seed]
    fixture = records / "fixture.json"
    export = mikros + ["--export-fixture", fixture, "--repetitions", 1, "--warmups", 0]
    monitor(export, env, cpu, records, "fixture")
    with tempfile.TemporaryDirectory(prefix="mikros-binaryspartan-") as build_folder:
        bins, rustflags = build_open_magnetar(opts, Path(build_folder), env)
        results = {}
        for mode in ["mikros", *bins]:
            if mode == "mikros":
                command = mikros + ["--repetitions", opts.reps, "--warmups", opts.warmups]
                memory = mikros + ["--repetitions", 1, "--warmups", 0]
            else:
                command = [bins[mode], fixture, opts.threads, opts.reps, opts.warmups]
                memory = [bins[mode], fixture, opts.threads, 1, 0]
            raw = monitor(command, env, cpu, records, mode)
            meta, summary, samples = values(mode, raw, opts.reps, opts.warmups, opts)
            if opts.reps == 1 and opts.warmups == 0:
                memory_sample = samples[0]
            else:
                mem_raw = monitor(memory, env, cpu, records, f"{mode}-rss")
                _, _, mem_samples = values(mode, mem_raw, 1, 0, opts)
                memory_sample = mem_samples[0]
            summary["ram_mib"] = number(memory_sample["peak_rss_kib"]) / 1024
            results[mode] = {"metadata": meta, "summary": summary, "samples": samples}
        for mode in bins:
            for key in ("fixture_digest", "matrix_digest", "witness_digest"):
                require(results[mode]["metadata"][key] == results["mikros"]["metadata"][key],
                        f"{mode} uses a different source circuit, matrices, or witness ({key})")
        if "simd" in results and "stock" in results:
            for stock, simd in zip(results["stock"]["samples"], results["simd"]["samples"]):
                require(stock["proof_sha256"] == simd["proof_sha256"],
                        "SIMD changed the BinarySpartan proof bytes")
    note = [
        f"Binary circuit SAT | 2^{opts.log_n} AND/XOR gates | {opts.threads} thread(s)",
        f"open-magnetar {REV} | same public R1CS up to column permutation",
        "PIOP includes online matrix work and public matrix checks. PIOP grinding is disabled.",
        "Full proofs use native PCS profiles: Mikros FLOCK Ligerito Fast and open-magnetar BitPCS.",
        "PCS parameters, hashes, witness layout, and number of openings differ.",
        "Proof size uses Mikros bincode and the standalone Construction 1 encoding.",
        "Prover and verifier totals exclude proof serialization and deserialization.",
        "RAM is fresh-process VmHWM sampled after proving, before verification, including setup.",
        f"{opts.reps} measured proof(s) after {opts.warmups} warmup(s); pinned CPU: {cpu}",
        "",
        f"{'System':<38} {'PIOP P/V (ms)':>21} {'Commit/Open (ms)':>23} {'E2E P/V (ms)':>23} {'Proof (KiB)':>12} {'RAM (MiB)':>11}",
    ]
    for mode, result in results.items():
        s = result["summary"]
        note.append(f"{LABELS[mode]:<38} {s['piop_ms']:>9.3f}/{s['piop_verify_ms']:<11.3f}"
                    f" {s['commit_ms']:>10.3f}/{s['open_ms']:<12.3f}"
                    f" {s['prover_ms']:>10.3f}/{s['verifier_ms']:<12.3f}"
                    f" {s['proof_bytes']/1024:>12.2f} {s['ram_mib']:>11.2f}")
    note += ["", f"Native feature metadata and raw samples: {opts.output.with_suffix('.json')}",
             f"Worker output: {records}"]
    rendered = "\n".join(note) + "\n"
    save(opts.output.with_suffix(".json"), {
        "upstream": UPSTREAM, "upstream_revision": REV, "log_gates": opts.log_n,
        "threads": opts.threads, "cpu": cpu, "rustflags": rustflags, "systems": results,
    })
    opts.output.write_text(rendered, encoding="utf-8")
    print(rendered, end="")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"BinarySpartan comparison failed: {error}", file=sys.stderr)
        sys.exit(1)
