# Benchmark tables and figures

Run the experiments with `cargo bench`. Rust writes the measurement logs and
raw records. The scripts in this directory export the tables and draw figures.

| CSV | Measurements |
|---|---|
| [`pio_bitwidth.csv`](csv/pio_bitwidth.csv) | PIOP results at $N=2^{20}$ on one Xeon Gold 6342 worker, with the published and replayed measurements. |
| [`e2e.csv`](csv/e2e.csv) | Published and replayed metrics for the three 256-instance hashes, binary Hadamard, and the single AND/XOR circuit. |
| [`bitwidth_instances.csv`](csv/bitwidth_instances.csv) | Single-instance PLONK and 256-instance Packed R1CS with additive FRI at $2^{20}$ gates per instance. |
| [`plonk_bitwidth_sweep.csv`](csv/plonk_bitwidth_sweep.csv) | The native-PCS PLONK size sweep. Skipped or unsupported cases have empty metrics and retain their status. |

`current` identifies the most recent Rust `cargo bench` rerun for each table.
For the PIOP table, `frozen` is the paper source replayed in the same session.
The `pre-optimization` and `pre-optimization-frozen` rows preserve the previous
full sweep. The `pre-driver` and `pre-driver-frozen` rows preserve measurements
made before the Rust driver migration.
For the E2E table, `pre-optimization` preserves the preceding hash and
single-circuit runs.

From the repository root with Matplotlib installed:

```bash
python3 -m pip install -r python/requirements.txt
python3 python/plot.py
python3 python/plot.py --table plonk_bitwidth_sweep --panels
```

Figures are written to `python/figures/` in PDF, PNG, and SVG. Use
`--formats`, `--dpi`, and the four `--*-scale` options to change the rendering.
Each figure manifest records the checksum of its CSV and the generated files.

To export new measurements, pass the paths printed by the relevant Cargo bench:

```bash
python3 python/export_csv.py pio \
  --input frozen=RUN_DIRECTORY/frozen --input current=RUN_DIRECTORY/current \
  --output python/csv/pio_bitwidth.csv
python3 python/export_csv.py e2e \
  --input current=RUN_DIRECTORY/multiple-hash-fri-vs-flock.json \
  --output python/csv/e2e.csv
python3 python/export_csv.py instances RUN_DIRECTORY/checkpoint.json \
  --output python/csv/bitwidth_instances.csv
python3 python/export_csv.py plonk RUN_DIRECTORY/checkpoint.json \
  --output python/csv/plonk_bitwidth_sweep.csv
```

For comparisons, supply each E2E receipt with a repeatable `--input VERSION=PATH`.
Use `published`, `frozen`, and `current` as version labels for the plotted series.
The instances exporter also accepts separate single and multiple checkpoints.
