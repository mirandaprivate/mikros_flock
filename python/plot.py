"""Render benchmark CSVs with Matplotlib. This program only reads measurements."""

import argparse
import csv
import hashlib
import json
import math
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.lines import Line2D


HERE = Path(__file__).resolve().parent
TABLES = ("pio_bitwidth", "e2e", "bitwidth_instances", "plonk_bitwidth_sweep")
WIDTHS = (1, 2, 4, 8, 16, 32, 64, 128)
METRICS = (
    ("prover_ms", "Prover time (ms)", "prover"),
    ("verifier_ms", "Verifier time (ms)", "verifier"),
    ("proof_bytes", "Proof size (KiB)", "proof"),
    ("peak_rss_mib", "Peak RSS (MiB)", "ram"),
)
VERSIONS = {
    "published": ("Published", "--", "o"),
    "frozen": ("Frozen replay", ":", "s"),
    "current": ("Current", "-", "o"),
}
COMPONENTS = {
    "inner-product": "Inner product",
    "hadamard": "Hadamard product",
    "permutation": "Permutation",
}
INSTANCE_NAMES = {
    "single": "Single-instance PLONK",
    "multiple": "256-instance Packed R1CS",
}
EXPERIMENT_NAMES = {
    "sha256": "SHA-256",
    "keccak": "Keccak",
    "blake3": "BLAKE3",
    "and-xor-circuit": "AND/XOR",
    "binary-hadamard": "Hadamard",
}
SYSTEM_NAMES = {"mikros": "Mikros", "flock": "FLOCK", "binius": "Binius SFF"}


def load_rows(path):
    with path.open(encoding="utf-8", newline="") as source:
        rows = list(csv.DictReader(source))
    if not rows:
        raise ValueError(f"empty CSV: {path}")
    return rows


def metric_value(row, key):
    if key not in row:
        raise ValueError(f"missing CSV column {key}")
    if row[key] == "":
        return math.nan
    value = float(row[key])
    if not math.isfinite(value) or value <= 0:
        raise ValueError(f"invalid {key}: {row[key]}")
    if key == "proof_bytes":
        return value / 1024
    return value


def plot_series(ax, rows, x_key, y_key, xs, **style):
    by_x = {}
    for row in rows:
        x = int(row[x_key])
        if x in by_x:
            raise ValueError(f"duplicate {x_key}={x} in one series")
        by_x[x] = metric_value(row, y_key)
    ax.plot(xs, [by_x.get(x, math.nan) for x in xs], **style)


def pio_panel(ax, rows, key):
    for i, (component, name) in enumerate(COMPONENTS.items()):
        for version, (_, style, marker) in VERSIONS.items():
            series = [r for r in rows if r["component"] == component and r["version"] == version]
            if series:
                plot_series(ax, series, "bit_width", key, WIDTHS, color=f"C{i}",
                            linestyle=style, marker=marker, label=name)
    ax.set_xscale("log", base=2)
    ax.set_xticks(WIDTHS, WIDTHS)
    ax.set_xlabel("Value bit width")


def instance_panel(ax, rows, key):
    for i, (case, name) in enumerate(INSTANCE_NAMES.items()):
        plot_series(ax, [row for row in rows if row["case"] == case], "bit_width",
                    key, WIDTHS, label=name, color=f"C{i}", marker="o", linewidth=2)
    ax.set_xscale("log", base=2)
    ax.set_xticks(WIDTHS, WIDTHS)
    ax.set_xlabel("Witness bit width")


def sweep_panel(ax, rows, key):
    logs = sorted({int(row["log_n"]) for row in rows})
    widths = sorted({int(row["bit_width"]) for row in rows})
    for i, bits in enumerate(widths):
        series = [row for row in rows if int(row["bit_width"]) == bits]
        plot_series(ax, series, "log_n", key, logs, color=f"C{i}", marker="o",
                    label=f"{bits} bit")
    ax.set_xticks(logs, [f"$2^{{{log}}}$" for log in logs])
    ax.set_xlabel("AND/XOR gates")


def e2e_panel(ax, rows, key):
    def case_id(row):
        return tuple(row[name] for name in ("experiment", "system", "instances", "log_n", "threads"))

    cases = list(dict.fromkeys(case_id(row) for row in rows))
    for i, version in enumerate(VERSIONS):
        values = {case_id(row): metric_value(row, key)
                  for row in rows if row["version"] == version}
        if values:
            label, _, marker = VERSIONS[version]
            ax.scatter([j + (i - 1) * 0.18 for j in range(len(cases))],
                       [values.get(case, math.nan) for case in cases], color=f"C{i}",
                       marker=marker, label=label, zorder=3)
    mixed_threads = len({case[-1] for case in cases}) > 1
    labels = []
    for experiment, system, instances, log_n, threads in cases:
        name = EXPERIMENT_NAMES.get(experiment, experiment)
        size = f" $2^{{{log_n}}}$" if log_n else f" ×{instances}"
        cpu = f" ({threads}t)" if mixed_threads else ""
        labels.append(f"{name}{size}\n{SYSTEM_NAMES.get(system, system)}{cpu}")
    ax.set_xticks(range(len(cases)), labels, rotation=30, ha="right", fontsize=7)


PANELS = {
    "pio_bitwidth": ("Standalone PIOP across bit widths", pio_panel),
    "bitwidth_instances": ("Single and multiple instances across bit widths", instance_panel),
    "plonk_bitwidth_sweep": ("PLONK prover and verifier costs by circuit size", sweep_panel),
    "e2e": ("Historical and current server measurements", e2e_panel),
}


def draw(ax, table, rows, metric, scale):
    key, label, _ = metric
    PANELS[table][1](ax, rows, key)
    ax.set_yscale(scale)
    ax.set_ylabel(label)
    ax.grid(True, color="#d7dce2", linewidth=0.7)
    ax.set_axisbelow(True)
    ax.spines[["right", "top"]].set_visible(False)


def add_legend(fig, ax, table):
    if table == "pio_bitwidth":
        handles = [
            Line2D([0], [0], color=f"C{i}", linewidth=2, label=name)
            for i, name in enumerate(COMPONENTS.values())
        ] + [
            Line2D([0], [0], color="#404a59", linestyle=style, marker=marker, label=name)
            for name, style, marker in VERSIONS.values()
        ]
    else:
        handles, _ = ax.get_legend_handles_labels()
    fig.legend(handles=handles, loc="upper center", bbox_to_anchor=(0.5, 0.935),
               frameon=False, ncol=min(len(handles), 4))


def save(fig, stem, args):
    args.out.mkdir(parents=True, exist_ok=True)
    files = []
    for fmt in args.formats:
        path = args.out / f"{stem}.{fmt}"
        metadata = {"pdf": {"CreationDate": None, "ModDate": None}, "svg": {"Date": None}}
        fig.savefig(path, dpi=args.dpi, facecolor="white", metadata=metadata.get(fmt))
        print(path)
        files.append(path)
    plt.close(fig)
    return files


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def render(table, args):
    source = args.csv_dir / f"{table}.csv"
    rows = load_rows(source)
    metrics = list(METRICS)
    if table == "pio_bitwidth":
        metrics[1] = ("verifier_us", "Verifier time (μs)", "verifier")
    scales = {
        "prover": args.prover_scale or "log",
        "verifier": args.verifier_scale or ("linear" if table == "plonk_bitwidth_sweep" else "log"),
        "proof": args.proof_scale or ("linear" if table == "plonk_bitwidth_sweep" else "log"),
        "ram": args.ram_scale or "log",
    }
    title = PANELS[table][0]
    fig, axes = plt.subplots(2, 2, figsize=(13.6, 8.2) if table == "e2e" else (10.8, 7.4))
    fig.suptitle(title, y=0.985, fontweight="bold", fontsize=15)
    for ax, metric in zip(axes.flat, metrics):
        draw(ax, table, rows, metric, scales[metric[2]])
    add_legend(fig, axes[0, 0], table)
    fig.tight_layout(rect=(0.01, 0, 1, 0.87))
    files = save(fig, table, args)
    if args.panels:
        for metric in metrics:
            fig, ax = plt.subplots(figsize=(11.5, 4.9) if table == "e2e" else (7.4, 4.7))
            fig.suptitle(title, y=0.985, fontweight="bold", fontsize=13)
            draw(ax, table, rows, metric, scales[metric[2]])
            add_legend(fig, ax, table)
            fig.tight_layout(rect=(0.01, 0, 1, 0.82))
            files += save(fig, f"{table}_{metric[2]}", args)
    manifest = {
        "csv": source.name,
        "csv_sha256": sha256(source),
        "rows": len(rows),
        "scales": scales,
        "dpi": args.dpi,
        "figures_sha256": {file.name: sha256(file) for file in files},
    }
    (args.out / f"{table}.manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--table", choices=("all", *TABLES), default="all")
    parser.add_argument("--csv-dir", type=Path, default=HERE / "csv")
    parser.add_argument("--out", type=Path, default=HERE / "figures")
    parser.add_argument("--formats", default="pdf,png,svg")
    parser.add_argument("--dpi", type=int, default=220)
    parser.add_argument("--panels", action="store_true", help="also export four individual metric plots")
    for metric in ("prover", "verifier", "proof", "ram"):
        parser.add_argument(f"--{metric}-scale", choices=("linear", "log"))
    args = parser.parse_args()
    args.formats = tuple(dict.fromkeys(fmt.strip() for fmt in args.formats.split(",")))
    if args.dpi < 1 or any(fmt not in {"pdf", "png", "svg"} for fmt in args.formats):
        parser.error("choose a positive --dpi and --formats pdf,png,svg")
    plt.rcParams["svg.hashsalt"] = "mikros-benchmarks"
    for table in TABLES if args.table == "all" else (args.table,):
        render(table, args)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError) as error:
        raise SystemExit(str(error)) from error
