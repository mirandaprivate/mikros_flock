//! Adjacent-coset interpolation of a 128-point binary plane in two ZMMs.

use super::{Domain, expand_coset};
use std::arch::x86_64::*;

const LANES: usize = 64;
const KAPPA: usize = 2 * LANES;
const LOCAL_ROUNDS: usize = 6;
const LANE_ROUNDS: usize = 4;

struct Stage {
    exchange: [u8; LANES],
    high: __mmask64,
    inverse: [[u8; LANES]; 2],
    forward: [[u8; LANES]; 2],
}

pub(super) struct Plan {
    stages: [Stage; LOCAL_ROUNDS],
    top_shift: u8,
    reference_shuffle: bool,
    skip_zero_planes: bool,
    pair_interpolation: bool,
    fuse_inverse_lift: bool,
    leaf_lookup: Option<LeafLookup>,
}

/// Adjacent-coset values from the first packed byte of a binary leaf.
/// Every other byte acts by XOR-translating those sample indices.
struct LeafLookup {
    rows: Box<[LookupRow; 256]>,
    exchange: [[u64; 8]; 8],
}

#[repr(align(64))]
#[derive(Clone, Copy)]
struct LookupRow([u8; KAPPA]);

impl LeafLookup {
    fn new(domain: &Domain) -> Self {
        // Translation by a node permutes the interpolation subspace, so the
        // weight for node i at sample j is the weight for node 0 at i XOR j.
        let mut impulse = [0u8; KAPPA];
        impulse[0] = 1;
        expand_coset(
            &mut impulse,
            &domain.coset_twiddles,
            |a, b| a ^ b,
            |value, &weight| domain.field.multiply(u128::from(value), weight) as u8,
        );
        let mut rows = Box::new([LookupRow([0; KAPPA]); 256]);
        for mask in 1usize..rows.len() {
            let bit = mask.trailing_zeros() as usize;
            let previous = rows[mask & (mask - 1)].0;
            for (sample, value) in rows[mask].0.iter_mut().enumerate() {
                *value = previous[sample] ^ impulse[sample ^ bit];
            }
        }
        let exchange = std::array::from_fn(|byte| std::array::from_fn(|i| (i ^ byte) as u64));
        Self { rows, exchange }
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn banks(&self, left: u8, right: u8) -> [__m512i; 2] {
        let left = &self.rows[usize::from(left)].0;
        let right = &self.rows[usize::from(right)].0;
        // SAFETY: Both rows are aligned to 64 bytes and have two vectors.
        // The high bit's XOR translation swaps the low and high vectors.
        unsafe {
            [
                _mm512_xor_si512(
                    _mm512_load_si512(left.as_ptr().cast()),
                    _mm512_load_si512(right.as_ptr().add(LANES).cast()),
                ),
                _mm512_xor_si512(
                    _mm512_load_si512(left.as_ptr().add(LANES).cast()),
                    _mm512_load_si512(right.as_ptr().cast()),
                ),
            ]
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn transform(&self, input: &[u8; 16]) -> [__m512i; 2] {
        let [mut low, mut high] = self.banks(input[0], input[8]);
        for (i, indices) in self.exchange.iter().enumerate().skip(1) {
            // SAFETY: The exchange table row holds eight 64-bit indices.
            let indices = unsafe { _mm512_loadu_si512(indices.as_ptr().cast()) };
            let [a, b] = self.banks(input[i], input[i + 8]);
            low = _mm512_xor_si512(low, _mm512_permutexvar_epi64(indices, a));
            high = _mm512_xor_si512(high, _mm512_permutexvar_epi64(indices, b));
        }
        [low, high]
    }
}

pub(super) fn available() -> bool {
    std::is_x86_feature_detected!("gfni")
        && std::is_x86_feature_detected!("avx512f")
        && std::is_x86_feature_detected!("avx512bw")
        && std::is_x86_feature_detected!("avx512vbmi")
}

impl Plan {
    pub(super) fn new(domain: &Domain) -> Self {
        assert_eq!((domain.base.base.bits, domain.kappa), (1, KAPPA));
        assert_eq!(domain.field.base.bits, 8);
        assert_eq!(domain.lift(1), 1);
        let stages = std::array::from_fn(|level| {
            let half = 1 << level;
            let span = 2 * half;
            let weights = &domain.coset_twiddles[level];
            Stage {
                exchange: std::array::from_fn(|lane| (lane ^ half) as u8),
                high: (0..LANES).fold(0, |mask, lane| mask | (u64::from(lane & half != 0) << lane)),
                inverse: std::array::from_fn(|bank| {
                    std::array::from_fn(|lane| weights[(bank * LANES + lane) / span] as u8)
                }),
                forward: std::array::from_fn(|bank| {
                    std::array::from_fn(|lane| {
                        let block = (KAPPA + bank * LANES + lane) / span;
                        weights[block] as u8 ^ u8::from(lane & half != 0)
                    })
                }),
            }
        });
        let top = &domain.coset_twiddles[LOCAL_ROUNDS];
        assert_eq!(top[0], 0);
        Self {
            stages,
            top_shift: top[1] as u8,
            reference_shuffle: false,
            skip_zero_planes: true,
            pair_interpolation: true,
            fuse_inverse_lift: true,
            leaf_lookup: Some(LeafLookup::new(domain)),
        }
    }

    /// Apply inverse butterflies on the source domain and forward butterflies
    /// on its adjacent coset. The stage spanning both banks shares a product.
    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    fn transform<const N: usize>(&self, inputs: [&[u8; 16]; N]) -> [[__m512i; 2]; N] {
        let one = _mm512_set1_epi8(1);
        let (lane, cross_lane) = self.stages.split_at(LANE_ROUNDS);
        let masks = inputs.map(|input| {
            let banks: &[[u8; 8]; 2] = input.as_chunks::<8>().0.try_into().unwrap();
            banks.map(u64::from_le_bytes)
        });
        let fused = self.fuse_inverse_lift && !self.reference_shuffle;
        let mut values = if fused {
            // SAFETY: Both stage-zero weight banks are full SIMD registers.
            let weights = lane[0]
                .inverse
                .each_ref()
                .map(|bank| unsafe { _mm512_loadu_si512(bank.as_ptr().cast()) });
            masks.map(|banks| {
                std::array::from_fn(|i| {
                    // The input pair is still binary. Select weight w when
                    // a+b=1 to obtain the inverse outputs [a+w(a+b), a+b].
                    const EVEN: u64 = 0x5555_5555_5555_5555;
                    let mask = banks[i];
                    let sum = (mask ^ (mask >> 1)) & EVEN;
                    let lifted = _mm512_maskz_mov_epi8((mask & EVEN) | (sum << 1), one);
                    _mm512_xor_si512(lifted, _mm512_maskz_mov_epi8(sum, weights[i]))
                })
            })
        } else {
            let mut lifted = masks.map(|banks| banks.map(|mask| _mm512_maskz_mov_epi8(mask, one)));
            if !self.reference_shuffle {
                inverse::<1, N>(&mut lifted, &lane[0]);
            }
            lifted
        };
        if self.reference_shuffle {
            for stage in &self.stages {
                inverse::<0, N>(&mut values, stage);
            }
        } else {
            for stage in &lane[1..] {
                inverse::<1, N>(&mut values, stage);
            }
            inverse::<16, N>(&mut values, &cross_lane[0]);
            inverse::<32, N>(&mut values, &cross_lane[1]);
        }
        // The source top twiddle is zero. Switching to the adjacent coset
        // adds t*(a+b) to both banks, using one GF(256) multiplication.
        let shift = _mm512_set1_epi8(self.top_shift as i8);
        for plane in &mut values {
            let delta = _mm512_gf2p8mul_epi8(_mm512_xor_si512(plane[0], plane[1]), shift);
            *plane = plane.map(|value| _mm512_xor_si512(value, delta));
        }
        if self.reference_shuffle {
            for stage in self.stages.iter().rev() {
                forward::<0, N>(&mut values, stage);
            }
        } else {
            forward::<32, N>(&mut values, &cross_lane[1]);
            forward::<16, N>(&mut values, &cross_lane[0]);
            for stage in lane.iter().rev() {
                forward::<1, N>(&mut values, stage);
            }
        }
        values
    }

    /// Expand already-transposed 16-byte coefficient planes independently.
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) fn expand_planes(&self, planes: &[u8], out: &mut [u8]) {
        let (planes, tail) = planes.as_chunks::<16>();
        assert!(tail.is_empty());
        assert_eq!(out.len(), KAPPA * planes.len());
        let skip_zero = self.skip_zero_planes && planes.len() > 1;
        let is_zero = |plane: &[u8; 16]| skip_zero && u128::from_le_bytes(*plane) == 0;
        let expand = |input: &[u8; 16], output: &mut [u8]| {
            if is_zero(input) {
                output.fill(0);
            } else {
                let [values] = self.transform([input]);
                write_plane(values, output);
            }
        };
        let (pairs, tail) = planes.as_chunks::<2>();
        let (outputs, last) = out.as_chunks_mut::<{ 2 * KAPPA }>();
        for ([a, b], output) in pairs.iter().zip(outputs) {
            let (out_a, out_b) = output.split_at_mut(KAPPA);
            if self.pair_interpolation && !is_zero(a) && !is_zero(b) {
                let [a, b] = self.transform([a, b]);
                write_plane(a, out_a);
                write_plane(b, out_b);
            } else {
                // Zero planes are common in the upper binary layers.
                expand(a, out_a);
                expand(b, out_b);
            }
        }
        if let [plane] = tail {
            expand(plane, last);
        }
    }

    /// Interpolate both monic linear children and write their constant
    /// products directly from registers. The last sample is still present.
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) fn leaf_products(&self, input: &[u8; 32], out: &mut [u8; KAPPA]) {
        let [left, right] = input.as_chunks::<16>().0 else {
            unreachable!("two complete input planes");
        };
        let [left, right] = if let Some(lookup) = &self.leaf_lookup {
            [lookup.transform(left), lookup.transform(right)]
        } else if self.pair_interpolation {
            self.transform([left, right])
        } else {
            let [left] = self.transform([left]);
            let [right] = self.transform([right]);
            [left, right]
        };
        for ((a, b), dest) in left.into_iter().zip(right).zip(out.chunks_exact_mut(LANES)) {
            // SAFETY: Each destination slice is one full register.
            unsafe { _mm512_storeu_si512(dest.as_mut_ptr().cast(), _mm512_gf2p8mul_epi8(a, b)) };
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f")]
fn write_plane(values: [__m512i; 2], out: &mut [u8]) {
    debug_assert_eq!(out.len(), KAPPA);
    for (bank, dest) in values.into_iter().zip(out.chunks_exact_mut(LANES)) {
        // SAFETY: Each destination slice is one full register.
        unsafe { _mm512_storeu_si512(dest.as_mut_ptr().cast(), bank) };
    }
}

/// The lower four butterflies swap bytes within a 128-bit lane. The next
/// two exchange complete lanes, so fixed shuffle immediates suffice.
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
fn partner<const SHUFFLE: usize>(value: __m512i, indices: __m512i) -> __m512i {
    match SHUFFLE {
        0 => _mm512_permutexvar_epi8(indices, value),
        1 => _mm512_shuffle_epi8(value, indices),
        16 => _mm512_shuffle_i32x4::<0xb1>(value, value),
        32 => _mm512_shuffle_i32x4::<0x4e>(value, value),
        _ => unreachable!("supported butterfly exchange"),
    }
}

#[inline]
#[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
fn inverse<const SHUFFLE: usize, const N: usize>(values: &mut [[__m512i; 2]; N], stage: &Stage) {
    // SAFETY: Both exchange and weight banks have complete registers.
    let indices = unsafe { _mm512_loadu_si512(stage.exchange.as_ptr().cast()) };
    for (bank, weight) in stage.inverse.iter().enumerate() {
        let weight = unsafe { _mm512_loadu_si512(weight.as_ptr().cast()) };
        for plane in &mut *values {
            let value = &mut plane[bank];
            let sum = _mm512_xor_si512(*value, partner::<SHUFFLE>(*value, indices));
            let low = _mm512_xor_si512(*value, _mm512_gf2p8mul_epi8(sum, weight));
            *value = _mm512_mask_blend_epi8(stage.high, low, sum);
        }
    }
}

#[inline]
#[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
fn forward<const SHUFFLE: usize, const N: usize>(values: &mut [[__m512i; 2]; N], stage: &Stage) {
    // SAFETY: Both exchange and weight banks have complete registers.
    let indices = unsafe { _mm512_loadu_si512(stage.exchange.as_ptr().cast()) };
    for (bank, weight) in stage.forward.iter().enumerate() {
        let weight = unsafe { _mm512_loadu_si512(weight.as_ptr().cast()) };
        for plane in &mut *values {
            let value = &mut plane[bank];
            let swapped = partner::<SHUFFLE>(*value, indices);
            let left = _mm512_mask_blend_epi8(stage.high, *value, swapped);
            let right = _mm512_mask_blend_epi8(stage.high, swapped, *value);
            *value = _mm512_xor_si512(left, _mm512_gf2p8mul_epi8(right, weight));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::{domain, domain::expand_coset};
    use flock_field::test_rng::Rng;

    fn scalar(input: &[u8], domain: &Domain) -> [u8; KAPPA] {
        let mut values = std::array::from_fn(|bit| (input[bit / 8] >> (bit % 8)) & 1);
        expand_coset(
            &mut values,
            &domain.coset_twiddles,
            |a, b| a ^ b,
            |value, &weight| domain.field.multiply(u128::from(value), weight) as u8,
        );
        values
    }

    #[test]
    fn native_k1_matches_scalar_on_every_input_bit_and_random_pairs() {
        if !available() {
            return;
        }
        let domain = domain(1).unwrap();
        let mut plan = Plan::new(&domain);
        plan.reference_shuffle = false;
        plan.skip_zero_planes = true;
        plan.pair_interpolation = true;
        plan.fuse_inverse_lift = true;
        plan.leaf_lookup = None;
        let lookup = Plan {
            leaf_lookup: Some(LeafLookup::new(&domain)),
            ..Plan::new(&domain)
        };
        let reference = Plan {
            reference_shuffle: true,
            skip_zero_planes: false,
            pair_interpolation: false,
            ..Plan::new(&domain)
        };
        let separate_lift = Plan {
            reference_shuffle: false,
            pair_interpolation: true,
            fuse_inverse_lift: false,
            leaf_lookup: None,
            ..Plan::new(&domain)
        };
        let mut out = [0; KAPPA];
        for bit in 0..KAPPA {
            let mut input = [0; 16];
            input[bit / 8] = 1 << (bit % 8);
            // SAFETY: All CPU features were checked above.
            unsafe { plan.expand_planes(&input, &mut out) };
            assert_eq!(out, scalar(&input, &domain));
            // SAFETY: The fallback variant has the same ISA requirements.
            unsafe { reference.expand_planes(&input, &mut out) };
            assert_eq!(out, scalar(&input, &domain));
        }
        let mut rng = Rng::new(0xd93c_30ec_2189_7b29);
        let mut planes = [0_u8; 48];
        rng.fill_bytes(&mut planes[16..32]);
        let mut expanded = [0xff; 3 * KAPPA];
        // SAFETY: All CPU features were checked above. Both zero planes
        // must overwrite the previous contents of their output slices.
        unsafe { plan.expand_planes(&planes, &mut expanded) };
        assert_eq!(expanded[..KAPPA], [0; KAPPA]);
        assert_eq!(expanded[KAPPA..2 * KAPPA], scalar(&planes[16..32], &domain));
        assert_eq!(expanded[2 * KAPPA..], [0; KAPPA]);
        for _ in 0..128 {
            let mut input = [0; 32];
            for word in input.chunks_exact_mut(8) {
                word.copy_from_slice(&rng.next_u64().to_le_bytes());
            }
            let left = scalar(&input[..16], &domain);
            let right = scalar(&input[16..], &domain);
            let expected = std::array::from_fn(|i| {
                domain
                    .field
                    .multiply(u128::from(left[i]), u128::from(right[i])) as u8
            });
            // SAFETY: All CPU features were checked above.
            let mut expanded = [0; 2 * KAPPA];
            unsafe { plan.expand_planes(&input, &mut expanded) };
            assert_eq!(expanded[..KAPPA], left);
            assert_eq!(expanded[KAPPA..], right);
            unsafe { plan.leaf_products(&input, &mut out) };
            assert_eq!(out, expected);
            unsafe { separate_lift.leaf_products(&input, &mut out) };
            assert_eq!(out, expected);
            unsafe { lookup.leaf_products(&input, &mut out) };
            assert_eq!(out, expected);
        }
    }
}
