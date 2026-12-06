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
//! The subfield Laurent helpers originate from the frozen fixture. The
//! bench-only packed_subfield_ip helper removes the legacy optional single-word
//! GFNI API, retaining its byte Lookup fallback; the default fused branch is
//! unchanged at the protocol level. The 32- and 64-bit coefficient kernels use
//! PMULL when enabled on AArch64. The source, lookup, inner-product and
//! transcript implementations link the current workspace.
//! A packed subfield inner-product PIOP with a fixed number of coordinates.
//! Input generation and binding, serialization, and direct terminal source
//! authentication are outside the prover and verifier timers.

#[path = "bitwidth_support/ip_coefficients.rs"]
mod ip_coefficients;
#[path = "bitwidth_support/packed_subfield_ip.rs"]
mod subfield;

use flock_core::challenger::{Challenger, FsChallenger};
use flock_field::{F128, F256Unreduced, test_rng::Rng};
use flock_hash::HashKind;
use mikros::{InnerProductProof, MatrixClaim, inner_product, packed_ip};
use mikros_permutation::field::{FastField, SmallField, raw};
use rayon::prelude::{IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator};
use serde_json::json;
use std::{env, time::Instant};

const WIDTHS: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];
const DEFAULT_SEED: u64 = 0x4d49_4b52_4f53_4950;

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

fn options() -> Result<Option<Options>, String> {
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
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--bench" => continue,
            "--embed-f128" => {
                options.embed_f128 = true;
                continue;
            }
            "-h" | "--help" => {
                println!(
                    "inner_product_bitwidth [--log-n 20] [--bits 1,2,4,8,16,32,64,128] \
                          [--threads 1] [--reps 10] [--warmups 2] [--seed DECIMAL] [--embed-f128]"
                );
                return Ok(None);
            }
            _ => {}
        }
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--log-n" | "--bits" => {
                let list = value
                    .split(',')
                    .map(|n| number(&flag, n))
                    .collect::<Result<_, _>>()?;
                if flag == "--log-n" {
                    options.logs = list;
                } else {
                    options.widths = list;
                }
            }
            "--threads" => options.threads = number(&flag, &value)?,
            "--reps" => options.reps = number(&flag, &value)?,
            "--warmups" => options.warmups = number(&flag, &value)?,
            "--seed" => options.seed = number(&flag, &value)?,
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if options.reps == 0
        || options.threads == 0
        || options.warmups.checked_add(options.reps).is_none()
    {
        return Err("require positive reps and threads and a valid total sample count".into());
    }
    if options.widths.iter().any(|bits| !WIDTHS.contains(bits)) {
        return Err("bits must be chosen from 1,2,4,8,16,32,64,128".into());
    }
    if options.logs.iter().any(|&log| {
        log > 30
            || log >= usize::BITS as usize - 4
            || options
                .widths
                .iter()
                .any(|bits| (1usize << log) < 128 / bits)
    }) {
        return Err("require at least one packed word and log-n at most 30".into());
    }
    Ok(Some(options))
}

fn reference_claim(a: &[F128], b: &[F128], field: &SmallField) -> u128 {
    let bits = field.bits;
    let mask = field.mask();
    a.par_iter()
        .zip(b)
        .map(|(&a, &b)| {
            let (a, b) = (raw(a), raw(b));
            (0..128).step_by(bits).fold(0, |sum, shift| {
                sum ^ field.multiply((a >> shift) & mask, (b >> shift) & mask)
            })
        })
        .reduce(|| 0, |a, b| a ^ b)
}

fn check_coefficients(a: &[F128], b: &[F128], field: &FastField) -> Result<(), String> {
    let bits = field.base.bits;
    let kappa = 128 / bits;
    let mask = field.base.mask();
    let n = a.len().min(8);
    let mut expected = vec![0; 2 * kappa - 1];
    for (&a, &b) in a[..n].iter().zip(&b[..n]) {
        let (a, b) = (raw(a), raw(b));
        for i in 0..kappa {
            for j in 0..kappa {
                expected[kappa - 1 + i - j] ^= field
                    .base
                    .multiply((a >> (i * bits)) & mask, (b >> (j * bits)) & mask);
            }
        }
    }
    if ip_coefficients::correlate(&a[..n], &b[..n], field) != expected {
        return Err("raw coefficients differ from independently computed correlations".into());
    }
    Ok(())
}

fn challenger(digest: blake3::Hash) -> FsChallenger {
    let mut ch = FsChallenger::with_hash(b"mikros-inner-product-bitwidth-v1", HashKind::Blake3);
    ch.observe_bytes(digest.as_bytes());
    ch
}

// This evaluates the original subfield coordinates directly without the
// prover's carryless correlation, projection tables, or IP folding kernel.
fn authenticate(words: &[F128], field: &FastField, query: &MatrixClaim) -> bool {
    let bits = field.base.bits;
    let mask = field.base.mask();
    let columns = 128 / bits;
    if query.column_weights.len() != columns
        || words.len().ilog2() as usize != query.row_factors.len()
    {
        return false;
    }
    let mut weights = Vec::with_capacity(words.len());
    weights.push(F128::ONE);
    for &[low, high] in query.row_factors.iter().rev() {
        for i in 0..weights.len() {
            let w = weights[i];
            weights[i] = w * low;
            weights.push(w * high);
        }
    }
    words
        .par_iter()
        .zip(&weights)
        .map(|(&word, &weight)| {
            let v = raw(word);
            let projected = query
                .column_weights
                .iter()
                .enumerate()
                .fold(F128::ZERO, |sum, (i, &column)| {
                    sum + column * field.embed((v >> (i * bits)) & mask)
                });
            projected.mul_unreduced(weight)
        })
        .reduce(|| F256Unreduced::ZERO, |a, b| a ^ b)
        .reduce()
        == query.value
}

enum Proof {
    Binary(packed_ip::Proof),
    Subfield(subfield::Proof),
    Full(InnerProductProof),
}

impl Proof {
    fn serialize(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::Binary(p) => bincode::serialize(p),
            Self::Subfield(p) => bincode::serialize(p),
            Self::Full(p) => bincode::serialize(p),
        }
        .map_err(|err| err.to_string())
    }

    fn deserialize(bytes: &[u8], bits: usize) -> Result<Self, String> {
        match bits {
            1 => bincode::deserialize(bytes).map(Self::Binary),
            128 => bincode::deserialize(bytes).map(Self::Full),
            _ => bincode::deserialize(bytes).map(Self::Subfield),
        }
        .map_err(|err| err.to_string())
    }

    fn verify(
        &self,
        log_n: usize,
        claim: u128,
        field: &FastField,
        ch: &mut FsChallenger,
    ) -> Result<[MatrixClaim; 2], String> {
        match self {
            Self::Binary(p) => packed_ip::verify(p, log_n, field.embed(claim), ch)
                .map(|claims| [claims.a, claims.b])
                .map_err(|err| err.to_string()),
            Self::Subfield(p) => subfield::verify(p, log_n, claim, field, ch),
            Self::Full(p) => {
                if p.rounds.len() != log_n {
                    return Err("wrong full-width sumcheck round count".into());
                }
                let point = inner_product::verify(p, field.embed(claim), ch)
                    .map_err(|err| err.to_string())?;
                Ok(subfield::terminals(
                    p,
                    &point,
                    vec![F128::ONE],
                    vec![F128::ONE],
                ))
            }
        }
    }
}

fn run_case(log_n: usize, source_bits: usize, opts: &Options) -> Result<(), String> {
    let bits = if opts.embed_f128 { 128 } else { source_bits };
    let mode = if opts.embed_f128 {
        "unpacked-f128"
    } else {
        "packed"
    };
    let engine = match bits {
        1 => "binary-laurent",
        128 => "native-f128",
        _ => "subfield-laurent",
    };
    let kappa = 128 / bits;
    let n = 1usize << log_n;
    let source_rows = n / (128 / source_bits);
    let source_field = FastField::for_width(source_bits).map_err(|err| format!("{err:?}"))?;
    let mut rng = Rng::new(opts.seed ^ ((log_n as u64) << 32) ^ source_bits as u64);
    let mut a = rng.f128_vec(source_rows);
    let mut b = rng.f128_vec(source_rows);
    let source_claim = reference_claim(&a, &b, source_field.base);
    if bits != 1 && bits != 128 {
        check_coefficients(&a, &b, source_field)?;
    }
    let mut source_hasher = blake3::Hasher::new();
    source_hasher.update(&(log_n as u64).to_le_bytes());
    source_hasher.update(&(source_bits as u64).to_le_bytes());
    source_hasher.update(&source_claim.to_le_bytes());
    for input in [&a, &b] {
        source_hasher.update(subfield::storage_bytes(input));
    }
    let digest = source_hasher.finalize();
    let (field, claimed) = if opts.embed_f128 && source_bits != 128 {
        let mask = source_field.base.mask();
        let expand = |input: Vec<F128>| -> Vec<F128> {
            input
                .into_iter()
                .flat_map(|word| {
                    (0..128)
                        .step_by(source_bits)
                        .map(move |shift| source_field.embed((raw(word) >> shift) & mask))
                })
                .collect()
        };
        a = expand(a);
        b = expand(b);
        let full_field = FastField::for_width(128).map_err(|err| format!("{err:?}"))?;
        let claimed = raw(source_field.embed(source_claim));
        if reference_claim(&a, &b, full_field.base) != claimed {
            return Err("embedded inner product differs from the original subfield claim".into());
        }
        (full_field, claimed)
    } else {
        (source_field, source_claim)
    };
    let rows = n / kappa;
    eprintln!(
        "[inner-product-bitwidth] log_n={log_n} bits={bits} engine={engine} packed_rows={rows}"
    );

    let mut expected_receipt = None;
    for i in 0..opts.warmups + opts.reps {
        let warmup = i < opts.warmups;
        let round = if warmup { i + 1 } else { i - opts.warmups + 1 };
        let mut prover = challenger(digest);
        // The F128 engine consumes its input buffers. Clone the committed
        // originals before the timer to give both paths ready-made inputs.
        let owned = (bits == 128).then(|| (a.clone(), b.clone()));
        let input_rss_kib = process_status_kib("VmRSS:");
        let start = Instant::now();
        let mut stages = None;
        let (proof, produced_claims) = match bits {
            1 => {
                let (p, claims) = packed_ip::prove(
                    subfield::storage_bytes(&a),
                    subfield::storage_bytes(&b),
                    log_n,
                    field.embed(claimed),
                    &mut prover,
                )
                .map_err(|err| err.to_string())?;
                (Proof::Binary(p), [claims.a, claims.b])
            }
            128 => {
                let (a, b) = owned.expect("full-width inputs prepared");
                let (p, point) = inner_product::prove_native_owned(a, b, &mut prover);
                let claims = subfield::terminals(&p, &point, vec![F128::ONE], vec![F128::ONE]);
                (Proof::Full(p), claims)
            }
            _ => {
                let (p, claims, measured) =
                    subfield::prove_with_stages(&a, &b, log_n, claimed, field, &mut prover)?;
                stages = Some(measured);
                (Proof::Subfield(p), claims)
            }
        };
        let prover_ms = start.elapsed().as_secs_f64() * 1000.0;
        let prover_peak_rss_kib = process_status_kib("VmHWM:");
        let bytes = proof.serialize()?;
        let decoded = Proof::deserialize(&bytes, bits)?;
        let mut verifier = challenger(digest);
        let start = Instant::now();
        let claims = decoded.verify(log_n, claimed, field, &mut verifier)?;
        let verifier_ms = start.elapsed().as_secs_f64() * 1000.0;

        let successor = prover.sample_f128();
        if claims != produced_claims || successor != verifier.sample_f128() {
            return Err(format!(
                "terminal claims or transcript disagree for {log_n}/{bits} sample {round}"
            ));
        }
        for (input, query) in [&a, &b].into_iter().zip(&claims) {
            if !authenticate(input, field, query) {
                return Err(format!(
                    "source authentication failed for {log_n}/{bits} sample {round}"
                ));
            }
        }
        if i == 0
            && decoded
                .verify(log_n, claimed ^ 1, field, &mut challenger(digest))
                .is_ok()
        {
            return Err(format!("wrong inner product accepted for {log_n}/{bits}"));
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(&bytes);
        hasher.update(&raw(successor).to_le_bytes());
        let receipt = hasher.finalize();
        if *expected_receipt.get_or_insert(receipt) != receipt {
            return Err(format!(
                "inconsistent proof receipt for {log_n}/{bits} sample {round}"
            ));
        }
        println!(
            "{}",
            json!({
                "record": "sample",
                "component":"inner-product",
                "implementation_source":"complete linked workspace; revision recorded by benchmark driver",
                "fixture_source":"frozen paper inner_product_bitwidth; current linked projection and coefficient kernels",
                "architecture":std::env::consts::ARCH,
                "rayon_threads":rayon::current_num_threads(),
                "all_core_threads":flock_parallel::all_core_pool().current_num_threads(),
                "proof_blake3":blake3::hash(&bytes).to_hex().as_str(),
                "verified":true, "transcript_match":true, "source_claims_checked":2,
                "input_rss_kib":input_rss_kib, "prover_peak_rss_kib":prover_peak_rss_kib, "process_peak_rss_kib":process_status_kib("VmHWM:"), "log_n": log_n, "bits": bits, "kappa": kappa, "mode": mode, "engine": engine,
                "source_bits": source_bits, "source_receipt": digest.to_hex().as_str(), "packed_rows": rows, "logical_values": n,
                "threads": opts.threads, "round": round, "warmup": warmup, "seed": opts.seed, "prover_ms": prover_ms,
                "verifier_ms": verifier_ms, "proof_bytes": bytes.len(), "authenticated": true, "receipt": receipt.to_hex().as_str(),
                "stages": stages,
            })
        );
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let Some(opts) = options()? else {
        return Ok(());
    };
    if !flock_parallel::init_all_core_pool(opts.threads) {
        return Err("all-core pool was initialized before benchmark thread configuration".into());
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(opts.threads)
        .build()
        .map_err(|err| err.to_string())?
        .install(|| {
            for &log in &opts.logs {
                for &width in &opts.widths {
                    run_case(log, width, &opts)?;
                }
            }
            Ok(())
        })
}

fn main() {
    if let Err(error) = run() {
        eprintln!("inner-product bitwidth benchmark failed: {error}");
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
