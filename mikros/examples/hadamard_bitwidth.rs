//! Standalone PIOP benchmark using the complete linked workspace.
//!
//! Fixture generation, seed handling, prover/verifier timer boundaries,
//! serialization, transcript checks and independent source authentication are
//! retained from the paper benchmark. The three optional RSS reads use the
//! same macOS adapter as the local frozen-fixture reproduction.
//! No frozen source is overwritten; no production implementation is included
//! by an absolute path or fetched from the target/ cache at build time.
//!
//! Example arguments: --log-n 20 --bits 1,2,4,8,16,32,64,128
//!   --threads 1 --reps 5 --warmups 2 --seed 97
//! Run seed 98 in a separate process for the original timing schedule.
//! Leave MIKROS_COMPONENT_RSS unset during timing; set it only for separate
//! cold runs with --reps 1 --warmups 0. macOS does not pin a CPU core.
//! Each stdout line is a sample JSON record, preserving the original parser
//! schema and adding provenance, proof_blake3 and explicit check-status fields.
//! Sources and proof receipts retain their original hash construction.
//! Fixture archive SHA-256:
//! e626fbeb560e197e2ae1ff50676b64879403fc6282dd023c6aa7cb442069f4dc.
//!
//! Uses the current examples/e2e_plonk_bitwidth Hadamard driver, whose source
//! is shared with the current PLONK examples; all workspace libraries resolve
//! normally through Cargo. This is not a frozen-source benchmark executable.
//! One coordinatewise product over each actual binary subfield of F128.
//!
//! The same number of logical coordinates is used at each width. Source setup,
//! transcript binding, serialization, and direct source checks are outside the
//! prover and verifier timers. `--embed-f128` uses the same input coordinates
//! and stores each coordinate in a separate F128 word.

#[allow(dead_code)]
#[path = "e2e_plonk_bitwidth/hadamard.rs"]
mod hadamard;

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
        logs: vec![20],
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
                    "hadamard_bitwidth [--log-n 20] [--bits 1,2,4,8,16,32,64,128] \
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

fn process_status_kib(label: &str) -> Option<u64> {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("MIKROS_COMPONENT_RSS").is_some()) {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        macos_process_status_kib(label)
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_to_string("/proc/self/status")
            .expect("read Linux process status")
            .lines()
            .find_map(|line| {
                line.strip_prefix(label)?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
    }
}

// Local reproduction adapter only: Darwin reports ru_maxrss in bytes.
// The prover timer and all proof/source checks are unchanged.
#[cfg(target_os = "macos")]
fn macos_process_status_kib(label: &str) -> Option<u64> {
    #[repr(C)]
    struct Rusage {
        user_time: [i64; 2],
        system_time: [i64; 2],
        max_rss: i64,
        counters: [i64; 13],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut core::ffi::c_void,
            size: i32,
        ) -> i32;
    }
    if label == "VmHWM:" {
        let mut usage = Rusage {
            user_time: [0; 2],
            system_time: [0; 2],
            max_rss: 0,
            counters: [0; 13],
        };
        // SAFETY: Rusage matches the 64-bit Darwin ABI and points to writable storage.
        assert_eq!(unsafe { getrusage(0, &mut usage) }, 0, "getrusage failed");
        Some((usage.max_rss as u64).div_ceil(1024))
    } else if label == "VmRSS:" {
        // PROC_PIDTASKINFO = 4; proc_taskinfo is 96 bytes, with resident bytes second.
        let mut task = [0u64; 12];
        // SAFETY: the buffer has the ABI size and the call concerns this process only.
        let read = unsafe {
            proc_pidinfo(
                std::process::id() as i32,
                4,
                0,
                task.as_mut_ptr().cast(),
                96,
            )
        };
        assert_eq!(read, 96, "proc_pidinfo(PROC_PIDTASKINFO) failed");
        Some(task[1].div_ceil(1024))
    } else {
        panic!("unsupported RSS label: {label}");
    }
}
