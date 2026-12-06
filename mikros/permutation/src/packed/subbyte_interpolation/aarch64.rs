//! Byte-table adjacent-coset interpolation in the existing node order.
//!
//! Translating a source column by d translates its evaluation coordinates by
//! d through XOR. One 256-entry table therefore serves every packed byte;
//! NEON permutes its 16-byte banks. Single-worker K1 and K2 sum byte
//! pairs with the same lane shift, then apply the remaining XOR shift
//! once. K4 uses four representative translations.

use std::{arch::aarch64::*, sync::OnceLock};

const K4_BANK_BYTES: usize = 256 * 32;
const K2_BANK_BYTES: usize = 256 * 64;

pub(super) struct Plan {
    kappa: usize,
    rows: Box<[u8]>,
    grouped: bool,
}

impl Plan {
    fn new(bits: usize, maps: &[u8], grouped: bool) -> Self {
        assert!(matches!(bits, 1 | 2 | 4));
        let kappa = 128 / bits;
        assert_eq!(maps.len(), 32 * 16 * kappa);
        let mut rows = vec![0u8; 256 * kappa];
        for (byte, row) in rows.chunks_exact_mut(kappa).enumerate() {
            let low = (byte & 15) * kappa;
            let high = (16 + (byte >> 4)) * kappa;
            for (i, out) in row.iter_mut().enumerate() {
                *out = maps[low + i] ^ maps[high + i];
            }
        }
        if kappa == 32 {
            let mut translated = vec![0; 4 * K4_BANK_BYTES];
            for (bank, table) in translated.chunks_exact_mut(K4_BANK_BYTES).enumerate() {
                let offset = 4 * bank;
                for (row, destination) in rows.chunks_exact(32).zip(table.chunks_exact_mut(32)) {
                    for (sample, value) in destination.iter_mut().enumerate() {
                        *value = row[sample ^ offset];
                    }
                }
            }
            rows = translated;
        } else if kappa == 64 && grouped {
            let mut translated = vec![0; 2 * K2_BANK_BYTES];
            for (bank, table) in translated.chunks_exact_mut(K2_BANK_BYTES).enumerate() {
                let offset = 4 * bank;
                for (row, destination) in rows.chunks_exact(64).zip(table.chunks_exact_mut(64)) {
                    for (sample, value) in destination.iter_mut().enumerate() {
                        *value = row[sample ^ offset];
                    }
                }
            }
            rows = translated;
        }
        Self {
            kappa,
            rows: rows.into_boxed_slice(),
            grouped,
        }
    }

    pub(super) fn expand(&self, planes: &[u8], out: &mut [u8]) {
        assert!(planes.len().is_multiple_of(16));
        assert_eq!(out.len(), planes.len() / 16 * self.kappa);
        if self.kappa == 32 {
            return self.k4_pretranslated(planes, out);
        }
        // SAFETY: AArch64 provides NEON. Each table row and output plane has
        // exactly LANES full vectors; the XOR bank index stays below LANES.
        unsafe {
            match self.kappa {
                128 => self.expand_vectors::<8, 8>(planes, out),
                64 => self.expand_vectors::<4, 4>(planes, out),
                _ => unreachable!(),
            }
        }
    }

    fn k4_pretranslated(&self, planes: &[u8], out: &mut [u8]) {
        // SAFETY: expand checked the exact plane and output shapes.
        // The K4 plan holds four complete representative banks.
        unsafe {
            for (input, output) in planes
                .as_chunks::<16>()
                .0
                .iter()
                .zip(out.as_chunks_mut::<32>().0)
            {
                let [a, b] = self.k4_plane(input);
                vst1q_u8(output.as_mut_ptr(), a);
                vst1q_u8(output.as_mut_ptr().add(16), b);
            }
        }
    }

    /// Load a single K4 plane from the pretranslated public maps.
    #[inline(always)]
    unsafe fn k4_plane(&self, input: &[u8; 16]) -> [uint8x16_t; 2] {
        // SAFETY: each byte selects both complete 16-byte vectors from one
        // representative bank. The upper eight columns swap these halves.
        unsafe {
            let mut sums = [[vdupq_n_u8(0); 2]; 2];
            let [lo, hi] = input.as_chunks::<8>().0 else {
                unreachable!();
            };
            let (lo, hi) = (u64::from_le_bytes(*lo), u64::from_le_bytes(*hi));
            macro_rules! pair {
                ($j:literal) => {{
                    let bank = $j / 2;
                    let table = self.rows.as_ptr().add(bank * K4_BANK_BYTES);
                    let i = usize::from((lo >> (8 * $j)) as u8);
                    let j = usize::from((hi >> (8 * $j)) as u8);
                    let low = vld1q_u8_x2(table.add(i * 32));
                    let high = vld1q_u8_x2(table.add(j * 32));
                    let [a, b] = &mut sums[$j % 2];
                    *a = xor3(*a, low.0, high.1);
                    *b = xor3(*b, low.1, high.0);
                }};
            }
            pair!(0);
            pair!(1);
            pair!(2);
            pair!(3);
            pair!(4);
            pair!(5);
            pair!(6);
            pair!(7);
            // Odd positions share the even position's bank. Their remaining
            // translation XORs the sample index with two, swapping adjacent
            // 16-bit lanes in every 32-bit group.
            std::array::from_fn(|half| {
                veorq_u8(
                    sums[0][half],
                    vreinterpretq_u8_u16(vrev32q_u16(vreinterpretq_u16_u8(sums[1][half]))),
                )
            })
        }
    }

    unsafe fn expand_vectors<const LANES: usize, const DIGITS: usize>(
        &self,
        planes: &[u8],
        out: &mut [u8],
    ) {
        // SAFETY: expand checks the exact input, output and table dimensions.
        unsafe {
            for (input, output) in planes
                .as_chunks::<16>()
                .0
                .iter()
                .zip(out.chunks_exact_mut(16 * LANES))
            {
                let sums = self.vector_plane::<LANES, DIGITS>(input);
                for (lane, sum) in sums.into_iter().enumerate() {
                    vst1q_u8(output.as_mut_ptr().add(lane * 16), sum);
                }
            }
        }
    }

    /// Keep separate sums for bytes with and without an intra-vector
    /// shift. After all sixteen inputs, XOR-with-eight on the odd sum
    /// supplies the shift for every odd-positioned byte at once.
    #[inline(always)]
    unsafe fn k1_plane(&self, input: &[u8; 16]) -> [uint8x16_t; 8] {
        // SAFETY: the binary plan has one complete 128-byte row per input
        // value. XOR with the column group keeps the lane index below eight.
        unsafe {
            let zero = vdupq_n_u8(0);
            let mut even = [zero; 8];
            let mut odd = [zero; 8];
            macro_rules! pair {
                ($sums:ident, $i:literal, $j:literal) => {{
                    let a = self.rows.as_ptr().add(usize::from(input[$i]) * 128);
                    let b = self.rows.as_ptr().add(usize::from(input[$j]) * 128);
                    for (lane, sum) in $sums.iter_mut().enumerate() {
                        *sum = xor3(
                            *sum,
                            vld1q_u8(a.add(16 * (lane ^ ($i / 2)))),
                            vld1q_u8(b.add(16 * (lane ^ ($j / 2)))),
                        );
                    }
                }};
            }
            pair!(even, 0, 2);
            pair!(even, 4, 6);
            pair!(even, 8, 10);
            pair!(even, 12, 14);
            pair!(odd, 1, 3);
            pair!(odd, 5, 7);
            pair!(odd, 9, 11);
            pair!(odd, 13, 15);
            std::array::from_fn(|lane| {
                veorq_u8(even[lane], vextq_u8::<8>(odd[lane], odd[lane]))
            })
        }
    }

    /// Amortize the within-vector translation across all inputs in each
    /// group. Column groups with offset 8 or 12 share the same two banks;
    /// the missing XOR-with-eight permutation applies to their combined sum.
    #[inline(always)]
    unsafe fn k2_plane(&self, input: &[u8; 16]) -> [uint8x16_t; 4] {
        // SAFETY: the caller checked the cached plan has the appropriate
        // whole banks. Each input byte and lane indexes one full vector.
        unsafe {
            let mut sums = [[vdupq_n_u8(0); 4]; 2];
            macro_rules! pair {
                ($i:literal, $j:literal) => {{
                    let a = self
                        .rows
                        .as_ptr()
                        .add(($i % 2) * K2_BANK_BYTES + 64 * usize::from(input[$i]));
                    let b = self
                        .rows
                        .as_ptr()
                        .add(($j % 2) * K2_BANK_BYTES + 64 * usize::from(input[$j]));
                    let group = ($i & 2) / 2;
                    for (lane, sum) in sums[group].iter_mut().enumerate() {
                        *sum = xor3(*sum,
                            vld1q_u8(a.add(16 * (lane ^ ($i / 4)))),
                            vld1q_u8(b.add(16 * (lane ^ ($j / 4)))));
                    }
                }};
            }
            pair!(0, 4);
            pair!(1, 5);
            pair!(2, 6);
            pair!(3, 7);
            pair!(8, 12);
            pair!(9, 13);
            pair!(10, 14);
            pair!(11, 15);
            std::array::from_fn(|lane| {
                let other = sums[1][lane];
                veorq_u8(sums[0][lane], vextq_u8::<8>(other, other))
            })
        }
    }

    #[inline(always)]
    unsafe fn vector_plane<const LANES: usize, const DIGITS: usize>(
        &self,
        input: &[u8; 16],
    ) -> [uint8x16_t; LANES] {
        // SAFETY: each sample bank stays within LANES vectors and each
        // byte indexes one complete public table entry.
        unsafe {
            if self.grouped {
                if LANES == 8 {
                    let lanes = self.k1_plane(input);
                    return std::array::from_fn(|i| lanes[i]);
                }
                if LANES == 4 {
                    let lanes = self.k2_plane(input);
                    return std::array::from_fn(|i| lanes[i]);
                }
            }
            let mut sums = [vdupq_n_u8(0); LANES];
            macro_rules! byte {
                ($i:literal) => {{
                    let value = input[$i] as usize;
                    if value != 0 {
                        let row = self.rows.as_ptr().add(value * LANES * 16);
                        let bank = $i * DIGITS / 16;
                        let offset = ($i * DIGITS) & 15;
                        for (lane, sum) in sums.iter_mut().enumerate() {
                            let image = vld1q_u8(row.add((lane ^ bank) * 16));
                            let image = if offset == 0 {
                                image
                            } else if offset == 8 {
                                vextq_u8::<8>(image, image)
                            } else {
                                let indices: [u8; 16] = std::array::from_fn(|j| (j ^ offset) as u8);
                                vqtbl1q_u8(image, vld1q_u8(indices.as_ptr()))
                            };
                            *sum = veorq_u8(*sum, image);
                        }
                    }
                }};
            }
            byte!(0);
            byte!(1);
            byte!(2);
            byte!(3);
            byte!(4);
            byte!(5);
            byte!(6);
            byte!(7);
            byte!(8);
            byte!(9);
            byte!(10);
            byte!(11);
            byte!(12);
            byte!(13);
            byte!(14);
            byte!(15);
            sums
        }
    }
}

#[inline(always)]
unsafe fn xor3(sum: uint8x16_t, left: uint8x16_t, right: uint8x16_t) -> uint8x16_t {
    // SAFETY: SHA3-enabled builds may use EOR3. The fallback uses NEON only.
    unsafe {
        #[cfg(target_feature = "sha3")]
        {
            veor3q_u8(sum, left, right)
        }
        #[cfg(not(target_feature = "sha3"))]
        {
            veorq_u8(veorq_u8(sum, left), right)
        }
    }
}

pub(super) fn plan(bits: usize, maps: &[u8]) -> &'static Plan {
    static PLANS: [OnceLock<Plan>; 3] = [const { OnceLock::new() }; 3];
    let index = bits.ilog2() as usize;
    #[cfg(target_feature = "sha3")]
    if bits < 4 && rayon::current_num_threads() == 1 {
        static SINGLE_WORKER: [OnceLock<Plan>; 2] = [const { OnceLock::new() }; 2];
        return SINGLE_WORKER[index].get_or_init(|| Plan::new(bits, maps, true));
    }
    PLANS[index].get_or_init(|| Plan::new(bits, maps, false))
}

#[cfg(all(target_feature = "aes", target_endian = "little"))]
#[inline(always)]
fn gf8_mul_vec16(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
    use crate::packed::small_samples::k8_convolution::reduce_tbl;

    // SAFETY: PMULL8 consumes each initialized byte pair independently.
    unsafe {
        let lo = vmull_p8(
            vreinterpret_p8_u8(vget_low_u8(a)),
            vreinterpret_p8_u8(vget_low_u8(b)),
        );
        let hi = vmull_high_p8(vreinterpretq_p8_u8(a), vreinterpretq_p8_u8(b));
        reduce_tbl(vreinterpretq_u8_p16(lo), vreinterpretq_u8_p16(hi))
    }
}

#[cfg(all(target_feature = "aes", not(target_endian = "little")))]
use flock_field::gf2_8::neon::gf8_mul_vec16;

#[cfg(target_feature = "aes")]
pub(super) fn k4_leaf_products(plan: &Plan, children: &[u8; 32], out: &mut [u8; 32]) {
    let [left, right] = children.as_chunks::<16>().0 else {
        unreachable!();
    };
    // SAFETY: the two children have complete K4 planes and each product
    // vector owns a distinct 16-byte half of the output.
    unsafe {
        let left = plan.k4_plane(left);
        let right = plan.k4_plane(right);
        for (i, (a, b)) in left.into_iter().zip(right).enumerate() {
            vst1q_u8(out.as_mut_ptr().add(16 * i), gf8_mul_vec16(a, b));
        }
    }
}

/// Interpolate and multiply the two leaves without materializing either
/// expanded child. Only the constant coefficient is needed here.
#[cfg(target_feature = "aes")]
pub(super) fn leaf_products<const LANES: usize, const DIGITS: usize>(
    plan: &Plan,
    children: &[u8; 32],
    out: &mut [u8],
) {
    let [left, right] = children.as_chunks::<16>().0 else {
        unreachable!();
    };
    assert_eq!(out.len(), 16 * LANES);
    // SAFETY: each child has a complete 16-byte interpolation input and the
    // output vectors write distinct 16-byte portions.
    unsafe {
        let left = plan.vector_plane::<LANES, DIGITS>(left);
        let right = plan.vector_plane::<LANES, DIGITS>(right);
        for (dst, (a, b)) in out
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(left.into_iter().zip(right))
        {
            vst1q_u8(dst.as_mut_ptr(), gf8_mul_vec16(a, b));
        }
    }
}

/// Deinterleave K4 columns, then join each consecutive pair of coefficients
/// into one byte of its coefficient plane.
pub(super) fn transpose_k4(input: &[u8], degree: usize, planes: &mut [u8]) {
    assert_eq!(input.len(), 16 * degree);
    assert_eq!(planes.len(), input.len());
    // SAFETY: NEON is baseline on aarch64. The load tuple width matches
    // the full input, and each store writes a distinct 16-byte plane.
    unsafe {
        let nibbles = |a, b| {
            let low = vorrq_u8(vandq_u8(a, vdupq_n_u8(15)), vshlq_n_u8::<4>(b));
            let high = vorrq_u8(vshrq_n_u8::<4>(a), vandq_u8(b, vdupq_n_u8(240)));
            [low, high]
        };
        let planes = planes.as_mut_ptr();
        let store_pair = |i, [a, b]: [uint8x16_t; 2]| {
            vst1q_u8(planes.add(32 * i), a);
            vst1q_u8(planes.add(32 * i + 16), b);
        };
        match degree {
            2 => {
                let uint8x16x2_t(a, b) = vld2q_u8(input.as_ptr());
                store_pair(0, nibbles(a, b));
            }
            4 => {
                let uint8x16x4_t(a, b, c, d) = vld4q_u8(input.as_ptr());
                store_pair(0, nibbles(a, c));
                store_pair(1, nibbles(b, d));
            }
            8 | 16 => {
                let load = |i: usize| {
                    let uint8x16x4_t(a, b, c, d) = vld4q_u8(input.as_ptr().add(64 * i));
                    [a, b, c, d]
                };
                let lo = load(0);
                let hi = load(1);
                let columns = |a, b| nibbles(vuzp1q_u8(a, b), vuzp2q_u8(a, b));
                if degree == 8 {
                    for i in 0..4 {
                        store_pair(i, columns(lo[i], hi[i]));
                    }
                } else {
                    // Four byte banks cover eight polynomials each. Pull the
                    // second four coefficient bytes out of each bank before
                    // separating the even and odd columns.
                    let lo_next = load(2);
                    let hi_next = load(3);
                    for i in 0..4 {
                        store_pair(
                            i,
                            columns(vuzp1q_u8(lo[i], hi[i]), vuzp1q_u8(lo_next[i], hi_next[i])),
                        );
                        store_pair(
                            i + 4,
                            columns(vuzp2q_u8(lo[i], hi[i]), vuzp2q_u8(lo_next[i], hi_next[i])),
                        );
                    }
                }
            }
            _ => unreachable!("unsupported K4 degree"),
        }
    }
}

/// Reorder 64 K2 columns into planes of sixteen bytes, with four columns
/// packed into each byte. The input holds four coefficients per column byte.
pub(super) fn transpose_k2(input: &[u8], degree: usize, planes: &mut [u8]) {
    assert_eq!(input.len(), 16 * degree);
    assert_eq!(planes.len(), input.len());
    // SAFETY: each vld4 covers exactly 64 bytes in the given row. Both
    // unzip stages preserve column order inside each selected congruence class.
    unsafe {
        let load = |bank: usize| {
            let uint8x16x4_t(a, b, c, d) = vld4q_u8(input.as_ptr().add(64 * bank));
            [a, b, c, d]
        };
        let four_columns = |[a, b, c, d]: [uint8x16_t; 4]| {
            let [even_lo, odd_lo] = [vuzp1q_u8(a, b), vuzp2q_u8(a, b)];
            let [even_hi, odd_hi] = [vuzp1q_u8(c, d), vuzp2q_u8(c, d)];
            [
                vuzp1q_u8(even_lo, even_hi),
                vuzp1q_u8(odd_lo, odd_hi),
                vuzp2q_u8(even_lo, even_hi),
                vuzp2q_u8(odd_lo, odd_hi),
            ]
        };
        let planes = planes.as_mut_ptr();
        let store = |byte: usize, [a, b, c, d]: [uint8x16_t; 4]| {
            let pairs = |a, b| {
                let mask = vdupq_n_u8(0x33);
                [
                    vbslq_u8(mask, a, vshlq_n_u8::<2>(b)),
                    vbslq_u8(mask, vshrq_n_u8::<2>(a), b),
                ]
            };
            let [a02, a13] = pairs(a, b);
            let [b02, b13] = pairs(c, d);
            let low_nibbles = vdupq_n_u8(15);
            let join_low = |a, b| vbslq_u8(low_nibbles, a, vshlq_n_u8::<4>(b));
            let join_high = |a, b| vbslq_u8(low_nibbles, vshrq_n_u8::<4>(a), b);
            let dst = planes.add(64 * byte);
            vst1q_u8(dst, join_low(a02, b02));
            vst1q_u8(dst.add(16), join_low(a13, b13));
            vst1q_u8(dst.add(32), join_high(a02, b02));
            vst1q_u8(dst.add(48), join_high(a13, b13));
        };
        match degree {
            2 => {
                // Two columns per byte. Split the four columns of each
                // output byte across the two deinterleaved input vectors.
                let uint8x16x2_t(a, b) = vld2q_u8(input.as_ptr());
                let low_digit = vdupq_n_u8(3);
                let low_nibble = vdupq_n_u8(15);
                let pair = |byte| {
                    let moved = vshrq_n_u8::<2>(byte);
                    [
                        vbslq_u8(low_digit, byte, moved),
                        vbslq_u8(low_digit, moved, vshrq_n_u8::<4>(byte)),
                    ]
                };
                let [a, b] = [pair(a), pair(b)];
                for i in 0..2 {
                    let packed = vbslq_u8(low_nibble, a[i], vshlq_n_u8::<4>(b[i]));
                    vst1q_u8(planes.add(16 * i), packed);
                }
            }
            4 => store(0, load(0)),
            8 => {
                let a = load(0);
                let b = load(1);
                for i in 0..2 {
                    store(
                        i,
                        [
                            vuzp1q_u8(a[i], b[i]),
                            vuzp1q_u8(a[i + 2], b[i + 2]),
                            vuzp2q_u8(a[i], b[i]),
                            vuzp2q_u8(a[i + 2], b[i + 2]),
                        ],
                    );
                }
            }
            16 => {
                let banks = [load(0), load(1), load(2), load(3)];
                for i in 0..4 {
                    store(i, four_columns(banks.map(|bank| bank[i])));
                }
            }
            32 => {
                // Each bank alternates four early and four late coefficient
                // bytes. Separate those groups before grouping the columns.
                let banks: [[uint8x16_t; 4]; 8] = std::array::from_fn(load);
                for i in 0..4 {
                    let early =
                        std::array::from_fn(|b| vuzp1q_u8(banks[2 * b][i], banks[2 * b + 1][i]));
                    let late =
                        std::array::from_fn(|b| vuzp2q_u8(banks[2 * b][i], banks[2 * b + 1][i]));
                    store(i, four_columns(early));
                    store(i + 4, four_columns(late));
                }
            }
            _ => unreachable!("unsupported K2 degree"),
        }
    }
}

/// Transpose sixteen independent groups of eight binary columns.
pub(super) fn transpose_k1(input: &[u8], degree: usize, planes: &mut [u8]) {
    assert_eq!(input.len(), 16 * degree);
    assert_eq!(planes.len(), input.len());
    // SAFETY: each load spans a complete group of coefficient bytes, and
    // there is one 16-byte destination per coefficient.
    unsafe {
        let planes = planes.as_mut_ptr();
        if degree == 2 {
            let uint8x16x2_t(a, b) = vld2q_u8(input.as_ptr());
            let low = vdupq_n_u8(15);
            let extract = |x| {
                let x = vandq_u8(x, vdupq_n_u8(0x55));
                let x = vandq_u8(vorrq_u8(x, vshrq_n_u8::<1>(x)), vdupq_n_u8(0x33));
                vandq_u8(vorrq_u8(x, vshrq_n_u8::<2>(x)), low)
            };
            let lo = |a, b| vorrq_u8(extract(a), vshlq_n_u8::<4>(extract(b)));
            vst1q_u8(planes, lo(a, b));
            vst1q_u8(planes.add(16), lo(vshrq_n_u8::<1>(a), vshrq_n_u8::<1>(b)));
            return;
        }

        let load = |offset| {
            let uint8x16x4_t(a, b, c, d) = vld4q_u8(input.as_ptr().add(offset));
            [a, b, c, d]
        };
        let low = load(0);
        let mut stripe = if degree == 4 {
            let mask = vdupq_n_u8(15);
            std::array::from_fn(|i| {
                let value = low[i / 2];
                if i % 2 == 0 {
                    vandq_u8(value, mask)
                } else {
                    vshrq_n_u8::<4>(value)
                }
            })
        } else {
            let high = load(64);
            std::array::from_fn(|i| {
                if i < 4 {
                    vuzp1q_u8(low[i], high[i])
                } else {
                    vuzp2q_u8(low[i - 4], high[i - 4])
                }
            })
        };
        transpose_bit_pairs::<1>(&mut stripe, 0x55);
        transpose_bit_pairs::<2>(&mut stripe, 0x33);
        transpose_bit_pairs::<4>(&mut stripe, 0x0f);
        for (i, &value) in stripe[..degree].iter().enumerate() {
            vst1q_u8(planes.add(16 * i), value);
        }
    }
}

#[inline(always)]
unsafe fn transpose_bit_pairs<const SHIFT: i32>(stripe: &mut [uint8x16_t; 8], mask: u8) {
    // SAFETY: AArch64 supplies NEON, and SHIFT is a fixed in-byte displacement.
    unsafe {
        let mask = vdupq_n_u8(mask);
        for block in stripe.chunks_exact_mut(2 * SHIFT as usize) {
            let (lo, hi) = block.split_at_mut(SHIFT as usize);
            for (a, b) in lo.iter_mut().zip(hi) {
                let left = vbslq_u8(mask, *a, vshlq_n_u8::<SHIFT>(*b));
                *b = vbslq_u8(mask, vshrq_n_u8::<SHIFT>(*a), *b);
                *a = left;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{apply_maps, build_maps};
    use super::*;
    use crate::packed::domain;

    fn portable(kappa: usize, planes: &[u8], maps: &[u8], out: &mut [u8]) {
        match kappa {
            128 => apply_maps::<128>(planes, maps, out),
            64 => apply_maps::<64>(planes, maps, out),
            32 => apply_maps::<32>(planes, maps, out),
            _ => unreachable!(),
        }
    }

    #[test]
    fn compressed_byte_translations_match_every_input_byte_and_column() {
        for bits in [1, 2, 4] {
            let domain = domain(bits).unwrap();
            let maps = build_maps(bits, &domain);
            let plans = [Plan::new(bits, &maps, false), Plan::new(bits, &maps, bits < 4)];
            let mut expected = vec![0; domain.kappa];
            let mut guarded = vec![0xa5; domain.kappa + 2];
            for column in 0..16 {
                for value in 0..=255u8 {
                    let mut plane = [0; 16];
                    plane[column] = value;
                    portable(domain.kappa, &plane, &maps, &mut expected);
                    for plan in &plans {
                        plan.expand(&plane, &mut guarded[1..=domain.kappa]);
                        assert_eq!(
                            &guarded[1..=domain.kappa],
                            expected,
                            "bits={bits}, byte={column}, value={value}, grouped={}",
                            plan.grouped,
                        );
                        assert_eq!([guarded[0], guarded[domain.kappa + 1]], [0xa5; 2]);
                    }
                }
            }
        }
    }

    #[test]
    fn compressed_planes_preserve_random_sparse_and_dirty_output() {
        let mut state = 0xA641_28B7_32u64;
        for bits in [1, 2, 4] {
            let domain = domain(bits).unwrap();
            let maps = build_maps(bits, &domain);
            let plan = Plan::new(bits, &maps, bits < 4);
            for count in [1, 2, 4, 8, 16, 32, 64] {
                let planes: Vec<_> = (0..16 * count)
                    .map(|i| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        if (i / 16) % 3 == 0 { 0 } else { state as u8 }
                    })
                    .collect();
                let mut expected = vec![0; count * domain.kappa];
                let mut actual = vec![0xa5; expected.len()];
                portable(domain.kappa, &planes, &maps, &mut expected);
                plan.expand(&planes, &mut actual);
                assert_eq!(actual, expected, "bits={bits}, count={count}");
            }
        }
    }

    #[test]
    #[ignore = "manual isolated interpolation measurement"]
    fn neon_compressed_interpolation_microbench() {
        use std::{hint::black_box, time::Instant};
        for bits in [1, 2, 4] {
            let domain = domain(bits).unwrap();
            let maps = build_maps(bits, &domain);
            let plan = Plan::new(bits, &maps, bits < 4);
            for count in [1, 4, 16, domain.kappa / 2] {
                let planes: Vec<_> = (0..16 * count)
                    .map(|i| ((i * 73) ^ (i >> 3)) as u8)
                    .collect();
                let mut out = vec![0; count * domain.kappa];
                let mut samples = [Vec::new(), Vec::new()];
                for round in 0..8 {
                    for method in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let start = Instant::now();
                        for _ in 0..256 {
                            if method == 0 {
                                portable(
                                    domain.kappa,
                                    black_box(&planes),
                                    &maps,
                                    black_box(&mut out),
                                );
                            } else {
                                plan.expand(black_box(&planes), black_box(&mut out));
                            }
                            black_box(&out);
                        }
                        if round > 0 {
                            samples[method].push(start.elapsed().as_secs_f64());
                        }
                    }
                }
                let med = |mut x: Vec<f64>| {
                    x.sort_by(f64::total_cmp);
                    x[x.len() / 2] * 1e9 / 256.0
                };
                let old = med(samples[0].clone());
                let new = med(samples[1].clone());
                eprintln!(
                    "interpolation bits={bits} degree={count} scalar_ns={old:.1} neon_ns={new:.1} speedup={:.2}",
                    old / new
                );
            }
        }
    }
}
