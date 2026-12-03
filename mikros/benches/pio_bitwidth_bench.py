#!/usr/bin/env python3
"""Run the three standalone PIOPs at each binary subfield width."""

import argparse
import json
import os
from pathlib import Path, PurePosixPath
from statistics import median
import sys
import tarfile
from tempfile import TemporaryDirectory
import time

from paper_bench import ROOT, digest, environment, number, proof_size, report_path, require, run_streamed, save


COMPONENTS = ('inner-product', 'hadamard', 'permutation')
WIDTHS = (1, 2, 4, 8, 16, 32, 64, 128)
SEEDS = (97, 98, 99)
PAPER_TOOLCHAIN = 'nightly-2026-03-21'
PAPER_SOURCE = Path(__file__).with_name('fixtures') / 'pio-bitwidth-paper.tar.gz'
PAPER_SOURCE_SHA256 = 'e626fbeb560e197e2ae1ff50676b64879403fc6282dd023c6aa7cb442069f4dc'
TARGETS = {
    'inner_product_bitwidth': 'inner-product',
    'hadamard_bitwidth': 'hadamard',
    'permutation_component_n20': 'permutation',
}


def parse_options():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--experiment', choices=('pio-bitwidth',), required=True, help=argparse.SUPPRESS)
    parser.add_argument('--log-n', type=int, default=20)
    parser.add_argument('--cpu', type=int, help='logical CPU for all single-thread workers')
    parser.add_argument('--output', type=Path, default=Path('target/paper-results/pio-bitwidth/pio_bitwidth.log'))
    options = parser.parse_args()
    allowed = os.sched_getaffinity(0)
    options.cpu = min(allowed) if options.cpu is None else options.cpu
    require(options.cpu in allowed, 'worker CPU is outside the allowed affinity mask')
    require(14 <= options.log_n <= 30, 'log-n must be between 14 and 30')
    options.output = (ROOT / options.output).resolve()
    return options


def historical_source(cache):
    require(digest(PAPER_SOURCE) == PAPER_SOURCE_SHA256, 'historical source archive checksum differs')
    destination = cache / 'source'
    with tarfile.open(PAPER_SOURCE, 'r:gz') as archive:
        manifest = json.load(archive.extractfile('manifest.json'))
        files = manifest['files']
        members = archive.getmembers()
        require(len(members) == len(files) + 1 and {item.name for item in members} == {'manifest.json', *files},
                'historical source archive inventory differs')
        if not destination.exists():
            with TemporaryDirectory(dir=cache) as temporary:
                source = Path(temporary) / 'source'
                source.mkdir()
                for name in files:
                    relative = PurePosixPath(name)
                    member = archive.getmember(name)
                    require(member.isfile() and not relative.is_absolute() and '..' not in relative.parts,
                            f'invalid archived source path {name}')
                    path = source / relative
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(archive.extractfile(member).read())
                    require(digest(path) == files[name], f'archived source differs: {name}')
                try:
                    source.rename(destination)
                except OSError:
                    # Another invocation may have completed extraction.
                    if not destination.is_dir():
                        raise
    inventory = {path.relative_to(destination).as_posix() for path in destination.rglob('*') if path.is_file()}
    require(inventory == files.keys(), 'cached historical source inventory differs')
    for name, expected in files.items():
        path = destination / name
        require(path.resolve().is_relative_to(destination) and digest(path) == expected,
                f'cached historical source differs: {name}')
    return destination, manifest['historical_manifest_sha256']


def build_workers(directory, source):
    # Isolate historical dependencies and the build lock from the outer Cargo
    # bench and from the main workspace used by the end-to-end experiments.
    target = source.parent / 'cargo-target'
    cargo = ['rustup', 'run', PAPER_TOOLCHAIN, 'cargo']
    common = ['--locked', '-p', 'mikros', '--target-dir', str(target), '--message-format=json']
    commands = [
        ('arithmetic', ['bench', '--no-run', '--bench', 'inner_product_bitwidth', '--bench', 'hadamard_bitwidth']),
        ('permutation', ['build', '--profile', 'bench', '--example', 'permutation_component_n20']),
    ]
    env = os.environ.copy()
    env.pop('CARGO_ENCODED_RUSTFLAGS', None)
    env['RUSTFLAGS'] = '-C target-cpu=native'
    artifacts = {}
    for label, command in commands:
        output = directory / f'{label}-build.jsonl'
        diagnostics = directory / f'{label}-build.stderr'
        with output.open('w', encoding='utf-8') as stdout, diagnostics.open('w', encoding='utf-8') as stderr:
            status = run_streamed(cargo + command + common, cwd=source, env=env, stdout=stdout, stderr=stderr,
                                  label=f'build-{label}')
        require(status == 0, f'could not build historical {label} workers; see {report_path(diagnostics)}')
        with output.open(encoding='utf-8') as stdout:
            for artifact in map(json.loads, stdout):
                if artifact['reason'] != 'compiler-artifact' or not artifact.get('executable'):
                    continue
                name = artifact['target']['name']
                if name in TARGETS:
                    artifacts[TARGETS[name]] = (source / artifact['executable']).resolve()
    require(artifacts.keys() == set(COMPONENTS), 'Cargo did not report all three historical workers')
    return artifacts


def sample_counts(phase):
    return (5, 2) if phase == 'timing' else (1, 0)


def read_samples(path, component, log_n, bits, seed, phase):
    rows = [json.loads(line) for line in path.read_text(encoding='utf-8').splitlines()]
    reps, warmups = sample_counts(phase)
    kappa = 128 // bits
    if component == 'permutation':
        meta, *rows = rows
        require(all(meta.get(key) == value for key, value in {
            'record': 'metadata', 'component': component, 'threads': 1, 'n': 1 << log_n,
            'value_bits': bits, 'seed': seed, 'reps': reps, 'warmups': warmups,
            'kappa': kappa, 'engine': 'dense_f128' if bits == 128 else 'bounded_packed',
        }.items()), f'{path}: permutation metadata differs from its schedule')
    require(len(rows) == reps + warmups, f'{path}: unexpected sample count')
    for i, row in enumerate(rows):
        require(row['record'] == 'sample' and row['kappa'] == kappa and row['warmup'] is (i < warmups),
                f'{path}: unexpected sample index or packing geometry')
        if component == 'permutation':
            require(row['n'] == 1 << log_n and row['value_bits'] == bits
                    and row['verified'] is True and row['transcript_match'] is True
                    and row['source_claims_checked'] == 2, f'{path}: permutation checks failed')
        else:
            require(row['log_n'] == log_n and row['logical_values'] == 1 << log_n
                    and row['source_bits'] == row['bits'] == bits and row['mode'] == 'packed'
                    and row['seed'] == seed and row['threads'] == 1 and row['authenticated'] is True,
                    f'{path}: packed source checks failed')
        number(row['prover_ms'])
        number(row['verifier_ms'])
        if phase == 'rss':
            actual = row['input_rss_kib'], row['prover_peak_rss_kib']
            require(all(type(n) is int for n in actual) and 0 < actual[0] <= actual[1],
                    f'{path}: inconsistent process RSS readings')
        else:
            require(row['input_rss_kib'] is None and row['prover_peak_rss_kib'] is None,
                    f'{path}: RSS instrumentation enabled during timing')
    return rows


def measure(options, directory, component, bits, seed, phase):
    label = f'{component}-b{bits}-{phase}-s{seed}'
    raw = directory / (label + '.jsonl')
    reps, warmups = sample_counts(phase)
    command = ['taskset', '-c', str(options.cpu), str(options.workers[component])]
    if component == 'permutation':
        command += [str(options.log_n), str(bits), '1', str(reps), str(warmups), str(seed)]
    else:
        command += ['--log-n', str(options.log_n), '--bits', str(bits), '--threads', '1',
                    '--reps', str(reps), '--warmups', str(warmups), '--seed', str(seed)]
    env = {key: value for key, value in environment(1).items()
           if not key.startswith(('MALLOC_', 'FLOCK_', 'RAYON_')) and key != 'GLIBC_TUNABLES'}
    if phase == 'rss':
        env['MIKROS_COMPONENT_RSS'] = '1'
    with raw.open('w', encoding='utf-8') as stdout, (directory / (label + '.stderr')).open('w', encoding='utf-8') as stderr:
        status = run_streamed(command, cwd=options.source, env=env, stdout=stdout, stderr=stderr, label=label)
    require(status == 0, f'{label}: worker failed ({status}); see {report_path(directory)}')
    return read_samples(raw, component, options.log_n, bits, seed, phase)


def render(options, directory, timings, cold):
    lines = [
        f'# Single-thread PIOP performance at $N = 2^{{{options.log_n}}}$',
        '',
        'Each cell reports prover time (ms)/proof size (B)/verifier time (μs)/peak RSS (MiB).',
        '',
        '| Bit width | Packing factor (κ) | Inner product | Hadamard product | Permutation |',
        '|---:|---:|---:|---:|---:|',
    ]
    for bits in WIDTHS:
        cells = [str(bits), str(128 // bits)]
        for component in COMPONENTS:
            key = component, bits
            all_timing = timings[key]
            samples = [row for row in all_timing if not row['warmup']]
            rss = median(row['prover_peak_rss_kib'] for row in cold[key]) / 1024
            size = proof_size(all_timing + cold[key], 'proof_bytes')
            prover = median(row['prover_ms'] for row in samples)
            verifier = median(row['verifier_ms'] for row in samples) * 1000
            cells.append(f'{prover:.3f}/{size:,}/{verifier:.2f}/{rss:.2f}')
        lines.append('| ' + ' | '.join(cells) + ' |')
    lines.extend((
        '',
        f'All runs pin one worker to CPU {options.cpu}. Times are medians of ten proofs, five per seed',
        'after two excluded warmups. Peak RSS is the median of three fresh-process readings',
        'taken immediately after proving. Inputs are ready before timing starts. Verification',
        'times cover transcript replay. Every proof passes independent source checks.',
        'All three standalone workers are built from the frozen paper source.',
        'The permutation proves equality of two untagged multisets.',
        '',
        f'Raw samples are in `{report_path(directory)}`.',
        '',
    ))
    return '\n'.join(lines)


def main():
    options = parse_options()
    directory = options.output.parent / 'runs' / str(time.time_ns())
    directory.mkdir(parents=True)
    cache = ROOT / 'target' / 'pio-bitwidth-paper' / PAPER_SOURCE_SHA256[:16]
    cache.mkdir(parents=True, exist_ok=True)
    options.source, historical_manifest = historical_source(cache)
    options.workers = build_workers(directory, options.source)
    save(directory / 'workers.json', {
        'historical_manifest_sha256': historical_manifest,
        'source_archive_sha256': PAPER_SOURCE_SHA256,
        'toolchain': PAPER_TOOLCHAIN,
        'profile': 'bench',
        'workers_sha256': {component: digest(worker) for component, worker in options.workers.items()},
    })
    timings = {(c, bits): [] for c in COMPONENTS for bits in WIDTHS}
    cold = {key: [] for key in timings}
    for suite in (('permutation',), ('inner-product', 'hadamard')):
        for i, seed in enumerate(SEEDS[:2]):
            widths = WIDTHS if i == 0 else WIDTHS[::-1]
            components = suite if i == 0 else suite[::-1]
            for bits in widths:
                for component in components:
                    timings[component, bits] += measure(options, directory, component, bits, seed, 'timing')
        for seed in SEEDS:
            for bits in WIDTHS:
                for component in suite:
                    cold[component, bits] += measure(options, directory, component, bits, seed, 'rss')
    table = render(options, directory, timings, cold)
    updated = options.output.with_suffix(options.output.suffix + '.tmp')
    updated.write_text(table, encoding='utf-8')
    updated.replace(options.output)
    print(table, end='')


if __name__ == '__main__':
    try:
        main()
    except (AttributeError, KeyError, OSError, ValueError) as error:
        print(f'PIOP bitwidth benchmark failed: {error}', file=sys.stderr)
        sys.exit(1)
