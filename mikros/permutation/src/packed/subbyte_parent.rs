//! Parent coefficients of monic polynomials over GF(2), GF(4), and GF(16).
use rayon::prelude::*;

use super::Polys;
use crate::field::{FastField, carryless};

#[cfg(target_arch = "aarch64")]
mod aarch64;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
mod k1;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
mod k4;

/// Prepare the compact K2 tree one cache-sized tile at a time.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
pub(super) fn prepare_k2_layers(leaves: &Polys) -> Option<[Polys; 6]> {
    if leaves.bits == 2
        && leaves.degree == 1
        && leaves.bytes.len() >= 4096
        && leaves.bytes.len().is_multiple_of(1024)
    {
        return Some(k4::prepare_layers_k2(leaves));
    }
    None
}

/// Prepare the compact K4 tree one cache-sized tile at a time.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
pub(super) fn prepare_k4_layers(leaves: &Polys) -> Option<[Polys; 5]> {
    if leaves.bits == 4
        && leaves.degree == 1
        && leaves.bytes.len() >= 4096
        && leaves.bytes.len().is_multiple_of(512)
    {
        return Some(k4::prepare_layers(leaves));
    }
    None
}

pub(super) fn prepare(prev: &Polys, kappa: usize, active: usize, field: &FastField) -> Polys {
    debug_assert_eq!(prev.bits, field.base.bits);
    debug_assert!(kappa.is_power_of_two() && prev.count.is_multiple_of(2 * kappa));
    assert!(active <= prev.count / 2);
    match prev.bits {
        1 => prepare_field::<1>(prev, kappa, active, field),
        2 => prepare_field::<2>(prev, kappa, active, field),
        4 => prepare_field::<4>(prev, kappa, active, field),
        _ => unreachable!("unexpected subbyte coefficient width"),
    }
}

fn prepare_field<const B: usize>(
    prev: &Polys,
    kappa: usize,
    active: usize,
    field: &FastField,
) -> Polys {
    // Images of X^B through X^(2B-2) in the actual source field.
    let mut reductions = [0u64; 3];
    let mut image = 1u128 << (B - 1);
    for reduction in &mut reductions[..B - 1] {
        image = field.multiply_by_x(image);
        *reduction = image as u64;
    }
    match prev.degree * B {
        1 => prepare_width::<1, B>(prev, kappa, active, reductions),
        2 => prepare_width::<2, B>(prev, kappa, active, reductions),
        4 => prepare_width::<4, B>(prev, kappa, active, reductions),
        8 => prepare_width::<8, B>(prev, kappa, active, reductions),
        16 => prepare_width::<16, B>(prev, kappa, active, reductions),
        32 => prepare_width::<32, B>(prev, kappa, active, reductions),
        64 => prepare_width::<64, B>(prev, kappa, active, reductions),
        _ => unreachable!("unexpected subbyte polynomial width"),
    }
}

fn prepare_width<const W: usize, const B: usize>(
    prev: &Polys,
    kappa: usize,
    active: usize,
    reductions: [u64; 3],
) -> Polys {
    let count = prev.count / 2;
    let output_width = 2 * W;
    let stride = output_width.div_ceil(8);
    let mut bytes = vec![0u8; (count * output_width).div_ceil(8)];
    let product = |node| parent::<W, B>(&prev.bytes, kappa, node, &reductions);
    let small_words = if B == 1 { W <= 4 } else { W <= 2 * B };
    let native = cfg!(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi",
        target_feature = "gfni",
        target_feature = "vpclmulqdq"
    )) && (matches!(B, 1 | 4) || (B == 2 && W >= 8));
    let arm_k4 = cfg!(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))
        && B == 4;
    let arm_k2 = cfg!(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))
        && B == 2
        && W >= 8
        && reductions[0] == 3;
    if (small_words || native || arm_k4 || arm_k2) && kappa * B == 128 && active >= kappa {
        let child_row_bytes = kappa * W / 8;
        let parent_row_bytes = 2 * child_row_bytes;
        let full_rows = active / kappa;
        let (full, tail) = bytes.split_at_mut(full_rows * parent_row_bytes);
        if native {
            #[cfg(all(
                target_arch = "x86_64",
                target_feature = "avx512f",
                target_feature = "avx512bw",
                target_feature = "avx512vbmi",
                target_feature = "gfni",
                target_feature = "vpclmulqdq"
            ))]
            {
                const TILE_BYTES: usize = 16 * 1024;
                full.par_chunks_mut(TILE_BYTES)
                    .zip(prev.bytes[..full_rows * parent_row_bytes].par_chunks(TILE_BYTES))
                    .for_each(|(out, input)| match B {
                        1 => k1::fill::<W>(input, out),
                        2 => k4::fill_k2::<W>(input, out),
                        _ => k4::fill::<W>(input, out),
                    });
            }
        } else {
            full.par_chunks_exact_mut(parent_row_bytes)
                .enumerate()
                .with_min_len(64)
                .for_each(|(row, out)| {
                    let first = row * parent_row_bytes;
                    let (a, b) =
                        prev.bytes[first..first + parent_row_bytes].split_at(child_row_bytes);
                    packed_parent_row::<W, B>(a, b, out, &reductions);
                });
        }
        let remaining = active % kappa;
        if W < 4 {
            let nodes_per_byte = 8 / output_width;
            for (byte, dst) in tail[..remaining.div_ceil(nodes_per_byte)]
                .iter_mut()
                .enumerate()
            {
                let start = byte * nodes_per_byte;
                for lane in 0..nodes_per_byte.min(remaining - start) {
                    *dst |=
                        (product(full_rows * kappa + start + lane) as u8) << (lane * output_width);
                }
            }
        } else {
            for (node, dst) in tail[..remaining * stride]
                .chunks_exact_mut(stride)
                .enumerate()
            {
                dst.copy_from_slice(&product(full_rows * kappa + node).to_le_bytes()[..stride]);
            }
        }
    } else if W < 4 {
        let nodes_per_byte = 8 / output_width;
        bytes[..active.div_ceil(nodes_per_byte)]
            .par_iter_mut()
            .enumerate()
            .with_min_len(1024)
            .for_each(|(block, dst)| {
                let first = block * nodes_per_byte;
                for lane in 0..nodes_per_byte.min(active - first) {
                    *dst |= (product(first + lane) as u8) << (lane * output_width);
                }
            });
    } else {
        bytes[..active * stride]
            .par_chunks_exact_mut(stride)
            .enumerate()
            .with_min_len(256)
            .for_each(|(node, dst)| {
                dst.copy_from_slice(&product(node).to_le_bytes()[..stride]);
            });
    }
    Polys {
        count,
        degree: 2 * prev.degree,
        bits: B,
        stride,
        bytes,
    }
}

/// Multiply short monic polynomials a word at a time in the little-endian node layout.
#[inline]
fn packed_parent_row<const W: usize, const B: usize>(
    a: &[u8],
    b: &[u8],
    out: &mut [u8],
    reductions: &[u64; 3],
) {
    #[cfg(target_arch = "aarch64")]
    if B == 4 && W <= 8 {
        return aarch64::packed_k4_parent_row::<W>(a, b, out, reductions);
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
    if B == 4 {
        return aarch64::packed_k4_long_parent_row::<W>(a, b, out, reductions);
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_endian = "little"))]
    if B == 2 && W >= 8 {
        debug_assert_eq!(reductions[0], 3);
        return aarch64::packed_k2_parent_row::<W>(a, b, out);
    }
    for ((a, b), out) in a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .zip(out.as_chunks_mut::<8>().0)
    {
        let a = u32::from_le_bytes(*a);
        let b = u32::from_le_bytes(*b);
        let parent = if B != 1 && W == B {
            linear_parent_word::<B>(a, b, reductions)
        } else if B != 1 {
            quadratic_parent_word::<B>(a, b, reductions)
        } else if W == 1 {
            // (Z+a)(Z+b) = Z² + (a+b)Z + ab.
            spread_bits(a & b) | (spread_bits(a ^ b) << 1)
        } else if W == 2 {
            // The four bit planes are the complete quadratic-by-quadratic
            // convolution plus the contributions of the implicit leading ones.
            const EVEN: u32 = 0x5555_5555;
            let a0 = a & EVEN;
            let b0 = b & EVEN;
            let a1 = (a >> 1) & EVEN;
            let b1 = (b >> 1) & EVEN;
            let c0 = a0 & b0;
            let c1 = (a0 & b1) ^ (a1 & b0);
            let c2 = (a1 & b1) ^ a0 ^ b0;
            let c3 = a1 ^ b1;
            spread::<2>(c0 | (c1 << 1)) | (spread::<2>(c2 | (c3 << 1)) << 2)
        } else {
            // Each byte lane holds one monic quartic product, so shifts by
            // less than four act on all lanes without crossing node boundaries.
            let (a, b) = (spread::<4>(a), spread::<4>(b));
            let constants = byte_lane_product(a, b);
            constants ^ ((a ^ b) << 4)
        };
        *out = parent.to_le_bytes();
    }
}

/// Coefficientwise multiply without inter-node carries before writing the
/// constant term beside a+b in each monic quadratic.
#[inline]
fn linear_parent_word<const B: usize>(a: u32, b: u32, reductions: &[u64; 3]) -> u64 {
    if B == 2 {
        const EVEN: u32 = 0x5555_5555;
        let a0 = a & EVEN;
        let b0 = b & EVEN;
        let a1 = (a >> 1) & EVEN;
        let b1 = (b >> 1) & EVEN;
        let high = (a1 & b1) * reductions[0] as u32;
        let product = (a0 & b0) ^ (((a0 & b1) ^ (a1 & b0)) << 1) ^ high;
        return spread::<2>(product) | (spread::<2>(a ^ b) << 2);
    }
    let (a, b) = (spread::<4>(a), spread::<4>(b));
    multiply_lanes::<4>(a, b, reductions) | ((a ^ b) << 4)
}

/// Keep the two coefficients of each monic quadratic in separate lanes.
/// Karatsuba needs three small-field products per node at this level.
#[inline]
fn quadratic_parent_word<const B: usize>(a: u32, b: u32, reductions: &[u64; 3]) -> u64 {
    let (a, b) = (spread::<B>(a), spread::<B>(b));
    let mask = if B == 2 {
        0x0303_0303_0303_0303
    } else {
        0x000f_000f_000f_000f
    };
    let (a0, b0) = (a & mask, b & mask);
    let (a1, b1) = ((a >> (2 * B)) & mask, (b >> (2 * B)) & mask);
    let c0 = multiply_lanes::<B>(a0, b0, reductions);
    let high = multiply_lanes::<B>(a1, b1, reductions);
    let c1 = multiply_lanes::<B>(a0 ^ a1, b0 ^ b1, reductions) ^ c0 ^ high;
    let c2 = high ^ a0 ^ b0;
    let c3 = a1 ^ b1;
    c0 | (c1 << B) | (c2 << (2 * B)) | (c3 << (3 * B))
}

#[inline]
fn multiply_lanes<const B: usize>(a: u64, b: u64, reductions: &[u64; 3]) -> u64 {
    if B == 2 {
        const LOW: u64 = 0x1111_1111_1111_1111;
        let (a0, b0) = (a & LOW, b & LOW);
        let (a1, b1) = ((a >> 1) & LOW, (b >> 1) & LOW);
        return (a0 & b0) ^ (((a0 & b1) ^ (a1 & b0)) << 1) ^ ((a1 & b1) * reductions[0]);
    }
    reduce_spread::<B>(byte_lane_product(a, b), reductions) & NIBBLES
}

#[inline]
fn byte_lane_product(a: u64, b: u64) -> u64 {
    let mut product = 0;
    for bit in 0..4 {
        let select = ((b >> bit) & 0x0101_0101_0101_0101) * 0xff;
        product ^= (a << bit) & select;
    }
    product
}

#[inline]
fn spread_bits(input: u32) -> u64 {
    #[cfg(all(target_arch = "x86_64", target_feature = "bmi2"))]
    {
        // SAFETY: the compile-time target enables BMI2.
        unsafe { std::arch::x86_64::_pdep_u64(u64::from(input), 0x5555_5555_5555_5555) }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "bmi2")))]
    {
        let input = u64::from(input);
        let input = (input | input << 16) & HALFWORDS;
        let input = (input | input << 8) & BYTES;
        let input = (input | input << 4) & NIBBLES;
        let input = (input | input << 2) & PAIRS;
        (input | input << 1) & 0x5555_5555_5555_5555
    }
}

#[inline]
fn parent<const W: usize, const B: usize>(
    bytes: &[u8],
    kappa: usize,
    node: usize,
    reductions: &[u64; 3],
) -> u128 {
    // Adjacent source rows have equal column layout. Skip one extra row per
    // complete parent row to locate its upper child.
    let upper = node + (node & !(kappa - 1));
    let a = child::<W>(bytes, upper);
    let b = child::<W>(bytes, upper + kappa);
    let coefficients = if B == 1 {
        carryless(a, b)
    } else {
        polynomial_product::<W, B>(a, b, reductions)
    };
    // Drop the implicit leading monic term and add the two cross terms.
    coefficients ^ (u128::from(a ^ b) << W)
}

#[inline]
fn child<const W: usize>(bytes: &[u8], node: usize) -> u64 {
    let bit = node * W;
    if W < 8 {
        let mask = (1u8 << W) - 1;
        return u64::from((bytes[bit / 8] >> (bit % 8)) & mask);
    }
    let start = bit / 8;
    let mut raw = [0; 8];
    raw[..W / 8].copy_from_slice(&bytes[start..start + W / 8]);
    u64::from_le_bytes(raw)
}

#[inline]
fn polynomial_product<const W: usize, const B: usize>(
    a: u64,
    b: u64,
    reductions: &[u64; 3],
) -> u128 {
    // A product of two B-bit coefficients fits in the expanded 2B-bit lane.
    // Consequently a carryless product computes all polynomial coefficients
    // simultaneously without overlap between lanes.
    let al = spread::<B>(a as u32);
    let bl = spread::<B>(b as u32);
    let low = carryless(al, bl);
    let reduce = |product: u128| {
        u64::from(reduce_lanes::<B>(product as u64, reductions))
            | (u64::from(reduce_lanes::<B>((product >> 64) as u64, reductions)) << 32)
    };
    if W <= 16 {
        return u128::from(reduce_lanes::<B>(low as u64, reductions));
    }
    if W <= 32 {
        return u128::from(reduce(low));
    }
    let ah = spread::<B>((a >> 32) as u32);
    let bh = spread::<B>((b >> 32) as u32);
    let high = carryless(ah, bh);
    let middle = carryless(al ^ ah, bl ^ bh) ^ low ^ high;
    u128::from(reduce(low ^ (middle << 64))) | (u128::from(reduce(high ^ (middle >> 64))) << 64)
}

#[inline]
fn reduce_lanes<const B: usize>(raw: u64, reductions: &[u64; 3]) -> u32 {
    compact::<B>(reduce_spread::<B>(raw, reductions))
}

#[inline]
fn reduce_spread<const B: usize>(raw: u64, reductions: &[u64; 3]) -> u64 {
    let plane = if B == 2 {
        0x1111_1111_1111_1111
    } else {
        0x0101_0101_0101_0101
    };
    let mut reduced = raw;
    for (i, &image) in reductions[..B - 1].iter().enumerate() {
        // The selected bits are separated by whole lanes, so multiplying
        // by one image replicates it without carries across lanes.
        reduced ^= ((raw >> (B + i)) & plane) * image;
    }
    reduced
}

const PAIRS: u64 = 0x3333_3333_3333_3333;
const NIBBLES: u64 = 0x0f0f_0f0f_0f0f_0f0f;
#[cfg(not(all(target_arch = "x86_64", target_feature = "bmi2")))]
const BYTES: u64 = 0x00ff_00ff_00ff_00ff;
#[cfg(not(all(target_arch = "x86_64", target_feature = "bmi2")))]
const HALFWORDS: u64 = 0x0000_ffff_0000_ffff;

#[cfg(all(target_arch = "x86_64", target_feature = "bmi2"))]
#[inline]
fn spread<const B: usize>(value: u32) -> u64 {
    // SAFETY: the compile-time target enables BMI2.
    unsafe { std::arch::x86_64::_pdep_u64(u64::from(value), if B == 2 { PAIRS } else { NIBBLES }) }
}

#[cfg(all(target_arch = "x86_64", target_feature = "bmi2"))]
#[inline]
fn compact<const B: usize>(value: u64) -> u32 {
    // SAFETY: the compile-time target enables BMI2.
    unsafe { std::arch::x86_64::_pext_u64(value, if B == 2 { PAIRS } else { NIBBLES }) as u32 }
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "bmi2")))]
#[inline]
fn spread<const B: usize>(value: u32) -> u64 {
    let value = u64::from(value);
    let value = (value | (value << 16)) & HALFWORDS;
    let value = (value | (value << 8)) & BYTES;
    let value = (value | (value << 4)) & NIBBLES;
    if B == 2 {
        (value | (value << 2)) & PAIRS
    } else {
        value
    }
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "bmi2")))]
#[inline]
fn compact<const B: usize>(value: u64) -> u32 {
    let value = if B == 2 {
        let value = value & PAIRS;
        value | (value >> 2)
    } else {
        value
    } & NIBBLES;
    let value = (value | (value >> 4)) & BYTES;
    let value = (value | (value >> 8)) & HALFWORDS;
    (value | (value >> 16)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::active_parent_nodes;
    use flock_field::test_rng::Rng;

    fn compare_linear_parent_words<const B: usize>() {
        let field = FastField::for_width(B).unwrap();
        let mut reductions = [0; 3];
        let mut image = 1 << (B - 1);
        for reduction in &mut reductions[..B - 1] {
            image = field.multiply_by_x(image);
            *reduction = image as u64;
        }
        let digits = 32 / B;
        let size = 1u32 << B;
        let pairs: Vec<_> = (0..size)
            .flat_map(|a| (0..size).map(move |b| (a, b)))
            .collect();
        for pairs in pairs.chunks_exact(digits) {
            let (a, b, reference) = pairs.iter().enumerate().fold(
                (0, 0, 0),
                |(left, right, product), (lane, &(a, b))| {
                    let constant = field.base.multiply(a.into(), b.into()) as u64;
                    let monic = constant | (u64::from(a ^ b) << B);
                    (
                        left | (a << (lane * B)),
                        right | (b << (lane * B)),
                        product | (monic << (lane * 2 * B)),
                    )
                },
            );
            assert_eq!(linear_parent_word::<B>(a, b, &reductions), reference);
        }
    }

    #[test]
    fn first_layer_parent_word_matches_every_small_field_product() {
        compare_linear_parent_words::<2>();
        compare_linear_parent_words::<4>();
    }

    #[test]
    fn monic_parent_coefficients_match_schoolbook_with_padding() {
        let mut rng = Rng::new(97);
        for bits in [1, 2, 4] {
            let field = FastField::for_width(bits).unwrap();
            let kappa = 128 / bits;
            let count = 4 * kappa;
            for log_degree in 0..kappa.ilog2() {
                let degree = 1 << log_degree;
                let input: Vec<_> = (0..count)
                    .map(|_| u128::from(rng.next_u32()) | (u128::from(rng.next_u32()) << 32))
                    .collect();
                let mask = (1 << bits) - 1;
                for active in [
                    0,
                    1,
                    3,
                    kappa - 1,
                    kappa + 1,
                    2 * kappa + 1,
                    2 * kappa + 3,
                    3 * kappa - 1,
                    count - 2,
                    count,
                ] {
                    let children =
                        Polys::generate_prefix(count, active, degree, bits, |node, coeffs| {
                            for (i, dst) in coeffs.iter_mut().enumerate() {
                                *dst = (input[node] >> (i * bits)) & mask;
                            }
                        });
                    let active_parents = active_parent_nodes(active, kappa);
                    let got = prepare(&children, kappa, active_parents, field);
                    let expected = Polys::generate(count / 2, 2 * degree, bits, |node, out| {
                        let row = node / kappa;
                        let col = node % kappa;
                        let upper = 2 * row * kappa + col;
                        let lower = upper + kappa;
                        let coefficient = |row: usize, i| {
                            if row < active {
                                (input[row] >> (i * bits)) & mask
                            } else {
                                0
                            }
                        };
                        out.fill(0);
                        for i in 0..degree {
                            let a = coefficient(upper, i);
                            out[degree + i] ^= a ^ coefficient(lower, i);
                            for j in 0..degree {
                                out[i + j] ^= field.base.multiply(a, coefficient(lower, j));
                            }
                        }
                    });
                    assert_eq!(
                        (got.count, got.degree, got.stride, got.bits),
                        (
                            expected.count,
                            expected.degree,
                            expected.stride,
                            expected.bits
                        )
                    );
                    assert_eq!(
                        got.bytes, expected.bytes,
                        "bits={bits}, degree={degree}, active={active}"
                    );
                }
            }
        }
    }
}
