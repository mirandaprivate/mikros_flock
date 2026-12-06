//! Ligerito ladder soundness calculator with Johnson list decoding,
//! unique decoding, and optional out-of-domain binding.

#[path = "support/bench.rs"]
mod bench;

use bench::{Args, Result, require};
use std::f64::consts::LN_2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Regime {
    Johnson,
    Udr,
}

struct Options {
    m: u32,
    log_packing: u32,
    initial_k: u32,
    log_inv_rate: u32,
    regime: Regime,
    proximity_loss: f64,
    johnson_from: Option<usize>,
    eta: f64,
    field_bits: f64,
    ood_samples: u32,
    univariate_ood: bool,
    l0_zerocheck_ood: bool,
    query_grind: u32,
    max_ood_grind: f64,
    target: Option<f64>,
    overall: f64,
}

const HELP: &str = "Ligerito whole-protocol soundness estimate

cargo bench -p mikros --bench soundness -- --m LOG_WITNESS_BITS [OPTIONS]

  --log-packing N       log2 bits per packed element [7]
  --initial-k N         initial interleaving exponent [6]
  --log-inv-rate N      initial inverse-rate exponent [1]
  --regime MODE         johnson or udr [johnson]
  --proximity-loss A    UDR proximity loss [0.001]
  --johnson-from LEVEL  switch UDR ladder to Johnson at this level
  --eta A               slack below the Johnson radius [0.02]
  --field-bits N        log2 challenge field size [128]
  --ood-samples N       explicit OOD samples per level [1]
  --ood-kind K          multilinear or univariate [multilinear]
  --l0-zerocheck-ood    use the zerocheck point for first-level OOD binding
  --query-grind N       per-level query grinding bits [0]
  --max-ood-grind N     add OOD samples above this challenge grinding cost [16]
  --target N            per-term target; overrides --overall
  --overall N           target for the sum of all errors [100]

The proximity-gap bound uses the BCHKS25 line analysis at every tensor fold.
The total combines the per-level bounds. Composition of OOD binding with
folding still requires mutual correlated agreement.";

impl Options {
    fn parse(args: Vec<String>) -> Result<Option<Self>> {
        let mut args = Args::new(args);
        if args.flag("--help") || args.flag("-h") {
            println!("{HELP}");
            return Ok(None);
        }
        let m = args.optional("--m")?.ok_or("provide --m or use --help")?;
        let log_packing = args.value("--log-packing", 7u32)?;
        let initial_k = args.value("--initial-k", 6u32)?;
        let log_inv_rate = args.value("--log-inv-rate", 1u32)?;
        let regime = match args.value("--regime", "johnson".to_owned())?.as_str() {
            "johnson" => Regime::Johnson,
            "udr" => Regime::Udr,
            _ => return Err("--regime must be johnson or udr".into()),
        };
        let proximity_loss: f64 = args.value("--proximity-loss", 0.001)?;
        let johnson_from = args.optional("--johnson-from")?;
        let eta: f64 = args.value("--eta", 0.02)?;
        let field_bits: f64 = args.value("--field-bits", 128.0)?;
        let ood_samples = args.value("--ood-samples", 1)?;
        let univariate_ood = match args.value("--ood-kind", "multilinear".to_owned())?.as_str() {
            "multilinear" => false,
            "univariate" => true,
            _ => return Err("--ood-kind must be multilinear or univariate".into()),
        };
        let l0_zerocheck_ood = args.flag("--l0-zerocheck-ood");
        let query_grind = args.value("--query-grind", 0)?;
        let max_ood_grind: f64 = args.value("--max-ood-grind", 16.0)?;
        let target = args.optional::<f64>("--target")?;
        let overall: f64 = args.value("--overall", 100.0)?;
        args.finish()?;
        require(
            log_packing.checked_add(initial_k).is_some_and(|k| m >= k)
                && initial_k > 0
                && log_inv_rate > 0,
            "invalid interleaving or witness dimensions",
        )?;
        require(
            [eta, proximity_loss, field_bits]
                .into_iter()
                .all(|x| x.is_finite() && x > 0.0)
                && max_ood_grind >= 0.0
                && overall.is_finite()
                && target.is_none_or(f64::is_finite),
            "nonfinite or invalid soundness parameters",
        )?;
        Ok(Some(Self {
            m,
            log_packing,
            initial_k,
            log_inv_rate,
            regime,
            proximity_loss,
            johnson_from,
            eta,
            field_bits,
            ood_samples,
            univariate_ood,
            l0_zerocheck_ood,
            query_grind,
            max_ood_grind,
            target,
            overall,
        }))
    }
}

#[derive(Clone, Copy)]
struct Level {
    log_cols: u32,
    interleave: u32,
    rate: u32,
}

fn ladder(log_n: u32, initial: u32, log_inv_rate: u32) -> Result<(Vec<Level>, u32)> {
    let mut dim = log_n - initial;
    let mut rate = log_inv_rate;
    let mut levels = vec![Level {
        log_cols: dim,
        interleave: initial,
        rate,
    }];
    while dim > 5 {
        rate = rate.checked_add(1).ok_or("rate exponent overflow")?;
        dim -= 3;
        levels.push(Level {
            log_cols: dim,
            interleave: 3,
            rate,
        });
    }
    Ok((levels, dim))
}

/// Stable addition in the base-two logarithmic domain.
fn log_add(left: f64, right: f64) -> f64 {
    let high = left.max(right);
    if high.is_infinite() {
        return high;
    }
    high + (left.min(right) - high).exp2().ln_1p() / LN_2
}

/// Compute log2(2^large - 2^small) without instantiating either power.
fn log_sub_powers(large: f64, small: f64) -> Result<f64> {
    require(
        large > small,
        "OOD field must be larger than the encoded block",
    )?;
    Ok(large + (-((small - large) * LN_2).exp_m1()).log2())
}

fn johnson_gap_log(level: Level, log_block: u32, log_sqrt_rho: f64, eta: f64) -> f64 {
    let log_ratio = log_sqrt_rho - 1.0 - eta.log2();
    // Once the ratio exceeds f64's integer precision, rounding to an integer
    // and adding 1/2 have no effect at the displayed precision.
    let log_m_half = if log_ratio > 53.0 {
        log_ratio
    } else {
        ((log_sqrt_rho.exp2() / (2.0 * eta)).ceil().max(3.0) + 0.5).log2()
    };
    let log_three = 3.0f64.log2();
    let log_coefficient =
        log_add(1.0 + 5.0 * log_m_half, log_three + log_m_half) - log_three - 3.0 * log_sqrt_rho;
    let line = log_add(
        log_coefficient + f64::from(log_block),
        log_m_half - log_sqrt_rho,
    );
    f64::from(level.interleave).log2() + line
}

fn rounded_count(value: f64) -> Result<u128> {
    let value = value.ceil();
    require(
        value.is_finite() && value >= 0.0 && value < u128::MAX as f64,
        "query or grinding count exceeds integer capacity",
    )?;
    Ok(value as u128)
}

#[derive(Default)]
struct Totals {
    queries: u128,
    challenge_grind: u128,
    query_grind: u128,
    max_grind: u128,
    ood_samples: u128,
    log_error: Option<f64>,
}

struct ProofSize {
    exact: Option<u128>,
    log: f64,
}

impl ProofSize {
    fn add(&mut self, count: u128, exponent: u32) {
        if count != 0 {
            self.exact = self
                .exact
                .and_then(|sum| sum.checked_add(count.checked_mul(1u128.checked_shl(exponent)?)?));
            self.log = log_add(self.log, (count as f64).log2() + f64::from(exponent));
        }
    }

    fn kib(&self) -> String {
        if let Some(bytes) = self.exact {
            let whole = bytes / 1024;
            let partial = bytes % 1024;
            (whole + u128::from(partial > 512 || (partial == 512 && whole % 2 == 1))).to_string()
        } else if self.log < 1024.0 {
            format!("{:.0}", (self.log - 10.0).exp2())
        } else {
            format!("2^{:.1}", self.log - 10.0)
        }
    }
}

fn checked_add(counter: &mut u128, count: u128) -> Result<()> {
    *counter = counter
        .checked_add(count)
        .ok_or("soundness count overflow")?;
    Ok(())
}

fn calculate(options: Options) -> Result<()> {
    let log_n = options.m - options.log_packing;
    let log_q = options.field_bits;
    let eta = options.eta;
    let (levels, final_dim) = ladder(log_n, options.initial_k, options.log_inv_rate)?;
    let default_s = if options.regime == Regime::Udr && options.johnson_from.is_none() {
        0
    } else {
        options.ood_samples
    };
    let target = options.target.unwrap_or_else(|| {
        options.overall + ((levels.len() * if default_s > 0 { 3 } else { 2 }) as f64).log2()
    });
    let ood_kind = if options.univariate_ood {
        "univariate"
    } else {
        "multilinear"
    };
    println!(
        "m={} (log_n={log_n} packed), initial interleave 2^{}, eta={eta}, |F|=2^{log_q}, s={default_s} ({ood_kind}) OOD/level, target {target:.1} bits/term",
        options.m, options.initial_k
    );
    println!(
        "{} levels + final block yr_log_n={final_dim}\n",
        levels.len()
    );
    println!(
        "{:>3} {:>6} {:>5} {:>4} {:>4} {:>6} {:>2} {:>4} {:>6} {:>6} {:>6} {:>6} {:>6}",
        "lvl",
        "rho",
        "cols",
        "ilv",
        "n=2^",
        "L_int",
        "s",
        "t",
        "pg",
        "ood",
        "query",
        "cgrind",
        "qgrind"
    );
    let mut totals = Totals::default();
    let mut size = ProofSize {
        exact: Some(0),
        log: f64::NEG_INFINITY,
    };
    for (i, level) in levels.into_iter().enumerate() {
        let Level {
            log_cols,
            interleave,
            rate,
        } = level;
        let log_block = log_cols
            .checked_add(rate)
            .ok_or("encoded block exponent overflow")?;
        let log_sqrt_rho = -0.5 * f64::from(rate);
        let sqrt_rho = log_sqrt_rho.exp2();
        let rho = (-f64::from(rate)).exp2();
        require(
            eta < 1.0 - sqrt_rho,
            format!("L{i}: eta {eta} >= 1-sqrt(rho) = {:.4}", 1.0 - sqrt_rho),
        )?;
        let unique =
            options.regime == Regime::Udr && options.johnson_from.is_none_or(|start| i < start);
        let (pg_bits, log_list, hit) = if unique {
            let gap_log = f64::from(interleave).log2() + 1.0 - options.proximity_loss.log2();
            (
                log_q - gap_log,
                0.0,
                (1.0 + rho) / 2.0 + options.proximity_loss,
            )
        } else {
            (
                log_q - johnson_gap_log(level, log_block, log_sqrt_rho, eta),
                -1.0 - eta.log2() - log_sqrt_rho,
                sqrt_rho + eta,
            )
        };
        require(
            hit > 0.0 && hit < 1.0,
            format!("L{i}: invalid query acceptance probability"),
        )?;

        let mu = f64::from(log_cols) + f64::from(interleave);
        let l0_bound = i == 0 && options.l0_zerocheck_ood;
        let mut s = if unique || l0_bound { 0 } else { default_s };
        let mut ood_bits = None;
        if !unique && (l0_bound || s > 0) {
            let collision = if options.univariate_ood && !l0_bound {
                let degree_log = if log_cols == 0 {
                    0.0
                } else {
                    log_sub_powers(f64::from(log_cols), 0.0)?
                };
                degree_log - log_sub_powers(log_q, f64::from(log_block))?
            } else {
                mu.log2() - log_q
            };
            let pair_bits = |count| -(2.0 * log_list - 1.0 + f64::from(count) * collision);
            let mut bits = if l0_bound {
                -(log_list + collision)
            } else {
                pair_bits(s)
            };
            while target - bits > options.max_ood_grind && s < 8 {
                s += 1;
                bits = pair_bits(s);
            }
            ood_bits = Some(bits);
        }

        let extra = if s > 0 || l0_bound || unique {
            0.0
        } else {
            log_list
        };
        let qg = f64::from(options.query_grind);
        let log_hit = hit.log2();
        let queries = rounded_count((target - qg + extra).max(0.0) / -log_hit)?;
        let query_bits = -(queries as f64 * log_hit + extra);
        if 1u128
            .checked_shl(log_block)
            .is_some_and(|length| queries > length)
        {
            eprintln!(
                "  WARNING L{i}: t={queries} > block length {}",
                1u128 << log_block
            );
        }
        let challenge = rounded_count(
            (target - pg_bits)
                .max(ood_bits.map_or(0.0, |b| target - b))
                .max(0.0),
        )?;
        checked_add(&mut totals.queries, queries)?;
        checked_add(&mut totals.challenge_grind, challenge)?;
        checked_add(&mut totals.query_grind, u128::from(options.query_grind))?;
        checked_add(&mut totals.ood_samples, u128::from(s))?;
        totals.max_grind = totals
            .max_grind
            .max(challenge)
            .max(u128::from(options.query_grind));
        for error in [
            Some(-(pg_bits + challenge as f64)),
            ood_bits.map(|b| -(b + challenge as f64)),
            Some(-(query_bits + qg)),
        ]
        .into_iter()
        .flatten()
        {
            totals.log_error = Some(log_add(
                totals.log_error.unwrap_or(f64::NEG_INFINITY),
                error,
            ));
        }

        let path_hashes = if queries == 0 {
            0
        } else {
            log_block.saturating_sub(128 - (queries - 1).leading_zeros())
        };
        size.add(
            queries,
            interleave
                .checked_add(4)
                .ok_or("leaf size exponent overflow")?,
        );
        size.add(
            queries
                .checked_mul(u128::from(path_hashes))
                .ok_or("Merkle proof size overflow")?,
            5,
        );
        size.add(u128::from(s), 4);
        let ood = ood_bits.map_or_else(|| "     -".into(), |bits| format!("{bits:6.1}"));
        println!(
            "{i:>3} 2^-{rate:<3} {log_cols:>5} 2^{interleave:<2} {log_block:>4} 2^{log_list:<4.1} {s:>2} {queries:>4} {pg_bits:6.1} {ood} {query_bits:6.1} {challenge:>6} {:>6}",
            options.query_grind
        );
    }
    size.add(u128::from(log_n) * 3, 4);
    size.add(1, final_dim + 4);
    let l0 = if options.l0_zerocheck_ood {
        " (+ L0 bound via zerocheck point, free)"
    } else {
        ""
    };
    println!(
        "\ntotal queries: {}, explicit OOD samples: {}{l0}",
        totals.queries, totals.ood_samples
    );
    println!(
        "challenge grinding (pg/ood): {} bits across levels; query grinding: {} bits; largest single grind: 2^{} hashes (pg/ood/query columns are pre-grind)",
        totals.challenge_grind, totals.query_grind, totals.max_grind
    );
    println!(
        "estimated proof size: {} KiB (query openings + pruned Merkle paths + sumcheck + yr block)",
        size.kib()
    );
    let log_error = totals.log_error.ok_or("missing soundness terms")?;
    println!(
        "TOTAL soundness error: 2^{log_error:.1}  ({:.1} bits of security)",
        -log_error
    );
    Ok(())
}

fn run() -> Result<()> {
    let args = std::env::args()
        .skip(1)
        .filter(|arg| arg != "--bench")
        .collect();
    if let Some(options) = Options::parse(args)? {
        calculate(options)?;
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("soundness calculation failed: {error}");
        std::process::exit(1);
    }
}
