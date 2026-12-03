//! Adjacent-coset interpolation with GF(256) SIMD butterflies.

use super::Domain;
use std::arch::x86_64::*;

const KAPPA: usize = 32;
const LANES: usize = 2 * KAPPA;

const fn column_gather(stride: usize, columns: usize) -> [[u8; LANES]; 8] {
    let mut gather = [[0; LANES]; 8];
    let mut pair = 0;
    while pair < stride {
        let mut column = 0;
        while column < columns {
            gather[pair][column] = (stride * column + pair) as u8;
            column += 1;
        }
        pair += 1;
    }
    gather
}

const COLUMN_GATHERS: [[[u8; LANES]; 8]; 4] = [
    column_gather(1, KAPPA),
    column_gather(2, KAPPA),
    column_gather(4, KAPPA),
    column_gather(8, KAPPA),
];

const fn digit_gather() -> [u8; LANES] {
    let mut indices = [0; LANES];
    let mut i = 0;
    while i < LANES {
        indices[i] = (2 * (i % KAPPA) + i / KAPPA) as u8;
        i += 1;
    }
    indices
}

struct Stage {
    exchange: [u8; LANES],
    high: __mmask64,
    inverse: [u8; LANES],
    forward: [u8; LANES],
}

pub(super) struct Plan<const ROUNDS: usize> {
    lift: [u8; 16],
    stages: [Stage; ROUNDS],
    reference_shuffle: bool,
}

pub(super) type K4Plan = Plan<5>;
pub(super) type K2Plan = Plan<6>;

pub(super) fn available(_bits: usize) -> bool {
    std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("gfni")
        && std::is_x86_feature_detected!("avx512f")
        && std::is_x86_feature_detected!("avx512bw")
        && std::is_x86_feature_detected!("avx512vbmi")
}

impl<const ROUNDS: usize> Plan<ROUNDS> {
    pub(super) fn new(domain: &Domain) -> Self {
        let kappa = 1 << ROUNDS;
        let bits = 128 / kappa;
        assert_eq!((domain.base.base.bits, domain.kappa), (bits, kappa));
        let mut lift = [0u8; 16];
        for (digit, value) in lift[..1 << bits].iter_mut().enumerate() {
            *value = domain.lift(digit as u128) as u8;
        }
        let stages = std::array::from_fn(|level| {
            let half = 1 << level;
            let weights = &domain.coset_twiddles[level];
            let blocks = kappa / (2 * half);
            Stage {
                exchange: std::array::from_fn(|lane| (lane ^ half) as u8),
                high: (0..LANES).fold(0, |mask, lane| mask | (u64::from(lane & half != 0) << lane)),
                inverse: std::array::from_fn(|lane| {
                    let block = (lane % kappa) / (2 * half);
                    weights[block] as u8
                }),
                forward: std::array::from_fn(|lane| {
                    let block = (lane % kappa) / (2 * half);
                    // The second output is a + (weight + 1)*b.
                    weights[blocks + block] as u8 ^ u8::from(lane & half != 0)
                }),
            }
        });
        Self {
            lift,
            stages,
            reference_shuffle: false,
        }
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    unsafe fn transform(&self, mut values: __m512i) -> __m512i {
        if ROUNDS == 6 && !self.reference_shuffle {
            return self.transform_k2(values);
        }
        if ROUNDS == 5 && !self.reference_shuffle {
            return self.transform_k4(values);
        }
        let (top, lower) = self.stages.split_last().unwrap();
        for stage in lower {
            // SAFETY: Each fixed table occupies one complete ZMM vector.
            let exchange = unsafe { _mm512_loadu_si512(stage.exchange.as_ptr().cast()) };
            let weights = unsafe { _mm512_loadu_si512(stage.inverse.as_ptr().cast()) };
            let sum = _mm512_xor_si512(values, _mm512_permutexvar_epi8(exchange, values));
            let low = _mm512_xor_si512(values, _mm512_gf2p8mul_epi8(sum, weights));
            values = _mm512_mask_blend_epi8(stage.high, low, sum);
        }
        // The top inverse butterfly has weight zero. Combining it with the
        // top forward butterfly adds the same t*(a+b) to both halves.
        let exchange = unsafe { _mm512_loadu_si512(top.exchange.as_ptr().cast()) };
        let sum = _mm512_xor_si512(values, _mm512_permutexvar_epi8(exchange, values));
        let shift = _mm512_set1_epi8(top.forward[0] as i8);
        values = _mm512_xor_si512(values, _mm512_gf2p8mul_epi8(sum, shift));
        for stage in lower.iter().rev() {
            // SAFETY: Each fixed table occupies one complete ZMM vector.
            let exchange = unsafe { _mm512_loadu_si512(stage.exchange.as_ptr().cast()) };
            let weights = unsafe { _mm512_loadu_si512(stage.forward.as_ptr().cast()) };
            let swapped = _mm512_permutexvar_epi8(exchange, values);
            let left = _mm512_mask_blend_epi8(stage.high, values, swapped);
            let right = _mm512_mask_blend_epi8(stage.high, swapped, values);
            values = _mm512_xor_si512(left, _mm512_gf2p8mul_epi8(right, weights));
        }
        values
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn transform_k2(&self, mut values: __m512i) -> __m512i {
        let stages = &self.stages[..4];
        let cross_lane = &self.stages[4];
        let top = &self.stages[5];
        for stage in stages {
            values = inverse_shuffle::<false>(values, stage);
        }
        values = inverse_shuffle::<true>(values, cross_lane);
        // The sixth stage exchanges both 32-byte halves of the register.
        let sum = _mm512_xor_si512(values, _mm512_shuffle_i32x4::<0x4e>(values, values));
        let shift = _mm512_set1_epi8(top.forward[0] as i8);
        values = _mm512_xor_si512(values, _mm512_gf2p8mul_epi8(sum, shift));
        values = forward_shuffle::<true>(values, cross_lane);
        for stage in stages.iter().rev() {
            values = forward_shuffle::<false>(values, stage);
        }
        values
    }

    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw")]
    fn transform_k4(&self, mut values: __m512i) -> __m512i {
        let lower = &self.stages[..4];
        let top = &self.stages[4];
        for stage in lower {
            values = inverse_shuffle::<false>(values, stage);
        }
        // The two 32-point transforms each exchange their 16-byte halves.
        let sum = _mm512_xor_si512(values, shuffle_k2::<true>(values, top));
        let shift = _mm512_set1_epi8(top.forward[0] as i8);
        values = _mm512_xor_si512(values, _mm512_gf2p8mul_epi8(sum, shift));
        for stage in lower.iter().rev() {
            values = forward_shuffle::<false>(values, stage);
        }
        values
    }
}

/// For the first four levels each partner stays within its 128-bit lane.
/// Level four instead swaps adjacent 128-bit lanes.
#[inline]
#[target_feature(enable = "avx512f,avx512bw")]
fn shuffle_k2<const CROSS_LANE: bool>(values: __m512i, stage: &Stage) -> __m512i {
    if CROSS_LANE {
        _mm512_shuffle_i32x4::<0xb1>(values, values)
    } else {
        // SAFETY: the exchange table occupies a complete register. VPSHUFB
        // ignores the lane number and uses the low four bits of each index.
        let indices = unsafe { _mm512_loadu_si512(stage.exchange.as_ptr().cast()) };
        _mm512_shuffle_epi8(values, indices)
    }
}

#[inline]
#[target_feature(enable = "gfni,avx512f,avx512bw")]
fn inverse_shuffle<const CROSS_LANE: bool>(values: __m512i, stage: &Stage) -> __m512i {
    // SAFETY: the inverse weights occupy a complete register.
    let weights = unsafe { _mm512_loadu_si512(stage.inverse.as_ptr().cast()) };
    let sum = _mm512_xor_si512(values, shuffle_k2::<CROSS_LANE>(values, stage));
    let low = _mm512_xor_si512(values, _mm512_gf2p8mul_epi8(sum, weights));
    _mm512_mask_blend_epi8(stage.high, low, sum)
}

#[inline]
#[target_feature(enable = "gfni,avx512f,avx512bw")]
fn forward_shuffle<const CROSS_LANE: bool>(values: __m512i, stage: &Stage) -> __m512i {
    // SAFETY: the forward weights occupy a complete register.
    let weights = unsafe { _mm512_loadu_si512(stage.forward.as_ptr().cast()) };
    let swapped = shuffle_k2::<CROSS_LANE>(values, stage);
    let left = _mm512_mask_blend_epi8(stage.high, values, swapped);
    let right = _mm512_mask_blend_epi8(stage.high, swapped, values);
    _mm512_xor_si512(left, _mm512_gf2p8mul_epi8(right, weights))
}

impl K4Plan {
    #[inline]
    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    fn pair_products(values: __m512i) -> __m256i {
        let products = _mm512_gf2p8mul_epi8(values, _mm512_shuffle_i64x2::<0x4e>(values, values));
        _mm512_castsi512_si256(products)
    }

    /// Interpolate directly from column-major packed polynomials. Each byte
    /// supplies two coefficients, reordered to the two 32-point FFTs.
    #[target_feature(enable = "avx2,gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) unsafe fn expand(&self, input: &[u8], degree: usize, out: &mut [u8]) {
        debug_assert_eq!(input.len(), 16 * degree);
        debug_assert_eq!(out.len(), 32 * degree);
        // SAFETY: The caller checked the dimensions and complete SIMD features.
        unsafe {
            match degree {
                1 => {
                    let packed =
                        _mm256_broadcastsi128_si256(_mm_loadu_si128(input.as_ptr().cast()));
                    let values = self.transform(self.lift_planes(packed));
                    _mm256_storeu_si256(out.as_mut_ptr().cast(), _mm512_castsi512_si256(values));
                }
                2 => self.expand_pairs::<1>(input, out),
                4 => self.expand_pairs::<2>(input, out),
                8 => self.expand_pairs::<4>(input, out),
                16 => self.expand_pairs::<8>(input, out),
                _ => unreachable!("invalid K4 coefficient degree"),
            }
        }
    }

    #[target_feature(enable = "avx2,gfni,avx512f,avx512bw,avx512vbmi")]
    unsafe fn expand_pairs<const STRIDE: usize>(&self, input: &[u8], out: &mut [u8]) {
        // SAFETY: Input and output contain the announced complete polynomial
        // row. Every index table is at least a full ZMM vector.
        unsafe {
            let digits = _mm512_loadu_si512(digit_gather().as_ptr().cast());
            let columns = COLUMN_GATHERS[STRIDE.ilog2() as usize].as_ptr();
            for (pair, output) in out.chunks_exact_mut(LANES).enumerate() {
                let select = _mm512_loadu_si512(columns.add(pair).cast());
                let load = |offset| _mm512_loadu_si512(input.as_ptr().add(offset).cast());
                let packed = match STRIDE {
                    1 => _mm256_loadu_si256(input.as_ptr().cast()),
                    2 => _mm512_castsi512_si256(_mm512_permutexvar_epi8(select, load(0))),
                    4 => {
                        _mm512_castsi512_si256(_mm512_permutex2var_epi8(load(0), select, load(64)))
                    }
                    8 => {
                        let low = _mm512_permutex2var_epi8(load(0), select, load(64));
                        let high = _mm512_permutex2var_epi8(load(128), select, load(192));
                        _mm256_inserti128_si256::<1>(
                            _mm512_castsi512_si256(low),
                            _mm512_castsi512_si128(high),
                        )
                    }
                    _ => unreachable!(),
                };
                let coeffs = _mm512_permutexvar_epi8(digits, self.lift_planes(packed));
                _mm512_storeu_si512(output.as_mut_ptr().cast(), self.transform(coeffs));
            }
        }
    }

    /// Interpolate both degree-one children and consume them in registers.
    #[target_feature(enable = "avx2,gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) unsafe fn leaf_products(&self, children: &[u8; 32], out: &mut [u8; 32]) {
        // SAFETY: Both arrays are complete YMM vectors, and this function
        // enables the features required for lifting and interpolation.
        unsafe {
            let packed = _mm256_loadu_si256(children.as_ptr().cast());
            let values = self.transform(self.lift_planes(packed));
            _mm256_storeu_si256(out.as_mut_ptr().cast(), Self::pair_products(values));
        }
    }

    /// Products at the original nodes followed by products on the adjacent coset.
    #[target_feature(enable = "avx2,gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) unsafe fn hadamard_products(&self, inputs: &[u8; 32], out: &mut [u8; 64]) {
        // SAFETY: The source holds one YMM vector, and each destination holds
        // one complete row of 32 samples.
        unsafe {
            let values = self.lift_planes(_mm256_loadu_si256(inputs.as_ptr().cast()));
            let roots = Self::pair_products(values);
            let coset = Self::pair_products(self.transform(values));
            _mm256_storeu_si256(out.as_mut_ptr().cast(), roots);
            _mm256_storeu_si256(out[32..].as_mut_ptr().cast(), coset);
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw")]
    unsafe fn lift_planes(&self, packed: __m256i) -> __m512i {
        // SAFETY: lift contains one complete radix-16 lookup table.
        let table = _mm512_broadcast_i32x4(unsafe { _mm_loadu_si128(self.lift.as_ptr().cast()) });
        let bytes = _mm512_cvtepu8_epi16(packed);
        let digits = _mm512_or_si512(
            _mm512_and_si512(bytes, _mm512_set1_epi16(0x000f)),
            _mm512_and_si512(_mm512_slli_epi16::<4>(bytes), _mm512_set1_epi16(0x0f00)),
        );
        _mm512_shuffle_epi8(table, digits)
    }
}

const K2_COLUMN_GATHERS: [[[u8; LANES]; 8]; 4] = [
    column_gather(1, LANES),
    column_gather(2, LANES),
    column_gather(4, LANES / 2),
    column_gather(8, LANES / 4),
];

const fn degree_two_gather(parity: usize) -> [u8; LANES] {
    let mut select = [0; LANES];
    let mut i = 0;
    while i < LANES {
        select[i] = (2 * i + parity) as u8;
        i += 1;
    }
    select
}

impl K2Plan {
    #[target_feature(enable = "avx2,gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) unsafe fn expand(&self, input: &[u8], degree: usize, out: &mut [u8]) {
        debug_assert_eq!(input.len(), 16 * degree);
        debug_assert_eq!(out.len(), LANES * degree);
        // SAFETY: Every load fits the checked packed row and every store fits
        // the announced number of coefficient planes.
        unsafe {
            match degree {
                1 => {
                    let digits = self.expand_packed(_mm_loadu_si128(input.as_ptr().cast()));
                    _mm512_storeu_si512(out.as_mut_ptr().cast(), self.transform(digits));
                }
                2 => {
                    let a = self.expand_packed(_mm_loadu_si128(input.as_ptr().cast()));
                    let b = self.expand_packed(_mm_loadu_si128(input[16..].as_ptr().cast()));
                    for (plane, output) in out.chunks_exact_mut(LANES).enumerate() {
                        let indices = _mm512_loadu_si512(degree_two_gather(plane).as_ptr().cast());
                        let values = _mm512_permutex2var_epi8(a, indices, b);
                        _mm512_storeu_si512(output.as_mut_ptr().cast(), self.transform(values));
                    }
                }
                4 => self.expand_quads::<1>(input, out),
                8 => self.expand_quads::<2>(input, out),
                16 => self.expand_quads::<4>(input, out),
                32 => self.expand_quads::<8>(input, out),
                _ => unreachable!("invalid K2 coefficient degree"),
            }
        }
    }

    #[target_feature(enable = "avx2,gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) unsafe fn leaf_products(&self, children: &[u8; 32], out: &mut [u8; LANES]) {
        // SAFETY: Each half of the source holds one complete packed leaf.
        unsafe {
            let left =
                self.transform(self.expand_packed(_mm_loadu_si128(children.as_ptr().cast())));
            let right =
                self.transform(self.expand_packed(_mm_loadu_si128(children[16..].as_ptr().cast())));
            _mm512_storeu_si512(out.as_mut_ptr().cast(), _mm512_gf2p8mul_epi8(left, right));
        }
    }

    /// Products at the original nodes followed by products on the adjacent coset.
    #[target_feature(enable = "avx2,gfni,avx512f,avx512bw,avx512vbmi")]
    pub(super) unsafe fn hadamard_products(&self, inputs: &[u8; 32], out: &mut [u8; 128]) {
        // SAFETY: Each source half contains 64 packed coordinates. Each
        // destination half holds one complete ZMM vector of samples.
        unsafe {
            let left = self.expand_packed(_mm_loadu_si128(inputs.as_ptr().cast()));
            let right = self.expand_packed(_mm_loadu_si128(inputs[16..].as_ptr().cast()));
            let roots = _mm512_gf2p8mul_epi8(left, right);
            let coset = _mm512_gf2p8mul_epi8(self.transform(left), self.transform(right));
            _mm512_storeu_si512(out.as_mut_ptr().cast(), roots);
            _mm512_storeu_si512(out[LANES..].as_mut_ptr().cast(), coset);
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
    unsafe fn expand_packed(&self, packed: __m128i) -> __m512i {
        let shifts = _mm512_set1_epi64(0x0e0c_0a08_0604_0200);
        let words = _mm512_cvtepu16_epi64(packed);
        let digits = _mm512_multishift_epi64_epi8(shifts, words);
        // SAFETY: lift contains a full 16-byte table.
        let table = _mm512_broadcast_i32x4(unsafe { _mm_loadu_si128(self.lift.as_ptr().cast()) });
        _mm512_shuffle_epi8(table, _mm512_and_si512(digits, _mm512_set1_epi8(3)))
    }

    #[target_feature(enable = "gfni,avx512f,avx512bw,avx512vbmi")]
    unsafe fn expand_quads<const STRIDE: usize>(&self, input: &[u8], out: &mut [u8]) {
        // SAFETY: Each pointer read remains within the corresponding input
        // shape. The coefficient permutation only reads initialized lanes.
        unsafe {
            let table = _mm512_broadcast_i32x4(_mm_loadu_si128(self.lift.as_ptr().cast()));
            let mask = _mm512_set1_epi8(3);
            let columns = K2_COLUMN_GATHERS[STRIDE.ilog2() as usize].as_ptr();
            let load = |offset| _mm512_loadu_si512(input.as_ptr().add(offset).cast());
            for (quad, outputs) in out
                .as_chunks_mut::<{ 4 * LANES }>()
                .0
                .iter_mut()
                .enumerate()
            {
                let select = _mm512_loadu_si512(columns.add(quad).cast());
                let gather =
                    |start| _mm512_permutex2var_epi8(load(start), select, load(start + 64));
                let packed = match STRIDE {
                    1 => load(0),
                    2 => gather(0),
                    4 => _mm512_shuffle_i64x2::<0x44>(gather(0), gather(128)),
                    8 => {
                        let packed = gather(0);
                        let packed =
                            _mm512_inserti32x4::<1>(packed, _mm512_castsi512_si128(gather(128)));
                        let packed =
                            _mm512_inserti32x4::<2>(packed, _mm512_castsi512_si128(gather(256)));
                        _mm512_inserti32x4::<3>(packed, _mm512_castsi512_si128(gather(384)))
                    }
                    _ => unreachable!(),
                };
                let lanes = [
                    packed,
                    _mm512_srli_epi16::<2>(packed),
                    _mm512_srli_epi16::<4>(packed),
                    _mm512_srli_epi16::<6>(packed),
                ];
                for (digits, output) in lanes.into_iter().zip(outputs.as_chunks_mut::<LANES>().0) {
                    let coeffs = _mm512_shuffle_epi8(table, _mm512_and_si512(digits, mask));
                    _mm512_storeu_si512(output.as_mut_ptr().cast(), self.transform(coeffs));
                }
            }
        }
    }
}
