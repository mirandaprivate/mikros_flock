//! One coordinatewise product over each actual binary subfield of F128.
//!
//! The same number of logical coordinates is used at each width. Source setup,
//! transcript binding, serialization, and direct source checks are outside the
//! prover and verifier timers. `--embed-f128` uses the same input coordinates
//! and stores each coordinate in a separate F128 word.

#[path = "support/process_memory.rs"]
mod process_memory;
use process_memory::process_status_kib;

use mikros::hadamard::bitwidth as hadamard;

use flock_core::challenger::{Challenger, FsChallenger};
use flock_field::{F128, F256Unreduced, test_rng::Rng};
use flock_hash::HashKind;
use mikros_permutation::field::{SmallField, from_raw, raw};
use rayon::prelude::{
    IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator, ParallelSliceMut,
};
use serde_json::json;
use std::{env, time::Instant};

const WIDTHS: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];
const DEFAULT_SEED: u64 = 0x4841_4441_4d41_5244;

struct Options {
    logs: Vec<usize>,
    widths: Vec<usize>,
    threads: usize,
    reps: usize,
    warmups: usize,
    seed: u64,
    embed_f128: bool,
}

fn number<T: std::str::FromStr>(option: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid {option}: {value}"))
}

fn parse_options() -> Result<Option<Options>, String> {
    let mut options = Options {
        logs: vec![20, 22],
        widths: WIDTHS.to_vec(),
        threads: 1,
        reps: 10,
        warmups: 2,
        seed: DEFAULT_SEED,
        embed_f128: false,
    };
    let mut args = env::args().skip(1);
    while let Some(option) = args.next() {
        match option.as_str() {
            "--bench" => continue,
            "--embed-f128" => {
                options.embed_f128 = true;
                continue;
            }
            "-h" | "--help" => {
                println!(
                    "hadamard_bitwidth [--log-n 20,22] [--bits 1,2,4,8,16,32,64,128] \
                     [--threads 1] [--reps 10] [--warmups 2] [--seed DECIMAL] [--embed-f128]"
                );
                return Ok(None);
            }
            _ => {}
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {option}"))?;
        match option.as_str() {
            "--log-n" | "--bits" => {
                let list = value
                    .split(',')
                    .map(|x| number(&option, x))
                    .collect::<Result<_, _>>()?;
                if option == "--log-n" {
                    options.logs = list;
                } else {
                    options.widths = list;
                }
            }
            "--threads" => options.threads = number(&option, &value)?,
            "--reps" => options.reps = number(&option, &value)?,
            "--warmups" => options.warmups = number(&option, &value)?,
            "--seed" => options.seed = number(&option, &value)?,
            _ => return Err(format!("unknown option {option}")),
        }
    }
    if options.reps == 0
        || options.threads == 0
        || options.warmups.checked_add(options.reps).is_none()
    {
        return Err(
            "reps and threads must be positive and the total sample count must fit usize".into(),
        );
    }
    if options.widths.iter().any(|bits| !WIDTHS.contains(bits)) {
        return Err("bits must be chosen from 1,2,4,8,16,32,64,128".into());
    }
    if options.logs.iter().any(|&log| {
        log >= usize::BITS as usize
            || options
                .widths
                .iter()
                .any(|bits| (1usize << log) < 128 / bits)
    }) {
        return Err(
            "each log-n must fit usize and provide at least one packed word at each width".into(),
        );
    }
    Ok(Some(options))
}

fn make_sources(field: &SmallField, rows: usize, seed: u64) -> ([Vec<F128>; 3], blake3::Hash) {
    let bits = field.bits;
    let mask = field.mask();
    let mut rng = Rng::new(seed);
    let a = rng.f128_vec(rows);
    let b = rng.f128_vec(rows);
    let c: Vec<_> = a
        .par_iter()
        .zip(&b)
        .map(|(&a, &b)| {
            let (a, b) = (raw(a), raw(b));
            let mut word = 0;
            for shift in (0..128).step_by(bits) {
                let (x, y) = ((a >> shift) & mask, (b >> shift) & mask);
                word |= field.multiply(x, y) << shift;
            }
            from_raw(word)
        })
        .collect();
    let sources = [a, b, c];
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mikros-hadamard-bitwidth-sources-v1");
    hasher.update(&(bits as u64).to_le_bytes());
    hasher.update(&(rows as u64).to_le_bytes());
    for words in &sources {
        for &word in words {
            hasher.update(&raw(word).to_le_bytes());
        }
    }
    (sources, hasher.finalize())
}

fn challenger(digest: blake3::Hash) -> FsChallenger {
    let mut ch = FsChallenger::with_hash(b"mikros-hadamard-bitwidth-v1", HashKind::Blake3);
    ch.observe_bytes(digest.as_bytes());
    ch
}

fn embed_f128(words: Vec<F128>, field: &SmallField) -> Vec<F128> {
    let bits = field.bits;
    if bits == 128 {
        return words;
    }
    let kappa = 128 / bits;
    let mask = field.mask();
    let mut expanded = vec![F128::ZERO; words.len() * kappa];
    expanded
        .par_chunks_exact_mut(kappa)
        .zip(words.par_iter())
        .for_each(|(row, &word)| {
            let word = raw(word);
            for (column, out) in row.iter_mut().enumerate() {
                *out = field.embed((word >> (column * bits)) & mask);
            }
        });
    expanded
}

// Expand the linear form independently of the production interpolation,
// projection, packed inner product, and row tensor kernels.
fn authenticate(
    words: &[F128],
    field: &SmallField,
    claim: &hadamard::Claim,
) -> Result<bool, String> {
    let bits = field.bits;
    if claim.columns.len() != 128 / bits || words.len().ilog2() as usize != claim.rows.len() {
        return Err("mis-sized terminal claim".into());
    }
    let mut weights = Vec::with_capacity(words.len());
    weights.push(F128::ONE);
    for &[low, high] in &claim.rows {
        let size = weights.len();
        for i in 0..size {
            let w = weights[i];
            weights[i] = w * low;
            weights.push(w * high);
        }
    }
    let value = if bits == 128 {
        let dot = words
            .par_iter()
            .zip(&weights)
            .map(|(&word, &weight)| word.mul_unreduced(weight))
            .reduce(|| F256Unreduced::ZERO, |a, b| a ^ b)
            .reduce();
        dot * claim.columns[0]
    } else {
        let bit_weight: [F128; 128] =
            std::array::from_fn(|i| claim.columns[i / bits] * field.basis()[i % bits]);
        let mut tables = [[F128::ZERO; 256]; 16];
        for (byte, table) in tables.iter_mut().enumerate() {
            for index in 1usize..256 {
                let bit = index.trailing_zeros() as usize;
                table[index] = table[index & (index - 1)] + bit_weight[byte * 8 + bit];
            }
        }
        words
            .par_iter()
            .zip(&weights)
            .map(|(&word, &weight)| {
                let mut projection = F128::ZERO;
                for (byte, table) in raw(word).to_le_bytes().into_iter().zip(&tables) {
                    projection += table[byte as usize];
                }
                projection.mul_unreduced(weight)
            })
            .reduce(|| F256Unreduced::ZERO, |a, b| a ^ b)
            .reduce()
    };
    Ok(value == claim.value)
}

fn run_case(log_n: usize, source_bits: usize, options: &Options) -> Result<(), String> {
    let (mode, bits) = if options.embed_f128 {
        ("unpacked-f128", 128)
    } else {
        ("packed", source_bits)
    };
    let kappa = 128 / bits;
    let logical_values = 1 << log_n;
    let packed_rows = logical_values / kappa;
    eprintln!(
        "[hadamard-bitwidth] log_n={log_n} source_bits={source_bits} mode={mode} proof_rows={packed_rows}"
    );
    let field = SmallField::for_width(bits).map_err(|e| format!("{e:?}"))?;
    let source_field = SmallField::for_width(source_bits).map_err(|e| format!("{e:?}"))?;
    let seed = options.seed ^ ((log_n as u64) << 32) ^ source_bits as u64;
    let (mut sources, digest) =
        make_sources(source_field, logical_values / (128 / source_bits), seed);
    if options.embed_f128 {
        sources = sources.map(|words| embed_f128(words, source_field));
    }
    let [a, b, c] = &sources;
    hadamard::warmup(bits)?;

    let mut expected_receipt = None;
    for sample in 0..options.warmups + options.reps {
        let warmup = sample < options.warmups;
        let round = if warmup {
            sample + 1
        } else {
            sample - options.warmups + 1
        };
        let mut prover_ch = challenger(digest);
        let input_rss_kib = process_status_kib("VmRSS:");
        let start = Instant::now();
        let (proof, prover_claims) =
            hadamard::batch::prove(&[a], &[b], &[c], bits, &mut prover_ch)?;
        let prover_ms = start.elapsed().as_secs_f64() * 1000.0;
        let prover_peak_rss_kib = process_status_kib("VmHWM:");
        let proof_bytes = bincode::serialize(&proof).map_err(|e| e.to_string())?;
        let decoded = bincode::deserialize(&proof_bytes).map_err(|e| e.to_string())?;
        let mut verifier_ch = challenger(digest);
        let start = Instant::now();
        let claims = hadamard::batch::verify(packed_rows, bits, 1, &decoded, &mut verifier_ch)?;
        let verifier_ms = start.elapsed().as_secs_f64() * 1000.0;
        let successor = prover_ch.sample_f128();
        if claims != prover_claims || successor != verifier_ch.sample_f128() {
            return Err(format!(
                "terminal claims or transcript differ for {log_n}/{bits} round {round}"
            ));
        }
        for (name, (words, claim)) in ["A", "B", "C"]
            .into_iter()
            .zip(sources.iter().zip(&claims[0]))
        {
            if !authenticate(words, field, claim)? {
                return Err(format!(
                    "{name} source check failed for {log_n}/{bits} round {round}"
                ));
            }
        }
        let mut receipt_hasher = blake3::Hasher::new();
        receipt_hasher.update(&proof_bytes);
        receipt_hasher.update(&bincode::serialize(&claims).map_err(|e| e.to_string())?);
        receipt_hasher.update(&raw(successor).to_le_bytes());
        let receipt = receipt_hasher.finalize();
        if *expected_receipt.get_or_insert(receipt) != receipt {
            return Err(format!(
                "nondeterministic proof receipt for {log_n}/{bits} round {round}"
            ));
        }
        println!(
            "{}",
            json!({
                "record": "sample",
                "component":"hadamard",
                "implementation_source":"complete linked workspace; revision recorded by benchmark driver",
                "fixture_source":"frozen paper hadamard_bitwidth with current shared PLONK Hadamard driver",
                "architecture":std::env::consts::ARCH,
                "rayon_threads":rayon::current_num_threads(),
                "all_core_threads":flock_parallel::all_core_pool().current_num_threads(),
                "proof_blake3":blake3::hash(&proof_bytes).to_hex().as_str(),
                "verified":true, "transcript_match":true, "source_claims_checked":3,
                "input_rss_kib":input_rss_kib, "prover_peak_rss_kib":prover_peak_rss_kib, "process_peak_rss_kib":process_status_kib("VmHWM:"), "log_n": log_n, "bits": bits, "kappa": kappa,
                "source_bits": source_bits, "mode": mode, "source_receipt": digest.to_hex().as_str(),
                "packed_rows": packed_rows, "logical_values": logical_values,
                "threads": options.threads, "round": round, "warmup": warmup, "seed": options.seed,
                "prover_ms": prover_ms, "verifier_ms": verifier_ms, "proof_bytes": proof_bytes.len(),
                "proof_field_elements": proof.field_elements(), "authenticated": true,
                "receipt": receipt.to_hex().as_str(),
            })
        );
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let Some(options) = parse_options()? else {
        return Ok(());
    };
    if !flock_parallel::init_all_core_pool(options.threads) {
        return Err("all-core pool was initialized before benchmark thread configuration".into());
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(options.threads)
        .build()
        .map_err(|e| e.to_string())?
        .install(|| {
            for &log_n in &options.logs {
                for &bits in &options.widths {
                    run_case(log_n, bits, &options)?;
                }
            }
            Ok(())
        })
}

fn main() {
    if let Err(error) = run() {
        eprintln!("hadamard bitwidth benchmark failed: {error}");
        std::process::exit(1);
    }
}
