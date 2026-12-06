//! Fixed-weight interpolation for byte and word coefficient fields.
use super::{
    Domain, Polys, aggregate_small,
    aggregate_stream32::monic_product,
    small_convolution::{convolve, convolve_bytes},
    subbyte_weight_tower,
};
use crate::field::{FastField, PolynomialEvaluation};
#[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
use flock_core::bits::transpose_8_u64s_to_64_bytes;
use flock_core::zerocheck::univariate_skip::{SplitEqGhash, build_eq};
use flock_field::{F128, F256Unreduced};
use rayon::prelude::*;
use std::sync::OnceLock;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
pub(super) mod parents16;
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
pub(super) mod parents32;
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "vpclmulqdq"
))]
mod parents64;
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
pub(super) mod parents8;
#[cfg(target_arch = "x86_64")]
mod simd_products;
#[cfg(target_arch = "x86_64")]
pub(super) mod tower_aggregation;

/// Multiplication by a fixed field element is binary-linear. The table
/// carries all sums of its eight images in polynomial-basis byte order.
fn byte_multiples(field: &FastField, mut weight: u128) -> [u16; 256] {
    let basis: [u16; 8] = std::array::from_fn(|_| {
        let image = weight as u16;
        weight = field.multiply_by_x(weight);
        image
    });
    let mut table = [0; 256];
    for value in 1usize..256 {
        table[value] = table[value & (value - 1)] ^ basis[value.trailing_zeros() as usize];
    }
    table
}

pub(super) fn prepare(prev: &Polys, domain: &Domain, active: usize) -> Polys {
    match prev.bits {
        8 => {
            let products = byte_products(domain.field);
            prepare_coset::<1>(prev, domain, active, |a, b| {
                products[a as usize][b as usize] as u16
            })
        }
        16 => prepare_coset::<2>(prev, domain, active, |a, b| domain.field.multiply16(a, b)),
        _ => unreachable!("supplementary byte tables require 8- or 16-bit coefficients"),
    }
}

pub(super) fn prepare_parents(prev: &Polys, domain: &Domain, active: usize, direct: bool) -> Polys {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if direct && prev.bits == 32 && domain.kappa == 4 && matches!(prev.degree, 1 | 2) && active >= 4
    {
        return super::aggregate_stream32::aarch64::prepare_parents(prev, domain.base, active);
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if direct
        && prev.bits == 8
        && domain.kappa == 16
        && matches!(prev.degree, 1 | 2 | 4)
        && active >= 16
    {
        return k8_convolution::prepare_parents(prev, domain.base, active);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if direct && prev.bits == 16 && prev.degree == 1 && domain.kappa == 8 && active >= 8 {
        return k16_tower::prepare_leaves(prev, domain.base, active);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if direct
        && prev.bits == 16
        && matches!(prev.degree, 2 | 4)
        && active >= 8
        && prev.bytes.as_ptr().cast::<u16>().is_aligned()
    {
        return k16_tower::prepare_parents(prev, domain.base, active);
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi",
        target_feature = "gfni",
        target_feature = "vpclmulqdq"
    ))]
    if direct
        && prev.bits == 8
        && domain.kappa == 16
        && matches!(prev.degree, 1 | 2 | 4 | 8)
        && active >= 16
    {
        return parents8::prepare(prev, domain.base, active);
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi",
        target_feature = "gfni",
        target_feature = "vpclmulqdq"
    ))]
    if direct
        && prev.bits == 16
        && domain.kappa == 8
        && matches!(prev.degree, 1 | 2 | 4)
        && active >= 8
    {
        return parents16::prepare(prev, domain.base, active);
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq"
    ))]
    if direct
        && prev.bits == 32
        && domain.kappa == 4
        && matches!(prev.degree, 1 | 2)
        && active >= (8 / prev.degree)
    {
        return parents32::prepare(prev, domain.base, active);
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq"
    ))]
    if direct && prev.bits == 64 && prev.degree == 1 && domain.kappa == 2 && active >= 4 {
        return parents64::prepare(prev, domain.base, active);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if direct && prev.bits == 64 && prev.degree == 1 && domain.kappa == 2 && active >= 2 {
        return super::aggregate_stream64::aarch64::prepare_parents(prev, domain.base, active);
    }
    match prev.bits {
        8 => {
            let products = byte_products(domain.base);
            parents::<1>(prev, domain, active, direct, |a, b| {
                products[a as usize][b as usize] as u16
            })
        }
        16 => parents::<2>(prev, domain, active, direct, |a, b| {
            domain.base.multiply16(a, b)
        }),
        32 => parent_rows(prev, domain, active, |a, b, out| {
            write_parent32(a, b, out, prev.degree, domain.base);
        }),
        64 => parent_rows(prev, domain, active, |a, b, out| {
            write_parent64(a, b, out, domain.base);
        }),
        _ => unreachable!("unsupported byte-aligned parent field"),
    }
}

pub(super) fn write_parent64(a: &[u8], b: &[u8], out: &mut [u8], field: &FastField) {
    let a = u64::from_le_bytes(a.try_into().unwrap());
    let b = u64::from_le_bytes(b.try_into().unwrap());
    let p = field.multiply(a.into(), b.into()) as u64;
    out[..8].copy_from_slice(&p.to_le_bytes());
    out[8..].copy_from_slice(&(a ^ b).to_le_bytes());
}

#[inline]
fn write_parent32(a: &[u8], b: &[u8], out: &mut [u8], degree: usize, field: &FastField) {
    let read = |coefficients: &[u8]| {
        let a0 = u32::from_le_bytes(coefficients[..4].try_into().unwrap());
        let a1 = if degree == 2 {
            u32::from_le_bytes(coefficients[4..8].try_into().unwrap())
        } else {
            0
        };
        [a0, a1]
    };
    let coeffs = monic_product(read(a), read(b), degree, field);
    for (dst, coeff) in out.chunks_exact_mut(4).zip(coeffs) {
        dst.copy_from_slice(&coeff.to_le_bytes());
    }
}

#[inline]
fn coefficient<const BYTES: usize>(raw: &[u8]) -> u16 {
    let lo = u16::from(raw[0]);
    if BYTES == 1 {
        lo
    } else {
        lo | (u16::from(raw[1]) << 8)
    }
}

#[inline]
fn write_coefficients<const BYTES: usize>(dst: &mut [u8], values: &[u16]) {
    for (raw, &value) in dst.chunks_exact_mut(BYTES).zip(values) {
        raw.copy_from_slice(&value.to_le_bytes()[..BYTES]);
    }
}

fn parents<const BYTES: usize>(
    prev: &Polys,
    domain: &Domain,
    active: usize,
    direct: bool,
    multiply: impl Fn(u16, u16) -> u16 + Sync,
) -> Polys {
    let degree = prev.degree;
    parent_rows(prev, domain, active, |a, b, out| {
        if degree == 1 {
            let a = coefficient::<BYTES>(a);
            let b = coefficient::<BYTES>(b);
            write_coefficients::<BYTES>(out, &[multiply(a, b), a ^ b]);
        } else if direct {
            convolve_bytes::<BYTES>(a, b, out, domain.base);
        } else {
            let mut av = [0; 8];
            let mut bv = [0; 8];
            for (i, (a, b)) in a.chunks_exact(BYTES).zip(b.chunks_exact(BYTES)).enumerate() {
                av[i] = coefficient::<BYTES>(a);
                bv[i] = coefficient::<BYTES>(b);
            }
            let mut coeffs = [0; 16];
            convolve::<BYTES>(
                &av[..degree],
                &bv[..degree],
                &mut coeffs[..2 * degree],
                domain.base,
            );
            write_coefficients::<BYTES>(out, &coeffs[..2 * degree]);
        }
    })
}

fn parent_rows(
    prev: &Polys,
    domain: &Domain,
    active: usize,
    product: impl Fn(&[u8], &[u8], &mut [u8]) + Sync,
) -> Polys {
    let count = prev.count / 2;
    let stride = 2 * prev.stride;
    let child_row_bytes = domain.kappa * prev.stride;
    let mut bytes = vec![0; count * stride];
    bytes[..active * stride]
        .par_chunks_mut(2 * child_row_bytes)
        .enumerate()
        .with_min_len(32)
        .for_each(|(row, out)| {
            let start = 2 * row * child_row_bytes;
            let (left, right) =
                prev.bytes[start..start + 2 * child_row_bytes].split_at(child_row_bytes);
            let inputs = left
                .chunks_exact(prev.stride)
                .zip(right.chunks_exact(prev.stride));
            for (out, (a, b)) in out.chunks_exact_mut(stride).zip(inputs) {
                product(a, b, out);
            }
        });
    Polys {
        count,
        degree: 2 * prev.degree,
        bits: prev.bits,
        stride,
        bytes,
    }
}

/// The image of one input byte at all supplementary points fits in one word
/// for K8 and K16. Interpolation is binary-linear, so XORing those images
/// evaluates every supplementary point together.
pub(super) struct CosetPlan {
    maps: Box<[[u128; 256]]>,
}

impl CosetPlan {
    fn new(domain: &Domain) -> Self {
        let field = domain.field;
        let bits = field.base.bits;
        debug_assert!(matches!(bits, 8 | 16) && bits * domain.kappa == 128);
        let mut maps = vec![[0u128; 256]; 16].into_boxed_slice();
        for column in 0..domain.kappa {
            let mut images = [0; 16];
            for (image, weights) in images.iter_mut().zip(&domain.off_weights) {
                *image = weights[column];
            }
            for byte in 0..bits / 8 {
                let basis: [u128; 8] = std::array::from_fn(|_| {
                    let output = images[..domain.kappa - 1]
                        .iter()
                        .enumerate()
                        .fold(0, |word, (i, &v)| word | (v << (bits * i)));
                    for image in &mut images[..domain.kappa - 1] {
                        *image = field.multiply_by_x(*image);
                    }
                    output
                });
                let table = &mut maps[column * (bits / 8) + byte];
                for i in 1usize..256 {
                    table[i] = table[i & (i - 1)] ^ basis[i.trailing_zeros() as usize];
                }
            }
        }
        Self { maps }
    }

    #[cfg(target_arch = "aarch64")]
    #[inline]
    pub(super) fn pair(&self, a: u128, b: u128) -> [u128; 2] {
        let a = a.to_le_bytes();
        let b = b.to_le_bytes();
        let mut values = [0; 2];
        for (index, table) in self.maps.iter().enumerate() {
            values[0] ^= table[a[index] as usize];
            values[1] ^= table[b[index] as usize];
        }
        values
    }
}

pub(super) fn coset_plan<const BYTES: usize>(domain: &Domain) -> &'static CosetPlan {
    static PLANS: [OnceLock<CosetPlan>; 2] = [const { OnceLock::new() }; 2];
    PLANS[BYTES - 1].get_or_init(|| CosetPlan::new(domain))
}

// Keep each interpolated coefficient packed across the supplementary nodes.
fn write_product_row<const BYTES: usize>(
    prev: &Polys,
    kappa: usize,
    row: usize,
    plan: &CosetPlan,
    field: &FastField,
    multiply: impl Fn(u16, u16) -> u16,
    out: &mut [u8],
    use_simd: bool,
) {
    let retained = out.len() / ((kappa - 1) * BYTES);
    macro_rules! dispatch {
        ($degree:literal, $stride:literal) => {{
            let words = coset_words::<BYTES, $degree, $stride>(prev, kappa, row, plan);
            #[cfg(target_arch = "x86_64")]
            if use_simd {
                // SAFETY: callers select this path only on CPUs with GFNI and SSSE3.
                unsafe { simd_products::write::<BYTES, $degree>(words, field, retained, out) };
                return;
            }
            let _ = use_simd;
            let mut coefficients = [[[0u16; 16]; 8]; 2];
            for (polys, words) in coefficients.iter_mut().zip(words) {
                for (poly, word) in polys.iter_mut().zip(words) {
                    let bytes = word.to_le_bytes();
                    for (value, src) in poly.iter_mut().zip(bytes.chunks_exact(BYTES)) {
                        *value = coefficient::<BYTES>(src);
                    }
                }
            }
            write_sample_products::<BYTES>(&coefficients, $degree, retained, field, multiply, out);
        }};
    }
    match (BYTES, prev.degree) {
        (1, 1) => dispatch!(1, 1),
        (1, 2) => dispatch!(2, 2),
        (1, 4) => dispatch!(4, 4),
        (1, 8) => dispatch!(8, 8),
        (2, 1) => dispatch!(1, 2),
        (2, 2) => dispatch!(2, 4),
        (2, 4) => dispatch!(4, 8),
        _ => unreachable!("unsupported K8/K16 coefficient shape"),
    }
}

fn use_simd_products() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        return std::is_x86_feature_detected!("gfni") && std::is_x86_feature_detected!("ssse3");
    }
    #[cfg(not(target_arch = "x86_64"))]
    false
}

#[inline]
fn coset_words<const BYTES: usize, const DEGREE: usize, const STRIDE: usize>(
    prev: &Polys,
    kappa: usize,
    row: usize,
    plan: &CosetPlan,
) -> [[u128; DEGREE]; 2] {
    debug_assert_eq!(prev.stride, STRIDE);
    let row_bytes = kappa * prev.stride;
    let start = 2 * row * row_bytes;
    let (left, right) = prev.bytes[start..start + 2 * row_bytes].split_at(row_bytes);
    let mut a = [0u128; DEGREE];
    let mut b = [0u128; DEGREE];
    let columns = left
        .as_chunks::<STRIDE>()
        .0
        .iter()
        .zip(right.as_chunks::<STRIDE>().0);
    for (column, (left, right)) in columns.enumerate() {
        let maps = &plan.maps[column * BYTES..][..BYTES];
        for nu in 0..DEGREE {
            let i = nu * BYTES;
            a[nu] ^= maps[0][left[i] as usize];
            b[nu] ^= maps[0][right[i] as usize];
            if BYTES == 2 {
                a[nu] ^= maps[1][left[i + 1] as usize];
                b[nu] ^= maps[1][right[i + 1] as usize];
            }
        }
    }
    [a, b]
}

fn fingerprint_words<const BYTES: usize>(
    prev: &Polys,
    kappa: usize,
    row: usize,
    plan: &CosetPlan,
) -> [[u128; 8]; 2] {
    fn pad<const DEGREE: usize>(input: [[u128; DEGREE]; 2]) -> [[u128; 8]; 2] {
        input.map(|words| {
            let mut out = [0; 8];
            out[..DEGREE].copy_from_slice(&words);
            out
        })
    }
    match (BYTES, prev.degree) {
        (1, 1) => pad(coset_words::<1, 1, 1>(prev, kappa, row, plan)),
        (1, 2) => pad(coset_words::<1, 2, 2>(prev, kappa, row, plan)),
        (1, 4) => pad(coset_words::<1, 4, 4>(prev, kappa, row, plan)),
        (1, 8) => coset_words::<1, 8, 8>(prev, kappa, row, plan),
        (2, 1) => pad(coset_words::<2, 1, 2>(prev, kappa, row, plan)),
        (2, 2) => pad(coset_words::<2, 2, 4>(prev, kappa, row, plan)),
        (2, 4) => pad(coset_words::<2, 4, 8>(prev, kappa, row, plan)),
        _ => unreachable!("unsupported K8/K16 coefficient shape"),
    }
}

fn prepare_coset<const BYTES: usize>(
    prev: &Polys,
    domain: &Domain,
    active: usize,
    multiply: impl Fn(u16, u16) -> u16 + Sync,
) -> Polys {
    let plan = coset_plan::<BYTES>(domain);
    let kappa = domain.kappa;
    let degree = prev.degree;
    let samples = kappa - 1;
    let active_rows = active.div_ceil(2 * kappa);
    let count = prev.count / (2 * kappa) * samples;
    let stride = 2 * degree * BYTES;
    let use_simd = use_simd_products();
    let mut bytes = vec![0; count * stride];
    bytes[..active_rows * samples * stride]
        .par_chunks_mut(samples * stride)
        .enumerate()
        .with_min_len(32)
        .for_each(|(row, out)| {
            write_product_row::<BYTES>(
                prev,
                kappa,
                row,
                plan,
                domain.field,
                &multiply,
                out,
                use_simd,
            );
        });
    Polys {
        count,
        degree: 2 * degree,
        bits: prev.bits,
        stride,
        bytes,
    }
}

fn write_sample_products<const BYTES: usize>(
    [a, b]: &[[[u16; 16]; 8]; 2],
    degree: usize,
    retained: usize,
    field: &FastField,
    multiply: impl Fn(u16, u16) -> u16,
    out: &mut [u8],
) {
    for (sample, dst) in out.chunks_exact_mut(retained * BYTES).enumerate() {
        if degree == 1 {
            let (a, b) = (a[0][sample], b[0][sample]);
            write_coefficients::<BYTES>(dst, &[multiply(a, b), a ^ b]);
        } else {
            let mut av = [0u8; 8];
            let mut bv = [0u8; 8];
            let bytes = degree * BYTES;
            for (i, (left, right)) in av[..bytes]
                .chunks_exact_mut(BYTES)
                .zip(bv[..bytes].chunks_exact_mut(BYTES))
                .enumerate()
            {
                left.copy_from_slice(&a[i][sample].to_le_bytes()[..BYTES]);
                right.copy_from_slice(&b[i][sample].to_le_bytes()[..BYTES]);
            }
            if retained == 2 * degree {
                convolve_bytes::<BYTES>(&av[..bytes], &bv[..bytes], dst, field);
            } else {
                let mut full = [0u8; 16];
                convolve_bytes::<BYTES>(&av[..bytes], &bv[..bytes], &mut full[..2 * bytes], field);
                dst.copy_from_slice(&full[..retained * BYTES]);
            }
        }
    }
}

pub(super) fn byte_products(field: &FastField) -> &'static [[u8; 256]] {
    assert_eq!(field.base.bits, 8);
    static PRODUCTS: OnceLock<Vec<[u8; 256]>> = OnceLock::new();
    PRODUCTS.get_or_init(|| {
        (0..256)
            .map(|weight| byte_multiples(field, weight).map(|value| value as u8))
            .collect()
    })
}

/// Consume each tile of supplementary coefficients before moving to the next
/// one. Fold the bit planes before weighting the base-field basis vectors or
/// evaluating at the fingerprint, so neither depends on the number of rows.
pub(super) fn aggregate_streamed(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    match prev.bits {
        8 => {
            let products = byte_products(domain.field);
            aggregate_coset_tiles::<1>(prev, domain, point, powers, 2 * prev.degree, |a, b| {
                u16::from(products[a as usize][b as usize])
            })
        }
        16 => aggregate_coset_tiles::<2>(prev, domain, point, powers, 2 * prev.degree, |a, b| {
            domain.field.multiply16(a, b)
        }),
        _ => unreachable!("streamed supplementary samples require K8 or K16"),
    }
}

enum DeferredMethod {
    BitPlanes,
    ByteTower,
    EvaluateFirst,
}

#[cfg(target_arch = "aarch64")]
pub(in crate::packed) mod k8_convolution;
#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
mod k8_tower64;

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) fn fingerprint_k8(
    children: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    k8_tower64::fingerprint(children, domain, point, powers)
}

/// Keep the K8 coset products coefficient-major through accumulation. Each
/// stripe contains exactly one NEON vector across the supplementary points.
#[cfg(target_arch = "aarch64")]
fn aggregate_byte_neon(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    retained: usize,
) -> Vec<F128> {
    const KAPPA: usize = 16;
    debug_assert_eq!(domain.kappa, KAPPA);
    let plan = coset_plan::<1>(domain);
    let rows = prev.count / (2 * KAPPA);
    let worker_bits = rayon::current_num_threads().next_power_of_two().ilog2() as usize;
    let high_bits = worker_bits
        .min(point.len().saturating_sub(6))
        .max(point.len().saturating_sub(10));
    #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
    if rayon::current_num_threads() == 1
        && point.len() >= 10
        && prev.degree <= 2
    {
        // Two nibble maps for each of 64 weights occupy 32 KiB.
        let eq = SplitEqGhash::with_n_hi(point, point.len() - 6);
        return k8_tower64::mapped_samples(prev, domain, &eq, powers, plan);
    }
    let eq = SplitEqGhash::with_n_hi(point, high_bits);
    debug_assert_eq!(rows, eq.lo.len() * eq.hi.len());
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    if eq.lo.len() >= 32 {
        return k8_tower64::samples(prev, domain, &eq, powers, retained, plan);
    }
    let degree = 2 * prev.degree;
    let coefficients = super::aggregate_samples::accumulate_factored(
        &eq,
        retained * KAPPA,
        true,
        || vec![0; retained * KAPPA],
        |out, row| {
            k8_convolution::products(prev, row, plan, out);
            out
        },
    );
    let mut samples = vec![powers[degree]; KAPPA - 1];
    for (stripe, &power) in coefficients.chunks_exact(KAPPA).zip(powers) {
        for (sample, &coefficient) in samples.iter_mut().zip(stripe) {
            *sample += coefficient * power;
        }
    }
    samples
}

fn deferred_method(bits: usize) -> DeferredMethod {
    if !cfg!(all(target_arch = "x86_64", target_feature = "avx2")) {
        DeferredMethod::EvaluateFirst
    } else if bits == 8 {
        DeferredMethod::ByteTower
    } else {
        DeferredMethod::BitPlanes
    }
}

pub(super) fn coefficient_first_enabled(prev: &Polys) -> bool {
    matches!(prev.bits, 8 | 16)
        // Ensure even the highest packed layer has at least 256 rows,
        // where parent bit-plane folding amortizes its table setup.
        && prev.count * prev.degree >= 256 * (128 / prev.bits).pow(2)
        && !matches!(deferred_method(prev.bits), DeferredMethod::EvaluateFirst)
}

pub(super) fn aggregate_deferred(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> Vec<F128> {
    match deferred_method(prev.bits) {
        DeferredMethod::BitPlanes => aggregate_streamed(prev, domain, point, powers),
        DeferredMethod::ByteTower => {
            aggregate_byte_tower(prev, domain, point, powers, 2 * prev.degree)
        }
        DeferredMethod::EvaluateFirst => aggregate_at_fingerprint(prev, domain, point, powers[1]),
    }
}

/// Weight small-field coefficients in GF(256) coordinates. Recompose the
/// full-field sums only after each tile is reduced.
fn aggregate_byte_tower(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    retained: usize,
) -> Vec<F128> {
    let kappa = domain.kappa;
    let coefficients = (kappa - 1) * retained;
    let plan = coset_plan::<1>(domain);
    let products = byte_products(domain.field);
    let multiply = |a, b| u16::from(products[a as usize][b as usize]);
    let use_simd = use_simd_products();
    const TILE_LOG_ROWS: usize = 8;
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(TILE_LOG_ROWS));
    assert_eq!(prev.count, 2 * kappa * eq.lo.len() * eq.hi.len());
    use subbyte_weight_tower::Accumulator;
    // Every tile has the same low equality weights. Split those weights into
    // GF(256) coordinates once; the one high factor is applied to the tile sums.
    let low: Vec<_> = eq
        .lo
        .iter()
        .copied()
        .map(Accumulator::weight_coordinates)
        .collect();
    let sums = eq
        .hi
        .par_iter()
        .enumerate()
        .filter(|&(_, high)| !high.is_zero())
        .map(|(tile, &high)| {
            let mut bytes = vec![0; coefficients];
            let mut acc = Accumulator::new(coefficients);
            for (row, &weight) in low.iter().enumerate() {
                write_product_row::<1>(
                    prev,
                    kappa,
                    tile * low.len() + row,
                    plan,
                    domain.field,
                    &multiply,
                    &mut bytes,
                    use_simd,
                );
                acc.add_coordinates(&bytes, weight);
            }
            let mut sums = acc.into_sums();
            for sum in &mut sums {
                *sum *= high;
            }
            sums
        })
        .reduce(
            || vec![F128::ZERO; coefficients],
            |mut a, b| {
                for (sum, value) in a.iter_mut().zip(b) {
                    *sum += value;
                }
                a
            },
        );
    sums.chunks_exact(retained)
        .map(|coefficients| {
            coefficients
                .iter()
                .zip(powers)
                .fold(powers[2 * prev.degree], |value, (&c, &z)| value + c * z)
        })
        .collect()
}

fn aggregate_coset_tiles<const BYTES: usize>(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    retained: usize,
    multiply: impl Fn(u16, u16) -> u16 + Sync,
) -> Vec<F128> {
    let plan = coset_plan::<BYTES>(domain);
    let use_simd = use_simd_products();
    const TILE_LOG_ROWS: usize = 9;
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(TILE_LOG_ROWS));
    assert_eq!(prev.count, 2 * domain.kappa * eq.lo.len() * eq.hi.len());
    let degree = 2 * prev.degree;
    let row_bytes = (domain.kappa - 1) * retained * BYTES;
    let stripe_bytes = row_bytes.next_multiple_of(8);
    let row_bits = 8 * row_bytes;
    // The low equality factors recur in every outer block. Build each
    // eight-row subset table once, including for all coefficient planes.
    let subsets: Vec<_> = eq.lo.chunks(8).map(aggregate_small::subset_table).collect();
    let zeros = || vec![F128::ZERO; row_bits];
    let bit_sums = eq
        .hi
        .par_iter()
        .enumerate()
        .fold(
            || (vec![0; 8 * stripe_bytes], zeros(), zeros()),
            |(mut rows, mut inner, mut sums), (tile, &hi)| {
                let start = tile * eq.lo.len();
                inner.fill(F128::ZERO);
                for (group, table) in subsets.iter().enumerate() {
                    let first = group * 8;
                    let live = (eq.lo.len() - first).min(8);
                    let live_mask = ((1u16 << live) - 1) as u8;
                    for (row, out) in rows.chunks_exact_mut(stripe_bytes).take(live).enumerate() {
                        write_product_row::<BYTES>(
                            prev,
                            domain.kappa,
                            start + first + row,
                            plan,
                            domain.field,
                            &multiply,
                            &mut out[..row_bytes],
                            use_simd,
                        );
                    }
                    for (stripe, sums) in inner.chunks_mut(64).enumerate() {
                        let columns = stripe * 8;
                        let lanes = std::array::from_fn(|i| {
                            let offset = i * stripe_bytes + columns;
                            u64::from_le_bytes(rows[offset..offset + 8].try_into().unwrap())
                        });
                        let masks = transpose_sample_stripe(&lanes);
                        for (sum, mask) in sums.iter_mut().zip(masks) {
                            *sum += table[(mask & live_mask) as usize];
                        }
                    }
                }
                for (sum, &value) in sums.iter_mut().zip(&inner) {
                    *sum += value * hi;
                }
                (rows, inner, sums)
            },
        )
        .map(|(_, _, sums)| sums)
        .reduce(zeros, |mut a, b| {
            for (x, y) in a.iter_mut().zip(b) {
                *x += y;
            }
            a
        });
    let basis: Vec<_> = powers[..retained]
        .iter()
        .flat_map(|&power| {
            domain
                .field
                .base
                .basis()
                .iter()
                .map(move |&bit| bit * power)
        })
        .collect();
    bit_sums
        .chunks_exact(basis.len())
        .map(|sample| {
            let sum = sample
                .iter()
                .zip(&basis)
                .fold(F256Unreduced::ZERO, |sum, (&v, &basis)| {
                    sum ^ v.mul_unreduced(basis)
                });
            powers[degree] + sum.reduce()
        })
        .collect()
}

pub(super) fn compact_samples_enabled(prev: &Polys) -> bool {
    matches!(prev.bits, 8 | 16)
        && prev.count * prev.degree >= 4096
        && (cfg!(all(target_arch = "x86_64", target_feature = "avx2"))
            || cfg!(target_arch = "aarch64"))
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
pub(super) mod k16_tower;

pub(super) fn columns_and_samples(
    prev: &Polys,
    parent: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> (Vec<F128>, Vec<F128>) {
    columns_and_samples_impl::<false>(prev, parent, domain, point, powers).0
}

/// The extension tree already evaluated the top parents at the fingerprint.
/// Row aggregation commutes with this evaluation, and the supplementary
/// samples only require the children.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) fn projected_columns_and_samples(
    children: [&Polys; 2],
    evaluated: [&[F128]; 2],
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    (q, claims): (&[F128], [[F128; 2]; 2]),
    tables: Option<&[[F128; 256]]>,
) -> [(Vec<F128>, Vec<F128>); 2] {
    const COLUMNS: usize = 8;
    debug_assert_eq!(domain.kappa, COLUMNS);
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    let weights: [F128; 4] = flock_core::zerocheck::univariate_skip::build_eq(q)
        .try_into()
        .unwrap();
    let recover = (!weights[3].is_zero()).then(|| weights[3].inv());
    std::array::from_fn(|side| {
        let prev = children[side];
        debug_assert_eq!((prev.bits, prev.degree), (16, 4));
        debug_assert_eq!(evaluated[side].len(), COLUMNS << point.len());
        let table = evaluated[side];
        let columns = if let Some(inverse) = recover {
            let visible = projected_k16_dot::<6>(table, &eq);
            let tail: [F128; 2] = std::array::from_fn(|parity| {
                let known = weights[..3]
                    .iter()
                    .enumerate()
                    .fold(claims[side][parity], |sum, (i, &w)| {
                        sum + w * visible[2 * i + parity]
                    });
                known * inverse
            });
            visible.into_iter().chain(tail).collect()
        } else {
            projected_k16_dot::<COLUMNS>(table, &eq).to_vec()
        };
        (
            columns,
            k16_tower::fingerprint_with_eq(prev, domain, &eq, powers, tables),
        )
    })
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
fn projected_k16_dot<const COUNT: usize>(table: &[F128], eq: &SplitEqGhash) -> [F128; COUNT] {
    table
        .par_chunks_exact(8 * eq.lo.len())
        .zip_eq(&eq.hi)
        .filter(|(_, high)| !high.is_zero())
        .map(|(block, &high)| {
            super::aggregate_kernel::projected_dot_window::<8, COUNT>(block, &eq.lo, 0)
                .map(|value| value * high)
        })
        .reduce(
            || [F128::ZERO; COUNT],
            |a, b| std::array::from_fn(|i| a[i] + b[i]),
        )
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_endian = "little"
))]
pub(super) fn k16_columns_and_quotient_with_claim(
    prev: &Polys,
    parent: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    rho: &[F128],
    inverse: F128,
    claim: F128,
) -> (Vec<F128>, Vec<F128>) {
    let recover = |columns: &[F128]| {
        columns[..7]
            .iter()
            .zip(rho)
            .fold(claim, |sum, (&column, &weight)| sum + column * weight)
            * inverse
    };
    if prev.degree == 1 {
        let (mut columns, mut top, mut samples) = if point.len() >= 14 {
            k16_tower::joint_leaf(prev, parent, domain, point, powers)
        } else {
            let mut top = [F256Unreduced::ZERO; 8];
            let columns = aggregate_small::k16_leaf_columns_short(
                parent, domain.base, point, powers, &mut top,
            );
            let samples = k16_tower::aggregate(prev, domain, point, powers).unwrap();
            (columns, top.map(F256Unreduced::reduce), samples)
        };

        // The omitted linear coefficient at the last node changes the
        // numerator by a multiple of that node's Lagrange polynomial. The
        // change cancels between the grid and the off-grid samples.
        domain.expand_extension_coset(&mut top);
        for (sample, high) in samples.iter_mut().zip(top) {
            *sample += powers[1] * high;
        }
        let quotient = domain.quotient(&columns, &samples);
        columns[7] = recover(&columns);
        (columns, quotient)
    } else {
        debug_assert_eq!(prev.degree, 2);
        let mut columns =
            aggregate_small::k16_quartic_columns_short(parent, domain.base, point, powers);
        columns.push(recover(&columns));
        let samples = k16_tower::fingerprint(prev, domain, point, powers);
        let quotient = domain.quotient(&columns, &samples);
        (columns, quotient)
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
pub(super) fn k16_evaluated_columns_and_quotient(
    prev: &Polys,
    evaluated: &[F128],
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
    rho: &[F128],
    inverse: F128,
    claim: F128,
    tables: &[[F128; 256]],
) -> (Vec<F128>, Vec<F128>) {
    let eq = SplitEqGhash::with_n_hi(point, point.len().saturating_sub(10));
    let mut columns = projected_k16_dot::<7>(evaluated, &eq).to_vec();
    let last = columns
        .iter()
        .zip(rho)
        .fold(claim, |sum, (&c, &w)| sum + c * w)
        * inverse;
    columns.push(last);
    let samples = k16_tower::fingerprint_with_eq(prev, domain, &eq, powers, Some(tables));
    let quotient = domain.quotient(&columns, &samples);
    (columns, quotient)
}

#[cfg(test)]
pub(super) fn profile_columns_and_samples(
    prev: &Polys,
    parent: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> ((Vec<F128>, Vec<F128>), f64) {
    columns_and_samples_impl::<true>(prev, parent, domain, point, powers)
}

fn columns_and_samples_impl<const PROFILE: bool>(
    prev: &Polys,
    parent: &Polys,
    domain: &Domain,
    point: &[F128],
    powers: &[F128],
) -> ((Vec<F128>, Vec<F128>), f64) {
    let start = PROFILE.then(std::time::Instant::now);
    let degree = 2 * prev.degree;
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "aes",
        target_endian = "little"
    ))]
    if prev.bits == 8 && matches!(prev.degree, 4 | 8) && point.len() >= 9 {
        let columns = aggregate_small::bit_planes(parent, domain.kappa, domain.base, point, powers);
        let columns_ms = start.map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0);
        return (
            (
                columns,
                k8_tower64::fingerprint(prev, domain, point, powers),
            ),
            columns_ms,
        );
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    if cfg!(target_endian = "little") && prev.bits == 16 && prev.degree >= 2 && point.len() >= 9 {
        let columns = aggregate_small::bit_planes(parent, domain.kappa, domain.base, point, powers);
        let columns_ms = start.map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0);
        return (
            (columns, k16_tower::fingerprint(prev, domain, point, powers)),
            columns_ms,
        );
    }
    let mut top = vec![F256Unreduced::ZERO; domain.kappa];
    let columns = aggregate_small::bit_planes_with_top(
        parent,
        domain.kappa,
        domain.base,
        point,
        powers,
        Some(&mut top),
    );
    // The coefficient of Z^(2d-1) in a monic product is the sum of the
    // children's two Z^(d-1) coefficients. It commutes with both column
    // interpolation and row aggregation. Derive it from the parent columns.
    let retained = degree - 1;
    let mut top: Vec<_> = top.into_iter().map(F256Unreduced::reduce).collect();
    domain.expand_extension_coset(&mut top);
    let columns_ms = start.map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0);
    let fallback = || match prev.bits {
        8 => {
            #[cfg(target_arch = "aarch64")]
            {
                aggregate_byte_neon(prev, domain, point, powers, retained)
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                aggregate_byte_tower(prev, domain, point, powers, retained)
            }
        }
        16 => {
            #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
            if let Some(samples) = k16_tower::aggregate(prev, domain, point, powers) {
                return samples;
            }
            aggregate_coset_tiles::<2>(prev, domain, point, powers, retained, |a, b| {
                domain.field.multiply16(a, b)
            })
        }
        _ => unreachable!("compact samples use K8 or K16 coefficients"),
    };
    #[cfg(target_arch = "x86_64")]
    let mut samples = if use_simd_products() {
        // SAFETY: use_simd_products checks GFNI and SSSE3.
        unsafe { tower_aggregation::samples(prev, domain, point, powers) }
    } else {
        fallback()
    };
    #[cfg(not(target_arch = "x86_64"))]
    let mut samples = fallback();
    for (sample, high) in samples.iter_mut().zip(top) {
        *sample += high * powers[retained];
    }
    ((columns, samples), columns_ms)
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
pub(super) fn transpose_sample_stripe(lanes: &[u64; 8]) -> [u8; 64] {
    let mut result = [0; 64];
    transpose_8_u64s_to_64_bytes(lanes, &mut result);
    result
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
#[inline]
pub(super) fn transpose_sample_stripe(lanes: &[u64; 8]) -> [u8; 64] {
    use std::arch::x86_64::*;

    // SAFETY: the target enables AVX2. All intrinsics operate on registers.
    unsafe {
        let [a, b, c, d, e, f, g, h] = lanes.map(|word| _mm_cvtsi64_si128(word as i64));
        let ab = _mm_unpacklo_epi8(a, b);
        let cd = _mm_unpacklo_epi8(c, d);
        let ef = _mm_unpacklo_epi8(e, f);
        let gh = _mm_unpacklo_epi8(g, h);
        let top0 = _mm_unpacklo_epi16(ab, cd);
        let top1 = _mm_unpackhi_epi16(ab, cd);
        let bottom0 = _mm_unpacklo_epi16(ef, gh);
        let bottom1 = _mm_unpackhi_epi16(ef, gh);
        // Each four-column bank holds one 8x8 bit transpose per u64 lane.
        let words = [
            _mm256_set_m128i(
                _mm_unpackhi_epi32(top0, bottom0),
                _mm_unpacklo_epi32(top0, bottom0),
            ),
            _mm256_set_m128i(
                _mm_unpackhi_epi32(top1, bottom1),
                _mm_unpacklo_epi32(top1, bottom1),
            ),
        ];
        let masks = words.map(|mut word| {
            let t = _mm256_and_si256(
                _mm256_xor_si256(word, _mm256_srli_epi64::<7>(word)),
                _mm256_set1_epi64x(0x00aa_00aa_00aa_00aa),
            );
            word = _mm256_xor_si256(word, _mm256_xor_si256(t, _mm256_slli_epi64::<7>(t)));
            let t = _mm256_and_si256(
                _mm256_xor_si256(word, _mm256_srli_epi64::<14>(word)),
                _mm256_set1_epi64x(0x0000_cccc_0000_cccc),
            );
            word = _mm256_xor_si256(word, _mm256_xor_si256(t, _mm256_slli_epi64::<14>(t)));
            let t = _mm256_and_si256(
                _mm256_xor_si256(word, _mm256_srli_epi64::<28>(word)),
                _mm256_set1_epi64x(0x0000_0000_f0f0_f0f0),
            );
            _mm256_xor_si256(word, _mm256_xor_si256(t, _mm256_slli_epi64::<28>(t)))
        });
        std::mem::transmute::<[__m256i; 2], [u8; 64]>(masks)
    }
}

/// Evaluating at the fingerprint commutes with interpolation in the column
/// variable. For high compact layers, form supplementary products only in
/// the short quotient vectors and consume them directly into row sums.
fn aggregate_at_fingerprint(prev: &Polys, domain: &Domain, point: &[F128], z: F128) -> Vec<F128> {
    match prev.bits {
        8 => aggregate_evaluations::<1>(prev, domain, point, z),
        16 => aggregate_evaluations::<2>(prev, domain, point, z),
        _ => unreachable!("deferred samples require byte-aligned small fields"),
    }
}

fn aggregate_evaluations<const BYTES: usize>(
    prev: &Polys,
    domain: &Domain,
    point: &[F128],
    z: F128,
) -> Vec<F128> {
    let kappa = domain.kappa;
    let plan = coset_plan::<BYTES>(domain);
    let weights = build_eq(point);
    assert_eq!(weights.len() * 2 * kappa, prev.count);
    let evaluator = PolynomialEvaluation::new(domain.base.base, prev.bits * prev.degree, z);
    let sums = weights
        .par_chunks(128)
        .enumerate()
        .map(|(chunk, weights)| {
            let mut sums = [F256Unreduced::ZERO; 16];
            for (i, &weight) in weights.iter().enumerate() {
                let row = 128 * chunk + i;
                let [a, b] = fingerprint_words::<BYTES>(prev, kappa, row, plan);
                for (sample, sum) in sums[..kappa - 1].iter_mut().enumerate() {
                    let at_z = |child: &[u128; 8]| {
                        let word = child[..prev.degree].iter().enumerate().fold(
                            0,
                            |packed, (i, coeff)| {
                                let value =
                                    (coeff >> (sample * 8 * BYTES)) & domain.field.base.mask();
                                packed | (value << (i * 8 * BYTES))
                            },
                        );
                        evaluator.evaluate(word)
                    };
                    *sum ^= (at_z(&a) * at_z(&b)).mul_unreduced(weight);
                }
            }
            sums
        })
        .reduce(
            || [F256Unreduced::ZERO; 16],
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(b) {
                    *x ^= y;
                }
                a
            },
        );
    sums.into_iter()
        .take(kappa - 1)
        .map(F256Unreduced::reduce)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn arm_low_degree_samples_match_direct_interpolation_and_online_weights() {
        for bits in [8, 16] {
            let domain = Domain::new(FastField::for_width(bits).unwrap());
            for rows in [1usize, 2, 8, 16, 512, 1024] {
                let point: Vec<_> = (0..rows.ilog2())
                    .map(|i| {
                        if i == 0 {
                            F128::ZERO
                        } else {
                            F128::new(19 * u64::from(i), 41)
                        }
                    })
                    .collect();
                let weights = build_eq(&point);
                let z = F128::new(0x137, 0x91);
                for degree in [1usize, 2] {
                    let count = 2 * rows * domain.kappa;
                    let prev = Polys::generate(count, degree, bits, |i, out| {
                        for (j, value) in out.iter_mut().enumerate() {
                            let seed = ((i * degree + j + 1) as u64).wrapping_mul(0xa234a6547353);
                            *value = u128::from(seed ^ (seed >> 19)) & domain.base.base.mask();
                        }
                    });
                    let mut powers = vec![F128::ONE];
                    for i in 0..2 * degree {
                        powers.push(powers[i] * z);
                    }
                    let mut expected = vec![powers[2 * degree]; domain.kappa - 1];
                    for (row, &weight) in weights.iter().enumerate() {
                        for (sum, lagrange) in expected.iter_mut().zip(&domain.off_weights) {
                            let mut product = vec![0; 2 * degree];
                            super::super::supplementary_product(
                                &prev,
                                &domain,
                                row,
                                lagrange,
                                &mut product,
                            );
                            let value = product.iter().zip(&powers).fold(
                                F128::ZERO,
                                |sum, (&coefficient, &power)| {
                                    sum + domain.field.embed(coefficient) * power
                                },
                            );
                            *sum += value * weight;
                        }
                    }
                    let actual = super::super::aggregate_samples::aggregate(
                        &prev,
                        &domain,
                        &point,
                        &powers,
                        &super::super::aggregate_samples::FingerprintTables::default(),
                    );
                    assert_eq!(
                        actual, expected,
                        "bits={bits}, rows={rows}, degree={degree}"
                    );
                }
            }
        }
    }

    #[test]
    fn byte_parent_layers_match_monic_products_with_padding() {
        for bits in [8, 16, 32, 64] {
            let domain = Domain::new(FastField::for_width(bits).unwrap());
            let kappa = domain.kappa;
            let count = 8 * kappa;
            for level in 0..kappa.ilog2() {
                let degree = 1 << level;
                for active in [0, 1, kappa + 1, count - 2 * kappa + 1, count - 3, count] {
                    let prev = Polys::generate_prefix(count, active, degree, bits, |i, out| {
                        for (j, coefficient) in out.iter_mut().enumerate() {
                            let seed =
                                ((i * degree + j + 1) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                            *coefficient =
                                u128::from(seed ^ (seed >> 19)) & domain.base.base.mask();
                        }
                    });
                    let parents = super::super::active_parent_nodes(active, kappa);
                    let actual = prepare_parents(&prev, &domain, parents, true);
                    let expected =
                        Polys::generate_prefix(count / 2, parents, 2 * degree, bits, |i, out| {
                            out.fill(0);
                            let a = 2 * (i / kappa) * kappa + i % kappa;
                            let b = a + kappa;
                            for j in 0..degree {
                                let x = prev.coefficient(a, j);
                                out[j + degree] ^= x ^ prev.coefficient(b, j);
                                for h in 0..degree {
                                    out[j + h] ^=
                                        domain.base.base.multiply(x, prev.coefficient(b, h));
                                }
                            }
                        });
                    assert_eq!(actual.bytes, expected.bytes);
                }
            }
        }
    }

    #[test]
    fn fingerprint_aggregation_matches_coefficient_samples() {
        for bits in [8, 16] {
            let domain = Domain::new(FastField::for_width(bits).unwrap());
            let rows = 16;
            let point = [
                F128::new(0x18, 5),
                F128::new(921, 4),
                F128::new(57, 45),
                F128::new(23, 183),
            ];
            let z = F128::new(0x137, 0x91);
            for degree in [4, domain.kappa / 2] {
                let count = 2 * rows * domain.kappa;
                let prev = Polys::generate(count, degree, bits, |i, coeff| {
                    for (j, out) in coeff.iter_mut().enumerate() {
                        let seed = ((i * degree + j) as u64).wrapping_mul(0xa234a6547353);
                        *out = u128::from(seed ^ (seed >> 19)) & domain.base.base.mask();
                    }
                });
                let mut powers = vec![F128::ONE];
                for i in 0..2 * degree {
                    powers.push(powers[i] * z);
                }
                let samples = prepare(&prev, &domain, count);
                assert_eq!(
                    aggregate_at_fingerprint(&prev, &domain, &point, z),
                    super::super::aggregate(
                        &samples,
                        domain.kappa - 1,
                        domain.field,
                        &point,
                        &powers
                    )
                );
            }
        }
    }

    #[test]
    fn streamed_samples_match_fingerprint_across_tiles() {
        for bits in [8, 16] {
            let domain = Domain::new(FastField::for_width(bits).unwrap());
            let rows = 1024;
            let count = 2 * rows * domain.kappa;
            let point: Vec<_> = (1..=rows.ilog2())
                .map(|i| F128::new(19 * u64::from(i), 41 * u64::from(i)))
                .collect();
            let z = F128::new(0x137, 0x91);
            for level in 0..domain.kappa.ilog2() {
                let degree = 1 << level;
                let prev =
                    Polys::generate_prefix(count, count - 11, degree, bits, |i, coefficients| {
                        for (j, out) in coefficients.iter_mut().enumerate() {
                            let seed = ((i * degree + j + 1) as u64).wrapping_mul(0xa234a6547353);
                            *out = u128::from(seed ^ (seed >> 19)) & domain.base.base.mask();
                        }
                    });
                let mut powers = vec![F128::ONE];
                for i in 0..2 * degree {
                    powers.push(powers[i] * z);
                }
                for point in [point.clone(), vec![F128::ONE; point.len()]] {
                    let expected = aggregate_at_fingerprint(&prev, &domain, &point, z);
                    assert_eq!(
                        aggregate_streamed(&prev, &domain, &point, &powers),
                        expected,
                    );
                    if bits == 8 {
                        assert_eq!(
                            aggregate_byte_tower(&prev, &domain, &point, &powers, 2 * degree),
                            expected
                        );
                    }
                    let parent = prepare_parents(&prev, &domain, count / 2, true);
                    let (columns, compact_samples) =
                        columns_and_samples(&prev, &parent, &domain, &point, &powers);
                    assert_eq!(compact_samples, expected);
                    assert_eq!(
                        columns,
                        super::super::aggregate(
                            &parent,
                            domain.kappa,
                            domain.base,
                            &point,
                            &powers
                        )
                    );
                }
            }
        }
    }

    #[test]
    fn coset_interpolation_matches_reference_samples_and_padding() {
        for bits in [8, 16] {
            let domain = Domain::new(FastField::for_width(bits).unwrap());
            for level in 0..domain.kappa.ilog2() {
                let degree = 1 << level;
                let count = 256 / degree;
                for active in [0, count / 2 + 1, count] {
                    let prev = Polys::generate_prefix(count, active, degree, bits, |i, out| {
                        for (j, value) in out.iter_mut().enumerate() {
                            let mixed = ((i * degree + j) as u32).wrapping_mul(0x9e37_79b9);
                            *value = (mixed ^ (mixed >> 16)) as u128 & domain.base.base.mask();
                        }
                    });
                    let samples = domain.kappa - 1;
                    let expected = Polys::generate_prefix(
                        count / (2 * domain.kappa) * samples,
                        active.div_ceil(2 * domain.kappa) * samples,
                        2 * degree,
                        bits,
                        |node, out| {
                            super::super::supplementary_product(
                                &prev,
                                &domain,
                                node / samples,
                                &domain.off_weights[node % samples],
                                out,
                            );
                        },
                    );
                    assert_eq!(prepare(&prev, &domain, active).bytes, expected.bytes);
                }
            }
        }
    }
}
