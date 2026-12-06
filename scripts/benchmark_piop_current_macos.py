#!/usr/bin/env python3
"""Measure all three PIOPs linked against the complete current workspace.

The paper's fixtures, timer boundaries and sampling schedule are retained.
The benchmark-only Laurent helpers retain the frozen fixture with a documented
adapter for a removed optional legacy API. Current libraries are built in the
root target directory, without a source overlay.
"""

import argparse
import csv
from datetime import datetime, timezone
import difflib
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
from statistics import median
import subprocess
import sys
import tarfile
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "mikros" / "benches"))
import pio_bitwidth_bench as paper
import reproduce_piop_macos as mac
from paper_bench import digest, proof_size, report_path, require, run_streamed, save

EXAMPLES = {"inner-product": "inner_product_bitwidth", "hadamard": "hadamard_bitwidth",
            "permutation": "permutation_bitwidth"}
SAMPLING = {"timing_seeds": [97, 98], "reps_per_seed": 5, "warmups_per_seed": 2,
            "rss_seeds": [97, 98, 99], "rss_reps": 1, "rss_warmups": 0}
HEX = re.compile(r"[0-9a-f]{64}\Z")


def git(*args):
    result = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True)
    require(result.returncode == 0, result.stderr)
    return result.stdout


def source_snapshot():
    names = git("ls-files", "--cached", "--others", "--exclude-standard", "-z").split("\0")
    selected = {name for name in names if name and (
        name in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml", ".cargo/config")
        or (name.startswith(("mikros/", "crates/")) and Path(name).suffix in (".rs", ".toml", ".lock")))}
    selected.update({Path(__file__).relative_to(ROOT).as_posix(),
                     Path(mac.__file__).relative_to(ROOT).as_posix(),
                     Path(paper.__file__).relative_to(ROOT).as_posix(), "mikros/benches/paper_bench.py",
                     paper.PAPER_SOURCE.relative_to(ROOT).as_posix()})
    files = {}
    for name in sorted(selected):
        path = ROOT / name
        require(path.is_file() and path.resolve().is_relative_to(ROOT), f"missing or external source file: {name}")
        files[name] = digest(path)
    canonical = json.dumps(files, sort_keys=True, separators=(",", ":")).encode()
    return {"files": files, "inventory_sha256": hashlib.sha256(canonical).hexdigest()}


def helper_provenance():
    require(digest(paper.PAPER_SOURCE) == paper.PAPER_SOURCE_SHA256, "frozen fixture archive changed")
    result = {}
    with tarfile.open(paper.PAPER_SOURCE, "r:gz") as archive:
        for name in ("ip_coefficients.rs", "packed_subfield_ip.rs"):
            archived = f"mikros/benches/support/{name}"
            current = ROOT / "mikros/examples/bitwidth_support" / name
            frozen = archive.extractfile(archived).read()
            frozen_sha = hashlib.sha256(frozen).hexdigest()
            require(current.is_file(), f"missing benchmark-only helper: {current}")
            actual = current.read_bytes()
            if name == "packed_subfield_ip.rs":
                removed = '''    if mode == "gfni" {
        if let Some(projected) =
            mikros_permutation::packed::project_bit_linear_words(words, &bit_weights)
        {
            return projected;
        }
    }
'''
                strip_docs = lambda data: "".join(line for line in data.decode().splitlines(keepends=True)
                                                  if not line.lstrip().startswith("//!"))
                require(frozen.decode().count(removed) == 1, "unexpected frozen optional API shape")
                require(strip_docs(actual) in (strip_docs(frozen), strip_docs(frozen.replace(removed.encode(), b"", 1))),
                        "packed-subfield helper has changes beyond the documented optional legacy API adapter")
            result[current.relative_to(ROOT).as_posix()] = {
                "sha256": digest(current), "frozen_sha256": frozen_sha, "archive_member": archived,
                "matches_frozen": actual == frozen,
                "adapter_diff": "".join(difflib.unified_diff(frozen.decode().splitlines(keepends=True),
                    actual.decode().splitlines(keepends=True), fromfile=archived,
                    tofile=current.relative_to(ROOT).as_posix())),
            }
    native = ROOT / "mikros/examples/bitwidth_support/ip_coefficients/aarch64.rs"
    if native.is_file():
        result[native.relative_to(ROOT).as_posix()] = {"sha256": digest(native), "archive_member": None}
    return {"archive": report_path(paper.PAPER_SOURCE), "archive_sha256": paper.PAPER_SOURCE_SHA256,
            "helpers": result, "scope": "Current Laurent helpers link the workspace libraries and retain the archived dataset. Source hashes and diffs record the optional API adapter and architecture-specific coefficient kernel."}


def fixed_workers():
    workers = {component: ROOT / "target/release/examples" / name for component, name in EXAMPLES.items()}
    for component, path in workers.items():
        require(path.is_file() and os.access(path, os.X_OK), f"missing executable for {component}: {path}")
        require(path.resolve() == path, f"worker must be the root target executable, not an overlay symlink: {path}")
    return workers


def build_workers(directory):
    command = ["rustup", "run", paper.PAPER_TOOLCHAIN, "cargo", "build", "--profile", "bench", "--locked",
               "--offline", "-p", "mikros", "--target-dir", str(ROOT / "target"), "--message-format=json"]
    for name in EXAMPLES.values():
        command.extend(("--example", name))
    env = os.environ.copy()
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    env.pop("CARGO_BUILD_TARGET", None)
    env["RUSTFLAGS"] = "-C target-cpu=native"
    stdout_path, stderr_path = directory / "build.jsonl", directory / "build.stderr"
    with stdout_path.open("w", encoding="utf-8") as stdout, stderr_path.open("w", encoding="utf-8") as stderr:
        status = run_streamed(command, cwd=ROOT, env=env, stdout=stdout, stderr=stderr, label="build-current-piop")
    require(status == 0, f"current workspace build failed; see {stderr_path}")
    records = [json.loads(line) for line in stdout_path.read_text().splitlines() if line.strip()]
    artifacts = {row["target"]["name"]: Path(row["executable"]).resolve() for row in records
                 if row.get("reason") == "compiler-artifact" and row.get("executable")
                 and row["target"]["name"] in EXAMPLES.values()}
    require(set(artifacts) == set(EXAMPLES.values()), "Cargo did not report all three current examples")
    workers = fixed_workers()
    require(all(artifacts[name] == workers[component] for component, name in EXAMPLES.items()),
            "Cargo produced a worker outside the root target directory")
    return workers, {"mode": "built", "command": command, "profile": "bench", "rustflags": "-C target-cpu=native",
                     "source_at_compilation_verified": True,
                     "stdout": report_path(stdout_path), "stdout_sha256": digest(stdout_path),
                     "stderr": report_path(stderr_path), "stderr_sha256": digest(stderr_path)}


def reused_workers(options, directory, sources):
    workers = fixed_workers()
    hashes = {c: digest(p) for c, p in workers.items()}
    previous = options.output_dir / "workers.json"
    prior_matches = False
    if previous.is_file():
        prior = json.loads(previous.read_text())
        prior_matches = (prior.get("build", {}).get("source_at_compilation_verified") is True
                         and prior.get("source_inventory_sha256") == sources["inventory_sha256"]
                         and prior.get("workers_sha256") == hashes)
    build = {"mode": "reused", "profile_requested": "bench", "rustflags_requested": "-C target-cpu=native",
             "source_at_compilation_verified": prior_matches,
             "note": "Fixed root-target workers; parameters/source provenance are not inferred from executable names."}
    # The parent may build while this driver is being prepared. Retain that
    # explicit build evidence even before a workers.json has been published.
    for name in ("current-build.jsonl", "current-build.stderr"):
        origin = options.output_dir / name
        if origin.is_file():
            destination = directory / ("reused-" + name)
            shutil.copy2(origin, destination)
            build[name] = {"path": report_path(destination), "sha256": digest(destination)}
            if name == "current-build.jsonl":
                records = [json.loads(line) for line in destination.read_text().splitlines() if line.strip()]
                require(any(row.get("reason") == "build-finished" and row.get("success") is True for row in records),
                        "reused build log does not record a successful completed build")
                artifacts = {row["target"]["name"]: Path(row["executable"]).resolve() for row in records
                             if row.get("reason") == "compiler-artifact" and row.get("executable")
                             and row["target"]["name"] in EXAMPLES.values()}
                require(all(artifacts.get(name) == workers[component] for component, name in EXAMPLES.items()),
                        "reused build log does not report all three root-target workers")
    return workers, build


def validate_current(rows, component, raw_path=None, compact_fixture=False):
    architecture = {"arm64": "aarch64"}.get(platform.machine(), platform.machine())
    if component == "permutation":
        require(raw_path is not None, "permutation metadata path is required")
        metadata = json.loads(raw_path.read_text().splitlines()[0])
        require(metadata.get("implementation_source", "").startswith("complete linked workspace")
                and metadata.get("architecture") == architecture and metadata.get("threads") == 1,
                "permutation: wrong linked worker identity/architecture/thread count")
        expected_storage = "regenerated" if compact_fixture else "materialized"
        require(metadata.get("fixture_storage", "materialized") == expected_storage,
                "permutation: worker did not use the requested fixture storage")
    for row in rows:
        require(row.get("verified") is True and row.get("transcript_match") is True,
                f"{component}: proof or transcript validation failed")
        expected_claims = 3 if component == "hadamard" else 2
        require(row.get("source_claims_checked") == expected_claims, f"{component}: source authentication incomplete")
        require(HEX.fullmatch(row.get("proof_blake3", "")) is not None, f"{component}: missing proof hash")
        require(row.get("component") == component, f"{component}: wrong worker identity")
        if component != "permutation":
            require(row.get("implementation_source", "").startswith("complete linked workspace")
                    and row.get("architecture") == architecture, f"{component}: wrong linked worker/architecture")
            require(row.get("authenticated") is True and row.get("rayon_threads") == row.get("all_core_threads") == 1,
                    f"{component}: source checks or actual worker counts differ")
            for key in ("source_receipt", "receipt"):
                require(HEX.fullmatch(row.get(key, "")) is not None, f"{component}: invalid {key}")


def summaries(timings, cold):
    return [{"component": component, "bits": bits, "kappa": 128 // bits,
             "prover_ms": median(s["prover_ms"] for s in timings[component, bits] if not s["warmup"]),
             "proof_bytes": proof_size(timings[component, bits] + cold[component, bits], "proof_bytes"),
             "verifier_us": 1000 * median(s["verifier_ms"] for s in timings[component, bits] if not s["warmup"]),
             "peak_rss_mib": median(s["prover_peak_rss_kib"] for s in cold[component, bits]) / 1024,
             "timed_samples": 10, "rss_samples": 3}
            for bits in paper.WIDTHS for component in paper.COMPONENTS]


def compare_baseline(before, current, baseline_path):
    result = {"baseline": report_path(baseline_path), "baseline_sha256": digest(baseline_path),
              "scope": "Current complete libraries versus the earlier local frozen-fixture build; not a same-source A/B test.",
              "raw_proof_hash_limitation": "Old inner-product/Hadamard rows lack proof_blake3; compare their original receipt, source_receipt and proof_bytes. New raw proof hashes are retained separately."}
    if before.get("log_n") != current["log_n"] or before.get("threads") != 1 or before.get("sampling") != SAMPLING:
        return {**result, "status": "not_comparable", "reason": "baseline scale, worker count or schedule differs"}
    counters = {"paired_samples": 0, "source_receipt_matches": 0, "proof_receipt_matches": 0, "proof_size_matches": 0}
    differences, cells = [], []
    old_groups = {phase: {(g["component"], g["bits"]): g["samples"] for g in before[phase]} for phase in ("timing", "rss")}
    for phase in ("timing", "rss"):
        new_groups = {(g["component"], g["bits"]): g["samples"] for g in current[phase]}
        expected = {(c, b) for c in paper.COMPONENTS for b in paper.WIDTHS}
        require(old_groups[phase].keys() == new_groups.keys() == expected, "baseline/current cell inventory differs")
        for component, bits in sorted(expected):
            old, new = old_groups[phase][component, bits], new_groups[component, bits]
            require(len(old) == len(new) == (14 if phase == "timing" else 3), "baseline/current sample count differs")
            source_key, proof_key = (("inputs_blake3", "proof_blake3") if component == "permutation"
                                     else ("source_receipt", "receipt"))
            for index, (a, b) in enumerate(zip(old, new)):
                require(a["warmup"] is b["warmup"], "baseline/current warmup order differs")
                if component != "permutation":
                    require(a["seed"] == b["seed"] and a["round"] == b["round"], "baseline/current fixture schedule differs")
                for key in (source_key, proof_key):
                    require(HEX.fullmatch(a.get(key, "")) is not None, f"baseline has invalid {key}")
                counters["paired_samples"] += 1
                counters["source_receipt_matches"] += a[source_key] == b[source_key]
                counters["proof_receipt_matches"] += a[proof_key] == b[proof_key]
                counters["proof_size_matches"] += a["proof_bytes"] == b["proof_bytes"]
                # Compare every old proof/source/check receipt actually present;
                # additional current-only fields cannot be verified retroactively.
                keys = [key for key in a if key.endswith(("_blake3", "_sha256", "_digest"))
                        or key in ("receipt", "source_receipt", "proof_bytes", "verified", "authenticated", "transcript_match", "source_claims_checked")]
                mismatches = {key: {"before": a[key], "current": b.get(key)} for key in keys if a[key] != b.get(key)}
                if mismatches:
                    differences.append({"phase": phase, "component": component, "bits": bits, "index": index,
                                        "warmup": b["warmup"], "fields": mismatches})
    require(counters["paired_samples"] == 408, "expected all 408 baseline/current samples")
    for row in current["summary"]:
        component, bits = row["component"], row["bits"]
        old = old_groups["timing"][component, bits]
        old_ms = median(s["prover_ms"] for s in old if not s["warmup"])
        cells.append({"component": component, "bits": bits, "frozen_local_prover_ms": old_ms,
                      "current_prover_ms": row["prover_ms"], "frozen_over_current": old_ms / row["prover_ms"]})
    return {**result, "status": "compared", **counters, "all_common_receipts_identical": not differences,
            "differing_samples": len(differences), "differences": differences, "prover_comparisons": cells}


def render(options, directory, timings, cold, comparison):
    options.cpu = "unavailable on macOS"
    text = paper.render(options, directory, timings, cold)
    text = text.replace(f"All runs pin one worker to CPU {options.cpu}.", "macOS schedules one worker without CPU pinning.")
    text = text.replace("All three standalone workers are built from the frozen paper source.",
                        "All three workers link the complete current workspace libraries. Input fixtures retain their frozen-paper definitions; benchmark-only Laurent helpers include a documented adapter for a removed optional legacy API.")
    text += ("\nProver timing retains the fixture's existing boundaries. Peak RSS includes inputs and pre-timer setup, sampled immediately after proving before verification/source authentication.\n"
             "Verifier timing covers transcript replay only, without PCS. RSS uses Darwin getrusage bytes converted to KiB; allocator/OS overhead differs from Linux.\n"
             "The permutation worker additionally reads its existing preparation/prove stage counters; JSON serialization is outside the timers.\n")
    if options.compact_permutation_fixture:
        text += ("Permutation uses the compact fixture. It generates the same logical inputs without retaining the raw u128 originals. "
                 "The setup shuffle uses u32 indices and is released before proving. "
                 "Compare RSS across widths within this fixture, and use the materialized fixture for a like-for-like comparison to paper RSS.\n")
    text += "\n## Comparison with the earlier local frozen-fixture run\n\n" + comparison["scope"] + "\n\n"
    if comparison["status"] != "compared":
        return text + comparison["reason"] + ".\n"
    text += (f"Compared {comparison['paired_samples']} corresponding warmup/timing/RSS samples: "
             f"{comparison['source_receipt_matches']} source receipts, {comparison['proof_receipt_matches']} proof receipts, "
             f"{comparison['proof_size_matches']} proof sizes match; {comparison['differing_samples']} samples differ in at least one common receipt field.\n\n"
             + comparison["raw_proof_hash_limitation"] + "\n\n"
             "Proof/receipt differences are reported for inspection; every current proof independently passed verification and source authentication.\n\n"
             "| Bits | Component | Frozen local prover ms | Current prover ms | Frozen/current |\n"
             "|---:|:---|---:|---:|---:|\n")
    for row in comparison["prover_comparisons"]:
        text += f"| {row['bits']} | {row['component']} | {row['frozen_local_prover_ms']:.3f} | {row['current_prover_ms']:.3f} | {row['frozen_over_current']:.2f}× |\n"
    return text


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log-n", type=int, default=20)
    parser.add_argument("--output-dir", type=Path, default=ROOT / "target/local-reproduction/piop-current")
    parser.add_argument("--baseline", type=Path, default=ROOT / "target/local-reproduction/piop/pio_bitwidth.json")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--build-only", action="store_true", help="build and record provenance, without any measurements")
    mode.add_argument("--skip-build", action="store_true", help="reuse the three fixed root target/release/examples workers; record available build evidence")
    parser.add_argument("--memory-diagnostics", action="store_true", help="retain vm_stat/swap snapshots around separate RSS processes")
    parser.add_argument("--compact-permutation-fixture", action="store_true", help="regenerate original permutation inputs for independent checks instead of retaining their u128 arrays")
    options = parser.parse_args(argv)
    require(platform.system() == "Darwin", "current PIOP driver requires macOS")
    require(14 <= options.log_n <= 30, "log-n must be 14..30")
    options.source = ROOT
    options.output_dir = options.output_dir.resolve()
    options.baseline = options.baseline.resolve()
    options.output_dir.mkdir(parents=True, exist_ok=True)
    directory = options.output_dir / "runs" / (datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ") + f"-{time.time_ns()}")
    directory.mkdir(parents=True)
    sources = source_snapshot()
    save(directory / "sources.before.json", sources)
    helpers = helper_provenance()
    host = mac.host_metadata()
    save(directory / "host.json", host)
    save(directory / "git-state.json", {"commit": git("rev-parse", "HEAD").strip(),
                                       "branch": git("rev-parse", "--abbrev-ref", "HEAD").strip(),
                                       "status_porcelain": git("status", "--porcelain=v1", "--untracked-files=all")})
    (directory / "working-tree.diff").write_text(git("diff", "--no-ext-diff", "--binary", "HEAD", "--"), encoding="utf-8")
    options.workers, build = (reused_workers(options, directory, sources) if options.skip_build else build_workers(directory))
    require(source_snapshot() == sources, "workspace source changed during build/provenance collection")
    hashes = {c: digest(p) for c, p in options.workers.items()}
    metadata = {"implementation": "complete current workspace, no frozen-source overlay", "workspace": str(ROOT),
                "toolchain": paper.PAPER_TOOLCHAIN, "profile_requested": "bench", "build": build,
                "source_inventory_sha256": sources["inventory_sha256"], "source_sha256": sources["files"],
                "workers": {c: report_path(p) for c, p in options.workers.items()}, "workers_sha256": hashes,
                "fixture_provenance": helpers, "host": host, "host_sha256": digest(directory / "host.json"),
                "git_state_sha256": digest(directory / "git-state.json"), "working_tree_diff_sha256": digest(directory / "working-tree.diff"),
                "cpu_pinning": False, "cpu_affinity": None, "memory_diagnostics": options.memory_diagnostics,
                "permutation_fixture_storage": "regenerated" if options.compact_permutation_fixture else "materialized",
                "sampling": SAMPLING, "expected_sample_rows": 408}
    save(directory / "workers.json", metadata)
    save(options.output_dir / "workers.json", metadata)
    if options.build_only:
        (options.output_dir / "latest-build.txt").write_text(str(directory) + "\n")
        print(f"Build metadata: {directory}", flush=True)
        return
    baseline_sha = digest(options.baseline) if options.baseline.is_file() else None
    before = json.loads(options.baseline.read_text()) if baseline_sha is not None else None
    timings = {(c, b): [] for c in paper.COMPONENTS for b in paper.WIDTHS}
    cold = {key: [] for key in timings}
    for suite in (("permutation",), ("inner-product", "hadamard")):
        for i, seed in enumerate(paper.SEEDS[:2]):
            for bits in paper.WIDTHS if i == 0 else paper.WIDTHS[::-1]:
                for component in suite if i == 0 else suite[::-1]:
                    rows = mac.measure(options, directory, component, bits, seed, "timing")
                    validate_current(rows, component, directory / f"{component}-b{bits}-timing-s{seed}.jsonl",
                                     options.compact_permutation_fixture)
                    timings[component, bits] += rows
        for seed in paper.SEEDS:
            for bits in paper.WIDTHS:
                for component in suite:
                    rows = mac.measure(options, directory, component, bits, seed, "rss")
                    validate_current(rows, component, directory / f"{component}-b{bits}-rss-s{seed}.jsonl",
                                     options.compact_permutation_fixture)
                    cold[component, bits] += rows
    final_sources = source_snapshot()
    save(directory / "sources.after.json", final_sources)
    final_hashes = {c: digest(p) for c, p in options.workers.items()}
    save(directory / "integrity.json", {"sources_unchanged": sources == final_sources,
                                       "workers_unchanged": hashes == final_hashes, "worker_sha256_after": final_hashes})
    require(final_sources == sources and final_hashes == hashes, "source or worker changed during measurement; results not published")
    if baseline_sha is not None:
        require(digest(options.baseline) == baseline_sha, "baseline file changed during measurement")
    doc = {"metadata": metadata, "log_n": options.log_n, "threads": 1, "sampling": SAMPLING,
           "raw_directory": report_path(directory), "summary": summaries(timings, cold),
           "timing": [{"component": c, "bits": b, "samples": rows} for (c, b), rows in timings.items()],
           "rss": [{"component": c, "bits": b, "samples": rows} for (c, b), rows in cold.items()]}
    require(sum(len(group["samples"]) for phase in ("timing", "rss") for group in doc[phase]) == 408,
            "incomplete current sample inventory")
    comparison = (compare_baseline(before, doc, options.baseline) if before is not None else {
        "status": "not_available", "scope": "Current complete workspace measurements.",
        "reason": f"No earlier local baseline was available at {options.baseline}; current proofs were independently checked",
    })
    doc["frozen_local_comparison"] = comparison
    doc["raw_sha256"] = {p.name: digest(p) for p in sorted(directory.iterdir()) if p.is_file()}
    text = render(options, directory, timings, cold, comparison)
    save(directory / "pio_bitwidth.json", doc)
    save(directory / "frozen_comparison.json", comparison)
    (directory / "pio_bitwidth.md").write_text(text, encoding="utf-8")
    with (directory / "pio_bitwidth.csv").open("w", newline="", encoding="utf-8") as stream:
        writer = csv.DictWriter(stream, fieldnames=list(doc["summary"][0]))
        writer.writeheader()
        writer.writerows(doc["summary"])
    (options.output_dir / "latest.txt").write_text(str(directory) + "\n", encoding="utf-8")
    save(options.output_dir / "latest.json", {"directory": str(directory), "json": str(directory / "pio_bitwidth.json"),
                                            "markdown": str(directory / "pio_bitwidth.md"), "csv": str(directory / "pio_bitwidth.csv")})
    print(text, end="", flush=True)
    print(f"Results: {directory}", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (AttributeError, KeyError, OSError, TypeError, ValueError) as error:
        print(f"Current-workspace PIOP benchmark failed: {error}", file=sys.stderr)
        sys.exit(1)
