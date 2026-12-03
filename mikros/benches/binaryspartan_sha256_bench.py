#!/usr/bin/env python3
"""Three-way single-thread benchmark for 256 SHA-256 compressions."""

import argparse
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys
import tempfile

from binaryspartan_bench import REV, build_open_magnetar, environment, monitor, require, save, ROOT


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--experiment", choices=["binaryspartan-sha256"], help=argparse.SUPPRESS)
    parser.add_argument("--worker-bin", type=Path, required=True, help=argparse.SUPPRESS)
    parser.add_argument("--cpu", type=int, help="pin all three systems to this CPU")
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--output", type=Path, default=Path("target/paper-results/binaryspartan-sha256-256-1t.log"))
    opts = parser.parse_args()
    if opts.reps <= 0 or opts.warmups < 0 or opts.output.suffix != ".log":
        parser.error("require --reps > 0, --warmups >= 0, and a .log output")
    available = os.sched_getaffinity(0)
    cpu = min(available) if opts.cpu is None else opts.cpu
    require(cpu in available, "requested CPU is outside the allowed affinity")
    output = (ROOT / opts.output).resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    records = Path(tempfile.mkdtemp(prefix="binaryspartan-sha256-256-", dir=output.parent))
    env = environment(1)
    env["FLOCK_VERIFY_THREADS"] = "1"
    worker = opts.worker_bin.resolve()
    fixture = records / "fixture.json"
    monitor([worker, "--worker", "--export-fixture", fixture], env, cpu, records, "fixture")

    def measure(command, system):
        memory = records / f"{system}.rss"
        raw = monitor(["/usr/bin/time", "-f", "%M", "-o", memory, *command],
                      env, cpu, records, system)
        meta, *rows = raw
        require(meta["threads"] == 1 and meta["instances"] == 256, f"{system} configuration mismatch")
        require(len(rows) == opts.warmups + opts.reps, f"{system} sample count mismatch")
        for i, row in enumerate(rows):
            require(row["verified"] is True and row["warmup"] is (i < opts.warmups),
                    f"{system} sample failed verification or sampling order")
        rss = memory.read_text(encoding="utf-8").strip().splitlines()[-1]
        require(re.fullmatch("[0-9]+", rss) is not None, f"missing {system} RSS")
        rows_used = rows[opts.warmups:]
        if system == "binaryspartan":
            prover = [row["times"]["prover_ms"] for row in rows_used]
        else:
            prover = [row["prover_ms"] for row in rows_used]
        return {"metadata": meta, "samples": rows, "summary": {
            "prover_ms": statistics.median(prover),
            "verifier_ms": statistics.median(row["verify_ms"] for row in rows_used),
            "proof_bytes": statistics.median(row["proof_bytes"] for row in rows_used),
            "peak_rss_mib": int(rss) / 1024,
        }}

    results = {}
    for system in ("flock", "mikros"):
        results[system] = measure(
            [worker, "--worker", "--hash", "sha256", "--system", system, "--pcs", "native",
             "--matrix", "public", "--instances", 256, "--skip", 7, "--threads", 1,
             "--reps", opts.reps, "--warmups", opts.warmups],
            system,
        )
    with tempfile.TemporaryDirectory(prefix="binaryspartan-sha256-build-") as build_folder:
        opts.stock_only, opts.optimized_only = False, True
        binaries, rustflags = build_open_magnetar(opts, Path(build_folder), env)
        results["binaryspartan"] = measure(
            [binaries["simd"], fixture, 1, opts.reps, opts.warmups], "binaryspartan"
        )

    fm, mm, bm = (results[key]["metadata"] for key in ("flock", "mikros", "binaryspartan"))
    for native_key, spartan_key in (
        ("fixture_digest_blake3", "fixture_digest"),
        ("r1cs_digest_blake3", "matrix_digest"),
        ("prepared_witness_blake3", "witness_digest"),
    ):
        require(fm[native_key] == mm[native_key] == bm[spartan_key],
                f"shared native data mismatch: {native_key}")
    require(fm["matrix_representation"] == mm["matrix_representation"] == "public_csc"
            and fm["baseline_skip"] == mm["baseline_skip"] == 7, "unexpected native protocol settings")
    require(bm["public_bits_per_instance"] == 1024, "SHA-256 public I/O shape mismatch")
    for system in ("flock", "mikros"):
        require(all(row["transcript_match"] for row in results[system]["samples"]),
                f"{system} transcript mismatch")
    labels = {"flock": "FLOCK skip-7", "mikros": "Mikros kappa-128",
              "binaryspartan": "BinarySpartan (open-magnetar, optimized)"}
    lines = [
        "256 independent SHA-256 compressions | shared public R1CS | 1 thread",
        f"CPU {cpu}; {opts.reps} measured proof(s) after {opts.warmups} warmup(s).",
        f"{fm['live_constraint_bits'] // 256} useful and {1 << fm['r1cs_k_log']} padded rows per compression.",
        "Public data per call: 256-bit IV, 512-bit block, and 256-bit output.",
        f"Mikros and FLOCK use native Ligerito Fast; BinarySpartan uses its native BitPCS ({bm['pcs_profile']}).",
        "Proof size uses the native bincode and standalone Construction 1 encodings.",
        "RAM is the whole-process peak RSS from GNU time.",
        "",
        "| System | Prover (ms) | Verifier (ms) | Proof (KiB) | Peak RSS (MiB) |",
        "|---|---:|---:|---:|---:|",
    ]
    for key, result in results.items():
        s = result["summary"]
        lines.append(f"| {labels[key]} | {s['prover_ms']:.3f} | {s['verifier_ms']:.3f} | "
                     f"{s['proof_bytes']/1024:.2f} | {s['peak_rss_mib']:.2f} |")
    rendered = "\n".join(lines) + "\n"
    save(output.with_suffix(".json"), {"revision": REV, "threads": 1, "cpu": cpu,
                                       "rustflags": rustflags, "systems": results})
    output.write_text(rendered, encoding="utf-8")
    print(rendered, end="")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"BinarySpartan SHA-256 comparison failed: {error}", file=sys.stderr)
        sys.exit(1)
