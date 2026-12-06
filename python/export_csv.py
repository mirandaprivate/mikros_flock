"""Export plot data from completed Cargo benchmark artifacts."""

import argparse
import csv
import hashlib
import json
import math
import re
from pathlib import Path
from statistics import median


WIDTHS = (1, 2, 4, 8, 16, 32, 64, 128)
COMPONENTS = ("inner-product", "hadamard", "permutation")
HASHES = ("sha256", "keccak", "blake3")
METRICS = ("prover_ms", "verifier_ms", "proof_bytes", "peak_rss_mib")
PIO_FIELDS = (
    "version", "log_n", "bit_width", "kappa", "component", "prover_ms", "verifier_us",
    "proof_bytes", "peak_rss_mib", "samples",
)
E2E_FIELDS = ("version", "experiment", "system", "instances", "log_n", "threads", *METRICS, "samples")
PLONK_FIELDS = ("log_n", "bit_width", "kappa", "status", *METRICS)
INSTANCE_FIELDS = ("case", "instances", *PLONK_FIELDS)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def identifier(value):
    require(isinstance(value, str) and re.fullmatch(r"[a-z][a-z0-9_-]*", value),
            f"Invalid identifier {value!r}")
    return value


def number(value):
    require(type(value) in (int, float) and math.isfinite(value) and value > 0,
            f"Invalid measurement {value!r}")
    return value


def whole(value):
    number(value)
    require(int(value) == value, f"Expected an integer, got {value!r}")
    return int(value)


def packing(width, kappa):
    width = whole(width)
    require(width in WIDTHS and kappa == 128 // width, f"Invalid packing {width}/{kappa}")
    return 128 // width


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def measurement(value):
    return number(value["median"] if isinstance(value, dict) else value)


def metrics(row):
    return {
        "prover_ms": measurement(row["prover_ms"]),
        "verifier_ms": measurement(row["verify_ms"]),
        "proof_bytes": whole(measurement(row["proof_bytes"])),
        "peak_rss_mib": measurement(row["ram_mib"]),
    }


def check_reports(reports):
    for report in reports:
        for row in report["samples"]:
            require(row.get("verified", row.get("verifier_passed")) is True
                    and row.get("transcript_match", row.get("transcript_matched")) is True,
                    "Sample failed proof verification or transcript replay")


def manifest(directory):
    paths = set()
    for line in (directory / "raw.sha256").read_text(encoding="utf-8").splitlines():
        digest, name = line.split(maxsplit=1)
        relative = Path(name)
        path = directory / relative
        require(not relative.is_absolute() and path.resolve().is_relative_to(directory.resolve()),
                f"Unexpected manifest path {name!r}")
        require(path not in paths and hashlib.sha256(path.read_bytes()).hexdigest() == digest,
                f"Invalid SHA-256 receipt for {path}")
        paths.add(path)
    return paths


def pio_workers(log_n, path_for):
    for width in WIDTHS:
        for component in COMPONENTS:
            permutation = component == "permutation"
            kappa = 128 // width
            times, fresh_rss, sizes = [], [], set()
            for phase, seeds, warmups, reps in (("timing", (97, 98), 2, 5), ("rss", (97, 98, 99), 0, 1)):
                for seed in seeds:
                    path = path_for(component, width, phase, seed)
                    records = [json.loads(line) for line in path.read_text(encoding="utf-8-sig").splitlines()]
                    if permutation:
                        metadata, *records = records
                        expected = {"record": "metadata", "component": component, "n": 2**log_n,
                                    "value_bits": width, "kappa": kappa, "seed": seed,
                                    "threads": 1, "reps": reps, "warmups": warmups}
                        require(all(metadata.get(key) == value for key, value in expected.items()),
                                f"Invalid worker metadata in {path}")
                    require(len(records) == reps + warmups, f"Unexpected sample count in {path}")
                    for index, row in enumerate(records):
                        require(row["record"] == "sample" and row["kappa"] == kappa
                                and row["warmup"] is (index < warmups), f"Invalid sample in {path}")
                        if permutation:
                            require(row["verified"] is True and row["transcript_match"] is True
                                    and row["source_claims_checked"] == 2 and row["n"] == 2**log_n
                                    and row["value_bits"] == width, f"Unverified sample in {path}")
                        else:
                            require(row["authenticated"] is True and row["mode"] == "packed"
                                    and row["logical_values"] == 2**log_n and row["threads"] == 1
                                    and row["bits"] == row["source_bits"] == width and row["seed"] == seed,
                                    f"Unverified sample in {path}")
                        sizes.add(whole(row["proof_bytes"]))
                        if phase == "rss":
                            rss = whole(row["prover_peak_rss_kib"])
                            require(whole(row["input_rss_kib"]) <= rss, f"Invalid RSS in {path}")
                            fresh_rss.append(rss)
                        elif not row["warmup"]:
                            require(row["input_rss_kib"] is None and row["prover_peak_rss_kib"] is None,
                                    f"RSS sampling enabled during timing in {path}")
                            times.append((number(row["prover_ms"]), number(row["verifier_ms"])))
            require(len(sizes) == 1, f"Different proof sizes for {component} at {width} bits")
            yield {
                "log_n": log_n, "bit_width": width, "kappa": kappa, "component": component,
                "prover_ms": median(t[0] for t in times), "verifier_us": median(t[1] for t in times) * 1000,
                "proof_bytes": sizes.pop(), "peak_rss_mib": median(fresh_rss) / 1024, "samples": len(times),
            }


def pio_markdown(path, version, log_n):
    report = path.read_text(encoding="utf-8-sig")
    exponent = re.search(r"\bN\s*=\s*2\^\{?(\d+)", report)
    require(exponent is not None and int(exponent[1]) == log_n, f"Wrong vector length in {path}")
    for line in report.splitlines():
        if not line.startswith("|"):
            continue
        cells = [cell.strip() for cell in line.strip("|").split("|")]
        if len(cells) != 5 or not cells[0].isdigit():
            continue
        width, kappa = map(int, cells[:2])
        packing(width, kappa)
        for component, cell in zip(COMPONENTS, cells[2:]):
            if "→" in cell:
                require(version in ("current", "frozen"), f"Select current or frozen for paired table {path}")
                cell = cell.split("→")[int(version == "current")]
            prover, proof, verifier, rss = cell.replace(",", "").split("/")
            yield {
                "log_n": log_n, "bit_width": width, "kappa": kappa, "component": component,
                "prover_ms": number(float(prover)), "verifier_us": number(float(verifier)),
                "proof_bytes": whole(int(proof)), "peak_rss_mib": number(float(rss)), "samples": 10,
            }


def archived_pio(options):
    arithmetic = options.published_arithmetic
    permutation = options.published_permutation
    receipts = manifest(arithmetic / "results") | manifest(arithmetic / "ram") | manifest(permutation)

    def source(component, width, phase, seed):
        if component == "permutation":
            warmups = 2 if phase == "timing" else 0
            path = permutation / f"candidate-b{width}-s{seed}-w{warmups}.jsonl"
        elif phase == "timing":
            path = arithmetic / "results" / f"{component}-b{width}-block{seed - 96}.jsonl"
        else:
            path = arithmetic / "ram" / f"{component}-b{width}-s{seed}.jsonl"
        require(path in receipts, f"Missing SHA-256 receipt for {path}")
        return path

    return pio_workers(options.log_n, source)


def pio_rows(options):
    require(bool(options.published_arithmetic) == bool(options.published_permutation),
            "Supply both published raw-data directories together")
    if options.published_arithmetic:
        for row in archived_pio(options):
            yield {"version": "published", **row}
    for version, path in options.input or []:
        if path.is_dir():
            def source(component, width, phase, seed):
                return path / f"{component}-b{width}-{phase}-s{seed}.jsonl"

            rows = pio_workers(options.log_n, source)
        else:
            rows = pio_markdown(path, version, options.log_n)
        yield from ({"version": version, **row} for row in rows)


def e2e_case(version, document):
    kind = document["experiment"]
    if kind in HASHES:
        experiment, instances, log_n = kind, whole(document["instances"]), None
    elif kind == "hadamard":
        experiment, instances, log_n = "binary-hadamard", 1, whole(document["log_n"])
    elif kind in ("paper-single-instance", "single-constraints", "circuit-sat", "circuit-sat-public-matrix"):
        experiment, instances, log_n = "and-xor-circuit", 1, whole(document["log_n"])
    else:
        raise ValueError(f"Unrecognized comparison {kind!r}")
    check_reports(document.get("reports", []) + document.get("raw_reports", []))
    for system, row in document["systems"].items():
        yield {
            "version": version, "experiment": experiment, "system": identifier(system),
            "instances": instances, "log_n": log_n, "threads": whole(document["threads"]),
            **metrics(row), "samples": whole(row["prover_ms"]["count"]),
        }


def e2e_rows(options):
    for version, path in options.input:
        document = read_json(path)
        cases = document["hashes"].values() if "hashes" in document else (document,)
        for case in cases:
            yield from e2e_case(version, case)


def checkpoint_rows(options):
    for path in options.input:
        for row in read_json(path)["cases"]:
            width = whole(row["value_bits"])
            status = identifier(row["status"])
            kappa = (row.get("geometry") or {}).get("kappa", row.get("kappa", 128 // width))
            values = {
                "log_n": whole(row["log_n"]), "bit_width": width, "kappa": packing(width, kappa),
                "status": status,
            }
            if status == "ok":
                values.update(metrics(row["metrics"]))
                report = row.get("report")
                if report and report.get("samples"):
                    check_reports([report])
            if options.format == "instances":
                values.update(case=identifier(row["case"]), instances=whole(row["instances"]))
            yield values


def versioned_path(value):
    version, separator, path = value.partition("=")
    if not separator or not path:
        raise argparse.ArgumentTypeError("expected VERSION=PATH")
    return identifier(version), Path(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    formats = parser.add_subparsers(dest="format", required=True)
    for name, fields, rows, keys in (
        ("pio", PIO_FIELDS, pio_rows, ("version", "log_n", "bit_width", "component")),
        ("e2e", E2E_FIELDS, e2e_rows, E2E_FIELDS[:6]),
        ("instances", INSTANCE_FIELDS, checkpoint_rows, ("case", "instances", "log_n", "bit_width")),
        ("plonk", PLONK_FIELDS, checkpoint_rows, PLONK_FIELDS[:2]),
    ):
        command = formats.add_parser(name)
        command.set_defaults(fields=fields, rows=rows, keys=keys)
        command.add_argument("--output", type=Path, required=True)
        if name in ("pio", "e2e"):
            command.add_argument("--input", type=versioned_path, action="append", required=name == "e2e",
                                 help="VERSION=PATH to a summary, PIOP Markdown table, or PIOP worker directory")
        else:
            command.add_argument("input", type=Path, nargs="+", help="Cargo sweep checkpoint JSON")
        if name == "pio":
            command.add_argument("--log-n", type=int, default=20)
            command.add_argument("--published-arithmetic", type=Path)
            command.add_argument("--published-permutation", type=Path)

    options = parser.parse_args()
    try:
        rows = list(options.rows(options))
        require(rows, "No measurements found")
        keys = {tuple(row[key] for key in options.keys) for row in rows}
        require(len(keys) == len(rows), "Duplicate benchmark cases")
        options.output.parent.mkdir(parents=True, exist_ok=True)
        with options.output.open("w", encoding="utf-8", newline="") as file:
            writer = csv.DictWriter(file, options.fields, lineterminator="\n")
            writer.writeheader()
            writer.writerows({key: format(value, ".15g") if isinstance(value, float) else value
                              for key, value in row.items()} for row in rows)
    except (KeyError, OSError, ValueError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
