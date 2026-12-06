//! Apply fixed coset interpolation directly to packed coefficient digits.
use super::{Domain, domain::expand_coset, small_samples::byte_products};
use crate::bits::transpose8;
use std::sync::OnceLock;

const NIBBLES: usize = 32;
const ENTRIES: usize = 16;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "x86_64")]
mod avx512;
#[cfg(target_arch = "x86_64")]
mod k1;

pub(super) struct Plan {
    bits: usize,
    kappa: usize,
    #[cfg(not(target_arch = "aarch64"))]
    maps: &'static [u8],
    #[cfg(target_arch = "aarch64")]
    neon: &'static aarch64::Plan,
    #[cfg(target_arch = "x86_64")]
    avx2: bool,
    #[cfg(target_arch = "x86_64")]
    k1: Option<&'static k1::Plan>,
    #[cfg(target_arch = "x86_64")]
    k2: Option<&'static avx512::K2Plan>,
    #[cfg(target_arch = "x86_64")]
    k4: Option<&'static avx512::K4Plan>,
}

impl Plan {
    pub(super) fn new(bits: usize, domain: &Domain) -> Self {
        assert!(matches!(bits, 1 | 2 | 4));
        assert_eq!(domain.base.base.bits, bits);
        assert_eq!(domain.field.base.bits, 8);
        assert_eq!(bits * domain.kappa, 128);
        static MAPS: [OnceLock<Box<[u8]>>; 3] = [const { OnceLock::new() }; 3];
        let maps = MAPS[bits.ilog2() as usize].get_or_init(|| build_maps(bits, domain));
        Self {
            bits,
            kappa: domain.kappa,
            #[cfg(not(target_arch = "aarch64"))]
            maps,
            #[cfg(target_arch = "aarch64")]
            neon: aarch64::plan(bits, maps),
            #[cfg(target_arch = "x86_64")]
            avx2: std::is_x86_feature_detected!("avx2"),
            #[cfg(target_arch = "x86_64")]
            k1: (bits == 1 && k1::available()).then(|| {
                static K1: OnceLock<k1::Plan> = OnceLock::new();
                K1.get_or_init(|| k1::Plan::new(domain))
            }),
            #[cfg(target_arch = "x86_64")]
            k2: (bits == 2 && avx512::available(2)).then(|| {
                static K2: OnceLock<avx512::K2Plan> = OnceLock::new();
                K2.get_or_init(|| avx512::K2Plan::new(domain))
            }),
            #[cfg(target_arch = "x86_64")]
            k4: (bits == 4 && avx512::available(4)).then(|| {
                static K4: OnceLock<avx512::K4Plan> = OnceLock::new();
                K4.get_or_init(|| avx512::K4Plan::new(domain))
            }),
        }
    }

    /// Apply the interpolation to a poly-major row of packed digits. The
    /// coefficient-major result includes the last coset point.
    pub(super) fn expand(
        &self,
        input: &[u8],
        degree: usize,
        out: &mut [u8],
        transposed: &mut [u8],
    ) {
        assert!(degree.is_power_of_two() && degree <= self.kappa / 2);
        assert_eq!(input.len(), 16 * degree);
        assert_eq!(out.len(), self.kappa * degree);
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k2 {
            // SAFETY: The plan checked the features, and the row dimensions
            // encode exactly 64 K2 columns of the given degree.
            return unsafe { plan.expand(input, degree, out) };
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k4 {
            // SAFETY: new checked every feature and the input dimensions
            // describe a complete row of K4 polynomials.
            return unsafe { plan.expand(input, degree, out) };
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k1
            && degree >= 8
        {
            let planes = &mut transposed[..input.len()];
            // SAFETY: The K1 plan checks GFNI and AVX-512F/BW/VBMI.
            // The row dimensions above describe 128 binary columns.
            return unsafe {
                match degree {
                    8 => native::transpose_binary::<8>(input, planes),
                    16 => native::transpose_binary::<16>(input, planes),
                    32 => native::transpose_binary::<32>(input, planes),
                    64 => native::transpose_binary::<64>(input, planes),
                    _ => unreachable!(),
                }
                plan.expand_planes(planes, out)
            };
        }
        #[cfg(all(target_arch = "x86_64", target_feature = "avx512bitalg"))]
        if let Some(plan) = self.k1
            && matches!(degree, 2 | 4)
        {
            let planes = &mut transposed[..input.len()];
            // SAFETY: The K1 plan checks AVX-512 and GFNI. The build
            // additionally enables the native bit shuffle.
            return unsafe {
                if degree == 2 {
                    native::transpose_binary_short::<2>(input, planes);
                } else {
                    native::transpose_binary_short::<4>(input, planes);
                }
                plan.expand_planes(planes, out)
            };
        }
        let planes = if degree == 1 {
            input
        } else {
            let planes = &mut transposed[..input.len()];
            #[cfg(target_arch = "aarch64")]
            if self.bits == 4 && matches!(degree, 2 | 4 | 8 | 16) {
                aarch64::transpose_k4(input, degree, planes);
            } else if self.bits == 2 && matches!(degree, 2 | 4 | 8 | 16 | 32) {
                aarch64::transpose_k2(input, degree, planes);
            } else if self.bits == 1 && matches!(degree, 2 | 4 | 8) {
                aarch64::transpose_k1(input, degree, planes);
            } else {
                transpose_digits(input, self.bits, degree, planes);
            }
            #[cfg(not(target_arch = "aarch64"))]
            transpose_digits(input, self.bits, degree, planes);
            planes
        };
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k1 {
            // SAFETY: The native plan checks GFNI and AVX-512 at construction.
            return unsafe { plan.expand_planes(planes, out) };
        }
        #[cfg(target_arch = "x86_64")]
        if self.avx2 {
            // SAFETY: AVX2 was checked in new; dimensions guarantee complete
            // vector loads from the table and stores to each output plane.
            return unsafe {
                match self.kappa {
                    32 => native::expand::<1>(planes, self.maps, out),
                    64 => native::expand::<2>(planes, self.maps, out),
                    128 => native::expand::<4>(planes, self.maps, out),
                    _ => unreachable!(),
                }
            };
        }
        #[cfg(target_arch = "aarch64")]
        self.neon.expand(planes, out);
        #[cfg(not(target_arch = "aarch64"))]
        match self.kappa {
            32 => apply_maps::<32>(planes, self.maps, out),
            64 => apply_maps::<64>(planes, self.maps, out),
            128 => apply_maps::<128>(planes, self.maps, out),
            _ => unreachable!(),
        }
    }

    pub(super) fn native_leaf_products(&self, children: &[u8; 32], out: &mut [u8]) -> bool {
        #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
        {
            match self.bits {
                1 => aarch64::leaf_products::<8, 8>(self.neon, children, out),
                2 => aarch64::leaf_products::<4, 4>(self.neon, children, out),
                4 => aarch64::k4_leaf_products(self.neon, children, out.try_into().unwrap()),
                _ => unreachable!("unsupported packed field width"),
            }
            return true;
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k1 {
            // SAFETY: The native plan checks GFNI and AVX-512 at construction.
            unsafe { plan.leaf_products(children, out.try_into().unwrap()) };
            return true;
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k2 {
            // SAFETY: `new` enables this plan only with the complete SIMD feature set.
            unsafe { plan.leaf_products(children, out.try_into().unwrap()) };
            return true;
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k4 {
            // SAFETY: `new` enables this plan only with the complete SIMD feature set.
            unsafe { plan.leaf_products(children, out.try_into().unwrap()) };
            return true;
        }
        #[cfg(not(all(target_arch = "aarch64", target_feature = "aes")))]
        {
            let _ = (children, out);
            false
        }
    }

    pub(super) fn native_hadamard_available(bits: usize) -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            matches!(bits, 2 | 4) && avx512::available(bits)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = bits;
            false
        }
    }

    /// Write all original-node and adjacent-coset products in coordinate order.
    pub(super) fn native_hadamard_products(&self, inputs: &[u8; 32], out: &mut [u8]) {
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k2 {
            // SAFETY: The plan checks GFNI and the required AVX-512 features.
            return unsafe { plan.hadamard_products(inputs, out.try_into().unwrap()) };
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(plan) = self.k4 {
            // SAFETY: The plan checks GFNI and the required AVX-512 features.
            return unsafe { plan.hadamard_products(inputs, out.try_into().unwrap()) };
        }
        let _ = (inputs, out);
        unreachable!("native Hadamard products require a K2 or K4 SIMD plan");
    }
}

fn build_maps(bits: usize, domain: &Domain) -> Box<[u8]> {
    let kappa = domain.kappa;
    let products = byte_products(domain.field);
    let mut maps = vec![0; NIBBLES * ENTRIES * kappa];
    for (group, table) in maps.chunks_exact_mut(ENTRIES * kappa).enumerate() {
        let mut basis = [[0; 128]; 4];
        for (bit, values) in basis.iter_mut().enumerate() {
            let index = 4 * group + bit;
            values[index / bits] = domain.lift(1 << (index % bits)) as u8;
            expand_coset(
                &mut values[..kappa],
                &domain.coset_twiddles,
                |a, b| a ^ b,
                |value, &weight| products[weight as usize][value as usize],
            );
        }
        for index in 1..ENTRIES {
            let (previous, remainder) = table.split_at_mut(index * kappa);
            let lower = (index & (index - 1)) * kappa;
            let basis = &basis[index.trailing_zeros() as usize];
            for ((out, &value), &bit) in remainder[..kappa]
                .iter_mut()
                .zip(&previous[lower..lower + kappa])
                .zip(basis)
            {
                *out = value ^ bit;
            }
        }
    }
    maps.into_boxed_slice()
}

/// Exchange the column and coefficient indices without unpacking field
/// digits. Each source block holds exactly 8/bits whole columns.
fn transpose_digits(input: &[u8], bits: usize, degree: usize, planes: &mut [u8]) {
    let digits = 8 / bits;
    if degree < digits {
        #[cfg(all(target_arch = "x86_64", target_feature = "bmi2"))]
        {
            match (bits, degree) {
                (1, 2) => return transpose_short::<2>(input, planes, 0x5555, 1),
                (1, 4) => return transpose_short::<4>(input, planes, 0x1111_1111, 1),
                (2, 2) => return transpose_short::<2>(input, planes, 0x3333, 2),
                _ => {}
            }
        }
        let mask = (1 << bits) - 1;
        for (coefficient, plane) in planes.chunks_exact_mut(16).enumerate() {
            for (group, dst) in plane.iter_mut().enumerate() {
                let mut byte = 0;
                for digit in 0..digits {
                    let index = ((group * digits + digit) * degree + coefficient) * bits;
                    byte |= ((input[index / 8] >> (index % 8)) & mask) << (digit * bits);
                }
                *dst = byte;
            }
        }
        return;
    }

    let stride = degree / digits;
    for (group, columns) in input.chunks_exact(degree).enumerate() {
        for byte in 0..stride {
            let mut rows = 0u64;
            for column in 0..digits {
                rows |= u64::from(columns[column * stride + byte]) << (8 * column);
            }
            let transposed = match bits {
                1 => transpose8(rows),
                2 => {
                    let t = (rows ^ (rows >> 6)) & 0x00cc_00cc;
                    let rows = rows ^ t ^ (t << 6);
                    let t = (rows ^ (rows >> 12)) & 0x0000_f0f0;
                    rows ^ t ^ (t << 12)
                }
                4 => {
                    let t = (rows ^ (rows >> 4)) & 0x00f0;
                    rows ^ t ^ (t << 4)
                }
                _ => unreachable!(),
            };
            for digit in 0..digits {
                planes[(byte * digits + digit) * 16 + group] = (transposed >> (8 * digit)) as u8;
            }
        }
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "bmi2"))]
#[inline]
fn transpose_short<const DEGREE: usize>(input: &[u8], planes: &mut [u8], mask: u64, bits: usize) {
    use std::arch::x86_64::_pext_u64;

    // A short group packs exactly 8/bits whole columns into DEGREE bytes.
    for (group, source) in input.as_chunks::<DEGREE>().0.iter().enumerate() {
        let mut word = [0u8; 8];
        word[..DEGREE].copy_from_slice(source);
        let word = u64::from_le_bytes(word);
        for (coefficient, plane) in planes.chunks_exact_mut(16).enumerate() {
            // SAFETY: BMI2 is enabled for this target, and the mask selects
            // exactly eight bits at this coefficient's column positions.
            plane[group] = unsafe { _pext_u64(word, mask << (bits * coefficient)) } as u8;
        }
    }
}

#[inline]
fn offsets(index: usize, byte: u8, kappa: usize) -> [usize; 2] {
    let base = 2 * index * ENTRIES;
    [
        (base + usize::from(byte & 15)) * kappa,
        (base + ENTRIES + usize::from(byte >> 4)) * kappa,
    ]
}

#[cfg(any(test, not(target_arch = "aarch64")))]
fn apply_maps<const KAPPA: usize>(planes: &[u8], maps: &[u8], out: &mut [u8]) {
    for (plane, out) in planes.chunks_exact(16).zip(out.chunks_exact_mut(KAPPA)) {
        let mut sum = [0; KAPPA];
        for (i, &byte) in plane.iter().enumerate() {
            if byte == 0 {
                continue;
            }
            let [lo, hi] = offsets(i, byte, KAPPA);
            let lo = &maps[lo..lo + KAPPA];
            let hi = &maps[hi..hi + KAPPA];
            for ((dst, &lo), &hi) in sum.iter_mut().zip(lo).zip(hi) {
                *dst ^= lo ^ hi;
            }
        }
        out.copy_from_slice(&sum);
    }
}

#[cfg(target_arch = "x86_64")]
mod native {
    use super::offsets;
    use crate::packed::projection_kernel::transpose_16x16_byte_lanes;
    use std::arch::x86_64::*;

    #[cfg(target_feature = "avx512bitalg")]
    #[target_feature(enable = "avx512f,avx512bw,avx512bitalg")]
    pub(super) unsafe fn transpose_binary_short<const DEGREE: usize>(input: &[u8], out: &mut [u8]) {
        debug_assert!(matches!(DEGREE, 2 | 4));
        debug_assert_eq!(input.len(), 16 * DEGREE);
        debug_assert_eq!(out.len(), input.len());
        let mask = u64::MAX >> (64 - 16 * DEGREE);
        // SAFETY: The enabled lanes cover exactly the bytes in this row.
        let packed = unsafe { _mm512_maskz_loadu_epi8(mask, input.as_ptr().cast()) };
        let (lo, hi) = if DEGREE == 2 {
            (
                _mm512_setr_epi64(0, 0, 0, 0, 1, 1, 1, 1),
                _mm512_setr_epi64(2, 2, 2, 2, 3, 3, 3, 3),
            )
        } else {
            (
                _mm512_setr_epi64(0, 0, 1, 1, 2, 2, 3, 3),
                _mm512_setr_epi64(4, 4, 5, 5, 6, 6, 7, 7),
            )
        };
        let lo = _mm512_permutexvar_epi64(lo, packed);
        let hi = _mm512_permutexvar_epi64(hi, packed);
        // Each source word is replicated once for every eight columns it
        // holds. Select one bit per column into a contiguous 128-bit plane.
        let positions: [u8; 64] = std::array::from_fn(|i| ((i * DEGREE) % 64) as u8);
        // SAFETY: The selector table fills one vector.
        let positions = unsafe { _mm512_loadu_si512(positions.as_ptr().cast()) };
        for (coefficient, plane) in out.chunks_exact_mut(16).enumerate() {
            let positions = _mm512_add_epi8(positions, _mm512_set1_epi8(coefficient as i8));
            plane[..8].copy_from_slice(&_mm512_bitshuffle_epi64_mask(lo, positions).to_le_bytes());
            plane[8..].copy_from_slice(&_mm512_bitshuffle_epi64_mask(hi, positions).to_le_bytes());
        }
    }

    #[target_feature(enable = "avx512f,avx512bw,avx512vbmi,gfni")]
    pub(super) unsafe fn transpose_binary<const DEGREE: usize>(input: &[u8], out: &mut [u8]) {
        debug_assert!(matches!(DEGREE, 8 | 16 | 32 | 64));
        debug_assert_eq!(input.len(), 16 * DEGREE);
        debug_assert_eq!(out.len(), input.len());
        let stride = DEGREE / 8;
        let mask = u64::MAX >> (64 - DEGREE);
        // Each group holds eight columns. Gather the matching coefficient
        // byte from those columns to form one GFNI matrix per byte position.
        let indices: [u8; 64] =
            std::array::from_fn(|i| ((7 - i % 8) * stride + i / 8 % stride) as u8);
        // SAFETY: The index table is one complete register and the masked
        // input loads never read beyond a group's DEGREE bytes.
        let rows = unsafe {
            let indices = _mm512_loadu_si512(indices.as_ptr().cast());
            let bits = _mm512_set1_epi64(0x8040_2010_0804_0201_u64 as i64);
            std::array::from_fn(|group| {
                let cols = _mm512_maskz_loadu_epi8(mask, input.as_ptr().add(group * DEGREE).cast());
                let matrices = _mm512_permutexvar_epi8(indices, cols);
                _mm512_gf2p8affine_epi64_epi8::<0>(bits, matrices)
            })
        };
        // SAFETY: The rows form a complete 16-by-16 byte tile in each lane.
        // Each 128-bit output lane now contains one plane from all 16 groups.
        let planes = unsafe { transpose_16x16_byte_lanes(rows) };
        for (i, &plane) in planes[..DEGREE.min(16)].iter().enumerate() {
            // SAFETY: Only lanes whose entire 16-byte planes are present are
            // stored. Separate planes occupy disjoint output ranges.
            unsafe {
                _mm_storeu_si128(
                    out.as_mut_ptr().add(i * 16).cast(),
                    _mm512_castsi512_si128(plane),
                );
                if DEGREE >= 32 {
                    _mm_storeu_si128(
                        out.as_mut_ptr().add((i + 16) * 16).cast(),
                        _mm512_extracti32x4_epi32::<1>(plane),
                    );
                }
                if DEGREE == 64 {
                    _mm_storeu_si128(
                        out.as_mut_ptr().add((i + 32) * 16).cast(),
                        _mm512_extracti32x4_epi32::<2>(plane),
                    );
                    _mm_storeu_si128(
                        out.as_mut_ptr().add((i + 48) * 16).cast(),
                        _mm512_extracti32x4_epi32::<3>(plane),
                    );
                }
            }
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn expand<const LANES: usize>(planes: &[u8], maps: &[u8], out: &mut [u8]) {
        let kappa = 32 * LANES;
        for (plane, out) in planes.chunks_exact(16).zip(out.chunks_exact_mut(kappa)) {
            let mut sum = [_mm256_setzero_si256(); LANES];
            for (i, &byte) in plane.iter().enumerate() {
                if byte == 0 {
                    continue;
                }
                let [lo, hi] = offsets(i, byte, kappa);
                for (lane, sum) in sum.iter_mut().enumerate() {
                    // SAFETY: every table entry contains LANES full vectors.
                    unsafe {
                        let lo = _mm256_loadu_si256(maps.as_ptr().add(lo + 32 * lane).cast());
                        let hi = _mm256_loadu_si256(maps.as_ptr().add(hi + 32 * lane).cast());
                        *sum = _mm256_xor_si256(*sum, _mm256_xor_si256(lo, hi));
                    }
                }
            }
            for (lane, sum) in sum.into_iter().enumerate() {
                // SAFETY: this plane contains kappa=32*LANES writable bytes.
                unsafe { _mm256_storeu_si256(out.as_mut_ptr().add(32 * lane).cast(), sum) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::domain;

    #[test]
    fn fixed_maps_match_scalar_coset_at_every_packed_degree() {
        let mut seed = 0x4971_1b53_ec8d_2a33u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for bits in [1, 2, 4] {
            let domain = domain(bits).unwrap();
            let plan = Plan::new(bits, &domain);
            let mut portable = Plan::new(bits, &domain);
            #[cfg(target_arch = "x86_64")]
            {
                portable.avx2 = false;
                portable.k1 = None;
                portable.k2 = None;
                portable.k4 = None;
            }
            let products = byte_products(domain.field);
            for log_degree in 0..domain.kappa.ilog2() {
                let degree = 1 << log_degree;
                let values = domain.kappa * degree;
                let packed: Vec<_> = (0..16 * degree).map(|_| next()).collect();
                let mut actual = vec![0; values];
                let mut reference = vec![0; values];
                for (coefficient, evaluations) in
                    reference.chunks_exact_mut(domain.kappa).enumerate()
                {
                    for (column, value) in evaluations.iter_mut().enumerate() {
                        let bit = (column * degree + coefficient) * bits;
                        let digit = (packed[bit / 8] >> (bit % 8)) & ((1 << bits) - 1);
                        *value = domain.lift(digit.into()) as u8;
                    }
                    expand_coset(
                        evaluations,
                        &domain.coset_twiddles,
                        |a, b| a ^ b,
                        |value, &weight| products[weight as usize][value as usize],
                    );
                }
                let mut transposed = vec![0; packed.len()];
                plan.expand(&packed, degree, &mut actual, &mut transposed);
                assert_eq!(actual, reference, "bits={bits}, degree={degree}");
                actual.fill(0x55);
                portable.expand(&packed, degree, &mut actual, &mut transposed);
                assert_eq!(actual, reference, "portable: bits={bits}, degree={degree}");
            }
        }
    }
}
