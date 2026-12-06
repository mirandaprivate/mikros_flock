#!/usr/bin/env python3
"""Run the frozen PIOP harness with strictly applicable current engineering patches.

Original archive/cache, macOS source adapter, and earlier results are read-only.
If projection's patch does not apply, retain the frozen projection and explicitly
report its omission while attempting the independent PMULL/aggregation patches.
"""

import argparse
from datetime import datetime, timezone
import difflib
import hashlib
import json
from pathlib import Path
import platform
import shutil
from statistics import median
import subprocess
import sys
import tarfile
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "mikros/benches"))
import pio_bitwidth_bench as paper
import reproduce_piop_macos as mac
from paper_bench import digest, proof_size, report_path, require, save

EXISTING = (
    "mikros/permutation/src/field.rs",
    "mikros/permutation/src/packed/projection_kernel.rs",
    "mikros/src/univariate.rs",
    "mikros/src/univariate/domain.rs",
    "mikros/src/weighted_hadamard.rs",
)
NEW = (
    "mikros/permutation/src/packed/projection_kernel/aarch64.rs",
    "mikros/src/univariate/neon.rs",
)
PROJECTION = (EXISTING[1], NEW[0])


def sha(data):
    return hashlib.sha256(data).hexdigest()


def git(*args, check=True):
    result = subprocess.run(["git", *args], cwd=ROOT, capture_output=True)
    if check:
        require(result.returncode == 0, result.stderr.decode(errors="replace"))
    return result


def inventory(folder):
    return {path.relative_to(folder).as_posix(): digest(path)
            for path in sorted(folder.rglob("*")) if path.is_file()}


def validate_macos_baseline(folder):
    """Verify the archive and every baseline file without rewriting any cache."""
    require(digest(paper.PAPER_SOURCE) == paper.PAPER_SOURCE_SHA256, "paper archive checksum differs")
    with tarfile.open(paper.PAPER_SOURCE, "r:gz") as archive:
        manifest = json.load(archive.extractfile("manifest.json"))
        frozen = {}
        adapted = {}
        for name, expected in manifest["files"].items():
            data = archive.extractfile(name).read()
            require(sha(data) == expected, f"archive file checksum differs: {name}")
            frozen[name] = data
            if name in mac.RSS_FILES:
                text = data.decode("utf-8")
                require(text.count(mac.LINUX_BODY) == 1, f"unexpected RSS body: {name}")
                data = (text.replace(mac.LINUX_BODY, mac.MAC_BODY) + mac.MAC_HELPER).encode("utf-8")
            adapted[name] = sha(data)
    require(inventory(folder) == adapted, "macOS baseline is not the frozen archive plus exactly three RSS adapters")
    return frozen, adapted, manifest["historical_manifest_sha256"]


def patch_for_new(name):
    result = git("diff", "--no-index", "--", "/dev/null", name, check=False)
    require(result.returncode == 1, f"could not create new-module patch: {name}")
    return result.stdout


def apply_patch(source, patch, *, check):
    command = ["git", "apply"]
    if check:
        command.append("--check")
    command += ["--directory=" + source.relative_to(ROOT).as_posix(), str(patch)]
    result = subprocess.run(command, cwd=ROOT, capture_output=True, text=True)
    return {"command": command, "returncode": result.returncode,
            "stdout": result.stdout, "stderr": result.stderr}


def prepare(options):
    workspace = options.workspace_dir
    source = workspace / "source"
    state_path = workspace / "source-overlay.json"
    directory = workspace / "preparations" / str(time.time_ns())
    directory.mkdir(parents=True)
    frozen, baseline_inventory, historical_manifest = validate_macos_baseline(options.macos_source)
    patches, files, bridges = {}, {}, []
    for name in EXISTING:
        require(name in frozen, f"existing overlay path missing from frozen archive: {name}")
        head = git("show", "HEAD:" + name).stdout
        current = (ROOT / name).read_bytes()
        delta = git("diff", "--no-ext-diff", "--binary", "HEAD", "--", name).stdout
        patches[name] = delta
        files[name] = {"frozen_sha256": sha(frozen[name]), "head_sha256": sha(head),
                       "current_sha256": sha(current), "head_matches_frozen": head == frozen[name],
                       "patch_sha256": sha(delta), "kind": "existing"}
        if head != frozen[name]:
            bridge_name = name.replace("/", "__") + ".frozen-to-head.diff"
            bridge = "".join(difflib.unified_diff(
                frozen[name].decode().splitlines(keepends=True), head.decode().splitlines(keepends=True),
                fromfile="frozen/" + name, tofile="HEAD/" + name))
            (directory / bridge_name).write_text(bridge, encoding="utf-8")
            bridges.append({"path": name, "diff": report_path(directory / bridge_name), "diff_sha256": sha(bridge.encode()),
                            "action": "Do not copy HEAD/current file; apply only git diff hunks with git apply --check"})
    for name in NEW:
        require(name not in frozen and git("cat-file", "-e", "HEAD:" + name, check=False).returncode != 0,
                f"expected a new engineering module absent from HEAD and frozen archive: {name}")
        patches[name] = patch_for_new(name)
        files[name] = {"current_sha256": digest(ROOT / name), "patch_sha256": sha(patches[name]), "kind": "new"}
    requested_patch = b"".join(patches.values())
    require(requested_patch, "no current engineering patches found")
    requested = directory / "requested.patch"
    requested.write_bytes(requested_patch)
    save(directory / "requested-files.json", {"files": files, "head_frozen_differences": bridges})
    if bridges:
        print("HEAD/frozen differences: " + ", ".join(item["path"] for item in bridges)
              + "; whole-file copying is disabled; applying only strictly checked patch hunks.",
              file=sys.stderr, flush=True)
    if source.exists() and state_path.exists():
        state = json.loads(state_path.read_text())
        require(state["requested_patch_sha256"] == sha(requested_patch),
                "engineering source snapshot differs from current patch; use a fresh --workspace-dir to retain prior results")
        require(inventory(source) == state["actual_source_inventory"], "prepared engineering source was changed")
        return source, state
    if not source.exists():
        shutil.copytree(options.macos_source, source)
    require(inventory(source) == baseline_inventory, "unrecorded engineering source is not a pristine macOS baseline copy")
    checks = [apply_patch(source, requested, check=True)]
    included = [name for name, patch in patches.items() if patch]
    excluded = []
    selected = requested
    if checks[-1]["returncode"] != 0:
        included = [name for name in included if name not in PROJECTION]
        excluded = [{"path": name, "reason": "Full projection patch did not apply strictly to frozen source; retain frozen projection"}
                    for name in PROJECTION]
        selected = directory / "independent-pmull-aggregate.patch"
        selected.write_bytes(b"".join(patches[name] for name in included))
        checks.append(apply_patch(source, selected, check=True))
    save(directory / "strict-apply-checks.json", checks)
    require(checks[-1]["returncode"] == 0,
            f"strict engineering patch check failed; no patch applied; see {directory / 'strict-apply-checks.json'}")
    applied = apply_patch(source, selected, check=False)
    save(directory / "strict-apply-result.json", applied)
    require(applied["returncode"] == 0, "git apply failed after successful --check")
    actual_inventory = inventory(source)
    changed = {name for name in set(baseline_inventory) | set(actual_inventory)
               if baseline_inventory.get(name) != actual_inventory.get(name)}
    require(changed == set(included), "actual changed source inventory differs from selected patch paths")
    state = {
        "description": "Frozen PIOP harness plus strictly applicable current engineering patch hunks and original macOS RSS adapters",
        "git_head": git("rev-parse", "HEAD").stdout.decode().strip(),
        "source_archive_sha256": paper.PAPER_SOURCE_SHA256,
        "historical_manifest_sha256": historical_manifest,
        "macos_baseline": report_path(options.macos_source), "source": report_path(source),
        "baseline_inventory_sha256": sha(json.dumps(baseline_inventory, sort_keys=True).encode()),
        "actual_source_inventory_sha256": sha(json.dumps(actual_inventory, sort_keys=True).encode()),
        "actual_source_inventory": actual_inventory,
        "requested_patch": report_path(requested), "requested_patch_sha256": sha(requested_patch),
        "applied_patch": report_path(selected), "applied_patch_sha256": digest(selected),
        "included": included, "excluded": excluded, "requested_files": files,
        "head_frozen_differences": bridges,
        "application": "git apply --check followed by git apply; no --3way, --reject, fuzz, or manual source rewriting",
        "actual_changed_files": {name: {"macos_baseline_sha256": baseline_inventory.get(name),
                                       "engineering_sha256": actual_inventory[name]} for name in sorted(changed)},
    }
    save(state_path, state)
    print(f"Engineering source: {source}; applied {len(included)} files; excluded {len(excluded)}", flush=True)
    return source, state


def receipts(row):
    return {key: value for key, value in row.items()
            if key.endswith(("_blake3", "_sha256", "_digest"))
            or key in ("proof_bytes", "receipt", "source_receipt", "transcript_match", "authenticated", "verified", "source_claims_checked")}


def before_after(before, after, before_path):
    for key in ("log_n", "threads", "sampling"):
        require(before[key] == after[key], f"before/after {key} differs")
    comparisons, checked = [], 0
    before_rows = {phase: {(e["component"], e["bits"]): e["samples"] for e in before[phase]} for phase in ("timing", "rss")}
    after_rows = {phase: {(e["component"], e["bits"]): e["samples"] for e in after[phase]} for phase in ("timing", "rss")}
    expected = {(c, b) for c in paper.COMPONENTS for b in paper.WIDTHS}
    for phase in ("timing", "rss"):
        require(before_rows[phase].keys() == after_rows[phase].keys() == expected, "before/after PIOP cell inventory differs")
        for key in expected:
            old, new = before_rows[phase][key], after_rows[phase][key]
            reps, warmups = paper.sample_counts("timing" if phase == "timing" else "rss")
            expected_count = (reps + warmups) * (2 if phase == "timing" else 3)
            require(len(old) == len(new) == expected_count, f"sample count differs: {phase}/{key}")
            for index, (a, b) in enumerate(zip(old, new)):
                require(a["warmup"] == b["warmup"], "warmup schedule differs")
                require(receipts(a) == receipts(b), f"proof/source/transcript difference: {phase}/{key}/sample {index}")
                require("proof_bytes" in receipts(a) and len(receipts(a)) >= 3, "insufficient sample receipts")
                checked += 1
    lines = ["# PIOP engineering before/after", "",
             "Frozen PIOP harness plus strictly applicable current engineering patches; macOS RSS adapter retained. One worker, no CPU pinning.",
             f"All {checked} corresponding timing/warmup/RSS samples have identical proof bytes and every available proof/source/transcript receipt.",
             "Source coverage and omitted patches are recorded in source-overlay.json; this is not the complete current working tree.", "",
             "| Bits | Component | Before prover ms | After prover ms | Before/after | Proof B | Before verifier μs | After verifier μs | Before RSS MiB | After RSS MiB |",
             "|---:|:---|---:|---:|---:|---:|---:|---:|---:|---:|"]
    for bits in paper.WIDTHS:
        for component in paper.COMPONENTS:
            key = component, bits
            costs = []
            for rows in (before_rows, after_rows):
                timing = [s for s in rows["timing"][key] if not s["warmup"]]
                costs.append({"prover_ms": median(s["prover_ms"] for s in timing),
                              "verifier_us": median(s["verifier_ms"] for s in timing) * 1000,
                              "rss_mib": median(s["prover_peak_rss_kib"] for s in rows["rss"][key]) / 1024,
                              "proof_bytes": proof_size(rows["timing"][key] + rows["rss"][key], "proof_bytes")})
            old, new = costs
            speedup = old["prover_ms"] / new["prover_ms"]
            comparisons.append({"component": component, "bits": bits, "before": old, "after": new,
                                "prover_ratio_before_over_after": speedup, "receipts_identical": True})
            lines.append(f"| {bits} | {component} | {old['prover_ms']:.3f} | {new['prover_ms']:.3f} | {speedup:.2f}× | {new['proof_bytes']} | {old['verifier_us']:.2f} | {new['verifier_us']:.2f} | {old['rss_mib']:.2f} | {new['rss_mib']:.2f} |")
    return {"baseline": report_path(before_path), "baseline_sha256": digest(before_path),
            "matched_sample_count": checked, "all_receipts_identical": True, "comparisons": comparisons}, "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workspace-dir", type=Path, default=ROOT / "target/local-reproduction/engineering-piop")
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--macos-source", type=Path, default=ROOT / "target/local-reproduction/pio-source")
    parser.add_argument("--baseline", type=Path, default=ROOT / "target/local-reproduction/piop/pio_bitwidth.json")
    parser.add_argument("--log-n", type=int, default=20)
    parser.add_argument("--prepare-only", action="store_true")
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--memory-diagnostics", action="store_true")
    options = parser.parse_args()
    require(platform.system() == "Darwin", "engineering PIOP runner requires macOS")
    require(14 <= options.log_n <= 30, "log-n must be 14..30")
    options.workspace_dir = options.workspace_dir.resolve()
    options.output_dir = (options.output_dir or options.workspace_dir / "results").resolve()
    options.macos_source = options.macos_source.resolve()
    options.baseline = options.baseline.resolve()
    options.source, state = prepare(options)
    if options.prepare_only:
        return
    options.output_dir.mkdir(parents=True, exist_ok=True)
    require(options.build_only or not (options.output_dir / "pio_bitwidth.json").exists(),
            "completed engineering results already exist; use a fresh --output-dir")
    directory = options.output_dir / "runs" / str(time.time_ns())
    directory.mkdir(parents=True)
    options.workers = mac.discover_workers(options) if options.skip_build else paper.build_workers(directory, options.source)
    host = mac.host_metadata()
    save(directory / "host.json", host)
    metadata = {**state, "toolchain": paper.PAPER_TOOLCHAIN, "profile": "bench", "rustflags": "-C target-cpu=native",
                "cpu_affinity": None, "cpu_pinning": False, "host": host, "host_metadata_sha256": digest(directory / "host.json"),
                "workers": {c: report_path(p) for c, p in options.workers.items()},
                "workers_sha256": {c: digest(p) for c, p in options.workers.items()}, "driver_sha256": digest(__file__),
                "reused_mac_driver_sha256": digest(mac.__file__), "memory_diagnostics": options.memory_diagnostics,
                "rss_method": "Darwin getrusage sampled immediately after proving, bytes converted to KiB"}
    save(directory / "workers.json", metadata)
    save(options.output_dir / "workers.json", metadata)
    if options.build_only:
        return
    baseline = json.loads(options.baseline.read_text())
    require(baseline["log_n"] == options.log_n and baseline["threads"] == 1, "baseline scale/threads differ")
    timings = {(c, b): [] for c in paper.COMPONENTS for b in paper.WIDTHS}
    cold = {key: [] for key in timings}
    for suite in (("permutation",), ("inner-product", "hadamard")):
        for i, seed in enumerate(paper.SEEDS[:2]):
            for bits in paper.WIDTHS if i == 0 else paper.WIDTHS[::-1]:
                for component in suite if i == 0 else suite[::-1]:
                    timings[component, bits] += mac.measure(options, directory, component, bits, seed, "timing")
        for seed in paper.SEEDS:
            for bits in paper.WIDTHS:
                for component in suite:
                    cold[component, bits] += mac.measure(options, directory, component, bits, seed, "rss")
    sampling = {"timing_seeds": list(paper.SEEDS[:2]), "reps_per_seed": 5, "warmups_per_seed": 2,
                "rss_seeds": list(paper.SEEDS), "rss_reps": 1, "rss_warmups": 0}
    doc = {"metadata": metadata, "log_n": options.log_n, "threads": 1, "sampling": sampling,
           "raw_directory": report_path(directory),
           "timing": [{"component": c, "bits": b, "samples": rows} for (c, b), rows in timings.items()],
           "rss": [{"component": c, "bits": b, "samples": rows} for (c, b), rows in cold.items()]}
    save(directory / "pio_bitwidth.unchecked.json", doc)
    comparison, comparison_md = before_after(baseline, doc, options.baseline)
    options.cpu = "unavailable on macOS"
    table = paper.render(options, directory, timings, cold).replace(
        f"All runs pin one worker to CPU {options.cpu}.", "macOS schedules one worker without CPU pinning."
    ).replace("All three standalone workers are built from the frozen paper source.",
              "Frozen PIOP harness plus strictly applicable current engineering patch hunks; original macOS RSS adapters retained.\n"
              "This is an engineering overlay, not the unmodified frozen paper source or the complete current working tree.")
    omitted = ", ".join(e["path"] for e in state["excluded"]) or "none"
    table += f"\nOmitted engineering patches: {omitted}.\n"
    comparison_md = comparison_md.replace("Source coverage and omitted patches are recorded", f"Omitted engineering patches: {omitted}. Source coverage and omitted patches are recorded")
    save(options.output_dir / "pio_bitwidth.json", doc)
    (options.output_dir / "pio_bitwidth.md").write_text(table, encoding="utf-8")
    save(options.output_dir / "before_after.json", comparison)
    (options.output_dir / "before_after.md").write_text(comparison_md, encoding="utf-8")
    print(table + "\n" + comparison_md, flush=True)


if __name__ == "__main__":
    try:
        main()
    except (AttributeError, KeyError, OSError, TypeError, ValueError) as error:
        print(f"Engineering PIOP reproduction failed: {error}", file=sys.stderr)
        sys.exit(1)
